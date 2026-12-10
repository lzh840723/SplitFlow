# Issue #14 Independent Design Review (`design-reviewer`)

- **Reviewed Artifacts**:
  - `docs/design/issue-14/design.md`
  - `docs/design/issue-14/test-design.md`
  - `docs/design/issue-14/traceability.json`
- **Baseline Checked Against**:
  - `main` HEAD (`d07d3559324dc761d3a3e08a959634d264280a6a`, post-PR #24 `#13 dplan`)
  - `crates/splitflow-core/src/traits.rs` (`LocalVerifierAdapter`, `JobSupervisor`)
  - `crates/splitflow-core/src/models.rs` (`IntegrationProbeSpec`, `AppRuntimeKind`, `JobSnapshot`, `JobStatus`)
  - `crates/splitflow-core/src/error.rs` (`SplitFlowError`)
  - `crates/splitflowd/src/tools.rs` (`run_integration_probe`, `poll_job`, `stop_job`)
  - `contracts/mcp-tools.schema.json` & `.env.example`
- **Verdict**: **APPROVED**

---

## 1. Frozen Contract & Gateway Integration Audit

1. **`LocalVerifierAdapter` & `splitflowd` Default-`None` Compatibility (`PASS`)**:
   - `verifier_name` (`"cdp_probe"`), `dispatch_probe`, and `dispatch_gui_playbook` (`Err(SplitFlowError::Unsupported)`) match `crates/splitflow-core/src/traits.rs` and `crates/splitflowd/src/tools.rs` (`lines 366-399`) verbatim.
   - Because `splitflowd` dispatches `IntegrationProbeSpec` with `start_command: None` and `target_url_or_entry: None`, `DD-2` resolves explicit spec fields -> optional read-only `.splitflow/probe.json` -> deterministic `package.json` / `Cargo.toml` manifest auto-discovery, avoiding a runtime gap when invoked via MCP.
2. **Parallel Crate Independence (`PASS`)**:
   - `crates/splitflow-verifier-cdp` uses direct `tokio-tungstenite` CDP JSON-RPC (avoiding heavy/fragile browser wrapper crates) and embeds `StandaloneProbeSupervisor` (`JobSupervisor`) with zero compile-time dependency on in-flight `#12` (`splitflow-supervisor`) or `#13` (`splitflow-coder`), sharing identical workspace dependency versions (`chrono`, `libc`, `uuid`) in `Cargo.toml`.

## 2. Security, CDP Race-Freedom & Process-Cleanup Audit

1. **Electron Anti-Spoofing & `file://` Route Containment (`PASS`)**:
   - `DD-2` rejects plain Chrome/Chromium binaries and non-`"Electron/"` CDP `/json/version` responses, reloads after `Runtime.enable` + `Log.enable` to catch synchronous boot/`preload` errors, and blocks root-relative `"/..."` routes on `file://` Electron origins from escaping outside `canonical_worktree` (`TC-03`).
2. **Loopback-Only SSRF & CDP Redirect Defense (`PASS`)**:
   - `DD-1` and `DD-3` enforce loopback-only hosts (`127.0.0.1`, `localhost`, `[::1]`), reject scheme-relative `"//evil.com"` routes and `file://`/`chrome://`/`javascript:` inputs, disable HTTP redirects, and verify `/json/list` `webSocketDebuggerUrl` stays on loopback `<cdp_port>` (`TC-01`).
3. **Kernel-Pinned Process-Group Teardown & Worktree Purity (`PASS`)**:
   - All scratch data (`screenshots/`, `profile/`, `tmp/` via `TMPDIR`, `output.log`, `snapshot.json`) lives under `<SPLITFLOW_STATE_DIR>/<job_id>/`, `WorktreePuritySnapshot` fails closed if the probed target pollutes the worktree, and `ProcessGroupGuard` uses `waitid(..., WEXITED | WNOWAIT)` + `-pgid` `SIGTERM -> SIGKILL` + `Drop` fallback while distinguishing intentional server teardown from unexpected crashes (`TC-02`, `TC-05`, `TC-06`).

## 3. Traceability & Independent Oracle Check

- All requirements `REQ-1`..`REQ-5` trace cleanly to `DD-1`..`DD-6` and `TC-01`..`TC-06` with zero orphan nodes. Ready for PR submission.
