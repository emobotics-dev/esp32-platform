// SPDX-License-Identifier: MIT OR Apache-2.0
//! The DS18B20 thermometer: all sensors convert at once, then each is read.
//!
//! <https://www.analog.com/media/en/technical-documentation/data-sheets/DS18B20.pdf>

use super::{Address, crc8};

/// One sensor's temperature.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Reading {
    pub sensor: Address,
    pub celsius: f32,
}

/// Why a sensor's answer is no temperature.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScratchpadError {
    /// All zeros or all ones: the bus, not a sensor. Zeros would pass the CRC as 0 °C.
    Unanswered,
    Crc,
}

/// The temperature in a scratchpad: its first two bytes, in sixteenths of a degree.
fn celsius(scratchpad: [u8; 9]) -> Result<f32, ScratchpadError> {
    if scratchpad == [0; 9] || scratchpad == [0xFF; 9] {
        return Err(ScratchpadError::Unanswered);
    }
    if crc8(&scratchpad) != 0 {
        return Err(ScratchpadError::Crc);
    }
    let [low, high, ..] = scratchpad;
    Ok(f32::from(i16::from_le_bytes([low, high])) / 16.0)
}

#[cfg(target_os = "none")]
pub use driver::{Ds18b20, MAX_SENSORS};

#[cfg(target_os = "none")]
mod driver {
    use embassy_time::{Duration, Instant, Ticker, Timer};
    use heapless::Vec;
    use log::{info, warn};

    use super::{Address, Reading, celsius};
    use crate::rmt::onewire::{Error, OneWire, Search, SearchEnd};

    /// The most sensors one bus may carry.
    pub const MAX_SENSORS: usize = 16;

    const SKIP_ROM: u8 = 0xCC;
    const CONVERT: u8 = 0x44;
    const READ_SCRATCHPAD: u8 = 0xBE;
    const READ_POWER_SUPPLY: u8 = 0xB4;

    /// The longest conversion, at the power-on resolution of 12 bits.
    const CONVERSION: Duration = Duration::from_millis(750);
    /// How long a powered sensor is asked: the same, and a margin for its clock.
    const CONVERSION_TIMEOUT: Duration = Duration::from_millis(800);
    /// The pause between two questions whether a conversion is done.
    const CONVERSION_POLL: Duration = Duration::from_millis(10);

    /// The sensors of one bus.
    pub struct Ds18b20<'a> {
        bus: OneWire<'a>,
        /// Found by the last search. Empty asks for another.
        sensors: Vec<Address, MAX_SENSORS>,
    }

    impl<'a> Ds18b20<'a> {
        #[must_use]
        pub const fn new(bus: OneWire<'a>) -> Self {
            Self { bus, sensors: Vec::new() }
        }

        /// Measure with every sensor on the bus. A sensor that does not answer is
        /// missing from the result, and the next call searches the bus again, so one
        /// plugged back in returns by itself.
        ///
        /// # Errors
        /// If the bus is stuck.
        pub async fn read(&mut self) -> Result<Vec<Reading, MAX_SENSORS>, Error> {
            let readings = self.measure().await;
            let answered = readings.as_ref().map_or(0, |r| r.len());
            if answered < self.sensors.len() {
                warn!("ds18b20: {answered} of {} sensors answered, searching again", self.sensors.len());
                self.sensors.clear();
            }
            readings
        }

        /// [`Self::read`] every `period`, for good. `on_readings` gets an empty slice
        /// when the bus fails, so a lost sensor does not keep its last value.
        pub async fn run(mut self, period: Duration, mut on_readings: impl FnMut(&[Reading])) -> ! {
            let mut ticker = Ticker::every(period);
            loop {
                let readings = self.read().await.unwrap_or_else(|e| {
                    log::error!("ds18b20: {e:?}, trying again in {} ms", period.as_millis());
                    Vec::new()
                });
                on_readings(&readings);
                ticker.next().await;
            }
        }

        async fn measure(&mut self) -> Result<Vec<Reading, MAX_SENSORS>, Error> {
            let mut readings = Vec::new();
            if self.sensors.is_empty() {
                self.search().await?;
            }
            if self.sensors.is_empty() || !self.bus.reset().await? {
                return Ok(readings);
            }
            // Asked every time: a parasite-powered sensor taken for a powered one is
            // read too early, and its old temperature has a valid CRC.
            let parasitic = self.is_parasitic().await?;
            self.bus.reset().await?;
            self.bus.write(&[SKIP_ROM, CONVERT]).await?;
            if parasitic {
                self.bus.strong_pull_up(CONVERSION).await?;
            } else {
                self.await_conversion().await?;
            }
            for &sensor in &self.sensors {
                match read_scratchpad(&mut self.bus, sensor).await.map(celsius) {
                    // As many readings as sensors, at most: this always fits.
                    Ok(Ok(celsius)) => drop(readings.push(Reading { sensor, celsius })),
                    Ok(Err(e)) => warn!("ds18b20: {sensor}: {e:?}"),
                    Err(e) => warn!("ds18b20: {sensor}: {e:?}"),
                }
            }
            Ok(readings)
        }

        async fn search(&mut self) -> Result<(), Error> {
            let mut search = Search::default();
            loop {
                match self.bus.find(&mut search).await? {
                    Ok(sensor) => {
                        info!("ds18b20: found {sensor}");
                        if self.sensors.push(sensor).is_err() {
                            warn!("ds18b20: more than {MAX_SENSORS} sensors, the rest are ignored");
                            return Ok(());
                        }
                    }
                    Err(SearchEnd::Crc) => warn!("ds18b20: a ROM code with a wrong CRC, skipped"),
                    Err(SearchEnd::Complete | SearchEnd::NoDevice) => return Ok(()),
                }
            }
        }

        /// Whether any device draws its power from the bus: it pulls the slot low.
        async fn is_parasitic(&mut self) -> Result<bool, Error> {
            self.bus.reset().await?;
            self.bus.write(&[SKIP_ROM, READ_POWER_SUPPLY]).await?;
            let [powered] = self.bus.exchange_bits([true]).await?;
            Ok(!powered)
        }

        /// Ask until no sensor holds the slot low. Reading one before that returns its
        /// old temperature, with a valid CRC.
        async fn await_conversion(&mut self) -> Result<(), Error> {
            let start = Instant::now();
            while self.bus.exchange_bits([true]).await? != [true] {
                if start.elapsed() > CONVERSION_TIMEOUT {
                    return Err(Error::Unfinished);
                }
                Timer::after(CONVERSION_POLL).await;
            }
            Ok(())
        }
    }

    async fn read_scratchpad(bus: &mut OneWire<'_>, sensor: Address) -> Result<[u8; 9], Error> {
        bus.select(sensor).await?;
        bus.write(&[READ_SCRATCHPAD]).await?;
        let mut scratchpad = [0; 9];
        for byte in &mut scratchpad {
            *byte = bus.read_byte().await?;
        }
        Ok(scratchpad)
    }
}

#[cfg(test)]
mod tests {
    use super::{ScratchpadError, celsius, crc8};

    fn scratchpad(low: u8, high: u8) -> [u8; 9] {
        let mut bytes = [low, high, 0x4B, 0x46, 0x7F, 0xFF, 0x0C, 0x10, 0];
        bytes[8] = crc8(&bytes[..8]);
        bytes
    }

    /// The data sheet's table of temperatures.
    #[test]
    fn temperatures_are_the_data_sheets() {
        for (low, high, expected) in
            [(0xD0, 0x07, 125.0), (0x91, 0x01, 25.0625), (0xF8, 0xFF, -0.5), (0x90, 0xFC, -55.0)]
        {
            assert_eq!(celsius(scratchpad(low, high)), Ok(expected));
        }
    }

    #[test]
    fn a_silent_bus_is_not_zero_degrees() {
        assert_eq!(celsius([0; 9]), Err(ScratchpadError::Unanswered));
        assert_eq!(celsius([0xFF; 9]), Err(ScratchpadError::Unanswered));
    }

    #[test]
    fn a_wrong_crc_is_refused() {
        let mut bytes = scratchpad(0x91, 0x01);
        bytes[0] ^= 1;
        assert_eq!(celsius(bytes), Err(ScratchpadError::Crc));
    }
}
