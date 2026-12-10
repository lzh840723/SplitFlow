use std::ffi::{OsStr, OsString};
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use async_trait::async_trait;
use splitflow_core::{SplitFlowError, SplitFlowResult};

/// Captured output of a deterministic subprocess invocation (`DD-2`).
#[derive(Debug, Clone)]
pub struct CommandOutput {
    pub status_code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
}

impl CommandOutput {
    /// Returns `true` if the command exited cleanly with status code `0`.
    pub fn success(&self) -> bool {
        self.status_code == Some(0)
    }
}

/// Subprocess execution abstraction enabling deterministic offline testing (`DD-2`).
#[async_trait]
pub trait CommandRunner: Send + Sync {
    async fn run(
        &self,
        program: &OsStr,
        args: &[OsString],
        cwd: &Path,
        timeout: Duration,
    ) -> SplitFlowResult<CommandOutput>;
}

/// Production non-interactive subprocess runner backed by `tokio::process::Command` (`DD-2`).
#[derive(Debug, Default, Clone, Copy)]
pub struct TokioCommandRunner;

#[async_trait]
impl CommandRunner for TokioCommandRunner {
    async fn run(
        &self,
        program: &OsStr,
        args: &[OsString],
        cwd: &Path,
        timeout: Duration,
    ) -> SplitFlowResult<CommandOutput> {
        let mut cmd = tokio::process::Command::new(program);
        cmd.args(args)
            .current_dir(cwd)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("CI", "true");

        let child = cmd.spawn().map_err(|e| {
            SplitFlowError::Worktree(format!(
                "failed to spawn '{}' in '{}': {e}",
                program.to_string_lossy(),
                cwd.display()
            ))
        })?;

        let output = tokio::time::timeout(timeout, child.wait_with_output())
            .await
            .map_err(|_| {
                SplitFlowError::Worktree(format!(
                    "command '{}' timed out after {}s in '{}'",
                    program.to_string_lossy(),
                    timeout.as_secs(),
                    cwd.display()
                ))
            })?
            .map_err(|e| {
                SplitFlowError::Worktree(format!(
                    "failed waiting for '{}' in '{}': {e}",
                    program.to_string_lossy(),
                    cwd.display()
                ))
            })?;

        Ok(CommandOutput {
            status_code: output.status.code(),
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        })
    }
}
