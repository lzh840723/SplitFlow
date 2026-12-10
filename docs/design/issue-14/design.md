# Issue #14 Detailed Design — `splitflow-verifier-cdp`

- **Issue**: `#14` — `feat(splitflow-verifier-cdp): 轨道 A 原生 CDP 真机结合测试探针与全链路日志/截图采集 Crate`
- **Target Crate**: `crates/splitflow-verifier-cdp`
- **Baseline Commit**: `01aedf3c84963bd02e26cf7aaaa5b775df441b31`
- **Status**: Frozen (`dplan`)

---

## 1. Scope & File Boundary

### 1.1 Allowed Paths (`allowed_paths`)
- `Cargo.toml` (register `"crates/splitflow-verifier-cdp"` in `[workspace.members]` and add `futures-util = "0.3"` and `tokio-tungstenite = "0.24"` to `[workspace.dependencies]`; `chrono`, `libc`, `tempfile`, `url`, and `uuid` are already registered on `main`)
- `crates/splitflow-verifier-cdp/Cargo.toml`
- `crates/splitflow-verifier-cdp/src/lib.rs`
- `crates/splitflow-verifier-cdp/src/config.rs`
- `crates/splitflow-verifier-cdp/src/cdp_client.rs`
- `crates/splitflow-verifier-cdp/src/launcher.rs`
- `crates/splitflow-verifier-cdp/src/process_guard.rs`
- `crates/splitflow-verifier-cdp/src/supervisor.rs`
- `crates/splitflow-verifier-cdp/src/verifier.rs`

### 1.2 Frozen Read-Only Dependencies (Strictly Forbidden to Modify)
- `crates/splitflow-core/**` (`LocalVerifierAdapter`, `IntegrationProbeSpec`, `AppRuntimeKind`, `JobSupervisor`, `JobSnapshot`, `JobStatus`, `SplitFlowError`)
- `crates/splitflow-auth/**`
- `crates/splitflow-workspace/**`
- `crates/splitflow-supervisor/**`
- `crates/splitflow-coder/**`
- `crates/splitflowd/**` (runtime CLI wiring belongs to Issue `#16`)
- `contracts/mcp-tools.schema.json` (`run_integration_probe`, `poll_job`, `stop_job`)
- `.env.example`
- `docs/design/**`

---

## 2. Requirements Mapping (`REQ`)

| REQ ID | Source AC | Summary |
| :--- | :--- | :--- |
| `REQ-1` | AC-1 & Out-of-Scope | Four-mode real-host dispatch (`Electron`, `Web`, `BackendService`, `Cli`) unlocked from macOS screen-lock constraints: strict real Electron + `BrowserWindow` / preload runtime verification (forbidding plain browser spoofing), WHATWG-parsed loopback-only URL/route SSRF protection before every navigation, and `SplitFlowError::Unsupported` for `dispatch_gui_playbook`. |
| `REQ-2` | AC-2 & Out-of-Scope | Streaming merged host `stdout`/`stderr` into `<SPLITFLOW_STATE_DIR>/<job_id>/output.log`, real-time CDP `Runtime.exceptionThrown` (`uncaught_exceptions`) and `Runtime.consoleAPICalled` / `Log.entryAdded` error collection (`console_errors`), cross-document (`Page.loadEventFired`) and same-document (`loaderId == None` + `Page.navigatedWithinDocument`) navigation handling, and `Page.captureScreenshot` PNG persistence under `<SPLITFLOW_STATE_DIR>/<job_id>/screenshots/` with zero pollution of the target Git worktree. |
| `REQ-3` | AC-3 | Fail-closed terminal status evaluation: unexpected host crash / non-zero exit, readiness/CDP/job timeout, failed route/HTTP navigation, non-empty `uncaught_exceptions`, non-empty `console_errors` (when `fail_on_console_error == true`), or worktree cleanliness violation forces `JobStatus::Failed` (or `JobStatus::TimedOut` on timeout). |
| `REQ-4` | AC-4 | Zero-orphan Unix process-group (`process_group(0)` / `-pgid`) cleanup guard (`Drop` + kernel-pinned `WNOWAIT` `SIGTERM -> grace -> SIGKILL` teardown) terminating all spawned Electron, Chromium, and local test server trees on success, failure, `stop_job`, or timeout without leaving zombie ports or dirty worktree files. |
| `REQ-5` | AC-5 | Standalone decoupled probe supervision + offline integration test suite using a local Mock CDP WebSocket Server (exercising both cross-document `loaderId` + `Page.loadEventFired` and same-document omitted-`loaderId` + `Page.navigatedWithinDocument`) and lightweight real Unix process fixtures (`cargo test -p splitflow-verifier-cdp`). |

---

## 3. Detailed Design Decisions (`DD`)

### `DD-1`: Verifier Configuration, State-Dir Isolation & WHATWG Pre-Dispatch Guards (`config.rs`, `verifier.rs`)
- **`CdpVerifierConfig`**:
  - `state_dir: PathBuf` (`SPLITFLOW_STATE_DIR`, default `~/.splitflow/jobs`, `~/` expanded, created `0o700`, canonicalized at construction time into `canonical_state_dir`).
  - `default_timeout: Duration` (`SPLITFLOW_PROBE_TIMEOUT_SECONDS`, default `180s`).
  - `readiness_timeout: Duration` (default `30s`, capped by `spec.timeout_seconds`).
  - `post_load_settle: Duration` (default `200ms` settle window after navigation completion to catch microtask / `Promise` `unhandledrejection` and initial render `console.error` events; configurable down to `30ms` in unit tests).
  - `kill_grace_period: Duration` (default `2s`, configurable down to `50ms` in tests).
  - `electron_bin: Option<PathBuf>` (optional explicit Electron binary override; otherwise resolves `<worktree>/node_modules/.bin/electron`).
  - `chromium_bin: Option<PathBuf>` (optional explicit Chromium/Chrome binary; otherwise auto-detects `chromium`, `chromium-browser`, `google-chrome`, or macOS `/Applications/Google Chrome.app/Contents/MacOS/Google Chrome`).
- **`LocalVerifierAdapter` Identity & Track B Boundary**:
  - `verifier_name(&self) -> &'static str` returns `"cdp_probe"`.
  - `dispatch_gui_playbook(&self, _spec: GuiPlaybookSpec)` immediately returns `Err(SplitFlowError::Unsupported("dispatch_gui_playbook is handled by splitflow-verifier-macos (Track B)".into()))`.
- **Synchronous Pre-Dispatch Validation (0 Processes Spawned on Violation)**:
  1. `spec.timeout_seconds` must be `1..=3600` (else `SplitFlowError::ContractViolation`).
  2. **Isolated Linked Worktree Confinement**: `spec.worktree.worktree_path` must be absolute, exist, not be a leaf symlink (`symlink_metadata`), not equal `/` or `$HOME` (or an ancestor of `$HOME`), and satisfy `git -C <canonical_worktree> rev-parse --path-format=absolute --show-toplevel --git-dir --git-common-dir` with `canonical_toplevel == canonical_worktree` and `canonical_git_dir != canonical_git_common_dir` (else `SplitFlowError::ContractViolation`).
  3. **WHATWG-Parsed Loopback-Only URL & Route SSRF Guard (`validate_target_and_routes` + `resolve_and_verify_navigation_url`)**:
     - Helper `verify_loopback_url(url: &url::Url, allowed_schemes: &[&str]) -> SplitFlowResult<()>`:
       - Requires `allowed_schemes.contains(&url.scheme())`, empty `url.username()`, `url.password().is_none()`, and `url.host()` strictly equal to `Ipv4(127.0.0.1)`, `Ipv6(::1)`, or `Domain("localhost")` (case-insensitive ASCII). Everything else returns `Err(SplitFlowError::ContractViolation(...))`.
     - For `Electron`, `Web`, and `BackendService`:
       - If `spec.target_url_or_entry` is `Some(u)`:
         - In `Web` and `BackendService`: parse via `url::Url::parse(u)` and require `verify_loopback_url(&parsed, &["http", "https", "ws"])` (note `ws` is only accepted for direct CDP endpoint attach in `Web`/`Electron`).
         - In `Electron`: if `u` contains `"://"`, parse via `url::Url::parse(u)` and require `verify_loopback_url(&parsed, &["http", "https", "ws"])`; otherwise validate `u` as a relative in-worktree entry path (`Component::Normal` / `CurDir` segments only, canonicalizing inside `canonical_worktree`).
       - Every `route` in `&spec.routes_or_scenarios` (for `Electron`, `Web`, `BackendService`):
         - Trimmed string must be non-empty, contain **no** whitespace, control characters, or backslashes (`!route.contains('\\')` — blocking WHATWG backslash-to-slash authority coercion such as `"/\\evil.com/p"`!), and must start with `'#'`, `'/'` (and not `"//"`), or `"http://"` / `"https://"`.
         - **WHATWG Pre-Resolution Verification**: resolve `probe_resolved = url::Url::parse("http://127.0.0.1:80/")?.join(route)` and call `verify_loopback_url(&probe_resolved, &["http", "https"])?` (and when `route` begins with `'/'` or `'#'`, additionally require `probe_resolved.host_str() == Some("127.0.0.1")` and `probe_resolved.port_or_known_default() == Some(80)`, guaranteeing the relative input cannot override the base origin's authority!).
     - For `Cli`: every entry in `spec.routes_or_scenarios` must be non-empty and free of NUL bytes (`'\0'`); if `spec.start_command` is `Some(cmd)`, `cmd` must be non-empty with a non-blank program name.
- **State Directory Layout & Worktree Zero-Pollution Setup**:
  - Every accepted `dispatch_probe` creates `<job_dir> = canonical_state_dir.join(&job_id)` (`0o700`) containing:
    - `snapshot.json` (atomic `tmp + sync_all + rename` persistence)
    - `output.log` (merged streaming `stdout`/`stderr` of all spawned host processes)
    - `screenshots/` (all captured PNGs: `step-00.png`, `step-01.png`, ...)
    - `profile/` (Chromium/Electron `--user-data-dir`, isolated outside `worktree_path`)
    - `tmp/` (injected as `TMPDIR` into child environments so runtime temp/crash files never touch `worktree_path`)

### `DD-2`: Four-Runtime Real-Host Resolution, Pre-Navigation URL Verification & Anti-Spoofing Launchers (`launcher.rs`)
- **Command & Entry Resolution Priority** (bridging `splitflowd` MCP calls where `start_command` and `target_url_or_entry` default to `None`, as well as explicit `IntegrationProbeSpec` callers):
  1. Explicit `spec.start_command` / `spec.target_url_or_entry` on `IntegrationProbeSpec`.
  2. Optional read-only `<canonical_worktree>/.splitflow/probe.json` (if present, verified non-symlink regular file canonicalizing inside `canonical_worktree`; supports per-runtime `{ "start_command": [...], "target_url_or_entry": "...", "health_path": "..." }` — all values loaded from `.splitflow/probe.json` are re-validated through `DD-1` loopback guards!).
  3. Deterministic manifest auto-discovery (`package.json` / `Cargo.toml` inside `canonical_worktree`, failing closed with `SplitFlowError::Verifier` when no runnable entry exists).
- **Mandatory Per-Navigation Resolved URL Guard (`resolve_and_verify_navigation_url(base_url: &Url, route: &str, canonical_worktree: &Path)`)**:
  - Executed **immediately before every `Page.navigate` or `reqwest` HTTP call**:
    1. Reject any `route` containing `'\\'` or control characters.
    2. Compute `resolved = base_url.join(route)` via WHATWG `url::Url`.
    3. If `base_url.scheme() == "file"` (Electron packaged app):
       - If `route` is a full `http(s)://` URL: require `verify_loopback_url(&resolved, &["http", "https"])`.
       - Otherwise require `route.starts_with('#')` (`resolved.scheme() == "file"`), extract `resolved.to_file_path()`, and verify `std::fs::canonicalize(&file_path)` stays inside `canonical_worktree` (rejecting root-relative `"/..."` routes that would resolve to `file:///...` outside the worktree!).
    4. Else (`http` / `https` `base_url`):
       - Require `verify_loopback_url(&resolved, &["http", "https"])`! Furthermore, whenever `route` is relative (`'/'` or `'#'`), require `resolved.origin() == base_url.origin()` so mixed-slash or authority tricks can never redirect navigation away from `base_url`'s loopback origin.
- **Mode 1 — `AppRuntimeKind::Electron` (Real Host + CDP + Preload Anti-Spoofing)**:
  1. **Launch / Connect**:
     - If `target_url_or_entry` is an already-listening loopback CDP endpoint (`http://127.0.0.1:<port>` or `ws://127.0.0.1:<port>/...`) and `start_command.is_none()`, connect directly to that CDP endpoint (enabling deterministic Mock CDP Server tests in `AC-5` while still running the full Electron identity check!).
     - Otherwise resolve Electron command: if `start_command` is `Some(cmd)`, reject known plain browser binaries (`chrome`, `google-chrome`, `chromium`, `chromium-browser`, `safari`, `firefox`) upfront (`SplitFlowError::ContractViolation`); if `None`, resolve `<worktree>/node_modules/.bin/electron` (or `config.electron_bin`) with entry `"."`. Append `--remote-debugging-address=127.0.0.1`, `--remote-debugging-port=<cdp_port>`, and `--user-data-dir=<job_dir>/profile`.
  2. **Real Electron Host & Preload Bridge Verification (Mandatory Anti-Spoofing Gate)**:
     - Poll `http://127.0.0.1:<cdp_port>/json/version` and `/json/list` (racing against early host process exit!).
     - Require `/json/version` `"Browser"` string (or `"User-Agent"`) to contain `"Electron/"` — if it reports plain `"Chrome/"` / `"HeadlessChrome/"` without `"Electron/"`, **fail closed** (`JobStatus::Failed`, recording `"anti-spoofing check failed: connected CDP host is not an Electron runtime"`).
     - Attach CDP WebSocket to the primary `type == "page"` `BrowserWindow` target (verifying `webSocketDebuggerUrl` parses via `url::Url` as `ws://` on loopback with port `== cdp_port`!).
     - Enable `Runtime.enable`, `Log.enable`, `Page.enable`, `Network.enable`, trigger `Page.reload({ ignoreCache: true })` (capturing synchronous boot & `preload` exceptions!), wait for `Page.loadEventFired` + `post_load_settle`, and evaluate `Runtime.evaluate` asserting `navigator.userAgent.includes("Electron") && document.readyState === "complete"` (and verifying `window.__SPLITFLOW_PRELOAD_ERROR__ === undefined`), recording current `window.location.href` as `initial_base_url`.
  3. **Route Traversal**:
     - For each `route` in `spec.routes_or_scenarios`, compute `nav_url = resolve_and_verify_navigation_url(&initial_base_url, route, &canonical_worktree)?` and execute `visit_and_capture(&nav_url)` (`DD-3`). (If `routes_or_scenarios` is empty and `capture_screenshots == true`, capture the post-reload boot screenshot directly.)
- **Mode 2 — `AppRuntimeKind::Web` (Optional Server + Headless Chromium CDP)**:
  1. If `start_command` resolves (explicit, `.splitflow/probe.json`, or `package.json` `preview`/`start`/`dev`), spawn the web server in its own `ProcessGroupGuard` (`pgid_server`) and poll loopback HTTP readiness on `base_url` (`target_url_or_entry` or `http://127.0.0.1:<app_port>`), failing immediately if `pgid_server` exits early.
  2. If `target_url_or_entry` points directly to a loopback CDP endpoint (`ws://127.0.0.1:...`), connect directly; otherwise spawn headless Chromium (`config.chromium_bin`) in its own `ProcessGroupGuard` (`pgid_browser`) with `["--headless=new", "--disable-gpu", "--no-first-run", "--no-default-browser-check", "--remote-debugging-address=127.0.0.1", "--remote-debugging-port=<cdp_port>", "--user-data-dir=<job_dir>/profile", "about:blank"]`.
  3. Navigate sequentially to `base_url` (when `routes_or_scenarios` is empty) or each `resolve_and_verify_navigation_url(&base_url, route, &canonical_worktree)?` in `routes_or_scenarios`.
- **Mode 3 — `AppRuntimeKind::BackendService` (Real Service Process + HTTP Smoke Scenarios)**:
  1. Resolve `start_command` (explicit, `.splitflow/probe.json`, `Cargo.toml` -> `cargo run --quiet`, or `package.json` `start`) and spawn in `ProcessGroupGuard`.
  2. Poll `base_url` (`target_url_or_entry` or `http://127.0.0.1:<app_port>/health`) until TCP/HTTP responds (racing against early process exit).
  3. Issue `reqwest` HTTP `GET` (with `redirect::Policy::none()`) to `base_url` (if `routes_or_scenarios` is empty) or each `resolve_and_verify_navigation_url(&base_url, route, &canonical_worktree)?` in `routes_or_scenarios`, asserting `200..400` status codes and verifying the service process has not crashed.
- **Mode 4 — `AppRuntimeKind::Cli` (Real Binary Process Execution)**:
  1. Resolve base `start_command` (explicit, `.splitflow/probe.json`, or `Cargo.toml` -> `cargo run --quiet --`).
  2. Execute base command once (if `routes_or_scenarios` is empty) or once per scenario argument string in `routes_or_scenarios` (splitting whitespace tokens without invoking a shell `sh -c`), each inside `ProcessGroupGuard`, streaming `stdout`/`stderr` into `output.log`, and asserting natural exit code `Some(0)` on every run.

### `DD-3`: Native CDP Session, Cross- vs. Same-Document Navigation & PNG Capture (`cdp_client.rs`)
- **Lightweight `tokio-tungstenite` CDP Multiplexer (`CdpSession`)**:
  - Connects to validated loopback `ws://127.0.0.1:<cdp_port>/devtools/page/<id>` with bounded frame/message size (`max_message_size = 32 MiB`).
  - Multiplexes monotonically increasing integer command `id`s via `oneshot` channels while continuously processing incoming CDP events on a background reader loop:
    - **`Runtime.exceptionThrown`**: formats `exceptionDetails.text`, `exception.description`, `url`, `lineNumber`, and `columnNumber` into a single deterministic string pushed to `uncaught_exceptions`.
    - **`Runtime.consoleAPICalled`**: when `params.type == "error"`, joins `params.args[]` (`value` or `description` or `unserializableValue`) into a single string pushed to `console_errors`.
    - **`Log.entryAdded`**: when `params.entry.level == "error"`, formats `entry.source`, `entry.text`, and `entry.url` into `console_errors`.
    - **`Network.responseReceived`**: tracks main-frame `type == "Document"` HTTP status codes (`>= 400` recorded as navigation failure).
    - **`Page.loadEventFired` & `Page.navigatedWithinDocument`**: broadcast on per-navigation event subscribers registered *before* issuing `Page.navigate` / `Page.reload`.
- **Cross-Document vs. Same-Document Navigation & Screenshot Sequence (`visit_and_capture`)**:
  1. Before first navigation, send and await ACKs for `Runtime.enable`, `Log.enable`, `Page.enable`, and `Network.enable`.
  2. For each validated target URL `nav_url`:
     - Subscribe to **both** `load_rx` (`Page.loadEventFired`) and `same_doc_rx` (`Page.navigatedWithinDocument`) **before** sending `Page.navigate({ url: nav_url.as_str() })` so events arriving prior to or alongside the command response are buffered without race conditions.
     - Await `Page.navigate` response (`{ frameId, loaderId, errorText }`):
       - If `errorText` is `Some(err)` and `!err.is_empty()` (e.g. `net::ERR_CONNECTION_REFUSED`), push `format!("navigation error on {nav_url}: {err}")` to `uncaught_exceptions` and fail the step immediately.
       - **Branch A — Cross-Document Navigation (`loaderId` is `Some(id)` and `!id.is_empty()`)**:
         - Await `load_rx` (`Page.loadEventFired`) bounded by remaining probe timeout, then wait `tokio::time::sleep(config.post_load_settle)` while draining CDP events.
       - **Branch B — Same-Document / Hash-Fragment Navigation (`loaderId` is `None` or empty, e.g. `#/deck`)**:
         - Per the CDP `Page.navigate` specification, Chromium performs an in-document navigation and **never fires `Page.loadEventFired`**. Do **not** wait on `load_rx`; instead await `same_doc_rx` (`Page.navigatedWithinDocument`, with a `500ms` graceful fallback in case navigating to the exact already-active hash was a no-op in the renderer) followed by `tokio::time::sleep(config.post_load_settle)` while draining CDP events.
     - If `spec.capture_screenshots == true`:
       - Call `Page.captureScreenshot({ format: "png" })`, base64-decode `result.data`, validate non-empty 8-byte PNG signature `\x89PNG\r\n\x1a\n` (invalid payload -> `SplitFlowError::Verifier`), write atomically to `<job_dir>/screenshots/step-<index:02>.png` (`0o600`), and record its canonical path string in `screenshot_paths`.

### `DD-4`: Fail-Closed Verdict & Zero-Orphan Process-Group Cleanup Guard (`process_guard.rs`, `verifier.rs`)
- **Worktree Purity Audit (`WorktreePuritySnapshot`)**:
  - Before launching any host process, snapshot `git -C <canonical_worktree> status --porcelain=v1 -z -uall --ignored=matching` (fingerprinting any pre-existing dirty/untracked/non-exempt-ignored files via SHA-256 and exempting standard non-symlink build caches `target`, `node_modules`, `dist`, `build`).
  - After all host process groups are terminated, re-scan `canonical_worktree`: if any new or mutated non-exempt file appeared inside `canonical_worktree` during the probe, record offending paths in `metadata["worktree_polluted_files"]` and force `JobStatus::Failed`!
- **Fail-Closed Terminal Verdict (`AC-3`)**:
  - Precedence of terminal `JobStatus`:
    1. `JobStatus::Stopped` if `stop_job` cancellation token fired.
    2. `JobStatus::TimedOut` if overall `Duration::from_secs(spec.timeout_seconds)` elapsed.
    3. `JobStatus::Failed` if ANY of the following occurred:
       - Host spawn / readiness / CDP handshake / screenshot capture error;
       - Unexpected host process exit (for `Electron`, `Web` server, `BackendService` exiting before supervisor teardown) or non-zero exit code (for `Cli`);
       - HTTP status `>= 400` or `Page.navigate` `errorText`;
       - `!uncaught_exceptions.is_empty()`;
       - `spec.fail_on_console_error && !console_errors.is_empty()`;
       - `!worktree_polluted_files.is_empty()`.
    4. `JobStatus::Succeeded` otherwise.
- **Zero-Orphan Process-Group Guard (`ProcessGroupGuard`)**:
  - Every spawned OS process uses `Command::process_group(0)` (`pgid == leader_pid`) and `kill_on_drop(true)`.
  - Leader exit is watched via `libc::waitid(libc::P_PID, pgid as libc::id_t, &mut siginfo, libc::WEXITED | libc::WNOWAIT)` so `pgid` remains kernel-pinned as an unreaped zombie until all signals complete:
    - **`shutdown(&mut self, grace: Duration)`**: sends `libc::kill(-pgid, libc::SIGTERM)`, polls non-zombie group liveness (`KERN_PROC_PGRP` on macOS / `/proc/<pid>/stat` on Linux) up to `grace`, escalates with `libc::kill(-pgid, libc::SIGKILL)`, marks `reaped = true`, calls `child.wait().await`, and bounds `stdout`/`stderr` pipe draining to `200ms`.
    - **`impl Drop for ProcessGroupGuard`**: if `!self.reaped`, immediately sends `unsafe { libc::kill(-self.pgid, libc::SIGKILL) }` (safe because `child.wait()` has not yet been called!) and removes `<job_dir>/profile` & `<job_dir>/tmp` scratch directories (retaining `snapshot.json`, `output.log`, and `screenshots/*.png`).

### `DD-5`: Decoupled Async Probe Supervisor (`supervisor.rs`)
- **`ProbeSessionSupervisor` (`StandaloneProbeSupervisor`)**:
  - Provides both async probe task hosting and an implementation of `splitflow_core::JobSupervisor` (`poll` & `stop`), persisting `<canonical_state_dir>/<job_id>/snapshot.json` and `output.log` with strict `validate_job_id` (`^[a-zA-Z0-9_-]{1,64}$`) and `<= 200`-line `log_tail` clamping.
  - Calling `CdpProbeVerifier::dispatch_probe(spec)` validates Gates 1–3 (`DD-1`) synchronously, persists initial `JobStatus::Queued` -> `JobStatus::Running` `snapshot.json`, spawns the async probe session with a `CancellationToken` wired to `JobSupervisor::stop(job_id, reason)` and `tokio::time::timeout(Duration::from_secs(spec.timeout_seconds), ...)`, and returns `Ok(job_id)` in milliseconds.

### `DD-6`: Workspace Dependencies & Crate Structure
- Root `Cargo.toml`:
  - Add `"crates/splitflow-verifier-cdp"` to `[workspace.members]`.
  - Add `futures-util = "0.3"` and `tokio-tungstenite = "0.24"` to `[workspace.dependencies]`.
- `crates/splitflow-verifier-cdp/Cargo.toml`:
  - `[dependencies]`: `async-trait`, `base64`, `chrono`, `futures-util`, `libc`, `reqwest`, `serde`, `serde_json`, `sha2`, `splitflow-core`, `tokio` (`fs`, `io-util`, `macros`, `net`, `process`, `rt`, `sync`, `time`), `tokio-tungstenite`, `tracing`, `url`, `uuid`.
  - `[dev-dependencies]`: `axum` (for Mock CDP `/json/version`, `/json/list`, WebSocket upgrade, and test BackendService endpoints), `tempfile`, `tokio` (`macros`, `rt-multi-thread`).
