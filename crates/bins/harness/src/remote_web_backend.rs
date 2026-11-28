//! Multi-session [`MobileWebBackend`] backed directly by `AgentRuntime` + `SessionStore`,
//! powering `hrn remote pair` (`hrn remote web`).

use super::host_display_name;
use crate::session_hub::{SessionHub, TurnIoOptions, load_session_transcript, session_summary_dto};
use hrn_edge_ipc::{
    CreateSessionRequest, DaemonEvent, MobileApproveRequest, MobileAskAnswerRequest,
    MobileHostInfo, MobileWebBackend, SessionSummaryDto, SessionTranscriptDto, StartTurnRequest,
};
use hrn_harness::AgentRuntime;
use hrn_kernel::{BoxFuture, HrnError, Result, SessionStore};
use std::path::PathBuf;
use std::sync::Arc;
use tokio::sync::broadcast;

/// Multi-session [`MobileWebBackend`] backed directly by `AgentRuntime` + `SessionStore`.
pub(crate) struct RuntimeMobileBackend {
    runtime: AgentRuntime,
    store: Arc<dyn SessionStore>,
    default_cwd: PathBuf,
    models: Vec<String>,
    host_name: String,
    hub: SessionHub,
}

impl RuntimeMobileBackend {
    pub(crate) fn new(
        runtime: AgentRuntime,
        store: Arc<dyn SessionStore>,
        default_cwd: PathBuf,
        models: Vec<String>,
    ) -> Self {
        Self {
            runtime,
            store,
            default_cwd,
            models,
            host_name: host_display_name(),
            hub: SessionHub::new(),
        }
    }
}

impl MobileWebBackend for RuntimeMobileBackend {
    fn host_info(&self) -> MobileHostInfo {
        MobileHostInfo {
            host_name: self.host_name.clone(),
            mode: "daemon".to_owned(),
            active_session_id: None,
            models: self.models.clone(),
            version: env!("CARGO_PKG_VERSION").to_owned(),
        }
    }

    fn list_sessions(&self) -> BoxFuture<Result<Vec<SessionSummaryDto>>> {
        self.hub.list_sessions(&self.store)
    }

    fn create_session(&self, req: CreateSessionRequest) -> BoxFuture<Result<SessionSummaryDto>> {
        let runtime = self.runtime.clone();
        let default_cwd = self.default_cwd.clone();
        Box::pin(async move {
            let raw_cwd = req.cwd.trim();
            let cwd = if raw_cwd.is_empty() || raw_cwd == "." {
                default_cwd
            } else {
                PathBuf::from(raw_cwd)
            };
            if !cwd.is_dir() {
                return Err(HrnError::Config(format!(
                    "`cwd` is not a directory: {}",
                    cwd.display()
                )));
            }
            let title = if req.title.trim().is_empty() {
                "mobile session".to_owned()
            } else {
                req.title
            };
            let meta = runtime.create_session(
                title,
                &cwd,
                req.model,
                req.thinking,
                req.permission_mode,
            )?;
            Ok(session_summary_dto(meta, false))
        })
    }

    fn session_transcript(&self, session_id: &str) -> BoxFuture<Result<SessionTranscriptDto>> {
        let store = Arc::clone(&self.store);
        let chan = self.hub.channel(session_id);
        let sid = session_id.to_owned();
        Box::pin(async move {
            load_session_transcript(
                store.as_ref(),
                &sid,
                chan.control.is_running(),
                chan.prompts.pending_approvals(),
                chan.prompts.pending_asks(),
            )
        })
    }

    fn start_turn(&self, session_id: String, req: StartTurnRequest) -> BoxFuture<Result<()>> {
        let runtime = self.runtime.clone();
        let store = Arc::clone(&self.store);
        let chan = self.hub.channel(&session_id);
        Box::pin(async move {
            if store.get_session(&session_id)?.is_none() {
                return Err(HrnError::Store(format!("unknown session `{session_id}`")));
            }
            let io = chan.build_turn_io(
                &session_id,
                TurnIoOptions {
                    auto_approve: req.auto_approve,
                    fail_closed_without_subscribers: false,
                    enable_ask: true,
                },
            );
            tokio::spawn(async move {
                let _ = runtime
                    .run_turn(&session_id, &req.prompt, &chan.control, io)
                    .await;
            });
            Ok(())
        })
    }

    fn steer(&self, session_id: String, text: String) -> BoxFuture<Result<()>> {
        self.hub.steer(&session_id, text);
        Box::pin(async { Ok(()) })
    }

    fn interrupt(&self, session_id: String) -> BoxFuture<Result<()>> {
        self.hub.interrupt(&session_id);
        Box::pin(async { Ok(()) })
    }

    fn approve(&self, session_id: String, req: MobileApproveRequest) -> BoxFuture<Result<()>> {
        let res = self.hub.approve_mobile(&session_id, req);
        Box::pin(async move { res })
    }

    fn answer_ask(&self, session_id: String, req: MobileAskAnswerRequest) -> BoxFuture<Result<()>> {
        let res = self.hub.answer_ask_mobile(&session_id, &req);
        Box::pin(async move { res })
    }

    fn subscribe(&self, session_id: String) -> BoxFuture<Result<broadcast::Receiver<DaemonEvent>>> {
        self.hub.subscribe(&self.store, session_id)
    }
}
