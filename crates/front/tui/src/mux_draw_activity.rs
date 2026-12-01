//! Sidebar "ACTIVITY" panel: sessions that are working, waiting on input, or just finished.

use crate::mux_activity::{ActivityKind, ActivityRow, short_age};
use crate::mux_draw::{MuxHitMap, hline_rule, pad_spaces, render_row};
use crate::mux_theme::{MuxPalette, clip_chars};
use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};

const MAX_ROWS: usize = 8;
/// Rows the session list above keeps before the panel gives up space.
const MIN_SESSION_ROWS: u16 = 10;
const SPINNER: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];

/// Height the panel takes out of a sidebar column of `column_h` rows.
pub(crate) fn activity_panel_height(rows: usize, column_h: u16) -> u16 {
    let room = column_h.saturating_sub(MIN_SESSION_ROWS);
    if room < 3 {
        return 0;
    }
    let wanted = 2 + u16::try_from(rows.clamp(1, MAX_ROWS)).unwrap_or(1);
    wanted.min(room)
}

pub(crate) fn draw_activity_panel(
    frame: &mut Frame<'_>,
    area: Rect,
    rows: &[ActivityRow<'_>],
    hit_map: &mut MuxHitMap,
    pal: &MuxPalette,
    now_ms: u64,
) {
    if area.height < 2 {
        return;
    }
    let w = usize::from(area.width);
    render_row(
        frame,
        Rect::new(area.x, area.y, area.width, 1),
        Line::from(vec![
            Span::styled(" ", Style::default().bg(pal.panel_bg)),
            Span::styled(
                hline_rule(w.saturating_sub(2)),
                Style::default().fg(pal.border).bg(pal.panel_bg),
            ),
        ]),
        pal.panel_bg,
    );
    let summary = summary(rows);
    let pad = w.saturating_sub(9 + summary.chars().count() + 1);
    render_row(
        frame,
        Rect::new(area.x, area.y.saturating_add(1), area.width, 1),
        Line::from(vec![
            Span::styled(
                " ACTIVITY",
                Style::default()
                    .fg(pal.muted)
                    .bg(pal.panel_bg)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(pad_spaces(pad), Style::default().bg(pal.panel_bg)),
            Span::styled(summary, Style::default().fg(pal.muted).bg(pal.panel_bg)),
            Span::styled(" ", Style::default().bg(pal.panel_bg)),
        ]),
        pal.panel_bg,
    );
    let spinner = SPINNER
        .get(usize::try_from(now_ms / 100 % 10).unwrap_or(0))
        .copied()
        .unwrap_or("●");
    for (offset, row) in (2..area.height).zip(rows) {
        let rect = Rect::new(area.x, area.y.saturating_add(offset), area.width, 1);
        let (glyph, glyph_color, text_color, bold) = match row.kind {
            ActivityKind::Waiting => ("◆", pal.warning, pal.text, true),
            ActivityKind::Unseen => ("●", pal.success, pal.text, true),
            ActivityKind::Working => (spinner, pal.info, pal.subtext, false),
            ActivityKind::Done => ("✓", pal.muted, pal.muted, false),
        };
        let age = short_age(row.since_ms, now_ms);
        let name_w = w.saturating_sub(4 + age.len() + 1);
        let name = clip_chars(&format!("#{} {}", row.tab.index, row.tab.title), name_w);
        let pad = w.saturating_sub(3 + name.chars().count() + age.len() + 1);
        let mut name_style = Style::default().fg(text_color).bg(pal.panel_bg);
        if bold {
            name_style = name_style.add_modifier(Modifier::BOLD);
        }
        render_row(
            frame,
            rect,
            Line::from(vec![
                Span::styled(" ", Style::default().bg(pal.panel_bg)),
                Span::styled(glyph, Style::default().fg(glyph_color).bg(pal.panel_bg)),
                Span::styled(" ", Style::default().bg(pal.panel_bg)),
                Span::styled(name, name_style),
                Span::styled(pad_spaces(pad), Style::default().bg(pal.panel_bg)),
                Span::styled(age, Style::default().fg(pal.muted).bg(pal.panel_bg)),
                Span::styled(" ", Style::default().bg(pal.panel_bg)),
            ]),
            pal.panel_bg,
        );
        hit_map.activity_rects.push((rect, row.tab.id.clone()));
    }
}

fn summary(rows: &[ActivityRow<'_>]) -> String {
    let count = |kind| rows.iter().filter(|r| r.kind == kind).count();
    let parts: Vec<String> = [
        (count(ActivityKind::Waiting), "ask"),
        (count(ActivityKind::Unseen), "new"),
        (count(ActivityKind::Working), "run"),
    ]
    .into_iter()
    .filter(|(n, _)| *n > 0)
    .map(|(n, label)| format!("{n} {label}"))
    .collect();
    if parts.is_empty() {
        "quiet".to_owned()
    } else {
        parts.join(" ")
    }
}
