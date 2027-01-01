// SPDX-License-Identifier: MIT OR Apache-2.0
//! `esp32_platform::radio` on a chip. One console byte picks what the radio does
//! until the next reset:
//!
//! | Byte | Answer |
//! |---|---|
//! | `h` | hosts the network and answers each UDP datagram |
//! | `j` | joins it, and has [`ECHOES`] datagrams answered: `wifi: ok` |
//! | `b` | scans, advertises beside the scan, and hears [`ADVERTS`] adverts: `ble: ok`. Advertises on for another board |
#![no_std]
#![no_main]
#![feature(impl_trait_in_assoc_type)]

use embassy_executor::Spawner;
use embassy_net::{
    Config, Ipv6Address, Ipv6Cidr, Stack, StackResources, StaticConfigV6,
    udp::{PacketMetadata, UdpSocket},
};
use embassy_time::{Duration, with_timeout};
use embedded_io_async::Read;
use esp_hal::{peripherals::BT, rng::Rng, timer::timg::TimerGroup};
use esp_radio::{ble::controller::BleConnector, wifi::AuthenticationMethodConfig};
use esp32_platform::{
    console, identity,
    radio::{
        ble::{self, Activity},
        wifi::{self, Channel, Country, Role, Settings, Ssid},
    },
};
use static_cell::StaticCell;

#[path = "../common/port.rs"]
mod port;

esp32_platform::app_desc!("platform-radio");

/// The ESP32's static RAM is short with the radio in, and its ROM's stack is large.
const HEAP_BYTES: usize = if cfg!(feature = "esp32") { 48 * 1024 } else { 96 * 1024 };
const RECLAIMED_BYTES: usize = if cfg!(feature = "esp32s31") {
    8 * 1024
} else if cfg!(feature = "esp32") {
    96 * 1024
} else {
    32 * 1024
};

const SSID: Ssid<'static> = Ssid::try_new("esp32-platform-radio").expect("at most 32 bytes");
const CHANNEL: Channel = Channel::try_new(6).expect("a 2.4 GHz channel");
/// The lowest transmit ceiling: the boards are on one bench.
const TX_POWER_QUARTER_DBM: i8 = 8;
const ECHO_PORT: u16 = 7;
/// Answers a joined station waits for, and how long for each.
const ECHOES: u32 = 20;
const ECHO_TIMEOUT: Duration = Duration::from_secs(1);
/// Adverts the scan must hear.
const ADVERTS: u32 = 5;

/// Link-local, from the MAC (RFC 4291, appendix A).
fn link_local(mac: [u8; 6]) -> Config {
    let [a, b, c, d, e, f] = mac;
    let address = Ipv6Address::from([0xfe, 0x80, 0, 0, 0, 0, 0, 0, a ^ 2, b, c, 0xff, 0xfe, d, e, f]);
    Config::ipv6_static(StaticConfigV6 {
        address: Ipv6Cidr::new(address, 64),
        gateway: None,
        dns_servers: heapless::Vec::new(),
    })
}

/// A datagram's worth of socket buffers.
struct Buffers {
    rx_meta: [PacketMetadata; 4],
    rx: [u8; 256],
    tx_meta: [PacketMetadata; 4],
    tx: [u8; 256],
}

impl Buffers {
    const fn new() -> Self {
        Self { rx_meta: [PacketMetadata::EMPTY; 4], rx: [0; 256], tx_meta: [PacketMetadata::EMPTY; 4], tx: [0; 256] }
    }

    fn socket<'a>(&'a mut self, stack: Stack<'a>) -> UdpSocket<'a> {
        let mut socket = UdpSocket::new(stack, &mut self.rx_meta, &mut self.rx, &mut self.tx_meta, &mut self.tx);
        socket.bind(ECHO_PORT).expect("the port is this program's");
        socket
    }
}

async fn answer_echoes(stack: Stack<'_>) -> ! {
    let mut buffers = Buffers::new();
    let socket = buffers.socket(stack);
    let mut datagram = [0; 64];
    loop {
        if let Ok((len, from)) = socket.recv_from(&mut datagram).await {
            log::info!("echo: {len} B from {from}");
            // The endpoint alone: `from` would answer from the multicast address asked.
            if let Err(e) = socket.send_to(&datagram[..len], from.endpoint).await {
                log::error!("echo: answer to {from} failed: {e:?}");
            }
        }
    }
}

/// Ask every node on the link, and count the answers that carry the question.
async fn ask_echoes(stack: Stack<'_>) {
    let mut buffers = Buffers::new();
    let socket = buffers.socket(stack);
    let all_nodes = Ipv6Address::new(0xff02, 0, 0, 0, 0, 0, 0, 1);
    let (mut asked, mut answered) = (0u32, 0);
    while answered < ECHOES {
        asked += 1;
        let question = asked.to_le_bytes();
        if let Err(e) = socket.send_to(&question, (all_nodes, ECHO_PORT)).await {
            log::error!("echo: send {asked} failed: {e:?}");
        }
        let mut reply = [0; 64];
        let matching = async {
            loop {
                if let Ok((len, _)) = socket.recv_from(&mut reply).await
                    && reply[..len] == question
                {
                    return;
                }
            }
        };
        match with_timeout(ECHO_TIMEOUT, matching).await {
            Ok(()) => answered += 1,
            Err(_) => log::warn!("echo: {asked} unanswered"),
        }
    }
    wifi::log_tx_report();
    log::info!("wifi: ok, {answered} of {asked} answered");
}

async fn run_wifi(spawner: Spawner, wifi: esp_hal::peripherals::WIFI<'static>, role: Role) {
    static SOCKETS: StaticCell<StackResources<2>> = StaticCell::new();
    let rng = Rng::new();
    let seed = (u64::from(rng.random()) << 32) | u64::from(rng.random());
    let settings = Settings {
        role,
        ssid: SSID,
        auth: AuthenticationMethodConfig::Open,
        country: Country::WORLD,
        max_tx_power: Some(TX_POWER_QUARTER_DBM),
    };
    let sockets = SOCKETS.init(StackResources::new());
    let stack = match wifi::start(spawner, wifi, &settings, sockets, seed, link_local) {
        Ok(stack) => stack,
        Err(e) => return log::error!("wifi: {e:?}"),
    };
    stack.wait_link_up().await;
    wifi::start_tx_window();
    log::info!("wifi: link up");
    match role {
        Role::Host { .. } => answer_echoes(stack).await,
        Role::Join { .. } => ask_echoes(stack).await,
    }
}

/// HCI packet types and the events the check reads.
const HCI_COMMAND: u8 = 1;
const HCI_EVENT: u8 = 4;
const COMMAND_COMPLETE: u8 = 0x0E;
const LE_META: u8 = 0x3E;
const ADVERTISING_REPORT: u8 = 2;

/// An HCI event's code and parameters.
struct Event {
    code: u8,
    params: [u8; 255],
}

async fn event(hci: &mut BleConnector<'_>) -> Event {
    loop {
        let mut header = [0; 3];
        let mut params = [0; 255];
        if hci.read_exact(&mut header).await.is_err() {
            continue;
        }
        let [kind, code, len] = header;
        if hci.read_exact(&mut params[..usize::from(len)]).await.is_ok() && kind == HCI_EVENT {
            return Event { code, params };
        }
    }
}

/// Send a command and return its status, 0 for success.
async fn command(hci: &mut BleConnector<'_>, opcode: u16, params: &[u8]) -> u8 {
    let [lo, hi] = opcode.to_le_bytes();
    let mut packet = heapless::Vec::<u8, 64>::from_slice(&[HCI_COMMAND, lo, hi]).expect("three fit");
    packet.push(u8::try_from(params.len()).expect("under 60")).expect("a fourth fits");
    packet.extend_from_slice(params).expect("under 60");
    let _ = hci.write_async(&packet).await;
    loop {
        let Event { code, params } = event(hci).await;
        if code == COMMAND_COMPLETE && params[1..3] == [lo, hi] {
            return params[3];
        }
    }
}

/// Advertises until the reset, also after its own check: another board's needs it.
async fn run_ble(bt: BT<'static>) {
    let mut hci = match ble::controller(bt, Activity { adverts: 1, connections: 0 }) {
        Ok(hci) => hci,
        Err(e) => return log::error!("ble: {e:?}"),
    };
    log::debug!("ble: controller up");
    let mut mac = [0; 6];
    mac.copy_from_slice(esp_hal::efuse::base_mac_address().as_bytes());
    let address = ble::static_random_address(mac);
    let steps: [(&str, u16, &[u8]); 7] = [
        ("reset", 0x0C03, &[]),
        // The default mask and bit 61, LE events: without it no advert is reported.
        ("event mask", 0x0C01, &[0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0x1F, 0, 0x20]),
        ("random address", 0x2005, &address),
        // Passive, 100 ms window in a 100 ms interval.
        ("scan parameters", 0x200B, &[0, 0xA0, 0, 0xA0, 0, 1, 0]),
        ("scan", 0x200C, &[1, 0]),
        // Non-connectable from the random address, every 100 ms on all channels.
        ("advertising parameters", 0x2006, &[0xA0, 0, 0xA0, 0, 3, 1, 0, 0, 0, 0, 0, 0, 0, 7, 0]),
        ("advertising", 0x200A, &[1]),
    ];
    for (name, opcode, params) in steps {
        let status = command(&mut hci, opcode, params).await;
        if status != 0 {
            return log::error!("ble: {name} refused, status {status:#04x}");
        }
        log::debug!("ble: {name} accepted");
    }
    let mut heard = 0;
    while heard < ADVERTS {
        let Event { code, params } = event(&mut hci).await;
        if code == LE_META && params[0] == ADVERTISING_REPORT {
            heard += 1;
            log::debug!("ble: advert {heard}");
        }
    }
    log::info!("ble: ok, {heard} adverts heard beside our own");
    loop {
        event(&mut hci).await;
    }
}

#[esp_rtos::main]
async fn main(spawner: Spawner) -> ! {
    esp32_platform::stack::paint_main_stack();
    let p = esp_hal::init(esp_hal::Config::default().with_cpu_clock(esp_hal::clock::CpuClock::max()));
    esp32_platform::init_heap_sized!(reclaimed: RECLAIMED_BYTES, dram: HEAP_BYTES);
    esp_rtos::start(TimerGroup::new(p.TIMG0).timer0);
    let rx = console::install(spawner, port::transport!(p), "debug").expect("the console's port comes up once");
    let mut console = port::Console::new(rx);
    // An idle CoreS3 at the PMIC's power-on 3.3 V has cut itself off.
    #[cfg(feature = "esp32s3")]
    m5stack_core::board::cores3::configure_power_path(p.I2C0, p.GPIO12, p.GPIO11).start(spawner);
    identity::log();
    log::info!("esp32-platform radio");
    let byte = loop {
        if let Some(byte @ (b'h' | b'j' | b'b')) = console.byte().await {
            break byte;
        }
    };
    match byte {
        b'h' => {
            let mut bssid_seed = [0; 6];
            Rng::new().read(&mut bssid_seed);
            run_wifi(spawner, p.WIFI, Role::Host { bssid_seed, channel: CHANNEL }).await;
        }
        b'j' => run_wifi(spawner, p.WIFI, Role::Join { channel: Some(CHANNEL) }).await,
        _ => run_ble(p.BT).await,
    }
    core::future::pending().await
}
