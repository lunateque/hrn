//! Adaptive terminal-native palette and semantic styling helpers for `hrn-mux`.
//!
//! Uses `Color::Reset` for chrome backgrounds so the user's terminal background, transparency,
//! wallpaper, and shaders show straight through (matching standalone `hrn chat`), and standard
//! ANSI-16 colors so accents automatically adapt to the local terminal color scheme on both
//! dark and light terminals.

use crate::port_theme::TerminalTone;
use hrn_edge_ipc::{AgentDriverKind, SubagentStatus, TabDto, TabStatus};
use ratatui::style::Color;

/// Resolved terminal-native color tokens for a single `hrn-mux` frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct MuxPalette {
    /// Transparent background (`Color::Reset`) for sidebar, tab bar, footer, and welcome pane.
    pub(crate) panel_bg: Color,
    /// Subtle surface highlight for the active tab chip and selected sidebar row.
    pub(crate) active_bg: Color,
    /// Opaque surface fill for floating overlay modals so text stays legible over live PTY output.
    pub(crate) modal_bg: Color,
    /// Hairline dividers and inactive borders (`│`, `─`).
    pub(crate) border: Color,
    /// Highlighted sidebar border when keyboard focus is in Navigation mode.
    pub(crate) border_focus: Color,
    /// Tertiary muted labels, paths, and key hints.
    pub(crate) muted: Color,
    /// Default readable secondary text (inherits terminal native foreground).
    pub(crate) subtext: Color,
    /// Primary high-contrast foreground for active titles and headings.
    pub(crate) text: Color,
    /// Primary focus accent (active rail `▎`, focused fields, keycaps).
    pub(crate) accent: Color,
    /// Active/working status and informational highlights.
    pub(crate) info: Color,
    /// Ready/idle/completed semantic indicator.
    pub(crate) success: Color,
    /// Attention/input-needed/prefix/conductor semantic indicator.
    pub(crate) warning: Color,
    /// Error/stop/destructive confirmation semantic indicator.
    pub(crate) danger: Color,
    /// Contrasting foreground rendered on top of solid inverted status pills.
    pub(crate) pill_fg: Color,
}

impl MuxPalette {
    /// Build the terminal-native palette adapted to the local terminal's dark/light tone.
    ///
    /// Reads `COLORFGBG` without blocking I/O and defaults to dark terminal styling.
    pub(crate) fn current() -> Self {
        let colorfgbg = std::env::var("COLORFGBG").ok();
        Self::for_tone(tone_from_colorfgbg(colorfgbg.as_deref()))
    }

    /// Build the terminal-native ANSI palette for an explicit dark or light terminal tone.
    pub(crate) fn for_tone(tone: TerminalTone) -> Self {
        match tone {
            TerminalTone::Dark => Self {
                panel_bg: Color::Reset,
                active_bg: Color::Black,
                modal_bg: Color::Black,
                border: Color::DarkGray,
                border_focus: Color::Gray,
                muted: Color::DarkGray,
                subtext: Color::Reset,
                text: Color::White,
                accent: Color::White,
                info: Color::Cyan,
                success: Color::Green,
                warning: Color::Yellow,
                danger: Color::Red,
                pill_fg: Color::Black,
            },
            TerminalTone::Light => Self {
                panel_bg: Color::Reset,
                active_bg: Color::Gray,
                modal_bg: Color::Reset,
                border: Color::DarkGray,
                border_focus: Color::Black,
                muted: Color::DarkGray,
                subtext: Color::Reset,
                text: Color::Black,
                accent: Color::Black,
                info: Color::Cyan,
                success: Color::Green,
                warning: Color::Yellow,
                danger: Color::Red,
                pill_fg: Color::White,
            },
        }
    }

    /// Status dot glyph and semantic color for a tab's lifecycle state.
    pub(crate) fn tab_status_style(&self, status: TabStatus) -> (&'static str, Color) {
        match status {
            TabStatus::Working => ("●", self.info),
            TabStatus::WaitingInput => ("◆", self.warning),
            TabStatus::Idle => ("●", self.success),
            TabStatus::Starting => ("◌", self.muted),
            TabStatus::Exited => ("○", self.muted),
            TabStatus::Error => ("✕", self.danger),
        }
    }

    /// Status glyph and semantic color for a flat leaf subagent.
    pub(crate) fn sub_status_style(&self, status: SubagentStatus) -> (&'static str, Color) {
        match status {
            SubagentStatus::Queued => ("◌", self.warning),
            SubagentStatus::Running => ("●", self.info),
            SubagentStatus::Completed => ("✓", self.success),
            SubagentStatus::Failed => ("✕", self.danger),
            SubagentStatus::Cancelled => ("○", self.muted),
        }
    }

    /// Distinct terminal-native color for each agent/terminal driver badge.
    pub(crate) fn driver_color(&self, driver: AgentDriverKind) -> Color {
        match driver {
            AgentDriverKind::Hrn => self.text,
            AgentDriverKind::Claude => self.warning,
            AgentDriverKind::Codex => self.success,
            AgentDriverKind::Agy => self.info,
            AgentDriverKind::Shell => self.muted,
        }
    }

    /// Rolled-up workspace status indicator (highest priority among its tabs).
    pub(crate) fn workspace_rollup(&self, tabs: &[&TabDto]) -> (&'static str, Color) {
        if tabs.iter().any(|t| t.status == TabStatus::Error) {
            return ("✕", self.danger);
        }
        if tabs.iter().any(|t| t.status == TabStatus::WaitingInput) {
            return ("◆", self.warning);
        }
        if tabs.iter().any(|t| t.status == TabStatus::Working) {
            return ("●", self.info);
        }
        if tabs.iter().any(|t| t.status == TabStatus::Starting) {
            return ("◌", self.muted);
        }
        if tabs.iter().any(|t| t.status == TabStatus::Idle) {
            return ("●", self.success);
        }
        ("○", self.muted)
    }
}

/// Infer dark vs light terminal tone from `COLORFGBG` (`fg;bg`), defaulting to dark.
fn tone_from_colorfgbg(raw: Option<&str>) -> TerminalTone {
    let Some(bg_str) = raw.and_then(|v| v.split(';').rev().find(|p| !p.trim().is_empty())) else {
        return TerminalTone::Dark;
    };
    let Ok(bg) = bg_str.trim().parse::<u16>() else {
        return TerminalTone::Dark;
    };
    if bg >= 7 {
        TerminalTone::Light
    } else {
        TerminalTone::Dark
    }
}

/// Compact lowercase driver tag shown inside sidebar rows.
pub(crate) fn driver_tag(driver: AgentDriverKind) -> &'static str {
    match driver {
        AgentDriverKind::Claude => "claude",
        AgentDriverKind::Codex => "codex",
        AgentDriverKind::Agy => "agy",
        AgentDriverKind::Hrn => "hrn",
        AgentDriverKind::Shell => "sh",
    }
}

/// Human-readable status badge shown in the workspace top bar.
pub(crate) fn tab_status_label(status: TabStatus, exit_code: Option<i32>) -> String {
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

/// Truncate `text` to at most `max_chars` Unicode scalar values, adding `…` when clipped.
pub(crate) fn clip_chars(text: &str, max_chars: usize) -> String {
    if max_chars == 0 {
        return String::new();
    }
    let count = text.chars().count();
    if count <= max_chars {
        return text.to_owned();
    }
    if max_chars == 1 {
        return "…".to_owned();
    }
    let mut out: String = text.chars().take(max_chars - 1).collect();
    out.push('…');
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn palette_preserves_transparent_terminal_background_and_adapts_tone() {
        let dark = MuxPalette::for_tone(TerminalTone::Dark);
        let light = MuxPalette::for_tone(TerminalTone::Light);
        assert_eq!(dark.panel_bg, Color::Reset);
        assert_eq!(light.panel_bg, Color::Reset);
        assert_eq!(dark.active_bg, Color::Black);
        assert_eq!(light.active_bg, Color::Gray);
        assert_eq!(dark.text, Color::White);
        assert_eq!(light.text, Color::Black);
        assert_eq!(tone_from_colorfgbg(Some("0;15")), TerminalTone::Light);
        assert_eq!(tone_from_colorfgbg(Some("15;0")), TerminalTone::Dark);
        assert_eq!(tone_from_colorfgbg(None), TerminalTone::Dark);
    }

    #[test]
    fn clip_chars_handles_unicode_cleanly() {
        assert_eq!(clip_chars("Дирижёр", 7), "Дирижёр");
        assert_eq!(clip_chars("Дирижёр", 5), "Дири…");
        assert_eq!(clip_chars("abc", 1), "…");
        assert_eq!(clip_chars("abc", 0), "");
    }
}
