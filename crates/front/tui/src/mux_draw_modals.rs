//! Terminal-native rounded overlay modals for `hrn-mux`
//! (`DaemonConfig`, `NewTab`, `NewWorkspace`, `Rename`, `Prompt`, `ConfirmCloseWorkspace`,
//! `ConfirmStopDaemon`, `Help`).

use crate::mux_modals_state::{
    BulkRestartTarget, DaemonConfigForm, MuxModal, NewTabForm, NewWorkspaceForm, RenameTarget,
};
use crate::mux_theme::{MuxPalette, clip_chars};
use hrn_edge_ipc::{AgentDriverKind, MuxStartupView, TabRole};
use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Borders, Clear, Padding, Paragraph, Wrap};

/// Render the active `hrn-mux` modal centered over `area`.
pub(crate) fn draw_modal(frame: &mut Frame<'_>, area: Rect, modal: &MuxModal, pal: &MuxPalette) {
    match modal {
        MuxModal::DaemonConfig(form) => draw_daemon_config_modal(frame, area, form, pal),
        MuxModal::ConfirmStopDaemon => draw_confirm_stop(frame, area, pal),
        MuxModal::ConfirmCloseWorkspace {
            name, tab_count, ..
        } => draw_confirm_close_workspace(frame, area, name, *tab_count, pal),
        MuxModal::ConfirmCloseTab {
            title,
            role,
            driver,
            ..
        } => draw_confirm_close_tab(frame, area, title, *role, *driver, pal),
        MuxModal::RestartTab {
            title,
            role,
            driver,
            same_driver_count,
            ..
        } => draw_restart_tab_modal(frame, area, title, *role, *driver, *same_driver_count, pal),
        MuxModal::BulkRestart {
            workspace_name,
            targets,
            selected,
            ..
        } => draw_bulk_restart_modal(
            frame,
            area,
            workspace_name.as_deref(),
            targets,
            *selected,
            pal,
        ),
        MuxModal::Prompt { tab_id, text } => draw_prompt_modal(frame, area, tab_id, text, pal),
        MuxModal::Rename { target, text } => draw_rename_modal(frame, area, target, text, pal),
        MuxModal::NewTab(form) => draw_new_tab_modal(frame, area, form, pal),
        MuxModal::NewWorkspace(form) => draw_new_workspace_modal(frame, area, form, pal),
        MuxModal::Help => draw_help_modal(frame, area, pal),
    }
}

fn draw_daemon_config_modal(
    frame: &mut Frame<'_>,
    area: Rect,
    form: &DaemonConfigForm,
    pal: &MuxPalette,
) {
    let popup = centered_rect(area, 78, 24);
    frame.render_widget(Clear, popup);
    let title = if form.is_wizard {
        " hrn Daemon Setup Wizard "
    } else {
        " hrn Daemon Config "
    };
    let block = modal_block(title, pal.border_focus, pal);
    let footer_hint = if form.is_wizard {
        "  ←/→/Space change · ↑/↓/Tab field · Enter save & open Monitor · Esc skip"
    } else {
        "  ←/→/Space change · ↑/↓/Tab field · Enter save to config.toml · Esc cancel"
    };

    let mut lines = vec![
        Line::styled(
            "  Hierarchy: Director (all) → Sub-director (workspace) → Session → Task",
            Style::default().fg(pal.subtext),
        ),
        build_detected_drivers_line(&form.detected_drivers, pal),
        Line::raw(""),
    ];
    lines.extend(build_daemon_config_rows(form, pal));
    lines.push(Line::raw(""));
    lines.push(Line::styled(footer_hint, Style::default().fg(pal.muted)));

    frame.render_widget(
        Paragraph::new(lines)
            .block(block)
            .style(Style::default().bg(pal.modal_bg)),
        popup,
    );
}

fn build_daemon_config_rows(form: &DaemonConfigForm, pal: &MuxPalette) -> Vec<Line<'static>> {
    let orch_labels = ["hrn", "claude", "codex", "agy"];
    let sess_labels = ["hrn", "shell", "claude", "codex", "agy"];
    let startup_labels = [
        MuxStartupView::Monitor.label(),
        MuxStartupView::Director.label(),
        MuxStartupView::LastSession.label(),
    ];
    let mut rows = vec![
        choice_row(
            form.field == 0,
            "Director driver ",
            &orch_labels,
            form.director_driver_idx,
            pal,
        ),
        form_field_line(
            form.field == 1,
            "Director model",
            &form.director_model,
            true,
            pal,
        ),
        toggle_row(
            form.field == 2,
            "Director auto   ",
            form.director_auto_start,
            "launch Director when daemon boots",
            pal,
        ),
        choice_row(
            form.field == 3,
            "Sub-dir driver  ",
            &orch_labels,
            form.subdirector_driver_idx,
            pal,
        ),
        form_field_line(
            form.field == 4,
            "Sub-dir model ",
            &form.subdirector_model,
            true,
            pal,
        ),
        toggle_row(
            form.field == 5,
            "Sub-dir auto    ",
            form.subdirector_auto_start,
            "launch Sub-director per workspace",
            pal,
        ),
        choice_row(
            form.field == 6,
            "Default session ",
            &sess_labels,
            form.default_session_driver_idx,
            pal,
        ),
        choice_row(
            form.field == 7,
            "Startup screen  ",
            &startup_labels,
            form.startup_idx,
            pal,
        ),
        toggle_row(
            form.field == 8,
            "Save workspaces ",
            form.persist_workspaces,
            "restore workspaces on daemon boot",
            pal,
        ),
        toggle_row(
            form.field == 9,
            "Save sessions   ",
            form.persist_sessions,
            "persist tabs & resume sessions on boot",
            pal,
        ),
    ];
    rows.extend(build_daemon_guardrail_rows(form, pal));
    rows
}

fn build_daemon_guardrail_rows(form: &DaemonConfigForm, pal: &MuxPalette) -> Vec<Line<'static>> {
    vec![
        limit_row(
            form.field == 10,
            "Max tabs / ws   ",
            form.max_tabs_per_workspace,
            "tabs",
            "auto-prunes exited tabs before capping",
            pal,
        ),
        limit_row(
            form.field == 11,
            "Max total tabs  ",
            form.max_total_tabs,
            "tabs",
            "daemon-wide cap (0 = unlimited)",
            pal,
        ),
        toggle_row(
            form.field == 12,
            "Director wakeup ",
            form.orchestrator_notify,
            "wake idle Directors when delegated tabs finish",
            pal,
        ),
        limit_row(
            form.field == 13,
            "Wakeup cap / hr ",
            form.notify_max_per_hour,
            "/hr",
            "rolling hourly budget per orchestrator (0 = off)",
            pal,
        ),
    ]
}

fn limit_row(
    active: bool,
    label: &str,
    limit: usize,
    unit: &str,
    hint: &str,
    pal: &MuxPalette,
) -> Line<'static> {
    let badge_text = if limit == 0 {
        "[unlimited]".to_owned()
    } else if unit.starts_with('/') {
        format!("[{limit}{unit}]")
    } else {
        format!("[{limit} {unit}]")
    };
    let badge_style = if active {
        Style::default()
            .fg(pal.pill_fg)
            .bg(pal.accent)
            .add_modifier(Modifier::BOLD)
    } else {
        Style::default().fg(pal.text).bg(pal.active_bg)
    };
    Line::from(vec![
        Span::styled(
            if active { "▎ " } else { "  " },
            Style::default().fg(pal.accent),
        ),
        Span::styled(
            label.to_owned(),
            Style::default()
                .fg(if active { pal.text } else { pal.muted })
                .add_modifier(if active {
                    Modifier::BOLD
                } else {
                    Modifier::empty()
                }),
        ),
        Span::styled(badge_text, badge_style),
        Span::styled(format!("  {hint}"), Style::default().fg(pal.muted)),
    ])
}

fn build_detected_drivers_line(
    detected: &[hrn_edge_ipc::DriverAvailabilityDto],
    pal: &MuxPalette,
) -> Line<'static> {
    let mut spans = vec![Span::styled("  CLIs   ", Style::default().fg(pal.muted))];
    if detected.is_empty() {
        spans.push(Span::styled(
            "hrn · claude · codex · agy · shell",
            Style::default().fg(pal.subtext),
        ));
    } else {
        for (i, d) in detected.iter().enumerate() {
            if i > 0 {
                spans.push(Span::raw("  "));
            }
            let (glyph, color) = if d.available {
                ("✓", pal.success)
            } else {
                ("✗", pal.muted)
            };
            spans.push(Span::styled(
                format!("{glyph} {}", d.driver.as_str()),
                Style::default().fg(color),
            ));
        }
    }
    Line::from(spans)
}

fn choice_row(
    active: bool,
    label: &str,
    choices: &[&str],
    selected_idx: usize,
    pal: &MuxPalette,
) -> Line<'static> {
    let mut spans = vec![
        Span::styled(
            if active { "▎ " } else { "  " },
            Style::default().fg(pal.accent),
        ),
        Span::styled(
            label.to_owned(),
            Style::default()
                .fg(if active { pal.text } else { pal.muted })
                .add_modifier(if active {
                    Modifier::BOLD
                } else {
                    Modifier::empty()
                }),
        ),
    ];
    for (idx, item) in choices.iter().enumerate() {
        if idx == selected_idx {
            spans.push(Span::styled(
                format!("[{item}]"),
                Style::default()
                    .fg(pal.pill_fg)
                    .bg(pal.accent)
                    .add_modifier(Modifier::BOLD),
            ));
        } else {
            spans.push(Span::styled(
                format!(" {item} "),
                Style::default().fg(pal.muted),
            ));
        }
        spans.push(Span::raw(" "));
    }
    Line::from(spans)
}

fn toggle_row(
    active: bool,
    label: &str,
    enabled: bool,
    hint: &str,
    pal: &MuxPalette,
) -> Line<'static> {
    let badge = if enabled {
        Span::styled(
            "[ON]",
            Style::default()
                .fg(pal.pill_fg)
                .bg(pal.success)
                .add_modifier(Modifier::BOLD),
        )
    } else {
        Span::styled("[off]", Style::default().fg(pal.muted).bg(pal.active_bg))
    };
    Line::from(vec![
        Span::styled(
            if active { "▎ " } else { "  " },
            Style::default().fg(pal.accent),
        ),
        Span::styled(
            label.to_owned(),
            Style::default()
                .fg(if active { pal.text } else { pal.muted })
                .add_modifier(if active {
                    Modifier::BOLD
                } else {
                    Modifier::empty()
                }),
        ),
        badge,
        Span::styled(format!("  {hint}"), Style::default().fg(pal.muted)),
    ])
}

fn draw_confirm_stop(frame: &mut Frame<'_>, area: Rect, pal: &MuxPalette) {
    let popup = centered_rect(area, 62, 9);
    frame.render_widget(Clear, popup);
    let block = modal_block(" Stop hrn daemon? ", pal.danger, pal);
    let lines = vec![
        Line::styled(
            "Close every workspace and session, and stop the background daemon?",
            Style::default().fg(pal.text),
        ),
        Line::raw(""),
        Line::from(vec![
            Span::styled(
                " y / Enter ",
                Style::default()
                    .fg(pal.pill_fg)
                    .bg(pal.danger)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(" Stop daemon   ", Style::default().fg(pal.subtext)),
            Span::styled(
                " Esc / n ",
                Style::default()
                    .fg(pal.text)
                    .bg(pal.active_bg)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(" Cancel", Style::default().fg(pal.subtext)),
        ]),
    ];
    frame.render_widget(
        Paragraph::new(lines)
            .block(block)
            .style(Style::default().bg(pal.modal_bg))
            .wrap(Wrap { trim: false }),
        popup,
    );
}

fn draw_confirm_close_workspace(
    frame: &mut Frame<'_>,
    area: Rect,
    name: &str,
    tab_count: usize,
    pal: &MuxPalette,
) {
    let popup = centered_rect(area, 62, 9);
    frame.render_widget(Clear, popup);
    let block = modal_block(" Close workspace? ", pal.danger, pal);
    let summary = if tab_count == 0 {
        format!("Remove workspace `{name}`?")
    } else if tab_count == 1 {
        format!("Close workspace `{name}` and terminate its 1 running session?")
    } else {
        format!("Close workspace `{name}` and terminate its {tab_count} running sessions?")
    };
    let lines = vec![
        Line::styled(summary, Style::default().fg(pal.text)),
        Line::raw(""),
        Line::from(vec![
            Span::styled(
                " y / Enter ",
                Style::default()
                    .fg(pal.pill_fg)
                    .bg(pal.danger)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(" Close workspace   ", Style::default().fg(pal.subtext)),
            Span::styled(
                " Esc / n ",
                Style::default()
                    .fg(pal.text)
                    .bg(pal.active_bg)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(" Cancel", Style::default().fg(pal.subtext)),
        ]),
    ];
    frame.render_widget(
        Paragraph::new(lines)
            .block(block)
            .style(Style::default().bg(pal.modal_bg))
            .wrap(Wrap { trim: false }),
        popup,
    );
}

fn draw_confirm_close_tab(
    frame: &mut Frame<'_>,
    area: Rect,
    title: &str,
    role: TabRole,
    driver: AgentDriverKind,
    pal: &MuxPalette,
) {
    let popup = centered_rect(area, 64, 10);
    frame.render_widget(Clear, popup);
    let modal_title = format!(" Close {}? ", role.label());
    let block = modal_block(&modal_title, pal.danger, pal);
    let summary = format!(
        "Close running {} `{}` [{}]?",
        role.label(),
        clip_chars(title, 28),
        driver.badge()
    );
    let detail = match role {
        TabRole::Director => "Conversation history stays saved — press [d] later to resume it.",
        TabRole::Subdirector => "Conversation history stays saved — press [s] later to resume it.",
        TabRole::Session => "The running agent process and any child subagents will be stopped.",
    };
    let lines = vec![
        Line::styled(summary, Style::default().fg(pal.text)),
        Line::styled(detail, Style::default().fg(pal.muted)),
        Line::raw(""),
        Line::from(vec![
            Span::styled(
                " y / Enter ",
                Style::default()
                    .fg(pal.pill_fg)
                    .bg(pal.danger)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(" Close   ", Style::default().fg(pal.subtext)),
            Span::styled(
                " Esc / n ",
                Style::default()
                    .fg(pal.text)
                    .bg(pal.active_bg)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(" Cancel", Style::default().fg(pal.subtext)),
        ]),
    ];
    frame.render_widget(
        Paragraph::new(lines)
            .block(block)
            .style(Style::default().bg(pal.modal_bg))
            .wrap(Wrap { trim: false }),
        popup,
    );
}

fn draw_restart_tab_modal(
    frame: &mut Frame<'_>,
    area: Rect,
    title: &str,
    role: TabRole,
    driver: AgentDriverKind,
    same_driver_count: usize,
    pal: &MuxPalette,
) {
    let height = if same_driver_count > 1 { 11 } else { 10 };
    let popup = centered_rect(area, 66, height);
    frame.render_widget(Clear, popup);
    let heading = format!(
        " Restart {} `{}` [{}] ",
        role.label(),
        clip_chars(title, 24),
        driver.badge()
    );
    let block = modal_block(&heading, pal.border_focus, pal);
    let mut lines = vec![
        Line::from(vec![
            Span::styled(
                " r / Enter ",
                Style::default()
                    .fg(pal.pill_fg)
                    .bg(pal.accent)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                " Restart & resume saved session",
                Style::default().fg(pal.text),
            ),
        ]),
        Line::from(vec![
            Span::styled(
                "     f     ",
                Style::default()
                    .fg(pal.text)
                    .bg(pal.active_bg)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                " Restart fresh (new conversation)",
                Style::default().fg(pal.subtext),
            ),
        ]),
    ];
    if same_driver_count > 1 {
        lines.push(Line::from(vec![
            Span::styled(
                "     d     ",
                Style::default()
                    .fg(pal.pill_fg)
                    .bg(pal.warning)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                format!(
                    " Restart all {same_driver_count} {} tabs (--resume)",
                    driver.badge()
                ),
                Style::default().fg(pal.text),
            ),
        ]));
    }
    lines.push(Line::raw(""));
    lines.push(Line::styled(
        "Esc / n cancel",
        Style::default().fg(pal.muted),
    ));
    frame.render_widget(
        Paragraph::new(lines)
            .block(block)
            .style(Style::default().bg(pal.modal_bg))
            .wrap(Wrap { trim: false }),
        popup,
    );
}

fn draw_bulk_restart_modal(
    frame: &mut Frame<'_>,
    area: Rect,
    workspace_name: Option<&str>,
    targets: &[BulkRestartTarget],
    selected: usize,
    pal: &MuxPalette,
) {
    let h = u16::try_from(targets.len().saturating_add(7)).unwrap_or(12);
    let popup = centered_rect(area, 64, h.clamp(9, 18));
    frame.render_widget(Clear, popup);
    let heading = match workspace_name {
        Some(ws) => format!(" Bulk Restart · {} ", clip_chars(ws, 28)),
        None => " Bulk Restart Tabs ".to_owned(),
    };
    let block = modal_block(&heading, pal.border_focus, pal);
    let mut lines = Vec::with_capacity(targets.len() + 3);
    for (idx, target) in targets.iter().enumerate() {
        let active = idx == selected;
        let label = match target {
            BulkRestartTarget::Driver { driver, count } => {
                format!("All [{}] tabs ({count})", driver.badge())
            }
            BulkRestartTarget::Exited { count } => {
                format!("All exited / errored tabs ({count})")
            }
            BulkRestartTarget::All { count } => format!("All tabs in scope ({count})"),
        };
        lines.push(Line::from(vec![
            Span::styled(
                if active { "▎ " } else { "  " },
                Style::default().fg(pal.accent),
            ),
            Span::styled(
                label,
                Style::default()
                    .fg(if active { pal.text } else { pal.subtext })
                    .bg(if active { pal.active_bg } else { pal.modal_bg })
                    .add_modifier(if active {
                        Modifier::BOLD
                    } else {
                        Modifier::empty()
                    }),
            ),
        ]));
    }
    lines.push(Line::raw(""));
    lines.push(Line::styled(
        "  ↑/↓ select · Enter/r resume · f fresh · Esc cancel",
        Style::default().fg(pal.muted),
    ));
    frame.render_widget(
        Paragraph::new(lines)
            .block(block)
            .style(Style::default().bg(pal.modal_bg)),
        popup,
    );
}

fn draw_prompt_modal(
    frame: &mut Frame<'_>,
    area: Rect,
    tab_id: &str,
    text: &str,
    pal: &MuxPalette,
) {
    let popup = centered_rect(area, 68, 10);
    frame.render_widget(Clear, popup);
    let title = format!(" Send Prompt -> {tab_id} ");
    let block = modal_block(&title, pal.border_focus, pal);
    let lines = vec![
        Line::from(vec![
            Span::styled(text, Style::default().fg(pal.text)),
            Span::styled("▏", Style::default().fg(pal.accent)),
        ]),
        Line::raw(""),
        Line::styled("Enter send · Esc cancel", Style::default().fg(pal.muted)),
    ];
    frame.render_widget(
        Paragraph::new(lines)
            .block(block)
            .style(Style::default().bg(pal.modal_bg))
            .wrap(Wrap { trim: false }),
        popup,
    );
}

fn draw_rename_modal(
    frame: &mut Frame<'_>,
    area: Rect,
    target: &RenameTarget,
    text: &str,
    pal: &MuxPalette,
) {
    let popup = centered_rect(area, 56, 8);
    frame.render_widget(Clear, popup);
    let title = match target {
        RenameTarget::Workspace { current, .. } => {
            format!(" Rename Workspace `{}` ", clip_chars(current, 24))
        }
        RenameTarget::Tab { current, .. } => {
            format!(" Rename Session `{}` ", clip_chars(current, 24))
        }
    };
    let block = modal_block(&title, pal.border_focus, pal);
    let lines = vec![
        Line::from(vec![
            Span::styled("Name  ", Style::default().fg(pal.muted)),
            Span::styled(
                text,
                Style::default().fg(pal.text).add_modifier(Modifier::BOLD),
            ),
            Span::styled("▏", Style::default().fg(pal.accent)),
        ]),
        Line::raw(""),
        Line::styled("Enter save · Esc cancel", Style::default().fg(pal.muted)),
    ];
    frame.render_widget(
        Paragraph::new(lines)
            .block(block)
            .style(Style::default().bg(pal.modal_bg)),
        popup,
    );
}

fn draw_new_tab_modal(frame: &mut Frame<'_>, area: Rect, form: &NewTabForm, pal: &MuxPalette) {
    let popup = centered_rect(area, 72, 13);
    frame.render_widget(Clear, popup);
    let title = match &form.workspace_label {
        Some(ws) => format!(" New Session · {} ", clip_chars(ws, 28)),
        None => " New Session ".to_owned(),
    };
    let block = modal_block(&title, pal.border_focus, pal);

    let mut driver_spans = vec![
        Span::styled(
            if form.field == 0 { "▎ " } else { "  " },
            Style::default().fg(pal.accent),
        ),
        Span::styled(
            "Driver  ",
            Style::default()
                .fg(if form.field == 0 { pal.text } else { pal.muted })
                .add_modifier(if form.field == 0 {
                    Modifier::BOLD
                } else {
                    Modifier::empty()
                }),
        ),
    ];
    for (i, d) in NewTabForm::DRIVERS.iter().enumerate() {
        let active = i == form.driver_idx;
        if active {
            driver_spans.push(Span::styled(
                format!("[{}]", d.as_str()),
                Style::default()
                    .fg(pal.pill_fg)
                    .bg(pal.accent)
                    .add_modifier(Modifier::BOLD),
            ));
        } else {
            driver_spans.push(Span::styled(
                format!(" {} ", d.as_str()),
                Style::default().fg(pal.muted),
            ));
        }
        driver_spans.push(Span::raw(" "));
    }

    let lines = vec![
        Line::from(driver_spans),
        form_field_line(form.field == 1, "CWD   ", &form.cwd, false, pal),
        form_field_line(form.field == 2, "Title ", &form.title, true, pal),
        form_field_line(form.field == 3, "Model ", &form.model, true, pal),
        form_field_line(form.field == 4, "Prompt", &form.prompt, true, pal),
        Line::raw(""),
        Line::styled(
            "  ←/→ or 1-5 driver · Tab/↑↓ field · Enter open · Esc cancel",
            Style::default().fg(pal.muted),
        ),
    ];
    frame.render_widget(
        Paragraph::new(lines)
            .block(block)
            .style(Style::default().bg(pal.modal_bg)),
        popup,
    );
}

fn draw_new_workspace_modal(
    frame: &mut Frame<'_>,
    area: Rect,
    form: &NewWorkspaceForm,
    pal: &MuxPalette,
) {
    let popup = centered_rect(area, 72, 11);
    frame.render_widget(Clear, popup);
    let block = modal_block(" New Workspace ", pal.border_focus, pal);

    let mut init_spans = vec![
        Span::styled(
            if form.field == 2 { "▎ " } else { "  " },
            Style::default().fg(pal.accent),
        ),
        Span::styled(
            "Open    ",
            Style::default()
                .fg(if form.field == 2 { pal.text } else { pal.muted })
                .add_modifier(if form.field == 2 {
                    Modifier::BOLD
                } else {
                    Modifier::empty()
                }),
        ),
    ];
    for (i, opt) in NewWorkspaceForm::INITIAL_DRIVERS.iter().enumerate() {
        let active = i == form.initial_driver_idx;
        let label = opt.map_or("none", |d| d.as_str());
        if active {
            init_spans.push(Span::styled(
                format!("[{label}]"),
                Style::default()
                    .fg(pal.pill_fg)
                    .bg(pal.accent)
                    .add_modifier(Modifier::BOLD),
            ));
        } else {
            init_spans.push(Span::styled(
                format!(" {label} "),
                Style::default().fg(pal.muted),
            ));
        }
        init_spans.push(Span::raw(" "));
    }

    let lines = vec![
        form_field_line(form.field == 0, "Name  ", &form.name, true, pal),
        form_field_line(form.field == 1, "Dir   ", &form.cwd, false, pal),
        Line::from(init_spans),
        Line::raw(""),
        Line::styled(
            "  Tab/↑↓ field · ←/→ initial session · Enter create · Esc cancel",
            Style::default().fg(pal.muted),
        ),
    ];
    frame.render_widget(
        Paragraph::new(lines)
            .block(block)
            .style(Style::default().bg(pal.modal_bg)),
        popup,
    );
}

fn draw_help_modal(frame: &mut Frame<'_>, area: Rect, pal: &MuxPalette) {
    let popup = centered_rect(area, 78, 26);
    frame.render_widget(Clear, popup);
    let block = modal_block(
        " hrn Daemon · Shortcuts & Hierarchy ",
        pal.border_focus,
        pal,
    );
    let row = |key: &'static str, desc: &'static str| {
        Line::from(vec![
            Span::styled(
                format!("  {key:<16}"),
                Style::default().fg(pal.text).add_modifier(Modifier::BOLD),
            ),
            Span::styled(desc, Style::default().fg(pal.subtext)),
        ])
    };
    let section = |title: &'static str| {
        Line::styled(
            format!("  {title}"),
            Style::default().fg(pal.muted).add_modifier(Modifier::BOLD),
        )
    };
    let lines = vec![
        section("4-TIER HIERARCHY: Director (all) → Sub-director (ws) → Session → Task"),
        row("m / M  (or Esc)", "Open Daemon Monitor Dashboard"),
        row(
            "d / 0",
            "Start or attach L3 Global Director (all workspaces)",
        ),
        row("s", "Start or attach L2 Workspace Sub-director (scoped)"),
        row("c", "Open Daemon Config (drivers, models, limits)"),
        Line::raw(""),
        section("ATTACHED PTY  &  CTRL+B PREFIX"),
        row("F12 / Ctrl+]", "Switch to Navigation mode (also Alt+Esc)"),
        row(
            "Ctrl+b then ...",
            "m monitor · 0/D director · s sub-dir · C config · b sidebar",
        ),
        row(
            "Ctrl+b then ...",
            "a session · t shell · n/c new · W space · 1-9 tab · [/] cycle",
        ),
        row(
            "Ctrl+b r / R / x",
            "Rename / Restart (--resume or group) / Close session",
        ),
        row("Ctrl+b d", "Detach TUI (daemon and tabs stay alive)"),
        row(
            "Wheel / S-PgUp",
            "Scroll PTY app or local scrollback (End/Esc returns to live)",
        ),
        row(
            "Shift+drag",
            "Select and copy text while TUI mouse capture is active",
        ),
        Line::raw(""),
        section("NAVIGATION & MONITOR MODE"),
        row(
            "j / k / ↑ / ↓",
            "Navigate Monitor, Director, Workspaces, Sub-dir, Sessions & Tasks",
        ),
        row(
            "Enter / i",
            "Attach PTY or start selected Director / Sub-director",
        ),
        row(
            "a / t / n",
            "Quick default session / Shell / Pick session driver",
        ),
        row(
            "W / r / R / p / x",
            "New space / Rename / Restart-resume / Prompt / Close",
        ),
        row(
            "h / l  or  1..9",
            "Cycle or jump to sessions #1..9 in active workspace",
        ),
        row(
            "b / q / Q",
            "Cycle sidebar / Detach TUI (daemon stays alive) / Stop daemon",
        ),
    ];
    frame.render_widget(
        Paragraph::new(lines)
            .block(block)
            .style(Style::default().bg(pal.modal_bg)),
        popup,
    );
}

fn form_field_line(
    active: bool,
    label: &str,
    value: &str,
    optional: bool,
    pal: &MuxPalette,
) -> Line<'static> {
    let bar = if active { "▎ " } else { "  " };
    let label_style = Style::default()
        .fg(if active { pal.text } else { pal.muted })
        .add_modifier(if active {
            Modifier::BOLD
        } else {
            Modifier::empty()
        });
    let mut spans = vec![
        Span::styled(bar, Style::default().fg(pal.accent)),
        Span::styled(format!("{label}  "), label_style),
    ];
    if value.is_empty() && optional && !active {
        spans.push(Span::styled("(optional)", Style::default().fg(pal.muted)));
    } else {
        spans.push(Span::styled(
            value.to_owned(),
            Style::default().fg(if active { pal.text } else { pal.subtext }),
        ));
        if active {
            spans.push(Span::styled("▏", Style::default().fg(pal.accent)));
        }
    }
    Line::from(spans)
}

fn modal_block<'a>(
    title: &'a str,
    border_color: ratatui::style::Color,
    pal: &MuxPalette,
) -> Block<'a> {
    Block::default()
        .title(Span::styled(
            title,
            Style::default().fg(pal.text).add_modifier(Modifier::BOLD),
        ))
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(border_color).bg(pal.modal_bg))
        .padding(Padding::new(1, 1, 1, 0))
        .style(Style::default().bg(pal.modal_bg))
}

fn centered_rect(area: Rect, width: u16, height: u16) -> Rect {
    let w = width
        .min(area.width.saturating_sub(2))
        .max(28)
        .min(area.width);
    let h = height
        .min(area.height.saturating_sub(2))
        .max(6)
        .min(area.height);
    let x = area.x.saturating_add(area.width.saturating_sub(w) / 2);
    let y = area.y.saturating_add(area.height.saturating_sub(h) / 2);
    Rect::new(x, y, w, h)
}
