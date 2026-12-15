use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use serde_json::Value;
use tokio::process::Command;

/// Infer the canonical Antigravity quota group (`"claude"`, `"gemini"`, or `"gpt"`)
/// from a model slug or quota label (`DD-48-2`).
///
/// Unknown models return `None` and are never skipped during quota preflight.
pub fn infer_agy_model_group(model_slug: &str) -> Option<&'static str> {
    let lower = model_slug.to_ascii_lowercase();
    if lower.contains("claude") {
        Some("claude")
    } else if lower.contains("gemini")
        || lower.contains("neon")
        || lower.contains("hydrogen")
        || lower.contains("carbon")
    {
        Some("gemini")
    } else if lower.contains("gpt") {
        Some("gpt")
    } else {
        None
    }
}

/// Parse JSON stdout from `agy usage --json` and return canonical model groups that are
/// currently exhausted (`DD-48-2`).
///
/// Fails open (returns an empty set) on any parse failure or unrecognized structure.
pub fn parse_agy_usage_exhausted_groups(raw_stdout: &str) -> BTreeSet<String> {
    let trimmed = raw_stdout.trim();
    if trimmed.is_empty() {
        return BTreeSet::new();
    }
    let Ok(root) = serde_json::from_str::<Value>(trimmed) else {
        return BTreeSet::new();
    };

    let mut exhausted = BTreeSet::new();
    inspect_usage_node(&root, None, &mut exhausted);
    exhausted
}

fn inspect_usage_node(
    node: &Value,
    inherited_group: Option<&'static str>,
    exhausted: &mut BTreeSet<String>,
) {
    match node {
        Value::Array(items) => {
            for item in items {
                inspect_usage_node(item, inherited_group, exhausted);
            }
        }
        Value::Object(map) => {
            let own_groups = extract_object_groups(map);
            let effective_groups: BTreeSet<&'static str> = if !own_groups.is_empty() {
                own_groups
            } else if let Some(group) = inherited_group {
                BTreeSet::from([group])
            } else {
                BTreeSet::new()
            };

            if is_entry_exhausted(map) {
                for group in &effective_groups {
                    exhausted.insert((*group).to_owned());
                }
            }

            let propagated_group = if effective_groups.len() == 1 {
                effective_groups.iter().next().copied()
            } else {
                inherited_group
            };

            for (key, value) in map {
                if !value.is_object() && !value.is_array() {
                    continue;
                }
                let child_group = infer_agy_model_group(key).or(propagated_group);
                inspect_usage_node(value, child_group, exhausted);
            }
        }
        _ => {}
    }
}

fn extract_object_groups(map: &serde_json::Map<String, Value>) -> BTreeSet<&'static str> {
    let mut groups = BTreeSet::new();

    for key in ["group", "model_group", "name", "label", "family"] {
        if let Some(s) = map.get(key).and_then(Value::as_str) {
            if let Some(group) = infer_agy_model_group(s) {
                groups.insert(group);
            }
        }
    }

    if let Some(models_val) = map.get("models") {
        match models_val {
            Value::String(s) => {
                if let Some(group) = infer_agy_model_group(s) {
                    groups.insert(group);
                }
            }
            Value::Array(items) => {
                // Only treat string arrays as model-name labels belonging to this object.
                // Arrays of objects represent nested per-model entries handled during recursion.
                for item in items {
                    if let Some(s) = item.as_str() {
                        if let Some(group) = infer_agy_model_group(s) {
                            groups.insert(group);
                        }
                    }
                }
            }
            _ => {}
        }
    }

    groups
}

fn is_entry_exhausted(map: &serde_json::Map<String, Value>) -> bool {
    if map.get("exhausted").and_then(Value::as_bool) == Some(true) {
        return true;
    }

    if let Some(status) = map.get("status").and_then(Value::as_str) {
        if matches!(
            status.trim().to_ascii_lowercase().as_str(),
            "exhausted" | "depleted" | "rate_limited"
        ) {
            return true;
        }
    }

    for key in [
        "remaining",
        "remaining_percent",
        "remaining_pct",
        "percent_remaining",
        "available",
    ] {
        if let Some(val) = map.get(key).and_then(Value::as_f64) {
            if val.is_finite() && val <= 0.0 {
                return true;
            }
        }
    }

    for key in ["used_percent", "percent_used"] {
        if let Some(val) = map.get(key).and_then(Value::as_f64) {
            if val.is_finite() && val >= 100.0 {
                return true;
            }
        }
    }

    false
}

/// Run a bounded, 0-token `agy usage --json` preflight probe (no shell) and return
/// exhausted model groups (`DD-48-2`).
///
/// Always fails open (returns an empty set) on spawn error, non-zero exit, timeout, or invalid JSON.
pub async fn probe_agy_exhausted_groups(
    agy_bin: &Path,
    cwd: &Path,
    env: &BTreeMap<String, String>,
    timeout: Duration,
) -> BTreeSet<String> {
    let mut cmd = Command::new(agy_bin);
    cmd.args(["usage", "--json"])
        .current_dir(cwd)
        .envs(env)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);

    let Ok(child) = cmd.spawn() else {
        return BTreeSet::new();
    };

    let Ok(Ok(output)) = tokio::time::timeout(timeout, child.wait_with_output()).await else {
        return BTreeSet::new();
    };

    if !output.status.success() {
        return BTreeSet::new();
    }

    let stdout = String::from_utf8_lossy(&output.stdout);
    parse_agy_usage_exhausted_groups(&stdout)
}

/// Resolve the ordered candidate model list and preflight-skipped models for `agy` (`DD-48-2`).
///
/// - Explicit `spec_model_hint` (`Some(m)`) returns `(vec![Some(m)], vec![])` (never silently switches).
/// - Empty `config_chain` returns `(vec![None], vec![])` (no `--model` flag).
/// - Multi-model `config_chain` skips models whose inferred group is in `exhausted_groups`, failing
///   open (returning the full chain with `skipped = []`) if every model would be skipped.
pub fn resolve_agy_candidate_models(
    spec_model_hint: Option<&str>,
    config_chain: &[String],
    exhausted_groups: &BTreeSet<String>,
) -> (Vec<Option<String>>, Vec<String>) {
    if let Some(model) = spec_model_hint {
        return (vec![Some(model.to_owned())], Vec::new());
    }

    if config_chain.is_empty() {
        return (vec![None], Vec::new());
    }

    if config_chain.len() <= 1 || exhausted_groups.is_empty() {
        return (
            config_chain.iter().cloned().map(Some).collect(),
            Vec::new(),
        );
    }

    let mut kept = Vec::with_capacity(config_chain.len());
    let mut skipped = Vec::new();

    for model in config_chain {
        let is_exhausted = infer_agy_model_group(model)
            .map(|group| exhausted_groups.contains(group))
            .unwrap_or(false);
        if is_exhausted {
            skipped.push(model.clone());
        } else {
            kept.push(Some(model.clone()));
        }
    }

    if kept.is_empty() {
        // Fail open when every configured model appears exhausted.
        return (
            config_chain.iter().cloned().map(Some).collect(),
            Vec::new(),
        );
    }

    (kept, skipped)
}

const IGNORED_STREAM_EVENT_TYPES: &[&str] = &[
    "tool_result",
    "tool_use",
    "assistant",
    "user",
    "content_block_delta",
    "content_block_start",
    "content_block_stop",
    "message_start",
    "message_delta",
    "message_stop",
    "system",
    "init",
];

const ERROR_BEARING_FIELDS: &[&str] = &[
    "error", "message", "status", "code", "detail", "reason", "result",
];

fn text_matches_quota_markers(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    if lower.contains("resource_exhausted")
        || lower.contains("resourceexhausted")
        || lower.contains("exhausted your capacity")
        || lower.contains("quota exceeded")
        || lower.contains("quota has been exceeded")
        || lower.contains("out of quota")
        || lower.contains("quota limit")
        || lower.contains("weekly limit reached")
        || lower.contains("five-hour limit")
        || lower.contains("5-hour limit")
        || lower.contains("http 429")
    {
        return true;
    }
    lower.contains("429")
        && (lower.contains("quota")
            || lower.contains("rate limit")
            || lower.contains("rate_limit")
            || lower.contains("too many requests")
            || lower.contains("capacity"))
}

fn is_engine_error_event(map: &serde_json::Map<String, Value>) -> bool {
    let event_type = map
        .get("type")
        .and_then(Value::as_str)
        .map(|s| s.trim().to_ascii_lowercase());
    let event_name = map
        .get("event")
        .and_then(Value::as_str)
        .map(|s| s.trim().to_ascii_lowercase());

    if event_type
        .as_deref()
        .is_some_and(|t| IGNORED_STREAM_EVENT_TYPES.contains(&t))
    {
        return false;
    }
    if event_name
        .as_deref()
        .is_some_and(|e| IGNORED_STREAM_EVENT_TYPES.contains(&e))
    {
        return false;
    }

    if map
        .get("error")
        .is_some_and(|v| !matches!(v, Value::Null | Value::Bool(false)))
    {
        return true;
    }

    let is_error_flag = map.get("is_error").and_then(Value::as_bool) == Some(true);
    let has_error_subtype = map
        .get("subtype")
        .and_then(Value::as_str)
        .is_some_and(|s| s.trim().to_ascii_lowercase().starts_with("error"));

    for kind in [event_type.as_deref(), event_name.as_deref()]
        .into_iter()
        .flatten()
    {
        match kind {
            "error" | "turn.failed" | "failed" => return true,
            "result" if is_error_flag || has_error_subtype => return true,
            _ => {}
        }
    }

    false
}

fn collect_json_scalar_texts(value: &Value, out: &mut Vec<String>) {
    match value {
        Value::String(s) => {
            if !s.is_empty() {
                out.push(s.clone());
            }
        }
        Value::Number(n) => out.push(n.to_string()),
        Value::Array(items) => {
            for item in items {
                collect_json_scalar_texts(item, out);
            }
        }
        Value::Object(map) => {
            for v in map.values() {
                collect_json_scalar_texts(v, out);
            }
        }
        Value::Bool(_) | Value::Null => {}
    }
}

/// Inspect captured raw stdout/stderr lines from a failed coding attempt and return `true`
/// iff an unambiguous quota/capacity exhaustion error is present (`DD-48-2`).
///
/// JSON stream lines are parsed and restricted to engine-level error events (ignoring normal
/// assistant/tool/content stream payloads so test output or assistant text mentioning quota
/// phrases cannot trigger false positives). Non-JSON lines are checked as plain-text diagnostics.
///
/// Returns `false` for ordinary compiler, test, git, or auth (`401`/`403`) failures.
pub fn is_quota_exhausted_output(lines: &[String]) -> bool {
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
                if let Some(value) = map.get(*field) {
                    collect_json_scalar_texts(value, &mut texts);
                }
            }
            if !texts.is_empty() && text_matches_quota_markers(&texts.join("\n")) {
                return true;
            }
        } else if text_matches_quota_markers(trimmed) {
            return true;
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn infer_model_groups_and_usage_json_variants() {
        assert_eq!(infer_agy_model_group("claude-opus-5-5-high"), Some("claude"));
        assert_eq!(infer_agy_model_group("gemini-4-neon-high"), Some("gemini"));
        assert_eq!(infer_agy_model_group("hydrogen-pro"), Some("gemini"));
        assert_eq!(infer_agy_model_group("carbon-flash"), Some("gemini"));
        assert_eq!(infer_agy_model_group("gpt-5-codex"), Some("gpt"));
        assert_eq!(infer_agy_model_group("custom-local-llm"), None);

        // Top-level array
        let arr_json = r#"[{"group":"Claude","exhausted":true},{"group":"Gemini","remaining_percent":80}]"#;
        assert_eq!(
            parse_agy_usage_exhausted_groups(arr_json),
            BTreeSet::from(["claude".to_string()])
        );

        // Map keyed by group name with nested window used_percent >= 100
        let map_json = r#"{"claude":{"windows":[{"label":"5-hour","used_percent":100}]},"gemini":{"remaining":12}}"#;
        assert_eq!(
            parse_agy_usage_exhausted_groups(map_json),
            BTreeSet::from(["claude".to_string()])
        );

        // Fail open on invalid JSON
        assert!(parse_agy_usage_exhausted_groups("not json").is_empty());

        // Fail open when every configured model appears exhausted
        let chain = vec![
            "claude-opus-5-5-high".to_string(),
            "gemini-4-neon-high".to_string(),
        ];
        let all_exhausted = BTreeSet::from(["claude".to_string(), "gemini".to_string()]);
        let (resolved, skipped) = resolve_agy_candidate_models(None, &chain, &all_exhausted);
        assert_eq!(
            resolved,
            vec![
                Some("claude-opus-5-5-high".to_string()),
                Some("gemini-4-neon-high".to_string())
            ]
        );
        assert!(skipped.is_empty());

        // Explicit spec_model_hint never switches models
        let (explicit, exp_skipped) = resolve_agy_candidate_models(
            Some("claude-opus-5-5-high"),
            &chain,
            &BTreeSet::from(["claude".to_string()]),
        );
        assert_eq!(explicit, vec![Some("claude-opus-5-5-high".to_string())]);
        assert!(exp_skipped.is_empty());
    }

    #[test]
    fn quota_output_detector_distinguishes_quota_vs_ordinary_errors() {
        assert!(is_quota_exhausted_output(&[
            "transport error (ResourceExhausted, HTTP 429): You have exhausted your capacity on this model.".into()
        ]));
        assert!(is_quota_exhausted_output(&["Error: RESOURCE_EXHAUSTED".into()]));
        assert!(is_quota_exhausted_output(&["status 429 too many requests".into()]));
        assert!(is_quota_exhausted_output(&["Weekly limit reached for Claude".into()]));

        assert!(!is_quota_exhausted_output(&[
            "error[E0425]: cannot find value `x` in this scope".into()
        ]));
        assert!(!is_quota_exhausted_output(&["HTTP 401 Unauthorized".into()]));
        assert!(!is_quota_exhausted_output(&["HTTP 403 Forbidden".into()]));
        assert!(!is_quota_exhausted_output(&["assertion failed at src/main.rs:429".into()]));
    }

    #[test]
    fn quota_output_detector_restricts_json_matching_to_engine_error_events() {
        // Non-engine-error stream events must be ignored even if they contain quota text or is_error=true
        assert!(!is_quota_exhausted_output(&[
            r#"{"type":"tool_result","is_error":true,"content":"assertion failed: expected error message quota exceeded"}"#.into()
        ]));
        assert!(!is_quota_exhausted_output(&[
            r#"{"type":"assistant","message":{"content":[{"type":"text","text":"handling RESOURCE_EXHAUSTED 429"}]}}"#.into()
        ]));
        assert!(!is_quota_exhausted_output(&[
            r#"{"type":"result","is_error":false,"result":"HTTP 429 quota exceeded"}"#.into()
        ]));
        assert!(!is_quota_exhausted_output(&[
            r#"{"foo":"bar","message":"quota exceeded","error":null}"#.into()
        ]));

        // Engine-level error JSON events must match quota markers in error-bearing fields
        assert!(is_quota_exhausted_output(&[
            r#"{"type":"error","error":{"code":429,"status":"RESOURCE_EXHAUSTED","message":"You have exhausted your capacity"}}"#.into()
        ]));
        assert!(is_quota_exhausted_output(&[
            r#"{"type":"result","is_error":true,"result":"HTTP 429 quota exceeded"}"#.into()
        ]));
        assert!(is_quota_exhausted_output(&[
            r#"{"type":"result","subtype":"error_during_execution","result":"quota exceeded"}"#.into()
        ]));
        assert!(is_quota_exhausted_output(&[
            r#"{"type":"turn.failed","error":{"code":429,"reason":"Too many requests"}}"#.into()
        ]));
        assert!(is_quota_exhausted_output(&[
            r#"{"event":"failed","detail":"Weekly limit reached"}"#.into()
        ]));
        assert!(is_quota_exhausted_output(&[
            r#"{"error":{"code":429,"message":"rate_limit"}}"#.into()
        ]));

        // Plain-text stderr diagnostics still match as before
        assert!(is_quota_exhausted_output(&[
            "transport error (ResourceExhausted, HTTP 429): You have exhausted your capacity on this model.".into()
        ]));
    }
}
