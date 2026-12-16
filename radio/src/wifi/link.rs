// SPDX-License-Identifier: MIT OR Apache-2.0
//! The radio's bring-up and the tasks that own it.

use embassy_executor::{SpawnError, Spawner};
use embassy_futures::select::{Either, select};
use embassy_net::{Config as IpConfig, Runner, Stack, StackResources};
use embassy_time::{Duration, Timer};
use esp_hal::peripherals::WIFI;
#[cfg(feature = "esp32s31")]
use esp_radio::wifi::BandMode;
use esp_radio::wifi::{
    AuthenticationMethodConfig, Config, ControllerConfig, CountryInfo, Interface, PowerSaveMode, WifiController,
    WifiError, ap::AccessPointConfig, scan::ScanConfig, sta::StationConfig,
};
use log::{debug, info, warn};

use super::{fresh_bssid, is_reported};

/// The pause after a failed join. A lost network is joined again at once.
const REJOIN_BACKOFF: Duration = Duration::from_secs(1);
/// How long a join may go unanswered before the station says so.
const JOIN_REPORT_AFTER: Duration = Duration::from_secs(10);
/// How many networks in range a station that cannot join names.
const VISIBLE_MAX: usize = 8;

/// What the radio does with the network.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    /// Be its access point, under a BSSID made of these random bytes.
    Host { bssid_seed: [u8; 6] },
    /// Join it as a station.
    Join,
}

/// The network, and how the radio takes part in it.
#[derive(Debug, Clone)]
pub struct Settings<'a> {
    pub role: Role,
    /// At most 32 bytes.
    pub ssid: &'a str,
    pub auth: AuthenticationMethodConfig,
    /// The 2.4 GHz channel. A station that does not know it passes 0 and scans, but
    /// does not find a network on channel 14 again: that channel answers no probe.
    pub channel: u8,
    /// The country whose band plan applies, `01` for the channels allowed
    /// everywhere (1 to 11). Never taken from a beacon.
    pub country: [u8; 2],
    /// The transmit ceiling in quarter dBm, or the driver's own.
    pub max_tx_power: Option<i8>,
}

/// Why the radio did not come up.
#[derive(Debug)]
pub enum Error {
    /// The SSID is longer than 32 bytes.
    Ssid,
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
    let (config, interface) = network(settings)?;
    let country = CountryInfo::from(settings.country).with_ieee80211d_enabled(false);
    let mut controller = WifiController::new(wifi, buffers().with_country_info(country).with_initial_config(config))?;
    if let Some(quarter_dbm) = settings.max_tx_power {
        controller.set_max_tx_power(quarter_dbm)?;
    }
    if settings.role == Role::Join {
        tune_station(&mut controller)?;
    }

    let ip = ip(interface.mac_address());
    let (stack, runner) = embassy_net::new(interface, ip, sockets, seed);
    spawner.spawn(run_stack(runner)?);
    debug!("wifi: {:?} '{}' on channel {}", settings.role, settings.ssid, settings.channel);
    match settings.role {
        Role::Host { .. } => spawner.spawn(host(controller)?),
        Role::Join => spawner.spawn(join(controller, stack)?),
    }
    Ok(stack)
}

/// The driver's configuration of the network, and the interface it appears on.
fn network(s: &Settings<'_>) -> Result<(Config, Interface), Error> {
    let ssid = s.ssid.try_into().map_err(|_| Error::Ssid)?;
    Ok(match s.role {
        Role::Host { bssid_seed } => {
            let bssid = fresh_bssid(bssid_seed);
            let ap = AccessPointConfig::default().with_ssid(ssid).with_channel(s.channel);
            (Config::AccessPoint(ap.with_authentication(s.auth).with_bssid(bssid)), Interface::access_point())
        }
        Role::Join => {
            let station = StationConfig::default().with_ssid(ssid).with_channel(s.channel);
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
    let mut failures: u32 = 0;
    loop {
        match select(controller.connect_async(), Timer::after(JOIN_REPORT_AFTER)).await {
            Either::First(Ok(info)) => {
                failures = 0;
                info!("wifi: joined ({info:?})");
                wait_until_lost(stack).await;
                warn!("wifi: left the network, joining again");
            }
            Either::First(Err(e)) => {
                if is_reported(failures) {
                    warn!("wifi: cannot join ({e:?}), attempt {}", failures.saturating_add(1));
                    report_visible(&mut controller).await;
                }
                failures = failures.saturating_add(1);
                Timer::after(REJOIN_BACKOFF).await;
            }
            Either::Second(()) => {
                warn!("wifi: join neither accepted nor refused after {} s", JOIN_REPORT_AFTER.as_secs());
                report_visible(&mut controller).await;
            }
        }
    }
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
    match controller.scan_async(&ScanConfig::default().with_max(VISIBLE_MAX)).await {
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
