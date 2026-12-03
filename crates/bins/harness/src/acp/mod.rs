//! Direct ACP (Agent Client Protocol) bridge for IDE Agent Panels (Zed) backed by `hrn-mux`.
//!
//! Exposes two modes over JSON-RPC 2.0 NDJSON stdio:
//! - `hrn acp --driver agy` — multi-session supervisor proxying native `agy.exe acp --stdio`.
//! - `hrn acp --driver hrn` — multi-session supervisor backed by isolated `hrn acp-worker`
//!   processes running `hrn`'s native `AgentRuntime` (`NativeLoop`) with Zed Keep/Reject support.

pub(crate) mod daemon_link;
pub(crate) mod hrn_worker;
pub(crate) mod jsonrpc;
pub(crate) mod supervisor;

use crate::cli::{AcpArgs, AcpWorkerArgs};
use hrn_edge_ipc::AgentDriverKind;
use hrn_edge_proc::resolve_on_path;
use hrn_edge_tools::StdWorkspaceFs;
use hrn_kernel::{HrnError, Result, WorkspaceFs};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

/// Environment variable prefixes stripped from every spawned ACP worker to enforce strict L1
/// horizontal isolation and prevent leaking admin/workspace/hook tokens or nested mux state.
const PRESERVED_HRN_ENV_KEYS: &[&str] = &["HRN_CONFIG", "HRN_PROFILE"];

/// Parse `--driver` for `hrn acp` (`agy` or `hrn`).
pub(crate) fn parse_acp_driver(raw: &str) -> Result<AgentDriverKind> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "agy" | "antigravity" => Ok(AgentDriverKind::Agy),
        "hrn" | "harness" => Ok(AgentDriverKind::Hrn),
        other => Err(HrnError::Config(format!(
            "unsupported ACP driver `{other}` (expected `agy` or `hrn`)"
        ))),
    }
}

/// Resolve the worker command `(program, base_args)` for `driver`.
pub(crate) fn resolve_worker_command(
    driver: AgentDriverKind,
    worker_bin_override: Option<&Path>,
    overlays: &[PathBuf],
    profile: Option<&str>,
    model: Option<&str>,
    append_system_prompt: Option<&str>,
) -> Result<(PathBuf, Vec<String>)> {
    if let Some(custom) = worker_bin_override {
        let args = match driver {
            AgentDriverKind::Agy => vec!["acp".to_owned(), "--stdio".to_owned()],
            AgentDriverKind::Hrn => {
                build_hrn_worker_args(overlays, profile, model, append_system_prompt)
            }
            _ => Vec::new(),
        };
        return Ok((custom.to_path_buf(), args));
    }

    match driver {
        AgentDriverKind::Agy => Ok((
            resolve_agy_binary(),
            vec!["acp".to_owned(), "--stdio".to_owned()],
        )),
        AgentDriverKind::Hrn => {
            let hrn_exe = std::env::current_exe().map_err(|e| {
                HrnError::Io(format!("failed to locate current `hrn` executable: {e}"))
            })?;
            Ok((
                hrn_exe,
                build_hrn_worker_args(overlays, profile, model, append_system_prompt),
            ))
        }
        other => Err(HrnError::Config(format!(
            "unsupported ACP driver `{}`",
            other.as_str()
        ))),
    }
}

fn build_hrn_worker_args(
    overlays: &[PathBuf],
    profile: Option<&str>,
    model: Option<&str>,
    append_system_prompt: Option<&str>,
) -> Vec<String> {
    let mut args = Vec::new();
    for overlay in overlays {
        args.push("--config".to_owned());
        args.push(overlay.to_string_lossy().into_owned());
    }
    if let Some(p) = profile.map(str::trim).filter(|s| !s.is_empty()) {
        args.push("--profile".to_owned());
        args.push(p.to_owned());
    }
    args.push("acp-worker".to_owned());
    if let Some(m) = model.map(str::trim).filter(|s| !s.is_empty()) {
        args.push("--model".to_owned());
        args.push(m.to_owned());
    }
    if let Some(prompt) = append_system_prompt
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        args.push("--append-system-prompt".to_owned());
        args.push(prompt.to_owned());
    }
    args
}

/// Resolve `agy` binary on `PATH` or common Windows install locations.
fn resolve_agy_binary() -> PathBuf {
    if let Some(found) = resolve_on_path("agy") {
        return found;
    }
    #[cfg(windows)]
    if let Ok(local) = std::env::var("LOCALAPPDATA") {
        let candidate = PathBuf::from(local).join("agy").join("bin").join("agy.exe");
        if candidate.is_file() {
            return candidate;
        }
    }
    PathBuf::from("agy")
}

/// Build a strictly sanitized environment map for an ACP worker child process.
///
/// Removes EVERY `HRN_*` variable from `parent_env` except [`PRESERVED_HRN_ENV_KEYS`] so daemon
/// admin tokens (`HRN_HUB_ADMIN`, `HRN_MUX_ADMIN_TOKEN`), workspace tokens (`HRN_WS_TOKEN`),
/// parent hook endpoints (`HRN_HOOK_URL`, `HRN_HOOK_TOKEN`), and parent tab tokens can never leak
/// into a worker process, then applies `extra`.
#[must_use]
pub(crate) fn build_sanitized_worker_env<I>(
    parent_env: I,
    extra: &[(&str, String)],
) -> BTreeMap<String, String>
where
    I: IntoIterator<Item = (String, String)>,
{
    let mut env = BTreeMap::new();
    for (k, v) in parent_env {
        let upper = k.to_ascii_uppercase();
        if upper.starts_with("HRN_") && !PRESERVED_HRN_ENV_KEYS.iter().any(|keep| upper == *keep) {
            continue;
        }
        env.insert(k, v);
    }
    for (k, v) in extra {
        env.insert((*k).to_owned(), v.clone());
    }
    env
}

/// Apply [`build_sanitized_worker_env`] to a `tokio::process::Command` by clearing inherited env
/// and repopulating only sanitized variables.
pub(crate) fn apply_sanitized_worker_env(
    cmd: &mut tokio::process::Command,
    extra: &[(&str, String)],
) {
    let sanitized = build_sanitized_worker_env(std::env::vars(), extra);
    cmd.env_clear();
    cmd.envs(sanitized);
}

/// Derive the canonical native transcript path for `driver` + `session_id`, if applicable.
#[must_use]
pub(crate) fn derive_transcript_path(driver: AgentDriverKind, session_id: &str) -> Option<String> {
    let sid = session_id.trim();
    if sid.is_empty() {
        return None;
    }
    match driver {
        AgentDriverKind::Agy => {
            let home = StdWorkspaceFs.home_dir()?;
            let path = home
                .join(".gemini")
                .join("antigravity-cli")
                .join("brain")
                .join(sid)
                .join(".system_generated")
                .join("logs")
                .join("transcript.jsonl");
            Some(path.to_string_lossy().into_owned())
        }
        _ => None,
    }
}

/// Entry point for `hrn acp` (multi-session ACP stdio supervisor bridged to live `hrn daemon`).
pub(crate) async fn run_acp(
    overlays: &[PathBuf],
    profile: Option<String>,
    run_file: PathBuf,
    args: AcpArgs,
) -> Result<ExitCode> {
    let driver = parse_acp_driver(&args.driver)?;
    let run_file = args.run_file.unwrap_or(run_file);
    supervisor::run_supervisor(supervisor::SupervisorConfig {
        driver,
        client: args.client,
        model: args.model,
        run_file,
        overlays: overlays.to_vec(),
        profile,
        worker_bin_override: args.worker_bin,
    })
    .await?;
    Ok(ExitCode::SUCCESS)
}

/// Entry point for hidden `hrn acp-worker` (isolated single-session native `hrn` ACP server).
pub(crate) async fn run_acp_worker(
    overlays: &[PathBuf],
    approval_override: Option<hrn_kernel::PermissionMode>,
    db_path: PathBuf,
    args: AcpWorkerArgs,
) -> Result<ExitCode> {
    hrn_worker::run_worker(overlays, approval_override, db_path, args).await?;
    Ok(ExitCode::SUCCESS)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitized_worker_env_strips_all_privileged_hrn_vars_and_keeps_config_profile() {
        let parent = vec![
            ("PATH".to_owned(), "C:\\Windows\\System32".to_owned()),
            ("HRN_HUB_ADMIN".to_owned(), "1".to_owned()),
            ("HRN_MUX_ADMIN_TOKEN".to_owned(), "supersecret".to_owned()),
            ("HRN_WS_TOKEN".to_owned(), "wssecret".to_owned()),
            (
                "HRN_HOOK_URL".to_owned(),
                "http://127.0.0.1:9999".to_owned(),
            ),
            ("HRN_HOOK_TOKEN".to_owned(), "hooksecret".to_owned()),
            ("HRN_TAB_ID".to_owned(), "tab_0".to_owned()),
            ("HRN_TAB_TOKEN".to_owned(), "tabsecret".to_owned()),
            ("HRN_MUX_URL".to_owned(), "http://127.0.0.1:1234".to_owned()),
            (
                "HRN_CONFIG".to_owned(),
                "C:\\custom\\config.toml".to_owned(),
            ),
            ("HRN_PROFILE".to_owned(), "work".to_owned()),
        ];
        let extra = [
            ("HRN_ROLE", "session".to_owned()),
            ("HRN_TAB_ID", "acp_s1".to_owned()),
            ("HRN_TAB_TOKEN", "local_sec".to_owned()),
            ("HRN_MUX_URL", "http://127.0.0.1:5555".to_owned()),
            ("HRN_MUX_NATIVE_HOOKS", "0".to_owned()),
        ];
        let out = build_sanitized_worker_env(parent, &extra);

        assert!(!out.contains_key("HRN_HUB_ADMIN"));
        assert!(!out.contains_key("HRN_MUX_ADMIN_TOKEN"));
        assert!(!out.contains_key("HRN_WS_TOKEN"));
        assert!(!out.contains_key("HRN_HOOK_URL"));
        assert!(!out.contains_key("HRN_HOOK_TOKEN"));
        assert_eq!(
            out.get("HRN_CONFIG").map(String::as_str),
            Some("C:\\custom\\config.toml")
        );
        assert_eq!(out.get("HRN_PROFILE").map(String::as_str), Some("work"));
        assert_eq!(out.get("HRN_ROLE").map(String::as_str), Some("session"));
        assert_eq!(out.get("HRN_TAB_ID").map(String::as_str), Some("acp_s1"));
        assert_eq!(
            out.get("HRN_TAB_TOKEN").map(String::as_str),
            Some("local_sec")
        );
        assert_eq!(
            out.get("HRN_MUX_NATIVE_HOOKS").map(String::as_str),
            Some("0")
        );
        assert_eq!(
            out.get("PATH").map(String::as_str),
            Some("C:\\Windows\\System32")
        );
    }
}
