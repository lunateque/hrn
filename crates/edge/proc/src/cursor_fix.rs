//! Rewrites the cursor moves `vt100` gets wrong, so it lands where xterm / Windows Terminal would.
//!
//! conhost repaints with relative moves only (`\n`, `CSI n A`, `CSI n C`, `CSI n Z`), so a single
//! misplaced cursor turns into permanent drift. Two `vt100` 0.18 gaps cause it:
//!
//! - Pending wrap. After a glyph lands in the last column, xterm keeps the cursor on that column
//!   with a "wrap pending" flag that any move clears. `vt100` parks the cursor one past the edge
//!   (`col == cols`) and keeps it there through `LF`, `CUU`, `CUB`, `BS`, so the next glyph wraps a
//!   second time. `CSI {cols} G` is inserted ahead of such a move.
//! - Unknown moves. `CBT` (`CSI n Z`), `CHT` (`CSI n I`), `HPR` (`CSI n a`) and `VPR` (`CSI n e`)
//!   are ignored by `vt100`; they are replaced with `CHA` / `CUF` / `CUD`.
//!
//! [`CursorFix::feed`] writes what it fed the parser to `out`, so mirrored clients stay in step.

const TAB_WIDTH: u16 = 8;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Esc {
    Ground,
    Escape,
    Csi,
    Str,
    StrEscape,
}

/// Incremental rewriter; feed every chunk (in order) through [`CursorFix::feed`].
#[derive(Debug)]
pub struct CursorFix {
    esc: Esc,
    /// Bytes of the escape sequence being read, held back until its final byte is known.
    seq: Vec<u8>,
}

impl Default for CursorFix {
    fn default() -> Self {
        Self::new()
    }
}

impl CursorFix {
    /// Create a rewriter in the ground state.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            esc: Esc::Ground,
            seq: Vec::new(),
        }
    }

    /// Process `input` into `parser`, appending exactly the bytes it was fed to `out`.
    pub fn feed(&mut self, parser: &mut vt100::Parser, input: &[u8], out: &mut Vec<u8>) {
        let mut start = 0;
        for (i, &b) in input.iter().enumerate() {
            match self.esc {
                Esc::Ground => match b {
                    0x08..=0x0C => {
                        emit(parser, out, input.get(start..i).unwrap_or_default());
                        clear_pending_wrap(parser, out);
                        start = i;
                    }
                    0x1B => {
                        emit(parser, out, input.get(start..i).unwrap_or_default());
                        start = i + 1;
                        self.seq.clear();
                        self.seq.push(b);
                        self.esc = Esc::Escape;
                    }
                    _ => {}
                },
                Esc::Escape => {
                    self.seq.push(b);
                    start = i + 1;
                    if b == b'[' {
                        self.esc = Esc::Csi;
                    } else {
                        let next = match b {
                            b']' | b'P' | b'X' | b'^' | b'_' => Esc::Str,
                            0x20..=0x2F => Esc::Escape,
                            _ => Esc::Ground,
                        };
                        emit(parser, out, &self.seq);
                        self.seq.clear();
                        self.esc = next;
                    }
                }
                Esc::Csi => {
                    self.seq.push(b);
                    start = i + 1;
                    if (0x40..=0x7E).contains(&b) {
                        let seq = std::mem::take(&mut self.seq);
                        csi(parser, &seq, out);
                        self.esc = Esc::Ground;
                    }
                }
                Esc::Str => {
                    if b == 0x07 {
                        self.esc = Esc::Ground;
                    } else if b == 0x1B {
                        self.esc = Esc::StrEscape;
                    }
                }
                Esc::StrEscape => {
                    self.esc = if b == b'\\' { Esc::Ground } else { Esc::Str };
                }
            }
        }
        if self.esc != Esc::Escape && self.esc != Esc::Csi {
            emit(parser, out, input.get(start..).unwrap_or_default());
        }
    }
}

/// Handle one complete `ESC [ ... final` sequence.
fn csi(parser: &mut vt100::Parser, seq: &[u8], out: &mut Vec<u8>) {
    let body = seq.get(2..seq.len().saturating_sub(1)).unwrap_or_default();
    let final_byte = seq.last().copied().unwrap_or_default();
    let plain = body.iter().all(|b| b.is_ascii_digit() || *b == b';');
    if !plain {
        emit(parser, out, seq);
        return;
    }
    let n = count(body);
    match final_byte {
        b'Z' | b'I' => {
            let cols = parser.screen().size().1.get();
            let mut col = parser
                .screen()
                .cursor_position()
                .1
                .min(cols.saturating_sub(1));
            for _ in 0..n {
                col = if final_byte == b'Z' {
                    col.saturating_sub(1) / TAB_WIDTH * TAB_WIDTH
                } else {
                    (col / TAB_WIDTH + 1)
                        .saturating_mul(TAB_WIDTH)
                        .min(cols.saturating_sub(1))
                };
            }
            emit(
                parser,
                out,
                format!("\x1b[{}G", col.saturating_add(1)).as_bytes(),
            );
        }
        b'a' => {
            clear_pending_wrap(parser, out);
            emit(parser, out, format!("\x1b[{n}C").as_bytes());
        }
        b'e' => {
            clear_pending_wrap(parser, out);
            emit(parser, out, format!("\x1b[{n}B").as_bytes());
        }
        b'A' | b'B' | b'C' | b'D' | b'd' => {
            clear_pending_wrap(parser, out);
            emit(parser, out, seq);
        }
        _ => emit(parser, out, seq),
    }
}

/// First numeric parameter, defaulting (and mapping 0) to 1.
fn count(body: &[u8]) -> u16 {
    let first = body.split(|b| *b == b';').next().unwrap_or_default();
    std::str::from_utf8(first)
        .ok()
        .and_then(|s| s.parse::<u16>().ok())
        .filter(|n| *n > 0)
        .unwrap_or(1)
}

fn emit(parser: &mut vt100::Parser, out: &mut Vec<u8>, bytes: &[u8]) {
    if !bytes.is_empty() {
        parser.process(bytes);
        out.extend_from_slice(bytes);
    }
}

fn clear_pending_wrap(parser: &mut vt100::Parser, out: &mut Vec<u8>) {
    let cols = parser.screen().size().1.get();
    if parser.screen().cursor_position().1 >= cols {
        emit(parser, out, format!("\x1b[{cols}G").as_bytes());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(chunks: &[&[u8]]) -> (vt100::Parser, Vec<u8>) {
        let mut p = crate::vt::parser(6, 20, 0);
        let mut fix = CursorFix::new();
        let mut out = Vec::new();
        for c in chunks {
            fix.feed(&mut p, c, &mut out);
        }
        (p, out)
    }

    /// Expected cursors are xterm / Windows Terminal behaviour on a 20-column screen; a cursor
    /// past the edge shows up as column 20.
    #[test]
    fn moves_land_where_xterm_puts_them() {
        let full = b"xxxxxxxxxxxxxxxxxxxx";
        let cases: Vec<(Vec<u8>, (u16, u16))> = vec![
            ([&full[..], b"\ny"].concat(), (1, 20)),
            ([&b"\n\n"[..], full, b"\x1b[Ay"].concat(), (1, 20)),
            ([&full[..], b"\x1b[Dy"].concat(), (0, 19)),
            ([&full[..], b"\x08y"].concat(), (0, 19)),
            ([&full[..], b"\x1b[By"].concat(), (1, 20)),
            (b"abcdefghijk\x1b[Zy".to_vec(), (0, 9)),
            (b"abcdefghijk\x1b[2Zy".to_vec(), (0, 1)),
            (b"abc\x1b[Iy".to_vec(), (0, 9)),
            (b"abc\x1b[3Iy".to_vec(), (0, 20)),
            (b"abc\x1b[4ay".to_vec(), (0, 8)),
            (b"abc\x1b[2ey".to_vec(), (2, 4)),
        ];
        for (input, cursor) in cases {
            let (p, _) = run(&[&input]);
            assert_eq!(
                p.screen().cursor_position(),
                cursor,
                "{:?}",
                String::from_utf8_lossy(&input)
            );
        }
    }

    #[test]
    fn output_mirrors_what_the_parser_saw() {
        let input: &[u8] = b"xxxxxxxxxxxxxxxxxxxx\n\x1b[31mok\x1b[0m\x1b]0;title\x07\x1b[Z!\r\nzz";
        let (p, out) = run(&[input]);
        let mut mirror = crate::vt::parser(6, 20, 0);
        mirror.process(&out);
        assert_eq!(mirror.screen().contents(), p.screen().contents());
        assert_eq!(
            mirror.screen().cursor_position(),
            p.screen().cursor_position()
        );
        assert!(!out.windows(3).any(|w| w == b"[Z!"));
    }

    #[test]
    fn sequences_split_across_chunks_are_handled_once() {
        let input: &[u8] = b"xxxxxxxxxxxxxxxxxxxx\x1b[2Ay\x1b]0;t\x07\x1b[12Zq\nz";
        let (whole, whole_out) = run(&[b"\n\n\n", input]);
        for cut in 1..input.len() {
            let (a, b) = input.split_at(cut);
            let (p, out) = run(&[b"\n\n\n", a, b]);
            assert_eq!(out, whole_out, "split at {cut}");
            assert_eq!(p.screen().contents(), whole.screen().contents());
        }
    }

    #[test]
    fn plain_rows_and_private_modes_pass_through_untouched() {
        let input: &[u8] = b"abc\r\ndef\x1b[?25l\x1b[2Agh\x1b[>4;2m\x1b[?2026$p";
        let (_, out) = run(&[input]);
        assert_eq!(out, input.to_vec());
    }
}
