use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use async_trait::async_trait;
use splitflow_core::{GuiPlaybookSpec, SplitFlowError, SplitFlowResult};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::Command;
use tokio::sync::{oneshot, watch};

pub const OSASCRIPT_PROGRAM: &str = "/usr/bin/osascript";

/// Compile-time static AppleScript driver passed exclusively on `stdin` (`DD-2`, `REQ-2`).
///
/// Guarantees:
/// - Zero dynamic string interpolation of user inputs into AppleScript source.
/// - Zero `do shell script` invocations.
/// - Receives `(targetApp, promptPayload)` solely as literal `on run argv` elements.
pub const APPLE_SCRIPT_DRIVER: &str = r#"on run argv
    if (count of argv) < 2 then
        error "expected at least 2 arguments: <target_app> <prompt_payload>" number 1
    end if

    set targetApp to item 1 of argv
    set promptPayload to item 2 of argv

    set previousClipboard to ""
    set hasPreviousClipboard to false
    try
        set previousClipboard to (the clipboard as text)
        set hasPreviousClipboard to true
    on error
        set hasPreviousClipboard to false
    end try

    set the clipboard to promptPayload

    try
        tell application targetApp to activate
        delay 0.25
        tell application "System Events"
            tell process targetApp
                set frontmost to true
                keystroke "v" using {command down}
                delay 0.35
                key code 36
                delay 0.15
            end tell
        end tell
    on error errMsg number errNum
        if hasPreviousClipboard then
            try
                set the clipboard to previousClipboard
            end try
        end if
        error errMsg number errNum
    end try

    if hasPreviousClipboard then
        try
            set the clipboard to previousClipboard
        end try
    end if
end run
"#;

/// Immutable invocation specification for `/usr/bin/osascript` (`DD-2`).
///
/// `script_stdin` is typed as `&'static str` so dynamic AppleScript source interpolation is
/// unrepresentable in the Rust type system.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OsascriptInvocation {
    pub program: PathBuf,
    pub args: Vec<String>,
    pub script_stdin: &'static str,
    /// Clamped to `config.osascript_timeout.min(remaining_job_budget)`.
    pub timeout: Duration,
}

/// Terminal outcome of a single cancellable `OsascriptExecutor::execute` call (`DD-2`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OsascriptOutcome {
    Completed {
        exit_code: Option<i32>,
        stdout: String,
        stderr: String,
    },
    TimedOut,
    Cancelled,
}

/// Trait-abstracted cancellable `osascript` runner enabling headless CI unit tests (`DD-2`, `REQ-4`).
#[async_trait]
pub trait OsascriptExecutor: Send + Sync {
    async fn execute(
        &self,
        invocation: OsascriptInvocation,
        cancel_rx: watch::Receiver<bool>,
    ) -> SplitFlowResult<OsascriptOutcome>;
}

/// Compile the structured prompt payload passed via `argv[2]` (`DD-2`, `AC-2`).
pub fn compile_gui_playbook_prompt(
    spec: &GuiPlaybookSpec,
    canonical_worktree: &Path,
    job_dir: &Path,
    report_path: &Path,
    screenshots_dir: &Path,
) -> String {
    let tmp_report_path = job_dir.join("it-report.json.tmp");
    format!(
        r#"@Computer use — SplitFlow Local GUI Verification Playbook

## Context (Read-Only Target Worktree)
- Repository: {repo_name}
- Issue: #{issue_number}
- Branch: {branch_name}
- Worktree Path (READ-ONLY): {worktree_path}

## Strict Isolation & Output Rules
1. Do NOT create or modify any files inside `{worktree_path}`.
2. Save any captured PNG screenshots strictly inside: `{screenshots_dir}`
3. When finished, write a UTF-8 JSON report matching the schema below to:
   `{tmp_report_path}`
   and atomically rename (`mv`) it to:
   `{report_path}`

## Required JSON Report Schema
```json
{{
  "verdict": "passed",
  "summary": "Concise visual and interaction verification summary",
  "ui_exceptions": [],
  "console_errors": [],
  "screenshot_paths": ["screenshots/step-01.png"]
}}
```
Allowed `verdict` values: `"passed"` or `"failed"`.

## Test Playbook
{playbook}
"#,
        repo_name = spec.worktree.repo_name,
        issue_number = spec.worktree.issue_number,
        branch_name = spec.worktree.branch_name,
        worktree_path = canonical_worktree.display(),
        screenshots_dir = screenshots_dir.display(),
        tmp_report_path = tmp_report_path.display(),
        report_path = report_path.display(),
        playbook = spec.test_playbook,
    )
}

/// Build an `OsascriptInvocation` with `timeout` clamped to the remaining dispatch-relative budget (`DD-2`).
pub fn build_osascript_invocation(
    app_name: &str,
    compiled_prompt: String,
    osascript_timeout: Duration,
    job_deadline: tokio::time::Instant,
) -> OsascriptInvocation {
    let remaining = job_deadline.saturating_duration_since(tokio::time::Instant::now());
    let clamped_timeout = osascript_timeout.min(remaining);
    OsascriptInvocation {
        program: PathBuf::from(OSASCRIPT_PROGRAM),
        args: vec![
            "-l".into(),
            "AppleScript".into(),
            "-".into(),
            app_name.to_string(),
            compiled_prompt,
        ],
        script_stdin: APPLE_SCRIPT_DRIVER,
        timeout: clamped_timeout,
    }
}

/// Production `/usr/bin/osascript` executor with `-pgid` `SIGKILL` kill-before-return guarantee (`DD-2`).
#[derive(Debug, Default, Clone, Copy)]
pub struct SystemOsascriptExecutor;

#[async_trait]
impl OsascriptExecutor for SystemOsascriptExecutor {
    async fn execute(
        &self,
        invocation: OsascriptInvocation,
        mut cancel_rx: watch::Receiver<bool>,
    ) -> SplitFlowResult<OsascriptOutcome> {
        if *cancel_rx.borrow() {
            return Ok(OsascriptOutcome::Cancelled);
        }
        if invocation.timeout.is_zero() {
            return Ok(OsascriptOutcome::TimedOut);
        }

        let mut cmd = Command::new(&invocation.program);
        cmd.args(&invocation.args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);

        #[cfg(unix)]
        {
            cmd.process_group(0);
        }

        let mut child = cmd.spawn().map_err(|err| {
            SplitFlowError::Verifier(format!(
                "failed to spawn '{}': {err}",
                invocation.program.display()
            ))
        })?;

        #[cfg(unix)]
        let pgid: Option<i32> = child.id().and_then(|pid| i32::try_from(pid).ok());

        // Write static AppleScript driver to stdin and close pipe immediately.
        if let Some(mut stdin) = child.stdin.take() {
            let script_bytes = invocation.script_stdin.as_bytes();
            let write_res = tokio::time::timeout(
                invocation.timeout.min(Duration::from_secs(5)),
                async {
                    stdin.write_all(script_bytes).await?;
                    stdin.shutdown().await?;
                    Ok::<(), std::io::Error>(())
                },
            )
            .await;
            drop(stdin);
            if let Err(_) | Ok(Err(_)) = write_res {
                // Still proceed to race / reap cleanly below; child may have exited early.
            }
        }

        let stdout_task = child.stdout.take().map(|mut pipe| {
            tokio::spawn(async move {
                let mut buf = Vec::new();
                let _ = pipe.read_to_end(&mut buf).await;
                String::from_utf8_lossy(&buf).into_owned()
            })
        });
        let stderr_task = child.stderr.take().map(|mut pipe| {
            tokio::spawn(async move {
                let mut buf = Vec::new();
                let _ = pipe.read_to_end(&mut buf).await;
                String::from_utf8_lossy(&buf).into_owned()
            })
        });

        #[cfg(unix)]
        let mut leader_rx = pgid.map(spawn_leader_wnowait_waiter);

        let sleep_fut = tokio::time::sleep(invocation.timeout);
        tokio::pin!(sleep_fut);

        enum RaceResult {
            LeaderExited,
            TimedOut,
            Cancelled,
        }

        let race = {
            #[cfg(unix)]
            {
                tokio::select! {
                    biased;
                    _ = wait_for_cancel(&mut cancel_rx) => RaceResult::Cancelled,
                    _ = &mut sleep_fut => RaceResult::TimedOut,
                    _ = async {
                        if let Some(rx) = leader_rx.as_mut() {
                            let _ = rx.await;
                        } else {
                            let _ = child.wait().await;
                        }
                    } => RaceResult::LeaderExited,
                }
            }
            #[cfg(not(unix))]
            {
                tokio::select! {
                    biased;
                    _ = wait_for_cancel(&mut cancel_rx) => RaceResult::Cancelled,
                    _ = &mut sleep_fut => RaceResult::TimedOut,
                    _ = child.wait() => RaceResult::LeaderExited,
                }
            }
        };

        match race {
            RaceResult::Cancelled => {
                kill_process_group_and_reap(&mut child, #[cfg(unix)] pgid).await;
                Ok(OsascriptOutcome::Cancelled)
            }
            RaceResult::TimedOut => {
                kill_process_group_and_reap(&mut child, #[cfg(unix)] pgid).await;
                Ok(OsascriptOutcome::TimedOut)
            }
            RaceResult::LeaderExited => {
                // Ensure any lingering grandchildren in `-pgid` are terminated before reaping leader.
                #[cfg(unix)]
                if let Some(pgid) = pgid {
                    unsafe {
                        libc::kill(-pgid, libc::SIGKILL);
                    }
                }
                let status = child.wait().await.map_err(|err| {
                    SplitFlowError::Verifier(format!("failed to reap osascript process: {err}"))
                })?;
                let stdout = match stdout_task {
                    Some(handle) => handle.await.unwrap_or_default(),
                    None => String::new(),
                };
                let stderr = match stderr_task {
                    Some(handle) => handle.await.unwrap_or_default(),
                    None => String::new(),
                };
                Ok(OsascriptOutcome::Completed {
                    exit_code: status.code(),
                    stdout,
                    stderr,
                })
            }
        }
    }
}

async fn kill_process_group_and_reap(
    child: &mut tokio::process::Child,
    #[cfg(unix)] pgid: Option<i32>,
) {
    #[cfg(unix)]
    if let Some(pgid) = pgid {
        unsafe {
            libc::kill(-pgid, libc::SIGKILL);
        }
    }
    let _ = child.kill().await;
    let _ = child.wait().await;
}

pub(crate) async fn wait_for_cancel(cancel_rx: &mut watch::Receiver<bool>) {
    loop {
        if *cancel_rx.borrow() {
            return;
        }
        if cancel_rx.changed().await.is_err() {
            std::future::pending::<()>().await;
        }
    }
}

/// Wait for `leader_pid` to exit using `waitid(P_PID, ..., WEXITED | WNOWAIT)` without reaping it,
/// keeping `pgid` pinned in the kernel until `-pgid` `SIGKILL` completes (`DD-2`).
#[cfg(unix)]
fn spawn_leader_wnowait_waiter(leader_pid: i32) -> oneshot::Receiver<Result<(), i32>> {
    let (tx, rx) = oneshot::channel();
    tokio::task::spawn_blocking(move || {
        let mut siginfo: libc::siginfo_t = unsafe { std::mem::zeroed() };
        loop {
            let rc = unsafe {
                libc::waitid(
                    libc::P_PID,
                    leader_pid as libc::id_t,
                    &mut siginfo,
                    libc::WEXITED | libc::WNOWAIT,
                )
            };
            if rc == 0 {
                let _ = tx.send(Ok(()));
                return;
            }
            let errno = std::io::Error::last_os_error()
                .raw_os_error()
                .unwrap_or(libc::ECHILD);
            if errno == libc::EINTR {
                continue;
            }
            let _ = tx.send(Err(errno));
            return;
        }
    });
    rx
}
