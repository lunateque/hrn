//! `vt100` takes `NonZeroU16` dimensions; PTY sizes arrive as plain `u16` that may be zero.

use std::num::NonZeroU16;

/// `v` as a terminal dimension, clamped to at least 1.
#[must_use]
pub fn dim(v: u16) -> NonZeroU16 {
    NonZeroU16::new(v).unwrap_or(NonZeroU16::MIN)
}

/// New emulator of `rows` x `cols` (each clamped to at least 1).
#[must_use]
pub fn parser(rows: u16, cols: u16, scrollback: usize) -> vt100::Parser {
    vt100::Parser::new(dim(rows), dim(cols), scrollback)
}

/// Screen size as plain `(rows, cols)`.
#[must_use]
pub fn size(screen: &vt100::Screen) -> (u16, u16) {
    let (rows, cols) = screen.size();
    (rows.get(), cols.get())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// vt100 0.16 kept a wide glyph in the last column after a shrink and panicked on the next
    /// write there, which aborts the release daemon (`panic = "abort"`).
    #[test]
    fn shrinking_across_a_wide_glyph_then_overwriting_it_does_not_panic() {
        let mut p = parser(3, 6, 0);
        p.process("abcd中".as_bytes());
        p.screen_mut().set_size(dim(3), dim(5));
        p.process(b"\x1b[1;5Hx\x1b[1;5Hyz");
        assert_eq!(size(p.screen()), (3, 5));
    }
}
