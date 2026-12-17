use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Component, Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use sha2::{Digest, Sha256};
use splitflow_core::{SplitFlowError, SplitFlowResult};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::oneshot;
use tokio::task::JoinHandle;
use tracing::{debug, warn};
use url::Url;

use crate::cdp_client::{send_browser_close_to_endpoint, BrowserCloseOutcome, CdpSession};

const GRACE_POLL_INTERVAL: Duration = Duration::from_millis(25);
const PIPE_DRAIN_TIMEOUT: Duration = Duration::from_millis(200);

/// Exempt standard non-symlink build-cache directories during worktree purity audit (`DD-4`, `DD-38-1`).
pub const EXEMPT_IGNORED_BUILD_DIRS: &[&str] = &[
    "target",
    "node_modules",
    "dist",
    "out",
    "build",
    ".next",
    ".turbo",
    ".parcel-cache",
    "__pycache__",
    ".pytest_cache",
    ".mypy_cache",
    ".ruff_cache",
    "coverage",
];

const MAX_NON_EXEMPT_IGNORED_ENTRIES: usize = 4096;

/// Optional CDP graceful-close descriptor bound to a managed Chromium / Electron process group (`DD-51-04`).
#[derive(Clone)]
pub struct CdpGracefulShutdown {
    pub session: Option<Arc<CdpSession>>,
    pub browser_ws_url: Option<Url>,
    pub expected_port: u16,
}

/// Kernel-pinned Unix process-group (`process_group(0)` / `-pgid`) cleanup guard (`DD-4`, `DD-51-04`).
///
/// Uses `waitid(P_PID, pgid, ..., WEXITED | WNOWAIT)` so `pgid` remains reserved by the kernel
/// until all `SIGTERM -> grace -> SIGKILL` signals complete, preventing PID reuse races.
pub struct ProcessGroupGuard {
    pgid: i32,
    reaped: bool,
    child: Option<Child>,
    leader_exited: bool,
    leader_rx: Option<oneshot::Receiver<Result<(), i32>>>,
    drain_handles: Vec<JoinHandle<()>>,
    scratch_dirs: Vec<PathBuf>,
    cdp_graceful_shutdown: Option<CdpGracefulShutdown>,
}

impl ProcessGroupGuard {
    /// Spawn a command in its own Unix process group (`pgid == leader_pid`) and stream merged
    /// `stdout`/`stderr` into `log_path`.
    pub fn spawn(
        program: &str,
        args: &[String],
        cwd: &Path,
        env_overrides: &[(&str, String)],
        log_path: &Path,
        scratch_dirs: Vec<PathBuf>,
    ) -> SplitFlowResult<Self> {
        let mut cmd = Command::new(program);
        cmd.args(args)
            .current_dir(cwd)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);

        for (k, v) in env_overrides {
            cmd.env(k, v);
        }

        #[cfg(unix)]
        {
            cmd.process_group(0);
        }

        let mut child = cmd.spawn().map_err(|err| {
            SplitFlowError::Verifier(format!("failed to spawn host process '{program}': {err}"))
        })?;

        let pid = child.id().ok_or_else(|| {
            SplitFlowError::ProcessSupervision(format!(
                "spawned host process '{program}' has no OS pid"
            ))
        })?;
        let pgid = i32::try_from(pid).map_err(|_| {
            SplitFlowError::ProcessSupervision(format!("pid {pid} exceeds i32 range"))
        })?;

        let log_file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(log_path)?;
        let shared_log = Arc::new(Mutex::new(log_file));

        let mut drain_handles = Vec::new();
        if let Some(stdout) = child.stdout.take() {
            drain_handles.push(spawn_pipe_drainer(stdout, Arc::clone(&shared_log)));
        }
        if let Some(stderr) = child.stderr.take() {
            drain_handles.push(spawn_pipe_drainer(stderr, shared_log));
        }

        let leader_rx = Some(spawn_leader_wnowait_waiter(pgid));

        Ok(Self {
            pgid,
            reaped: false,
            child: Some(child),
            leader_exited: false,
            leader_rx,
            drain_handles,
            scratch_dirs,
            cdp_graceful_shutdown: None,
        })
    }

    pub fn pgid(&self) -> i32 {
        self.pgid
    }

    /// Register or refresh the active CDP graceful-shutdown hook for a managed browser/Electron
    /// process group (`DD-51-04`).
    pub fn set_cdp_graceful_shutdown(&mut self, hook: CdpGracefulShutdown) {
        self.cdp_graceful_shutdown = Some(hook);
    }

    /// Return whether a CDP `Browser.close` graceful-shutdown hook is registered (`DD-51-04`).
    pub fn has_cdp_graceful_shutdown(&self) -> bool {
        self.cdp_graceful_shutdown.is_some()
    }

    /// Non-blocking check whether the leader process has exited, without yet reaping or deleting
    /// `scratch_dirs` (allowing callers to inspect crash/handshake artifacts in `profile_dir`
    /// prior to invoking [`Self::shutdown`]) (`DD-51-02`).
    pub fn poll_leader_exited(&mut self) -> bool {
        if self.reaped || self.leader_exited {
            return true;
        }
        let exited = match self.leader_rx.as_mut() {
            Some(rx) => match rx.try_recv() {
                Ok(_) | Err(oneshot::error::TryRecvError::Closed) => true,
                Err(oneshot::error::TryRecvError::Empty) => false,
            },
            None => self.leader_exited,
        };
        if exited {
            self.leader_exited = true;
            self.leader_rx = None;
        }
        exited
    }

    /// Non-blocking check whether the leader process has already exited unexpectedly.
    ///
    /// If the leader has exited, terminates any remaining grandchildren in `-pgid`, reaps the
    /// leader, and returns `Some(exit_code)`.
    pub async fn check_early_exit(&mut self, grace: Duration) -> SplitFlowResult<Option<Option<i32>>> {
        if self.reaped {
            return Ok(Some(None));
        }
        if !self.poll_leader_exited() {
            return Ok(None);
        }
        let code = self.shutdown(grace).await?;
        Ok(Some(code))
    }

    /// Wait for the leader process to exit naturally (used by `AppRuntimeKind::Cli`), then
    /// ensure any lingering process-group grandchildren are terminated before reaping.
    pub async fn wait_natural_exit(&mut self, grace: Duration) -> SplitFlowResult<Option<i32>> {
        if self.reaped {
            return Ok(None);
        }
        if let Some(rx) = self.leader_rx.take() {
            let _ = rx.await;
            self.leader_exited = true;
        }

        // If any grandchildren remain alive in the process group, tear them down cleanly
        // while the leader PID is still kernel-pinned (not yet reaped).
        if has_live_non_zombie_members(self.pgid) {
            send_pgid_signal(self.pgid, libc::SIGTERM);
            let deadline = Instant::now() + grace;
            while Instant::now() < deadline && has_live_non_zombie_members(self.pgid) {
                tokio::time::sleep(GRACE_POLL_INTERVAL).await;
            }
            if has_live_non_zombie_members(self.pgid) {
                send_pgid_signal(self.pgid, libc::SIGKILL);
            }
        }

        self.reap_and_drain().await
    }

    /// Poll up to `grace` (without sending any Unix signals) for the leader and all members of
    /// `-pgid` to exit naturally; if they exit, reap, drain pipes, remove scratch dirs, and return
    /// `Ok(Some(exit_code))`, otherwise leave `pgid` kernel-pinned and return `Ok(None)` (`DD-51-04`).
    pub async fn wait_graceful_exit(
        &mut self,
        grace: Duration,
    ) -> SplitFlowResult<Option<Option<i32>>> {
        if self.reaped {
            self.cdp_graceful_shutdown = None;
            self.cleanup_scratch_dirs();
            return Ok(Some(None));
        }

        let deadline = Instant::now() + grace;
        loop {
            if !self.leader_exited {
                match self.leader_rx.as_mut() {
                    Some(rx) => match rx.try_recv() {
                        Ok(_) | Err(oneshot::error::TryRecvError::Closed) => {
                            self.leader_exited = true;
                            self.leader_rx = None;
                        }
                        Err(oneshot::error::TryRecvError::Empty) => {}
                    },
                    None => {
                        self.leader_exited = true;
                    }
                }
            }

            if self.leader_exited && !has_live_non_zombie_members(self.pgid) {
                self.cdp_graceful_shutdown = None;
                let exit_code = self.reap_and_drain().await?;
                self.cleanup_scratch_dirs();
                return Ok(Some(exit_code));
            }

            if Instant::now() >= deadline {
                return Ok(None);
            }

            let step = deadline
                .saturating_duration_since(Instant::now())
                .min(GRACE_POLL_INTERVAL);
            if step.is_zero() {
                return Ok(None);
            }

            if !self.leader_exited {
                if let Some(rx) = self.leader_rx.as_mut() {
                    tokio::select! {
                        biased;
                        _ = rx => {
                            self.leader_exited = true;
                            self.leader_rx = None;
                        }
                        _ = tokio::time::sleep(step) => {}
                    }
                } else {
                    self.leader_exited = true;
                }
            } else {
                tokio::time::sleep(step).await;
            }
        }
    }

    /// Attempt graceful CDP `Browser.close` teardown within `browser_close_timeout` (with
    /// automatic fallback to `browser_ws_url`), falling back to `self.shutdown(kill_grace)`
    /// (`SIGTERM -> kill_grace -> SIGKILL`) if any member of `-pgid` remains alive (`DD-51-04`).
    pub async fn shutdown_with_cdp_grace(
        &mut self,
        browser_close_timeout: Duration,
        kill_grace: Duration,
    ) -> SplitFlowResult<Option<i32>> {
        if self.reaped {
            self.cdp_graceful_shutdown = None;
            self.cleanup_scratch_dirs();
            return Ok(None);
        }

        if let Some(mut hook) = self.cdp_graceful_shutdown.take() {
            if let Some(exit_code) = self.wait_graceful_exit(Duration::ZERO).await? {
                drop(hook);
                return Ok(exit_code);
            }

            let deadline = Instant::now() + browser_close_timeout;
            let has_browser_ws = hook.browser_ws_url.is_some();

            // Step A: Prefer active page CdpSession, capping sub-budget when browser_ws_url exists.
            let mut need_browser_ws_fallback = true;
            if let Some(sess) = hook.session.take() {
                let rem = deadline.saturating_duration_since(Instant::now());
                let step_a_budget = if has_browser_ws {
                    let cap = (browser_close_timeout * 3 / 8).max(Duration::from_millis(1));
                    rem.min(cap)
                } else {
                    rem
                };
                let primary_res = sess.request_browser_close(step_a_budget).await;
                drop(sess);

                match primary_res {
                    Ok(BrowserCloseOutcome::Acknowledged) => {
                        need_browser_ws_fallback = false;
                    }
                    Ok(BrowserCloseOutcome::SocketClosedAfterSend) => {
                        if has_browser_ws {
                            let probe_wait = Duration::from_millis(50)
                                .min(deadline.saturating_duration_since(Instant::now()));
                            if let Some(exit_code) = self.wait_graceful_exit(probe_wait).await? {
                                return Ok(exit_code);
                            }
                            need_browser_ws_fallback = true;
                        } else {
                            need_browser_ws_fallback = false;
                        }
                    }
                    Err(_) => {
                        need_browser_ws_fallback = true;
                    }
                }
            }

            // Step B: Fall back to DevToolsActivePort / /json/version browser-level WebSocket.
            if need_browser_ws_fallback {
                if let Some(browser_ws) = hook.browser_ws_url.take() {
                    if let Some(exit_code) = self.wait_graceful_exit(Duration::ZERO).await? {
                        return Ok(exit_code);
                    }
                    let rem = deadline.saturating_duration_since(Instant::now());
                    if !rem.is_zero() {
                        let _ = send_browser_close_to_endpoint(
                            &browser_ws,
                            Some(hook.expected_port),
                            rem,
                        )
                        .await;
                    }
                }
            }

            // Step C: Wait remaining graceful budget for clean profile flush & process-group exit.
            let rem = deadline.saturating_duration_since(Instant::now());
            if let Some(exit_code) = self.wait_graceful_exit(rem).await? {
                return Ok(exit_code);
            }

            debug!(
                pgid = self.pgid,
                "CDP Browser.close grace window expired; falling back to signal shutdown"
            );
        }

        // Step D: Deterministic SIGTERM -> kill_grace -> SIGKILL fallback.
        self.shutdown(kill_grace).await
    }

    /// Gracefully shut down the entire Unix process group (`SIGTERM -> grace -> SIGKILL`),
    /// reap the leader, drain `stdout`/`stderr` pipes up to `200ms`, and remove scratch dirs.
    pub async fn shutdown(&mut self, grace: Duration) -> SplitFlowResult<Option<i32>> {
        self.cdp_graceful_shutdown = None;
        if self.reaped {
            self.cleanup_scratch_dirs();
            return Ok(None);
        }

        send_pgid_signal(self.pgid, libc::SIGTERM);

        let deadline = Instant::now() + grace;
        while Instant::now() < deadline {
            let remaining = deadline.saturating_duration_since(Instant::now());
            let step = remaining.min(GRACE_POLL_INTERVAL);

            if !self.leader_exited {
                if let Some(rx) = self.leader_rx.as_mut() {
                    tokio::select! {
                        _ = rx => {
                            self.leader_exited = true;
                            self.leader_rx = None;
                        }
                        _ = tokio::time::sleep(step) => {}
                    }
                } else {
                    self.leader_exited = true;
                }
            } else if !has_live_non_zombie_members(self.pgid) {
                break;
            } else {
                tokio::time::sleep(step).await;
            }

            if self.leader_exited && !has_live_non_zombie_members(self.pgid) {
                break;
            }
        }

        let needs_sigkill = !self.leader_exited || has_live_non_zombie_members(self.pgid);
        if needs_sigkill {
            send_pgid_signal(self.pgid, libc::SIGKILL);
            let kill_deadline = Instant::now() + Duration::from_millis(500);
            while Instant::now() < kill_deadline && has_live_non_zombie_members(self.pgid) {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        }

        if !self.leader_exited {
            if let Some(rx) = self.leader_rx.take() {
                let _ = tokio::time::timeout(Duration::from_millis(500), rx).await;
            }
            self.leader_exited = true;
        }

        let exit_code = self.reap_and_drain().await?;
        self.cleanup_scratch_dirs();
        Ok(exit_code)
    }

    async fn reap_and_drain(&mut self) -> SplitFlowResult<Option<i32>> {
        self.reaped = true;
        let exit_code = if let Some(mut child) = self.child.take() {
            match tokio::time::timeout(Duration::from_secs(1), child.wait()).await {
                Ok(Ok(status)) => status.code(),
                Ok(Err(err)) => {
                    warn!(pgid = self.pgid, error = %err, "failed to reap child");
                    None
                }
                Err(_) => {
                    warn!(pgid = self.pgid, "timed out waiting to reap child");
                    None
                }
            }
        } else {
            None
        };

        let handles = std::mem::take(&mut self.drain_handles);
        for handle in handles {
            let _ = tokio::time::timeout(PIPE_DRAIN_TIMEOUT, handle).await;
        }

        Ok(exit_code)
    }

    fn cleanup_scratch_dirs(&self) {
        for dir in &self.scratch_dirs {
            if dir.exists() {
                let _ = fs::remove_dir_all(dir);
            }
        }
    }
}

impl Drop for ProcessGroupGuard {
    fn drop(&mut self) {
        self.cdp_graceful_shutdown = None;
        if !self.reaped {
            send_pgid_signal(self.pgid, libc::SIGKILL);
        }
        self.cleanup_scratch_dirs();
    }
}

fn spawn_pipe_drainer<R>(reader: R, log_file: Arc<Mutex<File>>) -> JoinHandle<()>
where
    R: tokio::io::AsyncRead + Unpin + Send + 'static,
{
    tokio::spawn(async move {
        let mut buf_reader = BufReader::new(reader);
        let mut line = Vec::new();
        loop {
            line.clear();
            match buf_reader.read_until(b'\n', &mut line).await {
                Ok(0) => break,
                Ok(_) => {
                    if let Ok(mut file) = log_file.lock() {
                        let _ = file.write_all(&line);
                        let _ = file.flush();
                    }
                }
                Err(_) => break,
            }
        }
    })
}

fn spawn_leader_wnowait_waiter(pgid: i32) -> oneshot::Receiver<Result<(), i32>> {
    let (tx, rx) = oneshot::channel();
    tokio::task::spawn_blocking(move || {
        #[cfg(unix)]
        {
            let mut siginfo: libc::siginfo_t = unsafe { std::mem::zeroed() };
            loop {
                let rc = unsafe {
                    libc::waitid(
                        libc::P_PID,
                        pgid as libc::id_t,
                        &mut siginfo,
                        libc::WEXITED | libc::WNOWAIT,
                    )
                };
                if rc == 0 {
                    let _ = tx.send(Ok(()));
                    return;
                }
                let errno = std::io::Error::last_os_error().raw_os_error().unwrap_or(-1);
                if errno == libc::EINTR {
                    continue;
                }
                let _ = tx.send(Err(errno));
                return;
            }
        }
        #[cfg(not(unix))]
        {
            let _ = pgid;
            let _ = tx.send(Ok(()));
        }
    });
    rx
}

#[cfg(unix)]
pub(crate) fn send_pgid_signal(pgid: i32, signal: libc::c_int) {
    if pgid <= 0 {
        return;
    }
    let rc = unsafe { libc::kill(-pgid, signal) };
    if rc != 0 {
        let errno = std::io::Error::last_os_error().raw_os_error();
        if errno != Some(libc::ESRCH) {
            warn!(pgid, signal, ?errno, "kill(-pgid, signal) returned error");
        }
    }
}

#[cfg(not(unix))]
pub(crate) fn send_pgid_signal(_pgid: i32, _signal: i32) {}

#[cfg(target_os = "macos")]
pub(crate) fn has_live_non_zombie_members(pgid: i32) -> bool {
    const KINFO_PROC_SIZE: usize = 648;
    const KINFO_PROC_P_STAT_OFFSET: usize = 36;
    const SZOMB: u8 = 5;

    let mut mib = [libc::CTL_KERN, libc::KERN_PROC, libc::KERN_PROC_PGRP, pgid];
    let mut size: libc::size_t = 0;

    let rc = unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            mib.len() as libc::c_uint,
            std::ptr::null_mut(),
            &mut size,
            std::ptr::null_mut(),
            0,
        )
    };
    if rc != 0 || size == 0 {
        return false;
    }

    let mut alloc_size = size + 4 * KINFO_PROC_SIZE;
    let mut buf: Vec<u8> = vec![0u8; alloc_size];
    let rc = unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            mib.len() as libc::c_uint,
            buf.as_mut_ptr().cast(),
            &mut alloc_size,
            std::ptr::null_mut(),
            0,
        )
    };
    if rc != 0 {
        let errno = std::io::Error::last_os_error().raw_os_error();
        return errno == Some(libc::ENOMEM);
    }
    if alloc_size == 0 {
        return false;
    }

    let count = alloc_size / KINFO_PROC_SIZE;
    for i in 0..count {
        let p_stat = buf[i * KINFO_PROC_SIZE + KINFO_PROC_P_STAT_OFFSET];
        if p_stat != SZOMB {
            return true;
        }
    }
    false
}

#[cfg(target_os = "linux")]
pub(crate) fn has_live_non_zombie_members(pgid: i32) -> bool {
    let entries = match fs::read_dir("/proc") {
        Ok(entries) => entries,
        Err(_) => return true,
    };

    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if !name_str.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        let Ok(stat) = fs::read_to_string(entry.path().join("stat")) else {
            continue;
        };
        if let Some((state, pgrp)) = parse_linux_proc_stat(&stat) {
            if pgrp == pgid && state != 'Z' && state != 'X' {
                return true;
            }
        }
    }
    false
}

#[cfg(target_os = "linux")]
fn parse_linux_proc_stat(stat: &str) -> Option<(char, i32)> {
    let close = stat.rfind(')')?;
    let rest = stat.get(close + 2..)?;
    let mut fields = rest.split_whitespace();
    let state = fields.next()?.chars().next()?;
    let _ppid = fields.next()?;
    let pgrp = fields.next()?.parse::<i32>().ok()?;
    Some((state, pgrp))
}

#[cfg(all(unix, not(target_os = "macos"), not(target_os = "linux")))]
pub(crate) fn has_live_non_zombie_members(_pgid: i32) -> bool {
    true
}

#[cfg(not(unix))]
pub(crate) fn has_live_non_zombie_members(_pgid: i32) -> bool {
    false
}

/// Disk fingerprint used by [`WorktreePuritySnapshot`] (`DD-4`).
#[derive(Debug, Clone, PartialEq, Eq)]
enum DiskFingerprint {
    Missing,
    Symlink(PathBuf),
    RegularFile { len: u64, sha256: [u8; 32] },
    Other,
}

/// Pre-probe worktree cleanliness snapshot to guarantee zero files are written into the target
/// Git worktree during integration probing (`DD-4`, `AC-4`, `DD-38-1`).
#[derive(Debug, Clone)]
pub struct WorktreePuritySnapshot {
    pre_head: String,
    custom_exempt_paths: Vec<String>,
    entries: BTreeMap<String, DiskFingerprint>,
}

struct PurityScan {
    entries: BTreeMap<String, DiskFingerprint>,
    symlink_exempt_violations: Vec<String>,
    ignored_cap_exceeded: bool,
}

impl WorktreePuritySnapshot {
    /// Capture the pre-probe status fingerprint of `canonical_worktree` using default
    /// gitignored build-output exemptions only.
    pub async fn capture(canonical_worktree: &Path) -> SplitFlowResult<Self> {
        Self::capture_with_exemptions(canonical_worktree, &[]).await
    }

    /// Capture the pre-probe status fingerprint and `HEAD` OID of `canonical_worktree`
    /// with validated `.splitflow/probe.json` `custom_exempt_paths` (`DD-38-1`).
    pub async fn capture_with_exemptions(
        canonical_worktree: &Path,
        custom_exempt_paths: &[String],
    ) -> SplitFlowResult<Self> {
        let pre_head = read_git_head(canonical_worktree).await?;
        let scan = scan_worktree(canonical_worktree, custom_exempt_paths).await?;
        Ok(Self {
            pre_head,
            custom_exempt_paths: custom_exempt_paths.to_vec(),
            entries: scan.entries,
        })
    }

    /// Re-scan `canonical_worktree` after probe teardown and return any newly created or mutated
    /// non-exempt file paths, `HEAD` commit shifts, or symlink-exempt violations.
    pub async fn detect_polluted_files(
        &self,
        canonical_worktree: &Path,
    ) -> SplitFlowResult<Vec<String>> {
        let post_head = read_git_head(canonical_worktree).await?;
        let scan = scan_worktree(canonical_worktree, &self.custom_exempt_paths).await?;
        let mut polluted = BTreeSet::new();

        if post_head != self.pre_head {
            polluted.insert(format!("HEAD ({} -> {})", self.pre_head, post_head));
        }

        if scan.ignored_cap_exceeded {
            polluted.insert(format!(
                "<non-exempt ignored scan exceeded {MAX_NON_EXEMPT_IGNORED_ENTRIES} entries>"
            ));
        }
        for sym in scan.symlink_exempt_violations {
            polluted.insert(sym);
        }

        for (path, post_fp) in &scan.entries {
            match self.entries.get(path) {
                None => {
                    polluted.insert(path.clone());
                }
                Some(pre_fp) if pre_fp != post_fp => {
                    polluted.insert(path.clone());
                }
                _ => {}
            }
        }

        for pre_path in self.entries.keys() {
            if !scan.entries.contains_key(pre_path) {
                polluted.insert(pre_path.clone());
            }
        }

        Ok(polluted.into_iter().collect())
    }
}

async fn read_git_head(canonical_worktree: &Path) -> SplitFlowResult<String> {
    let output = Command::new("git")
        .arg("-C")
        .arg(canonical_worktree)
        .args(["rev-parse", "HEAD"])
        .output()
        .await
        .map_err(|err| {
            SplitFlowError::Verifier(format!(
                "failed to run git rev-parse HEAD on '{}': {err}",
                canonical_worktree.display()
            ))
        })?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(SplitFlowError::Verifier(format!(
            "git rev-parse HEAD failed on '{}': {}",
            canonical_worktree.display(),
            stderr.trim()
        )));
    }

    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

async fn scan_worktree(
    canonical_worktree: &Path,
    custom_exempt_paths: &[String],
) -> SplitFlowResult<PurityScan> {
    let output = Command::new("git")
        .arg("-C")
        .arg(canonical_worktree)
        .args(["status", "--porcelain=v1", "-z", "-uall", "--ignored=matching"])
        .output()
        .await
        .map_err(|err| {
            SplitFlowError::Verifier(format!(
                "failed to run git status purity scan on '{}': {err}",
                canonical_worktree.display()
            ))
        })?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(SplitFlowError::Verifier(format!(
            "git status purity scan failed: {}",
            stderr.trim()
        )));
    }

    let mut entries = BTreeMap::new();
    let mut symlink_exempt_violations = Vec::new();
    let mut ignored_cap_exceeded = false;
    let mut expanded_ignored_count = 0usize;

    let raw = output.stdout;
    let mut idx = 0usize;
    while idx < raw.len() {
        let Some(nul_rel) = raw[idx..].iter().position(|&b| b == 0) else {
            break;
        };
        let record = &raw[idx..idx + nul_rel];
        idx += nul_rel + 1;

        if record.len() < 4 {
            continue;
        }
        let status_bytes = &record[0..2];
        let path_str = String::from_utf8_lossy(&record[3..]).to_string();

        // Rename / copy entries in `-z` format carry an extra NUL-terminated source path.
        if status_bytes[0] == b'R' || status_bytes[0] == b'C' {
            if let Some(next_nul) = raw[idx..].iter().position(|&b| b == 0) {
                let orig_path = String::from_utf8_lossy(&raw[idx..idx + next_nul]).to_string();
                idx += next_nul + 1;
                let fp = fingerprint_disk_path(&canonical_worktree.join(&orig_path))?;
                entries.insert(orig_path, fp);
            }
        }

        if status_bytes == b"!!" {
            let trimmed = path_str.trim_end_matches('/');
            let full_path = canonical_worktree.join(trimmed);
            if is_exempt_ignored_path(trimmed, custom_exempt_paths) {
                collect_exempt_symlinks(
                    canonical_worktree,
                    trimmed,
                    &mut symlink_exempt_violations,
                );
                continue;
            }
            if full_path.is_dir() && !is_symlink(&full_path) {
                expand_ignored_dir(
                    canonical_worktree,
                    &full_path,
                    custom_exempt_paths,
                    &mut entries,
                    &mut symlink_exempt_violations,
                    &mut expanded_ignored_count,
                    &mut ignored_cap_exceeded,
                )?;
            } else {
                let fp = fingerprint_disk_path(&full_path)?;
                entries.insert(trimmed.to_string(), fp);
            }
        } else {
            let full_path = canonical_worktree.join(&path_str);
            let fp = fingerprint_disk_path(&full_path)?;
            entries.insert(path_str, fp);
        }
    }

    Ok(PurityScan {
        entries,
        symlink_exempt_violations,
        ignored_cap_exceeded,
    })
}

/// Evaluate whether a gitignored (`!!`) worktree-relative path is exempt from worktree pollution
/// tracking (`DD-38-1`). MUST only be invoked for `git status` `!!` entries.
pub fn is_exempt_ignored_path(rel_path: &str, custom_exempt_paths: &[String]) -> bool {
    let trimmed = rel_path.trim_end_matches('/');
    if trimmed.is_empty() {
        return false;
    }
    if trimmed
        .split('/')
        .any(|seg| EXEMPT_IGNORED_BUILD_DIRS.contains(&seg))
    {
        return true;
    }
    if trimmed
        .rsplit('/')
        .next()
        .unwrap_or(trimmed)
        .ends_with(".tsbuildinfo")
    {
        return true;
    }
    custom_exempt_paths.iter().any(|p| {
        trimmed == p.as_str()
            || (trimmed.len() > p.len()
                && trimmed.starts_with(p.as_str())
                && trimmed.as_bytes()[p.len()] == b'/')
    })
}

/// Return `true` if `link_path` is a symlink whose resolved (or lexically normalized, when
/// dangling) target escapes `canonical_worktree`, or if the symlink target cannot be read.
fn symlink_escapes_worktree(link_path: &Path, canonical_worktree: &Path) -> bool {
    let Ok(raw_target) = fs::read_link(link_path) else {
        return true;
    };
    let joined = if raw_target.is_absolute() {
        raw_target
    } else {
        match link_path.parent() {
            Some(p) => p.join(raw_target),
            None => return true,
        }
    };
    if let Ok(real_target) = fs::canonicalize(&joined) {
        return !real_target.starts_with(canonical_worktree);
    }
    let mut normalized = PathBuf::new();
    for comp in joined.components() {
        match comp {
            Component::Prefix(prefix) => normalized.push(prefix.as_os_str()),
            Component::RootDir => normalized.push(comp.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                if !normalized.pop() {
                    return true;
                }
            }
            Component::Normal(seg) => normalized.push(seg),
        }
    }
    !normalized.starts_with(canonical_worktree)
}

/// Inspect every ancestor prefix from `canonical_worktree` down to `trimmed_rel` via
/// `fs::symlink_metadata`, and if the target is a real directory walk all descendants without
/// following symlinks; record any symlink that escapes `canonical_worktree` in `violations`
/// (`DD-38-1`).
fn collect_exempt_symlinks(
    canonical_worktree: &Path,
    trimmed_rel: &str,
    violations: &mut Vec<String>,
) {
    let mut cur_path = canonical_worktree.to_path_buf();
    let mut cur_rel = String::new();

    for seg in trimmed_rel.split('/').filter(|s| !s.is_empty()) {
        cur_path.push(seg);
        if !cur_rel.is_empty() {
            cur_rel.push('/');
        }
        cur_rel.push_str(seg);

        match fs::symlink_metadata(&cur_path) {
            Ok(meta) => {
                if meta.file_type().is_symlink() {
                    if symlink_escapes_worktree(&cur_path, canonical_worktree) {
                        violations.push(cur_rel);
                    }
                    return;
                }
            }
            Err(_) => return,
        }
    }

    let Ok(root_meta) = fs::symlink_metadata(&cur_path) else {
        return;
    };
    if !root_meta.is_dir() {
        return;
    }

    let mut stack = vec![cur_path];
    while let Some(dir) = stack.pop() {
        let Ok(read_dir) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in read_dir.flatten() {
            let path = entry.path();
            let Ok(meta) = fs::symlink_metadata(&path) else {
                continue;
            };
            if meta.file_type().is_symlink() {
                if symlink_escapes_worktree(&path, canonical_worktree) {
                    let rel = path
                        .strip_prefix(canonical_worktree)
                        .map(|p| p.to_string_lossy().to_string())
                        .unwrap_or_else(|_| path.to_string_lossy().to_string());
                    violations.push(rel);
                }
            } else if meta.is_dir() {
                stack.push(path);
            }
        }
    }
}

fn is_symlink(path: &Path) -> bool {
    fs::symlink_metadata(path)
        .map(|m| m.file_type().is_symlink())
        .unwrap_or(false)
}

fn expand_ignored_dir(
    root: &Path,
    dir: &Path,
    custom_exempt_paths: &[String],
    entries: &mut BTreeMap<String, DiskFingerprint>,
    symlink_exempt_violations: &mut Vec<String>,
    count: &mut usize,
    cap_exceeded: &mut bool,
) -> SplitFlowResult<()> {
    let mut stack = vec![dir.to_path_buf()];
    while let Some(current) = stack.pop() {
        let Ok(read_dir) = fs::read_dir(&current) else {
            continue;
        };
        for entry in read_dir.flatten() {
            if *count >= MAX_NON_EXEMPT_IGNORED_ENTRIES {
                *cap_exceeded = true;
                return Ok(());
            }
            let path = entry.path();
            let rel = path
                .strip_prefix(root)
                .map(|p| p.to_string_lossy().to_string())
                .unwrap_or_else(|_| path.to_string_lossy().to_string());
            if is_exempt_ignored_path(&rel, custom_exempt_paths) {
                collect_exempt_symlinks(root, &rel, symlink_exempt_violations);
                continue;
            }
            let Ok(meta) = fs::symlink_metadata(&path) else {
                continue;
            };
            if meta.file_type().is_symlink() {
                *count += 1;
                entries.insert(rel, fingerprint_disk_path(&path)?);
            } else if meta.is_dir() {
                stack.push(path);
            } else {
                *count += 1;
                entries.insert(rel, fingerprint_disk_path(&path)?);
            }
        }
    }
    Ok(())
}

fn fingerprint_disk_path(path: &Path) -> SplitFlowResult<DiskFingerprint> {
    let meta = match fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return Ok(DiskFingerprint::Missing);
        }
        Err(err) => return Err(SplitFlowError::Io(err)),
    };

    if meta.file_type().is_symlink() {
        let target = fs::read_link(path)?;
        return Ok(DiskFingerprint::Symlink(target));
    }

    if meta.is_file() {
        let mut file = File::open(path)?;
        let mut hasher = Sha256::new();
        let mut buf = [0u8; 8192];
        loop {
            let n = file.read(&mut buf)?;
            if n == 0 {
                break;
            }
            hasher.update(&buf[..n]);
        }
        let digest: [u8; 32] = hasher.finalize().into();
        return Ok(DiskFingerprint::RegularFile {
            len: meta.len(),
            sha256: digest,
        });
    }

    Ok(DiskFingerprint::Other)
}
