// SPDX-License-Identifier: MIT OR Apache-2.0
//! `esp32-platform` on a chip: it names itself at boot, ticks once a second, and
//! takes the console bytes below, all through the platform's console. The harness's
//! on-target tests run against it. The ESP32-S3 image is a CoreS3's, power path included.
//!
//! At boot it raises the flash to QIO (ESP32-S3, ESP32-S31), splits PSRAM and
//! checks it, starts an executor on the second core, and arms the RTC watchdog,
//! each with a line the board pass looks for. It reports the crash record and
//! the last reset, then acknowledges, so each crash shows in one boot only.
//!
//! | Byte | Answer |
//! |---|---|
//! | `v` | the identity line again |
//! | `m` | the health report: latency, heap, thread stacks, main stack |
//! | `p` | a panic, reported behind the panic marker |
//! | `f` | more lines than the console's ring holds, logged without yielding: a marked loss |
//! | `n` | 2,000 numbered lines at the port's pace: every one arrives whole |
//! | `R` | a software reset |
//! | `g` | the second core's write to its own stack guard: the watchpoint's panic |
//! | `o` | ESP32-S3, ESP32-S31: the second core's stack overflowed: the stack pointer monitor's panic |
//! | `x` | 20,000 wakes of the second core and back: no wait between the cores that never ends |
//! | `e` | the AES-128 known answer of FIPS-197, appendix C.1 |
//! | `w` | the executor wedged with interrupts masked: the RTC watchdog's reset |
//! | `h` | a reset, then a hang in start-up before any task has run: the RTC watchdog's reset |
//! | `c` | ESP32-S31: the pixel engine's fills and blends read back, and its queue under load |
//! | `u` | ESP32-S3: USB detached for a second, so the host re-enumerates it |
#![no_std]
#![no_main]
#![feature(impl_trait_in_assoc_type)]

use embassy_executor::Spawner;
use embassy_futures::select::{Either, select};
use embassy_sync::{blocking_mutex::raw::CriticalSectionRawMutex, signal::Signal};
use embassy_time::{Duration, Instant, Timer};
use esp_hal::{
    debugger::STACK_GUARD_END,
    interrupt::Priority,
    psram::PsramConfig,
    system::{Cpu, Stack},
    timer::timg::TimerGroup,
};
use esp32_platform::{
    console::{self, markers::PREV_PANIC},
    crash, identity,
    monitor::SystemMonitor,
    stack::GUARD_RESERVE,
    watchdog,
};

#[cfg(feature = "esp32s31")]
mod compose;
#[path = "../common/port.rs"]
mod port;

esp32_platform::app_desc!("board_pass");

/// The line the application prints after its identity: the harness's `--banner`.
const BANNER: &str = if option_env!("ESP32_PLATFORM_ALT").is_some() {
    "esp32-platform firmware (alt)"
} else {
    "esp32-platform firmware"
};

/// Lines `flood` logs: with no yield the drain cannot run, so past the ring's
/// 4 KiB the console must shed, and mark it.
const FLOOD_LINES: u32 = 200;

fn flood() {
    for i in 0..FLOOD_LINES {
        log::info!("flood {i:03} padding padding padding padding padding");
    }
}

/// Lines `stream` logs, `STREAM_BURST` at a time: under the ring's 4 KiB, over
/// a USB packet's 64 bytes, so full packets follow each other.
const STREAM_LINES: u32 = 2000;
const STREAM_BURST: u32 = 16;

async fn stream() {
    for i in 0..STREAM_LINES {
        log::info!("stream {i:04} padding padding padding padding padding padding padding padding whole");
        if i % STREAM_BURST == STREAM_BURST - 1 {
            console::flushed().await;
        }
    }
    log::info!("stream: done");
}

/// What the console logs: everything, the monitor's report being `debug`.
const LOG: &str = "debug";

/// The global heap: the monitor reports it, and esp-rtos keeps its task stacks there.
const HEAP_BYTES: usize = 48 * 1024;
/// The heap region reclaimed from the ROM's stack, which the S31 keeps smaller.
const RECLAIMED_BYTES: usize = if cfg!(feature = "esp32s31") { 8 * 1024 } else { 32 * 1024 };

/// PSRAM kept private by the split, as an application's foreign allocator would.
const PSRAM_PRIVATE: usize = 64 * 1024;
/// What the PSRAM check writes and reads back, in each half.
const PSRAM_PROBE: usize = 4096;
/// What a constant placed in PSRAM is made of.
const PLACED: u8 = 0xa5;

/// The pattern byte for `i`: not a constant, so a stuck line shows.
fn pattern(i: usize) -> u8 {
    u8::try_from(i % 251).unwrap_or(0)
}

/// Split PSRAM and check both halves read back what was written.
fn psram_check(psram: esp_hal::peripherals::PSRAM<'static>) -> bool {
    let Ok(split) = esp32_platform::mem::psram_split(psram, PsramConfig::default(), PSRAM_PRIVATE) else {
        return false;
    };
    for (i, b) in split.private[..PSRAM_PROBE].iter_mut().enumerate() {
        b.write(pattern(i));
    }
    let mut global = split.heap.buffer(PSRAM_PROBE);
    for (i, b) in global.iter_mut().enumerate() {
        *b = pattern(i);
    }
    // SAFETY: every byte read was written above.
    let private_ok =
        split.private[..PSRAM_PROBE].iter().enumerate().all(|(i, b)| unsafe { b.assume_init() } == pattern(i));
    let global_ok = global.iter().enumerate().all(|(i, &b)| b == pattern(i));
    let placed = esp32_platform::psram_static!(split.heap, [u8; PSRAM_PROBE] = [PLACED; PSRAM_PROBE]);
    let placed_ok =
        placed.as_ptr_range().start >= split.private.as_ptr_range().end.cast() && placed.iter().all(|&b| b == PLACED);
    private_ok && global_ok && placed_ok && esp32_platform::mem::external_free() > 0
}

/// FIPS-197, appendix C.1: AES-128.
const AES_KEY: [u8; 16] = *b"\x00\x01\x02\x03\x04\x05\x06\x07\x08\x09\x0a\x0b\x0c\x0d\x0e\x0f";
const AES_PLAIN: [u8; 16] = *b"\x00\x11\x22\x33\x44\x55\x66\x77\x88\x99\xaa\xbb\xcc\xdd\xee\xff";
const AES_CIPHER: [u8; 16] = *b"\x69\xc4\xe0\xd8\x6a\x7b\x04\x30\xd8\xcd\xb7\x80\x70\xb4\xc5\x5a";

/// The known answer, both ways.
fn aes_check(aes: &mut esp32_platform::aes::Aes128<'_>) {
    let mut block = AES_PLAIN;
    aes.encrypt_block(&AES_KEY, &mut block);
    let encrypted = block == AES_CIPHER;
    aes.decrypt_block(&AES_KEY, &mut block);
    if encrypted && block == AES_PLAIN {
        log::info!("aes: ok");
    } else {
        log::error!("aes: wrong answer {block:02x?}");
    }
}

/// The second core's stack.
const APP_CORE_STACK: usize = 8192;
static APP_STACK: static_cell::StaticCell<OffBlockStack> = static_cell::StaticCell::new();

/// The stack 48 bytes past a 64-byte boundary: a guard watch wider than its word
/// then covers where the paint starts, and the boot panics.
#[repr(C, align(64))]
struct OffBlockStack {
    _pad: [u8; 48],
    stack: Stack<APP_CORE_STACK>,
}
const _: () = assert!(core::mem::offset_of!(OffBlockStack, stack) == 48);

/// The paint starts above what the guard's watchpoint covers.
const _: () = assert!(GUARD_RESERVE >= STACK_GUARD_END);

/// What the second core is asked to do to its own stack.
enum Abuse {
    WriteGuard,
    #[cfg(not(feature = "esp32"))]
    Overflow,
}
static ABUSE: Signal<CriticalSectionRawMutex, Abuse> = Signal::new();

/// On the second core: say so, then abuse its stack when asked to.
#[embassy_executor::task]
async fn app_core_task(stack_bottom: usize) {
    log::info!("app core: up on {:?}", Cpu::current());
    match ABUSE.wait().await {
        Abuse::WriteGuard => write_guard(stack_bottom),
        #[cfg(not(feature = "esp32"))]
        Abuse::Overflow => {
            descend(stack_bottom + esp_hal::stack_monitor::MARGIN / 2);
            log::error!("overflow: the stack pointer left its bounds, and nothing trapped");
        }
    }
}

/// One wake of the second core, and one back.
static PING: Signal<CriticalSectionRawMutex, ()> = Signal::new();
static PONG: Signal<CriticalSectionRawMutex, ()> = Signal::new();

/// On the second core: answer every wake.
#[embassy_executor::task]
async fn echo() {
    loop {
        PING.wait().await;
        PONG.signal(());
    }
}

async fn cross_core_wakes() {
    const ROUNDS: u32 = 20_000;
    let start = Instant::now();
    for _ in 0..ROUNDS {
        PING.signal(());
        PONG.wait().await;
    }
    log::info!("wakes: {ROUNDS} round trips in {} ms", start.elapsed().as_millis());
}

fn write_guard(stack_bottom: usize) {
    let above = core::ptr::with_exposed_provenance_mut::<u32>(stack_bottom + STACK_GUARD_END);
    // SAFETY: this core's own stack, far below its frames. The first write is
    // just outside the watch, the second is meant to trap.
    unsafe {
        above.write_volatile(0);
        log::info!("guard: the word above it is free");
        above.sub(1).write_volatile(0);
    }
    log::error!("guard: its word was written, and nothing trapped");
}

/// Recurse until a frame lies below `floor`, and stay there past the 255 cycles
/// after a call that the monitor may skip. A floor within its margin overruns no memory.
#[cfg(not(feature = "esp32"))]
#[inline(never)]
fn descend(floor: usize) {
    let frame = core::hint::black_box([0u8; 64]);
    if (&raw const frame).addr() > floor {
        descend(floor);
    } else {
        (0..1000).for_each(|i| _ = core::hint::black_box(i));
    }
    core::hint::black_box(&frame);
}

/// The crash record, in RTC RAM: a reset leaves it alone.
#[esp_hal::ram(unstable(rtc_fast, persistent))]
static mut CRASHES: crash::Memory = crash::EMPTY;

#[embassy_executor::task]
async fn keep_uptime() -> ! {
    crash::keep_uptime().await
}

/// How long the RTC watchdog waits unfed.
const WDT_TIMEOUT: Duration = Duration::from_secs(4);

/// Set by `h` for the next boot, which clears it: that boot hangs once.
#[esp_hal::ram(unstable(rtc_fast, persistent))]
static mut HANG_IN_START_UP: u32 = 0;

/// Hang this core with its interrupts masked.
fn hang() -> ! {
    critical_section::with(|_| {
        loop {
            core::hint::spin_loop();
        }
    })
}

/// D+ left unpulled for a second: the host sees the device leave and come
/// back under a new number, which a harness holding it must follow.
#[cfg(feature = "esp32s3")]
async fn usb_reconnect() {
    let attached = |on: bool| {
        esp_hal::peripherals::USB_DEVICE::regs()
            .conf0()
            .modify(|_, w| w.pad_pull_override().bit(!on).dp_pullup().bit(on).dp_pulldown().bit(!on))
    };
    log::info!("usb: detached for 1 s");
    Timer::after(Duration::from_millis(100)).await;
    attached(false);
    Timer::after(Duration::from_secs(1)).await;
    attached(true);
    log::info!("usb: attached");
}

/// The monitor's application half: the thread stacks the esp-rtos fork reports.
struct Health;

impl SystemMonitor for Health {
    fn thread_stacks(&self, f: &mut dyn FnMut(usize, usize, usize)) {
        esp_rtos::stack_usage(|t| f(t.base, t.used_bytes, t.size_bytes));
    }
}

/// The stack of [`resident`], taken from the heap: a thread and a heap use the report must find.
const RESIDENT_STACK: usize = 4096;
/// How deep [`resident`] runs once, so its thread's high-water is at least this.
const RESIDENT_DEPTH: usize = 1024;

/// A thread that touches [`RESIDENT_DEPTH`] bytes of its stack, then sleeps for good.
fn resident() {
    core::hint::black_box([0u8; RESIDENT_DEPTH]);
    loop {
        esp_rtos::CurrentThreadHandle::get().delay(esp_hal::time::Duration::from_secs(3600));
    }
}

#[embassy_executor::task]
async fn latency_probe() -> ! {
    esp32_platform::monitor::latency_probe().await
}

#[esp_rtos::main]
async fn main(spawner: Spawner) -> ! {
    // First, before `esp_hal::init` routes an interrupt onto the stack.
    esp32_platform::stack::paint_main_stack();
    let p = esp_hal::init(esp_hal::Config::default());
    // The console reports the mode reached.
    #[cfg(not(feature = "esp32"))]
    let _ = esp32_platform::flash::raise_to_qio();
    esp32_platform::init_heap_sized!(reclaimed: RECLAIMED_BYTES, dram: HEAP_BYTES);
    esp_rtos::start(TimerGroup::new(p.TIMG0).timer0);
    let crumb = console::take_panic_breadcrumb();
    // Before the first line: setting UART0 up garbles what is still leaving its FIFO.
    let rx = console::install(spawner, port::transport!(p), LOG).expect("the console's port comes up once");
    let mut console = port::Console::new(rx);
    watchdog::start(p.RTC_TIMER, spawner, WDT_TIMEOUT).expect("the feeding task starts once");
    // At the PMIC's power-on 3.3 V, an idle CoreS3 has cut itself off. After the console,
    // so the DCDC1 readback reaches the capture.
    #[cfg(feature = "esp32s3")]
    m5stack_core::board::cores3::configure_power_path(p.I2C0, p.GPIO12, p.GPIO11).start(spawner);
    identity::log();
    log::info!("{BANNER}");
    log::info!("reset: {:?}", esp_hal::system::reset_reason());
    let crashes = &raw mut CRASHES;
    // SAFETY: `main` runs once per boot, and nothing else names the static.
    crash::boot(unsafe { &mut *crashes }, esp_hal::system::reset_reason(), crumb.as_ref());
    crash::log_restart();
    crash::acknowledge();
    let hang_in_start_up = &raw mut HANG_IN_START_UP;
    // SAFETY: `main` runs once per boot, and nothing else names the static.
    let hang_in_start_up = unsafe { &mut *hang_in_start_up };
    if core::mem::take(hang_in_start_up) != 0 {
        hang();
    }
    esp32_platform::must_spawn!(spawner, keep_uptime());
    if psram_check(p.PSRAM) {
        log::info!("psram: ok");
    } else {
        log::error!("psram: check failed");
    }
    let app_stack = &mut APP_STACK.init(OffBlockStack { _pad: [0; 48], stack: Stack::new() }).stack;
    let app_stack_bottom = app_stack.bottom().expose_provenance();
    let _app_core = esp32_platform::app_core::run_app_core(
        p.CPU_CTRL,
        p.FROM_CPU_INTR2,
        app_stack,
        Priority::Priority1,
        move |spawner| {
            esp32_platform::must_spawn!(spawner, app_core_task(app_stack_bottom));
            esp32_platform::must_spawn!(spawner, echo());
        },
    );
    let mut aes = esp32_platform::aes::Aes128::new(p.AES);
    if let Some(crumb) = crumb {
        log::warn!("{PREV_PANIC} {crumb}");
    }
    esp32_platform::must_spawn!(spawner, latency_probe());
    drop(esp_rtos::thread::ThreadSpawner::new(RESIDENT_STACK).with_name("resident").spawn(resident));

    #[cfg(feature = "esp32s31")]
    let mut ppa = esp32_platform::ppa::Ppa::take();

    let mut ticks = 0u32;
    let mut next = Instant::now() + Duration::from_secs(1);
    loop {
        match select(console.byte(), Timer::at(next)).await {
            Either::First(Some(b'v')) => identity::log(),
            Either::First(Some(b'm')) => Health.report(),
            Either::First(Some(b'p')) => panic!("asked to on the console"),
            Either::First(Some(b'f')) => flood(),
            Either::First(Some(b'n')) => stream().await,
            Either::First(Some(b'R')) => esp_hal::system::software_reset(),
            Either::First(Some(b'g')) => ABUSE.signal(Abuse::WriteGuard),
            #[cfg(not(feature = "esp32"))]
            Either::First(Some(b'o')) => ABUSE.signal(Abuse::Overflow),
            Either::First(Some(b'x')) => cross_core_wakes().await,
            Either::First(Some(b'e')) => aes_check(&mut aes),
            #[cfg(feature = "esp32s31")]
            Either::First(Some(b'c')) => compose::check(&mut ppa).await,
            #[cfg(feature = "esp32s3")]
            Either::First(Some(b'u')) => usb_reconnect().await,
            Either::First(Some(b'w')) => hang(),
            Either::First(Some(b'h')) => {
                *hang_in_start_up = 1;
                esp_hal::system::software_reset()
            }
            Either::First(_) => {}
            Either::Second(()) => {
                ticks += 1;
                next += Duration::from_secs(1);
                log::info!("tick {ticks}");
            }
        }
    }
}
