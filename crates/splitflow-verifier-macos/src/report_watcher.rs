use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::Duration;

use notify::{Event, RecommendedWatcher, RecursiveMode, Watcher};
use serde::{Deserialize, Serialize};
use tokio::sync::{mpsc, watch};
use tracing::warn;

use crate::applescript::wait_for_cancel;

pub const REPORT_FILENAME: &str = "it-report.json";
pub const MAX_REPORT_BYTES: u64 = 2 * 1024 * 1024;
pub const PNG_SIGNATURE: &[u8; 8] = b"\x89PNG\r\n\x1a\n";
const PARTIAL_WRITE_MAX_RETRIES: usize = 3;
const PARTIAL_WRITE_RETRY_DELAY: Duration = Duration::from_millis(80);

/// Structured verdict written by `Gemini.app` in `it-report.json` (`DD-3`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum GuiVerdict {
    Passed,
    Failed,
}

impl GuiVerdict {
    pub fn as_str(self) -> &'static str {
        match self {
            GuiVerdict::Passed => "passed",
            GuiVerdict::Failed => "failed",
        }
    }
}

/// Structured report payload read from `<SPLITFLOW_STATE_DIR>/<job_id>/it-report.json` (`DD-3`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GuiVerificationReport {
    pub verdict: GuiVerdict,
    pub summary: String,
    #[serde(default)]
    pub ui_exceptions: Vec<String>,
    #[serde(default)]
    pub console_errors: Vec<String>,
    #[serde(default)]
    pub screenshot_paths: Vec<String>,
}

/// Terminal outcome of `watch_for_report` (`DD-3`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReportWatchOutcome {
    Parsed {
        report: GuiVerificationReport,
        validated_screenshots: Vec<String>,
    },
    InvalidReport {
        reason: String,
    },
    TimedOut,
    Cancelled,
}

/// Watch `<job_dir>/it-report.json` via `notify::RecommendedWatcher` + fallback ticker,
/// governed by the unified dispatch-relative `job_deadline` and `cancel_rx` (`DD-3`).
pub async fn watch_for_report(
    job_dir: &Path,
    report_poll_interval: Duration,
    job_deadline: tokio::time::Instant,
    mut cancel_rx: watch::Receiver<bool>,
) -> ReportWatchOutcome {
    if *cancel_rx.borrow() {
        return ReportWatchOutcome::Cancelled;
    }

    let canonical_job_dir = match fs::canonicalize(job_dir) {
        Ok(dir) => dir,
        Err(err) => {
            return ReportWatchOutcome::InvalidReport {
                reason: format!("failed to canonicalize job_dir '{}': {err}", job_dir.display()),
            };
        }
    };

    let report_path = canonical_job_dir.join(REPORT_FILENAME);

    let (event_tx, mut event_rx) = mpsc::channel::<()>(32);
    let _watcher = create_dir_watcher(&canonical_job_dir, event_tx);

    let mut ticker = tokio::time::interval(report_poll_interval);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    // Check immediately in case `it-report.json` already landed before watcher registration.
    if let Some(outcome) =
        try_inspect_and_parse(&canonical_job_dir, &report_path, job_deadline, &mut cancel_rx)
            .await
    {
        return outcome;
    }

    loop {
        tokio::select! {
            biased;
            _ = wait_for_cancel(&mut cancel_rx) => {
                return ReportWatchOutcome::Cancelled;
            }
            _ = tokio::time::sleep_until(job_deadline) => {
                return ReportWatchOutcome::TimedOut;
            }
            ev = event_rx.recv() => {
                if ev.is_none() {
                    // Watcher channel closed; rely on fallback ticker without spinning.
                    let _ = tokio::select! {
                        biased;
                        _ = wait_for_cancel(&mut cancel_rx) => return ReportWatchOutcome::Cancelled,
                        _ = tokio::time::sleep_until(job_deadline) => return ReportWatchOutcome::TimedOut,
                        _ = ticker.tick() => {}
                    };
                }
            }
            _ = ticker.tick() => {}
        }

        if let Some(outcome) =
            try_inspect_and_parse(&canonical_job_dir, &report_path, job_deadline, &mut cancel_rx)
                .await
        {
            return outcome;
        }
    }
}

fn create_dir_watcher(
    canonical_job_dir: &Path,
    event_tx: mpsc::Sender<()>,
) -> Option<RecommendedWatcher> {
    let mut watcher = match notify::recommended_watcher(move |res: notify::Result<Event>| {
        if res.is_ok() {
            let _ = event_tx.try_send(());
        }
    }) {
        Ok(w) => w,
        Err(err) => {
            warn!(error = %err, "failed to create notify watcher; relying on polling ticker");
            return None;
        }
    };

    if let Err(err) = watcher.watch(canonical_job_dir, RecursiveMode::NonRecursive) {
        warn!(
            job_dir = %canonical_job_dir.display(),
            error = %err,
            "failed to watch job_dir via notify; relying on polling ticker"
        );
        return None;
    }

    Some(watcher)
}

async fn try_inspect_and_parse(
    canonical_job_dir: &Path,
    report_path: &Path,
    job_deadline: tokio::time::Instant,
    cancel_rx: &mut watch::Receiver<bool>,
) -> Option<ReportWatchOutcome> {
    match fs::symlink_metadata(report_path) {
        Ok(_) => {}
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return None,
        Err(err) => {
            return Some(ReportWatchOutcome::InvalidReport {
                reason: format!("failed to stat it-report.json: {err}"),
            });
        }
    }

    // Attempt to read & parse with bounded partial-write settle retries (`DD-3`).
    let mut attempt = 0usize;
    let report = loop {
        let meta = match fs::symlink_metadata(report_path) {
            Ok(m) => m,
            Err(err) => {
                return Some(ReportWatchOutcome::InvalidReport {
                    reason: format!("failed to stat it-report.json: {err}"),
                });
            }
        };

        if meta.file_type().is_symlink() || !meta.file_type().is_file() {
            return Some(ReportWatchOutcome::InvalidReport {
                reason: "it-report.json must be a regular non-symlink file".into(),
            });
        }

        if meta.len() > MAX_REPORT_BYTES {
            return Some(ReportWatchOutcome::InvalidReport {
                reason: "it-report.json exceeds 2 MiB size limit".into(),
            });
        }

        let bytes = match fs::read(report_path) {
            Ok(b) => b,
            Err(err) => {
                return Some(ReportWatchOutcome::InvalidReport {
                    reason: format!("failed to read it-report.json: {err}"),
                });
            }
        };

        if bytes.is_empty() {
            if attempt < PARTIAL_WRITE_MAX_RETRIES {
                attempt += 1;
                if let Some(early) = sleep_settle(job_deadline, cancel_rx).await {
                    return Some(early);
                }
                continue;
            }
            return Some(ReportWatchOutcome::InvalidReport {
                reason: "it-report.json is empty after settle retries".into(),
            });
        }

        match serde_json::from_slice::<GuiVerificationReport>(&bytes) {
            Ok(parsed) => break parsed,
            Err(err) if err.is_eof() && attempt < PARTIAL_WRITE_MAX_RETRIES => {
                attempt += 1;
                if let Some(early) = sleep_settle(job_deadline, cancel_rx).await {
                    return Some(early);
                }
                continue;
            }
            Err(err) => {
                return Some(ReportWatchOutcome::InvalidReport {
                    reason: format!("failed to parse it-report.json: {err}"),
                });
            }
        }
    };

    // Validate all declared screenshot paths: non-symlink, contained inside `canonical_job_dir`,
    // regular file, and valid 8-byte PNG signature (`DD-3`).
    match validate_screenshot_paths(canonical_job_dir, &report.screenshot_paths) {
        Ok(validated_screenshots) => Some(ReportWatchOutcome::Parsed {
            report,
            validated_screenshots,
        }),
        Err(reason) => Some(ReportWatchOutcome::InvalidReport { reason }),
    }
}

async fn sleep_settle(
    job_deadline: tokio::time::Instant,
    cancel_rx: &mut watch::Receiver<bool>,
) -> Option<ReportWatchOutcome> {
    tokio::select! {
        biased;
        _ = wait_for_cancel(cancel_rx) => Some(ReportWatchOutcome::Cancelled),
        _ = tokio::time::sleep_until(job_deadline) => Some(ReportWatchOutcome::TimedOut),
        _ = tokio::time::sleep(PARTIAL_WRITE_RETRY_DELAY) => None,
    }
}

fn validate_screenshot_paths(
    canonical_job_dir: &Path,
    raw_paths: &[String],
) -> Result<Vec<String>, String> {
    let mut validated = Vec::with_capacity(raw_paths.len());

    for raw_shot in raw_paths {
        let trimmed = raw_shot.trim();
        if trimmed.is_empty() || trimmed.contains('\0') {
            return Err("invalid screenshot path: empty or contains NUL byte".into());
        }

        let candidate: PathBuf = {
            let p = Path::new(trimmed);
            if p.is_absolute() {
                p.to_path_buf()
            } else {
                canonical_job_dir.join(p)
            }
        };

        let meta = fs::symlink_metadata(&candidate).map_err(|err| {
            format!("screenshot path '{raw_shot}' is not accessible: {err}")
        })?;
        if meta.file_type().is_symlink() {
            return Err(format!(
                "screenshot path '{raw_shot}' must not be a symlink"
            ));
        }

        let canonical_shot = fs::canonicalize(&candidate).map_err(|err| {
            format!("failed to canonicalize screenshot path '{raw_shot}': {err}")
        })?;

        if !canonical_shot.starts_with(canonical_job_dir) {
            return Err(format!(
                "screenshot path '{raw_shot}' escapes job directory containment"
            ));
        }

        if !canonical_shot.is_file() {
            return Err(format!(
                "screenshot path '{raw_shot}' must be a regular file"
            ));
        }

        let mut file = File::open(&canonical_shot).map_err(|err| {
            format!("failed to open screenshot '{raw_shot}': {err}")
        })?;
        let mut header = [0u8; 8];
        if file.read_exact(&mut header).is_err() || &header != PNG_SIGNATURE {
            return Err(format!(
                "screenshot '{raw_shot}' does not have a valid PNG signature"
            ));
        }

        validated.push(canonical_shot.to_string_lossy().into_owned());
    }

    Ok(validated)
}
