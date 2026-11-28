//! Git worktree lifecycle (`<repo>/.harness/wt/<slug>`), patch capture/apply, branch commit,
//! branch/slug sanitization, and post-run diff-scope verification.
//!
//! Enforces Windows safety defaults: refuses `OneDrive`-synced directories and passes
//! `-c core.longpaths=true` when adding worktrees.

#[path = "worktree_patch.rs"]
mod patch;

use crate::git::run_git;
use hrn_kernel::{HrnError, Result, path_matches_pattern};
use std::path::{Path, PathBuf};

pub use patch::{apply_patch, capture_patch, commit_worktree_branch};

/// Metadata for one git worktree returned by `git worktree list --porcelain`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WorktreeInfo {
    /// Absolute worktree directory path.
    pub path: PathBuf,
    /// Checked-out branch name (stripped of `refs/heads/`), if attached.
    pub branch: Option<String>,
    /// Current `HEAD` commit hash, if available.
    pub head: Option<String>,
    /// Whether this entry is the bare repository root.
    pub bare: bool,
}

/// Returns `true` if `path` appears to live inside a `OneDrive`-synced directory.
///
/// Git worktrees inside `OneDrive` corrupt `.git` lockfiles and trigger sync storms.
pub fn is_onedrive_path(path: &Path) -> bool {
    let norm = path
        .to_string_lossy()
        .replace('\\', "/")
        .to_ascii_lowercase();
    if norm.split('/').any(|seg| seg.contains("onedrive")) {
        return true;
    }
    for key in ["OneDrive", "OneDriveCommercial", "OneDriveConsumer"] {
        if let Ok(val) = std::env::var(key)
            && !val.trim().is_empty()
        {
            let env_norm = val.replace('\\', "/").to_ascii_lowercase();
            let env_trimmed = env_norm.trim_end_matches('/');
            if !env_trimmed.is_empty()
                && (norm == env_trimmed || norm.starts_with(&format!("{env_trimmed}/")))
            {
                return true;
            }
        }
    }
    false
}

/// Create a new git worktree at `<repo_root>/.harness/wt/<slug>` on branch `agent/<slug>`.
pub async fn add_worktree(
    repo_cwd: &Path,
    slug: &str,
    base_ref: Option<&str>,
) -> Result<WorktreeInfo> {
    let branch = format!("agent/{slug}");
    add_worktree_on_branch(repo_cwd, slug, &branch, base_ref).await
}

/// Create a new git worktree at `<repo_root>/.harness/wt/<slug>` checked out on `branch_name`
/// (e.g. `hrn/task/<id>`) starting from optional `base_ref` (such as `Some("HEAD")`).
pub async fn add_worktree_on_branch(
    repo_cwd: &Path,
    slug: &str,
    branch_name: &str,
    base_ref: Option<&str>,
) -> Result<WorktreeInfo> {
    validate_slug(slug)?;
    validate_branch_name(branch_name)?;
    let root = repo_root(repo_cwd).await?;
    if is_onedrive_path(&root) {
        return Err(HrnError::Config(format!(
            "refusing to create git worktree inside OneDrive directory `{}` (move the repository outside OneDrive)",
            root.display()
        )));
    }
    let wt_dir = root.join(".harness").join("wt").join(slug);
    if wt_dir.exists() {
        return Err(HrnError::Config(format!(
            "worktree directory already exists: {}",
            wt_dir.display()
        )));
    }
    if let Some(parent) = wt_dir.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut args = vec![
        "-c".to_owned(),
        "core.longpaths=true".to_owned(),
        "worktree".to_owned(),
        "add".to_owned(),
        "-b".to_owned(),
        branch_name.to_owned(),
        wt_dir.to_string_lossy().into_owned(),
    ];
    if let Some(base) = base_ref.map(str::trim).filter(|s| !s.is_empty()) {
        args.push(base.to_owned());
    }
    run_git(&root, &args).await?;
    let head = run_git(&wt_dir, &["rev-parse".to_owned(), "HEAD".to_owned()])
        .await
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty());
    Ok(WorktreeInfo {
        path: wt_dir,
        branch: Some(branch_name.to_owned()),
        head,
        bare: false,
    })
}

/// List all worktrees of the git repository containing `repo_cwd`.
pub async fn list_worktrees(repo_cwd: &Path) -> Result<Vec<WorktreeInfo>> {
    let root = repo_root(repo_cwd).await?;
    let out = run_git(
        &root,
        &[
            "worktree".to_owned(),
            "list".to_owned(),
            "--porcelain".to_owned(),
        ],
    )
    .await?;
    Ok(parse_worktree_porcelain(&out))
}

/// Remove a worktree by `<slug>` (under `<repo_root>/.harness/wt/<slug>`) or explicit path.
pub async fn remove_worktree(repo_cwd: &Path, slug_or_path: &str, force: bool) -> Result<()> {
    let root = repo_root(repo_cwd).await?;
    let candidate = PathBuf::from(slug_or_path);
    let target = if candidate.is_absolute() || slug_or_path.contains(['/', '\\']) {
        candidate
    } else {
        validate_slug(slug_or_path)?;
        root.join(".harness").join("wt").join(slug_or_path)
    };
    let mut args = vec!["worktree".to_owned(), "remove".to_owned()];
    if force {
        args.push("--force".to_owned());
    }
    args.push(target.to_string_lossy().into_owned());
    run_git(&root, &args).await?;
    Ok(())
}

/// Return slash-normalized relative paths modified, added, or untracked in `worktree_path`.
pub async fn changed_files(worktree_path: &Path) -> Result<Vec<String>> {
    let out = run_git(
        worktree_path,
        &[
            "status".to_owned(),
            "--porcelain".to_owned(),
            "-uall".to_owned(),
        ],
    )
    .await?;
    Ok(parse_status_porcelain(&out))
}

/// Verify every changed file in `worktree_path` against `allowed_paths` and `denied_paths`.
///
/// Returns the list of violating relative paths (empty means all changes are within scope).
pub async fn check_diff_scope(
    worktree_path: &Path,
    allowed_paths: &[String],
    denied_paths: &[String],
) -> Result<Vec<String>> {
    let files = changed_files(worktree_path).await?;
    let mut violations = Vec::new();
    for file in files {
        let denied = denied_paths.iter().any(|p| path_matches_pattern(&file, p));
        let allowed = allowed_paths.is_empty()
            || allowed_paths.iter().any(|p| path_matches_pattern(&file, p));
        if denied || !allowed {
            violations.push(file);
        }
    }
    Ok(violations)
}

/// Validate a worktree directory slug (safe single path segment without leading `-` or `..`).
pub fn validate_slug(slug: &str) -> Result<()> {
    let trimmed = slug.trim();
    if trimmed.is_empty()
        || trimmed.starts_with('-')
        || trimmed.contains("..")
        || !trimmed
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
    {
        return Err(HrnError::Config(format!(
            "invalid worktree slug `{slug}` (use ASCII letters, digits, `-`, `_`, `.`)"
        )));
    }
    Ok(())
}

/// Validate a git branch name for safe worktree creation (blocks flag injection, `..`, `//`, NUL).
pub fn validate_branch_name(branch: &str) -> Result<()> {
    let trimmed = branch.trim();
    if trimmed.is_empty()
        || trimmed.starts_with('-')
        || trimmed.starts_with('/')
        || trimmed.ends_with('/')
        || trimmed.ends_with('.')
        || trimmed.contains("..")
        || trimmed.contains("//")
        || trimmed.contains('\0')
        || !trimmed
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '/'))
    {
        return Err(HrnError::Config(format!(
            "invalid git branch name `{branch}`: use ASCII letters, digits, `.`, `_`, `-`, `/` without leading `-` or `..`"
        )));
    }
    Ok(())
}

/// Sanitize an arbitrary identifier into a valid worktree slug, falling back to `fallback` if
/// nothing usable remains.
pub fn sanitize_worktree_slug(raw: &str, fallback: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        if ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.') {
            out.push(ch);
        } else {
            out.push('-');
        }
    }
    let mut collapsed = out;
    while collapsed.contains("..") {
        collapsed = collapsed.replace("..", "-");
    }
    let trimmed = collapsed.trim_matches(['-', '.']);
    if trimmed.is_empty() {
        fallback.to_owned()
    } else {
        trimmed.to_owned()
    }
}

/// Derive a safe worktree directory slug from a validated git branch name.
pub fn slug_from_branch(branch: &str) -> Result<String> {
    let slug = sanitize_worktree_slug(branch, "");
    if slug.is_empty() {
        return Err(HrnError::Config(format!(
            "cannot derive worktree directory slug from branch `{branch}`"
        )));
    }
    Ok(slug)
}

async fn repo_root(cwd: &Path) -> Result<PathBuf> {
    let out = run_git(cwd, &["rev-parse".to_owned(), "--show-toplevel".to_owned()]).await?;
    let trimmed = out.trim();
    if trimmed.is_empty() {
        return Err(HrnError::Config(format!(
            "`{}` is not inside a git repository",
            cwd.display()
        )));
    }
    Ok(PathBuf::from(trimmed))
}

fn parse_worktree_porcelain(raw: &str) -> Vec<WorktreeInfo> {
    let mut out = Vec::new();
    let mut current: Option<WorktreeInfo> = None;
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            if let Some(info) = current.take() {
                out.push(info);
            }
            continue;
        }
        if let Some(path) = trimmed.strip_prefix("worktree ") {
            if let Some(info) = current.take() {
                out.push(info);
            }
            current = Some(WorktreeInfo {
                path: PathBuf::from(path.trim()),
                branch: None,
                head: None,
                bare: false,
            });
        } else if let Some(info) = current.as_mut() {
            if let Some(head) = trimmed.strip_prefix("HEAD ") {
                info.head = Some(head.trim().to_owned());
            } else if let Some(branch) = trimmed.strip_prefix("branch ") {
                let clean = branch
                    .trim()
                    .strip_prefix("refs/heads/")
                    .unwrap_or(branch.trim());
                info.branch = Some(clean.to_owned());
            } else if trimmed == "bare" {
                info.bare = true;
            }
        }
    }
    if let Some(info) = current {
        out.push(info);
    }
    out
}

fn parse_status_porcelain(raw: &str) -> Vec<String> {
    let mut out = Vec::new();
    for line in raw.lines() {
        if line.len() < 4 {
            continue;
        }
        let path_part = line.get(3..).unwrap_or("").trim();
        let target = path_part.rsplit(" -> ").next().unwrap_or(path_part);
        let unquoted = target.trim_matches('"').replace('\\', "/");
        if !unquoted.is_empty() {
            out.push(unquoted);
        }
    }
    out
}

#[cfg(test)]
#[path = "worktree_tests.rs"]
mod tests;
