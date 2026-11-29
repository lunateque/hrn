//! Fullscreen Ratatui renderer for `hrn-mux`: Herdr-inspired Catppuccin Mocha workspaces sidebar,
//! per-workspace top tab bar, live colored `vt100` PTY canvas, Tier A/B read-only artifact viewer,
//! mouse hit-test map, and slim footer.

use crate::mux_draw_modals::draw_modal;
use crate::mux_state::{MuxAppState, MuxMode, NavEntry, SIDEBAR_COMPACT_WIDTH, SidebarView};
use crate::mux_theme::{MuxPalette, clip_chars, driver_tag, tab_status_label};
use hrn_edge_ipc::{SubagentPaneDto, SubagentTier, TabDto, TabStatus, WorkspaceDto};
use ratatui::Frame;
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Borders, Padding, Paragraph, Wrap};

/// Interactive hit-test rectangles recorded during [`draw`] for mouse click navigation.
#[derive(Clone, Debug, Default)]
pub(crate) struct MuxHitMap {
    pub(crate) spaces_add_rect: Option<Rect>,
    pub(crate) workspace_rects: Vec<(Rect, String)>,
    pub(crate) tab_sidebar_rects: Vec<(Rect, NavEntry)>,
    pub(crate) conductor_rect: Option<Rect>,
    pub(crate) tab_bar_rects: Vec<(Rect, String)>,
    pub(crate) tab_bar_add_rect: Option<Rect>,
    pub(crate) mode_pill_rect: Option<Rect>,
    pub(crate) main_pane_rect: Rect,
}

impl MuxHitMap {
    pub(crate) fn clear(&mut self) {
        self.spaces_add_rect = None;
        self.workspace_rects.clear();
        self.tab_sidebar_rects.clear();
        self.conductor_rect = None;
        self.tab_bar_rects.clear();
        self.tab_bar_add_rect = None;
        self.mode_pill_rect = None;
        self.main_pane_rect = Rect::default();
    }
}

/// Test whether `(col, row)` falls inside `rect`.
pub(crate) fn rect_contains(rect: Rect, col: u16, row: u16) -> bool {
    col >= rect.x
        && col < rect.x.saturating_add(rect.width)
        && row >= rect.y
        && row < rect.y.saturating_add(rect.height)
}

/// Render the entire fullscreen `hrn-mux` frame, updating `state.hit_map` and cursor position.
pub(crate) fn draw(frame: &mut Frame<'_>, state: &mut MuxAppState) {
    let area = frame.area();
    state.hit_map.clear();
    if area.width < 10 || area.height < 4 {
        return;
    }
    let pal = MuxPalette::current();

    let vertical = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Min(1), Constraint::Length(1)])
        .split(area);
    let body_area = vertical.first().copied().unwrap_or(area);
    let footer_area = vertical.get(1).copied().unwrap_or(area);

    let sidebar_w = state.effective_sidebar_width(body_area.width);
    let right_area = if sidebar_w > 0 {
        let horiz = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([Constraint::Length(sidebar_w), Constraint::Min(1)])
            .split(body_area);
        let sidebar_area = horiz.first().copied().unwrap_or(body_area);
        if sidebar_w == SIDEBAR_COMPACT_WIDTH {
            draw_compact_sidebar(frame, sidebar_area, state, &pal);
        } else {
            draw_full_sidebar(frame, sidebar_area, state, &pal);
        }
        horiz.get(1).copied().unwrap_or(body_area)
    } else {
        body_area
    };

    let right_split = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Length(1), Constraint::Min(1)])
        .split(right_area);
    let tab_bar_area = right_split.first().copied().unwrap_or(right_area);
    let main_area = right_split.get(1).copied().unwrap_or(right_area);
    state.hit_map.main_pane_rect = main_area;

    draw_tab_bar(frame, tab_bar_area, state, &pal);
    draw_main_pane(frame, main_area, state, &pal);
    draw_footer(frame, footer_area, state, &pal);

    if let Some(modal) = &state.modal {
        draw_modal(frame, area, modal, &pal);
    }
}

fn draw_full_sidebar(frame: &mut Frame<'_>, area: Rect, state: &mut MuxAppState, pal: &MuxPalette) {
    let block = Block::default()
        .borders(Borders::RIGHT)
        .border_style(Style::default().fg(pal.surface0).bg(pal.mantle))
        .style(Style::default().bg(pal.mantle));
    let inner = block.inner(area);
    frame.render_widget(block, area);
    if inner.width < 6 || inner.height < 4 {
        return;
    }

    // Reserve bottom 2 rows for divider + pinned Tab #0 Conductor.
    let top_h = inner.height.saturating_sub(2);
    let top_area = Rect::new(inner.x, inner.y, inner.width, top_h);
    let bottom_area = Rect::new(inner.x, inner.y.saturating_add(top_h), inner.width, 2);

    let y = draw_sidebar_brand_and_spaces(frame, top_area, state, pal);
    draw_sidebar_terminals(frame, top_area, y, state, pal);
    draw_conductor_pin(frame, bottom_area, state, pal);
}

fn draw_sidebar_brand_and_spaces(
    frame: &mut Frame<'_>,
    area: Rect,
    state: &mut MuxAppState,
    pal: &MuxPalette,
) -> u16 {
    let mut y = area.y;
    let y_end = area.y.saturating_add(area.height);
    let w = usize::from(area.width);

    let live_count = state
        .tabs
        .iter()
        .filter(|t| !matches!(t.status, TabStatus::Exited | TabStatus::Error))
        .count();
    let badge = if live_count == 0 {
        "idle".to_owned()
    } else {
        format!("{live_count} live")
    };
    let brand_pad = w.saturating_sub(7 + badge.len() + 1);
    render_row(
        frame,
        Rect::new(area.x, y, area.width, 1),
        Line::from(vec![
            Span::styled(
                " ◈ hrn",
                Style::default()
                    .fg(pal.accent)
                    .bg(pal.mantle)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(" ".repeat(brand_pad), Style::default().bg(pal.mantle)),
            Span::styled(badge, Style::default().fg(pal.overlay0).bg(pal.mantle)),
            Span::styled(" ", Style::default().bg(pal.mantle)),
        ]),
        pal.mantle,
    );
    y = y.saturating_add(1);
    if y >= y_end {
        return y;
    }

    let spaces_pad = w.saturating_sub(11);
    render_row(
        frame,
        Rect::new(area.x, y, area.width, 1),
        Line::from(vec![
            Span::styled(
                " SPACES",
                Style::default()
                    .fg(pal.overlay0)
                    .bg(pal.mantle)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(" ".repeat(spaces_pad), Style::default().bg(pal.mantle)),
            Span::styled(
                "[+]",
                Style::default()
                    .fg(pal.accent)
                    .bg(pal.mantle)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(" ", Style::default().bg(pal.mantle)),
        ]),
        pal.mantle,
    );
    state.hit_map.spaces_add_rect = Some(Rect::new(
        area.x.saturating_add(area.width.saturating_sub(4)),
        y,
        4,
        1,
    ));
    y = y.saturating_add(1);

    let workspaces: Vec<WorkspaceDto> = state.workspaces.clone();
    if workspaces.is_empty() && y < y_end {
        render_row(
            frame,
            Rect::new(area.x, y, area.width, 1),
            Line::styled(
                "  (press W to add space)",
                Style::default().fg(pal.overlay0).bg(pal.mantle),
            ),
            pal.mantle,
        );
        return y.saturating_add(1);
    }
    for ws in &workspaces {
        if y.saturating_add(1) >= y_end {
            break;
        }
        let row_rect = Rect::new(area.x, y, area.width, 2);
        draw_workspace_item(frame, row_rect, ws, state, pal);
        state
            .hit_map
            .workspace_rects
            .push((row_rect, ws.id.clone()));
        y = y.saturating_add(2);
    }
    y
}

fn draw_sidebar_terminals(
    frame: &mut Frame<'_>,
    area: Rect,
    mut y: u16,
    state: &mut MuxAppState,
    pal: &MuxPalette,
) {
    let y_end = area.y.saturating_add(area.height);
    let w = usize::from(area.width);
    if y < y_end {
        let rule = format!(" {}", "─".repeat(w.saturating_sub(2)));
        render_row(
            frame,
            Rect::new(area.x, y, area.width, 1),
            Line::styled(rule, Style::default().fg(pal.surface0).bg(pal.mantle)),
            pal.mantle,
        );
        y = y.saturating_add(1);
    }
    if y < y_end {
        let ws_hint = state
            .active_workspace()
            .map(|ws| clip_chars(&ws.name, w.saturating_sub(13)))
            .unwrap_or_default();
        let pad = w.saturating_sub(11 + ws_hint.chars().count() + 1);
        render_row(
            frame,
            Rect::new(area.x, y, area.width, 1),
            Line::from(vec![
                Span::styled(
                    " TERMINALS",
                    Style::default()
                        .fg(pal.overlay0)
                        .bg(pal.mantle)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::styled(" ".repeat(pad), Style::default().bg(pal.mantle)),
                Span::styled(ws_hint, Style::default().fg(pal.subtext0).bg(pal.mantle)),
                Span::styled(" ", Style::default().bg(pal.mantle)),
            ]),
            pal.mantle,
        );
        y = y.saturating_add(1);
    }

    let ws_tabs: Vec<TabDto> = state.active_workspace_tabs().into_iter().cloned().collect();
    if ws_tabs.is_empty() {
        if y < y_end {
            render_row(
                frame,
                Rect::new(area.x, y, area.width, 1),
                Line::styled(
                    "  [t] shell  [n] agent",
                    Style::default().fg(pal.overlay0).bg(pal.mantle),
                ),
                pal.mantle,
            );
        }
        return;
    }
    for tab in &ws_tabs {
        if y >= y_end {
            break;
        }
        let row_rect = Rect::new(area.x, y, area.width, 1);
        draw_sidebar_tab_row(frame, row_rect, tab, state, pal);
        state.hit_map.tab_sidebar_rects.push((
            row_rect,
            NavEntry::Tab {
                tab_id: tab.id.clone(),
            },
        ));
        y = y.saturating_add(1);

        if state.expanded_tabs.contains(&tab.id) {
            for sub in &tab.subagents {
                if y >= y_end {
                    break;
                }
                let sub_rect = Rect::new(area.x, y, area.width, 1);
                draw_sidebar_sub_row(frame, sub_rect, &tab.id, sub, state, pal);
                state.hit_map.tab_sidebar_rects.push((
                    sub_rect,
                    NavEntry::Subagent {
                        tab_id: tab.id.clone(),
                        sub_id: sub.id.clone(),
                    },
                ));
                y = y.saturating_add(1);
            }
        }
    }
}

fn draw_workspace_item(
    frame: &mut Frame<'_>,
    rect: Rect,
    ws: &WorkspaceDto,
    state: &MuxAppState,
    pal: &MuxPalette,
) {
    let ws_tabs = state.workspace_tabs(&ws.id);
    let is_active = state.active_workspace_id.as_deref() == Some(ws.id.as_str());
    let is_cursor = state.mode == MuxMode::Nav
        && matches!(
            state.selected_entry(),
            Some(NavEntry::Workspace { workspace_id }) if workspace_id == &ws.id
        );
    let bg = if is_cursor {
        pal.surface0
    } else if is_active {
        pal.base
    } else {
        pal.mantle
    };
    let bar = if is_active {
        Span::styled("▎", Style::default().fg(pal.accent).bg(bg))
    } else if is_cursor {
        Span::styled("▎", Style::default().fg(pal.surface1).bg(bg))
    } else {
        Span::styled(" ", Style::default().bg(bg))
    };

    let (glyph, dot_color) = pal.workspace_rollup(&ws_tabs);
    let count_str = format!("{}", ws_tabs.len());
    let w = usize::from(rect.width);
    let max_name = w.saturating_sub(5 + count_str.len());
    let name = clip_chars(&ws.name, max_name);
    let name_len = name.chars().count();
    let pad = w.saturating_sub(3 + name_len + count_str.len() + 1);
    let name_style = Style::default()
        .fg(if is_active || is_cursor {
            pal.text
        } else {
            pal.subtext0
        })
        .bg(bg)
        .add_modifier(if is_active || is_cursor {
            Modifier::BOLD
        } else {
            Modifier::empty()
        });

    render_row(
        frame,
        Rect::new(rect.x, rect.y, rect.width, 1),
        Line::from(vec![
            bar.clone(),
            Span::styled(format!("{glyph} "), Style::default().fg(dot_color).bg(bg)),
            Span::styled(name, name_style),
            Span::styled(" ".repeat(pad), Style::default().bg(bg)),
            Span::styled(count_str, Style::default().fg(pal.overlay0).bg(bg)),
            Span::styled(" ", Style::default().bg(bg)),
        ]),
        bg,
    );

    let sub_line = match &ws.git_branch {
        Some(branch) => format!("   ⎇ {}", clip_chars(branch, w.saturating_sub(6))),
        None => format!("   {}", clip_chars(&ws.cwd, w.saturating_sub(4))),
    };
    render_row(
        frame,
        Rect::new(rect.x, rect.y.saturating_add(1), rect.width, 1),
        Line::from(vec![
            bar,
            Span::styled(
                sub_line.chars().skip(1).collect::<String>(),
                Style::default().fg(pal.overlay0).bg(bg),
            ),
        ]),
        bg,
    );
}

fn draw_sidebar_tab_row(
    frame: &mut Frame<'_>,
    rect: Rect,
    tab: &TabDto,
    state: &MuxAppState,
    pal: &MuxPalette,
) {
    let is_displayed = state.displayed_tab().is_some_and(|t| t.id == tab.id);
    let is_cursor = state.mode == MuxMode::Nav
        && matches!(
            state.selected_entry(),
            Some(NavEntry::Tab { tab_id }) if tab_id == &tab.id
        );
    let bg = if is_cursor {
        pal.surface0
    } else if is_displayed {
        pal.base
    } else {
        pal.mantle
    };
    let bar = if is_displayed {
        Span::styled("▎", Style::default().fg(pal.accent).bg(bg))
    } else if is_cursor {
        Span::styled("▎", Style::default().fg(pal.surface1).bg(bg))
    } else {
        Span::styled(" ", Style::default().bg(bg))
    };
    let tree_mark = if tab.subagents.is_empty() {
        " "
    } else if state.expanded_tabs.contains(&tab.id) {
        "▾"
    } else {
        "▸"
    };
    let (glyph, dot_color) = pal.tab_status_style(tab.status);
    let tag = driver_tag(tab.driver);
    let tag_color = pal.driver_color(tab.driver);
    let w = usize::from(rect.width);
    let max_title = w.saturating_sub(6 + tag.len());
    let title = clip_chars(&tab.title, max_title);
    let pad = w.saturating_sub(4 + title.chars().count() + tag.len() + 1);
    let title_style = Style::default()
        .fg(if is_displayed || is_cursor {
            pal.text
        } else {
            pal.subtext0
        })
        .bg(bg)
        .add_modifier(if is_displayed || is_cursor {
            Modifier::BOLD
        } else {
            Modifier::empty()
        });

    render_row(
        frame,
        rect,
        Line::from(vec![
            bar,
            Span::styled(tree_mark, Style::default().fg(pal.overlay0).bg(bg)),
            Span::styled(format!("{glyph} "), Style::default().fg(dot_color).bg(bg)),
            Span::styled(title, title_style),
            Span::styled(" ".repeat(pad), Style::default().bg(bg)),
            Span::styled(tag, Style::default().fg(tag_color).bg(bg)),
            Span::styled(" ", Style::default().bg(bg)),
        ]),
        bg,
    );
}

fn draw_sidebar_sub_row(
    frame: &mut Frame<'_>,
    rect: Rect,
    tab_id: &str,
    sub: &SubagentPaneDto,
    state: &MuxAppState,
    pal: &MuxPalette,
) {
    let is_cursor = state.mode == MuxMode::Nav
        && matches!(
            state.selected_entry(),
            Some(NavEntry::Subagent { tab_id: tid, sub_id: sid })
                if tid == tab_id && sid == &sub.id
        );
    let bg = if is_cursor { pal.surface0 } else { pal.mantle };
    let (glyph, dot_color) = pal.sub_status_style(sub.status);
    let tier = match sub.tier {
        SubagentTier::TierA => "A",
        SubagentTier::TierB => "B",
        SubagentTier::TierC => "C",
    };
    let w = usize::from(rect.width);
    let role = clip_chars(&sub.role, w.saturating_sub(10));
    render_row(
        frame,
        rect,
        Line::from(vec![
            Span::styled("  └ ", Style::default().fg(pal.surface1).bg(bg)),
            Span::styled(format!("{glyph} "), Style::default().fg(dot_color).bg(bg)),
            Span::styled(
                format!("{role} "),
                Style::default()
                    .fg(if is_cursor { pal.text } else { pal.subtext0 })
                    .bg(bg),
            ),
            Span::styled(format!("[{tier}]"), Style::default().fg(pal.mauve).bg(bg)),
        ]),
        bg,
    );
}

fn draw_conductor_pin(
    frame: &mut Frame<'_>,
    area: Rect,
    state: &mut MuxAppState,
    pal: &MuxPalette,
) {
    if area.height < 2 {
        return;
    }
    let w = usize::from(area.width);
    let rule = format!(" {}", "─".repeat(w.saturating_sub(2)));
    render_row(
        frame,
        Rect::new(area.x, area.y, area.width, 1),
        Line::styled(rule, Style::default().fg(pal.surface0).bg(pal.mantle)),
        pal.mantle,
    );

    let row_rect = Rect::new(area.x, area.y.saturating_add(1), area.width, 1);
    state.hit_map.conductor_rect = Some(row_rect);

    let conductor = state.conductor_tab();
    let is_displayed =
        conductor.is_some_and(|c| state.displayed_tab().is_some_and(|d| d.id == c.id));
    let is_cursor =
        state.mode == MuxMode::Nav && matches!(state.selected_entry(), Some(NavEntry::Conductor));
    let bg = if is_cursor {
        pal.surface0
    } else if is_displayed {
        pal.base
    } else {
        pal.mantle
    };
    let bar = if is_displayed {
        Span::styled("▎", Style::default().fg(pal.peach).bg(bg))
    } else if is_cursor {
        Span::styled("▎", Style::default().fg(pal.surface1).bg(bg))
    } else {
        Span::styled(" ", Style::default().bg(bg))
    };
    let (dot, dot_color, suffix) = match conductor {
        Some(tab) => {
            let (g, c) = pal.tab_status_style(tab.status);
            (g, c, driver_tag(tab.driver))
        }
        None => ("○", pal.overlay0, "0"),
    };
    let label = "★ #0 Дирижёр";
    let pad = w.saturating_sub(3 + label.chars().count() + suffix.len() + 1);
    render_row(
        frame,
        row_rect,
        Line::from(vec![
            bar,
            Span::styled(format!("{dot} "), Style::default().fg(dot_color).bg(bg)),
            Span::styled(
                label,
                Style::default()
                    .fg(if conductor.is_some() || is_cursor {
                        pal.peach
                    } else {
                        pal.overlay0
                    })
                    .bg(bg)
                    .add_modifier(if is_displayed || is_cursor {
                        Modifier::BOLD
                    } else {
                        Modifier::empty()
                    }),
            ),
            Span::styled(" ".repeat(pad), Style::default().bg(bg)),
            Span::styled(suffix, Style::default().fg(pal.overlay0).bg(bg)),
            Span::styled(" ", Style::default().bg(bg)),
        ]),
        bg,
    );
}

fn draw_compact_sidebar(
    frame: &mut Frame<'_>,
    area: Rect,
    state: &mut MuxAppState,
    pal: &MuxPalette,
) {
    let block = Block::default()
        .borders(Borders::RIGHT)
        .border_style(Style::default().fg(pal.surface0).bg(pal.mantle))
        .style(Style::default().bg(pal.mantle));
    let inner = block.inner(area);
    frame.render_widget(block, area);
    if inner.width < 2 || inner.height < 3 {
        return;
    }

    render_row(
        frame,
        Rect::new(inner.x, inner.y, inner.width, 1),
        Line::styled(
            " ◈",
            Style::default()
                .fg(pal.accent)
                .bg(pal.mantle)
                .add_modifier(Modifier::BOLD),
        ),
        pal.mantle,
    );

    let mut y = inner.y.saturating_add(2);
    let y_limit = inner.y.saturating_add(inner.height.saturating_sub(1));
    let workspaces: Vec<WorkspaceDto> = state.workspaces.clone();
    for (idx, ws) in workspaces.iter().enumerate() {
        if y >= y_limit {
            break;
        }
        let is_active = state.active_workspace_id.as_deref() == Some(ws.id.as_str());
        let bg = if is_active { pal.base } else { pal.mantle };
        let (dot, color) = pal.workspace_rollup(&state.workspace_tabs(&ws.id));
        let row_rect = Rect::new(inner.x, y, inner.width, 1);
        render_row(
            frame,
            row_rect,
            Line::from(vec![
                Span::styled(
                    if is_active { "▎" } else { " " },
                    Style::default().fg(pal.accent).bg(bg),
                ),
                Span::styled(format!("{}", idx + 1), Style::default().fg(pal.text).bg(bg)),
                Span::styled(dot, Style::default().fg(color).bg(bg)),
            ]),
            bg,
        );
        state
            .hit_map
            .workspace_rects
            .push((row_rect, ws.id.clone()));
        y = y.saturating_add(1);
    }

    let cond_rect = Rect::new(inner.x, y_limit, inner.width, 1);
    state.hit_map.conductor_rect = Some(cond_rect);
    render_row(
        frame,
        cond_rect,
        Line::styled(" ★", Style::default().fg(pal.peach).bg(pal.mantle)),
        pal.mantle,
    );
}

fn draw_tab_bar(frame: &mut Frame<'_>, area: Rect, state: &mut MuxAppState, pal: &MuxPalette) {
    render_row(frame, area, Line::raw(""), pal.mantle);
    if area.width < 12 {
        return;
    }

    let right_x = draw_tab_bar_status_and_pill(frame, area, state, pal);
    let mut x = area.x;
    let max_x = right_x.saturating_sub(1);
    let displayed_id = state.displayed_tab().map(|t| t.id.clone());

    let mut chips: Vec<TabDto> = state.active_workspace_tabs().into_iter().cloned().collect();
    if let Some(cond) = state.conductor_tab()
        && displayed_id.as_deref() == Some(cond.id.as_str())
    {
        chips.insert(0, cond.clone());
    }

    for (pos, tab) in chips.iter().enumerate() {
        let is_active = displayed_id.as_deref() == Some(tab.id.as_str());
        let (dot, dot_color) = pal.tab_status_style(tab.status);
        let title = clip_chars(&tab.title, 16);
        let badge = tab.driver.badge();
        let num = if tab.is_conductor {
            "★#0".to_owned()
        } else {
            format!("{}", pos + 1)
        };
        let bg = if is_active { pal.base } else { pal.mantle };
        let fg = if is_active { pal.text } else { pal.subtext0 };
        let label_text = format!("{num} {title} [{badge}] ");
        let chip_w = u16::try_from(3 + label_text.chars().count()).unwrap_or(20);
        if x.saturating_add(chip_w) > max_x {
            break;
        }
        let chip_rect = Rect::new(x, area.y, chip_w, 1);
        render_row(
            frame,
            chip_rect,
            Line::from(vec![
                Span::styled(
                    if is_active { "▎" } else { " " },
                    Style::default().fg(pal.accent).bg(bg),
                ),
                Span::styled(format!("{dot} "), Style::default().fg(dot_color).bg(bg)),
                Span::styled(
                    format!("{num} {title} "),
                    Style::default().fg(fg).bg(bg).add_modifier(if is_active {
                        Modifier::BOLD
                    } else {
                        Modifier::empty()
                    }),
                ),
                Span::styled(
                    format!("[{badge}] "),
                    Style::default().fg(pal.driver_color(tab.driver)).bg(bg),
                ),
            ]),
            bg,
        );
        state
            .hit_map
            .tab_bar_rects
            .push((chip_rect, tab.id.clone()));
        x = x.saturating_add(chip_w);
    }

    if x.saturating_add(3) <= max_x {
        let add_rect = Rect::new(x, area.y, 3, 1);
        render_row(
            frame,
            add_rect,
            Line::styled(
                " + ",
                Style::default()
                    .fg(pal.accent)
                    .bg(pal.mantle)
                    .add_modifier(Modifier::BOLD),
            ),
            pal.mantle,
        );
        state.hit_map.tab_bar_add_rect = Some(add_rect);
    }
}

fn draw_tab_bar_status_and_pill(
    frame: &mut Frame<'_>,
    area: Rect,
    state: &mut MuxAppState,
    pal: &MuxPalette,
) -> u16 {
    let (pill_label, pill_bg) = if state.mode == MuxMode::Attached && state.prefix_active {
        (" ^B PREFIX ", pal.peach)
    } else if state.mode == MuxMode::Attached {
        (" PTY ", pal.green)
    } else {
        (" NAV ", pal.accent)
    };
    let status_chip = state.displayed_tab().map(|t| {
        let label = tab_status_label(t.status, t.exit_code);
        let (_, color) = pal.tab_status_style(t.status);
        (format!(" [{label}] "), color)
    });
    let status_w = status_chip.as_ref().map_or(0, |(s, _)| s.chars().count());
    let pill_w = pill_label.chars().count();
    let right_w = u16::try_from(status_w + pill_w)
        .unwrap_or(16)
        .min(area.width);
    let right_x = area.x.saturating_add(area.width.saturating_sub(right_w));

    let mut right_spans = Vec::new();
    if let Some((text, color)) = status_chip {
        right_spans.push(Span::styled(
            text,
            Style::default().fg(color).bg(pal.mantle),
        ));
    }
    right_spans.push(Span::styled(
        pill_label,
        Style::default()
            .fg(pal.crust)
            .bg(pill_bg)
            .add_modifier(Modifier::BOLD),
    ));
    frame.render_widget(
        Paragraph::new(Line::from(right_spans)).style(Style::default().bg(pal.mantle)),
        Rect::new(right_x, area.y, right_w, 1),
    );
    let pill_cols = u16::try_from(pill_w).unwrap_or(5);
    state.hit_map.mode_pill_rect = Some(Rect::new(
        area.x.saturating_add(area.width.saturating_sub(pill_cols)),
        area.y,
        pill_cols,
        1,
    ));
    right_x
}

fn draw_main_pane(frame: &mut Frame<'_>, area: Rect, state: &MuxAppState, pal: &MuxPalette) {
    if state.active_pane_id.is_some() {
        render_vt100_screen(
            frame,
            area,
            state.parser.screen(),
            state.mode == MuxMode::Attached && !state.prefix_active && state.modal.is_none(),
        );
        return;
    }
    if let Some((tab, sub)) = state.selected_subagent() {
        draw_subagent_detail(frame, area, tab, sub, state, pal);
        return;
    }
    draw_welcome(frame, area, state, pal);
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
    pal: &MuxPalette,
) {
    let mut lines = vec![
        Line::styled(
            format!(
                "Subagent `{}` under #{} {} ({})",
                sub.id, tab.index, tab.title, sub.runtime
            ),
            Style::default().fg(pal.accent).add_modifier(Modifier::BOLD),
        ),
        Line::styled(
            format!(
                "Role: {} · Tier: {:?} · Status: {:?}",
                sub.role, sub.tier, sub.status
            ),
            Style::default().fg(pal.subtext0),
        ),
    ];
    if let Some(wt) = &sub.worktree_path {
        lines.push(Line::styled(
            format!("Worktree: {wt}"),
            Style::default().fg(pal.overlay0),
        ));
    }
    if let Some(err) = &sub.error {
        lines.push(Line::styled(
            format!("Error: {err}"),
            Style::default().fg(pal.red),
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
        lines.push(Line::styled(l.to_owned(), Style::default().fg(pal.text)));
    }
    let block = Block::default()
        .title(Span::styled(
            " Leaf Subagent Output (PgUp/PgDn to scroll) ",
            Style::default().fg(pal.accent),
        ))
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(pal.surface1))
        .padding(Padding::new(1, 1, 0, 0));
    frame.render_widget(
        Paragraph::new(lines)
            .block(block)
            .wrap(Wrap { trim: false })
            .scroll((state.artifact_scroll, 0)),
        area,
    );
}

fn draw_welcome(frame: &mut Frame<'_>, area: Rect, state: &MuxAppState, pal: &MuxPalette) {
    let mut lines = vec![
        Line::raw(""),
        Line::from(vec![
            Span::styled(
                "  ◈ hrn-mux",
                Style::default().fg(pal.accent).add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                "  ·  Workspaces, Terminals & AI Agents",
                Style::default().fg(pal.subtext0),
            ),
        ]),
    ];

    if let Some(ws) = state.active_workspace() {
        let branch = ws
            .git_branch
            .as_deref()
            .map_or_else(String::new, |b| format!("  ⎇ {b}"));
        lines.push(Line::raw(""));
        lines.push(Line::from(vec![
            Span::styled("  Space  ", Style::default().fg(pal.overlay0)),
            Span::styled(
                ws.name.clone(),
                Style::default().fg(pal.text).add_modifier(Modifier::BOLD),
            ),
            Span::styled(branch, Style::default().fg(pal.mauve)),
        ]));
        lines.push(Line::styled(
            format!("         {}", ws.cwd),
            Style::default().fg(pal.overlay0),
        ));
    }

    lines.push(Line::raw(""));
    let hint = |key: &'static str, desc: &'static str| {
        Line::from(vec![
            Span::styled("  ", Style::default()),
            Span::styled(
                format!(" {key} "),
                Style::default()
                    .fg(pal.accent)
                    .bg(pal.surface0)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(format!("  {desc}"), Style::default().fg(pal.text)),
        ])
    };
    lines.push(hint("t", "Open Shell terminal in active workspace"));
    lines.push(hint(
        "n",
        "New AI agent tab (claude / codex / agy / hrn / shell)",
    ));
    lines.push(hint("W", "Create a new workspace"));
    lines.push(hint(
        "0",
        "Start Tab #0 Conductor (Дирижёр, HRN_HUB_ADMIN=1)",
    ));
    lines.push(hint("?", "Show all shortcuts & Ctrl+b prefix commands"));
    lines.push(hint("q", "Detach TUI (keeps daemon & all terminals alive)"));

    frame.render_widget(Paragraph::new(lines), area);
}

fn draw_footer(frame: &mut Frame<'_>, area: Rect, state: &MuxAppState, pal: &MuxPalette) {
    if let Some(notice) = &state.status_notice {
        let line = Line::from(vec![
            Span::styled(
                " ! ",
                Style::default()
                    .fg(pal.crust)
                    .bg(pal.yellow)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                format!(" {notice}"),
                Style::default().fg(pal.text).bg(pal.mantle),
            ),
        ]);
        render_row(frame, area, line, pal.mantle);
        return;
    }

    let pairs: &[(&str, &str)] = if state.mode == MuxMode::Attached && state.prefix_active {
        &[
            ("t", "shell"),
            ("c", "agent"),
            ("W", "space"),
            ("1-9", "tab"),
            ("[/]", "cycle"),
            ("r", "rename"),
            ("x", "close"),
            ("b", "sidebar"),
            ("d", "detach"),
            ("?", "help"),
        ]
    } else if state.mode == MuxMode::Attached {
        &[
            ("^B", "prefix"),
            ("F12", "nav"),
            ("Alt+1-9", "tabs"),
            ("Alt+n", "new"),
            ("Alt+q", "detach"),
        ]
    } else {
        let sidebar_label = match state.sidebar_view {
            SidebarView::Full => "compact",
            SidebarView::Compact => "hide",
            SidebarView::Hidden => "sidebar",
        };
        return render_footer_pairs(
            frame,
            area,
            &[
                ("t", "shell"),
                ("n", "agent"),
                ("W", "space"),
                ("r", "rename"),
                ("Enter", "attach"),
                ("x", "close"),
                ("b", sidebar_label),
                ("?", "help"),
                ("q", "detach"),
                ("Q", "stop"),
            ],
            pal,
        );
    };
    render_footer_pairs(frame, area, pairs, pal);
}

fn render_footer_pairs(
    frame: &mut Frame<'_>,
    area: Rect,
    pairs: &[(&str, &str)],
    pal: &MuxPalette,
) {
    let mut spans = vec![Span::styled(" ", Style::default().bg(pal.mantle))];
    for (idx, (key, label)) in pairs.iter().enumerate() {
        if idx > 0 {
            spans.push(Span::styled(
                " · ",
                Style::default().fg(pal.surface1).bg(pal.mantle),
            ));
        }
        spans.push(Span::styled(
            *key,
            Style::default()
                .fg(pal.accent)
                .bg(pal.mantle)
                .add_modifier(Modifier::BOLD),
        ));
        spans.push(Span::styled(
            format!(" {label}"),
            Style::default().fg(pal.overlay0).bg(pal.mantle),
        ));
    }
    render_row(frame, area, Line::from(spans), pal.mantle);
}

fn render_row(frame: &mut Frame<'_>, area: Rect, line: Line<'_>, bg: Color) {
    frame.render_widget(Paragraph::new(line).style(Style::default().bg(bg)), area);
}

fn map_vt_color(color: vt100::Color) -> Color {
    match color {
        vt100::Color::Default => Color::Reset,
        vt100::Color::Idx(i) => Color::Indexed(i),
        vt100::Color::Rgb(r, g, b) => Color::Rgb(r, g, b),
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
