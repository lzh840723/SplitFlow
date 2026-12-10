# Issue #16 Detailed Design — `splitflowd` Full Adapter Assembly, `doctor`, & `launchd`/Tunnel Deployment Kit

- **Issue**: `#16` — `feat(deploy): splitflowd 全适配器 CLI 装配、doctor 自检命令与 launchd/隧道部署套件`
- **Target Modules**: `crates/splitflowd` & `deploy/`
- **Baseline Commit**: `7671497d0b3828607e275b4668e2d6d188f59c28`
- **Prerequisite Crate Merge**: Execute Stage 3 (`dtask`) after Issue `#15` (`crates/splitflow-verifier-macos`) implementation merges into `main`.
- **Status**: Frozen (`dplan`)

---

## 1. Scope & File Boundary

### 1.1 Allowed Paths (`allowed_paths`)
- `Cargo.toml` (add `clap = { version = "4.5", features = ["derive"] }` and sibling crate path entries `splitflow-auth`, `splitflow-workspace`, `splitflow-supervisor`, `splitflow-coder`, `splitflow-verifier-cdp`, `splitflow-verifier-macos` to `[workspace.dependencies]`)
- `crates/splitflowd/Cargo.toml`
- `crates/splitflowd/src/lib.rs`
- `crates/splitflowd/src/main.rs`
- `crates/splitflowd/src/cli.rs`
- `crates/splitflowd/src/config.rs`
- `crates/splitflowd/src/assembly.rs`
- `crates/splitflowd/src/oauth_routes.rs`
- `crates/splitflowd/src/mcp_router.rs`
- `crates/splitflowd/src/doctor.rs`
- `crates/splitflowd/src/launchd.rs`
- `crates/splitflowd/tests/cli_and_assembly.rs`
- `deploy/README.md`
- `deploy/launchd/com.splitflow.daemon.plist.example`
- `deploy/tunnels/tailscale-funnel.sh`
- `deploy/tunnels/cloudflared-config.yml.example`

### 1.2 Frozen Read-Only Dependencies (Strictly Forbidden to Modify)
- `crates/splitflow-core/**`
- `crates/splitflow-auth/**`
- `crates/splitflow-workspace/**`
- `crates/splitflow-supervisor/**`
- `crates/splitflow-coder/**`
- `crates/splitflow-verifier-cdp/**`
- `crates/splitflow-verifier-macos/**`
- `contracts/mcp-tools.schema.json`
- `.env.example`
- `docs/design/**`

---

## 2. Requirements Mapping (`REQ`)

| REQ ID | Source AC | Summary |
| :--- | :--- | :--- |
| `REQ-1` | AC-1 | `clap`-based CLI (`splitflowd serve`, `doctor`, `print-launchd`, defaulting bare `splitflowd` to `serve`), wiring all real sibling adapters (`SplitFlowAuthGuard`, `GitWorkspaceManager`, `UnixProcessSupervisor`, `HeadlessCoderAdapter`, `CdpProbeVerifier`, `MacOsGeminiGuiVerifier`, `NotificationHookAdapter`) with per-channel state-dir isolation & ownership-aware `CompositeJobSupervisor` routing, and mounting OAuth 2.1 + RFC 8414/9728 + `/healthz` + RMCP `/mcp` endpoints on `127.0.0.1:8765`. |
| `REQ-2` | AC-2 | Structured `splitflowd doctor` self-diagnostic (`--json`, `--offline`, `--env-file`) auditing loopback/ingress security invariants, `SPLITFLOW_REPO_ROOTS` & `SPLITFLOW_STATE_DIR` read/write readiness, local binaries (`git`, coding CLI, optional `tailscale`/`cloudflared`), OAuth config validity (with zero secret leakage), and optional public HTTPS reachability. |
| `REQ-3` | AC-3 & Out-of-Scope | XML-escaped `launchd` plist generator (`splitflowd print-launchd` with optional `--caffeinate` `caffeinate -s` wrapper and explicit `--output` path; stdout by default, never touching `/Library/LaunchDaemons` or `~/Library/LaunchAgents` automatically) plus `deploy/launchd/com.splitflow.daemon.plist.example`. |
| `REQ-4` | AC-4 & Out-of-Scope | Loopback-only (`127.0.0.1:8765`) tunnel deployment templates under `deploy/tunnels/` for **Tailscale Funnel** (`tailscale-funnel.sh`) and **Cloudflare Named Tunnel** (`cloudflared-config.yml.example`), without modifying system Tailscale/Cloudflare configs automatically. |
| `REQ-5` | AC-5 | End-to-end adapter assembly, OAuth + MCP handshake, active coder/probe `stop_job` & shutdown reclamation, `doctor` diagnostics, XML `plist` validation, and full-workspace green test suite (`cargo test --workspace`). |

---

## 3. Detailed Design Decisions (`DD`)

### `DD-1`: `clap` CLI Subcommands & Extended Environment Mapping (`cli.rs`, `config.rs`, `main.rs`)
- **CLI Entrypoint (`SplitFlowCli`)**:
  - `#[command(name = "splitflowd", version, about)]` with `#[command(subcommand)] pub command: Option<CliCommand>` (when `None`, defaults to `CliCommand::Serve { env_file: None }` for backward compatibility):
    1. `Serve { #[arg(long)] env_file: Option<PathBuf> }`
    2. `Doctor { #[arg(long)] env_file: Option<PathBuf>, #[arg(long)] json: bool, #[arg(long)] offline: bool }`
    3. `PrintLaunchd { #[arg(long)] bin_path: Option<PathBuf>, #[arg(long)] working_dir: Option<PathBuf>, #[arg(long)] env_file: Option<PathBuf>, #[arg(long)] log_dir: Option<PathBuf>, #[arg(long)] caffeinate: bool, #[arg(long)] output: Option<PathBuf> }`
- **Explicit `--env-file` Fail-Closed Loader (`load_env_file`)**:
  - When `--env-file Some(path)` is supplied: verify `path` exists and is a regular file via `dotenvy::from_path(&path)` — any missing/unreadable file fails closed immediately with non-zero exit (never silently falling back to ambient env!).
  - When `--env-file None`: load optional `.env` in current working directory via `dotenvy::dotenv().ok()`.
- **Additive `DaemonConfig` Fields (100% Backward-Compatible with Existing `gateway_contract.rs` Tests)**:
  - Extend `DaemonConfig::from_lookup` with optional companion variables needed for full Phase 4 adapter wiring while keeping all existing 21 `.env.example` defaults and existing test helpers valid:
    - `allowed_redirect_uris: Option<String>` (`SPLITFLOW_ALLOWED_REDIRECT_URIS`, comma-separated OAuth redirect URIs for `SplitFlowAuthGuard`)
    - `allowed_client_ids: Option<String>` (`SPLITFLOW_ALLOWED_CLIENT_IDS`)
    - `jwt_ttl_seconds: u64` (`SPLITFLOW_JWT_TTL_SECONDS`, default `3600`, `60..=86400`)
    - `dev_bearer_token: Option<RedactedSecret>` (`SPLITFLOW_DEV_BEARER_TOKEN`, used only when `ingress_mode == Local && auth_provider == LocalBearerDevOnly`)
    - `claude_bin: PathBuf` (`SPLITFLOW_CLAUDE_BIN`, default `"claude"`)
    - `codex_bin: PathBuf` (`SPLITFLOW_CODEX_BIN`, default `"codex"`)
    - `custom_coder_bin: Option<PathBuf>` (`SPLITFLOW_CUSTOM_CODER_BIN`)
    - `notify_bearer_token: Option<RedactedSecret>` (`SPLITFLOW_NOTIFY_BEARER_TOKEN`)
    - `notify_line_to: Option<String>` (`SPLITFLOW_NOTIFY_LINE_TO`)
    - `notify_telegram_chat_id: Option<String>` (`SPLITFLOW_NOTIFY_TELEGRAM_CHAT_ID`)

### `DD-2`: Per-Channel State Partitioning, Real Adapter Graph & Ownership-Aware `CompositeJobSupervisor` (`assembly.rs`)
- **Isolated Per-Channel State Subdirectories (Preventing Cross-Supervisor Disk-Fallback Hijacking)**:
  - Because `StandaloneProbeSupervisor` (`splitflow-verifier-cdp`), `GuiJobSupervisor` (`splitflow-verifier-macos`), and `UnixProcessSupervisor` (`splitflow-supervisor`) each implement a disk fallback reading `<their_state_dir>/<job_id>/snapshot.json` when a `job_id` is absent from their own in-memory table, sharing a single flat `state_dir` would cause `StandaloneProbeSupervisor::stop` / `poll` to read a running coder job's `snapshot.json` off disk without signaling its Unix process group or running stale-job reconciliation!
  - Therefore, `build_production_adapters(&DaemonConfig)` partitions `config.state_dir` into **three disjoint `0o700` channel subdirectories** (verifying none is a symlink):
    - `coder_state_dir = config.state_dir.join("coder")` -> passed exclusively to `UnixProcessSupervisor`
    - `cdp_state_dir = config.state_dir.join("cdp")` -> passed exclusively to `CdpProbeVerifier`
    - `gui_state_dir = config.state_dir.join("gui")` -> passed exclusively to `MacOsGeminiGuiVerifier`
- **`build_production_adapters(&DaemonConfig) -> SplitFlowResult<(GatewayAdapters, Option<Arc<SplitFlowAuthGuard>>)>`**:
  1. **Notification Hook (`NotificationHookAdapter`)**:
     - `NotifyProviderKind::None` -> `Arc::new(NoopNotificationHook)`
     - `Webhook` / `LineMessagingApi` / `Telegram` -> validates `notify_webhook_url` (`Url::parse`) and provider target (`notify_line_to` required for LINE; `notify_telegram_chat_id` required for Telegram; else `SplitFlowError::ContractViolation`) and constructs `Arc::new(WebhookNotificationHook::new(...)?)`.
  2. **Authentication Guard (`SplitFlowAuthGuard`)**:
     - Maps `DaemonConfig` (`IngressMode`, `AuthProviderKind`, `public_base_url`, `github_oauth_client_id`, `github_oauth_client_secret`, `allowed_github_users.join(",")`, `allowed_redirect_uris`, `allowed_client_ids`, `jwt_signing_secret`, `jwt_ttl_seconds`, `dev_bearer_token`) into `splitflow_auth::AuthConfig` and calls `SplitFlowAuthGuard::new(auth_cfg)?`.
     - Stored both as `Arc<dyn AuthGuardAdapter>` in `GatewayAdapters` and as typed `Arc<SplitFlowAuthGuard>` for the OAuth 2.1 HTTP endpoints (`DD-3`).
  3. **Channel 1 Workspace Manager (`GitWorkspaceManager`)**:
     - Builds `WorkspaceConfig { repo_roots, worktree_prefix, workflow_checker_bin, command_timeout: Duration::from_secs(300) }` -> `Arc::new(GitWorkspaceManager::new(ws_cfg)?)`.
  4. **Process Supervisor & Channel 3 Coding Engines (`UnixProcessSupervisor` + `HeadlessCoderAdapter`)**:
     - Builds `process_supervisor = Arc::new(UnixProcessSupervisor::new(SupervisorConfig::with_state_dir(&coder_state_dir), Arc::clone(&notification_hook))?)`.
     - Shared ownership table `job_owners: Arc<RwLock<HashMap<String, JobChannelOwner>>>` (`JobChannelOwner::{Coder, CdpProbe, MacOsGui}`).
     - Bridges `CoderProcessSpawner` via `SupervisorCoderSpawner { supervisor: Arc<UnixProcessSupervisor>, job_owners }`:
       - Maps `CoderSpawnRequest` -> `splitflow_supervisor::SpawnJobRequest` (`channel: "coder"`, `engine: format!("{:?}", req.engine).to_ascii_lowercase()`, `line_transform: Some(req.line_filter)`, and `post_exit_hook` converting `PostRunAuditOutcome { passed, modified_files, violations }` into `PostExitOutcome { override_failed: !passed, modified_files, extra_metadata: boundary_violations, .. }`), spawns via `UnixProcessSupervisor`, records `(job_id, JobChannelOwner::Coder)` in `job_owners`, and returns `job_id`.
     - Registers `HeadlessCoderAdapter` instances in `coder_engines` for `Agy`, `Claude`, `Codex`, and (when `custom_coder_bin.is_some()`) `Custom`.
  5. **Channel 2 Dual-Track Verifiers (`OwnedVerifierWrapper`)**:
     - Track A: constructs `CdpProbeVerifier` over `cdp_state_dir`, wrapped in `OwnedVerifierWrapper` (implementing `LocalVerifierAdapter`) which records `(job_id, JobChannelOwner::CdpProbe)` in `job_owners` immediately upon `dispatch_probe` success.
     - Track B: constructs `MacOsGeminiGuiVerifier` over `gui_state_dir`, wrapped in `OwnedVerifierWrapper` recording `(job_id, JobChannelOwner::MacOsGui)` upon `dispatch_gui_playbook` success.
  6. **Ownership-Aware `CompositeJobSupervisor` & `ShutdownHook` Reclamation**:
     - Implements `splitflow_core::JobSupervisor` (`poll` & `stop`):
       1. Validate `job_id` syntax upfront via `splitflow_supervisor::validate_job_id(job_id)?` (`ContractViolation` on malformed/traversal IDs).
       2. **Step 1 — In-Memory Ownership Fast Path**: look up `job_id` in `job_owners`:
          - `Some(JobChannelOwner::Coder)` -> delegate **directly** to `process_supervisor.poll` / `process_supervisor.stop` (guaranteeing live coder `-pgid` process groups receive `SIGTERM -> SIGKILL` on `stop_job` and daemon shutdown!).
          - `Some(JobChannelOwner::CdpProbe)` -> delegate **directly** to `cdp_supervisor.poll` / `cdp_supervisor.stop`.
          - `Some(JobChannelOwner::MacOsGui)` -> delegate **directly** to `gui_supervisor.poll` / `gui_supervisor.stop`.
       3. **Step 2 — Post-Restart Per-Channel Disk Discovery & Stale Reconciliation** (only when `job_id` is absent from in-memory `job_owners`, e.g. querying a job from a previous daemon lifetime):
          - Check which disjoint subdirectory contains `<subdir>/<job_id>/snapshot.json` (rejecting symlinks via `symlink_metadata`):
            - Found in `coder_state_dir`: delegate to `process_supervisor` (which reconciles orphaned `Queued`/`Running` disk snapshots fail-closed to `JobStatus::Failed` with `metadata["reconciled_after_restart"] = true`).
            - Found in `cdp_state_dir` or `gui_state_dir`: because `job_id` is absent from `job_owners` (orphaned across a daemon restart), if the on-disk `snapshot.json` still has `status` in `{Queued, Running}`, atomically reconcile it fail-closed on disk to `JobStatus::Failed` (`finished_at = Some(now)`, `metadata["reconciled_after_restart"] = true`) before delegating `poll` / `stop` to `cdp_supervisor` / `gui_supervisor`.
            - Absent from all three subdirectories: return `Err(SplitFlowError::JobNotFound(job_id.to_string()))`.
       4. **Deduplicated Terminal Notification**: for `CdpProbe` and `MacOsGui` jobs reaching a terminal state, fire `notification_hook.notify_job_completed(&snap)` asynchronously at most once per `job_id` (`Coder` jobs are already notified by `UnixProcessSupervisor`).
     - **Graceful Shutdown Reclamation (`CompositeShutdownHook`)**:
       - Implements `ShutdownHook`: on `SIGINT`/`SIGTERM`, iterates active job IDs drained from `GatewayState` and invokes `CompositeJobSupervisor::stop(job_id, "daemon_shutdown")`, routing each job by `JobChannelOwner` directly to its live process-group supervisor.

### `DD-3`: OAuth 2.1 HTTP Endpoints, Hardened Consent UI & `/healthz` (`oauth_routes.rs`, `mcp_router.rs`)
- **Backward-Compatible Router Construction**:
  - Preserve existing `build_router(state, cancellation_token)` signature intact; add `build_router_with_oauth(state: Arc<GatewayState>, oauth_guard: Option<Arc<SplitFlowAuthGuard>>, cancellation_token: CancellationToken) -> Router` (and have `build_router` delegate with `None`).
- **Mounted Unauthenticated Discovery, Health & OAuth Routes (with `16 KiB` `DefaultBodyLimit`)**:
  1. `GET /healthz`: returns `200 OK` JSON `{ "status": "ok", "service": "splitflowd" }`.
  2. `GET /.well-known/oauth-authorization-server` (when `oauth_guard` is `Some` in `GitHubOAuth` mode; `404` in `local_bearer_dev_only` mode): returns `200 OK` JSON from `guard.oauth_authorization_server_metadata(&state.config.public_base_url)`.
  3. `GET /oauth/authorize`:
     - Parses query into `AuthorizeRequest` and calls `guard.begin_authorization(req)` (`SplitFlowError::Unauthorized` -> `400 Bad Request` plain-text/HTML error without redirecting to unverified `redirect_uri`!).
     - Sets session cookie binding `prompt.browser_session_id`:
       - On `https://` `public_base_url`: `__Host-splitflow_oauth_sid=<id>; Path=/; HttpOnly; Secure; SameSite=Lax; Max-Age=300`.
       - On `http://` loopback (`IngressMode::Local`): `splitflow_oauth_sid=<id>; Path=/oauth; HttpOnly; SameSite=Lax; Max-Age=300`.
     - Renders minimal self-contained HTML consent page (`POST /oauth/authorize`) with **mandatory HTML entity escaping** (`&`, `<`, `>`, `"`, `'`) on `client_id`, `redirect_uri`, `consent_token`, and `csrf_nonce`, plus headers:
       - `Content-Security-Policy: default-src 'none'; style-src 'unsafe-inline'; form-action 'self'; frame-ancestors 'none'`
       - `X-Frame-Options: DENY`, `X-Content-Type-Options: nosniff`, `Referrer-Policy: no-referrer`, `Cache-Control: no-store`.
  4. `POST /oauth/authorize`:
     - Parses `application/x-www-form-urlencoded` `{ consent_token, csrf_nonce, decision }`, reads `browser_session_id` from cookie (missing cookie -> `401 Unauthorized`; `decision != "approve"` -> `403 Forbidden`), calls `guard.approve_authorization(&consent_token, &csrf_nonce, &browser_session_id)`, and returns `303 See Other` with `Location: <github_authorize_url>`, `Referrer-Policy: no-referrer`, and `Cache-Control: no-store`.
  5. `GET /oauth/callback`:
     - Reads query `{ code, state }` and `browser_session_id` cookie, calls `guard.complete_github_callback(&code, &state, &browser_session_id).await`, clears the session cookie (`Max-Age=0`), and returns `302 Found` with `Location: <cb.redirect_url>`, `Referrer-Policy: no-referrer`, and `Cache-Control: no-store`.
  6. `POST /oauth/token`:
     - Accepts standard OAuth 2.1 `application/x-www-form-urlencoded` (or `application/json`) `TokenRequest`, calls `guard.exchange_token(req)`, and returns `200 OK` JSON `TokenResponse` with `Cache-Control: no-store` and `Pragma: no-cache` (mapping `SplitFlowError::Unauthorized` -> `400 Bad Request` JSON `{ "error": "invalid_grant", "error_description": "token exchange rejected" }`).

### `DD-4`: `splitflowd doctor` Diagnostic Engine (`doctor.rs`)
- **Report Data Model (`DoctorReport`, `DoctorCheck`, `CheckSeverity`)**:
  - `CheckSeverity`: `Pass`, `Warn`, `Fail`. `report.overall_ok()` is `true` iff zero checks have `CheckSeverity::Fail` (`splitflowd doctor` exits `0` when `overall_ok()`, else exits `1`).
  - Supports human-readable table/list stdout and `--json` (`serde_json::to_string_pretty`). **Zero secret values** (`GITHUB_OAUTH_CLIENT_SECRET`, `SPLITFLOW_JWT_SIGNING_SECRET`, `SPLITFLOW_DEV_BEARER_TOKEN`, `SPLITFLOW_NOTIFY_BEARER_TOKEN`, webhook query tokens) may ever appear in check details!
- **Four Mandatory Check Categories (`run_doctor`)**:
  1. **`bind_and_ingress_security`**:
     - Verifies `DaemonConfig` parses without `NonLoopbackBindForbidden` or `ContractViolation` (`bind_ip.is_loopback()`, `local_bearer_dev_only` blocked on public ingress, `require_frozen_spec == true` on public ingress) -> `Pass` or `Fail`.
  2. **`workspace_and_state_dirs`**:
     - Verifies each path in `SPLITFLOW_REPO_ROOTS` exists, is a directory, and passes read/write probe (checking directory metadata & parent directory writability for sibling worktrees without leaving files behind), and verifies `SPLITFLOW_STATE_DIR` exists (or its parent directory is writable) -> `Pass` or `Fail`.
  3. **`local_toolchains`**:
     - Resolves executables on `PATH` / configured paths:
       - `git` (`git --version`) -> `Fail` if missing.
       - Primary coding CLI (`agy_bin` for `Agy`, `claude_bin` for `Claude`, `codex_bin` for `Codex`, `custom_coder_bin` for `Custom`) -> `Fail` if missing/non-executable.
       - Tunnel binary (`tailscale` when `IngressMode::Tailscale`, `cloudflared` when `IngressMode::Cloudflare`) -> `Warn` if missing (`Pass` when found or `IngressMode::Local`).
  4. **`oauth_and_public_endpoint`**:
     - Validates `SplitFlowAuthGuard::new(...)` succeeds (catching missing OAuth client ID/secret, empty allowlist, missing `SPLITFLOW_ALLOWED_REDIRECT_URIS`, or `< 32`-byte JWT secret as `Fail`).
     - When `!offline && ingress_mode != IngressMode::Local`: performs a `3s` `reqwest` HTTPS `GET` (`redirect::Policy::none()`) to `<public_base_url>/.well-known/oauth-protected-resource` (`Pass` on `200 OK` JSON; `Warn` if unreachable so `doctor` passes pre-start validation before the daemon/tunnel is launched).

### `DD-5`: XML-Safe `launchd` Generator & Non-Destructive Tunnel Templates (`launchd.rs`, `deploy/`)
- **Pure `render_launchd_plist(&LaunchdOptions) -> SplitFlowResult<String>`**:
  - Validates `bin_path` (defaults to `std::env::current_exe()?`), `working_dir` (defaults to `std::env::current_dir()?`), and optional `env_file` / `log_dir` (defaults to `<HOME>/Library/Logs/splitflow`): **every path MUST be absolute** and free of NUL/control characters (`ContractViolation` if relative).
  - Applies strict `xml_escape(s: &str)` (`& -> &amp;`, `< -> &lt;`, `> -> &gt;`, `" -> &quot;`, `' -> &apos;`) to every `<string>` value in the generated plist XML.
  - Builds `<key>ProgramArguments</key><array>`:
    - Without `--caffeinate`: `[<bin_path>, "serve"]` (plus `["--env-file", <env_file>]` if provided).
    - With `--caffeinate`: `["/usr/bin/caffeinate", "-s", <bin_path>, "serve", ...]`.
  - Sets `Label` = `com.splitflow.daemon`, `RunAtLoad` = `<true/>`, `KeepAlive` = `<true/>`, `WorkingDirectory`, `StandardOutPath` (`<log_dir>/splitflowd.out.log`), `StandardErrorPath` (`<log_dir>/splitflowd.err.log`), and `EnvironmentVariables` (`PATH` = `/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin`, plus `HOME` when available).
  - Output behavior: writes to `stdout` when `--output` is `None`; writes atomically (`0o644`) to `<output>` only when `--output Some(path)` is explicitly specified (rejecting direct overwrites of `/Library/LaunchDaemons/*` without explicit path or permissions).
- **Static Deployment Kit (`deploy/`)**:
  - `deploy/launchd/com.splitflow.daemon.plist.example`: reference macOS LaunchAgent plist template (`~/Library/LaunchAgents/com.splitflow.daemon.plist`) with `launchctl bootstrap gui/$(id -u)` instructions.
  - `deploy/tunnels/tailscale-funnel.sh`: safe `#!/usr/bin/env bash` (`set -euo pipefail`) script validating `SPLITFLOW_HOST=127.0.0.1` and executing `tailscale funnel --bg "${SPLITFLOW_PORT:-8765}"` (supports `--status` and `--off` flags).
  - `deploy/tunnels/cloudflared-config.yml.example`: Cloudflare Named Tunnel configuration routing `hostname: mcp.example.com` strictly to `service: http://127.0.0.1:8765` with `noTLSVerify: false` and fallback `service: http_status:404`.
  - `deploy/README.md`: concise 5-minute macOS + mobile Gemini Custom MCP setup guide (`doctor` -> `print-launchd` -> Tailscale Funnel / Cloudflare Tunnel -> Gemini OAuth registration).

### `DD-6`: Workspace Dependencies & Crate Wiring
- Root `Cargo.toml`:
  - Add `clap = { version = "4.5", features = ["derive"] }` and workspace path entries `splitflow-auth`, `splitflow-workspace`, `splitflow-supervisor`, `splitflow-coder`, `splitflow-verifier-cdp`, `splitflow-verifier-macos` to `[workspace.dependencies]`.
- `crates/splitflowd/Cargo.toml`:
  - Add `[dependencies]`: `clap.workspace = true`, `splitflow-auth.workspace = true`, `splitflow-workspace.workspace = true`, `splitflow-supervisor.workspace = true`, `splitflow-coder.workspace = true`, `splitflow-verifier-cdp.workspace = true`, `splitflow-verifier-macos.workspace = true`.
  - Add `[dev-dependencies]`: `jsonwebtoken.workspace = true`, `libc.workspace = true`, `tempfile.workspace = true`.
