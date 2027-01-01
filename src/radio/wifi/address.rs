// SPDX-License-Identifier: MIT OR Apache-2.0
//! The address an interface gives itself on its own link.

use core::net::Ipv6Addr;

/// The IPv6 link-local address of the interface with this MAC (RFC 4291, appendix A): the
/// MAC with `ff:fe` in its middle and the universal/local bit inverted, under `fe80::/64`.
#[must_use]
pub const fn link_local(mac: [u8; 6]) -> Ipv6Addr {
    let interface = [mac[0] ^ 0x02, mac[1], mac[2], 0xff, 0xfe, mac[3], mac[4], mac[5]];
    Ipv6Addr::from_bits((0xfe80 << 112) | u64::from_be_bytes(interface) as u128)
}

/// An IP configuration of that address alone: no DHCP, no router.
#[cfg(all(target_os = "none", feature = "wifi-ipv6"))]
#[must_use]
pub fn link_local_only(mac: [u8; 6]) -> embassy_net::Config {
    let address = embassy_net::Ipv6Cidr::new(link_local(mac), 64);
    embassy_net::Config::ipv6_static(embassy_net::StaticConfigV6 {
        address,
        gateway: None,
        dns_servers: heapless::Vec::new(),
    })
}

#[cfg(test)]
mod tests {
    use core::net::Ipv6Addr;

    use super::link_local;

    /// RFC 4291 Appendix A's worked example, digit for digit.
    #[test]
    fn matches_the_rfc_4291_worked_example() {
        assert_eq!(
            link_local([0x34, 0x56, 0x78, 0x9a, 0xbc, 0xde]),
            Ipv6Addr::new(0xfe80, 0, 0, 0, 0x3656, 0x78ff, 0xfe9a, 0xbcde),
        );
    }

    /// Inverted, not set: a locally administered MAC comes back with the bit clear.
    #[test]
    fn the_universal_local_bit_is_inverted_in_both_directions() {
        assert_eq!(link_local([0x00, 0, 0, 0, 0, 1]).segments()[4], 0x0200, "a universal MAC gains it");
        assert_eq!(link_local([0x02, 0, 0, 0, 0, 1]).segments()[4], 0x0000, "a local MAC loses it");
    }
}
