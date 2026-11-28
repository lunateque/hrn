//! Integration tests for Phase 1 `hrn-mux` IPC: hook-sink auth, horizontal tab-token isolation,
//! binary PTY WebSocket streaming, mux SSE events, and graceful daemon shutdown.

#![expect(
    clippy::unwrap_used,
    reason = "integration tests unwrap setup/assertions"
)]

use base64::{Engine as _, engine::general_purpose::STANDARD as B64};
use hrn_edge_http::WsEvent;
use hrn_edge_ipc::{
    AgentDriverKind, ApproveRequest, CreateSessionRequest, CreateTabRequest, DaemonBackend,
    DaemonEvent, DaemonServer, HookIngestBody, IpcClient, MuxBackend, MuxEvent, MuxEventEnvelope,
    MuxPtyAttachment, PaneSnapshotDto, PtyInputRequest, SendPromptRequest, SessionSummaryDto,
    StartTurnRequest, SubBatchRequest, SubResultDto, SubSpawnRequest, SubWaitRequest,
    SubagentPaneDto, SubagentStatus, SubagentTier, TabDto, TabStatus, ct_eq, post_hook_sync,
};
use hrn_kernel::{BoxFuture, HrnError, Result};
use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::broadcast;

struct DummyDaemonBackend;

impl DaemonBackend for DummyDaemonBackend {
    fn list_sessions(&self) -> BoxFuture<Result<Vec<SessionSummaryDto>>> {
        Box::pin(async { Ok(Vec::new()) })
    }
    fn create_session(&self, _req: CreateSessionRequest) -> BoxFuture<Result<SessionSummaryDto>> {
        Box::pin(async { Err(HrnError::Config("unused".to_owned())) })
    }
    fn start_turn(&self, _session_id: String, _req: StartTurnRequest) -> BoxFuture<Result<()>> {
        Box::pin(async { Ok(()) })
    }
    fn steer(&self, _session_id: String, _text: String) -> BoxFuture<Result<()>> {
        Box::pin(async { Ok(()) })
    }
    fn interrupt(&self, _session_id: String) -> BoxFuture<Result<()>> {
        Box::pin(async { Ok(()) })
    }
    fn approve(&self, _session_id: String, _req: ApproveRequest) -> BoxFuture<Result<()>> {
        Box::pin(async { Ok(()) })
    }
    fn subscribe(
        &self,
        _session_id: String,
    ) -> BoxFuture<Result<broadcast::Receiver<DaemonEvent>>> {
        let (tx, rx) = broadcast::channel(8);
        drop(tx);
        Box::pin(async move { Ok(rx) })
    }
}

type HookRecord = (String, Option<String>, String, String);

struct MockMuxBackend {
    hook_tokens: HashMap<String, String>,
    tab_tokens: HashMap<String, String>,
    hooks_seen: Mutex<Vec<HookRecord>>,
    inputs_seen: Mutex<Vec<Vec<u8>>>,
    resizes_seen: Mutex<Vec<(u16, u16)>>,
    pty_tx: broadcast::Sender<Vec<u8>>,
    events_tx: broadcast::Sender<MuxEventEnvelope>,
}

impl MockMuxBackend {
    fn new() -> Self {
        let mut hook_tokens = HashMap::new();
        hook_tokens.insert("tab_1".to_owned(), "hook-tok-1".to_owned());
        hook_tokens.insert("tab_2".to_owned(), "hook-tok-2".to_owned());
        let mut tab_tokens = HashMap::new();
        tab_tokens.insert("tab_1".to_owned(), "tab-tok-1".to_owned());
        tab_tokens.insert("tab_2".to_owned(), "tab-tok-2".to_owned());
        let (pty_tx, _) = broadcast::channel(32);
        let (events_tx, _) = broadcast::channel(32);
        Self {
            hook_tokens,
            tab_tokens,
            hooks_seen: Mutex::new(Vec::new()),
            inputs_seen: Mutex::new(Vec::new()),
            resizes_seen: Mutex::new(Vec::new()),
            pty_tx,
            events_tx,
        }
    }

    fn sample_tab(id: &str, index: usize) -> TabDto {
        TabDto {
            id: id.to_owned(),
            index,
            title: format!("Project {index}"),
            driver: AgentDriverKind::Hrn,
            cwd: ".".to_owned(),
            pane_id: format!("pane_{id}"),
            is_conductor: index == 0,
            status: TabStatus::Idle,
            model: None,
            cli_session_id: None,
            transcript_path: None,
            last_message: None,
            chat_history: Vec::new(),
            cols: 120,
            rows: 40,
            created_at_ms: 1,
            updated_at_ms: 1,
            exit_code: None,
            subagents: Vec::new(),
        }
    }
}

impl MuxBackend for MockMuxBackend {
    fn list_tabs(&self) -> BoxFuture<Result<Vec<TabDto>>> {
        Box::pin(async {
            Ok(vec![
                Self::sample_tab("tab_1", 1),
                Self::sample_tab("tab_2", 2),
            ])
        })
    }

    fn get_tab(&self, tab_id: String) -> BoxFuture<Result<TabDto>> {
        Box::pin(async move { Ok(Self::sample_tab(&tab_id, 1)) })
    }

    fn create_tab(&self, req: CreateTabRequest) -> BoxFuture<Result<TabDto>> {
        let tx = self.events_tx.clone();
        Box::pin(async move {
            let mut tab = Self::sample_tab("tab_3", 3);
            tab.driver = req.driver;
            let _ = tx.send(MuxEventEnvelope {
                seq: 1,
                timestamp_ms: 10,
                event: MuxEvent::TabCreated { tab: tab.clone() },
            });
            Ok(tab)
        })
    }

    fn send_prompt(&self, _tab_id: String, _req: SendPromptRequest) -> BoxFuture<Result<()>> {
        Box::pin(async { Ok(()) })
    }

    fn close_tab(&self, _tab_id: String) -> BoxFuture<Result<()>> {
        Box::pin(async { Ok(()) })
    }

    fn pane_snapshot(&self, pane_id: String) -> BoxFuture<Result<PaneSnapshotDto>> {
        Box::pin(async move {
            Ok(PaneSnapshotDto {
                pane_id,
                cols: 120,
                rows: 40,
                cursor_row: 0,
                cursor_col: 0,
                alive: true,
                screen_text: "hello mux".to_owned(),
                state_ansi_base64: B64.encode(b"hello mux"),
            })
        })
    }

    fn pane_input(&self, _pane_id: String, req: PtyInputRequest) -> BoxFuture<Result<()>> {
        let mut guard = self.inputs_seen.lock().unwrap();
        if let Some(b64) = req.data_base64
            && let Ok(raw) = B64.decode(b64)
        {
            guard.push(raw);
        } else if let Some(text) = req.text {
            guard.push(text.into_bytes());
        }
        Box::pin(async { Ok(()) })
    }

    fn pane_resize(&self, _pane_id: String, cols: u16, rows: u16) -> BoxFuture<Result<()>> {
        self.resizes_seen.lock().unwrap().push((cols, rows));
        Box::pin(async { Ok(()) })
    }

    fn attach_pane_pty(&self, _pane_id: String) -> BoxFuture<Result<MuxPtyAttachment>> {
        let rx = self.pty_tx.subscribe();
        Box::pin(async move {
            Ok(MuxPtyAttachment {
                cols: 120,
                rows: 40,
                initial_state: b"\x1b[2JINIT_SCREEN".to_vec(),
                output_rx: rx,
            })
        })
    }

    fn subscribe_mux_events(&self) -> BoxFuture<Result<broadcast::Receiver<MuxEventEnvelope>>> {
        let rx = self.events_tx.subscribe();
        Box::pin(async move { Ok(rx) })
    }

    fn verify_hook_token(&self, tab_id: &str, token: &str) -> bool {
        self.hook_tokens
            .get(tab_id)
            .is_some_and(|expected| ct_eq(expected.as_bytes(), token.as_bytes()))
    }

    fn ingest_hook(
        &self,
        tab_id: String,
        sub_id: Option<String>,
        body: HookIngestBody,
    ) -> BoxFuture<Result<()>> {
        self.hooks_seen
            .lock()
            .unwrap()
            .push((tab_id, sub_id, body.driver, body.event));
        Box::pin(async { Ok(()) })
    }

    fn verify_tab_token(&self, tab_id: &str, token: &str) -> bool {
        self.tab_tokens
            .get(tab_id)
            .is_some_and(|expected| ct_eq(expected.as_bytes(), token.as_bytes()))
    }

    fn sub_list(&self, tab_id: String) -> BoxFuture<Result<Vec<SubagentPaneDto>>> {
        Box::pin(async move {
            Ok(vec![SubagentPaneDto {
                id: "sub_01".to_owned(),
                tab_id,
                pane_id: None,
                role: "scout".to_owned(),
                runtime: "hrn".to_owned(),
                model: None,
                tier: SubagentTier::TierA,
                status: SubagentStatus::Completed,
                prompt_preview: "inspect".to_owned(),
                summary: Some("done".to_owned()),
                artifact_path: None,
                worktree_path: None,
                started_at_ms: 1,
                finished_at_ms: Some(2),
                error: None,
            }])
        })
    }

    fn sub_spawn(
        &self,
        tab_id: String,
        req: SubSpawnRequest,
    ) -> BoxFuture<Result<SubagentPaneDto>> {
        Box::pin(async move {
            Ok(SubagentPaneDto {
                id: "sub_02".to_owned(),
                tab_id,
                pane_id: None,
                role: req.role,
                runtime: "hrn".to_owned(),
                model: req.model,
                tier: SubagentTier::TierA,
                status: SubagentStatus::Running,
                prompt_preview: req.prompt,
                summary: None,
                artifact_path: None,
                worktree_path: None,
                started_at_ms: 1,
                finished_at_ms: None,
                error: None,
            })
        })
    }

    fn sub_batch(
        &self,
        _tab_id: String,
        _req: SubBatchRequest,
    ) -> BoxFuture<Result<Vec<SubagentPaneDto>>> {
        Box::pin(async { Ok(Vec::new()) })
    }

    fn sub_wait(
        &self,
        _tab_id: String,
        _req: SubWaitRequest,
    ) -> BoxFuture<Result<Vec<SubagentPaneDto>>> {
        Box::pin(async { Ok(Vec::new()) })
    }

    fn sub_result(&self, tab_id: String, sub_id: String) -> BoxFuture<Result<SubResultDto>> {
        Box::pin(async move {
            Ok(SubResultDto {
                subagent: SubagentPaneDto {
                    id: sub_id,
                    tab_id,
                    pane_id: None,
                    role: "scout".to_owned(),
                    runtime: "hrn".to_owned(),
                    model: None,
                    tier: SubagentTier::TierA,
                    status: SubagentStatus::Completed,
                    prompt_preview: "inspect".to_owned(),
                    summary: Some("ok".to_owned()),
                    artifact_path: None,
                    worktree_path: None,
                    started_at_ms: 1,
                    finished_at_ms: Some(2),
                    error: None,
                },
                artifact_content: Some("# Artifact".to_owned()),
            })
        })
    }
}

#[tokio::test]
async fn mux_hooks_horizontal_isolation_and_binary_pty_ws_roundtrip() {
    let mux = Arc::new(MockMuxBackend::new());
    let listen = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0);
    let handle = DaemonServer::bind_with_mux(
        listen,
        "admin-secret".to_owned(),
        "host-fp".to_owned(),
        Arc::new(DummyDaemonBackend),
        Some(Arc::clone(&mux) as Arc<dyn MuxBackend>),
    )
    .await
    .expect("bind daemon with mux");
    let addr = handle.addr();

    // 1. Synchronous hook-sink succeeds with matching per-tab token and rejects cross-tab token.
    let hook_url = format!("http://{addr}/api/hooks/tab_1");
    let body = HookIngestBody {
        driver: "claude".to_owned(),
        event: "Stop".to_owned(),
        payload: serde_json::json!({"last_assistant_message": "done"}),
    };
    let hook_url_clone = hook_url.clone();
    let body_clone = body.clone();
    let ok_status = tokio::task::spawn_blocking(move || {
        post_hook_sync(&hook_url_clone, "hook-tok-1", &body_clone)
    })
    .await
    .expect("join")
    .expect("valid hook token succeeds");
    assert_eq!(ok_status, 200);

    let bad_hook =
        tokio::task::spawn_blocking(move || post_hook_sync(&hook_url, "hook-tok-2", &body))
            .await
            .expect("join");
    assert!(
        bad_hook.is_err(),
        "tab_2 hook token must be rejected on tab_1"
    );
    assert_eq!(mux.hooks_seen.lock().unwrap().len(), 1);

    // 2. Horizontal isolation wall: tab_1 token can access tab_1/sub, NEVER tab_2/sub or admin /v1/mux/tabs.
    let tab1_client = IpcClient::new(addr, "tab-tok-1".to_owned(), None).expect("client");
    let subs = tab1_client
        .sub_list("tab_1")
        .await
        .expect("own tab sub list ok");
    assert_eq!(subs.len(), 1);
    let cross_err = tab1_client
        .sub_list("tab_2")
        .await
        .expect_err("cross-tab denied");
    assert!(matches!(cross_err, HrnError::Auth(_)), "got {cross_err:?}");
    let admin_err = tab1_client
        .list_tabs()
        .await
        .expect_err("tab token cannot list all tabs");
    assert!(matches!(admin_err, HrnError::Auth(_)), "got {admin_err:?}");

    // 3. Admin client can stream binary PTY WebSocket (initial state + live chunks + input + resize).
    let admin = IpcClient::new(addr, "admin-secret".to_owned(), Some("host-fp".to_owned()))
        .expect("admin client");
    let mut ws = admin
        .connect_pane_ws("pane_tab_1")
        .await
        .expect("connect ws");
    let init = tokio::time::timeout(Duration::from_secs(5), ws.next_event())
        .await
        .expect("init timeout")
        .expect("init ws event");
    assert_eq!(init, WsEvent::Binary(b"\x1b[2JINIT_SCREEN".to_vec()));

    let _ = mux.pty_tx.send(b"LIVE_BYTES".to_vec());
    let live = tokio::time::timeout(Duration::from_secs(5), ws.next_event())
        .await
        .expect("live timeout")
        .expect("live ws event");
    assert_eq!(live, WsEvent::Binary(b"LIVE_BYTES".to_vec()));

    ws.send_input(b"ls\r").await.expect("send input");
    ws.send_resize(140, 44).await.expect("send resize");
    tokio::time::sleep(Duration::from_millis(80)).await;
    assert_eq!(
        mux.inputs_seen.lock().unwrap().as_slice(),
        &[b"ls\r".to_vec()]
    );
    assert_eq!(mux.resizes_seen.lock().unwrap().as_slice(), &[(140, 44)]);
    let _ = ws.send_close().await;

    // 4. Graceful remote shutdown via POST /v1/shutdown.
    let mut shutdown_rx = handle.subscribe_shutdown();
    admin.shutdown().await.expect("shutdown call");
    let _ = tokio::time::timeout(Duration::from_secs(5), shutdown_rx.changed())
        .await
        .expect("shutdown signal");
    assert!(*shutdown_rx.borrow());
    handle.shutdown().await;
}
