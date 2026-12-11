// SPDX-License-Identifier: MIT OR Apache-2.0
//! `esp32-platform` on a chip: it names itself at boot, ticks once a second, and
//! takes three console bytes. The harness's on-target tests run against it.
//!
//! | Byte | Answer |
//! |---|---|
//! | `v` | the identity line again |
//! | `p` | a panic, reported behind the panic marker |
//! | `R` | a software reset |
#![no_std]
#![no_main]

use esp_hal::time::{Duration, Instant};
use esp_println::println;
use esp32_platform::{crash::markers::PANIC, identity};

mod console;

esp32_platform::app_desc!("platform-fw");

/// The line the application prints after its identity: the harness's `--banner`.
const BANNER: &str = if cfg!(feature = "alt") { "esp32-platform firmware (alt)" } else { "esp32-platform firmware" };

#[panic_handler]
fn panic(info: &core::panic::PanicInfo) -> ! {
    println!("{PANIC} {info}");
    loop {}
}

#[esp_hal::main]
fn main() -> ! {
    let peripherals = esp_hal::init(esp_hal::Config::default());
    // Before the first line: setting UART0 up garbles what is still leaving its FIFO.
    let mut console = console::Console::new(peripherals);
    println!("{}", identity::line());
    println!("{BANNER}");

    let mut ticks = 0u32;
    let mut next = Instant::now() + Duration::from_secs(1);
    loop {
        match console.byte() {
            Some(b'v') => println!("{}", identity::line()),
            Some(b'p') => panic!("asked to on the console"),
            Some(b'R') => esp_hal::system::software_reset(),
            _ => {}
        }
        if Instant::now() >= next {
            ticks += 1;
            next += Duration::from_secs(1);
            println!("tick {ticks}");
        }
    }
}
