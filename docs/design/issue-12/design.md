# Issue #12 Detailed Design — `splitflow-supervisor`

- **Issue**: `#12` — `feat(splitflow-supervisor): Unix 进程组 (pgid) 异步任务监管器、日志落盘与通知钩子 Crate`
- **Target Crate**: `crates/splitflow-supervisor`
- **Baseline Commit**: `bdba6c05ee5495a927647f8490fcd34a915e0b3b`
- **Status**: Frozen (`dplan`)

---

## 1. Scope & File Boundary

### 1.1 Allowed Paths (`allowed_paths`)
- `Cargo.toml` (register `"crates/splitflow-supervisor"` in `[workspace.members]` and add `chrono`, `libc`, `tempfile`, `uuid` to `[workspace.dependencies]`)
- `crates/splitflow-supervisor/Cargo.toml`
- `crates/splitflow-supervisor/src/lib.rs`
- `crates/splitflow-supervisor/src/config.rs`
- `crates/splitflow-supervisor/src/store.rs`
- `crates/splitflow-supervisor/src/supervisor.rs`
- `crates/splitflow-supervisor/src/notify.rs`

### 1.2 Frozen Read-Only Dependencies (Strictly Forbidden to Modify)
- `crates/splitflow-core/**` (`JobSupervisor`, `NotificationHookAdapter`, `JobSnapshot`, `JobStatus`, `SplitFlowError`)
- `crates/splitflow-auth/**`
- `crates/splitflowd/**` (runtime CLI wiring belongs to Issue `#16`)
- `contracts/mcp-tools.schema.json` (`poll_job`, `stop_job`)
- `.env.example`
- `docs/design/**`

---

## 2. Requirements Mapping (`REQ`)

| REQ ID | Source AC | Summary |
| :--- | :--- | :--- |
| `REQ-1` | AC-1 | Non-blocking process-group spawning with `<canonical_state_dir>/<job_id>/{snapshot.json, output.log}` persistence, fast `job_id` return, deterministic `QUEUED -> RUNNING` transition, and strict `job_id` / symlink traversal defense. |
| `REQ-2` | AC-2 | Unix `process_group(0)` (`setpgid`) isolation and `-pgid` cascade termination (`SIGTERM` -> grace period -> `SIGKILL`) on `stop(job_id, reason)` and `max_runtime` watchdog timeout, guaranteeing zero surviving grandchildren and PID-reuse safety. |
| `REQ-3` | AC-3 | Non-blocking `poll(job_id, tail_lines)` returning `JobSnapshot` with exit code, atomic pre-terminal `PostExitHook` enrichment (`modified_files`, `screenshot_paths`, `uncaught_exceptions`, `console_errors`), bounded `<= 200`-line `log_tail`, daemon-restart stale-state reconciliation, and `SplitFlowError::JobNotFound` for unknown IDs. |
| `REQ-4` | AC-4 | Pluggable `NotificationHookAdapter` providing `NoopNotificationHook` and async HTTP `WebhookNotificationHook` (Generic JSON, LINE Messaging API, Telegram Bot) fired asynchronously on terminal transition without ever failing or blocking the job outcome. |
| `REQ-5` | AC-5 | Isolated crate boundaries and real Unix multi-level grandchild process-tree integration tests (`cargo test -p splitflow-supervisor`). |

---

## 3. Detailed Design Decisions (`DD`)

### `DD-1`: State Directory Canonicalization, Atomic Disk Store & `job_id` Traversal Guard (`config.rs`, `store.rs`)
- **`SupervisorConfig` -> `ValidatedSupervisorConfig`**:
  - `state_dir: PathBuf` (`SPLITFLOW_STATE_DIR`, default `~/.splitflow/jobs`):
    1. Must be non-empty. Expand leading `"~/"` (or `"~"`) using `std::env::var_os("HOME")`; reject `"~otheruser/..."` or unexpanded `"~"` when `HOME` is unset with `SplitFlowError::ContractViolation`.
    2. If the directory does not exist, create it via `std::fs::create_dir_all` and enforce owner-only `0o700` permissions on Unix (`std::os::unix::fs::PermissionsExt`).
    3. Verify `!std::fs::symlink_metadata(&expanded)?.file_type().is_symlink()` (or canonicalize parent + leaf cleanly) and resolve `canonical_state_dir = std::fs::canonicalize(&expanded)?` (must be a directory, else `SplitFlowError::ContractViolation`).
  - `kill_grace_period: Duration` (default `Duration::from_secs(3)`, configurable down to `Duration::from_millis(50)` for fast deterministic tests; must be `>= 10ms` and `<= 60s`).
  - `post_exit_hook_timeout: Duration` (default `Duration::from_secs(15)`, must be `>= 50ms`).
- **`job_id` Generation & Strict Validation (`validate_job_id`)**:
  - Generated IDs use `"job-<unix_epoch_ms>-<uuid_v4_simple_12>"` (e.g. `"job-1796890000123-a1b2c3d4e5f6"`).
  - Every `poll(job_id, ...)` and `stop(job_id, ...)` call MUST validate `job_id` upfront:
    - Trimmed check: `job_id` must be `1..=64` ASCII bytes where every byte satisfies `b.is_ascii_alphanumeric() || b == b'-' || b == b'_'`.
    - Any empty string, whitespace, `.`, `..`, `/`, `\`, or non-ASCII byte immediately fails closed with `SplitFlowError::ContractViolation` (preventing path traversal outside `canonical_state_dir`).
- **Symlink-Safe Job Directory & Atomic `snapshot.json` Writes (`JobStore`)**:
  - For a validated `job_id`, `<job_dir> = canonical_state_dir.join(job_id)`.
  - Before any read or write inside `<job_dir>`, check `std::fs::symlink_metadata(&job_dir)` (and on target files `snapshot.json` / `output.log` when present): if `file_type().is_symlink()`, fail closed with `SplitFlowError::ProcessSupervision`.
  - `write_snapshot_atomic(job_dir, &snapshot)`:
    - Serialize `JobSnapshot` (with `log_tail` cleared on disk so `snapshot.json` stays compact; `log_tail` is populated dynamically from `output.log` during `poll` / `stop` / terminal notification).
    - Write to `<job_dir>/.snapshot.json.tmp.<uuid>` with `0o600` permissions on Unix, call `file.sync_all()`, and atomically `std::fs::rename` onto `<job_dir>/snapshot.json`.

### `DD-2`: Generic Spawn Contract, Line Stream Transformer & Pre-Terminal `PostExitHook` (`supervisor.rs`)
- **`SpawnJobRequest`** (consumed by sibling crates `splitflow-coder` `#13` and `splitflow-verifier-*` `#14`/`#15`):
  ```rust
  pub type LineTransform = Arc<dyn Fn(&str) -> Option<String> + Send + Sync>;

  pub type PostExitHook = Box<
      dyn FnOnce(PostExitContext) -> Pin<Box<dyn Future<Output = PostExitOutcome> + Send>>
          + Send,
  >;

  #[derive(Debug, Clone)]
  pub struct PostExitContext {
      pub job_id: String,
      pub job_dir: PathBuf,
      pub provisional_status: JobStatus,
      pub exit_code: Option<i32>,
      pub metadata: BTreeMap<String, serde_json::Value>,
  }

  #[derive(Debug, Clone, Default)]
  pub struct PostExitOutcome {
      /// Optional downgrade to `JobStatus::Failed` (monotonic: cannot upgrade Failed/Stopped/TimedOut to Succeeded).
      pub override_failed: bool,
      pub failure_reason: Option<String>,
      pub modified_files: Vec<String>,
      pub screenshot_paths: Vec<String>,
      pub uncaught_exceptions: Vec<String>,
      pub console_errors: Vec<String>,
      pub extra_metadata: BTreeMap<String, serde_json::Value>,
  }

  pub struct SpawnJobRequest {
      pub channel: String,
      pub engine: String,
      pub program: OsString,
      pub args: Vec<OsString>,
      pub cwd: PathBuf,
      pub env: BTreeMap<String, String>,
      pub clear_env: bool,
      pub max_runtime: Duration,
      pub initial_metadata: BTreeMap<String, serde_json::Value>,
      pub line_transform: Option<LineTransform>,
      pub post_exit_hook: Option<PostExitHook>,
  }
  ```
- **Request Pre-Validation**:
  - `channel.trim()` and `engine.trim()` and `program` must be non-empty; `max_runtime` must be `>= 50ms`; `cwd` must exist and be a directory on disk (`cwd.is_dir()`). Violations return `SplitFlowError::ContractViolation` before creating any job directory.
- **Pre-Terminal Enrichment & Monotonic Status Invariant**:
  - **Race-Free Visibility Rule**: A job MUST remain in `JobStatus::Running` while `PostExitHook` executes (bounded by `config.post_exit_hook_timeout`; a timed-out hook sets `override_failed = true` and records `metadata["post_exit_hook_timeout"] = true`).
  - **Monotonic Status Rule**:
    - If `provisional_status` is `Stopped`, `TimedOut`, or `Failed`, `final_status` remains `provisional_status` regardless of `PostExitOutcome` (a hook can never upgrade a stopped, timed-out, or crashed process into `Succeeded`).
    - If `provisional_status == JobStatus::Succeeded` and `outcome.override_failed == true`, `final_status` becomes `JobStatus::Failed` (enabling `#13` Post-Run Diff Guard and `#14` CDP error assertions to fail a `0`-exit process atomically before any `poll()` caller sees a terminal status).

### `DD-3`: Unix Process-Group (`pgid`) Isolation, Watchdog & Zero-Orphan Cascade Kill (`supervisor.rs`)
- **Deterministic `QUEUED -> RUNNING` Spawn Sequence (`UnixProcessSupervisor::spawn_job`)**:
  1. Generate `job_id`, create `<job_dir>` (`0o700`) and `<job_dir>/output.log` (`0o600`).
  2. Construct initial `JobSnapshot` with `status = JobStatus::Queued`, `started_at = Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true)`, `finished_at = None`, `exit_code = None`, and persist `<job_dir>/snapshot.json` atomically (`QUEUED` state recorded on disk).
  3. Configure `tokio::process::Command::new(&req.program)`:
     - `args(&req.args)`, `current_dir(&req.cwd)`, `stdin(Stdio::null())`, `stdout(Stdio::piped())`, `stderr(Stdio::piped())`, `kill_on_drop(true)`.
     - If `req.clear_env`, call `env_clear()`; apply `req.env`.
     - On Unix (`#[cfg(unix)]`), set `command.process_group(0)` (`setpgid(0, 0)`), placing the child leader and all future descendants (shells, Node, Electron, Vite, sub-agents) into an isolated process group `pgid == child_pid`.
  4. Call `command.spawn()`:
     - If `spawn()` fails immediately (e.g. missing binary / `ENOENT`), transition snapshot to `JobStatus::Failed` (`finished_at = Some(now)`, `metadata["spawn_error"]`), persist `snapshot.json`, fire notification hook, and return `Err(SplitFlowError::ProcessSupervision(...))`.
     - On success, extract `pgid = i32::try_from(child_pid)?`, transition snapshot in memory and on disk (`write_snapshot_atomic`) to `JobStatus::Running` (storing `metadata["pgid"] = json!(pgid)`), register the active job handle in `jobs: RwLock<HashMap<String, Arc<JobHandle>>>`, spawn the background reaper/watchdog task, and immediately return `Ok(job_id)`.
- **PID-Reuse-Safe Group Signaling & Cascade Kill Protocol**:
  - Each `JobHandle` coordinates lifecycle through an internal `tokio::sync::Mutex<LifecycleState>` (`Active { pgid, stop_intent }` vs `Reaped`) and a `tokio::sync::watch::channel<JobSnapshot>` broadcasting terminal completion:
    1. **Watchdog & `stop()` Trigger**:
       - `tokio::select!` races natural `child.wait()` against `tokio::time::sleep(req.max_runtime)` and an explicit `stop_notify` signal (`stop(job_id, reason)`).
    2. **Two-Phase `-pgid` Termination (`SIGTERM -> grace -> SIGKILL`)**:
       - When `stop(job_id, reason)` or `max_runtime` triggers while `Active { pgid }`:
         - Record provisional terminal kind (`JobStatus::Stopped` with `metadata["stop_reason"] = reason`, or `JobStatus::TimedOut`).
         - Send `unsafe { libc::kill(-pgid, libc::SIGTERM) }` (`ESRCH` ignored).
         - Wait up to `config.kill_grace_period` for **both** (a) `child.wait()` to reap the group leader **and** (b) the entire process group `-pgid` to become empty (`libc::kill(-pgid, 0) == -1` with `errno == libc::ESRCH`, polled every `20ms` once leader exits — preventing a `SIGTERM`-catching shell from exiting early while leaving `SIGTERM`-ignoring grandchildren alive).
         - If the deadline expires before both conditions hold, escalate with `unsafe { libc::kill(-pgid, libc::SIGKILL) }`, await `child.wait()`, and poll `libc::kill(-pgid, 0)` up to `500ms` until `ESRCH`.
    3. **Natural Exit Orphan Sweep**:
       - Even when the leader exits naturally without `stop` or timeout, immediately after `child.wait()` resolves (and **before** marking `LifecycleState::Reaped`), issue `unsafe { libc::kill(-pgid, libc::SIGKILL) }` (`ESRCH` ignored) so detached background grandchildren inside `-pgid` never outlive the job or hold stdio pipes open indefinitely.
    4. **PID-Reuse Lockout & Idempotent `stop()`**:
       - Once reaped and swept, transition `LifecycleState` to `Reaped` under the mutex so **no further `libc::kill(-pgid, ...)` call can ever be issued for that `pgid`**.
       - If `stop(job_id, reason)` is called on a job that is already in a terminal state (`Succeeded`, `Failed`, `Stopped`, `TimedOut` — either in memory or loaded from disk), `stop()` sends **zero** OS signals, does **not** overwrite the existing terminal status, and returns `Ok(terminal_snapshot)` with its bounded `log_tail`.
       - Concurrent `stop()` calls arriving while termination is already in progress await the `watch` terminal transition and return the completed `JobSnapshot`.

### `DD-4`: Chunk-Bounded Merged `output.log`, Fast `poll` & Restart Reconciliation (`store.rs`, `supervisor.rs`)
- **Chunk-Bounded Pipe Streaming**:
  - Dedicated reader tasks read `child.stdout` and `child.stderr` in chunks capped at `64 KiB` per line/chunk (decoding via `String::from_utf8_lossy` and optionally passing complete lines through `req.line_transform`), serialized through an async writer appending to `<job_dir>/output.log` and flushing each write.
  - After process group `-pgid` reaches `ESRCH`, pipe drain tasks are given at most `200ms` to flush remaining kernel pipe buffers before finalizing `output.log` (guaranteeing `stop()` / `timeout` can never hang on an unclosed fd).
- **`poll(job_id, tail_lines)` & Stale Crash Reconciliation**:
  1. Validate `job_id` via `DD-1` (`ContractViolation` on invalid syntax) and clamp `limit = tail_lines.min(200)`.
  2. **In-Memory Fast Path**: if `job_id` is in `jobs`, clone latest `JobSnapshot` from its `watch::Receiver`, attach `read_log_tail(&output_log, limit)`, and return `Ok(snapshot)` without blocking on process execution.
  3. **Disk Fallback & Daemon-Restart Reconciliation**: if absent from `jobs`:
     - Check `<canonical_state_dir>/<job_id>/snapshot.json` (rejecting symlinks per `DD-1`). If missing, return `Err(SplitFlowError::JobNotFound(job_id.to_string()))`.
     - Parse `snapshot.json`. If `snapshot.status` on disk is still `Queued` or `Running` (orphaned by a prior crashed/restarted daemon process since it is absent from the active in-memory table), fail-closed reconcile it to `JobStatus::Failed` (`finished_at = Some(now)`, `metadata["reconciled_after_restart"] = json!(true)`), persist atomically to `snapshot.json`, attach `read_log_tail(&output_log, limit)`, and return `Ok(snapshot)`.
- **Bounded `read_log_tail(path, limit)`**:
  - If `limit == 0` or `output.log` is empty/missing, return `vec![]`.
  - Seek to `offset = file_len.saturating_sub(1024 * 1024)` (max `1 MiB` tail window), read bytes to EOF, decode via `String::from_utf8_lossy`; if `offset > 0` and the buffer contains more than `limit` lines, drop the potentially mid-line first fragment before the first `'\n'`, strip trailing `'\r'`, and return the last `limit` lines.

### `DD-5`: Pluggable Async `NotificationHookAdapter` (`notify.rs`)
- **`NoopNotificationHook`**:
  - Implements `NotificationHookAdapter::notify_job_completed(&self, _snapshot: &JobSnapshot) -> SplitFlowResult<()>` returning `Ok(())` immediately (`SPLITFLOW_NOTIFY_PROVIDER=none`).
- **`WebhookNotificationHook`**:
  - Configuration (`WebhookNotificationConfig`):
    - `endpoint_url: Url` (`SPLITFLOW_NOTIFY_WEBHOOK_URL`): validated at construction time — MUST use `https://` for remote hosts; `http://` is permitted **only** when `host` is loopback (`127.0.0.1`, `::1`, `localhost`) for local bridges and offline integration tests. Any other scheme or non-loopback `http://` returns `SplitFlowError::ContractViolation`.
    - `format: WebhookPayloadFormat`:
      - `GenericJson` (`webhook`): POSTs `{ "job_id", "channel", "engine", "status", "exit_code", "started_at", "finished_at", "modified_files_count", "uncaught_exceptions_count", "console_errors_count" }`.
      - `LineMessagingApi { to: String }` (`line_messaging_api`): POSTs `{ "to": to, "messages": [{ "type": "text", "text": concise_summary }] }`.
      - `TelegramBot { chat_id: String }` (`telegram`): POSTs `{ "chat_id": chat_id, "text": concise_summary }`.
    - `bearer_token: Option<String>`: optional `Authorization: Bearer <token>` header. Custom `Debug` implementation redacts `bearer_token` and sensitive URL paths/queries (`"[REDACTED]"`).
    - `request_timeout: Duration` (default `Duration::from_secs(5)`), `reqwest::Client` built with `redirect::Policy::none()` (preventing SSRF open-redirect abuse).
- **Failure-Isolated Async Dispatch**:
  - Once the terminal `JobSnapshot` (with bounded `log_tail` of up to 20 lines) is persisted to `snapshot.json` and published to the `watch` channel, the supervisor spawns a detached `tokio::spawn` task with `tokio::time::timeout(Duration::from_secs(10), hook.notify_job_completed(&terminal_snapshot))`.
  - Any HTTP error, timeout, or connection refusal is logged via `tracing::warn!` (with URL credentials redacted) and **never** alters the job's `JobSnapshot` or delays `poll_job` / `stop_job`.

### `DD-6`: Workspace Dependencies & Crate Structure
- Root `Cargo.toml`:
  - Add `"crates/splitflow-supervisor"` to `[workspace.members]`.
  - Add to `[workspace.dependencies]`:
    - `chrono = { version = "0.4", default-features = false, features = ["clock", "std", "serde"] }`
    - `libc = "0.2"`
    - `tempfile = "3"`
    - `uuid = { version = "1", features = ["v4"] }`
- `crates/splitflow-supervisor/Cargo.toml`:
  - `[dependencies]`: `async-trait`, `chrono`, `libc`, `reqwest`, `serde`, `serde_json`, `splitflow-core`, `tokio` (`fs`, `io-util`, `macros`, `process`, `rt`, `sync`, `time`), `tracing`, `url`, `uuid`.
  - `[dev-dependencies]`: `axum` (for local loopback mock webhook receiver in `TC-07`), `tempfile`, `tokio` (`macros`, `net`, `rt-multi-thread`).
