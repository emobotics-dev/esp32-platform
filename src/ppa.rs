// SPDX-License-Identifier: MIT OR Apache-2.0
//! The ESP32-S31's pixel engine: solid fills and blends in RGB565, moved by the 2D-DMA.
//!
//! [`Ppa`] queues [`Op`]s and an interrupt runs them one after the other.
//! [`Ppa::wait`] parks the calling thread until a [`Fence`] has passed. `lvgl`
//! (feature `ppa-lvgl`) is the engine as LVGL's own PPA draw unit calls it.
//!
//! PSRAM is cached and the engine is not: write a source back before queueing
//! it ([`writeback`]), and a destination too, so no dirty line lands on the
//! result later; drop the CPU's copy of the destination before reading it
//! ([`invalidate`]).
//!
//! Scale-rotate-mirror is not offered: on this chip the engine takes the
//! source and never delivers. `docs/ppa.md` has what is known of the silicon.

use core::ptr::NonNull;

mod ring;
pub use ring::Fence;

#[cfg(all(feature = "ppa", feature = "esp32s31"))]
mod engine;
#[cfg(all(feature = "ppa", feature = "esp32s31"))]
pub use engine::{Diag, Ppa, Stalled, completed, errors, invalidate, writeback};

#[cfg(all(feature = "ppa-lvgl", feature = "esp32s31"))]
pub mod lvgl;
#[cfg(any(test, all(feature = "ppa-lvgl", feature = "esp32s31")))]
mod raster;

/// Ops the queue holds, the running one included.
pub const QUEUE_DEPTH: usize = 8;

/// The widest and highest picture a 2D-DMA descriptor describes.
pub const MAX_SIDE: u16 = (1 << 14) - 1;

/// The data cache's line.
pub const CACHE_LINE: usize = 64;

/// A picture in memory the 2D-DMA reaches: DRAM or PSRAM.
#[derive(Clone, Copy, Debug)]
pub struct Picture {
    base: NonNull<u8>,
    w: u16,
    h: u16,
}

// SAFETY: an address and a size; `new`'s caller answers for what is behind it.
unsafe impl Send for Picture {}

impl Picture {
    /// `w` by `h` pixels from `base`, rows without a gap.
    ///
    /// # Safety
    /// The memory is the picture's, in the format of the [`Op`] it is used in,
    /// until every op naming it has passed, and nothing else accesses what such
    /// an op writes, or writes what it reads.
    #[must_use]
    pub const unsafe fn new(base: NonNull<u8>, w: u16, h: u16) -> Self {
        Self { base, w, h }
    }

    /// Whether the picture, at `px_bytes` a pixel, is whole cache lines: what
    /// dropping the CPU's copy of any part of it needs, to lose nobody else's bytes.
    #[must_use]
    pub fn is_whole_lines(&self, px_bytes: usize) -> bool {
        let bytes = usize::from(self.w).saturating_mul(usize::from(self.h)).saturating_mul(px_bytes);
        self.base.as_ptr().addr().is_multiple_of(CACHE_LINE) && bytes.is_multiple_of(CACHE_LINE)
    }

    /// Whether the engine can address `block` in this picture.
    fn holds(&self, block: Block) -> bool {
        let fits = |at: u16, len: u16, side: u16| len > 0 && at.checked_add(len).is_some_and(|end| end <= side);
        self.w <= MAX_SIDE && self.h <= MAX_SIDE && fits(block.x, block.w, self.w) && fits(block.y, block.h, self.h)
    }
}

/// A rectangle inside a [`Picture`], in pixels.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Block {
    pub x: u16,
    pub y: u16,
    pub w: u16,
    pub h: u16,
}

/// The pixel format of a blend's foreground.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fmt {
    /// Coverage only, 1 byte a pixel, drawn in the RGB565 colour `rgb`: a glyph
    /// or a mask.
    A8 { rgb: u16 },
    /// 16-bit colour without alpha.
    Rgb565,
    /// 32-bit colour with an alpha per pixel.
    Argb8888,
}

/// One operation for the engine.
#[derive(Clone, Copy, Debug)]
pub enum Op {
    /// Paint `block` of `dst` in the RGB565 colour `color`.
    Fill { dst: Picture, block: Block, color: u16 },
    /// Blend `fg` over `bg` into `dst`, blocks of one size. `bg` and `dst` are
    /// RGB565 and may be the same block.
    Blend {
        bg: Picture,
        bg_block: Block,
        fg: Picture,
        fg_block: Block,
        fg_fmt: Fmt,
        /// One alpha in place of the foreground's own. An `Rgb565` foreground
        /// has none, and `None` leaves it opaque.
        fg_alpha: Option<u8>,
        dst: Picture,
        dst_block: Block,
    },
}

impl Op {
    /// Whether the engine can run this: every block in its picture, all of one size.
    fn is_valid(&self) -> bool {
        match self {
            Self::Fill { dst, block, .. } => dst.holds(*block),
            Self::Blend { bg, bg_block, fg, fg_block, dst, dst_block, .. } => {
                let same = |b: Block| (b.w, b.h) == (dst_block.w, dst_block.h);
                bg.holds(*bg_block)
                    && fg.holds(*fg_block)
                    && dst.holds(*dst_block)
                    && same(*bg_block)
                    && same(*fg_block)
            }
        }
    }
}

/// Why an op was not queued.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SubmitError {
    /// Too few free places: wait for a fence and submit again.
    Full,
    /// A block that leaves its picture, is empty or differs in size from the
    /// others of its blend, or no op at all.
    Invalid,
}

/// RGB565 as the ARGB8888 the engine's colour registers take, high bits
/// repeated downwards so full scale stays full scale.
const fn rgb565_to_argb8888(c: u16) -> u32 {
    let (r, g, b) = ((c >> 11) as u32, ((c >> 5) & 0x3f) as u32, (c & 0x1f) as u32);
    0xff00_0000 | (((r << 3) | (r >> 2)) << 16) | (((g << 2) | (g >> 4)) << 8) | (b << 3) | (b >> 2)
}

#[cfg(test)]
mod tests {
    use core::ptr::NonNull;

    use super::{Block, Fmt, MAX_SIDE, Op, Picture, rgb565_to_argb8888};

    const fn picture(w: u16, h: u16) -> Picture {
        // SAFETY: no op on it ever runs.
        unsafe { Picture::new(NonNull::dangling(), w, h) }
    }

    const fn block(x: u16, y: u16, w: u16, h: u16) -> Block {
        Block { x, y, w, h }
    }

    #[test]
    fn a_fill_stays_inside_its_picture() {
        let fill = |dst, block| Op::Fill { dst, block, color: 0 }.is_valid();
        let dst = picture(800, 480);
        assert!(fill(dst, block(0, 0, 800, 480)));
        assert!(fill(dst, block(799, 479, 1, 1)));
        assert!(!fill(dst, block(1, 0, 800, 480)));
        assert!(!fill(dst, block(0, 479, 1, 2)));
        assert!(!fill(dst, block(u16::MAX, 0, 2, 1)), "no wrap around");
        assert!(!fill(dst, block(0, 0, 0, 1)), "an empty block never completes");
        assert!(!fill(picture(MAX_SIDE + 1, 1), block(0, 0, 1, 1)), "past the descriptor's field");
    }

    #[test]
    fn a_blend_takes_three_blocks_of_one_size() {
        let blend = |bg_block, fg_block, dst_block| {
            let (bg, fg, dst) = (picture(64, 64), picture(16, 16), picture(64, 64));
            let (fg_fmt, fg_alpha) = (Fmt::Rgb565, None);
            Op::Blend { bg, bg_block, fg, fg_block, fg_fmt, fg_alpha, dst, dst_block }.is_valid()
        };
        let b = block(0, 0, 16, 16);
        assert!(blend(block(48, 48, 16, 16), b, b));
        assert!(!blend(block(49, 48, 16, 16), b, b));
        assert!(!blend(b, block(0, 0, 16, 15), b));
        assert!(!blend(block(0, 0, 8, 16), b, b));
    }

    #[test]
    fn a_picture_of_whole_lines_starts_and_ends_on_one() {
        let at = |base: usize, w, h| {
            let base = NonNull::without_provenance(core::num::NonZeroUsize::new(base).unwrap());
            // SAFETY: no op on it ever runs.
            unsafe { Picture::new(base, w, h) }
        };
        assert!(at(0x4000_0040, 800, 480).is_whole_lines(2));
        assert!(!at(0x4000_0044, 800, 480).is_whole_lines(2));
        assert!(!at(0x4000_0040, 33, 1).is_whole_lines(2));
    }

    #[test]
    fn rgb565_expands_to_full_scale() {
        assert_eq!(rgb565_to_argb8888(0xF81F), 0xFFFF_00FF);
        assert_eq!(rgb565_to_argb8888(0xFFFF), 0xFFFF_FFFF);
        assert_eq!(rgb565_to_argb8888(0x0000), 0xFF00_0000);
        assert_eq!(rgb565_to_argb8888(0x07E0), 0xFF00_FF00);
    }
}
