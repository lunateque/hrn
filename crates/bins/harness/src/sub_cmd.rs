//! `hrn sub {batch, spawn, wait, result, list}` CLI — flat (`depth = 1`) leaf subagent interface
//! scoped horizontally to the calling tab via `HRN_MUX_URL`, `HRN_TAB_ID`, and `HRN_TAB_TOKEN`.

use crate::cli::{SubCommand, SubSpawnArgs};
use crate::term::out;
use hrn_edge_ipc::{
    IpcClient, SubBatchItem, SubBatchRequest, SubSpawnRequest, SubWaitRequest, SubagentPaneDto,
};
use hrn_kernel::{HrnError, Result};
use std::net::SocketAddr;

/// Execute a `hrn sub ...` command against the calling tab's horizontally-scoped endpoint.
pub(crate) async fn run(command: SubCommand) -> Result<()> {
    if is_leaf_subagent_env() {
        return Err(HrnError::Auth(
            "nested subagent spawning is forbidden inside a flat (depth = 1) leaf subagent \
             (`HRN_SUB_LEAF=1`)"
                .to_owned(),
        ));
    }

    let (client, tab_id) = tab_scoped_client_from_env()?;
    match command {
        SubCommand::List { json } => {
            let list = client.sub_list(&tab_id).await?;
            print_subagent_list(&list, json)?;
        }
        SubCommand::Spawn(args) => {
            let SubSpawnArgs {
                role,
                prompt,
                runtime,
                model,
                worktree,
                read_only,
                checks,
                apply,
                allowed_paths,
                denied_paths,
                allow_tools,
                deny_tools,
                max_steps,
                wait,
                timeout_secs,
                json,
            } = *args;
            let req = SubSpawnRequest {
                role,
                prompt,
                runtime,
                model,
                worktree,
                read_only: read_only.then_some(true),
                checks,
                apply: apply.then_some(true),
                allowed_paths,
                denied_paths,
                allow_tools,
                deny_tools,
                max_steps,
            };
            run_spawn(&client, &tab_id, &req, wait, timeout_secs, json).await?;
        }
        SubCommand::Batch {
            json_spec,
            file,
            wait,
            timeout_secs,
            json,
        } => {
            run_batch(&client, &tab_id, json_spec, file, wait, timeout_secs, json).await?;
        }
        SubCommand::Wait {
            ids,
            timeout_secs,
            json,
        } => {
            let list = client
                .sub_wait(&tab_id, &SubWaitRequest { ids, timeout_secs })
                .await?;
            print_subagent_list(&list, json)?;
        }
        SubCommand::Result { id, json } => {
            let res = client.sub_result(&tab_id, &id).await?;
            if json {
                out(&format!("{}\n", serde_json::to_string_pretty(&res)?));
            } else {
                out(&format_subagent_line(&res.subagent));
                if let Some(branch) = &res.subagent.branch {
                    out(&format!("branch: {branch}\n"));
                }
                if let Some(patch) = &res.subagent.patch_path {
                    out(&format!("patch: {patch}\n"));
                }
                if let Some(content) = res.artifact_content {
                    out(&format!("\n{content}\n"));
                } else if let Some(summary) = res.subagent.summary {
                    out(&format!("\n{summary}\n"));
                }
            }
        }
    }
    Ok(())
}

async fn run_spawn(
    client: &IpcClient,
    tab_id: &str,
    req: &SubSpawnRequest,
    wait: bool,
    timeout_secs: Option<u64>,
    json: bool,
) -> Result<()> {
    let created = client.sub_spawn(tab_id, req).await?;
    if wait {
        let waited = client
            .sub_wait(
                tab_id,
                &SubWaitRequest {
                    ids: vec![created.id],
                    timeout_secs,
                },
            )
            .await?;
        print_subagent_list(&waited, json)?;
    } else if json {
        out(&format!("{}\n", serde_json::to_string_pretty(&created)?));
    } else {
        out(&format_subagent_line(&created));
    }
    Ok(())
}

async fn run_batch(
    client: &IpcClient,
    tab_id: &str,
    json_spec: Option<String>,
    file: Option<std::path::PathBuf>,
    wait: bool,
    timeout_secs: Option<u64>,
    json: bool,
) -> Result<()> {
    let raw = match (json_spec, file) {
        (Some(s), _) => s,
        (None, Some(path)) => std::fs::read_to_string(&path)?,
        (None, None) => {
            return Err(HrnError::Config(
                "pass `--json '[...]'` or `--file <path.json>` to `hrn sub batch`".to_owned(),
            ));
        }
    };
    let items: Vec<SubBatchItem> = serde_json::from_str(&raw)
        .map_err(|e| HrnError::Config(format!("invalid `hrn sub batch` JSON array: {e}")))?;
    if items.is_empty() {
        return Err(HrnError::Config(
            "`hrn sub batch` requires at least one item".to_owned(),
        ));
    }
    let list = client
        .sub_batch(
            tab_id,
            &SubBatchRequest {
                items,
                wait,
                timeout_secs,
            },
        )
        .await?;
    print_subagent_list(&list, json)
}

/// Returns `true` when the current process runs inside a flat (`depth = 1`) leaf subagent.
pub(crate) fn is_leaf_subagent_env() -> bool {
    std::env::var("HRN_SUB_LEAF")
        .is_ok_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes"))
}

fn tab_scoped_client_from_env() -> Result<(IpcClient, String)> {
    let url = required_env("HRN_MUX_URL")?;
    let tab_id = required_env("HRN_TAB_ID")?;
    let tab_token = required_env("HRN_TAB_TOKEN")?;
    let addr = parse_loopback_url_addr(&url)?;
    let client = IpcClient::new(addr, tab_token, None)?;
    Ok((client, tab_id))
}

fn required_env(key: &str) -> Result<String> {
    std::env::var(key)
        .ok()
        .map(|v| v.trim().to_owned())
        .filter(|v| !v.is_empty())
        .ok_or_else(|| {
            HrnError::Config(format!(
                "`{key}` is not set — `hrn sub` must be run from inside an `hrn-mux` tab"
            ))
        })
}

/// Parse `http://127.0.0.1:<port>` (or `127.0.0.1:<port>`) into a loopback [`SocketAddr`].
pub(crate) fn parse_loopback_url_addr(raw: &str) -> Result<SocketAddr> {
    let trimmed = raw
        .trim()
        .strip_prefix("http://")
        .or_else(|| raw.trim().strip_prefix("https://"))
        .unwrap_or(raw.trim());
    let host_port = trimmed.split('/').next().unwrap_or(trimmed);
    let addr: SocketAddr = host_port.parse().map_err(|e| {
        HrnError::Config(format!(
            "invalid loopback mux URL `{raw}` (expected `http://127.0.0.1:<port>`): {e}"
        ))
    })?;
    if !addr.ip().is_loopback() {
        return Err(HrnError::Auth(format!(
            "refusing non-loopback mux URL `{raw}`"
        )));
    }
    Ok(addr)
}

fn print_subagent_list(list: &[SubagentPaneDto], json: bool) -> Result<()> {
    if json {
        out(&format!("{}\n", serde_json::to_string_pretty(list)?));
        return Ok(());
    }
    if list.is_empty() {
        out("(no leaf subagents in this tab)\n");
        return Ok(());
    }
    for sub in list {
        out(&format_subagent_line(sub));
    }
    Ok(())
}

fn format_subagent_line(sub: &SubagentPaneDto) -> String {
    let tier = match sub.tier {
        hrn_edge_ipc::SubagentTier::TierA => "A",
        hrn_edge_ipc::SubagentTier::TierB => "B",
        hrn_edge_ipc::SubagentTier::TierC => "C",
    };
    let summary = sub
        .summary
        .as_deref()
        .or(sub.error.as_deref())
        .unwrap_or(&sub.prompt_preview);
    let one_line: String = summary.replace('\n', " ").chars().take(120).collect();
    format!(
        "{}\t[Tier {tier}]\t{}\t{}\t{:?}\t{one_line}\n",
        sub.id, sub.role, sub.runtime, sub.status
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_loopback_url_addr_accepts_loopback_and_rejects_remote() {
        let addr = parse_loopback_url_addr("http://127.0.0.1:43210/").expect("loopback");
        assert_eq!(addr.port(), 43210);
        assert!(parse_loopback_url_addr("http://192.168.1.5:43210").is_err());
    }
}
