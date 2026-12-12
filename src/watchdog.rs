// SPDX-License-Identifier: MIT OR Apache-2.0
//! The RTC watchdog as a backstop: an executor feeds it, and it resets the chip
//! when that executor stops being scheduled.

use embassy_time::{Duration, Timer};
use esp_hal::rtc_cntl::{Rtc, RwdtStage};

/// Arm the RTC watchdog to reset the chip after `timeout` without a feed, then
/// feed it every `every`, forever. Spawn it on the executor whose wedging it is
/// to catch.
///
/// Not a bound on single operations: a hung task on a live executor keeps it fed.
pub async fn feed_loop(mut rtc: Rtc<'static>, timeout: Duration, every: Duration) -> ! {
    rtc.rwdt.set_timeout(RwdtStage::Stage0, esp_hal::time::Duration::from_millis(timeout.as_millis()));
    rtc.rwdt.enable();
    log::info!("[wdt] armed: reset after {} ms unfed, fed every {} ms", timeout.as_millis(), every.as_millis());
    loop {
        rtc.rwdt.feed();
        Timer::after(every).await;
    }
}
