// SPDX-License-Identifier: MIT OR Apache-2.0
//! Addressing a board, resetting it, and reading what it says on the way up.
//!
//! Boundary: **the board as a thing that can be named, restarted and asked what
//! it is.** Deciding whether to flash it fails that sentence
//! ([`crate::flash`]), and so does judging a run ([`crate::gate`]).

use std::{
    path::{Path, PathBuf},
    time::Duration,
};

use crate::{
    identity::{self, Identity},
    listen::{Listener, Outcome, Source},
    markers::{CONSOLE_DROP, CONSOLE_SHED, CONSOLE_TRUNC, CONSOLE_UNREAD, PANIC, ROM_NO_IMAGE},
    serial::{self, CONSOLE_BAUD, ControlLines, ControlPort, DrainedSource, LineControl},
};

/// Ceiling, not an expectation: ~1 s on a healthy ESP32-S3. The wait returns as
/// soon as the port opens, so a generous ceiling is free.
pub const RETURN_BUDGET: Duration = Duration::from_secs(10);

/// How often the absent port is looked for while it is away. See
/// [`crate::wait`] for why this one condition is polled at all.
pub const RETURN_GAP: Duration = Duration::from_millis(50);

/// How long to look for the banner once the identity has not appeared. They are
/// adjacent boot lines, so this is generous.
pub const IDENTITY_GAP: Duration = Duration::from_secs(2);

/// Fail-loud ceiling, not a latency budget: the line goes out early in the
/// boot, so reaching this means none is coming.
///
/// **12 s, not 10.** An ESP32-S3 or bridged ESP32 only ever needed 10 — the identity
/// line goes out in the first fraction of a second on both. A CP2102N board at
/// 115200 baud measured slower: the second-stage bootloader's own chatter is a
/// real fraction of a second before the application says anything, and PSRAM
/// calibration runs before the console is even up. One shared budget across
/// every board this crate knows, so it takes the larger rather than one
/// per-board value plumbed through every call site — a board that only needed
/// 10 s is unharmed by a ceiling of 12: it still returns the moment the line
/// arrives, and a board that is genuinely dead is now reported two seconds
/// later, not incorrectly.
pub const IDENTITY_BUDGET: Duration = Duration::from_secs(12);

/// How long the port must be silent before a reset for the boots either side of
/// it to be separable. Long enough to outlast USB latency and a log burst,
/// short enough to be free on a quiet board.
pub const QUIET_FOR: Duration = Duration::from_millis(150);

/// How long to keep trying to establish that silence before giving up and
/// saying so.
pub const QUIESCE_BUDGET: Duration = Duration::from_secs(3);

/// The `by-id` name Linux gives a CP2102N board's onboard console bridge.
///
/// udev builds it from the USB descriptors, so it is **stable by
/// construction** and names the same board whatever `ttyUSB` number the
/// kernel hands out this time. The CP2102N reports a 32-hex-character serial,
/// which is the board's stable identity for both the path and the lock.
const CP2102N_PREFIX: &str = "/dev/serial/by-id/usb-Silicon_Labs_CP2102N_USB_to_UART_Bridge_Controller_";
const CP2102N_SUFFIX: &str = "-if00-port0";

/// How long `EN` is held low by [`reset_lines_sequence`].
///
/// `esptool`'s own hard reset holds it for 100 ms, and this matches it rather
/// than shortening it: the value is the one every ESP32 board has been reset
/// with for years, so a board that needs longer is a board with a fault worth
/// finding, not a constant worth nudging.
pub const EN_LOW_HOLD: Duration = Duration::from_millis(100);

/// How long the control lines are left idle before `EN` is pulled.
///
/// **Not a race workaround** — a settling time for real hardware. The kernel
/// raises `DTR` and `RTS` when a tty is opened, and `EN` is pulled up through
/// an RC network (order of a millisecond on the usual `10 kΩ`/`100 nF`).
/// Driving the lines idle and pulling `EN` in the same instant would start the
/// reset pulse from an indeterminate level rather than from a known-high one,
/// so the board's *own* charge curve, not this harness, sets how long that
/// takes.
pub const LINE_SETTLE: Duration = Duration::from_millis(20);

/// How long `IO0` stays low after `EN` is released into the downloader:
/// esptool's 50 ms, long enough for the ROM to sample the strap.
pub const IO0_LOW_HOLD: Duration = Duration::from_millis(50);

/// What a ROM prints once its downloader is listening.
pub const ROM_WAITING: &str = "waiting for download";

/// How long a parked or released board has to show where it landed.
pub const LANDING_BUDGET: Duration = IDENTITY_BUDGET;

/// Espressif's USB-Serial-JTAG `VID:PID`, which `probe-rs` prefixes to a
/// probe's serial number: `303a:1001:<MAC>`.
const ESP_JTAG_VID_PID: &str = "303a:1001";

/// The ESP32-S3's `RTC_CNTL_OPTION1`: bit 0 makes the next reset land in the ROM
/// downloader. Every JTAG reset writes it first, or a board parked once stays
/// in the ROM, silent, looking like an image that does not boot.
pub(crate) const RTC_CNTL_OPTION1: u32 = 0x6000_812C;

/// Where a probe-rs reset leaves the board.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Lands {
    /// The application.
    Firmware,
    /// The ROM downloader, answering nothing: a board parked off the network.
    RomLoader,
}

/// The ESP32-S3's `RTC_CNTL_OPTIONS0`, whose bit 31 (`SW_SYS_RST`) resets the
/// whole chip, as esp-hal's `software_reset` does.
pub(crate) const RTC_CNTL_OPTIONS0: u32 = 0x6000_8000;
const SW_SYS_RST: u32 = 1 << 31;
/// `OPTIONS0`'s `SW_STALL_APPCPU_C0` and `SW_STALL_PROCPU_C0`: half of the
/// stall key, which a panicking image can leave set across a system reset.
pub(crate) const SW_STALL_C0: u32 = 0b1111;

fn probe_rs_target(command: &str, chip: &str, probe: Option<&str>) -> Vec<String> {
    let mut a: Vec<String> = vec![command.into(), "--chip".into(), chip.into(), "--non-interactive".into()];
    // Without it, a rig with two probes gets a picker or a guess, and the
    // wrong board is reset.
    if let Some(p) = probe {
        a.extend(["--probe".into(), p.into()]);
    }
    a
}

/// The probe-rs invocations before a reset that lands where `lands` says: on
/// an ESP32-S3 the force-download latch is written, and the chip then resets
/// itself ([`system_reset_s3`]); any other chip gets probe-rs's `reset`.
///
/// # Errors
/// Parking on a chip whose latch this crate does not know.
pub fn probe_rs_reset_plan(chip: &str, probe: Option<&str>, lands: Lands) -> Result<Vec<Vec<String>>, String> {
    if chip == "esp32s3" {
        let latch = if lands == Lands::RomLoader { "1" } else { "0" };
        let mut write = probe_rs_target("write", chip, probe);
        write.extend(["b32".into(), format!("{RTC_CNTL_OPTION1:#x}"), latch.into()]);
        return Ok(vec![write]);
    }
    if lands == Lands::RomLoader {
        return Err(format!("parking over probe-rs is written for the esp32s3, not the {chip}"));
    }
    Ok(vec![probe_rs_target("reset", chip, probe)])
}

/// `RTC_CNTL_OPTIONS0` as it reads, with the chip's reset requested and
/// neither core left stalled after it.
const fn with_system_reset(options0: u32) -> u32 {
    (options0 & !SW_STALL_C0) | SW_SYS_RST
}

/// Reset `chip` over probe-rs, landing where `lands` says.
fn reset_over_probe_rs(id: &str, chip: &str, probe: Option<&str>, lands: Lands) -> Result<(), String> {
    run_probe_rs(id, probe, &probe_rs_reset_plan(chip, probe, lands)?)?;
    if chip == "esp32s3" {
        system_reset_s3(id, probe)?;
    }
    Ok(())
}

/// probe-rs's `reset` halts both cores again after the reset, and the ROM holds
/// an ESP32-S3's app core in reset until an image starts it: a parked chip never
/// does, a crash-looping one only for moments. So the chip resets itself.
fn system_reset_s3(id: &str, probe: Option<&str>) -> Result<(), String> {
    check_probe_rs()?;
    let run = |args: &[String]| {
        std::process::Command::new("probe-rs")
            .args(args)
            .output()
            .map_err(|e| format!("cannot run probe-rs: {e} — is it installed?"))
    };
    let mut read = probe_rs_target("read", "esp32s3", probe);
    read.extend(reset_log_args("read"));
    read.extend(["--format".into(), "simple-hex".into(), "b32".into(), format!("{RTC_CNTL_OPTIONS0:#x}"), "1".into()]);
    let out = run(&read)?;
    let word = String::from_utf8_lossy(&out.stdout).trim().to_owned();
    let Some(options0) = out.status.success().then(|| u32::from_str_radix(&word, 16).ok()).flatten() else {
        let failed = format!(
            "probe-rs read of RTC_CNTL_OPTIONS0 failed on board {id}: {word:?} {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
        // It opened the probe all the same: its failure is the one reported.
        return Err(match after_probe_rs(probe) {
            Ok(()) => failed,
            Err(e) => format!("{failed}\n{e}"),
        });
    };
    let mut write = probe_rs_target("write", "esp32s3", probe);
    write.extend(reset_log_args("write"));
    write.extend(["b32".into(), format!("{RTC_CNTL_OPTIONS0:#x}"), format!("{:#x}", with_system_reset(options0))]);
    let out = run(&write)?;
    // The chip resets under this write, so probe-rs may lose it: where the
    // board lands, which every caller reads next, is what decides.
    if !out.status.success() {
        eprintln!(
            "esp32-hil: note — probe-rs lost board {id} as it reset: {}",
            String::from_utf8_lossy(&out.stderr).lines().last().unwrap_or_default().trim()
        );
    }
    after_probe_rs(probe)
}

/// Put right the control endpoint a probe-rs run leaves wedged on an Espressif
/// USB-JTAG ([`crate::usb`]). Any other probe is left alone.
pub(crate) fn after_probe_rs(probe: Option<&str>) -> Result<(), String> {
    match probe.and_then(|p| p.strip_prefix(ESP_JTAG_VID_PID)).and_then(|p| p.strip_prefix(':')) {
        Some(serial) => crate::usb::complete_a_control_read(serial),
        None => Ok(()),
    }
}

/// Where each probe-rs reset call of this process logs, if anywhere: set once
/// from `--probe-rs-log`, as a run's write log is.
static RESET_LOG: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
static RESET_CALLS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// Have every later probe-rs reset or park call log beside `log`, one file each.
pub fn log_probe_rs_resets(log: PathBuf) {
    let _ = RESET_LOG.set(log);
}

/// `--log-file` for the next call, `<log>.reset-<n>-<command>.log`: a failing
/// call and the one after it are what tell a timeout apart.
fn reset_log_args(command: &str) -> Vec<String> {
    RESET_LOG.get().map_or_else(Vec::new, |log| {
        reset_log_file(log, RESET_CALLS.fetch_add(1, std::sync::atomic::Ordering::Relaxed), command)
    })
}

fn reset_log_file(log: &Path, n: usize, command: &str) -> Vec<String> {
    vec!["--log-file".into(), format!("{}.reset-{n}-{command}.log", log.display())]
}

/// Run a probe-rs reset plan against `probe`.
fn run_probe_rs(id: &str, probe: Option<&str>, plan: &[Vec<String>]) -> Result<(), String> {
    check_probe_rs()?;
    let ran = plan.iter().try_for_each(|args| {
        let out = std::process::Command::new("probe-rs")
            .args(args)
            .args(reset_log_args(&args[0]))
            .output()
            .map_err(|e| format!("cannot run probe-rs: {e} — is it installed?"))?;
        if out.status.success() {
            return Ok(());
        }
        Err(format!("probe-rs {} failed on board {id}: {}", args[0], String::from_utf8_lossy(&out.stderr).trim()))
    });
    // Whatever probe-rs achieved, it opened the probe: its failure is the one reported.
    ran.and(after_probe_rs(probe))
}

/// Park `board` in its ROM downloader, or bring it back to its firmware, with
/// `l` attached, and return the line that shows where it landed.
///
/// A tool's exit status says nothing about where the chip went, so this waits
/// for the board itself: [`ROM_WAITING`] when parked, its identity (or
/// `banner`, for an image without one) when released. A probe keeps the port,
/// and a serial-lines board is driven into the downloader on the port held,
/// so the ROM's lines land in the capture. Only espflash must let go: parked
/// that way, the evidence is espflash's own report of the chip it reached.
///
/// # Errors
/// If the route fails, or the board does not show the landing within
/// [`LANDING_BUDGET`]; the error quotes what it said instead.
pub fn park(
    board: &Board,
    l: &mut Listener<DrainedSource>,
    lands: Lands,
    banner: Option<&str>,
) -> Result<String, String> {
    let _ = barrier(l);
    match &board.reset {
        Reset::ProbeRs { chip, probe } => reset_over_probe_rs(&board.id, chip, probe.as_deref(), lands)?,
        Reset::SerialLines => {
            let held = l
                .source_mut()
                .ok_or_else(|| format!("board {}: the listener has no port — an earlier reconnect failed", board.id))?;
            match lands {
                Lands::RomLoader => download_lines_sequence(held, &board.id)?,
                Lands::Firmware => reset_lines_sequence(held, &board.id)?,
            }
        }
        Reset::Espflash | Reset::OpenOcd { .. } => {
            let mut report = String::new();
            l.across_reset(|| {
                report = park_with_espflash(board, lands)?;
                crate::serial::open_when_back(&board.port, board.baud, RETURN_BUDGET)
            })?;
            if lands == Lands::RomLoader {
                return report
                    .lines()
                    .find(|line| line.contains(ESPFLASH_CHIP))
                    .map(|line| format!("espflash: {}", line.trim()))
                    .ok_or_else(|| format!("board {}: espflash parked it but named no chip: {report:?}", board.id));
            }
        }
    }
    landed(&board.id, l, lands, banner, LANDING_BUDGET)
}

/// What espflash's `board-info` prints once it is talking to the ROM loader.
const ESPFLASH_CHIP: &str = "Chip type:";

/// espflash's park or release; its stdout, for the chip it reports.
fn park_with_espflash(board: &Board, lands: Lands) -> Result<String, String> {
    let mut cmd = std::process::Command::new("espflash");
    if lands == Lands::RomLoader {
        cmd.args(["board-info", "--before", "default-reset", "--after", "no-reset"]);
    } else {
        cmd.arg("reset");
    }
    let out = cmd.args(["--port", &board.port, "--non-interactive"]).output().map_err(|e| format!("espflash: {e}"))?;
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    } else {
        Err(format!(
            "{}: espflash could not park or release it: {}",
            board.port,
            String::from_utf8_lossy(&out.stderr).trim()
        ))
    }
}

/// Wait for the board to show it landed where `lands` says.
fn landed<S: Source>(
    id: &str,
    l: &mut Listener<S>,
    lands: Lands,
    banner: Option<&str>,
    budget: Duration,
) -> Result<String, String> {
    let said = |l: &Listener<S>| {
        let all = String::from_utf8_lossy(l.fresh_bytes()).into_owned();
        let tail: Vec<&str> = all.lines().rev().take(6).collect();
        tail.into_iter().rev().collect::<Vec<_>>().join("\n")
    };
    match lands {
        Lands::RomLoader => match l.wait_for_line(ROM_WAITING, budget) {
            Outcome::Matched(line) => Ok(line),
            Outcome::DeadlineExpired => {
                Err(format!("board {id}: not parked — no `{ROM_WAITING}` within {budget:?}; it said: {:?}", said(l)))
            }
            Outcome::SourceFailed(m) => Err(m),
        },
        Lands::Firmware => match read_identity(l, banner, budget)? {
            Capture::Identified(who) => Ok(who.to_string()),
            Capture::Unreadable(line) => Ok(line),
            Capture::NoIdentity if banner.is_some() => Ok(format!("banner {:?}", banner.unwrap_or_default())),
            other => Err(format!(
                "board {id}: not released — {other:?} within {budget:?}{}; it said: {:?}",
                if banner.is_none() { " (an image without an identity needs a banner)" } else { "" },
                said(l)
            )),
        },
    }
}

/// probe-rs's `--probe` for the ESP32-S3 whose USB-Serial-JTAG serial is `mac`.
#[must_use]
pub fn esp_jtag_probe(mac: &str) -> String {
    format!("{ESP_JTAG_VID_PID}:{mac}")
}

/// The oldest `probe-rs` whose CLI contract this relies on (`reset --chip
/// --non-interactive --probe`). A subprocess cannot be pinned in `Cargo.toml`.
///
/// Checked because failure is otherwise **silent**: an older CLI hangs on an
/// interactive probe picker, or resets whichever board it chose.
pub const PROBE_RS_MIN: (u32, u32) = (0, 32);

/// The `major.minor` from a `probe-rs --version` banner, e.g.
/// `probe-rs 0.32.0 (git commit: crates.io)`.
fn parse_probe_rs_version(banner: &str) -> Option<(u32, u32)> {
    let ver = banner.split_whitespace().find(|t| t.chars().next().is_some_and(|c| c.is_ascii_digit()))?;
    let mut parts = ver.split('.');
    Some((parts.next()?.parse().ok()?, parts.next()?.parse().ok()?))
}

/// Verify the installed `probe-rs` is new enough, once per process.
///
/// # Errors
/// If `probe-rs` cannot be run, its version cannot be read, or it is older than
/// [`PROBE_RS_MIN`].
pub(crate) fn check_probe_rs() -> Result<(), String> {
    static CHECKED: std::sync::OnceLock<Result<(), String>> = std::sync::OnceLock::new();
    CHECKED
        .get_or_init(|| {
            let out = std::process::Command::new("probe-rs")
                .arg("--version")
                .output()
                .map_err(|e| format!("cannot run probe-rs: {e} — is it installed?"))?;
            let banner = String::from_utf8_lossy(&out.stdout);
            let got = parse_probe_rs_version(&banner)
                .ok_or_else(|| format!("could not read a version out of `probe-rs --version`: {banner:?}"))?;
            if got < PROBE_RS_MIN {
                return Err(format!(
                    "probe-rs {}.{} is too old: this needs at least {}.{} for `--non-interactive` \
                     and `--probe` selection.\nWithout them a reset can sit on an interactive \
                     picker, or restart the wrong board on a rig with several probes.",
                    got.0, got.1, PROBE_RS_MIN.0, PROBE_RS_MIN.1
                ));
            }
            Ok(())
        })
        .clone()
}

/// How a board is restarted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Reset {
    /// Over JTAG, through the `probe-rs` CLI — the ESP32-S3 default. Goes through
    /// the chip's debug unit, so it does not depend on the serial adapter
    /// honouring RTS/DTR. A subprocess because the `probe-rs` *library* carries
    /// no Espressif targets (see `Cargo.toml`); version-pinned by
    /// [`PROBE_RS_MIN`].
    ///
    /// The ESP32-S31 also exposes a native USB-Serial-JTAG, so a CP2102N board
    /// wired to it can use this route too — but it is **not the default there
    /// and not assumed to work**: `probe-rs` gained ESP32-S3 support long
    /// before it will have the S31's, so on that board this is opt-in per
    /// board in `hil.toml` and fails loudly if the CLI does not know the chip.
    ProbeRs {
        chip: String,
        /// `VID:PID:Serial`. **Load-bearing on a rig with more than one
        /// probe**: unqualified, `probe-rs reset` prompts or picks, so
        /// it can restart somebody else's board. Derived from the MAC
        /// for a board named by MAC ([`esp_jtag_probe`]).
        probe: Option<String>,
    },
    /// Over the serial port's `RTS`/`DTR` lines, driven **in this process** on
    /// the descriptor already held. The default for a board with no debug
    /// probe — which includes every CP2102N board, whose console bridge cannot carry
    /// JTAG at all.
    ///
    /// `espflash reset` pulses the same lines, but as a subprocess it needs the
    /// tty to itself — so [`Reset::Espflash`] must release the port and re-open
    /// into a boot already under way, and the kernel submits no read URBs while
    /// it is closed. That window is exactly the boot. On an ESP32-S3 releasing is
    /// unavoidable; behind a USB-serial bridge it is not, because the bridge is a
    /// **separate chip from the `SoC`** — a CP2102N, a CH340 — and does not
    /// reset with it, so the fd stays valid throughout. That makes this route
    /// strictly better than the alternatives: the capture spans the entire boot
    /// with no gap at all.
    ///
    /// Assumes the standard `esptool` auto-reset circuit (`RTS`→`EN`,
    /// `DTR`→`IO0`, mutually cancelling). If a board lacks it the pulse does
    /// nothing and the board keeps running, which surfaces as "never reached
    /// the application" rather than as a silent pass; `reset = "espflash"` is
    /// the escape hatch.
    SerialLines,
    /// Over the serial port's control lines, through `espflash`.
    ///
    /// Worth keeping as the **recovery** route on a board that normally resets
    /// over JTAG: driving the tty's control lines is independent of the debug
    /// unit, so it still works when that does not — probe-rs 0.30 times out
    /// resetting an Xtensa target while its probe enumeration is fine.
    ///
    /// That independence is against the *debug unit* only. It is **not** a
    /// second path to a [`Reset::SerialLines`] board: those are the same two
    /// lines driven from a subprocess instead of in-process, which is also why
    /// this one alone inherits the attach-after-reset race.
    Espflash,
    /// **Recovery only**, for a bricked board: over JTAG through Espressif's
    /// OpenOCD ([`crate::openocd`]), the probe named by its USB serial. Never a
    /// default; [`Reset::ProbeRs`] is the reset for every board with a probe.
    OpenOcd { serial: String },
}

/// A board, addressed by something stable.
#[derive(Debug, Clone)]
pub struct Board {
    /// The stable identity used for the lock — a MAC or an adapter serial,
    /// **never** a `ttyACM` index, which renumbers on replug.
    pub id: String,
    /// The device path. Kept whole rather than re-derived, because it does not
    /// change across a reset: only its availability does.
    pub port: String,
    pub baud: u32,
    pub reset: Reset,
}

impl Board {
    /// An ESP32-S3 over its native USB-Serial-JTAG, addressed by MAC.
    ///
    /// udev maintains this symlink, so it is **stable by construction**: it
    /// survives the re-enumeration a reset causes and names the same board
    /// whatever `ttyACM` number the kernel hands out this time. That removes a
    /// class of defect rather than guarding against it — there is nothing to
    /// re-resolve after a reset and therefore nothing to forget.
    #[must_use]
    pub fn usb_jtag(mac: &str) -> Self {
        Self {
            id: mac.to_string(),
            port: format!("/dev/serial/by-id/usb-Espressif_USB_JTAG_serial_debug_unit_{mac}-if00"),
            baud: 1_000_000,
            reset: Reset::ProbeRs {
                chip: "esp32s3".into(),
                // The USB-Serial-JTAG's probe serial is the MAC, and Espressif's
                // VID:PID is fixed — so the probe can be named exactly without
                // asking the config for something it already knows.
                probe: Some(esp_jtag_probe(mac)),
            },
        }
    }

    /// A CP2102N board over its onboard CP2102N console, addressed by adapter serial.
    ///
    /// udev maintains this symlink, so it is **stable by construction**: it
    /// names the same board whatever `ttyUSB` number the kernel hands out.
    /// Unlike a board behind an arbitrary bridge, a CP2102N board's console chip is
    /// fixed on the dev board, so its `by-id` name has exactly one shape and
    /// deriving it from one fact is safe — the lock key and the path cannot
    /// disagree, because there is only one of them.
    ///
    /// Baud is [`CONSOLE_BAUD`], which is what the BSP brings UART0 up at.
    #[must_use]
    pub fn cp2102n(adapter_serial: &str) -> Self {
        Self {
            id: adapter_serial.to_string(),
            port: format!("{CP2102N_PREFIX}{adapter_serial}{CP2102N_SUFFIX}"),
            baud: CONSOLE_BAUD,
            // The bridge is a separate chip, so the held-line reset is both
            // available and strictly better than any route that lets go.
            reset: Reset::SerialLines,
        }
    }

    /// A board at an explicit port — for anything whose `by-id` name this crate
    /// does not construct (an ESP32 behind its USB-serial bridge, a bench
    /// adapter). `id` must still be stable; the lock refuses a tty path.
    ///
    /// The port is **not** derived from an adapter serial the way
    /// [`Board::usb_jtag`] derives one from a MAC, and that is deliberate: a
    /// ESP32-S3's bridge is on the die and its `by-id` name has exactly one
    /// shape, whereas vendors ship ESP32 boards behind more than one
    /// USB-serial chip — a 1a86 (CH-series) on this bench, a CP2104 elsewhere —
    /// which produce different names for identical hardware.
    /// Guessing which would be a rule that is right until it is silently wrong,
    /// so the port is stated.
    ///
    /// A board with no debug probe resets over its serial control lines, so
    /// this defaults to [`Reset::SerialLines`] — driven from the held
    /// descriptor, not by releasing the port to `espflash`. Override `reset`
    /// for a board that has a probe but a non-derivable port name.
    #[must_use]
    pub fn at_port(id: &str, port: &str, baud: u32) -> Self {
        Self { id: id.to_string(), port: port.to_string(), baud, reset: Reset::SerialLines }
    }
}

/// Release `EN` with `IO0` held low, as esptool does, so the chip comes up in
/// its ROM downloader. Driven on the held port, so the ROM's lines are captured.
///
/// # Errors
/// If a line cannot be driven.
pub fn download_lines_sequence<T: LineControl>(lines: &T, id: &str) -> Result<(), String> {
    let step = |want: ControlLines, what: &str| {
        lines.set_control_lines(want).map_err(|e| format!("board {id}: cannot {what}: {e}"))
    };
    step(ControlLines::IDLE, "release the reset lines")?;
    std::thread::sleep(LINE_SETTLE);
    step(ControlLines::RESET, "pull EN low")?;
    std::thread::sleep(EN_LOW_HOLD);
    step(ControlLines::DOWNLOAD, "release EN with IO0 low")?;
    std::thread::sleep(IO0_LOW_HOLD);
    step(ControlLines::IDLE, "release IO0")?;
    Ok(())
}

/// Pulse `EN` low and release it, leaving `IO0` high so the chip boots the
/// **application** rather than the ROM downloader.
///
/// Split out from [`hard_reset`] and generic over [`LineControl`] so the
/// sequence can be proven on the host: the ioctl either works or returns
/// `EINVAL`, but the *order* is the part that can be plausibly wrong in a way
/// that costs a bench session — assert `DTR` at the wrong moment and the board
/// comes up in download mode, silent, looking exactly like an image that does
/// not boot.
///
/// # Errors
/// If a line cannot be driven — the descriptor is not a tty, typically.
pub fn reset_lines_sequence<T: LineControl>(lines: &T, id: &str) -> Result<(), String> {
    let step = |want: ControlLines, what: &str| {
        lines.set_control_lines(want).map_err(|e| {
            format!(
                "board {id}: cannot {what}: {e}\n\
                 This resets the board by pulsing the tty's RTS line. If the port is not a real \
                 serial device, set `reset = \"espflash\"` for this board in hil.toml."
            )
        })
    };
    // A known-idle start: the kernel raises both lines when the port is opened,
    // and on the cancelling circuit that leaves EN high but says nothing about
    // how long it has been there.
    step(ControlLines::IDLE, "release the reset lines")?;
    std::thread::sleep(LINE_SETTLE);
    step(ControlLines::RESET, "pull EN low")?;
    std::thread::sleep(EN_LOW_HOLD);
    step(ControlLines::IDLE, "release EN")?;
    Ok(())
}

/// Restart the chip, by whichever route [`Board::reset`] names.
///
/// A **hardware** reset, not a console command: the latter needs firmware alive
/// to read it, which is exactly what a recovery path cannot assume. Not
/// `esptool` either — it is a Python module and is often absent where the Rust
/// tooling is installed.
///
/// The caller must not hold the port for [`Reset::Espflash`], which opens it
/// exclusively; [`Listener::across_reset`] enforces that.
///
/// **No route falls back to another.** A board resets the way it is configured
/// to, or the run fails saying so. Quietly retrying a failed JTAG reset over
/// the control lines would hide a dead probe behind a board that still comes
/// up, which is the kind of "works more often now" that costs an afternoon
/// later. Prefer JTAG wherever a probe exists — that is a default, not a
/// fallback.
///
/// # Errors
/// If the reset tool cannot be run, or reports failure.
pub fn hard_reset(board: &Board) -> Result<(), String> {
    let (prog, args) = match &board.reset {
        // No subprocess at all: open a control-only handle and pulse the lines.
        // This is the detached form; `reset_attached` uses the port it is
        // already holding instead, which is the one worth having.
        Reset::SerialLines => {
            let lines = ControlPort::open(&board.port).map_err(|e| format!("board {}: {e}", board.id))?;
            return reset_lines_sequence(&lines, &board.id);
        }
        Reset::ProbeRs { chip, probe } => {
            return reset_over_probe_rs(&board.id, chip, probe.as_deref(), Lands::Firmware);
        }
        Reset::OpenOcd { serial } => return crate::openocd::reset(serial),
        Reset::Espflash => (
            "espflash",
            vec![
                "reset".into(),
                "--port".into(),
                board.port.clone(),
                "--after".into(),
                "hard-reset".into(),
                "--non-interactive".into(),
            ],
        ),
    };
    let out = std::process::Command::new(prog)
        .args(&args)
        .output()
        .map_err(|e| format!("cannot run {prog}: {e} — is it installed?"))?;
    if out.status.success() {
        Ok(())
    } else {
        Err(format!("{prog} could not reset board {}: {}", board.id, String::from_utf8_lossy(&out.stderr).trim()))
    }
}

/// Reset `board` while a listener stays attached, where the route allows it.
///
/// The ESP32-S3's USB-Serial-JTAG **discards output when no host is reading**,
/// and the identity goes out at ~0.3 s of uptime — so resetting and *then*
/// opening misses it (measured: 0 bytes from a board that was printing).
///
/// [`Reset::ProbeRs`] removes that rather than racing it: a JTAG reset does not
/// re-enumerate the USB device, so the fd survives it. [`Reset::SerialLines`]
/// removes it a second way for a board with no probe — the lines are pulsed on
/// the descriptor already held, and an external bridge does not reset with the
/// ESP32. [`Reset::Espflash`] is the only route that must let go, and inherits
/// the race; hence the other two are the defaults wherever they apply.
///
/// # This is the one place a capture boundary is drawn
///
/// Every reset this function performs also calls `Listener::begin_capture`,
/// at the same point — right after quiescing, right before the physical
/// reset — that it already calls [`Listener::discard_backlog`]. That used to
/// be a caller's job, paired by hand at each of three call sites; two got the
/// timing wrong (`begin_capture` called *before* this function, so `quiesce`'s
/// own read could still land bytes from the old boot on the wrong side of the
/// boundary) and one call — the very first reset of a run — never called it at
/// all, so [`console_hole`] silently fell back to scanning the whole
/// transcript for exactly the capture that mattered most. Both classes of bug
/// are closed by owning the boundary here: there is now exactly one place that
/// decides where a fresh capture starts, and it is the same place that decides
/// where a fresh boot starts.
///
/// # Errors
/// If the reset fails, or (on the espflash path) the board never comes back.
pub fn reset_attached(board: &Board, l: &mut Listener<DrainedSource>) -> Result<Isolation, String> {
    let isolation = barrier(l);
    match &board.reset {
        // The port is NOT released: that is the whole point.
        Reset::ProbeRs { .. } | Reset::OpenOcd { .. } => hard_reset(board),
        Reset::SerialLines => {
            // Held, so the lines are driven through the capture rather than
            // around it. `None` means a previous reconnect failed, which is a
            // hard error and not something to reset around.
            let held = l
                .source_mut()
                .ok_or_else(|| format!("board {}: the listener has no port — an earlier reconnect failed", board.id))?;
            reset_lines_sequence(held, &board.id)
        }
        Reset::Espflash => l.across_reset(|| reset_and_reopen(board)),
    }?;
    Ok(isolation)
}

/// [`reset_attached`] through the firmware's own console: `verb` is sent on the
/// port already held, for the software reset a firmware performs, which no
/// hardware route exercises. A software reset keeps the USB device, so the
/// capture does not let go, as on [`Reset::ProbeRs`].
///
/// # Errors
/// If the listener has no port, or the verb cannot be written.
pub fn console_reset_attached(
    board: &Board,
    l: &mut Listener<DrainedSource>,
    verb: &[u8],
) -> Result<Isolation, String> {
    let isolation = barrier(l);
    let held = l
        .source_mut()
        .ok_or_else(|| format!("board {}: the listener has no port — an earlier reconnect failed", board.id))?;
    held.send(verb).map_err(|e| format!("board {}: cannot send the reset verb {verb:?}: {e}", board.id))?;
    Ok(isolation)
}

/// Silence FIRST, then the barrier, then the reset. The order is the whole
/// guarantee: a barrier drawn without silence still lets in-flight bytes from
/// the old boot land behind it, and one drawn *after* the reset would discard
/// the identity this reset exists to read.
fn barrier(l: &mut Listener<DrainedSource>) -> Isolation {
    let isolation = if l.quiesce(QUIET_FOR, QUIESCE_BUDGET) { Isolation::Clean } else { Isolation::Chatty };
    l.discard_backlog();
    l.begin_capture();
    isolation
}

/// Reset `board` and come back with an open port on the other side of it.
///
/// **Not how a driver starts.** Open first, attach a [`Listener`], and reset
/// through [`reset_attached`] — on a route that never releases the port there
/// is no re-enumeration to attach at, so resetting first loses the whole boot.
/// This is for the `espflash` route, which must let go, and for re-attaching
/// after a flash.
///
/// What a blind `sleep 2` stands in for, each step able to fail by name. The
/// wait is needed whichever route reset the board: the ESP32-S3's
/// USB-Serial-JTAG resets *with the chip*, so the endpoint disappears even for
/// a JTAG reset that never touched the tty.
///
/// Read that as scoped to the callers here — the ones that have **let go** of
/// the port. Holding it is a different case and the opposite one: measured
/// 2026-08-25, an ESP32-S3's identity is captured straight through a `probe-rs`
/// reset on a descriptor opened before it, which is what [`reset_attached`]
/// relies on and why it does not come this way.
///
/// **Opening for real is the probe.** A throwaway
/// [`crate::serial::SerialSource::openable`] poll would discard what its own
/// read URBs fetched — the boot being waited for — and a failed open is
/// already the "not back yet" signal. A board behind an external bridge never
/// leaves at all, so the wait simply returns at once.
///
/// # Errors
/// If the reset fails, or the device never comes back.
pub fn reset_and_reopen(board: &Board) -> Result<DrainedSource, String> {
    hard_reset(board)?;
    // The PATH does not change across a reset — only its availability does — so
    // this waits for the device to come back rather than for a new name.
    serial::open_when_back(&board.port, board.baud, RETURN_BUDGET).map_err(|e| format!("board {}: {e}", board.id))
}

/// Whether the boot a reset caused can be told apart from the one before it.
///
/// `#[must_use]` because ignoring it is the bug: a caller that drops this has
/// silently accepted that its waits may match the previous boot.
#[must_use]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Isolation {
    /// The port fell silent before the reset, so nothing from the previous boot
    /// is buffered or in flight: every later match is from this boot.
    Clean,
    /// The board never stopped talking, so a wait may still match output from
    /// before the reset. Harmless for an identity (a stale one is caught by its
    /// hash) but **not** for `--until`, where it turns a miss into a false
    /// pass.
    Chatty,
}

/// What a capture of a board's boot told us about the image on it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Capture {
    /// The board booted and named itself.
    Identified(Identity),
    /// The board booted but printed no usable identity — an image built without
    /// `app_desc!`, or one predating the identity line. A caller **may** act on
    /// this: flash it.
    NoIdentity,
    /// The board printed an identity line, but not in the shape
    /// `esp32_platform::identity::Line` prints. Carries the line.
    Unreadable(String),
    /// The banner never appeared, so the board never reached the application. A
    /// caller may **not** treat this as "old image": nothing was observed, and
    /// a bad image, a board held in the bootloader and a broken capture all
    /// look like this.
    ///
    /// Produced when a banner was supplied and never seen, or at once when the
    /// ROM itself reports that it found no image — see [`read_identity`].
    NoApplication,
}

/// Read the identity a board prints **at boot**, after a reset the caller
/// controls.
///
/// The reset has to be ours: the line goes out in the first fraction of a
/// second, so the only way to be listening is to have caused the restart. A
/// board that booted an hour ago cannot be asked this way.
///
/// `banner` is a substring the application prints, used **only** to tell "never
/// reached the application" apart from "this image carries no identity". With
/// `None` the two collapse into [`Capture::NoIdentity`] rather than being
/// guessed at.
///
/// The ROM's "no image" line ([`ROM_NO_IMAGE`]) ends the wait at once as
/// [`Capture::NoApplication`], with or without a banner: it is the board's own
/// statement, so a slow but healthy boot still has the whole `budget`.
///
/// **The identity is waited for first**, because `console::install` prints it
/// *before* the application prints anything — so the banner is the later line.
/// Waiting on the banner first would advance
/// [`Listener::wait_for_line`]'s cursor past the identity, which could then
/// never be found. The banner fallback stays exact because the cursor only
/// advances on a match.
///
/// # Errors
/// Only a dead *port* is an error, because waiting longer cannot help that. A
/// missing identity is a [`Capture`], not a failure.
pub fn read_identity<S: Source>(
    l: &mut Listener<S>,
    banner: Option<&str>,
    budget: Duration,
) -> Result<Capture, String> {
    match l.wait_for_line_of(&[identity::MARKER, ROM_NO_IMAGE], budget) {
        // The ROM's own verdict: no wait, however long, produces an application.
        Outcome::Matched(line) if !line.contains(identity::MARKER) => Ok(Capture::NoApplication),
        Outcome::Matched(line) => Ok(identity::from_line(&line).map_or(Capture::Unreadable(line), Capture::Identified)),
        // No identity. A banner is what distinguishes "booted, but this image
        // cannot say what it is" from "never got as far as the application".
        Outcome::DeadlineExpired => match banner {
            None => Ok(Capture::NoIdentity),
            Some(b) => match l.wait_for_line(b, IDENTITY_GAP) {
                Outcome::Matched(_) => Ok(Capture::NoIdentity),
                Outcome::DeadlineExpired => Ok(Capture::NoApplication),
                Outcome::SourceFailed(m) => Err(m),
            },
        },
        Outcome::SourceFailed(m) => Err(m),
    }
}

/// Did the board's console ring overrun during this capture?
///
/// The ring is overwrite-**oldest**, so an overrun destroys the earliest output
/// — the identity line — which looks exactly like an image that carries no
/// identity at all. The firmware marks the loss on a path that cannot itself be
/// lost, so this is evidence rather than inference. Returns the marker line so
/// a caller can quote it.
#[must_use]
pub fn console_hole<S: Source>(l: &Listener<S>) -> Option<String> {
    let hay = String::from_utf8_lossy(l.fresh_bytes());
    let at = [CONSOLE_DROP, CONSOLE_SHED, CONSOLE_UNREAD].iter().filter_map(|m| hay.find(m)).min()?;
    Some(hay[at..].lines().next().unwrap_or_default().trim().to_string())
}

/// The ROM's line saying flash holds no image it can start, if this capture has one.
#[must_use]
pub fn no_image_line<S: Source>(l: &Listener<S>) -> Option<String> {
    first_marker_line(l, ROM_NO_IMAGE)
}

/// Did the firmware panic during this capture?
///
/// The panic handler writes [`PANIC`] and flushes synchronously before
/// resetting, so unlike most last words this one reliably reaches the wire. A
/// panicked board still *looks* alive to a capture — it simply stops saying
/// anything new — so without this a run that died would be reported as a
/// timeout, sending the next reader at the budget instead of at the panic.
///
/// Returns the marker line, which carries the panic message and location.
#[must_use]
pub fn panic_line<S: Source>(l: &Listener<S>) -> Option<String> {
    let hay = String::from_utf8_lossy(l.fresh_bytes());
    let at = hay.find(PANIC)?;
    let mut lines = hay[at..].lines();
    let first = lines.next().unwrap_or(PANIC).trim_end();

    // `on_panic` emits one `writeln!("[PANIC] {info}")`, but a `PanicInfo`
    // renders as TWO lines — `panicked at <file>:<line>:<col>:` and then the
    // message. Returning only the first would quote the location and drop the
    // half a person actually reads, which is what happened on the rig: the
    // report said `[PANIC] panicked at examples/console_panic.rs:71:5:` and
    // said nothing about why.
    //
    // Keyed on the trailing colon rather than "always take two lines": that
    // colon is what marks the location line as introducing a message, so a
    // single-line panic does not swallow whatever unrelated output follows it.
    if first.ends_with(':')
        && let Some(msg) = lines.next()
    {
        let msg = msg.trim();
        if !msg.is_empty() {
            return Some(format!("{first} {msg}"));
        }
    }
    Some(first.trim().to_string())
}

/// The first line carrying `marker` within the CURRENT capture, trimmed. A
/// shared helper so a hole and a panic are found the same way rather than by
/// two near-identical scans — and so both respect the same capture boundary.
///
/// `fresh_bytes`, not `bytes`: this judges the CURRENT capture. Scanning the
/// whole transcript made a hole permanent — once one boot overran, every later
/// check found the same marker, so re-reading could never clear it and a retry
/// was inert. [`reset_attached`] is what draws that boundary now, on every
/// reset it performs — a caller that reads a board without going through it
/// (there is currently no such caller) would see the whole capture, exactly as
/// before. The same reasoning applies to a panic: a marker left over from a
/// boot [`reset_attached`] explicitly excluded must not condemn the boot after
/// it, or a retry past a panicked boot could never clear the report either.
///
/// Scans the raw bytes rather than [`Listener::lines`]: a panic is routinely
/// the last thing on the wire and may never get its newline, and this must
/// still find it.
fn first_marker_line<S: Source>(l: &Listener<S>, marker: &str) -> Option<String> {
    let hay = String::from_utf8_lossy(l.fresh_bytes());
    let at = hay.find(marker)?;
    Some(hay[at..].lines().next().unwrap_or(marker).trim().to_string())
}

/// [`console_hole`]'s message, for a caller that already has the marker (or
/// its absence) rather than needing this to re-scan for it.
///
/// [`no_holes`] is this applied to a fresh scan; [`read_identity_past_holes`]
/// already knows the answer for the capture it returns, and re-scanning it
/// would just repeat the same string search for the same result.
///
/// # Errors
/// If `marker` is `Some`.
pub fn hole_result(what: &str, marker: Option<&str>) -> Result<(), String> {
    match marker {
        None => Ok(()),
        Some(line) => {
            let lost = if line.starts_with(CONSOLE_SHED) {
                "the board's console shed whole lines it had no room for — {line}\n\
                 Every line after the mark up to the next one is missing."
            } else if line.starts_with(CONSOLE_UNREAD) {
                "the board's console dropped lines no host read off its USB port — {line}\n\
                 The oldest lines of that stretch are the ones lost."
            } else {
                "the board's console ring overran and discarded output — {line}\n\
                 The ring overwrites the OLDEST bytes, so the earliest lines (the identity) are the \
                 ones lost."
            };
            Err(format!("{what}: {} Nothing may be concluded from this capture.", lost.replace("{line}", line)))
        }
    }
}

/// A line of this capture the console cut because it outgrew the line buffer,
/// marker included. Unlike a [`console_hole`], a reset does not help: the same
/// line is cut every time, so this is no reason to read again.
#[must_use]
pub fn cut_line<S: Source>(l: &Listener<S>) -> Option<String> {
    String::from_utf8_lossy(l.fresh_bytes())
        .lines()
        .find(|line| line.contains(CONSOLE_TRUNC))
        .map(|line| line.trim().to_string())
}

/// The same fact as a hard error, for callers that only ever *verify*: a ring
/// overrun, or a line the console cut, whose missing tail a parse cannot tell
/// from a field that was never printed.
///
/// A flash guard deliberately does **not** use this: a capture it cannot trust
/// is a reason to write the image, not a reason to stop.
///
/// # Errors
/// If the capture has a hole or a cut line, with the marker quoted.
pub fn no_holes<S: Source>(l: &Listener<S>, what: &str) -> Result<(), String> {
    hole_result(what, console_hole(l).as_deref())?;
    match cut_line(l) {
        None => Ok(()),
        Some(line) => Err(format!(
            "{what}: the board printed a line longer than its console line buffer, and it was cut — {line}\n\
             A report on that line may have lost fields. Nothing may be concluded from this capture."
        )),
    }
}

/// A panic anywhere in the capture is a failed run, stated as an error.
///
/// Unconditional: there is no reading of a run under which the firmware
/// panicking is acceptable, and a panic that only appeared in the transcript
/// would be a surfaced-then-swallowed observation.
///
/// # Errors
/// If the capture contains a panic, with its message quoted.
pub fn no_panic<S: Source>(l: &Listener<S>, what: &str) -> Result<(), String> {
    match panic_line(l) {
        None => Ok(()),
        Some(line) => Err(format!(
            "{what}: the firmware PANICKED — {line}\n\
             The panic handler flushes and then resets, so what follows in the capture is a NEW \
             boot, not the run that was being measured: anything matched after this point may \
             belong to a different one. Nothing may be concluded from this run."
        )),
    }
}

/// Read the identity, retrying through a console hole rather than failing on
/// one — up to `tries` attempts in total, the first not counted as a retry.
///
/// A console hole is a property of *this capture*, not of the image: on the
/// ESP32-S3 the ring overruns whenever no reader is attached, which is exactly
/// the gap a reset opens — so a hole is grounds to reset and read again, not
/// an immediate failure. Each retry resets through [`reset_attached`], which
/// draws a fresh capture boundary, so a hole from the boot being re-read past
/// cannot condemn the boot that follows it.
///
/// Returns the last capture taken and, alongside it, whatever
/// [`console_hole`] finds for that same capture — checked here, once, rather
/// than left for the caller to re-scan for; feed it to [`hole_result`] to turn
/// it into the same error [`no_holes`] would report.
///
/// `report(attempt, marker)` is called before every retry (`attempt` counts
/// from 1), so a caller can log progress; a `Chatty` retry reset is reported to
/// stderr regardless of `report`, on its own line, so it is never buried
/// inside a hole message that already explains why the retry is happening.
///
/// # Errors
/// Whatever [`read_identity`] or [`reset_attached`] report.
pub fn read_identity_past_holes(
    board: &Board,
    l: &mut Listener<DrainedSource>,
    banner: Option<&str>,
    budget: Duration,
    tries: usize,
    mut report: impl FnMut(usize, &str),
) -> Result<(Capture, Option<String>), String> {
    let mut capture = read_identity(l, banner, budget)?;
    let mut hole = console_hole(l);
    for attempt in 1..tries {
        let Some(marker) = &hole else { break };
        report(attempt, marker);
        if reset_attached(board, l)? == Isolation::Chatty {
            eprintln!(
                "board {}: WARNING — never went quiet before a retry reset, so output from the \
                 attempt just abandoned may still be matchable.",
                board.id
            );
        }
        capture = read_identity(l, banner, budget)?;
        hole = console_hole(l);
    }
    Ok((capture, hole))
}

#[cfg(test)]
mod tests {
    use std::{collections::VecDeque, io};

    use super::*;

    /// The reset verb goes out on the held port, behind a barrier: a wait
    /// after it cannot match what the board printed before it.
    #[test]
    #[cfg_attr(miri, ignore = "needs the kernel: a real pseudo-terminal")]
    fn a_console_reset_sends_its_verb_behind_the_barrier() {
        use std::io::Write as _;

        use crate::{
            listen::Outcome,
            serial::{
                DrainedSource,
                tests::{pty, returned},
            },
        };
        let (mut controller, port) = pty();
        let board = Board { id: "pty".into(), port: port.clone(), baud: 115_200, reset: Reset::SerialLines };
        let mut l = Listener::new(DrainedSource::open(&port, board.baud).expect("a pty opens"));
        controller.write_all(b"old boot\n").unwrap();
        let isolation = console_reset_attached(&board, &mut l, b"R").expect("the verb is sent");
        assert_eq!(isolation, Isolation::Clean, "one line, then silence");
        assert_eq!(returned(&mut controller, Duration::from_millis(200)), b"R");
        assert!(matches!(l.wait_for("old boot", Duration::from_millis(200)), Outcome::DeadlineExpired));
        controller.write_all(b"new boot\n").unwrap();
        assert!(matches!(l.wait_for("new boot", Duration::from_secs(2)), Outcome::Matched(_)));
    }

    struct Scripted(VecDeque<Vec<u8>>);

    impl Scripted {
        fn new(chunks: &[&str]) -> Self {
            Self(chunks.iter().map(|c| c.as_bytes().to_vec()).collect())
        }
    }

    impl Source for Scripted {
        fn read_available(&mut self, budget: Duration) -> io::Result<Vec<u8>> {
            let Some(c) = self.0.pop_front() else {
                // Out of script: behave like a silent board — block for the
                // budget rather than returning instantly, so a deadline test
                // measures a deadline and not a busy loop.
                std::thread::sleep(budget.min(Duration::from_millis(40)));
                return Ok(Vec::new());
            };
            Ok(c)
        }
    }

    const SHORT: Duration = Duration::from_millis(150);
    const BANNER: &str = "esp32-platform firmware";
    const ID_LINE: &str = "[00000.276 INFO ] identity: display version=a30fbf+ app_elf_sha256=d862a888b3f7\n";

    /// A real boot: `console::install` prints the identity, then the
    /// application prints its banner. The fixture used to have these the other
    /// way round, which is why the inverted wait in `read_identity` passed its
    /// own tests while missing every identity on hardware.
    fn boot(extra: &str) -> String {
        format!("{ID_LINE}[00000.280 INFO ] {BANNER}\n{extra}")
    }

    /// Boot output for an image with no identity at all.
    fn boot_without_identity(extra: &str) -> String {
        format!("[00000.280 INFO ] {BANNER}\n{extra}")
    }

    /// The ROM's verdict ends the wait, banner named or not: a budget this long
    /// would otherwise be waited out before the write a blank board needs.
    /// Each call its own file, numbered in the order they ran.
    #[test]
    fn each_reset_call_logs_to_its_own_file() {
        let log = Path::new("out/b-20261213T080000.000Z-probe-rs.log");
        assert_eq!(
            reset_log_file(log, 3, "write"),
            ["--log-file", "out/b-20261213T080000.000Z-probe-rs.log.reset-3-write.log"]
        );
    }

    #[test]
    fn a_rom_that_reports_no_image_is_no_application_at_once() {
        const BUDGET: Duration = Duration::from_secs(3);
        let rom = "ESP-ROM:esp32s3-20210327\ninvalid header: 0xffffffff\ninvalid header: 0xffffffff\n";
        for banner in [Some(BANNER), None] {
            let mut l = Listener::new(Scripted::new(&[rom]));
            let began = std::time::Instant::now();
            assert_eq!(read_identity(&mut l, banner, BUDGET), Ok(Capture::NoApplication), "banner {banner:?}");
            assert!(began.elapsed() < BUDGET / 4, "waited {:?} of {BUDGET:?}", began.elapsed());
            assert_eq!(no_image_line(&l).as_deref(), Some("invalid header: 0xffffffff"), "the ROM's line is quoted");
        }
    }

    #[test]
    fn a_board_that_names_itself_yields_its_identity() {
        let mut l = Listener::new(Scripted::new(&[&boot("")]));
        match read_identity(&mut l, Some(BANNER), SHORT) {
            Ok(Capture::Identified(id)) => {
                assert_eq!(id.project_name, "display");
                assert_eq!(id.sha256_prefix, "d862a888b3f7");
            }
            other => panic!("expected an identity, got {other:?}"),
        }
    }

    /// The identity is found with no banner supplied — the common case for a
    /// BSP-only image, where `console::install`'s line is the first thing said.
    #[test]
    fn no_banner_still_finds_the_identity() {
        let mut l = Listener::new(Scripted::new(&[ID_LINE]));
        assert!(matches!(read_identity(&mut l, None, SHORT), Ok(Capture::Identified(_))));
    }

    /// An image built without `app_desc!`: it booted, it just cannot say what
    /// it is. A caller MAY act on this — flash it.
    #[test]
    fn a_booted_board_with_no_identity_is_not_the_same_as_a_dead_one() {
        let mut l = Listener::new(Scripted::new(&[&boot_without_identity("[00000.277 INFO ] wifi: associated\n")]));
        assert_eq!(read_identity(&mut l, Some(BANNER), SHORT), Ok(Capture::NoIdentity));
    }

    /// THE distinction a banner buys. Bootloader chatter and then nothing: the
    /// board never reached the application, and reporting that as "no identity"
    /// would spend a 40 s flash on a diagnosis nobody made.
    #[test]
    fn a_board_that_never_reached_the_application_is_reported_as_such() {
        let mut l = Listener::new(Scripted::new(&[
            "I (175) esp_image: segment 1: paddr=00088540\n",
            "I (377) boot: Loaded app from partition at offset 0x10000\n",
        ]));
        assert_eq!(read_identity(&mut l, Some(BANNER), SHORT), Ok(Capture::NoApplication));
    }

    /// Without a banner that distinction is not available, and this crate says
    /// so by collapsing to `NoIdentity` rather than guessing which it was.
    #[test]
    fn without_a_banner_silence_is_reported_as_no_identity_not_inferred() {
        let mut l = Listener::new(Scripted::new(&[]));
        assert_eq!(read_identity(&mut l, None, SHORT), Ok(Capture::NoIdentity));
    }

    #[test]
    fn total_silence_with_a_banner_is_no_application() {
        let mut l = Listener::new(Scripted::new(&[]));
        assert_eq!(read_identity(&mut l, Some(BANNER), SHORT), Ok(Capture::NoApplication));
    }

    /// A half-parsed identity is not an identity, and the line is kept to say so.
    #[test]
    fn a_line_missing_the_hash_does_not_count_as_identified() {
        let line = "[00000.276 INFO ] identity: display version=a30fbf+";
        let mut l = Listener::new(Scripted::new(&[&boot_without_identity(&format!("{line}\n"))]));
        assert_eq!(read_identity(&mut l, Some(BANNER), SHORT), Ok(Capture::Unreadable(line.to_string())));
    }

    /// The ring overwrites the OLDEST bytes, so an overrun looks exactly like
    /// an image with no identity — and would be "fixed" by a needless
    /// flash. The marker cannot itself be lost, so its presence must veto
    /// every conclusion.
    #[test]
    fn a_capture_with_a_hole_refuses_to_support_a_conclusion() {
        let mut l = Listener::new(Scripted::new(&[&format!("{CONSOLE_DROP} 512B]\n"), &boot("")]));
        let _ = read_identity(&mut l, Some(BANNER), SHORT);
        let e = no_holes(&l, "board X").expect_err("a hole must veto");
        assert!(e.contains("overran"), "{e}");
        assert!(e.contains("512B"), "must quote the marker so the size is visible: {e}");
        assert!(e.contains("OLDEST"), "must say which end was lost: {e}");
    }

    /// A full ring refuses whole lines: the gap is as real as an overrun.
    #[test]
    fn a_capture_with_shed_lines_refuses_to_support_a_conclusion() {
        let mut l = Listener::new(Scripted::new(&[&boot(ID_LINE), &format!("{CONSOLE_SHED} 900B]\n")]));
        let _ = read_identity(&mut l, Some(BANNER), SHORT);
        let _ = l.wait_for("\u{0}no-such-pattern", SHORT);
        let e = no_holes(&l, "board X").expect_err("shed lines must veto");
        assert!(e.contains("shed whole lines") && e.contains("900B"), "{e}");
    }

    /// Lines no host read off a USB port are gone from the capture too.
    #[test]
    fn a_capture_with_unread_lines_refuses_to_support_a_conclusion() {
        let mut l = Listener::new(Scripted::new(&[&format!("{CONSOLE_UNREAD} 64B]\n"), &boot(ID_LINE)]));
        let _ = read_identity(&mut l, Some(BANNER), SHORT);
        let e = no_holes(&l, "board X").expect_err("unread lines must veto");
        assert!(e.contains("no host read") && e.contains("64B"), "{e}");
    }

    /// Of several holes, the first is the one quoted.
    #[test]
    fn the_earliest_hole_is_the_one_reported() {
        let both = format!("{CONSOLE_SHED} 1B]\n{CONSOLE_DROP} 2B]\n");
        let mut l = Listener::new(Scripted::new(&[&both]));
        let _ = l.wait_for("\u{0}no-such-pattern", SHORT);
        assert_eq!(console_hole(&l).as_deref(), Some(format!("{CONSOLE_SHED} 1B]").as_str()));
    }

    #[test]
    fn a_cut_line_refuses_to_support_a_conclusion() {
        let cut = format!("report: a=1 b {CONSOLE_TRUNC}\n");
        let mut l = Listener::new(Scripted::new(&[&boot(ID_LINE), &cut]));
        let _ = read_identity(&mut l, Some(BANNER), SHORT);
        let _ = l.wait_for_line("report:", SHORT);
        let e = no_holes(&l, "board X").expect_err("a cut line must veto");
        assert!(e.contains("cut"), "{e}");
        assert!(e.contains("report: a=1 b"), "must quote the line: {e}");
    }

    #[test]
    fn a_clean_capture_passes_the_hole_check() {
        let mut l = Listener::new(Scripted::new(&[&boot(ID_LINE)]));
        let _ = read_identity(&mut l, Some(BANNER), SHORT);
        assert_eq!(no_holes(&l, "board X"), Ok(()));
    }

    /// The exact mechanism `reset_attached` now owns: a hole marker present
    /// BEFORE a capture boundary must not poison a hole-check taken after it.
    /// Without this, a retry is inert — every check keeps finding the SAME
    /// stale marker forever, which is the bug the two-field
    /// `cursor`/`capture_floor` split exists to prevent (`listen.rs`).
    ///
    /// This is what a caller pairing `begin_capture` at the wrong point, or
    /// never calling it at all — both true of this crate before the fix that
    /// centralised it inside `reset_attached` — silently loses: the very FIRST
    /// hole-check of a run had no boundary drawn before it at all, so it saw
    /// the whole transcript, exactly like this test's "before" assertion.
    #[test]
    fn a_hole_before_begin_capture_does_not_poison_the_capture_after_it() {
        let mut l = Listener::new(Scripted::new(&[&format!("{CONSOLE_DROP} 512B]\n")]));
        let _ = read_identity(&mut l, None, SHORT);
        assert!(console_hole(&l).is_some(), "sanity: the marker is visible with no boundary drawn yet");
        l.begin_capture();
        assert_eq!(console_hole(&l), None, "a marker from BEFORE begin_capture must not poison this capture");
    }

    /// The other half of the same property: narrowing the window must not
    /// blind it. A hole belonging to THIS capture — the one a retry is meant
    /// to detect — has to remain visible after the boundary that excludes the
    /// previous one.
    #[test]
    fn a_hole_after_begin_capture_is_still_visible() {
        let mut l = Listener::new(Scripted::new(&[&boot(""), &format!("{CONSOLE_DROP} 512B]\n")]));
        let _ = read_identity(&mut l, Some(BANNER), SHORT);
        l.begin_capture();
        assert_eq!(console_hole(&l), None, "nothing past the boundary has arrived yet");
        // Absorbs the second chunk (the marker) without matching anything —
        // exactly what a retry's own read does before finding a fresh hole.
        let _ = l.wait_for("\u{0}no-such-pattern", SHORT);
        assert!(console_hole(&l).is_some(), "a marker AFTER begin_capture must still be caught");
    }

    /// A panicked board RESETS, so what follows belongs to a different boot.
    /// That reads as "slow" and sends the next person at the budget; the
    /// panic line is right there in the capture and must be what the run
    /// reports instead.
    /// The fixture is a **captured** panic, not an invented one, and that
    /// distinction cost a defect: this test used to use the pre-2021
    /// single-line spelling (`panicked at 'msg', file:line`) and passed while
    /// the real thing was mishandled. A modern `PanicInfo` renders as TWO
    /// lines, so `on_panic`'s single `writeln!` puts the location on one and
    /// the message on the next — and quoting only the first drops the half
    /// anybody reads.
    #[test]
    fn a_panic_in_the_capture_is_an_error_naming_the_message() {
        let mut l = Listener::new(Scripted::new(&[&boot(&format!(
            "{PANIC} panicked at examples/console_panic.rs:71:5:\n\
             console_panic: deliberate — if you can read THIS TAIL, the panic flush works\n",
        ))]));
        let _ = read_identity(&mut l, Some(BANNER), SHORT);
        let e = no_panic(&l, "during the capture").expect_err("a panic must fail the run");
        assert!(e.contains("PANICKED"), "{e}");
        assert!(e.contains("console_panic.rs:71:5"), "must keep the location: {e}");
        assert!(e.contains("THIS TAIL"), "must quote the message, not just the location: {e}");
    }

    /// The older single-line shape, and anything else that does not end its
    /// first line with a colon, must NOT absorb the line after it — otherwise a
    /// panic report swallows unrelated output that merely followed it.
    #[test]
    fn a_single_line_panic_does_not_swallow_the_next_line() {
        let mut l = Listener::new(Scripted::new(&[&boot(&format!(
            "{PANIC} panicked at 'index out of bounds', src/board/display.rs:212\n\
             [00000.290 INFO ] unrelated line that must stay out of the report\n",
        ))]));
        let _ = read_identity(&mut l, Some(BANNER), SHORT);
        let e = no_panic(&l, "during the capture").expect_err("must fail");
        assert!(e.contains("index out of bounds"), "{e}");
        assert!(!e.contains("unrelated line"), "must not absorb the following line: {e}");
    }

    /// The panic handler flushes and then resets, so the message can be
    /// the last thing on the wire with no trailing newline. Scanning `lines()`
    /// would still find it, but scanning raw bytes is what guarantees it.
    #[test]
    fn an_unterminated_panic_is_still_found() {
        let line = format!("[00000.280 INFO ] display up\n{PANIC} panicked at 'assertion failed");
        let mut l = Listener::new(Scripted::new(&[&line]));
        let _ = read_identity(&mut l, None, SHORT);
        let e = no_panic(&l, "during the capture").expect_err("must fail");
        assert!(e.contains("assertion failed"), "{e}");
    }

    #[test]
    fn a_clean_capture_passes_the_panic_check() {
        let mut l = Listener::new(Scripted::new(&[&boot("")]));
        let _ = read_identity(&mut l, Some(BANNER), SHORT);
        assert_eq!(no_panic(&l, "during the capture"), Ok(()));
    }

    /// A panic marker from BEFORE the capture boundary must not poison a
    /// panic-check taken after it — the same property `console_hole` needs
    /// [`a_hole_before_begin_capture_does_not_poison_the_capture_after_it`],
    /// and for the same reason: without it a retry past a panicked boot could
    /// never clear the report.
    #[test]
    fn a_panic_before_begin_capture_does_not_poison_the_capture_after_it() {
        let line = format!("{PANIC} panicked at 'x', src/lib.rs:9\n");
        let mut l = Listener::new(Scripted::new(&[&line]));
        let _ = read_identity(&mut l, None, SHORT);
        assert!(panic_line(&l).is_some(), "sanity: the marker is visible with no boundary drawn yet");
        l.begin_capture();
        assert_eq!(panic_line(&l), None, "a marker from BEFORE begin_capture must not poison this capture");
    }

    /// [`panic_line`] takes the whole line a panic handler prints.
    #[test]
    fn the_panic_marker_is_extracted_from_a_realistic_line() {
        let line = format!("{PANIC} panicked at 'x', src/lib.rs:9\n");
        let mut l = Listener::new(Scripted::new(&[&line]));
        let _ = l.wait_for(PANIC, SHORT);
        assert_eq!(panic_line(&l).as_deref(), Some(line.trim_end()));
    }

    /// [`console_hole`] takes the whole marker a console prints.
    #[test]
    fn the_drop_marker_is_extracted_from_a_realistic_line() {
        let emitted = format!("{CONSOLE_DROP} 512B]\n");
        let mut l = Listener::new(Scripted::new(&[&emitted]));
        let _ = l.wait_for(CONSOLE_DROP, SHORT);
        assert_eq!(console_hole(&l).as_deref(), Some(emitted.trim_end()));
    }

    #[test]
    fn the_probe_rs_version_banner_is_parsed() {
        assert_eq!(parse_probe_rs_version("probe-rs 0.32.0 (git commit: crates.io)"), Some((0, 32)));
        assert_eq!(parse_probe_rs_version("probe-rs 1.4.7"), Some((1, 4)));
    }

    /// A banner this cannot read must be an error, not a silent pass — the
    /// whole point of the check is that the failure it prevents is quiet.
    #[test]
    fn an_unreadable_version_banner_is_none_not_a_guess() {
        assert_eq!(parse_probe_rs_version(""), None);
        assert_eq!(parse_probe_rs_version("probe-rs unknown"), None);
        assert_eq!(parse_probe_rs_version("probe-rs 0"), None);
    }

    /// The comparison is on `(major, minor)` as a tuple, so 0.9 is correctly
    /// older than 0.32 — the case a string compare gets wrong.
    #[test]
    fn version_ordering_is_numeric_not_lexicographic() {
        assert!(parse_probe_rs_version("probe-rs 0.9.0").expect("parses") < PROBE_RS_MIN);
        assert!(parse_probe_rs_version("probe-rs 0.32.0").expect("parses") >= PROBE_RS_MIN);
        assert!(parse_probe_rs_version("probe-rs 1.0.0").expect("parses") >= PROBE_RS_MIN);
    }

    /// Records every state the lines were driven to, in order. The reset
    /// sequence is pure ordering over this trait, so it is fully testable
    /// without a board — which matters, because every mistake it can make is
    /// one that looks like broken firmware from the outside.
    struct Recorder(std::cell::RefCell<Vec<ControlLines>>);

    impl Recorder {
        fn new() -> Self {
            Self(std::cell::RefCell::new(Vec::new()))
        }
        fn seen(&self) -> Vec<ControlLines> {
            self.0.borrow().clone()
        }
    }

    impl LineControl for Recorder {
        fn set_control_lines(&self, want: ControlLines) -> std::io::Result<()> {
            self.0.borrow_mut().push(want);
            Ok(())
        }
    }

    /// Into the downloader the esptool way: `EN` low with `IO0` high, then `EN`
    /// released while `IO0` is low, then both released.
    #[test]
    fn the_download_sequence_releases_en_with_io0_low() {
        let r = Recorder::new();
        download_lines_sequence(&r, "esp32").expect("recorder");
        assert_eq!(r.seen(), vec![ControlLines::IDLE, ControlLines::RESET, ControlLines::DOWNLOAD, ControlLines::IDLE]);
    }

    /// A parked board shows it: the ROM's own line, quoted back.
    #[test]
    fn a_park_lands_on_the_roms_waiting_line() {
        let rom = "ESP-ROM:esp32s3-20210327\nboot:0x23 (DOWNLOAD(USB/UART0))\nwaiting for download\n";
        let mut l = Listener::new(Scripted::new(&[rom]));
        assert_eq!(landed("b", &mut l, Lands::RomLoader, None, SHORT).as_deref(), Ok("waiting for download"));
    }

    /// A board that booted its firmware instead was not parked, whatever the
    /// tool's exit status said, and the error says what it printed.
    #[test]
    fn a_park_that_boots_the_firmware_fails_quoting_it() {
        let mut l = Listener::new(Scripted::new(&[&boot("")]));
        let e = landed("b", &mut l, Lands::RomLoader, None, SHORT).expect_err("not parked");
        assert!(e.contains("not parked") && e.contains("identity: display"), "{e}");
    }

    #[test]
    fn a_release_lands_on_the_identity() {
        let mut l = Listener::new(Scripted::new(&[&boot("")]));
        let got = landed("b", &mut l, Lands::Firmware, Some(BANNER), SHORT).expect("released");
        assert!(got.contains("display"), "{got}");
    }

    /// An image without an identity is released when its banner shows.
    #[test]
    fn a_release_without_identity_lands_on_the_banner() {
        let mut l = Listener::new(Scripted::new(&[&boot_without_identity("")]));
        assert!(landed("b", &mut l, Lands::Firmware, Some(BANNER), SHORT).is_ok());
    }

    /// Silence after a release is no evidence of firmware: still in the ROM,
    /// or an image that says nothing. Either way, not released.
    #[test]
    fn a_silent_release_fails() {
        let mut l = Listener::new(Scripted::new(&["waiting for download\n"]));
        let e = landed("b", &mut l, Lands::Firmware, None, SHORT).expect_err("silent");
        assert!(e.contains("not released") && e.contains("needs a banner"), "{e}");
    }

    /// A board with no probe still gets a real reset: `EN` goes low and comes
    /// back up, from a known-idle start.
    #[test]
    fn the_serial_line_reset_pulses_en_low_and_releases_it() {
        let r = Recorder::new();
        reset_lines_sequence(&r, "esp32").expect("driving a recorder cannot fail");
        assert_eq!(
            r.seen(),
            vec![ControlLines::IDLE, ControlLines::RESET, ControlLines::IDLE],
            "must start idle, pull EN low, then release it"
        );
    }

    /// THE property worth a test. `DTR` drives `IO0`, and a chip released from
    /// reset with `IO0` low comes up in the ROM **download mode**: silent, and
    /// indistinguishable from an image that fails to boot. Asserting it at any
    /// point in the sequence would do that, so it is asserted at no point.
    #[test]
    fn the_reset_never_asserts_dtr_which_would_boot_into_download_mode() {
        let r = Recorder::new();
        reset_lines_sequence(&r, "esp32").expect("recorder");
        assert!(
            r.seen().iter().all(|l| !l.dtr),
            "DTR pulls IO0 low; the board would come up in the ROM downloader, not the app: {:?}",
            r.seen()
        );
    }

    /// The pulse must END with the chip running. A sequence that left `EN` held
    /// low would look exactly like a dead board to everything downstream.
    #[test]
    fn the_reset_leaves_both_lines_released() {
        let r = Recorder::new();
        reset_lines_sequence(&r, "esp32").expect("recorder");
        assert_eq!(r.seen().last().copied(), Some(ControlLines::IDLE), "the chip must be left running");
    }

    /// `EN` is held low for a real, board-sized interval rather than a
    /// same-instant toggle the hardware would never see.
    #[test]
    fn en_is_held_low_long_enough_for_the_chip_to_see_it() {
        let t0 = std::time::Instant::now();
        reset_lines_sequence(&Recorder::new(), "esp32").expect("recorder");
        assert!(t0.elapsed() >= EN_LOW_HOLD, "EN must be held for {EN_LOW_HOLD:?}, took {:?}", t0.elapsed());
    }

    /// A failure to drive the lines must name the board and offer the way out,
    /// because the commonest cause is a `port` that is not a serial device.
    #[test]
    fn a_line_that_cannot_be_driven_reports_the_escape_hatch() {
        struct Broken;
        impl LineControl for Broken {
            fn set_control_lines(&self, _: ControlLines) -> std::io::Result<()> {
                Err(std::io::Error::from_raw_os_error(25)) // ENOTTY
            }
        }
        let e = reset_lines_sequence(&Broken, "esp32").expect_err("must fail");
        assert!(e.contains("esp32"), "must name the board: {e}");
        assert!(e.contains("espflash"), "must offer the fallback route: {e}");
    }

    /// A probe-less board resets over its own control lines, held — not by
    /// handing the port to `espflash`, which would have to release it.
    #[test]
    fn a_port_addressed_board_defaults_to_the_held_line_reset() {
        assert_eq!(Board::at_port("esp32-586", "/dev/serial/by-id/x", 1_000_000).reset, Reset::SerialLines);
    }

    #[test]
    fn an_s3_is_addressed_by_a_stable_by_id_symlink_never_a_tty_index() {
        let b = Board::usb_jtag("1C:DB:D4:BA:83:38");
        assert!(b.port.starts_with("/dev/serial/by-id/"), "{}", b.port);
        assert!(b.port.contains("1C:DB:D4:BA:83:38"));
        assert!(!b.port.contains("ttyACM"), "a tty index renumbers on replug: {}", b.port);
        assert_eq!(b.id, "1C:DB:D4:BA:83:38", "the lock key must be the stable identity");
    }

    /// A reset that left the force-download latch set would land the board in
    /// the ROM, silent, looking like an image that does not boot.
    #[test]
    fn every_probe_rs_reset_of_an_s3_clears_the_latch_first() {
        let plan = probe_rs_reset_plan("esp32s3", Some("303a:1001:AA"), Lands::Firmware).expect("plan");
        assert_eq!(plan.len(), 1, "{plan:?}");
        assert_eq!(plan[0][0], "write");
        assert_eq!(plan[0][plan[0].len() - 3..], ["b32", "0x6000812c", "0"]);
        for call in &plan {
            assert!(call.windows(2).any(|w| w == ["--probe", "303a:1001:AA"]), "names the probe: {call:?}");
        }
    }

    /// Parking sets the latch, so the reset after it lands in the ROM. No
    /// probe-rs `reset`: it would wait for an app core the ROM never starts.
    #[test]
    fn parking_an_s3_sets_the_latch() {
        let plan = probe_rs_reset_plan("esp32s3", None, Lands::RomLoader).expect("plan");
        assert_eq!(plan.len(), 1, "{plan:?}");
        assert_eq!(plan[0][plan[0].len() - 1], "1");
    }

    /// The chip's reset request keeps every other bit of the register but the
    /// stall half.
    #[test]
    fn a_system_reset_sets_only_its_bit() {
        assert_eq!(with_system_reset(0x1c49_2000), 0x9c49_2000);
        assert_eq!(with_system_reset(0x8000_0000), 0x8000_0000);
        // Read off 24:58 after a boot-time panic: PRO CPU's stall half set.
        assert_eq!(with_system_reset(0x1c00_8008), 0x9c00_8000);
    }

    /// Another chip's latch is not known: its reset writes nothing, and it
    /// cannot be parked this way.
    #[test]
    fn a_chip_with_an_unknown_latch_resets_without_a_write_and_cannot_be_parked() {
        let plan = probe_rs_reset_plan("esp32c6", None, Lands::Firmware).expect("plan");
        assert_eq!(plan.len(), 1);
        assert_eq!(plan[0][0], "reset");
        assert!(probe_rs_reset_plan("esp32c6", None, Lands::RomLoader).is_err());
    }

    /// A CP2102N board's console bridge is a separate chip, so the held-line reset
    /// is available and is the default. Anything that lets go of the port
    /// would be throwing that away.
    #[test]
    fn a_cp2102n_board_defaults_to_the_held_line_reset() {
        assert_eq!(Board::cp2102n("0080687f0b72f011861dfd9e1045c30f").reset, Reset::SerialLines);
    }

    /// Addressed by a stable `by-id` symlink built from the CP2102N's serial,
    /// never a tty index — those renumber on replug and would let two runs
    /// claim one board under two names.
    #[test]
    fn a_cp2102n_board_is_addressed_by_a_stable_by_id_symlink_never_a_tty_index() {
        let serial = "0080687f0b72f011861dfd9e1045c30f";
        let b = Board::cp2102n(serial);
        assert!(b.port.starts_with("/dev/serial/by-id/"), "{}", b.port);
        assert!(b.port.contains(serial), "{}", b.port);
        assert!(b.port.contains("CP2102N"), "must name the onboard bridge: {}", b.port);
        assert!(!b.port.contains("ttyUSB"), "a tty index renumbers on replug: {}", b.port);
        assert_eq!(b.id, serial, "the lock key must be the stable identity");
    }

    /// The derived path must be exactly what udev creates for this board.
    /// Pinned against a name read off the bench rig, because a prefix that
    /// is nearly right produces a board that is never found and an error
    /// that blames the hardware.
    #[test]
    fn the_derived_path_matches_a_real_udev_name() {
        // Read off the bench rig with `ls -l /dev/serial/by-id/`. Written as
        // one literal rather than a continued one, because a
        // `\`-continuation here silently swallows the indentation and
        // makes the pinned value harder to compare with what udev
        // actually printed.
        const REAL_UDEV_NAME: &str = "/dev/serial/by-id/usb-Silicon_Labs_CP2102N_USB_to_UART_Bridge_Controller_0080687f0b72f011861dfd9e1045c30f-if00-port0";
        assert_eq!(Board::cp2102n("0080687f0b72f011861dfd9e1045c30f").port, REAL_UDEV_NAME);
    }

    /// The console runs at the BSP's baud without anyone having to say so.
    #[test]
    fn a_cp2102n_board_defaults_to_the_console_baud() {
        assert_eq!(Board::cp2102n("s").baud, CONSOLE_BAUD);
    }

    /// A probe is NAMED, not left to probe-rs to choose: on a rig with two ESP
    /// JTAG probes an unqualified reset can restart the other board. Shared by
    /// [`Board::usb_jtag`] and available for a CP2102N board wired to its own
    /// USB-Serial-JTAG.
    #[test]
    fn a_jtag_probe_selector_carries_the_espressif_vid_pid() {
        assert_eq!(esp_jtag_probe("24:58:7C:E9:32:48"), "303a:1001:24:58:7C:E9:32:48");
    }
}

/// The on-target tier for the flash decision: what only a live board can prove.
///
/// # Prerequisite (`conventions/testing.md` §4)
///
/// `#[ignore]`d because it needs **the rig**:
///
/// - a board attached over USB, running firmware that prints an identity (built
///   with `app_desc!`);
/// - `ESP32_HIL_BOARD` set to its **MAC** or **adapter serial**, or to a full
///   `/dev/serial/by-id/...` path for a board behind a bridge;
/// - optionally `ESP32_HIL_BANNER`, the substring its application prints, and
///   `ESP32_HIL_CYCLES` (default 30).
///
/// ```sh
/// ESP32_HIL_BOARD=1C:DB:D4:BA:83:38 cargo test -- --ignored
/// ```
///
/// # Why this cannot be a host test
///
/// The host suite drives [`read_identity`] through a [`Source`] fake, so every
/// decision *about* bytes is proven. What a fake cannot express is the thing
/// that broke: **bytes produced while nobody was attached**. A `Scripted`
/// source hands over its script whenever it is asked, so it cannot lose a line
/// to a port that was closed, to a reset that re-enumerated, or to output the
/// USB-Serial-JTAG discarded because no host was reading.
///
/// That is not hypothetical. Two defects reached a consumer through this gap:
/// the identity read waited for the banner *before* the identity, and a
/// re-enumeration wait probed the port with a throwaway open that discarded the
/// bytes it had just caused to arrive. Both passed every host test.
///
/// A 30-cycle default is deliberate. The flash decision rests entirely on this
/// parse, and below 30/30 the guard is guessing rather than deciding — a single
/// miss was once misdiagnosed as a hardware race when it was a missing reset.
#[cfg(test)]
pub(crate) mod ontarget {
    use std::time::Duration;

    use super::{Board, Capture, IDENTITY_BUDGET, Lands, RETURN_BUDGET, no_holes, park, read_identity, reset_attached};
    use crate::{
        flash::FlashConfig,
        listen::Listener,
        serial::{self, DrainedSource},
    };

    /// A healthy open takes milliseconds; the wedge cost five seconds.
    const OPENS_WITHIN: Duration = Duration::from_secs(1);
    /// How long a parked board is watched for the identity it must not print.
    const PARKED_FOR: Duration = Duration::from_secs(4);

    /// A required environment variable, or a failure that says how to run this
    /// tier. A panic rather than a silent skip: a hardware test that quietly
    /// passes when its prerequisite is absent is the "green because unrun"
    /// defect this crate exists to remove.
    fn required(var: &str) -> String {
        std::env::var(var).unwrap_or_else(|_| {
            panic!(
                "{var} is unset. This tier needs the rig:\n  \
                 ESP32_HIL_BOARD=<board-MAC|adapter-serial|/dev/serial/by-id/…> cargo test -- --ignored\n\
                 The board must run firmware that prints an identity (`app_desc!`)."
            )
        })
    }

    /// The board under test, addressed one of the three ways this crate
    /// addresses a board.
    ///
    /// A leading `/` means a full path — how a board behind an external bridge
    /// is named, since its by-id name is not derived from either a MAC or an
    /// adapter serial. Otherwise a colon means a MAC (an ESP32-S3), and anything
    /// else an onboard CP2102N's adapter serial — the two shapes never collide,
    /// since a MAC's hex octets are colon-separated and an adapter serial is
    /// one unbroken run of hex. Decided by shape rather than a second variable
    /// nobody remembers to set.
    pub(crate) fn board() -> Board {
        let b = required("ESP32_HIL_BOARD");
        if b.starts_with('/') {
            // The id is NOT the path. `BoardLock::acquire` panics on an id
            // starting `/dev/` and would otherwise build a lockfile name out of
            // its slashes — latent only because this tier does not lock yet.
            // The by-id file name is the stable part and is filesystem-safe.
            let id = b.rsplit('/').next().unwrap_or(&b);
            Board::at_port(id, &b, 1_000_000)
        } else if b.contains(':') {
            Board::usb_jtag(&b)
        } else {
            Board::cp2102n(&b)
        }
    }

    /// How to write to the board under test.
    ///
    /// A MAC names an ESP32-S3 and a bare hex string a CP2102N board, both of whose
    /// chips are known. Anything else is addressed by path and could be any
    /// ESP32, so the chip must be stated — `FlashConfig::usb_jtag(mac)` on a bridged ESP32
    /// makes `espflash` refuse with "Chip provided with `-c/--chip` (esp32s3)
    /// does not match the detected chip (esp32)", and only when a write is
    /// finally needed. It refuses rather than mis-writing, so the cost is a
    /// late failure, not a bricked board.
    pub(crate) fn flash_config() -> FlashConfig {
        if let Ok(chip) = std::env::var("ESP32_HIL_CHIP") {
            return FlashConfig::for_chip(&chip);
        }
        let b = required("ESP32_HIL_BOARD");
        assert!(
            !b.starts_with('/'),
            "ESP32_HIL_CHIP is unset and this board is addressed by path, so its chip cannot be \
             inferred — set it (e.g. esp32 for a bridged ESP32, esp32s31 for a bench-wired CP2102N board)"
        );
        if b.contains(':') { FlashConfig::usb_jtag(&b) } else { FlashConfig::esp32s31().behind_cp2102n() }
    }

    /// The application banner, if the caller named one. Optional on purpose:
    /// without it `read_identity` collapses "booted but cannot say what it is"
    /// into "no identity", which is a weaker answer but never a wrong one.
    pub(crate) fn banner() -> Option<String> {
        std::env::var("ESP32_HIL_BANNER").ok()
    }

    fn cycles(var: &str, default: usize) -> usize {
        std::env::var(var).ok().and_then(|s| s.parse().ok()).unwrap_or(default)
    }

    /// Every reset must yield the identity, and yield the SAME one.
    ///
    /// The count is the point: one success proves the happy path, and the
    /// failures that matter here are intermittent — a line lost to a race shows
    /// up as 29/30, which is indistinguishable from 30/30 if you only look
    /// once.
    ///
    /// Also asserts the capture is hole-free each cycle. The console ring
    /// overwrites its OLDEST bytes, so an overrun destroys exactly the
    /// identity, and would otherwise read as an image that carries none.
    #[test]
    #[ignore = "needs the rig: a board printing an identity, ESP32_HIL_BOARD=<MAC>"]
    fn every_reset_yields_the_identity() {
        let (board, banner) = (board(), banner());
        let n = cycles("ESP32_HIL_CYCLES", 30);
        let port = DrainedSource::open(&board.port, board.baud).expect("open the board");
        let mut l = Listener::new(port);

        let mut first: Option<String> = None;
        for i in 1..=n {
            // Carried into the failure below rather than dropped: a reset
            // that could not be isolated is the first explanation for a missed
            // identity, and reporting it saves guessing at a race.
            let iso = reset_attached(&board, &mut l).unwrap_or_else(|e| panic!("cycle {i}: reset: {e}"));
            let cap =
                read_identity(&mut l, banner.as_deref(), IDENTITY_BUDGET).unwrap_or_else(|e| panic!("cycle {i}: {e}"));
            no_holes(&l, &format!("cycle {i}")).unwrap_or_else(|e| panic!("cycle {i}: {e}"));

            let Capture::Identified(id) = cap else {
                panic!(
                    "cycle {i} of {n}: no identity ({iso:?}). One miss is the defect — the flash \
                     decision rests on this parse"
                );
            };
            match &first {
                None => first = Some(id.to_string()),
                // The board did not change between cycles, so neither may this.
                // A differing identity means a stale line was matched, which is
                // the failure the isolation logic exists to prevent.
                Some(f) => assert_eq!(&id.to_string(), f, "cycle {i}: identity changed without a flash"),
            }
        }
    }

    /// A reset must isolate the boot it causes from the one before it.
    ///
    /// Asserted, not merely reported: on a board quiet enough to be a valid
    /// subject for this tier it must never happen, and when it does every later
    /// match here is suspect. The count is carried into the message so a rig
    /// that has become noisy says how noisy. A firmware that legitimately never
    /// falls silent is not a subject for this tier — its boots cannot be told
    /// apart by any means this crate has.
    #[test]
    #[ignore = "needs the rig: a board printing an identity, ESP32_HIL_BOARD=<MAC>"]
    fn resets_isolate_the_boot_they_cause() {
        use super::Isolation;
        let board = board();
        let n = cycles("ESP32_HIL_ISOLATION_CYCLES", 10);
        let port = DrainedSource::open(&board.port, board.baud).expect("open the board");
        let mut l = Listener::new(port);

        let mut chatty = 0;
        for i in 1..=n {
            let iso = reset_attached(&board, &mut l).unwrap_or_else(|e| panic!("cycle {i}: reset: {e}"));
            if iso == Isolation::Chatty {
                chatty += 1;
            }
            // Let the board finish booting, so the next cycle's quiesce is
            // measuring a settled board rather than the tail of this boot.
            let _ = read_identity(&mut l, banner().as_deref(), Duration::from_secs(5));
        }
        assert_eq!(chatty, 0, "{chatty} of {n} resets could not be isolated — a wait may match the PREVIOUS boot");
    }
    /// A parked board runs its ROM downloader until it is released.
    ///
    /// The release is the observer for the park: only a board whose firmware was
    /// kept from starting can be silent and then identify itself on demand.
    #[test]
    #[ignore = "needs the rig: a board printing an identity, ESP32_HIL_BOARD=<MAC>"]
    fn a_parked_board_stays_in_its_rom_until_released() {
        let (board, banner) = (board(), banner());
        let port = DrainedSource::open(&board.port, board.baud).expect("open the board");
        let mut l = Listener::new(port);

        // Heard first, or the silence below could be a dead line.
        let _ = reset_attached(&board, &mut l).expect("reset");
        let alive = read_identity(&mut l, banner.as_deref(), IDENTITY_BUDGET).expect("the port");
        let Capture::Identified(before) = alive else { panic!("the board does not identify itself: {alive:?}") };

        let rom = park(&board, &mut l, Lands::RomLoader, banner.as_deref()).expect("park");
        let parked = read_identity(&mut l, banner.as_deref(), PARKED_FOR).expect("the port, parked");
        assert!(!matches!(parked, Capture::Identified(_)), "parked ({rom}), but it started its firmware: {parked:?}");

        let back = park(&board, &mut l, Lands::Firmware, banner.as_deref()).expect("release");
        assert_eq!(back, before.to_string(), "the released board is not the image it was parked with");
    }
    /// The port opens at once after a reset, whatever tool made it.
    ///
    /// A probe-rs run used to leave an ESP32-S3's control endpoint wedged
    /// ([`crate::usb`]), and the next open waited out the kernel's 5 s.
    #[test]
    #[ignore = "needs the rig: a board printing an identity, ESP32_HIL_BOARD=<MAC>"]
    fn the_port_opens_at_once_after_every_reset() {
        let board = board();
        for i in 1..=cycles("ESP32_HIL_OPEN_CYCLES", 5) {
            super::hard_reset(&board).unwrap_or_else(|e| panic!("cycle {i}: reset: {e}"));
            let began = std::time::Instant::now();
            let port = serial::open_when_back(&board.port, board.baud, RETURN_BUDGET).expect("the port, back");
            assert!(began.elapsed() < OPENS_WITHIN, "cycle {i}: the port took {:?} to open", began.elapsed());
            drop(port);
        }
    }
}
