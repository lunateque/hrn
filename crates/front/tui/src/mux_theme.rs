//! Catppuccin Mocha truecolor palette and semantic styling helpers for `hrn-mux`
//! (with automatic xterm-256 fallback via [`crate::theme::paint`]).

use crate::theme::{paint, truecolor};
use hrn_edge_ipc::{AgentDriverKind, SubagentStatus, TabDto, TabStatus};
use ratatui::style::Color;

/// Resolved Catppuccin Mocha color tokens for a single `hrn-mux` frame.
#[derive(Clone, Copy, Debug)]
pub(crate) struct MuxPalette {
    pub(crate) crust: Color,
    pub(crate) mantle: Color,
    pub(crate) base: Color,
    pub(crate) surface0: Color,
    pub(crate) surface1: Color,
    pub(crate) overlay0: Color,
    pub(crate) subtext0: Color,
    pub(crate) text: Color,
    pub(crate) accent: Color,
    pub(crate) sapphire: Color,
    pub(crate) green: Color,
    pub(crate) yellow: Color,
    pub(crate) peach: Color,
    pub(crate) mauve: Color,
    pub(crate) red: Color,
}

impl MuxPalette {
    /// Build the Catppuccin Mocha palette adapted to the current terminal's color depth.
    pub(crate) fn current() -> Self {
        Self::for_color_depth(truecolor())
    }

    /// Build the palette explicitly for 24-bit (`tc = true`) or xterm-256 (`tc = false`).
    pub(crate) fn for_color_depth(tc: bool) -> Self {
        let rgb = |r, g, b| paint(Color::Rgb(r, g, b), tc);
        Self {
            crust: rgb(0x11, 0x11, 0x1b),
            mantle: rgb(0x18, 0x18, 0x25),
            base: rgb(0x1e, 0x1e, 0x2e),
            surface0: rgb(0x31, 0x32, 0x44),
            surface1: rgb(0x45, 0x47, 0x5a),
            overlay0: rgb(0x6c, 0x70, 0x86),
            subtext0: rgb(0xa6, 0xad, 0xc8),
            text: rgb(0xcd, 0xd6, 0xf4),
            accent: rgb(0x89, 0xb4, 0xfa),
            sapphire: rgb(0x74, 0xc7, 0xec),
            green: rgb(0xa6, 0xe3, 0xa1),
            yellow: rgb(0xf9, 0xe2, 0xaf),
            peach: rgb(0xfa, 0xb3, 0x87),
            mauve: rgb(0xcb, 0xa6, 0xf7),
            red: rgb(0xf3, 0x8b, 0xa8),
        }
    }

    /// Status dot glyph and semantic color for a tab's lifecycle state.
    pub(crate) fn tab_status_style(&self, status: TabStatus) -> (&'static str, Color) {
        match status {
            TabStatus::Working => ("●", self.accent),
            TabStatus::WaitingInput => ("◆", self.yellow),
            TabStatus::Idle => ("●", self.green),
            TabStatus::Starting => ("◌", self.mauve),
            TabStatus::Exited => ("○", self.overlay0),
            TabStatus::Error => ("✕", self.red),
        }
    }

    /// Status glyph and semantic color for a flat leaf subagent.
    pub(crate) fn sub_status_style(&self, status: SubagentStatus) -> (&'static str, Color) {
        match status {
            SubagentStatus::Queued => ("◌", self.yellow),
            SubagentStatus::Running => ("●", self.accent),
            SubagentStatus::Completed => ("✓", self.green),
            SubagentStatus::Failed => ("✕", self.red),
            SubagentStatus::Cancelled => ("○", self.overlay0),
        }
    }

    /// Distinct accent color for each agent/terminal driver pill.
    pub(crate) fn driver_color(&self, driver: AgentDriverKind) -> Color {
        match driver {
            AgentDriverKind::Claude => self.peach,
            AgentDriverKind::Codex => self.green,
            AgentDriverKind::Agy => self.mauve,
            AgentDriverKind::Hrn => self.sapphire,
            AgentDriverKind::Shell => self.subtext0,
        }
    }

    /// Rolled-up workspace status indicator (highest priority among its tabs).
    pub(crate) fn workspace_rollup(&self, tabs: &[&TabDto]) -> (&'static str, Color) {
        if tabs.iter().any(|t| t.status == TabStatus::Error) {
            return ("✕", self.red);
        }
        if tabs.iter().any(|t| t.status == TabStatus::WaitingInput) {
            return ("◆", self.yellow);
        }
        if tabs.iter().any(|t| t.status == TabStatus::Working) {
            return ("●", self.accent);
        }
        if tabs.iter().any(|t| t.status == TabStatus::Starting) {
            return ("◌", self.mauve);
        }
        if tabs.iter().any(|t| t.status == TabStatus::Idle) {
            return ("●", self.green);
        }
        ("○", self.overlay0)
    }
}

/// Compact lowercase driver tag shown inside sidebar rows and tab bar chips.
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
    fn palette_maps_to_256_color_when_truecolor_disabled() {
        let tc = MuxPalette::for_color_depth(true);
        let c256 = MuxPalette::for_color_depth(false);
        assert!(matches!(tc.accent, Color::Rgb(_, _, _)));
        assert!(matches!(c256.accent, Color::Indexed(_)));
    }

    #[test]
    fn clip_chars_handles_unicode_cleanly() {
        assert_eq!(clip_chars("Дирижёр", 7), "Дирижёр");
        assert_eq!(clip_chars("Дирижёр", 5), "Дири…");
        assert_eq!(clip_chars("abc", 1), "…");
        assert_eq!(clip_chars("abc", 0), "");
    }
}
