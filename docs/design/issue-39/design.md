# Issue #39 Detailed Design (`design.md`)

- **Issue**: `lzh840723/SplitFlow#39` — `feat(verifier-cdp,mcp): Phase 2A — CDP 真机交互动作序列剧本与截图 MCP ImageContent 直传云端 Gemini 视觉裁决`
- **Baseline Commit**: `3434283651847b5109bab1ae079588c8d201c05f`
- **Status**: Frozen (`dplan`)

## 1. Requirements & Scope Summary

- **`REQ-39-1` (Backward-Compatible Structured CDP Interactive Action Playbook)**: Extend `IntegrationProbeSpec` and `run_integration_probe` with an optional flat-schema `steps` sequence (`navigate`, `wait_for`, `click`, `fill`, `press_key`, `assert_visible`, `assert_text`, `sleep_ms`, `screenshot`) for `electron` and `web` runtimes while preserving 100% backward compatibility with `routes_or_scenarios`. Record `failed_step_index`, failure diagnostic summary, and automatic failure-site screenshot (`step-XX-failed.png`) on any step failure.
- **`REQ-39-2` (Zero-Injection CDP Execution & Post-Action URL Containment)**: Pass all selectors, text inputs, assertions, and keys strictly via JSON-serialized CDP `Runtime.callFunctionOn` arguments (`arguments: [{"value": ...}]`) against compile-time static JS helpers (zero dynamic JS source concatenation), and verify after interactive transitions (and via `Page.frameNavigated` top-frame events) that active URLs remain strictly confined to loopback HTTP(S) or canonical worktree `file://` origins.
- **`REQ-39-3` (MCP `ImageContent` Screenshot Delivery & Size/Sandbox Guards)**: Extend `poll_job` with `include_screenshots: bool` (default `false`) and `max_screenshots: usize` (default `4`, range `1..=10`). When `include_screenshots == true` and the polled job is in a terminal state, append validated `ContentBlock::image(base64, "image/png")` blocks after the JSON snapshot `ContentBlock::text`, enforcing canonical `<state_dir>/<channel>/<job_id>/screenshots/` confinement, non-symlink checks, 8-byte PNG magic verification, a 4 MiB per-image cap, and an 8 MiB cumulative raw-byte cap.
- **`REQ-39-4` (Contract, `SPLITFLOW_MCP_INSTRUCTIONS`, `SKILL.md` & `README.md` Sync)**: Synchronize `contracts/mcp-tools.schema.json`, `crates/splitflowd/src/tools.rs`, `skills/splitflow-orchestrator/SKILL.md`, and `README.md` so UI issues run Stage 4b interactive `steps` probes and inspect real pixel frames via `poll_job(..., include_screenshots=true)`.

## 2. Detailed Design Decisions

### `DD-39-1`: Core Domain Models & Pre-Dispatch Step Validation

**Target Files**:
- `crates/splitflow-core/src/models.rs` & `crates/splitflow-core/src/lib.rs`
- `crates/splitflow-verifier-cdp/src/config.rs`
- `crates/splitflow-verifier-macos/src/lib.rs` (unit test `IntegrationProbeSpec` struct literal `steps: vec![]` compatibility update only)

**Specifications**:
1. **Flat JSON-Schema-Friendly `ProbeActionKind` & `ProbeActionStep` (`splitflow-core/src/models.rs`)**:
   - Define and re-export from `splitflow-core`:
     - `ProbeActionKind` (`#[serde(rename_all = "snake_case")]`): `Navigate`, `WaitFor`, `Click`, `Fill`, `PressKey`, `AssertVisible`, `AssertText`, `SleepMs`, `Screenshot`.
     - `ProbeActionStep`:
       - `pub action: ProbeActionKind`
       - `#[serde(default, skip_serializing_if = "Option::is_none")] pub route: Option<String>`
       - `#[serde(default, skip_serializing_if = "Option::is_none")] pub selector: Option<String>`
       - `#[serde(default, skip_serializing_if = "Option::is_none")] pub value: Option<String>`
       - `#[serde(default, skip_serializing_if = "Option::is_none")] pub timeout_ms: Option<u64>`
       - `#[serde(default, skip_serializing_if = "Option::is_none")] pub label: Option<String>`
   - Add `#[serde(default)] pub steps: Vec<ProbeActionStep>` to `IntegrationProbeSpec`.
2. **Synchronous Fail-Closed Validation (`pub fn validate_probe_steps(runtime_kind: AppRuntimeKind, steps: &[ProbeActionStep]) -> SplitFlowResult<()>` in `splitflow-verifier-cdp/src/config.rs`, invoked by `validate_target_and_routes` and `tools.rs`)**:
   - Constants: `pub const MAX_PROBE_STEPS: usize = 64;`, `pub const DEFAULT_STEP_TIMEOUT_MS: u64 = 5_000;`, `pub const MAX_STEP_TIMEOUT_MS: u64 = 60_000;`, `pub const MAX_SLEEP_MS: u64 = 30_000;`, `pub const MAX_SELECTOR_CHARS: usize = 1024;`, `pub const MAX_STEP_VALUE_BYTES: usize = 16_384;`, `pub const MAX_STEP_LABEL_CHARS: usize = 32;`.
   - Reject `steps.len() > MAX_PROBE_STEPS` with `SplitFlowError::ContractViolation`.
   - If `!steps.is_empty()` and `!matches!(runtime_kind, AppRuntimeKind::Electron | AppRuntimeKind::Web)`, reject with `SplitFlowError::ContractViolation` (`"interactive CDP 'steps' are only supported for 'electron' and 'web' runtimes"`).
   - For every step `(idx, step)`:
     - If `step.label` is `Some(lbl)`: must be `1..=32` chars matching `[A-Za-z0-9_-]` (`c.is_ascii_alphanumeric() || c == '-' || c == '_'`).
     - Validate `timeout_ms` when `Some(ms)`: for `SleepMs` must be `1..=MAX_SLEEP_MS`; for all other actions must be `1..=MAX_STEP_TIMEOUT_MS`.
     - Action-specific required fields:
       - `Navigate`: `route` must be `Some(r)` passing `validate_route_entry(r)`.
       - `WaitFor` | `Click` | `AssertVisible`: `selector` must be `Some(s)` with `1..=MAX_SELECTOR_CHARS` chars, `!s.trim().is_empty()`, and `!s.contains('\0')`.
       - `Fill`: `selector` valid as above, and `value` must be `Some(v)` (empty string `""` permitted to clear inputs) with `v.len() <= MAX_STEP_VALUE_BYTES` and `!v.contains('\0')`.
       - `AssertText`: `selector` valid as above, and `value` must be `Some(v)` with `!v.is_empty()`, `v.len() <= MAX_STEP_VALUE_BYTES`, and `!v.contains('\0')`.
       - `PressKey`: `value` must be `Some(k)` with `!k.trim().is_empty()`, `1..=32` chars, and `!k.chars().any(char::is_control)`; if `selector` is `Some(s)`, validate `s` as above.
       - `SleepMs`: `timeout_ms` must be `Some(ms)` in `1..=MAX_SLEEP_MS`.
       - `Screenshot`: no extra required fields (`label` optional).

### `DD-39-2`: Zero-Injection CDP Action Runner & URL Containment Guard

**Target Files**:
- `crates/splitflow-verifier-cdp/src/cdp_client.rs`
- `crates/splitflow-verifier-cdp/src/launcher.rs`
- `crates/splitflow-verifier-cdp/src/verifier.rs`

**Specifications**:
1. **Parameterized `call_global_function` (`cdp_client.rs`)**:
   - Implement `pub async fn call_global_function(&self, function_declaration: &'static str, args: Vec<Value>, timeout: Duration) -> SplitFlowResult<Value>`:
     - Obtains the current page's `globalThis` `objectId` via `Runtime.evaluate({ "expression": "globalThis", "returnByValue": false })`.
     - Invokes `Runtime.callFunctionOn` with `functionDeclaration: function_declaration` (`&'static str`), `objectId`, `arguments: args.into_iter().map(|v| json!({ "value": v })).collect()`, `returnByValue: true`, `awaitPromise: true`.
     - Best-effort releases `objectId` via `Runtime.releaseObject`.
     - If `exceptionDetails` is present, records it via `push_uncaught_exception` and returns `Err(SplitFlowError::Verifier(...))`.
   - Zero user/LLM input is ever interpolated into `function_declaration`.
2. **Static JS Helpers & CDP Key Dispatch (`cdp_client.rs`)**:
   - Visibility helper checks `el = document.querySelector(selector)`: non-null, `style.display !== 'none'`, `style.visibility !== 'hidden'`, `style.opacity !== '0'`, and `(rect.width > 0 || rect.height > 0 || el.getClientRects().length > 0)`.
   - `Click`: polls every `50ms` until visible and `!el.disabled`; scrolls into view (`block: 'center'`), focuses, and invokes `el.click()` (falling back to `MouseEvent('click', { bubbles: true, cancelable: true, composed: true })`), then sleeps `post_load_settle`.
   - `Fill`: polls until visible and `!el.disabled && !el.readOnly`; focuses element, invokes native prototype `value` setter (`HTMLInputElement` / `HTMLTextAreaElement` / `HTMLSelectElement`) so React 18/19 controlled state trackers update reliably (falling back to `el.value = text` or `textContent` for `[contenteditable]`), and dispatches bubbling `input` and `change` events.
   - `PressKey`: if `selector` is provided, polls until visible and focuses it; then dispatches trusted CDP `Input.dispatchKeyEvent` (`keyDown` + `keyUp` with `key`, mapping standard virtual key codes `Enter`=`13`, `Escape`=`27`, `Tab`=`9`, `Backspace`=`8`, `Space`/`" "`=`32`, `ArrowUp`=`38`, `ArrowDown`=`40`, `ArrowLeft`=`37`, `ArrowRight`=`39`) and sleeps `50ms`.
   - `AssertText`: polls every `50ms` up to step timeout until element exists and `(el.innerText ?? el.textContent ?? el.value ?? '')` contains `expected`; on timeout, includes actual observed text (truncated to 200 chars) in the error message.
   - `capture_screenshot_with_suffix(&self, screenshot_dir: &Path, step_index: usize, suffix: Option<&str>, timeout: Duration) -> SplitFlowResult<String>`: writes `step-{step_index:02}.png` when `suffix` is `None`, or `step-{step_index:02}-{suffix}.png` when `Some(s)` (atomic write `0o600` + PNG magic validation).
3. **Step Execution Loop, Post-Step URL Guard & Failure-Site Screenshot (`launcher.rs` & `verifier.rs`)**:
   - Extend `ProbeRunOutput` with `pub failed_step_index: Option<usize>`; in `verifier.rs`, if `Some(idx) = run_output.failed_step_index`, insert `"failed_step_index": idx` into `snapshot.metadata`.
   - Record top-frame `Page.frameNavigated` URLs (when `frame.parentId` is absent/null) in `CdpTelemetry.navigated_urls: Vec<String>`.
   - When `spec.steps.is_empty()`, `run_electron_probe` and `run_web_probe` behave 100% identically to baseline.
   - When `!spec.steps.is_empty()`:
     - On `Web`: if `!spec.routes_or_scenarios.is_empty()`, visit those routes first; else if `spec.steps[0].action != ProbeActionKind::Navigate`, navigate to `base_url` first so the page is loaded before DOM actions run.
     - On `Electron`: if `!spec.routes_or_scenarios.is_empty()`, visit those routes first on top of the initial loaded Electron window.
     - Execute `spec.steps.iter().enumerate()`:
       - Before each step, check spawned host/browser `ProcessGroupGuard::check_early_exit`.
       - Execute the step with effective timeout `Duration::from_millis(step.timeout_ms.unwrap_or(DEFAULT_STEP_TIMEOUT_MS)).min(step_timeout)`.
       - After `Navigate`, `Click`, or `PressKey` (and across any newly recorded `CdpTelemetry.navigated_urls`), verify origin containment (`verify_active_location_url` on `window.location.href` and `navigated_urls`):
         - On `Web`: must parse as `Url` passing `verify_loopback_url(&u, &["http", "https"])` (ignoring initial `"about:blank"`).
         - On `Electron`: must parse as `Url` where either `u.scheme() == "http" || u.scheme() == "https"` passing `verify_loopback_url`, OR (`initial_base_url.scheme() == "file"` and `u.scheme() == "file"` whose canonical file path starts with `canonical_worktree`).
       - On step error: set `output.failed_step_index = Some(step_idx)` and `output.failure_reason = Some(format!("step #{step_idx} ({action:?}) failed: {err}"))`; if `spec.capture_screenshots`, best-effort capture `step-{step_idx:02}-failed.png` and push to `output.screenshot_paths`; break.
     - After all steps succeed: if `spec.capture_screenshots && output.screenshot_paths.is_empty()`, capture a final `step-00.png` and push to `output.screenshot_paths`.

### `DD-39-3`: `poll_job` MCP `ImageContent` Attachment & Sandbox/Budget Guards

**Target Files**:
- `crates/splitflowd/src/tools.rs`
- `contracts/mcp-tools.schema.json`

**Specifications**:
1. **Wire Parameters**:
   - Extend `RunIntegrationProbeArgs` in `tools.rs` and `run_integration_probe` in `contracts/mcp-tools.schema.json` with optional `steps`:
     - `#[serde(default)] pub steps: Vec<ProbeActionStep>` (matching flat JSON schema 1:1).
     - Validate `validate_probe_steps(args.runtime_kind.into(), &args.steps)` in `tools.rs` before worktree lookup so invalid step schemas return JSON-RPC `-32602` (`ErrorData::invalid_params`).
   - Extend `PollJobArgs` in `tools.rs` and `poll_job` in `contracts/mcp-tools.schema.json` with:
     - `#[serde(default)] pub include_screenshots: bool` (default `false`)
     - `#[serde(default = "default_max_screenshots")] pub max_screenshots: usize` (default `4`, minimum `1`, maximum `10`).
   - Constants in `tools.rs`:
     - `pub const DEFAULT_POLL_MAX_SCREENSHOTS: usize = 4;`
     - `pub const MAX_POLL_SCREENSHOTS_LIMIT: usize = 10;`
     - `pub const MAX_SINGLE_SCREENSHOT_BYTES: u64 = 4 * 1024 * 1024;` (4 MiB)
     - `pub const MAX_TOTAL_SCREENSHOT_BYTES: u64 = 8 * 1024 * 1024;` (8 MiB)
   - Validate `1 <= args.max_screenshots && args.max_screenshots <= MAX_POLL_SCREENSHOTS_LIMIT` up front (returning JSON-RPC `-32602` `ErrorData::invalid_params` otherwise).
2. **Terminal-Only Sandboxed PNG Loader**:
   - When `args.include_screenshots && is_terminal_status(snapshot.status)`:
     - Resolve channel subdir from `snapshot.channel`: `"verifier_cdp"` -> `"cdp"`, `"verifier_macos_gui"` -> `"gui"`; for other channels, set `attached_screenshot_count = 0` and return text block only.
     - Validate `snapshot.job_id` contains only ASCII alphanumeric, `-`, `_`.
     - Verify `state_dir`, `<channel_dir>`, `<job_dir>`, and `<job_dir>/screenshots` via `fs::symlink_metadata` (none may be a symlink) and canonicalize `allowed_dir = fs::canonicalize(screenshots_dir)`.
     - Iterate `snapshot.screenshot_paths`, collecting up to `args.max_screenshots` valid PNGs:
       - Resolve candidate path (absolute as-is, or relative joined to `job_dir`).
       - Check `fs::symlink_metadata(&candidate)`: must exist, must NOT be a symlink, must be a regular file, and `8 <= meta.len() <= MAX_SINGLE_SCREENSHOT_BYTES`.
       - Canonicalize `real_path = fs::canonicalize(&candidate)`: must satisfy `real_path.starts_with(&allowed_dir)` (any path outside `allowed_dir`, symlink, or invalid file is skipped and incremented in `skipped_screenshot_count`).
       - Check `cumulative_bytes + meta.len() <= MAX_TOTAL_SCREENSHOT_BYTES` (if exceeded, stop attaching further images and increment `omitted_screenshot_count`).
       - Read file bytes, verify `&bytes[..8] == b"\x89PNG\r\n\x1a\n"`, Base64-encode (`base64::engine::general_purpose::STANDARD.encode(&bytes)`), and push `ContentBlock::image(b64, "image/png")`.
     - Record `snapshot.metadata["attached_screenshot_count"] = json!(image_blocks.len())` (and if `skipped_screenshot_count > 0`, `snapshot.metadata["skipped_screenshot_count"] = json!(skipped_screenshot_count)`), serialize `snapshot` as `ContentBlock::text(serialized)` at index `0`, followed by `image_blocks` in `CallToolResult::success(blocks)`.

### `DD-39-4`: `SPLITFLOW_MCP_INSTRUCTIONS`, `SKILL.md` & `README.md` Sync

**Target Files**:
- `crates/splitflowd/src/tools.rs`
- `skills/splitflow-orchestrator/SKILL.md`
- `README.md`

**Specifications**:
1. Update `SPLITFLOW_MCP_INSTRUCTIONS` (`<= 1,200` UTF-8 bytes, retaining all required contract tokens plus `"include_screenshots"`) to instruct using interactive `steps` + `poll_job(include_screenshots=true)` in Stage 4b for UI verification.
2. Update `skills/splitflow-orchestrator/SKILL.md` and `README.md` Stage 4b guidance so Electron/Web UI issues execute multi-step CDP `steps` (`wait_for` / `click` / `fill` / `press_key` / `assert_text` / `screenshot`) and inspect inline `ImageContent` screenshots via `poll_job(job_id, wait_seconds=25, include_screenshots=true)` before `dclose`.
