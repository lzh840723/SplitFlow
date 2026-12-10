# Issue #12 Independent Design Review (`design-reviewer`)

- **Reviewed Artifacts**:
  - `docs/design/issue-12/design.md`
  - `docs/design/issue-12/test-design.md`
  - `docs/design/issue-12/traceability.json`
- **Baseline Checked Against**:
  - `main` HEAD (`0940f82dfb8fb4e9d54245a9e4087f96c7f1f209`, post-PR #23 `splitflow-workspace`)
  - `crates/splitflow-core/src/traits.rs` (`JobSupervisor`, `NotificationHookAdapter`)
  - `crates/splitflow-core/src/models.rs` (`JobSnapshot`, `JobStatus`)
  - `crates/splitflow-core/src/error.rs` (`SplitFlowError`)
  - `crates/splitflowd/src/tools.rs` (`poll_job`, `stop_job` dispatchers)
  - `contracts/mcp-tools.schema.json`
  - `.env.example`
- **Verdict**: **APPROVED** (including resolution of both PR #22 Codex Review inline findings)

---

## 1. Frozen Contract & Downstream Crate Compatibility Audit

1. **`JobSupervisor` & `NotificationHookAdapter` Trait Parity (`PASS`)**:
   - `poll(&self, job_id: &str, tail_lines: usize) -> SplitFlowResult<JobSnapshot>` and `stop(&self, job_id: &str, reason: &str) -> SplitFlowResult<JobSnapshot>` match `crates/splitflow-core/src/traits.rs` and `crates/splitflowd/src/tools.rs` (`lines 506-551`) verbatim with zero changes to `splitflow-core`.
2. **Downstream Readiness for `#13` (`splitflow-coder`) & `#14`/`#15` (`splitflow-verifier-*`) (`PASS`)**:
   - `SpawnJobRequest` exposes `line_transform` (for `#13` `stream-json` event condensation) and `PostExitHook` (for `#13` Post-Run Git Diff Guard and `#14` CDP `screenshot_paths` / `console_errors` / `uncaught_exceptions` enrichment).
   - Holding `JobStatus::Running` until `PostExitHook` completes (`DD-2`, `TC-06`) eliminates the race window where a concurrent `poll_job` caller could observe a transient `Succeeded` before the post-run audit downgrades it to `Failed`.
3. **Post-PR #23 Baseline Alignment (`PASS`)**:
   - Baseline synchronized to `0940f82dfb8fb4e9d54245a9e4087f96c7f1f209` (`crates/splitflow-workspace` and `tempfile = "3"` already merged on `main`). `allowed_paths` touches only root `Cargo.toml` and `crates/splitflow-supervisor/**`.

## 2. Security, Concurrency & Unix Process-Group Audit (Including PR #22 Review Closure)

1. **Kernel-Backed PGID Lifetime Anchor Until Final Signal (`PASS` — closes P2 #1 on `DD-3`)**:
   - `child.wait()` is never invoked before the final `libc::kill(-pgid, ...)` signal. Leader exit is awaited via `libc::waitid(P_PID, pgid, &mut siginfo, WEXITED | WNOWAIT)`, keeping `leader_pid` pinned as an unreaped zombie in the OS kernel process table across both natural-exit sweeps and `SIGTERM -> SIGKILL` escalations so the kernel cannot recycle `pgid` to an unrelated process group before `LifecycleState::Reaped` locks out signaling (`TC-02`, `TC-03`, `TC-04`).
2. **Zombie-Independent Pipe Drain Bound & Subreaper-Safe Termination Oracle (`PASS` — closes P2 #2 on `DD-3`/`DD-4`)**:
   - Grace-period polling checks `has_live_non_zombie_members(pgid)` (`KERN_PROC_PGRP` `p_stat != SZOMB` on macOS; `/proc/<pid>/stat` `state != 'Z'` on Linux) instead of relying on `kill(-pgid, 0) == ESRCH`.
   - Immediately after `child.wait()` reaps `leader_pid`, the `200ms` pipe-drain deadline starts unconditionally (`JoinHandle::abort()` on timeout) with zero dependence on reparented grandchild zombies reaching `ESRCH`, and `test-design.md` (`1.1`, `TC-02`..`TC-05`) pairs inherited witness-pipe EOF with `ESRCH || state == 'Z'` so tests behave deterministically even under non-reaping Linux subreapers.
3. **Filesystem Traversal, Symlink & Webhook SSRF Hygiene (`PASS`)**:
   - `validate_job_id` restricts `job_id` to `^[a-zA-Z0-9_-]{1,64}$`, `JobStore` enforces `0o700` permissions, atomic `tmp + sync_all + rename` snapshot writes, and `symlink_metadata` rejection (`TC-01`), and `WebhookNotificationHook` enforces `https://` (allowing `http://` only on loopback), disables HTTP redirects, redacts credentials in `Debug`/logs, and isolates network failures (`TC-01`, `TC-07`).

## 3. Traceability & Independent Oracle Check

- All requirements `REQ-1`..`REQ-5` trace cleanly to `DD-1`..`DD-6` and `TC-01`..`TC-09` with zero orphan nodes. Ready for merge into `main`.
