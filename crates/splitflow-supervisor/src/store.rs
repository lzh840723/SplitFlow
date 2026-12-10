use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use splitflow_core::{JobSnapshot, SplitFlowError, SplitFlowResult};
use uuid::Uuid;

use crate::config::validate_job_id;

pub const SNAPSHOT_FILENAME: &str = "snapshot.json";
pub const OUTPUT_LOG_FILENAME: &str = "output.log";
pub const MAX_LOG_TAIL_LINES: usize = 200;
const MAX_TAIL_READ_WINDOW_BYTES: u64 = 1024 * 1024;

/// Symlink-safe, atomic disk persistence layer for `<canonical_state_dir>/<job_id>/` (`DD-1`, `DD-4`).
#[derive(Debug, Clone)]
pub struct JobStore {
    state_dir: PathBuf,
}

impl JobStore {
    /// Construct a store backed by an already canonicalized `state_dir`.
    pub fn new(canonical_state_dir: PathBuf) -> Self {
        Self {
            state_dir: canonical_state_dir,
        }
    }

    pub fn state_dir(&self) -> &Path {
        &self.state_dir
    }

    /// Resolve `<canonical_state_dir>/<job_id>` after validating `job_id` and rejecting symlinks.
    pub fn job_dir(&self, job_id: &str) -> SplitFlowResult<PathBuf> {
        validate_job_id(job_id)?;
        let dir = self.state_dir.join(job_id);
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

    /// Create `<job_dir>` (`0o700`) and `<job_dir>/output.log` (`0o600`) for a new job.
    pub fn create_job_dir(&self, job_id: &str) -> SplitFlowResult<(PathBuf, PathBuf)> {
        let dir = self.job_dir(job_id)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
            let mut builder = fs::DirBuilder::new();
            builder.mode(0o700);
            builder.create(&dir)?;
            fs::set_permissions(&dir, fs::Permissions::from_mode(0o700))?;
        }
        #[cfg(not(unix))]
        {
            fs::create_dir(&dir)?;
        }

        let log_path = dir.join(OUTPUT_LOG_FILENAME);
        ensure_not_symlink(&log_path)?;
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        opts.open(&log_path)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&log_path, fs::Permissions::from_mode(0o600))?;
        }

        Ok((dir, log_path))
    }

    /// Atomically write `snapshot.json` (`log_tail` cleared on disk, `0o600`, `sync_all` + `rename`).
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

        let tmp_name = format!(".{SNAPSHOT_FILENAME}.tmp.{}", Uuid::new_v4().simple());
        let tmp_path = job_dir.join(tmp_name);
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

    /// Read `snapshot.json` for `job_id`, returning `Ok(None)` if absent.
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

    /// Read up to `limit` (clamped to [`MAX_LOG_TAIL_LINES`]) trailing lines from `output.log`.
    pub fn read_log_tail(&self, job_id: &str, limit: usize) -> SplitFlowResult<Vec<String>> {
        let dir = self.job_dir(job_id)?;
        let log_path = dir.join(OUTPUT_LOG_FILENAME);
        read_log_tail_from_path(&log_path, limit.min(MAX_LOG_TAIL_LINES))
    }
}

/// Fail closed if `path` exists as a symlink (`DD-1`).
pub fn ensure_not_symlink(path: &Path) -> SplitFlowResult<()> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => Err(SplitFlowError::ProcessSupervision(
            format!("refusing to follow symlink at '{}'", path.display()),
        )),
        Ok(_) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(SplitFlowError::Io(err)),
    }
}

/// Read up to `limit` trailing lines from `log_path` using a bounded `1 MiB` tail window (`DD-4`).
pub fn read_log_tail_from_path(log_path: &Path, limit: usize) -> SplitFlowResult<Vec<String>> {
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
