// SPDX-License-Identifier: MIT OR Apache-2.0
//! What image a chip runs: the application descriptor it is built with, and the
//! one line it names itself by.
//!
//! [`Line`] is the only producer of that line, and `esp32-hil` parses exactly its
//! shape: `identity: <project_name> version=<version> app_elf_sha256=<hex>`.
//! Both names are the descriptor's own fields, so the harness compares them
//! field for field against the descriptor it reads out of the ELF.
//!
//! With the `identity` feature and one chip feature an application gets:
//! - `app_desc!`, invoked once in each binary, which puts the build mark of
//!   `esp32-platform-build` in the descriptor's `version`;
//! - `descriptor`, `version`, `project_name` and `app_elf_sha256`;
//! - `line` to print, and `log` to log, at boot and whenever asked.

use core::fmt;

use crate::console::markers::IDENTITY;

/// Bytes of `app_elf_sha256` the line carries, as hex.
pub const HASH_BYTES: usize = 6;

/// `EspAppDesc::version` is 32 bytes with no terminator reserved: 31 are safe.
pub const MARK_MAX: usize = 31;

/// The identity line, from the descriptor's fields.
#[derive(Debug, Clone, Copy)]
pub struct Line<'a> {
    /// The descriptor's `project_name`: the binary's name.
    pub project_name: &'a str,
    /// The descriptor's `version`: the build mark.
    pub version: &'a str,
    /// The descriptor's `app_elf_sha256`, as the image writer patched it in.
    pub app_elf_sha256: &'a [u8; 32],
}

impl fmt::Display for Line<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{IDENTITY} {} version={} app_elf_sha256=", self.project_name, self.version)?;
        self.app_elf_sha256[..HASH_BYTES].iter().try_for_each(|b| write!(f, "{b:02x}"))
    }
}

#[cfg(feature = "identity")]
#[doc(hidden)]
pub use esp_bootloader_esp_idf as __bootloader;

/// The descriptor [`app_desc!`](crate::app_desc!) placed in this image.
///
/// Read through its linker symbol, so `app_elf_sha256` is the value the image
/// writer patched in after linking, not the zeros the compiler saw.
#[cfg(feature = "identity")]
#[must_use]
pub fn descriptor() -> &'static esp_bootloader_esp_idf::EspAppDesc {
    unsafe extern "C" {
        #[link_name = "esp_app_desc"]
        static DESCRIPTOR: esp_bootloader_esp_idf::EspAppDesc;
    }
    // SAFETY: `app_desc!` defines the symbol, and nothing writes it at run time.
    unsafe { &DESCRIPTOR }
}

/// The descriptor's `version`: the build mark.
#[cfg(feature = "identity")]
#[must_use]
pub fn version() -> &'static str {
    descriptor().version()
}

/// The descriptor's `project_name`: the binary's name.
#[cfg(feature = "identity")]
#[must_use]
pub fn project_name() -> &'static str {
    descriptor().project_name()
}

/// The descriptor's `app_elf_sha256`.
#[cfg(feature = "identity")]
#[must_use]
pub fn app_elf_sha256() -> &'static [u8; 32] {
    descriptor().app_elf_sha256()
}

/// This image's identity line.
#[cfg(feature = "identity")]
#[must_use]
pub fn line() -> Line<'static> {
    Line { project_name: project_name(), version: version(), app_elf_sha256: app_elf_sha256() }
}

/// Logs this image's identity line at `info`.
#[cfg(feature = "identity")]
pub fn log() {
    log::info!("{}", line());
}

/// The application descriptor of this binary, with the build mark as its `version`.
///
/// `app_desc!()` marks it `<package>/<binary>/<build mark>`, and
/// `app_desc!("prefix")` marks it `<prefix>/<build mark>` for names that leave
/// no room. A mark over [`MARK_MAX`] bytes, or a build script that did not call
/// `esp32_platform_build::emit_identity_env`, is a compile error.
#[cfg(feature = "identity")]
#[macro_export]
macro_rules! app_desc {
    () => {
        $crate::app_desc!(@mark ::core::concat!(
            ::core::env!("CARGO_PKG_NAME"), "/", ::core::env!("CARGO_BIN_NAME"), "/",
            ::core::env!("ESP32_PLATFORM_BUILD_MARK")
        ));
    };
    ($prefix:literal) => {
        $crate::app_desc!(@mark ::core::concat!($prefix, "/", ::core::env!("ESP32_PLATFORM_BUILD_MARK")));
    };
    (@mark $mark:expr) => {
        const _: () = ::core::assert!(
            $mark.len() <= $crate::identity::MARK_MAX,
            "esp32_platform::app_desc!: the mark exceeds the descriptor's 31 bytes; pass a shorter \
             prefix, or a shorter features tag or hash to emit_identity_env"
        );
        $crate::identity::__bootloader::esp_app_desc!(
            $mark,
            ::core::env!("CARGO_BIN_NAME"),
            $crate::identity::__bootloader::BUILD_TIME,
            $crate::identity::__bootloader::BUILD_DATE,
            $crate::identity::__bootloader::ESP_IDF_COMPATIBLE_VERSION,
            $crate::identity::__bootloader::MMU_PAGE_SIZE,
            0,
            u16::MAX,
            $crate::identity::__bootloader::SECURE_VERSION
        );
    };
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_line_names_both_descriptor_fields_and_a_hash_prefix() {
        let mut sha = [0u8; 32];
        sha[..7].copy_from_slice(&[0x2f, 0x35, 0xee, 0x4b, 0x0e, 0x2b, 0xff]);
        let line = Line { project_name: "main", version: "app/main/32s31/9763b272+", app_elf_sha256: &sha };
        assert_eq!(line.to_string(), "identity: main version=app/main/32s31/9763b272+ app_elf_sha256=2f35ee4b0e2b");
    }
}
