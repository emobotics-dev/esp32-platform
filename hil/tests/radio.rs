// SPDX-License-Identifier: MIT OR Apache-2.0
//! The radio on two chips: `examples/radio` on both, BLE between them, then Wi-Fi hosted by either.
//!
//! ```sh
//! ESP32_HIL_PAIR=<board>,<board> cargo test --release -p esp32-hil --test radio -- --ignored
//! ```
#![allow(clippy::expect_used, reason = "a test's helpers fail as its body does")]

mod common;

use std::{path::PathBuf, thread};

use common::{Rig, required};

const BANNER: &str = "esp32-platform radio";

struct Radio {
    rig: Rig,
    image: PathBuf,
}

impl Radio {
    fn on(name: &str) -> Self {
        let rig = Rig::named(name, "radio");
        let image = rig.build("radio", false);
        rig.hil("write", &["--ensure-image", image.to_str().expect("a UTF-8 path"), "--banner", BANNER]).passed();
        Self { rig, image }
    }

    /// The arguments that restart the board and send it `verb`.
    fn verb<'a>(&'a self, verb: &'a str, seconds: &'a str, until: &'a str) -> [&'a str; 10] {
        let image = self.image.to_str().expect("a UTF-8 path");
        let (boot, send) = (["--expect-image", image, "--await-boot", BANNER], ["--send", verb]);
        [boot[0], boot[1], boot[2], boot[3], send[0], send[1], "--capture", seconds, "--until", until]
    }

    /// Both at once, so that each has the other to hear.
    fn hear_each_other(a: &Self, b: &Self) {
        let hears = |radio: &Self| radio.rig.hil("ble", &radio.verb("b", "30", "ble: ok"));
        let (heard_b, heard_a) = thread::scope(|s| {
            let a = s.spawn(|| hears(a));
            (hears(b), a.join().expect("the other board's run ends"))
        });
        heard_a.passed();
        heard_b.passed();
    }

    fn joins(&self, host: &Self) {
        // The station's answers end the pass: the host's capture is stopped with it.
        let mut hosting = host.rig.start("hosts", &host.verb("h", "120", "never printed"));
        let joined = self.rig.hil("joins", &self.verb("j", "90", "wifi: ok"));
        hosting.kill().expect("the host's capture stops");
        hosting.wait().expect("the host's capture ends");
        joined.passed();
        // `None`: no secondary channel, so 20 MHz.
        let hosted = host.rig.console("hosts");
        assert!(hosted.contains("wifi: access point on channel 6 (None)"), "{hosted}");
        let joined = self.rig.console("joins");
        let level = received_dbm(&joined);
        assert!(level.is_some_and(|dbm| (-90..0).contains(&dbm)), "{level:?}\n{joined}");
    }
}

/// The level the station printed after its join. 0 is the driver's answer without a network.
fn received_dbm(console: &str) -> Option<i32> {
    let (_, rest) = console.split_once("wifi: access point heard at ")?;
    rest.split_once(" dBm")?.0.parse().ok()
}

#[test]
#[ignore = "needs two boards: ESP32_HIL_PAIR"]
fn each_board_scans_advertises_hosts_and_joins() {
    let pair = required("ESP32_HIL_PAIR", "the hil.toml names of two boards, separated by a comma");
    let (a, b) = pair.split_once(',').expect("ESP32_HIL_PAIR names two boards");
    let (a, b) = (Radio::on(a), Radio::on(b));
    Radio::hear_each_other(&a, &b);
    b.joins(&a);
    a.joins(&b);
}
