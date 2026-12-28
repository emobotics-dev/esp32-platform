// SPDX-License-Identifier: MIT OR Apache-2.0
//! The console's port: the one each chip's ROM prints to, so no board is named.

use embedded_io_async::Read;

/// Bytes a host sent, awaited.
pub struct Console<R>(R);

impl<R: Read> Console<R> {
    pub fn new(port: R) -> Self {
        Self(port)
    }

    /// The next byte a host sent.
    pub async fn byte(&mut self) -> Option<u8> {
        let mut byte = [0];
        matches!(self.0.read(&mut byte).await, Ok(1)).then_some(byte[0])
    }
}

/// The ESP32-S3's USB-Serial-JTAG, taken out of `p`.
#[cfg(feature = "esp32s3")]
macro_rules! transport {
    ($p:ident) => {
        esp32_platform::console::Transport::UsbSerialJtag($p.USB_DEVICE)
    };
}

/// UART0 on the pins the chip's ROM prints to, at the ROM's 115200 Bd, taken out of `p`.
#[cfg(not(feature = "esp32s3"))]
macro_rules! transport {
    ($p:ident) => {{
        #[cfg(feature = "esp32")]
        let (tx, rx) = ($p.GPIO1, $p.GPIO3);
        #[cfg(feature = "esp32s31")]
        let (tx, rx) = ($p.GPIO58, $p.GPIO59);
        esp32_platform::console::Transport::Uart0 { uart: $p.UART0, tx: tx.into(), rx: rx.into(), baud: 115_200 }
    }};
}
pub(crate) use transport;
