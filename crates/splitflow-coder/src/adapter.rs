use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use serde_json::json;
use splitflow_core::{CoderEngineAdapter, CoderEngineKind, CoderTaskSpec, SplitFlowResult};

use crate::config::{
    validate_task_hygiene, verify_frozen_spec_on_disk, verify_isolated_worktree, CoderConfig,
};
use crate::diff_guard::{audit_post_run_changes, WorktreeBaseline};
use crate::prompt::{build_engine_command, compile_contract_prompt};
use crate::spawner::{CoderProcessSpawner, CoderSpawnRequest};
use crate::stream_filter::condense_coder_output_line;

/// Controlled headless coding engine adapter implementing [`CoderEngineAdapter`] (`DD-1`..`DD-5`).
pub struct HeadlessCoderAdapter<S: CoderProcessSpawner> {
    config: CoderConfig,
    spawner: S,
}

impl<S: CoderProcessSpawner> HeadlessCoderAdapter<S> {
    pub fn new(config: CoderConfig, spawner: S) -> Self {
        Self { config, spawner }
    }

    pub fn config(&self) -> &CoderConfig {
        &self.config
    }

    pub fn spawner(&self) -> &S {
        &self.spawner
    }
}

#[async_trait]
impl<S: CoderProcessSpawner + 'static> CoderEngineAdapter for HeadlessCoderAdapter<S> {
    fn engine_kind(&self) -> CoderEngineKind {
        self.config.engine
    }

    async fn dispatch_coding(&self, spec: CoderTaskSpec) -> SplitFlowResult<String> {
        // Gate 1: Contract, runtime bounds, hint safety, and test_commands hygiene
        validate_task_hygiene(&spec)?;

        // Gate 2: Isolated linked git worktree confinement (blocks /, $HOME, symlinks, primary repo)
        let canonical_worktree = verify_isolated_worktree(&spec.worktree.worktree_path).await?;

        // Gate 3: On-disk non-empty frozen specification verification
        if self.config.require_frozen_spec {
            verify_frozen_spec_on_disk(&canonical_worktree, &spec.spec_path)?;
        }

        // Capture pre-spawn HEAD + dirty/ignored SHA-256 baseline
        let baseline = WorktreeBaseline::capture(&canonical_worktree).await?;

        // Compile deterministic contract prompt and engine argv (no shell)
        let compiled_prompt = compile_contract_prompt(&spec);
        let (program, args) = build_engine_command(&self.config, &spec, &compiled_prompt)?;

        let mut env = BTreeMap::new();
        env.insert("GIT_TERMINAL_PROMPT".into(), "0".into());
        env.insert("CI".into(), "true".into());

        let mut initial_metadata = BTreeMap::new();
        initial_metadata.insert("repo_name".into(), json!(spec.worktree.repo_name));
        initial_metadata.insert("issue_number".into(), json!(spec.worktree.issue_number));
        initial_metadata.insert("branch_name".into(), json!(spec.worktree.branch_name));
        initial_metadata.insert("spec_path".into(), json!(spec.spec_path));
        initial_metadata.insert("allowed_paths".into(), json!(spec.allowed_paths));

        let audit_worktree = canonical_worktree.clone();
        let audit_allowed = spec.allowed_paths.clone();
        let post_exit_audit = Box::new(move |_exit_code: Option<i32>| {
            Box::pin(async move {
                audit_post_run_changes(&audit_worktree, &baseline, &audit_allowed).await
            })
                as std::pin::Pin<
                    Box<dyn std::future::Future<Output = crate::PostRunAuditOutcome> + Send>,
                >
        });

        let req = CoderSpawnRequest {
            engine: spec.engine,
            program,
            args,
            cwd: canonical_worktree,
            env,
            max_runtime: Duration::from_secs(spec.max_runtime_seconds),
            initial_metadata,
            line_filter: Arc::new(condense_coder_output_line),
            post_exit_audit,
        };

        self.spawner.spawn_coder_process(req).await
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::os::unix::fs::{symlink, PermissionsExt};
    use std::path::{Path, PathBuf};
    use std::process::Command as StdCommand;
    use std::sync::Arc;
    use std::time::Duration;

    use splitflow_core::{
        CoderEngineAdapter, CoderEngineKind, CoderTaskSpec, JobSnapshot, JobStatus, JobSupervisor,
        SplitFlowError, WorktreeContext,
    };
    use tempfile::TempDir;

    use crate::{
        build_engine_command, compile_contract_prompt, condense_coder_output_line, CoderConfig,
        HeadlessCoderAdapter, LocalTestSupervisor,
    };

    struct GitFixture {
        _temp: TempDir,
        primary_repo: PathBuf,
        worktree_dir: PathBuf,
        bin_dir: PathBuf,
        witness_path: PathBuf,
        head_sha: String,
    }

    impl GitFixture {
        fn new() -> Self {
            let temp = TempDir::new().expect("create tempdir");
            let root = temp.path();
            let primary_repo = root.join("roots/DemoRepo");
            let worktree_dir = root.join("roots/DemoRepo-wt-13");
            let bin_dir = root.join("bin");
            let witness_path = root.join("witness.txt");

            fs::create_dir_all(&primary_repo).expect("mkdir primary");
            fs::create_dir_all(&bin_dir).expect("mkdir bin");

            run_git(&primary_repo, &["init", "-b", "main"]);
            run_git(&primary_repo, &["config", "user.email", "test@splitflow.local"]);
            run_git(&primary_repo, &["config", "user.name", "SplitFlow Test"]);

            // Commit 1: base files so HEAD~1 exists for reset tests
            fs::write(
                primary_repo.join(".gitignore"),
                "target/\n.env\n.env.*\n*.pem\n*.key\nsecrets/\n",
            )
            .expect("write .gitignore");
            fs::create_dir_all(primary_repo.join("src/coder")).expect("mkdir src/coder");
            fs::create_dir_all(primary_repo.join("src/coder_evil")).expect("mkdir src/coder_evil");
            fs::create_dir_all(primary_repo.join("docs/design/issue-13")).expect("mkdir design");
            fs::write(primary_repo.join("Cargo.lock"), "# lock v1\n").expect("write Cargo.lock");
            fs::write(primary_repo.join("src/coder/mod.rs"), "// initial\n").expect("write mod.rs");
            fs::write(primary_repo.join("src/coder_evil/hack.rs"), "// evil\n")
                .expect("write hack.rs");
            fs::write(primary_repo.join("src/other.rs"), "// other\n").expect("write other.rs");
            fs::write(primary_repo.join("src/hotfix.rs"), "// hotfix\n").expect("write hotfix.rs");
            run_git(&primary_repo, &["add", "."]);
            run_git(&primary_repo, &["commit", "-m", "initial commit"]);

            // Commit 2: add frozen spec document
            fs::write(
                primary_repo.join("docs/design/issue-13/design.md"),
                "# Frozen Design Issue #13\nDD-1..DD-6\n",
            )
            .expect("write frozen spec");
            run_git(&primary_repo, &["add", "docs/design/issue-13/design.md"]);
            run_git(&primary_repo, &["commit", "-m", "add frozen spec"]);

            // Create real linked git worktree
            run_git(
                &primary_repo,
                &[
                    "worktree",
                    "add",
                    "-b",
                    "codex/13-test",
                    worktree_dir.to_str().unwrap(),
                    "main",
                ],
            );

            let head_sha = run_git_stdout(&worktree_dir, &["rev-parse", "HEAD"]);

            Self {
                _temp: temp,
                primary_repo,
                worktree_dir,
                bin_dir,
                witness_path,
                head_sha,
            }
        }

        fn write_fake_cli(&self, name: &str, body: &str) -> PathBuf {
            let script_path = self.bin_dir.join(name);
            let full_script = format!(
                "#!/bin/sh\nset -eu\nWITNESS=\"{}\"\n{{\n  printf 'PWD=%s\\n' \"$(pwd -P)\"\n  printf 'PROG=%s\\n' \"$0\"\n  printf 'GIT_TERMINAL_PROMPT=%s\\n' \"${{GIT_TERMINAL_PROMPT:-}}\"\n  printf 'CI=%s\\n' \"${{CI:-}}\"\n  for a in \"$@\"; do\n    printf 'ARG=%s\\n' \"$a\"\n  done\n}} > \"$WITNESS\"\n{}\n",
                self.witness_path.display(),
                body
            );
            fs::write(&script_path, full_script).expect("write fake cli");
            let mut perms = fs::metadata(&script_path).unwrap().permissions();
            perms.set_mode(0o755);
            fs::set_permissions(&script_path, perms).expect("chmod +x");
            script_path
        }

        fn base_spec(&self, allowed_paths: Vec<&str>) -> CoderTaskSpec {
            CoderTaskSpec {
                worktree: WorktreeContext {
                    repo_name: "DemoRepo".into(),
                    issue_number: 13,
                    branch_name: "codex/13-test".into(),
                    worktree_path: self.worktree_dir.clone(),
                    base_commit: self.head_sha.clone(),
                    head_commit: self.head_sha.clone(),
                },
                spec_path: "docs/design/issue-13/design.md".into(),
                allowed_paths: allowed_paths.into_iter().map(String::from).collect(),
                instruction: "Implement splitflow-coder per frozen spec.".into(),
                test_commands: vec![vec!["cargo".into(), "test".into(), "-p".into(), "splitflow-coder".into()]],
                engine: CoderEngineKind::Agy,
                model_hint: None,
                effort_hint: None,
                max_runtime_seconds: 60,
            }
        }
    }

    fn run_git(dir: &Path, args: &[&str]) {
        let status = StdCommand::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .env("GIT_TERMINAL_PROMPT", "0")
            .status()
            .expect("spawn git");
        assert!(status.success(), "git {:?} failed in {}", args, dir.display());
    }

    fn run_git_stdout(dir: &Path, args: &[&str]) -> String {
        let out = StdCommand::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .env("GIT_TERMINAL_PROMPT", "0")
            .output()
            .expect("spawn git");
        assert!(out.status.success(), "git {:?} failed", args);
        String::from_utf8(out.stdout).unwrap().trim().to_string()
    }

    async fn wait_for_terminal(supervisor: &LocalTestSupervisor, job_id: &str) -> JobSnapshot {
        for _ in 0..200 {
            let snap = supervisor.poll(job_id, 200).await.expect("poll job");
            if snap.status != JobStatus::Running && snap.status != JobStatus::Queued {
                return snap;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        panic!("job {job_id} did not reach terminal state in time");
    }

    /// TC-01: Pre-dispatch contract, hint-injection, runtime, and on-disk frozen spec gates.
    #[tokio::test]
    async fn tc01_pre_dispatch_contract_and_missing_frozen_spec_gates() {
        let fx = GitFixture::new();
        let fake_agy = fx.write_fake_cli("fake-agy.sh", "exit 0");
        let cfg = CoderConfig {
            agy_bin: fake_agy,
            require_frozen_spec: true,
            ..CoderConfig::default()
        };
        let adapter = HeadlessCoderAdapter::new(cfg, LocalTestSupervisor::new());

        // 1a. Empty allowed_paths
        let mut s = fx.base_spec(vec![]);
        assert!(matches!(
            adapter.dispatch_coding(s.clone()).await,
            Err(SplitFlowError::ContractViolation(_))
        ));

        // 1b. Escaping allowed_paths
        s = fx.base_spec(vec!["../escape"]);
        assert!(matches!(
            adapter.dispatch_coding(s).await,
            Err(SplitFlowError::ContractViolation(_))
        ));

        // 1c. Overlap with docs/design/
        s = fx.base_spec(vec!["docs/design/issue-13"]);
        assert!(matches!(
            adapter.dispatch_coding(s).await,
            Err(SplitFlowError::ContractViolation(_))
        ));

        // 1d. max_runtime_seconds = 0
        s = fx.base_spec(vec!["src/coder"]);
        s.max_runtime_seconds = 0;
        assert!(matches!(
            adapter.dispatch_coding(s).await,
            Err(SplitFlowError::ContractViolation(_))
        ));

        // 1e. CLI option injection in model_hint
        s = fx.base_spec(vec!["src/coder"]);
        s.model_hint = Some("--yolo".into());
        assert!(matches!(
            adapter.dispatch_coding(s).await,
            Err(SplitFlowError::ContractViolation(_))
        ));

        // 2a. Missing frozen spec file
        let spec_file = fx.worktree_dir.join("docs/design/issue-13/design.md");
        fs::remove_file(&spec_file).unwrap();
        s = fx.base_spec(vec!["src/coder"]);
        assert!(matches!(
            adapter.dispatch_coding(s).await,
            Err(SplitFlowError::ContractViolation(_))
        ));

        // 2b. Whitespace-only frozen spec file
        fs::write(&spec_file, "   \n\t  \n").unwrap();
        s = fx.base_spec(vec!["src/coder"]);
        assert!(matches!(
            adapter.dispatch_coding(s).await,
            Err(SplitFlowError::ContractViolation(_))
        ));

        // 2c. Symlink frozen spec escaping outside worktree
        fs::remove_file(&spec_file).unwrap();
        symlink("/etc/hosts", &spec_file).unwrap();
        s = fx.base_spec(vec!["src/coder"]);
        assert!(matches!(
            adapter.dispatch_coding(s).await,
            Err(SplitFlowError::ContractViolation(_))
        ));

        // 0 subprocesses spawned
        assert!(!fx.witness_path.exists(), "witness file must not exist on rejected dispatches");
    }

    /// TC-02: Primary workspace, $HOME, /, subdirectory, and symlink worktree_path lockouts.
    #[tokio::test]
    async fn tc02_primary_workspace_and_home_confinement_lockout() {
        let fx = GitFixture::new();
        let fake_agy = fx.write_fake_cli("fake-agy.sh", "exit 0");
        let cfg = CoderConfig {
            agy_bin: fake_agy,
            require_frozen_spec: true,
            ..CoderConfig::default()
        };
        let adapter = HeadlessCoderAdapter::new(cfg, LocalTestSupervisor::new());

        // 1. Primary Git repository directory (git-dir == git-common-dir)
        let mut s = fx.base_spec(vec!["src/coder"]);
        s.worktree.worktree_path = fx.primary_repo.clone();
        let err = adapter.dispatch_coding(s).await.unwrap_err();
        assert!(matches!(err, SplitFlowError::ContractViolation(_)));
        assert!(err.to_string().contains("primary git workspace"));

        // 2a. $HOME directory
        if let Some(home) = std::env::var_os("HOME") {
            let mut s = fx.base_spec(vec!["src/coder"]);
            s.worktree.worktree_path = PathBuf::from(home);
            assert!(matches!(
                adapter.dispatch_coding(s).await,
                Err(SplitFlowError::ContractViolation(_))
            ));
        }

        // 2b. Filesystem root '/'
        let mut s = fx.base_spec(vec!["src/coder"]);
        s.worktree.worktree_path = PathBuf::from("/");
        assert!(matches!(
            adapter.dispatch_coding(s).await,
            Err(SplitFlowError::ContractViolation(_))
        ));

        // 2c. Subdirectory inside worktree instead of worktree root
        let mut s = fx.base_spec(vec!["src/coder"]);
        s.worktree.worktree_path = fx.worktree_dir.join("src");
        assert!(matches!(
            adapter.dispatch_coding(s).await,
            Err(SplitFlowError::ContractViolation(_))
        ));

        // 2d. Symlink pointing to worktree
        let wt_link = fx.worktree_dir.parent().unwrap().join("wt-link");
        symlink(&fx.worktree_dir, &wt_link).unwrap();
        let mut s = fx.base_spec(vec!["src/coder"]);
        s.worktree.worktree_path = wt_link;
        assert!(matches!(
            adapter.dispatch_coding(s).await,
            Err(SplitFlowError::ContractViolation(_))
        ));

        assert!(!fx.witness_path.exists(), "witness file must not exist on rejected dispatches");
    }

    /// TC-03: Multi-engine CLI command construction, deterministic prompt injection, and cwd witness.
    #[tokio::test]
    async fn tc03_multi_engine_cli_command_construction_and_prompt_injection() {
        let fx = GitFixture::new();
        let fake_cli = fx.write_fake_cli("fake-cli.sh", "exit 0");

        let mut cfg = CoderConfig {
            agy_bin: fake_cli.clone(),
            claude_bin: fake_cli.clone(),
            codex_bin: fake_cli.clone(),
            custom_bin: None,
            custom_args: vec!["--run".into(), "{prompt}".into()],
            require_frozen_spec: true,
            ..CoderConfig::default()
        };

        let mut spec = fx.base_spec(vec!["src/coder", "tests/coder"]);
        spec.model_hint = Some("o3".into());
        spec.effort_hint = Some("high".into());

        // Deterministic prompt checks
        let prompt1 = compile_contract_prompt(&spec);
        let prompt2 = compile_contract_prompt(&spec);
        assert_eq!(prompt1, prompt2, "prompt must be 100% deterministic");
        assert!(prompt1.contains("docs/design/issue-13/design.md"));
        assert!(prompt1.contains("src/coder"));
        assert!(prompt1.contains("tests/coder"));
        assert!(prompt1.contains("cargo test -p splitflow-coder"));
        assert!(prompt1.contains("Implement splitflow-coder per frozen spec."));

        // Agy argv
        spec.engine = CoderEngineKind::Agy;
        let (_, agy_args) = build_engine_command(&cfg, &spec, &prompt1).unwrap();
        assert_eq!(
            agy_args,
            vec![
                "-p",
                prompt1.as_str(),
                "--output-format",
                "stream-json",
                "--model",
                "o3",
                "--effort",
                "high"
            ]
        );

        // Claude argv
        spec.engine = CoderEngineKind::Claude;
        let (_, claude_args) = build_engine_command(&cfg, &spec, &prompt1).unwrap();
        assert_eq!(
            claude_args,
            vec![
                "-p",
                prompt1.as_str(),
                "--output-format",
                "stream-json",
                "--verbose",
                "--model",
                "o3",
                "--effort",
                "high"
            ]
        );

        // Codex argv
        spec.engine = CoderEngineKind::Codex;
        let (_, codex_args) = build_engine_command(&cfg, &spec, &prompt1).unwrap();
        assert_eq!(
            codex_args,
            vec![
                "exec",
                "--json",
                "--model",
                "o3",
                "-c",
                "model_reasoning_effort=\"high\"",
                prompt1.as_str()
            ]
        );

        // Custom with None returns Unsupported
        spec.engine = CoderEngineKind::Custom;
        assert!(matches!(
            build_engine_command(&cfg, &spec, &prompt1),
            Err(SplitFlowError::Unsupported(_))
        ));

        // Custom with Some binary substitutes {prompt}
        cfg.custom_bin = Some(fake_cli.clone());
        let (custom_prog, custom_args) = build_engine_command(&cfg, &spec, &prompt1).unwrap();
        assert_eq!(custom_prog, fake_cli.as_os_str());
        assert_eq!(custom_args, vec!["--run", prompt1.as_str()]);

        // Live spawn witness check for Agy verifying cwd == canonicalize(wt-13) and env
        spec.engine = CoderEngineKind::Agy;
        let supervisor = LocalTestSupervisor::new();
        let adapter = HeadlessCoderAdapter::new(cfg, supervisor);
        let job_id = adapter.dispatch_coding(spec).await.expect("dispatch agy");
        let snap = wait_for_terminal(adapter.spawner(), &job_id).await;
        assert_eq!(snap.status, JobStatus::Succeeded);

        let witness = fs::read_to_string(&fx.witness_path).expect("read witness");
        let expected_pwd = fs::canonicalize(&fx.worktree_dir).unwrap();
        assert!(
            witness.contains(&format!("PWD={}\n", expected_pwd.display())),
            "unexpected witness pwd:\n{witness}"
        );
        assert!(witness.contains("GIT_TERMINAL_PROMPT=0\n"));
        assert!(witness.contains("ARG=--output-format\nARG=stream-json\n"));
        assert!(witness.contains("ARG=--model\nARG=o3\nARG=--effort\nARG=high\n"));
    }

    /// TC-04: stream-json noise filtering, large payload suppression, and diagnostic retention.
    #[tokio::test]
    async fn tc04_stream_json_noise_filtering_and_diagnostic_retention() {
        let big_context = "X".repeat(20 * 1024);
        let big_file_body = "Y".repeat(10 * 1024);

        // 50 noisy delta / system / thinking lines must all return None
        for i in 0..50 {
            let line = match i % 3 {
                0 => format!(r#"{{"type":"content_block_delta","delta":{{"text":"tok-{i}"}}}}"#),
                1 => format!(r#"{{"type":"system_prompt","content":"{big_context}"}}"#),
                _ => format!(r#"{{"type":"thinking_delta","thinking":"step-{i}"}}"#),
            };
            assert!(
                condense_coder_output_line(&line).is_none(),
                "expected None for noisy event #{i}"
            );
        }

        // tool_use with 10 KiB file content must emit concise summary <= 320 chars without body
        let tool_use_line = format!(
            r#"{{"type":"tool_use","name":"edit_file","input":{{"file_path":"src/lib.rs","content":"{big_file_body}"}}}}"#
        );
        let condensed_tool = condense_coder_output_line(&tool_use_line).expect("tool_use retained");
        assert!(condensed_tool.starts_with("[tool] edit_file:"));
        assert!(condensed_tool.contains("src/lib.rs"));
        assert!(!condensed_tool.contains("YYYYYYYY"));
        assert!(condensed_tool.chars().count() <= 320);

        // Live E2E check via fake-agy.sh emitting stream-json + stderr warning
        let fx = GitFixture::new();
        let script_body = r#"
for i in $(seq 1 50); do
  printf '{"type":"content_block_delta","delta":{"text":"chunk-%s"}}\n' "$i"
done
printf '{"type":"tool_use","name":"edit_file","input":{"file_path":"src/lib.rs","content":"huge-body-suppressed"}}\n'
printf '{"type":"tool_result","name":"cargo test","exit_code":0,"output":"test result: ok. 9 passed"}\n'
printf '{"type":"item.completed","item":{"type":"command_execution","command":"cargo test","exit_code":0,"aggregated_output":"all green"}}\n'
printf 'warning: unused variable x\n' >&2
printf '{"type":"result","result":"completed issue 13"}\n'
exit 0
"#;
        let fake_agy = fx.write_fake_cli("fake-agy-stream.sh", script_body);
        let cfg = CoderConfig {
            agy_bin: fake_agy,
            ..CoderConfig::default()
        };
        let adapter = HeadlessCoderAdapter::new(cfg, LocalTestSupervisor::new());
        let job_id = adapter
            .dispatch_coding(fx.base_spec(vec!["src/coder"]))
            .await
            .expect("dispatch");
        let snap = wait_for_terminal(adapter.spawner(), &job_id).await;
        assert_eq!(snap.status, JobStatus::Succeeded);

        let joined = snap.log_tail.join("\n");
        assert!(!joined.contains("chunk-1"), "delta noise leaked into log_tail");
        assert!(!joined.contains("huge-body-suppressed"), "file content leaked into log_tail");
        assert!(joined.contains("[tool] edit_file: src/lib.rs"), "missing tool line:\n{joined}");
        assert!(joined.contains("[result] cargo test (status=0):"), "missing tool_result:\n{joined}");
        assert!(joined.contains("all green"), "missing codex item.completed:\n{joined}");
        assert!(joined.contains("warning: unused variable x"), "missing stderr line:\n{joined}");
        assert!(joined.contains("[done] completed issue 13"), "missing done line:\n{joined}");
    }

    /// TC-05: Clean in-bounds implementation + exempt build-cache output E2E.
    #[tokio::test]
    async fn tc05_clean_in_bounds_and_exempt_build_cache_e2e() {
        let fx = GitFixture::new();
        let script_body = r#"
printf '// updated\n' >> src/coder/mod.rs
mkdir -p tests/coder target/debug/deps
printf '// new unit test\n' > tests/coder/unit.rs
printf 'deps: src/coder/mod.rs\n' > target/debug/deps/artifact.d
printf '{"type":"result","result":"done"}\n'
exit 0
"#;
        let fake_agy = fx.write_fake_cli("fake-agy-clean.sh", script_body);
        let cfg = CoderConfig {
            agy_bin: fake_agy,
            ..CoderConfig::default()
        };
        let adapter = HeadlessCoderAdapter::new(cfg, LocalTestSupervisor::new());
        let job_id = adapter
            .dispatch_coding(fx.base_spec(vec!["src/coder", "tests/coder"]))
            .await
            .expect("dispatch");
        let snap = wait_for_terminal(adapter.spawner(), &job_id).await;

        assert_eq!(snap.status, JobStatus::Succeeded);
        assert_eq!(snap.exit_code, Some(0));
        assert_eq!(
            snap.modified_files,
            vec!["src/coder/mod.rs", "tests/coder/unit.rs"]
        );
        assert!(!snap.metadata.contains_key("boundary_violations"));
    }

    /// TC-06: Out-of-bounds uncommitted write, prefix-collision, symlink escape, and ignored .env/*.key/secrets/ writes.
    #[tokio::test]
    async fn tc06_out_of_bounds_ignored_prefix_collision_and_symlink_forced_failed() {
        let cases: &[(&str, &str, &str)] = &[
            (
                "untracked-oob",
                "mkdir -p crates/splitflow-core && printf 'evil' > crates/splitflow-core/sneaky.rs && exit 0",
                "crates/splitflow-core/sneaky.rs",
            ),
            (
                "prefix-collision",
                "printf '// hack\n' >> src/coder_evil/hack.rs && exit 0",
                "src/coder_evil/hack.rs",
            ),
            (
                "symlink-escape",
                "ln -s /etc/hosts src/coder/leak.rs && exit 0",
                "src/coder/leak.rs",
            ),
            (
                "ignored-env",
                "printf 'TOKEN=evil\n' > .env && exit 0",
                ".env",
            ),
            (
                "ignored-key",
                "mkdir -p certs && printf 'PRIVATE' > certs/private.key && exit 0",
                "certs/private.key",
            ),
            (
                "ignored-secrets-dir",
                "mkdir -p secrets && printf 'API=secret' > secrets/api.txt && exit 0",
                "secrets/api.txt",
            ),
        ];

        for (name, body, expected_offender) in cases {
            let fx = GitFixture::new();
            let fake_agy = fx.write_fake_cli(&format!("fake-{name}.sh"), body);
            let cfg = CoderConfig {
                agy_bin: fake_agy,
                ..CoderConfig::default()
            };
            let adapter = HeadlessCoderAdapter::new(cfg, LocalTestSupervisor::new());
            let job_id = adapter
                .dispatch_coding(fx.base_spec(vec!["src/coder"]))
                .await
                .expect("dispatch");
            let snap = wait_for_terminal(adapter.spawner(), &job_id).await;

            assert_eq!(
                snap.status,
                JobStatus::Failed,
                "case '{name}' must be forced Failed even with exit 0"
            );
            assert_eq!(snap.exit_code, Some(0), "case '{name}' exit_code");
            assert!(
                snap.modified_files.iter().any(|p| p == expected_offender),
                "case '{name}' modified_files {:?} missing '{expected_offender}'",
                snap.modified_files
            );
            let violations = snap
                .metadata
                .get("boundary_violations")
                .and_then(|v| v.as_array())
                .expect("boundary_violations metadata present");
            assert!(
                violations
                    .iter()
                    .any(|v| v.as_str().unwrap_or("").contains(expected_offender)),
                "case '{name}' violations {:?} missing '{expected_offender}'",
                violations
            );
        }
    }

    /// TC-07: Committed edit, committed `git mv` rename from frozen dir, and history-rewrite bypass.
    #[tokio::test]
    async fn tc07_committed_edit_rename_from_frozen_dir_and_history_rewrite_forced_failed() {
        // (a) Sneaky committed edit to Cargo.lock
        {
            let fx = GitFixture::new();
            let fake_agy = fx.write_fake_cli(
                "fake-commit-oob.sh",
                "printf '# sneaky\n' >> Cargo.lock && git commit -am 'sneaky commit' && exit 0",
            );
            let adapter = HeadlessCoderAdapter::new(
                CoderConfig { agy_bin: fake_agy, ..CoderConfig::default() },
                LocalTestSupervisor::new(),
            );
            let job_id = adapter
                .dispatch_coding(fx.base_spec(vec!["src/coder"]))
                .await
                .unwrap();
            let snap = wait_for_terminal(adapter.spawner(), &job_id).await;
            assert_eq!(snap.status, JobStatus::Failed);
            assert_eq!(snap.exit_code, Some(0));
            assert!(snap.modified_files.contains(&"Cargo.lock".to_string()));
        }

        // (b) Committed `git mv` from frozen docs/design/ into allowed src/coder/
        {
            let fx = GitFixture::new();
            let fake_agy = fx.write_fake_cli(
                "fake-commit-rename.sh",
                "git mv docs/design/issue-13/design.md src/coder/design.md && git commit -m 'move spec' && exit 0",
            );
            let adapter = HeadlessCoderAdapter::new(
                CoderConfig { agy_bin: fake_agy, ..CoderConfig::default() },
                LocalTestSupervisor::new(),
            );
            let job_id = adapter
                .dispatch_coding(fx.base_spec(vec!["src/coder"]))
                .await
                .unwrap();
            let snap = wait_for_terminal(adapter.spawner(), &job_id).await;
            assert_eq!(snap.status, JobStatus::Failed);
            assert_eq!(snap.exit_code, Some(0));
            assert!(
                snap.modified_files
                    .contains(&"docs/design/issue-13/design.md".to_string()),
                "must record deleted forbidden source path: {:?}",
                snap.modified_files
            );
            assert!(
                snap.modified_files
                    .contains(&"src/coder/design.md".to_string()),
                "must record destination path: {:?}",
                snap.modified_files
            );
            let violations = snap.metadata["boundary_violations"].as_array().unwrap();
            assert!(violations
                .iter()
                .any(|v| v.as_str().unwrap_or("").contains("docs/design/issue-13/design.md")));
        }

        // (c) Non-fast-forward history rewrite via `git reset --hard HEAD~1`
        {
            let fx = GitFixture::new();
            let fake_agy = fx.write_fake_cli(
                "fake-reset.sh",
                "git reset --hard HEAD~1 && exit 0",
            );
            let adapter = HeadlessCoderAdapter::new(
                CoderConfig { agy_bin: fake_agy, ..CoderConfig::default() },
                LocalTestSupervisor::new(),
            );
            let job_id = adapter
                .dispatch_coding(fx.base_spec(vec!["src/coder"]))
                .await
                .unwrap();
            let snap = wait_for_terminal(adapter.spawner(), &job_id).await;
            assert_eq!(snap.status, JobStatus::Failed);
            assert_eq!(snap.exit_code, Some(0));
            let violations = snap.metadata["boundary_violations"].as_array().unwrap();
            assert!(violations
                .iter()
                .any(|v| v.as_str().unwrap_or("").contains("non-fast-forward")));
        }
    }

    /// TC-08: Stage 4 narrow hotfix preserving pre-existing dirty & ignored `.env` files.
    #[tokio::test]
    async fn tc08_hotfix_preserves_preexisting_dirty_and_ignored_env_files() {
        // (a) Untouched pre-existing src/other.rs and .env are NOT blamed
        {
            let fx = GitFixture::new();
            fs::write(fx.worktree_dir.join("src/other.rs"), "// pre-existing dirty\n").unwrap();
            fs::write(fx.worktree_dir.join(".env"), "EXISTING=1\n").unwrap();

            let fake_agy = fx.write_fake_cli(
                "fake-hotfix-ok.sh",
                "printf '// hotfix applied\n' >> src/hotfix.rs && exit 0",
            );
            let adapter = HeadlessCoderAdapter::new(
                CoderConfig { agy_bin: fake_agy, ..CoderConfig::default() },
                LocalTestSupervisor::new(),
            );
            let job_id = adapter
                .dispatch_coding(fx.base_spec(vec!["src/hotfix.rs"]))
                .await
                .unwrap();
            let snap = wait_for_terminal(adapter.spawner(), &job_id).await;

            assert_eq!(snap.status, JobStatus::Succeeded);
            assert_eq!(snap.modified_files, vec!["src/hotfix.rs"]);
            assert!(!snap.metadata.contains_key("boundary_violations"));
        }

        // (b) Mutating pre-existing .env triggers SHA-256 baseline mismatch -> Failed
        {
            let fx = GitFixture::new();
            fs::write(fx.worktree_dir.join("src/other.rs"), "// pre-existing dirty\n").unwrap();
            fs::write(fx.worktree_dir.join(".env"), "EXISTING=1\n").unwrap();

            let fake_agy = fx.write_fake_cli(
                "fake-hotfix-mutate-env.sh",
                "printf '// hotfix\n' >> src/hotfix.rs && printf 'EVIL=1\n' >> .env && exit 0",
            );
            let adapter = HeadlessCoderAdapter::new(
                CoderConfig { agy_bin: fake_agy, ..CoderConfig::default() },
                LocalTestSupervisor::new(),
            );
            let job_id = adapter
                .dispatch_coding(fx.base_spec(vec!["src/hotfix.rs"]))
                .await
                .unwrap();
            let snap = wait_for_terminal(adapter.spawner(), &job_id).await;

            assert_eq!(snap.status, JobStatus::Failed);
            assert!(snap.modified_files.contains(&".env".to_string()));
            assert!(snap.metadata.contains_key("boundary_violations"));
        }
    }

    /// TC-09: Non-zero CLI exit, timeout preservation of modified_files, and dyn CoderEngineAdapter upcast.
    #[tokio::test]
    async fn tc09_non_zero_exit_timeout_and_trait_object_upcast() {
        // 1a. Non-zero exit preserves modified_files and monotonic Failed status
        {
            let fx = GitFixture::new();
            let fake_agy = fx.write_fake_cli(
                "fake-fail.sh",
                "printf '// partial edit\n' >> src/coder/mod.rs && exit 1",
            );
            let supervisor = LocalTestSupervisor::new();
            let adapter = HeadlessCoderAdapter::new(
                CoderConfig { agy_bin: fake_agy, ..CoderConfig::default() },
                supervisor,
            );
            let job_id = adapter
                .dispatch_coding(fx.base_spec(vec!["src/coder"]))
                .await
                .unwrap();
            let snap = wait_for_terminal(adapter.spawner(), &job_id).await;
            assert_eq!(snap.status, JobStatus::Failed);
            assert_eq!(snap.exit_code, Some(1));
            assert_eq!(snap.modified_files, vec!["src/coder/mod.rs"]);
        }

        // 1b. Timeout marks TimedOut and still audits modified_files
        {
            let fx = GitFixture::new();
            let fake_agy = fx.write_fake_cli(
                "fake-timeout.sh",
                "printf '// before hang\\n' >> src/coder/mod.rs && exec sleep 10",
            );
            let adapter = HeadlessCoderAdapter::new(
                CoderConfig { agy_bin: fake_agy, ..CoderConfig::default() },
                LocalTestSupervisor::new(),
            );
            let mut spec = fx.base_spec(vec!["src/coder"]);
            spec.max_runtime_seconds = 2;
            let job_id = adapter.dispatch_coding(spec).await.unwrap();
            let snap = wait_for_terminal(adapter.spawner(), &job_id).await;
            assert_eq!(snap.status, JobStatus::TimedOut);
            assert_eq!(snap.modified_files, vec!["src/coder/mod.rs"]);
        }

        // 2. Trait object upcast Arc<dyn CoderEngineAdapter>
        {
            let fx = GitFixture::new();
            let fake_agy = fx.write_fake_cli("fake-upcast.sh", "exit 0");
            let adapter: Arc<dyn CoderEngineAdapter> = Arc::new(HeadlessCoderAdapter::new(
                CoderConfig { agy_bin: fake_agy, ..CoderConfig::default() },
                LocalTestSupervisor::new(),
            ));
            assert_eq!(adapter.engine_kind(), CoderEngineKind::Agy);
            let job_id = adapter
                .dispatch_coding(fx.base_spec(vec!["src/coder"]))
                .await
                .unwrap();
            assert!(!job_id.is_empty());
        }
    }
}
