# Issue #51 Authorized Scope (`dflow` v3)

- **Repository**: `lzh840723/SplitFlow`
- **Issue**: `#51` — `feat(verifier-cdp): 采用 --remote-debugging-port=0 + DevToolsActivePort 消除端口 TOCTOU 并支持 Browser.close 优雅退出`
- **Issue URL**: `https://github.com/lzh840723/SplitFlow/issues/51`
- **Baseline Commit**: `46198c46cdf8a9e2922f0538803fd4c21c9377ff` (`main`)
- **Authorization Source**: User explicitly invoked `/dflow 51` in conversation `d7b43f69-b378-421d-b4f5-58a397183b31` (`<USER_REQUEST>/dflow 51</USER_REQUEST>`), authorizing continuous execution across `dplan` (design, independent review, pure-docs PR merge & cleanup), `dtask` (implementation, unit/workspace testing & independent review), and `dclose` (implementation PR merge, integration verification, Issue closure & worktree cleanup) without `--no-merge`.
- **Allow Merge**: `true`

## Requirements & Acceptance Criteria (Verbatim Mapping from Issue #51)

- **`REQ-51-01` (AC-1 — Zero-TOCTOU Atomic Port Negotiation & Strict `127.0.0.1` Validation)**:
  When launching managed Chromium / Electron CDP hosts, prepare a task-isolated temporary profile directory per CDP probe instance (cleaning any stale `DevToolsActivePort` before spawn), launch by default with `--remote-debugging-port=0 --remote-debugging-address=127.0.0.1` and isolated `--user-data-dir`, and poll/parse `<profile_dir>/DevToolsActivePort` (line 1 port number in `1..=65535`, line 2 browser-level WebSocket path) while strictly validating and connecting only to `127.0.0.1` (`ws://127.0.0.1:<port>/...`).
- **`REQ-51-02` (AC-2 — Backward Compatibility with External Custom Launch Templates)**:
  If a user-supplied custom `start_command` (via `IntegrationProbeSpec.start_command` or `.splitflow/probe.json`) explicitly uses a port placeholder (such as `{cdp_port}`) or explicit fixed remote debugging port and does not write `DevToolsActivePort`, continue to work via a deterministic fixed-port compatibility path without breaking existing `.splitflow/probe.json` configurations.
- **`REQ-51-03` (AC-3 — `Browser.close` Graceful Exit with `ProcessGroupGuard` Signal Kill Fallback)**:
  After probe action steps and screenshot capture complete, prioritize sending `Browser.close` over CDP and waiting a short graceful exit window (`300ms..=500ms`) for managed CDP hosts to flush state and release profile locks; if the host process group has not exited within the grace window, `ProcessGroupGuard` must still deterministically reap 100% of the child process tree (`SIGTERM -> grace -> SIGKILL`) with zero zombie processes and zero residual temporary profile directories.
- **`REQ-51-04` (AC-4 — Unit Tests & Full-Workspace Zero Regression)**:
  Add unit and integration tests covering normal `DevToolsActivePort` negotiation, malicious/truncated/corrupt `DevToolsActivePort` and WebSocket URL rejection, backward-compatible `{cdp_port}` fallback, and `Browser.close` graceful exit + timeout force-kill fallback, with `cargo test --workspace` passing 100%.

## Explicit Business / Technical Rules & Constraints

1. **Allowed Implementation Paths**:
   - `crates/splitflow-verifier-cdp/src/launcher.rs`
   - `crates/splitflow-verifier-cdp/src/cdp_client.rs`
   - `crates/splitflow-verifier-cdp/src/verifier.rs`
   - `crates/splitflow-verifier-cdp/src/process_guard.rs`
   - `crates/splitflow-verifier-cdp/src/lib.rs`
   - Design & verification artifacts under `docs/design/issue-51/` (pure-design PR in `dplan`; implementation PR modifies only the allowed paths above).
2. **Explicit Out-of-Scope**:
   - Do NOT modify public frozen contract signatures of `LocalVerifierAdapter` or `IntegrationProbeSpec` in `splitflow-core`.
   - Do NOT alter Stage 4a (`runtime_kind="cli"`) or `backend_service` non-browser probe launch paths (nor `runtime_kind="tauri"` loopback QA driver launch path).
   - Do NOT send unsolicited `Browser.close` to unmanaged external CDP endpoints attached via direct-attach `target_url_or_entry` (`start_command == None` with `http(s)://` or `ws://` URL).
