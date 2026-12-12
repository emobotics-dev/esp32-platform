// SPDX-License-Identifier: MIT OR Apache-2.0
//! `esp32-platform` on a chip: it names itself at boot, ticks once a second, and
//! takes four console bytes. The harness's on-target tests run against it.
//!
//! | Byte | Answer |
//! |---|---|
//! | `v` | the identity line again |
//! | `m` | the health report: latency, heap, thread stacks, main stack |
//! | `p` | a panic, reported behind the panic marker |
//! | `R` | a software reset |
#![no_std]
#![no_main]
#![feature(impl_trait_in_assoc_type)]

use embassy_executor::Spawner;
use embassy_futures::select::{Either, select};
use embassy_time::{Duration, Instant, Timer};
use esp_hal::timer::timg::TimerGroup;
use esp_println::println;
use esp32_platform::{crash::markers::PANIC, identity, monitor::SystemMonitor};

mod console;

esp32_platform::app_desc!("platform-fw");

/// The line the application prints after its identity: the harness's `--banner`.
const BANNER: &str = if cfg!(feature = "alt") { "esp32-platform firmware (alt)" } else { "esp32-platform firmware" };

/// The global heap: the monitor reports it, and esp-rtos keeps its task stacks there.
const HEAP_BYTES: usize = 48 * 1024;

#[panic_handler]
fn panic(info: &core::panic::PanicInfo) -> ! {
    println!("{PANIC} {info}");
    loop {}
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
    esp_alloc::heap_allocator!(size: HEAP_BYTES);
    esp_rtos::start(TimerGroup::new(p.TIMG0).timer0);
    esp_println::logger::init_logger(log::LevelFilter::Debug);
    // Before the first line: setting UART0 up garbles what is still leaving its FIFO.
    let mut console = console::open!(p);
    println!("{}", identity::line());
    println!("{BANNER}");
    spawner.spawn(latency_probe().expect("one latency probe"));
    drop(esp_rtos::thread::ThreadSpawner::new(RESIDENT_STACK).with_name("resident").spawn(resident));

    let mut ticks = 0u32;
    let mut next = Instant::now() + Duration::from_secs(1);
    loop {
        match select(console.byte(), Timer::at(next)).await {
            Either::First(Some(b'v')) => println!("{}", identity::line()),
            Either::First(Some(b'm')) => Health.report(),
            Either::First(Some(b'p')) => panic!("asked to on the console"),
            Either::First(Some(b'R')) => esp_hal::system::software_reset(),
            Either::First(_) => {}
            Either::Second(()) => {
                ticks += 1;
                next += Duration::from_secs(1);
                println!("tick {ticks}");
            }
        }
    }
}
