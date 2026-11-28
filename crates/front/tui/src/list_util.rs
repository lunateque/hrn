//! Shared list-rendering and viewport-scrolling helpers for TUI overlays and panels.

use crate::theme;
use ratatui::text::Span;

/// Pad `spans` with trailing spaces to `width` display columns and paint every span with
/// [`theme::SELECTED_BG`].
pub(crate) fn pad_selected_row(spans: &mut Vec<Span<'static>>, width: usize) {
    let used: usize = spans.iter().map(Span::width).sum();
    if width > used {
        spans.push(Span::raw(" ".repeat(width - used)));
    }
    for span in spans.iter_mut() {
        span.style = span.style.bg(theme::SELECTED_BG);
    }
}

/// Adjust viewport offset `top` so row `selected` stays within `[top, top + visible)`.
pub(crate) fn keep_visible(selected: usize, top: &mut usize, visible: usize) {
    if selected < *top {
        *top = selected;
    } else if visible > 0 && selected >= *top + visible {
        *top = selected + 1 - visible;
    }
}

#[cfg(test)]
mod tests {
    use super::{keep_visible, pad_selected_row};
    use crate::theme;
    use ratatui::text::Span;

    #[test]
    fn pad_selected_row_pads_to_width_and_applies_bg() {
        let mut spans = vec![Span::raw("▸ "), Span::raw("item")];
        pad_selected_row(&mut spans, 12);
        let width: usize = spans.iter().map(Span::width).sum();
        assert_eq!(width, 12);
        assert!(spans.iter().all(|s| s.style.bg == Some(theme::SELECTED_BG)));
    }

    #[test]
    fn pad_selected_row_does_not_add_span_when_already_at_width() {
        let mut spans = vec![Span::raw("123456")];
        pad_selected_row(&mut spans, 6);
        assert_eq!(spans.len(), 1);
        assert_eq!(
            spans.first().and_then(|s| s.style.bg),
            Some(theme::SELECTED_BG)
        );
    }

    #[test]
    fn keep_visible_tracks_up_down_and_zero_viewport() {
        let mut top = 3;
        keep_visible(1, &mut top, 5);
        assert_eq!(top, 1);

        keep_visible(8, &mut top, 5);
        assert_eq!(top, 4);

        // Zero visible rows never underflows or moves past the item.
        keep_visible(0, &mut top, 0);
        assert_eq!(top, 0);
        keep_visible(5, &mut top, 0);
        assert_eq!(top, 0);
    }
}
