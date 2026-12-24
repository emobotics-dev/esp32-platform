// SPDX-License-Identifier: MIT OR Apache-2.0
//! The bus: resets, time slots and the strong pull-up.

use embassy_futures::{
    join::join,
    select::{Either, select},
};
use embassy_time::{Duration, Timer};
use esp_hal::{
    Async,
    gpio::{DriveMode, DriveStrength, Flex, InputConfig, Level, OutputConfig, Pin, Pull, interconnect::InputSignal},
    rmt::{
        Channel, ConfigError, Error as RmtError, PulseCode, Rx, RxChannelConfig, RxChannelCreator, Tx, TxChannelConfig,
        TxChannelCreator,
    },
};

use super::{Address, Search, SearchEnd, is_presence};

/// [`crate::rmt::CLOCK`] divided to one tick per microsecond: pulses below are in µs.
const CLOCK_DIVIDER: u8 = 80;
/// The capture ends once the bus is idle this long: above a slot, above the reset.
const IDLE_US: u16 = 1000;
/// Pulses shorter than this many source clocks are edge noise.
const GLITCH_CLOCKS: u8 = 10;
/// A transaction that takes longer has a bus that never went idle.
const TRANSACTION_TIMEOUT: Duration = Duration::from_millis(10);

/// The low part of a slot that writes a 0, and of one that writes a 1 or reads.
const ZERO_LOW_US: u16 = 70;
const ONE_LOW_US: u16 = 3;
/// A slot held low for less than this reads as a 1.
const READ_THRESHOLD_US: u16 = 20;

/// The commands every device knows.
const MATCH_ROM: u8 = 0x55;
const SEARCH_ROM: u8 = 0xF0;

/// Why a bus operation failed.
#[derive(Debug)]
pub enum Error {
    /// The bus is held low: no pull-up, or a short.
    BusLow,
    /// The bus never went idle again.
    Timeout,
    /// A device still held the bus after the longest conversion there is.
    Unfinished,
    Receive(RmtError),
    Transmit(RmtError),
    Config(ConfigError),
}

impl From<ConfigError> for Error {
    fn from(e: ConfigError) -> Self {
        Self::Config(e)
    }
}

/// The master of a 1-Wire bus. The bus needs its external 4.7 kΩ pull-up.
pub struct OneWire<'a> {
    rx: Channel<'a, Async, Rx>,
    tx: Channel<'a, Async, Tx>,
    input: InputSignal<'a>,
}

fn tx_config() -> TxChannelConfig {
    TxChannelConfig::default().with_clk_divider(CLOCK_DIVIDER).with_carrier_modulation(false)
}

impl<'a> OneWire<'a> {
    /// # Errors
    /// If a channel refuses its configuration.
    pub fn new(
        tx: impl TxChannelCreator<'a, Async>,
        rx: impl RxChannelCreator<'a, Async>,
        pin: impl Pin + 'a,
    ) -> Result<Self, Error> {
        let rx_config = RxChannelConfig::default()
            .with_clk_divider(CLOCK_DIVIDER)
            .with_idle_threshold(IDLE_US)
            .with_filter_threshold(GLITCH_CLOCKS)
            .with_carrier_modulation(false);

        let mut pin = Flex::new(pin);
        pin.apply_input_config(&InputConfig::default().with_pull(Pull::Up));
        pin.apply_output_config(
            &OutputConfig::default().with_drive_mode(DriveMode::OpenDrain).with_drive_strength(DriveStrength::_40mA),
        );
        pin.set_input_enable(true);
        pin.set_output_enable(true);
        let (input, output) = pin.split();

        // Inverted both ways: an RMT `High` pulls the bus low, idle releases it, and a
        // captured `length1` is how long the bus was low. `with_pin` then makes the pad
        // push-pull, which the strong pull-up relies on.
        let tx = tx.configure_tx(&tx_config())?.with_pin(output.with_output_inverter(true));
        let rx = rx.configure_rx(&rx_config)?.with_pin(input.clone().with_input_inverter(true));
        Ok(Self { rx, tx, input })
    }

    /// Reset the bus. True if a device answered with its presence pulse.
    ///
    /// # Errors
    /// If the bus is stuck.
    pub async fn reset(&mut self) -> Result<bool, Error> {
        let pulses = [
            PulseCode::new(Level::Low, 60, Level::High, 600),
            PulseCode::new(Level::Low, 600, Level::Low, 0),
            PulseCode::end_marker(),
        ];
        let mut seen = [PulseCode::end_marker(); 10];
        self.transact(&pulses, &mut seen).await?;
        let [reset, presence, ..] = seen;
        Ok(reset.length1() > 0 && reset.length2() > 0 && is_presence(presence.length1()))
    }

    /// Drive the bus and capture it at the same time: in a read slot both sides pull.
    async fn transact(&mut self, pulses: &[PulseCode], seen: &mut [PulseCode]) -> Result<(), Error> {
        if self.input.level() == Level::Low {
            return Err(Error::BusLow);
        }
        let both = join(self.rx.receive(seen), self.tx.transmit(pulses));
        match select(both, Timer::after(TRANSACTION_TIMEOUT)).await {
            Either::First((received, sent)) => {
                sent.map_err(Error::Transmit)?;
                received.map(drop).map_err(Error::Receive)
            }
            Either::Second(()) => Err(Error::Timeout),
        }
    }

    /// Write `bits` and return what the bus read in the same slots.
    ///
    /// # Errors
    /// If the bus is stuck.
    pub async fn exchange_bits<const N: usize>(&mut self, bits: [bool; N]) -> Result<[bool; N], Error> {
        const { assert!(N <= 8, "the buffers hold a byte's slots") };
        let mut pulses = [PulseCode::end_marker(); 9];
        let mut seen = [PulseCode::end_marker(); 9];
        for (pulse, bit) in pulses.iter_mut().zip(bits) {
            *pulse = slot(bit);
        }
        // The slots and the end marker after them.
        self.transact(pulses.get(..=N).unwrap_or_default(), seen.get_mut(..=N).unwrap_or_default()).await?;
        let mut read = [false; N];
        for (bit, pulse) in read.iter_mut().zip(seen) {
            *bit = pulse.length1() < READ_THRESHOLD_US;
        }
        Ok(read)
    }

    /// Read a byte.
    ///
    /// # Errors
    /// If the bus is stuck.
    pub async fn read_byte(&mut self) -> Result<u8, Error> {
        let bits = self.exchange_bits([true; 8]).await?;
        Ok(bits.iter().rev().fold(0, |byte, &bit| (byte << 1) | u8::from(bit)))
    }

    /// Write `bytes`, each least significant bit first.
    ///
    /// # Errors
    /// If the channel fails.
    pub async fn write(&mut self, bytes: &[u8]) -> Result<(), Error> {
        for byte in bytes {
            let mut pulses = [PulseCode::end_marker(); 9];
            for (n, pulse) in pulses.iter_mut().take(8).enumerate() {
                *pulse = slot(byte & (1 << n) != 0);
            }
            self.tx.transmit(&pulses).await.map_err(Error::Transmit)?;
        }
        Ok(())
    }

    /// Reset the bus and address one device for the command that follows.
    ///
    /// # Errors
    /// If the bus is stuck.
    pub async fn select(&mut self, device: Address) -> Result<(), Error> {
        self.reset().await?;
        self.write(&[MATCH_ROM]).await?;
        self.write(&device.0.to_le_bytes()).await
    }

    /// One pass of `search`: the next device, or why there is none.
    ///
    /// # Errors
    /// If the bus is stuck.
    pub async fn find(&mut self, search: &mut Search) -> Result<Result<Address, SearchEnd>, Error> {
        if search.is_complete() {
            return Ok(Err(SearchEnd::Complete));
        }
        if !self.reset().await? {
            return Ok(Err(SearchEnd::NoDevice));
        }
        self.write(&[SEARCH_ROM]).await?;
        for bit in 0..64 {
            let answer = self.exchange_bits([true, true]).await?;
            match search.choose(bit, answer) {
                Ok(branch) => self.exchange_bits([branch]).await?,
                Err(end) => return Ok(Err(end)),
            };
        }
        Ok(search.finish())
    }

    /// Drive the bus high for `duration`, then release it: what a parasite-powered
    /// device needs while it converts, 1.5 mA where the pull-up gives 0.7.
    /// Nothing may use the bus meanwhile.
    ///
    /// # Errors
    /// If the channel refuses its configuration.
    pub async fn strong_pull_up(&mut self, duration: Duration) -> Result<(), Error> {
        let driven = tx_config().with_idle_output(true).with_idle_output_level(Level::Low);
        self.tx.apply_config(&driven)?;
        Timer::after(duration).await;
        self.tx.apply_config(&tx_config())?;
        Ok(())
    }
}

/// The time slot that writes `bit`.
fn slot(bit: bool) -> PulseCode {
    let (low, released) = if bit { (ONE_LOW_US, ZERO_LOW_US) } else { (ZERO_LOW_US, ONE_LOW_US) };
    PulseCode::new(Level::High, low, Level::Low, released)
}
