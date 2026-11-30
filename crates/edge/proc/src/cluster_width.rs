//! Reconciles emoji grapheme widths between `ConPTY` and per-codepoint emulators.
//!
//! Since Windows 11 24H2, conhost lays out a whole grapheme cluster as one glyph: `👨‍💻` (ZWJ
//! sequence) and `✋🏽` (skin tone) each take 2 cells. It then repaints with relative moves (`CUF`
//! instead of spaces) based on that layout. `vt100` measures these codepoint by codepoint (4 cells
//! each), so every such emoji shifts the rest of the row and the drift never heals. This filter
//! drops the extra codepoints of joined / modified clusters so the emulator lands on conhost's
//! cursor. VS16 needs no help: `vt100` 0.18 already widens the cell it lands in.

use unicode_width::UnicodeWidthChar;

const ZWJ: char = '\u{200D}';
const VS16: char = '\u{FE0F}';
const KEYCAP: char = '\u{20E3}';

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Esc {
    Ground,
    Escape,
    Csi,
    Str,
    StrEscape,
}

/// Incremental stream filter; feed every PTY chunk through [`ClusterWidthFilter::filter`].
#[derive(Debug)]
pub struct ClusterWidthFilter {
    esc: Esc,
    utf8: [u8; 4],
    utf8_len: usize,
    utf8_need: usize,
    /// Display width of the last printed base character, if a cluster can still extend it.
    base_width: Option<usize>,
    /// The cluster already occupies conhost's 2 cells (natively wide or widened by VS16).
    advanced: bool,
    /// A ZWJ was seen: the next codepoint joins the cluster and must not be printed.
    join_next: bool,
    /// The cluster was joined; trailing selectors / modifiers belong to dropped codepoints.
    joined: bool,
}

impl Default for ClusterWidthFilter {
    fn default() -> Self {
        Self::new()
    }
}

impl ClusterWidthFilter {
    /// Create a filter in the ground state.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            esc: Esc::Ground,
            utf8: [0; 4],
            utf8_len: 0,
            utf8_need: 0,
            base_width: None,
            advanced: false,
            join_next: false,
            joined: false,
        }
    }

    /// Append the rewritten form of `input` to `out`. Escape sequences pass through untouched.
    pub fn filter(&mut self, input: &[u8], out: &mut Vec<u8>) {
        out.reserve(input.len() + 8);
        for &b in input {
            match self.esc {
                Esc::Ground => self.ground_byte(b, out),
                Esc::Escape => {
                    out.push(b);
                    self.esc = match b {
                        b'[' => Esc::Csi,
                        b']' | b'P' | b'X' | b'^' | b'_' => Esc::Str,
                        0x20..=0x2F => Esc::Escape,
                        _ => Esc::Ground,
                    };
                }
                Esc::Csi => {
                    out.push(b);
                    if (0x40..=0x7E).contains(&b) {
                        self.esc = Esc::Ground;
                    }
                }
                Esc::Str => {
                    out.push(b);
                    match b {
                        0x07 => self.esc = Esc::Ground,
                        0x1B => self.esc = Esc::StrEscape,
                        _ => {}
                    }
                }
                Esc::StrEscape => {
                    out.push(b);
                    self.esc = if b == b'\\' { Esc::Ground } else { Esc::Str };
                }
            }
        }
    }

    fn ground_byte(&mut self, b: u8, out: &mut Vec<u8>) {
        if self.utf8_need > 0 {
            if b & 0xC0 == 0x80 {
                if let Some(slot) = self.utf8.get_mut(self.utf8_len) {
                    *slot = b;
                }
                self.utf8_len += 1;
                if self.utf8_len == self.utf8_need {
                    self.utf8_need = 0;
                    let bytes = self.utf8;
                    let len = self.utf8_len;
                    self.utf8_len = 0;
                    let seq = bytes.get(..len).unwrap_or_default();
                    if let Some(c) = std::str::from_utf8(seq).ok().and_then(|s| s.chars().next()) {
                        self.codepoint(c, seq, out);
                    } else {
                        self.reset_cluster();
                        out.extend_from_slice(seq);
                    }
                }
                return;
            }
            // Truncated sequence: hand the partial bytes to the emulator as-is.
            out.extend_from_slice(self.utf8.get(..self.utf8_len).unwrap_or_default());
            self.utf8_need = 0;
            self.utf8_len = 0;
            self.reset_cluster();
        }
        match b {
            0x1B => {
                self.reset_cluster();
                self.esc = Esc::Escape;
                out.push(b);
            }
            0x00..=0x7F => {
                if (0x20..0x7F).contains(&b) {
                    self.start_base(1);
                } else {
                    self.reset_cluster();
                }
                out.push(b);
            }
            0xC0..=0xF7 => {
                self.utf8_need = match b {
                    0xC0..=0xDF => 2,
                    0xE0..=0xEF => 3,
                    _ => 4,
                };
                if let Some(slot) = self.utf8.first_mut() {
                    *slot = b;
                }
                self.utf8_len = 1;
            }
            _ => {
                self.reset_cluster();
                out.push(b);
            }
        }
    }

    fn codepoint(&mut self, c: char, raw: &[u8], out: &mut Vec<u8>) {
        if self.join_next {
            self.join_next = false;
            return;
        }
        let in_cluster = self.base_width.is_some();
        match c {
            ZWJ if in_cluster => {
                self.join_next = true;
                self.joined = true;
            }
            VS16 if in_cluster => {
                if self.joined {
                    return;
                }
                out.extend_from_slice(raw);
                self.advanced = true;
            }
            '\u{1F3FB}'..='\u{1F3FF}' if in_cluster => {}
            KEYCAP | '\u{E0020}'..='\u{E007F}' if in_cluster && self.advanced => {}
            _ => {
                let width = c.width().unwrap_or(0);
                if width > 0 {
                    self.start_base(width);
                }
                out.extend_from_slice(raw);
            }
        }
    }

    const fn start_base(&mut self, width: usize) {
        self.base_width = Some(width);
        self.advanced = width >= 2;
        self.join_next = false;
        self.joined = false;
    }

    const fn reset_cluster(&mut self) {
        self.base_width = None;
        self.advanced = false;
        self.join_next = false;
        self.joined = false;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(chunks: &[&[u8]]) -> Vec<u8> {
        let mut f = ClusterWidthFilter::new();
        let mut out = Vec::new();
        for chunk in chunks {
            f.filter(chunk, &mut out);
        }
        out
    }

    fn cursor_col(bytes: &[u8]) -> u16 {
        let mut p = crate::vt::parser(4, 40, 0);
        p.process(bytes);
        p.screen().cursor_position().1
    }

    /// Cursor columns measured from conhost (Windows 11 build 26300) behind `ConPTY`.
    #[test]
    fn emulator_cursor_matches_conhost_cluster_widths() {
        for (text, conhost) in [
            ("⚠️", 2),
            ("❤️", 2),
            ("⚙️", 2),
            ("☑️", 2),
            ("🏳️", 2),
            ("👨‍💻", 2),
            ("✋🏽", 2),
            ("✅", 2),
            ("→", 1),
            ("é", 1),
            ("e\u{301}", 1),
            ("中", 2),
            ("🇰🇿", 2),
        ] {
            let out = run(&[text.as_bytes()]);
            assert_eq!(cursor_col(&out), conhost, "{text:?} -> {out:?}");
        }
    }

    #[test]
    fn unfiltered_vt100_drifts_on_joined_and_modified_clusters() {
        assert_eq!(cursor_col("👨‍💻".as_bytes()), 4);
        assert_eq!(cursor_col("✋🏽".as_bytes()), 4);
    }

    #[test]
    fn text_after_cluster_lands_where_conhost_draws_it() {
        let out = run(&["a⚠️b 👨‍💻c ✋🏽d".as_bytes()]);
        let mut p = crate::vt::parser(2, 40, 0);
        p.process(&out);
        let s = p.screen();
        let at = |col| {
            s.cell(0, col)
                .map(|c| c.contents().to_owned())
                .unwrap_or_default()
        };
        assert_eq!(at(3), "b");
        assert_eq!(at(7), "c");
        assert_eq!(at(11), "d");
    }

    #[test]
    fn clusters_split_across_chunks_are_rewritten_once() {
        let whole = run(&["x⚠️y👨‍💻z".as_bytes()]);
        let bytes = "x⚠️y👨‍💻z".as_bytes();
        for cut in 1..bytes.len() {
            let (a, b) = bytes.split_at(cut);
            assert_eq!(run(&[a, b]), whole, "split at {cut}");
        }
    }

    #[test]
    fn escape_sequences_and_plain_text_pass_through() {
        let input = b"\x1b[31mhi\x1b[0m\x1b]0;t\xe2\x9a\xa0\xef\xb8\x8f\x07\x1b[6n\r\n";
        assert_eq!(run(&[input]), input.to_vec());
        let plain = "Бюджет → API — «ok» ✅".as_bytes();
        assert_eq!(run(&[plain]), plain.to_vec());
    }

    #[test]
    fn vs16_after_wide_base_and_control_reset_add_nothing() {
        assert_eq!(
            run(&["✅\u{FE0F}".as_bytes()]),
            "✅\u{FE0F}".as_bytes().to_vec()
        );
        assert_eq!(
            run(&["\n\u{FE0F}".as_bytes()]),
            "\n\u{FE0F}".as_bytes().to_vec()
        );
    }
}
