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
    queue::{DRAIN, EMPTY, HAS_DRAIN, SPACE, TAP, with_ring},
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
            let _ = with_ring(super::ring::Ring::attach_port);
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
    drain(UartOut(tx)).await;
}

#[cfg(feature = "esp32s3")]
#[embassy_executor::task]
async fn drain_usb(tx: esp_hal::usb::usb_serial_jtag::UsbSerialJtagTx<'static, Async>) {
    drain(usb::Usb::new(tx)).await;
}

/// How often a ring overrun is marked at most, under a sustained storm.
const DROP_REPORT_MS: u64 = 250;

/// Where the drain hands what it takes from the ring.
trait Out {
    /// Pass `bytes` on, after everything before them.
    async fn put(&mut self, bytes: &[u8]);
    /// The ring is empty: report that once the port has it all, then wait for [`DRAIN`].
    async fn idle(&mut self);
}

/// UART0 sends at its baud rate whoever listens, so the drain waits for it.
struct UartOut(UartTx<'static, Async>);

impl Out for UartOut {
    async fn put(&mut self, bytes: &[u8]) {
        let _ = self.0.write_all(bytes).await;
    }

    async fn idle(&mut self) {
        EMPTY.report_empty();
        DRAIN.wait().await;
    }
}

/// Write `mark` to the tap and to `out`.
async fn mark<O: Out>(out: &mut O, what: &str, bytes: u32) {
    let mut mark: String<48> = String::new();
    let _ = write!(mark, "\r\n{what} {bytes}B]\r\n");
    TAP.feed(mark.as_bytes());
    out.put(mark.as_bytes()).await;
}

/// The console's one writer: slices from the ring to the tap and `out`, the
/// losses marked.
///
/// A mark goes to `out`, not the ring, so it cannot itself be lost, and only
/// at a line start, so it never splits a line.
async fn drain<O: Out>(mut out: O) {
    // Here, not in `install`: the drain first runs once `main` awaits, after
    // the identity line that opens a boot.
    #[cfg(all(feature = "flash", any(feature = "esp32s3", feature = "esp32s31")))]
    crate::flash::report();
    let mut scratch = [0u8; 256];
    let mut dropped: u32 = 0;
    let mut shed: u32 = 0;
    let mut at_line_start = true;
    let mut last_drop_report = embassy_time::Instant::now();
    loop {
        let (n, new_dropped, new_shed) = with_ring(|r| {
            let new_shed = r.take_shed();
            let n = r.read_and_consume(&mut scratch);
            (n, r.take_dropped(), new_shed)
        })
        .unwrap_or((0, 0, 0));
        dropped = dropped.saturating_add(new_dropped);
        shed = shed.saturating_add(new_shed);
        // Rate-limited: under a storm, a mark per slice would slow the drain and
        // feed the overrun it reports. Always at once when the ring runs dry.
        if dropped > 0 && at_line_start {
            let now = embassy_time::Instant::now();
            if n == 0 || now.saturating_duration_since(last_drop_report).as_millis() >= DROP_REPORT_MS {
                mark(&mut out, markers::DROP, dropped).await;
                dropped = 0;
                last_drop_report = now;
            }
        }
        // Not rate-limited: one per shed episode, at the gap it marks.
        if shed > 0 && at_line_start {
            mark(&mut out, markers::SHED, shed).await;
            shed = 0;
        }
        let Some(last) = n.checked_sub(1) else {
            out.idle().await;
            continue;
        };
        SPACE.signal(());
        let slice = &scratch[..n];
        at_line_start = scratch[last] == b'\n';
        TAP.feed(slice);
        out.put(slice).await;
    }
}

/// The ESP32-S3's USB-Serial-JTAG: with no host its FIFO never empties, so the
/// port reads the ring at its own cursor, and the tap never waits for it.
#[cfg(feature = "esp32s3")]
mod usb {
    use embassy_futures::select::{Either, select};
    use embassy_time::{Duration, Instant, Timer};
    use esp_hal::{Async, peripherals::USB_DEVICE, usb::usb_serial_jtag::UsbSerialJtagTx};

    use super::{
        super::queue::{DRAIN, EMPTY, with_ring},
        Out, usb_serial_jtag,
    };

    /// The host took nothing for this long: it is not reading, and `flushed`
    /// stops waiting for it until it takes something again.
    const UNREAD_AFTER: Duration = Duration::from_millis(100);
    /// How often a packet in flight is looked at while the host reads, and
    /// while nobody does: esp-hal's handler owns the FIFO's interrupt.
    const POLL: Duration = Duration::from_millis(1);
    const POLL_UNREAD: Duration = Duration::from_millis(50);
    /// The most the FIFO holds: one packet.
    const PACKET: usize = 64;

    pub(super) struct Usb {
        tx: UsbSerialJtagTx<'static, Async>,
        /// The packet in the FIFO, kept until the host takes it: a bus reset,
        /// as the host enumerates the port, empties the FIFO, and it goes again.
        in_flight: heapless::Vec<u8, PACKET>,
        sent_at: Instant,
        unread: bool,
        /// A bus reset empties the FIFO when it ENDS, and the first SOF after
        /// it says it has: nothing is written in between.
        awaiting_sof: bool,
    }

    impl Usb {
        pub(super) fn new(tx: UsbSerialJtagTx<'static, Async>) -> Self {
            USB_DEVICE::regs().int_clr().write(|w| w.sof().clear_bit_by_one());
            Self { tx, in_flight: heapless::Vec::new(), sent_at: Instant::now(), unread: false, awaiting_sof: true }
        }

        /// Move the port's bytes on by at most one packet, never waiting.
        fn offer(&mut self) {
            let regs = USB_DEVICE::regs();
            let raw = regs.int_raw().read();
            if raw.usb_bus_reset().bit_is_set() {
                regs.int_clr().write(|w| w.usb_bus_reset().clear_bit_by_one().sof().clear_bit_by_one());
                self.awaiting_sof = true;
                return;
            }
            if self.awaiting_sof {
                if raw.sof().bit_is_clear() {
                    return;
                }
                self.awaiting_sof = false;
                if !self.in_flight.is_empty() {
                    self.send_in_flight();
                    return;
                }
            }
            if !self.in_flight.is_empty() {
                if raw.serial_in_empty().bit_is_clear() {
                    return;
                }
                self.in_flight.clear();
                self.unread = false;
            }
            // Empty is not free: handing over a full packet, which the hardware
            // sends by itself, can queue an empty one the host has yet to take.
            if regs.ep1_conf().read().serial_in_ep_data_free().bit_is_clear() {
                return;
            }
            let in_flight = &mut self.in_flight;
            let _ = with_ring(|r| {
                let pending = r.port_pending();
                let n = pending.len().min(PACKET);
                let _fits = in_flight.extend_from_slice(pending.get(..n).unwrap_or(&[]));
                r.port_consume(n);
            });
            if !self.in_flight.is_empty() {
                self.send_in_flight();
            }
        }

        /// Write the in-flight packet to the FIFO, which is empty, and hand it over.
        fn send_in_flight(&mut self) {
            USB_DEVICE::regs().int_clr().write(|w| w.serial_in_empty().clear_bit_by_one());
            for &byte in &self.in_flight {
                if self.tx.write_byte_nb(byte).is_err() {
                    break;
                }
            }
            let _ = self.tx.flush_tx_nb();
            self.sent_at = Instant::now();
        }

        fn is_empty(&self) -> bool {
            self.in_flight.is_empty() && with_ring(|r| r.port_is_empty()).unwrap_or(false)
        }
    }

    impl Out for Usb {
        /// The port reads the ring itself, marks included: the drain's slice
        /// and marks are the tap's.
        async fn put(&mut self, _bytes: &[u8]) {
            self.offer();
        }

        async fn idle(&mut self) {
            loop {
                self.offer();
                let empty = self.is_empty();
                if !empty && self.sent_at.elapsed() >= UNREAD_AFTER {
                    self.unread = true;
                }
                if empty || self.unread {
                    EMPTY.report_empty();
                }
                if empty {
                    DRAIN.wait().await;
                    return;
                }
                let poll = if self.unread { POLL_UNREAD } else { POLL };
                if let Either::First(()) = select(DRAIN.wait(), Timer::after(poll)).await {
                    return;
                }
            }
        }
    }

    /// Write out by register what the port has not taken, for a panic: the
    /// packet in the FIFO may be lost, the ring holds the rest.
    pub(in super::super) fn write_port_by_register() {
        let _ = with_ring(|r| {
            loop {
                let (n, sent) = {
                    let pending = r.port_pending();
                    (pending.len(), usb_serial_jtag::write(pending))
                };
                r.port_consume(n);
                if n == 0 || !sent {
                    return;
                }
            }
        });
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
            let _ = usb_serial_jtag::write(bytes);
        }
    }
}

/// Write out by register what a USB port has not taken, for a panic. `false`
/// for a port that reads the drain's bytes instead.
pub(super) fn write_port_by_register(port: Port) -> bool {
    #[cfg(feature = "esp32s3")]
    if port == Port::UsbSerialJtag {
        usb::write_port_by_register();
        return true;
    }
    let _ = port;
    false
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

    /// Whether the host took all of `bytes`.
    pub(super) fn write(bytes: &[u8]) -> bool {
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
                        return false;
                    }
                    core::hint::spin_loop();
                }
            }
            // SAFETY: any byte is a valid FIFO write.
            regs.ep1().write(|w| unsafe { w.rdwr_byte().bits(b) });
        }
        hand_over();
        true
    }
}
