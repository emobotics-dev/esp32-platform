// SPDX-License-Identifier: MIT OR Apache-2.0
//! The RTC watchdog as a backstop: an executor feeds it, and it resets the chip
//! when that executor stops being scheduled, whatever state the cores are in.

use embassy_executor::{SpawnError, Spawner};
use embassy_time::{Duration, Timer};
use esp_hal::{
    peripherals::RTC_TIMER,
    rtc_cntl::{Rtc, RwdtStage},
};

/// Arm the RTC watchdog now, to reset the chip after `timeout` without a feed,
/// and feed it four times in that from `spawner`'s executor, the one whose
/// wedging it is to catch. A hang before that executor first runs is caught too.
///
/// Not a bound on single operations: a hung task on a live executor keeps it
/// fed. It stays off with a debugger attached, which halts the cores itself.
///
/// # Errors
/// When the feeding task was not spawned. Armed and unfed, it resets the chip.
pub fn start(timer: RTC_TIMER<'static>, spawner: Spawner, timeout: Duration) -> Result<(), SpawnError> {
    if esp_hal::debugger::debugger_connected() {
        log::warn!("[wdt] off: a debugger is attached");
        return Ok(());
    }
    let mut rtc = Rtc::new(timer);
    rtc.rwdt.set_timeout(RwdtStage::Stage0, esp_hal::time::Duration::from_millis(timeout.as_millis()));
    rtc.rwdt.enable();
    spawner.spawn(feed(rtc, Duration::from_millis(timeout.as_millis() / 4))?);
    log::info!("[wdt] armed: reset after {} ms unfed", timeout.as_millis());
    Ok(())
}

#[embassy_executor::task]
async fn feed(mut rtc: Rtc<'static>, every: Duration) -> ! {
    loop {
        rtc.rwdt.feed();
        Timer::after(every).await;
    }
}
