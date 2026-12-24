// SPDX-License-Identifier: MIT OR Apache-2.0
//! An SK6812 (or WS2812) RGB LED strip on one RMT channel.
//!
//! A frame is one pulse code per bit, 96 bytes an LED. The caller keeps it: in
//! flash for colours known at build time ([`uniform_frame`]), or in a buffer
//! that [`paint`] fills.

/// An LED's colour.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Rgb {
    pub r: u8,
    pub g: u8,
    pub b: u8,
}

const BITS_PER_LED: usize = 24;

impl Rgb {
    pub const OFF: Self = Self::new(0, 0, 0);

    #[must_use]
    pub const fn new(r: u8, g: u8, b: u8) -> Self {
        Self { r, g, b }
    }

    /// Bit `n` as the strip takes them: green, red, blue, each from its top bit.
    const fn wire_bit(self, n: usize) -> bool {
        let grb = u32::from_be_bytes([0, self.g, self.r, self.b]);
        n < BITS_PER_LED && grb & (0x80_0000 >> n) != 0
    }
}

/// The pulse codes of a frame for `leds` LEDs: their bits, the latch, the end marker.
#[must_use]
pub const fn codes_for(leds: usize) -> usize {
    leds.saturating_mul(BITS_PER_LED).saturating_add(2)
}

#[cfg(target_os = "none")]
pub use strip::{Error, Sk6812, paint, uniform_frame};

#[cfg(target_os = "none")]
mod strip {
    use esp_hal::{
        Async,
        gpio::{Level, interconnect::PeripheralOutput},
        rmt::{Channel, ConfigError, Error as RmtError, PulseCode, Tx, TxChannelConfig, TxChannelCreator},
    };

    use super::{BITS_PER_LED, Rgb, codes_for};

    // In ticks of 12.5 ns, [`crate::rmt::CLOCK`] undivided.
    const ZERO: PulseCode = PulseCode::new(Level::High, 24, Level::Low, 72);
    const ONE: PulseCode = PulseCode::new(Level::High, 48, Level::Low, 48);
    /// 100 µs low: the strip shows what it took.
    const LATCH: PulseCode = PulseCode::new(Level::Low, 4000, Level::Low, 4000);

    const fn code(bit: bool) -> PulseCode {
        if bit { ONE } else { ZERO }
    }

    /// Why a strip was not driven.
    #[derive(Debug)]
    pub enum Error {
        Config(ConfigError),
        Transmit(RmtError),
    }

    /// A frame of `leds` LEDs in one colour, made at compile time for a `static`.
    ///
    /// # Panics
    /// If `CODES` is less than [`codes_for`]`(leds)`: at build time, in a `static`.
    #[must_use]
    pub const fn uniform_frame<const CODES: usize>(color: Rgb, leds: usize) -> [PulseCode; CODES] {
        assert!(CODES >= codes_for(leds), "the frame is too small for that many LEDs");
        let mut frame = [PulseCode::end_marker(); CODES];
        let latch = leds.saturating_mul(BITS_PER_LED);
        let mut i = 0usize;
        while i < latch {
            frame[i] = code(color.wire_bit(i % BITS_PER_LED));
            i = i.saturating_add(1);
        }
        frame[latch] = LATCH;
        frame
    }

    /// Write `colors`, the LED nearest the chip first, into `buffer`, and return
    /// the frame. `None` if the buffer is shorter than [`codes_for`] them.
    pub fn paint<'b>(buffer: &'b mut [PulseCode], colors: &[Rgb]) -> Option<&'b [PulseCode]> {
        let frame = buffer.get_mut(..codes_for(colors.len()))?;
        let bits = colors.iter().flat_map(|c| (0..BITS_PER_LED).map(|n| code(c.wire_bit(n))));
        for (slot, code) in frame.iter_mut().zip(bits.chain([LATCH, PulseCode::end_marker()])) {
            *slot = code;
        }
        Some(frame)
    }

    /// A strip on an RMT channel.
    pub struct Sk6812<'a> {
        channel: Channel<'a, Async, Tx>,
    }

    impl<'a> Sk6812<'a> {
        /// Drive `pin` through `tx`, which claims `blocks` of channel RAM from its own
        /// upwards. Give it all the board can spare: a frame longer than that is
        /// refilled by an interrupt, and a late one shows as wrong colours.
        ///
        /// # Errors
        /// If the channel refuses, as when the blocks reach one in use.
        pub fn new(
            tx: impl TxChannelCreator<'a, Async>,
            pin: impl PeripheralOutput<'a>,
            blocks: u8,
        ) -> Result<Self, Error> {
            let config = TxChannelConfig::default()
                .with_clk_divider(1)
                .with_idle_output(true)
                .with_idle_output_level(Level::Low)
                .with_memsize(blocks);
            let channel = tx.configure_tx(&config).map_err(Error::Config)?.with_pin(pin);
            Ok(Self { channel })
        }

        /// Show a frame of [`uniform_frame`] or [`paint`].
        ///
        /// # Errors
        /// If the channel fails. A missing strip is no error: nothing answers.
        pub async fn show(&mut self, frame: &[PulseCode]) -> Result<(), Error> {
            self.channel.transmit(frame).await.map(drop).map_err(Error::Transmit)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{BITS_PER_LED, Rgb, codes_for};

    #[test]
    fn bits_go_out_green_red_blue_top_bit_first() {
        let wire = |c: Rgb| (0..BITS_PER_LED).fold(0u32, |bits, n| bits << 1 | u32::from(c.wire_bit(n)));
        assert_eq!(wire(Rgb::new(0x12, 0x34, 0x56)), 0x0034_1256);
        assert_eq!(wire(Rgb::OFF), 0);
    }

    #[test]
    fn a_frame_holds_every_bit_the_latch_and_the_end() {
        assert_eq!(codes_for(10), 242);
    }
}
