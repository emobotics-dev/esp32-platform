// SPDX-License-Identifier: MIT OR Apache-2.0
//! The port the console writes to: UART0 on any chip, or the ESP32-S3's own
//! USB-Serial-JTAG. Which one, and UART0's pins and baud rate, is the board's.

use core::{
    fmt::Write as _,
    sync::atomic::{AtomicU8, Ordering},
};

use embassy_executor::{SpawnError, Spawner};
use embedded_io_async::{ErrorKind, ErrorType, Read, Write};
use esp_hal::{
    Async,
    gpio::AnyPin,
    peripherals::UART0,
    uart::{self, Uart, UartRx, UartTx},
};
use heapless::String;

use super::{
    logger, markers,
    queue::{DRAIN, EMPTY, HAS_DRAIN, RING, SPACE, TAP},
};

/// The board's console port, handed to [`install`].
pub enum Transport {
    /// UART0 on the board's pins: the ROM's own port.
    Uart0 { uart: UART0<'static>, tx: AnyPin<'static>, rx: AnyPin<'static>, baud: u32 },
    /// The ESP32-S3's USB-Serial-JTAG: a CDC port on the chip's own USB.
    #[cfg(feature = "esp32s3")]
    UsbSerialJtag(esp_hal::peripherals::USB_DEVICE<'static>),
}

/// What a host sends on the console's port.
pub enum Rx {
    Uart(UartRx<'static, Async>),
    #[cfg(feature = "esp32s3")]
    UsbSerialJtag(esp_hal::usb::usb_serial_jtag::UsbSerialJtagRx<'static, Async>),
}

impl ErrorType for Rx {
    type Error = ErrorKind;
}

impl Read for Rx {
    async fn read(&mut self, buf: &mut [u8]) -> Result<usize, ErrorKind> {
        use embedded_io_async::Error as _;
        match self {
            Self::Uart(rx) => Read::read(rx, buf).await.map_err(|e| e.kind()),
            #[cfg(feature = "esp32s3")]
            Self::UsbSerialJtag(rx) => Read::read(rx, buf).await.map_err(|e| match e {}),
        }
    }
}

/// Why [`install`] brought no port up.
#[derive(Debug)]
pub enum InstallError {
    /// UART0 refused the baud rate.
    Uart(uart::ConfigError),
    /// The drain is running already: `install` was called before.
    Spawn(SpawnError),
}

/// The port [`super::panic`] writes to by register, the drain being gone.
#[derive(Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub(super) enum Port {
    None = 0,
    Uart0 = 1,
    UsbSerialJtag = 2,
}

static PORT: AtomicU8 = AtomicU8::new(Port::None as u8);

pub(super) fn port() -> Port {
    match PORT.load(Ordering::Acquire) {
        1 => Port::Uart0,
        2 => Port::UsbSerialJtag,
        _ => Port::None,
    }
}

/// Make the console the `log` backend, filtered by `filter`, bring `transport`
/// up and spawn the task that drains the console to it.
///
/// Call from the core that is to run the drain: the port's interrupt is bound
/// to the core that calls this. Returns what a host sends on the port.
///
/// A build without a port calls [`super::init`] alone: lines go nowhere, and a
/// panic still leaves its breadcrumb.
///
/// # Errors
///
/// [`InstallError`] when the port could not be brought up or the drain not spawned.
pub fn install(spawner: Spawner, transport: Transport, filter: &'static str) -> Result<Rx, InstallError> {
    logger::init(filter);
    let rx = match transport {
        Transport::Uart0 { uart, tx, rx, baud } => {
            let config = uart::Config::default().with_baudrate(baud);
            let (rx, tx) =
                Uart::new(uart, config).map_err(InstallError::Uart)?.with_tx(tx).with_rx(rx).into_async().split();
            spawner.spawn(drain_uart(tx).map_err(InstallError::Spawn)?);
            PORT.store(Port::Uart0 as u8, Ordering::Release);
            Rx::Uart(rx)
        }
        #[cfg(feature = "esp32s3")]
        Transport::UsbSerialJtag(usb) => {
            let (rx, tx) = esp_hal::usb::usb_serial_jtag::UsbSerialJtag::new(usb).into_async().split();
            spawner.spawn(drain_usb(tx).map_err(InstallError::Spawn)?);
            PORT.store(Port::UsbSerialJtag as u8, Ordering::Release);
            Rx::UsbSerialJtag(rx)
        }
    };
    HAS_DRAIN.store(true, Ordering::Release);
    Ok(rx)
}

#[embassy_executor::task]
async fn drain_uart(tx: UartTx<'static, Async>) {
    drain(tx).await;
}

#[cfg(feature = "esp32s3")]
#[embassy_executor::task]
async fn drain_usb(tx: esp_hal::usb::usb_serial_jtag::UsbSerialJtagTx<'static, Async>) {
    drain(tx).await;
}

/// A write the port's reader has not taken for this long: nobody reads it.
const UNREAD_AFTER: embassy_time::Duration = embassy_time::Duration::from_millis(100);
/// While nobody reads the port, how long a write tries it again.
const UNREAD_PROBE: embassy_time::Duration = embassy_time::Duration::from_millis(1);
/// How often a ring overrun is marked at most, under a sustained storm.
const DROP_REPORT_MS: u64 = 250;

/// Write `mark` to the tap and the port.
async fn mark<W: Write>(tx: &mut W, what: &str, bytes: u32) {
    let mut mark: String<48> = String::new();
    let _ = write!(mark, "\r\n{what} {bytes}B]\r\n");
    TAP.feed(mark.as_bytes());
    let _ = tx.write_all(mark.as_bytes()).await;
}

/// The console's one writer: slices from the ring to `tx`, the losses marked.
///
/// A mark goes to the port, not the ring, so it cannot itself be lost, and only
/// at a line start, so it never splits a line. A write waits for the port at
/// most [`UNREAD_AFTER`]: a USB port nobody reads never empties, and the tap
/// must not wait for one.
async fn drain<W: Write>(mut tx: W) {
    let mut scratch = [0u8; 256];
    let mut dropped: u32 = 0;
    let mut shed: u32 = 0;
    let mut at_line_start = true;
    let mut last_drop_report = embassy_time::Instant::now();
    // Bytes the port was not read for: written to the tap, not to the port.
    let mut unread: u32 = 0;
    loop {
        let (n, new_dropped, new_shed) = RING.lock(|r| {
            let mut r = r.borrow_mut();
            let new_shed = r.take_shed();
            let n = r.read_and_consume(&mut scratch);
            (n, r.take_dropped(), new_shed)
        });
        dropped = dropped.saturating_add(new_dropped);
        shed = shed.saturating_add(new_shed);
        // Rate-limited: under a storm, a mark per slice would slow the drain and
        // feed the overrun it reports. Always at once when the ring runs dry.
        if dropped > 0 && at_line_start {
            let now = embassy_time::Instant::now();
            if n == 0 || now.saturating_duration_since(last_drop_report).as_millis() >= DROP_REPORT_MS {
                mark(&mut tx, markers::DROP, dropped).await;
                dropped = 0;
                last_drop_report = now;
            }
        }
        // Not rate-limited: one per shed episode, at the gap it marks.
        if shed > 0 && at_line_start {
            mark(&mut tx, markers::SHED, shed).await;
            shed = 0;
        }
        let Some(last) = n.checked_sub(1) else {
            EMPTY.report_empty();
            DRAIN.wait().await;
            continue;
        };
        SPACE.signal(());
        if unread > 0 && at_line_start {
            let mut mark: String<48> = String::new();
            let _ = write!(mark, "\r\n{} {unread}B]\r\n", markers::UNREAD);
            if embassy_time::with_timeout(UNREAD_PROBE, tx.write_all(mark.as_bytes())).await.is_ok() {
                unread = 0;
            }
        }
        let slice = &scratch[..n];
        at_line_start = scratch[last] == b'\n';
        TAP.feed(slice);
        let bound = if unread > 0 { UNREAD_PROBE } else { UNREAD_AFTER };
        if embassy_time::with_timeout(bound, tx.write_all(slice)).await.is_err() {
            unread = unread.saturating_add(u32::try_from(n).unwrap_or(u32::MAX));
        }
    }
}

/// Write `bytes` to the port by register, waiting for room a bounded time per
/// byte: for a panic, when the drain is gone. A dead port costs the budget,
/// not the reset.
pub(super) fn write_by_register(port: Port, bytes: &[u8]) {
    match port {
        Port::None => {}
        Port::Uart0 => uart0::write(bytes),
        Port::UsbSerialJtag => {
            #[cfg(feature = "esp32s3")]
            usb_serial_jtag::write(bytes);
        }
    }
}

/// Wait, bounded, until the port has sent all it holds: a reset cuts it short.
pub(super) fn wait_sent(port: Port) {
    if port == Port::Uart0 {
        uart0::wait_sent();
    }
}

mod uart0 {
    use esp_hal::peripherals::UART0;

    /// The transmit FIFO's depth, less some slack.
    const FIFO_ROOM: u32 = 120;
    /// Spins to wait for room for one byte: a few ms at the CPU's clock.
    const SPINS_PER_BYTE: u32 = 1_000_000;
    /// Spins to wait for the FIFO and shift register to empty.
    const SPINS_TO_IDLE: u32 = 10_000_000;

    pub(super) fn write(bytes: &[u8]) {
        let regs = UART0::regs();
        for &b in bytes {
            let mut budget = SPINS_PER_BYTE;
            while u32::from(regs.status().read().txfifo_cnt().bits()) >= FIFO_ROOM {
                budget = budget.saturating_sub(1);
                if budget == 0 {
                    return;
                }
                core::hint::spin_loop();
            }
            // SAFETY: any byte is a valid FIFO write.
            regs.fifo().write(|w| unsafe { w.rxfifo_rd_byte().bits(b) });
        }
    }

    pub(super) fn wait_sent() {
        let regs = UART0::regs();
        for _ in 0..SPINS_TO_IDLE {
            #[cfg(feature = "esp32")]
            let shifting = regs.status().read().st_utx_out().bits() != 0;
            #[cfg(not(feature = "esp32"))]
            let shifting = regs.fsm_status().read().st_utx_out().bits() != 0;
            if regs.status().read().txfifo_cnt().bits() == 0 && !shifting {
                return;
            }
            core::hint::spin_loop();
        }
    }
}

#[cfg(feature = "esp32s3")]
mod usb_serial_jtag {
    use esp_hal::peripherals::USB_DEVICE;

    /// Spins to wait for the host to take a full endpoint buffer: a live host
    /// polls it every micro-frame, well within this.
    const SPINS_PER_FILL: u32 = 5_000_000;

    pub(super) fn write(bytes: &[u8]) {
        let regs = USB_DEVICE::regs();
        let room = || regs.ep1_conf().read().serial_in_ep_data_free().bit_is_set();
        let hand_over = || regs.ep1_conf().write(|w| w.wr_done().set_bit());
        for &b in bytes {
            if !room() {
                hand_over();
                let mut budget = SPINS_PER_FILL;
                while !room() {
                    budget = budget.saturating_sub(1);
                    if budget == 0 {
                        return;
                    }
                    core::hint::spin_loop();
                }
            }
            // SAFETY: any byte is a valid FIFO write.
            regs.ep1().write(|w| unsafe { w.rdwr_byte().bits(b) });
        }
        hand_over();
    }
}
