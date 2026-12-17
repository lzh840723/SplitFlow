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
    "thought_delta",
    "system",
    "system_prompt",
    "context",
    "context_window",
    "thread.started",
    "turn.started",
    "ping",
    "heartbeat",
];

/// Pure stateless `stream-json` line condenser (`DD-3`, `DD-62-3`).
///
/// Extracts concise single-line tool actions, Antigravity/Gemini function calls,
/// progress updates, command/test result summaries, `AGY_ERROR: {...}` diagnostics,
/// and final completion summaries while dropping verbose token deltas.
pub fn condense_coder_output_line(raw: &str) -> Option<String> {
    let trimmed = raw.trim_end_matches(['\r', '\n']).trim();
    if trimmed.is_empty() {
        return None;
    }

    // Handle `AGY_ERROR: {...}` prefixed stderr/stdout JSON payloads (`DD-62-3`).
    if let Some(rest) = strip_case_insensitive_prefix(trimmed, "agy_error:") {
        let json_part = rest.trim();
        if let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(json_part) {
            let msg = extract_error_message(&obj);
            return Some(truncate_single_line(
                &format!("[error] {msg}"),
                MAX_LINE_CHARS,
            ));
        }
    }

    if trimmed.starts_with('{') {
        if let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(trimmed) {
            return condense_json_object(&obj);
        }
    }

    Some(truncate_single_line(trimmed, MAX_LINE_CHARS))
}

fn strip_case_insensitive_prefix<'a>(s: &'a str, prefix_lower: &str) -> Option<&'a str> {
    if s.len() >= prefix_lower.len() && s[..prefix_lower.len()].eq_ignore_ascii_case(prefix_lower) {
        Some(&s[prefix_lower.len()..])
    } else {
        None
    }
}

fn condense_json_object(obj: &Map<String, Value>) -> Option<String> {
    let event_type = obj
        .get("type")
        .or_else(|| obj.get("event"))
        .and_then(Value::as_str)
        .unwrap_or("");

    if DROPPED_EVENT_TYPES.contains(&event_type) {
        return None;
    }

    // Error events take priority
    let is_error_flag = obj.get("is_error").and_then(Value::as_bool).unwrap_or(false);
    let is_error_level = obj
        .get("level")
        .and_then(Value::as_str)
        .is_some_and(|l| l.eq_ignore_ascii_case("error"));
    if matches!(event_type, "error" | "turn.failed" | "failed")
        || is_error_level
        || (is_error_flag && !matches!(event_type, "tool_result" | "function_response" | "functionResponse"))
        || obj.contains_key("short_error")
    {
        let msg = extract_error_message(obj);
        return Some(truncate_single_line(&format!("[error] {msg}"), MAX_LINE_CHARS));
    }

    // Progress / step / status events (e.g. Antigravity stream-json)
    if matches!(event_type, "progress" | "status" | "step") {
        let detail = obj
            .get("msg")
            .or_else(|| obj.get("message"))
            .or_else(|| obj.get("step"))
            .or_else(|| obj.get("summary"))
            .or_else(|| obj.get("status"))
            .map(|v| value_preview(v, MAX_PREVIEW_CHARS))
            .filter(|s| !s.is_empty())?;
        return Some(truncate_single_line(
            &format!("[progress] {detail}"),
            MAX_LINE_CHARS,
        ));
    }

    // Assistant / message / model wrapper blocks: keep embedded tool_use / functionCall / tool_calls
    if matches!(event_type, "assistant" | "message" | "model") {
        let mut summaries = Vec::new();

        if let Some(items) = obj
            .get("message")
            .and_then(|m| m.get("content").or_else(|| m.get("parts")))
            .and_then(Value::as_array)
            .or_else(|| obj.get("content").and_then(Value::as_array))
            .or_else(|| obj.get("parts").and_then(Value::as_array))
        {
            for item in items {
                if let Some(item_obj) = item.as_object() {
                    let item_type = item_obj.get("type").and_then(Value::as_str).unwrap_or("");
                    if matches!(item_type, "tool_use" | "tool_call" | "function_call" | "functionCall")
                    {
                        summaries.push(format_tool_use(item_obj));
                    } else if let Some(fc) = item_obj
                        .get("functionCall")
                        .or_else(|| item_obj.get("function_call"))
                        .and_then(Value::as_object)
                    {
                        summaries.push(format_tool_use(fc));
                    }
                }
            }
        }

        if let Some(calls) = obj
            .get("tool_calls")
            .or_else(|| obj.get("message").and_then(|m| m.get("tool_calls")))
            .and_then(Value::as_array)
        {
            for call in calls {
                if let Some(call_obj) = call.as_object() {
                    if let Some(fn_obj) = call_obj.get("function").and_then(Value::as_object) {
                        summaries.push(format_tool_use(fn_obj));
                    } else {
                        summaries.push(format_tool_use(call_obj));
                    }
                }
            }
        }

        if summaries.is_empty() {
            return None;
        }
        return Some(truncate_single_line(&summaries.join(" | "), MAX_LINE_CHARS));
    }

    // Top-level tool_use / tool_call / function_call / functionCall
    if matches!(
        event_type,
        "tool_use" | "tool_call" | "function_call" | "functionCall"
    ) {
        if let Some(nested) = obj
            .get("functionCall")
            .or_else(|| obj.get("function_call"))
            .or_else(|| obj.get("function"))
            .and_then(Value::as_object)
        {
            return Some(truncate_single_line(&format_tool_use(nested), MAX_LINE_CHARS));
        }
        return Some(truncate_single_line(&format_tool_use(obj), MAX_LINE_CHARS));
    }

    // Nested Gemini functionCall without top-level "type"
    if event_type.is_empty() {
        if let Some(fc) = obj
            .get("functionCall")
            .or_else(|| obj.get("function_call"))
            .and_then(Value::as_object)
        {
            return Some(truncate_single_line(&format_tool_use(fc), MAX_LINE_CHARS));
        }
        if let Some(fr) = obj
            .get("functionResponse")
            .or_else(|| obj.get("function_response"))
            .and_then(Value::as_object)
        {
            return Some(truncate_single_line(
                &format_tool_result(fr, "tool"),
                MAX_LINE_CHARS,
            ));
        }
    }

    // Codex / agent item.started
    if event_type == "item.started" {
        if let Some(item) = obj.get("item").and_then(Value::as_object) {
            let item_type = item.get("type").and_then(Value::as_str).unwrap_or("");
            if matches!(
                item_type,
                "command_execution" | "file_change" | "tool_call" | "function_call"
            ) {
                let target = extract_compact_target(item);
                return Some(truncate_single_line(
                    &format!("[tool] {item_type}: {target}"),
                    MAX_LINE_CHARS,
                ));
            }
        }
        return None;
    }

    // Tool / function / command / test results
    if matches!(
        event_type,
        "tool_result" | "function_response" | "functionResponse"
    ) {
        let inner = obj
            .get("functionResponse")
            .or_else(|| obj.get("function_response"))
            .and_then(Value::as_object)
            .unwrap_or(obj);
        return Some(truncate_single_line(
            &format_tool_result(inner, "tool"),
            MAX_LINE_CHARS,
        ));
    }

    if event_type == "item.completed" {
        if let Some(item) = obj.get("item").and_then(Value::as_object) {
            let item_type = item.get("type").and_then(Value::as_str).unwrap_or("");
            if matches!(
                item_type,
                "command_execution" | "file_change" | "tool_call" | "function_call"
            ) {
                return Some(truncate_single_line(
                    &format_tool_result(item, item_type),
                    MAX_LINE_CHARS,
                ));
            }
        }
        return None;
    }

    // Final result summary (including agy print/json final object with "response" + "status":"SUCCESS")
    if matches!(event_type, "result" | "final" | "turn.completed" | "response")
        || (event_type.is_empty()
            && obj.get("status").and_then(Value::as_str) == Some("SUCCESS")
            && obj.contains_key("response"))
    {
        let summary = extract_done_summary(obj);
        return Some(truncate_single_line(
            &format!("[done] {summary}"),
            MAX_LINE_CHARS,
        ));
    }

    if let Some(err_val) = obj.get("error") {
        if !err_val.is_null() && err_val != &Value::Bool(false) {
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
        .or_else(|| obj.get("tool_name"))
        .or_else(|| obj.get("kind"))
        .and_then(Value::as_str)
        .unwrap_or("unknown");

    let target = obj
        .get("input")
        .or_else(|| obj.get("arguments"))
        .or_else(|| obj.get("args"))
        .and_then(|v| {
            if let Some(map) = v.as_object() {
                Some(extract_compact_target(map))
            } else if let Some(raw_json) = v.as_str() {
                serde_json::from_str::<Value>(raw_json)
                    .ok()
                    .and_then(|parsed| parsed.as_object().map(extract_compact_target))
            } else {
                None
            }
        })
        .unwrap_or_else(|| extract_compact_target(obj));

    format!("[tool] {name}: {target}")
}

fn extract_compact_target(obj: &Map<String, Value>) -> String {
    for key in [
        "command",
        "cmd",
        "file_path",
        "filepath",
        "path",
        "target_file",
        "target",
        "pattern",
        "query",
    ] {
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

    let mut keys: Vec<&str> = obj
        .keys()
        .map(String::as_str)
        .filter(|k| {
            !matches!(
                *k,
                "type"
                    | "id"
                    | "name"
                    | "tool"
                    | "tool_name"
                    | "content"
                    | "file_content"
                    | "code_content"
                    | "new_string"
                    | "old_string"
            )
        })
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
        .or_else(|| obj.get("response"))
        .or_else(|| obj.get("result"))
        .or_else(|| obj.get("content"))
        .or_else(|| obj.get("stderr"))
        .map(|v| value_preview(v, MAX_PREVIEW_CHARS))
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "completed".to_string());

    format!("[result] {label} (status={status}): {preview}")
}

fn extract_error_message(obj: &Map<String, Value>) -> String {
    for key in ["short_error", "message", "error", "detail", "reason"] {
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
    if let Some(res) = obj
        .get("result")
        .or_else(|| obj.get("response"))
        .or_else(|| obj.get("summary"))
    {
        let s = value_preview(res, MAX_PREVIEW_CHARS);
        if !s.is_empty() {
            return s;
        }
    }
    if let Some(st) = obj
        .get("subtype")
        .or_else(|| obj.get("status"))
        .and_then(Value::as_str)
    {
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
            for k in ["short_error", "message", "text", "output", "result"] {
                if let Some(s) = map.get(k).and_then(Value::as_str) {
                    return truncate_single_line(s, max_chars);
                }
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
