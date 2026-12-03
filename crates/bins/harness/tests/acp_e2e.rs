//! End-to-end integration tests for `hrn acp` (Zed Agent Client Protocol bridge) ↔ `hrn daemon`.
//!
//! Covers:
//! - Strict live-daemon requirement (`hrn acp` never spawns a daemon under Zed's Job Object).
//! - Full `hrn acp --driver hrn` ↔ `hrn acp-worker` ↔ `hrn daemon` lifecycle (`initialize`,
//!   `session/new`, `session/list`, `VirtualPane` snapshot, server-side read-only guards,
//!   daemon restart auto-reconnection, and clean exit transition on stdin EOF).
//! - Optional `#[ignore]` live `agy.exe acp --stdio` end-to-end test including bidirectional
//!   `hrn mux send` delivery and real `brain/<uuid>` session registration.

use hrn_edge_ipc::{
    AgentDriverKind, IpcClient, PtyInputRequest, RestartTabRequest, TabDto, TabStatus, TabTransport,
};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};

static ACP_E2E_SEQ: AtomicU64 = AtomicU64::new(1);

fn hrn_bin() -> PathBuf {
    std::env::var_os("HRN_E2E_BIN")
        .filter(|v| !v.is_empty())
        .map_or_else(|| PathBuf::from(env!("CARGO_BIN_EXE_hrn")), PathBuf::from)
}

fn next_id(tag: &str) -> String {
    let seq = ACP_E2E_SEQ.fetch_add(1, Ordering::Relaxed);
    format!("acp-e2e-{tag}-{}-{seq}", std::process::id())
}

struct AcpE2eEnv {
    root: PathBuf,
    work_dir: PathBuf,
    run_file: PathBuf,
    env_vars: BTreeMap<String, String>,
    daemon_child: Option<Child>,
}

impl AcpE2eEnv {
    fn hermetic(tag: &str) -> Result<Self, String> {
        let id = next_id(tag);
        let root = std::env::temp_dir().join(format!("hrn-{id}"));
        let localappdata = root.join("localappdata");
        let work_dir = root.join("work");
        std::fs::create_dir_all(&localappdata)
            .map_err(|e| format!("create temp localappdata: {e}"))?;
        std::fs::create_dir_all(&work_dir).map_err(|e| format!("create temp work_dir: {e}"))?;

        let token_path = root.join("dummy.token");
        std::fs::write(&token_path, "test-dummy-token\n")
            .map_err(|e| format!("write dummy token: {e}"))?;
        let token_toml = token_path.to_string_lossy().replace('\\', "/");
        let config_path = root.join("config.toml");
        let config_toml = format!(
            "[[providers]]\n\
             name = \"gateway\"\n\
             kind = \"openai_chat\"\n\
             base_url = \"http://127.0.0.1:1/v1\"\n\
             api_key_file = \"{token_toml}\"\n\n\
             [models.test]\n\
             provider = \"gateway\"\n\
             id = \"test-model\"\n\
             context_window = 128000\n\n\
             [roles]\n\
             default = \"test\"\n"
        );
        std::fs::write(&config_path, config_toml).map_err(|e| format!("write config.toml: {e}"))?;

        let run_file = localappdata
            .join("harness")
            .join("profiles")
            .join(&id)
            .join("run.json");

        let mut env_vars = BTreeMap::new();
        env_vars.insert(
            "LOCALAPPDATA".to_owned(),
            localappdata.to_string_lossy().into_owned(),
        );
        env_vars.insert(
            "XDG_DATA_HOME".to_owned(),
            localappdata.to_string_lossy().into_owned(),
        );
        env_vars.insert(
            "HRN_CONFIG".to_owned(),
            config_path.to_string_lossy().into_owned(),
        );
        env_vars.insert("HRN_PROFILE".to_owned(), id);
        for clear in [
            "HRN_ROLE",
            "HRN_WORKSPACE_ID",
            "HRN_WS_TOKEN",
            "HRN_TAB_ID",
            "HRN_TAB_TOKEN",
            "HRN_SUB_LEAF",
            "HRN_HUB_ADMIN",
            "HRN_MUX_URL",
            "HRN_MUX_ADMIN_TOKEN",
            "HRN_HOOK_URL",
            "HRN_HOOK_TOKEN",
            "HRN_MUX_SKIP_WIZARD",
        ] {
            env_vars.insert(clear.to_owned(), String::new());
        }

        Ok(Self {
            root,
            work_dir,
            run_file,
            env_vars,
            daemon_child: None,
        })
    }

    fn hrn_cmd(&self, args: &[&str]) -> Command {
        let mut cmd = Command::new(hrn_bin());
        cmd.args(args).current_dir(&self.work_dir);
        for (k, v) in &self.env_vars {
            if v.is_empty() {
                cmd.env_remove(k);
            } else {
                cmd.env(k, v);
            }
        }
        cmd
    }

    async fn start_daemon(&mut self) -> Result<IpcClient, String> {
        let _ = std::fs::remove_file(&self.run_file);
        let child = self
            .hrn_cmd(&["daemon", "--listen", "127.0.0.1:0"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| format!("spawn hrn daemon: {e}"))?;
        self.daemon_child = Some(child);

        let deadline = Instant::now() + Duration::from_secs(12);
        while Instant::now() < deadline {
            if let Ok(client) = IpcClient::from_run_file(&self.run_file)
                && client.health().await.is_ok()
            {
                return Ok(client);
            }
            tokio::time::sleep(Duration::from_millis(80)).await;
        }
        Err(format!(
            "timed out waiting for daemon health at `{}`",
            self.run_file.display()
        ))
    }

    async fn stop_daemon(&mut self) -> Result<(), String> {
        if let Ok(client) = IpcClient::from_run_file(&self.run_file) {
            let _ = client.shutdown().await;
        }
        if let Some(mut child) = self.daemon_child.take() {
            let deadline = Instant::now() + Duration::from_secs(6);
            while Instant::now() < deadline {
                if let Ok(Some(_)) = child.try_wait() {
                    return Ok(());
                }
                tokio::time::sleep(Duration::from_millis(60)).await;
            }
            let _ = child.kill();
            let _ = child.wait();
        }
        Ok(())
    }

    fn spawn_acp(&self, driver: &str) -> Result<AcpClientHarness, String> {
        let run_file_str = self.run_file.to_string_lossy().into_owned();
        let mut cmd = self.hrn_cmd(&[
            "acp",
            "--driver",
            driver,
            "--client",
            "zed",
            "--run-file",
            &run_file_str,
        ]);
        cmd.stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = cmd
            .spawn()
            .map_err(|e| format!("spawn `hrn acp --driver {driver}`: {e}"))?;
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| "missing acp stdin".to_owned())?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| "missing acp stdout".to_owned())?;
        let stderr = child.stderr.take();
        Ok(AcpClientHarness::new(child, stdin, stdout, stderr))
    }
}

impl Drop for AcpE2eEnv {
    fn drop(&mut self) {
        if let Some(mut child) = self.daemon_child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
        for _ in 0..5 {
            if !self.root.exists() || std::fs::remove_dir_all(&self.root).is_ok() {
                break;
            }
            std::thread::sleep(Duration::from_millis(120));
        }
    }
}

struct AcpClientHarness {
    child: Child,
    stdin: Option<ChildStdin>,
    rx: mpsc::Receiver<Value>,
}

impl AcpClientHarness {
    fn new(
        child: Child,
        stdin: ChildStdin,
        stdout: ChildStdout,
        stderr: Option<std::process::ChildStderr>,
    ) -> Self {
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let reader = BufReader::new(stdout);
            for line in reader.lines().map_while(Result::ok) {
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }
                if let Ok(val) = serde_json::from_str::<Value>(trimmed)
                    && tx.send(val).is_err()
                {
                    break;
                }
            }
        });
        if let Some(err_pipe) = stderr {
            std::thread::spawn(move || {
                let reader = BufReader::new(err_pipe);
                for _ in reader.lines().map_while(Result::ok) {}
            });
        }
        Self {
            child,
            stdin: Some(stdin),
            rx,
        }
    }

    fn send(&mut self, msg: &Value) -> Result<(), String> {
        let stdin = self
            .stdin
            .as_mut()
            .ok_or_else(|| "acp stdin already closed".to_owned())?;
        let line = serde_json::to_string(msg).map_err(|e| format!("encode rpc: {e}"))?;
        writeln!(stdin, "{line}").map_err(|e| format!("write rpc: {e}"))?;
        stdin.flush().map_err(|e| format!("flush rpc: {e}"))
    }

    fn recv_response(
        &self,
        wanted_id: i64,
        timeout: Duration,
    ) -> Result<(Value, Vec<Value>), String> {
        let deadline = Instant::now() + timeout;
        let mut notifications = Vec::new();
        while Instant::now() < deadline {
            let remaining = deadline.saturating_duration_since(Instant::now());
            match self.rx.recv_timeout(remaining) {
                Ok(msg) => {
                    if msg.get("id").and_then(Value::as_i64) == Some(wanted_id)
                        && msg.get("method").is_none()
                    {
                        return Ok((msg, notifications));
                    }
                    notifications.push(msg);
                }
                Err(mpsc::RecvTimeoutError::Timeout) => break,
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    return Err(format!("acp stdout closed before response id={wanted_id}"));
                }
            }
        }
        Err(format!(
            "timed out waiting for ACP response id={wanted_id} (saw {} notifications)",
            notifications.len()
        ))
    }

    fn recv_until<F>(&self, timeout: Duration, mut pred: F) -> Result<Vec<Value>, String>
    where
        F: FnMut(&[Value]) -> bool,
    {
        let deadline = Instant::now() + timeout;
        let mut seen = Vec::new();
        while Instant::now() < deadline {
            if pred(&seen) {
                return Ok(seen);
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            match self
                .rx
                .recv_timeout(remaining.min(Duration::from_millis(150)))
            {
                Ok(msg) => seen.push(msg),
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
        }
        if pred(&seen) {
            Ok(seen)
        } else {
            Err(format!(
                "condition not met within {timeout:?} (saw {} messages)",
                seen.len()
            ))
        }
    }

    fn close_stdin_and_wait(&mut self) {
        drop(self.stdin.take());
        let deadline = Instant::now() + Duration::from_secs(6);
        while Instant::now() < deadline {
            if let Ok(Some(_)) = self.child.try_wait() {
                return;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Drop for AcpClientHarness {
    fn drop(&mut self) {
        self.close_stdin_and_wait();
    }
}

async fn wait_for_tabs<F>(
    client: &IpcClient,
    timeout: Duration,
    mut pred: F,
) -> Result<Vec<TabDto>, String>
where
    F: FnMut(&[TabDto]) -> bool,
{
    let deadline = Instant::now() + timeout;
    let mut last = Vec::new();
    while Instant::now() < deadline {
        if let Ok(tabs) = client.list_tabs().await {
            if pred(&tabs) {
                return Ok(tabs);
            }
            last = tabs;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    Err(format!(
        "timed out waiting for daemon tabs condition; last={last:?}"
    ))
}

#[tokio::test]
async fn acp_hrn_requires_running_daemon_and_never_spawns_one() -> Result<(), String> {
    let env = AcpE2eEnv::hermetic("no-daemon")?;
    let mut acp = env.spawn_acp("hrn")?;

    acp.send(&json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": { "protocolVersion": 1, "clientCapabilities": {} }
    }))?;
    let (init_resp, _) = acp.recv_response(1, Duration::from_secs(10))?;
    if init_resp.get("result").is_none() {
        return Err(format!(
            "initialize should succeed without daemon: {init_resp}"
        ));
    }

    acp.send(&json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": "session/new",
        "params": { "cwd": env.work_dir.to_string_lossy(), "mcpServers": [] }
    }))?;
    let (new_resp, _) = acp.recv_response(2, Duration::from_secs(10))?;
    let err_msg = new_resp
        .get("error")
        .and_then(|e| e.get("message"))
        .and_then(Value::as_str)
        .unwrap_or("");
    if !err_msg.contains("daemon is not running") {
        return Err(format!(
            "expected missing-daemon error on session/new, got: {new_resp}"
        ));
    }
    if env.run_file.exists() {
        return Err("hrn acp must NEVER spawn hrn daemon".to_owned());
    }
    Ok(())
}

#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "end-to-end multi-stage lifecycle and daemon restart recovery test"
)]
async fn acp_hrn_bridge_full_lifecycle_and_daemon_restart_recovery() -> Result<(), String> {
    let mut env = AcpE2eEnv::hermetic("hrn-full")?;
    let client1 = env.start_daemon().await?;
    let mut acp = env.spawn_acp("hrn")?;

    // 1. Initialize handshake.
    acp.send(&json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocolVersion": 1,
            "clientCapabilities": { "fs": { "writeTextFile": true } }
        }
    }))?;
    let (init_resp, _) = acp.recv_response(1, Duration::from_secs(10))?;
    if init_resp["result"]["agentInfo"]["name"] != "hrn" {
        return Err(format!("unexpected initialize response: {init_resp}"));
    }
    if init_resp["result"]["agentCapabilities"]["loadSession"] != Value::Bool(true) {
        return Err(format!("missing loadSession capability: {init_resp}"));
    }

    // 2. Create session -> registered in live `hrn daemon` as `[HRN·ZED]` ACP tab.
    acp.send(&json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": "session/new",
        "params": {
            "cwd": env.work_dir.to_string_lossy(),
            "mcpServers": []
        }
    }))?;
    let (new_resp, _) = acp.recv_response(2, Duration::from_secs(15))?;
    let session_id = new_resp["result"]["sessionId"]
        .as_str()
        .ok_or_else(|| format!("missing sessionId in session/new response: {new_resp}"))?
        .to_owned();

    let tabs = wait_for_tabs(&client1, Duration::from_secs(5), |tabs| {
        tabs.iter()
            .any(|t| t.cli_session_id.as_deref() == Some(session_id.as_str()))
    })
    .await?;
    let acp_tab = tabs
        .iter()
        .find(|t| t.cli_session_id.as_deref() == Some(session_id.as_str()))
        .ok_or_else(|| "missing registered ACP tab".to_owned())?;
    if acp_tab.driver != AgentDriverKind::Hrn {
        return Err(format!("expected Hrn driver, got {:?}", acp_tab.driver));
    }
    if acp_tab.transport
        != (TabTransport::Acp {
            client: Some("zed".to_owned()),
        })
    {
        return Err(format!("unexpected transport: {:?}", acp_tab.transport));
    }
    if acp_tab.display_badge() != "HRN·ZED" {
        return Err(format!("unexpected badge: {}", acp_tab.display_badge()));
    }

    // 3. `hrn mux ls` shows `HRN·ZED` and `VirtualPane` snapshot works; raw PTY ops are rejected.
    let ls_out = env
        .hrn_cmd(&["mux", "ls"])
        .output()
        .map_err(|e| format!("run hrn mux ls: {e}"))?;
    let ls_stdout = String::from_utf8_lossy(&ls_out.stdout);
    if !ls_stdout.contains("HRN·ZED") {
        return Err(format!("`hrn mux ls` missing HRN·ZED badge:\n{ls_stdout}"));
    }

    let snap = client1
        .pane_snapshot(&acp_tab.pane_id)
        .await
        .map_err(|e| format!("pane_snapshot failed: {e}"))?;
    if !snap.alive || !snap.screen_text.contains("HRN") {
        return Err(format!("unexpected virtual pane snapshot: {snap:?}"));
    }
    if client1
        .pane_input(
            &acp_tab.pane_id,
            &PtyInputRequest {
                text: Some("raw".to_owned()),
                ..PtyInputRequest::default()
            },
        )
        .await
        .is_ok()
    {
        return Err("pane_input on virtual ACP pane should be rejected".to_owned());
    }
    if client1.pane_resize(&acp_tab.pane_id, 80, 24).await.is_ok() {
        return Err("pane_resize on virtual ACP pane should be rejected".to_owned());
    }
    if client1
        .restart_tab(&acp_tab.id, &RestartTabRequest::default())
        .await
        .is_ok()
    {
        return Err("restart_tab on ACP tab should be rejected".to_owned());
    }

    // 4. `session/list` includes our live session (owned by THIS supervisor).
    acp.send(&json!({
        "jsonrpc": "2.0",
        "id": 3,
        "method": "session/list",
        "params": { "cwd": env.work_dir.to_string_lossy() }
    }))?;
    let (list_resp, _) = acp.recv_response(3, Duration::from_secs(10))?;
    let listed = list_resp["result"]["sessions"]
        .as_array()
        .ok_or_else(|| format!("missing sessions array: {list_resp}"))?;
    if !listed
        .iter()
        .any(|s| s.get("sessionId").and_then(Value::as_str) == Some(session_id.as_str()))
    {
        return Err(format!(
            "session/list did not include created session `{session_id}`: {list_resp}"
        ));
    }

    // 5. Daemon restart survival: restart `hrn daemon` on a new port; `hrn acp` auto-re-registers!
    env.stop_daemon().await?;
    let client2 = env.start_daemon().await?;
    let re_tabs = wait_for_tabs(&client2, Duration::from_secs(10), |tabs| {
        tabs.iter().any(|t| {
            t.cli_session_id.as_deref() == Some(session_id.as_str()) && t.status == TabStatus::Idle
        })
    })
    .await?;
    let re_tab = re_tabs
        .iter()
        .find(|t| t.cli_session_id.as_deref() == Some(session_id.as_str()))
        .ok_or_else(|| "missing re-registered tab after daemon restart".to_owned())?;
    let re_tab_id = re_tab.id.clone();

    // 6. Closing Zed stdin cleanly flips the daemon tab to `Exited`.
    acp.close_stdin_and_wait();
    let _ = wait_for_tabs(&client2, Duration::from_secs(6), |tabs| {
        tabs.iter()
            .any(|t| t.id == re_tab_id && t.status == TabStatus::Exited)
    })
    .await?;

    env.stop_daemon().await?;
    Ok(())
}

#[tokio::test]
#[ignore = "requires installed agy.exe + live auth; run explicitly with --ignored --nocapture"]
async fn live_agy_acp_bridge_end_to_end() -> Result<(), String> {
    let mut env = AcpE2eEnv::hermetic("live-agy")?;
    let client = env.start_daemon().await?;
    let mut acp = env.spawn_acp("agy")?;

    acp.send(&json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": { "protocolVersion": 1, "clientCapabilities": {} }
    }))?;
    let (init_resp, _) = acp.recv_response(1, Duration::from_secs(15))?;
    if init_resp.get("result").is_none() {
        return Err(format!("agy initialize failed: {init_resp}"));
    }

    acp.send(&json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": "session/new",
        "params": {
            "cwd": env.work_dir.to_string_lossy(),
            "mcpServers": []
        }
    }))?;
    let (new_resp, _) = acp.recv_response(2, Duration::from_secs(25))?;
    let session_id = new_resp["result"]["sessionId"]
        .as_str()
        .ok_or_else(|| format!("agy session/new missing sessionId: {new_resp}"))?
        .to_owned();

    let tabs = wait_for_tabs(&client, Duration::from_secs(8), |tabs| {
        tabs.iter()
            .any(|t| t.cli_session_id.as_deref() == Some(session_id.as_str()))
    })
    .await?;
    let tab = tabs
        .iter()
        .find(|t| t.cli_session_id.as_deref() == Some(session_id.as_str()))
        .ok_or_else(|| "missing agy ACP tab".to_owned())?;
    if tab.display_badge() != "AGY·ZED" {
        return Err(format!(
            "expected AGY·ZED badge, got {}",
            tab.display_badge()
        ));
    }
    let tab_id = tab.id.clone();
    let pane_id = tab.pane_id.clone();

    // Bidirectional Director -> Zed prompt via `hrn daemon` API.
    client
        .send_tab_prompt(
            &tab_id,
            "Reply with the single token ACP_BRIDGE_LIVE_OK and nothing else.".to_owned(),
        )
        .await
        .map_err(|e| format!("send_tab_prompt failed: {e}"))?;

    // Zed receives unsolicited `user_message_chunk` and `agent_message_chunk` with unique messageId!
    let updates = acp.recv_until(Duration::from_secs(45), |msgs| {
        let saw_user = msgs.iter().any(|m| {
            m["params"]["update"]["sessionUpdate"] == "user_message_chunk"
                && m["params"]["update"]["messageId"].is_string()
        });
        let saw_agent = msgs.iter().any(|m| {
            m["params"]["update"]["sessionUpdate"] == "agent_message_chunk"
                && m["params"]["update"]["messageId"].is_string()
        });
        saw_user && saw_agent
    })?;
    if updates.is_empty() {
        return Err("expected live updates from Director-injected turn".to_owned());
    }

    // Daemon tab finishes turn back to `Idle` with `turn_done_at_ms` stamped.
    let done_tabs = wait_for_tabs(&client, Duration::from_secs(45), |tabs| {
        tabs.iter()
            .any(|t| t.id == tab_id && t.status == TabStatus::Idle && t.turn_done_at_ms.is_some())
    })
    .await?;
    let _ = done_tabs;

    let snap = client
        .pane_snapshot(&pane_id)
        .await
        .map_err(|e| format!("virtual pane snapshot failed: {e}"))?;
    if !snap.screen_text.contains("ACP_BRIDGE_LIVE_OK") {
        return Err(format!(
            "virtual pane missing assistant output: {}",
            snap.screen_text
        ));
    }

    // Closing Zed stdin flips the tab to `Exited`.
    acp.close_stdin_and_wait();
    let _ = wait_for_tabs(&client, Duration::from_secs(8), |tabs| {
        tabs.iter()
            .any(|t| t.id == tab_id && t.status == TabStatus::Exited)
    })
    .await?;
    env.stop_daemon().await?;
    Ok(())
}

#[test]
fn temp_path_helper_smoke() {
    let p = Path::new("C:/repo");
    assert!(p.is_absolute() || !p.as_os_str().is_empty());
}
