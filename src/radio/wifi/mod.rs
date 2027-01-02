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
//!
//! Without the feature `wifi`, a build script has what describes a network, and its key.

mod address;
#[cfg(any(test, all(feature = "wifi-key", not(target_os = "none"))))]
pub mod key;
#[cfg(any(test, feature = "wifi"))]
mod link;
mod network;

pub use address::link_local;
#[cfg(all(target_os = "none", feature = "wifi-ipv6"))]
pub use address::link_local_only;
#[cfg(any(test, feature = "wifi"))]
pub use link::TxReport;
#[cfg(all(target_os = "none", feature = "wifi"))]
pub use link::{Error, Role, Settings, log_tx_report, start, start_tx_window};
pub use network::{Channel, Country, Ssid, Wpa2Key};

/// The WPA2 key the calling crate's build script staged (`radio::wifi::key::stage`): an
/// `Option<Wpa2Key>`, `None` if the image was built without a passphrase.
#[macro_export]
macro_rules! staged_wifi_key {
    () => {
        $crate::radio::wifi::Wpa2Key::staged(::core::include_bytes!(::core::env!("ESP32_PLATFORM_WIFI_KEY")))
    };
}
