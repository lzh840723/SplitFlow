use std::borrow::Cow;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use rmcp::model::{JsonObject, Tool};
use serde::Deserialize;
use serde_json::{json, Value};
use splitflow_core::SplitFlowError;
use tokio::process::Command;

use crate::config::DaemonConfig;
use crate::tools::build_annotations;

/// Exact list of the 3 built-in LiveKit ops MCP tool names (`DD-45-3`, `DD-73-02`).
pub const LIVEKIT_TOOL_NAMES: [&str; 3] = [
    "livekit_project_list",
    "livekit_room_list",
    "livekit_room",
];

/// Returns `true` if `name` is one of the 3 built-in LiveKit ops tools.
pub fn is_livekit_tool_name(name: &str) -> bool {
    LIVEKIT_TOOL_NAMES.contains(&name)
}

/// Structured error returned by [`LiveKitOpsAdapter`] (`DD-45-3`).
#[derive(Debug)]
pub enum LiveKitToolError {
    /// Maps to JSON-RPC `-32602` (`Invalid params`).
    InvalidParams(String),
    /// Maps to structured MCP tool error (`isError: true`).
    Domain(SplitFlowError),
}

/// Pluggable local LiveKit (`lk`) CLI operational adapter (`DD-45-3`).
#[async_trait]
pub trait LiveKitOpsAdapter: Send + Sync {
    async fn execute_livekit_tool(
        &self,
        tool_name: &str,
        args: Value,
    ) -> Result<Value, LiveKitToolError>;
}

/// `lk` CLI-backed implementation of [`LiveKitOpsAdapter`] (`DD-45-3`).
///
/// Invokes `tokio::process::Command::new(&self.livekit_bin)` directly without any shell,
/// enforces `kill_on_drop(true)` and bounded execution timeout, validates project/room
/// identifiers, and redacts secret material from outputs and error messages.
#[derive(Debug, Clone)]
pub struct LiveKitCliOps {
    livekit_bin: PathBuf,
    timeout: Duration,
}

impl LiveKitCliOps {
    pub fn new(config: &DaemonConfig) -> Self {
        Self {
            livekit_bin: config.livekit_bin.clone(),
            timeout: Duration::from_secs(config.livekit_timeout_seconds),
        }
    }

    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    async fn run_lk(&self, args: &[String]) -> Result<LkCommandOutput, SplitFlowError> {
        let mut cmd = Command::new(&self.livekit_bin);
        cmd.args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);

        let child = cmd.spawn().map_err(|err| {
            SplitFlowError::ProcessSupervision(format!(
                "failed to spawn lk CLI '{}': {err}",
                self.livekit_bin.display()
            ))
        })?;

        let timeout = self.timeout;
        let output = tokio::time::timeout(timeout, child.wait_with_output())
            .await
            .map_err(|_| {
                SplitFlowError::ProcessSupervision(format!(
                    "lk CLI command timed out after {}s",
                    timeout.as_secs()
                ))
            })?
            .map_err(|err| {
                SplitFlowError::ProcessSupervision(format!("failed waiting for lk CLI: {err}"))
            })?;

        Ok(LkCommandOutput {
            success: output.status.success(),
            exit_code: output.status.code(),
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        })
    }

    async fn handle_project_list(&self, raw: Value) -> Result<Value, LiveKitToolError> {
        let _args: LiveKitProjectListArgs = parse_args(raw)?;
        let cmd_args = vec!["project".to_owned(), "list".to_owned()];

        let out = self
            .run_lk(&cmd_args)
            .await
            .map_err(LiveKitToolError::Domain)?;
        if !out.success {
            return Err(LiveKitToolError::Domain(
                SplitFlowError::ProcessSupervision(format!(
                    "lk project list failed with code {:?}: {}",
                    out.exit_code,
                    summarize_lk_error(&out)
                )),
            ));
        }

        let redacted_output = redact_sensitive_lines(&out.stdout);
        Ok(json!({
            "output": redacted_output,
            "redacted": true,
        }))
    }

    async fn execute_room_action(
        &self,
        action: &str,
        raw_project: Option<&str>,
        raw_room: Option<&str>,
        allow_delete: bool,
    ) -> Result<Value, LiveKitToolError> {
        let project = raw_project
            .map(|p| validate_livekit_identifier(p, "project"))
            .transpose()?;
        let room = raw_room
            .map(|r| validate_livekit_identifier(r, "room"))
            .transpose()?;

        let mut cmd_args = match action {
            "list" => vec!["room".to_owned(), "list".to_owned()],
            "participants" => {
                let room_name = room.as_ref().ok_or_else(|| {
                    LiveKitToolError::InvalidParams(
                        "parameter 'room' is required when action='participants'".into(),
                    )
                })?;
                vec![
                    "room".to_owned(),
                    "participants".to_owned(),
                    "list".to_owned(),
                    room_name.clone(),
                ]
            }
            "delete" if allow_delete => {
                let room_name = room.as_ref().ok_or_else(|| {
                    LiveKitToolError::InvalidParams(
                        "parameter 'room' is required when action='delete'".into(),
                    )
                })?;
                vec!["room".to_owned(), "delete".to_owned(), room_name.clone()]
            }
            other => {
                let expected = if allow_delete {
                    "list, participants, delete"
                } else {
                    "list, participants"
                };
                return Err(LiveKitToolError::InvalidParams(format!(
                    "parameter 'action' must be one of: {expected}; got '{other}'"
                )));
            }
        };

        if let Some(ref proj) = project {
            cmd_args.push("--project".to_owned());
            cmd_args.push(proj.clone());
        }

        let out = self
            .run_lk(&cmd_args)
            .await
            .map_err(LiveKitToolError::Domain)?;
        if !out.success {
            return Err(LiveKitToolError::Domain(
                SplitFlowError::ProcessSupervision(format!(
                    "lk room {action} failed with code {:?}: {}",
                    out.exit_code,
                    summarize_lk_error(&out)
                )),
            ));
        }

        let scrubbed_output = redact_sensitive_lines(&out.stdout);
        Ok(json!({
            "action": action,
            "project": project,
            "room": room,
            "output": scrubbed_output,
        }))
    }

    async fn handle_room_list(&self, raw: Value) -> Result<Value, LiveKitToolError> {
        let args: LiveKitRoomListArgs = parse_args(raw)?;
        self.execute_room_action(
            &args.action,
            args.project.as_deref(),
            args.room.as_deref(),
            false,
        )
        .await
    }

    async fn handle_room(&self, raw: Value) -> Result<Value, LiveKitToolError> {
        let args: LiveKitRoomArgs = parse_args(raw)?;
        self.execute_room_action(
            &args.action,
            args.project.as_deref(),
            args.room.as_deref(),
            true,
        )
        .await
    }
}

#[async_trait]
impl LiveKitOpsAdapter for LiveKitCliOps {
    async fn execute_livekit_tool(
        &self,
        tool_name: &str,
        args: Value,
    ) -> Result<Value, LiveKitToolError> {
        match tool_name {
            "livekit_project_list" => self.handle_project_list(args).await,
            "livekit_room_list" => self.handle_room_list(args).await,
            "livekit_room" => self.handle_room(args).await,
            unknown => Err(LiveKitToolError::InvalidParams(format!(
                "unknown LiveKit MCP tool '{unknown}'"
            ))),
        }
    }
}

struct LkCommandOutput {
    success: bool,
    exit_code: Option<i32>,
    stdout: String,
    stderr: String,
}

// ---------------------------------------------------------------------------
// Argument Structs & Validators
// ---------------------------------------------------------------------------

fn default_room_list_action() -> String {
    "list".to_owned()
}

#[derive(Debug, Clone, Deserialize)]
struct LiveKitProjectListArgs {}

#[derive(Debug, Clone, Deserialize)]
struct LiveKitRoomListArgs {
    #[serde(default = "default_room_list_action")]
    action: String,
    project: Option<String>,
    room: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
struct LiveKitRoomArgs {
    action: String,
    project: Option<String>,
    room: Option<String>,
}

fn parse_args<T: for<'de> Deserialize<'de>>(value: Value) -> Result<T, LiveKitToolError> {
    serde_json::from_value(value)
        .map_err(|err| LiveKitToolError::InvalidParams(format!("invalid tool arguments: {err}")))
}

fn validate_livekit_identifier(raw: &str, field: &str) -> Result<String, LiveKitToolError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > 128 {
        return Err(LiveKitToolError::InvalidParams(format!(
            "parameter '{field}' must be 1..=128 characters"
        )));
    }
    if trimmed.starts_with('-') || trimmed.chars().any(char::is_control) {
        return Err(LiveKitToolError::InvalidParams(format!(
            "parameter '{field}' ('{trimmed}') must not start with '-' or contain control characters"
        )));
    }
    if !trimmed.bytes().all(|b| {
        b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b':' | b'@' | b'/' | b'-')
    }) {
        return Err(LiveKitToolError::InvalidParams(format!(
            "parameter '{field}' ('{trimmed}') must match [A-Za-z0-9._:@/-]"
        )));
    }
    Ok(trimmed.to_owned())
}

// ---------------------------------------------------------------------------
// Secret Redaction Helpers
// ---------------------------------------------------------------------------

fn summarize_lk_error(out: &LkCommandOutput) -> String {
    let raw = if !out.stderr.trim().is_empty() {
        out.stderr.trim()
    } else {
        out.stdout.trim()
    };
    let scrubbed = redact_sensitive_lines(raw);
    truncate_utf8_bytes(&scrubbed, 2048)
}

/// Redact secret tokens, API secret columns, Bearer tokens, and sensitive key-value pairs
/// from `lk` CLI output lines (`DD-45-3`).
pub(crate) fn redact_sensitive_lines(raw: &str) -> String {
    let mut lines = Vec::new();
    for line in raw.lines() {
        lines.push(redact_single_line(line));
    }
    truncate_utf8_bytes(&lines.join("\n"), 16_384)
}

fn redact_single_line(line: &str) -> String {
    let mut current = redact_bearer_tokens(line);

    // 1. Handle pipe-delimited table rows (ASCII `|` or box-drawing `│`).
    for delim in ['│', '|'] {
        if current.contains(delim) {
            let cells: Vec<&str> = current.split(delim).collect();
            if let Some(url_col) = cells.iter().position(|c| contains_url_scheme(c)) {
                let redacted_cells: Vec<String> = cells
                    .iter()
                    .enumerate()
                    .map(|(idx, cell)| {
                        if idx >= url_col + 2 && !cell.trim().is_empty() {
                            " [REDACTED] ".to_owned()
                        } else {
                            (*cell).to_owned()
                        }
                    })
                    .collect();
                return redacted_cells.join(&delim.to_string());
            }
        }
    }

    // 2. Handle whitespace-delimited `lk project list` rows:
    //    `<name>  wss://<host>  <api_key>  <api_secret>`
    let tokens: Vec<&str> = current.split_whitespace().collect();
    if let Some(url_idx) = tokens.iter().position(|tok| contains_url_scheme(tok)) {
        if tokens.len() > url_idx + 1 {
            let mut rebuilt: Vec<String> = Vec::with_capacity(tokens.len());
            for (idx, tok) in tokens.iter().enumerate() {
                if idx >= url_idx + 2 {
                    rebuilt.push("[REDACTED]".to_owned());
                } else if idx == url_idx + 1 && token_looks_like_secret(tok) {
                    rebuilt.push("[REDACTED]".to_owned());
                } else {
                    rebuilt.push((*tok).to_owned());
                }
            }
            return rebuilt.join("  ");
        }
    }

    // 3. Handle key-value lines (`api_secret: ...`, `LIVEKIT_API_SECRET=...`, `token: ...`).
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

fn contains_url_scheme(s: &str) -> bool {
    let lower = s.to_ascii_lowercase();
    lower.contains("wss://")
        || lower.contains("ws://")
        || lower.contains("https://")
        || lower.contains("http://")
}

fn token_looks_like_secret(tok: &str) -> bool {
    let lower = tok.to_ascii_lowercase();
    lower.starts_with("secret")
        || lower.starts_with("sk-")
        || lower.starts_with("eyj")
        || lower.contains("secret_")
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
    if trimmed.ends_with("http")
        || trimmed.ends_with("https")
        || trimmed.ends_with("ws")
        || trimmed.ends_with("wss")
    {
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
    const SENSITIVE_MARKERS: [&str; 11] = [
        "secret",
        "token",
        "password",
        "passwd",
        "api_key",
        "apikey",
        "private_key",
        "credential",
        "authorization",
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
// 3 Built-in LiveKit Ops MCP Tool Definitions
// ---------------------------------------------------------------------------

fn schema_object(value: Value) -> Arc<JsonObject> {
    let map = value
        .as_object()
        .cloned()
        .expect("static MCP tool schema must be a JSON object");
    Arc::new(map)
}

/// Build the 3 opt-in LiveKit ops MCP tool definitions (`DD-45-3`, `DD-73-01`, `DD-73-02`).
pub fn build_livekit_tool_definitions() -> Vec<Tool> {
    vec![
        Tool::new(
            Cow::Borrowed("livekit_project_list"),
            Cow::Borrowed("List configured local LiveKit CLI projects (`lk project list`) with API secrets and sensitive tokens redacted."),
            schema_object(json!({
                "type": "object",
                "properties": {}
            })),
        )
        .with_annotations(build_annotations(
            "List LiveKit Projects",
            true,
            false,
            true,
            false,
        )),
        Tool::new(
            Cow::Borrowed("livekit_room_list"),
            Cow::Borrowed("Read-only inspection of LiveKit rooms or room participants via local `lk room` CLI (`list` or `participants`) with strict identifier validation and secret redaction."),
            schema_object(json!({
                "type": "object",
                "properties": {
                    "action": { "type": "string", "enum": ["list", "participants"], "default": "list" },
                    "project": { "type": "string", "description": "Optional LiveKit project name passed via --project." },
                    "room": { "type": "string", "description": "Target LiveKit room name (required when action is 'participants')." }
                },
                "required": []
            })),
        )
        .with_annotations(build_annotations(
            "Inspect LiveKit Rooms",
            true,
            false,
            true,
            false,
        )),
        Tool::new(
            Cow::Borrowed("livekit_room"),
            Cow::Borrowed("Inspect or delete LiveKit rooms via local `lk room` CLI (`list`, `participants`, `delete`) with strict identifier validation and secret redaction."),
            schema_object(json!({
                "type": "object",
                "properties": {
                    "action": { "type": "string", "enum": ["list", "participants", "delete"] },
                    "project": { "type": "string", "description": "Optional LiveKit project name passed via --project." },
                    "room": { "type": "string", "description": "Target LiveKit room name (required when action is 'participants' or 'delete')." }
                },
                "required": ["action"]
            })),
        )
        .with_annotations(build_annotations(
            "Manage LiveKit Room",
            false,
            true,
            false,
            false,
        )),
    ]
}
