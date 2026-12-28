// SPDX-License-Identifier: MIT OR Apache-2.0
//! What a crash looks like on a console. The boards print by these constants,
//! a test harness judges with [`shows_crash`].

/// Begins the line a board repeats until its crashes are acknowledged.
pub const CRASH: &str = "[CRASH]";

/// Begins the line a panic handler prints before the board resets.
pub const PANIC: &str = "[PANIC]";

/// Begins the line after a [`PANIC`] that was a CPU exception: the PC that
/// trapped, in hex, for a host to resolve against the image.
pub const TRAP: &str = "trap: pc ";

/// Any of these in a line is a crash: ours, both boards' panic print, and what
/// images before [`CRASH`] logged on the boot after one, and ESP-IDF's.
pub const MARKERS: [&str; 5] = [CRASH, PANIC, "[bc] previous panic", "[prev-panic]", "Guru Meditation"];

/// Whether `marker` is one of [`MARKERS`]: a board asserts it of its BSP's own.
#[must_use]
pub const fn known(marker: &str) -> bool {
    let marker = marker.as_bytes();
    let mut i = 0;
    while i < MARKERS.len() {
        let ours = MARKERS[i].as_bytes();
        let mut at = 0;
        while at < ours.len() && at < marker.len() && ours[at] == marker[at] {
            at = at.saturating_add(1);
        }
        if at == ours.len() && at == marker.len() {
            return true;
        }
        i = i.saturating_add(1);
    }
    false
}

/// Precedes `Some(<reason>)` in the boot line.
pub const RESET_REASON: &str = "reset reason = ";

/// How esp-hal names the reset by power.
pub const POWER_ON: &str = "ChipPowerOn";

/// The resets someone asked for, as esp-hal names them on either chip: power,
/// software (the console's `R`), and the USB and JTAG tools. A watchdog, a
/// brownout, a glitch or a reason not listed is a crash.
pub const EXPECTED_RESETS: [&str; 6] = ["ChipPowerOn", "CoreSw", "CpuSw", "CoreUsbUart", "CoreUsbJtag", "CpuJtag"];

/// Whether `reason` is a reset someone asked for.
#[must_use]
pub fn expected(reason: &str) -> bool {
    EXPECTED_RESETS.contains(&reason)
}

/// Whether a console line shows a crash.
#[must_use]
pub fn shows_crash(line: &str) -> bool {
    MARKERS.iter().any(|marker| line.contains(marker))
        || line
            .split_once(RESET_REASON)
            .and_then(|(_, rest)| rest.strip_prefix("Some(")?.split_once(')'))
            .is_some_and(|(reason, _)| !expected(reason))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_marker_is_known_whole() {
        assert!(MARKERS.iter().all(|m| known(m)));
        assert!(!known("[PANIC") && !known("[PANIC]!") && !known(""));
    }

    /// Captured lines, `crash` or `fine` first.
    #[test]
    fn captured_lines_are_judged_as_marked() {
        let lines = include_str!("../../tests/fixtures/console-lines.txt").lines().filter(|l| !l.starts_with('#'));
        let (mut crashes, mut fine) = (0, 0);
        for line in lines {
            let (verdict, text) = line.split_once('\t').unwrap();
            assert_eq!(shows_crash(text), verdict == "crash", "{text}");
            if verdict == "crash" { crashes += 1 } else { fine += 1 }
        }
        assert!(crashes > 5 && fine > 5, "{crashes} {fine}");
    }
}
