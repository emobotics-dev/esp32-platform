// SPDX-License-Identifier: MIT OR Apache-2.0
//! Random words printed for a host to judge the entropy of a board's TRNG, the
//! answer to a console verb. The board passes its TRNG as a function, so this
//! names no HAL; a host reads the sample by [`LINE`] and [`END`].

use core::fmt;

/// Begins each line of a sample, followed by the line's index and its words in hex.
pub const LINE: &str = "trng-sample:";
/// The line after a sample's last.
pub const END: &str = "trng-sample: end";
/// 32-bit words per line: 256 hex digits, inside a 352-byte console line.
pub const WORDS_PER_LINE: usize = 32;
/// Lines per sample: 16 KiB.
pub const LINES: usize = 128;

/// One line's words, drawn while the line is formatted, so no buffer holds them.
struct Words<'a, D: Fn() -> u32>(&'a D);

impl<D: Fn() -> u32> fmt::Display for Words<'_, D> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for _ in 0..WORDS_PER_LINE {
            write!(f, "{:08x}", (self.0)())?;
        }
        Ok(())
    }
}

/// Log [`LINES`] lines of `draw`'s words and then [`END`], awaiting `pace` after
/// each line so the console drains before the next.
pub async fn emit<D, P, F>(draw: D, mut pace: P)
where
    D: Fn() -> u32,
    P: FnMut() -> F,
    F: Future<Output = ()>,
{
    for line in 0..LINES {
        log::info!("{LINE} {line} {}", Words(&draw));
        pace().await;
    }
    log::info!("{END}");
}

#[cfg(test)]
mod tests {
    use core::cell::Cell;

    use super::*;

    #[test]
    fn a_line_holds_its_words_in_draw_order() {
        let next = Cell::new(0u32);
        let draw = || {
            next.set(next.get() + 1);
            next.get()
        };
        let line = Words(&draw).to_string();
        assert_eq!(line.len(), WORDS_PER_LINE * 8);
        assert!(line.starts_with("0000000100000002"), "{line}");
        assert!(line.ends_with("00000020"), "{line}");
    }

    #[test]
    fn the_end_is_not_a_line() {
        assert!(END.starts_with(LINE));
        assert!(END[LINE.len()..].trim().parse::<usize>().is_err());
    }
}
