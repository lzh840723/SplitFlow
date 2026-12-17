# Issue #64 Authorized Scope (`dflow` v3)

- **Repository**: `lzh840723/SplitFlow`
- **Issue**: `#64` — `feat(tauri-qa): 新增可复用 Tauri 2 通用 Loopback QA 插件 crate (splitflow-tauri-qa)`
- **Baseline Commit**: `e2fd0f3490062c5e2cf54ed128da29d6daed2846` (`main`)
- **Authorization Source**: User explicitly instructed on 2026-12-17: "就按这个分别开issue用dflow做吧" targeting the two-repo split (`SplitFlow` reusable `splitflow-tauri-qa` crate + `DropZone` business glue).
- **Allow Merge**: `true` (continuous `dflow` mode without `--no-merge`; includes docs PR merge, implementation PR merge, Issue close, and safe worktree cleanup after all independent reviews & gates pass).

## Requirements & Acceptance Criteria
- `REQ-64-01` (AC-1): Add `crates/splitflow-tauri-qa` to `SplitFlow` workspace; strictly active ONLY when `cfg!(debug_assertions)` and `SPLITFLOW_TAURI_DRIVER_PORT` parses to `u16 > 0`; complete no-op otherwise; constant-time `x-splitflow-token` auth rejecting mismatches with HTTP `401`.
- `REQ-64-02` (AC-2): Implement loopback `127.0.0.1:<port>` HTTP/1.1 server for `GET /__splitflow/v1/health`, `POST /__splitflow/v1/exec` (`call_fn`, `eval`, `navigate`, `switch_window`), and `GET /__splitflow/v1/screenshot?window=<label>` 100% wire-compatible with `crates/splitflow-verifier-cdp/src/tauri_driver.rs` (`SplitFlow#59`), plus `window.__SPLITFLOW_QA__` initialization script (error/console capture, rolling 240-frame `rAF` profiler, DOM-ready heartbeat).
- `REQ-64-03` (AC-3): On macOS, implement in-process `WKWebView` `takeSnapshot` (primary, TCC Screen-Recording free) returning raw PNG bytes (`PNG_MAGIC_HEADER`), `NSWindow windowNumber` (`CGWindowID`) resolution, and `/usr/sbin/screencapture -x -o -l <wid>` fallback; provide `configure_context` for per-port `identifier` isolation (`WKWebsiteDataStore`) and QA-only CSP `'unsafe-eval'` injection.
- `REQ-64-04` (AC-4): Add unit tests and wire-protocol compatibility tests against `splitflow-verifier-cdp`, passing `cargo test --workspace`.

## In-Scope / Out-of-Scope
- **In-Scope**: `Cargo.toml` (workspace members/deps), `crates/splitflow-tauri-qa/**`, `crates/splitflow-verifier-cdp/src/tauri_driver.rs` (only if adding protocol compat tests — no breaking wire changes), `docs/design/issue-64/**`, `README.md` (brief crate index note if appropriate).
- **Out-of-Scope**: DropZone-specific audio/MIDI/B2B logic (belongs to `DropZone#320`), Windows full desktop node runner (`SplitFlow#37`), production release exposure of any QA socket/CSP relaxation.
