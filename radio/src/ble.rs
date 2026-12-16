// SPDX-License-Identifier: MIT OR Apache-2.0
//! The BLE controller, sized for what runs on it, and the address it takes.

#[cfg(target_os = "none")]
pub use controller::controller;

/// What the host runs on the controller at once, beside a scan.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Activity {
    /// Advertising sets.
    pub adverts: u8,
    /// Simultaneous connections.
    pub connections: u8,
}

impl Activity {
    /// esp-radio's `max_connections` for this. The ESP32-S3's is one pool for the
    /// scan, every advertising set and every connection: an advert without a slot
    /// is refused with Memory Capacity Exceeded. The others count connections.
    #[cfg_attr(not(target_os = "none"), expect(dead_code, reason = "the controller is the chip's"))]
    const fn max_connections(self) -> u8 {
        if cfg!(feature = "esp32s3") { self.in_one_pool() } else { self.connections_only() }
    }

    const fn in_one_pool(self) -> u8 {
        self.adverts.saturating_add(self.connections).saturating_add(1)
    }

    /// At least one, the fewest a controller accepts.
    const fn connections_only(self) -> u8 {
        if self.connections == 0 { 1 } else { self.connections }
    }
}

/// A static random address made of the chip's MAC, in HCI's byte order (least
/// significant first): one per unit and the same at every boot, so a phone tells
/// two units apart and knows each again.
#[must_use]
pub const fn static_random_address(mac: [u8; 6]) -> [u8; 6] {
    // The two most significant bits set: what makes it static random.
    [mac[5], mac[4], mac[3], mac[2], mac[1], mac[0] | 0xC0]
}

#[cfg(target_os = "none")]
mod controller {
    use esp_hal::peripherals::BT;
    use esp_radio::ble::{
        Config,
        controller::{BleConnector, BleInitError},
    };

    use super::Activity;

    /// Start the controller for a scan and `activity`, with esp-rtos running.
    ///
    /// # Errors
    /// If `activity` is more than the controller holds.
    pub fn controller(bt: BT<'static>, activity: Activity) -> Result<BleConnector<'static>, BleInitError> {
        BleConnector::new(bt, tuned(Config::default()).with_max_connections(activity.max_connections()))
    }

    /// The ESP32's and the ESP32-S3's controller: the shortest duplicate list, 10 KiB
    /// less heap with the pool above, and a stack the scan callback with an
    /// interrupt on top does not exhaust (7120 B measured; the default is 4096).
    #[cfg(not(feature = "esp32s31"))]
    fn tuned(config: Config) -> Config {
        config.with_task_priority(10).with_scan_duplicate_list_count(10).with_task_stack_size(10 * 1024)
    }

    /// The ESP32-S31's: another controller, at esp-radio's defaults.
    #[cfg(feature = "esp32s31")]
    const fn tuned(config: Config) -> Config {
        config
    }
}

#[cfg(test)]
mod tests {
    use super::{Activity, static_random_address};

    #[test]
    fn one_pool_holds_the_scan_every_advert_and_every_connection() {
        assert_eq!(Activity::default().in_one_pool(), 1);
        assert_eq!(Activity { adverts: 1, connections: 0 }.in_one_pool(), 2);
        assert_eq!(Activity { adverts: 1, connections: 1 }.in_one_pool(), 3);
    }

    #[test]
    fn a_pool_of_connections_is_never_empty() {
        assert_eq!(Activity { adverts: 1, connections: 0 }.connections_only(), 1);
        assert_eq!(Activity { adverts: 1, connections: 2 }.connections_only(), 2);
    }

    #[test]
    fn the_address_is_static_random_and_follows_the_mac() {
        let address = static_random_address([0x1c, 0xdb, 0xd4, 0xba, 0x83, 0x38]);
        assert_eq!(address, [0x38, 0x83, 0xba, 0xd4, 0xdb, 0xdc]);
        assert_ne!(address, static_random_address([0x2c, 0xbc, 0xbb, 0x82, 0x96, 0x30]));
    }
}
