# Issue #15 Detailed Design — `splitflow-verifier-macos`

- **Issue**: `#15` — `feat(splitflow-verifier-macos): 轨道 B Gemini for macOS 原生 GUI 桥接与锁屏自检 Crate`
- **Target Crate**: `crates/splitflow-verifier-macos`
- **Baseline Commit**: `8b1fd0cb094681cd6d439de7383f0b394976d52f`
- **Status**: Frozen (`dplan`)

---

## 1. Scope & File Boundary

### 1.1 Allowed Paths (`allowed_paths`)
- `Cargo.toml` (register `"crates/splitflow-verifier-macos"` in `[workspace.members]` and add `notify = "6"` to `[workspace.dependencies]`)
- `crates/splitflow-verifier-macos/Cargo.toml`
- `crates/splitflow-verifier-macos/src/lib.rs`
- `crates/splitflow-verifier-macos/src/config.rs`
- `crates/splitflow-verifier-macos/src/preflight.rs`
- `crates/splitflow-verifier-macos/src/applescript.rs`
- `crates/splitflow-verifier-macos/src/report_watcher.rs`
- `crates/splitflow-verifier-macos/src/supervisor.rs`
- `crates/splitflow-verifier-macos/src/verifier.rs`

### 1.2 Frozen Read-Only Dependencies (Strictly Forbidden to Modify)
- `crates/splitflow-core/**` (`LocalVerifierAdapter`, `GuiPlaybookSpec`, `IntegrationProbeSpec`, `JobSupervisor`, `JobSnapshot`, `JobStatus`, `SplitFlowError`)
- `crates/splitflow-auth/**`
- `crates/splitflow-workspace/**`
- `crates/splitflow-supervisor/**`
- `crates/splitflow-coder/**`
- `crates/splitflow-verifier-cdp/**`
- `crates/splitflowd/**` (runtime CLI wiring belongs to Issue `#16`)
- `contracts/mcp-tools.schema.json` (`dispatch_local_gemini_gui`, `poll_job`, `stop_job`)
- `.env.example`
- `docs/design/**`

---

## 2. Requirements Mapping (`REQ`)

| REQ ID | Source AC | Summary |
| :--- | :--- | :--- |
| `REQ-1` | AC-1 & Out-of-Scope | Three-stage fail-closed desktop preflight (`SPLITFLOW_ENABLE_MACOS_GEMINI_BRIDGE == true`, active unlocked macOS GUI console session, and target `Gemini.app` existence) plus single-active-GUI-session mutual exclusion and `SplitFlowError::Unsupported` on `dispatch_probe`, guiding fallback to Track A `run_integration_probe`. |
| `REQ-2` | AC-2 & Out-of-Scope | Zero-injection `osascript` invocation passing a `&'static str` compile-time AppleScript program on `stdin` (`osascript -l AppleScript - <app_name> <compiled_prompt>`) via `on run argv`—never interpolating user text into AppleScript source or invoking `do shell script`—and anchoring report output strictly to `<SPLITFLOW_STATE_DIR>/<job_id>/it-report.json` with SHA-256 worktree purity verification. |
| `REQ-3` | AC-3 | End-to-end deadline- and cancellation-aware background execution (`osascript` + `notify`/ticker `it-report.json` watcher sharing a single dispatch-relative deadline and `CancellationToken`), enforcing symlink/size/PNG-containment guards, mapping verdict/exceptions/screenshots into `JobSnapshot`, and terminating any active `osascript` process group before releasing the GUI session lock. |
| `REQ-4` | AC-4 | Trait-abstracted `DesktopSessionProbe` and cancellable `OsascriptExecutor` enabling 100% deterministic headless/cross-platform (`Linux` & `macOS`) unit and integration testing (`cargo test -p splitflow-verifier-macos`). |

---

## 3. Detailed Design Decisions (`DD`)

### `DD-1`: Configuration, Worktree Isolation & Three-Stage Desktop Preflight (`config.rs`, `preflight.rs`)
- **`MacOsGuiVerifierConfig`**:
  - `enabled: bool` (`SPLITFLOW_ENABLE_MACOS_GEMINI_BRIDGE`, default `false`).
  - `app_name: String` (`SPLITFLOW_MACOS_GEMINI_APP_NAME`, default `"Gemini"`; validated at construction: trimmed non-empty, `1..=64` chars, containing no `'/'`, `'\\'`, `'\0'`, control chars, or `".."` -> else `SplitFlowError::ContractViolation`).
  - `state_dir: PathBuf` (`SPLITFLOW_STATE_DIR`, default `~/.splitflow/jobs`, `~/` expanded, created `0o700`, canonicalized into `canonical_state_dir`).
  - `osascript_timeout: Duration` (default `Duration::from_secs(15)`, always clamped down to the remaining dispatch-relative job deadline!).
  - `report_poll_interval: Duration` (default `Duration::from_millis(200)`, configurable down to `25ms` in tests).
- **`LocalVerifierAdapter` Identity & Track A Boundary**:
  - `verifier_name(&self) -> &'static str` returns `"macos_gemini_gui"`.
  - `dispatch_probe(&self, _spec: IntegrationProbeSpec)` immediately returns `Err(SplitFlowError::Unsupported("dispatch_probe is handled by splitflow-verifier-cdp (Track A)".into()))`.
- **Contract & Worktree Confinement Check (Before Preflight)**:
  1. `spec.test_playbook.trim()` must be non-empty and `spec.test_playbook` must contain no NUL bytes (`'\0'`); `spec.timeout_seconds` must be `1..=3600` (else `SplitFlowError::ContractViolation`).
  2. If `!spec.report_relpath.trim().is_empty()`, validate it contains no `..`, leading `/`, or `'\0'` (`SplitFlowError::ContractViolation` on traversal attempts), while **always** routing the actual report path to `<canonical_state_dir>/<job_id>/it-report.json` (recording `metadata["requested_report_relpath"]` and `metadata["report_path"]`) so the business Git worktree is **never** written to.
  3. Verify `spec.worktree.worktree_path` is an existing isolated linked `git worktree` (`canonical_toplevel == canonical_worktree` and `canonical_git_dir != canonical_git_common_dir`, never `/` or `$HOME`, else `SplitFlowError::ContractViolation`).
- **Trait-Abstracted Desktop Preflight (`DesktopSessionProbe`)**:
  ```rust
  #[derive(Debug, Clone, PartialEq, Eq)]
  pub struct DesktopSessionStatus {
      pub is_macos: bool,
      pub has_active_gui_console: bool,
      pub screen_locked: bool,
      pub app_installed: bool,
  }

  #[async_trait]
  pub trait DesktopSessionProbe: Send + Sync {
      async fn inspect_desktop(&self, app_name: &str) -> SplitFlowResult<DesktopSessionStatus>;
  }
  ```
  - **Sequential Fail-Closed Preflight Gate (0 Job Directories / 0 Processes on Failure)**:
    1. **Gate ① Bridge Enablement**: if `!config.enabled`, return `Err(SplitFlowError::Verifier("macOS Gemini GUI bridge is disabled (SPLITFLOW_ENABLE_MACOS_GEMINI_BRIDGE=false); fallback to Track A 'run_integration_probe'".into()))`.
    2. **Gate ② Platform & Unlocked GUI Session**: query `probe.inspect_desktop(&config.app_name).await?`:
       - If `!status.is_macos`: return `Err(SplitFlowError::Verifier("macOS Gemini GUI bridge requires macOS host; fallback to Track A 'run_integration_probe'".into()))`.
       - If `!status.has_active_gui_console || status.screen_locked`: return `Err(SplitFlowError::Verifier("macOS desktop session is locked or has no active GUI console; fallback to Track A 'run_integration_probe'".into()))`.
    3. **Gate ③ Target Application Existence**:
       - If `!status.app_installed`: return `Err(SplitFlowError::Verifier(format!("target application '{}.app' not found on macOS host; fallback to Track A 'run_integration_probe'", config.app_name)))`.
    4. **Gate ④ Single-Active-GUI-Session Guard**:
       - Because macOS has a single foreground keyboard/mouse focus and clipboard, if another Track B GUI playbook job is currently `Queued` or `Running` in this verifier, fail closed with `Err(SplitFlowError::Verifier("another macOS Gemini GUI playbook is currently running; wait/stop it or fallback to Track A 'run_integration_probe'".into()))`.
  - **Production `SystemMacOsDesktopProbe`**:
    - On `#[cfg(not(target_os = "macos"))]`: returns `DesktopSessionStatus { is_macos: false, has_active_gui_console: false, screen_locked: true, app_installed: false }`.
    - On `#[cfg(target_os = "macos")]`:
      - Checks `/dev/console` ownership (`std::os::unix::fs::MetadataExt::uid(&std::fs::metadata("/dev/console")?) == unsafe { libc::geteuid() }`).
      - Executes `/usr/sbin/ioreg -n Root -d1 -a` (with `3s` timeout, `Stdio::null()` stdin) and parses plist keys `CGSSessionScreenIsLocked` / `IOConsoleLocked` (any `<true/>` or command error fails closed as `screen_locked = true`).
      - Checks `/Applications/<app_name>.app`, `$HOME/Applications/<app_name>.app`, or `/usr/bin/open -Ra <app_name>` exit `0` (`3s` timeout) for `app_installed`.

### `DD-2`: Compile-Time Static `osascript` Driver, `argv`-Only Delivery & Cancellable Execution (`applescript.rs`)
- **Compile-Time Enforced `&'static str` Script (`APPLE_SCRIPT_DRIVER`)**:
  - To make AppleScript source interpolation **unrepresentable in the type system**, `OsascriptInvocation.script_stdin` has type **`&'static str`**, and `OsascriptExecutor::execute` explicitly receives the job's `CancellationToken` (`tokio_util::sync::CancellationToken` or internal cancellation handle) and effective deadline-clamped timeout:
    ```rust
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub struct OsascriptInvocation {
        pub program: PathBuf,
        pub args: Vec<String>,
        pub script_stdin: &'static str,
        /// Clamped to `config.osascript_timeout.min(remaining_job_budget)`.
        pub timeout: Duration,
    }

    #[derive(Debug, Clone, PartialEq, Eq)]
    pub enum OsascriptOutcome {
        Completed {
            exit_code: Option<i32>,
            stdout: String,
            stderr: String,
        },
        TimedOut,
        Cancelled,
    }

    #[async_trait]
    pub trait OsascriptExecutor: Send + Sync {
        async fn execute(
            &self,
            invocation: OsascriptInvocation,
            cancel_rx: tokio::sync::watch::Receiver<bool>,
        ) -> SplitFlowResult<OsascriptOutcome>;
    }
    ```
  - **`const APPLE_SCRIPT_DRIVER: &'static str`**:
    - Contains **zero** `do shell script` statements and **zero** formatted/interpolated user strings.
    - Entry point `on run argv`: reads `set targetApp to item 1 of argv` and `set promptPayload to item 2 of argv`, saves any existing text clipboard best-effort, sets `the clipboard to promptPayload`, activates `application targetApp`, uses `tell application "System Events" to tell process targetApp` to focus/open a prompt (`keystroke "v" using {command down}`, `delay 0.35`, `key code 36` Return, `delay 0.15`), and restores the previous clipboard.
  - **Exact CLI Argv (`build_osascript_invocation`)**:
    - `program`: `PathBuf::from("/usr/bin/osascript")`
    - `args`: `vec!["-l".into(), "AppleScript".into(), "-".into(), config.app_name.clone(), compiled_prompt]`
    - `script_stdin`: `APPLE_SCRIPT_DRIVER`
    - `timeout`: `config.osascript_timeout.min(job_deadline.saturating_duration_since(Instant::now()))`
    - Because `osascript` reads the script exclusively from `stdin` (`"-"`) and passes everything after `"-"` as literal `AppleScript` `text` elements in `argv`, arbitrary double quotes `"`, single quotes `'`, backslashes `\`, newlines `\n`, AppleScript keywords, shell metacharacters `` `$(...)` ``, and Unicode inside `test_playbook` are **never parsed as code**.
- **Structured Playbook Prompt Envelope (`compile_gui_playbook_prompt`)**:
  - Wraps `spec.test_playbook` with deterministic execution & atomic output instructions pointing strictly outside the worktree:
    - Context: `repo_name`, `issue_number`, read-only `worktree_path`.
    - Screenshot output directory: `<job_dir>/screenshots/` (pre-created `0o700`).
    - Atomic Report Contract: write JSON matching `GuiVerificationReport` to `<job_dir>/it-report.json.tmp` and atomically rename (`mv`) to `<job_dir>/it-report.json`:
      ```json
      {
        "verdict": "passed",
        "summary": "Concise visual and interaction verification summary",
        "ui_exceptions": [],
        "console_errors": [],
        "screenshot_paths": ["screenshots/step-01.png"]
      }
      ```
    - Explicit rule: *"Do NOT create or modify any files inside `<worktree_path>`."*
- **Production `SystemOsascriptExecutor` (Kill-Before-Return Guarantee)**:
  - Spawns `/usr/bin/osascript` via `tokio::process::Command` with `process_group(0)` (`pgid == leader_pid`), `kill_on_drop(true)`, `stdin(Stdio::piped())`, `stdout(Stdio::piped())`, `stderr(Stdio::piped())`, writes `invocation.script_stdin.as_bytes()` to child `stdin`, and drops `stdin`.
  - Races leader exit (`waitid(..., WEXITED | WNOWAIT)`) against `cancel_rx` becoming `true` and `tokio::time::sleep(invocation.timeout)`.
  - If `cancel_rx` fires or `invocation.timeout` elapses while `osascript` is still running, immediately sends `unsafe { libc::kill(-pgid, libc::SIGKILL) }` (while `leader_pid` is still un-reaped!) and awaits `child.wait().await` **before returning** `OsascriptOutcome::Cancelled` or `OsascriptOutcome::TimedOut`, guaranteeing the script stops sending GUI events before the active GUI slot can be released.

### `DD-3`: Asynchronous Atomic Report Watcher & Fail-Closed Snapshot Mapping (`report_watcher.rs`)
- **Unified Dispatch-Relative Deadline (`watch_for_report`)**:
  - Receives the **same `job_deadline: tokio::time::Instant`** computed at job start (using `remaining = job_deadline.saturating_duration_since(Instant::now())`, never resetting the timeout after `osascript` finishes!) and the **same `cancel_rx: watch::Receiver<bool>`**.
  - Registers a `notify::RecommendedWatcher` on `<job_dir>` (non-recursive) forwarding filesystem events into a `tokio::sync::mpsc::channel`, paired with a periodic fallback check every `config.report_poll_interval` (default `200ms`) and raced against `cancel_rx` and `tokio::time::sleep_until(job_deadline)`.
- **Safe Report Reading, Partial-Write Settle & Containment Checks**:
  1. When `<job_dir>/it-report.json` is detected via `std::fs::symlink_metadata(&report_path)`:
     - If `meta.file_type().is_symlink()` or `!meta.file_type().is_file()` -> immediately fail closed (`JobStatus::Failed`, `"it-report.json must be a regular non-symlink file"`).
     - If `meta.len() > 2 * 1024 * 1024` (`2 MiB`) -> immediately fail closed (`JobStatus::Failed`, `"it-report.json exceeds 2 MiB size limit"`).
  2. **Non-Atomic Writer Settle Retry**:
     - If `meta.len() == 0` or `serde_json::from_slice::<GuiVerificationReport>(&bytes)` fails with an EOF syntax error (`err.is_eof()`), retry up to 3 times spaced `80ms` apart (bounded by `job_deadline` and `cancel_rx`) in case the writer flushed in multiple chunks without atomic rename; if it still fails to deserialize after retries (or fails with a structural/type schema error), **immediately fail closed (`JobStatus::Failed`)** with the parse error recorded in `uncaught_exceptions` rather than stalling until `job_deadline`!
  3. **Screenshot Path Containment & PNG Signature Guard**:
     - For every `raw_shot` in `report.screenshot_paths`:
       - Reject empty paths or paths containing `'\0'`. Resolve relative paths against `<job_dir>` (`job_dir.join(raw_shot)`) or accept absolute paths, check `!std::fs::symlink_metadata(&candidate)?.file_type().is_symlink()`, canonicalize via `std::fs::canonicalize(&candidate)`, and **require `canonical_shot.starts_with(&job_dir)`** (blocking arbitrary local file exfiltration like `"/Users/x/.ssh/id_rsa"` or paths inside `worktree_path`!), `is_file()`, and leading 8-byte PNG signature `\x89PNG\r\n\x1a\n`.
       - Any invalid, missing, non-PNG, or escaping screenshot entry fails closed (`JobStatus::Failed`, recording violation in `uncaught_exceptions`).
- **Fail-Closed `JobSnapshot` Mapping**:
  - `GuiVerdict` enum (`#[serde(rename_all = "lowercase")]`: `Passed`, `Failed`).
  - `snapshot.uncaught_exceptions = report.ui_exceptions`
  - `snapshot.console_errors = report.console_errors`
  - `snapshot.screenshot_paths = validated_canonical_png_paths`
  - Append `[gui-report] verdict=<verdict>: <summary>` to `<job_dir>/output.log`.
  - **Terminal Status Rule**:
    - `JobStatus::Stopped` if `cancel_rx` fired during either `osascript` execution or report watching.
    - `JobStatus::TimedOut` if `job_deadline` expired during either `osascript` execution (when `spec.timeout_seconds <= osascript_timeout`) or report watching.
    - `JobStatus::Succeeded` **if and only if** `osascript` completed with `exit_code == Some(0)` **AND** `report.verdict == GuiVerdict::Passed` **AND** `report.ui_exceptions.is_empty()` **AND** `report.console_errors.is_empty()` **AND** `WorktreePuritySnapshot::verify_unchanged` (`DD-4`) confirms zero commits and zero file-content mutations in `canonical_worktree`!
    - Otherwise `JobStatus::Failed`.

### `DD-4`: End-to-End Lifecycle Coordination, Content-Fingerprinted Worktree Purity & `JobSupervisor` (`supervisor.rs`, `verifier.rs`)
- **Content-Fingerprinted Worktree Purity Guard (`WorktreePuritySnapshot`)**:
  - Capturing raw `git status --porcelain` lines alone is insufficient when pre-existing modified or untracked files exist in the worktree (e.g. an uncommitted `draft.txt` mutated in place keeps the same `"?? draft.txt"` porcelain line).
  - `WorktreePuritySnapshot::capture(&canonical_worktree)` records:
    1. `pre_head`: 40-hex SHA from `git -C <canonical_worktree> rev-parse --verify HEAD^{commit}`.
    2. `pre_entries: BTreeMap<String, PreEntryFingerprint>`: scan `git -C <canonical_worktree> status --porcelain=v1 -z -uall --ignored=matching` (exempting only non-symlink standard build-cache directories `{"target", "node_modules", ".next", "dist", "build", "__pycache__", ".pytest_cache", ".mypy_cache", ".ruff_cache", ".turbo", ".parcel-cache", "coverage"}` and expanding non-exempt ignored directories bounded to `4,096` entries). For every pre-existing dirty, untracked, or non-exempt ignored relative path `p`, record `(index_stage_oid: Option<String>, disk_state: DiskFingerprint)` where `DiskFingerprint` is `Missing`, `Symlink(PathBuf)`, `RegularFile { len: u64, sha256: [u8; 32] }`, or `Other`.
  - `verify_unchanged(&self, &canonical_worktree) -> Vec<String>` re-captures `post_head` and `post_entries`:
    - If `post_head != self.pre_head` (or any `git` command fails), records `HEAD` mutation violation.
    - Compares `self.pre_entries` and `post_entries`: any added path, deleted path, staged-index OID change, or SHA-256 / symlink-target change on an existing dirty/untracked/ignored file is returned in `worktree_polluted_files` (recording `metadata["worktree_polluted_files"]` and forcing `JobStatus::Failed`).
- **`MacOsGeminiGuiVerifier<P: DesktopSessionProbe, E: OsascriptExecutor>`**:
  - `dispatch_gui_playbook(&self, spec: GuiPlaybookSpec) -> SplitFlowResult<String>`:
    1. Runs contract validation & 4 preflight gates (`DD-1`) synchronously, atomically claiming the single active GUI session slot (with an RAII `ActiveGuiSlotGuard` held by the spawned background task so the slot is guaranteed to be released **only after** `executor.execute` and `watch_for_report` have fully terminated!).
    2. Captures `WorktreePuritySnapshot::capture(&canonical_worktree)`, creates `<job_dir>` (`0o700`) and `<job_dir>/screenshots/` (`0o700`), writes `QUEUED` -> `RUNNING` `snapshot.json`, records `job_deadline = Instant::now() + Duration::from_secs(spec.timeout_seconds)` and a per-job `cancel_tx / cancel_rx` (`watch::channel(false)`).
    3. Spawns the background supervisor task holding `ActiveGuiSlotGuard`:
       - Step A: Runs `executor.execute(invocation_with_clamped_timeout, cancel_rx.clone()).await`:
         - `Cancelled` -> finalize `JobStatus::Stopped`.
         - `TimedOut` -> if `Instant::now() >= job_deadline`, finalize `JobStatus::TimedOut`; else finalize `JobStatus::Failed` (`"osascript execution timed out"`).
         - `Completed { exit_code != Some(0), stderr, .. }` or `Err(e)` -> finalize `JobStatus::Failed`.
       - Step B (on `Completed { exit_code: Some(0) }`): Runs `watch_for_report(&job_dir, job_deadline, cancel_rx)`.
       - Step C: Runs `purity.verify_unchanged(&canonical_worktree)` (downgrading `Succeeded -> Failed` if non-empty), writes terminal `snapshot.json` atomically, publishes final snapshot, and drops `ActiveGuiSlotGuard`.
    4. Immediately returns `Ok(job_id)`.
- **`GuiJobSupervisor`**:
  - Implements `splitflow_core::JobSupervisor` (`poll` & `stop`) backed by `<canonical_state_dir>/<job_id>/{snapshot.json, output.log}` with strict `validate_job_id` (`^[a-zA-Z0-9_-]{1,64}$`) and `<= 200`-line `log_tail`. Calling `stop(job_id, reason)` sends `true` on `cancel_tx`, awaits terminal completion of the background task (ensuring any running `osascript` has been killed and `ActiveGuiSlotGuard` released!), and returns the finalized `JobSnapshot`.

### `DD-5`: Workspace Dependencies & Crate Structure
- Root `Cargo.toml`:
  - Add `"crates/splitflow-verifier-macos"` to `[workspace.members]`.
  - Add `notify = "6"` to `[workspace.dependencies]`.
- `crates/splitflow-verifier-macos/Cargo.toml`:
  - `[dependencies]`: `async-trait`, `chrono`, `libc`, `notify`, `serde`, `serde_json`, `sha2`, `splitflow-core`, `tokio` (`fs`, `io-util`, `macros`, `process`, `rt`, `sync`, `time`), `tracing`, `uuid`.
  - `[dev-dependencies]`: `tempfile`, `tokio` (`macros`, `rt-multi-thread`).
