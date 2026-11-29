//! Flat (`depth = 1`) leaf subagent routing and execution for `hrn-mux`:
//! - **Tier A (`hrn NativeLoop`)**: in-daemon execution (0 PTY) with stripped `task`/`ask`/`wait`
//!   tools and `max_recursion_depth = 1`.
//! - **Tier C (cross-family `ConPTY`)**: live inspectable child `PtyPane` inside the parent tab's
//!   `ProcessJob`, with `HRN_SUB_LEAF=1` and zero tab/admin tokens.

use crate::mux::drivers::{
    CleanupGuard, TabLaunchContext, TabLaunchRole, build_launch_spec, graceful_exit_pane,
    spawn_claude_trust_watcher, submit_prompt_to_pane,
};
use hrn_edge_ipc::auth::now_unix_ms;
use hrn_edge_ipc::{AgentDriverKind, SubagentPaneDto, SubagentStatus, SubagentTier};
use hrn_edge_proc::{ProcessJob, PtyPane, add_worktree, sanitize_worktree_slug};
use hrn_edge_tools::StdWorkspaceFs;
use hrn_harness::profiles::{SubagentProfile, load_subagent_profiles, lookup_profile};
use hrn_harness::{AgentRuntime, SessionControl, ToolRegistry, TurnIo};
use hrn_kernel::{
    AgentEvent, ApprovalDecision, ApprovalGate, ApprovalRequest, BoxFuture, CancelFlag, EventSink,
    HrnError, PermissionMode, Result,
};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::oneshot;

const MAX_SUMMARY_CHARS: usize = 600;
const TIER_C_STARTUP_SETTLE: Duration = Duration::from_secs(3);
const TIER_C_HARD_TIMEOUT: Duration = Duration::from_mins(20);
const DEFAULT_LEAF_MAX_STEPS: usize = 40;

/// Resolved execution target for a flat (`depth = 1`) leaf subagent.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum LeafRuntimeTarget {
    /// In-daemon `hrn NativeLoop` (0 PTY).
    TierA { profile_name: String },
    /// Cross-family child `ConPTY` pane nested inside the parent tab's `ProcessJob`.
    TierC { driver: AgentDriverKind },
}

/// Resolve whether a leaf subagent request runs as Tier A (`hrn NativeLoop`) or Tier C (child
/// `ConPTY`).
pub(crate) fn resolve_leaf_target(
    role: &str,
    runtime_override: Option<&str>,
) -> Result<LeafRuntimeTarget> {
    if let Some(rt) = runtime_override.map(str::trim).filter(|s| !s.is_empty()) {
        return match rt.to_ascii_lowercase().as_str() {
            "hrn" | "native" | "local" => Ok(LeafRuntimeTarget::TierA {
                profile_name: normalize_tier_a_role(role),
            }),
            "claude" | "claude-code" => Ok(LeafRuntimeTarget::TierC {
                driver: AgentDriverKind::Claude,
            }),
            "codex" => Ok(LeafRuntimeTarget::TierC {
                driver: AgentDriverKind::Codex,
            }),
            "agy" | "antigravity" => Ok(LeafRuntimeTarget::TierC {
                driver: AgentDriverKind::Agy,
            }),
            other => Err(HrnError::Config(format!(
                "unknown leaf subagent runtime `{other}` (expected: hrn, claude, codex, agy)"
            ))),
        };
    }

    let lower = role.trim().to_ascii_lowercase();
    if lower == "claude" || lower == "opus" || lower == "sonnet" || lower.starts_with("claude-") {
        return Ok(LeafRuntimeTarget::TierC {
            driver: AgentDriverKind::Claude,
        });
    }
    if lower == "codex" || lower.starts_with("codex-") {
        return Ok(LeafRuntimeTarget::TierC {
            driver: AgentDriverKind::Codex,
        });
    }
    if lower == "agy" || lower == "antigravity" || lower == "neon" || lower.starts_with("agy-") {
        return Ok(LeafRuntimeTarget::TierC {
            driver: AgentDriverKind::Agy,
        });
    }
    Ok(LeafRuntimeTarget::TierA {
        profile_name: normalize_tier_a_role(role),
    })
}

fn normalize_tier_a_role(role: &str) -> String {
    match role.trim().to_ascii_lowercase().as_str() {
        "implementer" | "worker" | "hrn" | "local" | "" => "task".to_owned(),
        other => other.to_owned(),
    }
}

/// Final outcome produced by either a Tier A or Tier C leaf subagent task.
pub(crate) struct LeafOutcome {
    pub(crate) status: SubagentStatus,
    pub(crate) summary: Option<String>,
    pub(crate) artifact_path: Option<String>,
    pub(crate) worktree_path: Option<String>,
    pub(crate) error: Option<String>,
}

/// Shared inputs for launching a Tier A in-daemon leaf subagent.
pub(crate) struct TierALeafInput {
    pub(crate) runtime: AgentRuntime,
    pub(crate) tab_id: String,
    pub(crate) sub_id: String,
    pub(crate) tab_cwd: PathBuf,
    pub(crate) artifacts_dir: PathBuf,
    pub(crate) role: String,
    pub(crate) profile_name: String,
    pub(crate) prompt: String,
    pub(crate) model_override: Option<String>,
    pub(crate) worktree: bool,
    pub(crate) read_only_override: Option<bool>,
    pub(crate) cancel: CancelFlag,
}

/// Execute one Tier A (`hrn NativeLoop`, 0 PTY) leaf subagent, enforcing `depth = 1` tool
/// stripping, optional git worktree isolation, and markdown artifact persistence.
pub(crate) async fn run_tier_a_leaf(input: TierALeafInput) -> LeafOutcome {
    let (work_cwd, worktree_path) = match prepare_leaf_cwd(
        &input.tab_cwd,
        &input.tab_id,
        &input.sub_id,
        input.worktree,
    )
    .await
    {
        Ok(pair) => pair,
        Err(err) => return failed_outcome(None, err.to_string()),
    };

    let profiles = load_subagent_profiles(&StdWorkspaceFs, &work_cwd).unwrap_or_default();
    let profile = lookup_profile(&profiles, &input.profile_name)
        .or_else(|| lookup_profile(&profiles, "task"))
        .cloned();
    let effective_read_only = input
        .read_only_override
        .unwrap_or_else(|| profile.as_ref().is_some_and(|p| p.read_only));

    let child_tools =
        build_leaf_tool_registry(&input.runtime, profile.as_ref(), effective_read_only);
    let mut task_cfg = input.runtime.task_config().clone();
    task_cfg.max_recursion_depth = 1;
    let max_steps = profile
        .as_ref()
        .and_then(|p| p.max_steps)
        .unwrap_or(DEFAULT_LEAF_MAX_STEPS)
        .max(1);
    let child_runtime = input
        .runtime
        .with_tools(child_tools)
        .with_task_config(task_cfg)
        .as_subagent()
        .with_max_steps(max_steps);

    let model = input
        .model_override
        .clone()
        .or_else(|| profile.as_ref().and_then(|p| p.model.clone()));
    let thinking = profile
        .as_ref()
        .and_then(|p| p.thinking)
        .unwrap_or_default();
    let perm = if effective_read_only {
        PermissionMode::Plan
    } else {
        PermissionMode::Yolo
    };

    let session = match child_runtime.create_session(
        format!("mux:{}:{}:{}", input.tab_id, input.sub_id, input.role),
        &work_cwd,
        model,
        thinking,
        perm,
    ) {
        Ok(meta) => meta,
        Err(err) => return failed_outcome(worktree_path, err.to_string()),
    };

    let full_prompt = compose_leaf_prompt(&input.role, profile.as_ref(), &input.prompt);
    let io = TurnIo {
        cancel: input.cancel.clone(),
        events: Arc::new(NullEventSink),
        approval: Some(Arc::new(LeafApprovalGate {
            read_only: effective_read_only,
        })),
        ask: None,
    };

    match child_runtime
        .run_turn(&session.id, &full_prompt, &SessionControl::default(), io)
        .await
    {
        Ok(turn) => {
            let artifact_path = write_leaf_artifact(
                &input.artifacts_dir,
                &input.sub_id,
                &input.role,
                "hrn",
                &input.prompt,
                worktree_path.as_deref(),
                &turn.final_text,
            );
            LeafOutcome {
                status: SubagentStatus::Completed,
                summary: Some(truncate_summary(&turn.final_text)),
                artifact_path,
                worktree_path,
                error: None,
            }
        }
        Err(HrnError::Cancelled) => LeafOutcome {
            status: SubagentStatus::Cancelled,
            summary: Some("Cancelled".to_owned()),
            artifact_path: None,
            worktree_path,
            error: None,
        },
        Err(err) => failed_outcome(worktree_path, err.to_string()),
    }
}

/// Build the strictly flat (`depth = 1`) tool registry for a Tier A leaf: strips `task`, `ask`,
/// and `wait` unconditionally so a leaf can never spawn a grandchild.
pub(crate) fn build_leaf_tool_registry(
    runtime: &AgentRuntime,
    profile: Option<&SubagentProfile>,
    read_only: bool,
) -> ToolRegistry {
    let mut tools = if read_only {
        runtime.tools().read_only_view()
    } else {
        runtime.tools().clone()
    };
    if let Some(prof) = profile {
        if !prof.tools.is_empty() {
            let allow: BTreeSet<&str> = prof.tools.iter().map(String::as_str).collect();
            for name in tools.names() {
                if !allow.contains(name.as_str()) {
                    tools.remove(&name);
                }
            }
        }
        for denied in &prof.deny_tools {
            tools.remove(denied);
        }
    }
    tools.remove("task");
    tools.remove("ask");
    tools.remove("wait");
    tools
}

/// Shared inputs for launching a Tier C cross-family `ConPTY` child pane.
pub(crate) struct TierCLeafInput {
    pub(crate) tab_id: String,
    pub(crate) sub_id: String,
    pub(crate) tab_cwd: PathBuf,
    pub(crate) artifacts_dir: PathBuf,
    pub(crate) role: String,
    pub(crate) driver: AgentDriverKind,
    pub(crate) prompt: String,
    pub(crate) model_override: Option<String>,
    pub(crate) worktree: bool,
    pub(crate) hook_url: String,
    pub(crate) hook_token: String,
    pub(crate) tab_job: Arc<ProcessJob>,
    pub(crate) cancel: CancelFlag,
    pub(crate) ready_rx: oneshot::Receiver<()>,
    pub(crate) done_rx: oneshot::Receiver<Option<String>>,
}

/// Spawned Tier C child pane returned immediately so `MuxManager` can register it for live
/// inspection/steering while [`await_tier_c_leaf`] drives it to completion.
pub(crate) struct SpawnedTierCLeaf {
    pub(crate) pane: Arc<PtyPane>,
    pub(crate) work_cwd: PathBuf,
    pub(crate) worktree_path: Option<String>,
    pub(crate) cleanup_guards: Vec<CleanupGuard>,
}

/// Prepare worktree + spawn the Tier C child `ConPTY` inside `tab_job` (without tab/admin tokens).
pub(crate) async fn spawn_tier_c_leaf(input: &TierCLeafInput) -> Result<SpawnedTierCLeaf> {
    let (work_cwd, worktree_path) =
        prepare_leaf_cwd(&input.tab_cwd, &input.tab_id, &input.sub_id, input.worktree).await?;

    let spec = build_launch_spec(&TabLaunchContext {
        driver: input.driver,
        cwd: work_cwd.clone(),
        model: input.model_override.clone(),
        resume_session_id: None,
        cols: 120,
        rows: 36,
        hook_url: input.hook_url.clone(),
        hook_token: input.hook_token.clone(),
        job: Arc::clone(&input.tab_job),
        role: TabLaunchRole::LeafSubagent {
            sub_id: input.sub_id.clone(),
            role: input.role.clone(),
            instructions: "Return a concise final answer suitable for your parent agent."
                .to_owned(),
        },
    })?;
    let pane = Arc::new(PtyPane::spawn(spec.pty_config)?);
    if input.driver == AgentDriverKind::Claude {
        spawn_claude_trust_watcher(Arc::clone(&pane));
    }
    Ok(SpawnedTierCLeaf {
        pane,
        work_cwd,
        worktree_path,
        cleanup_guards: spec.cleanup_guards,
    })
}

/// Drive a spawned Tier C child `ConPTY` pane through prompt submission, completion/cancel wait,
/// artifact persistence, and isolated child teardown (never terminating the parent `tab_job`).
pub(crate) async fn await_tier_c_leaf(
    input: TierCLeafInput,
    spawned: SpawnedTierCLeaf,
) -> LeafOutcome {
    let SpawnedTierCLeaf {
        pane,
        work_cwd,
        worktree_path,
        cleanup_guards,
    } = spawned;

    wait_for_child_ready(&pane, input.ready_rx, &input.cancel).await;
    if input.cancel.is_cancelled() {
        teardown_tier_c_child(input.driver, &pane, cleanup_guards).await;
        return LeafOutcome {
            status: SubagentStatus::Cancelled,
            summary: Some("Cancelled".to_owned()),
            artifact_path: None,
            worktree_path,
            error: None,
        };
    }

    if let Err(err) =
        submit_prompt_to_pane(input.driver, &work_cwd, &pane, None, false, &input.prompt).await
    {
        teardown_tier_c_child(input.driver, &pane, cleanup_guards).await;
        return failed_outcome(worktree_path, err.to_string());
    }

    let (status, raw_output, error) = tokio::select! {
        biased;
        () = input.cancel.cancelled() => (SubagentStatus::Cancelled, String::new(), None),
        hook_res = input.done_rx => {
            let text = hook_res
                .ok()
                .flatten()
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| pane.screen_text());
            (SubagentStatus::Completed, text, None)
        }
        exit = pane.wait() => {
            let text = pane.screen_text();
            if exit.exit_code.unwrap_or(0) == 0 {
                (SubagentStatus::Completed, text, None)
            } else {
                (
                    SubagentStatus::Failed,
                    text,
                    Some(format!("child `{}` exited with code {:?}", input.driver, exit.exit_code)),
                )
            }
        }
        () = tokio::time::sleep(TIER_C_HARD_TIMEOUT) => (
            SubagentStatus::Failed,
            pane.screen_text(),
            Some("Tier C subagent timed out".to_owned()),
        ),
    };

    teardown_tier_c_child(input.driver, &pane, cleanup_guards).await;

    let artifact_path = if raw_output.trim().is_empty() {
        None
    } else {
        write_leaf_artifact(
            &input.artifacts_dir,
            &input.sub_id,
            &input.role,
            input.driver.as_str(),
            &input.prompt,
            worktree_path.as_deref(),
            &raw_output,
        )
    };
    let summary = if raw_output.trim().is_empty() {
        if status == SubagentStatus::Cancelled {
            Some("Cancelled".to_owned())
        } else {
            None
        }
    } else {
        Some(truncate_summary(&raw_output))
    };

    LeafOutcome {
        status,
        summary,
        artifact_path,
        worktree_path,
        error,
    }
}

async fn wait_for_child_ready(
    pane: &PtyPane,
    mut ready_rx: oneshot::Receiver<()>,
    cancel: &CancelFlag,
) {
    let deadline = Instant::now() + TIER_C_STARTUP_SETTLE;
    loop {
        if cancel.is_cancelled() || !pane.is_alive() {
            return;
        }
        if ready_rx.try_recv().is_ok() {
            tokio::time::sleep(Duration::from_millis(250)).await;
            return;
        }
        if Instant::now() >= deadline {
            return;
        }
        tokio::select! {
            () = cancel.cancelled() => return,
            _ = &mut ready_rx => {
                tokio::time::sleep(Duration::from_millis(250)).await;
                return;
            }
            () = tokio::time::sleep(Duration::from_millis(120)) => {}
        }
    }
}

async fn teardown_tier_c_child(
    driver: AgentDriverKind,
    pane: &PtyPane,
    cleanup_guards: Vec<CleanupGuard>,
) {
    graceful_exit_pane(driver, pane).await;
    let _ = tokio::time::timeout(Duration::from_millis(1200), pane.wait()).await;
    let _ = pane.kill();
    drop(cleanup_guards);
}

async fn prepare_leaf_cwd(
    tab_cwd: &Path,
    tab_id: &str,
    sub_id: &str,
    worktree: bool,
) -> Result<(PathBuf, Option<String>)> {
    if !worktree {
        return Ok((tab_cwd.to_path_buf(), None));
    }
    let slug = sanitize_worktree_slug(&format!("mux-{tab_id}-{sub_id}"), "mux-leaf");
    let info = add_worktree(tab_cwd, &slug, None).await?;
    let path_str = info.path.to_string_lossy().into_owned();
    Ok((info.path, Some(path_str)))
}

fn compose_leaf_prompt(role: &str, profile: Option<&SubagentProfile>, prompt: &str) -> String {
    let instructions = profile.map_or(
        "Execute the delegated subtask directly and summarize your findings.",
        |p| p.instructions.as_str(),
    );
    format!(
        "[hrn-mux flat leaf subagent | role: {role} | depth=1]\n\
         {instructions}\n\
         Do not attempt nested subagent delegation.\n\n\
         Task:\n{prompt}"
    )
}

fn write_leaf_artifact(
    artifacts_dir: &Path,
    sub_id: &str,
    role: &str,
    runtime: &str,
    prompt: &str,
    worktree_path: Option<&str>,
    body: &str,
) -> Option<String> {
    std::fs::create_dir_all(artifacts_dir).ok()?;
    let path = artifacts_dir.join(format!("{sub_id}.md"));
    let wt_line = worktree_path
        .map(|p| format!("- Worktree: `{p}`\n"))
        .unwrap_or_default();
    let content = format!(
        "# Subagent `{sub_id}` (`{role}` / `{runtime}`)\n\n\
         {wt_line}- Prompt:\n\n> {}\n\n\
         ## Output\n\n{}\n",
        prompt.replace('\n', "\n> "),
        body.trim()
    );
    std::fs::write(&path, content).ok()?;
    Some(path.to_string_lossy().into_owned())
}

/// Parameters for constructing an initial [`SubagentPaneDto`].
pub(crate) struct InitialSubagentSpec<'a> {
    pub(crate) id: String,
    pub(crate) tab_id: String,
    pub(crate) pane_id: Option<String>,
    pub(crate) role: String,
    pub(crate) runtime: String,
    pub(crate) model: Option<String>,
    pub(crate) tier: SubagentTier,
    pub(crate) prompt: &'a str,
}

/// Build an initial [`SubagentPaneDto`] in [`SubagentStatus::Running`] state.
pub(crate) fn initial_subagent_dto(spec: InitialSubagentSpec<'_>) -> SubagentPaneDto {
    SubagentPaneDto {
        id: spec.id,
        tab_id: spec.tab_id,
        pane_id: spec.pane_id,
        role: spec.role,
        runtime: spec.runtime,
        model: spec.model,
        tier: spec.tier,
        status: SubagentStatus::Running,
        prompt_preview: preview_text(spec.prompt, 120),
        summary: None,
        artifact_path: None,
        worktree_path: None,
        started_at_ms: now_unix_ms(),
        finished_at_ms: None,
        error: None,
    }
}

/// Truncate arbitrary text cleanly on a UTF-8 char boundary for concise previews/summaries.
pub(crate) fn preview_text(raw: &str, max_chars: usize) -> String {
    let trimmed = raw.trim();
    let mut out: String = trimmed.chars().take(max_chars).collect();
    if trimmed.chars().count() > max_chars {
        out.push('…');
    }
    out
}

fn truncate_summary(raw: &str) -> String {
    preview_text(raw, MAX_SUMMARY_CHARS)
}

fn failed_outcome(worktree_path: Option<String>, message: String) -> LeafOutcome {
    LeafOutcome {
        status: SubagentStatus::Failed,
        summary: Some(truncate_summary(&message)),
        artifact_path: None,
        worktree_path,
        error: Some(message),
    }
}

struct NullEventSink;

impl EventSink for NullEventSink {
    fn emit(&self, _event: AgentEvent) -> BoxFuture<bool> {
        Box::pin(async { true })
    }
}

struct LeafApprovalGate {
    read_only: bool,
}

impl ApprovalGate for LeafApprovalGate {
    fn await_decision(
        &self,
        _req: ApprovalRequest,
        _cancel: CancelFlag,
    ) -> BoxFuture<Result<ApprovalDecision>> {
        let decision = if self.read_only {
            ApprovalDecision::Deny
        } else {
            ApprovalDecision::once()
        };
        Box::pin(async move { Ok(decision) })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolve_leaf_target_routes_cross_family_to_tier_c_and_hrn_to_tier_a() {
        assert_eq!(
            resolve_leaf_target("scout", None).expect("scout"),
            LeafRuntimeTarget::TierA {
                profile_name: "scout".to_owned()
            }
        );
        assert_eq!(
            resolve_leaf_target("implementer", None).expect("implementer"),
            LeafRuntimeTarget::TierA {
                profile_name: "task".to_owned()
            }
        );
        assert_eq!(
            resolve_leaf_target("codex", None).expect("codex"),
            LeafRuntimeTarget::TierC {
                driver: AgentDriverKind::Codex
            }
        );
        assert_eq!(
            resolve_leaf_target("claude-opus", None).expect("claude"),
            LeafRuntimeTarget::TierC {
                driver: AgentDriverKind::Claude
            }
        );
        assert_eq!(
            resolve_leaf_target("agy", None).expect("agy"),
            LeafRuntimeTarget::TierC {
                driver: AgentDriverKind::Agy
            }
        );
        assert_eq!(
            resolve_leaf_target("reviewer", Some("codex")).expect("override"),
            LeafRuntimeTarget::TierC {
                driver: AgentDriverKind::Codex
            }
        );
        assert!(resolve_leaf_target("scout", Some("invalid-rt")).is_err());
    }
}
