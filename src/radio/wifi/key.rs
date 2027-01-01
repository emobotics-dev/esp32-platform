// SPDX-License-Identifier: MIT OR Apache-2.0
//! A network's WPA2 key, computed when an image is built, in its build script.
//!
//! The radio's library derives the key from the passphrase on the main core, which nothing
//! else then gets for about 475 ms of every start (ESP32-S3). An image whose network and
//! passphrase are fixed when it is built has a fixed key too.
//!
//! An application calls [`stage`] from its `build.rs`, with this crate and its `wifi-key`
//! feature among its `[build-dependencies]`, and reads the key with
//! [`staged_wifi_key!`](crate::staged_wifi_key).

use std::{env, fmt, fs, io, path::PathBuf};

use hmac::{Hmac, KeyInit, Mac};
use sha1::Sha1;

use super::{Ssid, Wpa2Key};

/// What `staged_wifi_key!` reads: the path of the key's file.
pub const WIFI_KEY_ENV: &str = "ESP32_PLATFORM_WIFI_KEY";
/// WPA2's choice for PBKDF2, with the SSID as the salt. No IEEE 802.11 document is at
/// hand to cite; a board that derives its own key joins one that has this key.
const ITERATIONS: usize = 4096;
const KEY_BYTES: usize = Wpa2Key::DIGITS / 2;

/// A WPA2 passphrase: 8 to 63 bytes.
struct Passphrase(String);

impl Passphrase {
    const SHORTEST: usize = 8;
    const LONGEST: usize = 63;
}

impl TryFrom<String> for Passphrase {
    type Error = StageError;

    fn try_from(text: String) -> Result<Self, StageError> {
        match text.len() {
            Self::SHORTEST..=Self::LONGEST => Ok(Self(text)),
            bytes => Err(StageError::PassphraseLength { bytes }),
        }
    }
}

/// Why an image gets no key.
#[derive(Debug)]
pub enum StageError {
    PassphraseLength { bytes: usize },
    PassphraseNotUnicode,
    OutDirUnset,
    Write(io::Error),
}

impl fmt::Display for StageError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::PassphraseLength { bytes } => {
                let (shortest, longest) = (Passphrase::SHORTEST, Passphrase::LONGEST);
                write!(f, "the passphrase has {bytes} bytes, WPA2 takes {shortest} to {longest}")
            }
            Self::PassphraseNotUnicode => f.write_str("the passphrase is not UTF-8"),
            Self::OutDirUnset => f.write_str("cargo set no OUT_DIR"),
            Self::Write(e) => write!(f, "the key's file could not be written: {e}"),
        }
    }
}

impl std::error::Error for StageError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Write(e) => Some(e),
            Self::PassphraseLength { .. } | Self::PassphraseNotUnicode | Self::OutDirUnset => None,
        }
    }
}

/// Compute the key of the network `ssid` from the passphrase in the environment variable
/// `passphrase_var`, for [`staged_wifi_key!`](crate::staged_wifi_key) in the calling crate.
/// Without the variable there is no key, and the build goes on.
///
/// # Errors
/// If the passphrase is none for WPA2, or the key's file cannot be written.
pub fn stage(ssid: Ssid<'_>, passphrase_var: &str) -> Result<(), StageError> {
    println!("cargo:rerun-if-env-changed={passphrase_var}");
    let key = match env::var(passphrase_var) {
        Ok(text) => Some(derive(ssid, &text.try_into()?)),
        Err(env::VarError::NotPresent) => None,
        Err(env::VarError::NotUnicode(_)) => return Err(StageError::PassphraseNotUnicode),
    };
    let file = env::var_os("OUT_DIR").map(PathBuf::from).ok_or(StageError::OutDirUnset)?.join("wifi_key");
    fs::write(&file, key.as_ref().map_or(&[][..], |key| key.digits())).map_err(StageError::Write)?;
    println!("cargo:rustc-env={WIFI_KEY_ENV}={}", file.display());
    Ok(())
}

fn derive(ssid: Ssid<'_>, passphrase: &Passphrase) -> Wpa2Key {
    Wpa2Key::from_bytes(&pbkdf2(passphrase, ssid.as_str().as_bytes()))
}

/// RFC 8018 §5.2 with HMAC-SHA1.
#[expect(clippy::expect_used, reason = "HMAC takes a key of any length")]
fn pbkdf2(passphrase: &Passphrase, salt: &[u8]) -> [u8; KEY_BYTES] {
    let hmac = Hmac::<Sha1>::new_from_slice(passphrase.0.as_bytes()).expect("HMAC takes a key of any length");
    let digest = |message: &[u8]| hmac.clone().chain_update(message).finalize().into_bytes();
    let bytes = (1..=2u32).flat_map(|index| {
        let mut link = digest(&[salt, &index.to_be_bytes()].concat());
        let mut sum = link;
        for _ in 1..ITERATIONS {
            link = digest(&link);
            sum.iter_mut().zip(&link).for_each(|(sum, link)| *sum ^= link);
        }
        sum
    });
    let mut key = [0; KEY_BYTES];
    key.iter_mut().zip(bytes).for_each(|(key, byte)| *key = byte);
    key
}

#[cfg(test)]
mod tests {
    use super::{Passphrase, StageError, pbkdf2};

    /// RFC 6070 §2, its two cases of 4096 iterations that fit a passphrase. A shorter
    /// output is the start of a longer one; the 25 bytes reach into the second block.
    #[test]
    fn the_derivation_is_the_rfcs() {
        let long = "saltSALTsaltSALTsaltSALTsaltSALTsalt";
        for (passphrase, salt, expected) in [
            (
                "password",
                "salt",
                &b"\x4b\x00\x79\x01\xb7\x65\x48\x9a\xbe\xad\x49\xd9\x26\xf7\x21\xd0\x65\xa4\x29\xc1"[..],
            ),
            (
                "passwordPASSWORDpassword",
                long,
                b"\x3d\x2e\xec\x4f\xe4\x1c\x84\x9b\x80\xc8\xd8\x36\x62\xc0\xe4\x4a\x8b\x29\x1a\x96\x4c\xf2\xf0\x70\x38",
            ),
        ] {
            let passphrase = Passphrase::try_from(passphrase.to_owned()).expect("a valid length");
            assert_eq!(pbkdf2(&passphrase, salt.as_bytes())[..expected.len()], *expected, "{salt}");
        }
    }

    #[test]
    fn a_passphrase_has_8_to_63_bytes() {
        for (bytes, valid) in [(0, false), (7, false), (8, true), (63, true), (64, false)] {
            match Passphrase::try_from("x".repeat(bytes)) {
                Ok(_) => assert!(valid, "{bytes}"),
                Err(StageError::PassphraseLength { bytes: said }) => assert!(!valid && said == bytes, "{bytes}"),
                Err(e) => panic!("{bytes}: {e}"),
            }
        }
    }
}
