// SPDX-License-Identifier: MIT OR Apache-2.0
//! A Wi-Fi network hosted or joined, and an IP stack on it.
//!
//! [`start`] brings the radio up and spawns the tasks that keep it up: a
//! station that loses its network joins again, for as long as the program runs,
//! and says on the console what keeps it from joining. Once joined, it says how
//! strongly it hears the access point. The channel is 20 MHz
//! wide: at the driver's 40 MHz, a busy band lost a fifth of the frames at their
//! first attempt, at 20 MHz one in 170. What the network is called, who may join it and which addresses it carries is the application's.
//!
//! The application enables embassy-net's protocols (`proto-ipv4`, `dhcpv4`,
//! `proto-ipv6`, …), which are additive.

mod link;
mod network;

pub use link::TxReport;
#[cfg(target_os = "none")]
pub use link::{Error, Role, Settings, log_tx_report, start, start_tx_window};
pub use network::{Channel, Country, Ssid, Wpa2Key};
