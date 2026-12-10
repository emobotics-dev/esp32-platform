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
use esp32_platform::{console::markers::IDENTITY, crash::markers::PANIC};

mod console;

esp_bootloader_esp_idf::esp_app_desc!();

/// The line the application prints after its identity: the harness's `--banner`.
const BANNER: &str = if cfg!(feature = "alt") { "esp32-platform firmware (alt)" } else { "esp32-platform firmware" };

/// How many hex digits of the image hash the identity line carries.
const HASH_BYTES: usize = 6;

/// The descriptor as the image writer patched it. Read through its symbol, so
/// the hash is the flashed one and not the zeros the compiler saw.
fn descriptor() -> &'static esp_bootloader_esp_idf::EspAppDesc {
    unsafe extern "C" {
        #[link_name = "esp_app_desc"]
        static DESCRIPTOR: esp_bootloader_esp_idf::EspAppDesc;
    }
    // SAFETY: `esp_app_desc!` defines the symbol, immutable for the program's life.
    unsafe { &DESCRIPTOR }
}

fn say_identity() {
    let d = descriptor();
    esp_println::print!("{IDENTITY} {} version={} app_elf_sha256=", d.project_name(), d.version());
    d.app_elf_sha256()[..HASH_BYTES].iter().for_each(|b| esp_println::print!("{b:02x}"));
    println!();
}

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
    say_identity();
    println!("{BANNER}");

    let mut ticks = 0u32;
    let mut next = Instant::now() + Duration::from_secs(1);
    loop {
        match console.byte() {
            Some(b'v') => say_identity(),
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
