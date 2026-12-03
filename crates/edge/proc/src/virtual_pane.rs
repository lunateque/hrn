//! Read-only in-memory virtual terminal pane ([`VirtualPane`]) for external non-PTY tabs
//! (such as Zed ACP sessions).
//!
//! Renders structured ANSI/UTF-8 log updates into an embedded `vt100::Parser` (normalizing lone
//! `\n` into `\r\n` so terminal clients never staircase) and fans out raw byte chunks over a
//! `tokio::sync::broadcast` channel, exposing the exact same snapshot/subscription surface as
//! [`crate::PtyPane`] without allocating a `ConPTY` or OS child process.

use crate::lock;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use tokio::sync::broadcast;

const DEFAULT_SCROLLBACK_LEN: usize = 1000;
const DEFAULT_BROADCAST_CAPACITY: usize = 256;
/// Hide cursor on virtual log panes so read-only viewers never draw a blinking caret.
const HIDE_CURSOR_ANSI: &[u8] = b"\x1b[?25l";

/// In-memory read-only virtual terminal pane backed by `vt100::Parser` and raw byte broadcast.
pub struct VirtualPane {
    parser: Mutex<vt100::Parser>,
    broadcast_tx: broadcast::Sender<Vec<u8>>,
    alive: AtomicBool,
}

impl VirtualPane {
    /// Create a new live [`VirtualPane`] with the given `(cols, rows)` dimensions.
    #[must_use]
    pub fn new(cols: u16, rows: u16) -> Self {
        let mut parser = crate::vt::parser(rows.max(6), cols.max(20), DEFAULT_SCROLLBACK_LEN);
        parser.process(HIDE_CURSOR_ANSI);
        let (broadcast_tx, _) = broadcast::channel(DEFAULT_BROADCAST_CAPACITY);
        Self {
            parser: Mutex::new(parser),
            broadcast_tx,
            alive: AtomicBool::new(true),
        }
    }

    /// Normalize lone `\n` bytes into `\r\n`, feed the embedded `vt100::Parser`, and broadcast
    /// the resulting bytes to all attached WebSocket viewers.
    pub fn append_text(&self, text: &str) {
        if text.is_empty() {
            return;
        }
        let normalized = normalize_crlf(text);
        self.append_raw(normalized.as_bytes());
    }

    /// Feed pre-formatted ANSI/UTF-8 bytes directly into the embedded `vt100::Parser` and
    /// broadcast them to attached viewers.
    pub fn append_raw(&self, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        {
            let mut guard = lock(&self.parser);
            guard.process(bytes);
        }
        let _ = self.broadcast_tx.send(bytes.to_vec());
    }

    /// Current terminal dimensions as `(cols, rows)`.
    #[must_use]
    pub fn size(&self) -> (u16, u16) {
        let guard = lock(&self.parser);
        let (rows, cols) = crate::vt::size(guard.screen());
        (cols, rows)
    }

    /// Current 0-based cursor position as `(row, col)`.
    #[must_use]
    pub fn cursor_position(&self) -> (u16, u16) {
        let guard = lock(&self.parser);
        guard.screen().cursor_position()
    }

    /// Whether the external ACP session backing this virtual pane is still connected.
    #[must_use]
    pub fn is_alive(&self) -> bool {
        self.alive.load(Ordering::Acquire)
    }

    /// Mark the virtual pane as disconnected/exited (idempotent).
    pub fn mark_exited(&self) {
        self.alive.store(false, Ordering::Release);
    }

    /// Plain-text contents of the current visible `vt100` screen.
    #[must_use]
    pub fn screen_text(&self) -> String {
        let guard = lock(&self.parser);
        guard.screen().contents()
    }

    /// ANSI-formatted full state snapshot suitable for initial WebSocket attachment and lag resync.
    #[must_use]
    pub fn screen_state_formatted(&self) -> Vec<u8> {
        let guard = lock(&self.parser);
        guard.screen().state_formatted().into_bytes()
    }

    /// Subscribe to the live raw ANSI byte stream emitted by this virtual pane.
    #[must_use]
    pub fn subscribe(&self) -> broadcast::Receiver<Vec<u8>> {
        self.broadcast_tx.subscribe()
    }
}

fn normalize_crlf(input: &str) -> String {
    let mut out = String::with_capacity(input.len() + 16);
    let mut prev_cr = false;
    for ch in input.chars() {
        if ch == '\n' && !prev_cr {
            out.push('\r');
        }
        out.push(ch);
        prev_cr = ch == '\r';
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_newlines_without_staircasing_and_streams_to_subscribers() {
        let pane = VirtualPane::new(80, 24);
        let mut rx = pane.subscribe();
        pane.append_text("line one\nline two\r\nline three\n");
        let chunk = rx.try_recv().expect("broadcast chunk");
        assert_eq!(chunk, b"line one\r\nline two\r\nline three\r\n");

        let screen = pane.screen_text();
        let lines: Vec<&str> = screen.lines().collect();
        assert_eq!(lines.first().copied(), Some("line one"));
        assert_eq!(lines.get(1).copied(), Some("line two"));
        assert_eq!(lines.get(2).copied(), Some("line three"));
        assert!(pane.is_alive());
        pane.mark_exited();
        assert!(!pane.is_alive());
    }
}
