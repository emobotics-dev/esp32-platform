// SPDX-License-Identifier: MIT OR Apache-2.0
//! Writing an image only when the board is not already running it.
//!
//! Boundary: **deciding whether this board needs this image, acting on that,
//! and proving the action took.** Reading the identity fails that sentence
//! ([`crate::board`]).
//!
//! [`ensure_image`] resets, reads what the board is running, writes only if it
//! differs, and **re-verifies afterwards**. A match costs ~6 s against ~15 s
//! for a write, so asking is worth it. It replaces a stamp file, which answers
//! *what do we believe we flashed?* and is wrong whenever a flash went around
//! the guard — [`crate::identity`] argues that at length.
//!
//! The hash is computed here rather than read from the ELF, because the
//! descriptor's `app_elf_sha256` is all-zero in a linked ELF. The premise that
//! `espflash` then computes it over the file and patches it in at flash time
//! is **false for espflash 4.x**: it patches nothing, so the field is still
//! thirty-two zero bytes in the image that reaches the board. Verified by
//! hexdump of `espflash save-image` output — descriptor magic `0xABCD5432` at
//! `0x20`, hash field at `0xb0` all zero.
//!
//! [`ExpectedImage::matched_by`] therefore compares the hash only when the
//! board reports a nonzero one, and says what that costs. Do not restore the
//! unconditional comparison without first checking that a flashed image
//! actually carries a hash.

use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
    time::Duration,
};

use crate::{
    board::{self, Board, Capture},
    identity::{self, Identity},
    listen::{Listener, Source},
    serial::{self, DrainedSource, SerialSource},
    wait,
};

/// The identity an image file *should* produce once it is on a board: the
/// descriptor's two name fields, which `esp32_platform::identity::Line` prints
/// as they are, and the hash of the file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExpectedImage {
    /// The descriptor's `version` field.
    pub version: String,
    /// The descriptor's `project_name` field.
    pub project_name: String,
    /// The leading hex of `sha256` over the ELF file, truncated to the width
    /// the board prints.
    pub sha256_prefix: String,
}

impl ExpectedImage {
    /// Does `have` describe this image?
    ///
    /// Both descriptor fields must agree: `project_name` and `version`.
    ///
    /// # The hash is compared only when the board reports one
    ///
    /// `espflash` 4.x does **not** populate `app_elf_sha256`: in the image it
    /// writes, the descriptor magic is correct at `0x20` and the hash field at
    /// `0xb0` is thirty-two zero bytes. A board therefore reports
    /// `app_elf_sha256=000000000000` truthfully, while [`identity_of_elf`]
    /// computes `sha256` over the ELF *file* — two different things that can
    /// never be equal. Comparing them unconditionally failed every
    /// verification with "flash did not take" on an image that had just been
    /// written correctly (hit independently on ESP32 and ESP32-S3).
    ///
    /// So an all-zero reported hash means *the board has no content hash to
    /// offer*, and the comparison rests on the mark. A **nonzero** hash is
    /// still compared, so this re-tightens by itself if `espflash` starts
    /// patching the field again — no code change needed, and no version sniff.
    ///
    /// The cost, while the field stays zero: two builds of the same commit with
    /// the same dirty state share a mark, and the gate cannot tell them apart.
    #[must_use]
    pub fn matched_by(&self, have: &Identity) -> bool {
        if !have.hash_is_unpatched() && have.sha256_prefix != self.sha256_prefix {
            return false;
        }
        have.project_name == self.project_name && have.version == self.version
    }
}

impl core::fmt::Display for ExpectedImage {
    /// Every field labelled, so a person judging a write sees which one differs.
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "project_name={} version={} app_elf_sha256={}", self.project_name, self.version, self.sha256_prefix)
    }
}

/// How to write an image to this board.
///
/// Everything here is a per-project fact rather than a property of the harness,
/// so it is stated by the caller rather than guessed.
#[derive(Debug, Clone)]
pub struct FlashConfig {
    /// `espflash`'s `--chip`, e.g. `esp32s3`.
    pub chip: String,
    /// `--flash-size`, e.g. `16mb`. `None` leaves espflash's default.
    pub flash_size: Option<String>,
    /// `--flash-freq`.
    ///
    /// Defaults to `80mhz` in [`FlashConfig::usb_jtag`] deliberately: espflash's
    /// own default is 40 MHz, code runs from flash by XIP, and a measurement
    /// must not silently depend on which tool wrote the image.
    pub flash_freq: Option<String>,
    /// `--baud`: how fast espflash talks to the ROM loader while writing.
    ///
    /// Defaults to 921 600 for the same reason `flash_freq` defaults to 80 MHz
    /// — espflash's own default is 115 200, and at that rate a write is minutes
    /// rather than seconds and dominates every edit-test cycle. `None` leaves
    /// espflash's default.
    ///
    /// This is **not** [`crate::config::BoardConfig::baud`], which is the
    /// console rate. On a USB-CDC/JTAG board the write rate is ignored (the
    /// link is USB); on a board behind a serial bridge it is real.
    pub baud: Option<u32>,
    /// `--partition-table`. `None` uses espflash's built-in layout.
    pub partition_table: Option<PathBuf>,
    /// How the image reaches the board.
    pub writer: Writer,
    /// Where the writer keeps its own debug log, when it has one (probe-rs):
    /// a failed write is otherwise left with only the tail of its error.
    pub tool_log: Option<PathBuf>,
    /// Where a failed write leaves the writer's whole stderr: the error
    /// message carries only its last lines.
    pub stderr_log: Option<PathBuf>,
}

/// How an image reaches the board.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Writer {
    /// Over JTAG with probe-rs, the Rust tooling for these chips, through the
    /// probe it names. It needs no serial port, so the capture stays attached.
    ProbeRs { probe: String },
    /// Over the ROM's serial link with espflash, which needs the port to itself.
    /// **Recovery only** on a board with a probe and on every ESP32-S3.
    Espflash,
    /// **Recovery only**, for a bricked board: over JTAG through OpenOCD
    /// ([`crate::openocd`]), the probe named by its USB serial. Never a default.
    OpenOcd { serial: String },
}

impl Writer {
    /// Whether the capture must let go of the console for the write.
    #[must_use]
    pub fn needs_port(&self) -> bool {
        matches!(self, Self::Espflash)
    }
}

/// The rate every board here is written at unless `hil.toml` says otherwise.
///
/// espflash's default is 115 200. Nothing on this rig needs to be that slow,
/// and the difference is minutes per write on a multi-megabyte image — paid on
/// every iteration of a debug cycle.
pub const DEFAULT_WRITE_BAUD: u32 = 921_600;

/// The fastest rate a CP2102N carries, from its datasheet.
pub const CP2102N_MAX_BAUD: u32 = 3_000_000;

impl FlashConfig {
    /// An ESP32-S3 whose USB-Serial-JTAG serial is `mac`, written over that
    /// probe with probe-rs.
    #[must_use]
    pub fn usb_jtag(mac: &str) -> Self {
        Self { writer: Writer::ProbeRs { probe: crate::board::esp_jtag_probe(mac) }, ..Self::esp32s3() }
    }

    /// An ESP32-S3 whose probe is not known: espflash is then the only writer.
    fn esp32s3() -> Self {
        Self {
            chip: "esp32s3".into(),
            flash_size: None,
            flash_freq: Some("80mhz".into()),
            baud: Some(DEFAULT_WRITE_BAUD),
            partition_table: None,
            writer: Writer::Espflash,
            tool_log: None,
            stderr_log: None,
        }
    }

    /// A plain ESP32, same 80 MHz reasoning as above.
    ///
    /// If a freshly written board does not boot, `flash_freq` is the first
    /// thing to try at `40mhz` — espflash's own default, and the safe value for
    /// a flash part that cannot run at 80. That is a one-line `hil.toml` edit
    /// rather than a code change, and the failure is loud: `--ensure-image`
    /// verifies the write took by reading the board back, so a board that does
    /// not come up is reported and not measured.
    #[must_use]
    pub fn esp32() -> Self {
        Self {
            chip: "esp32".into(),
            flash_size: None,
            flash_freq: Some("80mhz".into()),
            baud: Some(DEFAULT_WRITE_BAUD),
            partition_table: None,
            writer: Writer::Espflash,
            tool_log: None,
            stderr_log: None,
        }
    }

    /// An ESP32-S31, written by espflash at the 80 MHz `s31-bsp`'s runner passes.
    #[must_use]
    pub fn esp32s31() -> Self {
        Self { chip: "esp32s31".into(), ..Self::esp32s3() }
    }

    /// Written through a CP2102N, at the fastest rate the bridge carries.
    #[must_use]
    pub fn behind_cp2102n(self) -> Self {
        Self { baud: Some(CP2102N_MAX_BAUD), ..self }
    }

    /// Defaults for a named `espflash` chip, falling back to the ESP32-S3's for
    /// anything this crate has no opinion about — with `chip` set as asked, so
    /// an unknown target is still addressable rather than silently rewritten.
    #[must_use]
    pub fn for_chip(chip: &str) -> Self {
        match chip {
            "esp32" => Self::esp32(),
            "esp32s3" => Self::esp32s3(),
            "esp32s31" => Self::esp32s31(),
            other => Self { chip: other.to_string(), ..Self::esp32s3() },
        }
    }
}

/// What [`ensure_image`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Ensured {
    /// The board already ran the image; nothing was written.
    AlreadyCurrent(Identity),
    /// The image was written and the board then confirmed it, with the reason
    /// the write was spent.
    Flashed { why: String, now: Identity },
}

/// The identity an ELF should produce: its descriptor mark, plus `sha256` of
/// the file truncated to `hash_prefix_len` hex characters.
///
/// `sha256sum` is shelled out to for the same reason `stty` and `espflash` are:
/// the run logic takes no dependencies, and coreutils is already a hard
/// requirement of anything driving a board. (The manifest's three are for
/// parsing a command line and a config file — commodities with obvious crates;
/// a hash is not one of them here, because the tool is already present.)
///
/// # Errors
/// If the file cannot be read, carries no application descriptor, or
/// `sha256sum` cannot be run.
pub fn identity_of_elf(elf: &Path, hash_prefix_len: usize) -> Result<ExpectedImage, String> {
    let bytes = std::fs::read(elf).map_err(|e| format!("cannot read {}: {e}", elf.display()))?;
    let desc = identity::from_elf(&bytes).ok_or_else(|| {
        format!("no esp-idf application descriptor in {} — was it built with the BSP's `app_desc!()`?", elf.display())
    })?;

    let out = Command::new("sha256sum").arg(elf).output().map_err(|e| format!("cannot run sha256sum: {e}"))?;
    if !out.status.success() {
        return Err(format!("sha256sum failed for {}", elf.display()));
    }
    let full = String::from_utf8_lossy(&out.stdout);
    let hex = full.split_whitespace().next().unwrap_or_default();
    let prefix = hex
        .get(..hash_prefix_len)
        .ok_or_else(|| format!("sha256sum gave only {} hex chars for {}", hex.len(), elf.display()))?;

    Ok(ExpectedImage {
        version: desc.version,
        project_name: desc.project_name,
        sha256_prefix: prefix.to_ascii_lowercase(),
    })
}

/// Write `elf` to the board with `cfg`'s writer.
///
/// For [`Writer::Espflash`] the caller must not hold the port: espflash needs it
/// exclusively, and [`Listener::across_reset`] guarantees that.
///
/// # Errors
/// If the writer cannot be run, or reports failure.
pub fn flash_image(cfg: &FlashConfig, port: &str, elf: &Path) -> Result<(), String> {
    match &cfg.writer {
        Writer::ProbeRs { probe } => write_probe_rs(cfg, probe, elf),
        Writer::Espflash => write_espflash(cfg, port, elf),
        Writer::OpenOcd { serial } => crate::openocd::write(cfg, serial, elf),
    }
}

/// probe-rs builds the ESP-IDF image itself (`--binary-format idf`), so no
/// other tool touches it. It reads the flash size from the part.
/// Registers a 240 MHz ESP32-S3 application leaves through probe-rs's reset, under which
/// the flash loader fails (`init` garbage, timeouts, `uninit` code 3) until a power cycle.
/// IDF's `esp_restart_noos` restores both before a reset; (address, mask, value), clock first.
const S3_LOADER_PRECONDITIONS: [(u32, u32, u32); 3] = [
    // SYSTEM_SYSCLK_CONF.SOC_CLK_SEL: the CPU on XTAL, off the PLL.
    (0x600C_0060, 0b11 << 10, 0),
    // RTC_CNTL_DATE.SLAVE_PD: IDF's DEFAULT_LDO_SLAVE, the XTAL setting.
    (0x6000_81FC, 0x3F << 13, 0x7 << 13),
    // RTC_CNTL_OPTIONS0's stall half, which a panicking image can leave set:
    // with it, probe-rs's reset program never runs on a stalled PRO CPU.
    (crate::board::RTC_CNTL_OPTIONS0, crate::board::SW_STALL_C0, 0),
];

fn settled(old: u32, mask: u32, value: u32) -> u32 {
    (old & !mask) | value
}

fn probe_rs_args(command: &str, chip: &str, probe: &str) -> Vec<String> {
    [command, "--chip", chip, "--probe", probe, "--non-interactive"].map(String::from).to_vec()
}

fn run_probe_rs_word(args: &[String]) -> Result<String, String> {
    let out = Command::new("probe-rs").args(args).output().map_err(|e| format!("cannot run probe-rs: {e}"))?;
    if out.status.success() {
        return Ok(String::from_utf8_lossy(&out.stdout).trim().to_owned());
    }
    Err(format!("probe-rs {} failed: {}", args.join(" "), String::from_utf8_lossy(&out.stderr).trim()))
}

/// Where a prepare step's probe-rs call logs, beside the download's `tool_log`:
/// these calls are the first to touch the running core, so they fail first.
fn prepare_log(tool_log: Option<&Path>, op: &str, address: u32) -> Vec<String> {
    tool_log.map_or_else(Vec::new, |log| {
        let mut name = log.as_os_str().to_owned();
        name.push(format!(".prepare-{op}-{address:x}.log"));
        vec!["--log-file".into(), PathBuf::from(name).display().to_string()]
    })
}

/// Put an ESP32-S3 back where its flash loader can run ([`S3_LOADER_PRECONDITIONS`]).
fn prepare_s3_for_loader(chip: &str, probe: &str, tool_log: Option<&Path>) -> Result<(), String> {
    if chip != "esp32s3" {
        return Ok(());
    }
    for (address, mask, value) in S3_LOADER_PRECONDITIONS {
        let mut read = probe_rs_args("read", chip, probe);
        read.extend(prepare_log(tool_log, "read", address));
        read.extend(["--format".into(), "simple-hex".into(), "b32".into(), format!("{address:#x}"), "1".into()]);
        let word = run_probe_rs_word(&read)?;
        let old = u32::from_str_radix(&word, 16)
            .map_err(|e| format!("probe-rs read {address:#x} printed {word:?}, not a word: {e}"))?;
        let new = settled(old, mask, value);
        if new != old {
            let mut write = probe_rs_args("write", chip, probe);
            write.extend(prepare_log(tool_log, "write", address));
            write.extend(["b32".into(), format!("{address:#x}"), format!("{new:#x}")]);
            run_probe_rs_word(&write)?;
        }
    }
    Ok(())
}

fn write_probe_rs(cfg: &FlashConfig, probe: &str, elf: &Path) -> Result<(), String> {
    crate::board::check_probe_rs()?;
    prepare_s3_for_loader(&cfg.chip, probe, cfg.tool_log.as_deref()).map_err(|e| match &cfg.tool_log {
        Some(log) => {
            format!("cannot prepare {probe} for the flash loader: {e}\nprobe-rs's logs: {}.prepare-*", log.display())
        }
        None => format!("cannot prepare {probe} for the flash loader: {e}"),
    })?;
    let mut cmd = Command::new("probe-rs");
    cmd.args(["download", "--chip", &cfg.chip, "--probe", probe, "--non-interactive", "--binary-format", "idf"]);
    if let Some(t) = &cfg.partition_table {
        cmd.arg("--idf-partition-table").arg(t);
    }
    if let Some(f) = &cfg.flash_freq {
        cmd.args(["--idf-flash-freq", f]);
    }
    if let Some(log) = &cfg.tool_log {
        cmd.arg("--log-file").arg(log);
    }
    let written =
        tool_result("probe-rs", cmd.arg(elf), elf, probe, cfg.stderr_log.as_deref()).map_err(|e| match &cfg.tool_log {
            Some(log) => format!("{e}\nprobe-rs's log: {}", log.display()),
            None => e,
        });
    // Whatever probe-rs achieved, it opened the probe: its failure is the one reported.
    written.and(crate::board::after_probe_rs(Some(probe)))
}

fn write_espflash(cfg: &FlashConfig, port: &str, elf: &Path) -> Result<(), String> {
    let mut cmd = Command::new("espflash");
    cmd.args(["flash", "--chip", &cfg.chip, "--port", port, "--non-interactive"]);
    if let Some(t) = &cfg.partition_table {
        cmd.arg("--partition-table").arg(t);
    }
    if let Some(s) = &cfg.flash_size {
        cmd.args(["--flash-size", s]);
    }
    if let Some(f) = &cfg.flash_freq {
        cmd.args(["--flash-freq", f]);
    }
    if let Some(b) = cfg.baud {
        cmd.args(["--baud", &b.to_string()]);
    }
    tool_result("espflash", cmd.arg(elf), elf, port, cfg.stderr_log.as_deref())
}

fn tool_result(
    tool: &str,
    cmd: &mut Command,
    elf: &Path,
    target: &str,
    stderr_log: Option<&Path>,
) -> Result<(), String> {
    let out = cmd.output().map_err(|e| format!("cannot run {tool}: {e}"))?;
    if out.status.success() {
        return Ok(());
    }
    let err = String::from_utf8_lossy(&out.stderr);
    let mut msg = format!(
        "{tool} could not write {} to {target}: {}",
        elf.display(),
        err.lines().rev().take(5).collect::<Vec<_>>().join(" | ")
    );
    if let Some(path) = stderr_log {
        let kept = match fs::write(path, out.stderr.as_slice()) {
            Ok(()) => format!("\n{tool}'s whole stderr: {}", path.display()),
            Err(e) => format!("\ncannot keep {tool}'s stderr in {}: {e}", path.display()),
        };
        msg += &kept;
    }
    Err(msg)
}

/// How many times [`ensure_image`] re-reads the identity after a write.
///
/// The capture taken right after a flash is the one most likely to be holed —
/// the console ring overran in the gap the write itself created — and failing
/// on the first hole is what sent the caller round to flash again, opening the
/// next gap. That loop oscillated across both boards for four consecutive runs
/// without converging, spending a flash cycle each lap.
const VERIFY_TRIES: usize = 3;

/// Make sure `board` is running `elf`, writing it only if it is not.
///
/// `l` must already have been reset by the caller and have had its identity
/// read — this consumes that capture rather than causing a second reset.
///
/// # Errors
/// If the port dies, the write fails, or the board does not report the expected
/// image afterwards. A capture that cannot be trusted is **not** an error here:
/// it is a reason to write the image.
pub fn ensure_image(
    l: &mut Listener<DrainedSource>,
    board: &Board,
    cfg: &FlashConfig,
    elf: &Path,
    capture: &Capture,
    banner: Option<&str>,
    hash_prefix_len: usize,
) -> Result<Ensured, String> {
    let want = identity_of_elf(elf, hash_prefix_len)?;
    let hole = board::console_hole(l);
    let panicked = board::panic_line(l);

    // Every reason to flash, decided before touching anything, so the log says
    // WHY a 40 s write is being spent. Ordered so it says the most useful
    // thing: a holed capture, a panicked board and a board that never booted
    // are all "nothing is proved", and the answer to that is to write the
    // image, not to give up.
    let why = match (capture, hole.as_deref(), panicked.as_deref()) {
        (_, Some(marker), _) => Some(format!("the capture has a hole ({marker}), so nothing is proved")),
        // A panic before the application could name itself leaves an identity
        // we cannot trust — and a firmware that panics on boot is precisely
        // what a fresh image repairs. Reported as the reason so the write is
        // not mistaken for a routine one.
        (Capture::NoIdentity | Capture::NoApplication, _, Some(line)) => {
            Some(format!("the board panicked before naming itself — {line}"))
        }
        (Capture::NoApplication, ..) => {
            Some("the board never reached the application — a bad or erased image".to_string())
        }
        (Capture::NoIdentity, ..) => Some("the board booted but printed no identity".to_string()),
        (Capture::Unreadable(line), ..) => Some(identity::unreadable(line)),
        (Capture::Identified(have), ..) if !want.matched_by(have) => Some(format!("board has {have}, image is {want}")),
        (Capture::Identified(have), ..) => return Ok(Ensured::AlreadyCurrent(have.clone())),
    };
    let why = why.unwrap_or_else(|| "unknown".to_string());

    write(l, board, cfg, elf)?;

    // Verify the write TOOK. A flash that reported success and left the board
    // running something else must not pass silently — that is the failure a
    // stamp file can never detect, and the whole reason for asking the board.
    //
    // Re-capture on a hole rather than failing. This capture is the one MOST
    // likely to be holed of any we take: the ring overran in the gap the flash
    // we just performed created. Failing here is what sent the caller round to
    // flash again, and the next flash opened the next gap — a loop that
    // oscillated across both boards for four consecutive runs without ever
    // converging, spending a flash cycle each lap.
    let (capture, hole) =
        board::read_identity_past_holes(board, l, banner, board::IDENTITY_BUDGET, VERIFY_TRIES, |_, _| {})?;
    board::hole_result("after flashing", hole.as_deref())?;
    match capture {
        Capture::Identified(now) if want.matched_by(&now) => {
            // Only now: a freshly written image that panics on boot is a bad
            // image, and reporting the flash as a success would send the next
            // reader looking at the test instead of at the firmware.
            board::no_panic(l, "after flashing")?;
            Ok(Ensured::Flashed { why, now })
        }
        Capture::Identified(now) => Err(format!(
            "flash did not take: board reports {now}, image is {want}.\n\
             If the marks agree and only the hash differs, `espflash`'s app_elf_sha256 is not \
             sha256 of the ELF file, and this guard's comparison is unsound — do not paper over it."
        )),
        Capture::Unreadable(line) => Err(format!(
            "board {} after flashing {}: {}.\n{}",
            board.id,
            elf.display(),
            identity::unreadable(&line),
            identity::PRODUCER
        )),
        Capture::NoIdentity | Capture::NoApplication => {
            // A panic here says WHY the board did not name itself, which is
            // far more useful than "the image may be bad".
            board::no_panic(l, "after flashing")?;
            Err(format!(
                "board {} did not name itself after flashing {} — the image may be bad",
                board.id,
                elf.display()
            ))
        }
    }
}

/// Write `elf` whatever the board runs, then reset it with `l` attached, so the
/// boot of the new image is observable.
///
/// # Errors
/// If the board does not come back to be written, the write fails, or the port
/// does not return after it.
pub fn write(l: &mut Listener<DrainedSource>, board: &Board, cfg: &FlashConfig, elf: &Path) -> Result<(), String> {
    // The port must be released for espflash, which opens it exclusively.
    let (b, e) = (board.clone(), elf.to_path_buf());
    let cfg = cfg.clone();
    l.across_reset(|| {
        // A board carrying a bad image re-enumerates repeatedly, so espflash
        // must not be pointed at it mid-cycle. The path is stable, so the only
        // question is whether the device is present right now.
        //
        // `openable` is the RIGHT probe here, unlike below: what follows is
        // `espflash`, which wants the port to itself and does not care what the
        // board said beforehand. Discarding those bytes costs nothing. The
        // distinction is the whole rule — a throwaway open is honest in front
        // of a *tool*, and destructive in front of a *reader*.
        wait::until(
            &format!("board {} to be addressable for flashing", b.id),
            board::RETURN_BUDGET,
            board::RETURN_GAP,
            || SerialSource::openable(&b.port),
        )?;
        flash_image(&cfg, &b.port, &e)?;
        // Re-attach WITHOUT resetting. espflash resets the board itself after a
        // write, but that reset happens while nobody holds the port — and the
        // USB-Serial-JTAG discards output with no host attached, so the boot
        // this produces is unobservable. Take the port back first, then reset
        // deliberately below with the listener attached.
        //
        // Opening for real IS the probe. A poll on `SerialSource::openable`
        // here would open and immediately close, and on Linux `cdc_acm` a close
        // discards whatever the open's read URBs fetched — so the poll in front
        // of a reader consumes exactly the boot it is waiting for. A failed
        // open is already the "not back yet" signal.
        serial::open_when_back(&b.port, b.baud, board::RETURN_BUDGET)
            .map_err(|err| format!("board {} after the write: {err}", b.id))
    })?;

    // Now attached, so this boot IS observable — the same ordering the first
    // read relies on. Isolation is not propagated: a caller that verifies
    // compares the content hash, which a stale pre-write boot cannot pass.
    let _ = board::reset_attached(board, l)?;
    Ok(())
}

/// A bounded wait for an arbitrary substring, for callers gating on bring-up.
///
/// # Errors
/// If the marker never appears, or the port dies.
pub fn await_marker<S: Source>(l: &mut Listener<S>, marker: &str, budget: Duration) -> Result<String, String> {
    match l.wait_for_line(marker, budget) {
        crate::listen::Outcome::Matched(line) => Ok(line),
        crate::listen::Outcome::DeadlineExpired => {
            // A panicked board goes quiet, so this deadline is the shape a
            // panic takes if nothing looks for it. Say which it was.
            board::no_panic(l, &format!("waiting for {marker:?}"))?;
            Err(format!("never printed {marker:?} within {budget:?} of a reset — it did not come up"))
        }
        crate::listen::Outcome::SourceFailed(m) => Err(m),
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_prepare_call_logs_beside_the_download_or_not_at_all() {
        let log = std::path::Path::new("out/24-58-7C-E9-32-48-probe-rs.log");
        assert_eq!(
            super::prepare_log(Some(log), "read", 0x600c_0060),
            ["--log-file", "out/24-58-7C-E9-32-48-probe-rs.log.prepare-read-600c0060.log"]
        );
        assert_eq!(super::prepare_log(None, "read", 0x600c_0060), Vec::<String>::new());
    }

    #[test]
    fn a_240_mhz_leftover_is_settled_to_the_xtal_state() {
        let [(_, clk_mask, clk), (_, pd_mask, pd), (_, stall_mask, stall)] = super::S3_LOADER_PRECONDITIONS;
        // Read off a CoreS3 stuck after a 240 MHz image: PLL selected, SLAVE_PD 0.
        assert_eq!(super::settled(0x0000_0400, clk_mask, clk), 0);
        assert_eq!(super::settled(0x0210_1271, pd_mask, pd), 0x0210_f271);
        // A board already there is left as it is.
        assert_eq!(super::settled(0x0210_f271, pd_mask, pd), 0x0210_f271);
        // PRO CPU's stall half, as a boot-time panic left it on 24:58: cleared.
        assert_eq!(super::settled(0x1c00_8008, stall_mask, stall), 0x1c00_8000);
    }

    use super::*;

    fn failing_writer() -> Command {
        let mut cmd = Command::new("sh");
        cmd.args(["-c", "for i in 1 2 3 4 5 6 7 8; do echo line$i >&2; done; exit 1"]);
        cmd
    }

    #[test]
    #[cfg_attr(miri, ignore = "needs the kernel: a real child process")]
    fn a_failed_write_keeps_the_writers_whole_stderr() {
        let dir = std::env::temp_dir().join(format!("hil-stderr-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let log = dir.join("writer-stderr.log");
        let err = tool_result("probe-rs", &mut failing_writer(), Path::new("a.elf"), "probe", Some(&log)).unwrap_err();
        let kept = fs::read_to_string(&log).unwrap();
        fs::remove_dir_all(&dir).unwrap();
        assert_eq!(kept.lines().count(), 8, "{kept}");
        assert!(err.contains("line8 | line7"), "{err}");
        assert!(!err.contains("line1"), "{err}");
        assert!(err.contains(&log.display().to_string()), "{err}");
    }

    #[test]
    #[cfg_attr(miri, ignore = "needs the kernel: a real child process")]
    fn without_a_stderr_log_a_failed_write_reports_only_the_tail() {
        let err = tool_result("probe-rs", &mut failing_writer(), Path::new("a.elf"), "probe", None).unwrap_err();
        assert!(err.contains("line8") && !err.contains("whole stderr"), "{err}");
    }

    fn ident(project_name: &str, version: &str, sha: &str) -> Identity {
        Identity { project_name: project_name.into(), version: version.into(), sha256_prefix: sha.into() }
    }

    /// A build's descriptor: the build mark as its version, the binary as its name.
    fn want_identity() -> ExpectedImage {
        ExpectedImage {
            version: "a30fbf+".into(),
            project_name: "display".into(),
            sha256_prefix: "d862a888b3f7".into(),
        }
    }

    #[test]
    fn a_build_matches_on_its_name_and_mark() {
        assert!(want_identity().matched_by(&ident("display", "a30fbf+", "d862a888b3f7")));
    }

    /// An application's descriptor as read out of its ELF, against the line
    /// the platform prints for that same build.
    #[test]
    fn the_line_the_platform_prints_matches_the_descriptor_of_its_build() {
        let want = ExpectedImage {
            version: "app/main/32s31/9763b272+".into(),
            project_name: "main".into(),
            sha256_prefix: "2f35ee4b0e2b".into(),
        };
        let sha = [0x2f, 0x35, 0xee, 0x4b, 0x0e, 0x2b].into_iter().chain([0; 26]).collect::<Vec<u8>>();
        let line = esp32_platform::identity::Line {
            project_name: "main",
            version: "app/main/32s31/9763b272+",
            app_elf_sha256: sha.as_slice().try_into().expect("32 bytes"),
        };
        let have = identity::from_line(&format!("INFO: {line}")).expect("the platform's line parses");
        assert!(want.matched_by(&have), "board {have}, image {want}");
    }

    /// Captured on an ESP32-S3 running `examples/board_pass`, against that image's
    /// descriptor bytes and the `sha256sum` of its ELF.
    #[test]
    fn a_captured_line_matches_the_descriptor_of_its_image() {
        const CAPTURED: &str =
            "identity: esp32-platform-fw version=platform-fw/32s3/064424d9+ app_elf_sha256=e24b479a311a";
        const ELF_SHA256_PREFIX: &str = "e24b479a311a";
        let desc = identity::from_elf(include_bytes!("../tests/fixtures/appdesc-esp32s3.bin")).expect("a descriptor");
        let want = ExpectedImage {
            version: desc.version,
            project_name: desc.project_name,
            sha256_prefix: ELF_SHA256_PREFIX.into(),
        };
        let have = identity::from_line(CAPTURED).expect("the captured line parses");
        assert!(want.matched_by(&have), "board {have}, image {want}");
    }

    /// A writer that did not patch `app_elf_sha256` leaves zeros on the board,
    /// while this side hashes the ELF file: compared, that never matches.
    #[test]
    fn a_board_reporting_no_hash_matches_on_the_mark_alone() {
        assert!(want_identity().matched_by(&ident("display", "a30fbf+", "000000000000")));
    }

    /// A zero hash relaxes the hash check only, never the mark.
    #[test]
    fn a_zero_hash_does_not_excuse_a_wrong_mark() {
        assert!(!want_identity().matched_by(&ident("display", "deadbee+", "000000000000")));
    }

    #[test]
    fn a_nonzero_hash_is_still_compared() {
        assert!(!want_identity().matched_by(&ident("display", "a30fbf+", "ffffffffffff")));
    }

    /// THE case the hash exists for: same names, different uncommitted edits.
    #[test]
    fn one_mark_with_two_contents_does_not_match() {
        assert!(!want_identity().matched_by(&ident("display", "a30fbf+", "0102030405ff")));
    }

    /// The hash alone must not carry a match: it does not say which program.
    #[test]
    fn one_content_with_two_names_does_not_match() {
        assert!(!want_identity().matched_by(&ident("lvgl", "a30fbf+", "d862a888b3f7")));
    }

    #[test]
    fn one_content_with_two_marks_does_not_match() {
        assert!(!want_identity().matched_by(&ident("display", "b41fcf+", "d862a888b3f7")));
    }

    #[test]
    fn the_expected_image_names_both_halves_when_displayed() {
        let s = want_identity().to_string();
        assert!(s.contains("a30fbf+"), "{s}");
        assert!(s.contains("d862a888b3f7"), "{s}");
    }

    /// Every field is **labelled**, so neither half can be read as the other:
    /// a git mark and a crate version both look plausible after `version=`.
    #[test]
    fn every_field_is_labelled_so_the_shape_cannot_be_misread() {
        let s = want_identity().to_string();
        assert!(s.starts_with("project_name="), "the leading field must say what it is: {s}");
        assert!(s.contains("version=a30fbf+"), "the mark is the descriptor's version here: {s}");
        assert!(s.contains("app_elf_sha256=d862a888b3f7"), "{s}");
    }

    #[test]
    fn a_missing_elf_is_named_in_the_error() {
        let e = identity_of_elf(Path::new("/definitely/not/an/elf"), 12).expect_err("must fail");
        assert!(e.contains("/definitely/not/an/elf"), "the error must name the file: {e}");
    }

    /// A file with no descriptor is refused with an actionable message rather
    /// than yielding an empty mark that would mismatch forever.
    #[test]
    fn a_file_without_a_descriptor_is_refused_with_a_reason() {
        let p = std::env::temp_dir().join(format!("hil-noelf-{}", std::process::id()));
        std::fs::write(&p, b"not an elf, no magic word here").expect("write temp");
        let e = identity_of_elf(&p, 12).expect_err("must fail");
        let _ = std::fs::remove_file(&p);
        assert!(e.contains("app_desc!"), "must say what is missing: {e}");
    }

    #[test]
    fn the_s3_default_pins_the_flash_frequency() {
        // espflash defaults to 40 MHz; code runs from flash by XIP, so a
        // measurement must not depend on which tool wrote the image.
        assert_eq!(FlashConfig::usb_jtag("m").flash_freq.as_deref(), Some("80mhz"));
        assert_eq!(FlashConfig::usb_jtag("m").chip, "esp32s3");
    }

    #[test]
    fn every_default_writes_faster_than_espflashs_115200() {
        // A write left at espflash's default is minutes, and it is paid on
        // every iteration of a debug cycle. Both board defaults must raise it,
        // not just the one whose rig happened to be measured.
        for cfg in [FlashConfig::usb_jtag("m"), FlashConfig::esp32(), FlashConfig::for_chip("esp32s31")] {
            let baud = cfg.baud.expect("a default must pin the write rate");
            assert!(baud > 115_200, "{} writes at espflash's default {baud}", cfg.chip);
        }
    }

    /// The harness must write the same image `cargo run` does on this board,
    /// or a measurement silently depends on which tool flashed it. Both are
    /// 80 MHz on esp32s31.
    #[test]
    fn an_esp32s31_is_written_at_80_mhz() {
        assert_eq!(FlashConfig::esp32s31().chip, "esp32s31");
        assert_eq!(FlashConfig::esp32s31().flash_freq.as_deref(), Some("80mhz"));
    }

    /// An unknown chip stays addressable rather than being silently rewritten
    /// to a board this crate does know — it has no opinion about a board it
    /// does not know.
    #[test]
    fn an_unknown_chip_keeps_its_own_name() {
        assert_eq!(FlashConfig::for_chip("esp32c6").chip, "esp32c6");
    }
}

/// The on-target tier for [`ensure_image`]: the decision that spends a flash.
///
/// # Prerequisite (`conventions/testing.md` §4)
///
/// `#[ignore]`d because it needs **the rig**, plus the image the board runs:
///
/// - `ESP32_HIL_BOARD` — the board's MAC, or a full `/dev/serial/by-id` path;
/// - `ESP32_HIL_IMAGE` — the ELF to ensure. Any image the board can run; the
///   first cycle writes it if it differs, which is what establishes the state
///   the rest of the test is about;
/// - optionally `ESP32_HIL_BANNER`, and `ESP32_HIL_SKIP_RUNS` (default 10).
///
/// ```sh
/// ESP32_HIL_BOARD=1C:DB:D4:BA:83:38 ESP32_HIL_IMAGE=target/…/app \
///   cargo test -- --ignored
/// ```
///
/// # What it catches that a host test cannot
///
/// A subtly wrong comparison does not fail — it **flashes**, correctly-looking,
/// on every run. That costs ~20 s and NOR endurance each time and is invisible
/// unless someone counts. The host suite proves `matched_by` against
/// constructed pairs; it cannot prove that the pair `ensure_image` builds from
/// a real board and a real ELF agrees.
#[cfg(test)]
mod ontarget {
    use std::path::PathBuf;

    use super::{Ensured, ensure_image};
    use crate::{
        board::{
            self, IDENTITY_BUDGET,
            ontarget::{banner, board},
        },
        listen::Listener,
        serial::DrainedSource,
    };

    /// Consecutive `ensure_image` runs on an unchanged image must all skip.
    ///
    /// Cycle 1 may write — that is how the state is established without
    /// requiring the caller to have flashed by hand first. Every cycle after it
    /// must skip, because nothing changed in between. One spurious flash is the
    /// whole defect: it means the comparison is wrong in a way that still
    /// produces a working board, so nothing else will ever complain.
    #[test]
    #[ignore = "needs the rig: ESP32_HIL_BOARD=<MAC> ESP32_HIL_IMAGE=<ELF>"]
    fn an_unchanged_image_is_never_reflashed() {
        let elf = PathBuf::from(
            std::env::var("ESP32_HIL_IMAGE")
                .expect("ESP32_HIL_IMAGE is unset — this tier needs the ELF the board runs"),
        );
        let (b, banner) = (board(), banner());
        let runs: usize = std::env::var("ESP32_HIL_SKIP_RUNS").ok().and_then(|s| s.parse().ok()).unwrap_or(10);
        let cfg = board::ontarget::flash_config();

        let mut flashed = 0;
        for i in 1..=runs {
            let port = DrainedSource::open(&b.port, b.baud).expect("open the board");
            let mut l = Listener::new(port);
            // A reset that could not be isolated makes the identity read
            // below suspect, and a suspect read is what spends a flash — so it
            // fails here rather than being discovered as a spurious write.
            let iso = board::reset_attached(&b, &mut l).unwrap_or_else(|e| panic!("run {i}: reset: {e}"));
            assert_eq!(iso, board::Isolation::Clean, "run {i}: reset not isolated; a stale line may be read");
            let cap = board::read_identity(&mut l, banner.as_deref(), IDENTITY_BUDGET)
                .unwrap_or_else(|e| panic!("run {i}: {e}"));

            // The board decides the comparison width, so read it back rather
            // than assuming: the ELF side truncates to match what the board
            // prints, never the other way round.
            let width = match &cap {
                board::Capture::Identified(id) => id.hash_prefix_len(),
                _ => 12,
            };
            match ensure_image(&mut l, &b, &cfg, &elf, &cap, banner.as_deref(), width)
                .unwrap_or_else(|e| panic!("run {i}: {e}"))
            {
                Ensured::AlreadyCurrent(_) => {}
                Ensured::Flashed { why, .. } => {
                    flashed += 1;
                    assert_eq!(i, 1, "run {i} of {runs} flashed an UNCHANGED image — {why}");
                }
            }
        }
        assert!(flashed <= 1, "{flashed} writes across {runs} runs on one image");
    }
}
