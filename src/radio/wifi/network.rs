// SPDX-License-Identifier: MIT OR Apache-2.0
//! What a Wi-Fi network is described by, each part checked where it is made.

/// A network's name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Ssid<'a>(&'a str);

impl<'a> Ssid<'a> {
    pub const MAX_BYTES: usize = 32;

    /// `None` if `name` is longer than [`Self::MAX_BYTES`].
    #[must_use]
    pub const fn try_new(name: &'a str) -> Option<Self> {
        if name.len() <= Self::MAX_BYTES { Some(Self(name)) } else { None }
    }

    #[must_use]
    pub const fn as_str(self) -> &'a str {
        self.0
    }
}

/// A 2.4 GHz channel, 1 to 14.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Channel(u8);

impl Channel {
    /// The last channel of the world code's plan ([`Country::WORLD`]).
    pub const WORLDWIDE_MAX: Self = Self(11);
    /// The one channel only Japan's band plan has.
    pub const JAPAN_ONLY: Self = Self(14);

    /// `None` if there is no channel `number`.
    #[must_use]
    pub const fn try_new(number: u8) -> Option<Self> {
        if matches!(number, 1..=14) { Some(Self(number)) } else { None }
    }

    /// A channel in decimal, as a build's environment names it.
    #[must_use]
    pub const fn parse(text: &str) -> Option<Self> {
        match u8::from_str_radix(text, 10) {
            Ok(number) => Self::try_new(number),
            Err(_) => None,
        }
    }

    #[must_use]
    pub const fn number(self) -> u8 {
        self.0
    }
}

/// The country whose band plan a radio follows, as the two characters 802.11 carries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Country([u8; 2]);

impl Country {
    pub const JAPAN: Self = Self(*b"JP");
    /// ESP-IDF's code for no country in particular. Not `XX`: the driver refuses that.
    pub const WORLD: Self = Self(*b"01");

    /// A two-character code in either case, as a build's environment names it.
    #[must_use]
    pub const fn parse(text: &str) -> Option<Self> {
        match text.as_bytes() {
            [a, b] if a.is_ascii_alphanumeric() && b.is_ascii_alphanumeric() => {
                Some(Self([a.to_ascii_uppercase(), b.to_ascii_uppercase()]))
            }
            _ => None,
        }
    }

    #[must_use]
    pub const fn code(self) -> [u8; 2] {
        self.0
    }

    /// Whether the band plan has `channel`, as far as this knows: the world code's ends at
    /// [`Channel::WORLDWIDE_MAX`], and only Japan's has [`Channel::JAPAN_ONLY`].
    #[must_use]
    pub const fn allows(self, channel: Channel) -> bool {
        match self.0 {
            [b'J', b'P'] => true,
            [b'0', b'1'] => channel.0 <= Channel::WORLDWIDE_MAX.0,
            _ => channel.0 != Channel::JAPAN_ONLY.0,
        }
    }
}

/// A network's WPA2 key as the radio takes it in place of a passphrase: 64 hex digits,
/// one more than the longest passphrase. A credential, so it prints nowhere.
pub struct Wpa2Key([u8; Self::DIGITS]);

impl Wpa2Key {
    pub const DIGITS: usize = 64;

    /// The key in the file a build script staged, which
    /// [`staged_wifi_key!`](crate::staged_wifi_key) names; `None` if it had no passphrase.
    #[must_use]
    pub const fn staged(file: &[u8]) -> Option<Self> {
        match file.first_chunk() {
            Some(digits) => Some(Self(*digits)),
            None => None,
        }
    }

    #[must_use]
    pub fn from_bytes(key: &[u8; Self::DIGITS / 2]) -> Self {
        let digit = |nibble: u8| b"0123456789abcdef"[usize::from(nibble)];
        Self(core::array::from_fn(|i| digit(if i % 2 == 0 { key[i / 2] >> 4 } else { key[i / 2] & 0xf })))
    }

    #[must_use]
    pub const fn digits(&self) -> &[u8; Self::DIGITS] {
        &self.0
    }
}

#[cfg(test)]
mod tests {
    use super::{Channel, Country, Ssid, Wpa2Key};

    #[test]
    fn a_name_has_at_most_32_bytes() {
        let longest = "x".repeat(Ssid::MAX_BYTES);
        assert_eq!(Ssid::try_new(&longest).map(Ssid::as_str), Some(longest.as_str()));
        assert_eq!(Ssid::try_new(&"x".repeat(33)), None);
        assert_eq!(Ssid::try_new(&"ä".repeat(17)), None, "bytes count, not characters");
    }

    #[test]
    fn a_channel_is_decimal_and_exists() {
        for (text, number) in
            [("1", Some(1)), ("14", Some(14)), ("0", None), ("15", None), ("256", None), ("", None), ("x", None)]
        {
            assert_eq!(Channel::parse(text).map(Channel::number), number, "{text}");
        }
    }

    #[test]
    fn a_country_is_two_letters_or_digits_in_either_case() {
        assert_eq!(Country::parse("JP"), Some(Country::JAPAN));
        assert_eq!(Country::parse("01"), Some(Country::WORLD));
        assert_eq!(Country::parse("de").map(Country::code), Some(*b"DE"));
        for text in ["", "D", "DEU", "D ", "ä"] {
            assert_eq!(Country::parse(text), None, "{text:?}");
        }
    }

    #[test]
    fn a_band_plan_ends_where_it_ends() {
        let germany = Country(*b"DE");
        for (country, channel, allowed) in [
            (Country::JAPAN, 14, true),
            (germany, 14, false),
            (Country::WORLD, 14, false),
            (germany, 13, true),
            (Country::WORLD, 12, false),
            (Country::WORLD, 11, true),
        ] {
            assert_eq!(country.allows(Channel(channel)), allowed, "{country:?} {channel}");
        }
    }

    #[test]
    fn a_key_is_lower_case_hex_and_an_empty_file_is_none() {
        let mut key = [0; 32];
        (key[0], key[31]) = (0x0f, 0xa9);
        let digits = Wpa2Key::from_bytes(&key);
        assert_eq!((&digits.digits()[..2], &digits.digits()[62..]), (&b"0f"[..], &b"a9"[..]));
        assert_eq!(Wpa2Key::staged(digits.digits()).map(|k| *k.digits()), Some(*digits.digits()));
        assert!(Wpa2Key::staged(&[]).is_none());
    }
}
