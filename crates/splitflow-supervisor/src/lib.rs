//! # splitflow-supervisor
//!
//! Unix process-group (`pgid`) asynchronous job supervisor, streaming log persistence,
//! sliding `idle_timeout` + `max_runtime` dual-layer watchdog, and pluggable completion
//! notification hooks for **SplitFlow**.

pub mod config;
pub mod notify;
pub mod store;
pub mod supervisor;

pub use config::{
    generate_job_id, now_rfc3339_ms, validate_job_id, SupervisorConfig, ValidatedSupervisorConfig,
};
pub use notify::{
    NoopNotificationHook, WebhookNotificationConfig, WebhookNotificationHook, WebhookPayloadFormat,
};
pub use store::{JobStore, MAX_LOG_TAIL_LINES, OUTPUT_LOG_FILENAME, SNAPSHOT_FILENAME};
pub use supervisor::{
    AttemptOutcomeHook, FallbackCommandCandidate, LineTransform, PostExitContext, PostExitHook,
    PostExitOutcome, RetryOnFailurePredicate, SpawnJobRequest, UnixProcessSupervisor,
};

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::ffi::OsString;
    use std::fs;
    use std::os::unix::fs::{symlink, PermissionsExt};
    use std::path::Path;
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    use axum::extract::State;
    use axum::http::{HeaderMap, StatusCode};
    use axum::routing::post;
    use axum::{Json, Router};
    use serde_json::Value;
    use splitflow_core::{JobSnapshot, JobStatus, JobSupervisor, SplitFlowError};
    use tempfile::TempDir;
    use tokio::net::TcpListener;
    use tokio::sync::Mutex;
    use url::Url;

    use super::*;

    fn sh_request(cwd: &Path, script: &str, max_runtime: Duration) -> SpawnJobRequest {
        SpawnJobRequest {
            job_id: None,
            create_subdirs: Vec::new(),
            channel: "test-channel".into(),
            engine: "sh".into(),
            program: OsString::from("/bin/sh"),
            args: vec![OsString::from("-c"), OsString::from(script)],
            cwd: cwd.to_path_buf(),
            env: BTreeMap::new(),
            clear_env: false,
            max_runtime,
            idle_timeout: None,
            first_byte_timeout: None,
            initial_metadata: BTreeMap::new(),
            line_transform: None,
            post_exit_hook: None,
            attempt_label: None,
            fallback_candidates: Vec::new(),
            retry_on_failure: None,
            attempt_outcome_hook: None,
        }
    }

    async fn wait_for_file_nonempty(path: &Path, timeout: Duration) -> String {
        let deadline = Instant::now() + timeout;
        loop {
            if let Ok(content) = fs::read_to_string(path) {
                let trimmed = content.trim().to_string();
                if !trimmed.is_empty() {
                    return trimmed;
                }
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for witness file '{}' to be written",
                path.display()
            );
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
    }

    async fn wait_for_log_contains(log_path: &Path, needle: &str, timeout: Duration) {
        let deadline = Instant::now() + timeout;
        loop {
            if let Ok(content) = fs::read_to_string(log_path) {
                if content.contains(needle) {
                    return;
                }
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for '{}' in '{}'",
                needle,
                log_path.display()
            );
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
    }

    async fn wait_for_terminal(
        supervisor: &UnixProcessSupervisor,
        job_id: &str,
        timeout: Duration,
    ) -> JobSnapshot {
        let deadline = Instant::now() + timeout;
        loop {
            let snap = supervisor
                .poll(job_id, 50)
                .await
                .expect("poll should succeed");
            if matches!(
                snap.status,
                JobStatus::Succeeded | JobStatus::Failed | JobStatus::Stopped | JobStatus::TimedOut
            ) {
                return snap;
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for job '{job_id}' to reach terminal state (last: {:?})",
                snap.status
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// Independent OS kernel probe: returns true if `pid` is absent (`ESRCH`) or dead zombie (`'Z'` / `SZOMB`).
    #[cfg(target_os = "macos")]
    fn is_pid_reaped_or_zombie(pid: i32) -> bool {
        const KINFO_PROC_SIZE: usize = 648;
        const KINFO_PROC_P_STAT_OFFSET: usize = 36;
        const SZOMB: u8 = 5;

        let rc = unsafe { libc::kill(pid, 0) };
        if rc != 0 {
            return std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH);
        }
        let mut mib = [libc::CTL_KERN, libc::KERN_PROC, libc::KERN_PROC_PID, pid];
        let mut buf = [0u8; KINFO_PROC_SIZE];
        let mut size = KINFO_PROC_SIZE;
        let rc = unsafe {
            libc::sysctl(
                mib.as_mut_ptr(),
                mib.len() as libc::c_uint,
                buf.as_mut_ptr().cast(),
                &mut size,
                std::ptr::null_mut(),
                0,
            )
        };
        if rc != 0 || size < KINFO_PROC_SIZE {
            return true;
        }
        buf[KINFO_PROC_P_STAT_OFFSET] == SZOMB
    }

    #[cfg(target_os = "linux")]
    fn is_pid_reaped_or_zombie(pid: i32) -> bool {
        let rc = unsafe { libc::kill(pid, 0) };
        if rc != 0 {
            return std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH);
        }
        let Ok(stat) = fs::read_to_string(format!("/proc/{pid}/stat")) else {
            return true;
        };
        let Some(rparen) = stat.rfind(')') else {
            return false;
        };
        let state = stat
            .get(rparen + 2..)
            .and_then(|s| s.chars().next())
            .unwrap_or('?');
        state == 'Z' || state == 'X'
    }

    /// Subreaper-safe independent oracle (`test-design.md` §1.1):
    /// Verifies BOTH witness FIFO/pipe EOF (kernel `do_exit()` closed all FDs) AND `ESRCH || zombie` within 1s.
    async fn assert_pid_terminated(pid: i32, witness_fifo_reader: Option<tokio::fs::File>) {
        if let Some(mut reader) = witness_fifo_reader {
            use tokio::io::AsyncReadExt;
            let mut sink = Vec::new();
            let eof = tokio::time::timeout(Duration::from_secs(1), reader.read_to_end(&mut sink))
                .await
                .expect("witness pipe did not reach EOF within 1s — process still holds FD open");
            eof.expect("witness pipe read failed");
        }

        let deadline = Instant::now() + Duration::from_secs(1);
        loop {
            if is_pid_reaped_or_zombie(pid) {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "grandchild PID {pid} is still alive (non-zombie) after 1s"
            );
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
    }

    fn create_fifo(path: &Path) {
        let c_path = std::ffi::CString::new(path.to_str().expect("utf-8 fifo path")).unwrap();
        let rc = unsafe { libc::mkfifo(c_path.as_ptr(), 0o600) };
        assert_eq!(
            rc,
            0,
            "mkfifo failed: {}",
            std::io::Error::last_os_error()
        );
    }

    /// `TC-01`: Security / `job_id` traversal, unknown ID, symlink defense, and webhook URL/Debug redaction.
    #[tokio::test]
    async fn tc_01_job_id_traversal_symlink_and_webhook_validation() {
        let temp = TempDir::new().unwrap();
        let supervisor = UnixProcessSupervisor::with_noop_notifier(
            SupervisorConfig::with_state_dir(temp.path().join("state")),
        )
        .unwrap();

        for bad_id in ["", ".", "..", "../escape", "job/../../etc", "job id"] {
            assert!(
                matches!(
                    supervisor.poll(bad_id, 10).await,
                    Err(SplitFlowError::ContractViolation(_))
                ),
                "poll should reject malformed job_id '{bad_id}'"
            );
            assert!(
                matches!(
                    supervisor.stop(bad_id, "test").await,
                    Err(SplitFlowError::ContractViolation(_))
                ),
                "stop should reject malformed job_id '{bad_id}'"
            );
        }

        assert!(matches!(
            supervisor.poll("job-nonexistent-0000", 40).await,
            Err(SplitFlowError::JobNotFound(_))
        ));
        assert!(matches!(
            supervisor.stop("job-nonexistent-0000", "test").await,
            Err(SplitFlowError::JobNotFound(_))
        ));

        let symlink_job = supervisor.state_dir().join("job-symlink-1");
        symlink(Path::new("/tmp"), &symlink_job).unwrap();
        assert!(matches!(
            supervisor.poll("job-symlink-1", 10).await,
            Err(SplitFlowError::ProcessSupervision(_))
        ));

        let bad_http = WebhookNotificationConfig::generic(
            Url::parse("http://example.com/hook?secret=abc").unwrap(),
        );
        assert!(matches!(
            WebhookNotificationHook::new(bad_http),
            Err(SplitFlowError::ContractViolation(_))
        ));

        let mut good_https = WebhookNotificationConfig::generic(
            Url::parse("https://example.com/hook/secret-path?token=xyz").unwrap(),
        );
        good_https.bearer_token = Some("super-secret-bearer-token".into());
        let debug_str = format!("{good_https:?}");
        assert!(!debug_str.contains("super-secret-bearer-token"));
        assert!(!debug_str.contains("secret-path"));
        assert!(!debug_str.contains("token=xyz"));
        assert!(debug_str.contains("[REDACTED]"));
        assert!(WebhookNotificationHook::new(good_https).is_ok());

        let good_loopback =
            WebhookNotificationConfig::generic(Url::parse("http://127.0.0.1:9999/hook").unwrap());
        assert!(WebhookNotificationHook::new(good_loopback).is_ok());

        let secret_hook = WebhookNotificationHook::new(WebhookNotificationConfig {
            endpoint_url: Url::parse("http://127.0.0.1:1/bot123456:TOPSECRET/sendMessage?k=v999")
                .unwrap(),
            format: WebhookPayloadFormat::GenericJson,
            bearer_token: Some("bearer-secret".into()),
            request_timeout: Duration::from_millis(200),
        })
        .unwrap();
        let dummy_snap = JobSnapshot {
            job_id: "job-redact-test".into(),
            channel: "test".into(),
            engine: "sh".into(),
            status: JobStatus::Succeeded,
            started_at: now_rfc3339_ms(),
            finished_at: Some(now_rfc3339_ms()),
            exit_code: Some(0),
            modified_files: Vec::new(),
            screenshot_paths: Vec::new(),
            uncaught_exceptions: Vec::new(),
            console_errors: Vec::new(),
            log_tail: Vec::new(),
            metadata: BTreeMap::new(),
        };
        let err_msg = splitflow_core::NotificationHookAdapter::notify_job_completed(
            &secret_hook,
            &dummy_snap,
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(!err_msg.contains("TOPSECRET"));
        assert!(!err_msg.contains("v999"));
        assert!(!err_msg.contains("bearer-secret"));
        assert!(err_msg.contains("[REDACTED]"));
    }

    /// `TC-02`: Fast non-blocking spawn, `0o700` job_dir, natural-exit detached grandchild sweep, and disk persistence.
    #[tokio::test]
    async fn tc_02_fast_spawn_natural_exit_sweep_and_disk_persistence() {
        let temp = TempDir::new().unwrap();
        let state_dir = temp.path().join("state");
        let work_dir = temp.path().join("work");
        fs::create_dir_all(&work_dir).unwrap();
        let witness_file = temp.path().join("tc02-grandchild.pid");
        let witness_fifo = temp.path().join("tc02-witness.fifo");
        create_fifo(&witness_fifo);

        let supervisor = UnixProcessSupervisor::with_noop_notifier(
            SupervisorConfig::with_state_dir(&state_dir),
        )
        .unwrap();

        let script = format!(
            "sleep 30 >/dev/null 2>&1 3>\"{fifo}\" & gpid=$!; echo $gpid > \"{witness}\"; echo out-1; echo err-1 >&2; sleep 0.1; echo out-2",
            fifo = witness_fifo.display(),
            witness = witness_file.display(),
        );

        let fifo_path_clone = witness_fifo.clone();
        let fifo_open_task =
            tokio::spawn(async move { tokio::fs::File::open(fifo_path_clone).await.unwrap() });

        let start = Instant::now();
        let job_id = supervisor
            .spawn_job(sh_request(&work_dir, &script, Duration::from_secs(10)))
            .await
            .unwrap();
        let elapsed = start.elapsed();
        assert!(
            elapsed < Duration::from_millis(100),
            "spawn_job took {:?} (>= 100ms)",
            elapsed
        );

        let initial_snap = supervisor.poll(&job_id, 10).await.unwrap();
        assert_eq!(initial_snap.status, JobStatus::Running);

        let job_dir = supervisor.state_dir().join(&job_id);
        let mode = fs::metadata(&job_dir).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o700, "job_dir mode must be 0o700");

        let gpid: i32 = wait_for_file_nonempty(&witness_file, Duration::from_secs(2))
            .await
            .parse()
            .unwrap();
        let fifo_reader = fifo_open_task.await.unwrap();

        let terminal = wait_for_terminal(&supervisor, &job_id, Duration::from_secs(5)).await;
        assert_eq!(terminal.status, JobStatus::Succeeded);
        assert_eq!(terminal.exit_code, Some(0));

        assert_pid_terminated(gpid, Some(fifo_reader)).await;

        let polled = supervisor.poll(&job_id, 2).await.unwrap();
        assert_eq!(polled.status, JobStatus::Succeeded);
        assert_eq!(polled.exit_code, Some(0));
        assert_eq!(polled.log_tail.len(), 2);

        let disk_raw = fs::read_to_string(job_dir.join(SNAPSHOT_FILENAME)).unwrap();
        let disk_json: Value = serde_json::from_str(&disk_raw).unwrap();
        assert_eq!(disk_json["status"], "SUCCEEDED");
    }

    /// `TC-03`: `stop_job` multi-level grandchild cascade kill (`STOPPED`, zero surviving grandchildren).
    #[tokio::test]
    async fn tc_03_stop_job_multilevel_grandchild_cascade_kill() {
        let temp = TempDir::new().unwrap();
        let state_dir = temp.path().join("state");
        let work_dir = temp.path().join("work");
        fs::create_dir_all(&work_dir).unwrap();
        let witness_file = temp.path().join("tc03-grandchild.pid");
        let witness_fifo = temp.path().join("tc03-witness.fifo");
        create_fifo(&witness_fifo);

        let supervisor = UnixProcessSupervisor::with_noop_notifier(
            SupervisorConfig::with_state_dir(&state_dir),
        )
        .unwrap();

        let script = format!(
            "sleep 60 3>\"{fifo}\" & gpid=$!; echo $gpid > \"{witness}\"; echo READY; wait",
            fifo = witness_fifo.display(),
            witness = witness_file.display(),
        );

        let fifo_path_clone = witness_fifo.clone();
        let fifo_open_task =
            tokio::spawn(async move { tokio::fs::File::open(fifo_path_clone).await.unwrap() });

        let job_id = supervisor
            .spawn_job(sh_request(&work_dir, &script, Duration::from_secs(30)))
            .await
            .unwrap();

        let log_path = supervisor.state_dir().join(&job_id).join(OUTPUT_LOG_FILENAME);
        wait_for_log_contains(&log_path, "READY", Duration::from_secs(3)).await;
        let gpid: i32 = wait_for_file_nonempty(&witness_file, Duration::from_secs(2))
            .await
            .parse()
            .unwrap();
        let fifo_reader = fifo_open_task.await.unwrap();

        assert!(
            !is_pid_reaped_or_zombie(gpid),
            "grandchild PID {gpid} should be live before stop()"
        );

        let stop_start = Instant::now();
        let stopped = supervisor
            .stop(&job_id, " runaway_token_burn ")
            .await
            .unwrap();
        assert!(
            stop_start.elapsed() < Duration::from_secs(2),
            "stop() took {:?}",
            stop_start.elapsed()
        );
        assert_eq!(stopped.status, JobStatus::Stopped);
        assert_eq!(
            stopped.metadata.get("stop_reason"),
            Some(&serde_json::json!("runaway_token_burn"))
        );

        assert_pid_terminated(gpid, Some(fifo_reader)).await;

        let disk_raw =
            fs::read_to_string(supervisor.state_dir().join(&job_id).join(SNAPSHOT_FILENAME))
                .unwrap();
        let disk_json: Value = serde_json::from_str(&disk_raw).unwrap();
        assert_eq!(disk_json["status"], "STOPPED");
    }

    /// `TC-04`: `SIGTERM`-ignoring grandchild escalated via `SIGKILL` & unconditional `200ms` pipe-drain bound.
    #[tokio::test]
    async fn tc_04_sigterm_ignoring_grandchild_escalated_to_sigkill() {
        let temp = TempDir::new().unwrap();
        let state_dir = temp.path().join("state");
        let work_dir = temp.path().join("work");
        fs::create_dir_all(&work_dir).unwrap();
        let witness_file = temp.path().join("tc04-grandchild.pid");
        let witness_fifo = temp.path().join("tc04-witness.fifo");
        create_fifo(&witness_fifo);

        let mut cfg = SupervisorConfig::with_state_dir(&state_dir);
        cfg.kill_grace_period = Duration::from_millis(120);
        let supervisor = UnixProcessSupervisor::with_noop_notifier(cfg).unwrap();

        let script = format!(
            "/bin/sh -c 'trap \"\" TERM; echo $$ > \"{witness}\"; echo READY; while true; do sleep 1; done' 3>\"{fifo}\" & wait",
            witness = witness_file.display(),
            fifo = witness_fifo.display(),
        );

        let fifo_path_clone = witness_fifo.clone();
        let fifo_open_task =
            tokio::spawn(async move { tokio::fs::File::open(fifo_path_clone).await.unwrap() });

        let job_id = supervisor
            .spawn_job(sh_request(&work_dir, &script, Duration::from_secs(30)))
            .await
            .unwrap();

        let log_path = supervisor.state_dir().join(&job_id).join(OUTPUT_LOG_FILENAME);
        wait_for_log_contains(&log_path, "READY", Duration::from_secs(3)).await;
        let gpid: i32 = wait_for_file_nonempty(&witness_file, Duration::from_secs(2))
            .await
            .parse()
            .unwrap();
        let fifo_reader = fifo_open_task.await.unwrap();

        assert!(
            !is_pid_reaped_or_zombie(gpid),
            "SIGTERM-ignoring grandchild {gpid} should be live before stop()"
        );

        let stop_start = Instant::now();
        let stopped = supervisor.stop(&job_id, "force_kill_test").await.unwrap();
        assert!(
            stop_start.elapsed() < Duration::from_secs(2),
            "SIGKILL escalation took {:?}",
            stop_start.elapsed()
        );
        assert_eq!(stopped.status, JobStatus::Stopped);

        assert_pid_terminated(gpid, Some(fifo_reader)).await;
    }

    /// `TC-05`: `max_runtime` watchdog timeout (`TIMED_OUT`) & idempotent post-terminal `stop()`.
    #[tokio::test]
    async fn tc_05_max_runtime_watchdog_timeout_and_idempotent_post_terminal_stop() {
        let temp = TempDir::new().unwrap();
        let state_dir = temp.path().join("state");
        let work_dir = temp.path().join("work");
        fs::create_dir_all(&work_dir).unwrap();
        let witness_file = temp.path().join("tc05-grandchild.pid");
        let witness_fifo = temp.path().join("tc05-witness.fifo");
        create_fifo(&witness_fifo);

        let mut cfg = SupervisorConfig::with_state_dir(&state_dir);
        cfg.kill_grace_period = Duration::from_millis(100);
        let supervisor = UnixProcessSupervisor::with_noop_notifier(cfg).unwrap();

        let script = format!(
            "sleep 60 3>\"{fifo}\" & echo $! > \"{witness}\"; echo READY; wait",
            fifo = witness_fifo.display(),
            witness = witness_file.display(),
        );

        let fifo_path_clone = witness_fifo.clone();
        let fifo_open_task =
            tokio::spawn(async move { tokio::fs::File::open(fifo_path_clone).await.unwrap() });

        let job_id = supervisor
            .spawn_job(sh_request(&work_dir, &script, Duration::from_millis(200)))
            .await
            .unwrap();

        let gpid: i32 = wait_for_file_nonempty(&witness_file, Duration::from_secs(2))
            .await
            .parse()
            .unwrap();
        let fifo_reader = fifo_open_task.await.unwrap();

        tokio::time::sleep(Duration::from_millis(700)).await;
        let polled = supervisor.poll(&job_id, 20).await.unwrap();
        assert_eq!(polled.status, JobStatus::TimedOut);
        assert_eq!(
            polled.metadata.get("timeout_reason"),
            Some(&serde_json::json!("max_runtime"))
        );
        assert_pid_terminated(gpid, Some(fifo_reader)).await;

        let late_stop = supervisor.stop(&job_id, "late_stop").await.unwrap();
        assert_eq!(late_stop.status, JobStatus::TimedOut);

        let ok_job_id = supervisor
            .spawn_job(sh_request(&work_dir, "echo ok", Duration::from_secs(5)))
            .await
            .unwrap();
        let ok_term = wait_for_terminal(&supervisor, &ok_job_id, Duration::from_secs(3)).await;
        assert_eq!(ok_term.status, JobStatus::Succeeded);
        let after_stop = supervisor.stop(&ok_job_id, "late_stop").await.unwrap();
        assert_eq!(after_stop.status, JobStatus::Succeeded);
    }

    /// `TC-06`: `PostExitHook` pre-terminal enrichment & monotonic status invariant.
    #[tokio::test]
    async fn tc_06_post_exit_hook_pre_terminal_enrichment_and_monotonic_rule() {
        let temp = TempDir::new().unwrap();
        let state_dir = temp.path().join("state");
        let work_dir = temp.path().join("work");
        fs::create_dir_all(&work_dir).unwrap();

        let supervisor = UnixProcessSupervisor::with_noop_notifier(
            SupervisorConfig::with_state_dir(&state_dir),
        )
        .unwrap();

        let mut req1 = sh_request(&work_dir, "exit 0", Duration::from_secs(5));
        req1.post_exit_hook = Some(Box::new(|_ctx| {
            Box::pin(async move {
                tokio::time::sleep(Duration::from_millis(80)).await;
                PostExitOutcome {
                    override_failed: true,
                    failure_reason: Some("cdp_error".into()),
                    modified_files: vec!["src/a.rs".into()],
                    screenshot_paths: vec!["shots/1.png".into()],
                    uncaught_exceptions: vec!["ReferenceError".into()],
                    console_errors: vec!["boom".into()],
                    extra_metadata: BTreeMap::new(),
                    append_log_lines: Vec::new(),
                }
            })
        }));

        let job1 = supervisor.spawn_job(req1).await.unwrap();
        tokio::time::sleep(Duration::from_millis(25)).await;
        let mid = supervisor.poll(&job1, 10).await.unwrap();
        assert_eq!(mid.status, JobStatus::Running);

        let term1 = wait_for_terminal(&supervisor, &job1, Duration::from_secs(3)).await;
        assert_eq!(term1.status, JobStatus::Failed);
        assert_eq!(term1.exit_code, Some(0));
        assert_eq!(term1.modified_files, vec!["src/a.rs"]);
        assert_eq!(term1.uncaught_exceptions, vec!["ReferenceError"]);

        let mut req2 = sh_request(&work_dir, "exit 1", Duration::from_secs(5));
        req2.post_exit_hook = Some(Box::new(|_ctx| {
            Box::pin(async move {
                PostExitOutcome {
                    override_failed: false,
                    ..PostExitOutcome::default()
                }
            })
        }));
        let job2 = supervisor.spawn_job(req2).await.unwrap();
        let term2 = wait_for_terminal(&supervisor, &job2, Duration::from_secs(3)).await;
        assert_eq!(term2.status, JobStatus::Failed);
        assert_eq!(term2.exit_code, Some(1));

        let mut req3 = sh_request(&work_dir, "sleep 30", Duration::from_secs(10));
        req3.post_exit_hook = Some(Box::new(|_ctx| {
            Box::pin(async move {
                PostExitOutcome {
                    override_failed: false,
                    ..PostExitOutcome::default()
                }
            })
        }));
        let job3 = supervisor.spawn_job(req3).await.unwrap();
        let term3 = supervisor.stop(&job3, "stop_monotonic").await.unwrap();
        assert_eq!(term3.status, JobStatus::Stopped);
    }

    #[derive(Clone, Default)]
    struct CapturedWebhook {
        requests: Arc<Mutex<Vec<(Option<String>, Value)>>>,
    }

    /// `TC-07`: Webhook / LINE / Telegram notification hooks & network failure isolation.
    #[tokio::test]
    async fn tc_07_notification_hooks_and_failure_isolation() {
        let temp = TempDir::new().unwrap();
        let work_dir = temp.path().join("work");
        fs::create_dir_all(&work_dir).unwrap();

        let captured = CapturedWebhook::default();
        let app = Router::new()
            .route(
                "/hook",
                post(
                    |State(state): State<CapturedWebhook>,
                     headers: HeaderMap,
                     Json(body): Json<Value>| async move {
                        let auth = headers
                            .get("authorization")
                            .and_then(|v| v.to_str().ok())
                            .map(ToOwned::to_owned);
                        state.requests.lock().await.push((auth, body));
                        StatusCode::OK
                    },
                ),
            )
            .route("/fail500", post(|| async { StatusCode::INTERNAL_SERVER_ERROR }))
            .with_state(captured.clone());

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server_task = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let hook_url = Url::parse(&format!("http://{addr}/hook")).unwrap();

        let hook_generic = WebhookNotificationHook::new(WebhookNotificationConfig {
            endpoint_url: hook_url.clone(),
            format: WebhookPayloadFormat::GenericJson,
            bearer_token: Some("tok-generic".into()),
            request_timeout: Duration::from_secs(2),
        })
        .unwrap();
        let sup_generic = UnixProcessSupervisor::new(
            SupervisorConfig::with_state_dir(temp.path().join("state-generic")),
            Arc::new(hook_generic),
        )
        .unwrap();
        let j1 = sup_generic
            .spawn_job(sh_request(&work_dir, "echo generic", Duration::from_secs(5)))
            .await
            .unwrap();
        assert_eq!(
            wait_for_terminal(&sup_generic, &j1, Duration::from_secs(3))
                .await
                .status,
            JobStatus::Succeeded
        );

        let hook_line = WebhookNotificationHook::new(WebhookNotificationConfig {
            endpoint_url: hook_url.clone(),
            format: WebhookPayloadFormat::LineMessagingApi {
                to: "U123456".into(),
            },
            bearer_token: Some("tok-line".into()),
            request_timeout: Duration::from_secs(2),
        })
        .unwrap();
        let sup_line = UnixProcessSupervisor::new(
            SupervisorConfig::with_state_dir(temp.path().join("state-line")),
            Arc::new(hook_line),
        )
        .unwrap();
        let j2 = sup_line
            .spawn_job(sh_request(&work_dir, "echo line", Duration::from_secs(5)))
            .await
            .unwrap();
        assert_eq!(
            wait_for_terminal(&sup_line, &j2, Duration::from_secs(3))
                .await
                .status,
            JobStatus::Succeeded
        );

        let hook_tg = WebhookNotificationHook::new(WebhookNotificationConfig {
            endpoint_url: hook_url,
            format: WebhookPayloadFormat::TelegramBot {
                chat_id: "987654".into(),
            },
            bearer_token: Some("tok-tg".into()),
            request_timeout: Duration::from_secs(2),
        })
        .unwrap();
        let sup_tg = UnixProcessSupervisor::new(
            SupervisorConfig::with_state_dir(temp.path().join("state-tg")),
            Arc::new(hook_tg),
        )
        .unwrap();
        let j3 = sup_tg
            .spawn_job(sh_request(&work_dir, "echo tg", Duration::from_secs(5)))
            .await
            .unwrap();
        assert_eq!(
            wait_for_terminal(&sup_tg, &j3, Duration::from_secs(3))
                .await
                .status,
            JobStatus::Succeeded
        );

        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            if captured.requests.lock().await.len() >= 3 {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for 3 webhook deliveries"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }

        let reqs = captured.requests.lock().await.clone();
        assert!(reqs.iter().any(|(auth, body)| {
            auth.as_deref() == Some("Bearer tok-generic")
                && body["job_id"] == j1
                && body["status"] == "SUCCEEDED"
        }));
        assert!(reqs.iter().any(|(auth, body)| {
            auth.as_deref() == Some("Bearer tok-line")
                && body["to"] == "U123456"
                && body["messages"].is_array()
        }));
        assert!(reqs.iter().any(|(auth, body)| {
            auth.as_deref() == Some("Bearer tok-tg")
                && body["chat_id"] == "987654"
                && body["text"].is_string()
        }));

        for bad_url in [
            format!("http://{addr}/fail500"),
            "http://127.0.0.1:1/unreachable".to_string(),
        ] {
            let hook_fail = WebhookNotificationHook::new(WebhookNotificationConfig {
                endpoint_url: Url::parse(&bad_url).unwrap(),
                format: WebhookPayloadFormat::GenericJson,
                bearer_token: None,
                request_timeout: Duration::from_millis(300),
            })
            .unwrap();
            let sup_fail = UnixProcessSupervisor::new(
                SupervisorConfig::with_state_dir(temp.path().join(format!(
                    "state-fail-{}",
                    uuid::Uuid::new_v4().simple()
                ))),
                Arc::new(hook_fail),
            )
            .unwrap();
            let j_fail = sup_fail
                .spawn_job(sh_request(&work_dir, "echo isolated", Duration::from_secs(5)))
                .await
                .unwrap();
            let term = wait_for_terminal(&sup_fail, &j_fail, Duration::from_secs(3)).await;
            assert_eq!(term.status, JobStatus::Succeeded);
            assert_eq!(term.exit_code, Some(0));
        }

        server_task.abort();
    }

    /// `TC-08`: `output.log` 200-line cap, 0-line tail, oversized 100 KiB line, and invalid UTF-8 hygiene.
    #[tokio::test]
    async fn tc_08_log_tail_cap_oversized_line_and_invalid_utf8_hygiene() {
        let temp = TempDir::new().unwrap();
        let state_dir = temp.path().join("state");
        let work_dir = temp.path().join("work");
        fs::create_dir_all(&work_dir).unwrap();

        let supervisor = UnixProcessSupervisor::with_noop_notifier(
            SupervisorConfig::with_state_dir(&state_dir),
        )
        .unwrap();

        let script = r#"
printf '\377\376hello\n'
head -c 102400 /dev/zero | tr '\0' 'A'
printf '\n'
i=1
while [ "$i" -le 250 ]; do
    printf 'L%03d\n' "$i"
    i=$((i + 1))
done
"#;

        let job_id = supervisor
            .spawn_job(sh_request(&work_dir, script, Duration::from_secs(10)))
            .await
            .unwrap();
        let term = wait_for_terminal(&supervisor, &job_id, Duration::from_secs(5)).await;
        assert_eq!(term.status, JobStatus::Succeeded);

        let polled_500 = supervisor.poll(&job_id, 500).await.unwrap();
        assert_eq!(polled_500.log_tail.len(), 200);
        assert_eq!(polled_500.log_tail.first().map(String::as_str), Some("L051"));
        assert_eq!(polled_500.log_tail.last().map(String::as_str), Some("L250"));

        let polled_0 = supervisor.poll(&job_id, 0).await.unwrap();
        assert!(polled_0.log_tail.is_empty());
    }

    /// `TC-09`: Daemon-restart disk fallback & fail-closed stale `RUNNING` reconciliation.
    #[tokio::test]
    async fn tc_09_daemon_restart_disk_fallback_and_stale_running_reconciliation() {
        let temp = TempDir::new().unwrap();
        let state_dir = temp.path().join("state");
        let work_dir = temp.path().join("work");
        fs::create_dir_all(&work_dir).unwrap();

        let job_id = {
            let sup_a = UnixProcessSupervisor::with_noop_notifier(
                SupervisorConfig::with_state_dir(&state_dir),
            )
            .unwrap();
            let id = sup_a
                .spawn_job(sh_request(
                    &work_dir,
                    "echo persisted-line-1; echo persisted-line-2",
                    Duration::from_secs(5),
                ))
                .await
                .unwrap();
            let term = wait_for_terminal(&sup_a, &id, Duration::from_secs(3)).await;
            assert_eq!(term.status, JobStatus::Succeeded);
            id
        };

        let sup_b = UnixProcessSupervisor::with_noop_notifier(
            SupervisorConfig::with_state_dir(&state_dir),
        )
        .unwrap();
        let reloaded = sup_b.poll(&job_id, 10).await.unwrap();
        assert_eq!(reloaded.status, JobStatus::Succeeded);
        assert_eq!(
            reloaded.log_tail,
            vec!["persisted-line-1", "persisted-line-2"]
        );

        let stale_dir = sup_b.state_dir().join("job-stale-crash");
        fs::create_dir_all(&stale_dir).unwrap();
        let stale_snap = JobSnapshot {
            job_id: "job-stale-crash".into(),
            channel: "coder".into(),
            engine: "agy".into(),
            status: JobStatus::Running,
            started_at: now_rfc3339_ms(),
            finished_at: None,
            exit_code: None,
            modified_files: Vec::new(),
            screenshot_paths: Vec::new(),
            uncaught_exceptions: Vec::new(),
            console_errors: Vec::new(),
            log_tail: Vec::new(),
            metadata: BTreeMap::new(),
        };
        fs::write(
            stale_dir.join(SNAPSHOT_FILENAME),
            serde_json::to_vec_pretty(&stale_snap).unwrap(),
        )
        .unwrap();

        let reconciled = sup_b.poll("job-stale-crash", 10).await.unwrap();
        assert_eq!(reconciled.status, JobStatus::Failed);
        assert!(reconciled.finished_at.is_some());
        assert_eq!(
            reconciled.metadata.get("reconciled_after_restart"),
            Some(&serde_json::json!(true))
        );

        let disk_after: Value = serde_json::from_str(
            &fs::read_to_string(stale_dir.join(SNAPSHOT_FILENAME)).unwrap(),
        )
        .unwrap();
        assert_eq!(disk_after["status"], "FAILED");
        assert_eq!(disk_after["metadata"]["reconciled_after_restart"], true);
    }

    /// `TC-48-03` & `TC-48-05`: Same-`job_id` quota fallback, single `PostExitHook` invocation,
    /// persisted `fallback_events`, and `stop()` isolation preventing fallback spawn.
    #[tokio::test]
    async fn tc_48_05_supervisor_fallback_single_post_exit_hook_and_stop_isolation() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let temp = TempDir::new().unwrap();
        let state_dir = temp.path().join("state");
        let work_dir = temp.path().join("work");
        fs::create_dir_all(&work_dir).unwrap();

        let supervisor = UnixProcessSupervisor::with_noop_notifier(
            SupervisorConfig::with_state_dir(&state_dir),
        )
        .unwrap();

        let hook_calls = Arc::new(AtomicUsize::new(0));
        let hook_calls_clone = Arc::clone(&hook_calls);

        let mut req1 = sh_request(
            &work_dir,
            "echo 'RESOURCE_EXHAUSTED: capacity exhausted' >&2; exit 1",
            Duration::from_secs(10),
        );
        req1.attempt_label = Some("claude-opus-5-5-high".into());
        req1.line_transform = Some(Arc::new(|line| {
            if line.contains("RESOURCE_EXHAUSTED") {
                None
            } else {
                Some(line.to_owned())
            }
        }));
        req1.fallback_candidates = vec![FallbackCommandCandidate {
            label: "gemini-4-neon-high".into(),
            program: OsString::from("/bin/sh"),
            args: vec![
                OsString::from("-c"),
                OsString::from("echo 'fallback-succeeded'; exit 0"),
            ],
        }];
        req1.retry_on_failure = Some(Arc::new(|_code, lines: &[String]| {
            lines
                .iter()
                .any(|l| l.to_ascii_lowercase().contains("resource_exhausted"))
        }));
        req1.post_exit_hook = Some(Box::new(move |_ctx| {
            let calls = Arc::clone(&hook_calls_clone);
            Box::pin(async move {
                calls.fetch_add(1, Ordering::SeqCst);
                PostExitOutcome {
                    modified_files: vec!["src/coder/mod.rs".into()],
                    ..PostExitOutcome::default()
                }
            })
        }));

        let job1 = supervisor.spawn_job(req1).await.unwrap();
        let term1 = wait_for_terminal(&supervisor, &job1, Duration::from_secs(5)).await;

        assert_eq!(term1.status, JobStatus::Succeeded);
        assert_eq!(term1.exit_code, Some(0));
        assert_eq!(term1.modified_files, vec!["src/coder/mod.rs"]);
        assert_eq!(hook_calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            term1.metadata.get("selected_model"),
            Some(&serde_json::json!("gemini-4-neon-high"))
        );
        assert_eq!(
            term1.metadata.get("attempted_models"),
            Some(&serde_json::json!([
                "claude-opus-5-5-high",
                "gemini-4-neon-high"
            ]))
        );

        let disk_raw =
            fs::read_to_string(supervisor.state_dir().join(&job1).join(SNAPSHOT_FILENAME)).unwrap();
        let disk_json: Value = serde_json::from_str(&disk_raw).unwrap();
        assert_eq!(disk_json["status"], "SUCCEEDED");
        let events = disk_json["metadata"]["fallback_events"]
            .as_array()
            .expect("fallback_events persisted in snapshot.json");
        assert_eq!(events.len(), 1);
        assert_eq!(events[0]["from"], "claude-opus-5-5-high");
        assert_eq!(events[0]["to"], "gemini-4-neon-high");
        assert_eq!(events[0]["reason"], "quota_exhausted");

        let log_raw =
            fs::read_to_string(supervisor.state_dir().join(&job1).join(OUTPUT_LOG_FILENAME))
                .unwrap();
        assert!(
            log_raw.contains("falling back to 'gemini-4-neon-high'"),
            "output.log missing fallback transition line:\n{log_raw}"
        );

        let fallback_witness = temp.path().join("fallback-must-not-run.txt");
        let mut req2 = sh_request(&work_dir, "echo READY; sleep 30", Duration::from_secs(20));
        req2.attempt_label = Some("claude-opus-5-5-high".into());
        req2.fallback_candidates = vec![FallbackCommandCandidate {
            label: "gemini-4-neon-high".into(),
            program: OsString::from("/bin/sh"),
            args: vec![
                OsString::from("-c"),
                OsString::from(format!(
                    "echo spawned > \"{}\"; exit 0",
                    fallback_witness.display()
                )),
            ],
        }];
        req2.retry_on_failure = Some(Arc::new(|_code, _lines: &[String]| true));

        let job2 = supervisor.spawn_job(req2).await.unwrap();
        let log2 = supervisor.state_dir().join(&job2).join(OUTPUT_LOG_FILENAME);
        wait_for_log_contains(&log2, "READY", Duration::from_secs(3)).await;

        let stopped = supervisor.stop(&job2, "user_stop_during_primary").await.unwrap();
        assert_eq!(stopped.status, JobStatus::Stopped);
        assert!(
            !fallback_witness.exists(),
            "fallback command must NEVER be spawned after stop()"
        );
        assert!(!stopped.metadata.contains_key("fallback_events"));
    }

    /// `TC-62-01` (`#52`): Dual-layer `idle_timeout` vs `max_runtime` watchdog, raw byte activity
    /// telemetry (even when `line_transform` drops lines), and fallback timer reset.
    #[tokio::test]
    async fn tc_62_01_dual_layer_idle_timeout_max_runtime_and_activity_telemetry() {
        let temp = TempDir::new().unwrap();
        let state_dir = temp.path().join("state");
        let work_dir = temp.path().join("work");
        fs::create_dir_all(&work_dir).unwrap();

        let mut cfg = SupervisorConfig::with_state_dir(&state_dir);
        cfg.kill_grace_period = Duration::from_millis(80);
        let supervisor = UnixProcessSupervisor::with_noop_notifier(cfg).unwrap();

        // 1. Active stream outlives single idle_timeout window (4 * 160ms = 640ms > 550ms idle_timeout),
        //    even when line_transform filters out intermediate lines!
        let mut req_active = sh_request(
            &work_dir,
            "for i in 1 2 3 4; do printf 'delta-%s\\n' \"$i\"; sleep 0.16; done; printf 'DONE\\n'",
            Duration::from_secs(3),
        );
        req_active.idle_timeout = Some(Duration::from_millis(550));
        req_active.line_transform = Some(Arc::new(|line| {
            if line.starts_with("delta-") {
                None
            } else {
                Some(line.to_owned())
            }
        }));
        let job_active = supervisor.spawn_job(req_active).await.unwrap();
        // Verify mid-run RUNNING snapshot exposes live raw_output_bytes and RFC 3339 last_activity_at (`TC-62-01`).
        let mid_deadline = Instant::now() + Duration::from_millis(500);
        let mid_active = loop {
            let snap = supervisor.poll(&job_active, 10).await.unwrap();
            if snap
                .metadata
                .get("raw_output_bytes")
                .and_then(Value::as_u64)
                .unwrap_or(0)
                > 0
                || Instant::now() >= mid_deadline
            {
                break snap;
            }
            tokio::time::sleep(Duration::from_millis(15)).await;
        };
        assert_eq!(mid_active.status, JobStatus::Running);
        assert!(
            mid_active
                .metadata
                .get("raw_output_bytes")
                .and_then(Value::as_u64)
                .unwrap_or(0)
                > 0,
            "expected live raw_output_bytes > 0 while Running, got {:?}",
            mid_active.metadata
        );
        let mid_ts = mid_active
            .metadata
            .get("last_activity_at")
            .and_then(Value::as_str)
            .expect("live last_activity_at while Running");
        chrono::DateTime::parse_from_rfc3339(mid_ts)
            .expect("mid-run last_activity_at must be valid RFC 3339");

        let snap_active = wait_for_terminal(&supervisor, &job_active, Duration::from_secs(3)).await;
        assert_eq!(snap_active.status, JobStatus::Succeeded);
        // Exact consumed byte oracle: 4 * len("delta-X\n") (32) + len("DONE\n") (5) == 37 bytes (zero double-counting).
        assert_eq!(
            snap_active
                .metadata
                .get("raw_output_bytes")
                .and_then(Value::as_u64),
            Some(37),
            "expected exact 37 consumed bytes, got {:?}",
            snap_active.metadata
        );
        let final_ts = snap_active
            .metadata
            .get("last_activity_at")
            .and_then(Value::as_str)
            .expect("terminal last_activity_at");
        chrono::DateTime::parse_from_rfc3339(final_ts)
            .expect("terminal last_activity_at must be valid RFC 3339");

        // 2. Silent hang killed promptly by idle_timeout (< max_runtime), reaping grandchildren.
        let witness_file = temp.path().join("tc62-idle-gpid.pid");
        let witness_fifo = temp.path().join("tc62-idle.fifo");
        create_fifo(&witness_fifo);
        let fifo_clone = witness_fifo.clone();
        let fifo_task =
            tokio::spawn(async move { tokio::fs::File::open(fifo_clone).await.unwrap() });

        let hang_script = format!(
            "sleep 30 3>\"{fifo}\" & echo $! > \"{witness}\"; echo START; wait",
            fifo = witness_fifo.display(),
            witness = witness_file.display(),
        );
        let mut req_idle = sh_request(&work_dir, &hang_script, Duration::from_secs(10));
        req_idle.idle_timeout = Some(Duration::from_millis(160));

        let idle_start = Instant::now();
        let job_idle = supervisor.spawn_job(req_idle).await.unwrap();
        let gpid: i32 = wait_for_file_nonempty(&witness_file, Duration::from_secs(2))
            .await
            .parse()
            .unwrap();
        let fifo_reader = fifo_task.await.unwrap();

        let snap_idle = wait_for_terminal(&supervisor, &job_idle, Duration::from_secs(3)).await;
        assert!(
            idle_start.elapsed() < Duration::from_secs(2),
            "idle_timeout should terminate well below 10s max_runtime"
        );
        assert_eq!(snap_idle.status, JobStatus::TimedOut);
        assert_eq!(
            snap_idle.metadata.get("timeout_reason"),
            Some(&serde_json::json!("idle_timeout"))
        );
        assert_pid_terminated(gpid, Some(fifo_reader)).await;

        // 3. Infinite noisy output loop capped by max_runtime ("max_runtime").
        let mut req_noisy = sh_request(
            &work_dir,
            "while true; do echo spam; sleep 0.03; done",
            Duration::from_millis(220),
        );
        req_noisy.idle_timeout = Some(Duration::from_millis(600));
        let job_noisy = supervisor.spawn_job(req_noisy).await.unwrap();
        let snap_noisy = wait_for_terminal(&supervisor, &job_noisy, Duration::from_secs(3)).await;
        assert_eq!(snap_noisy.status, JobStatus::TimedOut);
        assert_eq!(
            snap_noisy.metadata.get("timeout_reason"),
            Some(&serde_json::json!("max_runtime"))
        );

        // 4. Same-job_id fallback resets idle_timeout timer for the next candidate.
        let mut req_fb = sh_request(
            &work_dir,
            "sleep 0.25; echo 'RESOURCE_EXHAUSTED' >&2; exit 1",
            Duration::from_secs(3),
        );
        req_fb.idle_timeout = Some(Duration::from_millis(650));
        req_fb.attempt_label = Some("primary-m".into());
        req_fb.fallback_candidates = vec![FallbackCommandCandidate {
            label: "fallback-m".into(),
            program: OsString::from("/bin/sh"),
            args: vec![
                OsString::from("-c"),
                OsString::from("sleep 0.25; echo 'fallback-ok'; exit 0"),
            ],
        }];
        req_fb.retry_on_failure = Some(Arc::new(|_code, lines: &[String]| {
            lines.iter().any(|l| l.contains("RESOURCE_EXHAUSTED"))
        }));
        let job_fb = supervisor.spawn_job(req_fb).await.unwrap();
        let snap_fb = wait_for_terminal(&supervisor, &job_fb, Duration::from_secs(3)).await;
        assert_eq!(snap_fb.status, JobStatus::Succeeded);
    }

    /// `TC-44-04`: `first_byte_timeout` terminates silent 0-byte hangs + reaps `-pgid`,
    /// while disarming once the first raw byte arrives (even if dropped by `line_transform`).
    #[tokio::test]
    async fn tc_44_04_first_byte_timeout_reaps_silent_hang_and_disarms_on_first_raw_byte() {
        let temp = TempDir::new().unwrap();
        let state_dir = temp.path().join("state");
        let work_dir = temp.path().join("work");
        fs::create_dir_all(&work_dir).unwrap();

        let supervisor = UnixProcessSupervisor::with_noop_notifier(
            SupervisorConfig::with_state_dir(&state_dir),
        )
        .unwrap();

        // 1. Silent 0-byte hang with detached grandchild -> TimedOut("first_byte_timeout") well before max_runtime
        let witness_pid = temp.path().join("tc44-gpid");
        let witness_fifo = temp.path().join("tc44-witness.fifo");
        create_fifo(&witness_fifo);
        let fifo_clone = witness_fifo.clone();
        let fifo_open =
            tokio::spawn(async move { tokio::fs::File::open(fifo_clone).await.unwrap() });

        let silent_script = format!(
            "sleep 60 >/dev/null 2>&1 3>\"{fifo}\" & gpid=$!; echo $gpid > \"{witness}\"; sleep 60",
            fifo = witness_fifo.display(),
            witness = witness_pid.display(),
        );
        let mut req_silent = sh_request(&work_dir, &silent_script, Duration::from_secs(10));
        req_silent.first_byte_timeout = Some(Duration::from_millis(150));
        req_silent.post_exit_hook = Some(Box::new(|ctx| {
            Box::pin(async move {
                assert_eq!(ctx.raw_output_bytes, 0);
                PostExitOutcome {
                    append_log_lines: vec![
                        "[splitflow:diagnostic] stdin_or_interactive_blocked: zero output".into(),
                    ],
                    ..PostExitOutcome::default()
                }
            })
        }));

        let t0 = Instant::now();
        let job_silent = supervisor.spawn_job(req_silent).await.unwrap();
        let gpid: i32 = wait_for_file_nonempty(&witness_pid, Duration::from_secs(2))
            .await
            .parse()
            .unwrap();
        let fifo_reader = fifo_open.await.unwrap();

        let term_silent =
            wait_for_terminal(&supervisor, &job_silent, Duration::from_secs(3)).await;
        assert!(
            t0.elapsed() < Duration::from_millis(1800),
            "expected fast first_byte_timeout, took {:?}",
            t0.elapsed()
        );
        assert_eq!(term_silent.status, JobStatus::TimedOut);
        assert_eq!(
            term_silent.metadata.get("timeout_reason"),
            Some(&serde_json::json!("first_byte_timeout"))
        );
        assert_eq!(
            term_silent.metadata.get("raw_output_bytes"),
            Some(&serde_json::json!(0))
        );
        assert!(
            term_silent
                .log_tail
                .iter()
                .any(|l| l.contains("[splitflow:diagnostic] stdin_or_interactive_blocked")),
            "append_log_lines must be flushed before terminal snapshot: {:?}",
            term_silent.log_tail
        );
        assert_pid_terminated(gpid, Some(fifo_reader)).await;

        // 2. Process emits a JSON line dropped by line_transform within 20ms, then works silently for 350ms (> 2x 150ms)
        let mut req_alive = sh_request(
            &work_dir,
            "printf '{\"type\":\"system\"}\\n'; sleep 0.35; echo DONE",
            Duration::from_secs(5),
        );
        req_alive.first_byte_timeout = Some(Duration::from_millis(150));
        req_alive.line_transform = Some(Arc::new(|line: &str| {
            if line.contains("\"system\"") {
                None
            } else {
                Some(line.to_owned())
            }
        }));

        let job_alive = supervisor.spawn_job(req_alive).await.unwrap();
        let term_alive =
            wait_for_terminal(&supervisor, &job_alive, Duration::from_secs(3)).await;
        assert_eq!(term_alive.status, JobStatus::Succeeded);
        assert_eq!(term_alive.exit_code, Some(0));
        assert!(!term_alive.metadata.contains_key("timeout_reason"));
        assert!(
            term_alive
                .metadata
                .get("raw_output_bytes")
                .and_then(Value::as_u64)
                .unwrap_or(0)
                > 0
        );
        assert_eq!(term_alive.log_tail, vec!["DONE".to_string()]);
    }
}
