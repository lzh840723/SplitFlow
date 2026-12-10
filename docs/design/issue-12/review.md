# Issue #12 Independent Design Review (`design-reviewer`)

- **Reviewed Artifacts**:
  - `docs/design/issue-12/design.md`
  - `docs/design/issue-12/test-design.md`
  - `docs/design/issue-12/traceability.json`
- **Baseline Checked Against**:
  - `main` HEAD (`bdba6c05ee5495a927647f8490fcd34a915e0b3b`, post-PR #21)
  - `crates/splitflow-core/src/traits.rs` (`JobSupervisor`, `NotificationHookAdapter`)
  - `crates/splitflow-core/src/models.rs` (`JobSnapshot`, `JobStatus`)
  - `crates/splitflow-core/src/error.rs` (`SplitFlowError`)
  - `crates/splitflowd/src/tools.rs` (`poll_job`, `stop_job` dispatchers)
  - `contracts/mcp-tools.schema.json`
  - `.env.example`
- **Verdict**: **APPROVED**

---

## 1. Frozen Contract & Downstream Crate Compatibility Audit

1. **`JobSupervisor` & `NotificationHookAdapter` Trait Parity (`PASS`)**:
   - `poll(&self, job_id: &str, tail_lines: usize) -> SplitFlowResult<JobSnapshot>` and `stop(&self, job_id: &str, reason: &str) -> SplitFlowResult<JobSnapshot>` match `crates/splitflow-core/src/traits.rs` and `crates/splitflowd/src/tools.rs` (`lines 506-551`) verbatim with zero changes to `splitflow-core`.
2. **Downstream Readiness for `#13` (`splitflow-coder`) & `#14`/`#15` (`splitflow-verifier-*`) (`PASS`)**:
   - `SpawnJobRequest` exposes `line_transform` (for `#13` `stream-json` event condensation) and `PostExitHook` (for `#13` Post-Run Git Diff Guard and `#14` CDP `screenshot_paths` / `console_errors` / `uncaught_exceptions` enrichment).
   - Holding `JobStatus::Running` until `PostExitHook` completes (`DD-2`, `TC-06`) eliminates the race window where a concurrent `poll_job` caller could observe a transient `Succeeded` before the post-run audit downgrades it to `Failed`.
3. **Zero-Conflict Parallelism with Active `#11` (`splitflow-workspace`) (`PASS`)**:
   - Pure documentation PR touches only `docs/design/issue-12/**`. Stage 3 `allowed_paths` touches only `Cargo.toml` and `crates/splitflow-supervisor/**` (sharing identical `tempfile = "3"` workspace dependency syntax with `#11`).

## 2. Security, Concurrency & Unix Process-Group Audit

1. **Zero-Orphan Grandchild Termination & Pipe-Hold Deadlock Prevention (`PASS`)**:
   - `DD-3` verifies `-pgid` emptiness via `libc::kill(-pgid, 0) == -1 (ESRCH)` during the `SIGTERM` grace window rather than relying solely on group-leader `child.wait()`, sweeps `-pgid` with `SIGKILL` even after natural leader exit, and bounds post-`ESRCH` pipe draining to `200ms` (`TC-03`, `TC-04`, `TC-05`).
2. **PID-Reuse Lockout & Idempotent Post-Terminal `stop()` (`PASS`)**:
   - Once a process group is reaped and swept, `LifecycleState::Reaped` permanently blocks any subsequent `libc::kill(-pgid, ...)` call, and `stop()` on already-terminal jobs returns the existing terminal `JobSnapshot` without mutating `Succeeded` / `TimedOut` into `Stopped` (`TC-05`).
3. **Filesystem Traversal, Symlink & Webhook SSRF Hygiene (`PASS`)**:
   - `validate_job_id` restricts `job_id` to `^[a-zA-Z0-9_-]{1,64}$`, `JobStore` enforces `0o700` permissions, atomic `tmp + sync_all + rename` snapshot writes, and `symlink_metadata` rejection (`TC-01`), and `WebhookNotificationHook` enforces `https://` (allowing `http://` only on loopback), disables HTTP redirects, redacts credentials in `Debug`/logs, and isolates network failures (`TC-01`, `TC-07`).

## 3. Traceability & Independent Oracle Check

- All requirements `REQ-1`..`REQ-5` trace cleanly to `DD-1`..`DD-6` and `TC-01`..`TC-09` with zero orphan nodes, verified against real OS kernel `libc::kill(pid, 0) -> ESRCH` process-table probes, on-disk `snapshot.json` / `output.log` reads, and loopback HTTP captures. Ready for PR submission.
