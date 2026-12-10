# Issue #14 Independent Design Review (`design-reviewer`)

- **Reviewed Artifacts**:
  - `docs/design/issue-14/design.md`
  - `docs/design/issue-14/test-design.md`
  - `docs/design/issue-14/traceability.json`
- **Baseline Checked Against**:
  - `main` HEAD (`01aedf3c84963bd02e26cf7aaaa5b775df441b31`, post-PR #25 `splitflow-supervisor` & PR #27 `splitflow-coder`)
  - `crates/splitflow-core/src/traits.rs` (`LocalVerifierAdapter`, `JobSupervisor`)
  - `crates/splitflow-core/src/models.rs` (`IntegrationProbeSpec`, `AppRuntimeKind`, `JobSnapshot`, `JobStatus`)
  - `crates/splitflow-core/src/error.rs` (`SplitFlowError`)
  - `crates/splitflowd/src/tools.rs` (`run_integration_probe`, `poll_job`, `stop_job`)
  - `contracts/mcp-tools.schema.json` & `.env.example`
- **Verdict**: **APPROVED** (including resolution of both PR #26 Codex Review inline findings)

---

## 1. Frozen Contract & Gateway Integration Audit

1. **`LocalVerifierAdapter` & `splitflowd` Default-`None` Compatibility (`PASS`)**:
   - `verifier_name` (`"cdp_probe"`), `dispatch_probe`, and `dispatch_gui_playbook` (`Err(SplitFlowError::Unsupported)`) match `crates/splitflow-core/src/traits.rs` and `crates/splitflowd/src/tools.rs` (`lines 366-399`) verbatim.
   - `DD-2` resolves explicit spec fields -> optional read-only `.splitflow/probe.json` -> deterministic `package.json` / `Cargo.toml` manifest auto-discovery so MCP gateway calls with `start_command: None, target_url_or_entry: None` work out of the box.
2. **Post-PR #25 / #27 Baseline Alignment (`PASS`)**:
   - Baseline synchronized to `01aedf3c84963bd02e26cf7aaaa5b775df441b31` (`chrono`, `libc`, `tempfile`, `url`, `uuid` already present in root `Cargo.toml`; only `futures-util` and `tokio-tungstenite` are added alongside `"crates/splitflow-verifier-cdp"`).

## 2. Security, CDP Protocol Accuracy & Process-Cleanup Audit (Including PR #26 Review Closure)

1. **Same-Document CDP Navigation Without Deadlocking on `Page.loadEventFired` (`PASS` — closes P2 #1 on `DD-3`)**:
   - `visit_and_capture` subscribes to both `Page.loadEventFired` and `Page.navigatedWithinDocument` prior to `Page.navigate`, awaiting `Page.loadEventFired` only when `result.loaderId` is present (`Some(non_empty)`), and awaiting `Page.navigatedWithinDocument` + `post_load_settle` when `loaderId` is omitted (e.g. `#/deck` and `/login#step2`). The Mock CDP Server in `TC-02` and `TC-03` omits `loaderId` and suppresses `Page.loadEventFired` on hash routes to verify this branch directly.
2. **WHATWG-Resolved URL Loopback & Mixed-Slash Authority Coercion Guard (`PASS` — closes P2 #2 on `DD-1`/`DD-2`)**:
   - `DD-1` rejects backslashes (`'\\'`), userinfo (`127.0.0.1@evil.com`), and WHATWG `Url::join` origin changes upfront, and `DD-2` (`resolve_and_verify_navigation_url`) re-verifies the parsed, fully resolved `url::Url` scheme, loopback host, and origin preservation immediately before every navigation (`TC-01` explicitly tests `"/\\evil.com/p"`, `"\\evil.com/p"`, and `"http://127.0.0.1@evil.com/p"`).
3. **Electron Anti-Spoofing, Kernel-Pinned Process-Group Teardown & Worktree Purity (`PASS`)**:
   - Rejects plain Chrome/Chromium binaries and non-`"Electron/"` `/json/version` responses (`TC-03`), isolates all outputs/profiles/tempdirs inside `<SPLITFLOW_STATE_DIR>/<job_id>/` enforced by `WorktreePuritySnapshot`, and terminates process trees via `waitid(..., WEXITED | WNOWAIT)` + `-pgid` `SIGTERM -> SIGKILL` + `Drop` (`TC-05`, `TC-06`).

## 3. Traceability & Independent Oracle Check

- All requirements `REQ-1`..`REQ-5` trace cleanly to `DD-1`..`DD-6` and `TC-01`..`TC-06` with zero orphan nodes. Ready for merge into `main`.
