//! Concrete [`WorktreeIsolator`] backed by `hrn-edge-proc::worktree` git worktrees:
//! prepares `<repo>/.harness/wt/task-<id>` on branch `hrn/task/<id>` from `HEAD`, verifies diff
//! scope on settle, saves `<id>.patch` into [`ArtifactStore`], optionally commits the branch
//! (`merge == "branch"`) and/or applies the patch to the parent working tree (`apply == true`).

use hrn_edge_proc::{
    add_worktree_on_branch, apply_patch, capture_patch, check_diff_scope, commit_worktree_branch,
    remove_worktree, sanitize_worktree_slug,
};
use hrn_harness::{
    ArtifactStore, IsolatedWorktree, IsolationFinalize, IsolationOutcome, WorktreeIsolator,
};
use hrn_kernel::{BoxFuture, Result};
use std::path::Path;
use std::sync::Arc;

/// Git-worktree implementation of [`WorktreeIsolator`], wired into [`hrn_harness::AgentRuntime`].
pub(crate) struct GitWorktreeIsolator {
    fallback_artifacts: Option<Arc<ArtifactStore>>,
}

impl GitWorktreeIsolator {
    /// Create an isolator with an optional fallback [`ArtifactStore`] (used when a finalize call
    /// does not supply one).
    pub(crate) fn new(fallback_artifacts: Option<Arc<ArtifactStore>>) -> Self {
        Self { fallback_artifacts }
    }
}

impl WorktreeIsolator for GitWorktreeIsolator {
    fn prepare(&self, repo_cwd: &Path, agent_id: &str) -> BoxFuture<Result<IsolatedWorktree>> {
        let repo = repo_cwd.to_path_buf();
        let clean = sanitize_worktree_slug(agent_id, "agent");
        let slug = format!("task-{clean}");
        let branch = format!("hrn/task/{clean}");
        Box::pin(async move {
            let info = add_worktree_on_branch(&repo, &slug, &branch, Some("HEAD")).await?;
            Ok(IsolatedWorktree {
                path: info.path,
                branch,
                repo_cwd: repo,
            })
        })
    }

    fn finalize(
        &self,
        worktree: &IsolatedWorktree,
        req: IsolationFinalize,
    ) -> BoxFuture<Result<IsolationOutcome>> {
        let wt = worktree.clone();
        let fallback = self.fallback_artifacts.clone();
        Box::pin(async move { finalize_inner(&wt, req, fallback.as_deref()).await })
    }

    fn cleanup(&self, worktree: &IsolatedWorktree) -> BoxFuture<Result<()>> {
        let repo = worktree.repo_cwd.clone();
        let target = worktree.path.to_string_lossy().into_owned();
        Box::pin(async move { remove_worktree(&repo, &target, true).await })
    }
}

async fn finalize_inner(
    wt: &IsolatedWorktree,
    req: IsolationFinalize,
    fallback_artifacts: Option<&ArtifactStore>,
) -> Result<IsolationOutcome> {
    let mut outcome = IsolationOutcome::default();
    let violations = check_diff_scope(&wt.path, &req.allowed_paths, &req.denied_paths).await?;
    if !violations.is_empty() {
        outcome.notes.push(format!(
            "diff scope violation (changes outside allowed paths): {}",
            violations.join(", ")
        ));
    }
    let patch = capture_patch(&wt.path).await?;
    if patch.trim().is_empty() {
        return Ok(outcome);
    }

    let artifacts = req.artifacts.as_deref().or(fallback_artifacts);
    if let Some(store) = artifacts {
        let patch_file = store.write_patch(&req.root_session_id, &req.agent_id, &patch)?;
        outcome.patch_path = Some(patch_file);
    }

    if req.config.merge == "branch" {
        if req.child_succeeded && violations.is_empty() {
            match commit_worktree_branch(&wt.path, &format!("hrn task {}", req.agent_id)).await {
                Ok(_) => outcome.branch = Some(wt.branch.clone()),
                Err(err) => outcome
                    .notes
                    .push(format!("branch commit failed ({err}); patch kept")),
            }
        } else {
            outcome.notes.push(
                "skipped branch commit because child failed or violated diff scope; patch kept"
                    .to_owned(),
            );
        }
    }

    if req.config.apply {
        if !req.child_succeeded {
            outcome
                .notes
                .push("child failed; skipped patch apply (patch kept)".to_owned());
        } else if !violations.is_empty() {
            outcome
                .notes
                .push("skipped patch apply due to diff scope violation (patch kept)".to_owned());
        } else {
            match apply_patch(&wt.repo_cwd, &patch).await {
                Ok(()) => outcome.applied = true,
                Err(err) => {
                    let kept = outcome
                        .patch_path
                        .as_ref()
                        .map_or_else(|| "artifact store".to_owned(), |p| p.display().to_string());
                    outcome
                        .notes
                        .push(format!("patch apply failed ({err}); kept patch at {kept}"));
                }
            }
        }
    }
    Ok(outcome)
}

#[cfg(test)]
mod tests {
    use super::*;
    use hrn_harness::TaskIsolationConfig;
    use std::path::PathBuf;
    use std::process::Command;
    use std::sync::atomic::{AtomicU64, Ordering};

    static SEQ: AtomicU64 = AtomicU64::new(0);

    struct TempDir(PathBuf);
    impl TempDir {
        fn new(tag: &str) -> Self {
            let n = SEQ.fetch_add(1, Ordering::Relaxed);
            let dir =
                std::env::temp_dir().join(format!("hrn-bin-iso-{tag}-{}-{n}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).expect("mkdir");
            Self(dir)
        }
    }
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn git(dir: &Path, args: &[&str]) {
        let status = Command::new("git")
            .args(args)
            .current_dir(dir)
            .status()
            .expect("spawn git");
        assert!(status.success(), "git {args:?} failed");
    }

    fn init_repo(tag: &str) -> TempDir {
        let dir = TempDir::new(tag);
        git(&dir.0, &["init"]);
        git(&dir.0, &["config", "user.name", "tester"]);
        git(&dir.0, &["config", "user.email", "tester@local"]);
        git(&dir.0, &["config", "core.autocrlf", "false"]);
        git(&dir.0, &["config", "core.eol", "lf"]);
        std::fs::write(dir.0.join("a.txt"), "hello\n").expect("write");
        git(&dir.0, &["add", "a.txt"]);
        git(&dir.0, &["commit", "-m", "initial"]);
        dir
    }

    #[tokio::test]
    async fn isolator_captures_patch_applies_and_keeps_patch_on_conflict() {
        let repo = init_repo("apply");
        let data = TempDir::new("artifacts");
        let artifacts = Arc::new(ArtifactStore::new(data.0.clone()));
        let isolator = GitWorktreeIsolator::new(Some(Arc::clone(&artifacts)));

        let wt = isolator
            .prepare(&repo.0, "worker-1")
            .await
            .expect("prepare");
        assert!(wt.path.ends_with(Path::new(".harness/wt/task-worker-1")));
        assert_eq!(wt.branch, "hrn/task/worker-1");

        std::fs::write(wt.path.join("a.txt"), "hello world\n").expect("edit");
        let outcome = isolator
            .finalize(
                &wt,
                IsolationFinalize {
                    root_session_id: "root".into(),
                    agent_id: "worker-1".into(),
                    allowed_paths: vec![],
                    denied_paths: vec![],
                    config: TaskIsolationConfig {
                        enabled: true,
                        merge: "patch".into(),
                        apply: true,
                    },
                    child_succeeded: true,
                    artifacts: Some(Arc::clone(&artifacts)),
                },
            )
            .await
            .expect("finalize");
        assert!(outcome.applied);
        assert!(outcome.patch_path.as_ref().is_some_and(|p| p.is_file()));
        assert_eq!(
            std::fs::read_to_string(repo.0.join("a.txt")).unwrap(),
            "hello world\n"
        );

        // Conflicting parent edit keeps the patch file and records a failure note.
        let wt2 = isolator
            .prepare(&repo.0, "worker-2")
            .await
            .expect("prepare2");
        std::fs::write(wt2.path.join("a.txt"), "branch edit\n").expect("edit wt2");
        std::fs::write(repo.0.join("a.txt"), "conflicting parent\n").expect("edit parent");
        let conflict = isolator
            .finalize(
                &wt2,
                IsolationFinalize {
                    root_session_id: "root".into(),
                    agent_id: "worker-2".into(),
                    allowed_paths: vec![],
                    denied_paths: vec![],
                    config: TaskIsolationConfig {
                        enabled: true,
                        merge: "branch".into(),
                        apply: true,
                    },
                    child_succeeded: true,
                    artifacts: Some(Arc::clone(&artifacts)),
                },
            )
            .await
            .expect("finalize conflict");
        assert!(!conflict.applied);
        assert_eq!(conflict.branch.as_deref(), Some("hrn/task/worker-2"));
        assert!(conflict.patch_path.as_ref().is_some_and(|p| p.is_file()));
        assert!(
            conflict
                .notes
                .iter()
                .any(|n| n.contains("patch apply failed")),
            "{:?}",
            conflict.notes
        );

        isolator.cleanup(&wt).await.expect("cleanup 1");
        isolator.cleanup(&wt2).await.expect("cleanup 2");
    }

    struct TokioSpawn;
    impl hrn_harness::Spawn for TokioSpawn {
        fn spawn(&self, task: hrn_kernel::BoxFuture<()>) -> hrn_kernel::Result {
            tokio::spawn(task);
            Ok(())
        }
    }

    struct NullSink;
    impl hrn_kernel::EventSink for NullSink {
        fn emit(&self, _event: hrn_kernel::AgentEvent) -> hrn_kernel::BoxFuture<bool> {
            Box::pin(async { true })
        }
    }

    struct ScriptedLlm(std::sync::Mutex<std::collections::VecDeque<hrn_kernel::LlmResponse>>);
    impl hrn_kernel::LlmProvider for ScriptedLlm {
        fn models(&self) -> Vec<hrn_kernel::ModelInfo> {
            Vec::new()
        }
        fn stream_chat<'a>(
            &'a self,
            _req: &'a hrn_kernel::LlmRequest,
            _cancel: &'a hrn_kernel::CancelFlag,
            _sink: &'a dyn hrn_kernel::ChunkSink,
        ) -> hrn_kernel::ScopedFuture<'a, hrn_kernel::Result<hrn_kernel::LlmResponse>> {
            let resp = self
                .0
                .lock()
                .expect("lock")
                .pop_front()
                .expect("scripted response");
            Box::pin(async move { Ok(resp) })
        }
    }

    struct WriteTool;
    impl hrn_kernel::Tool for WriteTool {
        fn spec(&self) -> hrn_kernel::ToolSpec {
            hrn_kernel::ToolSpec {
                name: "write".into(),
                description: "write file".into(),
                parameters: serde_json::json!({"type": "object"}),
            }
        }
        fn effect(&self) -> hrn_kernel::ToolEffect {
            hrn_kernel::ToolEffect::Mutating
        }
        fn execute(
            &self,
            ctx: &hrn_kernel::ToolContext,
            args: serde_json::Value,
        ) -> hrn_kernel::BoxFuture<hrn_kernel::Result<hrn_kernel::ToolOutput>> {
            let path = ctx.cwd.join(
                args.get("path")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("a.txt"),
            );
            let content = args
                .get("content")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("")
                .to_owned();
            Box::pin(async move {
                std::fs::write(&path, content)?;
                Ok(hrn_kernel::ToolOutput::ok("wrote file"))
            })
        }
    }

    fn subagent_test_runtime(
        artifacts: &Arc<ArtifactStore>,
        responses: Vec<hrn_kernel::LlmResponse>,
    ) -> hrn_harness::AgentRuntime {
        use hrn_edge_store::SqliteStore;
        use hrn_edge_tools::StdWorkspaceFs;
        use hrn_harness::{AgentRegistry, AgentRuntime, HarnessConfig, TaskConfig, ToolRegistry};
        let isolator = Arc::new(GitWorktreeIsolator::new(Some(Arc::clone(artifacts))));
        let llm = Arc::new(ScriptedLlm(std::sync::Mutex::new(responses.into())));
        let store = Arc::new(SqliteStore::open_in_memory().expect("in-memory store"));
        let mut tools = ToolRegistry::new();
        tools.register(Arc::new(WriteTool));
        let agents = Arc::new(
            AgentRegistry::new(Arc::new(TokioSpawn)).with_artifacts(Arc::clone(artifacts)),
        );
        AgentRuntime::new(
            llm,
            store,
            tools,
            Arc::new(StdWorkspaceFs),
            HarnessConfig {
                task: TaskConfig {
                    isolation: TaskIsolationConfig {
                        enabled: true,
                        merge: "branch".into(),
                        apply: false,
                    },
                    ..TaskConfig::default()
                },
                ..HarnessConfig::default()
            },
        )
        .with_agents(agents)
        .with_isolator(isolator)
    }

    fn write_and_stop_responses(path: &str, content: &str) -> Vec<hrn_kernel::LlmResponse> {
        use hrn_kernel::{FinishReason, LlmResponse, ToolCall};
        use serde_json::json;
        vec![
            LlmResponse {
                model_used: "m".into(),
                fallback_from: None,
                content: String::new(),
                reasoning: String::new(),
                thinking_blocks: Vec::new(),
                tool_calls: vec![ToolCall {
                    id: "c1".into(),
                    name: "write".into(),
                    arguments: json!({"path": path, "content": content}).to_string(),
                    signature: None,
                }],
                usage: None,
                finish_reason: FinishReason::ToolCalls,
            },
            LlmResponse {
                model_used: "m".into(),
                fallback_from: None,
                content: format!("updated {path}"),
                reasoning: String::new(),
                thinking_blocks: Vec::new(),
                tool_calls: Vec::new(),
                usage: None,
                finish_reason: FinishReason::Stop,
            },
        ]
    }

    fn root_tool_ctx(
        rt: &hrn_harness::AgentRuntime,
        session_id: &str,
        cwd: &Path,
    ) -> hrn_kernel::ToolContext {
        hrn_kernel::ToolContext {
            session_id: session_id.into(),
            turn_id: "t1".into(),
            call_id: "call1".into(),
            cwd: cwd.to_path_buf(),
            permission_mode: hrn_kernel::PermissionMode::Yolo,
            cancel: hrn_kernel::CancelFlag::new(),
            events: Arc::new(NullSink),
            ask: None,
            approval: None,
            urls: Arc::default(),
            root_session_id: session_id.into(),
            inbox: Arc::clone(rt.agents().inbox()),
            caller: None,
            todos: Arc::new(hrn_kernel::todo::TodoBoards::new()),
            yield_data: Arc::default(),
            is_subagent: false,
        }
    }

    #[tokio::test]
    async fn completed_isolated_subagent_removes_worktree_and_preserves_patch_and_branch() {
        use hrn_harness::{JobStatus, SubagentTool};
        use hrn_kernel::{PermissionMode, ThinkingLevel, Tool};
        use serde_json::json;

        let repo = init_repo("subagent-cleanup");
        let data = TempDir::new("subagent-artifacts");
        let artifacts = Arc::new(ArtifactStore::new(data.0.clone()));
        let rt = subagent_test_runtime(
            &artifacts,
            write_and_stop_responses("a.txt", "from subagent\n"),
        );

        let parent = rt
            .create_session(
                "root",
                &repo.0,
                Some("m".into()),
                ThinkingLevel::Off,
                PermissionMode::Yolo,
            )
            .expect("parent session");
        let ctx = root_tool_ctx(&rt, &parent.id, &repo.0);

        let out = SubagentTool::new(rt.clone())
            .execute(
                &ctx,
                json!({
                    "name": "worker-clean",
                    "agent": "task",
                    "task": "edit a.txt",
                    "solutionSpace": "a.txt",
                    "isolated": true,
                }),
            )
            .await
            .expect("subagent execute");
        assert!(!out.is_error, "{}", out.content);

        let rec = rt.agents().get("worker-clean").expect("record");
        let waited = hrn_harness::wait::wait_for_records(
            rt.agents(),
            &[Arc::clone(&rec)],
            &parent.id,
            Some(10_000),
            &ctx.cancel,
        )
        .await
        .expect("wait_for_records");
        assert!(waited.first().is_some_and(|w| w.done && !w.timed_out));

        let snap = rec.snapshot();
        assert_eq!(snap.status, JobStatus::Idle);
        assert_eq!(
            snap.isolated_branch.as_deref(),
            Some("hrn/task/worker-clean")
        );
        assert!(snap.patch_path.as_ref().is_some_and(|p| p.is_file()));

        let wt_dir = repo.0.join(".harness").join("wt").join("task-worker-clean");
        assert!(
            !wt_dir.exists(),
            "worktree checkout {} must be cleaned up on completion",
            wt_dir.display()
        );
        let wt_list = Command::new("git")
            .args(["worktree", "list", "--porcelain"])
            .current_dir(&repo.0)
            .output()
            .expect("git worktree list");
        let wt_stdout = String::from_utf8_lossy(&wt_list.stdout);
        assert!(
            !wt_stdout.contains("task-worker-clean"),
            "git worktree entry leaked: {wt_stdout}"
        );

        let patch = artifacts
            .read_patch(&parent.id, "worker-clean")
            .expect("read patch")
            .expect("patch exists");
        assert!(patch.contains("from subagent"), "{patch}");

        let branch_check = Command::new("git")
            .args(["rev-parse", "--verify", "refs/heads/hrn/task/worker-clean"])
            .current_dir(&repo.0)
            .status()
            .expect("git rev-parse");
        assert!(
            branch_check.success(),
            "committed branch hrn/task/worker-clean must be preserved after worktree cleanup"
        );
    }

    struct FixedCheckTool {
        pass: bool,
    }

    impl hrn_kernel::Tool for FixedCheckTool {
        fn spec(&self) -> hrn_kernel::ToolSpec {
            hrn_kernel::ToolSpec {
                name: "check".into(),
                description: "stub check".into(),
                parameters: serde_json::json!({"type": "object"}),
            }
        }
        fn execute(
            &self,
            _ctx: &hrn_kernel::ToolContext,
            args: serde_json::Value,
        ) -> hrn_kernel::BoxFuture<hrn_kernel::Result<hrn_kernel::ToolOutput>> {
            let pass = self.pass;
            Box::pin(async move {
                if pass {
                    Ok(hrn_kernel::ToolOutput::ok(format!("PASS: {args}")))
                } else {
                    Ok(hrn_kernel::ToolOutput::err(format!("FAIL: {args}")))
                }
            })
        }
    }

    #[tokio::test]
    async fn red_check_blocks_apply_and_commit_while_preserving_patch_and_branch() {
        let repo = init_repo("red-check");
        let data = TempDir::new("red-check-artifacts");
        let artifacts = Arc::new(ArtifactStore::new(data.0.clone()));
        let isolator: Arc<dyn WorktreeIsolator> =
            Arc::new(GitWorktreeIsolator::new(Some(Arc::clone(&artifacts))));

        let mut tools = hrn_harness::ToolRegistry::new();
        tools.register(Arc::new(FixedCheckTool { pass: false }));
        let store = Arc::new(
            hrn_edge_store::SqliteStore::open_in_memory().expect("in-memory sqlite store"),
        );
        let llm = Arc::new(ScriptedLlm(std::sync::Mutex::new(
            std::collections::VecDeque::new(),
        )));
        let rt = hrn_harness::AgentRuntime::new(
            llm,
            store,
            tools,
            Arc::new(hrn_edge_tools::StdWorkspaceFs),
            hrn_harness::HarnessConfig::default(),
        )
        .with_isolator(Arc::clone(&isolator));

        let wt = isolator
            .prepare(&repo.0, "worker-red")
            .await
            .expect("prepare");
        std::fs::write(wt.path.join("a.txt"), "unverified edit\n").expect("edit wt");
        let iso = hrn_harness::JobIsolation {
            isolator: Arc::clone(&isolator),
            worktree: wt.clone(),
            allowed_paths: Vec::new(),
            denied_paths: Vec::new(),
            config: TaskIsolationConfig {
                enabled: true,
                merge: "branch".into(),
                apply: true,
            },
            checks: vec!["cargo test -p hrn-kernel".into()],
        };
        let finalized = hrn_harness::finalize_delegation_isolation(
            &rt,
            "root-red",
            "worker-red",
            &iso,
            true,
            Some(Arc::clone(&artifacts)),
            &hrn_kernel::CancelFlag::new(),
        )
        .await;
        isolator.cleanup(&wt).await.expect("cleanup");

        assert!(!finalized.checks_passed, "red check must fail verification");
        let outcome = finalized.outcome.expect("outcome");
        assert!(!outcome.applied, "red check must cancel parent patch apply");
        assert!(
            outcome.branch.is_none(),
            "red check must cancel branch commit"
        );
        assert!(
            outcome.patch_path.as_ref().is_some_and(|p| p.is_file()),
            "patch must still be preserved"
        );
        assert_eq!(
            std::fs::read_to_string(repo.0.join("a.txt")).unwrap(),
            "hello\n",
            "parent working tree must stay untouched"
        );
        assert!(
            finalized.notes.iter().any(|n| n.contains("FAIL:")),
            "check output must appear in notes: {:?}",
            finalized.notes
        );
        let branch_ref = Command::new("git")
            .args(["rev-parse", "--verify", "refs/heads/hrn/task/worker-red"])
            .current_dir(&repo.0)
            .status()
            .expect("git rev-parse");
        assert!(
            branch_ref.success(),
            "branch ref hrn/task/worker-red must remain preserved after cleanup"
        );
    }

    #[tokio::test]
    async fn missing_check_tool_reports_unavailable_and_blocks_apply() {
        let repo = init_repo("no-check-tool");
        let data = TempDir::new("no-check-artifacts");
        let artifacts = Arc::new(ArtifactStore::new(data.0.clone()));
        let isolator: Arc<dyn WorktreeIsolator> =
            Arc::new(GitWorktreeIsolator::new(Some(Arc::clone(&artifacts))));

        let store = Arc::new(
            hrn_edge_store::SqliteStore::open_in_memory().expect("in-memory sqlite store"),
        );
        let llm = Arc::new(ScriptedLlm(std::sync::Mutex::new(
            std::collections::VecDeque::new(),
        )));
        let rt = hrn_harness::AgentRuntime::new(
            llm,
            store,
            hrn_harness::ToolRegistry::new(),
            Arc::new(hrn_edge_tools::StdWorkspaceFs),
            hrn_harness::HarnessConfig::default(),
        )
        .with_isolator(Arc::clone(&isolator));

        let wt = isolator
            .prepare(&repo.0, "worker-noshell")
            .await
            .expect("prepare");
        std::fs::write(wt.path.join("a.txt"), "edit without shell\n").expect("edit wt");
        let iso = hrn_harness::JobIsolation {
            isolator: Arc::clone(&isolator),
            worktree: wt.clone(),
            allowed_paths: Vec::new(),
            denied_paths: Vec::new(),
            config: TaskIsolationConfig {
                enabled: true,
                merge: "branch".into(),
                apply: true,
            },
            checks: vec!["cargo test".into()],
        };
        let finalized = hrn_harness::finalize_delegation_isolation(
            &rt,
            "root-noshell",
            "worker-noshell",
            &iso,
            true,
            Some(Arc::clone(&artifacts)),
            &hrn_kernel::CancelFlag::new(),
        )
        .await;
        isolator.cleanup(&wt).await.expect("cleanup");

        assert!(!finalized.checks_passed);
        assert!(
            finalized
                .notes
                .iter()
                .any(|n| n.contains("check unavailable")),
            "expected check unavailable note: {:?}",
            finalized.notes
        );
        assert_eq!(
            std::fs::read_to_string(repo.0.join("a.txt")).unwrap(),
            "hello\n"
        );
    }
}
