use serde_json::{Map, Value};

const MAX_LINE_CHARS: usize = 320;
const MAX_PREVIEW_CHARS: usize = 160;

const DROPPED_EVENT_TYPES: &[&str] = &[
    "content_block_delta",
    "content_block_start",
    "content_block_stop",
    "message_start",
    "message_delta",
    "message_stop",
    "assistant_delta",
    "token_delta",
    "text_delta",
    "thinking_delta",
    "reasoning_delta",
    "system",
    "system_prompt",
    "context",
    "context_window",
    "thread.started",
    "turn.started",
    "ping",
    "heartbeat",
];

/// Pure stateless `stream-json` line condenser (`DD-3`).
///
/// Extracts concise single-line tool actions, command/test result summaries,
/// errors, and final completion summaries while dropping verbose token deltas
/// and raw context echoes. Plain-text / `stderr` diagnostics are preserved.
pub fn condense_coder_output_line(raw: &str) -> Option<String> {
    let trimmed = raw.trim_end_matches(['\r', '\n']).trim();
    if trimmed.is_empty() {
        return None;
    }

    if trimmed.starts_with('{') {
        if let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(trimmed) {
            return condense_json_object(&obj);
        }
    }

    Some(truncate_single_line(trimmed, MAX_LINE_CHARS))
}

fn condense_json_object(obj: &Map<String, Value>) -> Option<String> {
    let event_type = obj.get("type").and_then(Value::as_str).unwrap_or("");

    if DROPPED_EVENT_TYPES.contains(&event_type) {
        return None;
    }

    // Error events take priority
    let is_error_flag = obj.get("is_error").and_then(Value::as_bool).unwrap_or(false);
    let is_error_level = obj
        .get("level")
        .and_then(Value::as_str)
        .is_some_and(|l| l.eq_ignore_ascii_case("error"));
    if event_type == "error" || is_error_level || (is_error_flag && event_type != "tool_result") {
        let msg = extract_error_message(obj);
        return Some(truncate_single_line(&format!("[error] {msg}"), MAX_LINE_CHARS));
    }

    // Assistant / message wrapper blocks: keep only embedded tool_use items
    if matches!(event_type, "assistant" | "message") {
        if let Some(items) = obj
            .get("message")
            .and_then(|m| m.get("content"))
            .and_then(Value::as_array)
            .or_else(|| obj.get("content").and_then(Value::as_array))
        {
            let mut summaries = Vec::new();
            for item in items {
                if let Some(item_obj) = item.as_object() {
                    if item_obj.get("type").and_then(Value::as_str) == Some("tool_use") {
                        summaries.push(format_tool_use(item_obj));
                    }
                }
            }
            if summaries.is_empty() {
                return None;
            }
            return Some(truncate_single_line(&summaries.join(" | "), MAX_LINE_CHARS));
        }
        return None;
    }

    // Top-level tool_use / tool_call
    if matches!(event_type, "tool_use" | "tool_call") {
        return Some(truncate_single_line(&format_tool_use(obj), MAX_LINE_CHARS));
    }

    // Codex item.started (command_execution / file_change)
    if event_type == "item.started" {
        if let Some(item) = obj.get("item").and_then(Value::as_object) {
            let item_type = item.get("type").and_then(Value::as_str).unwrap_or("");
            if matches!(item_type, "command_execution" | "file_change") {
                let target = extract_compact_target(item);
                return Some(truncate_single_line(
                    &format!("[tool] {item_type}: {target}"),
                    MAX_LINE_CHARS,
                ));
            }
        }
        return None;
    }

    // Tool / command / test results
    if event_type == "tool_result" {
        return Some(truncate_single_line(
            &format_tool_result(obj, "tool"),
            MAX_LINE_CHARS,
        ));
    }

    if event_type == "item.completed" {
        if let Some(item) = obj.get("item").and_then(Value::as_object) {
            let item_type = item.get("type").and_then(Value::as_str).unwrap_or("");
            if matches!(item_type, "command_execution" | "file_change") {
                return Some(truncate_single_line(
                    &format_tool_result(item, item_type),
                    MAX_LINE_CHARS,
                ));
            }
        }
        return None;
    }

    // Final result summary
    if matches!(event_type, "result" | "final" | "turn.completed") {
        let summary = extract_done_summary(obj);
        return Some(truncate_single_line(
            &format!("[done] {summary}"),
            MAX_LINE_CHARS,
        ));
    }

    // Fallback: drop unknown JSON objects unless an explicit non-null "error" field is present
    if let Some(err_val) = obj.get("error") {
        if !err_val.is_null() {
            let msg = value_preview(err_val, MAX_PREVIEW_CHARS);
            return Some(truncate_single_line(
                &format!("[error] {msg}"),
                MAX_LINE_CHARS,
            ));
        }
    }

    None
}

fn format_tool_use(obj: &Map<String, Value>) -> String {
    let name = obj
        .get("name")
        .or_else(|| obj.get("tool"))
        .or_else(|| obj.get("kind"))
        .and_then(Value::as_str)
        .unwrap_or("unknown");

    let target = obj
        .get("input")
        .or_else(|| obj.get("arguments"))
        .and_then(Value::as_object)
        .map(extract_compact_target)
        .unwrap_or_else(|| extract_compact_target(obj));

    format!("[tool] {name}: {target}")
}

fn extract_compact_target(obj: &Map<String, Value>) -> String {
    for key in ["command", "cmd", "file_path", "path", "target", "pattern", "query"] {
        if let Some(val) = obj.get(key) {
            if let Some(s) = val.as_str() {
                return truncate_single_line(s, MAX_PREVIEW_CHARS);
            }
            if let Some(arr) = val.as_array() {
                let joined: Vec<String> = arr
                    .iter()
                    .filter_map(|v| v.as_str().map(str::to_string))
                    .collect();
                if !joined.is_empty() {
                    return truncate_single_line(&joined.join(" "), MAX_PREVIEW_CHARS);
                }
            }
        }
    }

    // Compact key listing only (never echo large file content payloads)
    let mut keys: Vec<&str> = obj
        .keys()
        .map(String::as_str)
        .filter(|k| !matches!(*k, "type" | "id" | "name" | "tool" | "content" | "file_content"))
        .collect();
    keys.sort_unstable();
    if keys.is_empty() {
        "invoked".to_string()
    } else {
        truncate_single_line(&format!("keys=[{}]", keys.join(",")), MAX_PREVIEW_CHARS)
    }
}

fn format_tool_result(obj: &Map<String, Value>, default_label: &str) -> String {
    let label = obj
        .get("name")
        .or_else(|| obj.get("tool_name"))
        .or_else(|| obj.get("command"))
        .and_then(Value::as_str)
        .map(|s| truncate_single_line(s, 64))
        .unwrap_or_else(|| default_label.to_string());

    let status = if let Some(code) = obj.get("exit_code").and_then(Value::as_i64) {
        code.to_string()
    } else if obj.get("is_error").and_then(Value::as_bool) == Some(true) {
        "err".to_string()
    } else if let Some(st) = obj.get("status").and_then(Value::as_str) {
        st.to_string()
    } else {
        "ok".to_string()
    };

    let preview = obj
        .get("aggregated_output")
        .or_else(|| obj.get("output"))
        .or_else(|| obj.get("stdout"))
        .or_else(|| obj.get("content"))
        .or_else(|| obj.get("stderr"))
        .map(|v| value_preview(v, MAX_PREVIEW_CHARS))
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "completed".to_string());

    format!("[result] {label} (status={status}): {preview}")
}

fn extract_error_message(obj: &Map<String, Value>) -> String {
    for key in ["message", "error", "detail", "reason"] {
        if let Some(v) = obj.get(key) {
            if !v.is_null() {
                let s = value_preview(v, MAX_PREVIEW_CHARS);
                if !s.is_empty() {
                    return s;
                }
            }
        }
    }
    "unknown error".to_string()
}

fn extract_done_summary(obj: &Map<String, Value>) -> String {
    if let Some(res) = obj.get("result").or_else(|| obj.get("summary")) {
        let s = value_preview(res, MAX_PREVIEW_CHARS);
        if !s.is_empty() {
            return s;
        }
    }
    if let Some(st) = obj.get("subtype").or_else(|| obj.get("status")).and_then(Value::as_str) {
        return st.to_string();
    }
    if let Some(usage) = obj.get("usage").and_then(Value::as_object) {
        let in_tok = usage.get("input_tokens").and_then(Value::as_u64).unwrap_or(0);
        let out_tok = usage.get("output_tokens").and_then(Value::as_u64).unwrap_or(0);
        return format!("usage(in={in_tok}, out={out_tok})");
    }
    "completed".to_string()
}

fn value_preview(val: &Value, max_chars: usize) -> String {
    match val {
        Value::String(s) => truncate_single_line(s, max_chars),
        Value::Object(map) => {
            if let Some(msg) = map.get("message").and_then(Value::as_str) {
                return truncate_single_line(msg, max_chars);
            }
            if let Some(text) = map.get("text").and_then(Value::as_str) {
                return truncate_single_line(text, max_chars);
            }
            truncate_single_line(&val.to_string(), max_chars)
        }
        Value::Array(arr) => {
            let parts: Vec<String> = arr
                .iter()
                .filter_map(|item| {
                    item.as_str()
                        .map(str::to_string)
                        .or_else(|| item.get("text").and_then(Value::as_str).map(str::to_string))
                })
                .collect();
            if !parts.is_empty() {
                truncate_single_line(&parts.join(" "), max_chars)
            } else {
                truncate_single_line(&val.to_string(), max_chars)
            }
        }
        other => truncate_single_line(&other.to_string(), max_chars),
    }
}

/// Collapse all whitespace runs into single ASCII spaces and cap at `max_chars` Unicode scalar values.
pub(crate) fn truncate_single_line(input: &str, max_chars: usize) -> String {
    let mut collapsed = String::with_capacity(input.len().min(max_chars + 4));
    let mut prev_ws = false;
    let mut count = 0usize;
    let mut truncated = false;

    for ch in input.trim().chars() {
        let out_ch = if ch.is_whitespace() {
            if prev_ws {
                continue;
            }
            prev_ws = true;
            ' '
        } else {
            prev_ws = false;
            ch
        };

        if count >= max_chars {
            truncated = true;
            break;
        }
        collapsed.push(out_ch);
        count += 1;
    }

    if truncated && max_chars >= 3 {
        let keep = max_chars - 3;
        let trimmed: String = collapsed.chars().take(keep).collect();
        format!("{trimmed}...")
    } else {
        collapsed
    }
}
