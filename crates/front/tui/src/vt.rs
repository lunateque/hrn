//! `vt100` takes `NonZeroU16` dimensions; viewport sizes arrive as plain `u16` that may be zero.

use std::num::NonZeroU16;

pub(crate) fn dim(v: u16) -> NonZeroU16 {
    NonZeroU16::new(v).unwrap_or(NonZeroU16::MIN)
}

pub(crate) fn parser(rows: u16, cols: u16, scrollback: usize) -> vt100::Parser {
    vt100::Parser::new(dim(rows), dim(cols), scrollback)
}

pub(crate) fn set_size(screen: &mut vt100::Screen, rows: u16, cols: u16) {
    screen.set_size(dim(rows), dim(cols));
}
