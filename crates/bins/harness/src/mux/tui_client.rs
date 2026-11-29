//! Async-to-sync daemon bridge powering the fullscreen `hrn-mux` TUI.
//!
//! Spawns a background SSE subscriber (`GET /v1/mux/events`) and manages one swappable RFC 6455
//! binary PTY WebSocket (`/v1/mux/panes/{pane_id}/ws`) for the currently focused pane, feeding
//! updates into [`hrn_tui::run_mux_tui`] over [`hrn_tui::mux_channel`].

use crate::term::out;
use hrn_edge_http::WsEvent;
use hrn_edge_ipc::{
    CreateTabRequest, CreateWorkspaceRequest, IpcClient, MuxConfigDto, PtyWsControl, SubResultDto,
    TabDto, WorkspaceDto,
};
use hrn_kernel::{HrnError, Result};
use hrn_tui::{
    MuxExitAction, MuxTuiOptions, MuxUiBackend, MuxUiSender, MuxUiUpdate, mux_channel, run_mux_tui,
};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::runtime::Handle;
use tokio::sync::mpsc as tokio_mpsc;
use tokio::task::JoinHandle;

const SSE_BACKOFF_INITIAL: Duration = Duration::from_millis(250);
const SSE_BACKOFF_MAX: Duration = Duration::from_secs(3);
const PTY_WRITE_COALESCE_MAX_BYTES: usize = 16 * 1024;

enum PtyWsCmd {
    Bytes(Vec<u8>),
    Resize(u16, u16),
    Pong(Vec<u8>),
}

struct ActivePtyHandle {
    pane_id: String,
    cmd_tx: tokio_mpsc::UnboundedSender<PtyWsCmd>,
    reader_task: JoinHandle<()>,
    writer_task: JoinHandle<()>,
}

impl ActivePtyHandle {
    fn abort(self) {
        self.reader_task.abort();
        self.writer_task.abort();
    }
}

struct IpcMuxUiBackend {
    client: Arc<IpcClient>,
    rt: Handle,
    ui_tx: MuxUiSender,
    active_pty: Mutex<Option<ActivePtyHandle>>,
}

impl IpcMuxUiBackend {
    fn new(client: Arc<IpcClient>, rt: Handle, ui_tx: MuxUiSender) -> Self {
        Self {
            client,
            rt,
            ui_tx,
            active_pty: Mutex::new(None),
        }
    }

    fn detach_locked(&self) {
        let mut guard = self
            .active_pty
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(active) = guard.take() {
            active.abort();
        }
    }
}

impl Drop for IpcMuxUiBackend {
    fn drop(&mut self) {
        self.detach_locked();
    }
}

impl MuxUiBackend for IpcMuxUiBackend {
    fn get_config(&self) -> std::result::Result<MuxConfigDto, String> {
        self.rt
            .block_on(self.client.get_mux_config())
            .map_err(|e| e.to_string())
    }

    fn update_config(&self, cfg: MuxConfigDto) -> std::result::Result<MuxConfigDto, String> {
        self.rt
            .block_on(self.client.update_mux_config(&cfg))
            .map_err(|e| e.to_string())
    }

    fn list_workspaces(&self) -> std::result::Result<Vec<WorkspaceDto>, String> {
        self.rt
            .block_on(self.client.list_workspaces())
            .map_err(|e| e.to_string())
    }

    fn create_workspace(
        &self,
        req: CreateWorkspaceRequest,
    ) -> std::result::Result<WorkspaceDto, String> {
        self.rt
            .block_on(self.client.create_workspace(&req))
            .map_err(|e| e.to_string())
    }

    fn rename_workspace(
        &self,
        workspace_id: &str,
        name: String,
    ) -> std::result::Result<WorkspaceDto, String> {
        self.rt
            .block_on(self.client.rename_workspace(workspace_id, name))
            .map_err(|e| e.to_string())
    }

    fn close_workspace(&self, workspace_id: &str) -> std::result::Result<(), String> {
        self.rt
            .block_on(self.client.close_workspace(workspace_id))
            .map_err(|e| e.to_string())
    }

    fn list_tabs(&self) -> std::result::Result<Vec<TabDto>, String> {
        self.rt
            .block_on(self.client.list_tabs())
            .map_err(|e| e.to_string())
    }

    fn create_tab(&self, req: CreateTabRequest) -> std::result::Result<TabDto, String> {
        self.rt
            .block_on(self.client.create_tab(&req))
            .map_err(|e| e.to_string())
    }

    fn rename_tab(&self, tab_id: &str, title: String) -> std::result::Result<TabDto, String> {
        self.rt
            .block_on(self.client.rename_tab(tab_id, title))
            .map_err(|e| e.to_string())
    }

    fn send_prompt(&self, tab_id: &str, prompt: String) -> std::result::Result<(), String> {
        self.rt
            .block_on(self.client.send_tab_prompt(tab_id, prompt))
            .map_err(|e| e.to_string())
    }

    fn close_tab(&self, tab_id: &str) -> std::result::Result<(), String> {
        self.rt
            .block_on(self.client.close_tab(tab_id))
            .map_err(|e| e.to_string())
    }

    fn attach_pane(&self, pane_id: &str, cols: u16, rows: u16) -> std::result::Result<(), String> {
        self.detach_locked();

        let client = Arc::clone(&self.client);
        let pane = pane_id.to_owned();
        let stream = self
            .rt
            .block_on(async move {
                // Pass viewport dimensions on the WS upgrade URI so the daemon resizes ConPTY
                // before capturing the initial snapshot in a single loopback round-trip.
                client
                    .connect_pane_ws_sized(&pane, Some((cols, rows)))
                    .await
            })
            .map_err(|e| e.to_string())?;

        let (mut reader, writer) = stream.into_split();
        let (cmd_tx, cmd_rx) = tokio_mpsc::unbounded_channel::<PtyWsCmd>();
        let writer_task = self.rt.spawn(run_pty_ws_writer(writer, cmd_rx));

        let reader_tx = self.ui_tx.clone();
        let pong_tx = cmd_tx.clone();
        let reader_pane = pane_id.to_owned();
        let reader_task = self.rt.spawn(async move {
            loop {
                match reader.next_event().await {
                    Ok(WsEvent::Binary(bytes)) => {
                        if !bytes.is_empty()
                            && reader_tx
                                .send(MuxUiUpdate::PtyBytes {
                                    pane_id: reader_pane.clone(),
                                    bytes,
                                })
                                .is_err()
                        {
                            break;
                        }
                    }
                    Ok(WsEvent::Ping(payload)) => {
                        let _ = pong_tx.send(PtyWsCmd::Pong(payload));
                    }
                    Ok(WsEvent::Text(_)) => {}
                    Ok(WsEvent::Closed) | Err(_) => {
                        let _ = reader_tx.send(MuxUiUpdate::PtyClosed {
                            pane_id: reader_pane,
                        });
                        break;
                    }
                }
            }
        });

        let mut guard = self
            .active_pty
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *guard = Some(ActivePtyHandle {
            pane_id: pane_id.to_owned(),
            cmd_tx,
            reader_task,
            writer_task,
        });
        Ok(())
    }

    fn detach_pane(&self) {
        self.detach_locked();
    }

    fn send_pty_bytes(&self, pane_id: &str, data: Vec<u8>) -> std::result::Result<(), String> {
        if data.is_empty() {
            return Ok(());
        }
        let guard = self
            .active_pty
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(active) = guard.as_ref().filter(|a| a.pane_id == pane_id) else {
            return Err(format!("pane `{pane_id}` is not attached"));
        };
        active
            .cmd_tx
            .send(PtyWsCmd::Bytes(data))
            .map_err(|_| format!("PTY stream for `{pane_id}` closed"))
    }

    fn resize_pty(&self, pane_id: &str, cols: u16, rows: u16) -> std::result::Result<(), String> {
        let guard = self
            .active_pty
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(active) = guard.as_ref().filter(|a| a.pane_id == pane_id) {
            let _ = active.cmd_tx.send(PtyWsCmd::Resize(cols, rows));
        }
        Ok(())
    }

    fn sub_result(&self, tab_id: &str, sub_id: &str) -> std::result::Result<SubResultDto, String> {
        self.rt
            .block_on(self.client.sub_result(tab_id, sub_id))
            .map_err(|e| e.to_string())
    }

    fn shutdown_daemon(&self) -> std::result::Result<(), String> {
        self.rt
            .block_on(self.client.shutdown())
            .map_err(|e| e.to_string())
    }
}

async fn run_pty_ws_writer<W: tokio::io::AsyncWrite + Unpin>(
    mut writer: hrn_edge_http::WsCodecWriter<W>,
    mut cmd_rx: tokio_mpsc::UnboundedReceiver<PtyWsCmd>,
) {
    let mut pending: Option<PtyWsCmd> = None;
    loop {
        let cmd = match pending.take() {
            Some(cmd) => cmd,
            None => match cmd_rx.recv().await {
                Some(cmd) => cmd,
                None => break,
            },
        };
        let res = match cmd {
            PtyWsCmd::Bytes(mut bytes) => {
                while bytes.len() < PTY_WRITE_COALESCE_MAX_BYTES {
                    match cmd_rx.try_recv() {
                        Ok(PtyWsCmd::Bytes(more)) => bytes.extend_from_slice(&more),
                        Ok(other) => {
                            pending = Some(other);
                            break;
                        }
                        Err(_) => break,
                    }
                }
                writer.send_binary(&bytes).await
            }
            PtyWsCmd::Resize(c, r) => {
                match serde_json::to_string(&PtyWsControl::Resize { cols: c, rows: r }) {
                    Ok(json) => writer.send_text(&json).await,
                    Err(_) => Ok(()),
                }
            }
            PtyWsCmd::Pong(payload) => writer.send_pong(&payload).await,
        };
        if res.is_err() {
            break;
        }
    }
    let _ = writer.send_close().await;
}

/// Launch the fullscreen interactive `hrn-mux` TUI connected to `client`.
pub(crate) async fn run_mux_tui_client(client: IpcClient, default_cwd: PathBuf) -> Result<()> {
    let client = Arc::new(client);
    let rt = Handle::current();
    let (ui_tx, ui_rx) = mux_channel();

    let sse_client = Arc::clone(&client);
    let sse_tx = ui_tx.clone();
    let sse_task = tokio::spawn(async move {
        let mut backoff = SSE_BACKOFF_INITIAL;
        loop {
            match sse_client.subscribe_mux_events().await {
                Ok(mut stream) => {
                    backoff = SSE_BACKOFF_INITIAL;
                    while let Ok(Some(env)) = stream.next_event().await {
                        if sse_tx.send(MuxUiUpdate::MuxEvent(Box::new(env))).is_err() {
                            return;
                        }
                    }
                }
                Err(err) => {
                    if sse_tx
                        .send(MuxUiUpdate::Error(format!(
                            "daemon event stream reconnecting: {err}"
                        )))
                        .is_err()
                    {
                        return;
                    }
                }
            }
            tokio::time::sleep(backoff).await;
            backoff = (backoff * 2).min(SSE_BACKOFF_MAX);
            if let Ok(cfg) = sse_client.get_mux_config().await
                && sse_tx
                    .send(MuxUiUpdate::ConfigSnapshot(Box::new(cfg)))
                    .is_err()
            {
                return;
            }
            if let Ok(workspaces) = sse_client.list_workspaces().await
                && sse_tx
                    .send(MuxUiUpdate::WorkspacesSnapshot(workspaces))
                    .is_err()
            {
                return;
            }
            if let Ok(tabs) = sse_client.list_tabs().await
                && sse_tx.send(MuxUiUpdate::TabsSnapshot(tabs)).is_err()
            {
                return;
            }
        }
    });

    let backend = IpcMuxUiBackend::new(client, rt, ui_tx);
    let action = tokio::task::spawn_blocking(move || {
        run_mux_tui(&backend, &ui_rx, MuxTuiOptions { default_cwd })
    })
    .await
    .map_err(|e| HrnError::Internal(format!("mux TUI task panicked: {e}")))?
    .map_err(|e| HrnError::Io(format!("mux TUI terminal error: {e}")))?;

    sse_task.abort();

    if action == MuxExitAction::DaemonStopped {
        out("hrn daemon stopped\n");
    }
    Ok(())
}
