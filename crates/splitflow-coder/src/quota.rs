use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use chrono::DateTime;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::process::Command;
use uuid::Uuid;

use crate::config::DEFAULT_MODEL_COOLDOWN_BASE_SECS;

/// Persistent cooldown ledger filename inside `<state_dir>/` (`DD-62-2`, `#54`).
pub const MODEL_COOLDOWNS_FILENAME: &str = "model_cooldowns.json";

/// Maximum exponential-backoff cooldown duration when no explicit upstream reset window is known (`1h`).
pub const DEFAULT_MODEL_COOLDOWN_MAX_SECS: u64 = 3_600;

/// Safety ceiling (`14 days`) applied to parsed upstream reset windows (`Resets in XhYmZs` / `reset_time`).
pub const MAX_UPSTREAM_RESET_COOLDOWN_SECS: u64 = 14 * 86_400;

/// Single persisted cooldown entry in `model_cooldowns.json` (`DD-62-2`, `#54`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CooldownEntry {
    pub cooldown_until_epoch_secs: u64,
    pub consecutive_exhaustions: u32,
    pub reason: String,
    pub updated_at_epoch_secs: u64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct CooldownLedgerFile {
    #[serde(default = "default_ledger_version")]
    version: u32,
    #[serde(default)]
    entries: BTreeMap<String, CooldownEntry>,
}

fn default_ledger_version() -> u32 {
    1
}

/// Canonical key used by [`ModelCooldownLedger`] (`"claude"`, `"gemini"`, `"gpt"`, or lowercased slug).
pub fn canonical_cooldown_key(model_or_group: &str) -> String {
    infer_agy_model_group(model_or_group)
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| model_or_group.trim().to_ascii_lowercase())
}

/// Process-local mutex serializing read-modify-write updates on `model_cooldowns.json` (`DD-62-2`).
fn cooldown_io_mutex() -> &'static Mutex<()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
}

/// Atomic, fail-open `0o600` persistent model cooldown ledger (`DD-62-2`, `#54`).
#[derive(Debug, Clone)]
pub struct ModelCooldownLedger {
    path: PathBuf,
    base_secs: u64,
    max_secs: u64,
}

impl ModelCooldownLedger {
    pub fn new(path: impl Into<PathBuf>, base_secs: u64, max_secs: u64) -> Self {
        let base = base_secs.max(1);
        let max = max_secs.max(base);
        Self {
            path: path.into(),
            base_secs: base,
            max_secs: max,
        }
    }

    pub fn with_default_bounds(path: impl Into<PathBuf>) -> Self {
        Self::new(
            path,
            DEFAULT_MODEL_COOLDOWN_BASE_SECS,
            DEFAULT_MODEL_COOLDOWN_MAX_SECS,
        )
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn now_epoch_secs() -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0)
    }

    fn load_file_fail_open(&self) -> CooldownLedgerFile {
        match fs::symlink_metadata(&self.path) {
            Ok(meta) if meta.file_type().is_symlink() || !meta.is_file() => {
                return CooldownLedgerFile::default();
            }
            Ok(_) => {}
            Err(_) => return CooldownLedgerFile::default(),
        }
        let Ok(bytes) = fs::read(&self.path) else {
            return CooldownLedgerFile::default();
        };
        serde_json::from_slice::<CooldownLedgerFile>(&bytes).unwrap_or_default()
    }

    fn save_file_atomic(&self, ledger: &CooldownLedgerFile) -> std::io::Result<()> {
        if let Ok(meta) = fs::symlink_metadata(&self.path) {
            if meta.file_type().is_symlink() {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "refusing to write symlinked model_cooldowns.json",
                ));
            }
        }
        let Some(parent) = self.path.parent() else {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "model_cooldowns.json has no parent directory",
            ));
        };
        if let Ok(pmeta) = fs::symlink_metadata(parent) {
            if pmeta.file_type().is_symlink() {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "refusing to write model_cooldowns.json inside symlinked directory",
                ));
            }
        } else {
            fs::create_dir_all(parent)?;
        }

        let payload = serde_json::to_vec_pretty(ledger)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
        let tmp_path = parent.join(format!(
            ".{MODEL_COOLDOWNS_FILENAME}.tmp.{}",
            Uuid::new_v4().simple()
        ));

        let res = (|| -> std::io::Result<()> {
            let mut opts = OpenOptions::new();
            opts.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                opts.mode(0o600);
            }
            let mut file = opts.open(&tmp_path)?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                fs::set_permissions(&tmp_path, fs::Permissions::from_mode(0o600))?;
            }
            file.write_all(&payload)?;
            file.sync_all()?;
            drop(file);
            fs::rename(&tmp_path, &self.path)?;
            Ok(())
        })();

        if res.is_err() {
            let _ = fs::remove_file(&tmp_path);
        }
        res
    }

    /// Return all currently active `canonical_key -> cooldown_until_epoch_secs` entries (`> now_epoch_secs`).
    pub fn active_cooldowns(&self, now_epoch_secs: u64) -> BTreeMap<String, u64> {
        let _guard = cooldown_io_mutex()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let ledger = self.load_file_fail_open();
        ledger
            .entries
            .into_iter()
            .filter_map(|(k, v)| {
                (v.cooldown_until_epoch_secs > now_epoch_secs)
                    .then_some((k, v.cooldown_until_epoch_secs))
            })
            .collect()
    }

    /// Record or extend a model/group cooldown upon 429 / `RESOURCE_EXHAUSTED` or `usage --json` depletion.
    pub fn record_exhaustion(
        &self,
        model_or_group: &str,
        explicit_reset_duration_secs: Option<u64>,
        now_epoch_secs: u64,
        reason: &str,
    ) -> CooldownEntry {
        let _guard = cooldown_io_mutex()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let key = canonical_cooldown_key(model_or_group);
        let mut ledger = self.load_file_fail_open();
        let prev_count = ledger
            .entries
            .get(&key)
            .map(|e| e.consecutive_exhaustions)
            .unwrap_or(0);
        let next_count = prev_count.saturating_add(1);

        let duration_secs = match explicit_reset_duration_secs.filter(|&s| s > 0) {
            Some(upstream_secs) => upstream_secs
                .max(self.base_secs)
                .min(MAX_UPSTREAM_RESET_COOLDOWN_SECS),
            None => {
                let shift = next_count.saturating_sub(1).min(16);
                self.base_secs
                    .saturating_mul(1u64 << shift)
                    .min(self.max_secs)
            }
        };

        let new_until = now_epoch_secs.saturating_add(duration_secs);
        let effective_until = ledger
            .entries
            .get(&key)
            .map(|prev| prev.cooldown_until_epoch_secs.max(new_until))
            .unwrap_or(new_until);

        let entry = CooldownEntry {
            cooldown_until_epoch_secs: effective_until,
            consecutive_exhaustions: next_count,
            reason: reason.to_owned(),
            updated_at_epoch_secs: now_epoch_secs,
        };
        ledger.entries.insert(key, entry.clone());
        let _ = self.save_file_atomic(&ledger);
        entry
    }

    /// Clear any persisted cooldown entry for `model_or_group` after a clean `exit 0` completion.
    pub fn record_success(&self, model_or_group: &str) {
        let _guard = cooldown_io_mutex()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let key = canonical_cooldown_key(model_or_group);
        let mut ledger = self.load_file_fail_open();
        if ledger.entries.remove(&key).is_some() {
            let _ = self.save_file_atomic(&ledger);
        }
    }
}

/// Infer the primary canonical Antigravity quota group (`"claude"`, `"gemini"`, or `"gpt"`)
/// from a single model slug (`DD-48-2`).
pub fn infer_agy_model_group(model_slug: &str) -> Option<&'static str> {
    let lower = model_slug.to_ascii_lowercase();
    if lower.contains("claude") {
        Some("claude")
    } else if lower.contains("gemini")
        || lower.contains("neon")
        || lower.contains("hydrogen")
        || lower.contains("carbon")
        || lower.contains("argon")
    {
        Some("gemini")
    } else if lower.contains("gpt") {
        Some("gpt")
    } else {
        None
    }
}

/// Infer ALL canonical quota groups mentioned in a group label such as `"Claude and GPT models"` (`DD-62-2`).
pub fn infer_agy_model_groups_all(label: &str) -> BTreeSet<&'static str> {
    let lower = label.to_ascii_lowercase();
    let mut out = BTreeSet::new();
    if lower.contains("claude") {
        out.insert("claude");
    }
    if lower.contains("gemini")
        || lower.contains("neon")
        || lower.contains("hydrogen")
        || lower.contains("carbon")
        || lower.contains("argon")
    {
        out.insert("gemini");
    }
    if lower.contains("gpt") {
        out.insert("gpt");
    }
    out
}

/// Parse JSON stdout from `agy usage --json` and return exhausted canonical groups mapped to
/// optional RFC 3339 reset epoch seconds (`DD-48-2`, `DD-62-2`).
///
/// Supports both legacy `%` schemas and `agy 1.5.32`'s `command.data.groups[].buckets[]`
/// (`remaining_fraction: 0`, `reset_time: "2026-12-23T03:03:53Z"`, ignoring `disabled: true`).
pub fn parse_agy_usage_exhausted_group_resets(raw_stdout: &str) -> BTreeMap<String, Option<u64>> {
    let trimmed = raw_stdout.trim();
    if trimmed.is_empty() {
        return BTreeMap::new();
    }
    let Ok(root) = serde_json::from_str::<Value>(trimmed) else {
        return BTreeMap::new();
    };

    let mut exhausted = BTreeMap::new();
    let empty_inherited = BTreeSet::new();
    inspect_usage_node(&root, &empty_inherited, &mut exhausted);
    exhausted
}

/// Parse JSON stdout from `agy usage --json` and return canonical model groups that are
/// currently exhausted (`DD-48-2`, `DD-62-2`).
pub fn parse_agy_usage_exhausted_groups(raw_stdout: &str) -> BTreeSet<String> {
    parse_agy_usage_exhausted_group_resets(raw_stdout)
        .into_keys()
        .collect()
}

fn inspect_usage_node(
    node: &Value,
    inherited_groups: &BTreeSet<&'static str>,
    exhausted: &mut BTreeMap<String, Option<u64>>,
) {
    match node {
        Value::Array(items) => {
            for item in items {
                inspect_usage_node(item, inherited_groups, exhausted);
            }
        }
        Value::Object(map) => {
            let own_groups = extract_object_groups(map);
            let effective_groups: BTreeSet<&'static str> = if !own_groups.is_empty() {
                own_groups
            } else {
                inherited_groups.clone()
            };

            if is_entry_exhausted(map) {
                let reset_epoch = extract_reset_epoch_secs(map);
                for group in &effective_groups {
                    let entry = exhausted.entry((*group).to_owned()).or_insert(None);
                    if let Some(ts) = reset_epoch {
                        *entry = Some(entry.map_or(ts, |prev| prev.max(ts)));
                    }
                }
            }

            for (key, value) in map {
                if !value.is_object() && !value.is_array() {
                    continue;
                }
                let key_groups = infer_agy_model_groups_all(key);
                let child_groups = if !key_groups.is_empty() {
                    key_groups
                } else {
                    effective_groups.clone()
                };
                inspect_usage_node(value, &child_groups, exhausted);
            }
        }
        _ => {}
    }
}

fn extract_object_groups(map: &serde_json::Map<String, Value>) -> BTreeSet<&'static str> {
    let mut groups = BTreeSet::new();

    for key in ["group", "group_name", "model_group", "name", "label", "family"] {
        if let Some(s) = map.get(key).and_then(Value::as_str) {
            groups.extend(infer_agy_model_groups_all(s));
        }
    }

    if let Some(models_val) = map.get("models") {
        match models_val {
            Value::String(s) => {
                groups.extend(infer_agy_model_groups_all(s));
            }
            Value::Array(items) => {
                for item in items {
                    if let Some(s) = item.as_str() {
                        groups.extend(infer_agy_model_groups_all(s));
                    }
                }
            }
            _ => {}
        }
    }

    groups
}

fn extract_reset_epoch_secs(map: &serde_json::Map<String, Value>) -> Option<u64> {
    for key in ["reset_time", "resets_at", "reset_at"] {
        if let Some(raw) = map.get(key).and_then(Value::as_str) {
            if let Ok(dt) = DateTime::parse_from_rfc3339(raw.trim()) {
                let ts = dt.timestamp();
                if ts > 0 {
                    return Some(ts as u64);
                }
            }
        }
    }
    None
}

fn is_entry_exhausted(map: &serde_json::Map<String, Value>) -> bool {
    // Ignore explicitly disabled windows (e.g. agy 1.5.32 `"disabled": true, "remaining_fraction": 1`).
    if map.get("disabled").and_then(Value::as_bool) == Some(true) {
        return false;
    }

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
        "remaining_fraction",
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

/// Result of `agy usage --json` startup preflight (`DD-48-2`, `DD-62-2`, `DD-44-03`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AgyPreflightOutcome {
    pub exhausted_group_resets: BTreeMap<String, Option<u64>>,
    pub exhausted_groups: BTreeSet<String>,
    pub auth_error: Option<String>,
}

/// Run a bounded, 0-token `agy usage --json` preflight probe (no shell) capturing both
/// exhausted quota groups with optional reset timestamps (on exit `0`) and unambiguous
/// authentication expiry errors (on non-zero exit) (`DD-48-2`, `DD-62-2`, `DD-44-03`).
///
/// Always fails open (`exhausted_groups = ∅, auth_error = None`) on spawn error, timeout,
/// empty output, or unrecognized non-zero exit diagnostics.
pub async fn probe_agy_preflight(
    agy_bin: &Path,
    cwd: &Path,
    env: &BTreeMap<String, String>,
    timeout: Duration,
) -> AgyPreflightOutcome {
    let mut cmd = Command::new(agy_bin);
    cmd.args(["usage", "--json"])
        .current_dir(cwd)
        .envs(env)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);

    let Ok(child) = cmd.spawn() else {
        return AgyPreflightOutcome::default();
    };

    let Ok(Ok(output)) = tokio::time::timeout(timeout, child.wait_with_output()).await else {
        return AgyPreflightOutcome::default();
    };

    let stdout = String::from_utf8_lossy(&output.stdout);
    if output.status.success() {
        let resets = parse_agy_usage_exhausted_group_resets(&stdout);
        let groups = resets.keys().cloned().collect();
        return AgyPreflightOutcome {
            exhausted_group_resets: resets,
            exhausted_groups: groups,
            auth_error: None,
        };
    }

    let stderr = String::from_utf8_lossy(&output.stderr);
    let mut lines: Vec<String> = stderr.lines().map(ToOwned::to_owned).collect();
    lines.extend(stdout.lines().map(ToOwned::to_owned));
    AgyPreflightOutcome {
        exhausted_group_resets: BTreeMap::new(),
        exhausted_groups: BTreeSet::new(),
        auth_error: crate::diagnostics::extract_auth_expired_detail(&lines),
    }
}

/// Run a bounded, 0-token `agy usage --json` preflight probe (no shell) and return
/// exhausted groups with optional reset timestamps (`DD-48-2`, `DD-62-2`).
pub async fn probe_agy_usage_group_resets(
    agy_bin: &Path,
    cwd: &Path,
    env: &BTreeMap<String, String>,
    timeout: Duration,
) -> BTreeMap<String, Option<u64>> {
    probe_agy_preflight(agy_bin, cwd, env, timeout)
        .await
        .exhausted_group_resets
}

/// Backward-compatible wrapper returning exhausted canonical model groups (`DD-48-2`).
pub async fn probe_agy_exhausted_groups(
    agy_bin: &Path,
    cwd: &Path,
    env: &BTreeMap<String, String>,
    timeout: Duration,
) -> BTreeSet<String> {
    probe_agy_preflight(agy_bin, cwd, env, timeout)
        .await
        .exhausted_groups
}

/// Complete resolution output combining persistent [`ModelCooldownLedger`] and `agy usage --json` (`DD-62-2`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedAgyModelPlan {
    pub candidates: Vec<Option<String>>,
    pub cooldown_skipped: Vec<String>,
    pub preflight_skipped: Vec<String>,
    pub fail_open_earliest: bool,
}

/// Check whether `agy usage --json` subprocess preflight is still worthwhile after checking
/// active local cooldowns (`DD-62-2`, `#54` AC1).
///
/// Returns `false` (`0ms` skip) when `spec_model_hint` is set, `config_chain.len() <= 1`,
/// or active local cooldowns already leave `<= 1` uncooled candidate in `config_chain`.
pub fn should_run_usage_preflight(
    spec_model_hint: Option<&str>,
    config_chain: &[String],
    active_cooldowns: &BTreeMap<String, u64>,
) -> bool {
    if spec_model_hint.is_some() || config_chain.len() <= 1 {
        return false;
    }
    let uncooled_count = config_chain
        .iter()
        .filter(|m| !active_cooldowns.contains_key(&canonical_cooldown_key(m)))
        .count();
    uncooled_count > 1
}

/// Resolve the ordered candidate model list combining local persistent cooldowns and
/// optional `agy usage --json` exhausted groups (`DD-62-2`, `#54`).
///
/// When every model in `config_chain` is cooled down / exhausted, fails open by selecting
/// the candidate with the earliest `cooldown_until_epoch_secs` (tie-breaking by chain order).
pub fn resolve_agy_candidates_with_cooldown(
    spec_model_hint: Option<&str>,
    config_chain: &[String],
    active_cooldowns: &BTreeMap<String, u64>,
    usage_exhausted_groups: &BTreeSet<String>,
) -> ResolvedAgyModelPlan {
    if let Some(model) = spec_model_hint {
        return ResolvedAgyModelPlan {
            candidates: vec![Some(model.to_owned())],
            cooldown_skipped: Vec::new(),
            preflight_skipped: Vec::new(),
            fail_open_earliest: false,
        };
    }

    if config_chain.is_empty() {
        return ResolvedAgyModelPlan {
            candidates: vec![None],
            cooldown_skipped: Vec::new(),
            preflight_skipped: Vec::new(),
            fail_open_earliest: false,
        };
    }

    if config_chain.len() == 1 {
        return ResolvedAgyModelPlan {
            candidates: vec![Some(config_chain[0].clone())],
            cooldown_skipped: Vec::new(),
            preflight_skipped: Vec::new(),
            fail_open_earliest: false,
        };
    }

    let mut kept = Vec::with_capacity(config_chain.len());
    let mut cooldown_skipped = Vec::new();
    let mut preflight_skipped = Vec::new();

    for model in config_chain {
        let key = canonical_cooldown_key(model);
        if active_cooldowns.contains_key(&key) {
            cooldown_skipped.push(model.clone());
            continue;
        }
        let in_exhausted_usage = infer_agy_model_group(model)
            .map(|g| usage_exhausted_groups.contains(g))
            .unwrap_or(false);
        if in_exhausted_usage {
            preflight_skipped.push(model.clone());
            continue;
        }
        kept.push(Some(model.clone()));
    }

    if kept.is_empty() {
        // Fail-Open (`#54` AC3): if local cooldowns exist, pick the earliest-expiring model first;
        // if all exhausted came purely from `usage --json` with no cooldown timestamps, preserve full chain.
        if !active_cooldowns.is_empty() {
            let mut ordered: Vec<(usize, u64, String)> = config_chain
                .iter()
                .enumerate()
                .map(|(idx, m)| {
                    let until = active_cooldowns
                        .get(&canonical_cooldown_key(m))
                        .copied()
                        .unwrap_or(0);
                    (idx, until, m.clone())
                })
                .collect();
            ordered.sort_by_key(|(idx, until, _)| (*until, *idx));
            let earliest = ordered[0].2.clone();
            return ResolvedAgyModelPlan {
                candidates: vec![Some(earliest)],
                cooldown_skipped: Vec::new(),
                preflight_skipped: Vec::new(),
                fail_open_earliest: true,
            };
        }

        return ResolvedAgyModelPlan {
            candidates: config_chain.iter().cloned().map(Some).collect(),
            cooldown_skipped: Vec::new(),
            preflight_skipped: Vec::new(),
            fail_open_earliest: true,
        };
    }

    ResolvedAgyModelPlan {
        candidates: kept,
        cooldown_skipped,
        preflight_skipped,
        fail_open_earliest: false,
    }
}

/// Legacy pure resolver kept 100% backward-compatible (`DD-48-2`).
pub fn resolve_agy_candidate_models(
    spec_model_hint: Option<&str>,
    config_chain: &[String],
    exhausted_groups: &BTreeSet<String>,
) -> (Vec<Option<String>>, Vec<String>) {
    let plan = resolve_agy_candidates_with_cooldown(
        spec_model_hint,
        config_chain,
        &BTreeMap::new(),
        exhausted_groups,
    );
    (plan.candidates, plan.preflight_skipped)
}

/// Parse an upstream reset window such as `"Resets in 146h46m21s."` or `"Resets in 45m10s"`
/// from raw stdout/stderr lines (`DD-62-2`, `#54`).
pub fn parse_quota_reset_duration_secs(lines: &[String]) -> Option<u64> {
    for line in lines {
        if let Some(secs) = parse_reset_in_text(line) {
            return Some(secs);
        }
    }
    None
}

fn parse_reset_in_text(text: &str) -> Option<u64> {
    let lower = text.to_ascii_lowercase();
    let idx = lower.find("resets in ")?;
    let after = lower[idx + "resets in ".len()..].trim_start();

    let mut total_secs: u64 = 0;
    let mut current_num: u64 = 0;
    let mut has_digits = false;
    let mut matched_unit = false;

    for ch in after.chars() {
        if let Some(d) = ch.to_digit(10) {
            current_num = current_num.saturating_mul(10).saturating_add(d as u64);
            has_digits = true;
        } else if has_digits && matches!(ch, 'd' | 'h' | 'm' | 's') {
            let mult = match ch {
                'd' => 86_400,
                'h' => 3_600,
                'm' => 60,
                's' => 1,
                _ => unreachable!(),
            };
            total_secs = total_secs.saturating_add(current_num.saturating_mul(mult));
            current_num = 0;
            has_digits = false;
            matched_unit = true;
        } else if ch.is_ascii_whitespace() && matched_unit && !has_digits {
            continue;
        } else {
            break;
        }
    }

    (matched_unit && total_secs > 0).then_some(total_secs)
}

const IGNORED_STREAM_EVENT_TYPES: &[&str] = &[
    "tool_result",
    "tool_use",
    "function_call",
    "functioncall",
    "function_response",
    "functionresponse",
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

pub(crate) const ERROR_BEARING_FIELDS: &[&str] = &[
    "short_error",
    "error",
    "message",
    "status",
    "code",
    "error_code",
    "detail",
    "reason",
    "result",
];

fn text_matches_quota_markers(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    if lower.contains("resource_exhausted")
        || lower.contains("resourceexhausted")
        || lower.contains("third-party quota reached")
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

pub(crate) fn is_engine_error_event(map: &serde_json::Map<String, Value>) -> bool {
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

    if map.contains_key("short_error") || map.get("error_code").and_then(Value::as_u64) == Some(429)
    {
        return true;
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

pub(crate) fn collect_json_scalar_texts(value: &Value, out: &mut Vec<String>) {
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
/// iff an unambiguous quota/capacity exhaustion error is present (`DD-48-2`, `DD-62-2`).
pub fn is_quota_exhausted_output(lines: &[String]) -> bool {
    for line in lines {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let maybe_json = if trimmed.len() >= 10 && trimmed[..10].eq_ignore_ascii_case("agy_error:") {
            trimmed[10..].trim()
        } else {
            trimmed
        };
        if let Ok(Value::Object(map)) = serde_json::from_str::<Value>(maybe_json) {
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
    use std::os::unix::fs::PermissionsExt;
    use tempfile::TempDir;

    use super::*;

    #[test]
    fn infer_model_groups_and_usage_json_variants() {
        assert_eq!(infer_agy_model_group("claude-opus-5-5-high"), Some("claude"));
        assert_eq!(infer_agy_model_group("gemini-4-neon-high"), Some("gemini"));
        assert_eq!(infer_agy_model_group("hydrogen-pro"), Some("gemini"));
        assert_eq!(infer_agy_model_group("carbon-flash"), Some("gemini"));
        assert_eq!(
            infer_agy_model_group("gemini-pro-orchestrator-argon"),
            Some("gemini")
        );
        assert_eq!(infer_agy_model_group("gpt-5-codex"), Some("gpt"));
        assert_eq!(infer_agy_model_group("custom-local-llm"), None);

        let arr_json = r#"[{"group":"Claude","exhausted":true},{"group":"Gemini","remaining_percent":80}]"#;
        assert_eq!(
            parse_agy_usage_exhausted_groups(arr_json),
            BTreeSet::from(["claude".to_string()])
        );

        let map_json = r#"{"claude":{"windows":[{"label":"5-hour","used_percent":100}]},"gemini":{"remaining":12}}"#;
        assert_eq!(
            parse_agy_usage_exhausted_groups(map_json),
            BTreeSet::from(["claude".to_string()])
        );

        assert!(parse_agy_usage_exhausted_groups("not json").is_empty());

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

        let (explicit, exp_skipped) = resolve_agy_candidate_models(
            Some("claude-opus-5-5-high"),
            &chain,
            &BTreeSet::from(["claude".to_string()]),
        );
        assert_eq!(explicit, vec![Some("claude-opus-5-5-high".to_string())]);
        assert!(exp_skipped.is_empty());
    }

    /// `TC-62-02` (Part 1): Real `agy 1.5.32` `usage --json`, `Resets in 146h46m21s`, and `ModelCooldownLedger`.
    #[test]
    fn tc_62_02_agy_1_5_32_usage_reset_duration_and_persistent_cooldown_ledger() {
        // 1. Real verbatim agy 1.5.32 usage --json payload
        let real_agy_1532 = r#"{
            "status":"SUCCESS",
            "command":{
                "name":"usage",
                "data":{
                    "groups":[
                        {
                            "name":"Gemini Models",
                            "buckets":[
                                {"id":"gemini-weekly","remaining_fraction":0.5668,"reset_time":"2026-12-19T21:51:18Z"},
                                {"id":"gemini-5h","remaining_fraction":0.9918,"reset_time":"2026-12-17T05:17:37Z"}
                            ]
                        },
                        {
                            "name":"Claude and GPT models",
                            "buckets":[
                                {"id":"3p-weekly","remaining_fraction":0,"reset_time":"2026-12-23T03:03:53Z"},
                                {"id":"3p-5h","disabled":true,"remaining_fraction":1}
                            ]
                        }
                    ]
                }
            }
        }"#;
        let resets = parse_agy_usage_exhausted_group_resets(real_agy_1532);
        assert!(resets.contains_key("claude"), "claude must be exhausted: {resets:?}");
        assert!(resets.contains_key("gpt"), "gpt must be exhausted: {resets:?}");
        assert!(!resets.contains_key("gemini"), "gemini must NOT be exhausted: {resets:?}");
        assert_eq!(
            resets.get("claude").copied().flatten(),
            Some(
                DateTime::parse_from_rfc3339("2026-12-23T03:03:53Z")
                    .unwrap()
                    .timestamp() as u64
            )
        );

        // 2. AGY_ERROR `Resets in 146h46m21s.` exact arithmetic oracle: 146*3600 + 46*60 + 21 = 528381
        let agy_err_lines = vec![
            r#"AGY_ERROR: {"short_error":"RESOURCE_EXHAUSTED (code 429): Third-party quota reached. Please switch to Gemini models. Resets in 146h46m21s.","status":"RESOURCE_EXHAUSTED","error_code":429}"#.to_string(),
        ];
        assert!(is_quota_exhausted_output(&agy_err_lines));
        assert_eq!(
            parse_quota_reset_duration_secs(&agy_err_lines),
            Some(146 * 3600 + 46 * 60 + 21)
        );

        // 3. Persistent 0o600 atomic ledger, exponential backoff, corrupt JSON self-heal, and earliest-expiry Fail-Open
        let tmp = TempDir::new().unwrap();
        let ledger_path = tmp.path().join(MODEL_COOLDOWNS_FILENAME);

        // Seed corrupt JSON -> fails open without panic and heals on write
        fs::write(&ledger_path, "{corrupt json").unwrap();
        let ledger = ModelCooldownLedger::new(&ledger_path, 300, 1200);
        assert!(ledger.active_cooldowns(1_000).is_empty());

        let e1 = ledger.record_exhaustion("claude-opus-5-5-high", None, 1_000, "429");
        assert_eq!(e1.cooldown_until_epoch_secs, 1_300);
        assert_eq!(e1.consecutive_exhaustions, 1);
        let mode = fs::metadata(&ledger_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);

        // Second consecutive exhaustion without explicit reset doubles to 600s, third caps at 1200s
        let e2 = ledger.record_exhaustion("claude-opus-5-5-high", None, 1_301, "429");
        assert_eq!(e2.cooldown_until_epoch_secs, 1_901);
        assert_eq!(e2.consecutive_exhaustions, 2);
        let e3 = ledger.record_exhaustion("claude-opus-5-5-high", None, 2_000, "429");
        assert_eq!(e3.cooldown_until_epoch_secs, 3_200);

        // Reload from fresh ledger instance (simulating daemon restart)
        let reloaded = ModelCooldownLedger::new(&ledger_path, 300, 1200);
        let active = reloaded.active_cooldowns(2_500);
        assert_eq!(active.get("claude"), Some(&3_200));

        let chain = vec![
            "claude-opus-5-5-high".to_string(),
            "gemini-4-neon-high".to_string(),
        ];
        assert!(
            !should_run_usage_preflight(None, &chain, &active),
            "must skip agy usage --json subprocess when only 1 uncooled candidate remains"
        );
        let plan = resolve_agy_candidates_with_cooldown(None, &chain, &active, &BTreeSet::new());
        assert_eq!(plan.candidates, vec![Some("gemini-4-neon-high".to_string())]);
        assert_eq!(plan.cooldown_skipped, vec!["claude-opus-5-5-high".to_string()]);
        assert!(!plan.fail_open_earliest);

        // All-cooled Fail-Open picks earliest-expiring candidate (gemini expires at 2_700 < claude 3_200)
        reloaded.record_exhaustion("gemini-4-neon-high", Some(200), 2_500, "rpm");
        let both_active = reloaded.active_cooldowns(2_600);
        let fail_open_plan =
            resolve_agy_candidates_with_cooldown(None, &chain, &both_active, &BTreeSet::new());
        assert!(fail_open_plan.fail_open_earliest);
        assert_eq!(
            fail_open_plan.candidates,
            vec![Some("gemini-4-neon-high".to_string())]
        );

        // Clean completion clears cooldown immediately
        reloaded.record_success("gemini-4-neon-high");
        assert!(!reloaded.active_cooldowns(2_600).contains_key("gemini"));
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
    }
}
