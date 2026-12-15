# Issue #45 Design: Local Railway Deploy & LiveKit CLI MCP Tools

## 1. Overview

Add two opt-in, local-CLI-backed operational MCP tool suites to `splitflowd`, following the exact architecture, security, and error-handling conventions of `crates/splitflowd/src/github_tools.rs` (Channel 0):

1. **Railway Ops Tools** (`crates/splitflowd/src/railway_tools.rs`):
   - `railway_deploy`: Fail-closed `main` sync + `railway up --detach` + optional `/health` polling verification.
   - `railway_status`: Read-only `railway status` and optional bounded `railway logs` tail.
   - `railway_variables`: Secret-redacted variable key listing (`list`) and value-redacted variable updates (`set`).
2. **LiveKit Ops Tools** (`crates/splitflowd/src/livekit_tools.rs`):
   - `livekit_project_list`: Secret-redacted `lk project list`.
   - `livekit_room`: Scoped `lk room list`, `lk room participants list <room>`, and `lk room delete <room>`.

## 2. Design Decisions

### DD-45-1: Typed Configuration & Doctor Checks (`config.rs`, `doctor.rs`, `.env.example`)
- Extend `DaemonConfig` with Section 9 fields:
  - `enable_railway_tools: bool` (`SPLITFLOW_ENABLE_RAILWAY_TOOLS`, default `false`)
  - `railway_bin: PathBuf` (`SPLITFLOW_RAILWAY_BIN`, default `"railway"`)
  - `railway_timeout_seconds: u64` (`SPLITFLOW_RAILWAY_TIMEOUT_SECONDS`, default `120`, range `5..=600`)
  - `enable_livekit_tools: bool` (`SPLITFLOW_ENABLE_LIVEKIT_TOOLS`, default `false`)
  - `livekit_bin: PathBuf` (`SPLITFLOW_LIVEKIT_BIN`, default `"lk"`)
  - `livekit_timeout_seconds: u64` (`SPLITFLOW_LIVEKIT_TIMEOUT_SECONDS`, default `30`, range `5..=120`)
- In `doctor.rs` (`check_local_toolchains`):
  - When `enable_railway_tools` is `true`, verify `resolve_executable(&config.railway_bin)` (add to `ok_bins` or `failures`).
  - When `enable_livekit_tools` is `true`, verify `resolve_executable(&config.livekit_bin)` (add to `ok_bins` or `failures`).
- Document Section 9 in `.env.example`.

### DD-45-2: Railway Ops Adapter (`crates/splitflowd/src/railway_tools.rs`)
- Constants & trait:
  - `pub const RAILWAY_TOOL_NAMES: [&str; 3] = ["railway_deploy", "railway_status", "railway_variables"];`
  - `pub fn is_railway_tool_name(name: &str) -> bool`
  - `pub fn build_railway_tool_definitions() -> Vec<Tool>`
  - `pub enum RailwayToolError { InvalidParams(String), Domain(SplitFlowError) }`
  - `#[async_trait] pub trait RailwayOpsAdapter: Send + Sync { async fn execute_railway_tool(&self, tool_name: &str, args: Value) -> Result<Value, RailwayToolError>; }`
  - `pub struct RailwayCliOps` holding `railway_bin: PathBuf`, `repo_roots: Vec<PathBuf>`, `timeout: Duration`.
- Repository resolution & confinement:
  - Validate `repo` with `validate_repo_name` (non-empty, `[A-Za-z0-9._-]`, no leading `-`, no `..`, no `/` or `\`).
  - Resolve `<root>/<repo>` across `repo_roots`, verify `.git` exists, canonicalize both `root` and `<root>/<repo>`, and confirm canonical repo path `starts_with(canonical_root)`.
- Identifier validation:
  - Optional `service` / `environment`: non-empty when present, `<= 128` chars, no leading `-`, no control chars, allowed `[A-Za-z0-9._:@/-]`.
  - Variable keys: `^[A-Za-z_][A-Za-z0-9_]{0,127}$`.
  - Variable values: must not contain `\0`.
- `railway_deploy`:
  - Args: `repo`, `sync_main` (default `true`), `service` (optional), `environment` (optional), `health_url` (optional), `expected_git_sha` (optional), `health_timeout_seconds` (default `90`, range `5..=300`).
  - When `sync_main == true`: run `git status --porcelain`; if stdout is non-empty, fail closed with `RailwayToolError::Domain(SplitFlowError::Worktree(...))`. Otherwise run `git checkout main` and `git pull --ff-only origin main`.
  - Capture `deployed_commit` via `git rev-parse HEAD` (trimmed).
  - Run `railway up --detach` (+ optional `--service`, `--environment`) via `tokio::process::Command::new(&self.railway_bin)` with `Stdio::null()` stdin, `kill_on_drop(true)`, and `self.timeout`.
  - When `health_url` is provided: validate `http(s)://` URL (no userinfo), poll every 5s up to `health_timeout_seconds` using `reqwest::Client` until HTTP 200 JSON has `ok == true` and (if `expected_git_sha` is provided) `gitSha` prefix matches.
  - Return `{ repo, service, environment, synced_main, deployed_commit, stdout_tail, stderr_tail, health_verified, health }`.
- `railway_status`:
  - Args: `repo`, `include_logs` (default `false`), `service` (optional), `environment` (optional), `tail_lines` (default `40`, range `1..=200`).
  - Run `railway status` (with optional `--service` / `--environment` if supported or in repo dir).
  - If `include_logs == true`, run `railway logs --lines <tail_lines>` (bounded by timeout), scrub secrets, and return tail lines.
- `railway_variables`:
  - Args: `repo`, `action` (`"list" | "set"`), `variables` (`Option<BTreeMap<String, String>>`), `service` (optional), `environment` (optional), `skip_deploys` (default `false`).
  - `list`: run `railway variables --json` (parse JSON object keys only; fallback to parsing `KEY=...` lines if plain text) and return ONLY `{ repo, keys: Vec<String>, count: usize }` — NEVER return any raw variable values.
  - `set`: require non-empty `variables` map, validate every key/value, run `railway variable set` with `KEY=VALUE` args (+ `--skip-deploys` when true, + optional `--service` / `--environment`). Scrub every submitted value literal from stdout/stderr/error messages and return ONLY `{ repo, updated_keys: Vec<String>, skip_deploys, success: true }`.

### DD-45-3: LiveKit Ops Adapter (`crates/splitflowd/src/livekit_tools.rs`)
- Constants & trait:
  - `pub const LIVEKIT_TOOL_NAMES: [&str; 2] = ["livekit_project_list", "livekit_room"];`
  - `pub fn is_livekit_tool_name(name: &str) -> bool`
  - `pub fn build_livekit_tool_definitions() -> Vec<Tool>`
  - `pub enum LiveKitToolError { InvalidParams(String), Domain(SplitFlowError) }`
  - `#[async_trait] pub trait LiveKitOpsAdapter: Send + Sync { async fn execute_livekit_tool(&self, tool_name: &str, args: Value) -> Result<Value, LiveKitToolError>; }`
  - `pub struct LiveKitCliOps` holding `livekit_bin: PathBuf`, `timeout: Duration`.
- `livekit_project_list`:
  - Runs `lk project list` via `tokio::process::Command::new(&self.livekit_bin)` with `kill_on_drop(true)` and `self.timeout`.
  - Redacts any secret tokens/columns in output (`redact_sensitive_lines`) before returning `{ output, redacted: true }`.
- `livekit_room`:
  - Args: `action` (`"list" | "participants" | "delete"`), `project` (optional), `room` (required for `"participants"` and `"delete"`).
  - Validate `project` and `room` against safe identifier rules (no leading `-`, no control chars, `<= 128` chars, `[A-Za-z0-9._:@/-]`).
  - Map strictly to `Command::args`:
    - `"list"` -> `["room", "list"]` (+ `["--project", project]`)
    - `"participants"` -> `["room", "participants", "list", room]` (+ `["--project", project]`)
    - `"delete"` -> `["room", "delete", room]` (+ `["--project", project]`)
  - Scrub sensitive patterns in output and return `{ action, project, room, output }`.

### DD-45-4: Gateway Wiring (`state.rs`, `assembly.rs`, `tools.rs`, `lib.rs`, existing tests)
- Add `pub railway_ops: Option<Arc<dyn RailwayOpsAdapter>>` and `pub livekit_ops: Option<Arc<dyn LiveKitOpsAdapter>>` to `GatewayAdapters`.
- Update all existing `GatewayAdapters { ... }` struct literals in `crates/splitflowd/tests/*.rs` to include `railway_ops: None, livekit_ops: None`.
- In `assembly.rs`, instantiate `RailwayCliOps::new(config)` when `config.enable_railway_tools` and `LiveKitCliOps::new(config)` when `config.enable_livekit_tools`.
- In `tools.rs`:
  - Append `build_railway_tool_definitions()` when `enable_railway_tools || railway_ops.is_some()`.
  - Append `build_livekit_tool_definitions()` when `enable_livekit_tools || livekit_ops.is_some()`.
  - Dispatch `is_railway_tool_name` and `is_livekit_tool_name` in `SplitFlowMcpHandler::dispatch_tool`.
- Re-export new modules and public types in `crates/splitflowd/src/lib.rs`.
