use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{OsStr, OsString};
use std::io::{ErrorKind, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use splitflow_core::{
    SplitFlowError, SplitFlowResult, WorkspaceInspection, WorkspaceManagerAdapter,
    WorkspacePrepareOutcome, WorktreeContext,
};
use tokio::io::{AsyncReadExt, AsyncSeekExt};

use crate::config::{ValidatedWorkspaceConfig, WorkspaceConfig};
use crate::paths::{
    resolve_allowlisted_repo_path, resolve_issue_worktree_path, validate_and_resolve_log_path,
    validate_repo_name, verify_safe_worktree_file, ResolvedRepo,
};
use crate::runner::{CommandOutput, CommandRunner, TokioCommandRunner};

const MAX_LOG_TAIL_LINES: usize = 200;
const MAX_LOG_TAIL_BYTES: u64 = 1024 * 1024;

/// Strict root-only lockfile allowlist permitted to change during `update_lockfile=true` (`DD-44-02`).
pub const ALLOWED_LOCKFILE_RELPATHS: &[&str] = &[
    "Cargo.lock",
    "package-lock.json",
    "pnpm-lock.yaml",
    "yarn.lock",
];

/// Verify `filename` inside `worktree` is an existing, non-symlink regular file that
/// stays strictly within `worktree` (`DD-44-02`, closes `F-44-01`).
///
/// Unlike [`verify_safe_worktree_file`], this rejects symlinks pointing to **in-worktree**
/// files as well as out-of-worktree symlinks.
pub fn verify_regular_non_symlink_lockfile(worktree: &Path, filename: &str) -> SplitFlowResult<bool> {
    let candidate = worktree.join(filename);
    match std::fs::symlink_metadata(&candidate) {
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(false),
        Err(e) => {
            return Err(SplitFlowError::ContractViolation(format!(
                "failed to inspect worktree lockfile/manifest '{}': {e}",
                candidate.display()
            )));
        }
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                return Err(SplitFlowError::ContractViolation(format!(
                    "worktree file '{filename}' must be a regular file, not a symlink"
                )));
            }
            if !meta.file_type().is_file() {
                return Err(SplitFlowError::ContractViolation(format!(
                    "worktree file '{filename}' is not a regular file"
                )));
            }
        }
    }
    verify_safe_worktree_file(worktree, filename)
}

/// Audit raw `git status --porcelain=v1 -z -uall` output (WITHOUT trimming leading spaces!)
/// and return the sorted list of changed root lockfiles (`DD-44-02`).
///
/// Fails closed with [`SplitFlowError::ContractViolation`] if any path outside
/// [`ALLOWED_LOCKFILE_RELPATHS`] changed, or if any entry represents a rename/copy,
/// deletion, symlink/typechange, or unmerged conflict.
pub fn audit_lockfile_only_porcelain_z(raw_porcelain_z: &str) -> SplitFlowResult<Vec<String>> {
    if raw_porcelain_z.is_empty() {
        return Ok(Vec::new());
    }

    let mut changed = BTreeSet::new();
    let mut violations = Vec::new();
    let mut iter = raw_porcelain_z.split('\0').peekable();

    while let Some(entry) = iter.next() {
        if entry.is_empty() {
            if iter.peek().is_none() {
                break;
            }
            violations.push("malformed empty porcelain -z entry".to_string());
            continue;
        }

        let bytes = entry.as_bytes();
        if bytes.len() < 4 || bytes[2] != b' ' {
            return Err(SplitFlowError::ContractViolation(format!(
                "malformed git status --porcelain=v1 -z entry '{entry}'"
            )));
        }

        let x = bytes[0] as char;
        let y = bytes[1] as char;
        let path = &entry[3..];

        if matches!(x, 'R' | 'C') || matches!(y, 'R' | 'C') {
            let orig_path = iter.next().unwrap_or("<missing-orig>");
            violations.push(format!(
                "forbidden rename/copy status '{x}{y}' ('{orig_path}' -> '{path}')"
            ));
            continue;
        }

        if !ALLOWED_LOCKFILE_RELPATHS.contains(&path) {
            violations.push(format!("non-allowlisted path '{path}' (status '{x}{y}')"));
            continue;
        }

        if !matches!(
            (x, y),
            (' ', 'M') | ('M', ' ') | ('M', 'M') | ('?', '?') | ('A', ' ') | ('A', 'M')
        ) {
            violations.push(format!(
                "disallowed git status '{x}{y}' on allowlisted lockfile '{path}'"
            ));
            continue;
        }

        changed.insert(path.to_string());
    }

    if !violations.is_empty() {
        return Err(SplitFlowError::ContractViolation(format!(
            "lockfile sync security gate rejected unexpected changes: {}",
            violations.join("; ")
        )));
    }

    Ok(changed.into_iter().collect())
}

/// Optional hook invoked inside the blocking filesystem probe task before
/// resolving allowlisted repository paths (for deterministic timeout testing).
pub type FsProbeHook = Arc<dyn Fn(&str) + Send + Sync>;

/// Deterministic 0-Token Git worktree manager implementing [`WorkspaceManagerAdapter`].
pub struct GitWorkspaceManager {
    config: ValidatedWorkspaceConfig,
    runner: Arc<dyn CommandRunner>,
    repo_locks: Mutex<BTreeMap<PathBuf, Arc<tokio::sync::Mutex<()>>>>,
    fs_probe_hook: Option<FsProbeHook>,
}

impl GitWorkspaceManager {
    /// Validate configuration and construct a manager backed by [`TokioCommandRunner`].
    pub fn new(config: WorkspaceConfig) -> SplitFlowResult<Self> {
        Self::with_runner(config, Arc::new(TokioCommandRunner))
    }

    /// Validate configuration and construct a manager with a custom [`CommandRunner`].
    pub fn with_runner(
        config: WorkspaceConfig,
        runner: Arc<dyn CommandRunner>,
    ) -> SplitFlowResult<Self> {
        let validated = config.validate_and_build()?;
        Ok(Self::from_validated(validated, runner))
    }

    /// Construct a manager from an already validated configuration and runner.
    pub fn from_validated(
        config: ValidatedWorkspaceConfig,
        runner: Arc<dyn CommandRunner>,
    ) -> Self {
        Self {
            config,
            runner,
            repo_locks: Mutex::new(BTreeMap::new()),
            fs_probe_hook: None,
        }
    }

    /// Override the fail-fast filesystem probe timeout on this manager's validated configuration.
    pub fn with_fs_probe_timeout(mut self, timeout: Duration) -> Self {
        self.config = self.config.with_fs_probe_timeout(timeout);
        self
    }

    /// Attach a hook executed inside the blocking filesystem probe task before
    /// resolving allowlisted repository paths (for deterministic timeout testing).
    pub fn with_fs_probe_hook(mut self, hook: FsProbeHook) -> Self {
        self.fs_probe_hook = Some(hook);
        self
    }

    /// Access the validated workspace configuration.
    pub fn config(&self) -> &ValidatedWorkspaceConfig {
        &self.config
    }

    /// Resolve `repo_name` inside a bounded `spawn_blocking` task so a macOS TCC
    /// modal blocking allowlisted repo roots fails fast (`DD-59-5`).
    async fn resolve_allowlisted_repo_with_timeout(
        &self,
        repo_name: &str,
    ) -> SplitFlowResult<ResolvedRepo> {
        validate_repo_name(repo_name)?;

        let config = self.config.clone();
        let repo_name_owned = repo_name.to_string();
        let probe_timeout = self.config.fs_probe_timeout();
        let probe_hook = self.fs_probe_hook.clone();

        let handle = tokio::task::spawn_blocking(move || {
            if let Some(hook) = probe_hook {
                hook(&repo_name_owned);
            }
            resolve_allowlisted_repo_path(&config, &repo_name_owned)
        });

        match tokio::time::timeout(probe_timeout, handle).await {
            Ok(Ok(res)) => res,
            Ok(Err(join_err)) => Err(SplitFlowError::Worktree(format!(
                "filesystem probe task failed for '{repo_name}': {join_err}"
            ))),
            Err(_) => Err(SplitFlowError::Worktree(format!(
                "filesystem access to allowlisted repo roots timed out after {:?} for '{repo_name}' (likely macOS TCC prompt waiting on screen or Full Disk Access needed for splitflowd)",
                self.config.fs_probe_timeout()
            ))),
        }
    }

    fn repo_mutex(&self, canonical_repo: &Path) -> Arc<tokio::sync::Mutex<()>> {
        let mut guard = self
            .repo_locks
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard
            .entry(canonical_repo.to_path_buf())
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
            .clone()
    }

    async fn run_cmd<I, S>(
        &self,
        program: impl AsRef<OsStr>,
        args: I,
        cwd: &Path,
    ) -> SplitFlowResult<CommandOutput>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        let os_args: Vec<OsString> = args
            .into_iter()
            .map(|a| a.as_ref().to_os_string())
            .collect();
        self.runner
            .run(
                program.as_ref(),
                &os_args,
                cwd,
                self.config.command_timeout(),
            )
            .await
    }

    async fn run_git<I, S>(&self, repo_or_wt: &Path, args: I) -> SplitFlowResult<CommandOutput>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        let mut full_args: Vec<OsString> = vec![OsString::from("-C"), repo_or_wt.as_os_str().into()];
        full_args.extend(args.into_iter().map(|a| a.as_ref().to_os_string()));
        self.runner
            .run(
                OsStr::new("git"),
                &full_args,
                repo_or_wt,
                self.config.command_timeout(),
            )
            .await
    }

    async fn run_git_ok<I, S>(
        &self,
        repo_or_wt: &Path,
        args: I,
        context: &str,
    ) -> SplitFlowResult<String>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        let out = self.run_git(repo_or_wt, args).await?;
        if !out.success() {
            return Err(SplitFlowError::Worktree(format!(
                "{context} failed (exit {:?}): {}",
                out.status_code,
                out.stderr.trim()
            )));
        }
        Ok(out.stdout)
    }

    /// Confirm `canonical_repo` is a primary Git working tree (not bare, not a linked worktree).
    async fn verify_primary_git_repo(&self, canonical_repo: &Path) -> SplitFlowResult<()> {
        let inside = self
            .run_git(canonical_repo, ["rev-parse", "--is-inside-work-tree"])
            .await?;
        if !inside.success() || inside.stdout.trim() != "true" {
            return Err(SplitFlowError::Worktree(format!(
                "'{}' is not a valid Git working tree",
                canonical_repo.display()
            )));
        }

        let (git_dir, git_common_dir) = self.resolve_canonical_git_dirs(canonical_repo).await?;
        if git_dir != git_common_dir {
            return Err(SplitFlowError::Worktree(format!(
                "'{}' is a linked worktree, not a primary Git repository",
                canonical_repo.display()
            )));
        }
        Ok(())
    }

    async fn resolve_canonical_git_dirs(&self, dir: &Path) -> SplitFlowResult<(PathBuf, PathBuf)> {
        let git_dir_raw = self
            .run_git_ok(
                dir,
                ["rev-parse", "--path-format=absolute", "--git-dir"],
                "git rev-parse --git-dir",
            )
            .await?;
        let git_common_raw = self
            .run_git_ok(
                dir,
                ["rev-parse", "--path-format=absolute", "--git-common-dir"],
                "git rev-parse --git-common-dir",
            )
            .await?;

        let git_dir = std::fs::canonicalize(git_dir_raw.trim()).map_err(|e| {
            SplitFlowError::Worktree(format!(
                "failed to canonicalize git-dir '{}': {e}",
                git_dir_raw.trim()
            ))
        })?;
        let git_common_dir = std::fs::canonicalize(git_common_raw.trim()).map_err(|e| {
            SplitFlowError::Worktree(format!(
                "failed to canonicalize git-common-dir '{}': {e}",
                git_common_raw.trim()
            ))
        })?;

        Ok((git_dir, git_common_dir))
    }

    async fn current_branch_opt(&self, dir: &Path) -> SplitFlowResult<Option<String>> {
        let out = self
            .run_git(dir, ["symbolic-ref", "--quiet", "--short", "HEAD"])
            .await?;
        if out.success() {
            let trimmed = out.stdout.trim();
            if !trimmed.is_empty() {
                return Ok(Some(trimmed.to_string()));
            }
        }
        Ok(None)
    }

    async fn validate_branch_name(
        &self,
        canonical_repo: &Path,
        branch_name: &str,
    ) -> SplitFlowResult<()> {
        if branch_name.is_empty()
            || branch_name != branch_name.trim()
            || branch_name.starts_with('-')
            || branch_name == "HEAD"
            || branch_name.starts_with("refs/")
            || branch_name.contains('\0')
        {
            return Err(SplitFlowError::ContractViolation(format!(
                "invalid branch_name '{branch_name}'"
            )));
        }

        let check = self
            .run_git(
                canonical_repo,
                ["check-ref-format", "--branch", branch_name],
            )
            .await?;
        if !check.success() {
            return Err(SplitFlowError::ContractViolation(format!(
                "branch_name '{branch_name}' rejected by git check-ref-format"
            )));
        }

        if matches!(branch_name, "main" | "master") {
            return Err(SplitFlowError::ContractViolation(format!(
                "branch_name '{branch_name}' is a protected primary branch"
            )));
        }

        if let Some(primary_branch) = self.current_branch_opt(canonical_repo).await? {
            if primary_branch == branch_name {
                return Err(SplitFlowError::ContractViolation(format!(
                    "branch_name '{branch_name}' matches primary working tree branch"
                )));
            }
        }

        Ok(())
    }

    async fn rev_parse_commit_opt(
        &self,
        dir: &Path,
        rev: &str,
    ) -> SplitFlowResult<Option<String>> {
        let target = format!("{rev}^{{commit}}");
        let out = self
            .run_git(dir, ["rev-parse", "--verify", "--quiet", &target])
            .await?;
        if out.success() {
            let sha = assert_40_hex(&out.stdout, rev)?;
            Ok(Some(sha))
        } else {
            Ok(None)
        }
    }

    async fn is_ancestor(
        &self,
        canonical_repo: &Path,
        ancestor: &str,
        descendant: &str,
    ) -> SplitFlowResult<bool> {
        let out = self
            .run_git(
                canonical_repo,
                ["merge-base", "--is-ancestor", ancestor, descendant],
            )
            .await?;
        Ok(out.success())
    }

    /// Resolve `(default_base_ref, default_branch_short)` after `git fetch --prune origin`.
    async fn resolve_default_base_ref(
        &self,
        canonical_repo: &Path,
    ) -> SplitFlowResult<(String, String)> {
        let sym = self
            .run_git(
                canonical_repo,
                [
                    "symbolic-ref",
                    "--quiet",
                    "--short",
                    "refs/remotes/origin/HEAD",
                ],
            )
            .await?;
        if sym.success() {
            let short = sym.stdout.trim();
            if let Some(branch) = short.strip_prefix("origin/") {
                let full_ref = format!("refs/remotes/{short}");
                if self
                    .rev_parse_commit_opt(canonical_repo, &full_ref)
                    .await?
                    .is_some()
                {
                    return Ok((full_ref, branch.to_string()));
                }
            }
        }

        for candidate in ["main", "master"] {
            let full_ref = format!("refs/remotes/origin/{candidate}");
            if self
                .rev_parse_commit_opt(canonical_repo, &full_ref)
                .await?
                .is_some()
            {
                return Ok((full_ref, candidate.to_string()));
            }
        }

        if let Some(primary_branch) = self.current_branch_opt(canonical_repo).await? {
            let full_ref = format!("refs/remotes/origin/{primary_branch}");
            if self
                .rev_parse_commit_opt(canonical_repo, &full_ref)
                .await?
                .is_some()
            {
                return Ok((full_ref, primary_branch));
            }
        }

        Err(SplitFlowError::Worktree(format!(
            "unable to resolve default remote base ref for '{}'",
            canonical_repo.display()
        )))
    }

    async fn list_worktrees(&self, canonical_repo: &Path) -> SplitFlowResult<Vec<WorktreeEntry>> {
        let stdout = self
            .run_git_ok(
                canonical_repo,
                ["worktree", "list", "--porcelain"],
                "git worktree list --porcelain",
            )
            .await?;
        Ok(parse_worktree_list_porcelain(&stdout))
    }

    async fn resolve_safe_branch_plan(
        &self,
        canonical_repo: &Path,
        target_path: &Path,
        branch_name: &str,
        default_base_ref: &str,
        entries: &[WorktreeEntry],
    ) -> SplitFlowResult<BranchPlan> {
        for entry in entries {
            if entry.canonical_path != target_path && entry.branch_short() == Some(branch_name) {
                return Err(SplitFlowError::Worktree(format!(
                    "branch '{branch_name}' is already checked out in worktree '{}'",
                    entry.canonical_path.display()
                )));
            }
        }

        let local_ref = format!("refs/heads/{branch_name}");
        let remote_ref = format!("refs/remotes/origin/{branch_name}");
        let local_tip = self.rev_parse_commit_opt(canonical_repo, &local_ref).await?;
        let remote_tip = self
            .rev_parse_commit_opt(canonical_repo, &remote_ref)
            .await?;

        match (local_tip, remote_tip) {
            (None, None) => Ok(BranchPlan::CreateNew(default_base_ref.to_string())),
            (None, Some(_)) => Ok(BranchPlan::CreateNew(remote_ref)),
            (Some(_), None) => Ok(BranchPlan::UseExistingLocal),
            (Some(local_sha), Some(remote_sha)) => {
                if local_sha == remote_sha
                    || self
                        .is_ancestor(canonical_repo, &remote_sha, &local_sha)
                        .await?
                {
                    Ok(BranchPlan::UseExistingLocal)
                } else if self
                    .is_ancestor(canonical_repo, &local_sha, &remote_sha)
                    .await?
                {
                    Ok(BranchPlan::FastForwardToRemote(remote_ref))
                } else {
                    Err(SplitFlowError::Worktree(format!(
                        "local branch '{branch_name}' ({local_sha}) and remote '{remote_ref}' ({remote_sha}) have diverged; refusing to overwrite local commits"
                    )))
                }
            }
        }
    }

    async fn install_frozen_dependencies(&self, target_path: &Path) -> SplitFlowResult<()> {
        if verify_safe_worktree_file(target_path, "Cargo.lock")? {
            let out = self
                .run_cmd("cargo", ["fetch", "--locked"], target_path)
                .await?;
            if !out.success() {
                return Err(SplitFlowError::Worktree(format!(
                    "cargo fetch --locked failed (exit {:?}): {}",
                    out.status_code,
                    out.stderr.trim()
                )));
            }
        }

        if verify_safe_worktree_file(target_path, "pnpm-lock.yaml")? {
            let out = self
                .run_cmd("pnpm", ["install", "--frozen-lockfile"], target_path)
                .await?;
            if !out.success() {
                return Err(SplitFlowError::Worktree(format!(
                    "pnpm install --frozen-lockfile failed (exit {:?}): {}",
                    out.status_code,
                    out.stderr.trim()
                )));
            }
        } else if verify_safe_worktree_file(target_path, "package-lock.json")? {
            let out = self.run_cmd("npm", ["ci"], target_path).await?;
            if !out.success() {
                return Err(SplitFlowError::Worktree(format!(
                    "npm ci failed (exit {:?}): {}",
                    out.status_code,
                    out.stderr.trim()
                )));
            }
        } else if verify_safe_worktree_file(target_path, "yarn.lock")? {
            let out = self
                .run_cmd("yarn", ["install", "--frozen-lockfile"], target_path)
                .await?;
            if !out.success() {
                return Err(SplitFlowError::Worktree(format!(
                    "yarn install --frozen-lockfile failed (exit {:?}): {}",
                    out.status_code,
                    out.stderr.trim()
                )));
            }
        }

        if verify_safe_worktree_file(target_path, "uv.lock")? {
            let out = self
                .run_cmd("uv", ["sync", "--frozen"], target_path)
                .await?;
            if !out.success() {
                return Err(SplitFlowError::Worktree(format!(
                    "uv sync --frozen failed (exit {:?}): {}",
                    out.status_code,
                    out.stderr.trim()
                )));
            }
        }

        Ok(())
    }

    /// 4-stage offline Git merge oracle verifying `tip` has landed in `default_base_ref` (`DD-5`).
    async fn verify_merged_into_remote_base(
        &self,
        canonical_repo: &Path,
        default_base_ref: &str,
        tip: &str,
    ) -> SplitFlowResult<()> {
        // Stage A: Ancestor / Standard Merge / Untouched Worktree
        if self.is_ancestor(canonical_repo, tip, default_base_ref).await? {
            return Ok(());
        }

        // Stage B: Rebase / Single-Commit Patch-ID
        let cherry = self
            .run_git(canonical_repo, ["cherry", default_base_ref, tip])
            .await?;
        if cherry.success()
            && !cherry
                .stdout
                .lines()
                .any(|line| line.trim_start().starts_with('+'))
        {
            return Ok(());
        }

        // Stage C: Multi-Commit Squash-Merge Synthetic Patch-ID
        let mb_out = self
            .run_git(canonical_repo, ["merge-base", default_base_ref, tip])
            .await?;
        if mb_out.success() {
            let mb = mb_out.stdout.trim();
            if !mb.is_empty() {
                let tip_tree_out = self
                    .run_git(canonical_repo, ["rev-parse", &format!("{tip}^{{tree}}")])
                    .await?;
                let mb_tree_out = self
                    .run_git(canonical_repo, ["rev-parse", &format!("{mb}^{{tree}}")])
                    .await?;
                if tip_tree_out.success() && mb_tree_out.success() {
                    let tip_tree = tip_tree_out.stdout.trim();
                    let mb_tree = mb_tree_out.stdout.trim();
                    if tip_tree == mb_tree {
                        return Ok(());
                    }

                    let synth_out = self
                        .run_git(
                            canonical_repo,
                            [
                                "-c",
                                "user.name=SplitFlow",
                                "-c",
                                "user.email=splitflow@local",
                                "commit-tree",
                                tip_tree,
                                "-p",
                                mb,
                                "-m",
                                "splitflow-squash-check",
                            ],
                        )
                        .await?;
                    if synth_out.success() {
                        let synth = synth_out.stdout.trim();
                        if !synth.is_empty() {
                            let synth_cherry = self
                                .run_git(canonical_repo, ["cherry", default_base_ref, synth])
                                .await?;
                            if synth_cherry.success() {
                                let has_minus = synth_cherry
                                    .stdout
                                    .lines()
                                    .any(|line| line.trim_start().starts_with("- "));
                                let has_plus = synth_cherry
                                    .stdout
                                    .lines()
                                    .any(|line| line.trim_start().starts_with('+'));
                                if has_minus && !has_plus {
                                    return Ok(());
                                }
                            }
                        }
                    }
                }
            }
        }

        // Stage D: 3-Way Tree Equivalence Fallback
        let merge_tree_out = self
            .run_git(
                canonical_repo,
                ["merge-tree", "--write-tree", default_base_ref, tip],
            )
            .await?;
        if merge_tree_out.success() {
            if let Some(merged_tree) = merge_tree_out.stdout.lines().next().map(str::trim) {
                let base_tree_out = self
                    .run_git(
                        canonical_repo,
                        ["rev-parse", &format!("{default_base_ref}^{{tree}}")],
                    )
                    .await?;
                if base_tree_out.success() && merged_tree == base_tree_out.stdout.trim() {
                    return Ok(());
                }
            }
        }

        // Stage E: Historical First-Parent Squash-Tree Equivalence (`DD-73-03`)
        let log_out = self
            .run_git(
                canonical_repo,
                [
                    "log",
                    "--first-parent",
                    "-n",
                    "20",
                    "--format=%H:%P:%T",
                    default_base_ref,
                ],
            )
            .await?;
        if log_out.success() {
            for line in log_out.stdout.lines() {
                let mut parts = line.trim().split(':');
                let (Some(_commit_sha), Some(parent_sha), Some(tree_sha), None) =
                    (parts.next(), parts.next(), parts.next(), parts.next())
                else {
                    continue;
                };
                if !is_valid_40_hex(parent_sha) || !is_valid_40_hex(tree_sha) {
                    continue;
                }
                let mt_out = self
                    .run_git(
                        canonical_repo,
                        ["merge-tree", "--write-tree", parent_sha, tip],
                    )
                    .await?;
                if mt_out.success() {
                    if let Some(merged_tree) = mt_out.stdout.lines().next().map(str::trim) {
                        if merged_tree == tree_sha {
                            return Ok(());
                        }
                    }
                }
            }
        }

        Err(SplitFlowError::Worktree(format!(
            "refusing cleanup: commit '{tip}' is not merged into '{default_base_ref}'"
        )))
    }

    fn select_lockfile_update_commands(
        target_path: &Path,
    ) -> SplitFlowResult<Vec<(&'static str, Vec<&'static str>)>> {
        let mut commands: Vec<(&'static str, Vec<&'static str>)> = Vec::new();

        // Tier 1: existing root lockfiles (regular non-symlink verified).
        if verify_regular_non_symlink_lockfile(target_path, "Cargo.lock")? {
            commands.push(("cargo", vec!["generate-lockfile"]));
        }
        if verify_regular_non_symlink_lockfile(target_path, "pnpm-lock.yaml")? {
            commands.push(("pnpm", vec!["install", "--no-frozen-lockfile", "--ignore-scripts"]));
        } else if verify_regular_non_symlink_lockfile(target_path, "package-lock.json")? {
            commands.push(("npm", vec!["install", "--package-lock-only", "--ignore-scripts"]));
        } else if verify_regular_non_symlink_lockfile(target_path, "yarn.lock")? {
            commands.push(("yarn", vec!["install", "--ignore-scripts"]));
        }

        // Tier 2: bootstrap fallback only when none of the 4 lockfiles exist yet.
        if commands.is_empty() {
            if verify_regular_non_symlink_lockfile(target_path, "Cargo.toml")? {
                commands.push(("cargo", vec!["generate-lockfile"]));
            }
            if verify_regular_non_symlink_lockfile(target_path, "pnpm-workspace.yaml")? {
                commands.push(("pnpm", vec!["install", "--no-frozen-lockfile", "--ignore-scripts"]));
            } else if verify_regular_non_symlink_lockfile(target_path, "package.json")? {
                commands.push(("npm", vec!["install", "--package-lock-only", "--ignore-scripts"]));
            }
        }

        if commands.is_empty() {
            return Err(SplitFlowError::Worktree(
                "update_lockfile=true found no supported lockfile or manifest (Cargo.lock, pnpm-lock.yaml, package-lock.json, yarn.lock) in worktree".into(),
            ));
        }

        Ok(commands)
    }

    async fn sync_and_seal_lockfiles(
        &self,
        target_path: &Path,
        issue_number: u64,
        branch_name: &str,
        default_branch: &str,
        push_lockfile: bool,
    ) -> SplitFlowResult<(Vec<String>, Option<String>, bool)> {
        if matches!(branch_name, "main" | "master") || branch_name == default_branch {
            return Err(SplitFlowError::ContractViolation(format!(
                "refusing lockfile sync on protected branch '{branch_name}'"
            )));
        }

        let pre_status = self
            .run_git_ok(
                target_path,
                ["status", "--porcelain=v1", "-z", "-uall"],
                "git status pre-lockfile-sync",
            )
            .await?;
        if !pre_status.is_empty() {
            return Err(SplitFlowError::Worktree(format!(
                "worktree '{}' has uncommitted or untracked changes before lockfile sync",
                target_path.display()
            )));
        }

        let commands = Self::select_lockfile_update_commands(target_path)?;
        for (prog, cmd_args) in commands {
            let out = self.run_cmd(prog, &cmd_args, target_path).await?;
            if !out.success() {
                return Err(SplitFlowError::Worktree(format!(
                    "{prog} {} failed (exit {:?}): {}",
                    cmd_args.join(" "),
                    out.status_code,
                    out.stderr.trim()
                )));
            }
        }

        let post_status = self
            .run_git_ok(
                target_path,
                ["status", "--porcelain=v1", "-z", "-uall"],
                "git status post-lockfile-sync",
            )
            .await?;
        let updated_lockfiles = audit_lockfile_only_porcelain_z(&post_status)?;
        for rel in &updated_lockfiles {
            if !verify_regular_non_symlink_lockfile(target_path, rel)? {
                return Err(SplitFlowError::ContractViolation(format!(
                    "updated lockfile '{rel}' disappeared or is not a regular file"
                )));
            }
        }

        if updated_lockfiles.is_empty() {
            if push_lockfile {
                return self
                    .maybe_push_pending_lockfile_commits(
                        target_path,
                        issue_number,
                        branch_name,
                        default_branch,
                    )
                    .await;
            }
            return Ok((Vec::new(), None, false));
        }

        let mut add_args = Vec::with_capacity(2 + updated_lockfiles.len());
        add_args.push("add".to_string());
        add_args.push("--".to_string());
        add_args.extend(updated_lockfiles.iter().cloned());
        self.run_git_ok(target_path, &add_args, "git add allowlisted lockfiles")
            .await?;

        let cached_raw = self
            .run_git_ok(
                target_path,
                ["diff", "--cached", "--name-only", "-z"],
                "git diff --cached --name-only",
            )
            .await?;
        let cached_files: Vec<String> = cached_raw
            .split('\0')
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        if cached_files != updated_lockfiles {
            return Err(SplitFlowError::ContractViolation(format!(
                "staged lockfile set {cached_files:?} differs from verified lockfile set {updated_lockfiles:?}"
            )));
        }

        let name_out = self
            .run_git(target_path, ["config", "--get", "user.name"])
            .await?;
        let email_out = self
            .run_git(target_path, ["config", "--get", "user.email"])
            .await?;
        let has_identity = name_out.success()
            && !name_out.stdout.trim().is_empty()
            && email_out.success()
            && !email_out.stdout.trim().is_empty();

        let commit_msg = format!(
            "chore(deps): sync lockfile ({}) [Refs #{issue_number}]",
            updated_lockfiles.join(", ")
        );
        let mut commit_args: Vec<String> = Vec::new();
        if !has_identity {
            commit_args.push("-c".into());
            commit_args.push("user.name=splitflowd".into());
            commit_args.push("-c".into());
            commit_args.push("user.email=splitflowd@localhost".into());
        }
        commit_args.push("commit".into());
        commit_args.push("-m".into());
        commit_args.push(commit_msg);
        self.run_git_ok(target_path, &commit_args, "git commit lockfiles")
            .await?;

        let commit_sha = assert_40_hex(
            &self
                .run_git_ok(
                    target_path,
                    ["rev-parse", "--verify", "HEAD^{commit}"],
                    "git rev-parse lockfile HEAD",
                )
                .await?,
            "lockfile_commit",
        )?;

        let mut pushed = false;
        if push_lockfile {
            if matches!(branch_name, "main" | "master") || branch_name == default_branch {
                return Err(SplitFlowError::ContractViolation(format!(
                    "refusing lockfile push to protected branch '{branch_name}'"
                )));
            }
            let refspec = format!("HEAD:refs/heads/{branch_name}");
            self.run_git_ok(
                target_path,
                ["push", "origin", &refspec],
                "git push lockfile commit",
            )
            .await?;
            pushed = true;
        }

        Ok((updated_lockfiles, Some(commit_sha), pushed))
    }

    /// Retry pushing an already-committed local lockfile-only commit when a prior
    /// `git push` failed transiently and a subsequent `workspace_prepare(update_lockfile=true, push_lockfile=true)`
    /// sees an empty working-tree diff.
    async fn maybe_push_pending_lockfile_commits(
        &self,
        target_path: &Path,
        issue_number: u64,
        branch_name: &str,
        default_branch: &str,
    ) -> SplitFlowResult<(Vec<String>, Option<String>, bool)> {
        if matches!(branch_name, "main" | "master") || branch_name == default_branch {
            return Err(SplitFlowError::ContractViolation(format!(
                "refusing lockfile push to protected branch '{branch_name}'"
            )));
        }

        let head_sha = assert_40_hex(
            &self
                .run_git_ok(
                    target_path,
                    ["rev-parse", "--verify", "HEAD^{commit}"],
                    "git rev-parse HEAD for pending lockfile push",
                )
                .await?,
            "pending lockfile HEAD",
        )?;

        let remote_branch_ref = format!("refs/remotes/origin/{branch_name}^{{commit}}");
        let remote_out = self
            .run_git(target_path, ["rev-parse", "--verify", &remote_branch_ref])
            .await?;

        let base_sha = if remote_out.success() {
            let r_sha = assert_40_hex(&remote_out.stdout, "origin branch tip")?;
            if r_sha == head_sha {
                return Ok((Vec::new(), None, false));
            }
            let anc = self
                .run_git(
                    target_path,
                    ["merge-base", "--is-ancestor", &r_sha, &head_sha],
                )
                .await?;
            if !anc.success() {
                return Ok((Vec::new(), None, false));
            }
            r_sha
        } else {
            let default_remote_ref = format!("refs/remotes/origin/{default_branch}");
            let mb_out = self
                .run_git(target_path, ["merge-base", &head_sha, &default_remote_ref])
                .await?;
            if !mb_out.success() {
                return Ok((Vec::new(), None, false));
            }
            let mb_sha = assert_40_hex(&mb_out.stdout, "merge-base with default branch")?;
            if mb_sha == head_sha {
                return Ok((Vec::new(), None, false));
            }
            mb_sha
        };

        let range = format!("{base_sha}..{head_sha}");
        let subjects_raw = self
            .run_git_ok(
                target_path,
                ["log", "--format=%s", &range],
                "git log pending lockfile subjects",
            )
            .await?;
        let expected_suffix = format!("[Refs #{issue_number}]");
        let subjects: Vec<&str> = subjects_raw
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .collect();
        if subjects.is_empty()
            || !subjects.iter().all(|subj| {
                subj.starts_with("chore(deps): sync lockfile (") && subj.ends_with(&expected_suffix)
            })
        {
            return Ok((Vec::new(), None, false));
        }

        let diff_raw = self
            .run_git_ok(
                target_path,
                ["diff", "--name-status", "-z", &range],
                "git diff pending lockfile range",
            )
            .await?;
        let tokens: Vec<&str> = diff_raw.split('\0').filter(|t| !t.is_empty()).collect();
        if tokens.is_empty() || tokens.len() % 2 != 0 {
            return Ok((Vec::new(), None, false));
        }

        let mut pending_files = BTreeSet::new();
        for pair in tokens.chunks_exact(2) {
            let status = pair[0];
            let relpath = pair[1];
            if !matches!(status, "A" | "M")
                || !ALLOWED_LOCKFILE_RELPATHS.contains(&relpath)
                || !verify_regular_non_symlink_lockfile(target_path, relpath)?
            {
                return Ok((Vec::new(), None, false));
            }
            pending_files.insert(relpath.to_owned());
        }
        if pending_files.is_empty() {
            return Ok((Vec::new(), None, false));
        }

        let refspec = format!("HEAD:refs/heads/{branch_name}");
        self.run_git_ok(
            target_path,
            ["push", "origin", &refspec],
            "git push pending lockfile commit",
        )
        .await?;

        Ok((
            pending_files.into_iter().collect(),
            Some(head_sha),
            true,
        ))
    }

    async fn cleanup_inner(
        &self,
        repo_name: &str,
        issue_number: u64,
        sync_main: bool,
        verified_merged_head_sha: Option<&str>,
    ) -> SplitFlowResult<serde_json::Value> {
        let resolved = self.resolve_allowlisted_repo_with_timeout(repo_name).await?;
        let repo_lock = self.repo_mutex(&resolved.canonical_repo);
        let _repo_guard = repo_lock.lock().await;

        self.verify_primary_git_repo(&resolved.canonical_repo)
            .await?;
        let target_path = resolve_issue_worktree_path(
            &resolved,
            repo_name,
            issue_number,
            self.config.worktree_prefix(),
        )?;

        self.run_git_ok(
            &resolved.canonical_repo,
            ["fetch", "--prune", "origin"],
            "git fetch --prune origin",
        )
        .await?;
        let (default_base_ref, default_branch) = self
            .resolve_default_base_ref(&resolved.canonical_repo)
            .await?;

        let entries = self.list_worktrees(&resolved.canonical_repo).await?;
        if entries
            .first()
            .is_some_and(|primary| primary.canonical_path == target_path)
        {
            return Err(SplitFlowError::ContractViolation(format!(
                "refusing to delete primary repository worktree '{}'",
                target_path.display()
            )));
        }

        let mut worktree_removed = false;
        let mut deleted_branch: Option<String> = None;

        if target_path.exists() {
            let linked = entries
                .iter()
                .skip(1)
                .find(|e| e.canonical_path == target_path)
                .ok_or_else(|| {
                    SplitFlowError::Worktree(format!(
                        "refusing cleanup: '{}' is not a registered linked worktree of '{}'",
                        target_path.display(),
                        resolved.canonical_repo.display()
                    ))
                })?
                .clone();

            let status = self
                .run_git_ok(&target_path, ["status", "--porcelain"], "git status")
                .await?;
            if !status.trim().is_empty() {
                return Err(SplitFlowError::Worktree(format!(
                    "refusing cleanup: worktree '{}' has uncommitted or untracked changes",
                    target_path.display()
                )));
            }

            let tip = assert_40_hex(
                &self
                    .run_git_ok(
                        &target_path,
                        ["rev-parse", "--verify", "HEAD^{commit}"],
                        "git rev-parse HEAD",
                    )
                    .await?,
                "HEAD",
            )?;

            let verified_by_pr_head = verified_merged_head_sha
                .map(str::trim)
                .filter(|sha| is_valid_40_hex(sha))
                .is_some_and(|expected| tip.eq_ignore_ascii_case(expected));
            if !verified_by_pr_head {
                self.verify_merged_into_remote_base(
                    &resolved.canonical_repo,
                    &default_base_ref,
                    &tip,
                )
                .await?;
            }

            // Non-forced removal preserves Git's native clean-tree guard as defense-in-depth.
            let remove_args: Vec<OsString> = vec![
                "worktree".into(),
                "remove".into(),
                "--".into(),
                target_path.as_os_str().into(),
            ];
            self.run_git_ok(
                &resolved.canonical_repo,
                remove_args,
                "git worktree remove",
            )
            .await?;
            worktree_removed = true;

            self.run_git_ok(
                &resolved.canonical_repo,
                ["worktree", "prune"],
                "git worktree prune",
            )
            .await?;

            if let Some(branch) = linked.branch_short() {
                let primary_branch = self.current_branch_opt(&resolved.canonical_repo).await?;
                let is_protected = branch == default_branch
                    || branch == "main"
                    || branch == "master"
                    || primary_branch.as_deref() == Some(branch);
                if !is_protected {
                    self.run_git_ok(
                        &resolved.canonical_repo,
                        ["branch", "-D", "--", branch],
                        "git branch -D",
                    )
                    .await?;
                    deleted_branch = Some(branch.to_string());
                }
            }
        } else {
            self.run_git_ok(
                &resolved.canonical_repo,
                ["worktree", "prune"],
                "git worktree prune",
            )
            .await?;
        }

        if sync_main {
            let primary_branch = self
                .current_branch_opt(&resolved.canonical_repo)
                .await?
                .ok_or_else(|| {
                    SplitFlowError::Worktree(format!(
                        "cannot sync_main: primary repository '{}' is in detached HEAD state",
                        resolved.canonical_repo.display()
                    ))
                })?;
            if primary_branch != default_branch {
                return Err(SplitFlowError::Worktree(format!(
                    "cannot sync_main: primary repository '{}' is on '{}', expected default branch '{}'",
                    resolved.canonical_repo.display(),
                    primary_branch,
                    default_branch
                )));
            }
            self.run_git_ok(
                &resolved.canonical_repo,
                ["pull", "--ff-only", "origin", &primary_branch],
                "git pull --ff-only",
            )
            .await?;
        }

        let main_head_commit = assert_40_hex(
            &self
                .run_git_ok(
                    &resolved.canonical_repo,
                    ["rev-parse", "--verify", "HEAD^{commit}"],
                    "git rev-parse HEAD",
                )
                .await?,
            "main_head_commit",
        )?;

        Ok(serde_json::json!({
            "repo_name": repo_name,
            "issue_number": issue_number,
            "worktree_path": target_path.to_string_lossy(),
            "worktree_removed": worktree_removed,
            "deleted_branch": deleted_branch,
            "pruned": true,
            "synced_main": sync_main,
            "main_head_commit": main_head_commit,
        }))
    }
}

#[async_trait]
impl WorkspaceManagerAdapter for GitWorkspaceManager {
    async fn prepare(
        &self,
        repo_name: &str,
        issue_number: u64,
        branch_name: &str,
        install_deps: bool,
    ) -> SplitFlowResult<WorktreeContext> {
        let outcome = self
            .prepare_with_lockfile_sync(repo_name, issue_number, branch_name, install_deps, false, false)
            .await?;
        Ok(outcome.worktree)
    }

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

        let resolved = self.resolve_allowlisted_repo_with_timeout(repo_name).await?;
        let repo_lock = self.repo_mutex(&resolved.canonical_repo);
        let _repo_guard = repo_lock.lock().await;

        self.verify_primary_git_repo(&resolved.canonical_repo)
            .await?;
        let target_path = resolve_issue_worktree_path(
            &resolved,
            repo_name,
            issue_number,
            self.config.worktree_prefix(),
        )?;
        self.validate_branch_name(&resolved.canonical_repo, branch_name)
            .await?;

        self.run_git_ok(
            &resolved.canonical_repo,
            ["fetch", "--prune", "origin"],
            "git fetch --prune origin",
        )
        .await?;
        let (default_base_ref, default_branch) = self
            .resolve_default_base_ref(&resolved.canonical_repo)
            .await?;
        if branch_name == default_branch {
            return Err(SplitFlowError::ContractViolation(format!(
                "branch_name '{branch_name}' matches remote default branch '{default_branch}'"
            )));
        }

        if !target_path.exists() {
            self.run_git_ok(
                &resolved.canonical_repo,
                ["worktree", "prune"],
                "git worktree prune",
            )
            .await?;
            let entries = self.list_worktrees(&resolved.canonical_repo).await?;
            let plan = self
                .resolve_safe_branch_plan(
                    &resolved.canonical_repo,
                    &target_path,
                    branch_name,
                    &default_base_ref,
                    &entries,
                )
                .await?;

            let target_os = target_path.as_os_str();
            match plan {
                BranchPlan::CreateNew(start_ref) => {
                    let args: Vec<OsString> = vec![
                        "worktree".into(),
                        "add".into(),
                        "-b".into(),
                        branch_name.into(),
                        "--".into(),
                        target_os.into(),
                        start_ref.into(),
                    ];
                    self.run_git_ok(&resolved.canonical_repo, args, "git worktree add -b")
                        .await?;
                }
                BranchPlan::UseExistingLocal => {
                    let args: Vec<OsString> = vec![
                        "worktree".into(),
                        "add".into(),
                        "--".into(),
                        target_os.into(),
                        branch_name.into(),
                    ];
                    self.run_git_ok(&resolved.canonical_repo, args, "git worktree add")
                        .await?;
                }
                BranchPlan::FastForwardToRemote(remote_ref) => {
                    let args: Vec<OsString> = vec![
                        "worktree".into(),
                        "add".into(),
                        "-B".into(),
                        branch_name.into(),
                        "--".into(),
                        target_os.into(),
                        remote_ref.into(),
                    ];
                    self.run_git_ok(&resolved.canonical_repo, args, "git worktree add -B")
                        .await?;
                }
            }
        } else {
            let entries = self.list_worktrees(&resolved.canonical_repo).await?;
            let linked = entries
                .iter()
                .skip(1)
                .find(|e| e.canonical_path == target_path)
                .ok_or_else(|| {
                    SplitFlowError::Worktree(format!(
                        "existing path '{}' is not a registered linked worktree of '{}'",
                        target_path.display(),
                        resolved.canonical_repo.display()
                    ))
                })?
                .clone();

            let status = self
                .run_git_ok(&target_path, ["status", "--porcelain"], "git status")
                .await?;
            if !status.trim().is_empty() {
                return Err(SplitFlowError::Worktree(format!(
                    "existing worktree '{}' has uncommitted or untracked changes",
                    target_path.display()
                )));
            }

            if linked.detached {
                let current_head = assert_40_hex(
                    &self
                        .run_git_ok(
                            &target_path,
                            ["rev-parse", "--verify", "HEAD^{commit}"],
                            "git rev-parse HEAD",
                        )
                        .await?,
                    "HEAD",
                )?;
                let refs = self
                    .run_git_ok(
                        &resolved.canonical_repo,
                        [
                            "for-each-ref",
                            "--contains",
                            &current_head,
                            "refs/heads/",
                            "refs/remotes/origin/",
                        ],
                        "git for-each-ref --contains",
                    )
                    .await?;
                if refs.trim().is_empty() {
                    return Err(SplitFlowError::Worktree(format!(
                        "detached HEAD ({current_head}) in '{}' is not reachable from any local or origin branch",
                        target_path.display()
                    )));
                }
            }

            let plan = self
                .resolve_safe_branch_plan(
                    &resolved.canonical_repo,
                    &target_path,
                    branch_name,
                    &default_base_ref,
                    &entries,
                )
                .await?;

            if linked.branch_short() == Some(branch_name) {
                match plan {
                    BranchPlan::UseExistingLocal => {}
                    BranchPlan::FastForwardToRemote(remote_ref) => {
                        self.run_git_ok(
                            &target_path,
                            ["merge", "--ff-only", &remote_ref],
                            "git merge --ff-only",
                        )
                        .await?;
                    }
                    BranchPlan::CreateNew(_) => {}
                }
            } else {
                match plan {
                    BranchPlan::CreateNew(start_ref) => {
                        self.run_git_ok(
                            &target_path,
                            ["checkout", "-b", branch_name, &start_ref],
                            "git checkout -b",
                        )
                        .await?;
                    }
                    BranchPlan::UseExistingLocal => {
                        self.run_git_ok(&target_path, ["checkout", branch_name], "git checkout")
                            .await?;
                    }
                    BranchPlan::FastForwardToRemote(remote_ref) => {
                        self.run_git_ok(
                            &target_path,
                            ["checkout", "-B", branch_name, &remote_ref],
                            "git checkout -B",
                        )
                        .await?;
                    }
                }
            }
        }

        let (updated_lockfiles, lockfile_commit, lockfile_pushed) = if update_lockfile {
            self.sync_and_seal_lockfiles(
                &target_path,
                issue_number,
                branch_name,
                &default_branch,
                push_lockfile,
            )
            .await?
        } else {
            (Vec::new(), None, false)
        };

        let head_commit = assert_40_hex(
            &self
                .run_git_ok(
                    &target_path,
                    ["rev-parse", "--verify", "HEAD^{commit}"],
                    "git rev-parse HEAD",
                )
                .await?,
            "head_commit",
        )?;

        let merge_base_out = self
            .run_git(&target_path, ["merge-base", &default_base_ref, "HEAD"])
            .await?;
        let base_commit = if merge_base_out.success() {
            assert_40_hex(&merge_base_out.stdout, "base_commit")?
        } else {
            let fallback = self
                .run_git_ok(
                    &target_path,
                    [
                        "rev-parse",
                        "--verify",
                        &format!("{default_base_ref}^{{commit}}"),
                    ],
                    "git rev-parse default_base_ref",
                )
                .await?;
            assert_40_hex(&fallback, "base_commit")?
        };

        if install_deps {
            self.install_frozen_dependencies(&target_path).await?;
        }

        if let Some(checker) = self.config.workflow_checker_bin() {
            let args: Vec<OsString> = vec![
                "--worktree".into(),
                target_path.as_os_str().into(),
                "--issue".into(),
                issue_number.to_string().into(),
                "--repo".into(),
                repo_name.into(),
            ];
            let out = self.run_cmd(checker, args, &target_path).await?;
            if !out.success() {
                return Err(SplitFlowError::ContractViolation(format!(
                    "workflow checker '{}' failed (exit {:?}): {}",
                    checker.display(),
                    out.status_code,
                    out.stderr.trim()
                )));
            }
        }

        Ok(WorkspacePrepareOutcome {
            worktree: WorktreeContext {
                repo_name: repo_name.to_string(),
                issue_number,
                branch_name: branch_name.to_string(),
                worktree_path: target_path,
                base_commit,
                head_commit,
            },
            updated_lockfiles,
            lockfile_commit,
            lockfile_pushed,
        })
    }

    async fn inspect(
        &self,
        repo_name: &str,
        issue_number: Option<u64>,
        log_relpath: Option<&str>,
        tail_lines: usize,
    ) -> SplitFlowResult<WorkspaceInspection> {
        let resolved = self.resolve_allowlisted_repo_with_timeout(repo_name).await?;
        self.verify_primary_git_repo(&resolved.canonical_repo)
            .await?;

        let entries = self.list_worktrees(&resolved.canonical_repo).await?;
        let active_worktrees: Vec<String> = entries
            .iter()
            .map(WorktreeEntry::display_summary)
            .collect();

        let target_dir = match issue_number {
            Some(0) => {
                return Err(SplitFlowError::ContractViolation(
                    "issue_number must be >= 1".into(),
                ));
            }
            None => resolved.canonical_repo.clone(),
            Some(n) => {
                let target_path = resolve_issue_worktree_path(
                    &resolved,
                    repo_name,
                    n,
                    self.config.worktree_prefix(),
                )?;
                if !target_path.exists() {
                    if log_relpath.is_some() {
                        return Err(SplitFlowError::Worktree(
                            "cannot read log_relpath: issue worktree does not exist".into(),
                        ));
                    }
                    return Ok(WorkspaceInspection {
                        repo_name: repo_name.to_string(),
                        issue_number: Some(n),
                        active_worktrees,
                        head_commit: None,
                        diff_stat: None,
                        log_tail: Vec::new(),
                    });
                }
                if !entries.iter().any(|e| e.canonical_path == target_path) {
                    return Err(SplitFlowError::Worktree(format!(
                        "directory '{}' is not a registered worktree of '{}'",
                        target_path.display(),
                        resolved.canonical_repo.display()
                    )));
                }
                target_path
            }
        };

        let head_commit = Some(assert_40_hex(
            &self
                .run_git_ok(
                    &target_dir,
                    ["rev-parse", "--verify", "HEAD^{commit}"],
                    "git rev-parse HEAD",
                )
                .await?,
            "head_commit",
        )?);

        let diff_stat_raw = self
            .run_git_ok(&target_dir, ["diff", "--stat", "HEAD"], "git diff --stat")
            .await?;
        let diff_stat = Some(diff_stat_raw.trim().to_string());

        let log_tail = match log_relpath {
            None => Vec::new(),
            Some(raw_rel) => {
                let (canonical_git_dir, canonical_git_common_dir) =
                    self.resolve_canonical_git_dirs(&target_dir).await?;
                let canonical_log = validate_and_resolve_log_path(
                    &target_dir,
                    raw_rel,
                    &canonical_git_dir,
                    &canonical_git_common_dir,
                )?;
                read_bounded_tail(&canonical_log, tail_lines.min(MAX_LOG_TAIL_LINES)).await?
            }
        };

        Ok(WorkspaceInspection {
            repo_name: repo_name.to_string(),
            issue_number,
            active_worktrees,
            head_commit,
            diff_stat,
            log_tail,
        })
    }

    async fn cleanup(
        &self,
        repo_name: &str,
        issue_number: u64,
        sync_main: bool,
    ) -> SplitFlowResult<serde_json::Value> {
        self.cleanup_inner(repo_name, issue_number, sync_main, None)
            .await
    }

    async fn cleanup_verified_pr_merge(
        &self,
        repo_name: &str,
        issue_number: u64,
        sync_main: bool,
        verified_merged_head_sha: Option<&str>,
    ) -> SplitFlowResult<serde_json::Value> {
        self.cleanup_inner(
            repo_name,
            issue_number,
            sync_main,
            verified_merged_head_sha,
        )
        .await
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum BranchPlan {
    CreateNew(String),
    UseExistingLocal,
    FastForwardToRemote(String),
}

#[derive(Debug, Clone)]
struct WorktreeEntry {
    canonical_path: PathBuf,
    branch_ref: Option<String>,
    detached: bool,
    bare: bool,
}

impl WorktreeEntry {
    fn branch_short(&self) -> Option<&str> {
        self.branch_ref
            .as_deref()
            .map(|r| r.strip_prefix("refs/heads/").unwrap_or(r))
    }

    fn display_summary(&self) -> String {
        let label = if let Some(short) = self.branch_short() {
            short
        } else if self.detached {
            "DETACHED"
        } else if self.bare {
            "BARE"
        } else {
            "UNKNOWN"
        };
        format!("{} [{}]", self.canonical_path.display(), label)
    }
}

fn parse_worktree_list_porcelain(stdout: &str) -> Vec<WorktreeEntry> {
    let mut entries = Vec::new();
    let mut current_path: Option<PathBuf> = None;
    let mut current_branch: Option<String> = None;
    let mut current_detached = false;
    let mut current_bare = false;

    let flush = |entries: &mut Vec<WorktreeEntry>,
                 path: &mut Option<PathBuf>,
                 branch: &mut Option<String>,
                 detached: &mut bool,
                 bare: &mut bool| {
        if let Some(raw_path) = path.take() {
            let canonical_path = std::fs::canonicalize(&raw_path).unwrap_or(raw_path);
            entries.push(WorktreeEntry {
                canonical_path,
                branch_ref: branch.take(),
                detached: *detached,
                bare: *bare,
            });
            *detached = false;
            *bare = false;
        }
    };

    for line in stdout.lines() {
        let trimmed = line.trim_end_matches('\r');
        if trimmed.is_empty() {
            flush(
                &mut entries,
                &mut current_path,
                &mut current_branch,
                &mut current_detached,
                &mut current_bare,
            );
            continue;
        }
        if let Some(rest) = trimmed.strip_prefix("worktree ") {
            flush(
                &mut entries,
                &mut current_path,
                &mut current_branch,
                &mut current_detached,
                &mut current_bare,
            );
            current_path = Some(PathBuf::from(rest));
        } else if let Some(rest) = trimmed.strip_prefix("branch ") {
            current_branch = Some(rest.to_string());
        } else if trimmed == "detached" {
            current_detached = true;
        } else if trimmed == "bare" {
            current_bare = true;
        }
    }

    flush(
        &mut entries,
        &mut current_path,
        &mut current_branch,
        &mut current_detached,
        &mut current_bare,
    );

    entries
}

fn is_valid_40_hex(raw: &str) -> bool {
    let trimmed = raw.trim();
    trimmed.len() == 40 && trimmed.bytes().all(|b| b.is_ascii_hexdigit())
}

fn assert_40_hex(raw: &str, label: &str) -> SplitFlowResult<String> {
    let trimmed = raw.trim();
    if trimmed.len() == 40
        && trimmed
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    {
        Ok(trimmed.to_string())
    } else {
        Err(SplitFlowError::Worktree(format!(
            "expected 40-hex commit SHA for {label}, got '{trimmed}'"
        )))
    }
}

async fn read_bounded_tail(path: &Path, limit: usize) -> SplitFlowResult<Vec<String>> {
    if limit == 0 {
        return Ok(Vec::new());
    }

    let mut file = tokio::fs::File::open(path).await?;
    let file_len = file.metadata().await?.len();
    let start = file_len.saturating_sub(MAX_LOG_TAIL_BYTES);
    file.seek(SeekFrom::Start(start)).await?;

    let mut buf = Vec::with_capacity((file_len - start) as usize);
    file.read_to_end(&mut buf).await?;

    let text = String::from_utf8_lossy(&buf);
    let mut lines: Vec<String> = text
        .lines()
        .map(|l| l.trim_end_matches('\r').to_string())
        .collect();
    if lines.len() > limit {
        lines.drain(..lines.len() - limit);
    }
    Ok(lines)
}
