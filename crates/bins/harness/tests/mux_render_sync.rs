//! `ConPTY` render-sync E2E: a client that mirrors a busy pane over the PTY WebSocket (attach,
//! reattach, resize, slow reads) must end up with the same screen as the daemon's emulator.

use hrn_edge_http::WsEvent;
use hrn_edge_ipc::{IpcClient, PtyInputRequest, TabDto, TabStatus};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

static TEST_SEQ: AtomicU64 = AtomicU64::new(1);

/// Streams agy-like output: wrapped Cyrillic paragraphs above an in-place redrawn spinner block.
const GENERATOR: &str = r#"
import os, sys, time
out = sys.stdout
words = "Бюджет внешнего сбора ограничен минимальными затратами на специализированные поисковые API. Возникает развилка: углубляться в финальный блок источников через прямые пивоты".split()
spin = "⠋⠙⠹⠸⠼⠴⠦⠧⠇⠏"
block = 0
end = time.time() + float(sys.argv[1])
n = 0
while time.time() < end:
    cols = os.get_terminal_size().columns
    if block:
        out.write("\x1b[%dA\r" % block)
    line = " ".join(words[(n + i) % len(words)] for i in range(5 + n % 40))
    out.write("\x1b[K• " + line + " ✅ " + str(n) + "\r\n")
    status = (spin[n % len(spin)] + " " + " ".join(words[: 8 + n % 12]) + " → Generating...")[: cols - 1]
    out.write("\x1b[K" + status + "\r\n")
    out.write("\x1b[K└ Tip: Press ctrl+o to expand or collapse tool details.\r\n")
    out.write("\x1b[K" + "─" * (cols - 1) + "\r\n")
    block = 3
    out.flush()
    n += 1
    time.sleep(0.004)
out.write("\r\nGEN-DONE\r\n")
out.flush()
"#;

/// Writes emoji clusters that conhost measures as one wide grapheme (VS16, ZWJ, skin tones),
/// redraws them in place, then dumps conhost's own buffer as the ground truth.
#[cfg(windows)]
const CLUSTER_GENERATOR: &str = r#"
import ctypes, sys, time
from ctypes import wintypes
k = ctypes.windll.kernel32
h = k.GetStdHandle(-11)
class COORD(ctypes.Structure): _fields_ = [("X", ctypes.c_short), ("Y", ctypes.c_short)]
class SR(ctypes.Structure): _fields_ = [("L", ctypes.c_short), ("T", ctypes.c_short), ("R", ctypes.c_short), ("B", ctypes.c_short)]
class CSBI(ctypes.Structure): _fields_ = [("size", COORD), ("cur", COORD), ("attr", wintypes.WORD), ("win", SR), ("max", COORD)]
out = sys.stdout
emoji = ["⚠️", "✏️", "⚙️", "❤️", "☑️", "👨‍💻", "✋🏽", "✅", "🇰🇿", "1️⃣"]
out.write("\x1b[2J\x1b[H")
for i in range(12):
    e = emoji[i % len(emoji)]
    out.write("row%02d %s mid%02d %s%s end%02d\r\n" % (i, e, i, e, emoji[(i + 3) % len(emoji)], i))
out.flush()
for n in range(40):
    out.write("\x1b[4A\r")
    for j in range(4):
        e = emoji[(n + j) % len(emoji)]
        out.write("\x1b[Kspin%02d %s tick%03d %s tail\r\n" % (j, e, n, e))
    out.flush()
    time.sleep(0.02)
out.write("CLUSTERS-DONE\r\n")
out.flush()
time.sleep(0.5)
info = CSBI()
k.GetConsoleScreenBufferInfo(h, ctypes.byref(info))
class CHAR_INFO(ctypes.Structure): _fields_ = [("ch", ctypes.c_wchar), ("attr", wintypes.WORD)]
width = info.win.R - info.win.L + 1
height = info.win.B - info.win.T + 1
cells = (CHAR_INFO * (width * height))()
region = SR(info.win.L, info.win.T, info.win.R, info.win.B)
k.ReadConsoleOutputW(h, cells, COORD(width, height), COORD(0, 0), ctypes.byref(region))
rows = []
for y in range(height):
    row = cells[y * width:(y + 1) * width]
    rows.append("".join(c.ch if " " < c.ch < "\x7f" else " " for c in row))
open(sys.argv[1], "w", encoding="utf-8").write("\n".join(rows))
"#;

#[expect(
    clippy::print_stderr,
    reason = "emit screen diffs during E2E runs under --nocapture"
)]
fn diag(msg: &str) {
    eprintln!("[render-sync] {msg}");
}

struct Env {
    root: PathBuf,
    work_dir: PathBuf,
    run_file: PathBuf,
    vars: BTreeMap<String, String>,
}

impl Env {
    fn hermetic() -> Result<Self, String> {
        let seq = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
        let id = format!("e2e-render-{}-{seq}", std::process::id());
        let root = std::env::temp_dir().join(format!("hrn-mux-{id}"));
        let data = root.join("localappdata");
        let work_dir = root.join("work");
        std::fs::create_dir_all(&data).map_err(|e| format!("mkdir data: {e}"))?;
        std::fs::create_dir_all(&work_dir).map_err(|e| format!("mkdir work: {e}"))?;
        let token = root.join("dummy.token");
        std::fs::write(&token, "dummy\n").map_err(|e| format!("write token: {e}"))?;
        let config = root.join("config.toml");
        let token_toml = token.to_string_lossy().replace('\\', "/");
        std::fs::write(
            &config,
            format!(
                "[[providers]]\nname = \"gw\"\nkind = \"openai_chat\"\nbase_url = \"http://127.0.0.1:1/v1\"\napi_key_file = \"{token_toml}\"\n\n[models.t]\nprovider = \"gw\"\nid = \"t\"\ncontext_window = 128000\n\n[roles]\ndefault = \"t\"\n"
            ),
        )
        .map_err(|e| format!("write config: {e}"))?;
        let run_file = data
            .join("harness")
            .join("profiles")
            .join(&id)
            .join("run.json");
        let mut vars = BTreeMap::new();
        let data_s = data.to_string_lossy().into_owned();
        vars.insert("LOCALAPPDATA".to_owned(), data_s.clone());
        vars.insert("XDG_DATA_HOME".to_owned(), data_s);
        vars.insert(
            "HRN_CONFIG".to_owned(),
            config.to_string_lossy().into_owned(),
        );
        vars.insert("HRN_PROFILE".to_owned(), id);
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
            "HRN_MUX_DRIVER",
        ] {
            vars.insert(clear.to_owned(), String::new());
        }
        Ok(Self {
            root,
            work_dir,
            run_file,
            vars,
        })
    }

    fn hrn(&self, args: &[&str]) -> Result<String, String> {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_hrn"));
        cmd.args(args).current_dir(&self.work_dir);
        for (k, v) in &self.vars {
            if v.is_empty() {
                cmd.env_remove(k);
            } else {
                cmd.env(k, v);
            }
        }
        let out = cmd
            .output()
            .map_err(|e| format!("run `hrn {}`: {e}", args.join(" ")))?;
        if !out.status.success() {
            return Err(format!(
                "`hrn {}` failed: {}",
                args.join(" "),
                String::from_utf8_lossy(&out.stderr)
            ));
        }
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    }
}

impl Drop for Env {
    fn drop(&mut self) {
        let _ = self.hrn(&["mux", "stop"]);
        for _ in 0..5 {
            if !self.root.exists() || std::fs::remove_dir_all(&self.root).is_ok() {
                break;
            }
            std::thread::sleep(Duration::from_millis(150));
        }
    }
}

/// A TUI-like mirror: one `vt100` parser per WebSocket attachment, sized like the client viewport.
struct Mirror {
    parser: Arc<Mutex<vt100::Parser>>,
    stalled: Arc<AtomicBool>,
    writer: hrn_edge_ipc::MuxPtyWsWriter,
    task: tokio::task::JoinHandle<()>,
}

impl Mirror {
    async fn attach(client: &IpcClient, pane: &str, cols: u16, rows: u16) -> Result<Self, String> {
        let stream = client
            .connect_pane_ws_sized(pane, Some((cols, rows)))
            .await
            .map_err(|e| format!("attach ws: {e}"))?;
        let (mut reader, writer) = stream.into_split();
        let parser = Arc::new(Mutex::new(hrn_edge_proc::vt::parser(rows, cols, 1000)));
        let stalled = Arc::new(AtomicBool::new(false));
        let (p, s) = (Arc::clone(&parser), Arc::clone(&stalled));
        let task = tokio::spawn(async move {
            loop {
                while s.load(Ordering::Acquire) {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
                match reader.next_event().await {
                    Ok(WsEvent::Binary(bytes)) => {
                        if let Ok(mut g) = p.lock() {
                            g.process(&bytes);
                        }
                    }
                    Ok(WsEvent::Text(_) | WsEvent::Ping(_)) => {}
                    Ok(WsEvent::Closed) | Err(_) => break,
                }
            }
        });
        Ok(Self {
            parser,
            stalled,
            writer,
            task,
        })
    }

    async fn resize(&mut self, cols: u16, rows: u16) -> Result<(), String> {
        if let Ok(mut g) = self.parser.lock() {
            g.screen_mut()
                .set_size(hrn_edge_proc::vt::dim(rows), hrn_edge_proc::vt::dim(cols));
        }
        let json = format!("{{\"type\":\"resize\",\"cols\":{cols},\"rows\":{rows}}}");
        self.writer
            .send_text(&json)
            .await
            .map_err(|e| format!("send resize: {e}"))
    }

    fn screen(&self) -> String {
        self.parser
            .lock()
            .map(|g| g.screen().contents())
            .unwrap_or_default()
    }

    async fn close(mut self) {
        let _ = self.writer.send_close().await;
        self.task.abort();
    }
}

async fn wait_idle_shell(client: &IpcClient, tab: &TabDto) -> Result<(), String> {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let t = client
            .get_tab(&tab.id)
            .await
            .map_err(|e| format!("get_tab: {e}"))?;
        if t.status == TabStatus::Idle {
            return Ok(());
        }
        if Instant::now() > deadline {
            return Err(format!("shell tab never went idle: {:?}", t.status));
        }
        tokio::time::sleep(Duration::from_millis(150)).await;
    }
}

async fn daemon_screen(client: &IpcClient, pane: &str) -> Result<String, String> {
    client
        .pane_snapshot(pane)
        .await
        .map(|s| s.screen_text)
        .map_err(|e| format!("pane_snapshot: {e}"))
}

/// Waits for `GEN-DONE` plus a quiet period, then requires the mirror to match the daemon.
async fn assert_converged(
    client: &IpcClient,
    pane: &str,
    mirror: &Mirror,
    label: &str,
) -> Result<(), String> {
    let deadline = Instant::now() + Duration::from_secs(40);
    while !daemon_screen(client, pane).await?.contains("GEN-DONE") {
        if Instant::now() > deadline {
            let screen = daemon_screen(client, pane).await?;
            return Err(format!(
                "{label}: generator never finished\n--- daemon ---\n{screen}"
            ));
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    tokio::time::sleep(Duration::from_millis(1500)).await;
    let daemon = daemon_screen(client, pane).await?;
    let local = mirror.screen();
    if daemon != local {
        diag(&format!(
            "{label}: MISMATCH\n--- daemon ---\n{daemon}\n--- client ---\n{local}\n--- end ---"
        ));
        return Err(format!(
            "{label}: client screen diverged from daemon screen"
        ));
    }
    Ok(())
}

async fn run_generator(
    client: &IpcClient,
    pane: &str,
    script: &Path,
    secs: u32,
) -> Result<(), String> {
    let path = script.to_string_lossy().replace('\\', "/");
    client
        .pane_input(
            pane,
            &PtyInputRequest {
                data_base64: None,
                text: Some(format!("cls; python -I \"{path}\" {secs}\r")),
                bracketed_paste: false,
                submit_enter: false,
            },
        )
        .await
        .map_err(|e| format!("start generator: {e}"))
}

async fn setup() -> Result<(Env, IpcClient, TabDto, PathBuf), String> {
    let env = Env::hermetic()?;
    let work = env.work_dir.to_string_lossy().into_owned();
    env.hrn(&["mux", "ws", "new", &work, "--name", "render"])?;
    let raw = env.hrn(&["mux", "new", "shell", "--workspace", "render", "--json"])?;
    let tab: TabDto = serde_json::from_str(&raw).map_err(|e| format!("parse tab: {e}"))?;
    let client = IpcClient::from_run_file(&env.run_file).map_err(|e| format!("ipc: {e}"))?;
    wait_idle_shell(&client, &tab).await?;
    let script = env.root.join("gen.py");
    std::fs::write(&script, GENERATOR).map_err(|e| format!("write generator: {e}"))?;
    Ok((env, client, tab, script))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "drives a live ConPTY shell + python; run with --ignored"]
async fn mirror_survives_reattach_during_streaming() -> Result<(), String> {
    let (_env, client, tab, script) = setup().await?;
    let mut mirror = Mirror::attach(&client, &tab.pane_id, 110, 30).await?;
    run_generator(&client, &tab.pane_id, &script, 8).await?;
    for _ in 0..12 {
        tokio::time::sleep(Duration::from_millis(500)).await;
        mirror.close().await;
        mirror = Mirror::attach(&client, &tab.pane_id, 110, 30).await?;
    }
    assert_converged(&client, &tab.pane_id, &mirror, "reattach").await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "drives a live ConPTY shell + python; run with --ignored"]
async fn mirror_survives_resize_during_streaming() -> Result<(), String> {
    let (_env, client, tab, script) = setup().await?;
    let mut mirror = Mirror::attach(&client, &tab.pane_id, 110, 30).await?;
    run_generator(&client, &tab.pane_id, &script, 8).await?;
    for (cols, rows) in [(90, 30), (130, 30), (100, 24), (120, 34), (110, 30)] {
        tokio::time::sleep(Duration::from_millis(1200)).await;
        mirror.resize(cols, rows).await?;
    }
    assert_converged(&client, &tab.pane_id, &mirror, "resize").await
}

/// ASCII cells only, so conhost's wide-cell encoding and `vt100` cluster storage compare cleanly.
#[cfg(windows)]
fn ascii_grid(screen: &vt100::Screen) -> Vec<String> {
    let (rows, cols) = hrn_edge_proc::vt::size(screen);
    (0..rows)
        .map(|r| {
            let line: String = (0..cols)
                .map(|c| {
                    screen
                        .cell(r, c)
                        .map(vt100::Cell::contents)
                        .filter(|s| {
                            s.len() == 1 && s.as_bytes().iter().all(|b| (0x21..0x7f).contains(b))
                        })
                        .and_then(|s| s.chars().next())
                        .unwrap_or(' ')
                })
                .collect();
            line.trim_end().to_owned()
        })
        .collect()
}

#[cfg(windows)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "drives a live ConPTY shell + python; run with --ignored"]
async fn emulator_matches_conhost_for_emoji_clusters() -> Result<(), String> {
    let (env, client, tab, _) = setup().await?;
    let script = env.root.join("clusters.py");
    std::fs::write(&script, CLUSTER_GENERATOR).map_err(|e| format!("write generator: {e}"))?;
    let dump = env.root.join("conhost.txt");
    let path = script.to_string_lossy().replace('\\', "/");
    let dump_s = dump.to_string_lossy().replace('\\', "/");
    let mirror = Mirror::attach(&client, &tab.pane_id, 100, 30).await?;
    client
        .pane_input(
            &tab.pane_id,
            &PtyInputRequest {
                data_base64: None,
                text: Some(format!("python -I \"{path}\" \"{dump_s}\"\r")),
                bracketed_paste: false,
                submit_enter: false,
            },
        )
        .await
        .map_err(|e| format!("start generator: {e}"))?;
    let deadline = Instant::now() + Duration::from_secs(30);
    while !dump.exists() {
        if Instant::now() > deadline {
            return Err("cluster generator never dumped the conhost buffer".to_owned());
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    tokio::time::sleep(Duration::from_millis(500)).await;
    let truth = std::fs::read_to_string(&dump).map_err(|e| format!("read dump: {e}"))?;
    let snap = client
        .pane_snapshot(&tab.pane_id)
        .await
        .map_err(|e| format!("pane_snapshot: {e}"))?;
    let mut daemon = hrn_edge_proc::vt::parser(snap.rows, snap.cols, 0);
    let state = base64::Engine::decode(
        &base64::engine::general_purpose::STANDARD,
        &snap.state_ansi_base64,
    )
    .map_err(|e| format!("decode snapshot: {e}"))?;
    daemon.process(&state);
    let marker_rows = |grid: &[String]| -> Vec<String> {
        grid.iter()
            .filter(|l| l.contains("row") || l.contains("spin") || l.contains("CLUSTERS-DONE"))
            .cloned()
            .collect()
    };
    let truth_rows: Vec<String> = truth.lines().map(|l| l.trim_end().to_owned()).collect();
    let expected = marker_rows(&truth_rows);
    let actual = marker_rows(&ascii_grid(daemon.screen()));
    let client_rows = marker_rows(
        &mirror
            .parser
            .lock()
            .map(|g| ascii_grid(g.screen()))
            .unwrap_or_default(),
    );
    mirror.close().await;
    if expected != actual || expected != client_rows {
        diag(&format!(
            "--- conhost ---\n{}\n--- daemon ---\n{}\n--- client ---\n{}",
            expected.join("\n"),
            actual.join("\n"),
            client_rows.join("\n")
        ));
        return Err("emulated screen diverged from conhost's buffer".to_owned());
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "drives a live ConPTY shell + python; run with --ignored"]
async fn mirror_survives_slow_reader_lag() -> Result<(), String> {
    let (_env, client, tab, script) = setup().await?;
    let mirror = Mirror::attach(&client, &tab.pane_id, 110, 30).await?;
    run_generator(&client, &tab.pane_id, &script, 8).await?;
    for _ in 0..3 {
        tokio::time::sleep(Duration::from_millis(700)).await;
        mirror.stalled.store(true, Ordering::Release);
        tokio::time::sleep(Duration::from_millis(1500)).await;
        mirror.stalled.store(false, Ordering::Release);
    }
    assert_converged(&client, &tab.pane_id, &mirror, "lag").await
}
