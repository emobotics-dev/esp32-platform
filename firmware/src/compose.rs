// SPDX-License-Identifier: MIT OR Apache-2.0
//! The pixel engine's check: every op read back from PSRAM, its queue under load, then
//! fills as LVGL asks for them, between the CPU's own drawing.

use core::{
    ffi::c_void,
    ptr::{self, NonNull},
};

use embassy_futures::yield_now;
use esp_hal::time::Instant;
use esp32_platform::ppa::{self, Block, CACHE_LINE, Fmt, Op, Picture, Ppa, SubmitError};

/// The picture's side, in pixels.
const SIDE: u16 = 64;
const PIXELS: usize = SIDE as usize * SIDE as usize;
const WHOLE: Block = Block { x: 0, y: 0, w: SIDE, h: SIDE };
const NAVY: u16 = 0x0213;
const MAGENTA: u16 = 0xF81F;
const MAGENTA_RGB888: u32 = 0x00FF_00FF;

/// Ops of the load run, and the longest pause between two, in spins: pauses
/// sweep past a small fill's length, so a submit meets the EOF at every offset.
const LOAD_OPS: u32 = 50_000;
const LOAD_SPINS: u32 = 4_000;

/// LVGL's canvas, larger than [`SIDE`]: its unit fills small blocks by the CPU.
const CANVAS_SIDE: u16 = 128;
const CANVAS_PIXELS: usize = CANVAS_SIDE as usize * CANVAS_SIDE as usize;
const LVGL_FILLS: usize = 600;
/// Part of each row, sharing cache lines with its neighbours; then whole rows.
const LVGL_BLOCKS: [Block; 2] =
    [Block { x: 17, y: 5, w: 77, h: 90 }, Block { x: 0, y: 9, w: CANVAS_SIDE, h: CANVAS_SIDE - 20 }];

/// `T`s in PSRAM on a cache line, never given back.
fn picture<T: Copy>(pixels: usize, pixel: impl Fn(usize) -> T) -> NonNull<T> {
    let bytes = (pixels * size_of::<T>()).next_multiple_of(CACHE_LINE);
    let raw = esp32_platform::mem::psram_buffer(bytes + CACHE_LINE).leak();
    let at = raw.as_ptr().align_offset(CACHE_LINE);
    let base = NonNull::from(&mut raw[at..at + bytes]).cast::<T>();
    for i in 0..pixels {
        // SAFETY: inside the buffer just made, and aligned to a cache line.
        unsafe { base.add(i).write(pixel(i)) };
    }
    // SAFETY: the same buffer.
    unsafe { ppa::writeback(base.cast(), bytes) };
    base
}

fn whole<T>(base: NonNull<T>) -> Picture {
    // SAFETY: a buffer of `picture`, which nothing else uses.
    unsafe { Picture::new(base.cast(), SIDE, SIDE) }
}

/// The pixel at `x`, `y`, as the engine left it.
fn read(base: NonNull<u16>, x: u16, y: u16) -> u16 {
    // SAFETY: a whole buffer of `picture`, and a pixel inside it.
    unsafe {
        ppa::invalidate(base.cast(), PIXELS * 2);
        base.add(usize::from(y) * usize::from(SIDE) + usize::from(x)).read_volatile()
    }
}

/// Alpha of column `i`: 0 on the left edge, 255 on the right.
fn ramp(i: usize) -> u8 {
    u8::try_from(i % usize::from(SIDE) * 255 / usize::from(SIDE - 1)).unwrap_or(u8::MAX)
}

/// The colours at the left and right edge after blending `fg` over navy.
fn blend(ppa: &Ppa, dst: NonNull<u16>, fg: Picture, fg_fmt: Fmt, fg_alpha: Option<u8>) -> Option<(u16, u16)> {
    let pic = whole(dst);
    let ops = [
        Op::Fill { dst: pic, block: WHOLE, color: NAVY },
        Op::Blend { bg: pic, bg_block: WHOLE, fg, fg_block: WHOLE, fg_fmt, fg_alpha, dst: pic, dst_block: WHOLE },
    ];
    ppa.wait(ppa.submit_batch(&ops).ok()?).ok()?;
    Some((read(dst, 0, 1), read(dst, SIDE - 1, 1)))
}

/// Small fills at every offset to the one before. Returns the ops retired.
/// Yields once a sweep: the whole run is longer than the watchdog waits.
async fn load(ppa: &Ppa, dst: NonNull<u16>) -> Option<u32> {
    let before = ppa::completed();
    let op = Op::Fill { dst: whole(dst), block: Block { w: 8, h: 8, ..WHOLE }, color: MAGENTA };
    for i in 0..LOAD_OPS {
        loop {
            match ppa.submit(op) {
                Ok(_) => break,
                Err(SubmitError::Full) => ppa.wait_idle().ok()?,
                Err(SubmitError::Invalid) => return None,
            }
        }
        for _ in 0..i % LOAD_SPINS {
            core::hint::spin_loop();
        }
        if i % LOAD_SPINS == LOAD_SPINS - 1 {
            yield_now().await;
        }
    }
    ppa.wait_idle().ok()?;
    Some(ppa::completed().wrapping_sub(before))
}

/// `ppa_fill_oper_config_t`, as LVGL's headers declare it.
#[repr(C)]
struct LvglFill {
    buffer: *mut u16,
    buffer_size: u32,
    pic_w: u32,
    pic_h: u32,
    block_x: u32,
    block_y: u32,
    color_mode: u32,
    block_w: u32,
    block_h: u32,
    argb: u32,
    mode: u32,
    user_data: *mut c_void,
}

/// `PPA_FILL_COLOR_MODE_RGB565`.
const CM_RGB565: u32 = 2;

unsafe extern "C" {
    fn ppa_do_fill(client: *const u32, config: *const c_void) -> i32;
}

/// Pixels that are wrong after the CPU drew the canvas and LVGL's call filled a block
/// of it, read once as the CPU sees them and once from PSRAM.
fn lvgl_fill(canvas: NonNull<u16>, block: Block, round: usize) -> usize {
    let side = usize::from(CANVAS_SIDE);
    let drawn = |i: usize| u16::try_from((i * 7 + round) % 0xF000).unwrap_or_default();
    for i in 0..CANVAS_PIXELS {
        // SAFETY: inside the canvas, which only this function uses.
        unsafe { canvas.add(i).write_volatile(drawn(i)) };
    }
    let config = LvglFill {
        buffer: canvas.as_ptr(),
        buffer_size: u32::try_from(CANVAS_PIXELS * 2).unwrap_or_default(),
        pic_w: CANVAS_SIDE.into(),
        pic_h: CANVAS_SIDE.into(),
        block_x: block.x.into(),
        block_y: block.y.into(),
        color_mode: CM_RGB565,
        block_w: block.w.into(),
        block_h: block.h.into(),
        argb: MAGENTA_RGB888,
        mode: 0,
        user_data: ptr::null_mut(),
    };
    // SAFETY: the configuration of a picture that fills the canvas; any client but null.
    if unsafe { ppa_do_fill(&raw const config.mode, (&raw const config).cast()) } != 0 {
        return CANVAS_PIXELS;
    }
    let wrong = || {
        let (xs, ys) = (block.x..block.x + block.w, block.y..block.y + block.h);
        let inside = |i: usize| {
            xs.contains(&u16::try_from(i % side).unwrap_or(u16::MAX))
                && ys.contains(&u16::try_from(i / side).unwrap_or(u16::MAX))
        };
        // SAFETY: as the writes above.
        let pixel = |i: usize| unsafe { canvas.add(i).read_volatile() };
        (0..CANVAS_PIXELS).filter(|&i| pixel(i) != if inside(i) { MAGENTA } else { drawn(i) }).count()
    };
    let seen = wrong();
    // SAFETY: the whole canvas, written back first: the CPU drew around the block.
    unsafe {
        ppa::writeback(canvas.cast(), CANVAS_PIXELS * 2);
        ppa::invalidate(canvas.cast(), CANVAS_PIXELS * 2);
    }
    seen + wrong()
}

/// Hand the engine to LVGL's calls and fill through them. Yields for the watchdog.
async fn lvgl(ppa: Ppa) {
    ppa::lvgl::install(ppa);
    let canvas = picture(CANVAS_PIXELS, |_| 0u16);
    let before = ppa::completed();
    let mut wrong = 0;
    for round in 0..LVGL_FILLS {
        wrong += lvgl_fill(canvas, LVGL_BLOCKS[round % LVGL_BLOCKS.len()], round);
        yield_now().await;
    }
    let by_engine = ppa::completed().wrapping_sub(before);
    if wrong == 0 && usize::try_from(by_engine) == Ok(LVGL_FILLS) {
        log::info!("ppa: lvgl ok, {LVGL_FILLS} fills");
    } else {
        log::error!("ppa: lvgl: {wrong} pixels wrong, {by_engine} of {LVGL_FILLS} fills by the engine");
    }
}

/// Run every check, the last of which keeps the engine: one run a boot.
pub async fn check(ppa: &mut Option<Ppa>) {
    let Some(ppa) = ppa.take() else {
        log::warn!("ppa: checked before, and LVGL's since; reset to check again");
        return;
    };
    engine(&ppa).await;
    lvgl(ppa).await;
}

/// Log `ppa: ok`, or an error for each op that read back wrong.
async fn engine(ppa: &Ppa) {
    let dst = picture(PIXELS, |_| 0u16);
    let mut ok = true;
    let mut expect = |what: &str, got: Option<(u16, u16)>, want: (u16, u16)| {
        if got != Some(want) {
            log::error!("ppa: {what}: {got:04x?}, expected {want:04x?}");
            ok = false;
        }
    };

    let block = Block { x: 16, y: 8, w: 32, h: 16 };
    let fills =
        [Op::Fill { dst: whole(dst), block: WHOLE, color: NAVY }, Op::Fill { dst: whole(dst), block, color: MAGENTA }];
    let filled = ppa.submit_batch(&fills).ok().and_then(|f| ppa.wait(f).ok());
    expect("fill, left edge", filled.map(|()| (read(dst, 15, 8), read(dst, 16, 8))), (NAVY, MAGENTA));
    expect("fill, last row", filled.map(|()| (read(dst, 47, 23), read(dst, 47, 24))), (MAGENTA, NAVY));

    let solid = whole(picture(PIXELS, |_| MAGENTA));
    expect("rgb565", blend(ppa, dst, solid, Fmt::Rgb565, None), (MAGENTA, MAGENTA));
    expect("rgb565 at alpha 0", blend(ppa, dst, solid, Fmt::Rgb565, Some(0)), (NAVY, NAVY));
    let argb = whole(picture(PIXELS, |i| (u32::from(ramp(i)) << 24) | MAGENTA_RGB888));
    expect("argb8888", blend(ppa, dst, argb, Fmt::Argb8888, None), (NAVY, MAGENTA));
    let mask = whole(picture(PIXELS, ramp));
    expect("a8", blend(ppa, dst, mask, Fmt::A8 { rgb: MAGENTA }, None), (NAVY, MAGENTA));
    expect("a8 at alpha 0", blend(ppa, dst, mask, Fmt::A8 { rgb: MAGENTA }, Some(0)), (NAVY, NAVY));

    let start = Instant::now();
    let retired = load(ppa, dst).await;
    let ms = start.elapsed().as_millis();
    if retired != Some(LOAD_OPS) || ppa::errors() != 0 {
        log::error!("ppa: load: {retired:?} of {LOAD_OPS} ops, {} DMA errors", ppa::errors());
        ok = false;
    }
    if ok {
        log::info!("ppa: ok, {LOAD_OPS} ops in {ms} ms");
    }
}
