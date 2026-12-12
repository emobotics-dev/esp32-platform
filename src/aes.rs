// SPDX-License-Identifier: MIT OR Apache-2.0
//! The AES accelerator, one 16-byte block at a time under a 128-bit key.
//!
//! What short-message crypto is built from: a single block's CTR keystream is
//! `encrypt_block(key, counter)`, then XOR it over the payload. On xtensa a software
//! cipher costs kilobytes of code and a key schedule per message; this neither.
//! It owns the peripheral and does no locking: one task holds it.

use esp_hal::{
    aes::{Aes, Key},
    peripherals::AES,
};

/// One-block AES-128 on the accelerator.
pub struct Aes128<'d> {
    aes: Aes<'d>,
}

impl<'d> Aes128<'d> {
    /// Claim the accelerator.
    #[must_use]
    pub fn new(aes: AES<'d>) -> Self {
        Self { aes: Aes::new(aes) }
    }

    /// Encrypt `block` in place under `key`; also a single block's CTR keystream.
    pub fn encrypt_block(&mut self, key: &[u8; 16], block: &mut [u8; 16]) {
        self.aes.encrypt(block, Key::Key128(*key));
    }

    /// Decrypt `block` in place under `key`: the inverse cipher, which CTR and
    /// OFB never need.
    pub fn decrypt_block(&mut self, key: &[u8; 16], block: &mut [u8; 16]) {
        self.aes.decrypt(block, Key::Key128(*key));
    }
}
