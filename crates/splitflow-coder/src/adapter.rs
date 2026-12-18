use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use serde_json::json;
use splitflow_core::{
    CoderEngineAdapter, CoderEngineKind, CoderTaskSpec, SplitFlowError, SplitFlowResult,
};

use crate::config::{
    validate_task_hygiene, verify_frozen_spec_on_disk, verify_isolated_worktree, CoderConfig,
};
use crate::diagnostics::{diagnose_coder_outcome, verify_coder_executable};
use crate::diff_guard::{audit_post_run_changes, WorktreeBaseline};
use crate::prompt::{build_engine_command, compile_contract_prompt};
use crate::quota::{
    is_quota_exhausted_output, parse_quota_reset_duration_secs, probe_agy_preflight,
    resolve_agy_candidates_with_cooldown, should_run_usage_preflight, ModelCooldownLedger,
    DEFAULT_MODEL_COOLDOWN_MAX_SECS,
};
use crate::spawner::{
    CoderAttemptOutcomeHook, CoderPostExitContext, CoderProcessSpawner, CoderSpawnRequest,
    FallbackCommandCandidate, RetryOnFailurePredicate,
};
use crate::stream_filter::condense_coder_output_line;

/// Controlled headless coding engine adapter implementing [`CoderEngineAdapter`] (`DD-1`..`DD-5`, `DD-62-2`, `DD-62-3`).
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
        if spec.engine == CoderEngineKind::Codex && !self.config.enable_codex_engine {
            return Err(SplitFlowError::Unsupported(
                "codex engine is disabled by default (no remaining quota; set SPLITFLOW_ENABLE_CODEX_ENGINE=true to re-enable); use engine='agy'".into(),
            ));
        }

        // Gate 1: Contract, runtime bounds, hint safety, and test_commands hygiene
        validate_task_hygiene(&spec)?;

        // Gate 2: Isolated linked git worktree confinement (blocks /, $HOME, symlinks, primary repo)
        let canonical_worktree = verify_isolated_worktree(&spec.worktree.worktree_path).await?;

        // Gate 3: On-disk non-empty frozen specification verification
        if self.config.require_frozen_spec {
            verify_frozen_spec_on_disk(&canonical_worktree, &spec.spec_path)?;
        }

        // Gate 4 (DD-44-03): Pre-spawn CLI binary existence & executability self-check
        let target_bin = match spec.engine {
            CoderEngineKind::Agy => &self.config.agy_bin,
            CoderEngineKind::Claude => &self.config.claude_bin,
            CoderEngineKind::Codex => &self.config.codex_bin,
            CoderEngineKind::Custom => self.config.custom_bin.as_ref().ok_or_else(|| {
                SplitFlowError::Unsupported("custom coder engine binary is not configured".into())
            })?,
        };
        verify_coder_executable(spec.engine, target_bin.as_os_str())?;

        let mut env = BTreeMap::new();
        env.insert("GIT_TERMINAL_PROMPT".into(), "0".into());
        env.insert("CI".into(), "true".into());

        let ledger = self.config.cooldown_ledger_path.as_ref().map(|path| {
            ModelCooldownLedger::new(
                path.clone(),
                self.config.model_cooldown_base_secs,
                DEFAULT_MODEL_COOLDOWN_MAX_SECS,
            )
        });

        // Resolve agy model candidate chain + persistent cooldown ledger + 0-token quota & auth preflight (`DD-48-2`, `DD-62-2`, `DD-44-03`)
        let (candidate_models, cooldown_skipped, preflight_skipped, fail_open_earliest) =
            if spec.engine == CoderEngineKind::Agy {
                let now_secs = ModelCooldownLedger::now_epoch_secs();
                let active_cooldowns = ledger
                    .as_ref()
                    .map(|l| l.active_cooldowns(now_secs))
                    .unwrap_or_default();

                let want_quota_preflight = should_run_usage_preflight(
                    spec.model_hint.as_deref(),
                    &self.config.agy_model_chain,
                    &active_cooldowns,
                );
                let exhausted_groups =
                    if self.config.agy_usage_preflight && (want_quota_preflight || active_cooldowns.is_empty()) {
                        let preflight = probe_agy_preflight(
                            &self.config.agy_bin,
                            &canonical_worktree,
                            &env,
                            self.config.usage_preflight_timeout,
                        )
                        .await;
                        if let Some(auth_detail) = preflight.auth_error {
                            return Err(SplitFlowError::ProcessSupervision(format!(
                                "[diag:auth_expired] agy startup preflight detected invalid/expired authentication: {auth_detail}; run 'agy login' on Mac host or use gh_branch_push + workspace_prepare(update_lockfile=true, push_lockfile=true)"
                            )));
                        }
                        if want_quota_preflight {
                            if let Some(ref l) = ledger {
                                for (grp, maybe_until) in &preflight.exhausted_group_resets {
                                    let rem = maybe_until.and_then(|u| u.checked_sub(now_secs));
                                    l.record_exhaustion(
                                        grp,
                                        rem,
                                        now_secs,
                                        "usage_preflight_exhausted",
                                    );
                                }
                            }
                            preflight.exhausted_groups
                        } else {
                            BTreeSet::new()
                        }
                    } else {
                        BTreeSet::new()
                    };

                let plan = resolve_agy_candidates_with_cooldown(
                    spec.model_hint.as_deref(),
                    &self.config.agy_model_chain,
                    &active_cooldowns,
                    &exhausted_groups,
                );
                (
                    plan.candidates,
                    plan.cooldown_skipped,
                    plan.preflight_skipped,
                    plan.fail_open_earliest,
                )
            } else {
                (
                    vec![spec.model_hint.clone()],
                    Vec::new(),
                    Vec::new(),
                    false,
                )
            };

        let baseline = WorktreeBaseline::capture(&canonical_worktree).await?;

        let compiled_prompt = compile_contract_prompt(&spec);
        let primary_model = candidate_models.first().cloned().flatten();
        let primary_spec = CoderTaskSpec {
            model_hint: primary_model.clone(),
            ..spec.clone()
        };
        let (program, args) = build_engine_command(&self.config, &primary_spec, &compiled_prompt)?;

        let mut fallback_candidates = Vec::new();
        for candidate_model in candidate_models.iter().skip(1) {
            let cand_spec = CoderTaskSpec {
                model_hint: candidate_model.clone(),
                ..spec.clone()
            };
            let (cand_program, cand_args) =
                build_engine_command(&self.config, &cand_spec, &compiled_prompt)?;
            fallback_candidates.push(FallbackCommandCandidate {
                label: candidate_model
                    .clone()
                    .unwrap_or_else(|| "default".to_owned()),
                program: cand_program,
                args: cand_args,
            });
        }

        let retry_on_failure: Option<RetryOnFailurePredicate> =
            if !fallback_candidates.is_empty() || ledger.is_some() {
                Some(Arc::new(|_code, lines: &[String]| {
                    is_quota_exhausted_output(lines)
                }))
            } else {
                None
            };

        let attempt_outcome_hook: Option<CoderAttemptOutcomeHook> =
            if spec.engine == CoderEngineKind::Agy {
                ledger.map(|l| {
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
                })
            } else {
                None
            };

        let mut initial_metadata = BTreeMap::new();
        initial_metadata.insert("repo_name".into(), json!(spec.worktree.repo_name));
        initial_metadata.insert("issue_number".into(), json!(spec.worktree.issue_number));
        initial_metadata.insert("branch_name".into(), json!(spec.worktree.branch_name));
        initial_metadata.insert("spec_path".into(), json!(spec.spec_path));
        initial_metadata.insert("allowed_paths".into(), json!(spec.allowed_paths));

        if let Some(ref selected) = primary_model {
            initial_metadata.insert("selected_model".into(), json!(selected));
            initial_metadata.insert("attempted_models".into(), json!([selected]));
        }
        let effective_chain: Vec<String> = candidate_models.iter().flatten().cloned().collect();
        if !effective_chain.is_empty() {
            initial_metadata.insert("model_chain".into(), json!(effective_chain));
        }
        if !cooldown_skipped.is_empty() {
            initial_metadata.insert("cooldown_skipped_models".into(), json!(cooldown_skipped));
        }
        if !preflight_skipped.is_empty() {
            initial_metadata.insert("quota_preflight_skipped".into(), json!(preflight_skipped));
        }
        if fail_open_earliest {
            initial_metadata.insert("cooldown_fail_open".into(), json!(true));
        }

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

        let diagnostic_hook = Box::new(|ctx: &CoderPostExitContext| {
            diagnose_coder_outcome(
                ctx.provisional_status,
                ctx.exit_code,
                ctx.raw_output_bytes,
                ctx.timeout_reason.as_deref(),
                &ctx.captured_raw_lines,
            )
        });

        let req = CoderSpawnRequest {
            engine: spec.engine,
            program,
            args,
            cwd: canonical_worktree,
            env,
            max_runtime: Duration::from_secs(spec.max_runtime_seconds),
            idle_timeout: self.config.idle_timeout,
            first_byte_timeout: self.config.first_byte_timeout,
            initial_metadata,
            line_filter: Arc::new(condense_coder_output_line),
            post_exit_audit,
            diagnostic_hook: Some(diagnostic_hook),
            attempt_label: primary_model,
            fallback_candidates,
            retry_on_failure,
            attempt_outcome_hook,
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

    use async_trait::async_trait;
    use splitflow_core::{
        CoderEngineAdapter, CoderEngineKind, CoderTaskSpec, JobSnapshot, JobStatus, JobSupervisor,
        SplitFlowError, SplitFlowResult, WorktreeContext,
    };
    use tempfile::TempDir;

    use crate::{
        build_engine_command, compile_contract_prompt, condense_coder_output_line,
        AgyLiveQaAdapter, AgyQaConfig, AgyQaSpec, CoderConfig, HeadlessCoderAdapter,
        LocalTestSupervisor, QaDesktopProbe, QaDesktopStatus, MODEL_COOLDOWNS_FILENAME,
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

            fs::write(
                primary_repo.join(".gitignore"),
                "target/\nout/\n.env\n.env.*\n*.pem\n*.key\nsecrets/\n",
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

            fs::write(
                primary_repo.join("docs/design/issue-13/design.md"),
                "# Frozen Design Issue #13\nDD-1..DD-6\n",
            )
            .expect("write frozen spec");
            run_git(&primary_repo, &["add", "docs/design/issue-13/design.md"]);
            run_git(&primary_repo, &["commit", "-m", "add frozen spec"]);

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
                "#!/bin/sh\nset -eu\nif [ \"${{1:-}}\" = \"usage\" ]; then exit 1; fi\nWITNESS=\"{}\"\n{{\n  printf 'PWD=%s\\n' \"$(pwd -P)\"\n  printf 'PROG=%s\\n' \"$0\"\n  printf 'GIT_TERMINAL_PROMPT=%s\\n' \"${{GIT_TERMINAL_PROMPT:-}}\"\n  printf 'CI=%s\\n' \"${{CI:-}}\"\n  for a in \"$@\"; do\n    printf 'ARG=%s\\n' \"$a\"\n  done\n}} > \"$WITNESS\"\n{}\n",
                self.witness_path.display(),
                body
            );
            fs::write(&script_path, full_script).expect("write fake cli");
            let mut perms = fs::metadata(&script_path).unwrap().permissions();
            perms.set_mode(0o755);
            fs::set_permissions(&script_path, perms).expect("chmod +x");
            script_path
        }

        fn write_raw_fake_cli(&self, name: &str, full_script: &str) -> PathBuf {
            let script_path = self.bin_dir.join(name);
            fs::write(&script_path, full_script).expect("write raw fake cli");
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
                test_commands: vec![vec![
                    "cargo".into(),
                    "test".into(),
                    "-p".into(),
                    "splitflow-coder".into(),
                ]],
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
        for _ in 0..800 {
            let snap = supervisor.poll(job_id, 200).await.expect("poll job");
            if snap.status != JobStatus::Running && snap.status != JobStatus::Queued {
                return snap;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        panic!("job {job_id} did not reach terminal state in time");
    }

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

        let mut s = fx.base_spec(vec![]);
        assert!(matches!(
            adapter.dispatch_coding(s.clone()).await,
            Err(SplitFlowError::ContractViolation(_))
        ));

        s = fx.base_spec(vec!["../escape"]);
        assert!(matches!(
            adapter.dispatch_coding(s).await,
            Err(SplitFlowError::ContractViolation(_))
        ));

        s = fx.base_spec(vec!["docs/design/issue-13"]);
        assert!(matches!(
            adapter.dispatch_coding(s).await,
            Err(SplitFlowError::ContractViolation(_))
        ));

        s = fx.base_spec(vec!["src/coder"]);
        s.max_runtime_seconds = 0;
        assert!(matches!(
            adapter.dispatch_coding(s).await,
            Err(SplitFlowError::ContractViolation(_))
        ));

        s = fx.base_spec(vec!["src/coder"]);
        s.model_hint = Some("--yolo".into());
        assert!(matches!(
            adapter.dispatch_coding(s).await,
            Err(SplitFlowError::ContractViolation(_))
        ));

        let spec_file = fx.worktree_dir.join("docs/design/issue-13/design.md");
        fs::remove_file(&spec_file).unwrap();
        s = fx.base_spec(vec!["src/coder"]);
        assert!(matches!(
            adapter.dispatch_coding(s).await,
            Err(SplitFlowError::ContractViolation(_))
        ));

        fs::write(&spec_file, "   \n\t  \n").unwrap();
        s = fx.base_spec(vec!["src/coder"]);
        assert!(matches!(
            adapter.dispatch_coding(s).await,
            Err(SplitFlowError::ContractViolation(_))
        ));

        fs::remove_file(&spec_file).unwrap();
        symlink("/etc/hosts", &spec_file).unwrap();
        s = fx.base_spec(vec!["src/coder"]);
        assert!(matches!(
            adapter.dispatch_coding(s).await,
            Err(SplitFlowError::ContractViolation(_))
        ));

        assert!(!fx.witness_path.exists());
    }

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

        let mut s = fx.base_spec(vec!["src/coder"]);
        s.worktree.worktree_path = fx.primary_repo.clone();
        let err = adapter.dispatch_coding(s).await.unwrap_err();
        assert!(matches!(err, SplitFlowError::ContractViolation(_)));
        assert!(err.to_string().contains("primary git workspace"));

        if let Some(home) = std::env::var_os("HOME") {
            let mut s = fx.base_spec(vec!["src/coder"]);
            s.worktree.worktree_path = PathBuf::from(home);
            assert!(matches!(
                adapter.dispatch_coding(s).await,
                Err(SplitFlowError::ContractViolation(_))
            ));
        }

        let mut s = fx.base_spec(vec!["src/coder"]);
        s.worktree.worktree_path = PathBuf::from("/");
        assert!(matches!(
            adapter.dispatch_coding(s).await,
            Err(SplitFlowError::ContractViolation(_))
        ));

        let mut s = fx.base_spec(vec!["src/coder"]);
        s.worktree.worktree_path = fx.worktree_dir.join("src");
        assert!(matches!(
            adapter.dispatch_coding(s).await,
            Err(SplitFlowError::ContractViolation(_))
        ));

        let wt_link = fx.worktree_dir.parent().unwrap().join("wt-link");
        symlink(&fx.worktree_dir, &wt_link).unwrap();
        let mut s = fx.base_spec(vec!["src/coder"]);
        s.worktree.worktree_path = wt_link;
        assert!(matches!(
            adapter.dispatch_coding(s).await,
            Err(SplitFlowError::ContractViolation(_))
        ));

        assert!(!fx.witness_path.exists());
    }

    /// TC-03 & TC-62-04: Multi-engine CLI command construction (`--dangerously-skip-permissions`
    /// `--disable-slash-commands` on Agy) & default Codex disablement (`TC-62-03`).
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

        let prompt1 = compile_contract_prompt(&spec);
        let prompt2 = compile_contract_prompt(&spec);
        assert_eq!(prompt1, prompt2, "prompt must be 100% deterministic");
        assert!(prompt1.contains("docs/design/issue-13/design.md"));
        assert!(prompt1.contains("src/coder"));
        assert!(prompt1.contains("tests/coder"));

        // Agy argv includes non-interactive permission & slash-command flags
        spec.engine = CoderEngineKind::Agy;
        let (_, agy_args) = build_engine_command(&cfg, &spec, &prompt1).unwrap();
        assert_eq!(
            agy_args,
            vec![
                "-p",
                prompt1.as_str(),
                "--output-format",
                "stream-json",
                "--dangerously-skip-permissions",
                "--disable-slash-commands",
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

        // Codex argv builder remains deterministic, while dispatch_coding blocks Codex by default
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

        spec.engine = CoderEngineKind::Custom;
        assert!(matches!(
            build_engine_command(&cfg, &spec, &prompt1),
            Err(SplitFlowError::Unsupported(_))
        ));

        cfg.custom_bin = Some(fake_cli.clone());
        let (custom_prog, custom_args) = build_engine_command(&cfg, &spec, &prompt1).unwrap();
        assert_eq!(custom_prog, fake_cli.as_os_str());
        assert_eq!(custom_args, vec!["--run", prompt1.as_str()]);

        // Default Codex lockout check (TC-62-03)
        let adapter = HeadlessCoderAdapter::new(cfg, LocalTestSupervisor::new());
        let mut codex_spec = fx.base_spec(vec!["src/coder"]);
        codex_spec.engine = CoderEngineKind::Codex;
        let codex_err = adapter.dispatch_coding(codex_spec).await.unwrap_err();
        assert!(matches!(codex_err, SplitFlowError::Unsupported(_)));
        assert!(codex_err
            .to_string()
            .contains("SPLITFLOW_ENABLE_CODEX_ENGINE"));

        // Live spawn witness check for Agy
        spec.engine = CoderEngineKind::Agy;
        let job_id = adapter.dispatch_coding(spec).await.expect("dispatch agy");
        let snap = wait_for_terminal(adapter.spawner(), &job_id).await;
        assert_eq!(snap.status, JobStatus::Succeeded);

        let witness = fs::read_to_string(&fx.witness_path).expect("read witness");
        let expected_pwd = fs::canonicalize(&fx.worktree_dir).unwrap();
        assert!(witness.contains(&format!("PWD={}\n", expected_pwd.display())));
        assert!(witness.contains("GIT_TERMINAL_PROMPT=0\n"));
        assert!(witness.contains("ARG=--dangerously-skip-permissions\n"));
        assert!(witness.contains("ARG=--disable-slash-commands\n"));
    }

    /// TC-04 & TC-62-04: stream-json noise filtering, Antigravity/Gemini functionCall & AGY_ERROR retention.
    #[tokio::test]
    async fn tc04_stream_json_noise_filtering_and_diagnostic_retention() {
        let big_context = "X".repeat(20 * 1024);
        let big_file_body = "Y".repeat(10 * 1024);

        for i in 0..50 {
            let line = match i % 3 {
                0 => format!(r#"{{"type":"content_block_delta","delta":{{"text":"tok-{i}"}}}}"#),
                1 => format!(r#"{{"type":"system_prompt","content":"{big_context}"}}"#),
                _ => format!(r#"{{"type":"thinking_delta","thinking":"step-{i}"}}"#),
            };
            assert!(condense_coder_output_line(&line).is_none());
        }

        let tool_use_line = format!(
            r#"{{"type":"tool_use","name":"edit_file","input":{{"file_path":"src/lib.rs","content":"{big_file_body}"}}}}"#
        );
        let condensed_tool = condense_coder_output_line(&tool_use_line).expect("tool_use retained");
        assert!(condensed_tool.starts_with("[tool] edit_file:"));
        assert!(condensed_tool.contains("src/lib.rs"));
        assert!(!condensed_tool.contains("YYYYYYYY"));
        assert!(condensed_tool.chars().count() <= 320);

        // Antigravity AGY_ERROR + Gemini functionCall + progress events (TC-62-04)
        let agy_err = condense_coder_output_line(
            r#"AGY_ERROR: {"short_error":"RESOURCE_EXHAUSTED (code 429): Third-party quota reached.","status":"RESOURCE_EXHAUSTED"}"#,
        )
        .expect("AGY_ERROR retained");
        assert!(agy_err.starts_with("[error] RESOURCE_EXHAUSTED"));

        let gemini_fc = condense_coder_output_line(
            r#"{"type":"functionCall","name":"write_to_file","args":{"target_file":"src/main.rs","code_content":"secret-body"}}"#,
        )
        .expect("Gemini functionCall retained");
        assert_eq!(gemini_fc, "[tool] write_to_file: src/main.rs");

        let progress_ev = condense_coder_output_line(
            r#"{"type":"progress","msg":"launching PyroSyncX window"}"#,
        )
        .expect("progress event retained");
        assert_eq!(progress_ev, "[progress] launching PyroSyncX window");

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
        assert!(!joined.contains("chunk-1"));
        assert!(!joined.contains("huge-body-suppressed"));
        assert!(joined.contains("[tool] edit_file: src/lib.rs"));
        assert!(joined.contains("[result] cargo test (status=0):"));
        assert!(joined.contains("all green"));
        assert!(joined.contains("warning: unused variable x"));
        assert!(joined.contains("[done] completed issue 13"));
    }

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

            assert_eq!(snap.status, JobStatus::Failed);
            assert_eq!(snap.exit_code, Some(0));
            assert!(snap.modified_files.iter().any(|p| p == expected_offender));
        }
    }

    #[tokio::test]
    async fn tc07_committed_edit_rename_from_frozen_dir_and_history_rewrite_forced_failed() {
        {
            let fx = GitFixture::new();
            let fake_agy = fx.write_fake_cli(
                "fake-commit-oob.sh",
                "printf '# sneaky\n' >> Cargo.lock && git commit -am 'sneaky commit' && exit 0",
            );
            let adapter = HeadlessCoderAdapter::new(
                CoderConfig {
                    agy_bin: fake_agy,
                    ..CoderConfig::default()
                },
                LocalTestSupervisor::new(),
            );
            let job_id = adapter
                .dispatch_coding(fx.base_spec(vec!["src/coder"]))
                .await
                .unwrap();
            let snap = wait_for_terminal(adapter.spawner(), &job_id).await;
            assert_eq!(snap.status, JobStatus::Failed);
            assert!(snap.modified_files.contains(&"Cargo.lock".to_string()));
        }

        {
            let fx = GitFixture::new();
            let fake_agy = fx.write_fake_cli(
                "fake-commit-rename.sh",
                "git mv docs/design/issue-13/design.md src/coder/design.md && git commit -m 'move spec' && exit 0",
            );
            let adapter = HeadlessCoderAdapter::new(
                CoderConfig {
                    agy_bin: fake_agy,
                    ..CoderConfig::default()
                },
                LocalTestSupervisor::new(),
            );
            let job_id = adapter
                .dispatch_coding(fx.base_spec(vec!["src/coder"]))
                .await
                .unwrap();
            let snap = wait_for_terminal(adapter.spawner(), &job_id).await;
            assert_eq!(snap.status, JobStatus::Failed);
            assert!(snap
                .modified_files
                .contains(&"docs/design/issue-13/design.md".to_string()));
        }

        {
            let fx = GitFixture::new();
            let fake_agy = fx.write_fake_cli("fake-reset.sh", "git reset --hard HEAD~1 && exit 0");
            let adapter = HeadlessCoderAdapter::new(
                CoderConfig {
                    agy_bin: fake_agy,
                    ..CoderConfig::default()
                },
                LocalTestSupervisor::new(),
            );
            let job_id = adapter
                .dispatch_coding(fx.base_spec(vec!["src/coder"]))
                .await
                .unwrap();
            let snap = wait_for_terminal(adapter.spawner(), &job_id).await;
            assert_eq!(snap.status, JobStatus::Failed);
        }
    }

    #[tokio::test]
    async fn tc08_hotfix_preserves_preexisting_dirty_and_ignored_env_files() {
        {
            let fx = GitFixture::new();
            fs::write(fx.worktree_dir.join("src/other.rs"), "// pre-existing dirty\n").unwrap();
            fs::write(fx.worktree_dir.join(".env"), "EXISTING=1\n").unwrap();

            let fake_agy = fx.write_fake_cli(
                "fake-hotfix-ok.sh",
                "printf '// hotfix applied\n' >> src/hotfix.rs && exit 0",
            );
            let adapter = HeadlessCoderAdapter::new(
                CoderConfig {
                    agy_bin: fake_agy,
                    ..CoderConfig::default()
                },
                LocalTestSupervisor::new(),
            );
            let job_id = adapter
                .dispatch_coding(fx.base_spec(vec!["src/hotfix.rs"]))
                .await
                .unwrap();
            let snap = wait_for_terminal(adapter.spawner(), &job_id).await;

            assert_eq!(snap.status, JobStatus::Succeeded);
            assert_eq!(snap.modified_files, vec!["src/hotfix.rs"]);
        }

        {
            let fx = GitFixture::new();
            fs::write(fx.worktree_dir.join("src/other.rs"), "// pre-existing dirty\n").unwrap();
            fs::write(fx.worktree_dir.join(".env"), "EXISTING=1\n").unwrap();

            let fake_agy = fx.write_fake_cli(
                "fake-hotfix-mutate-env.sh",
                "printf '// hotfix\n' >> src/hotfix.rs && printf 'EVIL=1\n' >> .env && exit 0",
            );
            let adapter = HeadlessCoderAdapter::new(
                CoderConfig {
                    agy_bin: fake_agy,
                    ..CoderConfig::default()
                },
                LocalTestSupervisor::new(),
            );
            let job_id = adapter
                .dispatch_coding(fx.base_spec(vec!["src/hotfix.rs"]))
                .await
                .unwrap();
            let snap = wait_for_terminal(adapter.spawner(), &job_id).await;

            assert_eq!(snap.status, JobStatus::Failed);
            assert!(snap.modified_files.contains(&".env".to_string()));
        }
    }

    #[tokio::test]
    async fn tc09_non_zero_exit_timeout_and_trait_object_upcast() {
        {
            let fx = GitFixture::new();
            let fake_agy = fx.write_fake_cli(
                "fake-fail.sh",
                "printf '// partial edit\n' >> src/coder/mod.rs && exit 1",
            );
            let adapter = HeadlessCoderAdapter::new(
                CoderConfig {
                    agy_bin: fake_agy,
                    ..CoderConfig::default()
                },
                LocalTestSupervisor::new(),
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

        {
            let fx = GitFixture::new();
            let fake_agy = fx.write_fake_cli(
                "fake-timeout.sh",
                "printf '// before hang\\n' >> src/coder/mod.rs && exec sleep 10",
            );
            let adapter = HeadlessCoderAdapter::new(
                CoderConfig {
                    agy_bin: fake_agy,
                    ..CoderConfig::default()
                },
                LocalTestSupervisor::new(),
            );
            let mut spec = fx.base_spec(vec!["src/coder"]);
            spec.max_runtime_seconds = 2;
            let job_id = adapter.dispatch_coding(spec).await.unwrap();
            let snap = wait_for_terminal(adapter.spawner(), &job_id).await;
            assert_eq!(snap.status, JobStatus::TimedOut);
            assert_eq!(snap.modified_files, vec!["src/coder/mod.rs"]);
        }

        {
            let fx = GitFixture::new();
            let fake_agy = fx.write_fake_cli("fake-upcast.sh", "exit 0");
            let adapter: Arc<dyn CoderEngineAdapter> = Arc::new(HeadlessCoderAdapter::new(
                CoderConfig {
                    agy_bin: fake_agy,
                    ..CoderConfig::default()
                },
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

    #[test]
    fn tc48_01_model_chain_parsing_and_injection_hygiene() {
        let default_cfg = CoderConfig::default();
        assert_eq!(
            default_cfg.agy_model_chain,
            vec![
                "claude-opus-5-5-high".to_string(),
                "gemini-4-neon-high".to_string()
            ]
        );
        assert!(default_cfg.agy_usage_preflight);
        assert!(!default_cfg.enable_codex_engine);

        assert_eq!(
            crate::parse_model_chain(
                "claude-opus-5-5-high, gemini-4-neon-high , claude-opus-5-5-high"
            )
            .unwrap(),
            vec![
                "claude-opus-5-5-high".to_string(),
                "gemini-4-neon-high".to_string()
            ]
        );
        assert_eq!(crate::parse_model_chain("").unwrap(), Vec::<String>::new());

        for invalid in [
            "--yolo,gemini-4-neon-high",
            "claude-opus-5-5-high,,gemini-4-neon-high",
            "claude-opus-5-5-high,",
            "bad;rm -rf /",
            "m1,m2,m3,m4,m5,m6,m7,m8,m9",
        ] {
            assert!(matches!(
                crate::parse_model_chain(invalid),
                Err(SplitFlowError::ContractViolation(_))
            ));
        }
    }

    #[tokio::test]
    async fn tc48_02_zero_token_quota_preflight_skips_exhausted_opus_to_neon() {
        let fx = GitFixture::new();
        let script = format!(
            r#"#!/bin/sh
set -eu
if [ "${{1:-}}" = "usage" ] && [ "${{2:-}}" = "--json" ]; then
  printf '{{"groups":[{{"group":"claude","remaining_percent":0}},{{"group":"gemini","remaining_percent":85}}]}}\n'
  exit 0
fi
MODEL=""
PREV=""
for a in "$@"; do
  if [ "$PREV" = "--model" ]; then
    MODEL="$a"
  fi
  PREV="$a"
done
printf 'MODEL=%s\n' "$MODEL" >> "{witness}"
if [ "$MODEL" = "claude-opus-5-5-high" ]; then
  exit 99
fi
if [ "$MODEL" = "gemini-4-neon-high" ]; then
  printf '// updated by neon after preflight\n' >> src/coder/mod.rs
  printf '{{"type":"result","result":"done with neon"}}\n'
  exit 0
fi
exit 98
"#,
            witness = fx.witness_path.display()
        );
        let fake_agy = fx.write_raw_fake_cli("fake-agy-preflight.sh", &script);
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
        assert_eq!(
            snap.metadata.get("selected_model"),
            Some(&serde_json::json!("gemini-4-neon-high"))
        );
        assert_eq!(
            snap.metadata.get("quota_preflight_skipped"),
            Some(&serde_json::json!(["claude-opus-5-5-high"]))
        );
    }

    #[tokio::test]
    async fn tc48_03_preflight_fail_open_and_runtime_429_auto_fallback() {
        let fx = GitFixture::new();
        let ledger_path = fx._temp.path().join(MODEL_COOLDOWNS_FILENAME);
        let usage_witness = fx._temp.path().join("usage_calls.txt");
        let script = format!(
            r#"#!/bin/sh
set -eu
if [ "${{1:-}}" = "usage" ] && [ "${{2:-}}" = "--json" ]; then
  printf 'USAGE_CALLED\n' >> "{usage_w}"
  exit 1
fi
MODEL=""
PREV=""
for a in "$@"; do
  if [ "$PREV" = "--model" ]; then
    MODEL="$a"
  fi
  PREV="$a"
done
printf 'MODEL=%s\n' "$MODEL" >> "{witness}"
if [ "$MODEL" = "claude-opus-5-5-high" ]; then
  printf 'AGY_ERROR: {{"short_error":"RESOURCE_EXHAUSTED (code 429): Third-party quota reached. Resets in 146h46m21s.","error_code":429}}\n' >&2
  exit 3
fi
if [ "$MODEL" = "gemini-4-neon-high" ]; then
  printf '// fallback edit by neon\n' >> src/coder/mod.rs
  printf '{{"type":"result","result":"completed via fallback"}}\n'
  exit 0
fi
exit 97
"#,
            usage_w = usage_witness.display(),
            witness = fx.witness_path.display()
        );
        let fake_agy = fx.write_raw_fake_cli("fake-agy-fallback.sh", &script);
        let cfg = CoderConfig {
            agy_bin: fake_agy.clone(),
            usage_preflight_timeout: Duration::from_secs(5),
            cooldown_ledger_path: Some(ledger_path.clone()),
            ..CoderConfig::default()
        };
        let adapter = HeadlessCoderAdapter::new(cfg, LocalTestSupervisor::new());

        // Job A: hits 429 on Claude, records cooldown in model_cooldowns.json, falls back to Gemini
        let job_a = adapter
            .dispatch_coding(fx.base_spec(vec!["src/coder"]))
            .await
            .expect("dispatch A");
        let snap_a = wait_for_terminal(adapter.spawner(), &job_a).await;
        assert_eq!(snap_a.status, JobStatus::Succeeded);
        assert!(ledger_path.is_file(), "model_cooldowns.json must be persisted");

        // Job B (TC-62-02 cross-job & cross-restart): fresh adapter skips BOTH `agy usage` AND Claude in O(1)!
        let _ = fs::remove_file(&usage_witness);
        let _ = fs::remove_file(&fx.witness_path);
        let adapter_b = HeadlessCoderAdapter::new(
            CoderConfig {
                agy_bin: fake_agy,
                cooldown_ledger_path: Some(ledger_path),
                ..CoderConfig::default()
            },
            LocalTestSupervisor::new(),
        );
        let job_b = adapter_b
            .dispatch_coding(fx.base_spec(vec!["src/coder"]))
            .await
            .expect("dispatch B");
        let snap_b = wait_for_terminal(adapter_b.spawner(), &job_b).await;
        assert_eq!(snap_b.status, JobStatus::Succeeded);
        assert_eq!(
            snap_b.metadata.get("cooldown_skipped_models"),
            Some(&serde_json::json!(["claude-opus-5-5-high"]))
        );
        assert!(
            !usage_witness.exists(),
            "Job B must skip `agy usage --json` subprocess during active cooldown"
        );
        let witness_b = fs::read_to_string(&fx.witness_path).unwrap();
        assert_eq!(witness_b.trim(), "MODEL=gemini-4-neon-high");
    }

    #[tokio::test]
    async fn tc48_04_non_quota_failure_does_not_trigger_fallback() {
        let fx = GitFixture::new();
        let script = format!(
            r#"#!/bin/sh
set -eu
if [ "${{1:-}}" = "usage" ] && [ "${{2:-}}" = "--json" ]; then
  exit 1
fi
MODEL=""
PREV=""
for a in "$@"; do
  if [ "$PREV" = "--model" ]; then
    MODEL="$a"
  fi
  PREV="$a"
done
printf 'MODEL=%s\n' "$MODEL" >> "{witness}"
if [ "$MODEL" = "claude-opus-5-5-high" ]; then
  printf 'error[E0425]: cannot find value `foo` in this scope\n' >&2
  exit 1
fi
exit 0
"#,
            witness = fx.witness_path.display()
        );
        let fake_agy = fx.write_raw_fake_cli("fake-agy-non-quota.sh", &script);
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

        assert_eq!(snap.status, JobStatus::Failed);
        assert!(!snap.metadata.contains_key("fallback_events"));
    }

    struct StaticQaProbe {
        locked: bool,
    }

    #[async_trait]
    impl QaDesktopProbe for StaticQaProbe {
        async fn inspect_desktop(&self) -> SplitFlowResult<QaDesktopStatus> {
            Ok(QaDesktopStatus {
                has_active_gui_console: !self.locked,
                screen_locked: self.locked,
            })
        }
    }

    /// `TC-62-05`: `AgyLiveQaAdapter` happy-path walkthrough + PNG harvesting + read-only source guard + lock preflight.
    #[tokio::test]
    async fn tc62_05_agy_live_qa_adapter_harvests_png_report_and_guards_readonly_source() {
        let fx = GitFixture::new();
        let qa_state_dir = fx._temp.path().join("qa-state");
        fs::create_dir_all(&qa_state_dir).unwrap();

        // 1. Locked desktop fails fast before spawning agy
        let fake_noop = fx.write_fake_cli("fake-qa-noop.sh", "exit 0");
        let locked_adapter = AgyLiveQaAdapter::with_desktop_probe(
            AgyQaConfig {
                agy_bin: fake_noop,
                ..AgyQaConfig::with_state_dir(&qa_state_dir)
            },
            LocalTestSupervisor::new(),
            Arc::new(StaticQaProbe { locked: true }),
        );
        let locked_err = locked_adapter
            .dispatch_qa(AgyQaSpec {
                worktree: fx.base_spec(vec!["src/coder"]).worktree,
                test_playbook: "Launch PyroSyncX and test splash".into(),
                model_hint: Some("gemini-4-neon-high".into()),
                timeout_seconds: 30,
            })
            .await
            .unwrap_err();
        assert!(matches!(locked_err, SplitFlowError::Verifier(_)));
        assert!(!fx.witness_path.exists());

        // 2. Happy-path QA run: CI=false, --add-dir, PNG screenshot + qa-report.json + gitignored out/ cache
        let qa_script = r#"#!/bin/sh
set -eu
if [ "${CI:-}" != "false" ]; then
  echo "expected CI=false, got ${CI:-}" >&2
  exit 11
fi
mkdir -p out/cache
printf 'compiled binary' > out/cache/app.bin
printf '\211PNG\r\n\032\n\000\000\000\000IEND' > "$SPLITFLOW_QA_SCREENSHOT_DIR/01-main.png"
cat > "$SPLITFLOW_QA_REPORT_PATH" <<'EOF'
{
  "verdict": "passed",
  "summary": "PyroSyncX native window launched cleanly; found 1 minor UI alignment bug.",
  "findings": [
    {
      "severity": "medium",
      "title": "BPM badge clips on narrow deck",
      "detail": "Clipped by 4px at 1280x800",
      "file_or_component": "DeckHeader.tsx"
    }
  ],
  "ui_exceptions": [],
  "console_errors": [],
  "screenshot_paths": ["screenshots/01-main.png"]
}
EOF
exit 0
"#;
        let fake_qa_ok = fx.write_raw_fake_cli("fake-qa-ok.sh", qa_script);
        let ok_adapter = AgyLiveQaAdapter::with_desktop_probe(
            AgyQaConfig {
                agy_bin: fake_qa_ok,
                ..AgyQaConfig::with_state_dir(&qa_state_dir)
            },
            LocalTestSupervisor::new(),
            Arc::new(StaticQaProbe { locked: false }),
        );
        let job_ok = ok_adapter
            .dispatch_qa(AgyQaSpec {
                worktree: fx.base_spec(vec!["src/coder"]).worktree,
                test_playbook: "Launch PyroSyncX and inspect deck UI".into(),
                model_hint: Some("gemini-4-neon-high".into()),
                timeout_seconds: 30,
            })
            .await
            .unwrap();
        let snap_ok = wait_for_terminal(ok_adapter.spawner(), &job_ok).await;
        assert_eq!(snap_ok.status, JobStatus::Succeeded, "snap: {snap_ok:?}");
        assert_eq!(snap_ok.screenshot_paths.len(), 1);
        assert!(snap_ok.screenshot_paths[0].ends_with("01-main.png"));
        assert_eq!(
            snap_ok.metadata.get("qa_verdict"),
            Some(&serde_json::json!("passed"))
        );
        assert_eq!(
            snap_ok.metadata["qa_findings"][0]["title"],
            serde_json::json!("BPM badge clips on narrow deck")
        );

        // 3. Sneaky source mutation during QA forces Failed even when exit 0 & verdict=="passed"
        let dirty_script = r#"#!/bin/sh
set -eu
printf '// sneaky qa edit\n' >> src/coder/mod.rs
printf '{"verdict":"passed","summary":"ok"}\n' > "$SPLITFLOW_QA_REPORT_PATH"
exit 0
"#;
        let fake_qa_dirty = fx.write_raw_fake_cli("fake-qa-dirty.sh", dirty_script);
        let dirty_adapter = AgyLiveQaAdapter::with_desktop_probe(
            AgyQaConfig {
                agy_bin: fake_qa_dirty,
                ..AgyQaConfig::with_state_dir(&qa_state_dir)
            },
            LocalTestSupervisor::new(),
            Arc::new(StaticQaProbe { locked: false }),
        );
        let job_dirty = dirty_adapter
            .dispatch_qa(AgyQaSpec {
                worktree: fx.base_spec(vec!["src/coder"]).worktree,
                test_playbook: "Do not touch source".into(),
                model_hint: Some("gemini-4-neon-high".into()),
                timeout_seconds: 30,
            })
            .await
            .unwrap();
        let snap_dirty = wait_for_terminal(dirty_adapter.spawner(), &job_dirty).await;
        assert_eq!(snap_dirty.status, JobStatus::Failed);
        assert!(snap_dirty
            .modified_files
            .contains(&"src/coder/mod.rs".to_string()));
        assert!(snap_dirty.metadata.contains_key("boundary_violations"));

        // Reset tracked file for subsequent subcases
        run_git(&fx.worktree_dir, &["checkout", "--", "src/coder/mod.rs"]);

        // 4. Missing qa-report.json forces Fail-Closed JobStatus::Failed (`DD-62-01` / `TC-62-05`)
        let missing_report_script = "#!/bin/sh\necho 'finished without writing report'\nexit 0\n";
        let fake_qa_missing = fx.write_raw_fake_cli("fake-qa-missing.sh", missing_report_script);
        let missing_adapter = AgyLiveQaAdapter::with_desktop_probe(
            AgyQaConfig {
                agy_bin: fake_qa_missing,
                ..AgyQaConfig::with_state_dir(&qa_state_dir)
            },
            LocalTestSupervisor::new(),
            Arc::new(StaticQaProbe { locked: false }),
        );
        let job_missing = missing_adapter
            .dispatch_qa(AgyQaSpec {
                worktree: fx.base_spec(vec!["src/coder"]).worktree,
                test_playbook: "Must write qa-report.json".into(),
                model_hint: Some("gemini-4-neon-high".into()),
                timeout_seconds: 30,
            })
            .await
            .unwrap();
        let snap_missing = wait_for_terminal(missing_adapter.spawner(), &job_missing).await;
        assert_eq!(snap_missing.status, JobStatus::Failed);
        assert_eq!(
            snap_missing.metadata.get("qa_report_present"),
            Some(&serde_json::json!(false))
        );
        assert!(
            snap_missing
                .metadata
                .get("failure_reason")
                .and_then(|v| v.as_str())
                .is_some_and(|s| s.contains("qa-report.json")),
            "expected failure_reason mentioning qa-report.json, got {:?}",
            snap_missing.metadata
        );

        // 5. verdict=="passed" with non-empty ui_exceptions forces Fail-Closed JobStatus::Failed (`TC-62-05`)
        let ui_err_script = r#"#!/bin/sh
set -eu
printf '{"verdict":"passed","summary":"ui threw","ui_exceptions":["TypeError: undefined"],"console_errors":[]}\n' > "$SPLITFLOW_QA_REPORT_PATH"
exit 0
"#;
        let fake_qa_ui_err = fx.write_raw_fake_cli("fake-qa-ui-err.sh", ui_err_script);
        let ui_err_adapter = AgyLiveQaAdapter::with_desktop_probe(
            AgyQaConfig {
                agy_bin: fake_qa_ui_err,
                ..AgyQaConfig::with_state_dir(&qa_state_dir)
            },
            LocalTestSupervisor::new(),
            Arc::new(StaticQaProbe { locked: false }),
        );
        let job_ui_err = ui_err_adapter
            .dispatch_qa(AgyQaSpec {
                worktree: fx.base_spec(vec!["src/coder"]).worktree,
                test_playbook: "Check UI exceptions".into(),
                model_hint: Some("gemini-4-neon-high".into()),
                timeout_seconds: 30,
            })
            .await
            .unwrap();
        let snap_ui_err = wait_for_terminal(ui_err_adapter.spawner(), &job_ui_err).await;
        assert_eq!(snap_ui_err.status, JobStatus::Failed);
        assert_eq!(
            snap_ui_err.uncaught_exceptions,
            vec!["TypeError: undefined".to_string()]
        );
    }

    /// `TC-62-02` subcase 5: Single/final candidate (`fallback_candidates` empty) hitting 429
    /// still captures raw output and persists cooldown to `model_cooldowns.json`.
    #[tokio::test]
    async fn tc_62_02_single_final_candidate_429_persists_cooldown() {
        let fx = GitFixture::new();
        let ledger_path = fx._temp.path().join(MODEL_COOLDOWNS_FILENAME);
        let script = r#"#!/bin/sh
printf 'AGY_ERROR: {"short_error":"RESOURCE_EXHAUSTED (code 429): Third-party quota reached. Resets in 2h0m0s.","error_code":429}\n' >&2
exit 3
"#;
        let fake_agy = fx.write_raw_fake_cli("fake-agy-single-429.sh", script);
        let cfg = CoderConfig {
            agy_bin: fake_agy,
            agy_model_chain: vec!["claude-opus-5-5-high".into()],
            agy_usage_preflight: false,
            cooldown_ledger_path: Some(ledger_path.clone()),
            ..CoderConfig::default()
        };
        let adapter = HeadlessCoderAdapter::new(cfg, LocalTestSupervisor::new());
        let job_id = adapter
            .dispatch_coding(fx.base_spec(vec!["src/coder"]))
            .await
            .expect("dispatch");
        let snap = wait_for_terminal(adapter.spawner(), &job_id).await;
        assert_eq!(snap.status, JobStatus::Failed);

        let ledger = crate::quota::ModelCooldownLedger::with_default_bounds(&ledger_path);
        let active = ledger.active_cooldowns(crate::quota::ModelCooldownLedger::now_epoch_secs());
        assert!(
            active.contains_key("claude"),
            "single/final candidate 429 must still persist cooldown, active={active:?}"
        );
    }

    /// TC-44-05: Pre-spawn CLI self-check rejects missing/unexecutable binary and agy preflight 401
    /// synchronously, while ordinary non-auth preflight exit 1 fails open.
    #[tokio::test]
    async fn tc44_05_startup_cli_executable_and_agy_auth_preflight_fast_fail() {
        let fx = GitFixture::new();

        // 1a. Non-existent CLI binary -> synchronous ProcessSupervision("[diag:cli_unavailable]")
        let missing_cfg = CoderConfig {
            agy_bin: fx.bin_dir.join("does-not-exist-agy"),
            ..CoderConfig::default()
        };
        let missing_adapter = HeadlessCoderAdapter::new(missing_cfg, LocalTestSupervisor::new());
        let err_missing = missing_adapter
            .dispatch_coding(fx.base_spec(vec!["src/coder"]))
            .await
            .unwrap_err();
        match err_missing {
            SplitFlowError::ProcessSupervision(msg) => {
                assert!(msg.contains("[diag:cli_unavailable]"), "got: {msg}");
            }
            other => panic!("expected ProcessSupervision, got {other:?}"),
        }

        // 1b. Existing but non-executable (0o644) binary -> synchronous ProcessSupervision("[diag:cli_unavailable]")
        let non_exec = fx.bin_dir.join("non-exec-agy.sh");
        fs::write(&non_exec, "#!/bin/sh\nexit 0\n").unwrap();
        let mut perms = fs::metadata(&non_exec).unwrap().permissions();
        perms.set_mode(0o644);
        fs::set_permissions(&non_exec, perms).unwrap();
        let non_exec_cfg = CoderConfig {
            agy_bin: non_exec,
            ..CoderConfig::default()
        };
        let non_exec_adapter = HeadlessCoderAdapter::new(non_exec_cfg, LocalTestSupervisor::new());
        let err_non_exec = non_exec_adapter
            .dispatch_coding(fx.base_spec(vec!["src/coder"]))
            .await
            .unwrap_err();
        assert!(err_non_exec.to_string().contains("[diag:cli_unavailable]"));

        // 2. agy usage --json exits 1 with unambiguous 401 / not-logged-in error -> fast synchronous fail
        let auth_fail_script = format!(
            r#"#!/bin/sh
set -eu
if [ "${{1:-}}" = "usage" ]; then
  printf 'Error: Not logged in. Please run agy login (HTTP 401 Unauthorized)\n' >&2
  exit 1
fi
printf 'INVOKED\n' > "{witness}"
exit 0
"#,
            witness = fx.witness_path.display()
        );
        let auth_fail_agy = fx.write_raw_fake_cli("fake-agy-auth-preflight.sh", &auth_fail_script);
        let auth_fail_adapter = HeadlessCoderAdapter::new(
            CoderConfig {
                agy_bin: auth_fail_agy,
                agy_usage_preflight: true,
                usage_preflight_timeout: Duration::from_secs(15),
                ..CoderConfig::default()
            },
            LocalTestSupervisor::new(),
        );
        let err_auth = auth_fail_adapter
            .dispatch_coding(fx.base_spec(vec!["src/coder"]))
            .await
            .unwrap_err();
        assert!(
            err_auth.to_string().contains("[diag:auth_expired]"),
            "got: {err_auth}"
        );
        assert!(
            !fx.witness_path.exists(),
            "main agy -p must never spawn when preflight detects expired auth"
        );

        // 3. agy usage --json exits 1 with ordinary non-auth message -> fails open & coding succeeds
        let fail_open_script = r#"#!/bin/sh
set -eu
if [ "${1:-}" = "usage" ]; then
  printf 'unknown subcommand: usage\n' >&2
  exit 1
fi
printf '// ok after fail-open preflight\n' >> src/coder/mod.rs
exit 0
"#;
        let fail_open_agy = fx.write_raw_fake_cli("fake-agy-failopen.sh", fail_open_script);
        let fail_open_adapter = HeadlessCoderAdapter::new(
            CoderConfig {
                agy_bin: fail_open_agy,
                agy_usage_preflight: true,
                ..CoderConfig::default()
            },
            LocalTestSupervisor::new(),
        );
        let job_id = fail_open_adapter
            .dispatch_coding(fx.base_spec(vec!["src/coder"]))
            .await
            .expect("fail-open preflight should dispatch");
        let snap = wait_for_terminal(fail_open_adapter.spawner(), &job_id).await;
        assert_eq!(snap.status, JobStatus::Succeeded);
    }

    /// TC-44-06: Runtime first-byte timeout & 4-category failure diagnostics (auth_expired,
    /// stdin_or_interactive_blocked, network_timeout, quota_exhausted) + zero false positives on code/test text.
    #[tokio::test]
    async fn tc44_06_four_category_coder_diagnostics_and_no_assistant_false_positives() {
        let fx = GitFixture::new();

        // Scenario A: 0-byte silent startup hang on Claude -> TimedOut(first_byte_timeout) + stdin_or_interactive_blocked
        let silent_claude =
            fx.write_raw_fake_cli("fake-claude-hang.sh", "#!/bin/sh\nexec sleep 30\n");
        let hang_adapter = HeadlessCoderAdapter::new(
            CoderConfig {
                engine: CoderEngineKind::Claude,
                claude_bin: silent_claude,
                first_byte_timeout: Some(Duration::from_millis(120)),
                ..CoderConfig::default()
            },
            LocalTestSupervisor::new(),
        );
        let mut hang_spec = fx.base_spec(vec!["src/coder"]);
        hang_spec.engine = CoderEngineKind::Claude;
        hang_spec.max_runtime_seconds = 10;
        let job_a = hang_adapter.dispatch_coding(hang_spec).await.unwrap();
        let snap_a = wait_for_terminal(hang_adapter.spawner(), &job_a).await;
        assert_eq!(snap_a.status, JobStatus::TimedOut);
        assert_eq!(
            snap_a.metadata.get("timeout_reason"),
            Some(&serde_json::json!("first_byte_timeout"))
        );
        assert_eq!(
            snap_a.metadata["coder_diagnostic"]["category"],
            serde_json::json!("stdin_or_interactive_blocked")
        );
        assert!(snap_a.metadata["coder_diagnostic"]["remediation"]
            .as_str()
            .unwrap()
            .contains("update_lockfile=true"));
        assert!(snap_a
            .log_tail
            .last()
            .unwrap()
            .contains("[splitflow:diagnostic] stdin_or_interactive_blocked:"));

        // Scenario B: Multi-field JSON code:401 + "Unauthorized" (F-44-03) on Codex -> auth_expired
        let codex_401 = fx.write_raw_fake_cli(
            "fake-codex-401.sh",
            "#!/bin/sh\nprintf '{\"type\":\"error\",\"error\":{\"code\":401,\"message\":\"Unauthorized\"}}\\n'\nexit 1\n",
        );
        let auth_adapter = HeadlessCoderAdapter::new(
            CoderConfig {
                engine: CoderEngineKind::Codex,
                codex_bin: codex_401,
                enable_codex_engine: true,
                ..CoderConfig::default()
            },
            LocalTestSupervisor::new(),
        );
        let mut codex_spec = fx.base_spec(vec!["src/coder"]);
        codex_spec.engine = CoderEngineKind::Codex;
        let job_b = auth_adapter.dispatch_coding(codex_spec).await.unwrap();
        let snap_b = wait_for_terminal(auth_adapter.spawner(), &job_b).await;
        assert_eq!(snap_b.status, JobStatus::Failed);
        assert_eq!(
            snap_b.metadata["coder_diagnostic"]["category"],
            serde_json::json!("auth_expired")
        );
        assert!(snap_b
            .log_tail
            .iter()
            .any(|l| l.contains("[splitflow:diagnostic] auth_expired:")));

        // Scenario C: Explicit ENOTTY / stdin interactive prompt error -> stdin_or_interactive_blocked
        let tty_agy = fx.write_raw_fake_cli(
            "fake-agy-tty.sh",
            "#!/bin/sh\nif [ \"${1:-}\" = \"usage\" ]; then exit 1; fi\nprintf 'Error: stdin is not a TTY (ENOTTY): interactive permission prompt blocked\\n' >&2\nexit 1\n",
        );
        let tty_adapter = HeadlessCoderAdapter::new(
            CoderConfig {
                agy_bin: tty_agy,
                ..CoderConfig::default()
            },
            LocalTestSupervisor::new(),
        );
        let job_c = tty_adapter
            .dispatch_coding(fx.base_spec(vec!["src/coder"]))
            .await
            .unwrap();
        let snap_c = wait_for_terminal(tty_adapter.spawner(), &job_c).await;
        assert_eq!(snap_c.status, JobStatus::Failed);
        assert_eq!(
            snap_c.metadata["coder_diagnostic"]["category"],
            serde_json::json!("stdin_or_interactive_blocked")
        );

        // Scenario D1 & D2: Network timeout (ETIMEDOUT + multi-field HTTP 504 + post-first-byte max_runtime)
        for (name, body) in [
            (
                "fake-agy-net1.sh",
                "#!/bin/sh\nif [ \"${1:-}\" = \"usage\" ]; then exit 1; fi\nprintf '{\"type\":\"error\",\"message\":\"upstream request failed: ETIMEDOUT / connection timed out\"}\\n'\nexit 1\n",
            ),
            (
                "fake-agy-net504.sh",
                "#!/bin/sh\nif [ \"${1:-}\" = \"usage\" ]; then exit 1; fi\nprintf '{\"type\":\"error\",\"status\":504,\"message\":\"upstream failed\"}\\n'\nexit 1\n",
            ),
        ] {
            let net_bin = fx.write_raw_fake_cli(name, body);
            let net_adapter = HeadlessCoderAdapter::new(
                CoderConfig {
                    agy_bin: net_bin,
                    ..CoderConfig::default()
                },
                LocalTestSupervisor::new(),
            );
            let job_d = net_adapter
                .dispatch_coding(fx.base_spec(vec!["src/coder"]))
                .await
                .unwrap();
            let snap_d = wait_for_terminal(net_adapter.spawner(), &job_d).await;
            assert_eq!(snap_d.status, JobStatus::Failed);
            assert_eq!(
                snap_d.metadata["coder_diagnostic"]["category"],
                serde_json::json!("network_timeout"),
                "failed on {name}: {:?}",
                snap_d.metadata
            );
        }

        let midstream_stall = fx.write_raw_fake_cli(
            "fake-agy-midstream.sh",
            "#!/bin/sh\nif [ \"${1:-}\" = \"usage\" ]; then exit 1; fi\nprintf '{\"type\":\"system\"}\\n'\nexec sleep 30\n",
        );
        let stall_adapter = HeadlessCoderAdapter::new(
            CoderConfig {
                agy_bin: midstream_stall,
                first_byte_timeout: Some(Duration::from_millis(100)),
                ..CoderConfig::default()
            },
            LocalTestSupervisor::new(),
        );
        let mut stall_spec = fx.base_spec(vec!["src/coder"]);
        stall_spec.max_runtime_seconds = 1;
        let job_d3 = stall_adapter.dispatch_coding(stall_spec).await.unwrap();
        let snap_d3 = wait_for_terminal(stall_adapter.spawner(), &job_d3).await;
        assert_eq!(snap_d3.status, JobStatus::TimedOut);
        assert_eq!(
            snap_d3.metadata.get("timeout_reason"),
            Some(&serde_json::json!("max_runtime"))
        );
        assert_eq!(
            snap_d3.metadata["coder_diagnostic"]["category"],
            serde_json::json!("network_timeout")
        );

        // Scenario E: Negative anti-false-positive check — assistant/tool_result mentioning 401 & ETIMEDOUT + ordinary compile failure
        let ordinary_fail = fx.write_raw_fake_cli(
            "fake-agy-ordinary.sh",
            "#!/bin/sh\nif [ \"${1:-}\" = \"usage\" ]; then exit 1; fi\nprintf '{\"type\":\"assistant\",\"message\":{\"content\":[{\"type\":\"text\",\"text\":\"Fixing HTTP 401 Unauthorized and ETIMEDOUT handling\"}]}}\\n'\nprintf '{\"type\":\"tool_result\",\"is_error\":true,\"content\":\"cargo test failed: assertion failed on 401\"}\\n'\nprintf 'error[E0308]: mismatched types\\n' >&2\nexit 1\n",
        );
        let ord_adapter = HeadlessCoderAdapter::new(
            CoderConfig {
                agy_bin: ordinary_fail,
                ..CoderConfig::default()
            },
            LocalTestSupervisor::new(),
        );
        let job_e = ord_adapter
            .dispatch_coding(fx.base_spec(vec!["src/coder"]))
            .await
            .unwrap();
        let snap_e = wait_for_terminal(ord_adapter.spawner(), &job_e).await;
        assert_eq!(snap_e.status, JobStatus::Failed);
        assert!(
            !snap_e.metadata.contains_key("coder_diagnostic"),
            "ordinary code/test failure must NOT trigger false-positive coder_diagnostic: {:?}",
            snap_e.metadata
        );

        // Scenario F (F-44-03): Both models in chain fail with 429 RESOURCE_EXHAUSTED -> quota_exhausted diagnostic
        let all_429 = fx.write_raw_fake_cli(
            "fake-agy-all429.sh",
            "#!/bin/sh\nif [ \"${1:-}\" = \"usage\" ]; then exit 1; fi\nprintf '{\"type\":\"error\",\"error\":{\"code\":429,\"status\":\"RESOURCE_EXHAUSTED\",\"message\":\"You have exhausted your capacity\"}}\\n'\nexit 1\n",
        );
        let q_adapter = HeadlessCoderAdapter::new(
            CoderConfig {
                agy_bin: all_429,
                ..CoderConfig::default()
            },
            LocalTestSupervisor::new(),
        );
        let job_f = q_adapter
            .dispatch_coding(fx.base_spec(vec!["src/coder"]))
            .await
            .unwrap();
        let snap_f = wait_for_terminal(q_adapter.spawner(), &job_f).await;
        assert_eq!(snap_f.status, JobStatus::Failed);
        assert_eq!(
            snap_f.metadata["coder_diagnostic"]["category"],
            serde_json::json!("quota_exhausted")
        );
        assert!(snap_f
            .log_tail
            .last()
            .unwrap()
            .contains("[splitflow:diagnostic] quota_exhausted:"));
    }
}
