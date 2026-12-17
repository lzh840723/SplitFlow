use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::fs::{self, File};
use std::future::Future;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use chrono::Utc;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use splitflow_core::{SplitFlowError, SplitFlowResult, WorktreeContext};
use uuid::Uuid;

use crate::config::{
    validate_hint_token, verify_isolated_worktree, DEFAULT_AGY_MODEL_CHAIN,
    DEFAULT_CODER_IDLE_TIMEOUT_SECS, DEFAULT_MODEL_COOLDOWN_BASE_SECS,
    DEFAULT_USAGE_PREFLIGHT_TIMEOUT_MS, MAX_RUNTIME_SECONDS,
};
use crate::diff_guard::{audit_post_run_changes, WorktreeBaseline};
use crate::quota::{
    is_quota_exhausted_output, parse_quota_reset_duration_secs, probe_agy_usage_group_resets,
    resolve_agy_candidates_with_cooldown, should_run_usage_preflight, ModelCooldownLedger,
    DEFAULT_MODEL_COOLDOWN_MAX_SECS,
};
use crate::spawner::{
    CoderAttemptOutcomeHook, CoderLineFilter, FallbackCommandCandidate, RetryOnFailurePredicate,
};
use crate::stream_filter::condense_coder_output_line;

pub const QA_VERIFIER_NAME: &str = "agy_live_qa";
pub const QA_CHANNEL_NAME: &str = "verifier_agy_qa";
pub const QA_ENGINE_NAME: &str = "agy_live_qa";
pub const QA_REPORT_FILENAME: &str = "qa-report.json";

const MAX_QA_REPORT_BYTES: u64 = 2 * 1024 * 1024;
const MAX_DISCOVERED_SCREENSHOTS: usize = 10;
const MAX_SCREENSHOT_BYTES: u64 = 4 * 1024 * 1024;
const PNG_SIGNATURE: &[u8; 8] = b"\x89PNG\r\n\x1a\n";

/// Observed desktop GUI session status for live foreground app QA (`DD-62-1`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QaDesktopStatus {
    pub has_active_gui_console: bool,
    pub screen_locked: bool,
}

/// Pluggable desktop session probe so unit/CI tests run deterministically (`DD-62-1`).
#[async_trait]
pub trait QaDesktopProbe: Send + Sync {
    async fn inspect_desktop(&self) -> SplitFlowResult<QaDesktopStatus>;
}

/// Production macOS console & `ioreg` lock-screen probe (`DD-62-1`).
#[derive(Debug, Default, Clone, Copy)]
pub struct SystemMacOsQaDesktopProbe;

#[async_trait]
impl QaDesktopProbe for SystemMacOsQaDesktopProbe {
    async fn inspect_desktop(&self) -> SplitFlowResult<QaDesktopStatus> {
        #[cfg(not(target_os = "macos"))]
        {
            Ok(QaDesktopStatus {
                has_active_gui_console: true,
                screen_locked: false,
            })
        }

        #[cfg(target_os = "macos")]
        {
            use std::os::unix::fs::MetadataExt;
            use std::process::Stdio;
            use tokio::process::Command;

            let has_active_gui_console = match fs::metadata("/dev/console") {
                Ok(meta) => {
                    let euid = unsafe { libc::geteuid() };
                    meta.uid() == euid
                }
                Err(_) => false,
            };

            let ioreg_res = tokio::time::timeout(
                Duration::from_secs(3),
                Command::new("/usr/sbin/ioreg")
                    .args(["-n", "Root", "-d1", "-a"])
                    .stdin(Stdio::null())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::null())
                    .kill_on_drop(true)
                    .output(),
            )
            .await;

            let screen_locked = match ioreg_res {
                Ok(Ok(output)) if output.status.success() => {
                    let xml = String::from_utf8_lossy(&output.stdout);
                    parse_ioreg_locked(&xml)
                }
                _ => true,
            };

            Ok(QaDesktopStatus {
                has_active_gui_console,
                screen_locked,
            })
        }
    }
}

#[cfg(target_os = "macos")]
fn parse_ioreg_locked(plist_xml: &str) -> bool {
    for key in ["CGSSessionScreenIsLocked", "IOConsoleLocked"] {
        let needle = format!("<key>{key}</key>");
        let mut rest = plist_xml;
        while let Some(pos) = rest.find(&needle) {
            let after = &rest[pos + needle.len()..];
            let trimmed = after.trim_start();
            if trimmed.starts_with("<true/>") || trimmed.starts_with("<true />") {
                return true;
            }
            rest = after;
        }
    }
    false
}

/// Request specification for local `Antigravity (agy)` live application QA (`DD-62-1`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgyQaSpec {
    pub worktree: WorktreeContext,
    pub test_playbook: String,
    pub model_hint: Option<String>,
    pub timeout_seconds: u64,
}

/// Structured finding item emitted by `agy` inside `qa-report.json` (`DD-62-1`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgyQaFinding {
    #[serde(default)]
    pub severity: String,
    pub title: String,
    #[serde(default)]
    pub detail: String,
    #[serde(default)]
    pub file_or_component: Option<String>,
}

/// Structured report written by `agy` to `SPLITFLOW_QA_REPORT_PATH` (`DD-62-1`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgyQaReport {
    pub verdict: String,
    pub summary: String,
    #[serde(default)]
    pub findings: Vec<AgyQaFinding>,
    #[serde(default)]
    pub ui_exceptions: Vec<String>,
    #[serde(default)]
    pub console_errors: Vec<String>,
    #[serde(default)]
    pub screenshot_paths: Vec<String>,
}

/// Configuration for [`AgyLiveQaAdapter`] (`DD-62-1`).
#[derive(Debug, Clone)]
pub struct AgyQaConfig {
    pub agy_bin: PathBuf,
    pub qa_state_dir: PathBuf,
    pub agy_model_chain: Vec<String>,
    pub agy_usage_preflight: bool,
    pub usage_preflight_timeout: Duration,
    pub idle_timeout: Option<Duration>,
    pub cooldown_ledger_path: Option<PathBuf>,
    pub model_cooldown_base_secs: u64,
    pub require_unlocked_desktop: bool,
}

impl AgyQaConfig {
    pub fn with_state_dir(qa_state_dir: impl Into<PathBuf>) -> Self {
        Self {
            agy_bin: PathBuf::from("agy"),
            qa_state_dir: qa_state_dir.into(),
            agy_model_chain: DEFAULT_AGY_MODEL_CHAIN
                .iter()
                .map(|s| (*s).to_owned())
                .collect(),
            agy_usage_preflight: true,
            usage_preflight_timeout: Duration::from_millis(DEFAULT_USAGE_PREFLIGHT_TIMEOUT_MS),
            idle_timeout: Some(Duration::from_secs(DEFAULT_CODER_IDLE_TIMEOUT_SECS)),
            cooldown_ledger_path: None,
            model_cooldown_base_secs: DEFAULT_MODEL_COOLDOWN_BASE_SECS,
            require_unlocked_desktop: true,
        }
    }
}

/// Post-exit enrichment result for a live QA job (`DD-62-1`).
#[derive(Debug, Clone, Default)]
pub struct AgyQaPostExitOutcome {
    pub override_failed: bool,
    pub failure_reason: Option<String>,
    pub modified_files: Vec<String>,
    pub screenshot_paths: Vec<String>,
    pub uncaught_exceptions: Vec<String>,
    pub console_errors: Vec<String>,
    pub extra_metadata: BTreeMap<String, Value>,
}

pub type AgyQaPostExitFn = Box<
    dyn FnOnce(Option<i32>) -> Pin<Box<dyn Future<Output = AgyQaPostExitOutcome> + Send>> + Send,
>;

/// Process-group spawn request for [`AgyQaProcessSpawner`] (`DD-62-1`).
pub struct AgyQaSpawnRequest {
    pub job_id: String,
    pub screenshots_dir: PathBuf,
    pub program: OsString,
    pub args: Vec<OsString>,
    pub cwd: PathBuf,
    pub env: BTreeMap<String, String>,
    pub max_runtime: Duration,
    pub idle_timeout: Option<Duration>,
    pub initial_metadata: BTreeMap<String, Value>,
    pub line_filter: CoderLineFilter,
    pub post_exit: AgyQaPostExitFn,
    pub attempt_label: Option<String>,
    pub fallback_candidates: Vec<FallbackCommandCandidate>,
    pub retry_on_failure: Option<RetryOnFailurePredicate>,
    pub attempt_outcome_hook: Option<CoderAttemptOutcomeHook>,
}

/// Decoupled spawner port bridging [`AgyLiveQaAdapter`] to `UnixProcessSupervisor` (`DD-62-1`).
#[async_trait]
pub trait AgyQaProcessSpawner: Send + Sync {
    async fn spawn_qa_process(&self, req: AgyQaSpawnRequest) -> SplitFlowResult<String>;
}

/// Deterministically compile the read-only live application QA prompt for local `Antigravity` (`DD-62-1`).
pub fn compile_qa_playbook_prompt(
    spec: &AgyQaSpec,
    screenshots_dir: &Path,
    report_path: &Path,
) -> String {
    let mut out = String::new();
    out.push_str("[SPLITFLOW LIVE APPLICATION QA PLAYBOOK — READ-ONLY SOURCE MODE]\n");
    out.push_str(&format!("REPO: {}\n", spec.worktree.repo_name));
    out.push_str(&format!("ISSUE_SLOT: #{}\n", spec.worktree.issue_number));
    out.push_str(&format!("BRANCH: {}\n", spec.worktree.branch_name));
    out.push_str(&format!(
        "SCREENSHOT_DIR: {}\n",
        screenshots_dir.display()
    ));
    out.push_str(&format!("REPORT_JSON_PATH: {}\n\n", report_path.display()));

    out.push_str(
        "HARD RULES:\n\
         1. READ-ONLY REPOSITORY SOURCE: Do NOT edit, commit, or delete any tracked or untracked source files in the repository \
            (normal build caches under target/, node_modules/, dist/, build/, out/, .vite/ are allowed). \
            Any modification to repository source files will fail the Post-Run Read-Only Boundary Guard.\n\
         2. REAL FOREGROUND APP LAUNCH: Build/launch the real application on this Mac (for Tauri 2 desktop apps, launch the real \
            native desktop binary/window rather than a headless browser substitute unless explicitly instructed), execute the playbook \
            checks, capture PNG screenshots into SCREENSHOT_DIR (e.g. `/usr/sbin/screencapture -x <SCREENSHOT_DIR>/01-step.png`), \
            and stop any background app/dev-server processes you spawned before exiting.\n\
         3. STRUCTURED JSON REPORT: Before exiting, write a UTF-8 JSON file to REPORT_JSON_PATH with exact top-level fields:\n\
            {\"verdict\":\"passed\"|\"failed\",\"summary\":\"...\",\"findings\":[{\"severity\":\"high\"|\"medium\"|\"low\"|\"info\",\"title\":\"...\",\"detail\":\"...\",\"file_or_component\":\"...\"}],\"ui_exceptions\":[],\"console_errors\":[],\"screenshot_paths\":[\"screenshots/01-step.png\"]}\n\n",
    );

    out.push_str("TEST_PLAYBOOK:\n");
    out.push_str(spec.test_playbook.trim());
    out.push('\n');
    out
}

fn build_agy_qa_argv(
    agy_bin: &Path,
    compiled_prompt: &str,
    job_dir: &Path,
    model: Option<&str>,
) -> (OsString, Vec<OsString>) {
    let mut args: Vec<OsString> = vec![
        OsString::from("-p"),
        OsString::from(compiled_prompt),
        OsString::from("--output-format"),
        OsString::from("stream-json"),
        OsString::from("--dangerously-skip-permissions"),
        OsString::from("--disable-slash-commands"),
        OsString::from("--add-dir"),
        job_dir.as_os_str().to_os_string(),
    ];
    if let Some(m) = model {
        args.push(OsString::from("--model"));
        args.push(OsString::from(m));
    }
    (agy_bin.as_os_str().to_os_string(), args)
}

fn generate_qa_job_id() -> String {
    let ms = Utc::now().timestamp_millis();
    let simple = Uuid::new_v4().simple().to_string();
    format!("qa-{ms}-{}", &simple[..12])
}

/// First-class local `Antigravity (agy)` live application QA runner (`DD-62-1`).
pub struct AgyLiveQaAdapter<S: AgyQaProcessSpawner> {
    config: AgyQaConfig,
    spawner: S,
    desktop_probe: Arc<dyn QaDesktopProbe>,
}

impl<S: AgyQaProcessSpawner> AgyLiveQaAdapter<S> {
    pub fn new(config: AgyQaConfig, spawner: S) -> Self {
        Self {
            config,
            spawner,
            desktop_probe: Arc::new(SystemMacOsQaDesktopProbe),
        }
    }

    pub fn with_desktop_probe(
        config: AgyQaConfig,
        spawner: S,
        desktop_probe: Arc<dyn QaDesktopProbe>,
    ) -> Self {
        Self {
            config,
            spawner,
            desktop_probe,
        }
    }

    pub fn config(&self) -> &AgyQaConfig {
        &self.config
    }

    pub fn spawner(&self) -> &S {
        &self.spawner
    }

    pub async fn dispatch_qa(&self, spec: AgyQaSpec) -> SplitFlowResult<String> {
        let trimmed_pb = spec.test_playbook.trim();
        if trimmed_pb.is_empty() || trimmed_pb.contains('\0') {
            return Err(SplitFlowError::ContractViolation(
                "test_playbook must be non-empty and free of NUL bytes".into(),
            ));
        }
        if spec.timeout_seconds < 1 || spec.timeout_seconds > MAX_RUNTIME_SECONDS {
            return Err(SplitFlowError::ContractViolation(format!(
                "timeout_seconds must be within 1..={MAX_RUNTIME_SECONDS}, got {}",
                spec.timeout_seconds
            )));
        }
        if let Some(ref model) = spec.model_hint {
            validate_hint_token(model, "model_hint")?;
        }

        if self.config.require_unlocked_desktop {
            let status = self.desktop_probe.inspect_desktop().await?;
            if !status.has_active_gui_console || status.screen_locked {
                return Err(SplitFlowError::Verifier(
                    "macOS desktop session is locked or has no active GUI console; unlock Mac screen before running live foreground Antigravity QA".into(),
                ));
            }
        }

        let canonical_worktree = verify_isolated_worktree(&spec.worktree.worktree_path).await?;

        let job_id = generate_qa_job_id();
        let job_dir = self.config.qa_state_dir.join(&job_id);
        let screenshots_dir = job_dir.join("screenshots");
        let report_path = job_dir.join(QA_REPORT_FILENAME);

        let mut env = BTreeMap::new();
        env.insert("GIT_TERMINAL_PROMPT".into(), "0".into());
        env.insert("CI".into(), "false".into());
        env.insert(
            "SPLITFLOW_QA_JOB_DIR".into(),
            job_dir.to_string_lossy().into_owned(),
        );
        env.insert(
            "SPLITFLOW_QA_SCREENSHOT_DIR".into(),
            screenshots_dir.to_string_lossy().into_owned(),
        );
        env.insert(
            "SPLITFLOW_QA_REPORT_PATH".into(),
            report_path.to_string_lossy().into_owned(),
        );

        let ledger = self.config.cooldown_ledger_path.as_ref().map(|p| {
            ModelCooldownLedger::new(
                p.clone(),
                self.config.model_cooldown_base_secs,
                DEFAULT_MODEL_COOLDOWN_MAX_SECS,
            )
        });
        let now_secs = ModelCooldownLedger::now_epoch_secs();
        let active_cooldowns = ledger
            .as_ref()
            .map(|l| l.active_cooldowns(now_secs))
            .unwrap_or_default();

        let usage_exhausted_groups = if self.config.agy_usage_preflight
            && should_run_usage_preflight(
                spec.model_hint.as_deref(),
                &self.config.agy_model_chain,
                &active_cooldowns,
            ) {
            let resets = probe_agy_usage_group_resets(
                &self.config.agy_bin,
                &canonical_worktree,
                &env,
                self.config.usage_preflight_timeout,
            )
            .await;
            if let Some(ref l) = ledger {
                for (grp, maybe_until) in &resets {
                    let rem = maybe_until.and_then(|u| u.checked_sub(now_secs));
                    l.record_exhaustion(grp, rem, now_secs, "usage_preflight_exhausted");
                }
            }
            resets.into_keys().collect::<BTreeSet<_>>()
        } else {
            BTreeSet::new()
        };

        let plan = resolve_agy_candidates_with_cooldown(
            spec.model_hint.as_deref(),
            &self.config.agy_model_chain,
            &active_cooldowns,
            &usage_exhausted_groups,
        );

        let baseline = WorktreeBaseline::capture(&canonical_worktree).await?;
        let compiled_prompt = compile_qa_playbook_prompt(&spec, &screenshots_dir, &report_path);

        let primary_model = plan.candidates.first().cloned().flatten();
        let (program, args) = build_agy_qa_argv(
            &self.config.agy_bin,
            &compiled_prompt,
            &job_dir,
            primary_model.as_deref(),
        );

        let mut fallback_candidates = Vec::new();
        for cand_model in plan.candidates.iter().skip(1) {
            let (c_prog, c_args) = build_agy_qa_argv(
                &self.config.agy_bin,
                &compiled_prompt,
                &job_dir,
                cand_model.as_deref(),
            );
            fallback_candidates.push(FallbackCommandCandidate {
                label: cand_model.clone().unwrap_or_else(|| "default".to_owned()),
                program: c_prog,
                args: c_args,
            });
        }

        let retry_on_failure: Option<RetryOnFailurePredicate> =
            Some(Arc::new(|_code, lines: &[String]| {
                is_quota_exhausted_output(lines)
            }));

        let attempt_outcome_hook: Option<CoderAttemptOutcomeHook> = ledger.map(|l| {
            Arc::new(
                move |label: &str,
                      exit_code: Option<i32>,
                      lines: &[String],
                      is_quota: bool| {
                    if is_quota {
                        let now = ModelCooldownLedger::now_epoch_secs();
                        let reset_dur = parse_quota_reset_duration_secs(lines);
                        l.record_exhaustion(label, reset_dur, now, "quota_exhausted");
                    } else if exit_code == Some(0) {
                        l.record_success(label);
                    }
                },
            ) as CoderAttemptOutcomeHook
        });

        let mut initial_metadata = BTreeMap::new();
        initial_metadata.insert("repo_name".into(), json!(spec.worktree.repo_name));
        initial_metadata.insert("issue_number".into(), json!(spec.worktree.issue_number));
        initial_metadata.insert("branch_name".into(), json!(spec.worktree.branch_name));
        initial_metadata.insert("verifier".into(), json!(QA_VERIFIER_NAME));
        if let Some(ref selected) = primary_model {
            initial_metadata.insert("selected_model".into(), json!(selected));
            initial_metadata.insert("attempted_models".into(), json!([selected]));
        }
        let effective_chain: Vec<String> = plan.candidates.iter().flatten().cloned().collect();
        if !effective_chain.is_empty() {
            initial_metadata.insert("model_chain".into(), json!(effective_chain));
        }
        if !plan.cooldown_skipped.is_empty() {
            initial_metadata.insert(
                "cooldown_skipped_models".into(),
                json!(plan.cooldown_skipped),
            );
        }
        if !plan.preflight_skipped.is_empty() {
            initial_metadata.insert(
                "quota_preflight_skipped".into(),
                json!(plan.preflight_skipped),
            );
        }
        if plan.fail_open_earliest {
            initial_metadata.insert("cooldown_fail_open".into(), json!(true));
        }

        let audit_worktree = canonical_worktree.clone();
        let post_job_dir = job_dir.clone();
        let post_exit: AgyQaPostExitFn = Box::new(move |_exit_code: Option<i32>| {
            Box::pin(async move {
                harvest_qa_post_exit(&audit_worktree, &baseline, &post_job_dir).await
            })
        });

        self.spawner
            .spawn_qa_process(AgyQaSpawnRequest {
                job_id,
                screenshots_dir,
                program,
                args,
                cwd: canonical_worktree,
                env,
                max_runtime: Duration::from_secs(spec.timeout_seconds),
                idle_timeout: self.config.idle_timeout,
                initial_metadata,
                line_filter: Arc::new(condense_coder_output_line),
                post_exit,
                attempt_label: primary_model,
                fallback_candidates,
                retry_on_failure,
                attempt_outcome_hook,
            })
            .await
    }
}

async fn harvest_qa_post_exit(
    canonical_worktree: &Path,
    baseline: &WorktreeBaseline,
    job_dir: &Path,
) -> AgyQaPostExitOutcome {
    let mut outcome = AgyQaPostExitOutcome::default();

    // 1. Strict read-only source purity audit (`allowed_paths = &[]`).
    let diff_audit = audit_post_run_changes(canonical_worktree, baseline, &[]).await;
    outcome.modified_files = diff_audit.modified_files;
    if !diff_audit.passed {
        outcome.override_failed = true;
        outcome.failure_reason = Some(format!(
            "QA job violated read-only repository guard: {}",
            diff_audit.violations.join("; ")
        ));
        outcome
            .extra_metadata
            .insert("boundary_violations".into(), json!(diff_audit.violations));
    }

    let Ok(canonical_job_dir) = fs::canonicalize(job_dir) else {
        return outcome;
    };

    let mut seen_shots = BTreeSet::new();
    let mut validated_shots = Vec::new();

    // 2. Parse optional `<job_dir>/qa-report.json`.
    let report_path = canonical_job_dir.join(QA_REPORT_FILENAME);
    match fs::symlink_metadata(&report_path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.is_file() {
                outcome.override_failed = true;
                outcome.failure_reason =
                    Some("qa-report.json must be a regular non-symlink file".into());
            } else if meta.len() > MAX_QA_REPORT_BYTES {
                outcome.override_failed = true;
                outcome.failure_reason = Some("qa-report.json exceeds 2 MiB cap".into());
            } else if let Ok(bytes) = fs::read(&report_path) {
                match serde_json::from_slice::<AgyQaReport>(&bytes) {
                    Ok(report) => {
                        let verdict_lower = report.verdict.trim().to_ascii_lowercase();
                        outcome
                            .extra_metadata
                            .insert("qa_report_present".into(), json!(true));
                        outcome
                            .extra_metadata
                            .insert("qa_verdict".into(), json!(verdict_lower));
                        outcome
                            .extra_metadata
                            .insert("qa_summary".into(), json!(report.summary));
                        if let Ok(findings_val) = serde_json::to_value(&report.findings) {
                            outcome
                                .extra_metadata
                                .insert("qa_findings".into(), findings_val);
                        }
                        outcome.uncaught_exceptions = report.ui_exceptions;
                        outcome.console_errors = report.console_errors;

                        for raw_shot in &report.screenshot_paths {
                            if let Some(valid) =
                                validate_qa_screenshot(&canonical_job_dir, raw_shot)
                            {
                                if seen_shots.insert(valid.clone()) {
                                    validated_shots.push(valid);
                                }
                            }
                        }

                        if verdict_lower != "passed"
                            || !outcome.uncaught_exceptions.is_empty()
                            || !outcome.console_errors.is_empty()
                        {
                            outcome.override_failed = true;
                            if outcome.failure_reason.is_none() {
                                outcome.failure_reason = Some(format!(
                                    "QA report verdict='{}' (ui_exceptions={}, console_errors={})",
                                    verdict_lower,
                                    outcome.uncaught_exceptions.len(),
                                    outcome.console_errors.len()
                                ));
                            }
                        }
                    }
                    Err(err) => {
                        outcome.override_failed = true;
                        if outcome.failure_reason.is_none() {
                            outcome.failure_reason =
                                Some(format!("malformed qa-report.json: {err}"));
                        }
                    }
                }
            }
        }
        Err(_) => {
            outcome
                .extra_metadata
                .insert("qa_report_present".into(), json!(false));
            outcome.override_failed = true;
            if outcome.failure_reason.is_none() {
                outcome.failure_reason =
                    Some("missing required qa-report.json after agy QA run".into());
            }
        }
    }

    // 3. Auto-discover any valid PNG screenshots in `<job_dir>/screenshots/*.png`.
    let shots_dir = canonical_job_dir.join("screenshots");
    if let Ok(smeta) = fs::symlink_metadata(&shots_dir) {
        if !smeta.file_type().is_symlink() && smeta.is_dir() {
            if let Ok(entries) = fs::read_dir(&shots_dir) {
                let mut candidates: Vec<PathBuf> = entries
                    .flatten()
                    .map(|e| e.path())
                    .filter(|p| {
                        p.extension()
                            .and_then(|ext| ext.to_str())
                            .is_some_and(|ext| ext.eq_ignore_ascii_case("png"))
                    })
                    .collect();
                candidates.sort();
                for cand in candidates {
                    if validated_shots.len() >= MAX_DISCOVERED_SCREENSHOTS {
                        break;
                    }
                    let s = cand.to_string_lossy().into_owned();
                    if let Some(valid) = validate_qa_screenshot(&canonical_job_dir, &s) {
                        if seen_shots.insert(valid.clone()) {
                            validated_shots.push(valid);
                        }
                    }
                }
            }
        }
    }

    outcome.screenshot_paths = validated_shots;
    outcome
}

fn validate_qa_screenshot(canonical_job_dir: &Path, raw_path: &str) -> Option<String> {
    let trimmed = raw_path.trim();
    if trimmed.is_empty() || trimmed.contains('\0') {
        return None;
    }
    let allowed_shots_dir = fs::canonicalize(canonical_job_dir.join("screenshots")).ok()?;
    let p = Path::new(trimmed);
    let candidate = if p.is_absolute() {
        p.to_path_buf()
    } else if p.components().count() == 1 {
        allowed_shots_dir.join(p)
    } else {
        canonical_job_dir.join(p)
    };
    let meta = fs::symlink_metadata(&candidate).ok()?;
    if meta.file_type().is_symlink()
        || !meta.is_file()
        || meta.len() < PNG_SIGNATURE.len() as u64
        || meta.len() > MAX_SCREENSHOT_BYTES
    {
        return None;
    }
    let canonical = fs::canonicalize(&candidate).ok()?;
    if !canonical.starts_with(&allowed_shots_dir) {
        return None;
    }
    let mut file = File::open(&canonical).ok()?;
    let mut header = [0u8; 8];
    if file.read_exact(&mut header).is_err() || &header != PNG_SIGNATURE {
        return None;
    }
    Some(canonical.to_string_lossy().into_owned())
}
