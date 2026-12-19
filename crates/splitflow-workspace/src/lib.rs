//! Channel 1 (0-Token) deterministic Git worktree manager for SplitFlow.
//!
//! Implements [`splitflow_core::WorkspaceManagerAdapter`] with fail-closed
//! allowlist canonicalization, symlink and `.git` metadata escape defense,
//! lossless local branch-tip preservation, frozen lockfile dependency
//! installation, and merge-verified worktree cleanup.

pub mod config;
pub mod manager;
pub mod paths;
pub mod runner;

pub use config::{
    ValidatedWorkspaceConfig, WorkspaceConfig, DEFAULT_COMMAND_TIMEOUT_SECS,
    DEFAULT_FS_PROBE_TIMEOUT_SECS, DEFAULT_WORKTREE_PREFIX,
};
pub use manager::{
    audit_lockfile_only_porcelain_z, verify_regular_non_symlink_lockfile, FsProbeHook,
    GitWorkspaceManager, ALLOWED_LOCKFILE_RELPATHS,
};
pub use paths::ResolvedRepo;
pub use runner::{CommandOutput, CommandRunner, TokioCommandRunner};

#[cfg(test)]
mod tests {
    use std::ffi::{OsStr, OsString};
    use std::path::{Path, PathBuf};
    use std::process::Command;
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use async_trait::async_trait;
    use splitflow_core::{SplitFlowError, SplitFlowResult, WorkspaceManagerAdapter};
    use tempfile::TempDir;

    use super::*;

    struct GitFixture {
        _tmp: TempDir,
        origin_bare: PathBuf,
        roots_dir: PathBuf,
        repo_dir: PathBuf,
        outside_dir: PathBuf,
        escape_repo: PathBuf,
        outside_secret: PathBuf,
        initial_commit: String,
    }

    impl GitFixture {
        fn new() -> Self {
            let tmp = TempDir::new().expect("create TempDir");
            let base = std::fs::canonicalize(tmp.path()).expect("canonicalize TempDir");
            let origin_dir = base.join("origin");
            let origin_bare = origin_dir.join("DemoRepo.git");
            let roots_dir = base.join("roots");
            let repo_dir = roots_dir.join("DemoRepo");
            let outside_dir = base.join("outside");
            let escape_repo = outside_dir.join("EscapeRepo");
            let outside_secret = outside_dir.join("secret.txt");

            std::fs::create_dir_all(&origin_dir).unwrap();
            std::fs::create_dir_all(&roots_dir).unwrap();
            std::fs::create_dir_all(&outside_dir).unwrap();

            git_ok(&origin_dir, &["init", "--bare", "--initial-branch=main", "DemoRepo.git"]);
            git_ok(
                &roots_dir,
                &[
                    "clone",
                    origin_bare.to_str().unwrap(),
                    repo_dir.to_str().unwrap(),
                ],
            );
            configure_git_identity(&repo_dir);
            git_ok(&repo_dir, &["checkout", "-B", "main"]);
            std::fs::write(repo_dir.join("README.md"), "# DemoRepo\n").unwrap();
            git_ok(&repo_dir, &["add", "README.md"]);
            git_ok(&repo_dir, &["commit", "-m", "initial commit C0"]);
            git_ok(&repo_dir, &["push", "-u", "origin", "main"]);
            git_ok(&origin_bare, &["symbolic-ref", "HEAD", "refs/heads/main"]);
            git_ok(&repo_dir, &["remote", "set-head", "origin", "main"]);
            let initial_commit = git_rev_parse(&repo_dir, "HEAD");

            std::fs::create_dir_all(&escape_repo).unwrap();
            git_ok(&escape_repo, &["init", "--initial-branch=main"]);
            configure_git_identity(&escape_repo);
            std::fs::write(escape_repo.join("README.md"), "# EscapeRepo\n").unwrap();
            git_ok(&escape_repo, &["add", "README.md"]);
            git_ok(&escape_repo, &["commit", "-m", "escape init"]);
            std::fs::write(&outside_secret, "TOP_SECRET_OUTSIDE_DATA\n").unwrap();

            Self {
                _tmp: tmp,
                origin_bare,
                roots_dir,
                repo_dir,
                outside_dir,
                escape_repo,
                outside_secret,
                initial_commit,
            }
        }

        fn manager(&self) -> GitWorkspaceManager {
            GitWorkspaceManager::new(WorkspaceConfig::new(vec![self.roots_dir.clone()]))
                .expect("build manager")
        }

        fn fresh_clone(&self, name: &str) -> PathBuf {
            let clone_path = self.outside_dir.join(name);
            git_ok(
                &self.outside_dir,
                &[
                    "clone",
                    self.origin_bare.to_str().unwrap(),
                    clone_path.to_str().unwrap(),
                ],
            );
            configure_git_identity(&clone_path);
            clone_path
        }
    }

    fn git_ok(cwd: &Path, args: &[&str]) -> String {
        let out = Command::new("git")
            .args(args)
            .current_dir(cwd)
            .env("GIT_TERMINAL_PROMPT", "0")
            .output()
            .expect("spawn git");
        assert!(
            out.status.success(),
            "git {:?} in {} failed:\nstdout: {}\nstderr: {}",
            args,
            cwd.display(),
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).into_owned()
    }

    fn configure_git_identity(repo: &Path) {
        git_ok(repo, &["config", "user.name", "SplitFlow Test"]);
        git_ok(repo, &["config", "user.email", "test@splitflow.local"]);
    }

    fn git_rev_parse(repo: &Path, rev: &str) -> String {
        let sha = git_ok(repo, &["rev-parse", rev]).trim().to_string();
        assert_eq!(sha.len(), 40, "expected 40-hex SHA, got {sha}");
        assert!(sha.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')));
        sha
    }

    #[cfg(unix)]
    fn make_symlink(target: &Path, link: &Path) {
        std::os::unix::fs::symlink(target, link).expect("create symlink");
    }

    #[tokio::test]
    async fn tc01_allowlist_traversal_and_symlink_escape_rejected() {
        let fx = GitFixture::new();
        let mgr = fx.manager();

        // (a) Invalid repo_name patterns
        for bad_repo in ["../outside/EscapeRepo", "/abs/path", "a/b", ".", ""] {
            assert!(matches!(
                mgr.prepare(bad_repo, 11, "feat/11-bad", false).await,
                Err(SplitFlowError::ContractViolation(_))
            ));
            assert!(matches!(
                mgr.inspect(bad_repo, None, None, 10).await,
                Err(SplitFlowError::ContractViolation(_))
            ));
            assert!(matches!(
                mgr.cleanup(bad_repo, 11, false).await,
                Err(SplitFlowError::ContractViolation(_))
            ));
        }

        // (b) Symlink pointing outside roots/
        #[cfg(unix)]
        {
            let link = fx.roots_dir.join("SymlinkRepo");
            make_symlink(&fx.escape_repo, &link);
            assert!(matches!(
                mgr.prepare("SymlinkRepo", 11, "feat/11-sym", false).await,
                Err(SplitFlowError::ContractViolation(_))
            ));
            assert!(matches!(
                mgr.inspect("SymlinkRepo", None, None, 10).await,
                Err(SplitFlowError::ContractViolation(_))
            ));
            assert!(matches!(
                mgr.cleanup("SymlinkRepo", 11, false).await,
                Err(SplitFlowError::ContractViolation(_))
            ));
            let wt_list = git_ok(&fx.escape_repo, &["worktree", "list", "--porcelain"]);
            assert_eq!(wt_list.matches("worktree ").count(), 1);
        }

        // (c) Invalid worktree_prefix missing {issue} or escaping root
        let mut missing_issue = WorkspaceConfig::new(vec![fx.roots_dir.clone()]);
        missing_issue.worktree_prefix = "../{repo}".into();
        assert!(matches!(
            missing_issue.validate_and_build(),
            Err(SplitFlowError::ContractViolation(_))
        ));

        let mut escaping_prefix = WorkspaceConfig::new(vec![fx.roots_dir.clone()]);
        escaping_prefix.worktree_prefix = "../../{repo}-wt-{issue}".into();
        let escaping_mgr = GitWorkspaceManager::new(escaping_prefix).unwrap();
        assert!(matches!(
            escaping_mgr.prepare("DemoRepo", 11, "feat/11-esc", false).await,
            Err(SplitFlowError::ContractViolation(_))
        ));
        assert!(matches!(
            escaping_mgr.inspect("DemoRepo", Some(11), None, 10).await,
            Err(SplitFlowError::ContractViolation(_))
        ));
        assert!(matches!(
            escaping_mgr.cleanup("DemoRepo", 11, false).await,
            Err(SplitFlowError::ContractViolation(_))
        ));
    }

    #[tokio::test]
    async fn tc02_full_e2e_prepare_inspect_squash_merge_cleanup() {
        let fx = GitFixture::new();
        let mgr = fx.manager();

        // 1. prepare
        let ctx = mgr
            .prepare("DemoRepo", 11, "feat/11-wt", false)
            .await
            .expect("prepare");
        assert_eq!(ctx.base_commit, fx.initial_commit);
        assert_eq!(ctx.head_commit, fx.initial_commit);
        assert_eq!(ctx.worktree_path, fx.roots_dir.join("DemoRepo-wt-11"));
        assert!(ctx.worktree_path.exists());

        // 2. Commit C1 and C2 on feat/11-wt, push, add dirty edit + 10-line log
        std::fs::create_dir_all(ctx.worktree_path.join("src")).unwrap();
        std::fs::write(ctx.worktree_path.join("src/a.rs"), "pub fn a() -> i32 { 1 }\n").unwrap();
        git_ok(&ctx.worktree_path, &["add", "src/a.rs"]);
        git_ok(&ctx.worktree_path, &["commit", "-m", "commit C1"]);

        std::fs::write(ctx.worktree_path.join("src/b.rs"), "pub fn b() -> i32 { 2 }\n").unwrap();
        git_ok(&ctx.worktree_path, &["add", "src/b.rs"]);
        git_ok(&ctx.worktree_path, &["commit", "-m", "commit C2"]);
        let c2 = git_rev_parse(&ctx.worktree_path, "HEAD");
        git_ok(&ctx.worktree_path, &["push", "-u", "origin", "feat/11-wt"]);

        std::fs::write(ctx.worktree_path.join("README.md"), "# DemoRepo modified\n").unwrap();
        std::fs::create_dir_all(ctx.worktree_path.join("logs")).unwrap();
        let log_content = (1..=10)
            .map(|i| format!("line-{i}"))
            .collect::<Vec<_>>()
            .join("\n")
            + "\n";
        std::fs::write(ctx.worktree_path.join("logs/run.log"), log_content).unwrap();

        // 3. inspect
        let insp = mgr
            .inspect("DemoRepo", Some(11), Some("logs/run.log"), 3)
            .await
            .expect("inspect");
        assert_eq!(insp.head_commit.as_deref(), Some(c2.as_str()));
        assert!(
            insp.diff_stat
                .as_deref()
                .unwrap_or_default()
                .contains("README.md"),
            "expected README.md in diff_stat, got {:?}",
            insp.diff_stat
        );
        assert_eq!(insp.log_tail, vec!["line-8", "line-9", "line-10"]);
        assert!(
            insp.active_worktrees
                .iter()
                .any(|w| w.contains("DemoRepo [main]")),
            "active_worktrees: {:?}",
            insp.active_worktrees
        );
        assert!(
            insp.active_worktrees
                .iter()
                .any(|w| w.contains("DemoRepo-wt-11 [feat/11-wt]")),
            "active_worktrees: {:?}",
            insp.active_worktrees
        );

        // 4. Clean worktree, perform real multi-commit Squash Merge S1 + follow-up S2 on origin/main
        git_ok(&ctx.worktree_path, &["checkout", "--", "README.md"]);
        std::fs::remove_dir_all(ctx.worktree_path.join("logs")).unwrap();

        let clone = fx.fresh_clone("merger");
        git_ok(&clone, &["merge", "--squash", "origin/feat/11-wt"]);
        git_ok(&clone, &["commit", "-m", "squash merge feat/11-wt (S1)"]);
        std::fs::write(clone.join("CHANGELOG.md"), "post-merge S2\n").unwrap();
        git_ok(&clone, &["add", "CHANGELOG.md"]);
        git_ok(&clone, &["commit", "-m", "post-merge commit S2"]);
        let s2 = git_rev_parse(&clone, "HEAD");
        git_ok(&clone, &["push", "origin", "main"]);

        // 5. cleanup with sync_main = true
        let cleanup = mgr.cleanup("DemoRepo", 11, true).await.expect("cleanup");
        assert_eq!(cleanup["worktree_removed"], serde_json::json!(true));
        assert_eq!(cleanup["deleted_branch"], serde_json::json!("feat/11-wt"));
        assert_eq!(cleanup["pruned"], serde_json::json!(true));
        assert_eq!(cleanup["synced_main"], serde_json::json!(true));
        assert_eq!(cleanup["main_head_commit"], serde_json::json!(s2));

        assert!(!ctx.worktree_path.exists());
        assert!(git_ok(&fx.repo_dir, &["branch", "--list", "feat/11-wt"])
            .trim()
            .is_empty());
        assert_eq!(git_rev_parse(&fx.repo_dir, "HEAD"), s2);
    }

    #[tokio::test]
    async fn tc03_lossless_branch_tip_preservation_and_ff_or_diverge() {
        let fx = GitFixture::new();
        let mgr = fx.manager();

        // 1. Prepare feat/11-reuse at C0, push C0, then commit unpushed C1 locally
        let ctx1 = mgr
            .prepare("DemoRepo", 11, "feat/11-reuse", false)
            .await
            .expect("initial prepare");
        git_ok(&ctx1.worktree_path, &["push", "-u", "origin", "feat/11-reuse"]);
        std::fs::write(ctx1.worktree_path.join("local.txt"), "unpushed C1\n").unwrap();
        git_ok(&ctx1.worktree_path, &["add", "local.txt"]);
        git_ok(&ctx1.worktree_path, &["commit", "-m", "unpushed C1"]);
        let c1 = git_rev_parse(&ctx1.worktree_path, "HEAD");

        // 2. Same-branch reuse preserves C1
        let ctx2 = mgr
            .prepare("DemoRepo", 11, "feat/11-reuse", false)
            .await
            .expect("same-branch reuse");
        assert_eq!(ctx2.base_commit, fx.initial_commit);
        assert_eq!(ctx2.head_commit, c1);

        // 3. Absent-worktree recreation preserves C1
        git_ok(
            &fx.repo_dir,
            &["worktree", "remove", ctx2.worktree_path.to_str().unwrap()],
        );
        let ctx3 = mgr
            .prepare("DemoRepo", 11, "feat/11-reuse", false)
            .await
            .expect("recreate worktree");
        assert_eq!(ctx3.base_commit, fx.initial_commit);
        assert_eq!(ctx3.head_commit, c1);

        // 4. Cross-branch switch away and back preserves C1
        let other = mgr
            .prepare("DemoRepo", 11, "feat/11-other", false)
            .await
            .expect("switch to other");
        assert_eq!(other.head_commit, fx.initial_commit);
        let back = mgr
            .prepare("DemoRepo", 11, "feat/11-reuse", false)
            .await
            .expect("switch back to reuse");
        assert_eq!(back.base_commit, fx.initial_commit);
        assert_eq!(back.head_commit, c1);

        // 5. Fast-forward advances cleanly to C1b
        git_ok(&back.worktree_path, &["push", "origin", "feat/11-reuse"]);
        let peer = fx.fresh_clone("peer");
        git_ok(&peer, &["checkout", "feat/11-reuse"]);
        std::fs::write(peer.join("ff.txt"), "fast-forward C1b\n").unwrap();
        git_ok(&peer, &["add", "ff.txt"]);
        git_ok(&peer, &["commit", "-m", "fast-forward C1b"]);
        let c1b = git_rev_parse(&peer, "HEAD");
        git_ok(&peer, &["push", "origin", "feat/11-reuse"]);

        let ff = mgr
            .prepare("DemoRepo", 11, "feat/11-reuse", false)
            .await
            .expect("ff prepare");
        assert_eq!(ff.head_commit, c1b);

        // 6. Dirty worktree fails closed
        std::fs::write(ff.worktree_path.join("dirty.txt"), "unsaved\n").unwrap();
        assert!(matches!(
            mgr.prepare("DemoRepo", 11, "feat/11-reuse", false).await,
            Err(SplitFlowError::Worktree(_))
        ));
        assert!(ff.worktree_path.join("dirty.txt").exists());
        std::fs::remove_file(ff.worktree_path.join("dirty.txt")).unwrap();

        // 7. Diverged local vs remote tips fail closed without losing local commit
        std::fs::write(ff.worktree_path.join("div_local.txt"), "local\n").unwrap();
        git_ok(&ff.worktree_path, &["add", "div_local.txt"]);
        git_ok(&ff.worktree_path, &["commit", "-m", "diverged local"]);
        let div_local = git_rev_parse(&ff.worktree_path, "HEAD");

        std::fs::write(peer.join("div_remote.txt"), "remote\n").unwrap();
        git_ok(&peer, &["add", "div_remote.txt"]);
        git_ok(&peer, &["commit", "-m", "diverged remote"]);
        git_ok(&peer, &["push", "origin", "feat/11-reuse"]);

        assert!(matches!(
            mgr.prepare("DemoRepo", 11, "feat/11-reuse", false).await,
            Err(SplitFlowError::Worktree(_))
        ));
        assert_eq!(git_rev_parse(&ff.worktree_path, "HEAD"), div_local);
    }

    #[tokio::test]
    async fn tc04_branch_name_validation_rejects_flags_and_primary_branch() {
        let fx = GitFixture::new();
        let mgr = fx.manager();

        for bad_branch in [
            "--upload-pack=evil",
            "-f",
            "HEAD",
            "refs/heads/foo",
            "bad..ref",
            "main",
        ] {
            assert!(
                matches!(
                    mgr.prepare("DemoRepo", 11, bad_branch, false).await,
                    Err(SplitFlowError::ContractViolation(_))
                ),
                "expected ContractViolation for branch '{bad_branch}'"
            );
        }
        assert!(!fx.roots_dir.join("DemoRepo-wt-11").exists());
    }

    struct RecordingRunner {
        inner: TokioCommandRunner,
        recorded: Mutex<Vec<(String, Vec<String>, PathBuf)>>,
        fail_program: Option<String>,
    }

    impl RecordingRunner {
        fn new(fail_program: Option<&str>) -> Self {
            Self {
                inner: TokioCommandRunner,
                recorded: Mutex::new(Vec::new()),
                fail_program: fail_program.map(String::from),
            }
        }

        fn recorded_commands(&self) -> Vec<(String, Vec<String>, PathBuf)> {
            self.recorded.lock().unwrap().clone()
        }
    }

    #[async_trait]
    impl CommandRunner for RecordingRunner {
        async fn run(
            &self,
            program: &OsStr,
            args: &[OsString],
            cwd: &Path,
            timeout: Duration,
        ) -> SplitFlowResult<CommandOutput> {
            let prog = program.to_string_lossy().into_owned();
            if matches!(prog.as_str(), "cargo" | "pnpm" | "npm" | "uv") {
                let str_args: Vec<String> = args
                    .iter()
                    .map(|a| a.to_string_lossy().into_owned())
                    .collect();
                self.recorded
                    .lock()
                    .unwrap()
                    .push((prog.clone(), str_args, cwd.to_path_buf()));
                let fail = self.fail_program.as_deref() == Some(prog.as_str());
                return Ok(CommandOutput {
                    status_code: Some(if fail { 1 } else { 0 }),
                    stdout: String::new(),
                    stderr: if fail {
                        format!("simulated {prog} failure")
                    } else {
                        String::new()
                    },
                });
            }
            self.inner.run(program, args, cwd, timeout).await
        }
    }

    #[tokio::test]
    async fn tc05_frozen_lockfiles_and_workflow_checker_gate() {
        let fx = GitFixture::new();

        // 1. Cargo.lock + pnpm-lock.yaml + uv.lock
        std::fs::write(fx.repo_dir.join("Cargo.lock"), "# cargo lock\n").unwrap();
        std::fs::write(fx.repo_dir.join("pnpm-lock.yaml"), "lockfileVersion: '9.0'\n").unwrap();
        std::fs::write(fx.repo_dir.join("uv.lock"), "version = 1\n").unwrap();
        git_ok(
            &fx.repo_dir,
            &["add", "Cargo.lock", "pnpm-lock.yaml", "uv.lock"],
        );
        git_ok(&fx.repo_dir, &["commit", "-m", "add lockfiles"]);
        git_ok(&fx.repo_dir, &["push", "origin", "main"]);

        let runner = Arc::new(RecordingRunner::new(None));
        let mgr = GitWorkspaceManager::with_runner(
            WorkspaceConfig::new(vec![fx.roots_dir.clone()]),
            runner.clone(),
        )
        .unwrap();
        let ctx = mgr
            .prepare("DemoRepo", 11, "feat/11-deps", true)
            .await
            .expect("prepare with deps");
        let cmds = runner.recorded_commands();
        assert_eq!(
            cmds,
            vec![
                (
                    "cargo".to_string(),
                    vec!["fetch".to_string(), "--locked".to_string()],
                    ctx.worktree_path.clone()
                ),
                (
                    "pnpm".to_string(),
                    vec!["install".to_string(), "--frozen-lockfile".to_string()],
                    ctx.worktree_path.clone()
                ),
                (
                    "uv".to_string(),
                    vec!["sync".to_string(), "--frozen".to_string()],
                    ctx.worktree_path.clone()
                ),
            ]
        );

        // 2. Fallback to package-lock.json when pnpm-lock.yaml is absent
        git_ok(&fx.repo_dir, &["rm", "Cargo.lock", "pnpm-lock.yaml", "uv.lock"]);
        std::fs::write(fx.repo_dir.join("package-lock.json"), "{}\n").unwrap();
        git_ok(&fx.repo_dir, &["add", "package-lock.json"]);
        git_ok(&fx.repo_dir, &["commit", "-m", "npm lockfile only"]);
        git_ok(&fx.repo_dir, &["push", "origin", "main"]);

        let npm_runner = Arc::new(RecordingRunner::new(None));
        let npm_mgr = GitWorkspaceManager::with_runner(
            WorkspaceConfig::new(vec![fx.roots_dir.clone()]),
            npm_runner.clone(),
        )
        .unwrap();
        let npm_ctx = npm_mgr
            .prepare("DemoRepo", 12, "feat/12-npm", true)
            .await
            .expect("prepare npm");
        assert_eq!(
            npm_runner.recorded_commands(),
            vec![(
                "npm".to_string(),
                vec!["ci".to_string()],
                npm_ctx.worktree_path.clone()
            )]
        );

        // 3. Non-zero install exit fails closed with Worktree error
        let failing_runner = Arc::new(RecordingRunner::new(Some("npm")));
        let failing_mgr = GitWorkspaceManager::with_runner(
            WorkspaceConfig::new(vec![fx.roots_dir.clone()]),
            failing_runner,
        )
        .unwrap();
        assert!(matches!(
            failing_mgr.prepare("DemoRepo", 13, "feat/13-fail", true).await,
            Err(SplitFlowError::Worktree(_))
        ));

        // 4. Real executable workflow checker script (exit 0 vs exit 1)
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;

            let pass_script = fx.outside_dir.join("checker_pass.sh");
            std::fs::write(&pass_script, "#!/bin/sh\nexit 0\n").unwrap();
            std::fs::set_permissions(&pass_script, std::fs::Permissions::from_mode(0o755)).unwrap();

            let mut pass_cfg = WorkspaceConfig::new(vec![fx.roots_dir.clone()]);
            pass_cfg.workflow_checker_bin = Some(pass_script);
            let pass_mgr = GitWorkspaceManager::new(pass_cfg).unwrap();
            pass_mgr
                .prepare("DemoRepo", 14, "feat/14-gate-ok", false)
                .await
                .expect("passing checker");

            let fail_script = fx.outside_dir.join("checker_fail.sh");
            std::fs::write(&fail_script, "#!/bin/sh\necho 'gate failed' >&2\nexit 1\n").unwrap();
            std::fs::set_permissions(&fail_script, std::fs::Permissions::from_mode(0o755)).unwrap();

            let mut fail_cfg = WorkspaceConfig::new(vec![fx.roots_dir.clone()]);
            fail_cfg.workflow_checker_bin = Some(fail_script);
            let fail_mgr = GitWorkspaceManager::new(fail_cfg).unwrap();
            assert!(matches!(
                fail_mgr
                    .prepare("DemoRepo", 15, "feat/15-gate-fail", false)
                    .await,
                Err(SplitFlowError::ContractViolation(_))
            ));
        }
    }

    #[tokio::test]
    async fn tc06_inspect_log_escapes_git_aliases_and_200_line_cap() {
        let fx = GitFixture::new();
        let mgr = fx.manager();

        let ctx = mgr
            .prepare("DemoRepo", 11, "feat/11-inspect", false)
            .await
            .expect("prepare");

        // (a) External leaf/dir symlinks and in-repo .git symlink alias on both primary and worktree
        #[cfg(unix)]
        {
            for dir in [&fx.repo_dir, &ctx.worktree_path] {
                std::fs::create_dir_all(dir.join("logs")).unwrap();
                make_symlink(&fx.outside_secret, &dir.join("logs/escape.log"));
                make_symlink(&fx.outside_dir, &dir.join("evil_dir"));
                make_symlink(Path::new("../.git"), &dir.join("logs/git_alias"));
            }

            let bad_paths = [
                "logs/escape.log",
                "evil_dir/secret.txt",
                "../secret.txt",
                "/etc/hosts",
                ".git/config",
                ".GIT/config",
                "logs/git_alias/config",
            ];
            for issue_opt in [None, Some(11)] {
                for bad in bad_paths {
                    assert!(
                        matches!(
                            mgr.inspect("DemoRepo", issue_opt, Some(bad), 20).await,
                            Err(SplitFlowError::ContractViolation(_))
                        ),
                        "expected ContractViolation for issue={issue_opt:?} log_relpath='{bad}'"
                    );
                }
            }
        }

        // (b) 260 lines capped to 200, and tail_lines = 0 returns []
        let big_lines = (1..=260)
            .map(|i| format!("L{i:03}"))
            .collect::<Vec<_>>()
            .join("\n")
            + "\n";
        std::fs::create_dir_all(ctx.worktree_path.join("logs")).unwrap();
        std::fs::write(ctx.worktree_path.join("logs/big.log"), big_lines).unwrap();

        let capped = mgr
            .inspect("DemoRepo", Some(11), Some("logs/big.log"), 500)
            .await
            .expect("inspect capped");
        assert_eq!(capped.log_tail.len(), 200);
        assert_eq!(capped.log_tail.first().map(String::as_str), Some("L061"));
        assert_eq!(capped.log_tail.last().map(String::as_str), Some("L260"));

        let zero = mgr
            .inspect("DemoRepo", Some(11), Some("logs/big.log"), 0)
            .await
            .expect("inspect zero");
        assert!(zero.log_tail.is_empty());

        // (c) Non-existent issue worktree with log_relpath = None
        let missing = mgr
            .inspect("DemoRepo", Some(999), None, 50)
            .await
            .expect("inspect absent worktree");
        assert_eq!(missing.head_commit, None);
        assert_eq!(missing.diff_stat, None);
        assert!(missing.log_tail.is_empty());
        assert!(!fx.roots_dir.join("DemoRepo-wt-999").exists());
    }

    #[tokio::test]
    async fn tc07_cleanup_anti_deletion_unmerged_and_dirty_protections() {
        let fx = GitFixture::new();
        let mgr = fx.manager();

        // (a) Unregistered plain directory
        let unreg = fx.roots_dir.join("DemoRepo-wt-77");
        std::fs::create_dir_all(&unreg).unwrap();
        let keep = unreg.join("keep.txt");
        std::fs::write(&keep, "do not delete\n").unwrap();
        assert!(matches!(
            mgr.cleanup("DemoRepo", 77, false).await,
            Err(SplitFlowError::Worktree(_))
        ));
        assert!(keep.exists());

        // (b) Pre-planted symlink pointing at primary repository
        #[cfg(unix)]
        {
            let sym = fx.roots_dir.join("DemoRepo-wt-88");
            make_symlink(&fx.repo_dir, &sym);
            assert!(matches!(
                mgr.cleanup("DemoRepo", 88, false).await,
                Err(SplitFlowError::ContractViolation(_))
            ));
            assert!(fx.repo_dir.join("README.md").exists());
        }

        // (c) issue_number == 0
        assert!(matches!(
            mgr.cleanup("DemoRepo", 0, false).await,
            Err(SplitFlowError::ContractViolation(_))
        ));

        // (d) Unmerged branch negative oracle
        let wt91 = mgr
            .prepare("DemoRepo", 91, "feat/91-unmerged", false)
            .await
            .expect("prepare 91");
        std::fs::create_dir_all(wt91.worktree_path.join("src")).unwrap();
        std::fs::write(wt91.worktree_path.join("src/unmerged.rs"), "pub fn u() {}\n").unwrap();
        git_ok(&wt91.worktree_path, &["add", "src/unmerged.rs"]);
        git_ok(&wt91.worktree_path, &["commit", "-m", "unmerged U1"]);
        let u1 = git_rev_parse(&wt91.worktree_path, "HEAD");

        assert!(matches!(
            mgr.cleanup("DemoRepo", 91, false).await,
            Err(SplitFlowError::Worktree(_))
        ));
        assert!(wt91.worktree_path.exists());
        assert_eq!(git_rev_parse(&fx.repo_dir, "refs/heads/feat/91-unmerged"), u1);

        // (e) Dirty worktree negative oracle (even after squash merge)
        git_ok(&wt91.worktree_path, &["push", "-u", "origin", "feat/91-unmerged"]);
        let clone = fx.fresh_clone("merger91");
        git_ok(&clone, &["merge", "--squash", "origin/feat/91-unmerged"]);
        git_ok(&clone, &["commit", "-m", "squash U1"]);
        git_ok(&clone, &["push", "origin", "main"]);

        let draft = wt91.worktree_path.join("draft.rs");
        std::fs::write(&draft, "// unsaved draft\n").unwrap();
        assert!(matches!(
            mgr.cleanup("DemoRepo", 91, false).await,
            Err(SplitFlowError::Worktree(_))
        ));
        assert!(draft.exists());
        assert!(wt91.worktree_path.exists());
    }

    #[tokio::test]
    async fn tc08_ambiguous_repo_rejected_and_trait_object_dispatches() {
        let fx = GitFixture::new();
        let second_root = fx.outside_dir.join("roots2");
        let dup_repo = second_root.join("DemoRepo");
        std::fs::create_dir_all(&dup_repo).unwrap();
        git_ok(&dup_repo, &["init", "--initial-branch=main"]);

        let ambig_mgr = GitWorkspaceManager::new(WorkspaceConfig::new(vec![
            fx.roots_dir.clone(),
            second_root,
        ]))
        .expect("build ambiguous manager");
        assert!(matches!(
            ambig_mgr.inspect("DemoRepo", None, None, 10).await,
            Err(SplitFlowError::Worktree(_))
        ));

        // Trait object upcast & dispatch
        let adapter: Arc<dyn WorkspaceManagerAdapter> = Arc::new(fx.manager());
        let insp = adapter
            .inspect("DemoRepo", None, None, 10)
            .await
            .expect("inspect via trait object");
        assert_eq!(insp.repo_name, "DemoRepo");
        assert_eq!(insp.head_commit.as_deref(), Some(fx.initial_commit.as_str()));
    }

    #[tokio::test]
    async fn tc59_06_fs_probe_timeout_fails_fast_with_tcc_diagnostic() {
        let fx = GitFixture::new();

        // Default fs_probe_timeout is 4s.
        let default_mgr = fx.manager();
        assert_eq!(
            default_mgr.config().fs_probe_timeout(),
            Duration::from_secs(DEFAULT_FS_PROBE_TIMEOUT_SECS)
        );
        assert_eq!(DEFAULT_FS_PROBE_TIMEOUT_SECS, 4);

        let validated = WorkspaceConfig::new(vec![fx.roots_dir.clone()])
            .validate_and_build()
            .expect("validate config")
            .with_fs_probe_timeout(Duration::from_millis(80));
        assert_eq!(validated.fs_probe_timeout(), Duration::from_millis(80));

        let slow_hook: FsProbeHook = Arc::new(|_repo_name| {
            std::thread::sleep(Duration::from_millis(300));
        });
        let mgr = GitWorkspaceManager::from_validated(validated, Arc::new(TokioCommandRunner))
            .with_fs_probe_hook(slow_hook);

        // inspect must fail fast (< 250ms) with actionable TCC / Full Disk Access diagnostic
        let inspect_start = std::time::Instant::now();
        let inspect_err = mgr
            .inspect("DemoRepo", None, None, 10)
            .await
            .expect_err("inspect should time out on slow fs probe");
        let inspect_elapsed = inspect_start.elapsed();
        assert!(
            inspect_elapsed < Duration::from_millis(250),
            "inspect took {:?}, expected < 250ms",
            inspect_elapsed
        );
        match inspect_err {
            SplitFlowError::Worktree(msg) => {
                assert!(msg.contains("timed out"), "missing 'timed out' in: {msg}");
                assert!(msg.contains("TCC"), "missing 'TCC' in: {msg}");
                assert!(
                    msg.contains("Full Disk Access"),
                    "missing 'Full Disk Access' in: {msg}"
                );
            }
            other => panic!("expected SplitFlowError::Worktree, got {other:?}"),
        }

        // prepare must also fail fast (< 250ms) with the same diagnostic
        let prepare_start = std::time::Instant::now();
        let prepare_err = mgr
            .prepare("DemoRepo", 59, "feat/59-tcc-timeout", false)
            .await
            .expect_err("prepare should time out on slow fs probe");
        let prepare_elapsed = prepare_start.elapsed();
        assert!(
            prepare_elapsed < Duration::from_millis(250),
            "prepare took {:?}, expected < 250ms",
            prepare_elapsed
        );
        match prepare_err {
            SplitFlowError::Worktree(msg) => {
                assert!(msg.contains("timed out"), "missing 'timed out' in: {msg}");
                assert!(msg.contains("TCC"), "missing 'TCC' in: {msg}");
                assert!(
                    msg.contains("Full Disk Access"),
                    "missing 'Full Disk Access' in: {msg}"
                );
            }
            other => panic!("expected SplitFlowError::Worktree, got {other:?}"),
        }

        // cleanup must also fail fast (< 250ms) with the same diagnostic
        let cleanup_start = std::time::Instant::now();
        let cleanup_err = mgr
            .cleanup("DemoRepo", 59, false)
            .await
            .expect_err("cleanup should time out on slow fs probe");
        let cleanup_elapsed = cleanup_start.elapsed();
        assert!(
            cleanup_elapsed < Duration::from_millis(250),
            "cleanup took {:?}, expected < 250ms",
            cleanup_elapsed
        );
        match cleanup_err {
            SplitFlowError::Worktree(msg) => {
                assert!(msg.contains("timed out"), "missing 'timed out' in: {msg}");
                assert!(msg.contains("TCC"), "missing 'TCC' in: {msg}");
                assert!(
                    msg.contains("Full Disk Access"),
                    "missing 'Full Disk Access' in: {msg}"
                );
            }
            other => panic!("expected SplitFlowError::Worktree, got {other:?}"),
        }
    }

    type HookFn = Arc<dyn Fn(&str, &[String], &Path) -> SplitFlowResult<()> + Send + Sync>;

    struct ScriptedPkgRunner {
        recorded: Mutex<Vec<(String, Vec<String>, PathBuf)>>,
        isolate_global_git_config: bool,
        on_pkg_cmd: HookFn,
    }

    impl ScriptedPkgRunner {
        fn new(
            isolate_global_git_config: bool,
            f: impl Fn(&str, &[String], &Path) -> SplitFlowResult<()> + Send + Sync + 'static,
        ) -> Self {
            Self {
                recorded: Mutex::new(Vec::new()),
                isolate_global_git_config,
                on_pkg_cmd: Arc::new(f),
            }
        }

        fn recorded_commands(&self) -> Vec<(String, Vec<String>, PathBuf)> {
            self.recorded.lock().unwrap().clone()
        }
    }

    #[async_trait]
    impl CommandRunner for ScriptedPkgRunner {
        async fn run(
            &self,
            program: &OsStr,
            args: &[OsString],
            cwd: &Path,
            timeout: Duration,
        ) -> SplitFlowResult<CommandOutput> {
            let prog = program.to_string_lossy().into_owned();
            let str_args: Vec<String> = args
                .iter()
                .map(|a| a.to_string_lossy().into_owned())
                .collect();
            if matches!(prog.as_str(), "cargo" | "pnpm" | "npm" | "yarn" | "uv") {
                self.recorded
                    .lock()
                    .unwrap()
                    .push((prog.clone(), str_args.clone(), cwd.to_path_buf()));
                (self.on_pkg_cmd)(&prog, &str_args, cwd)?;
                return Ok(CommandOutput {
                    status_code: Some(0),
                    stdout: String::new(),
                    stderr: String::new(),
                });
            }

            if self.isolate_global_git_config && prog == "git" {
                let mut cmd = tokio::process::Command::new(program);
                cmd.args(args)
                    .current_dir(cwd)
                    .stdin(std::process::Stdio::null())
                    .stdout(std::process::Stdio::piped())
                    .stderr(std::process::Stdio::piped())
                    .kill_on_drop(true)
                    .env("GIT_TERMINAL_PROMPT", "0")
                    .env("CI", "true")
                    .env("GIT_CONFIG_GLOBAL", "/dev/null")
                    .env("GIT_CONFIG_NOSYSTEM", "1");
                let child = cmd
                    .spawn()
                    .map_err(|e| SplitFlowError::Worktree(format!("spawn git failed: {e}")))?;
                let out = tokio::time::timeout(timeout, child.wait_with_output())
                    .await
                    .map_err(|_| SplitFlowError::Worktree("git timed out".into()))?
                    .map_err(|e| SplitFlowError::Worktree(format!("wait git failed: {e}")))?;
                return Ok(CommandOutput {
                    status_code: out.status.code(),
                    stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
                    stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
                });
            }

            TokioCommandRunner.run(program, args, cwd, timeout).await
        }
    }

    #[tokio::test]
    async fn tc44_01_zero_token_lockfile_sync_commit_push_and_idempotent_reentry() {
        let fx = GitFixture::new();

        // Seed main with package.json, pnpm-lock.yaml, and Cargo.lock
        std::fs::write(
            fx.repo_dir.join("package.json"),
            "{\"name\":\"demo\",\"dependencies\":{}}\n",
        )
        .unwrap();
        std::fs::write(fx.repo_dir.join("pnpm-lock.yaml"), "lockfileVersion: '9.0'\n").unwrap();
        std::fs::write(fx.repo_dir.join("Cargo.lock"), "# cargo lock v1\n").unwrap();
        git_ok(
            &fx.repo_dir,
            &["add", "package.json", "pnpm-lock.yaml", "Cargo.lock"],
        );
        git_ok(&fx.repo_dir, &["commit", "-m", "seed manifests and lockfiles"]);
        git_ok(&fx.repo_dir, &["push", "origin", "main"]);

        // Simulate Cloud Brain gh_branch_push updating package.json on feat/44-livekit
        let cloud = fx.fresh_clone("cloud-push");
        git_ok(&cloud, &["checkout", "-b", "feat/44-livekit"]);
        std::fs::write(
            cloud.join("package.json"),
            "{\"name\":\"demo\",\"dependencies\":{\"livekit-client\":\"^2.9.1\"}}\n",
        )
        .unwrap();
        git_ok(&cloud, &["add", "package.json"]);
        git_ok(&cloud, &["commit", "-m", "feat: add livekit-client"]);
        let c_pkg = git_rev_parse(&cloud, "HEAD");
        git_ok(&cloud, &["push", "-u", "origin", "feat/44-livekit"]);

        let new_pnpm_lock =
            "lockfileVersion: '9.0'\npackages:\n  livekit-client@2.9.1: {}\n";
        let runner = Arc::new(ScriptedPkgRunner::new(false, move |prog, args, cwd| {
            if prog == "pnpm"
                && args
                    == &[
                        "install".to_string(),
                        "--no-frozen-lockfile".to_string(),
                        "--ignore-scripts".to_string(),
                    ]
            {
                std::fs::write(cwd.join("pnpm-lock.yaml"), new_pnpm_lock).unwrap();
            }
            Ok(())
        }));
        let mgr = GitWorkspaceManager::with_runner(
            WorkspaceConfig::new(vec![fx.roots_dir.clone()]),
            runner.clone(),
        )
        .unwrap();

        // 1. First call: generates lockfile, audits, commits, pushes, and installs frozen deps
        let outcome = mgr
            .prepare_with_lockfile_sync("DemoRepo", 44, "feat/44-livekit", true, true, true)
            .await
            .expect("lockfile sync should succeed");

        assert_eq!(outcome.updated_lockfiles, vec!["pnpm-lock.yaml".to_string()]);
        assert!(outcome.lockfile_pushed);
        assert_ne!(outcome.worktree.head_commit, c_pkg);
        assert_eq!(
            outcome.lockfile_commit.as_deref(),
            Some(outcome.worktree.head_commit.as_str())
        );

        assert_eq!(
            runner.recorded_commands(),
            vec![
                (
                    "cargo".into(),
                    vec!["generate-lockfile".into()],
                    outcome.worktree.worktree_path.clone()
                ),
                (
                    "pnpm".into(),
                    vec![
                        "install".into(),
                        "--no-frozen-lockfile".into(),
                        "--ignore-scripts".into()
                    ],
                    outcome.worktree.worktree_path.clone()
                ),
                (
                    "cargo".into(),
                    vec!["fetch".into(), "--locked".into()],
                    outcome.worktree.worktree_path.clone()
                ),
                (
                    "pnpm".into(),
                    vec!["install".into(), "--frozen-lockfile".into()],
                    outcome.worktree.worktree_path.clone()
                ),
            ]
        );

        // Independent Git oracle against bare origin repository
        let remote_sha = git_rev_parse(&fx.origin_bare, "refs/heads/feat/44-livekit");
        assert_eq!(remote_sha, outcome.worktree.head_commit);
        let changed_in_commit = git_ok(
            &fx.origin_bare,
            &[
                "diff-tree",
                "--no-commit-id",
                "--name-only",
                "-r",
                &remote_sha,
            ],
        );
        assert_eq!(changed_in_commit.trim(), "pnpm-lock.yaml");
        let commit_subject =
            git_ok(&fx.origin_bare, &["show", "-s", "--format=%B", &remote_sha]);
        assert!(commit_subject.contains("chore(deps): sync lockfile (pnpm-lock.yaml) [Refs #44]"));
        assert!(!commit_subject.contains("Closes"));

        // 2. Second call (idempotent re-entry): zero diff -> no extra commit, no push
        let outcome2 = mgr
            .prepare_with_lockfile_sync("DemoRepo", 44, "feat/44-livekit", true, true, true)
            .await
            .expect("idempotent re-entry");
        assert_eq!(outcome2.worktree.head_commit, outcome.worktree.head_commit);
        assert!(outcome2.updated_lockfiles.is_empty());
        assert_eq!(outcome2.lockfile_commit, None);
        assert!(!outcome2.lockfile_pushed);
        assert_eq!(
            git_rev_parse(&fx.origin_bare, "refs/heads/feat/44-livekit"),
            outcome.worktree.head_commit
        );

        // 3. Headless fallback git identity when local & global user.name/user.email are absent
        git_ok(&fx.repo_dir, &["config", "--unset", "user.name"]);
        git_ok(&fx.repo_dir, &["config", "--unset", "user.email"]);
        let no_id_runner = Arc::new(ScriptedPkgRunner::new(true, move |prog, args, cwd| {
            if prog == "cargo" && args == &["generate-lockfile".to_string()] {
                std::fs::write(cwd.join("Cargo.lock"), "# cargo lock v2\n").unwrap();
            }
            Ok(())
        }));
        let no_id_mgr = GitWorkspaceManager::with_runner(
            WorkspaceConfig::new(vec![fx.roots_dir.clone()]),
            no_id_runner,
        )
        .unwrap();
        let fb_outcome = no_id_mgr
            .prepare_with_lockfile_sync("DemoRepo", 4401, "feat/4401-noid", false, true, true)
            .await
            .expect("fallback identity commit should succeed");
        let author = git_ok(
            &fx.origin_bare,
            &["show", "-s", "--format=%an <%ae>", &fb_outcome.worktree.head_commit],
        );
        assert_eq!(author.trim(), "splitflowd <splitflowd@localhost>");

        // 4. Retry recovery after transient initial push failure (empty working-tree diff on retry)
        let hooks_dir = fx.origin_bare.join("hooks");
        std::fs::create_dir_all(&hooks_dir).unwrap();
        let pre_receive = hooks_dir.join("pre-receive");
        std::fs::write(&pre_receive, "#!/bin/sh\necho 'transient remote outage' >&2\nexit 1\n")
            .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = std::fs::metadata(&pre_receive).unwrap().permissions();
            perms.set_mode(0o755);
            std::fs::set_permissions(&pre_receive, perms).unwrap();
        }

        let retry_runner = Arc::new(ScriptedPkgRunner::new(true, move |prog, args, cwd| {
            if prog == "cargo" && args == &["generate-lockfile".to_string()] {
                std::fs::write(cwd.join("Cargo.lock"), "# cargo lock retry v3\n").unwrap();
            }
            Ok(())
        }));
        let retry_mgr = GitWorkspaceManager::with_runner(
            WorkspaceConfig::new(vec![fx.roots_dir.clone()]),
            retry_runner,
        )
        .unwrap();

        let first_attempt_err = retry_mgr
            .prepare_with_lockfile_sync("DemoRepo", 4402, "feat/4402-push-retry", false, true, true)
            .await
            .unwrap_err();
        assert!(
            first_attempt_err
                .to_string()
                .contains("git push lockfile commit"),
            "expected push failure on initial attempt, got: {first_attempt_err}"
        );

        // Transient outage clears; retrying identical call sees empty diff and pushes pending commit
        std::fs::remove_file(&pre_receive).unwrap();
        let recovered = retry_mgr
            .prepare_with_lockfile_sync("DemoRepo", 4402, "feat/4402-push-retry", false, true, true)
            .await
            .expect("retry after transient push failure should push pending lockfile commit");
        assert_eq!(recovered.updated_lockfiles, vec!["Cargo.lock".to_string()]);
        assert_eq!(
            recovered.lockfile_commit.as_deref(),
            Some(recovered.worktree.head_commit.as_str())
        );
        assert!(recovered.lockfile_pushed);
        assert_eq!(
            git_rev_parse(&fx.origin_bare, "refs/heads/feat/4402-push-retry"),
            recovered.worktree.head_commit
        );

        // Subsequent call after push is now synced -> true idempotent no-op
        let post_recovery = retry_mgr
            .prepare_with_lockfile_sync("DemoRepo", 4402, "feat/4402-push-retry", false, true, true)
            .await
            .expect("post-recovery idempotent call");
        assert!(post_recovery.updated_lockfiles.is_empty());
        assert_eq!(post_recovery.lockfile_commit, None);
        assert!(!post_recovery.lockfile_pushed);
    }

    #[tokio::test]
    async fn tc44_02_multi_package_manager_detection_and_leading_space_porcelain() {
        // 1. package-lock.json -> npm install --package-lock-only --ignore-scripts + npm ci (push_lockfile=false)
        let fx_npm = GitFixture::new();
        std::fs::write(fx_npm.repo_dir.join("package.json"), "{\"name\":\"npm-app\"}\n").unwrap();
        std::fs::write(fx_npm.repo_dir.join("package-lock.json"), "{\"lockfileVersion\":3}\n")
            .unwrap();
        git_ok(&fx_npm.repo_dir, &["add", "package.json", "package-lock.json"]);
        git_ok(&fx_npm.repo_dir, &["commit", "-m", "seed npm"]);
        git_ok(&fx_npm.repo_dir, &["push", "origin", "main"]);

        let npm_runner = Arc::new(ScriptedPkgRunner::new(false, |prog, args, cwd| {
            if prog == "npm"
                && args
                    == &[
                        "install".to_string(),
                        "--package-lock-only".to_string(),
                        "--ignore-scripts".to_string(),
                    ]
            {
                std::fs::write(
                    cwd.join("package-lock.json"),
                    "{\"lockfileVersion\":3,\"packages\":{}}\n",
                )
                .unwrap();
            }
            Ok(())
        }));
        let npm_mgr = GitWorkspaceManager::with_runner(
            WorkspaceConfig::new(vec![fx_npm.roots_dir.clone()]),
            npm_runner.clone(),
        )
        .unwrap();
        let npm_out = npm_mgr
            .prepare_with_lockfile_sync("DemoRepo", 4402, "feat/4402-npm", true, true, false)
            .await
            .expect("npm lockfile sync");
        assert_eq!(npm_out.updated_lockfiles, vec!["package-lock.json"]);
        assert!(!npm_out.lockfile_pushed);
        assert_eq!(
            npm_runner.recorded_commands(),
            vec![
                (
                    "npm".into(),
                    vec![
                        "install".into(),
                        "--package-lock-only".into(),
                        "--ignore-scripts".into()
                    ],
                    npm_out.worktree.worktree_path.clone()
                ),
                (
                    "npm".into(),
                    vec!["ci".into()],
                    npm_out.worktree.worktree_path.clone()
                ),
            ]
        );
        // Remote bare repo must NOT have feat/4402-npm when push_lockfile=false
        let remote_refs = git_ok(&fx_npm.origin_bare, &["branch", "--list", "feat/4402-npm"]);
        assert!(remote_refs.trim().is_empty());

        // 2. yarn.lock -> yarn install --ignore-scripts + yarn install --frozen-lockfile
        let fx_yarn = GitFixture::new();
        std::fs::write(fx_yarn.repo_dir.join("package.json"), "{\"name\":\"yarn-app\"}\n").unwrap();
        std::fs::write(fx_yarn.repo_dir.join("yarn.lock"), "# yarn lockfile v1\n").unwrap();
        git_ok(&fx_yarn.repo_dir, &["add", "package.json", "yarn.lock"]);
        git_ok(&fx_yarn.repo_dir, &["commit", "-m", "seed yarn"]);
        git_ok(&fx_yarn.repo_dir, &["push", "origin", "main"]);

        let yarn_runner = Arc::new(ScriptedPkgRunner::new(false, |prog, args, cwd| {
            if prog == "yarn"
                && args == &["install".to_string(), "--ignore-scripts".to_string()]
            {
                std::fs::write(cwd.join("yarn.lock"), "# yarn lockfile v1\nreact@^19: {}\n")
                    .unwrap();
            }
            Ok(())
        }));
        let yarn_mgr = GitWorkspaceManager::with_runner(
            WorkspaceConfig::new(vec![fx_yarn.roots_dir.clone()]),
            yarn_runner.clone(),
        )
        .unwrap();
        let yarn_out = yarn_mgr
            .prepare_with_lockfile_sync("DemoRepo", 4403, "feat/4403-yarn", true, true, false)
            .await
            .expect("yarn lockfile sync");
        assert_eq!(yarn_out.updated_lockfiles, vec!["yarn.lock"]);
        assert_eq!(
            yarn_runner.recorded_commands(),
            vec![
                (
                    "yarn".into(),
                    vec!["install".into(), "--ignore-scripts".into()],
                    yarn_out.worktree.worktree_path.clone()
                ),
                (
                    "yarn".into(),
                    vec!["install".into(), "--frozen-lockfile".into()],
                    yarn_out.worktree.worktree_path.clone()
                ),
            ]
        );

        // 3. Tier-2 bootstrap: package.json without existing lockfile -> creates ?? package-lock.json
        let fx_boot = GitFixture::new();
        std::fs::write(fx_boot.repo_dir.join("package.json"), "{\"name\":\"boot\"}\n").unwrap();
        git_ok(&fx_boot.repo_dir, &["add", "package.json"]);
        git_ok(&fx_boot.repo_dir, &["commit", "-m", "seed manifest only"]);
        git_ok(&fx_boot.repo_dir, &["push", "origin", "main"]);

        let boot_runner = Arc::new(ScriptedPkgRunner::new(false, |prog, _args, cwd| {
            if prog == "npm" {
                std::fs::write(cwd.join("package-lock.json"), "{\"lockfileVersion\":3}\n").unwrap();
            }
            Ok(())
        }));
        let boot_mgr = GitWorkspaceManager::with_runner(
            WorkspaceConfig::new(vec![fx_boot.roots_dir.clone()]),
            boot_runner,
        )
        .unwrap();
        let boot_out = boot_mgr
            .prepare_with_lockfile_sync("DemoRepo", 4404, "feat/4404-boot", false, true, false)
            .await
            .expect("tier-2 bootstrap");
        assert_eq!(boot_out.updated_lockfiles, vec!["package-lock.json"]);

        // 4. Empty repo without any lockfile or manifest fails closed with Worktree error
        let fx_empty = GitFixture::new();
        let empty_mgr = fx_empty.manager();
        assert!(matches!(
            empty_mgr
                .prepare_with_lockfile_sync("DemoRepo", 4405, "feat/4405-none", false, true, false)
                .await,
            Err(SplitFlowError::Worktree(_))
        ));
    }

    #[tokio::test]
    async fn tc44_03_lockfile_security_gate_rejects_non_lockfiles_symlinks_and_protected_branches() {
        let fx = GitFixture::new();
        std::fs::write(fx.repo_dir.join("package.json"), "{\"name\":\"sec\"}\n").unwrap();
        std::fs::write(fx.repo_dir.join("pnpm-lock.yaml"), "lockfileVersion: '9.0'\n").unwrap();
        git_ok(&fx.repo_dir, &["add", "package.json", "pnpm-lock.yaml"]);
        git_ok(&fx.repo_dir, &["commit", "-m", "seed sec"]);
        git_ok(&fx.repo_dir, &["push", "origin", "main"]);
        let base_sha = git_rev_parse(&fx.repo_dir, "HEAD");

        // 1. push_lockfile=true with update_lockfile=false rejected before spawning anything
        let noop_runner = Arc::new(ScriptedPkgRunner::new(false, |_p, _a, _c| Ok(())));
        let mgr = GitWorkspaceManager::with_runner(
            WorkspaceConfig::new(vec![fx.roots_dir.clone()]),
            noop_runner.clone(),
        )
        .unwrap();
        assert!(matches!(
            mgr.prepare_with_lockfile_sync("DemoRepo", 4410, "feat/4410", false, false, true)
                .await,
            Err(SplitFlowError::ContractViolation(_))
        ));
        assert!(noop_runner.recorded_commands().is_empty());

        // 2. Protected branches: "main", "master", and custom origin/HEAD "trunk" even when primary is on "develop"
        for bad_branch in ["main", "master"] {
            assert!(matches!(
                mgr.prepare_with_lockfile_sync("DemoRepo", 4411, bad_branch, false, true, true)
                    .await,
                Err(SplitFlowError::ContractViolation(_))
            ));
        }
        git_ok(&fx.repo_dir, &["checkout", "-b", "develop"]);
        assert!(matches!(
            mgr.prepare_with_lockfile_sync("DemoRepo", 4412, "main", false, true, true)
                .await,
            Err(SplitFlowError::ContractViolation(_))
        ));
        git_ok(&fx.repo_dir, &["push", "origin", "HEAD:refs/heads/trunk"]);
        git_ok(&fx.origin_bare, &["symbolic-ref", "HEAD", "refs/heads/trunk"]);
        git_ok(&fx.repo_dir, &["remote", "set-head", "origin", "trunk"]);
        assert!(matches!(
            mgr.prepare_with_lockfile_sync("DemoRepo", 4413, "trunk", false, true, true)
                .await,
            Err(SplitFlowError::ContractViolation(_))
        ));
        git_ok(&fx.origin_bare, &["symbolic-ref", "HEAD", "refs/heads/main"]);
        git_ok(&fx.repo_dir, &["remote", "set-head", "origin", "main"]);
        git_ok(&fx.repo_dir, &["checkout", "main"]);
        assert!(noop_runner.recorded_commands().is_empty());

        // 3f. Pure porcelain -z parser unit assertions (including leading space & 2-token rename/copy)
        assert_eq!(
            audit_lockfile_only_porcelain_z(" M Cargo.lock\0?? pnpm-lock.yaml\0").unwrap(),
            vec!["Cargo.lock".to_string(), "pnpm-lock.yaml".to_string()]
        );
        for bad_porcelain in [
            "R  pnpm-lock.yaml\0old.txt\0",
            "C  Cargo.lock\0src/lib.rs\0",
            "D  Cargo.lock\0",
            " D pnpm-lock.yaml\0",
            "T  pnpm-lock.yaml\0",
            "UU Cargo.lock\0",
            "?? sub/Cargo.lock\0",
            " M Cargo.lock\0 M package.json\0",
        ] {
            assert!(
                matches!(
                    audit_lockfile_only_porcelain_z(bad_porcelain),
                    Err(SplitFlowError::ContractViolation(_))
                ),
                "expected ContractViolation for porcelain '{bad_porcelain:?}'"
            );
        }

        // 3a..3e1: Fault-injected side effects on existing lockfile repo
        let outside_secret = fx.outside_secret.clone();
        for (idx, side_effect) in [
            "tracked_source",
            "untracked_nested",
            "subdir_lockfile",
            "deleted_lockfile",
            "external_symlink",
        ]
        .into_iter()
        .enumerate()
        {
            let secret_clone = outside_secret.clone();
            let issue_no = 4420 + idx as u64;
            let branch = format!("feat/{issue_no}-{side_effect}");
            let bad_runner = Arc::new(ScriptedPkgRunner::new(false, move |_prog, _args, cwd| {
                match side_effect {
                    "tracked_source" => {
                        std::fs::write(cwd.join("pnpm-lock.yaml"), "lockfileVersion: '9.1'\n")
                            .unwrap();
                        std::fs::write(cwd.join("README.md"), "# tampered\n").unwrap();
                    }
                    "untracked_nested" => {
                        std::fs::write(cwd.join("pnpm-lock.yaml"), "lockfileVersion: '9.1'\n")
                            .unwrap();
                        std::fs::create_dir_all(cwd.join("nested_dir")).unwrap();
                        std::fs::write(cwd.join("nested_dir/backdoor.txt"), "pwn\n").unwrap();
                    }
                    "subdir_lockfile" => {
                        std::fs::create_dir_all(cwd.join("apps/web")).unwrap();
                        std::fs::write(
                            cwd.join("apps/web/pnpm-lock.yaml"),
                            "lockfileVersion: '9.0'\n",
                        )
                        .unwrap();
                    }
                    "deleted_lockfile" => {
                        std::fs::remove_file(cwd.join("pnpm-lock.yaml")).unwrap();
                    }
                    "external_symlink" => {
                        std::fs::remove_file(cwd.join("pnpm-lock.yaml")).unwrap();
                        #[cfg(unix)]
                        make_symlink(&secret_clone, &cwd.join("pnpm-lock.yaml"));
                    }
                    _ => unreachable!(),
                }
                Ok(())
            }));
            let bad_mgr = GitWorkspaceManager::with_runner(
                WorkspaceConfig::new(vec![fx.roots_dir.clone()]),
                bad_runner,
            )
            .unwrap();
            let res = bad_mgr
                .prepare_with_lockfile_sync("DemoRepo", issue_no, &branch, false, true, true)
                .await;
            assert!(
                matches!(res, Err(SplitFlowError::ContractViolation(_))),
                "case '{side_effect}' must fail with ContractViolation, got {res:?}"
            );

            let wt_path = fx.roots_dir.join(format!("DemoRepo-wt-{issue_no}"));
            assert_eq!(git_rev_parse(&wt_path, "HEAD"), base_sha);
            assert!(git_ok(&wt_path, &["diff", "--cached", "--name-only"])
                .trim()
                .is_empty());
            assert!(git_ok(&fx.origin_bare, &["branch", "--list", &branch])
                .trim()
                .is_empty());
            if side_effect == "untracked_nested" {
                // Forensic preservation: never silently wiped by git clean/reset
                assert!(wt_path.join("nested_dir/backdoor.txt").exists());
            }
        }

        // 3e2 (F-44-01): In-worktree untracked symlink (`?? package-lock.json -> package.json`) rejected!
        #[cfg(unix)]
        {
            let fx_in = GitFixture::new();
            std::fs::write(fx_in.repo_dir.join("package.json"), "{\"name\":\"in-sym\"}\n")
                .unwrap();
            git_ok(&fx_in.repo_dir, &["add", "package.json"]);
            git_ok(&fx_in.repo_dir, &["commit", "-m", "seed package.json"]);
            git_ok(&fx_in.repo_dir, &["push", "origin", "main"]);
            let in_base = git_rev_parse(&fx_in.repo_dir, "HEAD");

            let in_sym_runner = Arc::new(ScriptedPkgRunner::new(false, |prog, _args, cwd| {
                if prog == "npm" {
                    make_symlink(Path::new("package.json"), &cwd.join("package-lock.json"));
                }
                Ok(())
            }));
            let in_sym_mgr = GitWorkspaceManager::with_runner(
                WorkspaceConfig::new(vec![fx_in.roots_dir.clone()]),
                in_sym_runner,
            )
            .unwrap();
            let res = in_sym_mgr
                .prepare_with_lockfile_sync(
                    "DemoRepo",
                    4430,
                    "feat/4430-in-wt-symlink",
                    false,
                    true,
                    true,
                )
                .await;
            assert!(
                matches!(res, Err(SplitFlowError::ContractViolation(_))),
                "in-worktree symlink must be rejected with ContractViolation, got {res:?}"
            );
            let wt_in = fx_in.roots_dir.join("DemoRepo-wt-4430");
            assert_eq!(git_rev_parse(&wt_in, "HEAD"), in_base);
            assert!(git_ok(&wt_in, &["diff", "--cached", "--name-only"])
                .trim()
                .is_empty());
            assert!(git_ok(
                &fx_in.origin_bare,
                &["branch", "--list", "feat/4430-in-wt-symlink"]
            )
            .trim()
            .is_empty());
        }
    }

    #[tokio::test]
    async fn tc_73_04_multi_commit_squash_merge_after_main_advanced_and_verified_pr_head() {
        let fx = GitFixture::new();
        let mgr = fx.manager();

        // 1. Prepare linked issue worktree on feat/73 and commit 2 separate commits (c1, c2)
        let ctx = mgr
            .prepare("DemoRepo", 73, "feat/73", false)
            .await
            .expect("prepare feat/73");
        std::fs::create_dir_all(ctx.worktree_path.join("src")).unwrap();
        std::fs::write(ctx.worktree_path.join("src/part1.rs"), "pub fn p1() -> i32 { 1 }\n")
            .unwrap();
        git_ok(&ctx.worktree_path, &["add", "src/part1.rs"]);
        git_ok(&ctx.worktree_path, &["commit", "-m", "feat/73 commit c1"]);

        std::fs::write(ctx.worktree_path.join("src/part2.rs"), "pub fn p2() -> i32 { 2 }\n")
            .unwrap();
        git_ok(&ctx.worktree_path, &["add", "src/part2.rs"]);
        git_ok(&ctx.worktree_path, &["commit", "-m", "feat/73 commit c2"]);
        let _tip_73 = git_rev_parse(&ctx.worktree_path, "HEAD");
        git_ok(&ctx.worktree_path, &["push", "-u", "origin", "feat/73"]);

        // Advance origin/main with unrelated commit m1, then squash-merge feat/73 as s1,
        // then advance origin/main again with m2 (simulating busy main before & after squash).
        let merger = fx.fresh_clone("merger-73");
        std::fs::write(merger.join("UNRELATED_BEFORE.md"), "commit m1\n").unwrap();
        git_ok(&merger, &["add", "UNRELATED_BEFORE.md"]);
        git_ok(&merger, &["commit", "-m", "unrelated m1 on main"]);

        git_ok(&merger, &["merge", "--squash", "origin/feat/73"]);
        git_ok(&merger, &["commit", "-m", "squash merge feat/73 (#73)"]);

        std::fs::write(merger.join("UNRELATED_AFTER.md"), "commit m2\n").unwrap();
        git_ok(&merger, &["add", "UNRELATED_AFTER.md"]);
        git_ok(&merger, &["commit", "-m", "unrelated m2 after squash"]);
        let m2 = git_rev_parse(&merger, "HEAD");
        git_ok(&merger, &["push", "origin", "main"]);

        // 2. Standalone cleanup("DemoRepo", 73, true) (verified_merged_head_sha = None)
        // must succeed via Stage E historical first-parent squash-tree equivalence.
        let cleanup_res = mgr
            .cleanup("DemoRepo", 73, true)
            .await
            .expect("standalone cleanup must succeed via Stage E");
        assert_eq!(cleanup_res["worktree_removed"], serde_json::json!(true));
        assert_eq!(cleanup_res["deleted_branch"], serde_json::json!("feat/73"));
        assert_eq!(cleanup_res["main_head_commit"], serde_json::json!(m2));
        assert!(!ctx.worktree_path.exists());
        assert_eq!(git_rev_parse(&fx.repo_dir, "HEAD"), m2);

        // 3. cleanup_verified_pr_merge: accepts matching verified_merged_head_sha,
        // but still fails closed on dirty worktree or mismatched unmerged SHA.
        let ctx74 = mgr
            .prepare("DemoRepo", 74, "feat/74-verified-head", false)
            .await
            .expect("prepare feat/74-verified-head");
        std::fs::write(
            ctx74.worktree_path.join("src/unmerged.rs"),
            "pub fn unmerged() {}\n",
        )
        .unwrap();
        git_ok(&ctx74.worktree_path, &["add", "src/unmerged.rs"]);
        git_ok(&ctx74.worktree_path, &["commit", "-m", "feat/74 tip"]);
        let tip_74 = git_rev_parse(&ctx74.worktree_path, "HEAD");

        // Dirty untracked file -> MUST fail closed even when verified_merged_head_sha matches tip
        std::fs::write(ctx74.worktree_path.join("dirty.tmp"), "untracked\n").unwrap();
        let dirty_err = mgr
            .cleanup_verified_pr_merge("DemoRepo", 74, true, Some(&tip_74))
            .await
            .unwrap_err();
        assert!(
            matches!(dirty_err, SplitFlowError::Worktree(_)),
            "dirty worktree must fail closed with Worktree error, got {dirty_err:?}"
        );
        assert!(ctx74.worktree_path.exists());

        // Clean dirty file; mismatched SHA against unmerged tip -> MUST fail closed
        std::fs::remove_file(ctx74.worktree_path.join("dirty.tmp")).unwrap();
        let wrong_sha = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let mismatch_err = mgr
            .cleanup_verified_pr_merge("DemoRepo", 74, true, Some(wrong_sha))
            .await
            .unwrap_err();
        assert!(
            matches!(mismatch_err, SplitFlowError::Worktree(_)),
            "mismatched verified_merged_head_sha on unmerged tip must fail closed, got {mismatch_err:?}"
        );
        assert!(ctx74.worktree_path.exists());

        // Matching verified_merged_head_sha on clean worktree -> succeeds!
        let verified_res = mgr
            .cleanup_verified_pr_merge("DemoRepo", 74, true, Some(&tip_74))
            .await
            .expect("cleanup_verified_pr_merge must succeed when tip matches verified_merged_head_sha");
        assert_eq!(verified_res["worktree_removed"], serde_json::json!(true));
        assert_eq!(
            verified_res["deleted_branch"],
            serde_json::json!("feat/74-verified-head")
        );
        assert!(!ctx74.worktree_path.exists());
    }
}
