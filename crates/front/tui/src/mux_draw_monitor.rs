//! Live Daemon Monitor Dashboard renderer for `hrn-mux`.
//!
//! Displays the full 4-tier orchestration hierarchy at a glance:
//! - L3 Global Director (all workspaces)
//! - Workspaces (isolated project containers)
//! - L2 Per-Workspace Sub-directors
//! - L1 Main Agent Sessions & L0 Leaf Tasks (Subagents)

use crate::mux_draw::{MuxHitMap, hline_rule, pad_spaces, render_row};
use crate::mux_state::{MuxAppState, is_tab_alive};
use crate::mux_theme::{MuxPalette, clip_chars, driver_tag, tab_status_label};
use hrn_edge_ipc::{SubagentStatus, TabDto, WorkspaceDto};
use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};

/// Clickable action target inside the Daemon Monitor Dashboard.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum MonitorHitTarget {
    StartOrAttachDirector,
    PromptDirector,
    NewWorkspace,
    NewSession,
    OpenConfig,
    OpenHelp,
    SelectWorkspace(String),
    StartOrAttachSubdirector(String),
    NewSessionInWorkspace(String),
    AttachTab(String),
}

struct DashboardRow {
    line: Line<'static>,
    bg: Color,
    primary_hit: Option<MonitorHitTarget>,
    trailing_hit: Option<(u16, u16, MonitorHitTarget)>,
}

impl DashboardRow {
    fn plain(line: Line<'static>, bg: Color) -> Self {
        Self {
            line,
            bg,
            primary_hit: None,
            trailing_hit: None,
        }
    }

    fn clickable(line: Line<'static>, bg: Color, target: MonitorHitTarget) -> Self {
        Self {
            line,
            bg,
            primary_hit: Some(target),
            trailing_hit: None,
        }
    }
}

/// Render the Daemon Monitor Dashboard into `area` and populate `hit_map.monitor_hits`.
pub(crate) fn draw_monitor_dashboard(
    frame: &mut Frame<'_>,
    area: Rect,
    state: &MuxAppState,
    hit_map: &mut MuxHitMap,
    pal: &MuxPalette,
) {
    if area.width < 12 || area.height < 4 {
        return;
    }
    let header_rect = Rect::new(area.x, area.y, area.width, 1);
    draw_toolbar_row(frame, header_rect, state, hit_map, pal);

    let rule_rect = Rect::new(area.x, area.y.saturating_add(1), area.width, 1);
    let w = usize::from(area.width);
    render_row(
        frame,
        rule_rect,
        Line::from(vec![
            Span::styled(" ", Style::default().bg(pal.panel_bg)),
            Span::styled(
                hline_rule(w.saturating_sub(2)),
                Style::default().fg(pal.border).bg(pal.panel_bg),
            ),
        ]),
        pal.panel_bg,
    );

    let body = Rect::new(
        area.x,
        area.y.saturating_add(2),
        area.width,
        area.height.saturating_sub(2),
    );
    let mut rows = Vec::new();
    push_director_section(&mut rows, body.width, state, pal);
    push_workspaces_section(&mut rows, body.width, state, pal);

    let max_scroll = rows.len().saturating_sub(usize::from(body.height));
    hit_map.monitor_max_scroll = u16::try_from(max_scroll).unwrap_or(u16::MAX);
    let skip = usize::from(state.monitor_scroll).min(max_scroll);
    for (idx, row) in rows.into_iter().skip(skip).enumerate() {
        let Ok(offset) = u16::try_from(idx) else {
            break;
        };
        if offset >= body.height {
            break;
        }
        let y = body.y.saturating_add(offset);
        let row_rect = Rect::new(body.x, y, body.width, 1);
        render_row(frame, row_rect, row.line, row.bg);
        if let Some((rel_x, width, target)) = row.trailing_hit {
            let btn_rect = Rect::new(body.x.saturating_add(rel_x), y, width, 1);
            hit_map.monitor_hits.push((btn_rect, target));
        }
        if let Some(target) = row.primary_hit {
            hit_map.monitor_hits.push((row_rect, target));
        }
    }
}

fn draw_toolbar_row(
    frame: &mut Frame<'_>,
    rect: Rect,
    state: &MuxAppState,
    hit_map: &mut MuxHitMap,
    pal: &MuxPalette,
) {
    let ws_count = state.workspaces.len();
    let sess_count = state
        .tabs
        .iter()
        .filter(|t| !t.effective_role().is_director() && !t.effective_role().is_subdirector())
        .count();
    let task_count: usize = state.tabs.iter().map(|t| t.subagents.len()).sum();

    let left_text =
        format!(" ◈ Daemon Monitor   {ws_count} ws · {sess_count} sess · {task_count} tasks");
    let buttons: [(&str, MonitorHitTarget); 5] = [
        ("[d] Director", MonitorHitTarget::StartOrAttachDirector),
        ("[W] +Space", MonitorHitTarget::NewWorkspace),
        ("[n] +Session", MonitorHitTarget::NewSession),
        ("[c] Config", MonitorHitTarget::OpenConfig),
        ("[?] Help", MonitorHitTarget::OpenHelp),
    ];

    let total_w = usize::from(rect.width);
    let left_w = left_text.chars().count();
    let mut visible_buttons = Vec::new();
    let mut buttons_width = 0usize;
    for (label, target) in buttons {
        let item_w = label.chars().count() + 1;
        if left_w + 2 + buttons_width + item_w <= total_w {
            visible_buttons.push((label, target));
            buttons_width += item_w;
        }
    }

    let pad = total_w.saturating_sub(left_w + buttons_width);
    let mut spans = vec![
        Span::styled(
            " ◈ Daemon Monitor",
            Style::default()
                .fg(pal.text)
                .bg(pal.panel_bg)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(
            format!("   {ws_count} ws · {sess_count} sess · {task_count} tasks"),
            Style::default().fg(pal.muted).bg(pal.panel_bg),
        ),
        Span::styled(pad_spaces(pad), Style::default().bg(pal.panel_bg)),
    ];

    let mut cur_x = rect
        .x
        .saturating_add(u16::try_from(left_w + pad).unwrap_or(0));
    for (label, target) in visible_buttons {
        let label_w = u16::try_from(label.chars().count()).unwrap_or(8);
        spans.push(Span::styled(
            label,
            Style::default()
                .fg(pal.accent)
                .bg(pal.active_bg)
                .add_modifier(Modifier::BOLD),
        ));
        spans.push(Span::styled(" ", Style::default().bg(pal.panel_bg)));
        hit_map
            .monitor_hits
            .push((Rect::new(cur_x, rect.y, label_w, 1), target));
        cur_x = cur_x.saturating_add(label_w.saturating_add(1));
    }
    render_row(frame, rect, Line::from(spans), pal.panel_bg);
}

fn push_director_section(
    rows: &mut Vec<DashboardRow>,
    width: u16,
    state: &MuxAppState,
    pal: &MuxPalette,
) {
    let w = usize::from(width);
    rows.push(DashboardRow::plain(
        Line::styled(
            " GLOBAL DIRECTOR  (L3 · manages all workspaces & Sub-directors)",
            Style::default()
                .fg(pal.muted)
                .bg(pal.panel_bg)
                .add_modifier(Modifier::BOLD),
        ),
        pal.panel_bg,
    ));

    if let Some(dir) = state.director_tab() {
        push_director_running_rows(rows, w, dir, pal);
    } else {
        push_director_stopped_rows(rows, w, state, pal);
    }
    rows.push(DashboardRow::plain(Line::raw(""), pal.panel_bg));
}

fn push_director_running_rows(
    rows: &mut Vec<DashboardRow>,
    w: usize,
    dir: &TabDto,
    pal: &MuxPalette,
) {
    let (dot, dot_color) = pal.tab_status_style(dir.status);
    let status_label = tab_status_label(dir.status, dir.exit_code);
    let driver_badge = format!("[{}]", dir.driver.badge());
    let model_part = dir
        .model
        .as_deref()
        .map_or_else(String::new, |m| format!(" {m}"));
    let alive = is_tab_alive(dir);
    let right_cue = if alive {
        " [d] Attach  [p] Prompt "
    } else {
        " [d] Resume "
    };
    let left_str = format!(
        "▎ {dot} ★ {}  {driver_badge}{model_part}  {status_label}",
        clip_chars(&dir.title, 18)
    );
    let pad = w.saturating_sub(left_str.chars().count() + right_cue.chars().count());
    let prompt_w = 10u16;
    let prompt_x = u16::try_from(w.saturating_sub(11)).unwrap_or(0);
    let mut spans = vec![
        Span::styled("▎ ", Style::default().fg(pal.warning).bg(pal.active_bg)),
        Span::styled(
            format!("{dot} "),
            Style::default().fg(dot_color).bg(pal.active_bg),
        ),
        Span::styled(
            format!("★ {}  ", clip_chars(&dir.title, 18)),
            Style::default()
                .fg(pal.warning)
                .bg(pal.active_bg)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(
            driver_badge,
            Style::default()
                .fg(pal.driver_color(dir.driver))
                .bg(pal.active_bg),
        ),
        Span::styled(model_part, Style::default().fg(pal.muted).bg(pal.active_bg)),
        Span::styled(
            format!("  {status_label}"),
            Style::default().fg(dot_color).bg(pal.active_bg),
        ),
        Span::styled(pad_spaces(pad), Style::default().bg(pal.active_bg)),
    ];
    if alive {
        spans.push(Span::styled(
            " [d] Attach ",
            Style::default()
                .fg(pal.text)
                .bg(pal.active_bg)
                .add_modifier(Modifier::BOLD),
        ));
        spans.push(Span::styled(
            " [p] Prompt ",
            Style::default().fg(pal.info).bg(pal.active_bg),
        ));
    } else {
        spans.push(Span::styled(
            " [d] Resume ",
            Style::default()
                .fg(pal.pill_fg)
                .bg(pal.warning)
                .add_modifier(Modifier::BOLD),
        ));
    }
    let line = Line::from(spans);
    rows.push(DashboardRow {
        line,
        bg: pal.active_bg,
        primary_hit: Some(MonitorHitTarget::StartOrAttachDirector),
        trailing_hit: alive.then_some((prompt_x, prompt_w, MonitorHitTarget::PromptDirector)),
    });
    let detail = dir.last_message.as_deref().map_or_else(
        || "    Running with HRN_ROLE=director · full access across all workspaces".to_owned(),
        |msg| format!("    ↳ {}", clip_chars(msg.trim(), w.saturating_sub(8))),
    );
    rows.push(DashboardRow::clickable(
        Line::styled(detail, Style::default().fg(pal.muted).bg(pal.panel_bg)),
        pal.panel_bg,
        MonitorHitTarget::StartOrAttachDirector,
    ));
}

fn push_director_stopped_rows(
    rows: &mut Vec<DashboardRow>,
    w: usize,
    state: &MuxAppState,
    pal: &MuxPalette,
) {
    let cfg = &state.mux_config.director;
    let model_part = cfg
        .model
        .as_deref()
        .map_or_else(String::new, |m| format!(" · {m}"));
    let auto_tag = if cfg.auto_start { " · auto-start" } else { "" };
    let left_text = format!(
        "  ○ ★ Director  [{}]{model_part}{auto_tag}  OFF",
        cfg.driver.badge()
    );
    let cue = " [d] Start Director ";
    let pad = w.saturating_sub(left_text.chars().count() + cue.chars().count());
    let line = Line::from(vec![
        Span::styled("  ○ ", Style::default().fg(pal.muted).bg(pal.panel_bg)),
        Span::styled(
            "★ Director  ",
            Style::default()
                .fg(pal.warning)
                .bg(pal.panel_bg)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(
            format!("[{}]", cfg.driver.badge()),
            Style::default()
                .fg(pal.driver_color(cfg.driver))
                .bg(pal.panel_bg),
        ),
        Span::styled(
            format!("{model_part}{auto_tag}  "),
            Style::default().fg(pal.muted).bg(pal.panel_bg),
        ),
        Span::styled("OFF", Style::default().fg(pal.muted).bg(pal.panel_bg)),
        Span::styled(pad_spaces(pad), Style::default().bg(pal.panel_bg)),
        Span::styled(
            cue,
            Style::default()
                .fg(pal.pill_fg)
                .bg(pal.warning)
                .add_modifier(Modifier::BOLD),
        ),
    ]);
    rows.push(DashboardRow::clickable(
        line,
        pal.panel_bg,
        MonitorHitTarget::StartOrAttachDirector,
    ));
    rows.push(DashboardRow::clickable(
        Line::styled(
            "    On-demand orchestrator across all workspaces · Press [d] or click to launch · [c] to change driver",
            Style::default().fg(pal.muted).bg(pal.panel_bg),
        ),
        pal.panel_bg,
        MonitorHitTarget::StartOrAttachDirector,
    ));
}

fn push_workspaces_section(
    rows: &mut Vec<DashboardRow>,
    width: u16,
    state: &MuxAppState,
    pal: &MuxPalette,
) {
    rows.push(DashboardRow::plain(
        Line::styled(
            " WORKSPACES  (L2 Sub-director → L1 Sessions → L0 Tasks)",
            Style::default()
                .fg(pal.muted)
                .bg(pal.panel_bg)
                .add_modifier(Modifier::BOLD),
        ),
        pal.panel_bg,
    ));

    if state.workspaces.is_empty() {
        rows.push(DashboardRow::clickable(
            Line::styled(
                "  No workspaces yet — press [W] or click here to add a project folder",
                Style::default().fg(pal.subtext).bg(pal.panel_bg),
            ),
            pal.panel_bg,
            MonitorHitTarget::NewWorkspace,
        ));
        return;
    }

    for ws in &state.workspaces {
        push_workspace_card(rows, width, ws, state, pal);
    }
}

fn push_workspace_card(
    rows: &mut Vec<DashboardRow>,
    width: u16,
    ws: &WorkspaceDto,
    state: &MuxAppState,
    pal: &MuxPalette,
) {
    let w = usize::from(width);
    let is_active = state.active_workspace_id.as_deref() == Some(ws.id.as_str());
    let bg = if is_active {
        pal.active_bg
    } else {
        pal.panel_bg
    };
    let sessions = state.workspace_sessions(&ws.id);
    let subdirector = state.workspace_subdirector(&ws.id);
    let mut all_ws_tabs: Vec<&TabDto> = sessions.clone();
    if let Some(sd) = subdirector {
        all_ws_tabs.push(sd);
    }
    let (dot, dot_color) = pal.workspace_rollup(&all_ws_tabs);

    let branch_str = ws
        .git_branch
        .as_deref()
        .map_or_else(String::new, |b| format!("  ⎇ {}", clip_chars(b, 20)));
    let add_label = "[+ Session]";
    let prefix_len =
        2 + 2 + format!("#{} {}", ws.index, ws.name).chars().count() + branch_str.chars().count();
    let max_cwd = w.saturating_sub(prefix_len + add_label.len() + 4);
    let cwd_part = if max_cwd >= 10 {
        format!("  {}", clip_chars(&ws.cwd, max_cwd))
    } else {
        String::new()
    };
    let used = prefix_len + cwd_part.chars().count() + add_label.len() + 1;
    let pad = w.saturating_sub(used);
    let btn_x = u16::try_from(w.saturating_sub(add_label.len() + 1)).unwrap_or(0);
    let btn_w = u16::try_from(add_label.len()).unwrap_or(11);

    let header_line = Line::from(vec![
        Span::styled(
            if is_active { "▎ " } else { "  " },
            Style::default().fg(pal.accent).bg(bg),
        ),
        Span::styled(format!("{dot} "), Style::default().fg(dot_color).bg(bg)),
        Span::styled(
            format!("#{} {}", ws.index, ws.name),
            Style::default()
                .fg(pal.text)
                .bg(bg)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(branch_str, Style::default().fg(pal.info).bg(bg)),
        Span::styled(cwd_part, Style::default().fg(pal.muted).bg(bg)),
        Span::styled(pad_spaces(pad), Style::default().bg(bg)),
        Span::styled(
            add_label,
            Style::default()
                .fg(pal.accent)
                .bg(bg)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(" ", Style::default().bg(bg)),
    ]);
    rows.push(DashboardRow {
        line: header_line,
        bg,
        primary_hit: Some(MonitorHitTarget::SelectWorkspace(ws.id.clone())),
        trailing_hit: Some((
            btn_x,
            btn_w,
            MonitorHitTarget::NewSessionInWorkspace(ws.id.clone()),
        )),
    });

    push_subdirector_row(rows, w, ws, subdirector, state, pal);

    if sessions.is_empty() {
        rows.push(DashboardRow::clickable(
            Line::styled(
                "    ○ No sessions — press [a] default session · [t] shell · [n] pick driver",
                Style::default().fg(pal.muted).bg(pal.panel_bg),
            ),
            pal.panel_bg,
            MonitorHitTarget::NewSessionInWorkspace(ws.id.clone()),
        ));
    } else {
        for (slot, tab) in sessions.iter().enumerate() {
            push_session_row(rows, w, slot + 1, tab, pal);
        }
    }
    rows.push(DashboardRow::plain(Line::raw(""), pal.panel_bg));
}

fn push_subdirector_row(
    rows: &mut Vec<DashboardRow>,
    width: usize,
    ws: &WorkspaceDto,
    subdirector: Option<&TabDto>,
    state: &MuxAppState,
    pal: &MuxPalette,
) {
    let target = MonitorHitTarget::StartOrAttachSubdirector(ws.id.clone());
    if let Some(sd) = subdirector {
        let (dot, dot_color) = pal.tab_status_style(sd.status);
        let status = tab_status_label(sd.status, sd.exit_code);
        let resume_cue = if is_tab_alive(sd) {
            ""
        } else {
            " · [s] resume"
        };
        let msg = sd
            .last_message
            .as_deref()
            .map(|m| format!("  {}", clip_chars(m.trim(), width.saturating_sub(42))))
            .unwrap_or_default();
        let line = Line::from(vec![
            Span::styled("    ", Style::default().bg(pal.panel_bg)),
            Span::styled(
                format!("{dot} "),
                Style::default().fg(dot_color).bg(pal.panel_bg),
            ),
            Span::styled(
                "◆ Sub-director  ",
                Style::default()
                    .fg(pal.info)
                    .bg(pal.panel_bg)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                format!("[{}] ", sd.driver.badge()),
                Style::default()
                    .fg(pal.driver_color(sd.driver))
                    .bg(pal.panel_bg),
            ),
            Span::styled(status, Style::default().fg(dot_color).bg(pal.panel_bg)),
            Span::styled(
                resume_cue,
                Style::default()
                    .fg(pal.warning)
                    .bg(pal.panel_bg)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(msg, Style::default().fg(pal.muted).bg(pal.panel_bg)),
        ]);
        rows.push(DashboardRow::clickable(line, pal.panel_bg, target));
    } else {
        let (drv, model) = state.effective_subdirector_spec(&ws.id);
        let model_part = model
            .as_deref()
            .map_or_else(String::new, |m| format!(" {m}"));
        let line = Line::from(vec![
            Span::styled("    ○ ", Style::default().fg(pal.muted).bg(pal.panel_bg)),
            Span::styled(
                "◆ Sub-director  ",
                Style::default().fg(pal.info).bg(pal.panel_bg),
            ),
            Span::styled(
                format!("[{}]{model_part}  ", driver_tag(drv)),
                Style::default().fg(pal.muted).bg(pal.panel_bg),
            ),
            Span::styled(
                "off · [s] start",
                Style::default().fg(pal.muted).bg(pal.panel_bg),
            ),
        ]);
        rows.push(DashboardRow::clickable(line, pal.panel_bg, target));
    }
}

fn push_session_row(
    rows: &mut Vec<DashboardRow>,
    width: usize,
    slot: usize,
    tab: &TabDto,
    pal: &MuxPalette,
) {
    let (dot, dot_color) = pal.tab_status_style(tab.status);
    let status = tab_status_label(tab.status, tab.exit_code);
    let title = clip_chars(&tab.title, 20);

    let task_summary = if tab.subagents.is_empty() {
        String::new()
    } else {
        let running = tab
            .subagents
            .iter()
            .filter(|s| matches!(s.status, SubagentStatus::Running | SubagentStatus::Queued))
            .count();
        let done = tab
            .subagents
            .iter()
            .filter(|s| s.status == SubagentStatus::Completed)
            .count();
        format!(
            "  · {} tasks ({running} run, {done} done)",
            tab.subagents.len()
        )
    };
    let preview = tab
        .last_message
        .as_deref()
        .map(|m| {
            let max = width.saturating_sub(42 + task_summary.len());
            if max >= 8 {
                format!("  {}", clip_chars(m.trim(), max))
            } else {
                String::new()
            }
        })
        .unwrap_or_default();

    let line = Line::from(vec![
        Span::styled("    ", Style::default().bg(pal.panel_bg)),
        Span::styled(
            format!("{dot} "),
            Style::default().fg(dot_color).bg(pal.panel_bg),
        ),
        Span::styled(
            format!("#{slot} {title} "),
            Style::default().fg(pal.text).bg(pal.panel_bg),
        ),
        Span::styled(
            format!("[{}] ", tab.display_badge()),
            Style::default()
                .fg(pal.driver_color(tab.driver))
                .bg(pal.panel_bg),
        ),
        Span::styled(status, Style::default().fg(dot_color).bg(pal.panel_bg)),
        Span::styled(task_summary, Style::default().fg(pal.info).bg(pal.panel_bg)),
        Span::styled(preview, Style::default().fg(pal.muted).bg(pal.panel_bg)),
    ]);
    rows.push(DashboardRow::clickable(
        line,
        pal.panel_bg,
        MonitorHitTarget::AttachTab(tab.id.clone()),
    ));
}
