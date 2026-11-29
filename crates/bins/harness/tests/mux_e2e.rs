//! End-to-end `ConPTY` integration tests for bare `hrn` fullscreen `hrn-mux`, CLI guards,
//! daemon startup/shutdown lifecycle, and live external agent drivers (`claude`, `codex`, `agy`).

use hrn_edge_ipc::{AgentDriverKind, IpcClient, TabDto, TabStatus, WorkspaceDto, read_run_file};
use hrn_edge_proc::{PtyPane, PtyPaneConfig};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

static TEST_SEQ: AtomicU64 = AtomicU64::new(1);

#[expect(
    clippy::print_stderr,
    reason = "emit live ConPTY screen diagnostics during E2E runs under --nocapture"
)]
fn diag(msg: &str) {
    eprintln!("[mux-e2e] {msg}");
}

fn hrn_bin() -> PathBuf {
    std::env::var_os("HRN_E2E_BIN")
        .filter(|v| !v.is_empty())
        .map_or_else(|| PathBuf::from(env!("CARGO_BIN_EXE_hrn")), PathBuf::from)
}

fn next_unique_id(tag: &str) -> String {
    let seq = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    format!("e2e-{tag}-{pid}-{seq}")
}

fn resolve_real_data_dir() -> Result<PathBuf, String> {
    let nonempty = |key: &str| {
        std::env::var(key)
            .ok()
            .filter(|s| !s.trim().is_empty())
            .map(PathBuf::from)
    };
    if let Some(base) = nonempty("LOCALAPPDATA").or_else(|| nonempty("XDG_DATA_HOME")) {
        return Ok(base.join("harness"));
    }
    let home = nonempty("USERPROFILE")
        .or_else(|| nonempty("HOME"))
        .ok_or_else(|| "cannot resolve user home directory for live E2E profile".to_owned())?;
    Ok(home.join(".local").join("share").join("harness"))
}

struct E2eEnv {
    work_dir: PathBuf,
    run_file: PathBuf,
    config_path: Option<PathBuf>,
    cleanup_dirs: Vec<PathBuf>,
    env_vars: BTreeMap<String, String>,
    remove_vars: Vec<String>,
}

impl E2eEnv {
    fn hermetic(tag: &str) -> Result<Self, String> {
        let id = next_unique_id(tag);
        let root = std::env::temp_dir().join(format!("hrn-mux-{id}"));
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
        std::fs::write(&config_path, config_toml)
            .map_err(|e| format!("write hermetic config.toml: {e}"))?;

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
            "HRN_TAB_ID",
            "HRN_TAB_TOKEN",
            "HRN_SUB_LEAF",
            "HRN_HUB_ADMIN",
            "HRN_MUX_URL",
            "HRN_MUX_ADMIN_TOKEN",
        ] {
            env_vars.insert(clear.to_owned(), String::new());
        }

        Ok(Self {
            work_dir,
            run_file,
            config_path: Some(config_path),
            cleanup_dirs: vec![root],
            env_vars,
            remove_vars: Vec::new(),
        })
    }

    fn live_profile(tag: &str) -> Result<Self, String> {
        let id = next_unique_id(tag);
        let work_dir = std::env::temp_dir().join(format!("hrn-live-{id}"));
        std::fs::create_dir_all(&work_dir).map_err(|e| format!("create live work_dir: {e}"))?;

        let profile_dir = resolve_real_data_dir()?.join("profiles").join(&id);
        let run_file = profile_dir.join("run.json");

        let mut env_vars = BTreeMap::new();
        env_vars.insert("HRN_PROFILE".to_owned(), id);
        for clear in [
            "HRN_TAB_ID",
            "HRN_TAB_TOKEN",
            "HRN_SUB_LEAF",
            "HRN_HUB_ADMIN",
            "HRN_MUX_URL",
            "HRN_MUX_ADMIN_TOKEN",
        ] {
            env_vars.insert(clear.to_owned(), String::new());
        }

        let cleanup_dirs = vec![work_dir.clone(), profile_dir];
        Ok(Self {
            work_dir,
            run_file,
            config_path: None,
            cleanup_dirs,
            env_vars,
            remove_vars: vec![
                "HRN_CODEX_BIN".to_owned(),
                "HRN_CLAUDE_BIN".to_owned(),
                "HRN_AGY_BIN".to_owned(),
            ],
        })
    }

    fn hrn_cmd(&self, args: &[&str]) -> Command {
        let mut cmd = Command::new(hrn_bin());
        cmd.args(args).current_dir(&self.work_dir);
        for key in &self.remove_vars {
            cmd.env_remove(key);
        }
        for (k, v) in &self.env_vars {
            if v.is_empty() {
                cmd.env_remove(k);
            } else {
                cmd.env(k, v);
            }
        }
        cmd
    }

    fn run_hrn(&self, args: &[&str]) -> Result<Output, String> {
        self.hrn_cmd(args)
            .output()
            .map_err(|e| format!("execute `hrn {}`: {e}", args.join(" ")))
    }

    fn run_hrn_ok(&self, args: &[&str]) -> Result<String, String> {
        let out = self.run_hrn(args)?;
        let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
        let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
        if !out.status.success() {
            return Err(format!(
                "`hrn {}` failed (status={:?})\nstdout:\n{stdout}\nstderr:\n{stderr}",
                args.join(" "),
                out.status.code()
            ));
        }
        Ok(stdout)
    }

    fn spawn_bare_tui(&self, cols: u16, rows: u16) -> Result<PtyPane, String> {
        let mut cfg = PtyPaneConfig::new(hrn_bin().to_string_lossy().into_owned(), &self.work_dir);
        cfg.cols = cols;
        cfg.rows = rows;
        cfg.reply_queries = true;
        cfg.env.clone_from(&self.env_vars);
        PtyPane::spawn(cfg).map_err(|e| format!("spawn bare `hrn` in PtyPane: {e}"))
    }

    fn ipc_client(&self) -> Result<IpcClient, String> {
        IpcClient::from_run_file(&self.run_file)
            .map_err(|e| format!("connect IPC from `{}`: {e}", self.run_file.display()))
    }
}

impl Drop for E2eEnv {
    fn drop(&mut self) {
        let _ = self.hrn_cmd(&["mux", "stop"]).output();
        for dir in &self.cleanup_dirs {
            for _ in 0..5 {
                if !dir.exists() || std::fs::remove_dir_all(dir).is_ok() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(120));
            }
        }
    }
}

async fn wait_for_screen<F>(
    pane: &PtyPane,
    timeout: Duration,
    label: &str,
    mut pred: F,
) -> Result<String, String>
where
    F: FnMut(&str) -> bool,
{
    let deadline = Instant::now() + timeout;
    loop {
        let text = pane.screen_text();
        if pred(&text) {
            return Ok(text);
        }
        if Instant::now() >= deadline {
            return Err(format!(
                "timed out after {timeout:?} waiting for `{label}`.\n--- screen ---\n{text}\n--- end ---"
            ));
        }
        tokio::time::sleep(Duration::from_millis(80)).await;
    }
}

async fn wait_for_tab_status(
    client: &IpcClient,
    tab_id: &str,
    timeout: Duration,
    label: &str,
    pred: impl Fn(&TabDto) -> bool,
) -> Result<TabDto, String> {
    let deadline = Instant::now() + timeout;
    loop {
        let tab = client
            .get_tab(tab_id)
            .await
            .map_err(|e| format!("get_tab `{tab_id}`: {e}"))?;
        if pred(&tab) {
            return Ok(tab);
        }
        if matches!(tab.status, TabStatus::Exited | TabStatus::Error) {
            let screen = client
                .pane_snapshot(&tab.pane_id)
                .await
                .map_or_else(|_| String::new(), |s| s.screen_text);
            return Err(format!(
                "tab `{tab_id}` ({}) died early with status={:?}, exit_code={:?} while waiting for `{label}`.\n--- pane screen ---\n{screen}\n--- end ---",
                tab.driver, tab.status, tab.exit_code
            ));
        }
        if Instant::now() >= deadline {
            let screen = client
                .pane_snapshot(&tab.pane_id)
                .await
                .map_or_else(|_| String::new(), |s| s.screen_text);
            return Err(format!(
                "timed out after {timeout:?} waiting for tab `{tab_id}` `{label}` (status={:?}).\n--- pane screen ---\n{screen}\n--- end ---",
                tab.status
            ));
        }
        tokio::time::sleep(Duration::from_millis(150)).await;
    }
}

async fn wait_for_file_gone(path: &Path, timeout: Duration) -> Result<(), String> {
    let deadline = Instant::now() + timeout;
    while path.exists() {
        if Instant::now() >= deadline {
            return Err(format!(
                "expected `{}` to be removed within {timeout:?}",
                path.display()
            ));
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    Ok(())
}

#[tokio::test]
async fn bare_hrn_tui_conpty_full_lifecycle() -> Result<(), String> {
    let env = E2eEnv::hermetic("tui")?;

    // 1. Launch bare `hrn` directly in a real 120x36 ConPTY — verifies auto-bootstrap,
    //    auto-created default workspace, and immediate attached live `hrn` session (`PTY` + `[HRN]`).
    let tui = env.spawn_bare_tui(120, 36)?;
    wait_for_screen(
        &tui,
        Duration::from_secs(25),
        "auto-launched hrn session",
        |s| {
            s.contains("SPACES")
                && s.contains("SESSIONS")
                && s.contains("PTY")
                && s.contains("[HRN]")
                && s.contains("[IDLE]")
                && s.contains('❯')
        },
    )
    .await?;

    let client = env.ipc_client()?;
    let workspaces = client
        .list_workspaces()
        .await
        .map_err(|e| format!("list_workspaces after startup: {e}"))?;
    assert_eq!(workspaces.len(), 1, "expected 1 auto-created workspace");
    let ws_id = workspaces
        .first()
        .ok_or_else(|| "missing auto-created workspace".to_owned())?
        .id
        .clone();
    let initial_tabs = client
        .list_tabs()
        .await
        .map_err(|e| format!("list_tabs after startup: {e}"))?;
    assert_eq!(initial_tabs.len(), 1, "expected 1 auto-created hrn tab");
    let initial_hrn = initial_tabs
        .first()
        .ok_or_else(|| "missing auto-created hrn tab".to_owned())?;
    assert_eq!(initial_hrn.index, 1);
    assert_eq!(initial_hrn.driver, AgentDriverKind::Hrn);
    assert_eq!(initial_hrn.workspace_id.as_deref(), Some(ws_id.as_str()));

    // 2. Drive the auto-opened `hrn` PTY directly (`/help\r`) without leaving PTY mode!
    tui.write_input(b"/help\r")
        .map_err(|e| format!("write `/help` into auto-attached hrn PTY: {e}"))?;
    wait_for_screen(&tui, Duration::from_secs(10), "hrn /help output", |s| {
        s.contains("/clear") || s.contains("/model") || s.contains("/exit")
    })
    .await?;

    // 3. Test `Ctrl+b t` right from Attached PTY to quick-open a companion Shell tab (#2) in the same workspace.
    verify_prefix_quick_shell_and_switch(&client, &ws_id, &tui).await?;

    // 4. Verify New Session modal (`n`) defaults to `[hrn]` first, then dismiss via `Esc`.
    tui.write_input(b"n")
        .map_err(|e| format!("write `n` to inspect modal default: {e}"))?;
    wait_for_screen(
        &tui,
        Duration::from_secs(5),
        "new session modal defaults to hrn",
        |s| s.contains("New Session") && s.contains("[hrn]") && s.contains("shell"),
    )
    .await?;
    tui.write_input(b"\x1b")
        .map_err(|e| format!("write Esc to close new session modal: {e}"))?;
    wait_for_screen(&tui, Duration::from_secs(5), "modal dismissed", |s| {
        !s.contains("New Session") && s.contains("NAV")
    })
    .await?;

    // 5. Spawn Tab #0 Conductor via `0`, cycle Full->Compact->Hidden->Full sidebar, detach, reattach (lands in PTY!), and stop.
    verify_conductor_detach_reattach_and_stop(&env, &client, &tui).await?;
    diag("bare_hrn_tui_conpty_full_lifecycle PASSED");
    Ok(())
}

async fn verify_prefix_quick_shell_and_switch(
    client: &IpcClient,
    ws_id: &str,
    tui: &PtyPane,
) -> Result<(), String> {
    tui.write_input(b"\x02")
        .map_err(|e| format!("write Ctrl+b prefix: {e}"))?;
    wait_for_screen(tui, Duration::from_secs(5), "Ctrl+b PREFIX pill", |s| {
        s.contains("PREFIX")
    })
    .await?;
    tui.write_input(b"t")
        .map_err(|e| format!("write `t` for quick shell: {e}"))?;
    wait_for_screen(tui, Duration::from_secs(15), "attached shell tab", |s| {
        s.contains("PTY") && !s.contains("PREFIX") && s.contains("[SH]")
    })
    .await?;

    let tabs = client
        .list_tabs()
        .await
        .map_err(|e| format!("list_tabs after Ctrl+b t: {e}"))?;
    assert_eq!(tabs.len(), 2, "expected 2 tabs in active workspace");
    let shell_tab = tabs
        .iter()
        .find(|t| t.driver == AgentDriverKind::Shell)
        .ok_or_else(|| "missing shell tab #2".to_owned())?
        .clone();
    assert_eq!(shell_tab.index, 2);
    assert_eq!(shell_tab.workspace_id.as_deref(), Some(ws_id));
    wait_for_tab_status(
        client,
        &shell_tab.id,
        Duration::from_secs(20),
        "shell tab Idle",
        |t| t.status == TabStatus::Idle,
    )
    .await?;

    // Cycle back to tab #1 (`hrn`) via `Ctrl+b [`, then switch to NAV via F12.
    tui.write_input(b"\x02")
        .map_err(|e| format!("write Ctrl+b prefix for prev tab: {e}"))?;
    wait_for_screen(
        tui,
        Duration::from_secs(5),
        "Ctrl+b PREFIX before `[`",
        |s| s.contains("PREFIX"),
    )
    .await?;
    tui.write_input(b"[")
        .map_err(|e| format!("write `[` to cycle back to hrn: {e}"))?;
    wait_for_screen(
        tui,
        Duration::from_secs(5),
        "switched back to hrn in PTY",
        |s| s.contains("PTY") && !s.contains("PREFIX") && s.contains("[HRN]"),
    )
    .await?;

    tui.write_input(b"\x1b[24~")
        .map_err(|e| format!("write F12 detach to NAV: {e}"))?;
    wait_for_screen(tui, Duration::from_secs(5), "return to NAV via F12", |s| {
        s.contains("NAV") && s.contains("q detach")
    })
    .await?;
    Ok(())
}

async fn verify_conductor_detach_reattach_and_stop(
    env: &E2eEnv,
    client: &IpcClient,
    tui: &PtyPane,
) -> Result<(), String> {
    verify_conductor_and_sidebar(client, tui).await?;
    verify_detach_reattach_and_stop(env, client, tui).await
}

async fn verify_conductor_and_sidebar(client: &IpcClient, tui: &PtyPane) -> Result<(), String> {
    tui.write_input(b"0")
        .map_err(|e| format!("write `0` for Conductor: {e}"))?;
    wait_for_screen(
        tui,
        Duration::from_secs(15),
        "Conductor #0 active in tab bar",
        |s| s.contains("★#0"),
    )
    .await?;

    let tabs_after_0 = client
        .list_tabs()
        .await
        .map_err(|e| format!("list_tabs after `0`: {e}"))?;
    let conductor = tabs_after_0
        .iter()
        .find(|t| t.index == 0)
        .ok_or_else(|| "missing Conductor tab #0".to_owned())?;
    assert!(conductor.is_conductor, "tab #0 must be marked is_conductor");
    wait_for_tab_status(
        client,
        &conductor.id,
        Duration::from_secs(20),
        "Conductor #0 Idle",
        |t| t.status == TabStatus::Idle,
    )
    .await?;

    // Cycle sidebar: Full -> Compact -> Hidden -> Full.
    tui.write_input(b"b")
        .map_err(|e| format!("cycle sidebar to compact: {e}"))?;
    wait_for_screen(tui, Duration::from_secs(5), "sidebar compact", |s| {
        !s.contains("SPACES") && s.contains('◈')
    })
    .await?;
    tui.write_input(b"b")
        .map_err(|e| format!("cycle sidebar to hidden: {e}"))?;
    wait_for_screen(tui, Duration::from_secs(5), "sidebar hidden", |s| {
        !s.contains("SPACES") && !s.contains('◈')
    })
    .await?;
    tui.write_input(b"b")
        .map_err(|e| format!("cycle sidebar back to full: {e}"))?;
    wait_for_screen(tui, Duration::from_secs(5), "sidebar restored", |s| {
        s.contains("SPACES") && s.contains("SESSIONS")
    })
    .await?;
    Ok(())
}

async fn verify_detach_reattach_and_stop(
    env: &E2eEnv,
    client: &IpcClient,
    tui: &PtyPane,
) -> Result<(), String> {
    tui.write_input(b"q")
        .map_err(|e| format!("write `q` detach: {e}"))?;
    let first_exit = tokio::time::timeout(Duration::from_secs(10), tui.wait())
        .await
        .map_err(|_| "timed out waiting for first `hrn` TUI to detach on `q`".to_owned())?;
    assert_eq!(
        first_exit.exit_code,
        Some(0),
        "detaching TUI via `q` should exit cleanly with code 0"
    );
    let kept = client
        .list_tabs()
        .await
        .map_err(|e| format!("daemon should stay alive after `q`: {e}"))?;
    assert_eq!(
        kept.len(),
        3,
        "daemon should retain #0 Conductor, #1 hrn, and #2 Shell after `q`"
    );

    // Reattach lands straight in Attached PTY mode with all tabs intact!
    let tui2 = env.spawn_bare_tui(120, 36)?;
    wait_for_screen(
        &tui2,
        Duration::from_secs(10),
        "reattach lands directly in PTY with workspaces and tabs",
        |s| {
            s.contains("SPACES")
                && s.contains("PTY")
                && s.contains("#0")
                && s.contains("[HRN]")
                && s.contains("[SH]")
        },
    )
    .await?;

    // Switch to NAV via F12, then stop daemon via `Q` + `y`.
    tui2.write_input(b"\x1b[24~")
        .map_err(|e| format!("write F12 before stop modal: {e}"))?;
    wait_for_screen(
        &tui2,
        Duration::from_secs(5),
        "NAV after reattach F12",
        |s| s.contains("NAV") && s.contains("Q stop"),
    )
    .await?;

    tui2.write_input(b"Q")
        .map_err(|e| format!("write `Q` stop modal: {e}"))?;
    wait_for_screen(
        &tui2,
        Duration::from_secs(5),
        "stop confirmation modal",
        |s| s.contains("Stop hrn daemon"),
    )
    .await?;
    tui2.write_input(b"y")
        .map_err(|e| format!("confirm daemon stop `y`: {e}"))?;
    let second_exit = tokio::time::timeout(Duration::from_secs(10), tui2.wait())
        .await
        .map_err(|_| "timed out waiting for second `hrn` TUI to exit after `Q`+`y`".to_owned())?;
    assert_eq!(
        second_exit.exit_code,
        Some(0),
        "stopping daemon via `Q`+`y` should exit cleanly with code 0"
    );
    wait_for_file_gone(&env.run_file, Duration::from_secs(8)).await
}

#[tokio::test]
async fn mux_cli_guards_sub_isolation_and_rollback_on_spawn_error() -> Result<(), String> {
    let env = E2eEnv::hermetic("cli")?;

    // 1. Positional driver syntax (`hrn mux new hrn`) works and creates tab #1.
    let out1 = env.run_hrn_ok(&["mux", "new", "hrn", "--title", "first", "--json"])?;
    let tab1: TabDto =
        serde_json::from_str(&out1).map_err(|e| format!("parse tab1 JSON `{out1}`: {e}"))?;
    assert_eq!(tab1.index, 1);
    assert_eq!(tab1.driver, AgentDriverKind::Hrn);
    assert_eq!(tab1.title, "first");

    // 2. Failed spawn (nonexistent cwd) rolls back `next_tab_index` so next valid tab is #2 (not #3).
    let missing_dir = env.work_dir.join("definitely-missing-dir-xyz");
    let missing_str = missing_dir.to_string_lossy().into_owned();
    let bad = env.run_hrn(&["mux", "new", "--driver", "hrn", "--cwd", &missing_str])?;
    assert!(
        !bad.status.success(),
        "spawning a tab with a nonexistent cwd must fail"
    );

    let out2 = env.run_hrn_ok(&[
        "mux", "new", "--driver", "hrn", "--title", "second", "--json",
    ])?;
    let tab2: TabDto =
        serde_json::from_str(&out2).map_err(|e| format!("parse tab2 JSON `{out2}`: {e}"))?;
    assert_eq!(
        tab2.index, 2,
        "failed spawn must roll back tab numbering so next tab gets #2"
    );

    // 3. Regular tab env (`HRN_TAB_ID` without `HRN_HUB_ADMIN=1`) cannot invoke `hrn mux`.
    let regular_tab_guard = env
        .hrn_cmd(&["mux", "ls"])
        .env("HRN_TAB_ID", &tab1.id)
        .output()
        .map_err(|e| format!("run guarded `hrn mux ls`: {e}"))?;
    assert!(
        !regular_tab_guard.status.success(),
        "regular tab without HRN_HUB_ADMIN=1 must be refused `hrn mux`"
    );
    let regular_err = String::from_utf8_lossy(&regular_tab_guard.stderr);
    assert!(
        regular_err.contains("hrn sub"),
        "regular tab refusal should direct caller to `hrn sub`, got: {regular_err}"
    );

    // 4. Flat leaf subagent (`HRN_SUB_LEAF=1`) is refused both `hrn mux` and `hrn sub`.
    let leaf_mux = env
        .hrn_cmd(&["mux", "ls"])
        .env("HRN_SUB_LEAF", "1")
        .output()
        .map_err(|e| format!("run leaf `hrn mux ls`: {e}"))?;
    assert!(
        !leaf_mux.status.success(),
        "leaf subagent must be refused `hrn mux`"
    );
    let leaf_sub = env
        .hrn_cmd(&["sub", "list"])
        .env("HRN_SUB_LEAF", "1")
        .output()
        .map_err(|e| format!("run leaf `hrn sub list`: {e}"))?;
    assert!(
        !leaf_sub.status.success(),
        "leaf subagent must be refused `hrn sub`"
    );

    // 5. Horizontal HTTP isolation: wrong bearer token targeting `/v1/tabs/{tab1.id}/sub` fails auth.
    let rf = read_run_file(&env.run_file)
        .map_err(|e| format!("read run.json `{}`: {e}", env.run_file.display()))?;
    let addr = rf
        .loopback_addr()
        .map_err(|e| format!("parse loopback addr: {e}"))?;
    let bad_client = IpcClient::new(addr, "wrong-tab-bearer-token".to_owned(), None)
        .map_err(|e| format!("construct wrong-token client: {e}"))?;
    let forbidden = bad_client.sub_list(&tab1.id).await;
    assert!(
        forbidden.is_err(),
        "foreign/invalid token must be rejected from `/v1/tabs/{{id}}/sub`"
    );

    let admin_client = env.ipc_client()?;
    wait_for_tab_status(
        &admin_client,
        &tab1.id,
        Duration::from_secs(20),
        "tab1 Idle",
        |t| t.status == TabStatus::Idle,
    )
    .await?;
    let subs = admin_client
        .sub_list(&tab1.id)
        .await
        .map_err(|e| format!("admin sub_list: {e}"))?;
    assert!(subs.is_empty());

    // 6. Workspace CRUD + Shell tab + rename CLI roundtrip.
    verify_workspace_and_rename_cli(&env, &admin_client).await?;

    // 7. `hrn mux stop` synchronously waits until `run.json` is gone before returning.
    let stop_out = env.run_hrn_ok(&["mux", "stop"])?;
    assert!(
        stop_out.contains("stopped"),
        "expected `hrn mux stop` confirmation, got: {stop_out}"
    );
    assert!(
        !env.run_file.exists(),
        "`run.json` must already be removed when `hrn mux stop` returns"
    );

    diag("mux_cli_guards_sub_isolation_and_rollback_on_spawn_error PASSED");
    Ok(())
}

async fn verify_workspace_and_rename_cli(
    env: &E2eEnv,
    admin_client: &IpcClient,
) -> Result<(), String> {
    let sub_ws_dir = env.work_dir.join("space-alpha");
    std::fs::create_dir_all(&sub_ws_dir).map_err(|e| format!("create space-alpha dir: {e}"))?;
    let sub_ws_str = sub_ws_dir.to_string_lossy().into_owned();
    let ws_out = env.run_hrn_ok(&["mux", "ws", "new", &sub_ws_str, "--name", "alpha", "--json"])?;
    let ws: WorkspaceDto =
        serde_json::from_str(&ws_out).map_err(|e| format!("parse ws JSON `{ws_out}`: {e}"))?;
    assert_eq!(ws.name, "alpha");

    env.run_hrn_ok(&["mux", "ws", "rename", "alpha", "beta"])?;
    let sh_out = env.run_hrn_ok(&[
        "mux",
        "new",
        "shell",
        "--workspace",
        "beta",
        "--title",
        "devsh",
        "--json",
    ])?;
    let sh_tab: TabDto =
        serde_json::from_str(&sh_out).map_err(|e| format!("parse shell tab `{sh_out}`: {e}"))?;
    assert_eq!(sh_tab.driver, AgentDriverKind::Shell);
    assert_eq!(sh_tab.workspace_id.as_deref(), Some(ws.id.as_str()));

    env.run_hrn_ok(&["mux", "rename", "devsh", "devsh-v2"])?;
    let updated_sh = admin_client
        .get_tab(&sh_tab.id)
        .await
        .map_err(|e| format!("get_tab renamed shell: {e}"))?;
    assert_eq!(updated_sh.title, "devsh-v2");

    env.run_hrn_ok(&["mux", "ws", "close", "beta"])?;
    let ws_after = admin_client
        .list_workspaces()
        .await
        .map_err(|e| format!("list_workspaces after close: {e}"))?;
    assert!(
        ws_after.iter().all(|w| w.id != ws.id),
        "closed workspace `beta` must be removed"
    );
    let tabs_after = admin_client
        .list_tabs()
        .await
        .map_err(|e| format!("list_tabs after ws close: {e}"))?;
    assert!(
        tabs_after.iter().all(|t| t.id != sh_tab.id),
        "closing workspace `beta` must close its child shell tab"
    );
    Ok(())
}

#[tokio::test]
async fn daemon_startup_error_fails_fast_with_log_detail() -> Result<(), String> {
    let env = E2eEnv::hermetic("fastfail")?;
    let cfg_path = env
        .config_path
        .as_ref()
        .ok_or_else(|| "missing hermetic config_path".to_owned())?;
    std::fs::write(cfg_path, "[[providers]\nbroken = ")
        .map_err(|e| format!("corrupt config.toml: {e}"))?;

    let started = Instant::now();
    let out = env.run_hrn(&["mux", "ls"])?;
    let elapsed = started.elapsed();

    assert!(
        !out.status.success(),
        "invalid config must fail `hrn mux ls`"
    );
    assert!(
        elapsed < Duration::from_secs(12),
        "daemon startup failure should fast-fail instead of waiting full 20s timeout (took {elapsed:?})"
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("failed to start") || stderr.contains("daemon stderr"),
        "expected fast-fail diagnostic from daemon-startup.log, got:\n{stderr}"
    );

    diag(&format!(
        "daemon_startup_error_fails_fast_with_log_detail PASSED in {elapsed:?}"
    ));
    Ok(())
}

#[tokio::test]
#[ignore = "requires locally installed claude.exe CLI"]
async fn live_claude_untrusted_folder_auto_trust_and_hooks() -> Result<(), String> {
    let env = E2eEnv::live_profile("claude")?;
    let cwd_str = env.work_dir.to_string_lossy().into_owned();

    let raw = env.run_hrn_ok(&[
        "mux", "new", "--driver", "claude", "--cwd", &cwd_str, "--json",
    ])?;
    let tab: TabDto =
        serde_json::from_str(&raw).map_err(|e| format!("parse claude tab JSON `{raw}`: {e}"))?;
    assert_eq!(tab.driver, AgentDriverKind::Claude);

    let client = env.ipc_client()?;
    let deadline = Instant::now() + Duration::from_secs(40);
    let mut last_screen = String::new();
    let last_status;
    loop {
        let cur = client
            .get_tab(&tab.id)
            .await
            .map_err(|e| format!("get_tab claude: {e}"))?;
        if let Ok(snap) = client.pane_snapshot(&cur.pane_id).await {
            last_screen = snap.screen_text;
        }
        if matches!(cur.status, TabStatus::Exited | TabStatus::Error) {
            return Err(format!(
                "claude exited early (status={:?}, exit_code={:?}) — trust prompt failed?\n--- screen ---\n{last_screen}\n--- end ---",
                cur.status, cur.exit_code
            ));
        }
        let lower = last_screen.to_ascii_lowercase();
        let still_in_trust = lower.contains("no, exit") || lower.contains("trust this folder");
        if cur.status == TabStatus::Idle && !still_in_trust && !last_screen.trim().is_empty() {
            last_status = cur.status;
            break;
        }
        if Instant::now() >= deadline {
            return Err(format!(
                "timed out waiting for claude to pass trust dialog and become Idle (status={:?}).\n--- screen ---\n{last_screen}\n--- end ---",
                cur.status
            ));
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }

    diag(&format!(
        "live_claude screen (status={last_status:?}):\n{last_screen}"
    ));

    env.run_hrn_ok(&["mux", "stop"])?;
    assert!(
        !env.run_file.exists(),
        "`run.json` must be removed after `hrn mux stop`"
    );
    Ok(())
}

#[tokio::test]
#[ignore = "requires locally installed codex CLI"]
async fn live_codex_windows_auto_discovery_launch_and_restore() -> Result<(), String> {
    let env = E2eEnv::live_profile("codex")?;
    let cwd_str = env.work_dir.to_string_lossy().into_owned();

    // Explicitly no `HRN_CODEX_BIN` — proves Windows native `vendor/<triple>/bin/codex.exe` discovery.
    let raw = env.run_hrn_ok(&[
        "mux", "new", "--driver", "codex", "--cwd", &cwd_str, "--json",
    ])?;
    let tab: TabDto =
        serde_json::from_str(&raw).map_err(|e| format!("parse codex tab JSON `{raw}`: {e}"))?;
    assert_eq!(tab.driver, AgentDriverKind::Codex);

    let codex_dir = env.work_dir.join(".codex");
    let hooks_path = codex_dir.join("hooks.json");
    assert!(
        hooks_path.exists(),
        "expected `{}` to be created for codex tab",
        hooks_path.display()
    );
    let hooks_raw =
        std::fs::read_to_string(&hooks_path).map_err(|e| format!("read codex hooks.json: {e}"))?;
    assert!(
        hooks_raw.contains("hook-sink"),
        "codex hooks.json should wire `hook-sink`, got: {hooks_raw}"
    );

    let client = env.ipc_client()?;
    let deadline = Instant::now() + Duration::from_secs(40);
    let mut last_screen = String::new();
    let last_status;
    loop {
        let cur = client
            .get_tab(&tab.id)
            .await
            .map_err(|e| format!("get_tab codex: {e}"))?;
        if let Ok(snap) = client.pane_snapshot(&cur.pane_id).await {
            last_screen = snap.screen_text;
        }
        if matches!(cur.status, TabStatus::Exited | TabStatus::Error) {
            return Err(format!(
                "codex exited early (status={:?}, exit_code={:?}).\n--- screen ---\n{last_screen}\n--- end ---",
                cur.status, cur.exit_code
            ));
        }
        let lower = last_screen.to_ascii_lowercase();
        let has_codex_ui =
            lower.contains("codex") || lower.contains("/model") || last_screen.contains('›');
        if cur.status == TabStatus::Idle && has_codex_ui {
            last_status = cur.status;
            break;
        }
        if Instant::now() >= deadline {
            return Err(format!(
                "timed out waiting for codex interactive TUI + Idle (status={:?}).\n--- screen ---\n{last_screen}\n--- end ---",
                cur.status
            ));
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }

    diag(&format!(
        "live_codex screen (status={last_status:?}):\n{last_screen}"
    ));

    env.run_hrn_ok(&["mux", "stop"])?;
    assert!(
        !hooks_path.exists(),
        "codex `.codex/hooks.json` must be restored/removed before `hrn mux stop` returns"
    );
    assert!(
        !codex_dir.exists(),
        "empty `.codex/` dir created by hrn-mux must be cleaned up on `hrn mux stop`"
    );
    Ok(())
}

#[tokio::test]
#[ignore = "requires locally installed agy.exe CLI"]
async fn live_agy_named_hooks_launch_and_restore() -> Result<(), String> {
    let env = E2eEnv::live_profile("agy")?;
    let cwd_str = env.work_dir.to_string_lossy().into_owned();

    let raw = env.run_hrn_ok(&["mux", "new", "--driver", "agy", "--cwd", &cwd_str, "--json"])?;
    let tab: TabDto =
        serde_json::from_str(&raw).map_err(|e| format!("parse agy tab JSON `{raw}`: {e}"))?;
    assert_eq!(tab.driver, AgentDriverKind::Agy);

    let agents_dir = env.work_dir.join(".agents");
    let hooks_path = agents_dir.join("hooks.json");
    assert!(
        hooks_path.exists(),
        "expected `{}` to be created for agy tab",
        hooks_path.display()
    );
    let hooks_raw =
        std::fs::read_to_string(&hooks_path).map_err(|e| format!("read agy hooks.json: {e}"))?;
    let hooks_val: serde_json::Value =
        serde_json::from_str(&hooks_raw).map_err(|e| format!("parse agy hooks.json: {e}"))?;
    let named = hooks_val
        .get("hrn-mux")
        .and_then(serde_json::Value::as_object)
        .ok_or_else(|| format!("agy hooks.json must use top-level `hrn-mux` key: {hooks_raw}"))?;
    for ev in ["SessionStart", "PreInvocation", "PostInvocation", "Stop"] {
        assert!(
            named
                .get(ev)
                .and_then(serde_json::Value::as_array)
                .is_some(),
            "agy hooks.json missing flat array for `{ev}`: {hooks_raw}"
        );
    }

    let client = env.ipc_client()?;
    let deadline = Instant::now() + Duration::from_secs(40);
    let mut last_screen = String::new();
    let last_status;
    loop {
        let cur = client
            .get_tab(&tab.id)
            .await
            .map_err(|e| format!("get_tab agy: {e}"))?;
        if let Ok(snap) = client.pane_snapshot(&cur.pane_id).await {
            last_screen = snap.screen_text;
        }
        if matches!(cur.status, TabStatus::Exited | TabStatus::Error) {
            return Err(format!(
                "agy exited early (status={:?}, exit_code={:?}).\n--- screen ---\n{last_screen}\n--- end ---",
                cur.status, cur.exit_code
            ));
        }
        let lower = last_screen.to_ascii_lowercase();
        let has_agy_ui = lower.contains("antigravity")
            || lower.contains("auto mode")
            || lower.contains("planning")
            || last_screen.contains('>')
            || last_screen.contains('❯');
        if cur.status == TabStatus::Idle && has_agy_ui {
            last_status = cur.status;
            break;
        }
        if Instant::now() >= deadline {
            return Err(format!(
                "timed out waiting for agy interactive TUI + Idle (status={:?}).\n--- screen ---\n{last_screen}\n--- end ---",
                cur.status
            ));
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }

    diag(&format!(
        "live_agy screen (status={last_status:?}):\n{last_screen}"
    ));

    env.run_hrn_ok(&["mux", "stop"])?;
    assert!(
        !hooks_path.exists(),
        "agy `.agents/hooks.json` must be restored/removed before `hrn mux stop` returns"
    );
    assert!(
        !agents_dir.exists(),
        "empty `.agents/` dir created by hrn-mux must be cleaned up on `hrn mux stop`"
    );
    Ok(())
}
