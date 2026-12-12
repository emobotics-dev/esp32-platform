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

/// The spec's default level, whether it has directives, and its global gate.
#[must_use]
pub fn summarize(spec: &str) -> Summary {
    let mut default = LevelFilter::Info;
    let mut directives = false;
    let mut most = LevelFilter::Off;
    for directive in spec.split(',') {
        match directive.split_once('=') {
            None => default = level_of(directive).unwrap_or(default),
            Some((_, level)) => {
                directives = true;
                most = most.max(level_of(level).unwrap_or(LevelFilter::Off));
            }
        }
    }
    Summary { default, directives, max: most.max(default) }
}

/// The level `spec` lets through for records of `target`.
#[must_use]
pub fn level_for(spec: &str, target: &str) -> LevelFilter {
    let mut best = summarize(spec).default;
    let mut best_len = 0;
    for (prefix, level) in spec.split(',').filter_map(|d| d.split_once('=')) {
        let prefix = prefix.trim();
        if target.starts_with(prefix)
            && prefix.len() > best_len
            && let Some(level) = level_of(level)
        {
            best = level;
            best_len = prefix.len();
        }
    }
    best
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
    fn a_misspelt_level_is_ignored() {
        assert_eq!(summarize("verbose").default, LevelFilter::Info);
        assert_eq!(level_for("info,app=loud", "app"), LevelFilter::Info);
    }

    #[test]
    fn spaces_around_names_are_allowed() {
        assert_eq!(level_for(" error , app = debug ", "app"), LevelFilter::Debug);
        assert_eq!(summarize(" error , app = debug ").default, LevelFilter::Error);
    }
}
