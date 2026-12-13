// SPDX-License-Identifier: MIT OR Apache-2.0
//! The console's level filter: an `env_logger` spec such as `info,sdspi=debug`.
//!
//! A bare level is the default; of the `target=level` directives, the one with
//! the longest prefix of a record's target decides it.

use log::LevelFilter;

/// What a spec decides without a target: the logger's fast path.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Summary {
    /// The bare level, or `info` if the spec names none.
    pub default: LevelFilter,
    /// Whether any directive names a target.
    pub directives: bool,
    /// The most verbose level the spec lets through anywhere: `log`'s global gate.
    pub max: LevelFilter,
}

/// The level `name` spells, if it spells one.
#[must_use]
pub fn level_of(name: &str) -> Option<LevelFilter> {
    match name.trim() {
        "off" => Some(LevelFilter::Off),
        "error" => Some(LevelFilter::Error),
        "warn" => Some(LevelFilter::Warn),
        "info" => Some(LevelFilter::Info),
        "debug" => Some(LevelFilter::Debug),
        "trace" => Some(LevelFilter::Trace),
        _ => None,
    }
}

/// Directives a spec may hold past its bare level; more are reported, not kept.
pub const MAX_DIRECTIVES: usize = 16;

/// A `target=level` directive, as where its trimmed target sits in the spec.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Directive {
    /// The target's byte offset in the spec.
    pub start: u16,
    /// The target's length in bytes.
    pub len: u8,
    /// The level the directive lets through.
    pub level: LevelFilter,
}

/// A spec parsed once: its summary and its directives, so a log call searches
/// no text.
#[derive(Clone, Copy, Debug)]
pub struct Parsed {
    /// What the spec decides without a target.
    pub summary: Summary,
    directives: [Directive; MAX_DIRECTIVES],
    count: usize,
    /// Directives not kept: past [`MAX_DIRECTIVES`], a target over 255 bytes or
    /// a spec over 64 KiB.
    pub dropped: usize,
}

impl Parsed {
    /// The directives kept, in spec order.
    #[must_use]
    pub fn directives(&self) -> &[Directive] {
        self.directives.get(..self.count).unwrap_or(&[])
    }
}

/// Parse `spec` into its summary and directives.
#[must_use]
pub fn parse(spec: &str) -> Parsed {
    const NONE: Directive = Directive { start: 0, len: 0, level: LevelFilter::Off };
    let mut parsed = Parsed {
        summary: Summary { default: LevelFilter::Info, directives: false, max: LevelFilter::Off },
        directives: [NONE; MAX_DIRECTIVES],
        count: 0,
        dropped: 0,
    };
    let mut offset = 0usize;
    for directive in spec.split(',') {
        let at = offset;
        offset = offset.saturating_add(directive.len()).saturating_add(1);
        let Some((target, level)) = directive.split_once('=') else {
            parsed.summary.default = level_of(directive).unwrap_or(parsed.summary.default);
            continue;
        };
        let Some(level) = level_of(level) else { continue };
        parsed.summary.directives = true;
        parsed.summary.max = parsed.summary.max.max(level);
        let trimmed = target.trim();
        let lead = target.len().saturating_sub(target.trim_start().len());
        let start = u16::try_from(at.saturating_add(lead));
        let len = u8::try_from(trimmed.len());
        match (start, len, parsed.directives.get_mut(parsed.count)) {
            (Ok(start), Ok(len), Some(slot)) => {
                *slot = Directive { start, len, level };
                parsed.count = parsed.count.saturating_add(1);
            }
            _ => parsed.dropped = parsed.dropped.saturating_add(1),
        }
    }
    parsed.summary.max = parsed.summary.max.max(parsed.summary.default);
    parsed
}

/// The spec's default level, whether it has directives, and its global gate.
#[must_use]
pub fn summarize(spec: &str) -> Summary {
    parse(spec).summary
}

/// The level for records of `target`: of `directives` in `spec`, the longest
/// target that prefixes it decides, else `default`.
#[must_use]
pub fn level_in(
    spec: &str,
    directives: impl IntoIterator<Item = Directive>,
    default: LevelFilter,
    target: &str,
) -> LevelFilter {
    let (mut best, mut best_len) = (default, 0);
    for d in directives {
        let end = usize::from(d.start).saturating_add(usize::from(d.len));
        let Some(prefix) = spec.as_bytes().get(usize::from(d.start)..end) else { continue };
        if usize::from(d.len) > best_len && target.as_bytes().starts_with(prefix) {
            (best, best_len) = (d.level, usize::from(d.len));
        }
    }
    best
}

/// The level `spec` lets through for records of `target`.
#[must_use]
pub fn level_for(spec: &str, target: &str) -> LevelFilter {
    let parsed = parse(spec);
    level_in(spec, parsed.directives().iter().copied(), parsed.summary.default, target)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_empty_spec_is_info() {
        let s = summarize("");
        assert_eq!(s.default, LevelFilter::Info);
        assert!(!s.directives);
        assert_eq!(s.max, LevelFilter::Info);
    }

    #[test]
    fn a_bare_level_is_the_default_and_the_gate() {
        let s = summarize("warn");
        assert_eq!(s.default, LevelFilter::Warn);
        assert_eq!(s.max, LevelFilter::Warn);
        assert_eq!(level_for("warn", "any::module"), LevelFilter::Warn);
    }

    #[test]
    fn a_directive_raises_the_gate_but_not_the_default() {
        let s = summarize("info,sdspi=debug");
        assert_eq!(s.default, LevelFilter::Info);
        assert!(s.directives);
        assert_eq!(s.max, LevelFilter::Debug);
    }

    #[test]
    fn the_longest_matching_prefix_decides() {
        let spec = "warn,app=info,app::radio=trace";
        assert_eq!(level_for(spec, "app::radio::scan"), LevelFilter::Trace);
        assert_eq!(level_for(spec, "app::ui"), LevelFilter::Info);
        assert_eq!(level_for(spec, "esp_hal::uart"), LevelFilter::Warn);
    }

    #[test]
    fn a_directive_quiets_its_target_below_the_default() {
        assert_eq!(level_for("debug,noisy=warn", "noisy::driver"), LevelFilter::Warn);
        assert_eq!(level_for("debug,noisy=warn", "app"), LevelFilter::Debug);
    }

    #[test]
    fn a_misspelt_level_is_ignored() {
        assert_eq!(summarize("verbose").default, LevelFilter::Info);
        assert_eq!(level_for("info,app=loud", "app"), LevelFilter::Info);
    }

    #[test]
    fn spaces_around_names_are_allowed() {
        assert_eq!(level_for(" error , app = debug ", "app"), LevelFilter::Debug);
        assert_eq!(summarize(" error , app = debug ").default, LevelFilter::Error);
    }

    #[test]
    fn directives_point_at_their_trimmed_targets() {
        let spec = "warn, app = info,app::radio=trace";
        let parsed = parse(spec);
        let targets: Vec<&str> =
            parsed.directives().iter().map(|d| &spec[usize::from(d.start)..][..usize::from(d.len)]).collect();
        assert_eq!(targets, ["app", "app::radio"]);
        assert_eq!(parsed.dropped, 0);
    }

    #[test]
    fn directives_past_the_table_are_counted_as_dropped() {
        let spec = (0..=MAX_DIRECTIVES).fold(String::new(), |mut s, i| {
            use std::fmt::Write as _;
            let _ = write!(s, "t{i}=debug,");
            s
        });
        let parsed = parse(&spec);
        assert_eq!(parsed.directives().len(), MAX_DIRECTIVES);
        assert_eq!(parsed.dropped, 1);
        assert_eq!(level_for(&spec, "t0"), LevelFilter::Debug);
    }

    #[test]
    fn a_misspelt_directive_is_neither_kept_nor_dropped() {
        let parsed = parse("info,app=loud");
        assert_eq!(parsed.directives(), []);
        assert_eq!(parsed.dropped, 0);
        assert!(!parsed.summary.directives);
    }
}
