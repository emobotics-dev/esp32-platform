// SPDX-License-Identifier: MIT OR Apache-2.0
//! esp-hal's linker script, and the build mark `app_desc!` reads.

/// The mark's features tag: the chip, and `a` for the alternative image.
fn features_tag() -> String {
    let feature = |name: &str| std::env::var_os(format!("CARGO_FEATURE_{name}")).is_some();
    let chip = ["ESP32S31", "ESP32S3", "ESP32"].into_iter().find(|c| feature(c)).unwrap_or("none");
    let alt = if feature("ALT") { "a" } else { "" };
    format!("{}{alt}", chip.to_ascii_lowercase().trim_start_matches("esp"))
}

fn main() {
    println!("cargo:rustc-link-arg=-Tlinkall.x");
    esp32_platform_build::emit_identity_env(&features_tag(), 8);
}
