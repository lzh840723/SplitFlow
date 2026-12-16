pub mod applescript;
pub mod config;
pub mod preflight;
pub mod report_watcher;
pub mod supervisor;
pub mod verifier;

pub use applescript::{
    build_osascript_invocation, compile_gui_playbook_prompt, OsascriptExecutor,
    OsascriptInvocation, OsascriptOutcome, SystemOsascriptExecutor, APPLE_SCRIPT_DRIVER,
    OSASCRIPT_PROGRAM,
};
pub use config::{
    validate_app_name, validate_gui_playbook_spec, validate_isolated_worktree, validate_job_id,
    validate_optional_report_relpath, MacOsGuiVerifierConfig, DEFAULT_APP_NAME,
    DEFAULT_OSASCRIPT_TIMEOUT_SECS, DEFAULT_REPORT_POLL_INTERVAL_MS,
};
pub use preflight::{
    parse_ioreg_screen_locked, run_preflight_gates, DesktopSessionProbe, DesktopSessionStatus,
    SystemMacOsDesktopProbe,
};
pub use report_watcher::{
    watch_for_report, GuiVerdict, GuiVerificationReport, ReportWatchOutcome, MAX_REPORT_BYTES,
    PNG_SIGNATURE, REPORT_FILENAME,
};
pub use supervisor::{
    is_terminal, now_rfc3339_ms, ActiveGuiSlot, ActiveGuiSlotGuard, DiskFingerprint, GuiJobLayout,
    GuiJobSupervisor, PreEntryFingerprint, WorktreePuritySnapshot, EXEMPT_IGNORED_BUILD_DIRS,
    MAX_LOG_TAIL_LINES, OUTPUT_LOG_FILENAME, SNAPSHOT_FILENAME,
};
pub use verifier::{MacOsGeminiGuiVerifier, CHANNEL_NAME, VERIFIER_NAME};

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::process::Command as StdCommand;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    use async_trait::async_trait;
    use serde_json::json;
    use splitflow_core::{
        AppRuntimeKind, GuiPlaybookSpec, IntegrationProbeSpec, JobSnapshot, JobStatus,
        JobSupervisor, LocalVerifierAdapter, SplitFlowError, SplitFlowResult, WorktreeContext,
    };
    use tempfile::TempDir;
    use tokio::sync::{watch, Notify};

    use super::*;

    struct StaticProbe {
        status: DesktopSessionStatus,
    }

    #[async_trait]
    impl DesktopSessionProbe for StaticProbe {
        async fn inspect_desktop(&self, _app_name: &str) -> SplitFlowResult<DesktopSessionStatus> {
            Ok(self.status.clone())
        }
    }

    fn healthy_probe() -> StaticProbe {
        StaticProbe {
            status: DesktopSessionStatus {
                is_macos: true,
                has_active_gui_console: true,
                screen_locked: false,
                app_installed: true,
            },
        }
    }

    struct RecordingExecutor {
        calls: Arc<AtomicUsize>,
        recorded: Arc<Mutex<Vec<OsascriptInvocation>>>,
        outcome: OsascriptOutcome,
    }

    impl RecordingExecutor {
        fn ok_zero() -> Self {
            Self {
                calls: Arc::new(AtomicUsize::new(0)),
                recorded: Arc::new(Mutex::new(Vec::new())),
                outcome: OsascriptOutcome::Completed {
                    exit_code: Some(0),
                    stdout: String::new(),
                    stderr: String::new(),
                },
            }
        }

        fn with_outcome(outcome: OsascriptOutcome) -> Self {
            Self {
                calls: Arc::new(AtomicUsize::new(0)),
                recorded: Arc::new(Mutex::new(Vec::new())),
                outcome,
            }
        }
    }

    #[async_trait]
    impl OsascriptExecutor for RecordingExecutor {
        async fn execute(
            &self,
            invocation: OsascriptInvocation,
            _cancel_rx: watch::Receiver<bool>,
        ) -> SplitFlowResult<OsascriptOutcome> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            self.recorded.lock().unwrap().push(invocation);
            Ok(self.outcome.clone())
        }
    }

    struct BlockingExecutor {
        started: Arc<Notify>,
        terminated: Arc<AtomicBool>,
        recorded_timeouts: Arc<Mutex<Vec<Duration>>>,
        terminate_delay: Duration,
    }

    impl BlockingExecutor {
        fn new(terminate_delay: Duration) -> Self {
            Self {
                started: Arc::new(Notify::new()),
                terminated: Arc::new(AtomicBool::new(false)),
                recorded_timeouts: Arc::new(Mutex::new(Vec::new())),
                terminate_delay,
            }
        }
    }

    #[async_trait]
    impl OsascriptExecutor for BlockingExecutor {
        async fn execute(
            &self,
            invocation: OsascriptInvocation,
            mut cancel_rx: watch::Receiver<bool>,
        ) -> SplitFlowResult<OsascriptOutcome> {
            self.recorded_timeouts
                .lock()
                .unwrap()
                .push(invocation.timeout);
            self.started.notify_waiters();

            let sleep = tokio::time::sleep(invocation.timeout);
            tokio::pin!(sleep);

            let outcome = tokio::select! {
                biased;
                _ = crate::applescript::wait_for_cancel(&mut cancel_rx) => {
                    if !self.terminate_delay.is_zero() {
                        tokio::time::sleep(self.terminate_delay).await;
                    }
                    OsascriptOutcome::Cancelled
                }
                _ = &mut sleep => OsascriptOutcome::TimedOut,
            };

            self.terminated.store(true, Ordering::SeqCst);
            Ok(outcome)
        }
    }

    struct TestGitWorktree {
        _root: TempDir,
        primary_path: PathBuf,
        worktree_path: PathBuf,
        head_sha: String,
    }

    impl TestGitWorktree {
        fn create() -> Self {
            let root = tempfile::tempdir().expect("create tempdir");
            let primary_path = root.path().join("primary");
            let worktree_path = root.path().join("wt-15");
            fs::create_dir_all(&primary_path).expect("create primary dir");

            run_git(&primary_path, &["init", "-b", "main"]);
            run_git(&primary_path, &["config", "user.email", "test@splitflow.local"]);
            run_git(&primary_path, &["config", "user.name", "SplitFlow Test"]);
            fs::write(primary_path.join("README.md"), "# test\n").expect("write readme");
            run_git(&primary_path, &["add", "README.md"]);
            run_git(&primary_path, &["commit", "-m", "init"]);

            let head_sha = run_git_stdout(&primary_path, &["rev-parse", "HEAD"]);
            run_git(
                &primary_path,
                &[
                    "worktree",
                    "add",
                    "-b",
                    "feat/15-test",
                    worktree_path.to_str().unwrap(),
                    "HEAD",
                ],
            );

            let primary_path = fs::canonicalize(primary_path).unwrap();
            let worktree_path = fs::canonicalize(worktree_path).unwrap();
            Self {
                _root: root,
                primary_path,
                worktree_path,
                head_sha,
            }
        }

        fn context(&self) -> WorktreeContext {
            WorktreeContext {
                repo_name: "SplitFlow".into(),
                issue_number: 15,
                branch_name: "feat/15-test".into(),
                worktree_path: self.worktree_path.clone(),
                base_commit: self.head_sha.clone(),
                head_commit: self.head_sha.clone(),
            }
        }
    }

    fn run_git(dir: &Path, args: &[&str]) {
        let out = StdCommand::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .output()
            .expect("run git");
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
    }

    fn run_git_stdout(dir: &Path, args: &[&str]) -> String {
        let out = StdCommand::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .output()
            .expect("run git");
        assert!(out.status.success());
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    fn valid_spec(wt: &TestGitWorktree) -> GuiPlaybookSpec {
        GuiPlaybookSpec {
            worktree: wt.context(),
            test_playbook: "Open home page and verify main button renders cleanly.".into(),
            report_relpath: ".splitflow/gui-report-issue-15.json".into(),
            timeout_seconds: 10,
        }
    }

    fn test_config(state_dir: &Path, enabled: bool) -> MacOsGuiVerifierConfig {
        MacOsGuiVerifierConfig::with_state_dir(state_dir.to_path_buf(), enabled)
            .unwrap()
            .with_report_poll_interval(Duration::from_millis(25))
            .unwrap()
    }

    async fn poll_until_terminal(
        supervisor: &dyn JobSupervisor,
        job_id: &str,
        max_wait: Duration,
    ) -> JobSnapshot {
        let start = Instant::now();
        loop {
            let snap = supervisor.poll(job_id, 200).await.expect("poll job");
            if is_terminal(snap.status) {
                return snap;
            }
            assert!(
                start.elapsed() < max_wait,
                "timed out waiting for job '{job_id}' to reach terminal state (last: {:?})",
                snap.status
            );
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    }

    fn write_minimal_png(path: &Path) {
        let mut bytes = PNG_SIGNATURE.to_vec();
        bytes.extend_from_slice(&[0, 0, 0, 0, b'I', b'E', b'N', b'D']);
        fs::write(path, bytes).expect("write png");
    }

    fn write_report_atomic(job_dir: &Path, payload: &str) {
        let tmp = job_dir.join("it-report.json.tmp");
        let dst = job_dir.join(REPORT_FILENAME);
        fs::write(&tmp, payload).expect("write tmp report");
        fs::rename(&tmp, &dst).expect("rename report");
    }

    /// `TC-01`: Preflight Gates (Disabled, Non-macOS, Locked Screen, Missing App & Track A `Unsupported`).
    #[tokio::test]
    async fn tc_01_preflight_gates_and_track_a_unsupported() {
        let wt = TestGitWorktree::create();
        let state_dir = tempfile::tempdir().unwrap();

        let executor = RecordingExecutor::ok_zero();
        let calls = Arc::clone(&executor.calls);
        let verifier = MacOsGeminiGuiVerifier::with_adapters(
            test_config(state_dir.path(), true),
            healthy_probe(),
            executor,
        );

        assert_eq!(verifier.verifier_name(), "macos_gemini_gui");
        let probe_err = verifier
            .dispatch_probe(IntegrationProbeSpec {
                worktree: wt.context(),
                runtime_kind: AppRuntimeKind::Web,
                start_command: None,
                target_url_or_entry: Some("http://127.0.0.1:3000".into()),
                routes_or_scenarios: vec![],
                steps: vec![],
                headless: None,
                instances: None,
                capture_screenshots: false,
                fail_on_console_error: true,
                timeout_seconds: 10,
            })
            .await
            .unwrap_err();
        assert!(matches!(probe_err, SplitFlowError::Unsupported(_)));

        let failure_cases = [
            (
                false,
                DesktopSessionStatus {
                    is_macos: true,
                    has_active_gui_console: true,
                    screen_locked: false,
                    app_installed: true,
                },
            ),
            (
                true,
                DesktopSessionStatus {
                    is_macos: false,
                    has_active_gui_console: true,
                    screen_locked: false,
                    app_installed: true,
                },
            ),
            (
                true,
                DesktopSessionStatus {
                    is_macos: true,
                    has_active_gui_console: true,
                    screen_locked: true,
                    app_installed: true,
                },
            ),
            (
                true,
                DesktopSessionStatus {
                    is_macos: true,
                    has_active_gui_console: false,
                    screen_locked: false,
                    app_installed: true,
                },
            ),
            (
                true,
                DesktopSessionStatus {
                    is_macos: true,
                    has_active_gui_console: true,
                    screen_locked: false,
                    app_installed: false,
                },
            ),
        ];

        for (enabled, status) in failure_cases {
            let sub_state = tempfile::tempdir().unwrap();
            let exec = RecordingExecutor::ok_zero();
            let exec_calls = Arc::clone(&exec.calls);
            let v = MacOsGeminiGuiVerifier::with_adapters(
                test_config(sub_state.path(), enabled),
                StaticProbe { status },
                exec,
            );

            let err = v
                .dispatch_gui_playbook(valid_spec(&wt))
                .await
                .expect_err("preflight must fail");
            match err {
                SplitFlowError::Verifier(msg) => {
                    assert!(
                        msg.contains("run_integration_probe"),
                        "error must guide fallback to Track A run_integration_probe, got: {msg}"
                    );
                }
                other => panic!("expected SplitFlowError::Verifier, got {other:?}"),
            }
            assert_eq!(exec_calls.load(Ordering::SeqCst), 0);
            assert_eq!(fs::read_dir(sub_state.path()).unwrap().count(), 0);
        }

        assert_eq!(calls.load(Ordering::SeqCst), 0);
    }

    /// `TC-02`: Worktree Confinement, `app_name` Hygiene & Concurrent GUI Session Lockout.
    #[tokio::test]
    async fn tc_02_worktree_confinement_app_name_hygiene_and_concurrent_gui_lockout() {
        let wt = TestGitWorktree::create();
        let state_dir = tempfile::tempdir().unwrap();

        // Malformed app_name rejected at config construction.
        let bad_app = MacOsGuiVerifierConfig::new(true, "../Evil", state_dir.path().to_path_buf());
        assert!(matches!(bad_app, Err(SplitFlowError::ContractViolation(_))));

        let verifier = MacOsGeminiGuiVerifier::with_adapters(
            test_config(state_dir.path(), true),
            healthy_probe(),
            RecordingExecutor::ok_zero(),
        );

        // 1a. Primary Git repo rejected.
        let mut primary_spec = valid_spec(&wt);
        primary_spec.worktree.worktree_path = wt.primary_path.clone();
        assert!(matches!(
            verifier.dispatch_gui_playbook(primary_spec).await,
            Err(SplitFlowError::ContractViolation(_))
        ));

        // 1b. $HOME rejected.
        if let Ok(home) = std::env::var("HOME") {
            let mut home_spec = valid_spec(&wt);
            home_spec.worktree.worktree_path = PathBuf::from(home);
            assert!(matches!(
                verifier.dispatch_gui_playbook(home_spec).await,
                Err(SplitFlowError::ContractViolation(_))
            ));
        }

        // 1c. Empty and NUL playbook rejected.
        let mut empty_pb = valid_spec(&wt);
        empty_pb.test_playbook = "   ".into();
        assert!(matches!(
            verifier.dispatch_gui_playbook(empty_pb).await,
            Err(SplitFlowError::ContractViolation(_))
        ));
        let mut nul_pb = valid_spec(&wt);
        nul_pb.test_playbook = "step 1\0step 2".into();
        assert!(matches!(
            verifier.dispatch_gui_playbook(nul_pb).await,
            Err(SplitFlowError::ContractViolation(_))
        ));

        // 1d. Traversal report_relpath rejected.
        let mut evil_rel = valid_spec(&wt);
        evil_rel.report_relpath = "../evil.json".into();
        assert!(matches!(
            verifier.dispatch_gui_playbook(evil_rel).await,
            Err(SplitFlowError::ContractViolation(_))
        ));

        // 2. Concurrent GUI session lockout, then release after completion.
        let job1 = verifier
            .dispatch_gui_playbook(valid_spec(&wt))
            .await
            .expect("first job should dispatch");
        assert!(verifier.is_gui_slot_occupied());

        let second_err = verifier
            .dispatch_gui_playbook(valid_spec(&wt))
            .await
            .expect_err("second concurrent GUI job must fail closed");
        assert!(matches!(second_err, SplitFlowError::Verifier(_)));

        // Finish job1 by writing a valid report.
        let job1_dir = verifier.supervisor().job_dir(&job1).unwrap();
        write_report_atomic(
            &job1_dir,
            &json!({
                "verdict": "passed",
                "summary": "job1 ok",
                "ui_exceptions": [],
                "console_errors": [],
                "screenshot_paths": []
            })
            .to_string(),
        );
        let snap1 = poll_until_terminal(&verifier, &job1, Duration::from_secs(5)).await;
        assert_eq!(snap1.status, JobStatus::Succeeded);
        assert!(!verifier.is_gui_slot_occupied());

        // Subsequent dispatch succeeds once slot is released.
        let job2 = verifier
            .dispatch_gui_playbook(valid_spec(&wt))
            .await
            .expect("subsequent job should succeed after release");
        let _ = verifier.stop(&job2, "cleanup").await.unwrap();
        assert!(!verifier.is_gui_slot_occupied());
    }

    /// `TC-03`: Adversarial Playbook Payload (`osascript` Zero-Injection `on run argv` Delivery).
    #[tokio::test]
    async fn tc_03_adversarial_playbook_zero_injection_argv_delivery() {
        let wt = TestGitWorktree::create();
        let state_dir = tempfile::tempdir().unwrap();
        let exec = RecordingExecutor::ok_zero();
        let recorded = Arc::clone(&exec.recorded);

        let verifier = MacOsGeminiGuiVerifier::with_adapters(
            test_config(state_dir.path(), true),
            healthy_probe(),
            exec,
        );

        let adversarial_token = "ADVERSARIAL_UNIQUE_TOKEN_98765";
        let adversarial_playbook = format!(
            "Line 1: \"double\" and 'single' quotes\r\nLine 2: backslash \\\\ and Unicode 日本語🚀\nLine 3: \" & do shell script \"touch /tmp/pwn\" & \" `id` $(whoami) {adversarial_token}"
        );

        let mut spec = valid_spec(&wt);
        spec.test_playbook = adversarial_playbook.clone();

        let job_id = verifier.dispatch_gui_playbook(spec).await.unwrap();
        let job_dir = verifier.supervisor().job_dir(&job_id).unwrap();

        // Wait briefly for executor to be invoked, then finish job.
        for _ in 0..40 {
            if !recorded.lock().unwrap().is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        write_report_atomic(
            &job_dir,
            &json!({
                "verdict": "passed",
                "summary": "adversarial payload delivered safely",
                "ui_exceptions": [],
                "console_errors": [],
                "screenshot_paths": []
            })
            .to_string(),
        );
        let snap = poll_until_terminal(&verifier, &job_id, Duration::from_secs(5)).await;
        assert_eq!(snap.status, JobStatus::Succeeded);

        let calls = recorded.lock().unwrap();
        assert_eq!(calls.len(), 1);
        let inv = &calls[0];
        assert_eq!(inv.program, Path::new("/usr/bin/osascript"));
        assert_eq!(&inv.args[0..4], &["-l", "AppleScript", "-", "Gemini"]);
        assert!(
            inv.args[4].contains(&adversarial_playbook),
            "argv[4] must preserve adversarial playbook verbatim"
        );
        let expected_report = job_dir.join(REPORT_FILENAME);
        assert!(
            inv.args[4].contains(&expected_report.display().to_string()),
            "argv[4] must anchor report output to <state_dir>/<job_id>/it-report.json"
        );
        assert!(
            !inv.script_stdin.contains("do shell script"),
            "APPLE_SCRIPT_DRIVER must never contain 'do shell script'"
        );
        assert!(
            !inv.script_stdin.contains(adversarial_token),
            "APPLE_SCRIPT_DRIVER must never interpolate user playbook"
        );
        assert!(
            !inv.script_stdin.contains("Gemini"),
            "APPLE_SCRIPT_DRIVER must never interpolate app_name"
        );
    }

    /// `TC-04`: Normal E2E — Atomic `it-report.json` Detection, Validated PNG & Pre-Dirty Worktree Preservation.
    #[tokio::test]
    async fn tc_04_atomic_report_detection_validated_png_and_pre_dirty_worktree_preservation() {
        let wt = TestGitWorktree::create();
        let draft_path = wt.worktree_path.join("draft.txt");
        fs::write(&draft_path, "v1").unwrap();

        let state_dir = tempfile::tempdir().unwrap();
        let verifier = MacOsGeminiGuiVerifier::with_adapters(
            test_config(state_dir.path(), true),
            healthy_probe(),
            RecordingExecutor::ok_zero(),
        );

        let job_id = verifier
            .dispatch_gui_playbook(valid_spec(&wt))
            .await
            .expect("dispatch_gui_playbook should return job_id immediately");

        let job_dir = verifier.supervisor().job_dir(&job_id).unwrap();
        let shot_path = job_dir.join("screenshots").join("home.png");
        let job_dir_bg = job_dir.clone();
        let shot_path_bg = shot_path.clone();

        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(60)).await;
            write_minimal_png(&shot_path_bg);
            write_report_atomic(
                &job_dir_bg,
                &json!({
                    "verdict": "passed",
                    "summary": "All UI assertions passed cleanly",
                    "ui_exceptions": [],
                    "console_errors": [],
                    "screenshot_paths": ["screenshots/home.png"]
                })
                .to_string(),
            );
        });

        let snap = poll_until_terminal(&verifier, &job_id, Duration::from_secs(5)).await;
        assert_eq!(snap.status, JobStatus::Succeeded);
        let canonical_shot = fs::canonicalize(&shot_path).unwrap();
        assert_eq!(
            snap.screenshot_paths,
            vec![canonical_shot.to_string_lossy().to_string()]
        );
        assert!(snap.uncaught_exceptions.is_empty());
        assert!(snap.console_errors.is_empty());
        assert!(
            snap.log_tail
                .iter()
                .any(|l| l.contains("All UI assertions passed cleanly")),
            "log_tail should include report summary, got: {:?}",
            snap.log_tail
        );
        assert!(!wt.worktree_path.join(".splitflow").exists());
        assert_eq!(fs::read_to_string(&draft_path).unwrap(), "v1");
    }

    /// `TC-05`: Fail-Closed Verdicts, Malformed JSON, Escaping Screenshot & In-Place Pre-Dirty Mutation.
    #[tokio::test]
    async fn tc_05_fail_closed_reports_and_in_place_pre_dirty_worktree_mutation() {
        let wt = TestGitWorktree::create();
        let draft_path = wt.worktree_path.join("draft.txt");
        fs::write(&draft_path, "v1").unwrap();

        let state_dir = tempfile::tempdir().unwrap();
        let verifier = MacOsGeminiGuiVerifier::with_adapters(
            test_config(state_dir.path(), true),
            healthy_probe(),
            RecordingExecutor::ok_zero(),
        );

        // (a) verdict: "failed" with ui_exceptions
        {
            let job_id = verifier.dispatch_gui_playbook(valid_spec(&wt)).await.unwrap();
            let job_dir = verifier.supervisor().job_dir(&job_id).unwrap();
            write_report_atomic(
                &job_dir,
                &json!({
                    "verdict": "failed",
                    "summary": "Modal failed",
                    "ui_exceptions": ["Modal failed to mount"],
                    "console_errors": [],
                    "screenshot_paths": []
                })
                .to_string(),
            );
            let snap = poll_until_terminal(&verifier, &job_id, Duration::from_secs(5)).await;
            assert_eq!(snap.status, JobStatus::Failed);
            assert_eq!(snap.uncaught_exceptions, vec!["Modal failed to mount"]);
        }

        // (b) Contradictory verdict: "passed" with console_errors
        {
            let job_id = verifier.dispatch_gui_playbook(valid_spec(&wt)).await.unwrap();
            let job_dir = verifier.supervisor().job_dir(&job_id).unwrap();
            write_report_atomic(
                &job_dir,
                &json!({
                    "verdict": "passed",
                    "summary": "Looks ok",
                    "ui_exceptions": [],
                    "console_errors": ["Uncaught ReferenceError"],
                    "screenshot_paths": []
                })
                .to_string(),
            );
            let snap = poll_until_terminal(&verifier, &job_id, Duration::from_secs(5)).await;
            assert_eq!(snap.status, JobStatus::Failed);
            assert_eq!(snap.console_errors, vec!["Uncaught ReferenceError"]);
        }

        // (c) Permanently malformed JSON fails promptly (well below timeout_seconds = 10)
        {
            let start = Instant::now();
            let job_id = verifier.dispatch_gui_playbook(valid_spec(&wt)).await.unwrap();
            let job_dir = verifier.supervisor().job_dir(&job_id).unwrap();
            write_report_atomic(&job_dir, "{ broken json");
            let snap = poll_until_terminal(&verifier, &job_id, Duration::from_secs(5)).await;
            assert_eq!(snap.status, JobStatus::Failed);
            assert!(
                start.elapsed() < Duration::from_secs(3),
                "malformed JSON must fail promptly without waiting for timeout_seconds"
            );
        }

        // (d1) Symlink it-report.json rejected
        #[cfg(unix)]
        {
            let job_id = verifier.dispatch_gui_playbook(valid_spec(&wt)).await.unwrap();
            let job_dir = verifier.supervisor().job_dir(&job_id).unwrap();
            let outside = state_dir.path().join("outside-report.json");
            fs::write(
                &outside,
                json!({
                    "verdict": "passed",
                    "summary": "symlinked",
                    "ui_exceptions": [],
                    "console_errors": [],
                    "screenshot_paths": []
                })
                .to_string(),
            )
            .unwrap();
            std::os::unix::fs::symlink(&outside, job_dir.join(REPORT_FILENAME)).unwrap();
            let snap = poll_until_terminal(&verifier, &job_id, Duration::from_secs(5)).await;
            assert_eq!(snap.status, JobStatus::Failed);
        }

        // (d2) Escaping screenshot (/etc/hosts, worktree file, non-PNG) rejected
        for bad_shot in [
            "/etc/hosts".to_string(),
            draft_path.to_string_lossy().to_string(),
            "screenshots/fake.png".to_string(),
        ] {
            let job_id = verifier.dispatch_gui_playbook(valid_spec(&wt)).await.unwrap();
            let job_dir = verifier.supervisor().job_dir(&job_id).unwrap();
            if bad_shot == "screenshots/fake.png" {
                fs::write(job_dir.join("screenshots/fake.png"), b"not a real png").unwrap();
            }
            write_report_atomic(
                &job_dir,
                &json!({
                    "verdict": "passed",
                    "summary": "bad shot",
                    "ui_exceptions": [],
                    "console_errors": [],
                    "screenshot_paths": [bad_shot]
                })
                .to_string(),
            );
            let snap = poll_until_terminal(&verifier, &job_id, Duration::from_secs(5)).await;
            assert_eq!(snap.status, JobStatus::Failed);
            assert!(
                snap.screenshot_paths.is_empty(),
                "escaping/invalid screenshot must never be exposed"
            );
        }

        // (e) In-place mutation of pre-existing untracked draft.txt ("v1" -> "v2")
        {
            let job_id = verifier.dispatch_gui_playbook(valid_spec(&wt)).await.unwrap();
            let job_dir = verifier.supervisor().job_dir(&job_id).unwrap();
            fs::write(&draft_path, "v2").unwrap();
            write_report_atomic(
                &job_dir,
                &json!({
                    "verdict": "passed",
                    "summary": "mutated draft in place",
                    "ui_exceptions": [],
                    "console_errors": [],
                    "screenshot_paths": []
                })
                .to_string(),
            );
            let snap = poll_until_terminal(&verifier, &job_id, Duration::from_secs(5)).await;
            assert_eq!(snap.status, JobStatus::Failed);
            assert_eq!(
                snap.metadata.get("worktree_polluted_files"),
                Some(&json!(["draft.txt"]))
            );
        }
    }

    /// `TC-06`: Timeout & `stop_job` During BOTH Stalled `osascript` Execution AND Report Watching.
    #[tokio::test]
    async fn tc_06_timeout_and_stop_during_osascript_and_report_watching() {
        let wt = TestGitWorktree::create();
        let state_dir = tempfile::tempdir().unwrap();

        // 1. Non-zero osascript exit -> Failed immediately.
        {
            let verifier = MacOsGeminiGuiVerifier::with_adapters(
                test_config(state_dir.path(), true),
                healthy_probe(),
                RecordingExecutor::with_outcome(OsascriptOutcome::Completed {
                    exit_code: Some(1),
                    stdout: String::new(),
                    stderr: "Not authorized".into(),
                }),
            );
            let job_id = verifier.dispatch_gui_playbook(valid_spec(&wt)).await.unwrap();
            let snap = poll_until_terminal(&verifier, &job_id, Duration::from_secs(5)).await;
            assert_eq!(snap.status, JobStatus::Failed);
            assert_eq!(snap.exit_code, Some(1));
        }

        // 2. Stalled osascript timeout: osascript_timeout=15s, spec.timeout_seconds=1 -> clamped <= 1s, TimedOut.
        {
            let exec = BlockingExecutor::new(Duration::ZERO);
            let recorded_timeouts = Arc::clone(&exec.recorded_timeouts);
            let cfg = test_config(state_dir.path(), true)
                .with_osascript_timeout(Duration::from_secs(15))
                .unwrap();
            let verifier = MacOsGeminiGuiVerifier::with_adapters(cfg, healthy_probe(), exec);

            let mut spec = valid_spec(&wt);
            spec.timeout_seconds = 1;
            let start = Instant::now();
            let job_id = verifier.dispatch_gui_playbook(spec).await.unwrap();
            let snap = poll_until_terminal(&verifier, &job_id, Duration::from_secs(5)).await;
            assert_eq!(snap.status, JobStatus::TimedOut);
            assert!(
                start.elapsed() < Duration::from_secs(4),
                "stalled osascript must respect spec.timeout_seconds=1, not 15s"
            );
            let timeouts = recorded_timeouts.lock().unwrap();
            assert_eq!(timeouts.len(), 1);
            assert!(
                timeouts[0] <= Duration::from_secs(1),
                "invocation.timeout must be clamped to <= 1s, got {:?}",
                timeouts[0]
            );
            assert!(!verifier.is_gui_slot_occupied());
        }

        // 3. Stalled osascript stop_job: executor terminates BEFORE ActiveGuiSlotGuard release.
        {
            let exec = BlockingExecutor::new(Duration::from_millis(80));
            let started = Arc::clone(&exec.started);
            let terminated = Arc::clone(&exec.terminated);
            let verifier = MacOsGeminiGuiVerifier::with_adapters(
                test_config(state_dir.path(), true),
                healthy_probe(),
                exec,
            );

            let mut spec = valid_spec(&wt);
            spec.timeout_seconds = 60;
            let job_id = verifier.dispatch_gui_playbook(spec).await.unwrap();
            started.notified().await;
            assert!(verifier.is_gui_slot_occupied());
            assert!(!terminated.load(Ordering::SeqCst));

            let stopped = verifier.stop(&job_id, "abort_applescript").await.unwrap();
            assert_eq!(stopped.status, JobStatus::Stopped);
            assert!(
                terminated.load(Ordering::SeqCst),
                "executor must have finished terminating before stop returns / slot releases"
            );
            assert!(!verifier.is_gui_slot_occupied());
            assert_eq!(
                stopped.metadata.get("stop_reason"),
                Some(&json!("abort_applescript"))
            );
        }

        // 4. Report-wait timeout -> TimedOut; report-wait stop -> Stopped.
        {
            let verifier = MacOsGeminiGuiVerifier::with_adapters(
                test_config(state_dir.path(), true),
                healthy_probe(),
                RecordingExecutor::ok_zero(),
            );

            let mut spec_timeout = valid_spec(&wt);
            spec_timeout.timeout_seconds = 1;
            let job_to = verifier.dispatch_gui_playbook(spec_timeout).await.unwrap();
            let snap_to = poll_until_terminal(&verifier, &job_to, Duration::from_secs(5)).await;
            assert_eq!(snap_to.status, JobStatus::TimedOut);
            assert!(!verifier.is_gui_slot_occupied());

            let mut spec_stop = valid_spec(&wt);
            spec_stop.timeout_seconds = 30;
            let job_st = verifier.dispatch_gui_playbook(spec_stop).await.unwrap();
            tokio::time::sleep(Duration::from_millis(80)).await;
            let snap_st = verifier.stop(&job_st, "user_cancelled").await.unwrap();
            assert_eq!(snap_st.status, JobStatus::Stopped);
            assert!(!verifier.is_gui_slot_occupied());
        }
    }

    #[test]
    fn ioreg_plist_lock_parser_handles_locked_and_unlocked_states() {
        let locked_cgs = r#"<plist><dict><key>CGSSessionScreenIsLocked</key><true/></dict></plist>"#;
        let locked_io = r#"<plist><dict><key>IOConsoleLocked</key>
            <true/></dict></plist>"#;
        let unlocked = r#"<plist><dict><key>CGSSessionScreenIsLocked</key><false/><key>IOConsoleLocked</key><false/></dict></plist>"#;

        assert!(parse_ioreg_screen_locked(locked_cgs));
        assert!(parse_ioreg_screen_locked(locked_io));
        assert!(!parse_ioreg_screen_locked(unlocked));
    }
}
