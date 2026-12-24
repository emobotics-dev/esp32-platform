// SPDX-License-Identifier: MIT OR Apache-2.0
//! What the CPU does beside the engine: small fills, and which cache lines a block touches.

use core::{iter, ops::Range};

use super::{Block, CACHE_LINE};

/// ARGB8888 or RGB888 as RGB565, the alpha dropped.
pub(super) const fn to_rgb565(rgb: u32) -> u16 {
    let [b, g, r, _] = rgb.to_le_bytes();
    ((r as u16 & 0xf8) << 8) | ((g as u16 & 0xfc) << 3) | (b as u16 >> 3)
}

/// Paint `block` of a picture `width` pixels wide, two pixels a store.
pub(super) fn fill(picture: &mut [u16], width: u16, block: Block, color: u16) {
    let pair = (u32::from(color) << 16) | u32::from(color);
    let (x, w) = (usize::from(block.x), usize::from(block.w));
    let rows = picture.chunks_exact_mut(usize::from(width).max(1));
    for row in rows.skip(usize::from(block.y)).take(usize::from(block.h)) {
        let run = row.get_mut(x..).and_then(|r| r.get_mut(..w)).unwrap_or_default();
        // SAFETY: any bits are a `u16` and a `u32`.
        let (head, pairs, tail) = unsafe { run.align_to_mut::<u32>() };
        head.fill(color);
        pairs.fill(pair);
        tail.fill(color);
    }
}

/// The byte range of each row of `block`, in whole cache lines of a picture
/// that starts on one.
pub(super) fn lines(width: u16, px_bytes: usize, block: Block) -> impl Iterator<Item = Range<usize>> {
    let bytes = move |px: u16| usize::from(px).saturating_mul(px_bytes);
    let (stride, x, w) = (bytes(width), bytes(block.x), bytes(block.w));
    (usize::from(block.y)..).take(usize::from(block.h)).map(move |row| {
        let start = row.saturating_mul(stride).saturating_add(x);
        let end = start.saturating_add(w);
        (start & !(CACHE_LINE - 1))..end.next_multiple_of(CACHE_LINE)
    })
}

/// The longest range one cache operation is given: it runs with interrupts off.
const MAX_SPAN: usize = 8 * 1024;

/// [`lines`], rows that touch joined into ranges of up to [`MAX_SPAN`] bytes.
pub(super) fn spans(width: u16, px_bytes: usize, block: Block) -> impl Iterator<Item = Range<usize>> {
    let mut rows = lines(width, px_bytes, block).peekable();
    iter::from_fn(move || {
        let mut span = rows.next()?;
        while let Some(row) = rows.next_if(|r| r.start <= span.end && r.end.saturating_sub(span.start) <= MAX_SPAN) {
            span.end = row.end;
        }
        Some(span)
    })
}

#[cfg(test)]
mod tests {
    use super::{MAX_SPAN, fill, lines, spans, to_rgb565};
    use crate::ppa::Block;

    const fn block(x: u16, y: u16, w: u16, h: u16) -> Block {
        Block { x, y, w, h }
    }

    #[test]
    fn colours_keep_their_channels() {
        assert_eq!(to_rgb565(0xFFFF_FFFF), 0xFFFF);
        assert_eq!(to_rgb565(0xFF00_0000), 0x0000);
        assert_eq!(to_rgb565(0xFFFF_00FF), 0xF81F);
        assert_eq!(to_rgb565(0x0000_FF00), 0x07E0);
    }

    #[test]
    fn a_fill_paints_its_block_and_nothing_else() {
        const W: usize = 13;
        const H: usize = 7;
        // Odd and even starts and widths, so the runs begin and end off a word.
        for (x, w) in [(0, 13), (1, 1), (1, 2), (2, 5), (3, 8), (12, 1)] {
            let mut px = [0u16; W * H];
            fill(&mut px, 13, block(x, 2, w, 3), 0xABCD);
            for (i, &p) in px.iter().enumerate() {
                let (px_x, px_y) = (i % W, i / W);
                let inside = (2..5).contains(&px_y) && (usize::from(x)..usize::from(x + w)).contains(&px_x);
                assert_eq!(p, if inside { 0xABCD } else { 0 }, "x={x} w={w} at {px_x},{px_y}");
            }
        }
    }

    #[test]
    fn rows_widen_to_whole_cache_lines() {
        let rows: Vec<_> = lines(800, 2, block(33, 1, 10, 2)).collect();
        assert_eq!(rows, [1664..1728, 3264..3328]);
        assert_eq!(lines(800, 2, block(0, 479, 800, 1)).next(), Some(479 * 1600..480 * 1600));
        assert_eq!(lines(64, 1, block(63, 0, 1, 1)).next(), Some(0..64));
    }

    #[test]
    fn only_rows_that_touch_are_joined() {
        let apart: Vec<_> = spans(800, 2, block(33, 1, 10, 2)).collect();
        assert_eq!(apart, [1664..1728, 3264..3328]);
        let whole: Vec<_> = spans(800, 2, block(0, 0, 800, 12)).collect();
        assert_eq!(whole, [0..8000, 8000..16000, 16000..19200]);
        // 10 bytes a row: every row lies in the line the one before ended in.
        let mut within_lines = spans(5, 2, block(0, 0, 5, 7));
        assert_eq!((within_lines.next(), within_lines.next()), (Some(0..128), None));
        let mut longest = spans(64, 2, block(0, 0, 64, 64));
        assert_eq!((longest.next(), longest.next()), (Some(0..MAX_SPAN), None));
    }
}
