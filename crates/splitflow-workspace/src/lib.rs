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
pub use manager::{FsProbeHook, GitWorkspaceManager};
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
}
