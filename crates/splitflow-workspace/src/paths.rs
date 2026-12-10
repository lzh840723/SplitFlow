use std::ffi::OsString;
use std::io::ErrorKind;
use std::path::{Component, Path, PathBuf};

use splitflow_core::{SplitFlowError, SplitFlowResult};

use crate::config::ValidatedWorkspaceConfig;

/// Canonicalized repository location paired with its owning allowlist root.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedRepo {
    pub canonical_root: PathBuf,
    pub canonical_repo: PathBuf,
}

/// Validate a single-segment repository directory name (`DD-1`).
pub fn validate_repo_name(repo_name: &str) -> SplitFlowResult<()> {
    if repo_name.is_empty() || repo_name != repo_name.trim() {
        return Err(SplitFlowError::ContractViolation(
            "repo_name must be non-empty and have no leading/trailing whitespace".into(),
        ));
    }
    if repo_name.contains('/') || repo_name.contains('\\') || repo_name.contains('\0') {
        return Err(SplitFlowError::ContractViolation(format!(
            "repo_name '{repo_name}' contains disallowed path separator or NUL byte"
        )));
    }

    let mut comps = Path::new(repo_name).components();
    match (comps.next(), comps.next()) {
        (Some(Component::Normal(_)), None) => Ok(()),
        _ => Err(SplitFlowError::ContractViolation(format!(
            "repo_name '{repo_name}' must be a single normal directory name"
        ))),
    }
}

/// Resolve `repo_name` strictly within `SPLITFLOW_REPO_ROOTS` with symlink escape rejection (`DD-1`).
pub fn resolve_allowlisted_repo_path(
    config: &ValidatedWorkspaceConfig,
    repo_name: &str,
) -> SplitFlowResult<ResolvedRepo> {
    validate_repo_name(repo_name)?;

    let mut matches: Vec<ResolvedRepo> = Vec::new();
    for canonical_root in config.canonical_repo_roots() {
        let candidate = canonical_root.join(repo_name);
        match std::fs::symlink_metadata(&candidate) {
            Err(e) if e.kind() == ErrorKind::NotFound => continue,
            Err(e) => {
                return Err(SplitFlowError::ContractViolation(format!(
                    "failed to inspect candidate repository '{}': {e}",
                    candidate.display()
                )));
            }
            Ok(_) => {
                let canonical_repo = std::fs::canonicalize(&candidate).map_err(|e| {
                    SplitFlowError::ContractViolation(format!(
                        "repository candidate '{}' failed canonicalization (broken symlink or inaccessible): {e}",
                        candidate.display()
                    ))
                })?;

                // Symlink Escape Gate: immediately fail closed without falling back to later roots.
                if !canonical_repo.starts_with(canonical_root) || canonical_repo == *canonical_root
                {
                    return Err(SplitFlowError::ContractViolation(format!(
                        "repository '{}' escapes allowlist root '{}'",
                        repo_name,
                        canonical_root.display()
                    )));
                }

                matches.push(ResolvedRepo {
                    canonical_root: canonical_root.clone(),
                    canonical_repo,
                });
            }
        }
    }

    if matches.is_empty() {
        return Err(SplitFlowError::Worktree(format!(
            "repository '{repo_name}' not found in SPLITFLOW_REPO_ROOTS"
        )));
    }
    if matches.len() > 1 {
        return Err(SplitFlowError::Worktree(format!(
            "ambiguous repository '{repo_name}' found in multiple SPLITFLOW_REPO_ROOTS"
        )));
    }

    Ok(matches.remove(0))
}

/// Lexically normalize an absolute path without following symlinks, splitting into `(parent, leaf)`.
fn lexical_normalize_parent_and_leaf(path: &Path) -> SplitFlowResult<(PathBuf, OsString)> {
    let mut normalized = PathBuf::new();
    let mut normal_depth: usize = 0;

    for comp in path.components() {
        match comp {
            Component::Prefix(prefix) => normalized.push(prefix.as_os_str()),
            Component::RootDir => normalized.push(comp.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                if normal_depth == 0 || !normalized.pop() {
                    return Err(SplitFlowError::ContractViolation(format!(
                        "derived worktree path '{}' traverses above filesystem root",
                        path.display()
                    )));
                }
                normal_depth -= 1;
            }
            Component::Normal(seg) => {
                normalized.push(seg);
                normal_depth += 1;
            }
        }
    }

    let leaf = normalized.file_name().map(OsString::from).ok_or_else(|| {
        SplitFlowError::ContractViolation(format!(
            "derived worktree path '{}' has no leaf directory name",
            normalized.display()
        ))
    })?;
    let parent = normalized.parent().map(Path::to_path_buf).ok_or_else(|| {
        SplitFlowError::ContractViolation(format!(
            "derived worktree path '{}' has no parent directory",
            normalized.display()
        ))
    })?;

    Ok((parent, leaf))
}

/// Resolve and validate the sibling worktree path for `(repo_name, issue_number)` (`DD-1`).
pub fn resolve_issue_worktree_path(
    resolved: &ResolvedRepo,
    repo_name: &str,
    issue_number: u64,
    worktree_prefix: &str,
) -> SplitFlowResult<PathBuf> {
    if issue_number == 0 {
        return Err(SplitFlowError::ContractViolation(
            "issue_number must be >= 1".into(),
        ));
    }

    let rendered = worktree_prefix
        .replace("{repo}", repo_name)
        .replace("{issue}", &issue_number.to_string());

    if rendered.contains('\0') {
        return Err(SplitFlowError::ContractViolation(
            "rendered worktree path contains NUL byte".into(),
        ));
    }

    let joined = resolved.canonical_repo.join(&rendered);
    let (lexical_parent, leaf_name) = lexical_normalize_parent_and_leaf(&joined)?;

    let canonical_parent = std::fs::canonicalize(&lexical_parent).map_err(|e| {
        SplitFlowError::ContractViolation(format!(
            "worktree parent directory '{}' does not exist or cannot be canonicalized: {e}",
            lexical_parent.display()
        ))
    })?;

    if !canonical_parent.starts_with(&resolved.canonical_root) {
        return Err(SplitFlowError::ContractViolation(format!(
            "worktree parent '{}' escapes allowlist root '{}'",
            canonical_parent.display(),
            resolved.canonical_root.display()
        )));
    }

    let target_path = canonical_parent.join(leaf_name);

    if target_path == resolved.canonical_repo
        || target_path.starts_with(&resolved.canonical_repo)
        || resolved.canonical_repo.starts_with(&target_path)
    {
        return Err(SplitFlowError::ContractViolation(format!(
            "worktree path '{}' overlaps primary repository '{}'",
            target_path.display(),
            resolved.canonical_repo.display()
        )));
    }

    match std::fs::symlink_metadata(&target_path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                return Err(SplitFlowError::ContractViolation(format!(
                    "worktree target '{}' is a symlink (refusing pre-planted symlink)",
                    target_path.display()
                )));
            }
            let canonical_target = std::fs::canonicalize(&target_path).map_err(|e| {
                SplitFlowError::ContractViolation(format!(
                    "failed to canonicalize existing worktree target '{}': {e}",
                    target_path.display()
                ))
            })?;
            if canonical_target != target_path {
                return Err(SplitFlowError::ContractViolation(format!(
                    "existing worktree target '{}' resolves to unexpected canonical path '{}'",
                    target_path.display(),
                    canonical_target.display()
                )));
            }
        }
        Err(e) if e.kind() == ErrorKind::NotFound => {}
        Err(e) => {
            return Err(SplitFlowError::ContractViolation(format!(
                "failed to inspect worktree target '{}': {e}",
                target_path.display()
            )));
        }
    }

    Ok(target_path)
}

/// Verify an optional lockfile in a worktree exists as an in-bounds regular file (`DD-3`).
pub fn verify_safe_worktree_file(worktree: &Path, filename: &str) -> SplitFlowResult<bool> {
    let candidate = worktree.join(filename);
    match std::fs::symlink_metadata(&candidate) {
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(false),
        Err(e) => Err(SplitFlowError::ContractViolation(format!(
            "failed to inspect worktree file '{}': {e}",
            candidate.display()
        ))),
        Ok(_) => {
            let canonical = std::fs::canonicalize(&candidate).map_err(|e| {
                SplitFlowError::ContractViolation(format!(
                    "worktree file '{}' failed canonicalization: {e}",
                    candidate.display()
                ))
            })?;
            if !canonical.starts_with(worktree) || canonical == worktree {
                return Err(SplitFlowError::ContractViolation(format!(
                    "worktree file '{}' escapes worktree boundary '{}'",
                    filename,
                    worktree.display()
                )));
            }
            let meta = std::fs::metadata(&canonical).map_err(|e| {
                SplitFlowError::ContractViolation(format!(
                    "failed to stat worktree file '{}': {e}",
                    canonical.display()
                ))
            })?;
            if !meta.is_file() {
                return Err(SplitFlowError::ContractViolation(format!(
                    "worktree file '{}' is not a regular file",
                    filename
                )));
            }
            Ok(true)
        }
    }
}

/// Validate and canonicalize `log_relpath` inside `target_dir`, excluding `.git` metadata
/// and symlink escapes (`DD-4`).
pub fn validate_and_resolve_log_path(
    target_dir: &Path,
    raw_rel: &str,
    canonical_git_dir: &Path,
    canonical_git_common_dir: &Path,
) -> SplitFlowResult<PathBuf> {
    if raw_rel.is_empty() || raw_rel.contains('\0') || raw_rel.contains('\\') {
        return Err(SplitFlowError::ContractViolation(
            "log_relpath must be non-empty and free of NUL or backslash characters".into(),
        ));
    }

    let rel_path = Path::new(raw_rel);
    if rel_path.is_absolute() {
        return Err(SplitFlowError::ContractViolation(format!(
            "log_relpath '{raw_rel}' must be relative to the worktree"
        )));
    }

    let mut has_normal = false;
    for comp in rel_path.components() {
        match comp {
            Component::Normal(seg) => {
                has_normal = true;
                if seg.to_string_lossy().eq_ignore_ascii_case(".git") {
                    return Err(SplitFlowError::ContractViolation(format!(
                        "log_relpath '{raw_rel}' references forbidden '.git' metadata path"
                    )));
                }
            }
            _ => {
                return Err(SplitFlowError::ContractViolation(format!(
                    "log_relpath '{raw_rel}' contains disallowed traversal component"
                )));
            }
        }
    }
    if !has_normal {
        return Err(SplitFlowError::ContractViolation(
            "log_relpath must contain at least one path segment".into(),
        ));
    }

    let candidate = target_dir.join(rel_path);
    let canonical_log = match std::fs::canonicalize(&candidate) {
        Ok(path) => path,
        Err(e) if e.kind() == ErrorKind::NotFound => {
            // Distinguish broken symlink from genuinely absent file.
            if let Ok(meta) = std::fs::symlink_metadata(&candidate) {
                if meta.file_type().is_symlink() {
                    return Err(SplitFlowError::ContractViolation(format!(
                        "log_relpath '{raw_rel}' is a broken symlink"
                    )));
                }
            }
            return Err(SplitFlowError::Worktree(format!(
                "log file '{raw_rel}' does not exist in '{}'",
                target_dir.display()
            )));
        }
        Err(e) => {
            return Err(SplitFlowError::ContractViolation(format!(
                "log_relpath '{raw_rel}' failed canonicalization: {e}"
            )));
        }
    };

    if !canonical_log.starts_with(target_dir) || canonical_log == target_dir {
        return Err(SplitFlowError::ContractViolation(format!(
            "log_relpath '{raw_rel}' escapes worktree boundary '{}'",
            target_dir.display()
        )));
    }

    let resolved_rel = canonical_log.strip_prefix(target_dir).map_err(|_| {
        SplitFlowError::ContractViolation(format!(
            "log_relpath '{raw_rel}' is not contained in '{}'",
            target_dir.display()
        ))
    })?;
    for comp in resolved_rel.components() {
        if let Component::Normal(seg) = comp {
            if seg.to_string_lossy().eq_ignore_ascii_case(".git") {
                return Err(SplitFlowError::ContractViolation(format!(
                    "log_relpath '{raw_rel}' resolves inside forbidden '.git' metadata directory"
                )));
            }
        }
    }

    if canonical_log.starts_with(canonical_git_dir)
        || canonical_log.starts_with(canonical_git_common_dir)
    {
        return Err(SplitFlowError::ContractViolation(format!(
            "log_relpath '{raw_rel}' resolves inside Git metadata directory"
        )));
    }

    let meta = std::fs::metadata(&canonical_log).map_err(|e| {
        SplitFlowError::ContractViolation(format!(
            "failed to stat resolved log path '{}': {e}",
            canonical_log.display()
        ))
    })?;
    if !meta.is_file() {
        return Err(SplitFlowError::ContractViolation(format!(
            "log_relpath '{raw_rel}' does not resolve to a regular file"
        )));
    }

    Ok(canonical_log)
}
