// SPDX-License-Identifier: MIT OR Apache-2.0
//! The crashes a board survived by restarting itself.
//!
//! A board that recovers on its own must not hide that it had to: a crash is
//! never expected, and each one gets a root cause. So a crash is kept across
//! further resets, counted, and shown wherever a person or a tool looks, until
//! someone acknowledges it ([`acknowledge`], the console's `a`). Whether a
//! application's backend has taken it ([`reported`]) is counted apart.
//!
//! The record is in memory the board lends ([`Memory`]): RTC RAM, which a reset
//! leaves alone and a loss of power clears. A crash the power cut follows is
//! gone; storing it in flash is open.
//!
//! Beside it, for every reset and not only a crash: its reason, and how long
//! the run it ended had been up (`keep_uptime`, [`log_restart`]).

pub mod markers;

use core::{
    cell::RefCell,
    fmt::{self, Display, Write as _},
};

use embassy_sync::{
    blocking_mutex::{Mutex, raw::CriticalSectionRawMutex},
    signal::Signal,
};

/// What one crash is described with: a panic's place and message, cut to fit.
const TEXT: usize = 160;
const HEAD: usize = 20;
/// Where in the head its checksum begins.
const SUM: usize = HEAD - 4;
const MAGIC: [u8; 4] = *b"oXc1";
/// The run's uptime and its complement, so noise is not taken for one.
const UPTIME: usize = 8;

/// Memory that survives a reset and not a loss of power.
pub type Memory = [u8; HEAD + 2 * TEXT + UPTIME];
/// [`Memory`] as it is after power-on.
pub const EMPTY: Memory = [0; HEAD + 2 * TEXT + UPTIME];

/// The crashes since power-on, or since the last were acknowledged.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Crashes {
    pub count: u32,
    pub first: &'static str,
    pub last: &'static str,
}

impl Crashes {
    /// The last crash in a few words for a panel: where, without the
    /// directories and the message, or the reset nobody recorded a panic for.
    #[must_use]
    pub fn brief(&self) -> &'static str {
        let place = self.last.split_once(": ").map_or(self.last, |(place, _)| place);
        place.rsplit_once('/').map_or(place, |(_, file)| file)
    }
}

/// Why this boot happened.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Restart {
    #[default]
    PowerUp,
    /// Software or a tool reset the chip.
    Asked,
    /// A panic, or a watchdog with none recorded.
    Watchdog,
    /// A brownout, a glitch or a reason this crate does not know.
    Unexplained,
}

impl Restart {
    fn of(reason: &str, panicked: bool) -> Self {
        if panicked || reason.contains("wdt") || reason.contains("Wdt") {
            Self::Watchdog
        } else if !markers::expected(reason) {
            Self::Unexplained
        } else if reason == markers::POWER_ON {
            Self::PowerUp
        } else {
            Self::Asked
        }
    }

    fn crashed(self) -> bool {
        matches!(self, Self::Watchdog | Self::Unexplained)
    }
}

/// The reset this boot follows, and how long the run it ended was known to be up.
struct LastReset {
    reason: heapless::String<24>,
    ran_s: Option<u32>,
}

impl LastReset {
    fn new(reset: Option<impl fmt::Debug>, uptime: &[u8]) -> Self {
        let mut reason = heapless::String::new();
        // A name cut short is in no list, so it counts as a crash.
        let _ = match reset {
            Some(reset) => write!(reason, "{reset:?}"),
            None => reason.push_str(markers::POWER_ON).map_err(|_| fmt::Error),
        };
        Self { reason, ran_s: read_uptime(uptime) }
    }
}

impl Display for LastReset {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "reset by {}", self.reason)?;
        self.ran_s.map_or(Ok(()), |s| write!(f, ": last alive {s} s after its boot"))
    }
}

fn read_uptime(kept: &[u8]) -> Option<u32> {
    let (value, check) = kept.split_first_chunk()?;
    let value = u32::from_le_bytes(*value);
    (check == (!value).to_le_bytes()).then_some(value)
}

fn write_uptime(kept: &mut [u8], seconds: u32) {
    let (value, check) = kept.split_at_mut(size_of::<u32>());
    value.copy_from_slice(&seconds.to_le_bytes());
    check.copy_from_slice(&(!seconds).to_le_bytes());
}

struct Record {
    head: &'static mut [u8],
    texts: &'static [u8],
    uptime: &'static mut [u8],
    restart: Restart,
    reset: LastReset,
}

static RECORD: Mutex<CriticalSectionRawMutex, RefCell<Option<Record>>> = Mutex::new(RefCell::new(None));
static CHANGED: Signal<CriticalSectionRawMutex, ()> = Signal::new();

/// Take the board's record at boot, once, before anything reads it, and add
/// this boot's crash: `panic` is what the BSP kept of one, `reset` esp-hal's
/// reason. A reset nobody asked for counts without a panic too.
pub fn boot(memory: &'static mut Memory, reset: Option<impl fmt::Debug>, panic: Option<impl Display>) {
    let (head, body) = memory.split_at_mut(HEAD);
    let (texts, uptime) = body.split_at_mut(2 * TEXT);
    let reset = LastReset::new(reset, uptime);
    write_uptime(uptime, 0);
    let restart = record(head, texts, &reset, panic);
    let record = Record { head, texts, uptime, restart, reset };
    RECORD.lock(|r| r.replace(Some(record)));
    CHANGED.signal(());
    log();
}

/// Add this boot's crash to the record, if it was one.
fn record(head: &mut [u8], texts: &mut [u8], reset: &LastReset, panic: Option<impl Display>) -> Restart {
    let restart = Restart::of(&reset.reason, panic.is_some());
    if !restart.crashed() {
        return restart;
    }
    let mut kept = Head::read(head, texts).filter(|kept| !kept.acknowledged).unwrap_or_default();
    let (first, last) = texts.split_at_mut(TEXT);
    kept.count = kept.count.saturating_add(1);
    kept.last = match panic {
        Some(panic) => fill(last, &panic),
        None => fill(last, reset),
    };
    if kept.count == 1 {
        kept.first = kept.last;
        first.copy_from_slice(last);
    }
    head.copy_from_slice(&kept.bytes(texts));
    restart
}

/// The record's head. It is worth something only with its checksum: RTC RAM
/// holds noise after some resets and after a new image.
#[derive(Default)]
struct Head {
    count: u32,
    /// The number of the last crash the backend took.
    reported: u32,
    first: u8,
    last: u8,
    acknowledged: bool,
}

impl Head {
    fn bytes(&self, texts: &[u8]) -> [u8; HEAD] {
        let mut b = [0; HEAD];
        b[..4].copy_from_slice(&MAGIC);
        b[4..8].copy_from_slice(&self.count.to_le_bytes());
        b[8..12].copy_from_slice(&self.reported.to_le_bytes());
        b[12..15].copy_from_slice(&[self.first, self.last, self.acknowledged.into()]);
        let sum =
            b[..SUM].iter().chain(texts).fold(0x811c_9dc5_u32, |h, &b| (h ^ u32::from(b)).wrapping_mul(0x0100_0193));
        b[SUM..].copy_from_slice(&sum.to_le_bytes());
        b
    }

    fn read(head: &[u8], texts: &[u8]) -> Option<Self> {
        let word = |at: usize| head.get(at..).and_then(|b| b.first_chunk()).map_or(0, |b| u32::from_le_bytes(*b));
        let kept =
            Self { count: word(4), reported: word(8), first: head[12], last: head[13], acknowledged: head[14] != 0 };
        (kept.count > 0 && head == kept.bytes(texts)).then_some(kept)
    }

    fn crashes(&self, texts: &'static [u8]) -> Crashes {
        let (first, last) = texts.split_at(TEXT);
        let text = |bytes: &'static [u8], len: u8| {
            bytes.get(..usize::from(len)).and_then(|b| core::str::from_utf8(b).ok()).unwrap_or("?")
        };
        Crashes { count: self.count, first: text(first, self.first), last: text(last, self.last) }
    }
}

impl Record {
    fn shown(&self) -> Option<Crashes> {
        let kept = Head::read(self.head, self.texts)?;
        (!kept.acknowledged).then(|| kept.crashes(self.texts))
    }

    fn unreported(&self) -> [Option<(u32, &'static str)>; 2] {
        let Some(kept) = Head::read(self.head, self.texts) else { return [None; 2] };
        let Crashes { count, first, last } = kept.crashes(self.texts);
        let open = |number, text| (number > kept.reported).then_some((number, text));
        [open(1, first), if count > 1 { open(count, last) } else { None }]
    }

    fn update(&mut self, change: impl FnOnce(&mut Head)) {
        if let Some(mut kept) = Head::read(self.head, self.texts) {
            change(&mut kept);
            self.head.copy_from_slice(&kept.bytes(self.texts));
        }
    }
}

fn with_record<T>(read: impl FnOnce(&mut Record) -> T) -> Option<T> {
    RECORD.lock(|r| r.borrow_mut().as_mut().map(read))
}

/// Write `what` into `out` in place, cut at a character, and return its length.
fn fill(out: &mut [u8], what: &impl Display) -> u8 {
    let mut cursor = Cursor { out, len: 0, cut: false };
    let _ = write!(cursor, "{what}");
    u8::try_from(cursor.len).unwrap_or(0)
}

struct Cursor<'a> {
    out: &'a mut [u8],
    len: usize,
    cut: bool,
}

impl fmt::Write for Cursor<'_> {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        if self.cut {
            return Ok(());
        }
        let free = &mut self.out[self.len..];
        let fits = &s[..s.floor_char_boundary(free.len())];
        free[..fits.len()].copy_from_slice(fits.as_bytes());
        self.len = self.len.saturating_add(fits.len());
        self.cut = fits.len() < s.len();
        Ok(())
    }
}

/// Why this boot happened; a power-up before [`boot`].
#[must_use]
pub fn restart() -> Restart {
    with_record(|r| r.restart).unwrap_or_default()
}

/// The crashes not acknowledged yet, `None` if there are none.
#[must_use]
pub fn crashes() -> Option<Crashes> {
    with_record(|r| r.shown()).flatten()
}

/// Until [`crashes`] may differ from what it was at the last call. One task
/// waits at a time: the one that publishes them.
pub async fn changed() {
    CHANGED.wait().await;
}

/// Log the crashes not acknowledged yet, at error. Called at boot;
/// repeated by the application, so a console opened later shows them too.
pub fn log() {
    let Some(Crashes { count, first, last, .. }) = crashes() else { return };
    let mark = markers::CRASH;
    log::error!("{mark} {count} since power-on, not acknowledged (console `a`); first: {first}");
    if count > 1 {
        log::error!("{mark} last: {last}");
    }
}

/// Log why the board last restarted, expected or not: what its console answers to `v`.
pub fn log_restart() {
    // Copied out, so no line is written under the lock.
    let mut line = heapless::String::<80>::new();
    let _ = with_record(|r| write!(line, "{}", r.reset));
    log::info!("last {line}");
}

/// Keep how long this run is up, so the boot after a reset can tell. A task of
/// the board's main executor. It is up to 2 s short, and a hang shows as
/// the uptime at its last turn.
#[cfg(feature = "console")]
pub async fn keep_uptime() -> ! {
    use embassy_time::{Duration, Instant, Timer};
    const EVERY: Duration = Duration::from_secs(2);
    loop {
        alive(u32::try_from(Instant::now().as_secs()).unwrap_or(u32::MAX));
        Timer::after(EVERY).await;
    }
}

/// The board is up for `seconds`: one turn of `keep_uptime`, for a loop of the application's own.
pub fn alive(seconds: u32) {
    with_record(|r| write_uptime(r.uptime, seconds));
}

/// Someone has seen the crashes: stop showing them. Those the backend
/// has not taken stay recorded for it, until it has or the board crashes again.
pub fn acknowledge() {
    if crashes().is_some() {
        with_record(|r| r.update(|kept| kept.acknowledged = true));
        CHANGED.signal(());
        log::warn!("crashes acknowledged");
    }
}

/// The crashes the backend has not taken yet, with their numbers,
/// oldest first. Between the first and the last only the count is known.
pub fn unreported() -> impl Iterator<Item = (u32, &'static str)> {
    with_record(|r| r.unreported()).unwrap_or_default().into_iter().flatten()
}

/// The backend has taken crash `number`. It is still shown.
pub fn reported(number: u32) {
    with_record(|r| r.update(|kept| kept.reported = kept.reported.max(number)));
}

#[cfg(test)]
mod tests {
    use core::{
        future::Future as _,
        pin::pin,
        task::{Context, Waker},
    };

    use super::*;

    #[derive(Debug, Clone, Copy)]
    enum Reason {
        ChipPowerOn,
        CoreSw,
        SysRtcWdt,
        SysRwdt,
        SysBrownOut,
        CpuLockup,
    }
    use Reason::{ChipPowerOn, CoreSw, CpuLockup, SysBrownOut, SysRtcWdt, SysRwdt};

    /// RTC RAM across resets: each boot lends the same bytes again.
    struct Board(Memory);

    impl Board {
        fn boot(&mut self, reset: Reason, panic: Option<&str>) -> Option<Crashes> {
            self.restart(reset, panic);
            self.with(|r| r.shown())
        }

        fn restart(&mut self, reset: Reason, panic: Option<&str>) -> Restart {
            let (head, body) = self.0.split_at_mut(HEAD);
            let (texts, uptime) = body.split_at_mut(2 * TEXT);
            record(head, texts, &LastReset::new(Some(reset), uptime), panic)
        }

        fn with<T>(&mut self, act: impl FnOnce(&mut Record) -> T) -> T {
            let (head, body) = Box::leak(Box::new(self.0)).split_at_mut(HEAD);
            let (texts, uptime) = body.split_at_mut(2 * TEXT);
            let reset = LastReset::new(Some(ChipPowerOn), uptime);
            let mut record = Record { head, texts, uptime, restart: Restart::PowerUp, reset };
            let result = act(&mut record);
            self.0[..HEAD].copy_from_slice(record.head);
            self.0[HEAD + 2 * TEXT..].copy_from_slice(record.uptime);
            result
        }
    }

    #[test]
    fn a_reset_someone_asked_for_is_no_crash() {
        let mut board = Board(EMPTY);
        assert_eq!(board.boot(ChipPowerOn, None), None);
        assert_eq!(board.boot(CoreSw, None), None);
        assert_eq!(board.0, EMPTY);
    }

    #[test]
    fn each_restart_has_its_kind() {
        let kind = |reset, panic| Board(EMPTY).restart(reset, panic);
        assert_eq!(kind(ChipPowerOn, None), Restart::PowerUp);
        assert_eq!(kind(CoreSw, None), Restart::Asked);
        assert_eq!(kind(CoreSw, Some("x")), Restart::Watchdog, "a software reset ends a panic on the ESP32-S31");
        assert_eq!(kind(SysRtcWdt, None), Restart::Watchdog);
        assert_eq!(kind(SysRwdt, None), Restart::Watchdog);
        assert_eq!(kind(SysBrownOut, None), Restart::Unexplained);
        assert_eq!(kind(CpuLockup, None), Restart::Unexplained);
    }

    #[test]
    fn a_crash_is_kept_over_the_resets_after_it() {
        let mut board = Board(EMPTY);
        let seen = board.boot(SysRtcWdt, Some("src/a.rs:1:2: boom")).unwrap();
        assert_eq!((seen.count, seen.first), (1, "src/a.rs:1:2: boom"));
        assert_eq!(board.boot(CoreSw, None), Some(seen));
    }

    #[test]
    fn the_first_of_several_crashes_is_not_lost() {
        let mut board = Board(EMPTY);
        board.boot(SysRtcWdt, Some("src/a.rs:1:2: the cause"));
        board.boot(SysRtcWdt, Some("src/b.rs:3:4: the next"));
        let seen = board.boot(SysRtcWdt, None).unwrap();
        assert_eq!((seen.count, seen.first, seen.last), (3, "src/a.rs:1:2: the cause", "reset by SysRtcWdt"));
    }

    #[test]
    fn each_crash_is_reported_once_and_still_shown() {
        let mut board = Board(EMPTY);
        board.boot(SysRtcWdt, Some("one"));
        assert_eq!(board.with(|r| r.unreported()), [Some((1, "one")), None]);
        board.boot(CoreSw, None);
        assert_eq!(board.with(|r| r.unreported()), [Some((1, "one")), None], "a reset before the answer");
        board.with(|r| r.update(|kept| kept.reported = 1));
        board.boot(SysRtcWdt, Some("two"));
        board.boot(SysRtcWdt, Some("three"));
        assert_eq!(board.with(|r| r.unreported()), [None, Some((3, "three"))]);
        board.with(|r| r.update(|kept| kept.reported = 3));
        assert_eq!(board.with(|r| r.unreported()), [None, None]);
        assert_eq!(board.boot(CoreSw, None).unwrap().count, 3);
    }

    #[test]
    fn an_acknowledged_crash_is_still_reported_and_the_next_starts_over() {
        let mut board = Board(EMPTY);
        board.boot(SysRtcWdt, Some("one"));
        board.with(|r| r.update(|kept| kept.acknowledged = true));
        assert_eq!(board.boot(CoreSw, None), None);
        assert_eq!(board.with(|r| r.unreported()), [Some((1, "one")), None]);
        let next = board.boot(SysRtcWdt, Some("two")).unwrap();
        assert_eq!(next, Crashes { count: 1, first: "two", last: "two" });
    }

    #[test]
    fn noise_and_a_torn_record_are_not_crashes() {
        assert_eq!(Board([0x5a; EMPTY.len()]).boot(ChipPowerOn, None), None);
        let mut board = Board(EMPTY);
        board.boot(SysRtcWdt, Some("x"));
        for at in [4, 8, 12, HEAD, HEAD + TEXT + 1] {
            let mut torn = Board(board.0);
            torn.0[at] ^= 1;
            assert_eq!(torn.boot(CoreSw, None), None, "byte {at}");
        }
    }

    #[test]
    fn a_reset_tells_how_long_the_run_before_was_up() {
        let mut board = Board(EMPTY);
        let last = |board: &Board, reset| LastReset::new(Some(reset), &board.0[HEAD + 2 * TEXT..]).to_string();
        assert_eq!(last(&board, ChipPowerOn), "reset by ChipPowerOn", "RTC RAM lost with the power");
        board.with(|r| write_uptime(r.uptime, 143));
        assert_eq!(last(&board, CoreSw), "reset by CoreSw: last alive 143 s after its boot");
        let seen = board.boot(SysRtcWdt, None).unwrap();
        assert_eq!((seen.last, seen.brief()), (last(&board, SysRtcWdt).as_str(), "reset by SysRtcWdt"));
        board.0[HEAD + 2 * TEXT] ^= 1;
        assert_eq!(last(&board, CoreSw), "reset by CoreSw", "a torn uptime is none");
    }

    #[test]
    fn a_long_text_is_cut_at_a_character() {
        let seen = Board(EMPTY).boot(SysRtcWdt, Some(&"ä".repeat(TEXT))).unwrap();
        assert_eq!(seen.last, "ä".repeat(TEXT / 2));
        let seen = Board(EMPTY).boot(SysRtcWdt, Some(&format!("x{}", "ä".repeat(TEXT)))).unwrap();
        assert_eq!(seen.last.len(), TEXT - 1);
        let mut out = [0; 3];
        assert_eq!(fill(&mut out, &format_args!("{}{}{}", "ab", 'ä', 'c')), 2, "nothing follows a cut");
    }

    #[test]
    fn the_panel_gets_the_place() {
        let brief = |panic| Board(EMPTY).boot(SysRtcWdt, panic).unwrap().brief();
        assert_eq!(brief(Some("crates/x/src/ui/console.rs:160:20: a/b: c (reason 0x1)")), "console.rs:160:20");
        assert_eq!(brief(Some("src/board.rs (reason 0x4fc045fa)")), "board.rs (reason 0x4fc045fa)");
        assert_eq!(brief(None), "reset by SysRtcWdt");
    }

    /// The only test on the program's one record.
    fn changed_now() -> bool {
        let mut cx = Context::from_waker(Waker::noop());
        pin!(changed()).poll(&mut cx).is_ready()
    }

    #[test]
    fn it_is_shown_until_acknowledged_and_unreported_until_taken() {
        assert_eq!((crashes(), restart()), (None, Restart::PowerUp), "before the boot step");
        boot(Box::leak(Box::new(EMPTY)), Some(SysRtcWdt), Some("src/a.rs:1:2: boom"));
        assert_eq!((crashes().unwrap().last, restart()), ("src/a.rs:1:2: boom", Restart::Watchdog));
        alive(7);
        assert_eq!(with_record(|r| read_uptime(r.uptime)), Some(Some(7)));
        assert!(changed_now());
        assert!(!changed_now(), "told once");
        acknowledge();
        assert!(changed_now());
        assert_eq!(crashes(), None);
        acknowledge();
        assert!(!changed_now(), "nothing was left to acknowledge");
        assert_eq!(unreported().collect::<Vec<_>>(), [(1, "src/a.rs:1:2: boom")]);
        reported(1);
        assert_eq!(unreported().count(), 0);
        assert_eq!(with_record(|r| r.shown()), Some(None), "nor does the next boot show it");
    }
}
