use std::ffi::OsStr;
use std::fs;
use std::path::Path;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use splitflow_core::{CoderEngineKind, JobStatus, SplitFlowError, SplitFlowResult};

use crate::quota::{
    collect_json_scalar_texts, is_engine_error_event, is_quota_exhausted_output,
    ERROR_BEARING_FIELDS,
};

/// Deterministic failure/hang classification for headless coder subprocesses (`DD-44-05`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CoderDiagnosticCategory {
    AuthExpired,
    StdinOrInteractiveBlocked,
    NetworkTimeout,
    QuotaExhausted,
}

impl CoderDiagnosticCategory {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::AuthExpired => "auth_expired",
            Self::StdinOrInteractiveBlocked => "stdin_or_interactive_blocked",
            Self::NetworkTimeout => "network_timeout",
            Self::QuotaExhausted => "quota_exhausted",
        }
    }
}

/// Structured diagnostic attached to `JobSnapshot.metadata["coder_diagnostic"]` (`DD-44-05`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CoderDiagnostic {
    pub category: CoderDiagnosticCategory,
    pub summary: String,
    pub remediation: String,
}

impl CoderDiagnostic {
    pub fn to_log_line(&self) -> String {
        format!(
            "[splitflow:diagnostic] {}: {} | remediation: {}",
            self.category.as_str(),
            self.summary,
            self.remediation
        )
    }
}

fn engine_names(engine: CoderEngineKind) -> (&'static str, &'static str) {
    match engine {
        CoderEngineKind::Agy => ("agy", "AGY"),
        CoderEngineKind::Claude => ("claude", "CLAUDE"),
        CoderEngineKind::Codex => ("codex", "CODEX"),
        CoderEngineKind::Custom => ("custom", "CUSTOM_CODER"),
    }
}

fn is_regular_executable(path: &Path) -> bool {
    let Ok(meta) = fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        (meta.permissions().mode() & 0o111) != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

/// Gate 4 (`DD-44-03`): Verify the configured coder CLI binary exists and is executable
/// before creating an asynchronous background job.
pub fn verify_coder_executable(engine: CoderEngineKind, program: &OsStr) -> SplitFlowResult<()> {
    let (label, env_upper) = engine_names(engine);
    let prog_str = program.to_string_lossy();
    let path = Path::new(program);

    let found = if prog_str.contains('/') || prog_str.contains('\\') || path.components().count() > 1
    {
        is_regular_executable(path)
    } else if let Some(path_env) = std::env::var_os("PATH") {
        std::env::split_paths(&path_env).any(|dir| is_regular_executable(&dir.join(path)))
    } else {
        false
    };

    if !found {
        return Err(SplitFlowError::ProcessSupervision(format!(
            "[diag:cli_unavailable] coder CLI '{label}' ('{prog_str}') is missing or not executable; verify installation via 'splitflowd doctor' or configure SPLITFLOW_{env_upper}_BIN"
        )));
    }
    Ok(())
}

fn extract_engine_error_texts(lines: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    for line in lines {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Ok(Value::Object(map)) = serde_json::from_str::<Value>(trimmed) {
            if !is_engine_error_event(&map) {
                continue;
            }
            let mut texts = Vec::new();
            for field in ERROR_BEARING_FIELDS {
                if let Some(val) = map.get(*field) {
                    collect_json_scalar_texts(val, &mut texts);
                }
            }
            if !texts.is_empty() {
                out.push(texts.join("\n"));
            }
        } else {
            out.push(trimmed.to_owned());
        }
    }
    out
}

pub(crate) fn text_matches_auth_expired(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    if [
        "401 unauthorized",
        "http 401",
        "status 401",
        "status: 401",
        "unauthenticated",
        "authentication failed",
        "authentication required",
        "authentication expired",
        "auth token expired",
        "oauth token expired",
        "invalid api key",
        "api key invalid",
        "not logged in",
        "please log in",
        "please sign in",
        "login required",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
    {
        return true;
    }

    lower.contains("401")
        && (lower.contains("unauthorized")
            || lower.contains("auth")
            || lower.contains("token")
            || lower.contains("credential")
            || lower.contains("login")
            || lower.contains("sign in"))
}

fn text_matches_stdin_blocked(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    [
        "inappropriate ioctl for device",
        "enotty",
        "stdin is not a tty",
        "not a tty",
        "cannot read from stdin",
        "eof on stdin",
        "unexpected eof reading stdin",
        "waiting for user confirmation",
        "waiting for approval",
        "interactive mode required",
        "permission prompt",
        "trust this directory",
        "trust this folder",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
}

fn text_matches_network_timeout(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    if [
        "etimedout",
        "econnreset",
        "econnrefused",
        "ehostunreach",
        "enetunreach",
        "enotfound",
        "temporary failure in name resolution",
        "dns error",
        "tls handshake eof",
        "connection timed out",
        "request timed out",
        "upstream timeout",
        "gateway timeout",
        "http 504",
        "deadline_exceeded",
        "deadline exceeded",
        "socket hang up",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
    {
        return true;
    }

    lower.contains("504")
        && (lower.contains("timeout") || lower.contains("gateway") || lower.contains("upstream"))
}

/// Inspect preflight stderr/stdout lines and return a concise auth-failure summary iff an
/// unambiguous `AuthExpired` marker is present (`DD-44-03`).
pub fn extract_auth_expired_detail(lines: &[String]) -> Option<String> {
    for text in extract_engine_error_texts(lines) {
        if text_matches_auth_expired(&text) {
            let single_line = text
                .lines()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .collect::<Vec<_>>()
                .join(" ");
            return Some(single_line);
        }
    }
    None
}

/// Classify a non-succeeded headless coder run into one of four actionable categories (`DD-44-05`).
///
/// Normal `assistant` / `tool_use` / `tool_result` JSON payloads are excluded so user source code
/// or test failures mentioning `"401"` or `"ETIMEDOUT"` never produce false-positive diagnostics.
pub fn diagnose_coder_outcome(
    status: JobStatus,
    _exit_code: Option<i32>,
    raw_output_bytes: u64,
    timeout_reason: Option<&str>,
    lines: &[String],
) -> Option<CoderDiagnostic> {
    if !matches!(status, JobStatus::Failed | JobStatus::TimedOut) {
        return None;
    }

    let fallback_note = "for dependency/code pushes without local AI tokens, use gh_branch_push + workspace_prepare(update_lockfile=true, push_lockfile=true)";
    let error_texts = extract_engine_error_texts(lines);

    // Priority 1: CLI authentication expired / login required
    if error_texts.iter().any(|t| text_matches_auth_expired(t)) {
        return Some(CoderDiagnostic {
            category: CoderDiagnosticCategory::AuthExpired,
            summary: "headless coder CLI reported invalid or expired authentication (401 / login required)".into(),
            remediation: format!(
                "re-authenticate the local CLI on Mac host (e.g. 'agy login' / 'claude login' / 'codex login'); {fallback_note}"
            ),
        });
    }

    // Priority 2: stdin / TTY / interactive permission prompt block or 0-byte startup hang
    if error_texts.iter().any(|t| text_matches_stdin_blocked(t)) {
        return Some(CoderDiagnostic {
            category: CoderDiagnosticCategory::StdinOrInteractiveBlocked,
            summary: "headless coder CLI attempted an interactive TTY/permission/stdin read under stdin=/dev/null".into(),
            remediation: format!(
                "ensure non-interactive CLI flags and workspace trust are configured on Mac host; {fallback_note}"
            ),
        });
    }
    if status == JobStatus::TimedOut
        && timeout_reason == Some("first_byte_timeout")
        && raw_output_bytes == 0
    {
        return Some(CoderDiagnostic {
            category: CoderDiagnosticCategory::StdinOrInteractiveBlocked,
            summary: "headless coder subprocess emitted 0 bytes on stdout/stderr before first_byte_timeout (likely blocked on interactive auth/permission/TTY prompt or hung at startup)".into(),
            remediation: format!(
                "inspect local CLI session/keychain prompts on Mac host or adjust SPLITFLOW_CODER_FIRST_BYTE_TIMEOUT_SECONDS; {fallback_note}"
            ),
        });
    }

    // Priority 3: Model quota / capacity exhausted across all candidate models
    if is_quota_exhausted_output(lines) {
        return Some(CoderDiagnostic {
            category: CoderDiagnosticCategory::QuotaExhausted,
            summary: "all candidate coder models exhausted quota or rate-limit capacity (HTTP 429 / RESOURCE_EXHAUSTED)".into(),
            remediation: format!(
                "override model_hint to an available model or wait for quota reset; {fallback_note}"
            ),
        });
    }

    // Priority 4: Upstream network / gateway timeout or mid-stream max_runtime stall
    if error_texts.iter().any(|t| text_matches_network_timeout(t)) {
        return Some(CoderDiagnostic {
            category: CoderDiagnosticCategory::NetworkTimeout,
            summary: "headless coder CLI encountered an upstream network, DNS, TLS, or HTTP 504 gateway timeout".into(),
            remediation: format!(
                "check Mac host network reachability to model API endpoints and retry; {fallback_note}"
            ),
        });
    }
    if status == JobStatus::TimedOut
        && timeout_reason == Some("max_runtime")
        && raw_output_bytes > 0
    {
        return Some(CoderDiagnostic {
            category: CoderDiagnosticCategory::NetworkTimeout,
            summary: "headless coder subprocess emitted initial output but exceeded max_runtime waiting on upstream generation or stalled mid-stream".into(),
            remediation: format!(
                "narrow allowed_paths/instruction scope or check upstream latency; {fallback_note}"
            ),
        });
    }

    None
}
