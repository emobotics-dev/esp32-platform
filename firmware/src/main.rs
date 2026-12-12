// SPDX-License-Identifier: MIT OR Apache-2.0
//! `esp32-platform` on a chip: it names itself at boot, ticks once a second, and
//! takes five console bytes, all through the platform's console. The harness's
//! on-target tests run against it. The ESP32-S3 image is a CoreS3's, power path included.
//!
//! | Byte | Answer |
//! |---|---|
//! | `v` | the identity line again |
//! | `m` | the health report: latency, heap, thread stacks, main stack |
//! | `p` | a panic, reported behind the panic marker |
//! | `f` | more lines than the console's ring holds, logged without yielding: a marked loss |
//! | `R` | a software reset |
#![no_std]
#![no_main]
#![feature(impl_trait_in_assoc_type)]

use embassy_executor::Spawner;
use embassy_futures::select::{Either, select};
use embassy_time::{Duration, Instant, Timer};
use esp_hal::timer::timg::TimerGroup;
use esp32_platform::{
    console::{self, markers::PREV_PANIC},
    identity,
    monitor::SystemMonitor,
};

mod port;

esp32_platform::app_desc!("platform-fw");

/// The line the application prints after its identity: the harness's `--banner`.
const BANNER: &str = if cfg!(feature = "alt") { "esp32-platform firmware (alt)" } else { "esp32-platform firmware" };

/// Lines `flood` logs: with no yield the drain cannot run, so past the ring's
/// 4 KiB the console must shed, and mark it.
const FLOOD_LINES: u32 = 200;

fn flood() {
    for i in 0..FLOOD_LINES {
        log::info!("flood {i:03} padding padding padding padding padding");
    }
}

/// What the console logs: everything, the monitor's report being `debug`.
const LOG: &str = "debug";

/// The global heap: the monitor reports it, and esp-rtos keeps its task stacks there.
const HEAP_BYTES: usize = 48 * 1024;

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
    esp_alloc::heap_allocator!(size: HEAP_BYTES);
    esp_rtos::start(TimerGroup::new(p.TIMG0).timer0);
    let crumb = console::take_panic_breadcrumb();
    // Before the first line: setting UART0 up garbles what is still leaving its FIFO.
    let rx = console::install(spawner, port::transport!(p), LOG).expect("the console's port comes up once");
    let mut console = port::Console::new(rx);
    // At the PMIC's power-on 3.3 V, an idle CoreS3 has cut itself off. After the console,
    // so the DCDC1 readback reaches the capture.
    #[cfg(feature = "esp32s3")]
    m5stack_core::board::cores3::configure_power_path(p.I2C0, p.GPIO12, p.GPIO11);
    identity::log();
    log::info!("{BANNER}");
    if let Some(crumb) = crumb {
        log::warn!("{PREV_PANIC} {crumb}");
    }
    spawner.spawn(latency_probe().expect("one latency probe"));
    drop(esp_rtos::thread::ThreadSpawner::new(RESIDENT_STACK).with_name("resident").spawn(resident));

    let mut ticks = 0u32;
    let mut next = Instant::now() + Duration::from_secs(1);
    loop {
        match select(console.byte(), Timer::at(next)).await {
            Either::First(Some(b'v')) => identity::log(),
            Either::First(Some(b'm')) => Health.report(),
            Either::First(Some(b'p')) => panic!("asked to on the console"),
            Either::First(Some(b'f')) => flood(),
            Either::First(Some(b'R')) => esp_hal::system::software_reset(),
            Either::First(_) => {}
            Either::Second(()) => {
                ticks += 1;
                next += Duration::from_secs(1);
                log::info!("tick {ticks}");
            }
        }
    }
}
