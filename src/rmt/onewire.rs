// SPDX-License-Identifier: MIT OR Apache-2.0
//! A 1-Wire bus master over two RMT channels, and the DS18B20 on it.
//!
//! From the `esp-hal-rmt-onewire` crate (v0.4.0) by **jonored**,
//! <https://github.com/jonored/esp-hal-rmt-onewire>, MIT OR Apache-2.0 (its
//! `LICENSE-MIT` reads "Copyright 2021 esp-rs"). Modified since.

use core::fmt::{Debug, Display, Formatter, Result as FmtResult};

#[cfg(target_os = "none")]
mod bus;
mod ds18b20;

#[cfg(target_os = "none")]
pub use bus::{Error, OneWire};
#[cfg(target_os = "none")]
pub use ds18b20::{Ds18b20, MAX_SENSORS};
pub use ds18b20::{Reading, ScratchpadError};

/// A device's 64-bit ROM code: family, serial number, CRC, from the least
/// significant byte up. Printed in that order.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct Address(pub u64);

impl Display for Address {
    fn fmt(&self, f: &mut Formatter<'_>) -> FmtResult {
        for (i, byte) in self.0.to_le_bytes().iter().enumerate() {
            let separator = if i == 0 { "" } else { ":" };
            write!(f, "{separator}{byte:02X}")?;
        }
        Ok(())
    }
}

impl Debug for Address {
    fn fmt(&self, f: &mut Formatter<'_>) -> FmtResult {
        write!(f, "Address({self})")
    }
}

/// The 1-Wire CRC-8 of `data` (X^8 + X^5 + X^4 + 1, reflected): Maxim's
/// application note 27. Zero over data that ends in its own CRC.
#[must_use]
pub fn crc8(data: &[u8]) -> u8 {
    data.iter()
        .fold(0, |crc, byte| (0..8).fold(crc ^ byte, |c: u8, _| if c & 1 == 0 { c >> 1 } else { (c >> 1) ^ 0x8C }))
}

/// Why a [`Search`] found no further device.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SearchEnd {
    /// Every device has been found.
    Complete,
    /// Nobody answered, or a device left during the search.
    NoDevice,
    /// The ROM code read has a wrong CRC. The search goes on past it.
    Crc,
}

/// Maxim's ROM search (application note 187): each pass finds one device, taking
/// the 0 branch first wherever two ROM codes differ.
#[derive(Debug, Default)]
pub struct Search {
    rom: u64,
    /// The last bit where the pass before took a 0 and a 1 is still to follow.
    turn: Option<u32>,
    /// The same, for the pass under way.
    next_turn: Option<u32>,
    complete: bool,
}

impl Search {
    const fn is_complete(&self) -> bool {
        self.complete
    }

    /// The branch to take at `bit`, from what the devices answered for it and for
    /// its complement: both low where they differ, both high where none is left.
    fn choose(&mut self, bit: u32, answer: [bool; 2]) -> Result<bool, SearchEnd> {
        let mask = 1u64.checked_shl(bit).unwrap_or(0);
        let one = match answer {
            [true, true] => return Err(SearchEnd::NoDevice),
            [false, false] if self.turn == Some(bit) => true,
            [false, false] => {
                // Beyond the last turn every branch is new; before it, as last time.
                let one = Some(bit) < self.turn && self.rom & mask != 0;
                if !one {
                    self.next_turn = Some(bit);
                }
                one
            }
            [one, _] => one,
        };
        self.rom = if one { self.rom | mask } else { self.rom & !mask };
        Ok(one)
    }

    /// The device a whole pass led to.
    fn finish(&mut self) -> Result<Address, SearchEnd> {
        self.turn = self.next_turn.take();
        self.complete = self.turn.is_none();
        if crc8(&self.rom.to_le_bytes()) == 0 { Ok(Address(self.rom)) } else { Err(SearchEnd::Crc) }
    }
}

/// Whether a low of `us` after a reset is a presence pulse: 60 to 240 µs of one
/// device, and up to 45 µs more where several start apart.
#[cfg_attr(not(target_os = "none"), allow(dead_code, reason = "the bus is the chip's"))]
const fn is_presence(us: u16) -> bool {
    60 <= us && us <= 285
}

#[cfg(test)]
mod tests {
    use super::{Address, Search, SearchEnd, crc8, is_presence};

    /// Application note 27's worked example.
    const ROM: [u8; 8] = [0x02, 0x1C, 0xB8, 0x01, 0x00, 0x00, 0x00, 0xA2];

    #[test]
    fn a_presence_pulse_is_as_long_as_the_data_sheet_allows() {
        assert!([60, 100, 240, 285].into_iter().all(is_presence));
        assert!(![0, 3, 59, 286, 600].into_iter().any(is_presence));
    }

    #[test]
    fn the_crc_is_maxims() {
        assert_eq!(crc8(&ROM[..7]), 0xA2);
        assert_eq!(crc8(&ROM), 0);
    }

    #[test]
    fn an_address_prints_its_family_first() {
        assert_eq!(Address(u64::from_le_bytes(ROM)).to_string(), "02:1C:B8:01:00:00:00:A2");
    }

    /// A DS18B20's ROM code with `serial`.
    fn rom(serial: u32) -> u64 {
        let mut bytes = [0x28, 0, 0, 0, 0, 0, 0, 0];
        bytes[1..5].copy_from_slice(&serial.to_le_bytes());
        bytes[7] = crc8(&bytes[..7]);
        u64::from_le_bytes(bytes)
    }

    /// One pass over a bus with `devices` on it, wired-AND as the real one is.
    fn pass(search: &mut Search, devices: &[u64]) -> Result<Address, SearchEnd> {
        let mut left = devices.to_vec();
        for bit in 0..64 {
            let is_one = |rom: &u64| rom & (1 << bit) != 0;
            let answer = [left.iter().all(is_one), left.iter().all(|r| !is_one(r))];
            let one = search.choose(bit, answer)?;
            left.retain(|r| is_one(r) == one);
        }
        search.finish()
    }

    #[test]
    fn a_search_finds_every_device_once() {
        for count in [1, 2, 3, 16] {
            let mut devices: Vec<u64> = (0..count).map(|i| rom(0x9E37_79B9u32.wrapping_mul(i + 1))).collect();
            let mut search = Search::default();
            let mut found = Vec::new();
            while !search.is_complete() {
                found.push(pass(&mut search, &devices).unwrap().0);
            }
            found.sort_unstable();
            devices.sort_unstable();
            assert_eq!(found, devices);
        }
    }

    #[test]
    fn a_corrupt_code_is_refused_and_the_search_goes_on() {
        let (good, bad) = (rom(7), rom(8) ^ (1 << 63));
        let mut search = Search::default();
        let mut found = Vec::new();
        while !search.is_complete() {
            found.push(pass(&mut search, &[good, bad]));
        }
        assert_eq!(found.len(), 2);
        assert!(found.contains(&Ok(Address(good))) && found.contains(&Err(SearchEnd::Crc)));
    }

    #[test]
    fn an_empty_bus_has_no_device() {
        assert_eq!(pass(&mut Search::default(), &[]), Err(SearchEnd::NoDevice));
    }
}
