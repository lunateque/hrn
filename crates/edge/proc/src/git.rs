//! Shared non-interactive `git` subprocess runners (async and sync) with pager/prompt
//! suppression (`GIT_TERMINAL_PROMPT=0`, `GIT_PAGER=cat`) and zero shell interpolation.

use crate::{RunSpec, run_streaming};
use hrn_kernel::{CancelFlag, HrnError, Result};
use std::collections::BTreeMap;
use std::io::Write as _;
use std::path::Path;
use std::process::{Command as StdCommand, Output, Stdio};
use std::time::Duration;
use tokio::io::AsyncWriteExt as _;
use tokio::process::Command as TokioCommand;

/// Default wall-clock timeout for async worktree/git operations.
pub const DEFAULT_GIT_TIMEOUT: Duration = Duration::from_mins(1);
/// Default output retention cap for text git commands (256 KiB).
pub const DEFAULT_MAX_GIT_OUTPUT: usize = 256 * 1024;
/// Windows `CREATE_NO_WINDOW` flag to prevent console window flashes.
#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// Run `git` asynchronously in `cwd` with default timeout and output cap, returning stdout.
pub async fn run_git(cwd: &Path, args: &[String]) -> Result<String> {
    run_git_env(cwd, args, &BTreeMap::new(), DEFAULT_MAX_GIT_OUTPUT).await
}

/// Run `git` asynchronously in `cwd` with extra environment variables and an explicit output cap.
pub async fn run_git_env(
    cwd: &Path,
    args: &[String],
    extra_env: &BTreeMap<String, String>,
    max_output_bytes: usize,
) -> Result<String> {
    let mut env = BTreeMap::new();
    env.insert("GIT_TERMINAL_PROMPT".to_owned(), "0".to_owned());
    env.insert("GIT_PAGER".to_owned(), "cat".to_owned());
    env.extend(extra_env.iter().map(|(k, v)| (k.clone(), v.clone())));
    let spec = RunSpec {
        program: "git".to_owned(),
        args: args.to_vec(),
        cwd: cwd.to_path_buf(),
        env,
        timeout: DEFAULT_GIT_TIMEOUT,
        max_output_bytes,
    };
    let out = run_streaming(&spec, &CancelFlag::new(), |_| {}).await?;
    if out.timed_out {
        return Err(HrnError::Tool("git command timed out".to_owned()));
    }
    if out.exit_code != Some(0) {
        let err = out.stderr.trim();
        let detail = if err.is_empty() {
            out.stdout.trim()
        } else {
            err
        };
        return Err(HrnError::Tool(format!(
            "git {} failed (exit {:?}): {detail}",
            args.join(" "),
            out.exit_code
        )));
    }
    if out.truncated {
        return Err(HrnError::Tool(format!(
            "git {} output exceeded {} bytes cap",
            args.join(" "),
            max_output_bytes
        )));
    }
    Ok(out.stdout)
}

/// Run `git -C <cwd> <args>` asynchronously and return raw stdout bytes (suitable for binary
/// diffs or NUL-delimited `-z` output).
pub async fn git_output_bytes(cwd: &Path, args: &[&str]) -> Result<Vec<u8>> {
    let mut cmd = TokioCommand::new("git");
    cmd.arg("-C")
        .arg(cwd)
        .args(args)
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_PAGER", "cat")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    #[cfg(windows)]
    cmd.creation_flags(CREATE_NO_WINDOW);
    let out = cmd
        .output()
        .await
        .map_err(|e| HrnError::Io(format!("run `git {}`: {e}", args.join(" "))))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_owned();
        return Err(HrnError::Io(format!(
            "`git {}` failed: {stderr}",
            args.join(" ")
        )));
    }
    Ok(out.stdout)
}

/// Run `git -C <cwd> <args>` asynchronously and return lossy UTF-8 stdout.
pub async fn git_output_text(cwd: &Path, args: &[&str]) -> Result<String> {
    let bytes = git_output_bytes(cwd, args).await?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

/// Run `git -C <cwd> <args>` asynchronously while piping `stdin_bytes` to its standard input,
/// returning the raw [`Output`] so callers can inspect exit status and stderr directly.
pub async fn git_run_with_stdin(cwd: &Path, args: &[&str], stdin_bytes: &[u8]) -> Result<Output> {
    let label = args.first().copied().unwrap_or("");
    let mut cmd = TokioCommand::new("git");
    cmd.arg("-C")
        .arg(cwd)
        .args(args)
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_PAGER", "cat")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    #[cfg(windows)]
    cmd.creation_flags(CREATE_NO_WINDOW);
    let mut child = cmd
        .spawn()
        .map_err(|e| HrnError::Io(format!("spawn `git {label}`: {e}")))?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin
            .write_all(stdin_bytes)
            .await
            .map_err(|e| HrnError::Io(format!("write stdin to `git {label}`: {e}")))?;
    }
    child
        .wait_with_output()
        .await
        .map_err(|e| HrnError::Io(format!("wait `git {label}`: {e}")))
}

/// Synchronously run `git` in `cwd` with null stdin, returning raw [`Output`].
pub fn git_output_sync(cwd: &Path, args: &[&str]) -> std::io::Result<Output> {
    let mut cmd = StdCommand::new("git");
    cmd.current_dir(cwd)
        .args(args)
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_PAGER", "cat")
        .stdin(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt as _;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    cmd.output()
}

/// Synchronously run `git` in `cwd`, piping `stdin_bytes` to stdin and returning raw [`Output`].
pub fn git_stdin_sync(cwd: &Path, args: &[&str], stdin_bytes: &[u8]) -> std::io::Result<Output> {
    let mut cmd = StdCommand::new("git");
    cmd.current_dir(cwd)
        .args(args)
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_PAGER", "cat")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt as _;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    let mut child = cmd.spawn()?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin.write_all(stdin_bytes)?;
    }
    child.wait_with_output()
}

/// Synchronously run `git` in `cwd` discarding output and return whether it exited with status `0`.
pub fn git_status_ok_sync(cwd: &Path, args: &[&str]) -> bool {
    let mut cmd = StdCommand::new("git");
    cmd.current_dir(cwd)
        .args(args)
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_PAGER", "cat")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt as _;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    cmd.status().is_ok_and(|s| s.success())
}
