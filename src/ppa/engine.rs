// SPDX-License-Identifier: MIT OR Apache-2.0
//! The registers: PPA blend engine, 2D-DMA channels and the interrupt that drains the queue.

use core::{
    cell::{Cell, RefCell},
    ptr::NonNull,
    sync::atomic::{AtomicBool, AtomicPtr, AtomicU32, Ordering, fence},
};

use critical_section::Mutex;
use esp_hal::{
    dma::aligned::DmaAlignedRef,
    interrupt::{InterruptHandler, Priority, bind_handler},
    peripherals::Interrupt,
};
use esp_radio_rtos_driver::semaphore::{SemaphoreHandle, SemaphoreKind, SemaphorePtr};

use super::{Block, Fence, Fmt, Op, Picture, QUEUE_DEPTH, SubmitError, rgb565_to_argb8888, ring::Ring};

/// The 2D-DMA channel that writes results. Channel 0 is the one with colour
/// conversion and reordering, which nothing here needs.
const RX_CH: usize = 1;
/// [`RX_CH`]'s interrupt: its EOF is what ends an op. PPA's own stays silent.
const RX_IRQ: Interrupt = Interrupt::DMA2D_IN_CH1;
const TX_BG_CH: usize = 1;
const TX_FG_CH: usize = 2;

/// 2D-DMA `peri_sel`: the blend engine's output and its two sources.
const PERI_BLEND_OUT: u8 = 2;
const PERI_BLEND_BG: u8 = 2;
const PERI_BLEND_FG: u8 = 3;

/// PPA colour modes, as the register takes them: ESP-IDF's public enum numbers
/// A8 4, which is the palette mode here.
const CM_ARGB8888: u8 = 0;
const CM_RGB565: u8 = 2;
const CM_A8: u8 = 6;

const BURST_64: u8 = 3;
const MACRO_BLOCK_NONE: u8 = 3;
/// `in_err_eof` and `in_dscr_err`.
const RX_ERRORS: u32 = 0b1100;

/// What the 2D-DMA may access: DRAM and PSRAM.
const DRAM: (u32, u32) = (0x2F00_0000, 0x2F07_FFFF);
const PSRAM: (u32, u32) = (0x4000_0000, 0x53FF_FFFF);

/// No op retired for this long is a stall: a full 800x480 fill takes about 1 ms.
const STALL_US: u32 = 20_000;

impl Fmt {
    const fn color_mode(self) -> u8 {
        match self {
            Self::A8 { .. } => CM_A8,
            Self::Rgb565 => CM_RGB565,
            Self::Argb8888 => CM_ARGB8888,
        }
    }

    /// The descriptor's `pbyte` code, for 1, 2 and 4 bytes a pixel.
    const fn pbyte(self) -> u32 {
        match self {
            Self::A8 { .. } => 1,
            Self::Rgb565 => 3,
            Self::Argb8888 => 5,
        }
    }

    /// The constant alpha the engine uses, or `None` for the source's own.
    const fn fixed_alpha(self, asked: Option<u8>) -> Option<u8> {
        match (asked, self) {
            (None, Self::Rgb565) => Some(0xff),
            _ => asked,
        }
    }
}

/// A 2D-DMA descriptor, one block of a picture. In DRAM, which is not cached.
#[derive(Clone, Copy)]
#[repr(C, align(8))]
struct Descriptor {
    block: u32,
    picture: u32,
    offset: u32,
    buffer: u32,
    next: u32,
}

impl Descriptor {
    const EMPTY: Self = Self { block: 0, picture: 0, offset: 0, buffer: 0, next: 0 };

    fn new(pic: &Picture, block: Block, fmt: Fmt) -> Self {
        /// `dma2d_en`, `suc_eof`, owned by the DMA.
        const FLAGS: u32 = 0b111 << 29;
        Self {
            block: u32::from(block.h) | (u32::from(block.w) << 14) | FLAGS,
            picture: u32::from(pic.h) | (u32::from(pic.w) << 14) | (fmt.pbyte() << 28),
            offset: u32::from(block.y) | (u32::from(block.x) << 14),
            buffer: address(pic.base.as_ptr()),
            next: 0,
        }
    }
}

/// One queued op and the descriptors it needs: a fill only `dst`.
#[derive(Clone, Copy)]
struct Slot {
    op: Option<Op>,
    dst: Descriptor,
    bg: Descriptor,
    fg: Descriptor,
}

impl Slot {
    const EMPTY: Self = Self { op: None, dst: Descriptor::EMPTY, bg: Descriptor::EMPTY, fg: Descriptor::EMPTY };

    fn new(op: Op) -> Self {
        let mut slot = Self { op: Some(op), ..Self::EMPTY };
        match &op {
            Op::Fill { dst, block, .. } => slot.dst = Descriptor::new(dst, *block, Fmt::Rgb565),
            Op::Blend { bg, bg_block, fg, fg_block, fg_fmt, dst, dst_block, .. } => {
                slot.bg = Descriptor::new(bg, *bg_block, Fmt::Rgb565);
                slot.fg = Descriptor::new(fg, *fg_block, *fg_fmt);
                slot.dst = Descriptor::new(dst, *dst_block, Fmt::Rgb565);
            }
        }
        slot
    }

    /// Program the engine for this op and start it. The slot must stay put
    /// until the op is retired: the DMA reads its descriptors.
    fn start(&self) {
        // The descriptors reach memory before the DMA is told of them.
        fence(Ordering::SeqCst);
        match self.op {
            Some(Op::Fill { block, color, .. }) => start_fill(&self.dst, block, color),
            Some(Op::Blend { dst_block, fg_fmt, fg_alpha, .. }) => self.start_blend(dst_block, fg_fmt, fg_alpha),
            None => {}
        }
    }

    fn start_blend(&self, block: Block, fg_fmt: Fmt, fg_alpha: Option<u8>) {
        let fixed = fg_fmt.fixed_alpha(fg_alpha);
        let (ppa, dma) = (ppa(), dma());
        reset_blend(ppa);
        for (ch, peri, desc) in [(TX_BG_CH, PERI_BLEND_BG, &self.bg), (TX_FG_CH, PERI_BLEND_FG, &self.fg)] {
            reset_tx(dma, ch);
            // SAFETY: a `peri_sel` of the 2D-DMA and a descriptor in DRAM.
            unsafe {
                dma.out_peri_sel_ch(ch).write(|w| w.out_peri_sel_ch().bits(peri));
                dma.out_link_addr_ch(ch).write(|w| w.outlink_addr_ch().bits(address(desc)));
            }
            dma.out_link_conf_ch(ch).modify(|_, w| w.outlink_start_ch().set_bit());
        }
        start_rx(dma, &self.dst);

        // SAFETY: colour modes, alpha modes and a size as the registers take them.
        unsafe {
            ppa.blend_color_mode().modify(|_, w| {
                w.blend0_rx_cm().bits(CM_RGB565);
                w.blend1_rx_cm().bits(fg_fmt.color_mode());
                w.blend_tx_cm().bits(CM_RGB565)
            });
            if let Fmt::A8 { rgb } = fg_fmt {
                let [b, g, r, _] = rgb565_to_argb8888(rgb).to_le_bytes();
                ppa.blend_rgb().write(|w| {
                    w.blend1_rx_r().bits(r);
                    w.blend1_rx_g().bits(g);
                    w.blend1_rx_b().bits(b)
                });
            }
            ppa.blend_fix_alpha().modify(|_, w| {
                w.blend0_rx_alpha_mod().bits(0);
                w.blend0_rx_alpha_inv().clear_bit();
                // 0: the source's own alpha. 1: `fix_alpha` in its place.
                w.blend1_rx_alpha_mod().bits(u8::from(fixed.is_some()));
                w.blend1_rx_fix_alpha().bits(fixed.unwrap_or(0xff));
                w.blend1_rx_alpha_inv().clear_bit()
            });
        }
        run_blend(ppa, block, false);
    }
}

fn start_fill(dst: &Descriptor, block: Block, color: u16) {
    let (ppa, dma) = (ppa(), dma());
    reset_blend(ppa);
    start_rx(dma, dst);
    // SAFETY: a colour mode, and the colour in the ARGB8888 this register always takes.
    unsafe {
        ppa.blend_color_mode().modify(|_, w| w.blend_tx_cm().bits(CM_RGB565));
        ppa.blend_fix_pixel().write(|w| w.blend_tx_fix_pixel().bits(rgb565_to_argb8888(color)));
    }
    run_blend(ppa, block, true);
}

/// Start the blend engine on `block`'s size: `fill` from the fixed pixel
/// instead of the two sources.
fn run_blend(ppa: &esp32s31::ppa::RegisterBlock, block: Block, fill: bool) {
    // SAFETY: a size its descriptor describes as well.
    ppa.blend_tx_size().write(|w| unsafe {
        w.blend_hb().bits(block.w);
        w.blend_vb().bits(block.h)
    });
    // Two writes: with the mode and `update` in one, the engine samples a
    // configuration still changing and never starts.
    ppa.blend_trans_mode().modify(|_, w| {
        w.blend_bypass().clear_bit();
        w.blend_fix_pixel_fill_en().bit(fill);
        w.blend_en().set_bit()
    });
    ppa.blend_trans_mode().modify(|_, w| w.update().set_bit());
}

fn reset_blend(ppa: &esp32s31::ppa::RegisterBlock) {
    ppa.blend_trans_mode().modify(|_, w| w.blend_rst().set_bit());
    ppa.blend_trans_mode().modify(|_, w| w.blend_rst().clear_bit());
}

fn start_rx(dma: &esp32s31::dma2d::RegisterBlock, dst: &Descriptor) {
    reset_rx(dma);
    // SAFETY: a `peri_sel` of the 2D-DMA and a descriptor in DRAM.
    unsafe {
        dma.in_peri_sel_ch(RX_CH).write(|w| w.in_peri_sel_ch().bits(PERI_BLEND_OUT));
        dma.in_link_addr_ch(RX_CH).write(|w| w.inlink_addr_ch().bits(address(dst)));
    }
    dma.in_link_conf_ch(RX_CH).modify(|_, w| w.inlink_start_ch().set_bit());
}

fn reset_rx(dma: &esp32s31::dma2d::RegisterBlock) {
    dma.in_conf0_ch(RX_CH).modify(|_, w| w.in_cmd_disable_ch().set_bit());
    dma.in_conf0_ch(RX_CH).modify(|_, w| w.in_rst_ch().set_bit());
    dma.in_conf0_ch(RX_CH).modify(|_, w| w.in_rst_ch().clear_bit());
    dma.in_conf0_ch(RX_CH).write(|w| {
        w.in_cmd_disable_ch().clear_bit();
        w.in_check_owner_ch().clear_bit();
        w.indscr_burst_en_ch().set_bit();
        w.in_page_bound_en_ch().set_bit();
        w.in_dscr_port_en_ch().clear_bit();
        // SAFETY: encodings of these fields.
        unsafe {
            w.in_mem_burst_length_ch().bits(BURST_64);
            w.in_macro_block_size_ch().bits(MACRO_BLOCK_NONE)
        }
    });
}

fn reset_tx(dma: &esp32s31::dma2d::RegisterBlock, ch: usize) {
    dma.out_link_conf_ch(ch).modify(|_, w| w.outlink_stop_ch().set_bit());
    dma.out_conf0_ch(ch).modify(|_, w| w.out_cmd_disable_ch().set_bit());
    dma.out_conf0_ch(ch).modify(|_, w| w.out_rst_ch().set_bit());
    dma.out_conf0_ch(ch).modify(|_, w| w.out_rst_ch().clear_bit());
    dma.out_conf0_ch(ch).modify(|_, w| {
        w.out_cmd_disable_ch().clear_bit();
        w.out_check_owner_ch().clear_bit();
        w.out_auto_wrback_ch().clear_bit();
        w.outdscr_burst_en_ch().set_bit();
        w.out_dscr_port_en_ch().clear_bit();
        // SAFETY: encodings of these fields.
        unsafe {
            w.out_mem_burst_length_ch().bits(BURST_64);
            w.out_macro_block_size_ch().bits(MACRO_BLOCK_NONE)
        }
    });
}

fn clear_rx_interrupt(dma: &esp32s31::dma2d::RegisterBlock) {
    dma.in_int_clr_ch(RX_CH).write(|w| {
        w.in_done_ch_int_clr().set_bit();
        w.in_suc_eof_ch_int_clr().set_bit();
        w.in_err_eof_ch_int_clr().set_bit();
        w.in_dscr_err_ch_int_clr().set_bit()
    });
}

fn ppa() -> &'static esp32s31::ppa::RegisterBlock {
    // SAFETY: the PPA's registers, which only this module touches.
    unsafe { &*esp32s31::PPA::PTR }
}

fn dma() -> &'static esp32s31::dma2d::RegisterBlock {
    // SAFETY: the 2D-DMA's registers, which only this module touches.
    unsafe { &*esp32s31::DMA2D::PTR }
}

/// A pointer as the DMA's registers take it.
fn address<T>(p: *const T) -> u32 {
    u32::from_le_bytes(p.addr().to_le_bytes())
}

/// Clock both blocks, reset them, and power the pixel memory, which a reset
/// leaves shut down.
fn power_up() {
    // SAFETY: the clock, reset and memory-power registers of the PPA and the 2D-DMA only.
    let (clkrst, hp) = unsafe { (&*esp32s31::HP_SYS_CLKRST::PTR, &*esp32s31::HP_SYS::PTR) };
    clkrst.dma2d_ctrl0().modify(|_, w| w.sys_clk_en().set_bit());
    clkrst.dma2d_ctrl0().modify(|_, w| w.rst_en().set_bit());
    clkrst.dma2d_ctrl0().modify(|_, w| w.rst_en().clear_bit());
    clkrst.dma2d_ctrl0().modify(|_, w| w.force_norst().set_bit());
    clkrst.ppa_ctrl0().modify(|_, w| w.sys_clk_en().set_bit());
    clkrst.ppa_ctrl0().modify(|_, w| w.rst_en().set_bit());
    clkrst.ppa_ctrl0().modify(|_, w| w.rst_en().clear_bit());
    clkrst.ppa_ctrl0().modify(|_, w| w.force_norst().set_bit());
    // SAFETY: 3 is a mode of both fields.
    unsafe {
        hp.ppa_mem_lp_ctrl().modify(|_, w| {
            w.ppa_sprf_mem_force_ctrl().set_bit();
            w.ppa_sprf_mem_lp_en().clear_bit();
            w.ppa_sprf_mem_lp_mode().bits(3)
        });
        hp.dma2d_mem_lp_ctrl().modify(|_, w| {
            w._2ddma_mem_force_ctrl().set_bit();
            w._2ddma_mem_lp_en().clear_bit();
            w._2ddma_mem_lp_mode().bits(3)
        });
    }
    ppa().reg_conf().write(|w| w.clk_en().set_bit());
}

/// Reset the 2D-DMA's bus side and open its windows on DRAM and PSRAM.
fn init_dma() {
    let dma = dma();
    dma.rst_conf().modify(|_, w| w.axim_rd_rst().set_bit().axim_wr_rst().set_bit());
    dma.rst_conf().modify(|_, w| {
        w.axim_rd_rst().clear_bit();
        w.axim_wr_rst().clear_bit();
        w.clk_en().set_bit()
    });
    // SAFETY: the chip's DRAM and PSRAM address ranges.
    unsafe {
        dma.intr_mem_start_addr().write(|w| w.access_intr_mem_start_addr().bits(DRAM.0));
        dma.intr_mem_end_addr().write(|w| w.access_intr_mem_end_addr().bits(DRAM.1));
        dma.extr_mem_start_addr().write(|w| w.access_extr_mem_start_addr().bits(PSRAM.0));
        dma.extr_mem_end_addr().write(|w| w.access_extr_mem_end_addr().bits(PSRAM.1));
    }
    dma.in_arb_config().reset();
    dma.out_arb_config().reset();
}

fn enable_interrupt() {
    dma().in_int_ena_ch(RX_CH).write(|w| {
        w.in_suc_eof_ch_int_ena().set_bit();
        w.in_err_eof_ch_int_ena().set_bit();
        w.in_dscr_err_ch_int_ena().set_bit()
    });
    bind_handler(RX_IRQ, InterruptHandler::new(rx_irq, Priority::Priority1));
    esp_hal::interrupt::enable(RX_IRQ, Priority::Priority1);
}

/// The queue: its counters and its slots, whose descriptors the DMA reads.
struct Queue {
    ring: Ring,
    slots: [Slot; QUEUE_DEPTH],
}

impl Queue {
    fn start(&self, slot: Option<usize>) {
        if let Some(slot) = slot {
            self.slots[slot].start();
        }
    }
}

/// Under a critical section, shared with the interrupt: an EOF between finding
/// the engine busy and queueing an op would leave that op unstarted for good.
static QUEUE: Mutex<RefCell<Queue>> =
    Mutex::new(RefCell::new(Queue { ring: Ring::new(), slots: [Slot::EMPTY; QUEUE_DEPTH] }));

/// Given by the interrupt once the queue has drained.
static DRAINED: AtomicPtr<()> = AtomicPtr::new(core::ptr::null_mut());

/// Transfers the 2D-DMA ended with an error.
static ERRORS: AtomicU32 = AtomicU32::new(0);

fn with_queue<R>(f: impl FnOnce(&mut Queue) -> R) -> R {
    critical_section::with(|cs| f(&mut QUEUE.borrow_ref_mut(cs)))
}

extern "C" fn rx_irq() {
    let drained = with_queue(|q| {
        // Read and cleared with the queue held, so an abort on the other core
        // cannot leave an EOF behind that retires the op after it.
        if dma().in_int_raw_ch(RX_CH).read().bits() & RX_ERRORS != 0 {
            ERRORS.fetch_add(1, Ordering::Relaxed);
        }
        clear_rx_interrupt(dma());
        let next = q.ring.retire();
        q.start(next);
        q.ring.is_idle()
    });
    if drained {
        with_drained(|s| s.try_give_from_isr(None));
    }
}

fn with_drained<R>(f: impl FnOnce(&SemaphoreHandle) -> R) -> Option<R> {
    let ptr: SemaphorePtr = NonNull::new(DRAINED.load(Ordering::Acquire))?;
    // SAFETY: `Ppa::take` leaked this semaphore.
    Some(f(unsafe { SemaphoreHandle::ref_from_ptr(&ptr) }))
}

/// Ops the engine has finished or given up since boot, wrapping.
#[must_use]
pub fn completed() -> u32 {
    with_queue(|q| q.ring.retired())
}

/// Transfers that ended with a 2D-DMA error since boot.
#[must_use]
pub fn errors() -> u32 {
    ERRORS.load(Ordering::Relaxed)
}

/// Give up what is queued, the running op included, and leave the engine idle.
fn abort() {
    with_queue(|q| {
        reset_rx(dma());
        reset_blend(ppa());
        clear_rx_interrupt(dma());
        q.ring.abort();
    });
}

/// The engine stopped retiring ops, and what was queued has been given up.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Stalled;

/// The engine and its queue. There is one: [`Ppa::take`].
pub struct Ppa {
    _taken: (),
}

impl Ppa {
    /// Power the engine up and bind its interrupt to this core. `None` the
    /// second time. Needs the scheduler running and a heap, for the semaphore
    /// [`Ppa::wait`] parks on.
    #[must_use]
    pub fn take() -> Option<Self> {
        static TAKEN: AtomicBool = AtomicBool::new(false);
        if TAKEN.swap(true, Ordering::AcqRel) {
            return None;
        }
        let drained = SemaphoreHandle::new(SemaphoreKind::Counting { max: 1, initial: 0 }).leak();
        DRAINED.store(drained.as_ptr(), Ordering::Release);
        power_up();
        init_dma();
        enable_interrupt();
        Some(Self { _taken: () })
    }

    /// Queue one op, and start the engine if it was idle. Never waits.
    ///
    /// # Errors
    /// [`SubmitError::Full`], or [`SubmitError::Invalid`] if the engine cannot run it.
    pub fn submit(&self, op: Op) -> Result<Fence, SubmitError> {
        self.submit_batch(&[op])
    }

    /// Queue all of `ops` or none, and return the last one's fence.
    ///
    /// # Errors
    /// [`SubmitError::Full`], always so for more than [`QUEUE_DEPTH`] ops, or
    /// [`SubmitError::Invalid`] if there is no op or the engine cannot run one.
    pub fn submit_batch(&self, ops: &[Op]) -> Result<Fence, SubmitError> {
        if !ops.iter().all(Op::is_valid) {
            return Err(SubmitError::Invalid);
        }
        let last = ops.len().checked_sub(1).ok_or(SubmitError::Invalid)?;
        with_queue(|q| {
            q.ring.free_slot(last).ok_or(SubmitError::Full)?;
            let mut queued = Err(SubmitError::Invalid);
            for op in ops {
                let slot = q.ring.free_slot(0).ok_or(SubmitError::Full)?;
                q.slots[slot] = Slot::new(*op);
                let (fence, start) = q.ring.submit();
                q.start(start);
                queued = Ok(fence);
            }
            queued
        })
    }

    /// Whether the op behind `fence` has passed.
    #[must_use]
    pub fn is_complete(&self, fence: Fence) -> bool {
        with_queue(|q| q.ring.is_complete(fence))
    }

    /// Park the calling thread until the op behind `fence` has passed. One
    /// thread at a time: the wake-up is a single token.
    ///
    /// # Errors
    /// [`Stalled`] if the engine stopped: logged with its registers, and
    /// everything queued is given up, so the next op finds it idle.
    pub fn wait(&self, fence: Fence) -> Result<(), Stalled> {
        while !self.is_complete(fence) {
            let before = completed();
            let woken = with_drained(|s| s.take(Some(STALL_US))).unwrap_or(false);
            if !woken && completed() == before && !self.is_complete(fence) {
                log::error!("ppa: stalled, {:x?}", self.diag());
                abort();
                return Err(Stalled);
            }
        }
        Ok(())
    }

    /// Park the calling thread until the queue is empty.
    ///
    /// # Errors
    /// [`Stalled`], as [`Ppa::wait`].
    pub fn wait_idle(&self) -> Result<(), Stalled> {
        match with_queue(|q| q.ring.last()) {
            Some(fence) => self.wait(fence),
            None => Ok(()),
        }
    }

    /// The registers that say where an op stands.
    #[must_use]
    pub fn diag(&self) -> Diag {
        let (ppa, dma) = (ppa(), dma());
        Diag {
            int_raw: ppa.int_raw().read().bits(),
            blend_status: ppa.blend_st().read().bits(),
            blend_mode: ppa.blend_trans_mode().read().bits(),
            blend_size: ppa.blend_tx_size().read().bits(),
            bg_state: dma.out_state_ch(TX_BG_CH).read().bits(),
            fg_state: dma.out_state_ch(TX_FG_CH).read().bits(),
            rx_state: dma.in_state_ch(RX_CH).read().bits(),
            rx_int_raw: dma.in_int_raw_ch(RX_CH).read().bits(),
            rx_link: dma.in_link_conf_ch(RX_CH).read().bits(),
            rx_descriptor: dma.in_dscr_ch(RX_CH).read().bits(),
        }
    }
}

/// The blend engine's and the 2D-DMA's registers, as [`Ppa::diag`] read them.
#[derive(Clone, Copy, Debug)]
pub struct Diag {
    pub int_raw: u32,
    pub blend_status: u32,
    /// Read back: did the mode and `blend_en` latch?
    pub blend_mode: u32,
    pub blend_size: u32,
    pub bg_state: u32,
    pub fg_state: u32,
    pub rx_state: u32,
    pub rx_int_raw: u32,
    pub rx_link: u32,
    /// The descriptor the result channel works on.
    pub rx_descriptor: u32,
}

/// Write back the CPU's copy of `bytes` from `at`, before the engine reads them
/// or writes over them. Memory that is not cached is left alone.
///
/// # Safety
/// The range is mapped memory.
pub unsafe fn writeback(at: NonNull<u8>, bytes: usize) {
    // SAFETY: the caller's range. `Cell`, as the CPU or the engine may write it.
    unsafe { DmaAlignedRef::new_unchecked(cells(at, bytes)) }.writeback();
}

/// Drop the CPU's copy of `bytes` from `at`, before reading what the engine wrote.
///
/// # Safety
/// The range is mapped memory made of whole 64-byte cache lines, and what the
/// CPU wrote to it since the last write-back may be lost.
pub unsafe fn invalidate(at: NonNull<u8>, bytes: usize) {
    // SAFETY: as in `writeback`.
    unsafe { DmaAlignedRef::new_unchecked(cells(at, bytes)) }.invalidate();
}

/// # Safety
/// The range is mapped memory.
unsafe fn cells<'a>(at: NonNull<u8>, bytes: usize) -> &'a [Cell<u8>] {
    // SAFETY: the caller's range, and `Cell<u8>` is a `u8` in memory.
    unsafe { core::slice::from_raw_parts(at.as_ptr().cast(), bytes) }
}
