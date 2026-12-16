// SPDX-License-Identifier: MIT OR Apache-2.0
//! How long the radio driver held the stack's frames.

use core::{
    fmt::{Display, Formatter, Result},
    time::Duration,
};

/// What the driver did with the frames of one window, as one line.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TxReport {
    /// Frames the driver completed, delivered or not.
    pub frames: u32,
    /// Frames the driver gave up after its retries.
    pub failed: u32,
    /// The mean time from hand-off to completion.
    pub hold_mean: Duration,
    /// The longest time from hand-off to completion.
    pub hold_max: Duration,
    /// The longest wait for a free transmit slot.
    pub slot_wait_max: Duration,
}

impl Display for TxReport {
    fn fmt(&self, f: &mut Formatter<'_>) -> Result {
        write!(
            f,
            "wifi tx: frames={} failed={} hold_mean_us={} hold_max_us={} slot_wait_max_us={}",
            self.frames,
            self.failed,
            self.hold_mean.as_micros(),
            self.hold_max.as_micros(),
            self.slot_wait_max.as_micros()
        )
    }
}

#[cfg(target_os = "none")]
mod window {
    use esp_hal::time::Duration as HalDuration;
    use esp_radio::wifi::tx_stats::take_tx_stats;

    use super::{Duration, TxReport};

    /// Start a new window: the next [`log_tx_report`] covers what follows only.
    pub fn start_tx_window() {
        let _ = take_tx_stats();
    }

    /// Log the window's [`TxReport`] and start the next.
    pub fn log_tx_report() {
        let stats = take_tx_stats();
        let core = |d: HalDuration| Duration::from_micros(d.as_micros());
        log::info!(
            "{}",
            TxReport {
                frames: stats.frames,
                failed: stats.failed,
                hold_mean: core(stats.hold_mean()),
                hold_max: core(stats.hold_max),
                slot_wait_max: core(stats.slot_wait_max),
            }
        );
    }
}
#[cfg(target_os = "none")]
pub use window::{log_tx_report, start_tx_window};

#[cfg(test)]
mod tests {
    use super::{Duration, TxReport};

    #[test]
    fn the_line_carries_every_field_in_microseconds() {
        let report = TxReport {
            frames: 4012,
            failed: 1,
            hold_mean: Duration::from_micros(1107),
            hold_max: Duration::from_millis(69),
            slot_wait_max: Duration::from_micros(879),
        };
        assert_eq!(
            report.to_string(),
            "wifi tx: frames=4012 failed=1 hold_mean_us=1107 hold_max_us=69000 slot_wait_max_us=879"
        );
    }
}
