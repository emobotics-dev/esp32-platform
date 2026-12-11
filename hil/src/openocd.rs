//! Espressif's OpenOCD, over an ESP32-S3's built-in USB-JTAG.
//!
//! The route that needs neither the firmware nor the ROM's USB serial link: a
//! board whose image turned off the USB reset (an ESPHome image did), or whose
//! link to the ROM drops commands, is still reset and written here. probe-rs
//! reaches the same debug unit but faulted on such a board; OpenOCD did not.
//!
//! A core reset over JTAG does not re-enumerate the USB device, so a listener
//! holding the console stays attached through it.

use std::{
    path::{Path, PathBuf},
    process::Command,
};

use crate::{board::RTC_CNTL_OPTION1, flash::FlashConfig};

/// The chip the commands here are written for: `RTC_CNTL_OPTION1` and the
/// `board/esp32s3-builtin.cfg` target are the S3's.
pub const CHIP: &str = "esp32s3";

/// The OpenOCD installation: `$OPENOCD` (the directory holding `bin/` and
/// `share/`), else the newest under Espressif's tools directory.
fn installation() -> Result<PathBuf, String> {
    if let Some(dir) = std::env::var_os("OPENOCD") {
        return Ok(PathBuf::from(dir));
    }
    let root = Path::new("/opt/esp/tools/tools/openocd-esp32");
    let mut versions: Vec<PathBuf> = std::fs::read_dir(root)
        .map_err(|e| format!("no OpenOCD at {}: {e} — set OPENOCD", root.display()))?
        .filter_map(|e| e.ok().map(|e| e.path().join("openocd-esp32")))
        .filter(|p| p.join("bin/openocd").is_file())
        .collect();
    versions.sort();
    versions.pop().ok_or_else(|| format!("no OpenOCD under {} — set OPENOCD", root.display()))
}

/// The arguments selecting the probe at USB `location`, then running `commands`.
#[must_use]
pub fn args(location: &str, commands: &str) -> Vec<String> {
    vec![
        "-c".into(),
        format!("adapter usb location {location}"),
        "-f".into(),
        format!("board/{CHIP}-builtin.cfg"),
        "-c".into(),
        commands.into(),
    ]
}

/// What the restart prints for each core once it is done: its name and state.
const CORE_STATE: &str = "esp32-hil: core";

/// Clear the force-download bit and restart, then report every core's state.
/// `reset run` can leave the cores halted at the reset vector, so a halted one
/// is resumed before the report.
fn restart() -> String {
    format!(
        "mww {RTC_CNTL_OPTION1:#x} 0; reset run; \
         foreach t [target names] {{ if {{[$t curstate] eq \"halted\"}} {{ resume; break }} }}; \
         foreach t [target names] {{ echo \"{CORE_STATE} $t [$t curstate]\" }}; shutdown"
    )
}

/// The cores [`restart`] reported as not running, or an error if it reported none.
fn not_running(log: &str) -> Result<Vec<&str>, String> {
    let states: Vec<&str> = log.lines().filter_map(|l| l.strip_prefix(CORE_STATE)).map(str::trim).collect();
    if states.is_empty() {
        return Err("OpenOCD reported no core state after the restart".into());
    }
    Ok(states.into_iter().filter(|s| !s.ends_with(" running")).collect())
}

/// Restart the application.
#[must_use]
pub fn reset_commands() -> String {
    format!("init; halt; {}", restart())
}

/// Write each `(file, flash offset)`, verify it, and start the app.
#[must_use]
pub fn write_commands(parts: &[(PathBuf, usize)]) -> String {
    use std::fmt::Write;
    let mut c = String::from("init; halt; ");
    for (file, offset) in parts {
        let _ = write!(c, "program_esp {} {offset:#x} verify; ", file.display());
    }
    c.push_str(&restart());
    c
}

/// Where a merged image keeps its partition table, and the shape of an entry.
const PARTITION_TABLE: usize = 0x8000;
const ENTRY_LEN: usize = 32;
const ENTRY_MAGIC: [u8; 2] = [0xAA, 0x50];
const TYPE_APP: u8 = 0x00;

/// The parts of a merged image that `espflash flash` writes too: everything
/// before the first partition (bootloader, partition table), and each app
/// partition up to the image's end. Data partitions are left out: a merged
/// image fills them with 0xFF, and writing that erased the `nvs` an ESP32-S3 keeps
/// its EEBUS identity in, so every write gave the station a new key.
///
/// # Errors
/// If the image has no partition table or no app partition.
pub fn regions(image: &[u8]) -> Result<Vec<(usize, &[u8])>, String> {
    let table = image.get(PARTITION_TABLE..).ok_or("the image ends before its partition table")?;
    let mut partitions = Vec::new();
    for entry in table.as_chunks::<ENTRY_LEN>().0.iter().take_while(|e| e[..2] == ENTRY_MAGIC) {
        let word = |at: usize| u32::from_le_bytes([entry[at], entry[at + 1], entry[at + 2], entry[at + 3]]) as usize;
        partitions.push((entry[2], word(4), word(8)));
    }
    let first = partitions.iter().map(|&(_, offset, _)| offset).min().ok_or("the image has no partition table")?;
    let mut out = vec![(0, &image[..first.min(image.len())])];
    for &(kind, offset, size) in &partitions {
        if kind == TYPE_APP && offset < image.len() {
            out.push((offset, &image[offset..image.len().min(offset + size)]));
        }
    }
    if out.len() == 1 {
        return Err("the image's partition table names no app".into());
    }
    Ok(out)
}

/// Run `commands`; the combined output, or an error naming the first failures.
fn run(serial: &str, commands: &str) -> Result<String, String> {
    let dir = installation()?;
    // By location, not serial: by serial OpenOCD reads the string descriptor of every
    // Espressif probe on the bus, another session's included.
    let location = crate::usb::location(Path::new(crate::usb::DEVICES), serial)?;
    let out = Command::new(dir.join("bin/openocd"))
        .env("OPENOCD_SCRIPTS", dir.join("share/openocd/scripts"))
        .args(args(&location, commands))
        .output()
        .map_err(|e| format!("cannot run OpenOCD: {e}"))?;
    let log = format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    // Shown whole: on a board that needs recovering, OpenOCD's own account is the evidence.
    log.lines().for_each(|l| eprintln!("openocd: {l}"));
    if out.status.success() {
        return Ok(log);
    }
    Err(format!("OpenOCD failed on probe {serial}: {}", errors(&log)))
}

/// Restart the board over JTAG.
///
/// # Errors
/// If OpenOCD cannot be run or reports an error.
pub fn reset(serial: &str) -> Result<(), String> {
    started(serial, &run(serial, &reset_commands())?)
}

/// Whether the restart in `log` left the board running, by OpenOCD's own account.
fn started(serial: &str, log: &str) -> Result<(), String> {
    match not_running(log)?.as_slice() {
        [] => Ok(()),
        cores => Err(format!("OpenOCD restarted probe {serial}, but left it not running: {}", cores.join(", "))),
    }
}

/// What OpenOCD called an error. Its exit status does not say: a batch that
/// ends in `shutdown` exits 0 whatever failed before it.
fn errors(log: &str) -> String {
    log.lines().filter(|l| l.starts_with("Error")).collect::<Vec<_>>().join(" | ")
}

/// Write `elf` to the board over JTAG: the bootloader, partition table and app
/// `espflash` would write, and nothing in between ([`regions`]).
///
/// # Errors
/// If the image cannot be built, or OpenOCD fails or does not verify it.
pub fn write(cfg: &FlashConfig, serial: &str, elf: &Path) -> Result<(), String> {
    let image = std::env::temp_dir().join(format!("esp32-hil-{}-{}.bin", serial.replace(':', ""), std::process::id()));
    let mut cmd = Command::new("espflash");
    cmd.args(["save-image", "--chip", &cfg.chip, "--merge", "--skip-padding"]);
    if let Some(t) = &cfg.partition_table {
        cmd.arg("--partition-table").arg(t);
    }
    if let Some(s) = &cfg.flash_size {
        cmd.args(["--flash-size", s]);
    }
    if let Some(f) = &cfg.flash_freq {
        cmd.args(["--flash-freq", f]);
    }
    let out = cmd.arg(elf).arg(&image).output().map_err(|e| format!("cannot run espflash: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "espflash could not build a merged image of {}: {}",
            elf.display(),
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    let merged = std::fs::read(&image).map_err(|e| format!("cannot read {}: {e}", image.display()));
    let _ = std::fs::remove_file(&image);
    let merged = merged?;
    let mut parts = Vec::new();
    for (i, (offset, bytes)) in regions(&merged)?.into_iter().enumerate() {
        let file = image.with_extension(format!("{i}.bin"));
        std::fs::write(&file, bytes).map_err(|e| format!("cannot write {}: {e}", file.display()))?;
        parts.push((file, offset));
    }
    let result = run(serial, &write_commands(&parts));
    for (file, _) in &parts {
        let _ = std::fs::remove_file(file);
    }
    // OpenOCD exits 0 after `shutdown` even when `program_esp` failed in the batch.
    match result {
        Ok(log) if verified(&log, parts.len()) => started(serial, &log),
        Ok(log) => Err(format!(
            "OpenOCD wrote {} to probe {serial} without verifying it: {}",
            elf.display(),
            log.lines().filter(|l| l.contains("Error") || l.contains("**")).take(4).collect::<Vec<_>>().join(" | ")
        )),
        Err(e) => Err(e),
    }
}

/// Whether `program_esp` vouched for each of `writes`: either it wrote and
/// verified, or its hash check found that part already there and skipped it.
fn verified(log: &str, writes: usize) -> bool {
    log.matches("** Verify OK **").count() + log.matches("** Existing flash content matches **").count() == writes
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The probe is selected before the board config loads: with two ESP32-S3
    /// attached, an unqualified OpenOCD picks one, maybe the wrong one.
    #[test]
    fn the_probe_is_named_before_the_target() {
        let a = args("3-7.1", "init");
        assert_eq!(a[..4], ["-c", "adapter usb location 3-7.1", "-f", "board/esp32s3-builtin.cfg"]);
    }

    /// Halted at the reset vector is what a failed `reset run` leaves, with exit 0.
    #[test]
    fn a_restart_counts_only_with_every_core_running() {
        let ran =
            "esp32-hil: core esp32s3.cpu0 running\nesp32-hil: core esp32s3.cpu1 running\nshutdown command invoked\n";
        assert_eq!(started("m", ran), Ok(()));
        let halted = ran.replace("cpu1 running", "cpu1 halted");
        assert!(started("m", &halted).is_err_and(|e| e.contains("esp32s3.cpu1 halted")), "a halted core is named");
        assert!(started("m", "shutdown command invoked\n").is_err(), "no report is not a running board");
        // A second core the firmware has not started yet cannot be examined; the reset still works.
        assert_eq!(started("m", &format!("Error: [esp32s3.cpu1] Examination failed\n{ran}")), Ok(()));
    }

    /// A reset that left the force-download bit set would land the board in
    /// the ROM, silent, looking like an image that does not boot.
    #[test]
    fn every_reset_clears_the_force_download_bit_first() {
        for c in [reset_commands(), write_commands(&[("/i.bin".into(), 0)])] {
            let clear = c.find("mww 0x6000812c 0").expect("clears the bit");
            assert!(clear < c.find("reset run").expect("resets"), "{c}");
        }
    }

    /// Both of `program_esp`'s verdicts are hash checks; every part needs one.
    #[test]
    fn a_write_counts_only_with_a_verdict_per_part() {
        let ok = "** Programming Finished in 50487 ms **\n** Verify Started **\n** Verify OK **\n";
        let same = "** Verifying existing flash content **\n** Existing flash content matches **\n";
        assert!(verified(&format!("{ok}{same}"), 2));
        assert!(!verified(ok, 2));
        assert!(!verified("** Programming Finished in 50487 ms **\n** Verify Failed **", 1));
        assert!(!verified("** Programming Finished in 50487 ms **", 1));
    }

    #[test]
    fn every_part_is_written_at_its_offset_and_verified() {
        let c = write_commands(&[("/a.bin".into(), 0), ("/b.bin".into(), 0x10000)]);
        assert!(c.contains("program_esp /a.bin 0x0 verify") && c.contains("program_esp /b.bin 0x10000 verify"), "{c}");
    }

    /// The ESP32-S3 layout: `nvs` at 0x9000, `phy_init` at 0xf000, the app at 0x10000.
    fn merged(app_len: usize) -> Vec<u8> {
        let mut image = vec![0xFF; 0x10000 + app_len];
        let entries: [(u8, u8, u32, u32); 3] =
            [(1, 2, 0x9000, 0x6000), (1, 1, 0xf000, 0x1000), (0, 0, 0x10000, 0x80_0000)];
        for (i, (kind, sub, offset, size)) in entries.into_iter().enumerate() {
            let e = &mut image[PARTITION_TABLE + i * ENTRY_LEN..][..ENTRY_LEN];
            e[..4].copy_from_slice(&[0xAA, 0x50, kind, sub]);
            e[4..8].copy_from_slice(&offset.to_le_bytes());
            e[8..12].copy_from_slice(&size.to_le_bytes());
        }
        image
    }

    /// What the firmware keeps in its data partitions survives a write.
    #[test]
    fn the_data_partitions_are_not_written() {
        let image = merged(0x123);
        let parts = regions(&image).expect("regions");
        let spans: Vec<(usize, usize)> = parts.iter().map(|(o, b)| (*o, b.len())).collect();
        assert_eq!(spans, [(0, 0x9000), (0x10000, 0x123)]);
    }

    #[test]
    fn an_image_without_an_app_is_refused() {
        let mut image = merged(0);
        image.truncate(0x10000);
        assert!(regions(&image).is_err());
        assert!(regions(&[0xFF; 0x100]).is_err());
    }
}
