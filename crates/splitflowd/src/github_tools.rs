use std::borrow::Cow;
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use base64::Engine;
use chrono::DateTime;
use rmcp::model::{JsonObject, Tool};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use splitflow_core::SplitFlowError;
use tokio::io::AsyncWriteExt;
use tokio::process::Command;

use crate::config::{validate_resolved_github_owner, DaemonConfig};
use crate::tools::build_annotations;

/// Default timeout for each `gh` CLI invocation (`DD-34-4`).
pub const GH_CLI_TIMEOUT_SECONDS: u64 = 30;

/// Maximum number of repository-relative file paths allowed in a single `gh_repo_read` batch (`DD-56-4`).
pub const MAX_BATCH_REPO_READ_PATHS: usize = 20;

/// Bounds and defaults for `gh_pr_wait_review` (`DD-56-5`).
pub const MAX_PR_WAIT_SECONDS: u64 = 180;
pub const DEFAULT_PR_WAIT_SECONDS: u64 = 120;
pub const DEFAULT_PR_POLL_INTERVAL_SECONDS: u64 = 15;
pub const MAX_PR_POLL_INTERVAL_SECONDS: u64 = 60;
const PR_WAIT_HEARTBEAT_INTERVAL_SECS: u64 = 15;

/// Best-effort async progress reporter callback bridged to MCP `notifications/progress` (`DD-56-5`).
pub type GhProgressCallback = Arc<
    dyn Fn(f64, Option<f64>, String) -> Pin<Box<dyn Future<Output = ()> + Send>> + Send + Sync,
>;

/// Exact list of the 10 built-in slim GitHub control-plane MCP tool names (`DD-34-4`, `DD-56-5`).
pub const GITHUB_TOOL_NAMES: [&str; 10] = [
    "gh_issue_list",
    "gh_issue_read",
    "gh_issue_write",
    "gh_issue_comment",
    "gh_repo_read",
    "gh_branch_push",
    "gh_pr_create",
    "gh_pr_read",
    "gh_pr_merge",
    "gh_pr_wait_review",
];

/// Returns `true` if `name` is one of the 10 built-in slim `gh_*` tools.
pub fn is_github_tool_name(name: &str) -> bool {
    GITHUB_TOOL_NAMES.contains(&name)
}

/// Structured error returned by [`GitHubControlPlaneAdapter`] (`DD-34-4`).
#[derive(Debug)]
pub enum GitHubToolError {
    /// Maps to JSON-RPC `-32602` (`Invalid params`).
    InvalidParams(String),
    /// Maps to structured MCP tool error (`isError: true`).
    Domain(SplitFlowError),
}

/// Pluggable built-in slim GitHub control-plane adapter (`Channel 0`, `DD-34-4`, `DD-56-5`).
#[async_trait]
pub trait GitHubControlPlaneAdapter: Send + Sync {
    async fn execute_gh_tool(&self, tool_name: &str, args: Value) -> Result<Value, GitHubToolError>;

    /// Progress-aware execution entry point used by blocking GitHub tools such as
    /// `gh_pr_wait_review` (`DD-56-5`). Defaults to delegating to [`Self::execute_gh_tool`]
    /// so external and test adapters remain source-compatible.
    async fn execute_gh_tool_with_progress(
        &self,
        tool_name: &str,
        args: Value,
        _progress: Option<GhProgressCallback>,
    ) -> Result<Value, GitHubToolError> {
        self.execute_gh_tool(tool_name, args).await
    }
}

/// `gh` CLI-backed implementation of [`GitHubControlPlaneAdapter`] (`DD-34-4`).
///
/// Invokes `tokio::process::Command::new(&self.gh_bin)` directly without any shell,
/// enforces a 30-second execution timeout with `kill_on_drop(true)`, and validates
/// all owner/repo/ref/path parameters before spawning a subprocess.
#[derive(Debug, Clone)]
pub struct GhCliControlPlane {
    gh_bin: PathBuf,
    config: DaemonConfig,
    timeout: Duration,
}

impl GhCliControlPlane {
    pub fn new(config: &DaemonConfig) -> Self {
        Self {
            gh_bin: config.gh_bin.clone(),
            config: config.clone(),
            timeout: Duration::from_secs(GH_CLI_TIMEOUT_SECONDS),
        }
    }

    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    fn resolve_owner(&self, explicit_owner: Option<&str>) -> Result<String, GitHubToolError> {
        if let Some(raw) = explicit_owner {
            let trimmed = raw.trim();
            if !trimmed.is_empty() {
                validate_resolved_github_owner(trimmed).map_err(|err| {
                    GitHubToolError::InvalidParams(err.to_string())
                })?;
            }
        }
        self.config
            .resolve_github_owner(explicit_owner)
            .map_err(|err| match err {
                SplitFlowError::ContractViolation(msg) => GitHubToolError::InvalidParams(msg),
                other => GitHubToolError::Domain(other),
            })
    }

    async fn run_gh_raw(
        &self,
        args: &[String],
        stdin_json: Option<&Value>,
    ) -> Result<GhCommandOutput, SplitFlowError> {
        self.run_gh_raw_with_timeout(args, stdin_json, self.timeout)
            .await
    }

    async fn run_gh_raw_with_timeout(
        &self,
        args: &[String],
        stdin_json: Option<&Value>,
        timeout: Duration,
    ) -> Result<GhCommandOutput, SplitFlowError> {
        self.run_gh_raw_inner(args, stdin_json, timeout)
            .await
            .map_err(GhExecError::into_splitflow_error)
    }

    async fn run_gh_raw_inner(
        &self,
        args: &[String],
        stdin_json: Option<&Value>,
        timeout: Duration,
    ) -> Result<GhCommandOutput, GhExecError> {
        let stdin_bytes = match stdin_json {
            Some(val) => Some(serde_json::to_vec(val).map_err(|err| {
                GhExecError::Other(SplitFlowError::ContractViolation(format!(
                    "failed to serialize JSON stdin for gh CLI: {err}"
                )))
            })?),
            None => None,
        };

        let mut cmd = Command::new(&self.gh_bin);
        cmd.args(args)
            .stdin(if stdin_bytes.is_some() {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);

        let mut child = cmd.spawn().map_err(|err| {
            GhExecError::Other(SplitFlowError::ProcessSupervision(format!(
                "failed to spawn gh CLI '{}': {err}",
                self.gh_bin.display()
            )))
        })?;

        let output = tokio::time::timeout(timeout, async move {
            if let Some(bytes) = stdin_bytes {
                if let Some(mut stdin) = child.stdin.take() {
                    stdin.write_all(&bytes).await?;
                    stdin.flush().await?;
                    drop(stdin);
                }
            }
            child.wait_with_output().await
        })
        .await
        .map_err(|_| GhExecError::TimedOut(timeout))?
        .map_err(|err| {
            GhExecError::Other(SplitFlowError::ProcessSupervision(format!(
                "failed waiting for gh CLI: {err}"
            )))
        })?;

        Ok(GhCommandOutput {
            success: output.status.success(),
            exit_code: output.status.code(),
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        })
    }

    async fn run_gh_json(
        &self,
        args: &[String],
        stdin_json: Option<&Value>,
    ) -> Result<Value, SplitFlowError> {
        self.run_gh_json_with_timeout(args, stdin_json, self.timeout)
            .await
    }

    async fn run_gh_json_with_timeout(
        &self,
        args: &[String],
        stdin_json: Option<&Value>,
        timeout: Duration,
    ) -> Result<Value, SplitFlowError> {
        let out = self
            .run_gh_raw_with_timeout(args, stdin_json, timeout)
            .await?;
        parse_gh_json_output(&out)
    }

    async fn run_gh_json_for_wait_poll(
        &self,
        args: &[String],
        deadline: Option<tokio::time::Instant>,
    ) -> Result<Option<Value>, GitHubToolError> {
        let Some(deadline) = deadline else {
            return self
                .run_gh_json_with_timeout(args, None, self.timeout)
                .await
                .map(Some)
                .map_err(GitHubToolError::Domain);
        };

        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return Ok(None);
        }

        if remaining < self.timeout {
            match self.run_gh_raw_inner(args, None, remaining).await {
                Ok(out) => parse_gh_json_output(&out)
                    .map(Some)
                    .map_err(GitHubToolError::Domain),
                Err(GhExecError::TimedOut(_)) => Ok(None),
                Err(GhExecError::Other(err)) => Err(GitHubToolError::Domain(err)),
            }
        } else {
            self.run_gh_json_with_timeout(args, None, self.timeout)
                .await
                .map(Some)
                .map_err(GitHubToolError::Domain)
        }
    }

    async fn handle_issue_list(&self, raw: Value) -> Result<Value, GitHubToolError> {
        let args: GhIssueListArgs = parse_gh_args(raw)?;
        let owner = self.resolve_owner(args.owner.as_deref())?;
        let repo = validate_repo_name(&args.repo)?;
        if !matches!(args.state.as_str(), "open" | "closed" | "all") {
            return Err(GitHubToolError::InvalidParams(format!(
                "parameter 'state' must be one of: open, closed, all; got '{}'",
                args.state
            )));
        }
        if !(1..=50).contains(&args.limit) {
            return Err(GitHubToolError::InvalidParams(format!(
                "parameter 'limit' ({}) must be in 1..=50",
                args.limit
            )));
        }

        let mut cmd_args = vec![
            "issue".to_owned(),
            "list".to_owned(),
            "-R".to_owned(),
            format!("{owner}/{repo}"),
            "--state".to_owned(),
            args.state,
            "--limit".to_owned(),
            args.limit.to_string(),
            "--json".to_owned(),
            "number,title,state,labels,updatedAt,url".to_owned(),
        ];

        if let Some(search) = args.search.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            if search.chars().any(char::is_control) {
                return Err(GitHubToolError::InvalidParams(
                    "parameter 'search' must not contain control characters".into(),
                ));
            }
            cmd_args.push("--search".to_owned());
            cmd_args.push(search.to_owned());
        }

        let issues = self
            .run_gh_json(&cmd_args, None)
            .await
            .map_err(GitHubToolError::Domain)?;
        Ok(json!({
            "owner": owner,
            "repo": repo,
            "issues": issues,
        }))
    }

    async fn handle_issue_read(&self, raw: Value) -> Result<Value, GitHubToolError> {
        let args: GhIssueReadArgs = parse_gh_args(raw)?;
        let owner = self.resolve_owner(args.owner.as_deref())?;
        let repo = validate_repo_name(&args.repo)?;
        require_positive_number(args.issue_number, "issue_number")?;

        let fields = if args.include_comments {
            "number,title,state,stateReason,body,labels,url,createdAt,updatedAt,comments"
        } else {
            "number,title,state,stateReason,body,labels,url,createdAt,updatedAt"
        };

        let cmd_args = vec![
            "issue".to_owned(),
            "view".to_owned(),
            args.issue_number.to_string(),
            "-R".to_owned(),
            format!("{owner}/{repo}"),
            "--json".to_owned(),
            fields.to_owned(),
        ];

        self.run_gh_json(&cmd_args, None)
            .await
            .map_err(GitHubToolError::Domain)
    }

    async fn handle_issue_write(&self, raw: Value) -> Result<Value, GitHubToolError> {
        let args: GhIssueWriteArgs = parse_gh_args(raw)?;
        let owner = self.resolve_owner(args.owner.as_deref())?;
        let repo = validate_repo_name(&args.repo)?;

        match args.action.as_str() {
            "create" => {
                let title = args
                    .title
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| {
                        GitHubToolError::InvalidParams(
                            "parameter 'title' is required and must be non-blank when action='create'"
                                .into(),
                        )
                    })?;

                let mut payload = Map::new();
                payload.insert("title".to_owned(), json!(title));
                if let Some(body) = args.body {
                    payload.insert("body".to_owned(), json!(body));
                }
                if let Some(labels) = args.labels {
                    payload.insert("labels".to_owned(), json!(labels));
                }

                let endpoint = format!("repos/{owner}/{repo}/issues");
                let cmd_args = vec![
                    "api".to_owned(),
                    endpoint,
                    "--method".to_owned(),
                    "POST".to_owned(),
                    "--input".to_owned(),
                    "-".to_owned(),
                ];

                let resp = self
                    .run_gh_json(&cmd_args, Some(&Value::Object(payload)))
                    .await
                    .map_err(GitHubToolError::Domain)?;

                Ok(json!({
                    "number": resp.get("number").cloned().unwrap_or(Value::Null),
                    "html_url": resp.get("html_url").cloned().unwrap_or(Value::Null),
                    "state": resp.get("state").cloned().unwrap_or(Value::Null),
                    "title": resp.get("title").cloned().unwrap_or(Value::Null),
                }))
            }
            "update" => {
                let issue_number = args.issue_number.ok_or_else(|| {
                    GitHubToolError::InvalidParams(
                        "parameter 'issue_number' is required when action='update'".into(),
                    )
                })?;
                require_positive_number(issue_number, "issue_number")?;

                if let Some(ref state) = args.state {
                    if !matches!(state.as_str(), "open" | "closed") {
                        return Err(GitHubToolError::InvalidParams(format!(
                            "parameter 'state' must be 'open' or 'closed'; got '{state}'"
                        )));
                    }
                }
                if let Some(ref reason) = args.state_reason {
                    if !matches!(reason.as_str(), "completed" | "not_planned") {
                        return Err(GitHubToolError::InvalidParams(format!(
                            "parameter 'state_reason' must be 'completed' or 'not_planned'; got '{reason}'"
                        )));
                    }
                }

                let mut payload = Map::new();
                if let Some(title) = args.title {
                    payload.insert("title".to_owned(), json!(title));
                }
                if let Some(body) = args.body {
                    payload.insert("body".to_owned(), json!(body));
                }
                if let Some(state) = args.state {
                    payload.insert("state".to_owned(), json!(state));
                }
                if let Some(state_reason) = args.state_reason {
                    payload.insert("state_reason".to_owned(), json!(state_reason));
                }
                if let Some(labels) = args.labels {
                    payload.insert("labels".to_owned(), json!(labels));
                }
                if payload.is_empty() {
                    return Err(GitHubToolError::InvalidParams(
                        "at least one updatable field (title, body, state, state_reason, labels) must be provided when action='update'"
                            .into(),
                    ));
                }

                let endpoint = format!("repos/{owner}/{repo}/issues/{issue_number}");
                let cmd_args = vec![
                    "api".to_owned(),
                    endpoint,
                    "--method".to_owned(),
                    "PATCH".to_owned(),
                    "--input".to_owned(),
                    "-".to_owned(),
                ];

                let resp = self
                    .run_gh_json(&cmd_args, Some(&Value::Object(payload)))
                    .await
                    .map_err(GitHubToolError::Domain)?;

                Ok(json!({
                    "number": resp.get("number").cloned().unwrap_or(Value::Null),
                    "html_url": resp.get("html_url").cloned().unwrap_or(Value::Null),
                    "state": resp.get("state").cloned().unwrap_or(Value::Null),
                    "state_reason": resp.get("state_reason").cloned().unwrap_or(Value::Null),
                    "title": resp.get("title").cloned().unwrap_or(Value::Null),
                }))
            }
            other => Err(GitHubToolError::InvalidParams(format!(
                "parameter 'action' must be 'create' or 'update'; got '{other}'"
            ))),
        }
    }

    async fn handle_issue_comment(&self, raw: Value) -> Result<Value, GitHubToolError> {
        let args: GhIssueCommentArgs = parse_gh_args(raw)?;
        let owner = self.resolve_owner(args.owner.as_deref())?;
        let repo = validate_repo_name(&args.repo)?;
        require_positive_number(args.issue_number, "issue_number")?;
        if args.body.trim().is_empty() {
            return Err(GitHubToolError::InvalidParams(
                "parameter 'body' must not be blank".into(),
            ));
        }

        let endpoint = format!("repos/{owner}/{repo}/issues/{}/comments", args.issue_number);
        let cmd_args = vec![
            "api".to_owned(),
            endpoint,
            "--method".to_owned(),
            "POST".to_owned(),
            "--input".to_owned(),
            "-".to_owned(),
        ];

        let resp = self
            .run_gh_json(&cmd_args, Some(&json!({ "body": args.body })))
            .await
            .map_err(GitHubToolError::Domain)?;

        Ok(json!({
            "id": resp.get("id").cloned().unwrap_or(Value::Null),
            "html_url": resp.get("html_url").cloned().unwrap_or(Value::Null),
        }))
    }

    async fn fetch_single_repo_file_for_batch(
        &self,
        owner: &str,
        repo: &str,
        relpath: &str,
        validated_ref: Option<&str>,
        max_bytes: usize,
    ) -> Result<BatchFileRead, String> {
        let mut endpoint = format!(
            "repos/{owner}/{repo}/contents/{}",
            encode_path_segments(relpath)
        );
        if let Some(ref_name) = validated_ref {
            endpoint.push_str("?ref=");
            endpoint.push_str(&encode_query_component(ref_name));
        }

        let cmd_args = vec![
            "api".to_owned(),
            endpoint,
            "--method".to_owned(),
            "GET".to_owned(),
        ];

        let resp = self
            .run_gh_json(&cmd_args, None)
            .await
            .map_err(|err| err.to_string())?;

        match resp {
            Value::Array(_) => Err(format!(
                "path '{relpath}' is a directory; batch 'paths' mode only reads files"
            )),
            Value::Object(obj) => {
                let item_type = obj.get("type").and_then(Value::as_str).unwrap_or("");
                if item_type != "file" {
                    return Err(format!(
                        "unsupported GitHub content type '{item_type}' for path '{relpath}'"
                    ));
                }
                let encoded = obj
                    .get("content")
                    .and_then(Value::as_str)
                    .ok_or_else(|| "GitHub file response missing 'content' field".to_owned())?;
                let compact_b64: String = encoded
                    .chars()
                    .filter(|c| !c.is_ascii_whitespace())
                    .collect();
                let decoded_bytes = BASE64_STANDARD
                    .decode(&compact_b64)
                    .map_err(|err| format!("failed to base64-decode GitHub file content: {err}"))?;
                let text = String::from_utf8(decoded_bytes).map_err(|_| {
                    format!("file '{relpath}' is binary or not valid UTF-8 text")
                })?;
                let (content, truncated) = truncate_utf8_bytes(&text, max_bytes);
                Ok(BatchFileRead {
                    path: obj
                        .get("path")
                        .cloned()
                        .unwrap_or_else(|| json!(relpath)),
                    sha: obj.get("sha").cloned().unwrap_or(Value::Null),
                    size: obj.get("size").cloned().unwrap_or(Value::Null),
                    truncated,
                    content,
                })
            }
            _ => Err("unexpected JSON shape from GitHub contents API".to_owned()),
        }
    }

    async fn handle_repo_read(&self, raw: Value) -> Result<Value, GitHubToolError> {
        let args: GhRepoReadArgs = parse_gh_args(raw)?;
        let owner = self.resolve_owner(args.owner.as_deref())?;
        let repo = validate_repo_name(&args.repo)?;
        if !(1024..=262_144).contains(&args.max_bytes) {
            return Err(GitHubToolError::InvalidParams(format!(
                "parameter 'max_bytes' ({}) must be in 1024..=262144",
                args.max_bytes
            )));
        }

        let validated_ref = match args.ref_name.as_deref().map(str::trim) {
            Some(r) if !r.is_empty() => Some(validate_git_ref_or_branch(r, "ref_name")?),
            _ => None,
        };

        if let Some(raw_paths) = args.paths {
            if !args.path.trim().is_empty() {
                return Err(GitHubToolError::InvalidParams(
                    "cannot specify both 'path' and 'paths'".into(),
                ));
            }
            if raw_paths.is_empty() || raw_paths.len() > MAX_BATCH_REPO_READ_PATHS {
                return Err(GitHubToolError::InvalidParams(format!(
                    "parameter 'paths' length ({}) must be in 1..={MAX_BATCH_REPO_READ_PATHS}",
                    raw_paths.len()
                )));
            }
            let mut validated_paths = Vec::with_capacity(raw_paths.len());
            for p in &raw_paths {
                validated_paths.push(validate_repo_relpath(p, false, "paths[]")?);
            }

            let mut remaining_budget = args.max_bytes;
            let mut total_bytes: usize = 0;
            let mut any_truncated = false;
            let mut files: Vec<Value> = Vec::with_capacity(validated_paths.len());

            for relpath in validated_paths {
                if remaining_budget == 0 {
                    any_truncated = true;
                    files.push(json!({
                        "path": relpath,
                        "ok": true,
                        "truncated": true,
                        "omitted_due_to_budget": true,
                        "content": "",
                    }));
                    continue;
                }

                match self
                    .fetch_single_repo_file_for_batch(
                        &owner,
                        &repo,
                        &relpath,
                        validated_ref.as_deref(),
                        remaining_budget,
                    )
                    .await
                {
                    Ok(file_read) => {
                        let content_len = file_read.content.len();
                        total_bytes = total_bytes.saturating_add(content_len);
                        if file_read.truncated {
                            any_truncated = true;
                            remaining_budget = 0;
                        } else {
                            remaining_budget = remaining_budget.saturating_sub(content_len);
                        }
                        files.push(json!({
                            "path": file_read.path,
                            "ok": true,
                            "sha": file_read.sha,
                            "size": file_read.size,
                            "truncated": file_read.truncated,
                            "content": file_read.content,
                        }));
                    }
                    Err(err_msg) => {
                        files.push(json!({
                            "path": relpath,
                            "ok": false,
                            "error": err_msg,
                        }));
                    }
                }
            }

            return Ok(json!({
                "kind": "batch",
                "ref_name": validated_ref,
                "max_bytes": args.max_bytes,
                "total_bytes": total_bytes,
                "truncated": any_truncated,
                "files": files,
            }));
        }

        let relpath = validate_repo_relpath(&args.path, true, "path")?;

        let mut endpoint = if relpath.is_empty() {
            format!("repos/{owner}/{repo}/contents")
        } else {
            format!(
                "repos/{owner}/{repo}/contents/{}",
                encode_path_segments(&relpath)
            )
        };
        if let Some(ref ref_name) = validated_ref {
            endpoint.push_str("?ref=");
            endpoint.push_str(&encode_query_component(ref_name));
        }

        let cmd_args = vec![
            "api".to_owned(),
            endpoint,
            "--method".to_owned(),
            "GET".to_owned(),
        ];

        let resp = self
            .run_gh_json(&cmd_args, None)
            .await
            .map_err(GitHubToolError::Domain)?;

        match resp {
            Value::Array(items) => {
                let entries: Vec<Value> = items
                    .into_iter()
                    .map(|item| {
                        json!({
                            "name": item.get("name").cloned().unwrap_or(Value::Null),
                            "path": item.get("path").cloned().unwrap_or(Value::Null),
                            "kind": item.get("type").cloned().unwrap_or(Value::Null),
                            "size": item.get("size").cloned().unwrap_or(Value::Null),
                            "sha": item.get("sha").cloned().unwrap_or(Value::Null),
                        })
                    })
                    .collect();
                Ok(json!({
                    "path": relpath,
                    "kind": "dir",
                    "entries": entries,
                }))
            }
            Value::Object(obj) => {
                let item_type = obj.get("type").and_then(Value::as_str).unwrap_or("");
                if item_type != "file" {
                    return Err(GitHubToolError::Domain(SplitFlowError::ContractViolation(
                        format!("unsupported GitHub content type '{item_type}' for path '{relpath}'"),
                    )));
                }
                let encoded = obj
                    .get("content")
                    .and_then(Value::as_str)
                    .ok_or_else(|| {
                        GitHubToolError::Domain(SplitFlowError::ContractViolation(
                            "GitHub file response missing 'content' field".into(),
                        ))
                    })?;
                let compact_b64: String = encoded
                    .chars()
                    .filter(|c| !c.is_ascii_whitespace())
                    .collect();
                let decoded_bytes = BASE64_STANDARD.decode(&compact_b64).map_err(|err| {
                    GitHubToolError::Domain(SplitFlowError::ContractViolation(format!(
                        "failed to base64-decode GitHub file content: {err}"
                    )))
                })?;
                let text = String::from_utf8(decoded_bytes).map_err(|_| {
                    GitHubToolError::Domain(SplitFlowError::ContractViolation(format!(
                        "file '{relpath}' is binary or not valid UTF-8 text"
                    )))
                })?;
                let (content, truncated) = truncate_utf8_bytes(&text, args.max_bytes);
                Ok(json!({
                    "path": obj.get("path").cloned().unwrap_or_else(|| json!(relpath)),
                    "sha": obj.get("sha").cloned().unwrap_or(Value::Null),
                    "size": obj.get("size").cloned().unwrap_or(Value::Null),
                    "truncated": truncated,
                    "content": content,
                }))
            }
            _ => Err(GitHubToolError::Domain(SplitFlowError::ContractViolation(
                "unexpected JSON shape from GitHub contents API".into(),
            ))),
        }
    }

    async fn handle_branch_push(&self, raw: Value) -> Result<Value, GitHubToolError> {
        let args: GhBranchPushArgs = parse_gh_args(raw)?;
        let owner = self.resolve_owner(args.owner.as_deref())?;
        let repo = validate_repo_name(&args.repo)?;
        let branch = validate_git_ref_or_branch(&args.branch, "branch")?;
        let base_branch = validate_git_ref_or_branch(&args.base_branch, "base_branch")?;
        if args.message.trim().is_empty() {
            return Err(GitHubToolError::InvalidParams(
                "parameter 'message' must not be blank".into(),
            ));
        }
        if args.files.is_empty() {
            return Err(GitHubToolError::InvalidParams(
                "parameter 'files' must contain at least one file".into(),
            ));
        }

        let mut validated_files = Vec::with_capacity(args.files.len());
        for file in args.files {
            let clean_path = validate_repo_relpath(&file.path, false, "files[].path")?;
            validated_files.push((clean_path, file.content));
        }

        // Step 1: Resolve target ref or fall back to base_branch when create_branch=true.
        let target_ref_endpoint = format!(
            "repos/{owner}/{repo}/git/ref/heads/{}",
            encode_path_segments(&branch)
        );
        let target_ref_args = vec![
            "api".to_owned(),
            target_ref_endpoint,
            "--method".to_owned(),
            "GET".to_owned(),
        ];
        let target_ref_out = self
            .run_gh_raw(&target_ref_args, None)
            .await
            .map_err(GitHubToolError::Domain)?;

        let (parent_sha, branch_exists) = if target_ref_out.success {
            let parsed: Value = serde_json::from_str(&target_ref_out.stdout).map_err(|err| {
                GitHubToolError::Domain(SplitFlowError::ProcessSupervision(format!(
                    "failed to parse target ref JSON: {err}"
                )))
            })?;
            let sha = extract_ref_sha(&parsed, &branch)?;
            (sha, true)
        } else if is_not_found_output(&target_ref_out) {
            if !args.create_branch {
                return Err(GitHubToolError::Domain(SplitFlowError::Worktree(format!(
                    "branch '{branch}' does not exist on {owner}/{repo} and create_branch=false"
                ))));
            }
            let base_ref_endpoint = format!(
                "repos/{owner}/{repo}/git/ref/heads/{}",
                encode_path_segments(&base_branch)
            );
            let base_ref_args = vec![
                "api".to_owned(),
                base_ref_endpoint,
                "--method".to_owned(),
                "GET".to_owned(),
            ];
            let base_json = self
                .run_gh_json(&base_ref_args, None)
                .await
                .map_err(GitHubToolError::Domain)?;
            let sha = extract_ref_sha(&base_json, &base_branch)?;
            (sha, false)
        } else {
            return Err(GitHubToolError::Domain(SplitFlowError::ProcessSupervision(
                format!(
                    "failed to inspect branch '{branch}': {}",
                    summarize_gh_error(&target_ref_out)
                ),
            )));
        };

        validate_sha_segment(&parent_sha, "parent_sha")?;

        // Step 2: Fetch parent commit to obtain base_tree_sha.
        let parent_commit_args = vec![
            "api".to_owned(),
            format!("repos/{owner}/{repo}/git/commits/{parent_sha}"),
            "--method".to_owned(),
            "GET".to_owned(),
        ];
        let parent_commit_json = self
            .run_gh_json(&parent_commit_args, None)
            .await
            .map_err(GitHubToolError::Domain)?;
        let base_tree_sha = parent_commit_json
            .get("tree")
            .and_then(|t| t.get("sha"))
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
            .ok_or_else(|| {
                GitHubToolError::Domain(SplitFlowError::ProcessSupervision(
                    "parent commit response missing tree.sha".into(),
                ))
            })?
            .to_owned();

        // Step 3: Create tree with inline file blob contents.
        let tree_entries: Vec<Value> = validated_files
            .iter()
            .map(|(path, content)| {
                json!({
                    "path": path,
                    "mode": "100644",
                    "type": "blob",
                    "content": content,
                })
            })
            .collect();
        let create_tree_args = vec![
            "api".to_owned(),
            format!("repos/{owner}/{repo}/git/trees"),
            "--method".to_owned(),
            "POST".to_owned(),
            "--input".to_owned(),
            "-".to_owned(),
        ];
        let tree_json = self
            .run_gh_json(
                &create_tree_args,
                Some(&json!({
                    "base_tree": base_tree_sha,
                    "tree": tree_entries,
                })),
            )
            .await
            .map_err(GitHubToolError::Domain)?;
        let new_tree_sha = tree_json
            .get("sha")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
            .ok_or_else(|| {
                GitHubToolError::Domain(SplitFlowError::ProcessSupervision(
                    "git/trees response missing sha".into(),
                ))
            })?
            .to_owned();

        // Step 4: Create commit pointing at new_tree_sha with parent_sha.
        let create_commit_args = vec![
            "api".to_owned(),
            format!("repos/{owner}/{repo}/git/commits"),
            "--method".to_owned(),
            "POST".to_owned(),
            "--input".to_owned(),
            "-".to_owned(),
        ];
        let commit_json = self
            .run_gh_json(
                &create_commit_args,
                Some(&json!({
                    "message": args.message,
                    "tree": new_tree_sha,
                    "parents": [parent_sha],
                })),
            )
            .await
            .map_err(GitHubToolError::Domain)?;
        let commit_sha = commit_json
            .get("sha")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
            .ok_or_else(|| {
                GitHubToolError::Domain(SplitFlowError::ProcessSupervision(
                    "git/commits response missing sha".into(),
                ))
            })?
            .to_owned();

        // Step 5: Update existing ref or create new branch ref.
        if branch_exists {
            let patch_ref_args = vec![
                "api".to_owned(),
                format!(
                    "repos/{owner}/{repo}/git/refs/heads/{}",
                    encode_path_segments(&branch)
                ),
                "--method".to_owned(),
                "PATCH".to_owned(),
                "--input".to_owned(),
                "-".to_owned(),
            ];
            let _ = self
                .run_gh_json(
                    &patch_ref_args,
                    Some(&json!({
                        "sha": commit_sha,
                        "force": false,
                    })),
                )
                .await
                .map_err(GitHubToolError::Domain)?;
        } else {
            let post_ref_args = vec![
                "api".to_owned(),
                format!("repos/{owner}/{repo}/git/refs"),
                "--method".to_owned(),
                "POST".to_owned(),
                "--input".to_owned(),
                "-".to_owned(),
            ];
            let _ = self
                .run_gh_json(
                    &post_ref_args,
                    Some(&json!({
                        "ref": format!("refs/heads/{branch}"),
                        "sha": commit_sha,
                    })),
                )
                .await
                .map_err(GitHubToolError::Domain)?;
        }

        Ok(json!({
            "branch": branch,
            "commit_sha": commit_sha,
            "created_branch": !branch_exists,
            "file_count": validated_files.len(),
        }))
    }

    async fn handle_pr_create(&self, raw: Value) -> Result<Value, GitHubToolError> {
        let args: GhPrCreateArgs = parse_gh_args(raw)?;
        let owner = self.resolve_owner(args.owner.as_deref())?;
        let repo = validate_repo_name(&args.repo)?;
        if args.title.trim().is_empty() {
            return Err(GitHubToolError::InvalidParams(
                "parameter 'title' must not be blank".into(),
            ));
        }
        let head = validate_git_ref_or_branch(&args.head, "head")?;
        let base = validate_git_ref_or_branch(&args.base, "base")?;

        let cmd_args = vec![
            "api".to_owned(),
            format!("repos/{owner}/{repo}/pulls"),
            "--method".to_owned(),
            "POST".to_owned(),
            "--input".to_owned(),
            "-".to_owned(),
        ];

        let resp = self
            .run_gh_json(
                &cmd_args,
                Some(&json!({
                    "title": args.title,
                    "head": head,
                    "base": base,
                    "body": args.body,
                    "draft": args.draft,
                })),
            )
            .await
            .map_err(GitHubToolError::Domain)?;

        Ok(json!({
            "number": resp.get("number").cloned().unwrap_or(Value::Null),
            "html_url": resp.get("html_url").cloned().unwrap_or(Value::Null),
            "state": resp.get("state").cloned().unwrap_or(Value::Null),
            "head_sha": resp
                .get("head")
                .and_then(|h| h.get("sha"))
                .cloned()
                .unwrap_or(Value::Null),
        }))
    }

    async fn handle_pr_read(&self, raw: Value) -> Result<Value, GitHubToolError> {
        let args: GhPrReadArgs = parse_gh_args(raw)?;
        let owner = self.resolve_owner(args.owner.as_deref())?;
        let repo = validate_repo_name(&args.repo)?;
        require_positive_number(args.pull_number, "pull_number")?;
        if !(1024..=262_144).contains(&args.max_diff_bytes) {
            return Err(GitHubToolError::InvalidParams(format!(
                "parameter 'max_diff_bytes' ({}) must be in 1024..=262144",
                args.max_diff_bytes
            )));
        }

        let pr_args = vec![
            "api".to_owned(),
            format!("repos/{owner}/{repo}/pulls/{}", args.pull_number),
            "--method".to_owned(),
            "GET".to_owned(),
        ];
        let pr = self
            .run_gh_json(&pr_args, None)
            .await
            .map_err(GitHubToolError::Domain)?;

        let mut out = Map::new();
        out.insert(
            "number".to_owned(),
            pr.get("number").cloned().unwrap_or(Value::Null),
        );
        out.insert(
            "title".to_owned(),
            pr.get("title").cloned().unwrap_or(Value::Null),
        );
        out.insert(
            "state".to_owned(),
            pr.get("state").cloned().unwrap_or(Value::Null),
        );
        out.insert(
            "merged".to_owned(),
            pr.get("merged").cloned().unwrap_or(Value::Null),
        );
        out.insert(
            "mergeable".to_owned(),
            pr.get("mergeable").cloned().unwrap_or(Value::Null),
        );
        out.insert(
            "mergeable_state".to_owned(),
            pr.get("mergeable_state").cloned().unwrap_or(Value::Null),
        );
        out.insert(
            "head_ref".to_owned(),
            pr.get("head")
                .and_then(|h| h.get("ref"))
                .cloned()
                .unwrap_or(Value::Null),
        );
        out.insert(
            "head_sha".to_owned(),
            pr.get("head")
                .and_then(|h| h.get("sha"))
                .cloned()
                .unwrap_or(Value::Null),
        );
        out.insert(
            "base_ref".to_owned(),
            pr.get("base")
                .and_then(|b| b.get("ref"))
                .cloned()
                .unwrap_or(Value::Null),
        );
        out.insert(
            "additions".to_owned(),
            pr.get("additions").cloned().unwrap_or(Value::Null),
        );
        out.insert(
            "deletions".to_owned(),
            pr.get("deletions").cloned().unwrap_or(Value::Null),
        );
        out.insert(
            "changed_files".to_owned(),
            pr.get("changed_files").cloned().unwrap_or(Value::Null),
        );
        out.insert(
            "html_url".to_owned(),
            pr.get("html_url").cloned().unwrap_or(Value::Null),
        );
        out.insert(
            "body".to_owned(),
            pr.get("body").cloned().unwrap_or(Value::Null),
        );

        if args.include_reviews {
            let (reviews, review_comments) = self
                .fetch_pr_reviews_and_comments(&owner, &repo, args.pull_number)
                .await?;
            out.insert("reviews".to_owned(), Value::Array(reviews));
            out.insert("review_comments".to_owned(), Value::Array(review_comments));
        }

        if args.include_diff {
            let diff_args = vec![
                "pr".to_owned(),
                "diff".to_owned(),
                args.pull_number.to_string(),
                "-R".to_owned(),
                format!("{owner}/{repo}"),
            ];
            let diff_out = self
                .run_gh_raw(&diff_args, None)
                .await
                .map_err(GitHubToolError::Domain)?;
            if !diff_out.success {
                return Err(GitHubToolError::Domain(SplitFlowError::ProcessSupervision(
                    format!(
                        "gh pr diff failed with code {:?}: {}",
                        diff_out.exit_code,
                        summarize_gh_error(&diff_out)
                    ),
                )));
            }
            let (diff, diff_truncated) = truncate_utf8_bytes(&diff_out.stdout, args.max_diff_bytes);
            out.insert("diff".to_owned(), json!(diff));
            out.insert("diff_truncated".to_owned(), json!(diff_truncated));
        }

        Ok(Value::Object(out))
    }

    async fn handle_pr_merge(&self, raw: Value) -> Result<Value, GitHubToolError> {
        let args: GhPrMergeArgs = parse_gh_args(raw)?;
        let owner = self.resolve_owner(args.owner.as_deref())?;
        let repo = validate_repo_name(&args.repo)?;
        require_positive_number(args.pull_number, "pull_number")?;
        if let Some(issue_num) = args.issue_number {
            require_positive_number(issue_num, "issue_number")?;
        }
        if args.close_issue && args.issue_number.is_none() {
            return Err(GitHubToolError::InvalidParams(
                "parameter 'close_issue=true' requires 'issue_number'".into(),
            ));
        }
        if !matches!(args.merge_method.as_str(), "squash" | "merge" | "rebase") {
            return Err(GitHubToolError::InvalidParams(format!(
                "parameter 'merge_method' must be one of: squash, merge, rebase; got '{}'",
                args.merge_method
            )));
        }

        let mut payload = Map::new();
        payload.insert("merge_method".to_owned(), json!(args.merge_method));
        if let Some(title) = args.commit_title {
            payload.insert("commit_title".to_owned(), json!(title));
        }
        if let Some(message) = args.commit_message {
            payload.insert("commit_message".to_owned(), json!(message));
        }
        if let Some(sha) = args.expected_head_sha {
            let trimmed = sha.trim();
            if trimmed.is_empty() || trimmed.chars().any(char::is_control) {
                return Err(GitHubToolError::InvalidParams(
                    "parameter 'expected_head_sha' must be non-blank without control characters"
                        .into(),
                ));
            }
            payload.insert("sha".to_owned(), json!(trimmed));
        }

        // Pre-merge inspection captures pr_head_sha, pr_head_ref, and same-repo ownership
        // before merge/branch deletion (tolerating minimal stubs without a GET mock).
        let pr_args = vec![
            "api".to_owned(),
            format!("repos/{owner}/{repo}/pulls/{}", args.pull_number),
            "--method".to_owned(),
            "GET".to_owned(),
        ];
        let pre_merge_pr_info = self.run_gh_json(&pr_args, None).await.ok();
        let expected_full_name = format!("{owner}/{repo}");
        let pr_head_sha = pre_merge_pr_info
            .as_ref()
            .and_then(|pr| pr.get("head"))
            .and_then(|h| h.get("sha"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);
        let pr_head_ref = pre_merge_pr_info
            .as_ref()
            .and_then(|pr| pr.get("head"))
            .and_then(|h| h.get("ref"))
            .and_then(Value::as_str)
            .map(ToOwned::to_owned);
        let is_same_repo = pre_merge_pr_info
            .as_ref()
            .and_then(|pr| pr.get("head"))
            .and_then(|h| h.get("repo"))
            .and_then(|r| r.get("full_name"))
            .and_then(Value::as_str)
            .map(|name| name.eq_ignore_ascii_case(&expected_full_name))
            .unwrap_or(false);

        let effective_delete_branch = args
            .delete_branch
            .unwrap_or(self.config.auto_cleanup_on_merge);

        let merge_args = vec![
            "api".to_owned(),
            format!("repos/{owner}/{repo}/pulls/{}/merge", args.pull_number),
            "--method".to_owned(),
            "PUT".to_owned(),
            "--input".to_owned(),
            "-".to_owned(),
        ];
        let merge_resp = self
            .run_gh_json(&merge_args, Some(&Value::Object(payload)))
            .await
            .map_err(GitHubToolError::Domain)?;

        let merged = merge_resp
            .get("merged")
            .and_then(Value::as_bool)
            .unwrap_or(false);

        if merged && effective_delete_branch && is_same_repo {
            if let Some(ref head_ref) = pr_head_ref {
                if head_ref != "main" && head_ref != "master" {
                    if let Ok(valid_ref) = validate_git_ref_or_branch(head_ref, "head_ref") {
                        let del_args = vec![
                            "api".to_owned(),
                            format!(
                                "repos/{owner}/{repo}/git/refs/heads/{}",
                                encode_path_segments(&valid_ref)
                            ),
                            "--method".to_owned(),
                            "DELETE".to_owned(),
                        ];
                        // Best-effort cleanup: ignore 404/422 if already auto-deleted by GitHub.
                        let _ = self.run_gh_raw(&del_args, None).await;
                    }
                }
            }
        }

        let mut issue_closed: Option<bool> = None;
        let mut issue_close_error: Option<String> = None;
        if merged && args.close_issue {
            if let Some(issue_num) = args.issue_number {
                let close_args = vec![
                    "api".to_owned(),
                    format!("repos/{owner}/{repo}/issues/{issue_num}"),
                    "--method".to_owned(),
                    "PATCH".to_owned(),
                    "--input".to_owned(),
                    "-".to_owned(),
                ];
                let close_payload = json!({
                    "state": "closed",
                    "state_reason": "completed",
                });
                match self.run_gh_json(&close_args, Some(&close_payload)).await {
                    Ok(_) => {
                        issue_closed = Some(true);
                    }
                    Err(err) => {
                        issue_closed = Some(false);
                        issue_close_error = Some(err.to_string());
                    }
                }
            }
        }

        let mut out = Map::new();
        out.insert("merged".to_owned(), json!(merged));
        out.insert(
            "sha".to_owned(),
            merge_resp.get("sha").cloned().unwrap_or(Value::Null),
        );
        out.insert(
            "message".to_owned(),
            merge_resp.get("message").cloned().unwrap_or(Value::Null),
        );
        out.insert("pull_number".to_owned(), json!(args.pull_number));
        if let Some(head_sha) = pr_head_sha {
            out.insert("pr_head_sha".to_owned(), json!(head_sha));
        }
        if let Some(issue_num) = args.issue_number {
            out.insert("issue_number".to_owned(), json!(issue_num));
        }
        if let Some(closed) = issue_closed {
            out.insert("issue_closed".to_owned(), json!(closed));
        }
        if let Some(err_msg) = issue_close_error {
            out.insert("issue_close_error".to_owned(), json!(err_msg));
        }

        Ok(Value::Object(out))
    }
    async fn fetch_pr_reviews_and_comments(
        &self,
        owner: &str,
        repo: &str,
        pull_number: u64,
    ) -> Result<(Vec<Value>, Vec<Value>), GitHubToolError> {
        let Some(pair) = self
            .fetch_pr_reviews_and_comments_with_deadline(owner, repo, pull_number, None)
            .await?
        else {
            unreachable!("unbounded PR review fetch cannot expire a wait deadline")
        };
        Ok(pair)
    }

    async fn fetch_pr_reviews_and_comments_with_deadline(
        &self,
        owner: &str,
        repo: &str,
        pull_number: u64,
        deadline: Option<tokio::time::Instant>,
    ) -> Result<Option<(Vec<Value>, Vec<Value>)>, GitHubToolError> {
        let reviews_args = vec![
            "api".to_owned(),
            format!("repos/{owner}/{repo}/pulls/{pull_number}/reviews"),
            "--method".to_owned(),
            "GET".to_owned(),
            "--paginate".to_owned(),
            "--slurp".to_owned(),
        ];
        let Some(reviews_raw) = self
            .run_gh_json_for_wait_poll(&reviews_args, deadline)
            .await?
        else {
            return Ok(None);
        };
        let reviews: Vec<Value> = flatten_paginated_json_array(reviews_raw)
            .into_iter()
            .map(|r| {
                json!({
                    "id": r.get("id").cloned().unwrap_or(Value::Null),
                    "user": r.get("user").and_then(|u| u.get("login")).cloned().unwrap_or(Value::Null),
                    "state": r.get("state").cloned().unwrap_or(Value::Null),
                    "body": r.get("body").cloned().unwrap_or(Value::Null),
                    "submitted_at": r.get("submitted_at").cloned().unwrap_or(Value::Null),
                })
            })
            .collect();

        let comments_args = vec![
            "api".to_owned(),
            format!("repos/{owner}/{repo}/pulls/{pull_number}/comments"),
            "--method".to_owned(),
            "GET".to_owned(),
            "--paginate".to_owned(),
            "--slurp".to_owned(),
        ];
        let Some(comments_raw) = self
            .run_gh_json_for_wait_poll(&comments_args, deadline)
            .await?
        else {
            return Ok(None);
        };
        let review_comments: Vec<Value> = flatten_paginated_json_array(comments_raw)
            .into_iter()
            .map(|c| {
                json!({
                    "id": c.get("id").cloned().unwrap_or(Value::Null),
                    "user": c.get("user").and_then(|u| u.get("login")).cloned().unwrap_or(Value::Null),
                    "path": c.get("path").cloned().unwrap_or(Value::Null),
                    "line": c.get("line").cloned().unwrap_or(Value::Null),
                    "body": c.get("body").cloned().unwrap_or(Value::Null),
                    "created_at": c.get("created_at").cloned().unwrap_or(Value::Null),
                })
            })
            .collect();

        Ok(Some((reviews, review_comments)))
    }

    async fn handle_pr_wait_review(
        &self,
        raw: Value,
        progress: Option<GhProgressCallback>,
    ) -> Result<Value, GitHubToolError> {
        let args: GhPrWaitReviewArgs = parse_gh_args(raw)?;
        let owner = self.resolve_owner(args.owner.as_deref())?;
        let repo = validate_repo_name(&args.repo)?;
        require_positive_number(args.pull_number, "pull_number")?;
        if args.wait_seconds > MAX_PR_WAIT_SECONDS {
            return Err(GitHubToolError::InvalidParams(format!(
                "parameter 'wait_seconds' ({}) exceeds maximum {MAX_PR_WAIT_SECONDS}",
                args.wait_seconds
            )));
        }
        if !(1..=MAX_PR_POLL_INTERVAL_SECONDS).contains(&args.poll_interval_seconds) {
            return Err(GitHubToolError::InvalidParams(format!(
                "parameter 'poll_interval_seconds' ({}) must be in 1..={MAX_PR_POLL_INTERVAL_SECONDS}",
                args.poll_interval_seconds
            )));
        }

        let reviewer_filter = match args.reviewer.as_deref() {
            Some(raw_rev) => {
                if raw_rev.chars().any(char::is_control) {
                    return Err(GitHubToolError::InvalidParams(
                        "parameter 'reviewer' must not contain control characters".into(),
                    ));
                }
                let trimmed = raw_rev.trim();
                if trimmed.is_empty() {
                    None
                } else {
                    Some(trimmed.to_owned())
                }
            }
            None => None,
        };

        let since_timestamp = match args.since_timestamp.as_deref() {
            Some(raw_ts) => {
                if raw_ts.chars().any(char::is_control) {
                    return Err(GitHubToolError::InvalidParams(
                        "parameter 'since_timestamp' must not contain control characters".into(),
                    ));
                }
                let trimmed = raw_ts.trim();
                if trimmed.is_empty() {
                    None
                } else {
                    Some(trimmed.to_owned())
                }
            }
            None => None,
        };

        let effective_wait_seconds = args
            .wait_seconds
            .min(self.config.mcp_max_inline_wait_seconds);
        let clamped_to =
            (args.wait_seconds > effective_wait_seconds).then_some(effective_wait_seconds);

        let started = tokio::time::Instant::now();
        let deadline = started + Duration::from_secs(effective_wait_seconds);
        let poll_interval = Duration::from_secs(args.poll_interval_seconds);
        let heartbeat_chunk = Duration::from_secs(PR_WAIT_HEARTBEAT_INTERVAL_SECS);
        let total_wait = Some(effective_wait_seconds as f64);
        let mut polls_executed: u64 = 0;
        let mut last_fetched: Option<PrWaitFetchedState> = None;

        loop {
            let poll_deadline = if last_fetched.is_some() {
                if tokio::time::Instant::now() >= deadline {
                    return Ok(last_fetched
                        .take()
                        .expect("last_fetched checked above")
                        .into_timed_out_response(
                        args.pull_number,
                        started,
                        effective_wait_seconds,
                        clamped_to,
                    ));
                }
                Some(deadline)
            } else {
                None
            };

            let pr_args = vec![
                "api".to_owned(),
                format!("repos/{owner}/{repo}/pulls/{}", args.pull_number),
                "--method".to_owned(),
                "GET".to_owned(),
            ];
            let Some(pr) = self
                .run_gh_json_for_wait_poll(&pr_args, poll_deadline)
                .await?
            else {
                return Ok(last_fetched
                    .take()
                    .expect("budget expiry only occurs on subsequent polls")
                    .into_timed_out_response(
                        args.pull_number,
                        started,
                        effective_wait_seconds,
                        clamped_to,
                    ));
            };

            let Some((reviews, review_comments)) = self
                .fetch_pr_reviews_and_comments_with_deadline(
                    &owner,
                    &repo,
                    args.pull_number,
                    poll_deadline,
                )
                .await?
            else {
                return Ok(last_fetched
                    .take()
                    .expect("budget expiry only occurs on subsequent polls")
                    .into_timed_out_response(
                        args.pull_number,
                        started,
                        effective_wait_seconds,
                        clamped_to,
                    ));
            };

            polls_executed += 1;

            let matched_reviews: Vec<Value> = reviews
                .iter()
                .filter(|r| {
                    if let Some(ref filter) = reviewer_filter {
                        let Some(login) = r.get("user").and_then(Value::as_str) else {
                            return false;
                        };
                        if !reviewer_matches(login, filter) {
                            return false;
                        }
                    }
                    if let Some(min_id) = args.since_review_id {
                        r.get("id")
                            .and_then(Value::as_u64)
                            .is_some_and(|id| id > min_id)
                    } else if let Some(ref ts) = since_timestamp {
                        r.get("submitted_at")
                            .and_then(Value::as_str)
                            .is_some_and(|s| is_timestamp_after(s, ts))
                    } else {
                        true
                    }
                })
                .cloned()
                .collect();

            let matched_review_comments: Vec<Value> = review_comments
                .iter()
                .filter(|c| {
                    if let Some(ref filter) = reviewer_filter {
                        let Some(login) = c.get("user").and_then(Value::as_str) else {
                            return false;
                        };
                        if !reviewer_matches(login, filter) {
                            return false;
                        }
                    }
                    if let Some(min_id) = args.since_comment_id {
                        c.get("id")
                            .and_then(Value::as_u64)
                            .is_some_and(|id| id > min_id)
                    } else if let Some(ref ts) = since_timestamp {
                        c.get("created_at")
                            .and_then(Value::as_str)
                            .is_some_and(|s| is_timestamp_after(s, ts))
                    } else {
                        true
                    }
                })
                .cloned()
                .collect();

            let pr_state = pr.get("state").and_then(Value::as_str).unwrap_or("");
            let pr_merged = pr.get("merged").and_then(Value::as_bool).unwrap_or(false);
            let is_matched = !matched_reviews.is_empty() || !matched_review_comments.is_empty();
            let is_pr_closed = !is_matched && (pr_state != "open" || pr_merged);
            let is_timed_out = !is_matched
                && !is_pr_closed
                && (effective_wait_seconds == 0 || tokio::time::Instant::now() >= deadline);

            if is_matched || is_pr_closed || is_timed_out {
                return Ok(build_pr_wait_review_response(
                    args.pull_number,
                    &pr,
                    reviews,
                    review_comments,
                    matched_reviews,
                    matched_review_comments,
                    is_matched,
                    is_pr_closed,
                    is_timed_out,
                    polls_executed,
                    started,
                    effective_wait_seconds,
                    clamped_to,
                ));
            }

            last_fetched = Some(PrWaitFetchedState {
                pr,
                reviews,
                review_comments,
                matched_reviews,
                matched_review_comments,
                polls_executed,
            });

            let now = tokio::time::Instant::now();
            let remaining_total = deadline.saturating_duration_since(now);
            let mut remaining_sleep = std::cmp::min(poll_interval, remaining_total);

            if let Some(ref cb) = progress {
                let elapsed_secs = started.elapsed().as_secs_f64();
                cb(
                    elapsed_secs,
                    total_wait,
                    format!(
                        "gh_pr_wait_review {owner}/{repo}#{} poll #{polls_executed} waiting ({:.0}s elapsed)",
                        args.pull_number, elapsed_secs
                    ),
                )
                .await;
            }

            while !remaining_sleep.is_zero() {
                let remaining_until_deadline =
                    deadline.saturating_duration_since(tokio::time::Instant::now());
                if remaining_until_deadline.is_zero() {
                    break;
                }
                let chunk = std::cmp::min(
                    std::cmp::min(remaining_sleep, remaining_until_deadline),
                    heartbeat_chunk,
                );
                tokio::time::sleep(chunk).await;
                remaining_sleep = remaining_sleep.saturating_sub(chunk);
                if !remaining_sleep.is_zero() && tokio::time::Instant::now() < deadline {
                    if let Some(ref cb) = progress {
                        let elapsed_secs = started.elapsed().as_secs_f64();
                        cb(
                            elapsed_secs,
                            total_wait,
                            format!(
                                "gh_pr_wait_review {owner}/{repo}#{} poll #{polls_executed} waiting ({:.0}s elapsed)",
                                args.pull_number, elapsed_secs
                            ),
                        )
                        .await;
                    }
                }
            }

            if tokio::time::Instant::now() >= deadline {
                return Ok(last_fetched
                    .take()
                    .expect("last_fetched saved before sleeping")
                    .into_timed_out_response(
                        args.pull_number,
                        started,
                        effective_wait_seconds,
                        clamped_to,
                    ));
            }
        }
    }
}

#[async_trait]
impl GitHubControlPlaneAdapter for GhCliControlPlane {
    async fn execute_gh_tool(&self, tool_name: &str, args: Value) -> Result<Value, GitHubToolError> {
        self.execute_gh_tool_with_progress(tool_name, args, None)
            .await
    }

    async fn execute_gh_tool_with_progress(
        &self,
        tool_name: &str,
        args: Value,
        progress: Option<GhProgressCallback>,
    ) -> Result<Value, GitHubToolError> {
        match tool_name {
            "gh_issue_list" => self.handle_issue_list(args).await,
            "gh_issue_read" => self.handle_issue_read(args).await,
            "gh_issue_write" => self.handle_issue_write(args).await,
            "gh_issue_comment" => self.handle_issue_comment(args).await,
            "gh_repo_read" => self.handle_repo_read(args).await,
            "gh_branch_push" => self.handle_branch_push(args).await,
            "gh_pr_create" => self.handle_pr_create(args).await,
            "gh_pr_read" => self.handle_pr_read(args).await,
            "gh_pr_merge" => self.handle_pr_merge(args).await,
            "gh_pr_wait_review" => self.handle_pr_wait_review(args, progress).await,
            unknown => Err(GitHubToolError::InvalidParams(format!(
                "unknown GitHub MCP tool '{unknown}'"
            ))),
        }
    }
}

struct BatchFileRead {
    path: Value,
    sha: Value,
    size: Value,
    truncated: bool,
    content: String,
}

fn reviewer_matches(login: &str, filter: &str) -> bool {
    let login_lower = login.to_ascii_lowercase();
    let filter_lower = filter.to_ascii_lowercase();
    if login_lower == filter_lower {
        return true;
    }
    if let Some(stripped) = login_lower.strip_suffix("[bot]") {
        if stripped == filter_lower {
            return true;
        }
    }
    if let Some(stripped_filter) = filter_lower.strip_suffix("[bot]") {
        if login_lower == stripped_filter {
            return true;
        }
    }
    false
}

fn is_timestamp_after(candidate: &str, cursor: &str) -> bool {
    match (
        DateTime::parse_from_rfc3339(candidate),
        DateTime::parse_from_rfc3339(cursor),
    ) {
        (Ok(c_dt), Ok(cur_dt)) => c_dt > cur_dt,
        _ => candidate > cursor,
    }
}

struct PrWaitFetchedState {
    pr: Value,
    reviews: Vec<Value>,
    review_comments: Vec<Value>,
    matched_reviews: Vec<Value>,
    matched_review_comments: Vec<Value>,
    polls_executed: u64,
}

impl PrWaitFetchedState {
    fn into_timed_out_response(
        self,
        pull_number: u64,
        started: tokio::time::Instant,
        effective_wait_seconds: u64,
        clamped_to: Option<u64>,
    ) -> Value {
        build_pr_wait_review_response(
            pull_number,
            &self.pr,
            self.reviews,
            self.review_comments,
            self.matched_reviews,
            self.matched_review_comments,
            false,
            false,
            true,
            self.polls_executed,
            started,
            effective_wait_seconds,
            clamped_to,
        )
    }
}

#[allow(clippy::too_many_arguments)]
fn build_pr_wait_review_response(
    pull_number: u64,
    pr: &Value,
    reviews: Vec<Value>,
    review_comments: Vec<Value>,
    matched_reviews: Vec<Value>,
    matched_review_comments: Vec<Value>,
    is_matched: bool,
    is_pr_closed: bool,
    is_timed_out: bool,
    polls_executed: u64,
    started: tokio::time::Instant,
    effective_wait_seconds: u64,
    clamped_to: Option<u64>,
) -> Value {
    let elapsed_ms = started.elapsed().as_millis() as u64;
    let mut out = json!({
        "number": pr.get("number").cloned().unwrap_or_else(|| json!(pull_number)),
        "state": pr.get("state").cloned().unwrap_or(Value::Null),
        "merged": pr.get("merged").cloned().unwrap_or_else(|| json!(false)),
        "mergeable": pr.get("mergeable").cloned().unwrap_or(Value::Null),
        "mergeable_state": pr.get("mergeable_state").cloned().unwrap_or(Value::Null),
        "head_sha": pr
            .get("head")
            .and_then(|h| h.get("sha"))
            .cloned()
            .unwrap_or(Value::Null),
        "matched": is_matched,
        "timed_out": is_timed_out,
        "pr_closed": is_pr_closed,
        "polls_executed": polls_executed,
        "elapsed_ms": elapsed_ms,
        "effective_wait_seconds": effective_wait_seconds,
        "matched_reviews": matched_reviews,
        "matched_review_comments": matched_review_comments,
        "reviews": reviews,
        "review_comments": review_comments,
    });
    if let (Some(secs), Some(obj)) = (clamped_to, out.as_object_mut()) {
        obj.insert("wait_clamped_to_seconds".to_owned(), json!(secs));
    }
    out
}

enum GhExecError {
    TimedOut(Duration),
    Other(SplitFlowError),
}

impl GhExecError {
    fn into_splitflow_error(self) -> SplitFlowError {
        match self {
            Self::TimedOut(timeout) => SplitFlowError::ProcessSupervision(format!(
                "gh CLI command timed out after {}s",
                timeout.as_secs()
            )),
            Self::Other(err) => err,
        }
    }
}

fn parse_gh_json_output(out: &GhCommandOutput) -> Result<Value, SplitFlowError> {
    if !out.success {
        return Err(SplitFlowError::ProcessSupervision(format!(
            "gh exited with code {:?}: {}",
            out.exit_code,
            summarize_gh_error(out)
        )));
    }
    serde_json::from_str(&out.stdout).map_err(|err| {
        SplitFlowError::ProcessSupervision(format!(
            "failed to parse JSON output from gh CLI: {err}"
        ))
    })
}

struct GhCommandOutput {
    success: bool,
    exit_code: Option<i32>,
    stdout: String,
    stderr: String,
}

fn summarize_gh_error(out: &GhCommandOutput) -> String {
    let err = out.stderr.trim();
    if !err.is_empty() {
        err.to_owned()
    } else {
        out.stdout.trim().to_owned()
    }
}

fn is_not_found_output(out: &GhCommandOutput) -> bool {
    let combined = format!("{}\n{}", out.stderr, out.stdout);
    combined.contains("404") || combined.contains("Not Found")
}

/// Flatten `gh api --paginate --slurp` output (`[[page1...], [page2...]]`) into a single
/// `Vec<Value>`, while also accepting an already-flat JSON array of items directly.
fn flatten_paginated_json_array(val: Value) -> Vec<Value> {
    let Value::Array(items) = val else {
        return Vec::new();
    };
    if items.iter().all(Value::is_array) {
        let mut flattened = Vec::new();
        for page in items {
            if let Value::Array(page_items) = page {
                flattened.extend(page_items);
            }
        }
        flattened
    } else {
        items
    }
}

// ---------------------------------------------------------------------------
// Argument Structs
// ---------------------------------------------------------------------------

fn default_issue_state() -> String {
    "open".to_owned()
}

fn default_issue_limit() -> usize {
    20
}

fn default_true() -> bool {
    true
}

fn default_repo_read_max_bytes() -> usize {
    131_072
}

fn default_main_branch() -> String {
    "main".to_owned()
}

fn default_pr_diff_max_bytes() -> usize {
    65_536
}

fn default_merge_method() -> String {
    "squash".to_owned()
}

fn default_pr_wait_seconds() -> u64 {
    DEFAULT_PR_WAIT_SECONDS
}

fn default_pr_poll_interval_seconds() -> u64 {
    DEFAULT_PR_POLL_INTERVAL_SECONDS
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct GhIssueListArgs {
    repo: String,
    owner: Option<String>,
    #[serde(default = "default_issue_state")]
    state: String,
    search: Option<String>,
    #[serde(default = "default_issue_limit")]
    limit: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct GhIssueReadArgs {
    repo: String,
    issue_number: u64,
    owner: Option<String>,
    #[serde(default = "default_true")]
    include_comments: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct GhIssueWriteArgs {
    repo: String,
    action: String,
    owner: Option<String>,
    issue_number: Option<u64>,
    title: Option<String>,
    body: Option<String>,
    state: Option<String>,
    state_reason: Option<String>,
    labels: Option<Vec<String>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct GhIssueCommentArgs {
    repo: String,
    issue_number: u64,
    body: String,
    owner: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct GhRepoReadArgs {
    repo: String,
    #[serde(default)]
    path: String,
    #[serde(default)]
    paths: Option<Vec<String>>,
    ref_name: Option<String>,
    owner: Option<String>,
    #[serde(default = "default_repo_read_max_bytes")]
    max_bytes: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct BranchPushFile {
    path: String,
    content: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct GhBranchPushArgs {
    repo: String,
    branch: String,
    message: String,
    files: Vec<BranchPushFile>,
    #[serde(default = "default_main_branch")]
    base_branch: String,
    #[serde(default = "default_true")]
    create_branch: bool,
    owner: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct GhPrCreateArgs {
    repo: String,
    title: String,
    head: String,
    #[serde(default = "default_main_branch")]
    base: String,
    #[serde(default)]
    body: String,
    #[serde(default)]
    draft: bool,
    owner: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct GhPrReadArgs {
    repo: String,
    pull_number: u64,
    #[serde(default = "default_true")]
    include_diff: bool,
    #[serde(default = "default_true")]
    include_reviews: bool,
    #[serde(default = "default_pr_diff_max_bytes")]
    max_diff_bytes: usize,
    owner: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct GhPrMergeArgs {
    repo: String,
    pull_number: u64,
    #[serde(default = "default_merge_method")]
    merge_method: String,
    commit_title: Option<String>,
    commit_message: Option<String>,
    expected_head_sha: Option<String>,
    #[serde(default)]
    delete_branch: Option<bool>,
    #[serde(default)]
    issue_number: Option<u64>,
    #[serde(default)]
    close_issue: bool,
    #[serde(default = "default_true")]
    #[allow(dead_code)]
    sync_main: bool,
    owner: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct GhPrWaitReviewArgs {
    repo: String,
    pull_number: u64,
    owner: Option<String>,
    reviewer: Option<String>,
    since_review_id: Option<u64>,
    since_comment_id: Option<u64>,
    since_timestamp: Option<String>,
    #[serde(default = "default_pr_wait_seconds")]
    wait_seconds: u64,
    #[serde(default = "default_pr_poll_interval_seconds")]
    poll_interval_seconds: u64,
}

// ---------------------------------------------------------------------------
// Input Sanitizers & Encoding Helpers
// ---------------------------------------------------------------------------

fn parse_gh_args<T: for<'de> Deserialize<'de>>(value: Value) -> Result<T, GitHubToolError> {
    serde_json::from_value(value)
        .map_err(|err| GitHubToolError::InvalidParams(format!("invalid tool arguments: {err}")))
}

fn require_positive_number(num: u64, field: &str) -> Result<(), GitHubToolError> {
    if num == 0 {
        return Err(GitHubToolError::InvalidParams(format!(
            "parameter '{field}' must be >= 1"
        )));
    }
    Ok(())
}

/// Validate a GitHub repository name (`DD-34-4`): non-empty, <= 100 chars, `[A-Za-z0-9_.-]`,
/// must not start with `-`, and must not be `.` or `..` or contain `..`.
pub fn validate_repo_name(repo: &str) -> Result<String, GitHubToolError> {
    let trimmed = repo.trim();
    if trimmed.is_empty() || trimmed.len() > 100 {
        return Err(GitHubToolError::InvalidParams(format!(
            "parameter 'repo' ('{trimmed}') must be 1..=100 characters"
        )));
    }
    if trimmed.starts_with('-')
        || trimmed == "."
        || trimmed == ".."
        || trimmed.contains("..")
    {
        return Err(GitHubToolError::InvalidParams(format!(
            "parameter 'repo' ('{trimmed}') contains disallowed prefix or traversal sequence"
        )));
    }
    if !trimmed
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
    {
        return Err(GitHubToolError::InvalidParams(format!(
            "parameter 'repo' ('{trimmed}') must match [A-Za-z0-9_.-]"
        )));
    }
    Ok(trimmed.to_owned())
}

/// Validate a git branch or ref name (`DD-34-4`): non-empty, <= 200 chars, no leading `-`,
/// no `..`, whitespace, `\0`, `~`, `^`, `:`, `?`, `*`, `[`, `\`, or control chars.
pub fn validate_git_ref_or_branch(raw: &str, field: &str) -> Result<String, GitHubToolError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > 200 {
        return Err(GitHubToolError::InvalidParams(format!(
            "parameter '{field}' ('{trimmed}') must be 1..=200 characters"
        )));
    }
    if trimmed.starts_with('-')
        || trimmed.starts_with('/')
        || trimmed.starts_with('.')
        || trimmed.ends_with('/')
        || trimmed.ends_with('.')
        || trimmed.ends_with(".lock")
        || trimmed.contains("..")
        || trimmed.contains("//")
        || trimmed.contains("@{")
    {
        return Err(GitHubToolError::InvalidParams(format!(
            "parameter '{field}' ('{trimmed}') is not a valid git ref or branch name"
        )));
    }
    if trimmed.chars().any(|c| {
        c.is_whitespace()
            || c.is_control()
            || matches!(c, '\0' | '~' | '^' | ':' | '?' | '*' | '[' | '\\')
    }) {
        return Err(GitHubToolError::InvalidParams(format!(
            "parameter '{field}' ('{trimmed}') contains disallowed git ref characters"
        )));
    }
    Ok(trimmed.to_owned())
}

/// Validate a repository-relative path (`DD-34-4`).
///
/// When `allow_root == true` (`gh_repo_read`), `""` or `"/"` normalizes to `""`.
/// Always rejects leading `/` (except lone `"/"` when `allow_root`), `\`, `\0`, `..`, `.`,
/// and `.git` segments.
pub fn validate_repo_relpath(
    raw: &str,
    allow_root: bool,
    field: &str,
) -> Result<String, GitHubToolError> {
    let trimmed = raw.trim();
    if allow_root && (trimmed.is_empty() || trimmed == "/") {
        return Ok(String::new());
    }
    if trimmed.is_empty() {
        return Err(GitHubToolError::InvalidParams(format!(
            "parameter '{field}' must not be empty"
        )));
    }
    if trimmed.starts_with('/') || trimmed.contains('\\') || trimmed.chars().any(char::is_control) {
        return Err(GitHubToolError::InvalidParams(format!(
            "parameter '{field}' ('{trimmed}') must be a relative repository path"
        )));
    }

    let normalized = if allow_root {
        trimmed.trim_end_matches('/')
    } else {
        if trimmed.ends_with('/') {
            return Err(GitHubToolError::InvalidParams(format!(
                "parameter '{field}' ('{trimmed}') must be a file path, not a directory"
            )));
        }
        trimmed
    };

    if normalized.is_empty() {
        return Err(GitHubToolError::InvalidParams(format!(
            "parameter '{field}' must not be empty"
        )));
    }

    for seg in normalized.split('/') {
        if seg.is_empty()
            || seg == "."
            || seg == ".."
            || seg.eq_ignore_ascii_case(".git")
        {
            return Err(GitHubToolError::InvalidParams(format!(
                "parameter '{field}' ('{trimmed}') contains disallowed path segment '{seg}'"
            )));
        }
    }

    Ok(normalized.to_owned())
}

fn validate_sha_segment(sha: &str, field: &str) -> Result<(), GitHubToolError> {
    if sha.is_empty()
        || sha.len() > 100
        || sha.starts_with('-')
        || sha.contains('/')
        || sha.contains('\\')
        || sha.contains("..")
        || sha.chars().any(|c| c.is_whitespace() || c.is_control())
    {
        return Err(GitHubToolError::Domain(SplitFlowError::ProcessSupervision(
            format!("invalid {field} returned by GitHub API: '{sha}'"),
        )));
    }
    Ok(())
}

fn extract_ref_sha(parsed: &Value, ref_label: &str) -> Result<String, GitHubToolError> {
    parsed
        .get("object")
        .and_then(|o| o.get("sha"))
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .map(ToOwned::to_owned)
        .ok_or_else(|| {
            GitHubToolError::Domain(SplitFlowError::ProcessSupervision(format!(
                "GitHub ref response for '{ref_label}' missing object.sha"
            )))
        })
}

fn percent_encode_unreserved(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for byte in input.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

fn encode_path_segments(path: &str) -> String {
    path.split('/')
        .map(percent_encode_unreserved)
        .collect::<Vec<_>>()
        .join("/")
}

fn encode_query_component(value: &str) -> String {
    percent_encode_unreserved(value)
}

fn truncate_utf8_bytes(text: &str, max_bytes: usize) -> (String, bool) {
    if text.len() <= max_bytes {
        return (text.to_owned(), false);
    }
    let mut end = max_bytes;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    (text[..end].to_owned(), true)
}

// ---------------------------------------------------------------------------
// 10 Built-in Slim GitHub MCP Tool Definitions
// ---------------------------------------------------------------------------

fn schema_object(value: Value) -> Arc<JsonObject> {
    let map = value
        .as_object()
        .cloned()
        .expect("static MCP tool schema must be a JSON object");
    Arc::new(map)
}

/// Build the 10 opt-in built-in slim GitHub control-plane MCP tool definitions
/// aligned 1:1 with `contracts/mcp-tools.schema.json["optionalGithubTools"]` (`DD-34-4`, `DD-56-5`, `DD-73-01`, `DD-73-03`).
pub fn build_github_tool_definitions() -> Vec<Tool> {
    vec![
        Tool::new(
            Cow::Borrowed("gh_issue_list"),
            Cow::Borrowed("List or search repository issues with compact fields (number, title, state, labels, updatedAt, url)."),
            schema_object(json!({
                "type": "object",
                "properties": {
                    "owner": { "type": "string", "description": "Optional GitHub owner/org; defaults to configured single allowed owner." },
                    "repo": { "type": "string", "description": "GitHub repository name." },
                    "state": { "type": "string", "enum": ["open", "closed", "all"], "default": "open" },
                    "search": { "type": "string", "description": "Optional GitHub issue search query." },
                    "limit": { "type": "integer", "minimum": 1, "maximum": 50, "default": 20 }
                },
                "required": ["repo"]
            })),
        )
        .with_annotations(build_annotations("List Issues", true, false, true, false)),
        Tool::new(
            Cow::Borrowed("gh_issue_read"),
            Cow::Borrowed("Read a single GitHub issue's metadata, body, labels, and optional comments."),
            schema_object(json!({
                "type": "object",
                "properties": {
                    "owner": { "type": "string" },
                    "repo": { "type": "string" },
                    "issue_number": { "type": "integer", "minimum": 1 },
                    "include_comments": { "type": "boolean", "default": true }
                },
                "required": ["repo", "issue_number"]
            })),
        )
        .with_annotations(build_annotations("Read Issue", true, false, true, false)),
        Tool::new(
            Cow::Borrowed("gh_issue_write"),
            Cow::Borrowed("Create a new GitHub issue or update an existing issue's title, body, state, state_reason, or labels."),
            schema_object(json!({
                "type": "object",
                "properties": {
                    "owner": { "type": "string" },
                    "repo": { "type": "string" },
                    "action": { "type": "string", "enum": ["create", "update"] },
                    "issue_number": { "type": "integer", "minimum": 1 },
                    "title": { "type": "string" },
                    "body": { "type": "string" },
                    "state": { "type": "string", "enum": ["open", "closed"] },
                    "state_reason": { "type": "string", "enum": ["completed", "not_planned"] },
                    "labels": { "type": "array", "items": { "type": "string" } }
                },
                "required": ["repo", "action"]
            })),
        )
        .with_annotations(build_annotations(
            "Create or Update Issue",
            false,
            false,
            false,
            false,
        )),
        Tool::new(
            Cow::Borrowed("gh_issue_comment"),
            Cow::Borrowed("Post a comment on a GitHub issue or pull request."),
            schema_object(json!({
                "type": "object",
                "properties": {
                    "owner": { "type": "string" },
                    "repo": { "type": "string" },
                    "issue_number": { "type": "integer", "minimum": 1 },
                    "body": { "type": "string" }
                },
                "required": ["repo", "issue_number", "body"]
            })),
        )
        .with_annotations(build_annotations(
            "Post Issue Comment",
            false,
            false,
            false,
            false,
        )),
        Tool::new(
            Cow::Borrowed("gh_repo_read"),
            Cow::Borrowed("Read a repository text file (decoded UTF-8 inline), list a directory, or batch-read up to 20 files via 'paths' at an optional git ref."),
            schema_object(json!({
                "type": "object",
                "properties": {
                    "owner": { "type": "string" },
                    "repo": { "type": "string" },
                    "path": { "type": "string", "default": "" },
                    "paths": {
                        "type": "array",
                        "minItems": 1,
                        "maxItems": 20,
                        "items": { "type": "string" },
                        "description": "Optional batch list of 1..=20 repository-relative file paths (mutually exclusive with non-empty 'path') sharing cumulative max_bytes budget."
                    },
                    "ref_name": { "type": "string" },
                    "max_bytes": { "type": "integer", "minimum": 1024, "maximum": 262144, "default": 131072 }
                },
                "required": ["repo"]
            })),
        )
        .with_annotations(build_annotations(
            "Read Repository Files",
            true,
            false,
            true,
            false,
        )),
        Tool::new(
            Cow::Borrowed("gh_branch_push"),
            Cow::Borrowed("Atomically commit one or more UTF-8 files to a new or existing remote branch via the GitHub Git Data API in one call."),
            schema_object(json!({
                "type": "object",
                "properties": {
                    "owner": { "type": "string" },
                    "repo": { "type": "string" },
                    "branch": { "type": "string" },
                    "message": { "type": "string" },
                    "files": {
                        "type": "array",
                        "minItems": 1,
                        "items": {
                            "type": "object",
                            "properties": {
                                "path": { "type": "string" },
                                "content": { "type": "string" }
                            },
                            "required": ["path", "content"]
                        }
                    },
                    "base_branch": { "type": "string", "default": "main" },
                    "create_branch": { "type": "boolean", "default": true }
                },
                "required": ["repo", "branch", "message", "files"]
            })),
        )
        .with_annotations(build_annotations(
            "Commit Files to Branch",
            false,
            false,
            true,
            false,
        )),
        Tool::new(
            Cow::Borrowed("gh_pr_create"),
            Cow::Borrowed("Create a GitHub pull request."),
            schema_object(json!({
                "type": "object",
                "properties": {
                    "owner": { "type": "string" },
                    "repo": { "type": "string" },
                    "title": { "type": "string" },
                    "head": { "type": "string" },
                    "base": { "type": "string", "default": "main" },
                    "body": { "type": "string", "default": "" },
                    "draft": { "type": "boolean", "default": false }
                },
                "required": ["repo", "title", "head"]
            })),
        )
        .with_annotations(build_annotations(
            "Create Pull Request",
            false,
            false,
            false,
            false,
        )),
        Tool::new(
            Cow::Borrowed("gh_pr_read"),
            Cow::Borrowed("Inspect a pull request in one call: metadata, mergeability, reviews, review comments, and optional bounded diff."),
            schema_object(json!({
                "type": "object",
                "properties": {
                    "owner": { "type": "string" },
                    "repo": { "type": "string" },
                    "pull_number": { "type": "integer", "minimum": 1 },
                    "include_diff": { "type": "boolean", "default": true },
                    "include_reviews": { "type": "boolean", "default": true },
                    "max_diff_bytes": { "type": "integer", "minimum": 1024, "maximum": 262144, "default": 65536 }
                },
                "required": ["repo", "pull_number"]
            })),
        )
        .with_annotations(build_annotations(
            "Read Pull Request",
            true,
            false,
            true,
            false,
        )),
        Tool::new(
            Cow::Borrowed("gh_pr_merge"),
            Cow::Borrowed("Land an approved pull request into its base branch (squash default), with optional server-side local issue workspace sync and issue completion."),
            schema_object(json!({
                "type": "object",
                "properties": {
                    "owner": { "type": "string" },
                    "repo": { "type": "string" },
                    "pull_number": { "type": "integer", "minimum": 1 },
                    "merge_method": { "type": "string", "enum": ["squash", "merge", "rebase"], "default": "squash" },
                    "commit_title": { "type": "string" },
                    "commit_message": { "type": "string" },
                    "expected_head_sha": { "type": "string" },
                    "delete_branch": {
                        "type": "boolean",
                        "default": true,
                        "description": "Optional server-side head ref cleanup override (defaults to SPLITFLOW_AUTO_CLEANUP_ON_MERGE; omit for standard workflows)."
                    },
                    "issue_number": {
                        "type": "integer",
                        "minimum": 1,
                        "description": "Optional associated issue number for automatic server-side local worktree sync/reclamation upon merge."
                    },
                    "close_issue": {
                        "type": "boolean",
                        "default": false,
                        "description": "When true (requires issue_number), automatically mark the associated issue closed (completed) after merge succeeds."
                    },
                    "sync_main": {
                        "type": "boolean",
                        "default": true,
                        "description": "When issue_number is provided, fast-forward local primary branch after worktree reclamation."
                    }
                },
                "required": ["repo", "pull_number"]
            })),
        )
        .with_annotations(build_annotations(
            "Land Pull Request",
            false,
            false,
            false,
            false,
        )),
        Tool::new(
            Cow::Borrowed("gh_pr_wait_review"),
            Cow::Borrowed("Block server-side up to wait_seconds (0..=180) polling a pull request for new reviews or inline review comments with optional reviewer and cursor filters, emitting MCP progress heartbeats between polls."),
            schema_object(json!({
                "type": "object",
                "properties": {
                    "owner": { "type": "string" },
                    "repo": { "type": "string" },
                    "pull_number": { "type": "integer", "minimum": 1 },
                    "reviewer": {
                        "type": "string",
                        "description": "Optional reviewer login filter (case-insensitive exact match, tolerating optional [bot] suffix)."
                    },
                    "since_review_id": {
                        "type": "integer",
                        "minimum": 0,
                        "description": "Match reviews with id > since_review_id."
                    },
                    "since_comment_id": {
                        "type": "integer",
                        "minimum": 0,
                        "description": "Match inline review comments with id > since_comment_id."
                    },
                    "since_timestamp": {
                        "type": "string",
                        "description": "Optional ISO-8601 UTC timestamp cursor used when since_review_id / since_comment_id is omitted."
                    },
                    "wait_seconds": {
                        "type": "integer",
                        "minimum": 0,
                        "maximum": 180,
                        "default": 120,
                        "description": "Maximum server-side blocking wait duration in seconds (0..=180)."
                    },
                    "poll_interval_seconds": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": 60,
                        "default": 15,
                        "description": "Polling interval in seconds between GitHub API checks (1..=60)."
                    }
                },
                "required": ["repo", "pull_number"]
            })),
        )
        .with_annotations(build_annotations(
            "Wait for PR Review",
            true,
            false,
            true,
            false,
        )),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn flatten_paginated_json_array_flattens_slurped_pages_and_preserves_flat_arrays() {
        let slurped = json!([
            [{"id": 1}, {"id": 2}],
            [{"id": 3}]
        ]);
        let flat = flatten_paginated_json_array(slurped);
        assert_eq!(flat, vec![json!({"id": 1}), json!({"id": 2}), json!({"id": 3})]);

        let single_empty_page = json!([[]]);
        assert!(flatten_paginated_json_array(single_empty_page).is_empty());

        let already_flat = json!([{"id": 10}, {"id": 11}]);
        assert_eq!(
            flatten_paginated_json_array(already_flat),
            vec![json!({"id": 10}), json!({"id": 11})]
        );

        assert!(flatten_paginated_json_array(json!([])).is_empty());
        assert!(flatten_paginated_json_array(json!({"unexpected": true})).is_empty());
    }
}
