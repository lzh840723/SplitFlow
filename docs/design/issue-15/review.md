# Issue #15 Independent Design Review (`design-reviewer`)

- **Reviewed Artifacts**:
  - `docs/design/issue-15/design.md`
  - `docs/design/issue-15/test-design.md`
  - `docs/design/issue-15/traceability.json`
- **Baseline Checked Against**:
  - `main` HEAD (`8b1fd0cb094681cd6d439de7383f0b394976d52f`, post-PR #28 `splitflow-verifier-cdp`)
  - `crates/splitflow-core/src/traits.rs` (`LocalVerifierAdapter`, `JobSupervisor`)
  - `crates/splitflow-core/src/models.rs` (`GuiPlaybookSpec`, `JobSnapshot`, `JobStatus`)
  - `crates/splitflow-core/src/error.rs` (`SplitFlowError`)
  - `crates/splitflowd/src/tools.rs` (`dispatch_local_gemini_gui` lines 400-443)
  - `contracts/mcp-tools.schema.json` & `.env.example`
- **Verdict**: **APPROVED**

---

## 1. Frozen Contract & Cross-Crate Reconciliation Audit

1. **`LocalVerifierAdapter` Parity & `report_relpath` Worktree Isolation (`PASS`)**:
   - `verifier_name` (`"macos_gemini_gui"`), `dispatch_gui_playbook`, and `dispatch_probe` (`Err(SplitFlowError::Unsupported)`) match `crates/splitflow-core/src/traits.rs` verbatim.
   - Reconciles `crates/splitflowd/src/tools.rs` (`report_relpath: ".splitflow/gui-report-issue-<N>.json"`) with Issue `#15`'s strict zero-worktree-pollution rule: `DD-1` validates `report_relpath` against traversal attacks while always writing and watching `<SPLITFLOW_STATE_DIR>/<job_id>/it-report.json` (`TC-02`, `TC-04`).
2. **Cross-Platform CI Testability (`PASS`)**:
   - Abstracting `DesktopSessionProbe` and `OsascriptExecutor` (`DD-1`, `DD-2`) allows the full test suite (`TC-01`..`TC-06`) to compile and run on headless Linux CI sandboxes as well as macOS (`#[cfg(target_os = "macos")]` scoped strictly to `SystemMacOsDesktopProbe`).

## 2. Security, Concurrency & Watcher Reliability Audit

1. **Compile-Time Uninterpolated AppleScript (`&'static str` + `on run argv`) (`PASS`)**:
   - `OsascriptInvocation.script_stdin` is typed as `&'static str` (`APPLE_SCRIPT_DRIVER`) with zero `do shell script` calls, passing `app_name` and `compiled_prompt` solely as OS `argv` items after `"-"` (`osascript -l AppleScript - <app_name> <prompt>`), eliminating quote/newline escaping bugs and command injection (`TC-03`).
2. **Single-Active-GUI-Session Mutual Exclusion (`PASS`)**:
   - Prevents concurrent GUI playbooks from colliding on macOS foreground focus, keystrokes, or clipboard state (`DD-1` Gate ④, `TC-02`).
3. **Hybrid `notify` + Ticker Watcher & Screenshot Path Exfiltration Guard (`PASS`)**:
   - Pairing `notify::RecommendedWatcher` with a `200ms` fallback ticker prevents macOS FSEvents/kqueue rename coalescing hangs; partial-EOF settle retries prevent split-write races while failing fast on malformed JSON; and every entry in `report.screenshot_paths` must canonicalize inside `<SPLITFLOW_STATE_DIR>/<job_id>/` as a non-symlink regular file with `\x89PNG` magic bytes (`TC-04`, `TC-05`).

## 3. Traceability & Independent Oracle Check

- All requirements `REQ-1`..`REQ-4` trace cleanly to `DD-1`..`DD-5` and `TC-01`..`TC-06` with zero orphan nodes. Ready for PR submission.
