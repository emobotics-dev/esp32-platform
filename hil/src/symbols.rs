// SPDX-License-Identifier: MIT OR Apache-2.0
//! The code a trap names, resolved against the image that trapped.
//!
//! Boundary: **an address into a function and its source line, from an ELF.**
//! Telling which addresses belong to which image is the caller's.
//!
//! A CPU exception panics inside esp-hal's exception handler, so the panic's
//! location names that handler for every trap. The board prints the PC that
//! trapped ([`TRAP`]), and only the image's debug info says what code it is.

use std::path::Path;

use esp32_platform::crash::markers::TRAP;

/// An image's debug info, and its sized symbols by address.
pub struct Symbols(addr2line::Loader, Vec<(u64, u64, String)>);

impl Symbols {
    /// # Errors
    /// If `elf` cannot be read or parsed.
    pub fn load(elf: &Path) -> Result<Self, String> {
        use object::{Object as _, ObjectSymbol as _};
        let fail = |e: &dyn std::fmt::Display| format!("cannot read symbols of {}: {e}", elf.display());
        let loader = addr2line::Loader::new(elf).map_err(|e| fail(&e))?;
        let bytes = std::fs::read(elf).map_err(|e| fail(&e))?;
        let file = object::File::parse(&*bytes).map_err(|e| fail(&e))?;
        let mut sized: Vec<(u64, u64, String)> = file
            .symbols()
            .filter(|s| s.size() > 0 && s.kind() == object::SymbolKind::Data)
            .filter(|s| s.section_index().and_then(|i| file.section_by_index(i).ok()).is_some_and(|sec| loaded(&sec)))
            .filter_map(|s| Some((s.address(), s.size(), s.name().ok()?.to_owned())))
            .collect();
        sized.sort_unstable();
        Ok(Self(loader, sized))
    }

    /// The function at `addr` and its line, then each function it is inlined
    /// into; `None` when no function covers it.
    #[must_use]
    pub fn code(&self, addr: u32) -> Option<String> {
        self.code_at(u64::from(addr))
    }

    fn code_at(&self, addr: u64) -> Option<String> {
        let mut frames = self.0.find_frames(addr).ok()?;
        let mut names = Vec::new();
        while let Ok(Some(frame)) = frames.next() {
            // The standard library's frames are how the code wrote, not what it was.
            if frame.location.as_ref().and_then(|l| l.file).is_some_and(|f| f.contains(STD_SOURCES)) {
                continue;
            }
            let function = frame.function.as_ref().and_then(|f| f.demangle().ok()).map(std::borrow::Cow::into_owned);
            let place = frame.location.and_then(|l| Some(format!("{}:{}", crate_path(l.file?), l.line?)));
            names.push(match (function, place) {
                (Some(f), Some(p)) => format!("{f} ({p})"),
                (Some(f), None) => f,
                (None, Some(p)) => p,
                (None, None) => continue,
            });
        }
        if names.is_empty() {
            return self.0.find_symbol(addr).map(str::to_owned);
        }
        Some(names.join(", inlined into "))
    }

    /// The symbol `addr` falls in, as `name+0xoffset`: what a faulting data
    /// address points into. Only a symbol whose size covers it.
    #[must_use]
    pub fn data(&self, addr: u32) -> Option<String> {
        let addr = u64::from(addr);
        let at = self.1.partition_point(|&(start, _, _)| start <= addr).checked_sub(1)?;
        let (start, size, name) = self.1.get(at)?;
        (addr < start.saturating_add(*size)).then(|| {
            format!("{}+{:#x}", addr2line::demangle_auto(name.as_str().into(), None), addr.saturating_sub(*start))
        })
    }
}

/// The PC and faulting address of each trap line in `transcript` that a boot
/// of the image `sha256_prefix` printed. A boot is told by its identity line,
/// so a trap from a boot of another image is never named from this one.
#[must_use]
pub fn traps(transcript: &str, sha256_prefix: &str) -> Vec<(u32, Option<u32>)> {
    let mut this_image = false;
    let mut found = Vec::new();
    for line in transcript.lines() {
        if let Some(identity) = crate::identity::from_line(line) {
            this_image = identity.sha256_prefix == sha256_prefix;
        } else if let (true, Some(rest)) = (this_image, line.trim_start().strip_prefix(TRAP)) {
            let mut words = rest.split_whitespace();
            let pc = words.next().and_then(hex);
            let vaddr = words.nth(1).and_then(hex);
            if let Some(pc) = pc {
                found.push((pc, vaddr));
            }
        }
    }
    found
}

/// One line per trap: the code that trapped and what it touched.
#[must_use]
pub fn explain(symbols: &Symbols, traps: &[(u32, Option<u32>)]) -> Vec<String> {
    traps
        .iter()
        .map(|&(pc, vaddr)| {
            let code = symbols.code(pc).unwrap_or_else(|| "no function in the image".into());
            let touched = vaddr.map_or(String::new(), |v| {
                format!("; it touched {v:#010x}{}", symbols.data(v).map_or(String::new(), |d| format!(" ({d})")))
            });
            format!("trapped at {pc:#010x}: {code}{touched}")
        })
        .collect()
}

/// Whether `section` is in memory at run time: an image's metadata sections
/// sit at address 0 and hold symbols no running code can touch.
fn loaded(section: &object::Section<'_, '_>) -> bool {
    use object::ObjectSection as _;
    matches!(section.flags(), object::SectionFlags::Elf { sh_flags, .. } if sh_flags & object::elf::SHF_ALLOC == object::elf::SHF_ALLOC)
}

/// Where the toolchain's copy of the standard library's sources lives.
const STD_SOURCES: &str = "/rustlib/src/rust/library/";

fn hex(word: &str) -> Option<u32> {
    u32::from_str_radix(word.strip_prefix("0x")?, 16).ok()
}

/// A source path from its crate's directory on, as the firmware names one.
fn crate_path(file: &str) -> &str {
    let dir = file.rfind("/src/").and_then(|src| file.get(..src)).and_then(|head| head.rfind('/'));
    dir.and_then(|d| file.get(d.saturating_add(1)..)).unwrap_or(file)
}

#[cfg(test)]
mod tests {
    use super::*;

    const ID_A: &str = "[00000.318 INFO ] identity: fw version=x app_elf_sha256=aaaaaaaaaaaa";
    const ID_B: &str = "[00000.318 INFO ] identity: fw version=x app_elf_sha256=bbbbbbbbbbbb";

    /// Only a trap the image printed is named from it: another image's trap,
    /// and the next boot's crumb of it, are not.
    #[test]
    fn a_trap_is_named_only_from_the_image_that_printed_it() {
        let transcript = [
            ID_B,
            "trap: pc 0x40000001 vaddr ?",
            ID_A,
            "[00000.323 WARN ] [bc] previous panic [trap: pc 0x40000002 vaddr ?] f.rs:1:1: x",
            "[PANIC] panicked at esp-hal/src/exception_handler/mod.rs:41:9:",
            "trap: pc 0x42015c8b vaddr 0x3fc9a46c",
        ]
        .join("\n");
        assert_eq!(traps(&transcript, "aaaaaaaaaaaa"), [(0x4201_5c8b, Some(0x3fc9_a46c))]);
        assert_eq!(traps(&transcript, "bbbbbbbbbbbb"), [(0x4000_0001, None)]);
    }

    #[test]
    fn a_host_path_is_named_from_its_crate() {
        assert_eq!(crate_path("/workspace/esp32-platform/src/stack.rs"), "esp32-platform/src/stack.rs");
        assert_eq!(
            crate_path("/opt/rustup/toolchains/esp/lib/rustlib/src/rust/library/core/src/ptr/mod.rs"),
            "core/src/ptr/mod.rs"
        );
        assert_eq!(crate_path("src/main.rs"), "src/main.rs");
    }

    /// The harness's own binary stands in for an image. It is position
    /// independent, so its load bias comes off the runtime address first.
    #[test]
    #[cfg_attr(miri, ignore = "needs the kernel: the binary's own mapping and its ELF")]
    fn an_address_in_a_function_names_it() {
        static TABLE: [u64; 4] = [1, 2, 3, 4];
        let exe = std::fs::canonicalize(std::env::current_exe().expect("this test's binary")).expect("its path");
        let maps = std::fs::read_to_string("/proc/self/maps").expect("the maps");
        let bias = maps
            .lines()
            .find(|l| l.ends_with(&*exe.to_string_lossy()) && l.split_whitespace().nth(2) == Some("00000000"))
            .and_then(|l| u64::from_str_radix(l.split('-').next()?, 16).ok())
            .expect("the binary's first mapping");
        let here = an_address_in_a_function_names_it as *const () as usize as u64;
        let symbols = Symbols::load(&exe).expect("its symbols");
        let code = symbols.code_at(here - bias).expect("a function");
        assert!(code.contains("an_address_in_a_function_names_it"), "{code}");
        assert!(code.contains("hil/src/symbols.rs:"), "{code}");

        let table = std::hint::black_box(&TABLE).as_ptr() as u64 - bias + 8;
        let data = symbols.data(u32::try_from(table).expect("a low address")).expect("a symbol");
        assert!(data.contains("TABLE+0x8"), "{data}");
        assert_eq!(symbols.data(0), None, "address 0 is in no symbol");
    }

    /// An image's metadata sits at address 0 next to nothing the code can
    /// touch, as `bootloader.NAME` does in esp-bootloader-esp-idf's images.
    #[test]
    #[cfg_attr(miri, ignore = "needs the kernel: addr2line maps the ELF")]
    fn only_a_loaded_symbol_names_an_address() {
        use object::{
            Architecture, BinaryFormat, Endianness, SectionKind, SymbolFlags, SymbolKind, SymbolScope,
            write::{Object, Symbol, SymbolSection},
        };
        let mut elf = Object::new(BinaryFormat::Elf, Architecture::Riscv32, Endianness::Little);
        for (section, name, kind, offset) in
            [(&b".espressif.metadata"[..], "NAME", SectionKind::Other, 0), (b".data", "STATE", SectionKind::Data, 8)]
        {
            let id = elf.add_section(Vec::new(), section.to_vec(), kind);
            let symbol = Symbol {
                name: name.into(),
                value: 0,
                size: 0,
                kind: SymbolKind::Data,
                scope: SymbolScope::Dynamic,
                weak: false,
                section: SymbolSection::Undefined,
                flags: SymbolFlags::None,
            };
            let symbol = elf.add_symbol(symbol);
            elf.append_section_data(id, &[0; 8][..offset], 1);
            elf.add_symbol_data(symbol, id, b"esp-idf", 1);
        }
        let path = std::env::temp_dir().join(format!("esp32-hil-symbols-{}.elf", std::process::id()));
        std::fs::write(&path, elf.write().expect("an ELF")).expect("written");
        let symbols = Symbols::load(&path);
        std::fs::remove_file(&path).expect("removed");
        let symbols = symbols.expect("its symbols");
        assert_eq!(symbols.data(3), None, "NAME covers it, and is not in memory");
        assert_eq!(symbols.data(9).as_deref(), Some("STATE+0x1"));
    }
}
