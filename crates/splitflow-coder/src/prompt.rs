use std::ffi::OsString;
use std::path::{Path, PathBuf};

use splitflow_core::{CoderEngineKind, CoderTaskSpec, SplitFlowError, SplitFlowResult};

use crate::config::{validate_codex_effort_token, validate_hint_token, CoderConfig};

/// Deterministically compile a frozen coding contract prompt from [`CoderTaskSpec`] (`DD-2`).
pub fn compile_contract_prompt(spec: &CoderTaskSpec) -> String {
    let spec_path = spec.spec_path.trim();
    let mut out = String::new();

    out.push_str("[SPLITFLOW FROZEN CODING CONTRACT]\n");
    out.push_str(&format!("REPO: {}\n", spec.worktree.repo_name));
    out.push_str(&format!("ISSUE: #{}\n", spec.worktree.issue_number));
    out.push_str(&format!("BRANCH: {}\n\n", spec.worktree.branch_name));

    out.push_str(&format!("FROZEN_SPEC_PATH: {spec_path}\n"));
    if let Some(parent) = Path::new(spec_path).parent() {
        if !parent.as_os_str().is_empty() {
            let parent_display = parent.to_string_lossy();
            out.push_str(&format!(
                "SIBLING_SPEC_ARTIFACTS: {parent_display}/test-design.md, {parent_display}/traceability.json (read-only)\n"
            ));
        }
    }
    out.push('\n');

    out.push_str("STRICT_ALLOWED_PATHS:\n");
    for raw in &spec.allowed_paths {
        let norm: PathBuf = Path::new(raw.trim()).components().collect();
        out.push_str(&format!("- {}\n", norm.to_string_lossy()));
    }
    out.push_str(
        "BOUNDARY_RULE: You MUST ONLY create, modify, or delete files under STRICT_ALLOWED_PATHS. \
         Modifying docs/design/**, FROZEN_SPEC_PATH, or any path (including ignored secret/config files) \
         outside STRICT_ALLOWED_PATHS will automatically fail the job in the Post-Run Git Diff Guard.\n\n",
    );

    if !spec.test_commands.is_empty() {
        out.push_str("VERIFICATION_COMMANDS (must pass before exit):\n");
        for cmd in &spec.test_commands {
            out.push_str(&format!("- {}\n", cmd.join(" ")));
        }
        out.push('\n');
    }

    out.push_str("TASK_INSTRUCTION:\n");
    out.push_str(spec.instruction.trim());
    out.push('\n');

    out
}

/// Construct the direct executable path and `argv` vector for the requested engine (`DD-2`, `DD-62-3`).
///
/// Never invokes a shell (`sh -c`). For Antigravity (`agy`), passes `--dangerously-skip-permissions`
/// and `--disable-slash-commands` so non-interactive print mode (`stdin=/dev/null`) inside an
/// isolated worktree never blocks waiting for interactive tool approval.
pub fn build_engine_command(
    config: &CoderConfig,
    spec: &CoderTaskSpec,
    compiled_prompt: &str,
) -> SplitFlowResult<(OsString, Vec<OsString>)> {
    if let Some(model) = &spec.model_hint {
        validate_hint_token(model, "model_hint")?;
    }
    if let Some(effort) = &spec.effort_hint {
        validate_hint_token(effort, "effort_hint")?;
    }

    match spec.engine {
        CoderEngineKind::Agy => {
            let mut args: Vec<OsString> = vec![
                OsString::from("-p"),
                OsString::from(compiled_prompt),
                OsString::from("--output-format"),
                OsString::from("stream-json"),
                OsString::from("--dangerously-skip-permissions"),
                OsString::from("--disable-slash-commands"),
            ];
            if let Some(model) = &spec.model_hint {
                args.push(OsString::from("--model"));
                args.push(OsString::from(model));
            }
            if let Some(effort) = &spec.effort_hint {
                args.push(OsString::from("--effort"));
                args.push(OsString::from(effort));
            }
            Ok((config.agy_bin.clone().into_os_string(), args))
        }
        CoderEngineKind::Claude => {
            let mut args: Vec<OsString> = vec![
                OsString::from("-p"),
                OsString::from(compiled_prompt),
                OsString::from("--output-format"),
                OsString::from("stream-json"),
                OsString::from("--verbose"),
            ];
            if let Some(model) = &spec.model_hint {
                args.push(OsString::from("--model"));
                args.push(OsString::from(model));
            }
            if let Some(effort) = &spec.effort_hint {
                args.push(OsString::from("--effort"));
                args.push(OsString::from(effort));
            }
            Ok((config.claude_bin.clone().into_os_string(), args))
        }
        CoderEngineKind::Codex => {
            let mut args: Vec<OsString> = vec![OsString::from("exec"), OsString::from("--json")];
            if let Some(model) = &spec.model_hint {
                args.push(OsString::from("--model"));
                args.push(OsString::from(model));
            }
            if let Some(effort) = &spec.effort_hint {
                validate_codex_effort_token(effort)?;
                args.push(OsString::from("-c"));
                args.push(OsString::from(format!(
                    "model_reasoning_effort=\"{effort}\""
                )));
            }
            args.push(OsString::from(compiled_prompt));
            Ok((config.codex_bin.clone().into_os_string(), args))
        }
        CoderEngineKind::Custom => {
            let bin = config.custom_bin.as_ref().ok_or_else(|| {
                SplitFlowError::Unsupported(
                    "custom coder engine binary is not configured".into(),
                )
            })?;
            let mut substituted = false;
            let mut args: Vec<OsString> = Vec::with_capacity(config.custom_args.len() + 1);
            for arg in &config.custom_args {
                if arg.contains("{prompt}") {
                    substituted = true;
                    args.push(OsString::from(arg.replace("{prompt}", compiled_prompt)));
                } else {
                    args.push(OsString::from(arg));
                }
            }
            if !substituted {
                args.push(OsString::from(compiled_prompt));
            }
            Ok((bin.clone().into_os_string(), args))
        }
    }
}
