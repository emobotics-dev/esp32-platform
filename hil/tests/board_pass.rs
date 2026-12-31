// SPDX-License-Identifier: MIT OR Apache-2.0
//! The library on a chip: `examples/board_pass` written to a board and put through its verbs.
//!
//! ```sh
//! ESP32_HIL_RIG=<a hil.toml board> cargo test --release -p esp32-hil --test board_pass -- --ignored
//! ```
#![allow(clippy::expect_used, reason = "a test's helpers fail as its body does")]

mod common;

use std::{
    collections::BTreeSet,
    path::PathBuf,
    sync::{LazyLock, Mutex, MutexGuard, PoisonError},
};

use common::{Rig, Run, required};

const BANNER: &str = "esp32-platform firmware";
const TICK: &str = "tick 1";
const CRUMB: &str = "[bc] previous panic";

struct Board {
    rig: Rig,
    image: PathBuf,
    /// The write of the other image, without a reset before it.
    write: Run,
    /// The first boot of `image`, up to its first tick.
    boot: Run,
}

/// The board with the image on it, for one test at a time.
fn board() -> (&'static Board, MutexGuard<'static, ()>) {
    static ONE: Mutex<()> = Mutex::new(());
    // Failed once, it fails every test at once instead of being tried again.
    static BOARD: LazyLock<Board> = LazyLock::new(Board::prepared);
    let turn = ONE.lock().unwrap_or_else(PoisonError::into_inner);
    (&BOARD, turn)
}

fn path(p: &std::path::Path) -> &str {
    p.to_str().expect("a UTF-8 path")
}

impl Board {
    fn prepared() -> Self {
        let rig = Rig::named(&required("ESP32_HIL_RIG", "the hil.toml name of the board to test"), "board_pass");
        let (alt, image) = (rig.build("board_pass", true), rig.build("board_pass", false));
        // Another image first, so that the one under test is really written.
        let write = rig.hil("write", &["--write", path(&alt), "--await-boot", "firmware (alt)"]).passed();
        let boot =
            rig.hil("ensure", &["--ensure-image", path(&image), "--banner", BANNER, "--await-boot", TICK]).passed();
        Self { rig, image, write, boot }
    }

    fn is(&self, chip: &str) -> bool {
        self.rig.chip == chip
    }

    /// Restart the board, wait for `boot`, send `verb` and capture until `until`.
    fn ask_after(&self, boot: &str, dir: &str, verb: &str, seconds: u32, until: &str) -> Run {
        let seconds = seconds.to_string();
        let image = ["--expect-image", path(&self.image), "--await-boot", boot];
        self.rig.hil(dir, &[&image[..], &["--send", verb, "--capture", &seconds, "--until", until]].concat())
    }

    fn ask(&self, dir: &str, verb: &str, seconds: u32, until: &str) -> Run {
        self.ask_after(TICK, dir, verb, seconds, until)
    }
}

/// The seconds the run before a reset by one of `reasons` was last alive at.
fn last_alive(run: &Run, reasons: &[&str]) -> u32 {
    let line = run.console.lines().rfind(|l| reasons.iter().any(|r| l.contains(&format!("last reset by {r}: "))));
    let line = line.unwrap_or_else(|| panic!("no reset by {reasons:?} in:\n{}", run.console));
    let (_, seconds) = line.split_once("last alive ").expect("the line says when");
    seconds.split(' ').next().and_then(|s| s.parse().ok()).expect("a number of seconds")
}

const WATCHDOG: [&str; 2] = ["SysRtcWdt", "SysRwdt"];

/// The RTC watchdog reset the chip, no panic did, and the crash record says so.
fn reset_by_watchdog(run: &Run) {
    let recorded =
        |l: &str| l.contains("[CRASH] 1 since ") && WATCHDOG.iter().any(|r| l.contains(&format!("reset by {r}")));
    assert!(run.console.lines().any(recorded), "not in the crash record:\n{}", run.console);
    assert!(!run.printed("[PANIC]"), "a panic, not the watchdog:\n{}", run.console);
}

#[test]
#[ignore = "needs a board: ESP32_HIL_RIG"]
fn the_boot_brings_every_part_up() {
    let (b, _turn) = board();
    let mut want = vec!["psram: ok", "app core: up on AppCpu", "[wdt] armed"];
    if !b.is("esp32") {
        want.push("flash: fetch mode qio");
    }
    if b.is("esp32s3") {
        want.push("PMIC: VBUS input limit");
    }
    for line in want {
        assert!(b.boot.printed(line), "no {line:?} in:\n{}", b.boot.console);
    }
}

/// A second start would hide what went wrong in the first.
#[test]
#[ignore = "needs a board: ESP32_HIL_RIG"]
fn a_written_image_starts_once() {
    let (b, _turn) = board();
    assert_eq!(b.write.console.matches("rst:0x").count(), 1, "{}", b.write.console);
}

#[test]
#[ignore = "needs a board: ESP32_HIL_RIG"]
fn an_image_on_the_board_is_recognised() {
    let (b, _turn) = board();
    b.rig.hil("ensure-again", &["--ensure-image", path(&b.image), "--banner", BANNER]).passed();
}

#[test]
#[ignore = "needs a board: ESP32_HIL_RIG"]
fn aes_gives_the_known_answer() {
    let (b, _turn) = board();
    b.ask("aes", "e", 3, "aes: ok").passed();
}

#[test]
#[ignore = "needs a board: ESP32_HIL_RIG"]
fn the_pixel_engine_fills_and_blends() {
    let (b, _turn) = board();
    if b.is("esp32s31") {
        b.ask("ppa", "c", 60, "ppa: lvgl ok").passed();
    }
}

#[test]
#[ignore = "needs a board: ESP32_HIL_RIG"]
fn the_cores_wake_each_other_every_time() {
    let (b, _turn) = board();
    b.ask("wakes", "x", 10, "wakes: 20000 round trips").passed();
}

/// The second core's paint shows what its executor used, not the hand-off under it.
#[test]
#[ignore = "needs a board: ESP32_HIL_RIG"]
fn the_second_core_uses_under_half_its_stack() {
    let (b, _turn) = board();
    let run = b.ask("report", "m", 5, "stack: main").passed();
    let used = run.console.lines().filter_map(|l| l.split_once("stack: app core ")).next_back();
    let (used, size) = used.and_then(|(_, u)| u.split(' ').next()?.split_once('/')).expect("the second core's stack");
    let (used, size): (u32, u32) = (used.parse().expect("bytes used"), size.parse().expect("its size"));
    assert!(used * 2 < size, "{used} of {size} B");
}

/// A lost USB packet leaves no mark, only a hole.
#[test]
#[ignore = "needs a board: ESP32_HIL_RIG"]
fn a_stream_at_the_ports_pace_arrives_whole() {
    let (b, _turn) = board();
    let run = b.ask("stream", "n", 60, "stream: done").passed();
    let tail = format!(" {}whole", "padding ".repeat(8));
    let whole = run.console.lines().filter_map(|l| l.split_once("stream ")?.1.trim_end().strip_suffix(tail.as_str()));
    let whole: BTreeSet<&str> = whole.filter(|n| n.len() == 4 && n.bytes().all(|c| c.is_ascii_digit())).collect();
    assert_eq!(whole.len(), 2000);
}

#[test]
#[ignore = "needs a board: ESP32_HIL_RIG"]
fn a_flood_is_refused_naming_the_shed_lines() {
    let (b, _turn) = board();
    let image = ["--expect-image", path(&b.image), "--await-boot", TICK];
    let run = b.rig.hil("flood", &[&image[..], &["--send", "f", "--capture", "4"]].concat());
    assert!(!run.ok && run.said.contains("CONSOLE-SHED"), "{}", run.said);
}

/// The harness's own reset is followed by the image's.
#[test]
#[ignore = "needs a board: ESP32_HIL_RIG"]
fn a_restart_names_its_reason_and_the_uptime_before_it() {
    let (b, _turn) = board();
    let run = b.ask_after("tick 6", "restart", "R", 10, "last reset by CoreSw").passed();
    let alive = last_alive(&run, &["CoreSw"]);
    assert!((4..=7).contains(&alive), "last alive {alive} s");
}

#[test]
#[ignore = "needs a board: ESP32_HIL_RIG"]
fn a_panic_is_printed_recorded_and_reported_by_the_next_boot() {
    let (b, _turn) = board();
    let run = b.ask("panic", "p", 10, CRUMB);
    assert!(!run.ok && run.printed("[PANIC]") && run.printed(CRUMB), "{}", run.said);
    let recorded =
        |l: &str| l.split_once("[CRASH] 1 since ").is_some_and(|(_, l)| l.contains("asked to on the console"));
    assert!(run.console.lines().any(recorded), "not in the crash record:\n{}", run.console);
}

/// The watchpoint takes a write to the guard word, and none just above it.
#[test]
#[ignore = "needs a board: ESP32_HIL_RIG"]
fn a_write_to_the_second_cores_stack_guard_panics() {
    let (b, _turn) = board();
    let run = b.ask("guard", "g", 10, CRUMB);
    let hit = ["write to the stack guard value", "write to a stack guard value"].iter().any(|l| run.printed(l));
    assert!(!run.ok && run.printed("guard: the word above it is free") && hit, "{}\n{}", run.said, run.console);
}

/// The ESP32 has no stack pointer monitor.
#[test]
#[ignore = "needs a board: ESP32_HIL_RIG"]
fn an_overflow_of_the_second_cores_stack_panics_with_its_pc() {
    let (b, _turn) = board();
    if b.is("esp32") {
        return;
    }
    let run = b.ask("overflow", "o", 10, CRUMB);
    let hit = |l: &str| l.contains("[AppCpu] Stack overflow: SP fell below") && !l.contains("at PC 0x00000000");
    assert!(!run.ok && run.printed(CRUMB) && run.console.lines().any(hit), "{}\n{}", run.said, run.console);
}

#[test]
#[ignore = "needs a board: ESP32_HIL_RIG"]
fn a_wedged_executor_is_reset_by_the_watchdog() {
    let (b, _turn) = board();
    let run = b.ask("wedge", "w", 15, "last reset by Sys").passed();
    reset_by_watchdog(&run);
    let alive = last_alive(&run, &WATCHDOG);
    assert!(alive <= 3, "last alive {alive} s");
}

/// The watchdog is armed before any task has run to feed it.
#[test]
#[ignore = "needs a board: ESP32_HIL_RIG"]
fn a_hang_in_start_up_is_reset_by_the_watchdog() {
    let (b, _turn) = board();
    reset_by_watchdog(&b.ask("hang", "h", 15, "last reset by Sys").passed());
}

/// USB detached and back: the claim follows the device to its new node.
#[test]
#[ignore = "needs a board: ESP32_HIL_RIG"]
fn the_claim_follows_a_re_enumerated_board() {
    let (b, _turn) = board();
    if b.is("esp32s3") {
        let run = b.ask("reenum", "u", 15, "usb: attached").passed();
        assert!(run.said.contains("the device's new node"), "{}", run.said);
    }
}
