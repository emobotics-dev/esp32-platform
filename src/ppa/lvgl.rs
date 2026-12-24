// SPDX-License-Identifier: MIT OR Apache-2.0
//! ESP-IDF's PPA client API, as far as LVGL's PPA draw unit calls it, over [`Ppa`].
//!
//! LVGL's unit (`src/draw/espressif/ppa`) is written against ESP-IDF's
//! `driver/ppa.h` and `esp_cache.h`. An application's LVGL configuration
//! carries headers that declare the structures here; the two agree with each
//! other, not with ESP-IDF.
//!
//! Every call blocks its thread until the engine is done and leaves the cache
//! in order, as `PPA_TRANS_MODE_BLOCKING` promises: LVGL draws into the same
//! buffer, and reuses or frees a source bitmap, as soon as a call returns.
//!
//! The picture is RGB565, starts on a 64-byte cache line and is whole lines
//! long. A display that scans it by DMA writes it back first.

use core::{ffi::c_void, ptr::NonNull};

use embassy_sync::once_lock::OnceLock;

use super::{
    Block, Fmt, Op, Picture, Ppa, invalidate,
    raster::{fill, spans, to_rgb565},
    writeback,
};

const ESP_OK: i32 = 0;
const ESP_FAIL: i32 = -1;
const ESP_ERR_INVALID_ARG: i32 = 0x102;
const ESP_ERR_INVALID_STATE: i32 = 0x103;
const ESP_ERR_NOT_SUPPORTED: i32 = 0x106;

/// The header's colour modes.
const CM_ARGB8888: u32 = 0;
const CM_RGB565: u32 = 2;
const CM_A8: u32 = 4;
/// The header's `PPA_ALPHA_FIX_VALUE`.
const ALPHA_FIX_VALUE: u32 = 1;

/// The smallest fill the engine is asked for, in pixels: below, its set-up and
/// interrupt cost more than the CPU's stores.
const MIN_ENGINE_PX: u32 = 4 * 1024;

static ENGINE: OnceLock<Ppa> = OnceLock::new();

/// Give the engine to LVGL's draw unit, before `lv_init`, which asks for it.
/// A second engine does not exist, so a second call has nothing to bring.
pub fn install(ppa: Ppa) {
    if ENGINE.init(ppa).is_err() {
        log::error!("ppa: installed twice");
    }
}

#[repr(C)]
struct OutPicture {
    buffer: *mut u8,
    buffer_size: u32,
    pic_w: u32,
    pic_h: u32,
    block_offset_x: u32,
    block_offset_y: u32,
    color_mode: u32,
}

#[repr(C)]
struct InPicture {
    buffer: *const u8,
    pic_w: u32,
    pic_h: u32,
    block_w: u32,
    block_h: u32,
    block_offset_x: u32,
    block_offset_y: u32,
    color_mode: u32,
}

/// `ppa_fill_oper_config_t`.
#[repr(C)]
struct FillConfig {
    out: OutPicture,
    fill_block_w: u32,
    fill_block_h: u32,
    fill_argb_color: u32,
    mode: u32,
    user_data: *mut c_void,
}

/// `ppa_blend_oper_config_t`.
#[repr(C)]
struct BlendConfig {
    in_bg: InPicture,
    bg_rgb_swap: u32,
    bg_byte_swap: u32,
    bg_alpha_update_mode: u32,
    bg_alpha_fix_val: u32,
    bg_ck_en: u32,
    in_fg: InPicture,
    fg_fix_rgb_val: u32,
    fg_rgb_swap: u32,
    fg_byte_swap: u32,
    fg_alpha_update_mode: u32,
    fg_alpha_fix_val: u32,
    fg_ck_en: u32,
    out: OutPicture,
    mode: u32,
    user_data: *mut c_void,
}

/// `ppa_client_config_t`.
#[repr(C)]
struct ClientConfig {
    oper_type: u32,
    max_pending_trans_num: u32,
    data_burst_length: u32,
}

/// A picture and the block of it an operation uses.
#[derive(Clone, Copy)]
struct View {
    pic: Picture,
    block: Block,
    px_bytes: usize,
}

impl View {
    /// `None` for a null buffer or a block that leaves the picture: the C side's
    /// 32-bit geometry is refused, not cut to what the engine takes.
    fn new(buffer: *mut u8, pic: (u32, u32), at: (u32, u32), size: (u32, u32), px_bytes: usize) -> Option<Self> {
        let px = |v: u32| u16::try_from(v).ok();
        // SAFETY: the buffer is LVGL's for the call, and the call outlives the op.
        let pic = unsafe { Picture::new(NonNull::new(buffer)?, px(pic.0)?, px(pic.1)?) };
        let block = Block { x: px(at.0)?, y: px(at.1)?, w: px(size.0)?, h: px(size.1)? };
        pic.holds(block).then_some(Self { pic, block, px_bytes })
    }

    fn source(p: &InPicture, px_bytes: usize) -> Option<Self> {
        let (at, size) = ((p.block_offset_x, p.block_offset_y), (p.block_w, p.block_h));
        Self::new(p.buffer.cast_mut(), (p.pic_w, p.pic_h), at, size, px_bytes)
    }

    fn destination(p: &OutPicture, size: (u32, u32)) -> Option<Self> {
        Self::new(p.buffer, (p.pic_w, p.pic_h), (p.block_offset_x, p.block_offset_y), size, 2)
    }

    fn each_span(&self, mut f: impl FnMut(NonNull<u8>, usize)) {
        for span in spans(self.pic.w, self.px_bytes, self.block) {
            // SAFETY: the span is inside the picture, or within its last cache line.
            f(unsafe { self.pic.base.add(span.start) }, span.len());
        }
    }

    fn writeback(&self) {
        // SAFETY: lines of LVGL's buffer.
        self.each_span(|at, bytes| unsafe { writeback(at, bytes) });
    }

    /// Drop the CPU's copy of a destination the engine writes.
    fn invalidate(&self) {
        // SAFETY: lines of LVGL's buffer, all its own (`is_whole_lines`), written
        // back before the op and not touched by the blocked thread until it is done.
        self.each_span(|at, bytes| unsafe { invalidate(at, bytes) });
    }
}

/// Run `op`, which writes `dst`, and wait for it. False if the engine did not.
fn run(ppa: &Ppa, op: Op, dst: &View) -> bool {
    dst.writeback();
    let queued = ppa.submit(op);
    // Not after the wait: the engine works meanwhile.
    dst.invalidate();
    match queued {
        Ok(fence) => ppa.wait(fence).is_ok(),
        Err(e) => {
            log::warn!("ppa: op refused: {e:?}");
            false
        }
    }
}

/// Handed back as `ppa_client_handle_t`: one engine serves every client.
static CLIENTS: [u32; 3] = [0, 1, 2];

/// # Safety
/// `config` is null or a `ppa_client_config_t`, `ret_client` null or writable.
#[unsafe(no_mangle)]
unsafe extern "C" fn ppa_register_client(config: *const c_void, ret_client: *mut *const u32) -> i32 {
    // SAFETY: as this function's.
    let (config, ret) = unsafe { (config.cast::<ClientConfig>().as_ref(), ret_client.as_mut()) };
    let (Some(config), Some(ret)) = (config, ret) else { return ESP_ERR_INVALID_ARG };
    let client = usize::try_from(config.oper_type).ok().and_then(|i| CLIENTS.get(i));
    let Some(client) = client else { return ESP_ERR_INVALID_ARG };
    *ret = client;
    ESP_OK
}

#[unsafe(no_mangle)]
extern "C" fn ppa_unregister_client(client: *const u32) -> i32 {
    if client.is_null() { ESP_ERR_INVALID_ARG } else { ESP_OK }
}

/// Fill a block, on the engine if it is large enough and on the CPU otherwise.
/// Never left undone: in direct mode LVGL does not paint a lost background again.
///
/// # Safety
/// `config` is null or a `ppa_fill_oper_config_t` whose buffer holds its picture.
#[unsafe(no_mangle)]
unsafe extern "C" fn ppa_do_fill(client: *const u32, config: *const c_void) -> i32 {
    // SAFETY: as this function's.
    let Some(cfg) = (unsafe { config.cast::<FillConfig>().as_ref() }) else { return ESP_ERR_INVALID_ARG };
    if client.is_null() {
        return ESP_ERR_INVALID_ARG;
    }
    if cfg.out.color_mode != CM_RGB565 {
        return ESP_ERR_NOT_SUPPORTED;
    }
    let Some(ppa) = ENGINE.try_get() else { return ESP_ERR_INVALID_STATE };
    let Some(dst) = View::destination(&cfg.out, (cfg.fill_block_w, cfg.fill_block_h)) else {
        return ESP_ERR_INVALID_ARG;
    };
    let color = to_rgb565(cfg.fill_argb_color);
    let large = cfg.fill_block_w.saturating_mul(cfg.fill_block_h) >= MIN_ENGINE_PX;
    let op = Op::Fill { dst: dst.pic, block: dst.block, color };
    if large && dst.pic.is_whole_lines(dst.px_bytes) && run(ppa, op, &dst) {
        return ESP_OK;
    }
    let px = usize::from(dst.pic.w).saturating_mul(usize::from(dst.pic.h));
    let base = dst.pic.base.cast::<u16>();
    if !base.is_aligned() {
        return ESP_ERR_INVALID_ARG;
    }
    // SAFETY: the buffer holds the picture, and the engine is not writing it.
    fill(unsafe { core::slice::from_raw_parts_mut(base.as_ptr(), px) }, dst.pic.w, dst.block, color);
    ESP_OK
}

/// Blend a block: an ARGB8888 image or an A8 glyph over the picture, or an
/// opaque RGB565 image copied into it.
///
/// # Safety
/// `config` is null or a `ppa_blend_oper_config_t` whose buffers hold their pictures.
#[unsafe(no_mangle)]
unsafe extern "C" fn ppa_do_blend(client: *const u32, config: *const c_void) -> i32 {
    // SAFETY: as this function's.
    let Some(cfg) = (unsafe { config.cast::<BlendConfig>().as_ref() }) else { return ESP_ERR_INVALID_ARG };
    if client.is_null() {
        return ESP_ERR_INVALID_ARG;
    }
    let (fg_fmt, fg_bytes) = match cfg.in_fg.color_mode {
        CM_A8 => (Fmt::A8 { rgb: to_rgb565(cfg.fg_fix_rgb_val) }, 1),
        CM_RGB565 => (Fmt::Rgb565, 2),
        CM_ARGB8888 => (Fmt::Argb8888, 4),
        _ => return ESP_ERR_NOT_SUPPORTED,
    };
    if cfg.in_bg.color_mode != CM_RGB565 || cfg.out.color_mode != CM_RGB565 {
        return ESP_ERR_NOT_SUPPORTED;
    }
    let Some(ppa) = ENGINE.try_get() else { return ESP_ERR_INVALID_STATE };
    let fg_alpha = match cfg.fg_alpha_update_mode {
        ALPHA_FIX_VALUE => match u8::try_from(cfg.fg_alpha_fix_val) {
            Ok(alpha) => Some(alpha),
            Err(_) => return ESP_ERR_INVALID_ARG,
        },
        _ => None,
    };
    let size = (cfg.in_bg.block_w, cfg.in_bg.block_h);
    let (Some(bg), Some(dst)) = (View::source(&cfg.in_bg, 2), View::destination(&cfg.out, size)) else {
        return ESP_ERR_INVALID_ARG;
    };
    // LVGL copies an opaque image as the background under a foreground of alpha 0,
    // whose block need not lie inside its picture: the source stands in for it.
    let (fg, fg_fmt) = match fg_alpha {
        Some(0) => (Some(bg), Fmt::Rgb565),
        _ => (View::source(&cfg.in_fg, fg_bytes), fg_fmt),
    };
    let Some(fg) = fg else { return ESP_ERR_INVALID_ARG };
    if !dst.pic.is_whole_lines(dst.px_bytes) {
        return ESP_ERR_INVALID_ARG;
    }
    bg.writeback();
    fg.writeback();
    let op = Op::Blend {
        bg: bg.pic,
        bg_block: bg.block,
        fg: fg.pic,
        fg_block: fg.block,
        fg_fmt,
        fg_alpha,
        dst: dst.pic,
        dst_block: dst.block,
    };
    if run(ppa, op, &dst) { ESP_OK } else { ESP_FAIL }
}

/// Nothing to do: LVGL's unit asks for its whole draw buffer before and after
/// each task, and every operation here already keeps the lines it touches.
#[unsafe(no_mangle)]
extern "C" fn esp_cache_msync(addr: *mut c_void, _size: usize, _flags: i32) -> i32 {
    if addr.is_null() { ESP_ERR_INVALID_ARG } else { ESP_OK }
}
