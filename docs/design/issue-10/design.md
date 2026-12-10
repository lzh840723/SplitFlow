# Issue #10 Detailed Design — `splitflowd` Core Gateway Skeleton

- **Issue**: `#10` — `feat(splitflowd): Axum + RMCP Streamable HTTP 网关骨架、安全配置校验与三通道 8 工具路由注册`
- **Target Crate**: `crates/splitflowd`
- **Baseline Commit**: `c2cd9b886ac6fd07495a92d47a27e9cf1e3d3935`
- **Status**: Frozen (`dplan`)

---

## 1. Scope & File Boundary

### 1.1 Allowed Paths (`allowed_paths`)
- `Cargo.toml` (add workspace HTTP/MCP dependencies for `splitflowd`)
- `crates/splitflowd/Cargo.toml`
- `crates/splitflowd/src/lib.rs`
- `crates/splitflowd/src/main.rs`
- `crates/splitflowd/src/config.rs`
- `crates/splitflowd/src/state.rs`
- `crates/splitflowd/src/tools.rs`
- `crates/splitflowd/src/auth_middleware.rs`
- `crates/splitflowd/src/mcp_router.rs`
- `crates/splitflowd/src/shutdown.rs`

### 1.2 Frozen Read-Only Dependencies (Strictly Forbidden to Modify)
- `crates/splitflow-core/**`
- `contracts/mcp-tools.schema.json`
- `.env.example`
- `docs/design/**`

---

## 2. Requirements Mapping (`REQ`)

| REQ ID | Source AC | Summary |
| :--- | :--- | :--- |
| `REQ-1` | AC-1 | Thread-safe typed configuration loader (`config.rs`) covering `.env.example`, secret redaction, and fail-closed `IpAddr::is_loopback()` (`127.0.0.1` / `::1`) + public-ingress guardrails. |
| `REQ-2` | AC-2 | `axum` + `rmcp` Streamable HTTP (`/mcp`) router registering all 8 three-channel MCP tools with strict schema and parameter parity against `contracts/mcp-tools.schema.json`. |
| `REQ-3` | AC-3 | RFC 9728 Protected Resource Metadata endpoints (with canonical `config.mcp_path` resource alignment), anti-rebinding `Origin` guard, Bearer token verification middleware (`401 Unauthorized` + `WWW-Authenticate`), and `Mcp-Session-Id` principal binding. |
| `REQ-4` | AC-4 | Graceful shutdown coordinator (`SIGINT` / `SIGTERM`) draining HTTP requests, reclaiming active tracked jobs via `JobSupervisor::stop(job_id, "daemon_shutdown")`, and executing optional shutdown hooks. |
| `REQ-5` | AC-5 | Deterministic in-memory unit and HTTP wire tests with Mock adapters verifying all 8 MCP tools, schema alignment, `CoderTaskSpec::validate_contract()` rejection, `401` interception, custom `mcp_path` discovery parity, and shutdown cleanup (`cargo test -p splitflowd`). |

---

## 3. Detailed Design Decisions (`DD`)

### `DD-1`: Thread-Safe Fail-Closed Configuration (`config.rs`)
- **Pure Lookup Parsing (`DaemonConfig::from_lookup`)**:
  - Implement `DaemonConfig::from_lookup<F>(get: F) -> SplitFlowResult<Self> where F: Fn(&str) -> Option<String>` plus `DaemonConfig::from_env()` (calling `std::env::var`) so parallel unit tests never mutate process-global `std::env::set_var`.
- **Mapped `.env.example` Fields & Fail-Closed Rules**:
  1. **Gateway Binding (Section 1)**:
     - `bind_ip: IpAddr` from `SPLITFLOW_HOST` (default `"127.0.0.1"`): parse strictly as `IpAddr` (reject hostnames) and enforce `ip.is_loopback()`; any non-loopback address (`0.0.0.0`, `::`, LAN IP) returns `Err(SplitFlowError::NonLoopbackBindForbidden(raw))`.
     - `port: u16` from `SPLITFLOW_PORT` (default `8765`): reject `0` or non-numeric strings in config parsing with `SplitFlowError::ContractViolation` (ephemeral `127.0.0.1:0` listeners in tests bind a `tokio::net::TcpListener` directly and pass it to the server runner).
     - `mcp_path: String` from `SPLITFLOW_MCP_PATH` (default `"/mcp"`): must start with `'/'`, `len() > 1`, must not end with `'/'`, must not contain whitespace/`'?'`/`'#'`, and must not start with `"/.well-known"`.
     - `state_dir: PathBuf` from `SPLITFLOW_STATE_DIR` (default `"~/.splitflow/jobs"`): expand leading `~/` using looked-up `HOME` (fail closed if `~/` is used when `HOME` is unset/empty).
  2. **Ingress & Auth Guardrails (Sections 2 & 3)**:
     - `ingress_mode: IngressMode` (`Tailscale | Cloudflare | VpsRelay | Local`, default `Tailscale`; unknown values fail closed).
     - `public_base_url: String` from `SPLITFLOW_PUBLIC_BASE_URL`: strip trailing `'/'`; reject query/fragment/user-info. When `ingress_mode != IngressMode::Local`, `public_base_url` is mandatory and MUST use `https://`. When `ingress_mode == IngressMode::Local`, default to `format!("http://{}:{port}", bind_ip_formatted)` if unset, permitting `https://` or loopback `http://` (`127.0.0.1`, `[::1]`, `localhost`).
     - `auth_provider: AuthProviderKind` (`GitHubOAuth | Oidc | LocalBearerDevOnly`, default `GitHubOAuth`): if `auth_provider == LocalBearerDevOnly && ingress_mode != IngressMode::Local`, fail closed immediately with `SplitFlowError::ContractViolation`.
     - Secret fields (`github_oauth_client_secret`, `jwt_signing_secret`) are wrapped in a `RedactedSecret` newtype whose `fmt::Debug` prints `"[REDACTED]"`.
  3. **Channels 1–3 & Notifications (Sections 4–7)**:
     - `repo_roots: Vec<PathBuf>` from `SPLITFLOW_REPO_ROOTS` (comma-separated, trimmed, `~/` expanded; must resolve to at least 1 non-empty path, default `["~/Projects", "~/Workspace"]`).
     - `worktree_prefix: String` from `SPLITFLOW_WORKTREE_PREFIX` (default `"../{repo}-wt-{issue}"`; must contain both `"{repo}"` and `"{issue}"`).
     - `workflow_checker_bin: Option<PathBuf>` (`SPLITFLOW_WORKFLOW_CHECKER_BIN`, empty -> `None`).
     - `default_verifier: DefaultVerifierKind` (`CdpProbe | MacosGeminiGui`, default `CdpProbe`), `probe_timeout_seconds: u64` (`1..=3600`, default `180`), `enable_macos_gemini_bridge: bool` (default `false`), `macos_gemini_app_name: String` (non-empty, default `"Gemini"`).
     - `default_coder_engine: CoderEngineKind` (default `Agy`), `agy_bin: PathBuf` (non-empty, default `"/usr/local/bin/agy"`), `coder_max_runtime_seconds: u64` (`1..=7200`, default `900`), `require_frozen_spec: bool` (default `true`; must be `true` whenever `ingress_mode != IngressMode::Local`).
     - `notify_provider: NotifyProviderKind` (`None | Webhook | LineMessagingApi | Telegram`, default `None`), `notify_webhook_url: Option<String>` (required and valid `http(s)://` URL when `notify_provider == Webhook`).

### `DD-2`: Dependency Injection Container & Worktree/Job State Registry (`state.rs`)
- **`GatewayAdapters` Struct**:
  ```rust
  pub struct GatewayAdapters {
      pub auth_guard: Arc<dyn AuthGuardAdapter>,
      pub workspace_manager: Arc<dyn WorkspaceManagerAdapter>,
      pub probe_verifier: Arc<dyn LocalVerifierAdapter>,
      pub gui_verifier: Arc<dyn LocalVerifierAdapter>,
      pub coder_engines: BTreeMap<CoderEngineKind, Arc<dyn CoderEngineAdapter>>,
      pub job_supervisor: Arc<dyn JobSupervisor>,
      pub notification_hook: Arc<dyn NotificationHookAdapter>,
      pub shutdown_hook: Option<Arc<dyn ShutdownHook>>,
  }
  ```
  - Keeping separate `probe_verifier` (Track A `run_integration_probe`) and `gui_verifier` (Track B `dispatch_local_gemini_gui`) slots plus a `coder_engines` map keyed by `CoderEngineKind` allows concurrent wiring of Track A (#14), Track B (#15), and multi-CLI coding adapters (#13) without modifying `splitflow-core`.
- **Prepared Worktree Context Registry**:
  - `GatewayState` maintains `prepared_worktrees: RwLock<BTreeMap<(String, u64), WorktreeContext>>`.
  - `workspace_prepare` upserts `(repo.clone(), issue_number) -> WorktreeContext`; `workspace_cleanup` removes `(repo, issue_number)` upon successful cleanup.
  - Channel 2 & Channel 3 tools (`run_integration_probe`, `dispatch_local_gemini_gui`, `dispatch_coder_job`) look up `(repo, issue_number)` in `prepared_worktrees`. On cache miss (including post-restart state before re-preparation), `GatewayState` fails closed with `SplitFlowError::Worktree`, prompting the Cloud Brain to run the idempotent 0-token `workspace_prepare` tool rather than fabricating placeholder `branch_name` or `base_commit` values.
- **Active Job Tracker**:
  - `GatewayState` maintains `active_jobs: Mutex<BTreeSet<String>>` (capped at `1024` entries).
  - Every `job_id` returned by `run_integration_probe`, `dispatch_local_gemini_gui`, or `dispatch_coder_job` is inserted into `active_jobs`.
  - When `poll_job` observes a terminal `JobStatus` (`Succeeded | Failed | Stopped | TimedOut`) or `stop_job` succeeds, `job_id` is removed from `active_jobs`.

### `DD-3`: Three-Channel 8-Tool Dispatcher & Error Mapping (`tools.rs`)
- **Exact Wire Parity with `contracts/mcp-tools.schema.json`**:
  - Define 8 `#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]` request structs matching every property name, `default`, required list, and enum in `contracts/mcp-tools.schema.json`:
    1. `WorkspacePrepareArgs`: `repo: String`, `issue_number: u64`, `branch: String`, `#[serde(default = "default_true")] install_deps: bool`.
    2. `WorkspaceInspectArgs`: `repo: String`, `issue_number: Option<u64>`, `log_relpath: Option<String>`, `#[serde(default = "default_inspect_tail")] tail_lines: usize` (default `50`).
    3. `WorkspaceCleanupArgs`: `repo: String`, `issue_number: u64`, `#[serde(default = "default_true")] sync_main: bool`.
    4. `RunIntegrationProbeArgs`: `repo: String`, `issue_number: u64`, `runtime_kind: AppRuntimeKind`, `#[serde(default)] routes_or_scenarios: Vec<String>`, `#[serde(default = "default_true")] capture_screenshots: bool`.
    5. `DispatchLocalGeminiGuiArgs`: `repo: String`, `issue_number: u64`, `test_playbook: String`.
    6. `DispatchCoderJobArgs`: `repo: String`, `issue_number: u64`, `spec_path: String`, `allowed_paths: Vec<String>`, `instruction: String`, `#[serde(default)] engine: WireCoderEngine` (where `WireCoderEngine` has strictly the 3 schema variants `agy | claude | codex`, defaulting to `agy`, and converts to `CoderEngineKind`).
    7. `PollJobArgs`: `job_id: String`, `#[serde(default = "default_poll_tail")] tail_lines: usize` (default `40`).
    8. `StopJobArgs`: `job_id: String`, `#[serde(default = "default_stop_reason")] reason: String` (default `"user_requested"`).
- **Gateway Input & Contract Validation Rules**:
  - **Protocol / Parameter Violations -> JSON-RPC `-32602` (`Invalid params`)**:
    - Any `issue_number == 0` (violating `minimum: 1`), `tail_lines > 200` (violating `maximum: 200`), blank `repo` / `branch` / `job_id` / `test_playbook` / `reason`, or `CoderTaskSpec::validate_contract()` returning `Err(SplitFlowError::ContractViolation(_))`.
    - Crucially, in `dispatch_coder_job`, `CoderTaskSpec::validate_contract()` is evaluated **before** worktree lookup or engine lookup so malformed/escaping `allowed_paths` or `docs/design/` overlaps are deterministically rejected with JSON-RPC `-32602` at the gateway perimeter.
  - **Operational / Domain Failures -> MCP `CallToolResult` (`isError: true`)**:
    - Missing prepared worktree (`SplitFlowError::Worktree`), disabled Track B bridge (`!config.enable_macos_gemini_bridge` -> `SplitFlowError::Unsupported`), unregistered `CoderEngineKind` (`SplitFlowError::Unsupported`), unknown `job_id` (`SplitFlowError::JobNotFound`), `Verifier`, `ProcessSupervision`, or `Io` errors return structured JSON error payloads inside `CallToolResult` with `is_error = Some(true)` so the Cloud Brain can self-recover (e.g., call `workspace_prepare` or switch from Track B to Track A).

### `DD-4`: Streamable HTTP `/mcp` Router, RFC 9728 Metadata & Auth/Session Guard (`auth_middleware.rs`, `mcp_router.rs`)
- **MCP Transport Wiring**:
  - Use `rmcp` (`features = ["server", "transport-streamable-http-server", "macros"]`) implementing `ServerHandler` + `#[tool_router]` (or equivalent `rmcp` `ServerHandler` `list_tools` / `call_tool` implementation) backed by `StreamableHttpService` and `LocalSessionManager`, mounted at `config.mcp_path` inside `axum::Router`.
  - Align `axum` crate version in root `Cargo.toml` directly with `rmcp`'s `axum`/`http 1.x` dependency tree so `StreamableHttpService` nests cleanly without duplicate `http_body` trait mismatches.
- **Unauthenticated RFC 9728 Metadata Routes & Canonical `resource` Alignment**:
  - Mount `GET /.well-known/oauth-protected-resource` AND path-suffixed `GET /.well-known/oauth-protected-resource{mcp_path}` (per RFC 9728 Section 3.1, e.g. `/.well-known/oauth-protected-resource/mcp` or `/.well-known/oauth-protected-resource/v1/mcp`).
  - Because `splitflow_core::AuthGuardAdapter::oauth_protected_resource_metadata(&self, public_base_url: &str)` accepts only `public_base_url` (and adapters such as `splitflow-auth` default `"resource"` to `"<base>/mcp"`), the gateway metadata handler MUST canonicalize the payload against `config.mcp_path` before responding:
    1. Call `let mut meta = auth_guard.oauth_protected_resource_metadata(&config.public_base_url);`.
    2. Require `meta` to be `serde_json::Value::Object(ref mut map)` (if the adapter returns a non-object value, fail closed with HTTP `500 Internal Server Error`).
    3. Overwrite `map.insert("resource".to_string(), serde_json::Value::String(format!("{}{}", config.public_base_url, config.mcp_path)));` so the advertised RFC 9728 `resource` identifier always equals `<public_base_url><mcp_path>` and matches the mounted MCP route and `WWW-Authenticate` challenge URL verbatim, even when `SPLITFLOW_MCP_PATH` is customized.
  - Both routes return `200 OK` (`application/json`) with this canonicalized JSON object.
- **Layered Security Middleware on `config.mcp_path` (applies to `POST`, `GET`, `DELETE`)**:
  1. **`Origin` Anti-Rebinding Check**:
     - Requests without an `Origin` header (standard server-to-server Cloud MCP clients) pass through.
     - If `Origin` is present, parse its `(scheme, host, port)` tuple; reject `"null"`, malformed URLs, or any origin not matching `config.public_base_url` (or loopback `http://127.0.0.1:<port>` / `http://[::1]:<port>` / `http://localhost:<port>` when `ingress_mode == IngressMode::Local`) with **`403 Forbidden`**.
  2. **Bearer Token Verification**:
     - Extract `Authorization` header; parse scheme case-insensitively (`eq_ignore_ascii_case("Bearer")`) followed by ASCII whitespace and a non-empty token without internal whitespace.
     - Missing/malformed header or `auth_guard.verify_bearer_token(token).await` returning `Err(SplitFlowError::Unauthorized(_))` immediately returns **`401 Unauthorized`** with header:
       `WWW-Authenticate: Bearer resource_metadata="<public_base_url>/.well-known/oauth-protected-resource<mcp_path>"`
       and JSON body `{"error":"unauthorized"}` (never echoing the raw token).
     - Any unexpected non-`Unauthorized` error from `verify_bearer_token` fails closed with **`503 Service Unavailable`** without invoking the MCP service.
  3. **`Mcp-Session-Id` Principal Binding**:
     - Maintain a bounded `Mutex<VecDeque<(String, String)>>` / map (max `256` active sessions) binding each `Mcp-Session-Id` header to the authenticated `principal_id` returned by `verify_bearer_token`.
     - If an incoming request carries `Mcp-Session-Id` already bound to a *different* `principal_id`, reject immediately with **`403 Forbidden`** (preventing cross-user session hijacking when multiple users are allowlisted). Remove the binding on `DELETE`.

### `DD-5`: Graceful Shutdown & Active Process-Group Reclamation Hook (`shutdown.rs`, `main.rs`)
- **`ShutdownHook` Trait**:
  ```rust
  #[async_trait]
  pub trait ShutdownHook: Send + Sync {
      async fn on_shutdown(&self) -> SplitFlowResult<()>;
  }
  ```
- **Signal Listener & Drain Sequence (`serve_gateway_with_shutdown`)**:
  - `os_shutdown_signal()` awaits `tokio::select!` over `tokio::signal::ctrl_c()` (`SIGINT`) and `tokio::signal::unix::signal(SignalKind::terminate())` (`SIGTERM`).
  - `serve_gateway_with_shutdown(listener: TcpListener, config: DaemonConfig, adapters: GatewayAdapters, shutdown: F)` drives `axum::serve(listener, router).with_graceful_shutdown(...)`.
  - Once the HTTP server stops accepting connections (or after a bounded HTTP drain timeout of `5s`), `reclaim_active_jobs(&state)` snapshots and clears `state.active_jobs`, calling `adapters.job_supervisor.stop(&job_id, "daemon_shutdown").await` for every active `job_id` (logging and continuing on `JobNotFound`), followed by invoking `shutdown_hook.on_shutdown().await` if present.
- **Fail-Closed Phase 1 Binary Entrypoint (`main.rs`)**:
  - Calls `dotenvy::dotenv().ok()`, builds `DaemonConfig::from_env()?`, binds `TcpListener::bind((config.bind_ip, config.port)).await?`, and runs `serve_gateway_with_shutdown` using fail-closed `UnconfiguredAdapters` (`UnconfiguredAuthGuard` rejects all tokens with `SplitFlowError::Unauthorized("auth guard not wired; complete Phase 4 CLI assembly")`, and tool adapters return `SplitFlowError::Unsupported(...)`), ensuring the standalone Phase 1 daemon binary compiles, enforces loopback binding, serves `401` challenges safely, and exits cleanly on `SIGINT`/`SIGTERM`.
