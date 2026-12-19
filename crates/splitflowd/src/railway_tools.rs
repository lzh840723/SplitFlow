use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use rmcp::model::{JsonObject, Tool};
use serde::Deserialize;
use serde_json::{json, Value};
use splitflow_core::SplitFlowError;
use tokio::process::Command;
use tokio::time::Instant;
use url::Url;

use crate::config::DaemonConfig;
use crate::github_tools::{validate_repo_name, GitHubToolError};
use crate::tools::build_annotations;

/// Exact list of the 4 built-in Railway ops MCP tool names (`DD-45-2`, `DD-73-02`).
pub const RAILWAY_TOOL_NAMES: [&str; 4] = [
    "railway_deploy",
    "railway_status",
    "railway_variables_list",
    "railway_variables",
];

/// Returns `true` if `name` is one of the 4 built-in Railway ops tools.
pub fn is_railway_tool_name(name: &str) -> bool {
    RAILWAY_TOOL_NAMES.contains(&name)
}

/// Structured error returned by [`RailwayOpsAdapter`] (`DD-45-2`).
#[derive(Debug)]
pub enum RailwayToolError {
    /// Maps to JSON-RPC `-32602` (`Invalid params`).
    InvalidParams(String),
    /// Maps to structured MCP tool error (`isError: true`).
    Domain(SplitFlowError),
}

/// Pluggable local Railway CLI operational adapter (`DD-45-2`).
#[async_trait]
pub trait RailwayOpsAdapter: Send + Sync {
    async fn execute_railway_tool(
        &self,
        tool_name: &str,
        args: Value,
    ) -> Result<Value, RailwayToolError>;
}

/// `railway` CLI-backed implementation of [`RailwayOpsAdapter`] (`DD-45-2`).
///
/// Enforces `repo_roots` canonical confinement, fail-closed dirty worktree checks
/// when `sync_main=true`, zero shell invocation, `kill_on_drop(true)`, bounded
/// subprocess timeouts, and strict secret redaction.
#[derive(Debug, Clone)]
pub struct RailwayCliOps {
    railway_bin: PathBuf,
    repo_roots: Vec<PathBuf>,
    timeout: Duration,
}

impl RailwayCliOps {
    pub fn new(config: &DaemonConfig) -> Self {
        Self {
            railway_bin: config.railway_bin.clone(),
            repo_roots: config.repo_roots.clone(),
            timeout: Duration::from_secs(config.railway_timeout_seconds),
        }
    }

    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    fn resolve_repo_dir(&self, repo: &str) -> Result<PathBuf, RailwayToolError> {
        let valid_repo = validate_repo_name(repo).map_err(|err| match err {
            GitHubToolError::InvalidParams(msg) => RailwayToolError::InvalidParams(msg),
            GitHubToolError::Domain(domain) => RailwayToolError::Domain(domain),
        })?;

        for root in &self.repo_roots {
            let Ok(canonical_root) = fs::canonicalize(root) else {
                continue;
            };
            let candidate = root.join(&valid_repo);
            if !candidate.exists() {
                continue;
            }
            let canonical_repo = fs::canonicalize(&candidate).map_err(|err| {
                RailwayToolError::Domain(SplitFlowError::Worktree(format!(
                    "failed to canonicalize repository path '{}': {err}",
                    candidate.display()
                )))
            })?;
            if !canonical_repo.starts_with(&canonical_root) {
                return Err(RailwayToolError::Domain(SplitFlowError::Worktree(format!(
                    "repository '{valid_repo}' escapes configured repo_roots"
                ))));
            }
            if canonical_repo.join(".git").exists() {
                return Ok(canonical_repo);
            }
        }

        Err(RailwayToolError::Domain(SplitFlowError::Worktree(format!(
            "repository '{valid_repo}' not found under configured repo_roots"
        ))))
    }

    async fn run_command(
        &self,
        program: &Path,
        args: &[String],
        cwd: &Path,
        extra_secrets: &[&str],
    ) -> Result<CmdOutput, SplitFlowError> {
        let mut cmd = Command::new(program);
        cmd.args(args)
            .current_dir(cwd)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);

        let child = cmd.spawn().map_err(|err| {
            let msg = format!("failed to spawn '{}': {err}", program.display());
            SplitFlowError::ProcessSupervision(scrub_secrets(&msg, extra_secrets))
        })?;

        let timeout = self.timeout;
        let output = tokio::time::timeout(timeout, child.wait_with_output())
            .await
            .map_err(|_| {
                SplitFlowError::ProcessSupervision(format!(
                    "command '{}' timed out after {}s",
                    program.display(),
                    timeout.as_secs()
                ))
            })?
            .map_err(|err| {
                let msg = format!("failed waiting for '{}': {err}", program.display());
                SplitFlowError::ProcessSupervision(scrub_secrets(&msg, extra_secrets))
            })?;

        Ok(CmdOutput {
            success: output.status.success(),
            exit_code: output.status.code(),
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        })
    }

    async fn handle_deploy(&self, raw: Value) -> Result<Value, RailwayToolError> {
        let args: RailwayDeployArgs = parse_args(raw)?;
        let repo = validate_repo_name(&args.repo).map_err(map_gh_err)?;
        let service = args
            .service
            .as_deref()
            .map(|s| validate_railway_identifier(s, "service"))
            .transpose()?;
        let environment = args
            .environment
            .as_deref()
            .map(|s| validate_railway_identifier(s, "environment"))
            .transpose()?;

        if !(5..=300).contains(&args.health_timeout_seconds) {
            return Err(RailwayToolError::InvalidParams(format!(
                "parameter 'health_timeout_seconds' ({}) must be in 5..=300",
                args.health_timeout_seconds
            )));
        }

        let health_url = args
            .health_url
            .as_deref()
            .map(validate_health_url)
            .transpose()?;

        let expected_git_sha = args
            .expected_git_sha
            .as_deref()
            .map(validate_git_sha_prefix)
            .transpose()?;

        let repo_dir = self.resolve_repo_dir(&repo)?;
        let git_bin = Path::new("git");

        if args.sync_main {
            let status_out = self
                .run_command(
                    git_bin,
                    &["status".to_owned(), "--porcelain".to_owned()],
                    &repo_dir,
                    &[],
                )
                .await
                .map_err(RailwayToolError::Domain)?;
            if !status_out.success {
                return Err(RailwayToolError::Domain(SplitFlowError::Worktree(format!(
                    "git status failed with code {:?}: {}",
                    status_out.exit_code,
                    summarize_cmd_error(&status_out, &[])
                ))));
            }
            if !status_out.stdout.trim().is_empty() {
                return Err(RailwayToolError::Domain(SplitFlowError::Worktree(format!(
                    "repository '{repo}' has uncommitted changes; commit or stash before railway_deploy with sync_main=true"
                ))));
            }

            let checkout_out = self
                .run_command(
                    git_bin,
                    &["checkout".to_owned(), "main".to_owned()],
                    &repo_dir,
                    &[],
                )
                .await
                .map_err(RailwayToolError::Domain)?;
            if !checkout_out.success {
                return Err(RailwayToolError::Domain(SplitFlowError::Worktree(format!(
                    "git checkout main failed with code {:?}: {}",
                    checkout_out.exit_code,
                    summarize_cmd_error(&checkout_out, &[])
                ))));
            }

            let pull_out = self
                .run_command(
                    git_bin,
                    &[
                        "pull".to_owned(),
                        "--ff-only".to_owned(),
                        "origin".to_owned(),
                        "main".to_owned(),
                    ],
                    &repo_dir,
                    &[],
                )
                .await
                .map_err(RailwayToolError::Domain)?;
            if !pull_out.success {
                return Err(RailwayToolError::Domain(SplitFlowError::Worktree(format!(
                    "git pull --ff-only origin main failed with code {:?}: {}",
                    pull_out.exit_code,
                    summarize_cmd_error(&pull_out, &[])
                ))));
            }
        }

        let rev_out = self
            .run_command(
                git_bin,
                &["rev-parse".to_owned(), "HEAD".to_owned()],
                &repo_dir,
                &[],
            )
            .await
            .map_err(RailwayToolError::Domain)?;
        if !rev_out.success {
            return Err(RailwayToolError::Domain(SplitFlowError::Worktree(format!(
                "git rev-parse HEAD failed with code {:?}: {}",
                rev_out.exit_code,
                summarize_cmd_error(&rev_out, &[])
            ))));
        }
        let deployed_commit = rev_out.stdout.trim().to_owned();

        let mut cmd_args = vec!["up".to_owned(), "--detach".to_owned()];
        if let Some(ref svc) = service {
            cmd_args.push("--service".to_owned());
            cmd_args.push(svc.clone());
        }
        if let Some(ref env) = environment {
            cmd_args.push("--environment".to_owned());
            cmd_args.push(env.clone());
        }

        let deploy_out = self
            .run_command(&self.railway_bin, &cmd_args, &repo_dir, &[])
            .await
            .map_err(RailwayToolError::Domain)?;
        if !deploy_out.success {
            return Err(RailwayToolError::Domain(
                SplitFlowError::ProcessSupervision(format!(
                    "railway up failed with code {:?}: {}",
                    deploy_out.exit_code,
                    summarize_cmd_error(&deploy_out, &[])
                )),
            ));
        }

        let (health_verified, health_payload) = if let Some(ref url) = health_url {
            let payload = poll_health_endpoint(
                url,
                expected_git_sha.as_deref(),
                Duration::from_secs(args.health_timeout_seconds),
            )
            .await
            .map_err(RailwayToolError::Domain)?;
            (true, Some(payload))
        } else {
            (false, None)
        };

        Ok(json!({
            "repo": repo,
            "service": service,
            "environment": environment,
            "synced_main": args.sync_main,
            "deployed_commit": deployed_commit,
            "stdout_tail": tail_and_redact_text(&deploy_out.stdout, 40, &[]),
            "stderr_tail": tail_and_redact_text(&deploy_out.stderr, 40, &[]),
            "health_verified": health_verified,
            "health": health_payload,
        }))
    }

    async fn handle_status(&self, raw: Value) -> Result<Value, RailwayToolError> {
        let args: RailwayStatusArgs = parse_args(raw)?;
        let repo = validate_repo_name(&args.repo).map_err(map_gh_err)?;
        let service = args
            .service
            .as_deref()
            .map(|s| validate_railway_identifier(s, "service"))
            .transpose()?;
        let environment = args
            .environment
            .as_deref()
            .map(|s| validate_railway_identifier(s, "environment"))
            .transpose()?;

        if !(1..=200).contains(&args.tail_lines) {
            return Err(RailwayToolError::InvalidParams(format!(
                "parameter 'tail_lines' ({}) must be in 1..=200",
                args.tail_lines
            )));
        }

        let repo_dir = self.resolve_repo_dir(&repo)?;

        let status_args = vec!["status".to_owned()];
        let status_out = self
            .run_command(&self.railway_bin, &status_args, &repo_dir, &[])
            .await
            .map_err(RailwayToolError::Domain)?;
        if !status_out.success {
            return Err(RailwayToolError::Domain(
                SplitFlowError::ProcessSupervision(format!(
                    "railway status failed with code {:?}: {}",
                    status_out.exit_code,
                    summarize_cmd_error(&status_out, &[])
                )),
            ));
        }

        let logs_tail = if args.include_logs {
            let mut log_args = vec![
                "logs".to_owned(),
                "--lines".to_owned(),
                args.tail_lines.to_string(),
            ];
            if let Some(ref svc) = service {
                log_args.push("--service".to_owned());
                log_args.push(svc.clone());
            }
            if let Some(ref env) = environment {
                log_args.push("--environment".to_owned());
                log_args.push(env.clone());
            }

            let logs_out = self
                .run_command(&self.railway_bin, &log_args, &repo_dir, &[])
                .await
                .map_err(RailwayToolError::Domain)?;
            if !logs_out.success {
                return Err(RailwayToolError::Domain(
                    SplitFlowError::ProcessSupervision(format!(
                        "railway logs failed with code {:?}: {}",
                        logs_out.exit_code,
                        summarize_cmd_error(&logs_out, &[])
                    )),
                ));
            }
            Some(tail_and_redact_lines(&logs_out.stdout, args.tail_lines, &[]))
        } else {
            None
        };

        Ok(json!({
            "repo": repo,
            "service": service,
            "environment": environment,
            "status_output": tail_and_redact_text(&status_out.stdout, 100, &[]),
            "logs_tail": logs_tail,
        }))
    }

    async fn list_variable_keys(
        &self,
        repo: &str,
        service: Option<&str>,
        environment: Option<&str>,
    ) -> Result<Value, RailwayToolError> {
        let repo_dir = self.resolve_repo_dir(repo)?;
        let mut cmd_args = vec!["variables".to_owned(), "--json".to_owned()];
        if let Some(svc) = service {
            cmd_args.push("--service".to_owned());
            cmd_args.push(svc.to_owned());
        }
        if let Some(env) = environment {
            cmd_args.push("--environment".to_owned());
            cmd_args.push(env.to_owned());
        }

        let out = self
            .run_command(&self.railway_bin, &cmd_args, &repo_dir, &[])
            .await
            .map_err(RailwayToolError::Domain)?;
        if !out.success {
            return Err(RailwayToolError::Domain(
                SplitFlowError::ProcessSupervision(format!(
                    "railway variables --json failed with code {:?}: {}",
                    out.exit_code,
                    summarize_cmd_error(&out, &[])
                )),
            ));
        }

        let keys = extract_variable_keys_only(&out.stdout);
        let count = keys.len();
        Ok(json!({
            "repo": repo,
            "keys": keys,
            "count": count,
        }))
    }

    async fn handle_variables_list(&self, raw: Value) -> Result<Value, RailwayToolError> {
        let args: RailwayVariablesListArgs = parse_args(raw)?;
        let repo = validate_repo_name(&args.repo).map_err(map_gh_err)?;
        let service = args
            .service
            .as_deref()
            .map(|s| validate_railway_identifier(s, "service"))
            .transpose()?;
        let environment = args
            .environment
            .as_deref()
            .map(|s| validate_railway_identifier(s, "environment"))
            .transpose()?;

        self.list_variable_keys(&repo, service.as_deref(), environment.as_deref())
            .await
    }

    async fn handle_variables(&self, raw: Value) -> Result<Value, RailwayToolError> {
        let args: RailwayVariablesArgs = parse_args(raw)?;
        let repo = validate_repo_name(&args.repo).map_err(map_gh_err)?;
        let service = args
            .service
            .as_deref()
            .map(|s| validate_railway_identifier(s, "service"))
            .transpose()?;
        let environment = args
            .environment
            .as_deref()
            .map(|s| validate_railway_identifier(s, "environment"))
            .transpose()?;

        match args.action.as_str() {
            "list" => {
                self.list_variable_keys(&repo, service.as_deref(), environment.as_deref())
                    .await
            }
            "set" => {
                let variables = args.variables.ok_or_else(|| {
                    RailwayToolError::InvalidParams(
                        "parameter 'variables' must be a non-empty object when action='set'".into(),
                    )
                })?;
                if variables.is_empty() {
                    return Err(RailwayToolError::InvalidParams(
                        "parameter 'variables' must contain at least one key-value pair when action='set'"
                            .into(),
                    ));
                }

                for (key, value) in &variables {
                    validate_variable_key(key)?;
                    validate_variable_value(key, value)?;
                }

                let repo_dir = self.resolve_repo_dir(&repo)?;

                let mut cmd_args = vec!["variable".to_owned(), "set".to_owned()];
                if args.skip_deploys {
                    cmd_args.push("--skip-deploys".to_owned());
                }
                if let Some(ref svc) = service {
                    cmd_args.push("--service".to_owned());
                    cmd_args.push(svc.clone());
                }
                if let Some(ref env) = environment {
                    cmd_args.push("--environment".to_owned());
                    cmd_args.push(env.clone());
                }

                let mut secret_values: Vec<&str> = Vec::with_capacity(variables.len());
                for (key, value) in &variables {
                    if !value.is_empty() {
                        secret_values.push(value.as_str());
                    }
                    cmd_args.push(format!("{key}={value}"));
                }

                let out = self
                    .run_command(&self.railway_bin, &cmd_args, &repo_dir, &secret_values)
                    .await
                    .map_err(RailwayToolError::Domain)?;
                if !out.success {
                    let scrubbed_err = summarize_cmd_error(&out, &secret_values);
                    return Err(RailwayToolError::Domain(
                        SplitFlowError::ProcessSupervision(format!(
                            "railway variable set failed with code {:?}: {}",
                            out.exit_code, scrubbed_err
                        )),
                    ));
                }

                let updated_keys: Vec<String> = variables.keys().cloned().collect();
                Ok(json!({
                    "repo": repo,
                    "updated_keys": updated_keys,
                    "skip_deploys": args.skip_deploys,
                    "success": true,
                }))
            }
            other => Err(RailwayToolError::InvalidParams(format!(
                "parameter 'action' must be 'list' or 'set'; got '{other}'"
            ))),
        }
    }
}

#[async_trait]
impl RailwayOpsAdapter for RailwayCliOps {
    async fn execute_railway_tool(
        &self,
        tool_name: &str,
        args: Value,
    ) -> Result<Value, RailwayToolError> {
        match tool_name {
            "railway_deploy" => self.handle_deploy(args).await,
            "railway_status" => self.handle_status(args).await,
            "railway_variables_list" => self.handle_variables_list(args).await,
            "railway_variables" => self.handle_variables(args).await,
            unknown => Err(RailwayToolError::InvalidParams(format!(
                "unknown Railway MCP tool '{unknown}'"
            ))),
        }
    }
}

struct CmdOutput {
    success: bool,
    exit_code: Option<i32>,
    stdout: String,
    stderr: String,
}

async fn poll_health_endpoint(
    health_url: &str,
    expected_git_sha: Option<&str>,
    timeout: Duration,
) -> Result<Value, SplitFlowError> {
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(10))
        .build()
        .map_err(|err| {
            SplitFlowError::Verifier(format!("failed to initialize health HTTP client: {err}"))
        })?;

    let deadline = Instant::now() + timeout;

    loop {
        let last_observation = match client.get(health_url).send().await {
            Ok(resp) => {
                let status = resp.status();
                if status == reqwest::StatusCode::OK {
                    match resp.json::<Value>().await {
                        Ok(val) => {
                            let ok_flag = val.get("ok").and_then(Value::as_bool) == Some(true);
                            let sha_matches = match expected_git_sha {
                                Some(expected) => val
                                    .get("gitSha")
                                    .and_then(Value::as_str)
                                    .map(|actual| {
                                        actual
                                            .to_ascii_lowercase()
                                            .starts_with(&expected.to_ascii_lowercase())
                                    })
                                    .unwrap_or(false),
                                None => true,
                            };

                            if ok_flag && sha_matches {
                                return Ok(val);
                            }
                            format!(
                                "HTTP 200 JSON did not satisfy health check (ok={ok_flag}, sha_matches={sha_matches})"
                            )
                        }
                        Err(err) => format!("HTTP 200 invalid JSON: {err}"),
                    }
                } else {
                    format!("HTTP {status}")
                }
            }
            Err(err) => format!("request error: {err}"),
        };

        let now = Instant::now();
        if now >= deadline {
            return Err(SplitFlowError::Verifier(format!(
                "health endpoint '{health_url}' did not pass within {}s (last: {last_observation})",
                timeout.as_secs()
            )));
        }

        let remaining = deadline.saturating_duration_since(now);
        tokio::time::sleep(std::cmp::min(Duration::from_secs(5), remaining)).await;
    }
}

// ---------------------------------------------------------------------------
// Argument Structs & Validators
// ---------------------------------------------------------------------------

fn default_true() -> bool {
    true
}

fn default_health_timeout_seconds() -> u64 {
    90
}

fn default_tail_lines() -> usize {
    40
}

#[derive(Debug, Clone, Deserialize)]
struct RailwayDeployArgs {
    repo: String,
    #[serde(default = "default_true")]
    sync_main: bool,
    service: Option<String>,
    environment: Option<String>,
    health_url: Option<String>,
    expected_git_sha: Option<String>,
    #[serde(default = "default_health_timeout_seconds")]
    health_timeout_seconds: u64,
}

#[derive(Debug, Clone, Deserialize)]
struct RailwayStatusArgs {
    repo: String,
    #[serde(default)]
    include_logs: bool,
    service: Option<String>,
    environment: Option<String>,
    #[serde(default = "default_tail_lines")]
    tail_lines: usize,
}

#[derive(Debug, Clone, Deserialize)]
struct RailwayVariablesListArgs {
    repo: String,
    service: Option<String>,
    environment: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
struct RailwayVariablesArgs {
    repo: String,
    action: String,
    variables: Option<BTreeMap<String, String>>,
    service: Option<String>,
    environment: Option<String>,
    #[serde(default)]
    skip_deploys: bool,
}

fn parse_args<T: for<'de> Deserialize<'de>>(value: Value) -> Result<T, RailwayToolError> {
    serde_json::from_value(value)
        .map_err(|err| RailwayToolError::InvalidParams(format!("invalid tool arguments: {err}")))
}

fn map_gh_err(err: GitHubToolError) -> RailwayToolError {
    match err {
        GitHubToolError::InvalidParams(msg) => RailwayToolError::InvalidParams(msg),
        GitHubToolError::Domain(domain) => RailwayToolError::Domain(domain),
    }
}

fn validate_railway_identifier(raw: &str, field: &str) -> Result<String, RailwayToolError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > 128 {
        return Err(RailwayToolError::InvalidParams(format!(
            "parameter '{field}' must be 1..=128 characters"
        )));
    }
    if trimmed.starts_with('-') || trimmed.chars().any(char::is_control) {
        return Err(RailwayToolError::InvalidParams(format!(
            "parameter '{field}' ('{trimmed}') must not start with '-' or contain control characters"
        )));
    }
    if !trimmed.bytes().all(|b| {
        b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b':' | b'@' | b'/' | b'-')
    }) {
        return Err(RailwayToolError::InvalidParams(format!(
            "parameter '{field}' ('{trimmed}') must match [A-Za-z0-9._:@/-]"
        )));
    }
    Ok(trimmed.to_owned())
}

fn validate_variable_key(key: &str) -> Result<(), RailwayToolError> {
    if !is_valid_var_key(key) {
        return Err(RailwayToolError::InvalidParams(format!(
            "invalid variable key '{key}'; must match ^[A-Za-z_][A-Za-z0-9_]{{0,127}}$"
        )));
    }
    Ok(())
}

fn is_valid_var_key(key: &str) -> bool {
    let bytes = key.as_bytes();
    if bytes.is_empty() || bytes.len() > 128 {
        return false;
    }
    if !(bytes[0].is_ascii_alphabetic() || bytes[0] == b'_') {
        return false;
    }
    bytes[1..]
        .iter()
        .all(|b| b.is_ascii_alphanumeric() || *b == b'_')
}

fn validate_variable_value(key: &str, value: &str) -> Result<(), RailwayToolError> {
    if value.contains('\0') {
        return Err(RailwayToolError::InvalidParams(format!(
            "variable value for '{key}' must not contain NUL bytes"
        )));
    }
    Ok(())
}

fn validate_health_url(raw: &str) -> Result<String, RailwayToolError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.chars().any(char::is_control) {
        return Err(RailwayToolError::InvalidParams(
            "parameter 'health_url' must be a non-empty http(s):// URL without control characters"
                .into(),
        ));
    }
    let parsed = Url::parse(trimmed).map_err(|err| {
        RailwayToolError::InvalidParams(format!("invalid health_url '{trimmed}': {err}"))
    })?;
    if !matches!(parsed.scheme(), "http" | "https") || parsed.host_str().is_none() {
        return Err(RailwayToolError::InvalidParams(format!(
            "parameter 'health_url' ('{trimmed}') must be an http(s):// URL with a valid host"
        )));
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(RailwayToolError::InvalidParams(
            "parameter 'health_url' must not contain userinfo credentials".into(),
        ));
    }
    Ok(trimmed.to_owned())
}

fn validate_git_sha_prefix(raw: &str) -> Result<String, RailwayToolError> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.len() > 40
        || !trimmed.chars().all(|c| c.is_ascii_hexdigit())
    {
        return Err(RailwayToolError::InvalidParams(format!(
            "parameter 'expected_git_sha' ('{trimmed}') must be 1..=40 hexadecimal characters"
        )));
    }
    Ok(trimmed.to_owned())
}

// ---------------------------------------------------------------------------
// Key Extraction & Secret Redaction
// ---------------------------------------------------------------------------

/// Extract ONLY variable key names from `railway variables --json` output
/// (or plain-text `KEY=...` fallback). Never returns raw values.
fn extract_variable_keys_only(raw_stdout: &str) -> Vec<String> {
    if let Ok(Value::Object(map)) = serde_json::from_str::<Value>(raw_stdout.trim()) {
        let mut keys: Vec<String> = map.keys().cloned().collect();
        keys.sort();
        return keys;
    }

    let mut keys = BTreeSet::new();
    for line in raw_stdout.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if let Some((left, _)) = trimmed.split_once('=') {
            let candidate = left.trim().trim_start_matches("export ").trim();
            if is_valid_var_key(candidate) {
                keys.insert(candidate.to_owned());
            }
        }
    }
    keys.into_iter().collect()
}

fn summarize_cmd_error(out: &CmdOutput, extra_secrets: &[&str]) -> String {
    let raw = if !out.stderr.trim().is_empty() {
        out.stderr.trim()
    } else {
        out.stdout.trim()
    };
    let scrubbed = scrub_secrets(raw, extra_secrets);
    truncate_utf8_bytes(&scrubbed, 2048)
}

fn tail_and_redact_lines(raw: &str, max_lines: usize, extra_secrets: &[&str]) -> Vec<String> {
    let all_lines: Vec<&str> = raw.lines().collect();
    let start = all_lines.len().saturating_sub(max_lines);
    all_lines[start..]
        .iter()
        .map(|line| scrub_secrets(line, extra_secrets))
        .collect()
}

fn tail_and_redact_text(raw: &str, max_lines: usize, extra_secrets: &[&str]) -> String {
    let joined = tail_and_redact_lines(raw, max_lines, extra_secrets).join("\n");
    truncate_utf8_bytes(&joined, 16_384)
}

fn scrub_secrets(input: &str, extra_secrets: &[&str]) -> String {
    let mut text = input.to_owned();

    // 1. Scrub explicit submitted secret literals (longest-first to avoid partial leaks).
    let mut sorted_secrets: Vec<&str> = extra_secrets
        .iter()
        .copied()
        .filter(|s| !s.is_empty())
        .collect();
    sorted_secrets.sort_by(|a, b| b.len().cmp(&a.len()));
    for secret in sorted_secrets {
        text = text.replace(secret, "[REDACTED]");
    }

    // 2. Line-by-line scrubbing of common secret key-value patterns and Bearer tokens.
    let mut out_lines = Vec::new();
    for line in text.lines() {
        out_lines.push(redact_line_patterns(line));
    }
    if text.ends_with('\n') {
        let mut res = out_lines.join("\n");
        res.push('\n');
        res
    } else {
        out_lines.join("\n")
    }
}

fn redact_line_patterns(line: &str) -> String {
    let mut current = redact_bearer_tokens(line);

    // Redact KEY=VALUE or KEY: VALUE where KEY looks secret-bearing.
    for sep in ['=', ':'] {
        if let Some(idx) = current.find(sep) {
            let lhs = &current[..idx];
            let rhs = &current[idx + 1..];
            if !rhs.trim().is_empty() && key_looks_sensitive(lhs) {
                let spacing = if sep == ':' && rhs.starts_with(' ') {
                    " "
                } else {
                    ""
                };
                current = format!("{lhs}{sep}{spacing}[REDACTED]");
                break;
            }
        }
    }

    current
}

fn redact_bearer_tokens(line: &str) -> String {
    let lower = line.to_ascii_lowercase();
    if let Some(pos) = lower.find("bearer ") {
        let token_start = pos + "bearer ".len();
        let rest = &line[token_start..];
        let token_len = rest
            .find(|c: char| c.is_whitespace() || matches!(c, '"' | '\'' | ',' | ';'))
            .unwrap_or(rest.len());
        if token_len > 0 {
            let mut out = String::with_capacity(line.len());
            out.push_str(&line[..token_start]);
            out.push_str("[REDACTED]");
            out.push_str(&rest[token_len..]);
            return out;
        }
    }
    line.to_owned()
}

fn key_looks_sensitive(lhs: &str) -> bool {
    let trimmed = lhs.trim();
    // Ignore URLs like "https://..."
    if trimmed.ends_with("http") || trimmed.ends_with("https") || trimmed.ends_with("ws") || trimmed.ends_with("wss") {
        return false;
    }
    let last_token = trimmed
        .split_whitespace()
        .last()
        .unwrap_or("")
        .trim_matches(|c: char| matches!(c, '"' | '\'' | '{' | '['))
        .to_ascii_lowercase();
    if last_token.is_empty() || last_token.len() > 80 {
        return false;
    }
    const SENSITIVE_MARKERS: [&str; 12] = [
        "secret",
        "token",
        "password",
        "passwd",
        "api_key",
        "apikey",
        "private_key",
        "credential",
        "authorization",
        "database_url",
        "signing_key",
        "jwt",
    ];
    SENSITIVE_MARKERS.iter().any(|m| last_token.contains(m))
}

fn truncate_utf8_bytes(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_owned();
    }
    let mut end = max_bytes;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    text[..end].to_owned()
}

// ---------------------------------------------------------------------------
// 4 Built-in Railway Ops MCP Tool Definitions
// ---------------------------------------------------------------------------

fn schema_object(value: Value) -> Arc<JsonObject> {
    let map = value
        .as_object()
        .cloned()
        .expect("static MCP tool schema must be a JSON object");
    Arc::new(map)
}

/// Build the 4 opt-in Railway ops MCP tool definitions (`DD-45-2`, `DD-73-01`, `DD-73-02`).
pub fn build_railway_tool_definitions() -> Vec<Tool> {
    vec![
        Tool::new(
            Cow::Borrowed("railway_deploy"),
            Cow::Borrowed("Deploy a confined local repository to Railway via `railway up --detach`, with fail-closed clean-worktree main sync and optional /health polling verification."),
            schema_object(json!({
                "type": "object",
                "properties": {
                    "repo": { "type": "string", "description": "Local repository directory name inside configured repo_roots." },
                    "sync_main": { "type": "boolean", "default": true, "description": "When true, fail closed on dirty worktree, checkout main, and fast-forward pull origin main before deploying." },
                    "service": { "type": "string", "description": "Optional Railway service name." },
                    "environment": { "type": "string", "description": "Optional Railway environment name." },
                    "health_url": { "type": "string", "description": "Optional http(s):// health endpoint URL to poll after deploy." },
                    "expected_git_sha": { "type": "string", "description": "Optional expected gitSha prefix to verify in the /health JSON payload." },
                    "health_timeout_seconds": { "type": "integer", "minimum": 5, "maximum": 300, "default": 90 }
                },
                "required": ["repo"]
            })),
        )
        .with_annotations(build_annotations(
            "Deploy Railway Service",
            false,
            true,
            false,
            true,
        )),
        Tool::new(
            Cow::Borrowed("railway_status"),
            Cow::Borrowed("Read-only inspection of Railway project/service status and optional bounded secret-redacted log tail for a confined local repository."),
            schema_object(json!({
                "type": "object",
                "properties": {
                    "repo": { "type": "string", "description": "Local repository directory name inside configured repo_roots." },
                    "include_logs": { "type": "boolean", "default": false, "description": "When true, also fetch bounded `railway logs --lines <tail_lines>`." },
                    "service": { "type": "string", "description": "Optional Railway service name." },
                    "environment": { "type": "string", "description": "Optional Railway environment name." },
                    "tail_lines": { "type": "integer", "minimum": 1, "maximum": 200, "default": 40 }
                },
                "required": ["repo"]
            })),
        )
        .with_annotations(build_annotations(
            "Inspect Railway Status",
            true,
            false,
            true,
            false,
        )),
        Tool::new(
            Cow::Borrowed("railway_variables_list"),
            Cow::Borrowed("Read-only listing of Railway variable key names only (values are never returned) for a confined local repository."),
            schema_object(json!({
                "type": "object",
                "properties": {
                    "repo": { "type": "string", "description": "Local repository directory name inside configured repo_roots." },
                    "service": { "type": "string", "description": "Optional Railway service name." },
                    "environment": { "type": "string", "description": "Optional Railway environment name." }
                },
                "required": ["repo"]
            })),
        )
        .with_annotations(build_annotations(
            "List Railway Variable Keys",
            true,
            false,
            true,
            false,
        )),
        Tool::new(
            Cow::Borrowed("railway_variables"),
            Cow::Borrowed("Secret-redacted Railway variable management: list variable key names only (never values) or set variables with all submitted values scrubbed from outputs and errors."),
            schema_object(json!({
                "type": "object",
                "properties": {
                    "repo": { "type": "string", "description": "Local repository directory name inside configured repo_roots." },
                    "action": { "type": "string", "enum": ["list", "set"] },
                    "variables": {
                        "type": "object",
                        "additionalProperties": { "type": "string" },
                        "description": "Key-value map of variables to set (required non-empty when action='set')."
                    },
                    "service": { "type": "string", "description": "Optional Railway service name." },
                    "environment": { "type": "string", "description": "Optional Railway environment name." },
                    "skip_deploys": { "type": "boolean", "default": false }
                },
                "required": ["repo", "action"]
            })),
        )
        .with_annotations(build_annotations(
            "Manage Railway Variables",
            false,
            true,
            true,
            false,
        )),
    ]
}
