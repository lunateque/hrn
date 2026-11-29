//! Catppuccin Mocha rounded overlay modals for `hrn-mux`
//! (`NewTab`, `NewWorkspace`, `Rename`, `Prompt`, `ConfirmCloseWorkspace`, `ConfirmStopDaemon`, `Help`).

use crate::mux_state::{MuxModal, NewTabForm, NewWorkspaceForm, RenameTarget};
use crate::mux_theme::{MuxPalette, clip_chars};
use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Borders, Clear, Padding, Paragraph, Wrap};

/// Render the active `hrn-mux` modal centered over `area`.
pub(crate) fn draw_modal(frame: &mut Frame<'_>, area: Rect, modal: &MuxModal, pal: &MuxPalette) {
    match modal {
        MuxModal::ConfirmStopDaemon => draw_confirm_stop(frame, area, pal),
        MuxModal::ConfirmCloseWorkspace {
            name, tab_count, ..
        } => draw_confirm_close_workspace(frame, area, name, *tab_count, pal),
        MuxModal::Prompt { tab_id, text } => draw_prompt_modal(frame, area, tab_id, text, pal),
        MuxModal::Rename { target, text } => draw_rename_modal(frame, area, target, text, pal),
        MuxModal::NewTab(form) => draw_new_tab_modal(frame, area, form, pal),
        MuxModal::NewWorkspace(form) => draw_new_workspace_modal(frame, area, form, pal),
        MuxModal::Help => draw_help_modal(frame, area, pal),
    }
}

fn draw_confirm_stop(frame: &mut Frame<'_>, area: Rect, pal: &MuxPalette) {
    let popup = centered_rect(area, 62, 9);
    frame.render_widget(Clear, popup);
    let block = modal_block(" Stop hrn daemon? ", pal.red, pal);
    let lines = vec![
        Line::styled(
            "Close every workspace and terminal, and stop the background daemon?",
            Style::default().fg(pal.text),
        ),
        Line::raw(""),
        Line::from(vec![
            Span::styled(
                " y / Enter ",
                Style::default()
                    .fg(pal.crust)
                    .bg(pal.red)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(" Stop daemon   ", Style::default().fg(pal.subtext0)),
            Span::styled(
                " Esc / n ",
                Style::default()
                    .fg(pal.text)
                    .bg(pal.surface0)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(" Cancel", Style::default().fg(pal.subtext0)),
        ]),
    ];
    frame.render_widget(
        Paragraph::new(lines)
            .block(block)
            .style(Style::default().bg(pal.mantle))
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
    let block = modal_block(" Close workspace? ", pal.red, pal);
    let summary = if tab_count == 0 {
        format!("Remove workspace `{name}`?")
    } else if tab_count == 1 {
        format!("Close workspace `{name}` and terminate its 1 running tab?")
    } else {
        format!("Close workspace `{name}` and terminate its {tab_count} running tabs?")
    };
    let lines = vec![
        Line::styled(summary, Style::default().fg(pal.text)),
        Line::raw(""),
        Line::from(vec![
            Span::styled(
                " y / Enter ",
                Style::default()
                    .fg(pal.crust)
                    .bg(pal.red)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(" Close workspace   ", Style::default().fg(pal.subtext0)),
            Span::styled(
                " Esc / n ",
                Style::default()
                    .fg(pal.text)
                    .bg(pal.surface0)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(" Cancel", Style::default().fg(pal.subtext0)),
        ]),
    ];
    frame.render_widget(
        Paragraph::new(lines)
            .block(block)
            .style(Style::default().bg(pal.mantle))
            .wrap(Wrap { trim: false }),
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
    let block = modal_block(&title, pal.accent, pal);
    let lines = vec![
        Line::from(vec![
            Span::styled(text, Style::default().fg(pal.text)),
            Span::styled("▏", Style::default().fg(pal.accent)),
        ]),
        Line::raw(""),
        Line::styled("Enter send · Esc cancel", Style::default().fg(pal.overlay0)),
    ];
    frame.render_widget(
        Paragraph::new(lines)
            .block(block)
            .style(Style::default().bg(pal.mantle))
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
        RenameTarget::Tab { current, .. } => format!(" Rename Tab `{}` ", clip_chars(current, 24)),
    };
    let block = modal_block(&title, pal.accent, pal);
    let lines = vec![
        Line::from(vec![
            Span::styled("Name  ", Style::default().fg(pal.subtext0)),
            Span::styled(
                text,
                Style::default().fg(pal.text).add_modifier(Modifier::BOLD),
            ),
            Span::styled("▏", Style::default().fg(pal.accent)),
        ]),
        Line::raw(""),
        Line::styled("Enter save · Esc cancel", Style::default().fg(pal.overlay0)),
    ];
    frame.render_widget(
        Paragraph::new(lines)
            .block(block)
            .style(Style::default().bg(pal.mantle)),
        popup,
    );
}

fn draw_new_tab_modal(frame: &mut Frame<'_>, area: Rect, form: &NewTabForm, pal: &MuxPalette) {
    let popup = centered_rect(area, 72, 13);
    frame.render_widget(Clear, popup);
    let title = match &form.workspace_label {
        Some(ws) => format!(" New Terminal / Agent · {} ", clip_chars(ws, 28)),
        None => " New Terminal / Agent ".to_owned(),
    };
    let block = modal_block(&title, pal.accent, pal);

    let mut driver_spans = vec![
        Span::styled(
            if form.field == 0 { "▎ " } else { "  " },
            Style::default().fg(pal.accent),
        ),
        Span::styled(
            "Driver  ",
            Style::default()
                .fg(if form.field == 0 {
                    pal.accent
                } else {
                    pal.subtext0
                })
                .add_modifier(if form.field == 0 {
                    Modifier::BOLD
                } else {
                    Modifier::empty()
                }),
        ),
    ];
    for (i, d) in NewTabForm::DRIVERS.iter().enumerate() {
        let active = i == form.driver_idx;
        let color = pal.driver_color(*d);
        if active {
            driver_spans.push(Span::styled(
                format!("[{}]", d.as_str()),
                Style::default()
                    .fg(pal.crust)
                    .bg(color)
                    .add_modifier(Modifier::BOLD),
            ));
        } else {
            driver_spans.push(Span::styled(
                format!(" {} ", d.as_str()),
                Style::default().fg(pal.subtext0),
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
            "  ←/→ driver · Tab/↑↓ field · Enter spawn · Esc cancel",
            Style::default().fg(pal.overlay0),
        ),
    ];
    frame.render_widget(
        Paragraph::new(lines)
            .block(block)
            .style(Style::default().bg(pal.mantle)),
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
    let block = modal_block(" New Workspace ", pal.accent, pal);

    let mut init_spans = vec![
        Span::styled(
            if form.field == 2 { "▎ " } else { "  " },
            Style::default().fg(pal.accent),
        ),
        Span::styled(
            "Open    ",
            Style::default()
                .fg(if form.field == 2 {
                    pal.accent
                } else {
                    pal.subtext0
                })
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
        let color = opt.map_or(pal.overlay0, |d| pal.driver_color(d));
        if active {
            init_spans.push(Span::styled(
                format!("[{label}]"),
                Style::default()
                    .fg(pal.crust)
                    .bg(color)
                    .add_modifier(Modifier::BOLD),
            ));
        } else {
            init_spans.push(Span::styled(
                format!(" {label} "),
                Style::default().fg(pal.subtext0),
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
            "  Tab/↑↓ field · ←/→ initial tab · Enter create · Esc cancel",
            Style::default().fg(pal.overlay0),
        ),
    ];
    frame.render_widget(
        Paragraph::new(lines)
            .block(block)
            .style(Style::default().bg(pal.mantle)),
        popup,
    );
}

fn draw_help_modal(frame: &mut Frame<'_>, area: Rect, pal: &MuxPalette) {
    let popup = centered_rect(area, 74, 20);
    frame.render_widget(Clear, popup);
    let block = modal_block(" hrn-mux · Shortcuts ", pal.accent, pal);
    let row = |key: &'static str, desc: &'static str| {
        Line::from(vec![
            Span::styled(
                format!("  {key:<16}"),
                Style::default().fg(pal.accent).add_modifier(Modifier::BOLD),
            ),
            Span::styled(desc, Style::default().fg(pal.text)),
        ])
    };
    let section = |title: &'static str| {
        Line::styled(
            format!("  {title}"),
            Style::default()
                .fg(pal.overlay0)
                .add_modifier(Modifier::BOLD),
        )
    };
    let lines = vec![
        section("NAVIGATION MODE"),
        row(
            "j / k / ↑ / ↓",
            "Select workspace, terminal, subagent, or #0 Conductor",
        ),
        row(
            "Enter / i",
            "Attach PTY (or activate workspace / launch #0)",
        ),
        row("t", "Quick-open a Shell terminal in the active workspace"),
        row("n / c", "New AI agent or shell tab modal"),
        row("W", "Create a new project workspace"),
        row("r", "Rename selected workspace or tab"),
        row(
            "h / l  or  [ / ]",
            "Previous / next tab in active workspace",
        ),
        row(
            "1..9  /  0",
            "Jump to tab #1..9 in workspace / Tab #0 Conductor",
        ),
        row(
            "p / x / b",
            "Send prompt / Close tab or workspace / Cycle sidebar",
        ),
        row("q / Q", "Detach TUI (daemon stays alive) / Stop daemon"),
        Line::raw(""),
        section("ATTACHED PTY  &  CTRL+B PREFIX"),
        row("F12 / Ctrl+]", "Return to Navigation mode (also Alt+Esc)"),
        row(
            "Ctrl+b then ...",
            "t shell · c agent · W space · 1-9 tab · [/] cycle · r rename · d detach",
        ),
        row(
            "Mouse",
            "Click workspaces, tabs, +, mode pill, or terminal viewport",
        ),
    ];
    frame.render_widget(
        Paragraph::new(lines)
            .block(block)
            .style(Style::default().bg(pal.mantle)),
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
        .fg(if active { pal.accent } else { pal.subtext0 })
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
        spans.push(Span::styled(
            "(optional)",
            Style::default().fg(pal.overlay0),
        ));
    } else {
        spans.push(Span::styled(
            value.to_owned(),
            Style::default().fg(if active { pal.text } else { pal.subtext0 }),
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
            Style::default()
                .fg(border_color)
                .add_modifier(Modifier::BOLD),
        ))
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(border_color).bg(pal.mantle))
        .padding(Padding::new(1, 1, 1, 0))
        .style(Style::default().bg(pal.mantle))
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
