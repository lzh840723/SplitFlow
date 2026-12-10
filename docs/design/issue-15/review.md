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
- **Verdict**: **APPROVED** (including resolution of both PR #29 Codex Review inline findings)

---

## 1. Frozen Contract & Cross-Crate Reconciliation Audit

1. **`LocalVerifierAdapter` Parity & `report_relpath` Worktree Isolation (`PASS`)**:
   - `verifier_name` (`"macos_gemini_gui"`), `dispatch_gui_playbook`, and `dispatch_probe` (`Err(SplitFlowError::Unsupported)`) match `crates/splitflow-core/src/traits.rs` verbatim.
   - Reconciles `crates/splitflowd/src/tools.rs` (`report_relpath: ".splitflow/gui-report-issue-<N>.json"`) with Issue `#15`'s strict zero-worktree-pollution rule: `DD-1` validates `report_relpath` against traversal attacks while always writing and watching `<SPLITFLOW_STATE_DIR>/<job_id>/it-report.json` (`TC-02`, `TC-04`).
2. **Cross-Platform CI Testability (`PASS`)**:
   - Abstracting `DesktopSessionProbe` and cancellable `OsascriptExecutor` (`DD-1`, `DD-2`) allows the full test suite (`TC-01`..`TC-06`) to compile and run on headless Linux CI sandboxes as well as macOS.

## 2. Security, Concurrency & Lifecycle Audit (Including PR #29 Review Closure)

1. **Unified Dispatch-Relative Deadline & Cancellation Across `osascript` and Report Watcher (`PASS` — closes P2 #1 on `DD-2`/`DD-4`)**:
   - A single dispatch-relative `job_deadline` and `cancel_rx` govern both `OsascriptExecutor::execute` (clamping `invocation.timeout = config.osascript_timeout.min(remaining_job_budget)` and killing `-pgid` + awaiting `child.wait()` before returning) and `watch_for_report`. `ActiveGuiSlotGuard` is only dropped after executor termination and watcher cleanup complete (`TC-06(2)(3)`).
2. **SHA-256 Content-Fingerprinted `WorktreePuritySnapshot` (`PASS` — closes P2 #2 on `DD-4`)**:
   - `WorktreePuritySnapshot` captures `pre_head` plus `(index_stage_oid, DiskFingerprint)` (SHA-256 for regular files, target path for symlinks) across `git status --porcelain=v1 -z -uall --ignored=matching` (exempting only non-symlink standard build caches). In-place mutations to pre-existing untracked or modified files inside the worktree are deterministically detected and force `JobStatus::Failed` (`TC-04`, `TC-05(e)`).
3. **Compile-Time Uninterpolated AppleScript (`&'static str` + `on run argv`) & Screenshot Exfiltration Guard (`PASS`)**:
   - `OsascriptInvocation.script_stdin` is `&'static str` with zero `do shell script` calls, and `report.screenshot_paths` must canonicalize inside `<SPLITFLOW_STATE_DIR>/<job_id>/` as regular `\x89PNG` files (`TC-03`, `TC-05(d)`).

## 3. Traceability & Independent Oracle Check

- All requirements `REQ-1`..`REQ-4` trace cleanly to `DD-1`..`DD-5` and `TC-01`..`TC-06` with zero orphan nodes. Ready for merge into `main`.
