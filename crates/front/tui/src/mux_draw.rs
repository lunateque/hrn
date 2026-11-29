//! Fullscreen Ratatui renderer for `hrn-mux`: collapsible agent/subagent sidebar, live colored
//! `vt100` PTY viewport, Tier A/B read-only artifact viewer, overlays, and status bar.

use crate::mux_state::{MuxAppState, MuxModal, MuxMode, NavEntry, NewTabForm, SIDEBAR_WIDTH};
use hrn_edge_ipc::{SubagentPaneDto, SubagentStatus, SubagentTier, TabDto, TabStatus};
use ratatui::Frame;
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, Paragraph, Wrap};

const MIN_SIDEBAR_COLS: u16 = 72;

/// Render the entire fullscreen `hrn-mux` frame and position the hardware cursor when attached.
pub(crate) fn draw(frame: &mut Frame<'_>, state: &MuxAppState) {
    let area = frame.area();
    if area.width < 10 || area.height < 4 {
        return;
    }

    let vertical = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(1),
            Constraint::Min(1),
            Constraint::Length(1),
        ])
        .split(area);
    let header_area = vertical.first().copied().unwrap_or(area);
    let body_area = vertical.get(1).copied().unwrap_or(area);
    let footer_area = vertical.get(2).copied().unwrap_or(area);

    draw_header(frame, header_area, state);
    draw_footer(frame, footer_area, state);

    let show_sidebar = state.sidebar_open && body_area.width >= MIN_SIDEBAR_COLS;
    let main_area = if show_sidebar {
        let horiz = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([Constraint::Length(SIDEBAR_WIDTH), Constraint::Min(1)])
            .split(body_area);
        let sidebar_area = horiz.first().copied().unwrap_or(body_area);
        draw_sidebar(frame, sidebar_area, state);
        horiz.get(1).copied().unwrap_or(body_area)
    } else {
        body_area
    };

    draw_main_pane(frame, main_area, state);

    if let Some(modal) = &state.modal {
        draw_modal(frame, area, modal);
    }
}

fn draw_header(frame: &mut Frame<'_>, area: Rect, state: &MuxAppState) {
    let mode_span = match state.mode {
        MuxMode::Nav => Span::styled(
            " NAV ",
            Style::default()
                .fg(Color::Black)
                .bg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        ),
        MuxMode::Attached => Span::styled(
            " PTY ",
            Style::default()
                .fg(Color::Black)
                .bg(Color::Green)
                .add_modifier(Modifier::BOLD),
        ),
    };
    let active_label = match state.selected_subagent() {
        Some((tab, sub)) => format!(
            " #{} {} > {} [{}] ({})",
            tab.index, tab.title, sub.id, sub.role, sub.runtime
        ),
        None => match state.selected_tab() {
            Some(tab) => {
                let status_tag = tab_status_label(tab.status, tab.exit_code);
                format!(
                    " #{} {} [{}] [{status_tag}] · {}",
                    tab.index,
                    tab.title,
                    tab.driver.badge(),
                    tab.cwd
                )
            }
            None => " hrn-mux · no active tabs".to_owned(),
        },
    };
    let line = Line::from(vec![
        mode_span,
        Span::styled(
            active_label,
            Style::default().fg(Color::White).bg(Color::DarkGray),
        ),
    ]);
    frame.render_widget(
        Paragraph::new(line).style(Style::default().bg(Color::DarkGray)),
        area,
    );
}

fn draw_footer(frame: &mut Frame<'_>, area: Rect, state: &MuxAppState) {
    let text = if let Some(notice) = &state.status_notice {
        format!(" ! {notice}")
    } else if state.mode == MuxMode::Attached {
        " Attached PTY · [F12 / Ctrl+]] Nav · [Alt+0..9] Switch · [Alt+n] New · [Alt+q] Detach"
            .to_owned()
    } else {
        " [j/k] Select · [Enter] Attach · [0] Conductor · [n] New · [p] Prompt · [x] Close · [b] Sidebar · [q] Detach · [Q] Stop"
            .to_owned()
    };
    let style = if state.status_notice.is_some() {
        Style::default().fg(Color::Yellow).bg(Color::DarkGray)
    } else {
        Style::default().fg(Color::Gray).bg(Color::DarkGray)
    };
    frame.render_widget(Paragraph::new(text).style(style), area);
}

fn draw_sidebar(frame: &mut Frame<'_>, area: Rect, state: &MuxAppState) {
    let block = Block::default()
        .title(" hrn-mux ")
        .borders(Borders::RIGHT)
        .border_style(Style::default().fg(Color::DarkGray));
    let inner = block.inner(area);
    frame.render_widget(block, area);

    let mut lines: Vec<Line<'_>> = Vec::new();
    if state.nav_items.is_empty() {
        lines.push(Line::styled(
            " (empty — press `n`)",
            Style::default().fg(Color::DarkGray),
        ));
    } else {
        for (idx, item) in state.nav_items.iter().enumerate() {
            let is_sel = idx == state.selected;
            match item {
                NavEntry::Tab { tab_id } => {
                    if let Some(tab) = state.tabs.iter().find(|t| t.id == *tab_id) {
                        lines.push(format_tab_row(
                            tab,
                            is_sel,
                            state.expanded_tabs.contains(tab_id),
                        ));
                    }
                }
                NavEntry::Subagent { tab_id, sub_id } => {
                    if let Some(sub) = state
                        .tabs
                        .iter()
                        .find(|t| t.id == *tab_id)
                        .and_then(|t| t.subagents.iter().find(|s| s.id == *sub_id))
                    {
                        lines.push(format_sub_row(sub, is_sel));
                    }
                }
            }
        }
    }
    frame.render_widget(Paragraph::new(lines), inner);
}

fn format_tab_row(tab: &TabDto, selected: bool, expanded: bool) -> Line<'static> {
    let (glyph, color) = tab_status_style(tab.status);
    let tree_mark = if tab.subagents.is_empty() {
        " "
    } else if expanded {
        "▾"
    } else {
        "▸"
    };
    let bg = if selected { Color::Blue } else { Color::Reset };
    let fg = if selected { Color::White } else { Color::Gray };
    let crown = if tab.is_conductor { "★" } else { "#" };
    let title: String = tab.title.chars().take(13).collect();
    Line::from(vec![
        Span::styled(
            format!("{tree_mark}{glyph} "),
            Style::default().fg(color).bg(bg),
        ),
        Span::styled(
            format!("{crown}{} {title} ", tab.index),
            Style::default().fg(fg).bg(bg).add_modifier(if selected {
                Modifier::BOLD
            } else {
                Modifier::empty()
            }),
        ),
        Span::styled(
            format!("[{}]", tab.driver.badge()),
            Style::default().fg(Color::Yellow).bg(bg),
        ),
    ])
}

fn format_sub_row(sub: &SubagentPaneDto, selected: bool) -> Line<'static> {
    let (glyph, color) = sub_status_style(sub.status);
    let tier_tag = match sub.tier {
        SubagentTier::TierA => "A",
        SubagentTier::TierB => "B",
        SubagentTier::TierC => "C",
    };
    let bg = if selected { Color::Blue } else { Color::Reset };
    let fg = if selected {
        Color::White
    } else {
        Color::DarkGray
    };
    let role: String = sub.role.chars().take(12).collect();
    Line::from(vec![
        Span::styled(format!("  └ {glyph} "), Style::default().fg(color).bg(bg)),
        Span::styled(format!("{role} "), Style::default().fg(fg).bg(bg)),
        Span::styled(
            format!("[{tier_tag}]"),
            Style::default().fg(Color::Magenta).bg(bg),
        ),
    ])
}

fn draw_main_pane(frame: &mut Frame<'_>, area: Rect, state: &MuxAppState) {
    if state.active_pane_id.is_some() {
        render_vt100_screen(
            frame,
            area,
            state.parser.screen(),
            state.mode == MuxMode::Attached && state.modal.is_none(),
        );
        return;
    }
    if let Some((tab, sub)) = state.selected_subagent() {
        draw_subagent_detail(frame, area, tab, sub, state);
        return;
    }
    draw_welcome(frame, area);
}

/// Blit live `vt100::Screen` cells (text + fg/bg + SGR modifiers) into the Ratatui buffer.
pub(crate) fn render_vt100_screen(
    frame: &mut Frame<'_>,
    area: Rect,
    screen: &vt100::Screen,
    show_cursor: bool,
) {
    let (screen_rows, screen_cols) = screen.size();
    let max_rows = area.height.min(screen_rows);
    let max_cols = area.width.min(screen_cols);
    let buf = frame.buffer_mut();

    for row in 0..max_rows {
        for col in 0..max_cols {
            let Some(vcell) = screen.cell(row, col) else {
                continue;
            };
            if vcell.is_wide_continuation() {
                continue;
            }
            let x = area.x.saturating_add(col);
            let y = area.y.saturating_add(row);
            let Some(dst) = buf.cell_mut((x, y)) else {
                continue;
            };
            let text = vcell.contents();
            dst.set_symbol(if text.is_empty() { " " } else { &text });
            let mut fg = map_vt_color(vcell.fgcolor());
            let mut bg = map_vt_color(vcell.bgcolor());
            if vcell.inverse() {
                std::mem::swap(&mut fg, &mut bg);
            }
            let mut style = Style::default().fg(fg).bg(bg);
            if vcell.bold() {
                style = style.add_modifier(Modifier::BOLD);
            }
            if vcell.italic() {
                style = style.add_modifier(Modifier::ITALIC);
            }
            if vcell.underline() {
                style = style.add_modifier(Modifier::UNDERLINED);
            }
            dst.set_style(style);
        }
    }

    if show_cursor && !screen.hide_cursor() {
        let (crow, ccol) = screen.cursor_position();
        if crow < max_rows && ccol < max_cols {
            frame.set_cursor_position((area.x.saturating_add(ccol), area.y.saturating_add(crow)));
        }
    }
}

fn draw_subagent_detail(
    frame: &mut Frame<'_>,
    area: Rect,
    tab: &TabDto,
    sub: &SubagentPaneDto,
    state: &MuxAppState,
) {
    let mut lines = vec![
        Line::styled(
            format!(
                "Subagent `{}` under #{} {} ({})",
                sub.id, tab.index, tab.title, sub.runtime
            ),
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        ),
        Line::raw(format!(
            "Role: {} · Tier: {:?} · Status: {:?}",
            sub.role, sub.tier, sub.status
        )),
    ];
    if let Some(wt) = &sub.worktree_path {
        lines.push(Line::raw(format!("Worktree: {wt}")));
    }
    if let Some(err) = &sub.error {
        lines.push(Line::styled(
            format!("Error: {err}"),
            Style::default().fg(Color::Red),
        ));
    }
    lines.push(Line::raw(""));
    let body = state
        .inspected_sub_result
        .as_ref()
        .and_then(|r| r.artifact_content.as_deref())
        .or(sub.summary.as_deref())
        .unwrap_or(&sub.prompt_preview);
    for l in body.lines() {
        lines.push(Line::raw(l.to_owned()));
    }
    let block = Block::default()
        .title(" Leaf Subagent Output (PgUp/PgDn to scroll) ")
        .borders(Borders::ALL)
        .border_style(Style::default().fg(Color::DarkGray));
    frame.render_widget(
        Paragraph::new(lines)
            .block(block)
            .wrap(Wrap { trim: false })
            .scroll((state.artifact_scroll, 0)),
        area,
    );
}

fn draw_welcome(frame: &mut Frame<'_>, area: Rect) {
    let lines = vec![
        Line::raw(""),
        Line::styled(
            "  hrn-mux · Multi-Agent Terminal Multiplexer",
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        ),
        Line::raw(""),
        Line::raw("  [n]  Create a new agent tab (claude / codex / agy / hrn)"),
        Line::raw("  [0]  Start opt-in Tab #0 Conductor (Дирижёр, HRN_HUB_ADMIN=1)"),
        Line::raw("  [q]  Detach (keeps daemon and all running tabs alive)"),
        Line::raw("  [Q]  Stop detached hrn daemon and close all tabs"),
    ];
    frame.render_widget(Paragraph::new(lines), area);
}

fn draw_modal(frame: &mut Frame<'_>, area: Rect, modal: &MuxModal) {
    let popup = centered_rect(area, 64, 12);
    frame.render_widget(Clear, popup);
    match modal {
        MuxModal::ConfirmStopDaemon => {
            let block = Block::default()
                .title(" Stop hrn daemon? ")
                .borders(Borders::ALL)
                .border_style(Style::default().fg(Color::Red));
            let text = vec![
                Line::raw("Close all running agent tabs and stop the background daemon?"),
                Line::raw(""),
                Line::styled(
                    " [y / Enter] Stop daemon    [Esc / n] Cancel",
                    Style::default().fg(Color::Yellow),
                ),
            ];
            frame.render_widget(Paragraph::new(text).block(block), popup);
        }
        MuxModal::Prompt { tab_id, text } => {
            let block = Block::default()
                .title(format!(
                    " Send prompt to {tab_id} (Enter send · Esc cancel) "
                ))
                .borders(Borders::ALL)
                .border_style(Style::default().fg(Color::Cyan));
            frame.render_widget(
                Paragraph::new(format!("{text}_"))
                    .block(block)
                    .wrap(Wrap { trim: false }),
                popup,
            );
        }
        MuxModal::NewTab(form) => draw_new_tab_modal(frame, popup, form),
    }
}

fn draw_new_tab_modal(frame: &mut Frame<'_>, area: Rect, form: &NewTabForm) {
    let block = Block::default()
        .title(" New Agent Tab (Tab/↑↓ field · ←→ driver · Enter spawn · Esc cancel) ")
        .borders(Borders::ALL)
        .border_style(Style::default().fg(Color::Cyan));
    let field_line = |idx: usize, label: &str, value: &str, optional: bool| {
        let active = form.field == idx;
        let prefix = if active { "> " } else { "  " };
        let style = if active {
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD)
        } else if value.is_empty() && optional {
            Style::default().fg(Color::DarkGray)
        } else {
            Style::default().fg(Color::White)
        };
        let display = if idx >= 1 && active {
            format!("{value}_")
        } else if value.is_empty() && optional {
            "(optional)".to_owned()
        } else {
            value.to_owned()
        };
        Line::styled(format!("{prefix}{label}: {display}"), style)
    };
    let driver_bar: String = NewTabForm::DRIVERS
        .iter()
        .enumerate()
        .map(|(i, d)| {
            if i == form.driver_idx {
                format!("[{}]", d.as_str())
            } else {
                format!(" {} ", d.as_str())
            }
        })
        .collect::<Vec<_>>()
        .join(" ");
    let lines = vec![
        field_line(0, "Driver", &driver_bar, false),
        field_line(1, "CWD   ", &form.cwd, false),
        field_line(2, "Title ", &form.title, true),
        field_line(3, "Model ", &form.model, true),
        field_line(4, "Prompt", &form.prompt, true),
    ];
    frame.render_widget(Paragraph::new(lines).block(block), area);
}

fn centered_rect(area: Rect, width: u16, height: u16) -> Rect {
    let w = width
        .min(area.width.saturating_sub(2))
        .max(24)
        .min(area.width);
    let h = height
        .min(area.height.saturating_sub(2))
        .max(6)
        .min(area.height);
    let x = area.x.saturating_add(area.width.saturating_sub(w) / 2);
    let y = area.y.saturating_add(area.height.saturating_sub(h) / 2);
    Rect::new(x, y, w, h)
}

fn map_vt_color(color: vt100::Color) -> Color {
    match color {
        vt100::Color::Default => Color::Reset,
        vt100::Color::Idx(i) => Color::Indexed(i),
        vt100::Color::Rgb(r, g, b) => Color::Rgb(r, g, b),
    }
}

fn tab_status_label(status: TabStatus, exit_code: Option<i32>) -> String {
    match status {
        TabStatus::Starting => "STARTING".to_owned(),
        TabStatus::Idle => "IDLE".to_owned(),
        TabStatus::Working => "WORKING".to_owned(),
        TabStatus::WaitingInput => "INPUT".to_owned(),
        TabStatus::Exited => {
            exit_code.map_or_else(|| "EXITED".to_owned(), |c| format!("EXITED:{c}"))
        }
        TabStatus::Error => exit_code.map_or_else(|| "ERROR".to_owned(), |c| format!("ERROR:{c}")),
    }
}

fn tab_status_style(status: TabStatus) -> (&'static str, Color) {
    match status {
        TabStatus::Starting => ("◐", Color::Yellow),
        TabStatus::Idle => ("●", Color::Green),
        TabStatus::Working => ("◉", Color::Cyan),
        TabStatus::WaitingInput => ("!", Color::Yellow),
        TabStatus::Exited => ("○", Color::DarkGray),
        TabStatus::Error => ("✗", Color::Red),
    }
}

fn sub_status_style(status: SubagentStatus) -> (&'static str, Color) {
    match status {
        SubagentStatus::Queued => ("◷", Color::Yellow),
        SubagentStatus::Running => ("◉", Color::Cyan),
        SubagentStatus::Completed => ("✓", Color::Green),
        SubagentStatus::Failed => ("✗", Color::Red),
        SubagentStatus::Cancelled => ("⊘", Color::DarkGray),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;

    #[test]
    fn renders_colored_vt100_screen_into_ratatui_buffer() {
        let mut parser = vt100::Parser::new(10, 40, 0);
        parser.process(b"\x1b[32mhello-mux\x1b[0m");
        let backend = TestBackend::new(40, 10);
        let mut term = Terminal::new(backend).expect("test terminal");
        term.draw(|f| {
            let area = f.area();
            render_vt100_screen(f, area, parser.screen(), true);
        })
        .expect("draw");
        let buf = term.backend().buffer();
        assert_eq!(buf.cell((0, 0)).expect("c0").symbol(), "h");
        assert_eq!(buf.cell((0, 0)).expect("c0").fg, Color::Indexed(2));
        assert_eq!(buf.cell((8, 0)).expect("c8").symbol(), "x");
    }
}
