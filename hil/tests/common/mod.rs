// SPDX-License-Identifier: MIT OR Apache-2.0
//! What the board tests share: the examples built for a board's chip, and runs of `esp32-hil`.
#![allow(dead_code, reason = "each test file uses its part")]

use std::{
    env, fs,
    path::{Path, PathBuf},
    process::{Child, Command, Output, Stdio},
};

use esp32_hil::{
    config::{Config, Purpose},
    runlog,
};

/// The repository's root.
pub fn root() -> &'static Path {
    Path::new(env!("CARGO_MANIFEST_DIR")).parent().expect("hil/ is in the repository")
}

/// The environment variable `name`, or a failure saying what it must hold.
pub fn required(name: &str, what: &str) -> String {
    env::var(name).unwrap_or_else(|_| panic!("{name} is unset: {what}"))
}

/// A board of `hil.toml`, with the directory its captures go to.
pub struct Rig {
    pub name: String,
    pub chip: String,
    id: String,
    out: PathBuf,
}

/// What one run of `esp32-hil` left.
pub struct Run {
    pub ok: bool,
    /// Its own output: what it did and why it refused.
    pub said: String,
    /// What the board printed.
    pub console: String,
}

impl Run {
    /// The run passed.
    pub fn passed(self) -> Self {
        assert!(self.ok, "{}", self.said);
        self
    }

    /// The board printed `text`.
    pub fn printed(&self, text: &str) -> bool {
        self.console.contains(text)
    }
}

impl Rig {
    pub fn named(name: &str, pass: &str) -> Self {
        let (_, config) = Config::discover(root()).expect("hil.toml reads").expect("a hil.toml names the boards");
        let (board, flash) = config
            .board(None, name)
            .and_then(|b| b.resolve(Purpose::Routine))
            .unwrap_or_else(|e| panic!("{name}: {e}"));
        let out = root().join("work/hil").join(format!("{pass}-{name}"));
        fs::create_dir_all(&out).expect("the captures' directory");
        Self { name: name.into(), chip: flash.chip, id: board.id, out }
    }

    /// Example `name` built for this board's chip; `alt` is a second image of it.
    pub fn build(&self, name: &str, alt: bool) -> PathBuf {
        let target = match self.chip.as_str() {
            "esp32" => "xtensa-esp32-none-elf",
            "esp32s3" => "xtensa-esp32s3-none-elf",
            "esp32s31" => "riscv32imafc-unknown-none-elf",
            other => panic!("no example is built for {other}"),
        };
        let mut features = example_features(name);
        features.push(self.chip.clone());
        if self.chip == "esp32s31" {
            features.push("ppa-lvgl".into());
        }
        let mut cargo = Command::new(env!("CARGO"));
        cargo
            .current_dir(root())
            .args(["build", "--quiet", "--locked", "--profile", "firmware", "-Zbuild-std=core,alloc"])
            .args(["--example", name, "--target", target, "--features", &features.join(",")])
            .arg("--target-dir")
            .arg(root().join("target"))
            .env("ESP32_PLATFORM_BUILD_MARK", mark(&self.chip, alt));
        if alt {
            cargo.env("ESP32_PLATFORM_ALT", "1");
        }
        assert!(cargo.status().expect("cargo runs").success(), "{name} for {} does not build", self.chip);
        let elf = self.out.join(if alt { format!("{name}-alt.elf") } else { format!("{name}.elf") });
        let built = root().join("target").join(target).join("firmware/examples").join(name);
        fs::copy(&built, &elf).expect("the built image");
        elf
    }

    /// Run `esp32-hil` on this board to its end; its captures go to `dir`.
    pub fn hil(&self, dir: &str, args: &[&str]) -> Run {
        let out = self.command(dir, args).output().expect("esp32-hil runs");
        self.finished(dir, &out)
    }

    /// Start `esp32-hil` on this board, to be stopped by the caller.
    pub fn start(&self, dir: &str, args: &[&str]) -> Child {
        self.command(dir, args).stdout(Stdio::null()).stderr(Stdio::null()).spawn().expect("esp32-hil starts")
    }

    fn command(&self, dir: &str, args: &[&str]) -> Command {
        // A run that fails before it captures must not be judged by the last one's transcript.
        let _ = fs::remove_file(runlog::latest(&self.out.join(dir), &self.id));
        let mut c = Command::new(env!("CARGO_BIN_EXE_esp32-hil"));
        c.current_dir(root()).args(["--board", &self.name, "--out"]).arg(self.out.join(dir)).args(args);
        c
    }

    fn finished(&self, dir: &str, out: &Output) -> Run {
        let said = [&out.stdout[..], &out.stderr[..]].map(String::from_utf8_lossy).concat();
        Run { ok: out.status.success(), said, console: self.console(dir) }
    }

    /// What the board printed in the last run whose captures went to `dir`.
    pub fn console(&self, dir: &str) -> String {
        let transcript = fs::read(runlog::latest(&self.out.join(dir), &self.id)).unwrap_or_default();
        String::from_utf8_lossy(&transcript).into_owned()
    }
}

/// The features example `name` requires, from the manifest that states them.
fn example_features(name: &str) -> Vec<String> {
    let text = fs::read_to_string(root().join("Cargo.toml")).expect("the library's manifest");
    let manifest: toml::Table = text.parse().expect("a manifest is TOML");
    let example = manifest["example"].as_array().into_iter().flatten().find(|e| e["name"].as_str() == Some(name));
    let features = example.unwrap_or_else(|| panic!("no example {name}"))["required-features"].as_array();
    features.into_iter().flatten().filter_map(|f| f.as_str().map(Into::into)).collect()
}

/// The version an image names itself by: `<chip>[a]/<commit>[+]`.
fn mark(chip: &str, alt: bool) -> String {
    let git = |args: &[&str]| {
        let out = Command::new("git").current_dir(root()).args(args).output().expect("git runs");
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    };
    let dirty = if git(&["status", "--porcelain"]).is_empty() { "" } else { "+" };
    let alt = if alt { "a" } else { "" };
    format!("{}{alt}/{}{dirty}", chip.trim_start_matches("esp"), git(&["rev-parse", "--short=8", "HEAD"]))
}
