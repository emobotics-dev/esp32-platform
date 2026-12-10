// SPDX-License-Identifier: MIT OR Apache-2.0
//! The console's receive side, on the port each chip's ROM prints to.

use esp_hal::peripherals::Peripherals;

/// The ESP32-S3's own USB-Serial-JTAG.
#[cfg(feature = "esp32s3")]
pub struct Console(esp_hal::usb::usb_serial_jtag::UsbSerialJtag<'static, esp_hal::Blocking>);

#[cfg(feature = "esp32s3")]
impl Console {
    pub fn new(p: Peripherals) -> Self {
        Self(esp_hal::usb::usb_serial_jtag::UsbSerialJtag::new(p.USB_DEVICE))
    }

    /// The next byte a host sent, if one is waiting.
    pub fn byte(&mut self) -> Option<u8> {
        self.0.read_byte().ok()
    }
}

/// UART0 on the pins the chip's ROM prints to: no board is named.
#[cfg(not(feature = "esp32s3"))]
pub struct Console(esp_hal::uart::Uart<'static, esp_hal::Blocking>);

#[cfg(not(feature = "esp32s3"))]
impl Console {
    pub fn new(p: Peripherals) -> Self {
        #[cfg(feature = "esp32")]
        let (tx, rx) = (p.GPIO1, p.GPIO3);
        #[cfg(feature = "esp32s31")]
        let (tx, rx) = (p.GPIO58, p.GPIO59);
        let uart = esp_hal::uart::Uart::new(p.UART0, esp_hal::uart::Config::default());
        // The default configuration is the ROM's own 115200 Bd, which UART0 reaches.
        Self(uart.expect("UART0 takes its default configuration").with_tx(tx).with_rx(rx))
    }

    /// The next byte a host sent, if one is waiting.
    pub fn byte(&mut self) -> Option<u8> {
        let mut byte = [0];
        (self.0.read_ready() && self.0.read(&mut byte) == Ok(1)).then_some(byte[0])
    }
}
