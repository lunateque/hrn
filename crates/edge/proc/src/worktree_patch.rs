//! Git patch capture (tracked + untracked via a temporary `GIT_INDEX_FILE`), branch commits,
//! and atomic patch application (`git apply --check` then `git apply`) for isolated worktrees.

use super::changed_files;
use crate::TempFileGuard;
use crate::git::{DEFAULT_MAX_GIT_OUTPUT, run_git, run_git_env};
use hrn_kernel::Result;
use std::collections::BTreeMap;
use std::path::Path;

const MAX_PATCH_OUTPUT: usize = 4 * 1024 * 1024;

/// Capture all tracked modifications, deletions, renames, and untracked files in `worktree_path`
/// as one `git apply`-compatible unified diff without mutating the worktree's real index.
pub async fn capture_patch(worktree_path: &Path) -> Result<String> {
    if changed_files(worktree_path).await?.is_empty() {
        return Ok(String::new());
    }
    let tmp_index = TempFileGuard::unique("hrn-wt", "index");
    let mut env = BTreeMap::new();
    env.insert(
        "GIT_INDEX_FILE".to_owned(),
        tmp_index.path().to_string_lossy().into_owned(),
    );
    run_git_env(
        worktree_path,
        &["read-tree".to_owned(), "HEAD".to_owned()],
        &env,
        DEFAULT_MAX_GIT_OUTPUT,
    )
    .await?;
    run_git_env(
        worktree_path,
        &["add".to_owned(), "-A".to_owned()],
        &env,
        DEFAULT_MAX_GIT_OUTPUT,
    )
    .await?;
    run_git_env(
        worktree_path,
        &[
            "diff".to_owned(),
            "--cached".to_owned(),
            "--binary".to_owned(),
            "HEAD".to_owned(),
        ],
        &env,
        MAX_PATCH_OUTPUT,
    )
    .await
}

/// Stage all tracked and untracked changes in `worktree_path` and create a commit on its checked-out
/// branch, returning the resulting commit SHA. If the worktree is clean, returns current `HEAD`.
pub async fn commit_worktree_branch(worktree_path: &Path, message: &str) -> Result<String> {
    run_git(worktree_path, &["add".to_owned(), "-A".to_owned()]).await?;
    if changed_files(worktree_path).await?.is_empty() {
        let head = run_git(worktree_path, &["rev-parse".to_owned(), "HEAD".to_owned()]).await?;
        return Ok(head.trim().to_owned());
    }
    let mut args = Vec::new();
    if run_git(
        worktree_path,
        &[
            "config".to_owned(),
            "--get".to_owned(),
            "user.name".to_owned(),
        ],
    )
    .await
    .map_or(true, |s| s.trim().is_empty())
    {
        args.push("-c".to_owned());
        args.push("user.name=hrn".to_owned());
    }
    if run_git(
        worktree_path,
        &[
            "config".to_owned(),
            "--get".to_owned(),
            "user.email".to_owned(),
        ],
    )
    .await
    .map_or(true, |s| s.trim().is_empty())
    {
        args.push("-c".to_owned());
        args.push("user.email=hrn@local".to_owned());
    }
    args.push("commit".to_owned());
    args.push("-m".to_owned());
    args.push(message.to_owned());
    run_git(worktree_path, &args).await?;
    let sha = run_git(worktree_path, &["rev-parse".to_owned(), "HEAD".to_owned()]).await?;
    Ok(sha.trim().to_owned())
}

/// Atomically verify (`git apply --check`) and apply unified diff `patch` to `repo_cwd`.
/// Leaves the working tree untouched if `--check` fails.
pub async fn apply_patch(repo_cwd: &Path, patch: &str) -> Result<()> {
    if patch.trim().is_empty() {
        return Ok(());
    }
    let tmp_patch = TempFileGuard::unique("hrn-wt", "patch");
    std::fs::write(tmp_patch.path(), patch)?;
    let patch_arg = tmp_patch.path().to_string_lossy().into_owned();
    run_git(
        repo_cwd,
        &["apply".to_owned(), "--check".to_owned(), patch_arg.clone()],
    )
    .await?;
    run_git(repo_cwd, &["apply".to_owned(), patch_arg]).await?;
    Ok(())
}
