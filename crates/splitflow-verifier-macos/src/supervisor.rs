use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use chrono::{SecondsFormat, Utc};
use sha2::{Digest, Sha256};
use splitflow_core::{JobSnapshot, JobStatus, JobSupervisor, SplitFlowError, SplitFlowResult};
use tokio::process::Command;
use tokio::sync::{watch, RwLock};
use uuid::Uuid;

use crate::config::validate_job_id;

pub const SNAPSHOT_FILENAME: &str = "snapshot.json";
pub const OUTPUT_LOG_FILENAME: &str = "output.log";
pub const MAX_LOG_TAIL_LINES: usize = 200;
const MAX_TAIL_READ_WINDOW_BYTES: u64 = 1024 * 1024;
const STOP_WAIT_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_NON_EXEMPT_IGNORED_ENTRIES: usize = 4096;

/// Exempt standard non-symlink build-cache directories during worktree purity audit (`DD-4`).
pub const EXEMPT_IGNORED_BUILD_DIRS: &[&str] = &[
    "target",
    "node_modules",
    ".next",
    "dist",
    "build",
    "__pycache__",
    ".pytest_cache",
    ".mypy_cache",
    ".ruff_cache",
    ".turbo",
    ".parcel-cache",
    "coverage",
];

/// Per-job isolated directory layout inside `<SPLITFLOW_STATE_DIR>/<job_id>/` (`DD-4`).
#[derive(Debug, Clone)]
pub struct GuiJobLayout {
    pub job_dir: PathBuf,
    pub output_log: PathBuf,
    pub screenshots_dir: PathBuf,
    pub report_path: PathBuf,
}

/// Atomic single-active-GUI-session mutex (`DD-1`, `DD-4`).
#[derive(Debug, Default, Clone)]
pub struct ActiveGuiSlot {
    occupied: Arc<AtomicBool>,
}

impl ActiveGuiSlot {
    pub fn new() -> Self {
        Self::default()
    }

    /// Atomically claim the single active GUI session slot.
    pub fn try_acquire(&self) -> Option<ActiveGuiSlotGuard> {
        self.occupied
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .ok()
            .map(|_| ActiveGuiSlotGuard {
                occupied: Arc::clone(&self.occupied),
            })
    }

    pub fn is_occupied(&self) -> bool {
        self.occupied.load(Ordering::Acquire)
    }
}

/// RAII guard held by the background GUI task until `osascript` + watcher fully terminate (`DD-4`).
pub struct ActiveGuiSlotGuard {
    occupied: Arc<AtomicBool>,
}

impl Drop for ActiveGuiSlotGuard {
    fn drop(&mut self) {
        self.occupied.store(false, Ordering::Release);
    }
}

/// Disk state fingerprint used by [`WorktreePuritySnapshot`] (`DD-4`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DiskFingerprint {
    Missing,
    Symlink(PathBuf),
    RegularFile { len: u64, sha256: [u8; 32] },
    Other,
}

/// Combined index-stage + on-disk content fingerprint for a single relative path (`DD-4`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreEntryFingerprint {
    pub index_stage_oid: Option<String>,
    pub disk_state: DiskFingerprint,
}

/// Content-fingerprinted worktree purity snapshot (`DD-4`).
///
/// Captures `pre_head` plus `(index_stage_oid, DiskFingerprint)` for all pre-existing dirty,
/// untracked, and non-exempt ignored files so in-place byte mutations are deterministically caught.
#[derive(Debug, Clone)]
pub struct WorktreePuritySnapshot {
    pre_head: String,
    pre_entries: BTreeMap<String, PreEntryFingerprint>,
}

struct PurityScan {
    head: String,
    entries: BTreeMap<String, PreEntryFingerprint>,
    symlink_exempt_violations: Vec<String>,
    ignored_cap_exceeded: bool,
}

impl WorktreePuritySnapshot {
    /// Capture the pre-dispatch `HEAD` and content fingerprints of `canonical_worktree`.
    pub async fn capture(canonical_worktree: &Path) -> SplitFlowResult<Self> {
        let scan = scan_worktree(canonical_worktree).await?;
        Ok(Self {
            pre_head: scan.head,
            pre_entries: scan.entries,
        })
    }

    /// Re-scan `canonical_worktree` and return all newly created, deleted, or mutated paths
    /// (including `HEAD` changes, staged-index OID changes, and in-place SHA-256 mutations).
    pub async fn verify_unchanged(&self, canonical_worktree: &Path) -> Vec<String> {
        let scan = match scan_worktree(canonical_worktree).await {
            Ok(scan) => scan,
            Err(err) => return vec![format!("<purity audit failed: {err}>")],
        };

        let mut polluted = BTreeSet::new();

        if scan.head != self.pre_head {
            polluted.insert(format!("HEAD ({} -> {})", self.pre_head, scan.head));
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
            match self.pre_entries.get(path) {
                None => {
                    polluted.insert(path.clone());
                }
                Some(pre_fp) if pre_fp != post_fp => {
                    polluted.insert(path.clone());
                }
                _ => {}
            }
        }

        for pre_path in self.pre_entries.keys() {
            if !scan.entries.contains_key(pre_path) {
                polluted.insert(pre_path.clone());
            }
        }

        polluted.into_iter().collect()
    }
}

async fn scan_worktree(canonical_worktree: &Path) -> SplitFlowResult<PurityScan> {
    let head = read_git_head(canonical_worktree).await?;
    let index_oids = read_git_index_oids(canonical_worktree).await?;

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
                let disk_state = fingerprint_disk_path(&canonical_worktree.join(&orig_path))?;
                let index_stage_oid = index_oids.get(&orig_path).cloned();
                entries.insert(
                    orig_path,
                    PreEntryFingerprint {
                        index_stage_oid,
                        disk_state,
                    },
                );
            }
        }

        if status_bytes == b"!!" {
            let trimmed = path_str.trim_end_matches('/');
            let full_path = canonical_worktree.join(trimmed);
            if is_exempt_build_dir_path(trimmed) {
                if let Ok(meta) = fs::symlink_metadata(&full_path) {
                    if meta.file_type().is_symlink() {
                        symlink_exempt_violations.push(trimmed.to_string());
                    }
                }
                continue;
            }
            if full_path.is_dir() && !is_symlink(&full_path) {
                expand_ignored_dir(
                    canonical_worktree,
                    &full_path,
                    &index_oids,
                    &mut entries,
                    &mut expanded_ignored_count,
                    &mut ignored_cap_exceeded,
                )?;
            } else {
                let disk_state = fingerprint_disk_path(&full_path)?;
                let index_stage_oid = index_oids.get(trimmed).cloned();
                entries.insert(
                    trimmed.to_string(),
                    PreEntryFingerprint {
                        index_stage_oid,
                        disk_state,
                    },
                );
            }
        } else {
            let full_path = canonical_worktree.join(&path_str);
            let disk_state = fingerprint_disk_path(&full_path)?;
            let index_stage_oid = index_oids.get(&path_str).cloned();
            entries.insert(
                path_str,
                PreEntryFingerprint {
                    index_stage_oid,
                    disk_state,
                },
            );
        }
    }

    Ok(PurityScan {
        head,
        entries,
        symlink_exempt_violations,
        ignored_cap_exceeded,
    })
}

async fn read_git_head(canonical_worktree: &Path) -> SplitFlowResult<String> {
    let output = Command::new("git")
        .arg("-C")
        .arg(canonical_worktree)
        .args(["rev-parse", "--verify", "HEAD^{commit}"])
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
            "git rev-parse HEAD failed: {}",
            stderr.trim()
        )));
    }

    let sha = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if sha.len() != 40 || !sha.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(SplitFlowError::Verifier(format!(
            "unexpected git HEAD commit SHA '{sha}'"
        )));
    }
    Ok(sha)
}

async fn read_git_index_oids(
    canonical_worktree: &Path,
) -> SplitFlowResult<HashMap<String, String>> {
    let output = Command::new("git")
        .arg("-C")
        .arg(canonical_worktree)
        .args(["ls-files", "-s", "-z"])
        .output()
        .await
        .map_err(|err| {
            SplitFlowError::Verifier(format!(
                "failed to run git ls-files on '{}': {err}",
                canonical_worktree.display()
            ))
        })?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(SplitFlowError::Verifier(format!(
            "git ls-files failed: {}",
            stderr.trim()
        )));
    }

    let mut map: HashMap<String, String> = HashMap::new();
    for record in output.stdout.split(|&b| b == 0) {
        if record.is_empty() {
            continue;
        }
        let Some(tab_pos) = record.iter().position(|&b| b == b'\t') else {
            continue;
        };
        let meta = String::from_utf8_lossy(&record[..tab_pos]);
        let path = String::from_utf8_lossy(&record[tab_pos + 1..]).to_string();
        let mut parts = meta.split_whitespace();
        let _mode = parts.next();
        let Some(oid) = parts.next() else { continue };
        let Some(stage) = parts.next() else { continue };
        let entry_val = format!("{stage}:{oid}");
        map.entry(path)
            .and_modify(|existing| {
                existing.push(',');
                existing.push_str(&entry_val);
            })
            .or_insert(entry_val);
    }
    Ok(map)
}

fn is_exempt_build_dir_path(rel_path: &str) -> bool {
    let first = rel_path.split('/').next().unwrap_or(rel_path);
    EXEMPT_IGNORED_BUILD_DIRS.contains(&first)
}

fn is_symlink(path: &Path) -> bool {
    fs::symlink_metadata(path)
        .map(|m| m.file_type().is_symlink())
        .unwrap_or(false)
}

fn expand_ignored_dir(
    root: &Path,
    dir: &Path,
    index_oids: &HashMap<String, String>,
    entries: &mut BTreeMap<String, PreEntryFingerprint>,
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
            let Ok(meta) = fs::symlink_metadata(&path) else {
                continue;
            };
            if meta.file_type().is_symlink() {
                *count += 1;
                let disk_state = fingerprint_disk_path(&path)?;
                let index_stage_oid = index_oids.get(&rel).cloned();
                entries.insert(
                    rel,
                    PreEntryFingerprint {
                        index_stage_oid,
                        disk_state,
                    },
                );
            } else if meta.is_dir() {
                stack.push(path);
            } else {
                *count += 1;
                let disk_state = fingerprint_disk_path(&path)?;
                let index_stage_oid = index_oids.get(&rel).cloned();
                entries.insert(
                    rel,
                    PreEntryFingerprint {
                        index_stage_oid,
                        disk_state,
                    },
                );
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

struct ActiveGuiJobEntry {
    cancel_tx: watch::Sender<bool>,
    stop_reason: Arc<std::sync::Mutex<Option<String>>>,
    snapshot_rx: watch::Receiver<JobSnapshot>,
}

/// Asynchronous job supervisor for Track B GUI playbook jobs (`DD-4`).
#[derive(Clone)]
pub struct GuiJobSupervisor {
    canonical_state_dir: PathBuf,
    active_jobs: Arc<RwLock<HashMap<String, ActiveGuiJobEntry>>>,
}

impl GuiJobSupervisor {
    pub fn new(canonical_state_dir: PathBuf) -> Self {
        Self {
            canonical_state_dir,
            active_jobs: Arc::new(RwLock::new(HashMap::new())),
        }
    }

    pub fn canonical_state_dir(&self) -> &Path {
        &self.canonical_state_dir
    }

    /// Create `<job_dir>` (`0o700`), `<job_dir>/screenshots/` (`0o700`), and `<job_dir>/output.log` (`0o600`).
    pub fn create_job_layout(&self, job_id: &str) -> SplitFlowResult<GuiJobLayout> {
        let job_dir = self.job_dir(job_id)?;
        create_dir_0700(&job_dir)?;

        let screenshots_dir = job_dir.join("screenshots");
        create_dir_0700(&screenshots_dir)?;

        let output_log = job_dir.join(OUTPUT_LOG_FILENAME);
        ensure_not_symlink(&output_log)?;
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        opts.open(&output_log)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&output_log, fs::Permissions::from_mode(0o600))?;
        }

        let report_path = job_dir.join(crate::report_watcher::REPORT_FILENAME);
        Ok(GuiJobLayout {
            job_dir,
            output_log,
            screenshots_dir,
            report_path,
        })
    }

    /// Register an active GUI job and return `(cancel_rx, stop_reason_handle, snapshot_tx)`.
    pub async fn register_job(
        &self,
        initial_snapshot: JobSnapshot,
    ) -> (
        watch::Receiver<bool>,
        Arc<std::sync::Mutex<Option<String>>>,
        watch::Sender<JobSnapshot>,
    ) {
        let job_id = initial_snapshot.job_id.clone();
        let (cancel_tx, cancel_rx) = watch::channel(false);
        let stop_reason = Arc::new(std::sync::Mutex::new(None));
        let (snapshot_tx, snapshot_rx) = watch::channel(initial_snapshot);
        let mut guard = self.active_jobs.write().await;
        guard.insert(
            job_id,
            ActiveGuiJobEntry {
                cancel_tx,
                stop_reason: Arc::clone(&stop_reason),
                snapshot_rx,
            },
        );
        (cancel_rx, stop_reason, snapshot_tx)
    }

    /// Append a line to `<job_dir>/output.log`.
    pub fn append_log_line(&self, log_path: &Path, line: &str) -> SplitFlowResult<()> {
        ensure_not_symlink(log_path)?;
        let mut file = OpenOptions::new().create(true).append(true).open(log_path)?;
        writeln!(file, "{line}")?;
        Ok(())
    }

    /// Atomically persist `snapshot.json` (`0o600`, `tmp + sync_all + rename`, `log_tail` cleared on disk).
    pub fn write_snapshot_atomic(
        &self,
        job_dir: &Path,
        snapshot: &JobSnapshot,
    ) -> SplitFlowResult<()> {
        ensure_not_symlink(job_dir)?;
        let target_path = job_dir.join(SNAPSHOT_FILENAME);
        ensure_not_symlink(&target_path)?;

        let mut disk_snapshot = snapshot.clone();
        disk_snapshot.log_tail.clear();

        let payload = serde_json::to_vec_pretty(&disk_snapshot).map_err(|err| {
            SplitFlowError::ProcessSupervision(format!("failed to serialize JobSnapshot: {err}"))
        })?;

        let tmp_path =
            job_dir.join(format!(".{SNAPSHOT_FILENAME}.tmp.{}", Uuid::new_v4().simple()));
        ensure_not_symlink(&tmp_path)?;

        let write_result = (|| -> SplitFlowResult<()> {
            let mut opts = OpenOptions::new();
            opts.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                opts.mode(0o600);
            }
            let mut file = opts.open(&tmp_path)?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                fs::set_permissions(&tmp_path, fs::Permissions::from_mode(0o600))?;
            }
            file.write_all(&payload)?;
            file.sync_all()?;
            drop(file);
            fs::rename(&tmp_path, &target_path)?;
            Ok(())
        })();

        if write_result.is_err() {
            let _ = fs::remove_file(&tmp_path);
        }
        write_result
    }

    pub fn read_snapshot(&self, job_id: &str) -> SplitFlowResult<Option<JobSnapshot>> {
        let dir = self.job_dir(job_id)?;
        let snapshot_path = dir.join(SNAPSHOT_FILENAME);
        ensure_not_symlink(&snapshot_path)?;

        let bytes = match fs::read(&snapshot_path) {
            Ok(bytes) => bytes,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(err) => return Err(SplitFlowError::Io(err)),
        };

        let snapshot = serde_json::from_slice::<JobSnapshot>(&bytes).map_err(|err| {
            SplitFlowError::ProcessSupervision(format!(
                "corrupt snapshot.json for job '{job_id}': {err}"
            ))
        })?;
        Ok(Some(snapshot))
    }

    pub fn read_log_tail(&self, job_id: &str, limit: usize) -> SplitFlowResult<Vec<String>> {
        let dir = self.job_dir(job_id)?;
        let log_path = dir.join(OUTPUT_LOG_FILENAME);
        read_log_tail_from_path(&log_path, limit.min(MAX_LOG_TAIL_LINES))
    }

    pub fn job_dir(&self, job_id: &str) -> SplitFlowResult<PathBuf> {
        validate_job_id(job_id)?;
        let dir = self.canonical_state_dir.join(job_id);
        ensure_not_symlink(&dir)?;
        if let Ok(meta) = fs::symlink_metadata(&dir) {
            if !meta.is_dir() {
                return Err(SplitFlowError::ProcessSupervision(format!(
                    "job state path '{}' is not a directory",
                    dir.display()
                )));
            }
        }
        Ok(dir)
    }
}

#[async_trait]
impl JobSupervisor for GuiJobSupervisor {
    async fn poll(&self, job_id: &str, tail_lines: usize) -> SplitFlowResult<JobSnapshot> {
        validate_job_id(job_id)?;

        let mut snapshot = {
            let guard = self.active_jobs.read().await;
            guard
                .get(job_id)
                .map(|entry| entry.snapshot_rx.borrow().clone())
        };

        if snapshot.is_none() {
            snapshot = self.read_snapshot(job_id)?;
        }

        let mut snapshot =
            snapshot.ok_or_else(|| SplitFlowError::JobNotFound(job_id.to_string()))?;
        snapshot.log_tail = self.read_log_tail(job_id, tail_lines)?;
        Ok(snapshot)
    }

    async fn stop(&self, job_id: &str, reason: &str) -> SplitFlowResult<JobSnapshot> {
        validate_job_id(job_id)?;

        let mut snapshot_rx = {
            let guard = self.active_jobs.read().await;
            if let Some(entry) = guard.get(job_id) {
                let current = entry.snapshot_rx.borrow().clone();
                if is_terminal(current.status) {
                    let mut out = current;
                    out.log_tail = self.read_log_tail(job_id, MAX_LOG_TAIL_LINES)?;
                    return Ok(out);
                }
                if let Ok(mut reason_guard) = entry.stop_reason.lock() {
                    *reason_guard = Some(reason.to_string());
                }
                let _ = entry.cancel_tx.send(true);
                Some(entry.snapshot_rx.clone())
            } else {
                None
            }
        };

        if let Some(rx) = snapshot_rx.as_mut() {
            let wait_res = tokio::time::timeout(STOP_WAIT_TIMEOUT, async {
                loop {
                    let current = rx.borrow().clone();
                    if is_terminal(current.status) {
                        return current;
                    }
                    if rx.changed().await.is_err() {
                        return rx.borrow().clone();
                    }
                }
            })
            .await;

            let mut out = match wait_res {
                Ok(snap) => snap,
                Err(_) => rx.borrow().clone(),
            };
            out.log_tail = self.read_log_tail(job_id, MAX_LOG_TAIL_LINES)?;
            return Ok(out);
        }

        let mut disk = self
            .read_snapshot(job_id)?
            .ok_or_else(|| SplitFlowError::JobNotFound(job_id.to_string()))?;
        disk.log_tail = self.read_log_tail(job_id, MAX_LOG_TAIL_LINES)?;
        Ok(disk)
    }
}

pub fn is_terminal(status: JobStatus) -> bool {
    matches!(
        status,
        JobStatus::Succeeded | JobStatus::Failed | JobStatus::Stopped | JobStatus::TimedOut
    )
}

pub fn now_rfc3339_ms() -> String {
    Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true)
}

fn create_dir_0700(dir: &Path) -> SplitFlowResult<()> {
    ensure_not_symlink(dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
        let mut builder = fs::DirBuilder::new();
        builder.mode(0o700);
        builder.create(dir)?;
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
    }
    #[cfg(not(unix))]
    {
        fs::create_dir(dir)?;
    }
    Ok(())
}

fn ensure_not_symlink(path: &Path) -> SplitFlowResult<()> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => Err(SplitFlowError::ProcessSupervision(
            format!("refusing to follow symlink at '{}'", path.display()),
        )),
        Ok(_) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(SplitFlowError::Io(err)),
    }
}

fn read_log_tail_from_path(log_path: &Path, limit: usize) -> SplitFlowResult<Vec<String>> {
    ensure_not_symlink(log_path)?;
    if limit == 0 {
        return Ok(Vec::new());
    }

    let mut file = match File::open(log_path) {
        Ok(file) => file,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => return Err(SplitFlowError::Io(err)),
    };

    let file_len = file.metadata()?.len();
    if file_len == 0 {
        return Ok(Vec::new());
    }

    let offset = file_len.saturating_sub(MAX_TAIL_READ_WINDOW_BYTES);
    if offset > 0 {
        file.seek(SeekFrom::Start(offset))?;
    }

    let mut buf = Vec::with_capacity((file_len - offset) as usize);
    file.read_to_end(&mut buf)?;

    let text = String::from_utf8_lossy(&buf);
    let mut lines: Vec<&str> = text.split('\n').collect();
    if text.ends_with('\n') {
        lines.pop();
    }
    if offset > 0 && lines.len() > limit {
        lines.remove(0);
    }

    let start = lines.len().saturating_sub(limit);
    Ok(lines[start..]
        .iter()
        .map(|line| line.strip_suffix('\r').unwrap_or(line).to_string())
        .collect())
}
