use async_trait::async_trait;

use crate::error::{SplitFlowError, SplitFlowResult};
use crate::models::{
    CoderEngineKind, CoderTaskSpec, GuiPlaybookSpec, IntegrationProbeSpec, JobSnapshot,
    WorkspaceInspection, WorkspacePrepareOutcome, WorktreeContext,
};

/// 1. Authentication Guard Interface (OAuth 2.1 / Single-User GitHub Allowlist).
#[async_trait]
pub trait AuthGuardAdapter: Send + Sync {
    /// Verify incoming Bearer token and return the allowlisted principal ID (e.g., GitHub login).
    async fn verify_bearer_token(&self, token: &str) -> SplitFlowResult<String>;

    /// Return RFC 9728 / OAuth 2.1 Protected Resource Metadata for remote MCP clients.
    fn oauth_protected_resource_metadata(&self, public_base_url: &str) -> serde_json::Value;
}

/// 2. Deterministic Workspace & Gate Interface (Channel 1 — 0 AI Tokens).
#[async_trait]
pub trait WorkspaceManagerAdapter: Send + Sync {
    /// Fetch remote branch and create/reuse an isolated sibling `git worktree`.
    async fn prepare(
        &self,
        repo_name: &str,
        issue_number: u64,
        branch_name: &str,
        install_deps: bool,
    ) -> SplitFlowResult<WorktreeContext>;

    /// Fetch remote branch, create/reuse an isolated sibling `git worktree`, and optionally
    /// regenerate, allowlist-verify, commit, and push lockfiles with 0 AI tokens (`DD-44-01`).
    async fn prepare_with_lockfile_sync(
        &self,
        repo_name: &str,
        issue_number: u64,
        branch_name: &str,
        install_deps: bool,
        update_lockfile: bool,
        push_lockfile: bool,
    ) -> SplitFlowResult<WorkspacePrepareOutcome> {
        if push_lockfile && !update_lockfile {
            return Err(SplitFlowError::ContractViolation(
                "push_lockfile=true requires update_lockfile=true".into(),
            ));
        }
        if update_lockfile {
            return Err(SplitFlowError::Unsupported(
                "update_lockfile is not supported by this WorkspaceManagerAdapter".into(),
            ));
        }
        let worktree = self
            .prepare(repo_name, issue_number, branch_name, install_deps)
            .await?;
        Ok(WorkspacePrepareOutcome::from_worktree(worktree))
    }

    /// Read-only inspection of active worktrees, git diff summary, and recent local log files.
    async fn inspect(
        &self,
        repo_name: &str,
        issue_number: Option<u64>,
        log_relpath: Option<&str>,
        tail_lines: usize,
    ) -> SplitFlowResult<WorkspaceInspection>;

    /// Safely remove the temporary issue worktree/branch after PR merge and fast-forward `main`.
    async fn cleanup(
        &self,
        repo_name: &str,
        issue_number: u64,
        sync_main: bool,
    ) -> SplitFlowResult<serde_json::Value>;

    /// Safely remove the temporary issue worktree/branch after a verified PR merge (`DD-73-03`).
    async fn cleanup_verified_pr_merge(
        &self,
        repo_name: &str,
        issue_number: u64,
        sync_main: bool,
        _verified_merged_head_sha: Option<&str>,
    ) -> SplitFlowResult<serde_json::Value> {
        self.cleanup(repo_name, issue_number, sync_main).await
    }
}

/// 3. Local Integration Verifier & Gemini GUI Bridge Interface (Channel 2 — 0 Agy Tokens).
#[async_trait]
pub trait LocalVerifierAdapter: Send + Sync {
    /// Verifier identifier (e.g., `"cdp_probe"` or `"macos_gemini_gui"`).
    fn verifier_name(&self) -> &'static str;

    /// Track A: Launch real host (Electron + CDP / Headless Web / Backend / CLI) asynchronously.
    async fn dispatch_probe(&self, spec: IntegrationProbeSpec) -> SplitFlowResult<String>;

    /// Track B: Optional AppleScript / Accessibility bridge to local `Gemini for macOS`.
    async fn dispatch_gui_playbook(&self, spec: GuiPlaybookSpec) -> SplitFlowResult<String>;
}

/// 4. Focused Headless Coding Engine Interface (Channel 3 — Controlled Quota).
#[async_trait]
pub trait CoderEngineAdapter: Send + Sync {
    /// Coding engine kind (`Agy`, `Claude`, `Codex`, `Custom`).
    fn engine_kind(&self) -> CoderEngineKind;

    /// Validate frozen spec contract and spawn headless coding process group inside the worktree.
    async fn dispatch_coding(&self, spec: CoderTaskSpec) -> SplitFlowResult<String>;
}

/// 5. Asynchronous Process-Group Supervisor (`poll_job` & `stop_job` kill-switch).
#[async_trait]
pub trait JobSupervisor: Send + Sync {
    /// Non-blocking status, assertion results, screenshots, and log tail lookup.
    async fn poll(&self, job_id: &str, tail_lines: usize) -> SplitFlowResult<JobSnapshot>;

    /// Send `SIGTERM`/`SIGKILL` to the job's Unix process group (`pgid`) to stop token burn immediately.
    async fn stop(&self, job_id: &str, reason: &str) -> SplitFlowResult<JobSnapshot>;
}

/// 6. Optional Async Completion Notification Hook (Webhook / LINE Messaging API / Telegram).
#[async_trait]
pub trait NotificationHookAdapter: Send + Sync {
    async fn notify_job_completed(&self, snapshot: &JobSnapshot) -> SplitFlowResult<()>;
}
