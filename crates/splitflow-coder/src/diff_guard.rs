use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::io::Read;
use std::path::{Component, Path, PathBuf};

use sha2::{Digest, Sha256};
use splitflow_core::{SplitFlowError, SplitFlowResult};
use tokio::process::Command;

use crate::spawner::PostRunAuditOutcome;

/// Ignored build-cache directories exempted in O(1) when they are NOT symlinks (`DD-4`).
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

/// Maximum number of leaf entries expanded inside non-exempt ignored directories (`DD-4`).
pub const MAX_NON_EXEMPT_IGNORED_ENTRIES: usize = 4096;

/// On-disk fingerprint of a single worktree path (`DD-4`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DiskFingerprint {
    Missing,
    Symlink(PathBuf),
    RegularFile { len: u64, sha256: [u8; 32] },
    Other,
}

/// Combined index + disk fingerprint for a pre-existing or post-run entry (`DD-4`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreEntryFingerprint {
    pub index_stage_oid: Option<String>,
    pub disk_state: DiskFingerprint,
}

/// Pre-spawn worktree snapshot used to isolate changes made during a single coder job (`DD-4`).
#[derive(Debug, Clone)]
pub struct WorktreeBaseline {
    pub pre_head: String,
    pub pre_status: BTreeMap<String, PreEntryFingerprint>,
}

struct StatusScan {
    entries: BTreeMap<String, PreEntryFingerprint>,
    symlink_exempt_violations: Vec<String>,
    ignored_cap_exceeded: bool,
}

impl WorktreeBaseline {
    /// Capture `HEAD` and fingerprints of all dirty, untracked, and non-exempt ignored paths
    /// immediately before spawning the headless coding CLI (`DD-4`).
    pub async fn capture(canonical_worktree: &Path) -> SplitFlowResult<Self> {
        let pre_head = git_rev_parse_head(canonical_worktree).await?;
        let scan = scan_worktree_status(canonical_worktree).await?;
        Ok(Self {
            pre_head,
            pre_status: scan.entries,
        })
    }
}

/// Un-bypassable Post-Run Git Diff & Ignored-File Boundary Guard (`DD-4`).
pub async fn audit_post_run_changes(
    canonical_worktree: &Path,
    baseline: &WorktreeBaseline,
    allowed_paths: &[String],
) -> PostRunAuditOutcome {
    let mut violations = Vec::new();

    if !canonical_worktree.is_dir() {
        return PostRunAuditOutcome {
            passed: false,
            modified_files: Vec::new(),
            violations: vec!["git worktree integrity check failed after coder exit: directory missing".into()],
        };
    }

    // 1. Read post-run HEAD (fail-closed if git integrity is compromised)
    let post_head = match git_rev_parse_head(canonical_worktree).await {
        Ok(sha) => sha,
        Err(err) => {
            return PostRunAuditOutcome {
                passed: false,
                modified_files: Vec::new(),
                violations: vec![format!(
                    "git worktree integrity check failed after coder exit: {err}"
                )],
            };
        }
    };

    // 2. History-rewrite lockout & rename-safe committed touch collection
    let mut committed_touches: BTreeSet<String> = BTreeSet::new();
    if post_head != baseline.pre_head {
        match git_is_ancestor(canonical_worktree, &baseline.pre_head, &post_head).await {
            Ok(true) => {}
            Ok(false) => {
                violations.push(format!(
                    "non-fast-forward git HEAD rewrite detected (pre_head={} is not an ancestor of post_head={})",
                    baseline.pre_head, post_head
                ));
            }
            Err(err) => {
                return PostRunAuditOutcome {
                    passed: false,
                    modified_files: Vec::new(),
                    violations: vec![format!(
                        "git worktree integrity check failed after coder exit: {err}"
                    )],
                };
            }
        }

        if violations.is_empty() {
            match collect_committed_touches(canonical_worktree, &baseline.pre_head, &post_head)
                .await
            {
                Ok(paths) => committed_touches.extend(paths),
                Err(err) => {
                    return PostRunAuditOutcome {
                        passed: false,
                        modified_files: Vec::new(),
                        violations: vec![format!(
                            "git worktree integrity check failed after coder exit: {err}"
                        )],
                    };
                }
            }
        }
    }

    // 3. Uncommitted, untracked, and non-exempt ignored scan
    let scan = match scan_worktree_status(canonical_worktree).await {
        Ok(s) => s,
        Err(err) => {
            return PostRunAuditOutcome {
                passed: false,
                modified_files: committed_touches.into_iter().collect(),
                violations: vec![format!(
                    "git worktree integrity check failed after coder exit: {err}"
                )],
            };
        }
    };

    if scan.ignored_cap_exceeded {
        violations.push(format!(
            "non-exempt ignored directory enumeration exceeded safety cap ({MAX_NON_EXEMPT_IGNORED_ENTRIES} entries)"
        ));
    }
    for sym_path in &scan.symlink_exempt_violations {
        violations.push(format!(
            "{sym_path}: exempt build-cache directory path was replaced with a symlink"
        ));
    }

    // 4. Compute exact modified_files touched during this job
    let mut candidate_paths: BTreeSet<String> = BTreeSet::new();
    candidate_paths.extend(committed_touches.iter().cloned());
    candidate_paths.extend(scan.entries.keys().cloned());
    candidate_paths.extend(baseline.pre_status.keys().cloned());

    let mut modified_set: BTreeSet<String> = BTreeSet::new();
    for path in candidate_paths {
        if committed_touches.contains(&path) {
            modified_set.insert(path);
            continue;
        }
        let post_fp = scan.entries.get(&path);
        let pre_fp = baseline.pre_status.get(&path);
        match (pre_fp, post_fp) {
            (None, Some(_)) => {
                modified_set.insert(path);
            }
            (Some(pre), Some(post)) if pre != post => {
                modified_set.insert(path);
            }
            (Some(_), None) => {
                // Previously dirty/ignored file was cleaned, committed, or removed
                modified_set.insert(path);
            }
            _ => {}
        }
    }

    let modified_files: Vec<String> = modified_set.into_iter().collect();

    // 5. Component-wise allowlist & symlink escape audit
    let normalized_allowed: Vec<PathBuf> = allowed_paths
        .iter()
        .map(|raw| Path::new(raw.trim()).components().collect())
        .collect();
    let frozen_design_rel = Path::new("docs/design");
    let frozen_design_abs = canonical_worktree.join(frozen_design_rel);

    for rel_str in &modified_files {
        let rel_path = Path::new(rel_str);
        if rel_path.is_absolute()
            || !rel_path
                .components()
                .all(|c| matches!(c, Component::Normal(_)))
            || rel_path.as_os_str().is_empty()
        {
            violations.push(format!(
                "{rel_str}: invalid non-normalized or escaping relative path"
            ));
            continue;
        }

        if rel_path.starts_with(frozen_design_rel) {
            violations.push(format!(
                "{rel_str}: forbidden write inside frozen docs/design/ baseline"
            ));
            continue;
        }

        let allowed = normalized_allowed
            .iter()
            .any(|prefix| rel_path.starts_with(prefix));
        if !allowed {
            violations.push(format!(
                "{rel_str}: path is outside allowed_paths"
            ));
            continue;
        }

        // Symlink target escape check (file itself or any intermediate symlink inside worktree)
        if let Some(reason) =
            check_symlink_containment(canonical_worktree, rel_path, &frozen_design_abs)
        {
            violations.push(format!("{rel_str}: {reason}"));
        }
    }

    PostRunAuditOutcome {
        passed: violations.is_empty(),
        modified_files,
        violations,
    }
}

fn check_symlink_containment(
    canonical_worktree: &Path,
    rel_path: &Path,
    frozen_design_abs: &Path,
) -> Option<String> {
    let full = canonical_worktree.join(rel_path);
    let mut cursor = canonical_worktree.to_path_buf();
    let mut has_symlink = false;

    for comp in rel_path.components() {
        cursor.push(comp);
        match std::fs::symlink_metadata(&cursor) {
            Ok(meta) => {
                if meta.file_type().is_symlink() {
                    has_symlink = true;
                }
            }
            Err(_) => {
                // Path was deleted; no on-disk symlink exists
                return None;
            }
        }
    }

    if !has_symlink {
        return None;
    }

    match std::fs::canonicalize(&full) {
        Ok(target) => {
            if !target.starts_with(canonical_worktree) {
                Some(format!(
                    "symlink resolves outside worktree boundary ('{}')",
                    target.display()
                ))
            } else if target.starts_with(frozen_design_abs) {
                Some(format!(
                    "symlink resolves into frozen docs/design/ ('{}')",
                    target.display()
                ))
            } else {
                None
            }
        }
        Err(err) => Some(format!("broken or unresolvable symlink: {err}")),
    }
}

async fn git_rev_parse_head(worktree: &Path) -> SplitFlowResult<String> {
    let output = Command::new("git")
        .arg("-C")
        .arg(worktree)
        .args(["rev-parse", "--verify", "HEAD^{commit}"])
        .env("GIT_TERMINAL_PROMPT", "0")
        .output()
        .await
        .map_err(|err| SplitFlowError::Worktree(format!("failed to run git rev-parse: {err}")))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(SplitFlowError::Worktree(format!(
            "git rev-parse HEAD^{{commit}} failed: {}",
            stderr.trim()
        )));
    }

    let sha = String::from_utf8(output.stdout)
        .map_err(|err| SplitFlowError::Worktree(format!("non-UTF-8 HEAD sha: {err}")))?
        .trim()
        .to_string();

    if sha.len() != 40 || !sha.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(SplitFlowError::Worktree(format!(
            "unexpected HEAD commit SHA '{sha}'"
        )));
    }

    Ok(sha)
}

async fn git_is_ancestor(worktree: &Path, ancestor: &str, descendant: &str) -> SplitFlowResult<bool> {
    let output = Command::new("git")
        .arg("-C")
        .arg(worktree)
        .args(["merge-base", "--is-ancestor", ancestor, descendant])
        .env("GIT_TERMINAL_PROMPT", "0")
        .output()
        .await
        .map_err(|err| SplitFlowError::Worktree(format!("failed to run git merge-base: {err}")))?;

    match output.status.code() {
        Some(0) => Ok(true),
        Some(1) => Ok(false),
        other => {
            let stderr = String::from_utf8_lossy(&output.stderr);
            Err(SplitFlowError::Worktree(format!(
                "git merge-base --is-ancestor failed (exit={other:?}): {}",
                stderr.trim()
            )))
        }
    }
}

async fn collect_committed_touches(
    worktree: &Path,
    pre_head: &str,
    post_head: &str,
) -> SplitFlowResult<BTreeSet<String>> {
    let mut touched = BTreeSet::new();

    // 1. Net diff across pre_head..post_head with --no-renames
    let diff_out = Command::new("git")
        .arg("-C")
        .arg(worktree)
        .args([
            "diff",
            "--no-renames",
            "--name-only",
            "-z",
            pre_head,
            post_head,
        ])
        .env("GIT_TERMINAL_PROMPT", "0")
        .output()
        .await
        .map_err(|err| SplitFlowError::Worktree(format!("failed to run git diff: {err}")))?;

    if !diff_out.status.success() {
        let stderr = String::from_utf8_lossy(&diff_out.stderr);
        return Err(SplitFlowError::Worktree(format!(
            "git diff --no-renames failed: {}",
            stderr.trim()
        )));
    }
    collect_nul_paths(&diff_out.stdout, &mut touched)?;

    // 2. Per-commit log across pre_head..post_head with --no-renames (catches modify-then-revert commits)
    let range = format!("{pre_head}..{post_head}");
    let log_out = Command::new("git")
        .arg("-C")
        .arg(worktree)
        .args([
            "log",
            "--no-renames",
            "--name-only",
            "--pretty=format:",
            "-z",
            &range,
        ])
        .env("GIT_TERMINAL_PROMPT", "0")
        .output()
        .await
        .map_err(|err| SplitFlowError::Worktree(format!("failed to run git log: {err}")))?;

    if !log_out.status.success() {
        let stderr = String::from_utf8_lossy(&log_out.stderr);
        return Err(SplitFlowError::Worktree(format!(
            "git log --no-renames failed: {}",
            stderr.trim()
        )));
    }
    collect_nul_paths(&log_out.stdout, &mut touched)?;

    Ok(touched)
}

fn collect_nul_paths(bytes: &[u8], out: &mut BTreeSet<String>) -> SplitFlowResult<()> {
    for raw in bytes.split(|&b| b == 0) {
        let s = std::str::from_utf8(raw)
            .map_err(|err| SplitFlowError::Worktree(format!("non-UTF-8 path in git output: {err}")))?;
        let trimmed = s.trim_matches(['\r', '\n']);
        if !trimmed.is_empty() {
            out.insert(trimmed.to_string());
        }
    }
    Ok(())
}

async fn scan_worktree_status(canonical_worktree: &Path) -> SplitFlowResult<StatusScan> {
    let status_out = Command::new("git")
        .arg("-C")
        .arg(canonical_worktree)
        .args([
            "status",
            "--porcelain=v1",
            "-z",
            "-uall",
            "--ignored=matching",
        ])
        .env("GIT_TERMINAL_PROMPT", "0")
        .output()
        .await
        .map_err(|err| SplitFlowError::Worktree(format!("failed to run git status: {err}")))?;

    if !status_out.status.success() {
        let stderr = String::from_utf8_lossy(&status_out.stderr);
        return Err(SplitFlowError::Worktree(format!(
            "git status --porcelain=v1 failed: {}",
            stderr.trim()
        )));
    }

    let index_oids = collect_index_stage_oids(canonical_worktree).await?;

    let records: Vec<&[u8]> = status_out
        .stdout
        .split(|&b| b == 0)
        .filter(|slice| !slice.is_empty())
        .collect();

    let mut paths: BTreeSet<String> = BTreeSet::new();
    let mut symlink_exempt_violations = Vec::new();
    let mut ignored_cap_exceeded = false;

    let mut i = 0usize;
    while i < records.len() {
        let rec = records[i];
        i += 1;
        if rec.len() < 4 || rec[2] != b' ' {
            return Err(SplitFlowError::Worktree(
                "malformed git status --porcelain=v1 -z record".into(),
            ));
        }

        let x = rec[0];
        let y = rec[1];
        let path_str = std::str::from_utf8(&rec[3..])
            .map_err(|err| SplitFlowError::Worktree(format!("non-UTF-8 git status path: {err}")))?;

        if x == b'!' && y == b'!' {
            let trimmed = path_str.trim_end_matches('/');
            if is_exempt_build_dir_path(trimmed) {
                let full = canonical_worktree.join(trimmed);
                if let Ok(meta) = std::fs::symlink_metadata(&full) {
                    if meta.file_type().is_symlink() {
                        symlink_exempt_violations.push(trimmed.to_string());
                        paths.insert(trimmed.to_string());
                    }
                }
                continue;
            }

            if path_str.ends_with('/') {
                let mut count = 0usize;
                expand_ignored_dir(
                    canonical_worktree,
                    Path::new(trimmed),
                    &mut paths,
                    &mut count,
                    &mut ignored_cap_exceeded,
                )?;
            } else {
                paths.insert(path_str.to_string());
            }
            continue;
        }

        paths.insert(path_str.to_string());

        if matches!(x, b'R' | b'C') || matches!(y, b'R' | b'C') {
            if i < records.len() {
                let orig = std::str::from_utf8(records[i]).map_err(|err| {
                    SplitFlowError::Worktree(format!("non-UTF-8 git status orig path: {err}"))
                })?;
                i += 1;
                if !orig.is_empty() {
                    paths.insert(orig.to_string());
                }
            }
        }
    }

    let mut entries = BTreeMap::new();
    for rel in paths {
        let disk_state = fingerprint_disk_path(&canonical_worktree.join(&rel))?;
        let index_stage_oid = index_oids.get(&rel).cloned();
        entries.insert(
            rel,
            PreEntryFingerprint {
                index_stage_oid,
                disk_state,
            },
        );
    }

    Ok(StatusScan {
        entries,
        symlink_exempt_violations,
        ignored_cap_exceeded,
    })
}

fn is_exempt_build_dir_path(rel_trimmed: &str) -> bool {
    Path::new(rel_trimmed).components().any(|comp| {
        if let Component::Normal(os_str) = comp {
            if let Some(name) = os_str.to_str() {
                return EXEMPT_IGNORED_BUILD_DIRS.contains(&name);
            }
        }
        false
    })
}

fn expand_ignored_dir(
    canonical_worktree: &Path,
    rel_dir: &Path,
    out: &mut BTreeSet<String>,
    count: &mut usize,
    cap_exceeded: &mut bool,
) -> SplitFlowResult<()> {
    if *cap_exceeded {
        return Ok(());
    }
    let abs_dir = canonical_worktree.join(rel_dir);
    let dir_meta = match std::fs::symlink_metadata(&abs_dir) {
        Ok(m) => m,
        Err(_) => return Ok(()),
    };
    if dir_meta.file_type().is_symlink() {
        out.insert(rel_path_to_posix(rel_dir));
        return Ok(());
    }

    let read_dir = std::fs::read_dir(&abs_dir).map_err(|err| {
        SplitFlowError::Worktree(format!(
            "failed to read ignored directory '{}': {err}",
            abs_dir.display()
        ))
    })?;

    for entry_res in read_dir {
        if *count >= MAX_NON_EXEMPT_IGNORED_ENTRIES {
            *cap_exceeded = true;
            return Ok(());
        }
        let entry = entry_res.map_err(|err| {
            SplitFlowError::Worktree(format!("failed to read directory entry: {err}"))
        })?;
        let child_rel = rel_dir.join(entry.file_name());
        let child_abs = entry.path();
        let meta = match std::fs::symlink_metadata(&child_abs) {
            Ok(m) => m,
            Err(_) => continue,
        };
        if meta.file_type().is_symlink() {
            *count += 1;
            out.insert(rel_path_to_posix(&child_rel));
        } else if meta.is_dir() {
            expand_ignored_dir(canonical_worktree, &child_rel, out, count, cap_exceeded)?;
        } else {
            *count += 1;
            out.insert(rel_path_to_posix(&child_rel));
        }
    }

    Ok(())
}

fn rel_path_to_posix(path: &Path) -> String {
    let parts: Vec<String> = path
        .components()
        .filter_map(|c| match c {
            Component::Normal(s) => Some(s.to_string_lossy().into_owned()),
            _ => None,
        })
        .collect();
    parts.join("/")
}

async fn collect_index_stage_oids(worktree: &Path) -> SplitFlowResult<BTreeMap<String, String>> {
    let output = Command::new("git")
        .arg("-C")
        .arg(worktree)
        .args(["ls-files", "--stage", "-z"])
        .env("GIT_TERMINAL_PROMPT", "0")
        .output()
        .await
        .map_err(|err| SplitFlowError::Worktree(format!("failed to run git ls-files: {err}")))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(SplitFlowError::Worktree(format!(
            "git ls-files --stage failed: {}",
            stderr.trim()
        )));
    }

    let mut map: BTreeMap<String, String> = BTreeMap::new();
    for raw in output.stdout.split(|&b| b == 0).filter(|s| !s.is_empty()) {
        let line = std::str::from_utf8(raw)
            .map_err(|err| SplitFlowError::Worktree(format!("non-UTF-8 ls-files entry: {err}")))?;
        if let Some((meta, path)) = line.split_once('\t') {
            let entry = map.entry(path.to_string()).or_default();
            if !entry.is_empty() {
                entry.push(',');
            }
            entry.push_str(meta);
        }
    }

    Ok(map)
}

fn fingerprint_disk_path(abs_path: &Path) -> SplitFlowResult<DiskFingerprint> {
    let meta = match std::fs::symlink_metadata(abs_path) {
        Ok(m) => m,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return Ok(DiskFingerprint::Missing);
        }
        Err(err) => {
            return Err(SplitFlowError::Worktree(format!(
                "failed to stat '{}': {err}",
                abs_path.display()
            )));
        }
    };

    if meta.file_type().is_symlink() {
        let target = std::fs::read_link(abs_path).map_err(|err| {
            SplitFlowError::Worktree(format!(
                "failed to readlink '{}': {err}",
                abs_path.display()
            ))
        })?;
        return Ok(DiskFingerprint::Symlink(target));
    }

    if meta.is_file() {
        let mut file = File::open(abs_path).map_err(|err| {
            SplitFlowError::Worktree(format!(
                "failed to open '{}' for hashing: {err}",
                abs_path.display()
            ))
        })?;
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
