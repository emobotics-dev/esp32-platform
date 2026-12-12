// SPDX-License-Identifier: MIT OR Apache-2.0
//! The console as the `log` backend: the application's filter spec decides what
//! is queued, [`super::queue`] queues it.

use core::sync::atomic::{AtomicBool, AtomicU8, AtomicUsize, Ordering::Relaxed};

use log::{Level, LevelFilter, Log, Metadata, Record};

use super::{filter, markers, queue::push_line};

/// The spec [`init`] was given, as a pointer pair rather than behind a lock:
/// `enabled` runs on every log call past `log`'s own gate. Written once, before
/// any task logs; null reads as `info`.
static SPEC_PTR: AtomicUsize = AtomicUsize::new(0);
static SPEC_LEN: AtomicUsize = AtomicUsize::new(0);
/// The spec's bare level, answered without reading the spec.
static DEFAULT: AtomicU8 = AtomicU8::new(LevelFilter::Info as u8);
/// Whether a `target=level` directive exists. Without one, `enabled` is a load
/// and a compare.
static DIRECTIVES: AtomicBool = AtomicBool::new(false);

fn spec() -> &'static str {
    let ptr = SPEC_PTR.load(Relaxed) as *const u8;
    if ptr.is_null() {
        return "info";
    }
    // SAFETY: written once in `init` from a `&'static str`, never changed.
    unsafe { core::str::from_utf8_unchecked(core::slice::from_raw_parts(ptr, SPEC_LEN.load(Relaxed))) }
}

fn level_from_u8(v: u8) -> LevelFilter {
    match v {
        0 => LevelFilter::Off,
        1 => LevelFilter::Error,
        2 => LevelFilter::Warn,
        3 => LevelFilter::Info,
        4 => LevelFilter::Debug,
        _ => LevelFilter::Trace,
    }
}

struct Logger;

impl Log for Logger {
    fn enabled(&self, meta: &Metadata) -> bool {
        if meta.level() <= level_from_u8(DEFAULT.load(Relaxed)) {
            return true;
        }
        DIRECTIVES.load(Relaxed) && meta.level() <= filter::level_for(spec(), meta.target())
    }

    fn log(&self, record: &Record) {
        if !self.enabled(record.metadata()) {
            return;
        }
        // One width for every level: scrapers read the columns.
        let level = match record.level() {
            Level::Error => "ERROR",
            Level::Warn => "WARN ",
            Level::Info => "INFO ",
            Level::Debug => "DEBUG",
            Level::Trace => "TRACE",
        };
        push_line(level, *record.args());
    }

    fn flush(&self) {}
}

static LOGGER: Logger = Logger;

/// Make the console the `log` backend, filtered by `spec`, an `env_logger` spec
/// such as `info,sdspi=debug`: typically the application's `ESP_LOG` at its
/// compile time.
///
/// Call once, early: lines queue in the ring until a drain runs, and a call
/// before `esp_hal::init` is fine. [`super::install`] calls it too.
pub fn init(spec: &'static str) {
    SPEC_LEN.store(spec.len(), Relaxed);
    SPEC_PTR.store(spec.as_ptr() as usize, Relaxed);
    let summary = filter::summarize(spec);
    DEFAULT.store(summary.default as u8, Relaxed);
    DIRECTIVES.store(summary.directives, Relaxed);
    // Set already, by an earlier call: the logger is this one either way.
    let _ = log::set_logger(&LOGGER);
    log::set_max_level(summary.max);
    // Proves the filter passes `debug` when the spec asks for it: the debug
    // channel was once dead for weeks with nothing failing.
    log::debug!("{} spec={spec}", markers::DBG_SELFTEST);
}
