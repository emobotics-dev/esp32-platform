// SPDX-License-Identifier: MIT OR Apache-2.0
//! The console's receive side, on the port each chip's ROM prints to.

use embedded_io_async::Read;

/// Bytes a host sent, awaited: the ESP32-S3's own USB-Serial-JTAG, UART0 on the others.
pub struct Console<R>(R);

impl<R: Read> Console<R> {
    /// The next byte a host sent.
    pub async fn byte(&mut self) -> Option<u8> {
        let mut byte = [0];
        matches!(self.0.read(&mut byte).await, Ok(1)).then_some(byte[0])
    }
}

/// The ESP32-S3's USB-Serial-JTAG, taken out of `p`.
#[cfg(feature = "esp32s3")]
macro_rules! open {
    ($p:ident) => {
        $crate::console::Console::new(esp_hal::usb::usb_serial_jtag::UsbSerialJtag::new($p.USB_DEVICE).into_async())
    };
}

/// UART0 on the pins the chip's ROM prints to, taken out of `p`: no board is named.
#[cfg(not(feature = "esp32s3"))]
macro_rules! open {
    ($p:ident) => {{
        #[cfg(feature = "esp32")]
        let (tx, rx) = ($p.GPIO1, $p.GPIO3);
        #[cfg(feature = "esp32s31")]
        let (tx, rx) = ($p.GPIO58, $p.GPIO59);
        // The default configuration is the ROM's own 115200 Bd, which UART0 reaches.
        let uart = esp_hal::uart::Uart::new($p.UART0, esp_hal::uart::Config::default())
            .expect("UART0 takes its default configuration");
        $crate::console::Console::new(uart.with_tx(tx).with_rx(rx).into_async())
    }};
}
pub(crate) use open;

impl<R> Console<R> {
    pub fn new(port: R) -> Self {
        Self(port)
    }
}
