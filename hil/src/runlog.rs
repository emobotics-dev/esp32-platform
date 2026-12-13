// SPDX-License-Identifier: MIT OR Apache-2.0
//! A run's files, one set per run, bounded per board.
//!
//! Boundary: **naming a run's files, pointing at the latest, and dropping the
//! oldest.** Writing them is the run's.
//!
//! One transcript per board, rewritten by every run, kept only the last boot:
//! when a board looked crashed, the boots before it were gone. Each run now
//! writes `<board>-<UTC stamp>-<kind>.log`, and `<board>-transcript.log` links
//! to the latest transcript, so a reader of that name reads what it always did.

use std::{
    fs, io,
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

/// A board's runs are kept up to this many bytes, newest first.
pub const KEEP_BYTES: u64 = 256 * 1024 * 1024;
/// And up to this many runs, however small.
pub const KEEP_RUNS: usize = 500;

/// The files of one run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunFiles {
    pub stamp: String,
    pub transcript: PathBuf,
    pub writer_stderr: PathBuf,
    pub probe_rs: PathBuf,
}

impl RunFiles {
    /// The files of a run of `board_id` started at `now`, under `out`.
    #[must_use]
    pub fn new(out: &Path, board_id: &str, now: SystemTime) -> Self {
        let stamp = stamp(now);
        let file = |kind: &str| out.join(format!("{}-{stamp}-{kind}.log", prefix(board_id)));
        Self { transcript: file("transcript"), writer_stderr: file("writer-stderr"), probe_rs: file("probe-rs"), stamp }
    }
}

/// The name a board's latest transcript is read by.
#[must_use]
pub fn latest(out: &Path, board_id: &str) -> PathBuf {
    out.join(format!("{}-transcript.log", prefix(board_id)))
}

/// Point [`latest`] at `transcript`. A transcript from before runs were stamped
/// still under that name is kept, stamped with its modification time.
///
/// # Errors
/// If the link or the rename cannot be made.
pub fn link_latest(out: &Path, board_id: &str, transcript: &Path) -> io::Result<()> {
    let link = latest(out, board_id);
    if let Ok(meta) = fs::symlink_metadata(&link)
        && meta.is_file()
    {
        let old = RunFiles::new(out, board_id, meta.modified()?);
        fs::rename(&link, old.transcript)?;
    }
    let name = transcript.file_name().ok_or_else(|| io::Error::other("a transcript has a file name"))?;
    let fresh = out.join(format!("{}-transcript.log.new", prefix(board_id)));
    let _ = fs::remove_file(&fresh);
    std::os::unix::fs::symlink(name, &fresh)?;
    fs::rename(fresh, link)
}

/// Remove `board_id`'s oldest runs under `out` until what is left fits
/// [`KEEP_BYTES`] and [`KEEP_RUNS`]. The run stamped `current` is never removed.
///
/// # Errors
/// If `out` cannot be listed or a file cannot be removed.
pub fn prune(out: &Path, board_id: &str, current: &str) -> io::Result<usize> {
    prune_to(out, board_id, current, KEEP_BYTES, KEEP_RUNS)
}

fn prune_to(out: &Path, board_id: &str, current: &str, keep_bytes: u64, keep_runs: usize) -> io::Result<usize> {
    let head = format!("{}-", prefix(board_id));
    let mut runs: std::collections::BTreeMap<String, Vec<(PathBuf, u64)>> = std::collections::BTreeMap::new();
    for entry in fs::read_dir(out)? {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().into_owned();
        let Some(stamp) = name.strip_prefix(&head).and_then(stamp_of) else { continue };
        let meta = entry.metadata()?;
        if meta.is_file() {
            runs.entry(stamp.to_owned()).or_default().push((entry.path(), meta.len()));
        }
    }
    let (mut bytes, mut kept, mut removed) = (0u64, 0usize, 0usize);
    for (stamp, files) in runs.iter().rev() {
        let size: u64 = files.iter().map(|(_, len)| len).sum();
        let fits = kept < keep_runs && bytes.saturating_add(size) <= keep_bytes;
        if fits || stamp == current {
            bytes = bytes.saturating_add(size);
            kept += 1;
            continue;
        }
        for (path, _) in files {
            fs::remove_file(path)?;
            removed += 1;
        }
    }
    Ok(removed)
}

/// `board_id` as a file name: a MAC's colons are not portable.
fn prefix(board_id: &str) -> String {
    board_id.replace(':', "-")
}

/// The stamp a run's file name carries after its board, if it has one.
fn stamp_of(rest: &str) -> Option<&str> {
    let stamp = rest.get(..STAMP_LEN)?;
    let shape = stamp.bytes().enumerate().all(|(i, b)| match i {
        8 => b == b'T',
        15 => b == b'.',
        19 => b == b'Z',
        _ => b.is_ascii_digit(),
    });
    (shape && rest[STAMP_LEN..].starts_with('-')).then_some(stamp)
}

/// `YYYYMMDDTHHMMSS.mmmZ`: sorts as it reads.
const STAMP_LEN: usize = 20;

/// `now` in UTC as [`STAMP_LEN`] characters.
fn stamp(now: SystemTime) -> String {
    let since = now.duration_since(UNIX_EPOCH).unwrap_or_default();
    let secs = since.as_secs();
    let (days, day) = (secs / 86_400, secs % 86_400);
    let (y, m, d) = civil(days);
    format!("{y:04}{m:02}{d:02}T{:02}{:02}{:02}.{:03}Z", day / 3600, day % 3600 / 60, day % 60, since.subsec_millis())
}

/// The proleptic Gregorian date `days` after 1970-01-01 (Howard Hinnant's
/// `civil_from_days`, for days on or after the epoch).
fn civil(days: u64) -> (u64, u64, u64) {
    let z = days + 719_468;
    let era = z / 146_097;
    let doe = z % 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + u64::from(m <= 2);
    (y, m, d)
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    const BOARD: &str = "24:58:7C:E9:32:48";

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("esp32-hil-runlog-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("scratch");
        dir
    }

    fn at(secs: u64, millis: u64) -> SystemTime {
        UNIX_EPOCH + Duration::from_secs(secs) + Duration::from_millis(millis)
    }

    #[test]
    fn a_stamp_is_utc_to_the_millisecond() {
        assert_eq!(stamp(at(0, 0)), "19700101T000000.000Z");
        // 2026-12-13 06:44:01.123 UTC.
        assert_eq!(stamp(at(1_797_144_241, 123)), "20261213T064401.123Z");
        // A leap day.
        assert_eq!(stamp(at(951_782_400, 0)), "20000229T000000.000Z");
    }

    #[test]
    fn a_runs_files_share_its_stamp() {
        let f = RunFiles::new(Path::new("out"), BOARD, at(1_797_144_241, 123));
        assert_eq!(f.transcript, Path::new("out/24-58-7C-E9-32-48-20261213T064401.123Z-transcript.log"));
        assert_eq!(f.writer_stderr, Path::new("out/24-58-7C-E9-32-48-20261213T064401.123Z-writer-stderr.log"));
        assert_eq!(f.probe_rs, Path::new("out/24-58-7C-E9-32-48-20261213T064401.123Z-probe-rs.log"));
    }

    /// The latest name follows each run, and a transcript from before stamps is kept.
    #[test]
    fn the_latest_name_follows_each_run_and_keeps_an_unstamped_one() {
        let out = scratch("latest");
        fs::write(latest(&out, BOARD), "before stamps").expect("old transcript");
        let first = RunFiles::new(&out, BOARD, at(100, 0));
        fs::write(&first.transcript, "first").expect("first");
        link_latest(&out, BOARD, &first.transcript).expect("link");
        assert_eq!(fs::read_to_string(latest(&out, BOARD)).expect("read"), "first");
        let second = RunFiles::new(&out, BOARD, at(200, 0));
        fs::write(&second.transcript, "second").expect("second");
        link_latest(&out, BOARD, &second.transcript).expect("link");
        assert_eq!(fs::read_to_string(latest(&out, BOARD)).expect("read"), "second");
        let kept: Vec<String> =
            fs::read_dir(&out).expect("list").filter_map(|e| fs::read_to_string(e.ok()?.path()).ok()).collect();
        assert!(kept.contains(&"before stamps".to_string()), "{kept:?}");
        assert!(kept.contains(&"first".to_string()), "{kept:?}");
    }

    /// The oldest runs go first, a run's files together, another board's never.
    #[test]
    fn pruning_drops_whole_runs_oldest_first() {
        let out = scratch("prune");
        let runs: Vec<RunFiles> = (1..=4).map(|s| RunFiles::new(&out, BOARD, at(s * 100, 0))).collect();
        for r in &runs {
            fs::write(&r.transcript, [0u8; 10]).expect("transcript");
            fs::write(&r.writer_stderr, [0u8; 5]).expect("stderr");
        }
        let other = RunFiles::new(&out, "1C:DB:D4:BA:7D:8C", at(50, 0));
        fs::write(&other.transcript, [0u8; 10]).expect("other board");

        // Room for two runs of 15 bytes.
        assert_eq!(prune_to(&out, BOARD, &runs[3].stamp, 30, KEEP_RUNS).expect("prune"), 4);
        assert!(!runs[0].transcript.exists() && !runs[1].writer_stderr.exists());
        assert!(runs[2].transcript.exists() && runs[3].writer_stderr.exists());
        assert!(other.transcript.exists());
    }

    /// The current run stays whatever its size, and the run count bounds small runs.
    #[test]
    fn the_current_run_stays_and_the_count_bounds_the_rest() {
        let out = scratch("current");
        let old = RunFiles::new(&out, BOARD, at(100, 0));
        let mid = RunFiles::new(&out, BOARD, at(200, 0));
        let now = RunFiles::new(&out, BOARD, at(300, 0));
        fs::write(&old.transcript, [0u8; 1]).expect("old");
        fs::write(&mid.transcript, [0u8; 1]).expect("mid");
        fs::write(&now.probe_rs, [0u8; 100]).expect("now");
        assert_eq!(prune_to(&out, BOARD, &now.stamp, 10, KEEP_RUNS).expect("prune"), 2);
        assert!(now.probe_rs.exists());

        fs::write(&old.transcript, [0u8; 1]).expect("old");
        fs::write(&mid.transcript, [0u8; 1]).expect("mid");
        assert_eq!(prune_to(&out, BOARD, &now.stamp, KEEP_BYTES, 2).expect("prune"), 1);
        assert!(!old.transcript.exists() && mid.transcript.exists());
    }

    #[test]
    fn only_a_stamped_name_is_a_run() {
        assert_eq!(stamp_of("20261213T064401.123Z-transcript.log"), Some("20261213T064401.123Z"));
        assert_eq!(stamp_of("transcript.log"), None);
        assert_eq!(stamp_of("20261213T064401.123Z"), None);
        assert_eq!(stamp_of("CD-20261213T064401.123Z-transcript.log"), None);
    }
}
