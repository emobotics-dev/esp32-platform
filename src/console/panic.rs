// SPDX-License-Identifier: MIT OR Apache-2.0
//! A panic: printed whole through the console, a breadcrumb left for the next
//! boot, then the chip reset by its RTC watchdog.

use core::{
    fmt::{self, Write as _},
    sync::atomic::{AtomicBool, Ordering},
};

use esp_hal::system::Cpu;
use portable_atomic::AtomicU32;

use super::{
    context::Claimed,
    crumb::{self, Crumb},
    queue::with_ring,
    transport::{port, wait_sent, write_by_register, write_port_by_register},
};
use crate::crash::markers::PANIC;

/// The breadcrumb, laid out by [`crumb`]. Persistent RTC-fast RAM is left alone
/// by the reset that ends a panic, so the next boot finds it. `portable_atomic`'s,
/// the words esp-hal lets persist.
#[esp_hal::ram(unstable(rtc_fast, persistent))]
static CRUMB: [AtomicU32; crumb::WORDS] = [const { AtomicU32::new(0) }; crumb::WORDS];

fn load_crumb() -> [u32; crumb::WORDS] {
    core::array::from_fn(|i| CRUMB[i].load(Ordering::Relaxed))
}

fn store_crumb(words: &[u32; crumb::WORDS]) {
    for (cell, &word) in CRUMB.iter().zip(words) {
        cell.store(word, Ordering::Relaxed);
    }
}

/// How long the panic print may take before the watchdog resets the chip.
const RESET_AFTER: esp_hal::time::Duration = esp_hal::time::Duration::from_secs(1);

/// The chunk the panic drains the ring through, never on the panicking stack.
static CHUNK: Claimed<[u8; 64]> = Claimed::new([0; 64]);
/// The crumb as it is encoded, off the panicking stack too.
static WORDS: Claimed<[u32; crumb::WORDS]> = Claimed::new([0; crumb::WORDS]);

/// Read and clear the previous run's breadcrumb. Call once, at boot, before any
/// task runs. `None` on a boot no panic preceded.
#[must_use = "the breadcrumb is cleared: report it"]
pub fn take_panic_breadcrumb() -> Option<Crumb> {
    let mut words = load_crumb();
    let found = crumb::decode(&words);
    crumb::clear(&mut words);
    store_crumb(&words);
    found
}

/// FNV-1a, over a text written in pieces: the message's digest in the crumb.
struct Digest(u32);

impl fmt::Write for Digest {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        for b in s.bytes() {
            self.0 = (self.0 ^ u32::from(b)).wrapping_mul(0x0100_0193);
        }
        Ok(())
    }
}

/// Into the ring as formatted, so no buffer caps the message: an exception's
/// register dump runs past any line.
struct IntoRing;

impl fmt::Write for IntoRing {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        // A ring held by the code that panicked is skipped, not re-borrowed:
        // that would panic in here again.
        let _ = with_ring(|r| r.write(s.as_bytes()));
        Ok(())
    }
}

/// End the program on a panic: arm the reset, print `info` after what the
/// console holds, leave the breadcrumb, drain the console by register, and wait
/// for the reset. Under a debugger no reset comes: the chip halts for it.
///
/// For the application's `#[panic_handler]`; the `panic-handler` feature
/// provides one.
pub fn on_panic(info: &core::panic::PanicInfo<'_>) -> ! {
    const NONE: u32 = u32::MAX;
    /// The core that panicked first.
    static FIRST: AtomicU32 = AtomicU32::new(NONE);
    // First, so no interrupt's frames stack on the panic's.
    // SAFETY: never released; the program has ended.
    let _ = unsafe { esp_sync::raw::RawLock::enter(&esp_sync::raw::SingleCoreInterruptLock) };
    arm_reset();
    let this = Cpu::current() as u32;
    match FIRST.compare_exchange(NONE, this, Ordering::AcqRel, Ordering::Acquire) {
        Ok(_) => record(info),
        // Inside the first one's formatting: what it got to is still drained.
        Err(first) if first == this => {}
        // The other core reports its own, and stops this one.
        Err(_) => halt(),
    }
    drain()
}

/// The first panic's crumb, then its print, with the other core stopped. Not
/// inlined: its frame is gone before [`drain`] runs, so the two never stack.
#[inline(never)]
fn record(info: &core::panic::PanicInfo<'_>) {
    let (file, line, column) = info.location().map_or(("?", 0, 0), |l| (l.file(), l.line(), l.column()));
    let mut digest = Digest(0x811c_9dc5);
    let _ = write!(digest, "{}", info.message());
    let trap = crumb::trap_of(info.message());
    let _ = WORDS.with(|words| {
        words.fill(0);
        crumb::encode(words, file, line, column, info.message(), digest.0, trap);
        store_crumb(words);
    });
    stop_other_core();
    let _ = write!(
        IntoRing,
        "\r\n{PANIC} panicked at {}:{line}:{column}:\n{}\r\n",
        crumb::crate_path(file),
        info.message()
    );
    // An exception's location is esp-hal's handler; its PC names the code that trapped.
    if let Some(trap) = trap {
        let _ = write!(IntoRing, "{trap}\r\n");
    }
}

/// Write out what the port has not taken by register, then wait for the reset.
/// A USB port reads at its own cursor; any other takes the drain's bytes.
#[inline(never)]
fn drain() -> ! {
    let port = port();
    let _ = write_port_by_register(port)
        || CHUNK
            .with(|chunk| {
                loop {
                    let n = with_ring(|r| r.read_and_consume(chunk)).unwrap_or(0);
                    if n == 0 {
                        break;
                    }
                    write_by_register(port, chunk.get(..n).unwrap_or(&[]));
                }
            })
            .is_some();
    wait_sent(port);
    halt()
}

/// The handler the `panic-handler` feature provides.
#[cfg(feature = "panic-handler")]
#[panic_handler]
fn panic(info: &core::panic::PanicInfo<'_>) -> ! {
    on_panic(info)
}

/// Arm the RTC watchdog for [`RESET_AFTER`], unless a debugger is attached.
///
/// The reset takes no lock: whatever panicked, or the other core, may hold it.
/// `software_reset` takes the clock tree's and can panic or wait there.
fn arm_reset() {
    static ARMED: AtomicBool = AtomicBool::new(false);
    // Once: a panic raised in here comes back through `on_panic`.
    if esp_hal::debugger::debugger_connected() || ARMED.swap(true, Ordering::Relaxed) {
        return;
    }
    // SAFETY: the application that owned the watchdog has ended in this panic.
    let timer = unsafe { esp_hal::peripherals::RTC_TIMER::steal() };
    let mut rwdt = esp_hal::rtc_cntl::Rtc::new(timer).rwdt;
    // Fed first: the application may have armed it, its count past ours.
    rwdt.feed();
    rwdt.set_timeout(esp_hal::rtc_cntl::RwdtStage::Stage0, RESET_AFTER);
    rwdt.enable();
}

/// Stop the other core, so the port has one writer and nothing feeds the
/// watchdog. Under the ring's lock, which it would keep if stopped holding it.
fn stop_other_core() {
    let other = match Cpu::current() {
        Cpu::ProCpu => Cpu::AppCpu,
        Cpu::AppCpu => Cpu::ProCpu,
    };
    // SAFETY: the program has ended, nothing runs on the other core again.
    let park = || unsafe {
        esp_hal::system::CpuControl::new(esp_hal::peripherals::CPU_CTRL::steal()).park_core(other);
    };
    // `None`: this core panicked inside the ring, so it has the lock.
    if with_ring(|_| park()).is_none() {
        park();
    }
}

/// Wait for the reset.
fn halt() -> ! {
    loop {
        core::sync::atomic::compiler_fence(Ordering::SeqCst);
    }
}
