// SPDX-License-Identifier: MIT OR Apache-2.0
//! A Wi-Fi network hosted or joined, and an IP stack on it.
//!
//! [`start`] brings the radio up and spawns the tasks that keep it up: a
//! station that loses its network joins again, for as long as the program runs,
//! and says on the console what keeps it from joining. What the network is
//! called, who may join it and which addresses it carries is the application's.
//!
//! The application enables embassy-net's protocols (`proto-ipv4`, `dhcpv4`,
//! `proto-ipv6`, …), which are additive.

#[cfg(target_os = "none")]
mod link;
mod tx;

#[cfg(target_os = "none")]
pub use link::{Error, Role, Settings, start};
pub use tx::TxReport;
#[cfg(target_os = "none")]
pub use tx::{log_tx_report, start_tx_window};

/// Failed joins between two warnings that the station still has no network:
/// about one a minute.
const STILL_NOT_JOINED_EVERY: u32 = 60;

/// Whether failed join number `failures` (0 for the first in a row) is a warning.
const fn is_reported(failures: u32) -> bool {
    failures.is_multiple_of(STILL_NOT_JOINED_EVERY)
}

/// `random` as a BSSID: locally administered and unicast.
///
/// An access point takes a new one each time it starts. Under the old one, a
/// station keeps an association that the new start knows nothing about, and
/// stays stranded until it is reset.
const fn fresh_bssid(random: [u8; 6]) -> [u8; 6] {
    let mut bssid = random;
    bssid[0] = (bssid[0] & 0xFC) | 0x02;
    bssid
}

#[cfg(test)]
mod tests {
    use super::{fresh_bssid, is_reported};

    #[test]
    fn a_fresh_bssid_is_locally_administered_unicast_and_keeps_the_rest() {
        for first in [0x00, 0x01, 0x02, 0x03, 0xFF, 0xA5] {
            let bssid = fresh_bssid([first, 1, 2, 3, 4, 5]);
            assert_eq!(bssid[0] & 0x03, 0x02, "{first:#04x}");
            assert_eq!(bssid[0] & 0xFC, first & 0xFC);
            assert_eq!(bssid[1..], [1, 2, 3, 4, 5]);
        }
    }

    #[test]
    fn a_station_that_never_joins_keeps_saying_so() {
        let reported: Vec<u32> = (0..200).filter(|&n| is_reported(n)).collect();
        assert_eq!(reported, [0, 60, 120, 180]);
    }
}
