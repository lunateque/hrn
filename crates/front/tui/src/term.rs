//! The real terminal: raw mode on the normal screen, restored on exit and on panic, and the
//! input thread that turns blocking reads into channel messages.

use crate::port::UiSender;
use crate::vim::CursorShape;
use crossterm::event::{
    self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEventKind,
};
use crossterm::terminal;
use crossterm::{cursor, execute};
use std::io::{self, Write as _};
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::Duration;

static MOUSE_ENABLED: AtomicBool = AtomicBool::new(false);
static IN_TERMINAL: AtomicBool = AtomicBool::new(false);

/// Short peek window after a standalone `Esc` to check if a Windows `ConPTY` bracketed-paste
/// start sequence (`\x1b[200~`) immediately follows.
const ESC_PEEK_TIMEOUT: Duration = Duration::from_millis(15);

/// Bounded wait while collecting characters inside `\x1b[200~`..`\x1b[201~` so a truncated
/// sequence can never hang the input thread forever.
const PASTE_POLL_TIMEOUT: Duration = Duration::from_millis(250);

/// Continuation window on Windows `ConPTY` for coalescing unbracketed multi-line paste bursts
/// that `OpenConsole.exe` splits across `ReadConsoleInput` chunks 2–10 ms apart.
const BURST_CONTINUE_TIMEOUT: Duration = Duration::from_millis(15);

/// Soft upper bound on coalesced burst length; never stops right after a newline key so an
/// internal `Enter` in a huge paste is never stranded at the end of a batch.
const MAX_BURST_EVENTS: usize = 65_536;

/// Hard safety cap above [`MAX_BURST_EVENTS`] to prevent unbounded growth on degenerate streams.
const HARD_BURST_CAP: usize = MAX_BURST_EVENTS + 4_096;

/// Maximum consecutive filtered-out events (e.g. key releases or ignored mouse moves) tolerated
/// while waiting on a continuation/peek poll before flushing.
const MAX_SKIPPED_POLLS: usize = 64;

const START_SEQ_TAIL: [char; 5] = ['[', '2', '0', '0', '~'];
const END_SEQ_TAIL: [char; 5] = ['[', '2', '0', '1', '~'];

/// Switch to raw mode, staying on the normal screen: the transcript lives in the terminal's own
/// scrollback, so mouse reporting stays off by default (`[tui] mouse = false`) and the terminal's
/// selection and wheel keep working. When `mouse == true`, minimal mouse capture is enabled for
/// click-to-focus on the pinned Subagents jump block.
/// Colors are forced on: the TUI owns its rows, so `NO_COLOR` (meant for line-oriented output)
/// does not apply to it.
pub(crate) fn enter(mouse: bool) -> io::Result<()> {
    crossterm::style::force_color_output(true);
    terminal::enable_raw_mode()?;
    let mut out = io::stdout();
    // Enable bracketed paste (`\x1b[?2004h`) on all platforms including Windows ConPTY so modern
    // Windows terminals wrap pastes in `\x1b[200~`..`\x1b[201~`.
    execute!(out, event::EnableBracketedPaste).ok();
    #[cfg(not(windows))]
    execute!(
        out,
        event::EnableFocusChange,
        event::PushKeyboardEnhancementFlags(
            event::KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES
        )
    )
    .ok();
    if mouse {
        execute!(out, event::EnableMouseCapture).ok();
        MOUSE_ENABLED.store(true, Ordering::SeqCst);
    }
    // Any crossterm command makes it switch the Windows console to escape-sequence output,
    // which the inline renderer's raw writes rely on.
    if let Err(err) = execute!(out, cursor::Hide) {
        leave().ok();
        return Err(err);
    }
    IN_TERMINAL.store(true, Ordering::SeqCst);
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        leave().ok();
        previous(info);
    }));
    Ok(())
}

/// Undo [`enter`]; every step runs even when an earlier one fails. Always restores the default
/// terminal cursor shape via DECSCUSR (`\x1b[0 q`).
pub(crate) fn leave() -> io::Result<()> {
    IN_TERMINAL.store(false, Ordering::SeqCst);
    let mut out = io::stdout();
    let _ = out.write_all(CursorShape::Default.decscusr());
    let _ = out.flush();
    if MOUSE_ENABLED.swap(false, Ordering::SeqCst) {
        execute!(out, event::DisableMouseCapture).ok();
    }
    #[cfg(not(windows))]
    execute!(
        out,
        event::PopKeyboardEnhancementFlags,
        event::DisableFocusChange
    )
    .ok();
    execute!(out, event::DisableBracketedPaste).ok();
    let shown = execute!(out, cursor::Show);
    let raw = terminal::disable_raw_mode();
    shown.and(raw)
}

struct RestoreGuard {
    mouse: bool,
}

impl Drop for RestoreGuard {
    fn drop(&mut self) {
        let _ = terminal::enable_raw_mode();
        let mut out = io::stdout();
        execute!(out, event::EnableBracketedPaste).ok();
        #[cfg(not(windows))]
        execute!(
            out,
            event::EnableFocusChange,
            event::PushKeyboardEnhancementFlags(
                event::KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES
            )
        )
        .ok();
        if self.mouse {
            execute!(out, event::EnableMouseCapture).ok();
            MOUSE_ENABLED.store(true, Ordering::SeqCst);
        }
        execute!(out, cursor::Hide).ok();
        IN_TERMINAL.store(true, Ordering::SeqCst);
    }
}

/// Temporarily suspend raw mode and terminal enhancements while an external editor runs,
/// restoring them automatically even if `f` panics. No-op in headless tests.
pub(crate) fn with_suspended<T>(f: impl FnOnce() -> T) -> T {
    if !IN_TERMINAL.load(Ordering::SeqCst) {
        return f();
    }
    let mouse = MOUSE_ENABLED.load(Ordering::SeqCst);
    let _ = leave();
    let _guard = RestoreGuard { mouse };
    f()
}

/// The terminal's size in columns and rows.
pub(crate) fn size() -> io::Result<(u16, u16)> {
    terminal::size()
}

/// Read terminal input on a thread of its own. Events that arrive together are sent as one
/// batch, reassembling bracketed-paste sequences (`\x1b[200~`..`\x1b[201~`) delivered as
/// individual key events on Windows `ConPTY` and coalescing unbracketed Windows paste bursts.
pub(crate) fn spawn_input(tx: UiSender, mouse: bool) -> io::Result<()> {
    thread::Builder::new()
        .name("hrn-tui-input".to_owned())
        .spawn(move || {
            let mut assembler = BracketedPasteAssembler::default();
            let mut source = CrosstermEventSource;
            let coalesce_bursts = cfg!(windows);
            while let Some(batch) =
                read_batch_with(&mut assembler, mouse, coalesce_bursts, &mut source)
            {
                if !batch.is_empty() && !tx.send_terminal(batch) {
                    break;
                }
            }
        })
        .map(drop)
}

/// Pure stream normalizer that passes native `Event::Paste` through (normalizing CRLF/CR to LF)
/// and reassembles `\x1b[200~`..`\x1b[201~` bracketed-paste escape sequences delivered as
/// individual `Event::Key` events by Windows `ConPTY` (`ReadConsoleInput`).
#[derive(Debug, Default)]
pub(crate) struct BracketedPasteAssembler {
    state: PasteState,
}

#[derive(Debug, Default)]
enum PasteState {
    #[default]
    Normal,
    MatchingStart(Vec<Event>),
    Collecting {
        text: String,
        end_buf: Vec<KeyEvent>,
        pending_cr: bool,
    },
}

impl BracketedPasteAssembler {
    /// Feed one terminal event into the assembler, appending any completed events to `out`.
    pub(crate) fn push(&mut self, event: Event, out: &mut Vec<Event>) {
        match event {
            Event::Key(key) if key.kind == KeyEventKind::Release => {}
            Event::Paste(text) => {
                let normalized = normalize_paste_newlines(&text);
                match std::mem::take(&mut self.state) {
                    PasteState::Normal => out.push(Event::Paste(normalized)),
                    PasteState::MatchingStart(buf) => {
                        out.extend(buf);
                        out.push(Event::Paste(normalized));
                    }
                    PasteState::Collecting {
                        mut text,
                        mut end_buf,
                        mut pending_cr,
                    } => {
                        for k in end_buf.drain(..) {
                            push_paste_key(&mut text, &mut pending_cr, k);
                        }
                        pending_cr = false;
                        text.push_str(&normalized);
                        self.state = PasteState::Collecting {
                            text,
                            end_buf,
                            pending_cr,
                        };
                    }
                }
            }
            Event::Key(key) => self.push_key(key, out),
            other => match std::mem::take(&mut self.state) {
                PasteState::Normal => out.push(other),
                PasteState::MatchingStart(buf) => {
                    out.extend(buf);
                    out.push(other);
                }
                collecting @ PasteState::Collecting { .. } => {
                    self.state = collecting;
                    out.push(other);
                }
            },
        }
    }

    fn push_key(&mut self, key: KeyEvent, out: &mut Vec<Event>) {
        match std::mem::take(&mut self.state) {
            PasteState::Normal => {
                if is_plain_esc(key) {
                    self.state = PasteState::MatchingStart(vec![Event::Key(key)]);
                } else {
                    out.push(Event::Key(key));
                }
            }
            PasteState::MatchingStart(mut buf) => {
                let expected = buf
                    .len()
                    .checked_sub(1)
                    .and_then(|idx| START_SEQ_TAIL.get(idx).copied());
                if let Some(ch) = expected
                    && matches_seq_char(key, ch)
                {
                    if buf.len() == START_SEQ_TAIL.len() {
                        self.state = PasteState::Collecting {
                            text: String::new(),
                            end_buf: Vec::new(),
                            pending_cr: false,
                        };
                    } else {
                        buf.push(Event::Key(key));
                        self.state = PasteState::MatchingStart(buf);
                    }
                } else {
                    out.extend(buf);
                    if is_plain_esc(key) {
                        self.state = PasteState::MatchingStart(vec![Event::Key(key)]);
                    } else {
                        out.push(Event::Key(key));
                    }
                }
            }
            PasteState::Collecting {
                mut text,
                mut end_buf,
                mut pending_cr,
            } => {
                if end_buf.is_empty() {
                    if is_plain_esc(key) {
                        end_buf.push(key);
                    } else {
                        push_paste_key(&mut text, &mut pending_cr, key);
                    }
                    self.state = PasteState::Collecting {
                        text,
                        end_buf,
                        pending_cr,
                    };
                    return;
                }
                let expected = end_buf
                    .len()
                    .checked_sub(1)
                    .and_then(|idx| END_SEQ_TAIL.get(idx).copied());
                if let Some(ch) = expected
                    && matches_seq_char(key, ch)
                {
                    if end_buf.len() == END_SEQ_TAIL.len() {
                        out.push(Event::Paste(text));
                        self.state = PasteState::Normal;
                    } else {
                        end_buf.push(key);
                        self.state = PasteState::Collecting {
                            text,
                            end_buf,
                            pending_cr,
                        };
                    }
                    return;
                }
                for k in end_buf.drain(..) {
                    push_paste_key(&mut text, &mut pending_cr, k);
                }
                if is_plain_esc(key) {
                    end_buf.push(key);
                } else {
                    push_paste_key(&mut text, &mut pending_cr, key);
                }
                self.state = PasteState::Collecting {
                    text,
                    end_buf,
                    pending_cr,
                };
            }
        }
    }

    /// Bounded poll timeout needed to resolve pending escape/paste state, if any.
    pub(crate) fn pending_timeout(&self) -> Option<Duration> {
        match &self.state {
            PasteState::Normal => None,
            PasteState::MatchingStart(_) => Some(ESC_PEEK_TIMEOUT),
            PasteState::Collecting { .. } => Some(PASTE_POLL_TIMEOUT),
        }
    }

    /// Flush buffered keys or partial paste text when the poll timeout expires.
    pub(crate) fn flush_on_timeout(&mut self, out: &mut Vec<Event>) {
        match std::mem::take(&mut self.state) {
            PasteState::Normal => {}
            PasteState::MatchingStart(buf) => out.extend(buf),
            PasteState::Collecting {
                mut text,
                mut end_buf,
                mut pending_cr,
            } => {
                for k in end_buf.drain(..) {
                    push_paste_key(&mut text, &mut pending_cr, k);
                }
                if !text.is_empty() {
                    out.push(Event::Paste(text));
                }
            }
        }
    }
}

/// Minimal poll/read abstraction over terminal events so [`read_batch_with`] can be tested
/// deterministically without touching a live TTY.
pub(crate) trait EventSource {
    fn poll(&mut self, timeout: Duration) -> io::Result<bool>;
    fn read(&mut self) -> io::Result<Event>;
}

struct CrosstermEventSource;

impl EventSource for CrosstermEventSource {
    fn poll(&mut self, timeout: Duration) -> io::Result<bool> {
        event::poll(timeout)
    }

    fn read(&mut self) -> io::Result<Event> {
        event::read()
    }
}

/// Read one coherent batch of events from `source` (used by [`spawn_input`] and unit tests).
pub(crate) fn read_batch_with(
    assembler: &mut BracketedPasteAssembler,
    mouse: bool,
    coalesce_bursts: bool,
    source: &mut impl EventSource,
) -> Option<Vec<Event>> {
    let first = source.read().ok()?;
    let mut batch = Vec::new();
    if is_wanted(&first, mouse) {
        assembler.push(first, &mut batch);
    }
    let mut skipped_polls = 0usize;
    loop {
        while can_accept_more(&batch) && matches!(source.poll(Duration::ZERO), Ok(true)) {
            match source.read() {
                Ok(ev) => {
                    if is_wanted(&ev, mouse) {
                        skipped_polls = 0;
                        assembler.push(ev, &mut batch);
                    }
                }
                Err(_) => break,
            }
        }

        if let Some(wait) = assembler.pending_timeout() {
            if skipped_polls < MAX_SKIPPED_POLLS && matches!(source.poll(wait), Ok(true)) {
                if let Ok(ev) = source.read() {
                    if is_wanted(&ev, mouse) {
                        skipped_polls = 0;
                        assembler.push(ev, &mut batch);
                    } else {
                        skipped_polls += 1;
                    }
                    continue;
                }
                assembler.flush_on_timeout(&mut batch);
                break;
            }
            assembler.flush_on_timeout(&mut batch);
            break;
        }

        if coalesce_bursts
            && skipped_polls < MAX_SKIPPED_POLLS
            && should_continue_burst(&batch)
            && matches!(source.poll(BURST_CONTINUE_TIMEOUT), Ok(true))
        {
            match source.read() {
                Ok(ev) => {
                    if is_wanted(&ev, mouse) {
                        skipped_polls = 0;
                        assembler.push(ev, &mut batch);
                    } else {
                        skipped_polls += 1;
                    }
                    continue;
                }
                Err(_) => break,
            }
        }
        break;
    }
    normalize_burst_crlf(&mut batch);
    Some(batch)
}

/// Collapse adjacent CRLF key pairs (`Enter` / `Char('\r')` immediately followed by `Char('\n')`)
/// inside a burst so unbracketed Windows `ConPTY` CRLF pastes do not insert blank lines between
/// every line.
pub(crate) fn normalize_burst_crlf(batch: &mut Vec<Event>) {
    let mut out = Vec::with_capacity(batch.len());
    let mut prev_was_cr = false;
    for ev in batch.drain(..) {
        match &ev {
            Event::Key(key) if prev_was_cr && is_lf_key(*key) => {
                prev_was_cr = false;
                continue;
            }
            Event::Key(key) if key.kind != KeyEventKind::Release => {
                prev_was_cr = is_cr_key(*key);
            }
            _ => {
                prev_was_cr = false;
            }
        }
        out.push(ev);
    }
    *batch = out;
}

fn normalize_paste_newlines(text: &str) -> String {
    if !text.contains('\r') {
        return text.to_owned();
    }
    text.replace("\r\n", "\n").replace('\r', "\n")
}

fn is_plain_esc(key: KeyEvent) -> bool {
    key.code == KeyCode::Esc && key.modifiers.is_empty()
}

fn matches_seq_char(key: KeyEvent, expected: char) -> bool {
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    let alt = key.modifiers.contains(KeyModifiers::ALT);
    !ctrl && !alt && key.code == KeyCode::Char(expected)
}

fn push_paste_key(text: &mut String, pending_cr: &mut bool, key: KeyEvent) {
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    let alt = key.modifiers.contains(KeyModifiers::ALT);
    match key.code {
        KeyCode::Enter | KeyCode::Char('\r') => {
            text.push('\n');
            *pending_cr = true;
        }
        KeyCode::Char('\n') => {
            if *pending_cr {
                *pending_cr = false;
            } else {
                text.push('\n');
            }
        }
        KeyCode::Char('m' | 'M') if ctrl && !alt => {
            text.push('\n');
            *pending_cr = true;
        }
        KeyCode::Char('j' | 'J') if ctrl && !alt => {
            if *pending_cr {
                *pending_cr = false;
            } else {
                text.push('\n');
            }
        }
        KeyCode::Tab => {
            *pending_cr = false;
            text.push('\t');
        }
        KeyCode::Char('i' | 'I') if ctrl && !alt => {
            *pending_cr = false;
            text.push('\t');
        }
        // Normal characters (`!ctrl && !alt`) and Windows AltGr characters (`ctrl && alt`).
        KeyCode::Char(c) if ctrl == alt => {
            *pending_cr = false;
            text.push(c);
        }
        _ => {
            *pending_cr = false;
        }
    }
}

fn is_cr_key(key: KeyEvent) -> bool {
    !key.modifiers.contains(KeyModifiers::ALT)
        && matches!(key.code, KeyCode::Enter | KeyCode::Char('\r'))
}

fn is_lf_key(key: KeyEvent) -> bool {
    !key.modifiers.contains(KeyModifiers::ALT) && matches!(key.code, KeyCode::Char('\n'))
}

fn is_newline_key(key: KeyEvent) -> bool {
    is_cr_key(key) || is_lf_key(key)
}

fn ends_with_newline(batch: &[Event]) -> bool {
    matches!(batch.last(), Some(Event::Key(key)) if is_newline_key(*key))
}

fn key_press_count(batch: &[Event]) -> usize {
    batch
        .iter()
        .filter(|ev| matches!(ev, Event::Key(key) if key.kind != KeyEventKind::Release))
        .count()
}

fn can_accept_more(batch: &[Event]) -> bool {
    batch.len() < MAX_BURST_EVENTS || (batch.len() < HARD_BURST_CAP && ends_with_newline(batch))
}

fn should_continue_burst(batch: &[Event]) -> bool {
    can_accept_more(batch) && (ends_with_newline(batch) || key_press_count(batch) >= 2)
}

fn is_wanted(event: &Event, mouse: bool) -> bool {
    match event {
        Event::Key(key) => key.kind != KeyEventKind::Release,
        Event::Mouse(ev) => mouse && matches!(ev.kind, MouseEventKind::Down(MouseButton::Left)),
        Event::FocusGained | Event::FocusLost | Event::Paste(_) | Event::Resize(..) => true,
    }
}

#[cfg(test)]
pub(crate) struct FakeEventSource {
    chunks: std::collections::VecDeque<(Duration, std::collections::VecDeque<Event>)>,
}

#[cfg(test)]
impl FakeEventSource {
    pub(crate) fn new(chunks: Vec<(Duration, Vec<Event>)>) -> Self {
        Self {
            chunks: chunks
                .into_iter()
                .map(|(delay, evs)| (delay, std::collections::VecDeque::from(evs)))
                .collect(),
        }
    }
}

#[cfg(test)]
impl EventSource for FakeEventSource {
    fn poll(&mut self, wait: Duration) -> io::Result<bool> {
        while let Some((delay, front)) = self.chunks.front() {
            if !front.is_empty() {
                return Ok(*delay <= wait);
            }
            self.chunks.pop_front();
        }
        Ok(false)
    }

    fn read(&mut self) -> io::Result<Event> {
        while let Some((delay, front)) = self.chunks.front_mut() {
            if let Some(ev) = front.pop_front() {
                *delay = Duration::ZERO;
                return Ok(ev);
            }
            self.chunks.pop_front();
        }
        Err(io::Error::new(io::ErrorKind::UnexpectedEof, "eof"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(code: KeyCode) -> Event {
        Event::Key(KeyEvent::new(code, KeyModifiers::NONE))
    }

    fn key_mods(code: KeyCode, mods: KeyModifiers) -> Event {
        Event::Key(KeyEvent::new(code, mods))
    }

    fn release(code: KeyCode) -> Event {
        Event::Key(KeyEvent::new_with_kind(
            code,
            KeyModifiers::NONE,
            KeyEventKind::Release,
        ))
    }

    type FakeStream = FakeEventSource;

    fn read_next(stream: &mut FakeStream, coalesce_bursts: bool) -> Option<Vec<Event>> {
        let mut assembler = BracketedPasteAssembler::default();
        read_batch_with(&mut assembler, false, coalesce_bursts, stream)
    }

    #[test]
    fn bracketed_paste_split_across_chunks_normalizes_crlf() {
        let mut stream = FakeStream::new(vec![
            // Start marker split across two chunks, with Shift on `~` and interleaved Release.
            (
                Duration::ZERO,
                vec![
                    key(KeyCode::Esc),
                    release(KeyCode::Esc),
                    key(KeyCode::Char('[')),
                    key(KeyCode::Char('2')),
                ],
            ),
            (
                Duration::from_millis(5),
                vec![
                    key(KeyCode::Char('0')),
                    key(KeyCode::Char('0')),
                    key_mods(KeyCode::Char('~'), KeyModifiers::SHIFT),
                    key(KeyCode::Char('l')),
                    key(KeyCode::Char('i')),
                    key(KeyCode::Char('n')),
                    key(KeyCode::Char('e')),
                    key(KeyCode::Char('1')),
                    key(KeyCode::Enter),
                ],
            ),
            // LF of CRLF arrives at start of next chunk, followed by line2 and `\r\n`.
            (
                Duration::from_millis(8),
                vec![
                    key(KeyCode::Char('\n')),
                    key(KeyCode::Char('l')),
                    key(KeyCode::Char('i')),
                    key(KeyCode::Char('n')),
                    key(KeyCode::Char('e')),
                    key(KeyCode::Char('2')),
                    key(KeyCode::Char('\r')),
                    key(KeyCode::Char('\n')),
                    key(KeyCode::Char('l')),
                    key(KeyCode::Char('i')),
                    key(KeyCode::Char('n')),
                    key(KeyCode::Char('e')),
                    key(KeyCode::Char('3')),
                    key(KeyCode::Esc),
                    key(KeyCode::Char('[')),
                ],
            ),
            (
                Duration::from_millis(10),
                vec![
                    key(KeyCode::Char('2')),
                    key(KeyCode::Char('0')),
                    key(KeyCode::Char('1')),
                    key_mods(KeyCode::Char('~'), KeyModifiers::SHIFT),
                ],
            ),
        ]);

        let batch = read_next(&mut stream, true);
        assert_eq!(
            batch,
            Some(vec![Event::Paste("line1\nline2\nline3".to_owned())])
        );
    }

    #[test]
    fn bracketed_paste_handles_tabs_altgr_and_native_paste_crlf() {
        let mut assembler = BracketedPasteAssembler::default();
        let mut out = Vec::new();
        assembler.push(Event::Paste("a\r\nb\rc".to_owned()), &mut out);
        assert_eq!(out, vec![Event::Paste("a\nb\nc".to_owned())]);

        out.clear();
        for ev in [
            key(KeyCode::Esc),
            key(KeyCode::Char('[')),
            key(KeyCode::Char('2')),
            key(KeyCode::Char('0')),
            key(KeyCode::Char('0')),
            key(KeyCode::Char('~')),
            key(KeyCode::Char('x')),
            key(KeyCode::Tab),
            key_mods(
                KeyCode::Char('@'),
                KeyModifiers::CONTROL | KeyModifiers::ALT,
            ),
            key(KeyCode::Enter),
            key(KeyCode::Char('y')),
            key(KeyCode::Esc),
            key(KeyCode::Char('[')),
            key(KeyCode::Char('2')),
            key(KeyCode::Char('0')),
            key(KeyCode::Char('1')),
            key(KeyCode::Char('~')),
        ] {
            assembler.push(ev, &mut out);
        }
        assert_eq!(out, vec![Event::Paste("x\t@\ny".to_owned())]);
    }

    #[test]
    fn standalone_esc_and_non_paste_esc_sequences_pass_through_intact() {
        // 1. Standalone Esc followed by silence (> 15 ms).
        let mut stream = FakeStream::new(vec![
            (Duration::ZERO, vec![key(KeyCode::Esc)]),
            (Duration::from_millis(50), vec![key(KeyCode::Char('x'))]),
        ]);
        assert_eq!(read_next(&mut stream, true), Some(vec![key(KeyCode::Esc)]));
        assert_eq!(
            read_next(&mut stream, true),
            Some(vec![key(KeyCode::Char('x'))])
        );

        // 2. Esc + non-[200~ sequence (`Esc [ A`) passes through unchanged.
        let mut stream = FakeStream::new(vec![(
            Duration::ZERO,
            vec![
                key(KeyCode::Esc),
                key(KeyCode::Char('[')),
                key(KeyCode::Char('A')),
            ],
        )]);
        assert_eq!(
            read_next(&mut stream, false),
            Some(vec![
                key(KeyCode::Esc),
                key(KeyCode::Char('[')),
                key(KeyCode::Char('A')),
            ])
        );

        // 3. Esc followed immediately by a real bracketed paste preserves the first Esc.
        let mut stream = FakeStream::new(vec![(
            Duration::ZERO,
            vec![
                key(KeyCode::Esc),
                key(KeyCode::Esc),
                key(KeyCode::Char('[')),
                key(KeyCode::Char('2')),
                key(KeyCode::Char('0')),
                key(KeyCode::Char('0')),
                key(KeyCode::Char('~')),
                key(KeyCode::Char('o')),
                key(KeyCode::Char('k')),
                key(KeyCode::Esc),
                key(KeyCode::Char('[')),
                key(KeyCode::Char('2')),
                key(KeyCode::Char('0')),
                key(KeyCode::Char('1')),
                key(KeyCode::Char('~')),
            ],
        )]);
        assert_eq!(
            read_next(&mut stream, true),
            Some(vec![key(KeyCode::Esc), Event::Paste("ok".to_owned())])
        );
    }

    #[test]
    fn windows_unbracketed_multiline_burst_coalesces_and_collapses_crlf() {
        let mut stream = FakeStream::new(vec![
            (
                Duration::ZERO,
                vec![
                    key(KeyCode::Char('l')),
                    key(KeyCode::Char('1')),
                    key(KeyCode::Enter),
                ],
            ),
            (
                Duration::from_millis(6),
                vec![
                    key(KeyCode::Char('\n')),
                    key(KeyCode::Char('l')),
                    key(KeyCode::Char('2')),
                    key(KeyCode::Char('\r')),
                    key(KeyCode::Char('\n')),
                ],
            ),
            (
                Duration::from_millis(8),
                vec![key(KeyCode::Char('l')), key(KeyCode::Char('3'))],
            ),
            // Silence > 15 ms separates a later human Enter press.
            (Duration::from_millis(80), vec![key(KeyCode::Enter)]),
        ]);

        let first = read_next(&mut stream, true);
        assert_eq!(
            first,
            Some(vec![
                key(KeyCode::Char('l')),
                key(KeyCode::Char('1')),
                key(KeyCode::Enter),
                key(KeyCode::Char('l')),
                key(KeyCode::Char('2')),
                key(KeyCode::Char('\r')),
                key(KeyCode::Char('l')),
                key(KeyCode::Char('3')),
            ])
        );
        let second = read_next(&mut stream, true);
        assert_eq!(second, Some(vec![key(KeyCode::Enter)]));
    }

    #[test]
    fn normalize_burst_crlf_preserves_intentional_blank_lines() {
        let mut batch = vec![
            key(KeyCode::Char('a')),
            key(KeyCode::Enter),
            key(KeyCode::Char('\n')),
            key(KeyCode::Enter),
            key(KeyCode::Char('\n')),
            key(KeyCode::Char('b')),
        ];
        normalize_burst_crlf(&mut batch);
        assert_eq!(
            batch,
            vec![
                key(KeyCode::Char('a')),
                key(KeyCode::Enter),
                key(KeyCode::Enter),
                key(KeyCode::Char('b')),
            ]
        );
    }
}
