// SPDX-License-Identifier: MIT OR Apache-2.0
//! The radio's bring-up, the tasks that keep the network, and the driver's transmit report.

use core::{fmt, time::Duration};

#[cfg(target_os = "none")]
pub use chip::{Error, Role, Settings, start};
#[cfg(target_os = "none")]
pub use window::{log_tx_report, start_tx_window};

/// Failed joins between two warnings that the station still has no network:
/// about one a minute.
const STILL_NOT_JOINED_EVERY: u32 = 60;

/// Why a join failed, as far as it decides what to do next.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Cause {
    /// The access point turned the login away. It does so while it clears one that this
    /// board, reset without signing off, had before.
    LoginRefused,
    Other,
}

/// What a station does after a failed join.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Next {
    JoinAtOnce,
    WarnAndPause,
    Pause,
}

/// The failed joins since the station last had its network.
#[derive(Debug, Default)]
struct Failures {
    count: u32,
    old_login_cleared: bool,
}

impl Failures {
    /// Take one more failure. The first refused login is no failure yet, a second is.
    fn add(&mut self, cause: Cause) -> Next {
        if cause == Cause::LoginRefused && !self.old_login_cleared {
            self.old_login_cleared = true;
            return Next::JoinAtOnce;
        }
        let warn = self.count.is_multiple_of(STILL_NOT_JOINED_EVERY);
        self.count = self.count.saturating_add(1);
        if warn { Next::WarnAndPause } else { Next::Pause }
    }
}

/// `random` as a BSSID: locally administered and unicast.
///
/// An access point takes a new one each time it starts. Under the old one, a
/// station keeps an association that the new start knows nothing about, and
/// stays stranded until it is reset.
const fn fresh_bssid(random: [u8; 6]) -> [u8; 6] {
    let mut bssid = random;
    bssid[0] = (bssid[0] & 0xFC) | 0x02;
    bssid
}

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

impl fmt::Display for TxReport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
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

/// The radio's bring-up and the tasks that own it.
#[cfg(target_os = "none")]
mod chip {
    use embassy_executor::{SpawnError, Spawner};
    use embassy_net::{Config as IpConfig, Runner, Stack, StackResources};
    use embassy_time::{Duration, TimeoutError, Timer, with_timeout};
    use esp_hal::peripherals::WIFI;
    #[cfg(feature = "esp32s31")]
    use esp_radio::wifi::BandMode;
    use esp_radio::wifi::{
        AuthenticationMethodConfig, Bandwidth, Config, ConnectionError, ControllerConfig, CountryInfo,
        DisconnectReason, Interface, PowerSaveMode, WifiController, WifiError,
        ap::AccessPointConfig,
        scan::ScanConfig,
        sta::{DisconnectedInfo, StationConfig},
    };
    use log::{debug, info, warn};

    use super::{
        super::{Channel, Country, Ssid, Wpa2Key},
        Cause, Failures, Next, fresh_bssid,
    };

    /// The pause after a failed join. A lost network is joined again at once.
    const REJOIN_BACKOFF: Duration = Duration::from_secs(1);
    /// How long a join, its cancellation or a scan may go unanswered: each ends with an
    /// event the driver's queue can lose.
    const ANSWER_TIMEOUT: Duration = Duration::from_secs(10);
    /// How many networks in range a station that cannot join names.
    const VISIBLE_MAX: usize = 8;

    /// What the radio does with the network.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum Role {
        /// Be its access point on `channel`, under a BSSID made of these random bytes.
        Host { bssid_seed: [u8; 6], channel: Channel },
        /// Join it as a station, on `channel` or wherever a scan finds it. A network on
        /// channel 14 is not found again without it: that channel answers no probe.
        Join { channel: Option<Channel> },
    }

    impl Role {
        const fn channel(self) -> Option<Channel> {
            match self {
                Self::Host { channel, .. } => Some(channel),
                Self::Join { channel } => channel,
            }
        }
    }

    impl TryFrom<&Wpa2Key> for AuthenticationMethodConfig {
        type Error = WifiError;

        fn try_from(key: &Wpa2Key) -> Result<Self, WifiError> {
            Ok(Self::Wpa2Personal(key.digits().as_slice().try_into()?))
        }
    }

    /// The network, and how the radio takes part in it.
    #[derive(Debug, Clone)]
    pub struct Settings<'a> {
        pub role: Role,
        pub ssid: Ssid<'a>,
        pub auth: AuthenticationMethodConfig,
        /// The country whose band plan applies. Never taken from a beacon.
        pub country: Country,
        /// The transmit ceiling in quarter dBm, or the driver's own.
        pub max_tx_power: Option<i8>,
    }

    /// Why the radio did not come up.
    #[derive(Debug)]
    pub enum Error {
        /// The country's band plan has no such channel. The driver would take it without an
        /// error, and use another.
        ChannelForbidden { channel: Channel, country: Country },
        /// The radio refused its configuration.
        Radio(WifiError),
        /// One of this module's tasks is already running.
        Spawn(SpawnError),
    }

    impl From<WifiError> for Error {
        fn from(e: WifiError) -> Self {
            Self::Radio(e)
        }
    }

    impl From<SpawnError> for Error {
        fn from(e: SpawnError) -> Self {
            Self::Spawn(e)
        }
    }

    /// Host or join the network, and put an IP stack on it. Once per program, with
    /// esp-rtos running.
    ///
    /// `ip` makes the stack's configuration from the interface's MAC address. The
    /// link is not up yet on return: wait with `Stack::wait_link_up` or
    /// `Stack::wait_config_up`. `sockets` holds every socket the program opens, plus
    /// one if it uses DHCP: smoltcp panics on the first one too many.
    ///
    /// # Errors
    /// If the radio refuses the settings, or if it was started before.
    pub fn start<const SOCKETS: usize>(
        spawner: Spawner,
        wifi: WIFI<'static>,
        settings: &Settings<'_>,
        sockets: &'static mut StackResources<SOCKETS>,
        seed: u64,
        ip: impl FnOnce([u8; 6]) -> IpConfig,
    ) -> Result<Stack<'static>, Error> {
        let country = settings.country;
        if let Some(channel) = settings.role.channel().filter(|channel| !country.allows(*channel)) {
            return Err(Error::ChannelForbidden { channel, country });
        }
        let (config, interface) = network(settings)?;
        let country = CountryInfo::from(country.code()).with_ieee80211d_enabled(false);
        let mut controller =
            WifiController::new(wifi, buffers().with_country_info(country).with_initial_config(config))?;
        if let Some(quarter_dbm) = settings.max_tx_power {
            controller.set_max_tx_power(quarter_dbm)?;
        }
        if let Role::Join { .. } = settings.role {
            tune_station(&mut controller)?;
        }
        let bandwidths = controller.bandwidths()?.with_2_4(Bandwidth::_20MHz);
        controller.set_bandwidths(bandwidths)?;

        let ip = ip(interface.mac_address());
        let (stack, runner) = embassy_net::new(interface, ip, sockets, seed);
        spawner.spawn(run_stack(runner)?);
        debug!("wifi: {:?} '{}'", settings.role, settings.ssid.as_str());
        match settings.role {
            Role::Host { .. } => spawner.spawn(host(controller)?),
            Role::Join { .. } => spawner.spawn(join(controller, stack)?),
        }
        Ok(stack)
    }

    /// The driver's configuration of the network, and the interface it appears on.
    fn network(s: &Settings<'_>) -> Result<(Config, Interface), Error> {
        let ssid = s.ssid.as_str().try_into()?;
        Ok(match s.role {
            Role::Host { bssid_seed, channel } => {
                let bssid = fresh_bssid(bssid_seed);
                let ap = AccessPointConfig::default().with_ssid(ssid).with_channel(channel.number());
                (Config::AccessPoint(ap.with_authentication(s.auth).with_bssid(bssid)), Interface::access_point())
            }
            Role::Join { channel } => {
                // 0 is the driver's word for a scan.
                let channel = channel.map_or(0, Channel::number);
                let station = StationConfig::default().with_ssid(ssid).with_channel(channel);
                (Config::Station(station.with_authentication(s.auth)), Interface::station())
            }
        })
    }

    /// The driver's buffers: fewer on the ESP32, which has the least internal RAM.
    fn buffers() -> ControllerConfig {
        let config = ControllerConfig::default();
        if cfg!(feature = "esp32") { config.with_dynamic_rx_buf_num(16) } else { config }
    }

    /// A station's settings. An access point gets none: its channel fixes the band,
    /// and it never sleeps.
    fn tune_station(controller: &mut WifiController<'static>) -> Result<(), WifiError> {
        // The S31's driver defaults to both bands, and the blobs in use scan nothing then.
        #[cfg(feature = "esp32s31")]
        controller.set_band_mode(BandMode::_2_4G)?;
        // A dozing station hears multicast only at the access point's DTIM beacons.
        controller.set_power_saving(PowerSaveMode::None)
    }

    #[embassy_executor::task]
    async fn run_stack(mut runner: Runner<'static, Interface>) -> ! {
        runner.run().await
    }

    /// Own the access point's controller, and log the stations that come and go.
    #[embassy_executor::task]
    async fn host(controller: WifiController<'static>) -> ! {
        // The driver takes a channel its country forbids without an error, and uses another.
        match controller.channel() {
            Ok((primary, secondary)) => info!("wifi: access point on channel {primary} ({secondary:?})"),
            Err(e) => warn!("wifi: cannot read the channel ({e:?})"),
        }
        loop {
            match controller.wait_for_access_point_connected_event_async().await {
                Ok(event) => info!("wifi: {event:?}"),
                Err(e) => {
                    warn!("wifi: access point event failed ({e:?})");
                    Timer::after(REJOIN_BACKOFF).await;
                }
            }
        }
    }

    /// Join the network and stay joined.
    #[embassy_executor::task]
    async fn join(mut controller: WifiController<'static>, stack: Stack<'static>) -> ! {
        let mut failures = Failures::default();
        loop {
            let Err(e) = connect(&mut controller).await else {
                failures = Failures::default();
                wait_until_lost(stack).await;
                warn!("wifi: left the network, joining again");
                continue;
            };
            match failures.add(e.cause()) {
                Next::JoinAtOnce => info!("wifi: login refused ({e:?}), joining again at once"),
                Next::WarnAndPause => {
                    warn!("wifi: cannot join ({e:?}), attempt {}", failures.count);
                    report_visible(&mut controller).await;
                    Timer::after(REJOIN_BACKOFF).await;
                }
                Next::Pause => Timer::after(REJOIN_BACKOFF).await,
            }
        }
    }

    /// Why a join did not end on the network.
    #[derive(Debug)]
    enum JoinError {
        Refused(ConnectionError),
        /// Cancelled after [`ANSWER_TIMEOUT`].
        Unanswered,
    }

    impl JoinError {
        const fn cause(&self) -> Cause {
            match self {
                Self::Refused(ConnectionError::Failed(DisconnectedInfo {
                    reason: DisconnectReason::AuthenticationFailed | DisconnectReason::AuthenticationExpired,
                    ..
                })) => Cause::LoginRefused,
                Self::Refused(_) | Self::Unanswered => Cause::Other,
            }
        }
    }

    /// One join, always ended: a `connect_async` only dropped leaves the driver
    /// connecting, and the scan and the next join fail beside it.
    async fn connect(controller: &mut WifiController<'static>) -> Result<(), JoinError> {
        match with_timeout(ANSWER_TIMEOUT, controller.connect_async()).await {
            Ok(Ok(network)) => info!("wifi: joined ({network:?})"),
            Ok(Err(e)) => return Err(JoinError::Refused(e)),
            Err(TimeoutError) if controller.is_connected() => info!("wifi: joined, the driver's event was lost"),
            Err(TimeoutError) => {
                let cancelled = with_timeout(ANSWER_TIMEOUT, controller.disconnect_async()).await;
                debug!("wifi: unanswered join cancelled ({cancelled:?})");
                return Err(JoinError::Unanswered);
            }
        }
        match controller.rssi() {
            Ok(dbm) => info!("wifi: access point heard at {dbm} dBm"),
            Err(e) => warn!("wifi: cannot read the received level ({e:?})"),
        }
        Ok(())
    }

    /// Wait for the joined network to go away, by the stack's link level: esp-radio's
    /// `wait_for_disconnect_async` misses a loss between its check and its subscription.
    async fn wait_until_lost(stack: Stack<'static>) {
        // Up first: the stack may not have seen this join yet.
        stack.wait_link_up().await;
        stack.wait_link_down().await;
    }

    /// Log what the radio hears: this tells a network that is down from one on a
    /// band or channel the radio does not receive.
    async fn report_visible(controller: &mut WifiController<'static>) {
        let config = ScanConfig::default().with_max(VISIBLE_MAX);
        let Ok(scan) = with_timeout(ANSWER_TIMEOUT, controller.scan_async(&config)).await else {
            return warn!("wifi: scan unanswered");
        };
        match scan {
            Ok(networks) if networks.is_empty() => warn!("wifi: no network in range"),
            Ok(networks) => {
                for n in &networks {
                    let (dbm, auth) = (n.signal_strength, n.auth_method);
                    warn!("wifi: in range: {:?} channel {} {dbm} dBm {auth:?}", n.ssid, n.channel);
                }
            }
            Err(e) => warn!("wifi: scan failed ({e:?})"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{Cause, Duration, Failures, Next, TxReport, fresh_bssid};

    #[test]
    fn a_fresh_bssid_is_locally_administered_unicast_and_keeps_the_rest() {
        for first in [0x00, 0x01, 0x02, 0x03, 0xFF, 0xA5] {
            let bssid = fresh_bssid([first, 1, 2, 3, 4, 5]);
            assert_eq!(bssid[0] & 0x03, 0x02, "{first:#04x}");
            assert_eq!(bssid[0] & 0xFC, first & 0xFC);
            assert_eq!(bssid[1..], [1, 2, 3, 4, 5]);
        }
    }

    #[test]
    fn a_station_that_never_joins_keeps_saying_so() {
        let mut failures = Failures::default();
        let warned: Vec<u32> = (0..200).filter(|_| failures.add(Cause::Other) == Next::WarnAndPause).collect();
        assert_eq!(warned, [0, 60, 120, 180]);
    }

    #[test]
    fn a_refused_login_is_tried_again_at_once_and_warned_of_the_second_time() {
        let mut failures = Failures::default();
        assert_eq!(failures.add(Cause::LoginRefused), Next::JoinAtOnce);
        assert_eq!(failures.add(Cause::LoginRefused), Next::WarnAndPause);
        assert_eq!(failures.count, 1);
        assert_eq!(failures.add(Cause::LoginRefused), Next::Pause);
    }

    #[test]
    fn a_refused_login_after_other_failures_is_tried_again_at_once_too() {
        let mut failures = Failures::default();
        assert_eq!(failures.add(Cause::Other), Next::WarnAndPause);
        assert_eq!(failures.add(Cause::LoginRefused), Next::JoinAtOnce);
        assert_eq!(failures.add(Cause::LoginRefused), Next::Pause);
    }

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
