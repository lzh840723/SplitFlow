use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use chrono::{SecondsFormat, Utc};
use splitflow_core::{JobSnapshot, JobStatus, JobSupervisor, SplitFlowError, SplitFlowResult};
use tokio::sync::{watch, RwLock};
use uuid::Uuid;

use crate::config::validate_job_id;

pub const SNAPSHOT_FILENAME: &str = "snapshot.json";
pub const OUTPUT_LOG_FILENAME: &str = "output.log";
pub const MAX_LOG_TAIL_LINES: usize = 200;
const MAX_TAIL_READ_WINDOW_BYTES: u64 = 1024 * 1024;
const STOP_WAIT_TIMEOUT: Duration = Duration::from_secs(10);

/// Per-job isolated directory layout inside `<SPLITFLOW_STATE_DIR>/<job_id>/` (`DD-1`, `DD-59-4`).
#[derive(Debug, Clone)]
pub struct ProbeJobLayout {
    pub job_dir: PathBuf,
    pub output_log: PathBuf,
    pub screenshots_dir: PathBuf,
    pub profile_dir: PathBuf,
    pub tmp_dir: PathBuf,
}

impl ProbeJobLayout {
    /// Return the isolated profile directory for instance `idx` (`0..instances`).
    /// Uses `profile/` when `instances <= 1` and `profile-{idx}/` when `instances > 1` (`DD-59-4`).
    pub fn instance_profile_dir(&self, idx: u8, instances: u8) -> SplitFlowResult<PathBuf> {
        if instances <= 1 {
            return Ok(self.profile_dir.clone());
        }
        let dir = self.job_dir.join(format!("profile-{idx}"));
        if !dir.exists() {
            create_dir_0700(&dir)?;
        } else {
            ensure_not_symlink(&dir)?;
        }
        Ok(dir)
    }

    /// Return the isolated temporary directory for instance `idx` (`0..instances`).
    /// Uses `tmp/` when `instances <= 1` and `tmp-{idx}/` when `instances > 1` (`DD-59-4`).
    pub fn instance_tmp_dir(&self, idx: u8, instances: u8) -> SplitFlowResult<PathBuf> {
        if instances <= 1 {
            return Ok(self.tmp_dir.clone());
        }
        let dir = self.job_dir.join(format!("tmp-{idx}"));
        if !dir.exists() {
            create_dir_0700(&dir)?;
        } else {
            ensure_not_symlink(&dir)?;
        }
        Ok(dir)
    }

    /// Remove all scratch directories (`profile`, `tmp`, `profile-*`, `tmp-*`) under `job_dir`.
    pub fn cleanup_scratch(&self) {
        for dir in [&self.profile_dir, &self.tmp_dir] {
            if dir.exists() {
                let _ = fs::remove_dir_all(dir);
            }
        }
        if let Ok(entries) = fs::read_dir(&self.job_dir) {
            for entry in entries.flatten() {
                let name = entry.file_name();
                let s = name.to_string_lossy();
                if s.starts_with("profile-") || s.starts_with("tmp-") {
                    let _ = fs::remove_dir_all(entry.path());
                }
            }
        }
    }
}

struct ActiveProbeEntry {
    cancel_tx: watch::Sender<Option<String>>,
    snapshot_rx: watch::Receiver<JobSnapshot>,
}

/// Decoupled asynchronous supervisor for CDP/host integration probes (`DD-5`).
#[derive(Clone)]
pub struct StandaloneProbeSupervisor {
    canonical_state_dir: PathBuf,
    active_jobs: Arc<RwLock<HashMap<String, ActiveProbeEntry>>>,
}

/// Alias matching `DD-5` naming (`ProbeSessionSupervisor`).
pub type ProbeSessionSupervisor = StandaloneProbeSupervisor;

impl StandaloneProbeSupervisor {
    pub fn new(canonical_state_dir: PathBuf) -> Self {
        Self {
            canonical_state_dir,
            active_jobs: Arc::new(RwLock::new(HashMap::new())),
        }
    }

    pub fn canonical_state_dir(&self) -> &Path {
        &self.canonical_state_dir
    }

    /// Create `<job_dir>` (`0o700`), `output.log` (`0o600`), `screenshots/`, `profile/`, and `tmp/`.
    pub fn create_job_layout(&self, job_id: &str) -> SplitFlowResult<ProbeJobLayout> {
        let job_dir = self.job_dir(job_id)?;
        create_dir_0700(&job_dir)?;

        let screenshots_dir = job_dir.join("screenshots");
        let profile_dir = job_dir.join("profile");
        let tmp_dir = job_dir.join("tmp");
        create_dir_0700(&screenshots_dir)?;
        create_dir_0700(&profile_dir)?;
        create_dir_0700(&tmp_dir)?;

        let output_log = job_dir.join(OUTPUT_LOG_FILENAME);
        ensure_not_symlink(&output_log)?;
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        opts.open(&output_log)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&output_log, fs::Permissions::from_mode(0o600))?;
        }

        Ok(ProbeJobLayout {
            job_dir,
            output_log,
            screenshots_dir,
            profile_dir,
            tmp_dir,
        })
    }

    /// Register an active probe job and return its `(cancel_rx, snapshot_tx)` channels.
    pub async fn register_job(
        &self,
        initial_snapshot: JobSnapshot,
    ) -> (
        watch::Receiver<Option<String>>,
        watch::Sender<JobSnapshot>,
    ) {
        let job_id = initial_snapshot.job_id.clone();
        let (cancel_tx, cancel_rx) = watch::channel(None);
        let (snapshot_tx, snapshot_rx) = watch::channel(initial_snapshot);
        let mut guard = self.active_jobs.write().await;
        guard.insert(
            job_id,
            ActiveProbeEntry {
                cancel_tx,
                snapshot_rx,
            },
        );
        (cancel_rx, snapshot_tx)
    }

    /// Atomically persist `snapshot.json` (`0o600`, `tmp + sync_all + rename`, `log_tail` cleared on disk).
    pub fn write_snapshot_atomic(
        &self,
        job_dir: &Path,
        snapshot: &JobSnapshot,
    ) -> SplitFlowResult<()> {
        ensure_not_symlink(job_dir)?;
        let target_path = job_dir.join(SNAPSHOT_FILENAME);
        ensure_not_symlink(&target_path)?;

        let mut disk_snapshot = snapshot.clone();
        disk_snapshot.log_tail.clear();

        let payload = serde_json::to_vec_pretty(&disk_snapshot).map_err(|err| {
            SplitFlowError::ProcessSupervision(format!("failed to serialize JobSnapshot: {err}"))
        })?;

        let tmp_path = job_dir.join(format!(".{SNAPSHOT_FILENAME}.tmp.{}", Uuid::new_v4().simple()));
        ensure_not_symlink(&tmp_path)?;

        let write_result = (|| -> SplitFlowResult<()> {
            let mut opts = OpenOptions::new();
            opts.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                opts.mode(0o600);
            }
            let mut file = opts.open(&tmp_path)?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                fs::set_permissions(&tmp_path, fs::Permissions::from_mode(0o600))?;
            }
            file.write_all(&payload)?;
            file.sync_all()?;
            drop(file);
            fs::rename(&tmp_path, &target_path)?;
            Ok(())
        })();

        if write_result.is_err() {
            let _ = fs::remove_file(&tmp_path);
        }
        write_result
    }

    pub fn read_snapshot(&self, job_id: &str) -> SplitFlowResult<Option<JobSnapshot>> {
        let dir = self.job_dir(job_id)?;
        let snapshot_path = dir.join(SNAPSHOT_FILENAME);
        ensure_not_symlink(&snapshot_path)?;

        let bytes = match fs::read(&snapshot_path) {
            Ok(bytes) => bytes,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(err) => return Err(SplitFlowError::Io(err)),
        };

        let snapshot = serde_json::from_slice::<JobSnapshot>(&bytes).map_err(|err| {
            SplitFlowError::ProcessSupervision(format!(
                "corrupt snapshot.json for job '{job_id}': {err}"
            ))
        })?;
        Ok(Some(snapshot))
    }

    pub fn read_log_tail(&self, job_id: &str, limit: usize) -> SplitFlowResult<Vec<String>> {
        let dir = self.job_dir(job_id)?;
        let log_path = dir.join(OUTPUT_LOG_FILENAME);
        read_log_tail_from_path(&log_path, limit.min(MAX_LOG_TAIL_LINES))
    }

    pub fn job_dir(&self, job_id: &str) -> SplitFlowResult<PathBuf> {
        validate_job_id(job_id)?;
        let dir = self.canonical_state_dir.join(job_id);
        ensure_not_symlink(&dir)?;
        if let Ok(meta) = fs::symlink_metadata(&dir) {
            if !meta.is_dir() {
                return Err(SplitFlowError::ProcessSupervision(format!(
                    "job state path '{}' is not a directory",
                    dir.display()
                )));
            }
        }
        Ok(dir)
    }
}

#[async_trait]
impl JobSupervisor for StandaloneProbeSupervisor {
    async fn poll(&self, job_id: &str, tail_lines: usize) -> SplitFlowResult<JobSnapshot> {
        validate_job_id(job_id)?;

        let mut snapshot = {
            let guard = self.active_jobs.read().await;
            guard
                .get(job_id)
                .map(|entry| entry.snapshot_rx.borrow().clone())
        };

        if snapshot.is_none() {
            snapshot = self.read_snapshot(job_id)?;
        }

        let mut snapshot = snapshot.ok_or_else(|| SplitFlowError::JobNotFound(job_id.to_string()))?;
        snapshot.log_tail = self.read_log_tail(job_id, tail_lines)?;
        Ok(snapshot)
    }

    async fn stop(&self, job_id: &str, reason: &str) -> SplitFlowResult<JobSnapshot> {
        validate_job_id(job_id)?;

        let mut snapshot_rx = {
            let guard = self.active_jobs.read().await;
            if let Some(entry) = guard.get(job_id) {
                let current = entry.snapshot_rx.borrow().clone();
                if is_terminal(current.status) {
                    let mut out = current;
                    out.log_tail = self.read_log_tail(job_id, MAX_LOG_TAIL_LINES)?;
                    return Ok(out);
                }
                let _ = entry.cancel_tx.send(Some(reason.to_string()));
                Some(entry.snapshot_rx.clone())
            } else {
                None
            }
        };

        if let Some(rx) = snapshot_rx.as_mut() {
            let wait_res = tokio::time::timeout(STOP_WAIT_TIMEOUT, async {
                loop {
                    let current = rx.borrow().clone();
                    if is_terminal(current.status) {
                        return current;
                    }
                    if rx.changed().await.is_err() {
                        return rx.borrow().clone();
                    }
                }
            })
            .await;

            let mut out = match wait_res {
                Ok(snap) => snap,
                Err(_) => rx.borrow().clone(),
            };
            out.log_tail = self.read_log_tail(job_id, MAX_LOG_TAIL_LINES)?;
            return Ok(out);
        }

        let mut disk = self
            .read_snapshot(job_id)?
            .ok_or_else(|| SplitFlowError::JobNotFound(job_id.to_string()))?;
        disk.log_tail = self.read_log_tail(job_id, MAX_LOG_TAIL_LINES)?;
        Ok(disk)
    }
}

pub fn is_terminal(status: JobStatus) -> bool {
    matches!(
        status,
        JobStatus::Succeeded | JobStatus::Failed | JobStatus::Stopped | JobStatus::TimedOut
    )
}

pub fn now_rfc3339_ms() -> String {
    Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true)
}

fn create_dir_0700(dir: &Path) -> SplitFlowResult<()> {
    ensure_not_symlink(dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
        let mut builder = fs::DirBuilder::new();
        builder.mode(0o700);
        builder.create(dir)?;
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
    }
    #[cfg(not(unix))]
    {
        fs::create_dir(dir)?;
    }
    Ok(())
}

fn ensure_not_symlink(path: &Path) -> SplitFlowResult<()> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => Err(SplitFlowError::ProcessSupervision(
            format!("refusing to follow symlink at '{}'", path.display()),
        )),
        Ok(_) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(SplitFlowError::Io(err)),
    }
}

fn read_log_tail_from_path(log_path: &Path, limit: usize) -> SplitFlowResult<Vec<String>> {
    ensure_not_symlink(log_path)?;
    if limit == 0 {
        return Ok(Vec::new());
    }

    let mut file = match File::open(log_path) {
        Ok(file) => file,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => return Err(SplitFlowError::Io(err)),
    };

    let file_len = file.metadata()?.len();
    if file_len == 0 {
        return Ok(Vec::new());
    }

    let offset = file_len.saturating_sub(MAX_TAIL_READ_WINDOW_BYTES);
    if offset > 0 {
        file.seek(SeekFrom::Start(offset))?;
    }

    let mut buf = Vec::with_capacity((file_len - offset) as usize);
    file.read_to_end(&mut buf)?;

    let text = String::from_utf8_lossy(&buf);
    let mut lines: Vec<&str> = text.split('\n').collect();
    if text.ends_with('\n') {
        lines.pop();
    }
    if offset > 0 && lines.len() > limit {
        lines.remove(0);
    }

    let start = lines.len().saturating_sub(limit);
    Ok(lines[start..]
        .iter()
        .map(|line| line.strip_suffix('\r').unwrap_or(line).to_string())
        .collect())
}
