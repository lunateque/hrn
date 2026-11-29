//! Detached daemon auto-bootstrap, admin scope enforcement, and `hrn mux` CLI commands.

use crate::cli::{MuxCommand, MuxWorkspaceCommand};
use crate::sub_cmd::{is_leaf_subagent_env, parse_loopback_url_addr};
use crate::term::out;
use base64::{Engine as _, engine::general_purpose::STANDARD as B64};
use hrn_edge_ipc::{
    AgentDriverKind, CreateTabRequest, CreateWorkspaceRequest, IpcClient, TabDto, WorkspaceDto,
};
use hrn_kernel::{HrnError, Result};
use std::io::IsTerminal as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const DAEMON_START_TIMEOUT: Duration = Duration::from_secs(20);
const DAEMON_STOP_TIMEOUT: Duration = Duration::from_secs(10);
const DAEMON_POLL_FAST: Duration = Duration::from_millis(25);
const DAEMON_POLL_SLOW: Duration = Duration::from_millis(100);
const DAEMON_FAST_POLL_WINDOW: Duration = Duration::from_secs(1);
const DAEMON_FAST_FAIL_GRACE: Duration = Duration::from_millis(1500);

fn daemon_poll_delay(elapsed: Duration) -> Duration {
    if elapsed < DAEMON_FAST_POLL_WINDOW {
        DAEMON_POLL_FAST
    } else {
        DAEMON_POLL_SLOW
    }
}

/// Connect to an already-running local `hrn daemon`, or spawn a detached one and wait for `/health`.
pub(crate) async fn connect_or_start_daemon(run_file_path: &Path) -> Result<IpcClient> {
    if let Ok(client) = IpcClient::from_run_file(run_file_path)
        && client.health().await.is_ok()
    {
        return Ok(client);
    }

    let log_path = daemon_startup_log_path(run_file_path);
    if let Some(parent) = log_path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let _ = std::fs::remove_file(&log_path);

    let spawn_log = log_path.clone();
    tokio::task::spawn_blocking(move || spawn_detached_daemon(&spawn_log))
        .await
        .map_err(|e| HrnError::Io(format!("detached `hrn daemon` launcher failed: {e}")))??;

    let started = Instant::now();
    let deadline = started + DAEMON_START_TIMEOUT;
    loop {
        if let Ok(client) = IpcClient::from_run_file(run_file_path)
            && client.health().await.is_ok()
        {
            return Ok(client);
        }
        if started.elapsed() >= DAEMON_FAST_FAIL_GRACE
            && let Some(err_detail) = read_fatal_daemon_log(&log_path)
        {
            return Err(HrnError::Io(format!(
                "detached `hrn daemon` failed to start: {err_detail}"
            )));
        }
        if Instant::now() >= deadline {
            let detail = read_non_empty_daemon_log(&log_path)
                .map(|msg| format!(" (daemon stderr: {msg})"))
                .unwrap_or_default();
            return Err(HrnError::Io(format!(
                "timed out waiting for detached `hrn daemon` to become healthy (`{}`){detail}",
                run_file_path.display()
            )));
        }
        tokio::time::sleep(daemon_poll_delay(started.elapsed())).await;
    }
}

fn daemon_startup_log_path(run_file_path: &Path) -> PathBuf {
    run_file_path
        .parent()
        .map_or_else(|| PathBuf::from("."), Path::to_path_buf)
        .join("daemon-startup.log")
}

fn read_non_empty_daemon_log(log_path: &Path) -> Option<String> {
    let raw = std::fs::read_to_string(log_path).ok()?;
    let trimmed = raw.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

fn read_fatal_daemon_log(log_path: &Path) -> Option<String> {
    let text = read_non_empty_daemon_log(log_path)?;
    text.lines()
        .any(|line| {
            let l = line.trim_start();
            l.starts_with("error:") || l.starts_with("Error:")
        })
        .then_some(text)
}

fn spawn_detached_daemon(log_path: &Path) -> Result<()> {
    let exe = std::env::current_exe()
        .map_err(|e| HrnError::Io(format!("locate current `hrn` executable: {e}")))?;
    let active_profile = crate::paths::active_profile();

    #[cfg(windows)]
    {
        spawn_detached_daemon_windows(&exe, active_profile.as_deref(), log_path)
    }

    #[cfg(not(windows))]
    {
        let stderr = std::fs::File::create(log_path).map_or_else(|_| Stdio::null(), Stdio::from);
        let mut cmd = Command::new(&exe);
        cmd.arg("daemon")
            .env("HRN_DAEMON_STARTUP_LOG", log_path)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(stderr);
        if let Some(profile) = active_profile {
            cmd.env("HRN_PROFILE", profile);
        }
        cmd.spawn()
            .map_err(|e| HrnError::Io(format!("spawn detached `hrn daemon`: {e}")))?;
        Ok(())
    }
}

#[cfg(windows)]
fn spawn_detached_daemon_windows(
    exe: &Path,
    active_profile: Option<&str>,
    log_path: &Path,
) -> Result<()> {
    use std::os::windows::process::CommandExt as _;

    // `CREATE_BREAKAWAY_FROM_JOB` detaches from `guard_process_tree()`; `CREATE_NO_WINDOW`
    // ensures the daemon never attaches to the parent's console / ConPTY.
    let flags_breakaway = hrn_edge_proc::CREATE_BREAKAWAY_FROM_JOB | CREATE_NO_WINDOW;
    let all_tty = std::io::stdin().is_terminal()
        && std::io::stdout().is_terminal()
        && std::io::stderr().is_terminal();

    // When all three standard streams are terminals (interactive `hrn` / ConPTY launch), there
    // are no parent stdout/stderr pipes whose EOF could block on `bInheritHandles = TRUE`. Spawn
    // directly to avoid PowerShell's ~850ms cold-start penalty.
    if all_tty && try_spawn_direct_windows(exe, active_profile, log_path, flags_breakaway) {
        return Ok(());
    }

    // When any stdio stream is piped/redirected (e.g. `hrn mux ls` captured by a caller),
    // `std::process::Command::spawn` passes `bInheritHandles = TRUE` on Windows, which duplicates
    // parent pipe handles into the detached daemon and blocks callers waiting for EOF. PowerShell
    // `Start-Process` without `-RedirectStandardError` uses `ShellExecuteExW` (`UseShellExecute`),
    // inheriting zero handles while forwarding the environment block (`HRN_DAEMON_STARTUP_LOG`).
    let ps_cmd =
        "Start-Process -FilePath $env:HRN_DAEMON_EXE -ArgumentList 'daemon' -WindowStyle Hidden";
    for flags in [flags_breakaway, CREATE_NO_WINDOW] {
        let mut ps = Command::new("powershell.exe");
        ps.args([
            "-NoProfile",
            "-NonInteractive",
            "-WindowStyle",
            "Hidden",
            "-Command",
            ps_cmd,
        ])
        .env("HRN_DAEMON_EXE", exe)
        .env("HRN_DAEMON_STARTUP_LOG", log_path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(flags);
        if let Some(profile) = active_profile {
            ps.env("HRN_PROFILE", profile);
        }
        if let Ok(status) = ps.status()
            && status.success()
        {
            return Ok(());
        }
    }

    // Defensive fallback if `powershell.exe` is unavailable in the environment.
    if !all_tty && try_spawn_direct_windows(exe, active_profile, log_path, flags_breakaway) {
        return Ok(());
    }
    Err(HrnError::Io(
        "spawn detached `hrn daemon` failed".to_owned(),
    ))
}

#[cfg(windows)]
fn try_spawn_direct_windows(
    exe: &Path,
    active_profile: Option<&str>,
    log_path: &Path,
    flags_breakaway: u32,
) -> bool {
    use std::os::windows::process::CommandExt as _;

    for flags in [flags_breakaway, CREATE_NO_WINDOW] {
        let mut cmd = Command::new(exe);
        cmd.arg("daemon")
            .env("HRN_DAEMON_STARTUP_LOG", log_path)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(flags);
        if let Some(profile) = active_profile {
            cmd.env("HRN_PROFILE", profile);
        }
        if cmd.spawn().is_ok() {
            return true;
        }
    }
    false
}

/// Enforce `hrn mux` admin boundaries:
/// - Leaf subagents (`HRN_SUB_LEAF=1`) are always refused.
/// - Regular tabs (`HRN_TAB_ID` set without `HRN_HUB_ADMIN=1`) are refused and directed to `hrn sub`.
/// - Tab `#0` Conductor (`HRN_HUB_ADMIN=1`) and host terminals are permitted.
fn check_mux_admin_guard(
    in_leaf: bool,
    tab_id: Option<&str>,
    hub_admin: Option<&str>,
) -> Result<()> {
    if in_leaf {
        return Err(HrnError::Auth(
            "`hrn mux` is forbidden inside a flat leaf subagent (`HRN_SUB_LEAF=1`)".to_owned(),
        ));
    }
    let has_tab = tab_id.is_some_and(|s| !s.trim().is_empty());
    let is_admin = hub_admin.is_some_and(|v| v.trim() == "1");
    if has_tab && !is_admin {
        return Err(HrnError::Auth(
            "`hrn mux` admin control is restricted to the user or Tab #0 Conductor \
             (`HRN_HUB_ADMIN=1`); regular tabs must use `hrn sub` for flat leaf subagents"
                .to_owned(),
        ));
    }
    Ok(())
}

async fn resolve_mux_admin_client(run_file_path: &Path) -> Result<IpcClient> {
    let tab_id = std::env::var("HRN_TAB_ID").ok();
    let hub_admin = std::env::var("HRN_HUB_ADMIN").ok();
    check_mux_admin_guard(
        is_leaf_subagent_env(),
        tab_id.as_deref(),
        hub_admin.as_deref(),
    )?;

    if hub_admin.as_deref().map(str::trim) == Some("1")
        && let (Ok(url), Ok(token)) = (
            std::env::var("HRN_MUX_URL"),
            std::env::var("HRN_MUX_ADMIN_TOKEN"),
        )
        && !url.trim().is_empty()
        && !token.trim().is_empty()
    {
        let addr = parse_loopback_url_addr(&url)?;
        return IpcClient::new(addr, token.trim().to_owned(), None);
    }

    connect_or_start_daemon(run_file_path).await
}

/// Dispatch `hrn` (bare) or `hrn mux <subcommand>`.
pub(crate) async fn run_mux_command(
    command: Option<MuxCommand>,
    run_file_path: &Path,
) -> Result<()> {
    match command {
        None => {
            let client = resolve_mux_admin_client(run_file_path).await?;
            if std::io::stdin().is_terminal() && std::io::stdout().is_terminal() {
                let cwd = std::env::current_dir()?;
                crate::mux::tui_client::run_mux_tui_client(client, cwd).await
            } else {
                let tabs = client.list_tabs().await?;
                print_tabs(&tabs, false)?;
                Ok(())
            }
        }
        Some(MuxCommand::Stop) => run_stop(run_file_path).await,
        Some(cmd) => {
            let client = resolve_mux_admin_client(run_file_path).await?;
            run_subcommand(&client, cmd).await
        }
    }
}

async fn run_stop(run_file_path: &Path) -> Result<()> {
    let tab_id = std::env::var("HRN_TAB_ID").ok();
    let hub_admin = std::env::var("HRN_HUB_ADMIN").ok();
    check_mux_admin_guard(
        is_leaf_subagent_env(),
        tab_id.as_deref(),
        hub_admin.as_deref(),
    )?;

    let Ok(client) = IpcClient::from_run_file(run_file_path) else {
        out("hrn daemon is not running\n");
        return Ok(());
    };
    if client.health().await.is_err() {
        out("hrn daemon is not running (stale run.json)\n");
        return Ok(());
    }
    client.shutdown().await?;
    // Wait until the daemon finishes `shutdown_all()` (restoring shared `.codex`/`.agents` hook
    // files and removing `run.json`) before returning to the caller.
    let started = Instant::now();
    let deadline = started + DAEMON_STOP_TIMEOUT;
    while Instant::now() < deadline {
        if !run_file_path.exists() && client.health().await.is_err() {
            out("hrn daemon stopped\n");
            return Ok(());
        }
        tokio::time::sleep(daemon_poll_delay(started.elapsed())).await;
    }
    out("hrn daemon shutdown requested\n");
    Ok(())
}

async fn run_subcommand(client: &IpcClient, cmd: MuxCommand) -> Result<()> {
    match cmd {
        MuxCommand::Ws { command } => run_workspace_subcommand(client, command).await?,
        MuxCommand::Ls { json } => {
            let tabs = client.list_tabs().await?;
            print_tabs(&tabs, json)?;
        }
        MuxCommand::New {
            driver_pos,
            driver,
            cwd,
            workspace,
            title,
            model,
            prompt,
            json,
        } => {
            let resolved_driver = driver.or(driver_pos).unwrap_or_else(|| "hrn".to_owned());
            let tab = spawn_tab(
                client,
                SpawnTabArgs {
                    driver_raw: &resolved_driver,
                    cwd,
                    workspace,
                    title,
                    model,
                    initial_prompt: prompt,
                    is_conductor: false,
                },
            )
            .await?;
            print_tab_created(&tab, json)?;
        }
        MuxCommand::Rename { tab, title } => {
            let tabs = client.list_tabs().await?;
            let resolved = resolve_tab_target(&tabs, &tab)?;
            let updated = client.rename_tab(&resolved.id, title).await?;
            out(&format!(
                "renamed #{} ({}) -> {}\n",
                updated.index, updated.id, updated.title
            ));
        }
        MuxCommand::Conductor {
            driver,
            cwd,
            model,
            prompt,
            json,
        } => {
            let tab = spawn_tab(
                client,
                SpawnTabArgs {
                    driver_raw: &driver,
                    cwd,
                    workspace: None,
                    title: Some("Дирижёр".to_owned()),
                    model,
                    initial_prompt: prompt,
                    is_conductor: true,
                },
            )
            .await?;
            print_tab_created(&tab, json)?;
        }
        MuxCommand::Send { tab, prompt } => {
            let tabs = client.list_tabs().await?;
            let resolved = resolve_tab_target(&tabs, &tab)?;
            client.send_tab_prompt(&resolved.id, prompt).await?;
            out(&format!(
                "sent prompt to #{} ({})\n",
                resolved.index, resolved.id
            ));
        }
        MuxCommand::Screen { tab, ansi } => print_tab_screen(client, &tab, ansi).await?,
        MuxCommand::Close { tab } => {
            let tabs = client.list_tabs().await?;
            let resolved = resolve_tab_target(&tabs, &tab)?;
            client.close_tab(&resolved.id).await?;
            out(&format!("closed #{} ({})\n", resolved.index, resolved.id));
        }
        MuxCommand::Stop => unreachable!("handled before connecting"),
    }
    Ok(())
}

async fn print_tab_screen(client: &IpcClient, tab: &str, ansi: bool) -> Result<()> {
    let tabs = client.list_tabs().await?;
    let resolved = resolve_tab_target(&tabs, tab)?;
    let snap = client.pane_snapshot(&resolved.pane_id).await?;
    if ansi {
        let bytes = B64
            .decode(snap.state_ansi_base64.as_bytes())
            .map_err(|e| HrnError::Io(format!("decode pane ansi state: {e}")))?;
        let text = String::from_utf8_lossy(&bytes);
        out(&text);
        if !text.ends_with('\n') {
            out("\n");
        }
    } else {
        out(&snap.screen_text);
        if !snap.screen_text.ends_with('\n') {
            out("\n");
        }
    }
    Ok(())
}

async fn run_workspace_subcommand(client: &IpcClient, cmd: MuxWorkspaceCommand) -> Result<()> {
    match cmd {
        MuxWorkspaceCommand::Ls { json } => {
            let workspaces = client.list_workspaces().await?;
            let tabs = client.list_tabs().await?;
            print_workspaces(&workspaces, &tabs, json)?;
        }
        MuxWorkspaceCommand::New { cwd, name, json } => {
            let dir = match cwd {
                Some(path) => path,
                None => std::env::current_dir()?,
            };
            let ws = client
                .create_workspace(&CreateWorkspaceRequest {
                    cwd: dir.to_string_lossy().into_owned(),
                    name,
                })
                .await?;
            if json {
                out(&format!("{}\n", serde_json::to_string_pretty(&ws)?));
            } else {
                out(&format!(
                    "created workspace #{} ({}) `{}` in {}\n",
                    ws.index, ws.id, ws.name, ws.cwd
                ));
            }
        }
        MuxWorkspaceCommand::Rename { workspace, name } => {
            let workspaces = client.list_workspaces().await?;
            let target = resolve_workspace_target(&workspaces, &workspace)?;
            let updated = client.rename_workspace(&target.id, name).await?;
            out(&format!(
                "renamed workspace #{} ({}) -> {}\n",
                updated.index, updated.id, updated.name
            ));
        }
        MuxWorkspaceCommand::Close { workspace } => {
            let workspaces = client.list_workspaces().await?;
            let target = resolve_workspace_target(&workspaces, &workspace)?;
            client.close_workspace(&target.id).await?;
            out(&format!(
                "closed workspace #{} ({}) `{}`\n",
                target.index, target.id, target.name
            ));
        }
    }
    Ok(())
}

struct SpawnTabArgs<'a> {
    driver_raw: &'a str,
    cwd: Option<PathBuf>,
    workspace: Option<String>,
    title: Option<String>,
    model: Option<String>,
    initial_prompt: Option<String>,
    is_conductor: bool,
}

async fn spawn_tab(client: &IpcClient, args: SpawnTabArgs<'_>) -> Result<TabDto> {
    let driver: AgentDriverKind = args.driver_raw.parse().map_err(HrnError::Config)?;
    let (workspace_id, ws_cwd) = if let Some(selector) = args.workspace.as_deref() {
        let workspaces = client.list_workspaces().await?;
        let target = resolve_workspace_target(&workspaces, selector)?;
        (Some(target.id.clone()), Some(PathBuf::from(&target.cwd)))
    } else {
        (None, None)
    };
    let dir = match args.cwd.or(ws_cwd) {
        Some(path) => path,
        None => std::env::current_dir()?,
    };
    client
        .create_tab(&CreateTabRequest {
            driver,
            cwd: dir.to_string_lossy().into_owned(),
            workspace_id,
            title: args.title,
            model: args.model,
            initial_prompt: args.initial_prompt,
            is_conductor: args.is_conductor,
            cols: None,
            rows: None,
        })
        .await
}

fn print_workspaces(workspaces: &[WorkspaceDto], tabs: &[TabDto], json: bool) -> Result<()> {
    if json {
        out(&format!("{}\n", serde_json::to_string_pretty(workspaces)?));
        return Ok(());
    }
    if workspaces.is_empty() {
        out("(no workspaces — use `hrn mux ws new [dir]`)\n");
        return Ok(());
    }
    for ws in workspaces {
        let tab_count = tabs
            .iter()
            .filter(|t| t.workspace_id.as_deref() == Some(ws.id.as_str()))
            .count();
        let branch = ws.git_branch.as_deref().unwrap_or("-");
        out(&format!(
            "#{}\t{}\t{}\tbranch={}\ttabs={}\t{}\n",
            ws.index, ws.id, ws.name, branch, tab_count, ws.cwd
        ));
    }
    Ok(())
}

/// Resolve a user-supplied workspace selector (`"1"`, `"#1"`, `"ws_1"`, or unique id/name prefix).
pub(crate) fn resolve_workspace_target<'a>(
    workspaces: &'a [WorkspaceDto],
    selector: &str,
) -> Result<&'a WorkspaceDto> {
    let trimmed = selector.trim();
    if trimmed.is_empty() {
        return Err(HrnError::Config(
            "workspace selector must not be empty".to_owned(),
        ));
    }
    if let Some(exact) = workspaces.iter().find(|w| w.id == trimmed) {
        return Ok(exact);
    }
    let idx_str = trimmed.strip_prefix('#').unwrap_or(trimmed);
    if let Ok(index) = idx_str.parse::<usize>()
        && let Some(by_idx) = workspaces.iter().find(|w| w.index == index)
    {
        return Ok(by_idx);
    }
    let matches: Vec<&WorkspaceDto> = workspaces
        .iter()
        .filter(|w| w.id.starts_with(trimmed) || w.name.eq_ignore_ascii_case(trimmed))
        .collect();
    match matches.as_slice() {
        [only] => Ok(only),
        [] => Err(HrnError::Store(format!(
            "no workspace matching `{trimmed}`"
        ))),
        _ => Err(HrnError::Config(format!(
            "ambiguous workspace selector `{trimmed}` ({} matches)",
            matches.len()
        ))),
    }
}

fn print_tabs(tabs: &[TabDto], json: bool) -> Result<()> {
    if json {
        out(&format!("{}\n", serde_json::to_string_pretty(tabs)?));
        return Ok(());
    }
    if tabs.is_empty() {
        out("(no active mux tabs — use `hrn mux new --driver <claude|codex|agy|hrn|shell>`)\n");
        return Ok(());
    }
    for tab in tabs {
        let role = if tab.is_conductor { " [conductor]" } else { "" };
        out(&format!(
            "#{}\t{}\t{}\t{:?}\tsubs={}\t{}{}\t{}\n",
            tab.index,
            tab.id,
            tab.driver.badge(),
            tab.status,
            tab.subagents.len(),
            tab.title,
            role,
            tab.cwd
        ));
    }
    Ok(())
}

fn print_tab_created(tab: &TabDto, json: bool) -> Result<()> {
    if json {
        out(&format!("{}\n", serde_json::to_string_pretty(tab)?));
    } else {
        out(&format!(
            "created #{} ({}) [{}] in {}\n",
            tab.index,
            tab.id,
            tab.driver.badge(),
            tab.cwd
        ));
    }
    Ok(())
}

/// Resolve a user-supplied tab selector (`"0"`, `"#0"`, `"conductor"`, `"1"`, `"tab_1"`, or unique
/// id/title prefix) against `tabs`.
pub(crate) fn resolve_tab_target<'a>(tabs: &'a [TabDto], selector: &str) -> Result<&'a TabDto> {
    let trimmed = selector.trim();
    if trimmed.is_empty() {
        return Err(HrnError::Config(
            "tab selector must not be empty".to_owned(),
        ));
    }
    if trimmed.eq_ignore_ascii_case("conductor") {
        return tabs
            .iter()
            .find(|t| t.is_conductor)
            .ok_or_else(|| HrnError::Store("Conductor tab (#0) is not running".to_owned()));
    }
    if let Some(exact) = tabs.iter().find(|t| t.id == trimmed) {
        return Ok(exact);
    }
    let idx_str = trimmed.strip_prefix('#').unwrap_or(trimmed);
    if let Ok(index) = idx_str.parse::<usize>()
        && let Some(by_idx) = tabs.iter().find(|t| t.index == index)
    {
        return Ok(by_idx);
    }
    let matches: Vec<&TabDto> = tabs
        .iter()
        .filter(|t| t.id.starts_with(trimmed) || t.title.eq_ignore_ascii_case(trimmed))
        .collect();
    match matches.as_slice() {
        [only] => Ok(only),
        [] => Err(HrnError::Store(format!(
            "no active mux tab matching `{trimmed}`"
        ))),
        _ => Err(HrnError::Config(format!(
            "ambiguous tab selector `{trimmed}` ({} matches)",
            matches.len()
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hrn_edge_ipc::TabStatus;

    fn sample_tab(id: &str, index: usize, is_conductor: bool, title: &str) -> TabDto {
        TabDto {
            id: id.to_owned(),
            index,
            workspace_id: None,
            pane_id: format!("pane_{id}"),
            driver: AgentDriverKind::Hrn,
            title: title.to_owned(),
            cwd: ".".to_owned(),
            model: None,
            status: TabStatus::Idle,
            is_conductor,
            cols: 120,
            rows: 36,
            created_at_ms: 0,
            updated_at_ms: 0,
            cli_session_id: None,
            transcript_path: None,
            last_message: None,
            exit_code: None,
            chat_history: Vec::new(),
            subagents: Vec::new(),
        }
    }

    #[test]
    fn mux_admin_guard_enforces_tab_and_leaf_boundaries() {
        assert!(check_mux_admin_guard(false, None, None).is_ok());
        assert!(check_mux_admin_guard(false, Some("tab_0"), Some("1")).is_ok());
        assert!(check_mux_admin_guard(false, Some("tab_1"), None).is_err());
        assert!(check_mux_admin_guard(false, Some("tab_1"), Some("0")).is_err());
        assert!(check_mux_admin_guard(true, None, Some("1")).is_err());
    }

    #[test]
    fn resolve_tab_target_matches_index_conductor_and_id() {
        let tabs = vec![
            sample_tab("tab_0", 0, true, "Дирижёр"),
            sample_tab("tab_1", 1, false, "backend"),
            sample_tab("tab_2", 2, false, "frontend"),
        ];
        assert_eq!(
            resolve_tab_target(&tabs, "conductor").expect("0").id,
            "tab_0"
        );
        assert_eq!(resolve_tab_target(&tabs, "#0").expect("#0").id, "tab_0");
        assert_eq!(resolve_tab_target(&tabs, "1").expect("1").id, "tab_1");
        assert_eq!(resolve_tab_target(&tabs, "tab_2").expect("id").id, "tab_2");
        assert_eq!(
            resolve_tab_target(&tabs, "backend").expect("title").id,
            "tab_1"
        );
        assert!(resolve_tab_target(&tabs, "99").is_err());
    }
}
