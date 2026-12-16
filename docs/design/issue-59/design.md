# Issue #59 Detailed Design (`design.md`)

- **Issue**: #59 — `feat(verifier,mcp): 支持 Tauri 2 可见真机窗口探针、连续拖拽/动态时序断言、多窗切换与双实例对联验证`
- **Baseline Commit**: `3946e2baf3ae4346a83ed445dd1a879a78b8156b`
- **Target Crates & Contracts**:
  - `crates/splitflow-core/src/models.rs`
  - `crates/splitflow-verifier-cdp/src/{lib.rs, config.rs, cdp_client.rs, tauri_driver.rs, launcher.rs, supervisor.rs, verifier.rs}`
  - `crates/splitflow-workspace/src/{config.rs, manager.rs, lib.rs}`
  - `crates/splitflowd/src/tools.rs`, `crates/splitflowd/tests/gateway_contract.rs`
  - `contracts/mcp-tools.schema.json`, `skills/splitflow-orchestrator/SKILL.md`, `README.md`

## 1. Domain Model & Flat Wire Schema Extensions (`DD-59-1`..`DD-59-4`)

### 1.1 `AppRuntimeKind` (`crates/splitflow-core/src/models.rs` & `WireRuntimeKind`)
Add `Tauri` (`"tauri"`):
```rust
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum AppRuntimeKind {
    Tauri,
    Electron,
    Web,
    BackendService,
    Cli,
}
```
Mirror `Tauri` in `WireRuntimeKind` (`crates/splitflowd/src/tools.rs`) and `contracts/mcp-tools.schema.json` (`"enum": ["tauri", "electron", "web", "backend_service", "cli"]`).

### 1.2 `ProbeActionKind` & Flat `ProbeActionStep` (`DD-59-3`, `DD-59-4`)
Extend `ProbeActionKind` to 14 variants (preserving flat JSON schema without `oneOf`/`anyOf` so Gemini Custom MCP ingests it cleanly, and using explicit `#[serde(rename = "dblclick")]` on `DblClick` so wire serialization is `"dblclick"` rather than `"dbl_click"`):
```rust
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ProbeActionKind {
    Navigate,
    WaitFor,
    Click,
    #[serde(rename = "dblclick")]
    DblClick,
    Hover,
    Drag,
    Fill,
    PressKey,
    AssertVisible,
    AssertText,
    AssertEval,
    SwitchWindow,
    SleepMs,
    Screenshot,
}
```

Extend `ProbeActionStep` with flat optional fields (defaulting to `None` and omitted when `None`; derive `Default` on `ProbeActionStep` or provide helper constructors so all existing step builders stay clean):
```rust
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ProbeActionStep {
    pub action: ProbeActionKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub route: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub selector: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dx: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dy: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub steps_count: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instance: Option<u8>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
}
```

### 1.3 `IntegrationProbeSpec` & `RunIntegrationProbeArgs` (`DD-59-2`, `DD-59-4`)
Add `headless` and `instances` to `IntegrationProbeSpec` (`crates/splitflow-core/src/models.rs`) and `RunIntegrationProbeArgs` (`crates/splitflowd/src/tools.rs`):
```rust
pub struct IntegrationProbeSpec {
    pub worktree: WorktreeContext,
    pub runtime_kind: AppRuntimeKind,
    pub start_command: Option<Vec<String>>,
    pub target_url_or_entry: Option<String>,
    #[serde(default)]
    pub routes_or_scenarios: Vec<String>,
    #[serde(default)]
    pub steps: Vec<ProbeActionStep>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub headless: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instances: Option<u8>,
    pub capture_screenshots: bool,
    pub fail_on_console_error: bool,
    pub timeout_seconds: u64,
}
```
Record `"headless"` (resolved boolean) and `"instances"` (resolved count `1` or `2`) in `JobSnapshot.metadata`.

## 2. `AppRuntimeKind::Tauri` Loopback QA Driver Verifier (`DD-59-1`)

### 2.1 `.splitflow/probe.json` & Command Resolution
- `ProbeJsonFile` adds `tauri: Option<ProbeJsonEntry>`.
- `validate_desktop_start_command(cmd, runtime_kind)` (generalizing `validate_electron_start_command`) rejects plain browser executables (`chrome`, `google-chrome`, `google chrome`, `chromium`, `chromium-browser`, `safari`, `firefox`, with optional `.exe`) upfront for both `AppRuntimeKind::Tauri` and `AppRuntimeKind::Electron`.
- When `start_command` is omitted and `target_url_or_entry` is not a direct attach `http(s)://127.0.0.1:<port>` URL, `resolve_start_command` for `AppRuntimeKind::Tauri` searches:
  1. `<worktree>/src-tauri/Cargo.toml` -> `["cargo", "run", "--manifest-path", "src-tauri/Cargo.toml"]`
  2. Unique `<worktree>/apps/*/src-tauri/Cargo.toml` -> `["cargo", "run", "--manifest-path", "apps/<pkg>/src-tauri/Cargo.toml"]`
  3. Otherwise returns `Ok(None)` (requiring explicit `start_command` or `.splitflow/probe.json` `tauri.start_command` or direct attach `target_url_or_entry`).

### 2.2 Loopback QA Driver Protocol (`crates/splitflow-verifier-cdp/src/tauri_driver.rs`)
Because macOS `WKWebView` does not expose Chromium `--remote-debugging-port`, `AppRuntimeKind::Tauri` communicates over a lightweight loopback HTTP JSON driver (`http://127.0.0.1:<port>/__splitflow/v1/...`):
1. **Spawn vs Direct Attach**:
   - **Mode A (Direct Attach)**: When `start_command.is_none()` and `target_url_or_entry` is a validated loopback `http://127.0.0.1:<port>` (only permitted when `effective_instances == 1`), connect directly without spawning.
   - **Mode B (Managed Spawn)**: For each instance `inst_idx in 0..effective_instances`, allocate an ephemeral loopback port `driver_port`, generate a random `Uuid::new_v4().simple()` token, and spawn `start_command` in its own `ProcessGroupGuard` with:
     - `SPLITFLOW_TAURI_DRIVER_PORT=<driver_port>`
     - `SPLITFLOW_TAURI_DRIVER_TOKEN=<token>`
     - `SPLITFLOW_INSTANCE_INDEX=<inst_idx>`
     - `SPLITFLOW_DATA_DIR=<instance_profile_dir>`
     - `SPLITFLOW_HEADLESS="0" | "1"`
     - `TMPDIR=<instance_tmp_dir>`
2. **Readiness & Mandatory Anti-Spoofing Gate (`GET /__splitflow/v1/health`)**:
   - Sends `x-splitflow-token: <token>` header when a token was generated.
   - Polls every 50ms up to `readiness_timeout` (checking `guard.check_early_exit` on each tick).
   - Response JSON MUST satisfy:
     - `runtime == "tauri"` (rejects `"web"`, `"chrome"`, missing field, etc. with `"anti-spoofing check failed: connected host is not a Tauri native runtime"`);
     - `is_tauri_bridge_active` defaults to `true` if omitted, or if explicitly `false` fails closed with `"anti-spoofing check failed: Tauri native desktop bridge is inactive"`;
     - `windows`: non-empty array of window descriptors `{ "label": String, "visible": Option<bool>, "cg_window_id": Option<u32>, "url": Option<String> }`;
     - Initial active window defaults to `"active_window"` from health JSON, or the first visible window label, or `windows[0].label`.
3. **Step Execution & Multi-Window Targeting (`POST /__splitflow/v1/exec`)**:
   - Request payload:
     ```json
     {
       "window": "main",
       "op": "call_fn" | "eval" | "navigate" | "switch_window",
       "fn_decl": "function(...) { ... }",
       "args": [...],
       "expression": "...",
       "target": "..."
     }
     ```
   - Response payload:
     ```json
     {
       "ok": true,
       "value": { ... },
       "active_window": "main",
       "location_href": "tauri://localhost/index.html",
       "cg_window_id": 4812,
       "uncaught_exceptions": [],
       "console_errors": []
     }
     ```
   - Any `uncaught_exceptions` or `console_errors` returned in `/health` or `/exec` are appended (deduplicating only if identical or accumulating per response batch) into `TauriDriverSession` telemetry so `JobStatus::Failed` triggers fail-closed on uncaught exceptions or console errors (`fail_on_console_error == true`).
   - **Tauri Origin Containment (`verify_active_location_url`)**: Permits `tauri://localhost...`, `http(s)://tauri.localhost...`, loopback `http(s)://127.0.0.1...` / `http(s)://[::1]...` / `http(s)://localhost...`, `about:blank`, and worktree-confined `file://`; immediately fails closed on external origins (`https://evil.example.com`).
4. **Native Screenshot Capture (`GET /__splitflow/v1/screenshot?window=<label>`)**:
   - On macOS when `!effective_headless` and the active window descriptor has `cg_window_id: Some(wid)` (`wid > 0`), attempt `/usr/sbin/screencapture -x -o -l <wid> <tmp_png_path>` (with 5s timeout); if it exits `0` and starts with the 8-byte PNG signature `\x89PNG\r\n\x1a\n`, persist atomically (`0o600`).
   - Otherwise (or if `screencapture` is unavailable/fails), issue `GET /__splitflow/v1/screenshot?window=<label>`: accepts either raw `image/png` bytes or JSON `{ "data": "<base64_png>" }`, verifies the 8-byte PNG magic header `\x89PNG\r\n\x1a\n`, and writes atomically (`0o600`) to `<screenshots_dir>/...`.

## 3. Visible Foreground Mode (`headless`) & Desktop Lock Preflight (`DD-59-2`)

1. **Resolution Rule**:
   ```rust
   pub fn resolve_effective_headless(runtime_kind: AppRuntimeKind, requested: Option<bool>) -> bool {
       match runtime_kind {
           AppRuntimeKind::Tauri | AppRuntimeKind::Electron => requested.unwrap_or(false),
           AppRuntimeKind::Web => requested.unwrap_or(true),
           AppRuntimeKind::BackendService | AppRuntimeKind::Cli => true,
       }
   }
   ```
2. **Chromium Flag Selection in `run_web_probe`**:
   - When `effective_headless == true`: pass `"--headless=new"` and `"--disable-gpu"`.
   - When `effective_headless == false`: omit `"--headless=new"` and `"--disable-gpu"`, and pass `"--new-window"` so real hardware-composited window rendering is visible on screen.
3. **macOS Screen-Lock Fail-Fast Check**:
   - Add an injectable `desktop_lock_checker: Option<Arc<dyn Fn() -> SplitFlowResult<bool> + Send + Sync>>` to `CdpVerifierConfig` (defaulting on macOS to checking `/usr/sbin/ioreg -n Root -d1 -a` for `CGSSessionScreenIsLocked` / `IOConsoleLocked` when spawning a real GUI child process with `effective_headless == false`, and `None` in `CdpVerifierConfig::with_state_dir` test helper unless explicitly set by lock-screen unit tests so CI/sandbox tests without an Aqua console stay deterministic!).
   - If the lock checker reports `true` (locked) when `effective_headless == false`, fail closed immediately before spawning GUI windows with: `"macOS desktop session is locked; unlock desktop for visible GUI probe (headless=false) or pass headless=true"`.

## 4. Rich Gestures, Dynamic Assertions & Multi-Window Switching (`DD-59-3`)

### 4.1 Pre-Dispatch Validation (`validate_probe_steps_with_instances`)
- `steps` supported on `AppRuntimeKind::Tauri | AppRuntimeKind::Electron | AppRuntimeKind::Web`; non-empty `steps` on `Cli | BackendService` returns `ContractViolation`.
- `instances`: `None` -> `1`; values outside `1..=2` return `ContractViolation`; `instances == Some(2)` on `Cli | BackendService` returns `ContractViolation`.
- `step.instance`: `None` -> `0`; if `step.instance.unwrap_or(0) >= effective_instances`, returns `ContractViolation`.
- Action-specific validation:
  - `DblClick`: requires valid `selector`.
  - `Hover`: requires valid `selector`; optional `duration_ms` in `0..=10_000` (default `300`).
  - `Drag`: requires valid `selector`; requires at least one of `dx` or `dy` (`dx.unwrap_or(0.0)`, `dy.unwrap_or(0.0)` must be finite and within `-10_000.0..=10_000.0`); optional `steps_count` in `1..=120` (default `12`); optional `duration_ms` in `0..=10_000` (default `240`).
  - `AssertEval`: requires non-empty `value` (`1..=MAX_STEP_VALUE_BYTES`, no NUL bytes); optional valid `selector`.
  - `SwitchWindow`: requires non-empty `value` (`1..=256` chars, no control characters or NUL bytes).

### 4.2 Execution Semantics Across CDP (`CdpSession`) & Tauri (`TauriDriverSession`)
1. **`dblclick` (`JS_DBLCLICK_ELEMENT`)**:
   - Polls every 50ms until `selector` is visible and not disabled, scrolls into view, computes center `(cx, cy)`, and dispatches bubbling/composed `pointerdown -> mousedown -> pointerup -> mouseup -> click (detail=1) -> pointerdown -> mousedown -> pointerup -> mouseup -> click (detail=2) -> dblclick (detail=2)`.
2. **`hover` (`JS_HOVER_ELEMENT`)**:
   - Polls every 50ms until `selector` is visible, computes center `(cx, cy)`, dispatches `pointerover -> pointerenter -> mouseover -> mouseenter -> pointermove -> mousemove` at `(cx, cy)` (plus CDP `Input.dispatchMouseEvent` `mouseMoved`), then sleeps `duration_ms.unwrap_or(300)`.
3. **`drag` (`JS_LOCATE_DRAG_START` + Interpolated Pointer/Mouse Trajectory)**:
   - Polls every 50ms until `selector` is visible and not disabled, obtains center `(start_x, start_y)`.
   - On CDP (`CdpSession`): dispatches `JS_DRAG_ELEMENT` (`pointerdown/mousedown` -> `steps_count` interpolated `pointermove/mousemove` frames -> `pointerup/mouseup`, AND trusted CDP `Input.dispatchMouseEvent` `mousePressed` -> `mouseMoved` -> `mouseReleased`) spaced across `duration_ms`.
   - On Tauri (`TauriDriverSession`): executes `JS_DRAG_ELEMENT(selector, dx, dy, steps_count, duration_ms)` asynchronously with `Promise` frame delays across `steps_count` steps from `(start_x, start_y)` to `(start_x + dx, start_y + dy)`.
4. **`assert_eval` (`JS_ASSERT_EVAL`)**:
   - Polls every 50ms up to `effective_timeout`:
     - When `selector` is provided, resolves `el = document.querySelector(selector)` (returning `{ ok: false, actual: "selector_not_found" }` while absent) and evaluates predicate with `(el, window)` in scope; otherwise evaluates predicate expression directly.
     - Accepts either boolean `true` or object `{ ok: true, ... }`.
     - If still false/falsy at deadline, fails step with `"assert_eval timed out after <ms>ms: expr='<truncated>', observed='<actual>'"` and captures failure screenshot.
5. **`switch_window`**:
   - On `TauriDriverSession`: calls `/__splitflow/v1/exec` with `op: "switch_window", target: value`, polling every 50ms up to `effective_timeout` until window label `value` exists in the Tauri host and becomes the session's active window.
   - On `CdpSession`: polls `/json/list` on the instance's CDP port up to `effective_timeout` for a `"type": "page"` target whose `title` or `url` contains `value`, reconnects the active `CdpSession` WebSocket to that target's `webSocketDebuggerUrl` (enabling domains & merging prior telemetry), and verifies loopback/worktree URL containment.

## 5. Multi-Instance Peer Orchestration (`DD-59-4`)

- `ProbeJobLayout` provides `instance_profile_dir(idx: u8) -> PathBuf` (`idx == 0` uses `profile` when `instances == 1`, or `profile-0` / `profile-1` when `instances == 2`) and `instance_tmp_dir(idx: u8) -> PathBuf` (`tmp` vs `tmp-0` / `tmp-1`), cleaning up all scratch directories on completion/cancellation/drop.
- For `Tauri`, `Electron`, and `Web`:
  - `Web` spawns at most **1** shared backend/static web server process (`start_command`) and `effective_instances` (`1` or `2`) isolated browser processes (`profile-0`, `profile-1`).
  - `Tauri` and `Electron` spawn `effective_instances` (`1` or `2`) isolated desktop host processes (`profile-0`, `profile-1`).
- During `steps` execution, each step targets `sessions[step.instance.unwrap_or(0)]`.
- Screenshot naming:
  - `effective_instances == 1`: `step-{idx:02}.png` / `step-{idx:02}-{label}.png` / `step-{idx:02}-failed.png` (100% backward compatible).
  - `effective_instances == 2`: `step-{idx:02}-inst{inst}.png` / `step-{idx:02}-inst{inst}-{label}.png` / `step-{idx:02}-inst{inst}-failed.png`.

## 6. Workspace TCC Fail-Fast Timeout & 1:1 Contract Sync (`DD-59-5`)

1. **`splitflow-workspace` Path Probe Timeout**:
   - Add `fs_probe_timeout: Duration` to `WorkspaceConfig` (default `Duration::from_secs(4)`).
   - In `GitWorkspaceManager::{prepare, inspect, cleanup}`, resolve repository allowlist paths inside `tokio::time::timeout(self.config.fs_probe_timeout(), tokio::task::spawn_blocking(...))` so a macOS `tccd` modal blocking `~/Documents` after a `splitflowd` binary rebuild fails fast in 4s with an actionable `SplitFlowError::Worktree` diagnostic instead of hanging the HTTP MCP request until gateway `DEADLINE_EXCEEDED`.
2. **1:1 Contract & Docs Parity**:
   - Sync `contracts/mcp-tools.schema.json` and `crates/splitflowd/src/tools.rs` 1:1 (`runtime_kind`, `headless`, `instances`, `steps.items.properties.{action, dx, dy, steps_count, duration_ms, instance}`).
   - Keep `SPLITFLOW_MCP_INSTRUCTIONS` `<= 1,200` UTF-8 bytes while preserving all required tokens (`Stage 4a`, `Stage 4b`, `include_screenshots`, `wait_seconds=120`, `gh_pr_wait_review`, `dplan`, `dtask`, `DAccept`, `dclose`, `allowed_paths`, `gh_*`) and mentioning `tauri`.
   - Sync `skills/splitflow-orchestrator/SKILL.md` and `README.md`.
