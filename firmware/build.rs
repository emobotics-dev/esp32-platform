// SPDX-License-Identifier: MIT OR Apache-2.0
//! esp-hal's linker script, for the one binary this crate is.
fn main() {
    println!("cargo:rustc-link-arg=-Tlinkall.x");
}
