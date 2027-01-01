# esp32-platform

What every ESP32 application needs beside its board.

**What belongs here:** it may know the chip, and neither a board nor an
application. Pins, displays and power chips are a BSP's. What an application
does with a crash or a measurement is the application's.

An application depends on this crate and on its board's BSP. A BSP does not
depend on this crate, so either can change without the other. A BSP's examples
are applications, and take it as a dev-dependency.

| Module | What |
|---|---|
| `console` | The markers a board's console prints for a host to judge a capture by. Feature `console`: the `log` backend, its line format and filter, a tap, and the drain to the board's port, which `install` takes from the BSP: UART0 on any chip, or the ESP32-S3's USB-Serial-JTAG. A host that attaches late, after a reset, still gets the boot. `panic-handler`: the panic printed, the board reset by the watchdog, and a breadcrumb the next boot reports |
| `crash` | The crashes a board survived by restarting itself: counted, kept in RTC RAM until someone acknowledges them; the reason of the last reset of any kind and how long the run before it was up; and the markers a test harness recognises one by |
| `trng` | A sample of the TRNG's words, printed on request for a host to judge their entropy |
| `turn` | Turns at one resource for a fixed set of users, round robin, on atomics |
| `stack` | Stacks painted before use and read as a high-water mark: a second core's, skipping what esp-hal parks at its bottom, and the main one (`paint_main_stack`, first thing in `main`) |
| `monitor` | Feature `monitor`: scheduling latency, heap regions, thread and main stacks, reported. `exec-trace` times every executor poll, `rtos-trace` accounts each thread's CPU time |
| `heap` | Feature `monitor`: the global heap's internal regions' high-water mark, sampled where the peak plausibly is |
| `flash` | Feature `flash`, ESP32-S3 and ESP32-S31: the flash raised to QIO whichever bootloader was written, and the fetch mode read back |
| `mem` | Feature `heap`: `init_heap_sized!` for the DRAM regions at the board's sizes, DMA-safe buffers, free bytes. `psram`: PSRAM mapped private or split onto the global heap, atomics kept out of it at compile time, and a proof of the heap's region for what is placed there. Needs opt-level > 0 |
| `app_core` | Feature `app-core`: an esp-rtos executor started on the second core |
| `watchdog` | Feature `watchdog`: the RTC watchdog, armed at once and fed by the executor whose wedging resets the chip |
| `ppa` | Feature `ppa`, ESP32-S31: the pixel engine's fills and blends in RGB565, queued and waited for; `ppa-lvgl` puts it behind LVGL's PPA draw unit. [What the silicon does](docs/ppa.md) |
| `rmt` | Feature `rmt`: a 1-Wire bus and its DS18B20 thermometers, powered or parasitic; and an SK6812 LED strip. Each takes RMT channels the board assigns |
| `aes` | Feature `aes`: one-block AES-128 on the accelerator |
| `radio::wifi` | Feature `wifi`: a network hosted or joined on a fixed channel and country, and an embassy-net stack on it. A station that loses its network joins again and reports what keeps it out. Each join prints the level the access point is heard at. How long the driver held the stack's frames, as one line. The application names the network, its passphrase and its addresses, and enables embassy-net's protocols; `wifi-ipv6` adds the configuration with the IPv6 link-local address alone |
| `radio::wifi::key` | Feature `wifi-key`, for a build script: the network's WPA2 key, so that the radio does not derive it from the passphrase at every start. `staged_wifi_key!` reads it |
| `radio::ble` | Feature `ble`: the controller, sized for the adverts and connections that run beside a scan, and a static random address from the chip's MAC |

Without `wifi` and `ble`, neither the radio nor its dependencies are built. With them, the
application patches in the esp-hal fork, the only source of this esp-radio version.

## `must_spawn!` and the linker check

`must_spawn!` spawns a task or panics naming it. On Xtensa the build refuses a
linker that mislinks Espressif's GNU-assembled Wi-Fi blobs (`tests/fixtures/gnu-relocs.s`).

Planned, from the code the board support crates and applications each carry:
hang detection.

`monitor`'s warning bar for a late wakeup or a long poll is 5 ms;
`ESP32_PLATFORM_LATENCY_WARN_US` at build time sets another.

## The HIL harness

`hil/` is `esp32-hil`, a host tool (Linux) and library that claims a board,
resets it, writes an image only when the board runs another, keeps every byte
it prints and judges the capture. It is the harness the board support crates
each carried, as one crate. A board is addressed by the USB device
its console is: the chip's own USB-Serial-JTAG, a CP2102N, or any bridge by its
`by-id` path. Which boards a bench has is in `hil.toml`, see
[`hil.toml.example`](hil.toml.example).

```sh
cargo run --release -p esp32-hil -- --board s3 --ensure-image <ELF> --capture 20
cargo run --release -p esp32-hil -- --help
```

`--send <BYTES>` writes a console command once `--await-boot` has seen the
board up, and `--capture` records the answer: `--await-boot 'esp32-platform
firmware' --send m --capture 3 --until 'stack: main'` prints the firmware's report.
A capture follows a board that resets itself: when an ESP32-S3's USB port
leaves the bus with its chip, `--capture` reopens it as it comes back.

Each run writes its own files under `--out`, named
`<board id>-<UTC start>-<kind>.log`, and `<board id>-transcript.log` links to
the latest transcript. A board's oldest runs are removed once its runs pass
256 MiB or 500 runs. A failed write leaves the writer's whole stderr next to the
transcript, in `<board id>-<UTC start>-writer-stderr.log`. `--probe-rs-log` also keeps probe-rs's own trace
of the write there, and of each call that prepares an ESP32-S3 for the flash
loader (`<log>.prepare-<read|write>-<address>.log`), the first to touch the
running core. It runs to hundreds of MB, so only for a write under study.

A CPU exception panics inside esp-hal's exception handler, so the banner's
location names that handler. The firmware prints the PC that trapped after it
(`trap: pc 0x… vaddr 0x…`), and a run that names its image (`--write`,
`--ensure-image`, `--expect-image`) names that code from the ELF:
`trapped at 0x42015c8b: StackPaint::paint_below (esp32-platform/src/stack.rs:93),
inlined into StackPaint::paint_own (…)`. Only a boot that showed the image's
identity is named from it.

A BSP or an application that drives a board carries no copy and no pin of it.
Whoever runs the board installs it, and it is `esp32-hil` on their `PATH`:

```sh
cargo install --locked --git https://github.com/emobotics-dev/esp32-platform.git esp32-hil
```

A board that is not on USB yet fails the run at once, naming it.
`--await-present SECS` waits that long for it instead, woken by its arrival.

### The board lock

A run claims its board twice, for its whole duration, and is refused if either
claim is held:

- an `flock` on the board's USB device node (`/dev/bus/usb/BBB/DDD`), which
  every container of this host sees in the host's `/dev`. It excludes runs in
  other containers. The claim follows the device when the chip's reset takes it
  off the bus and it returns under a new number.
- an `flock` on `<lock dir>/<board id>.lock`, which records the holder's
  checkout and command for a refused run to quote. The lock dir is
  `--lock-dir`, else `$ESP32_HIL_LOCK_DIR`, else `esp32-hil-locks` under the
  first of `/worktrees`, `~/worktrees`, `/run/lock`. A run says so when that is
  not known to be shared; a run refused only by the device claim then learns
  that the board is claimed, not by whom.

## Firmware identity

An image names itself in one line, which `esp32-hil` reads to decide whether a
board already runs it:

```text
identity: <project_name> version=<build mark> app_elf_sha256=<12 hex digits>
```

An application enables `identity` and its chip's feature (`esp32`, `esp32s3` or
`esp32s31`), and patches `esp-bootloader-esp-idf` from crates.io to the source its
esp-hal comes from, as it already does for esp-hal. Then:

```rust
// build.rs, with esp32-platform and its feature `build-mark` as a build dependency
esp32_platform::build_mark::emit_identity_env("s3", 8); // features tag, hash digits

// main.rs: once per binary, then print the line at boot and on request
esp32_platform::app_desc!("myapp"); // or app_desc!() for <package>/<binary>
log::info!("{}", esp32_platform::identity::line()); // or identity::log()
```

The build mark is `<prefix>/<features>/<commit><+ if dirty>`, at most 31 bytes;
a longer one does not compile. An image without this line can still be written,
with `esp32-hil --write`, but not verified.

## The examples

Images of this library on a chip (ESP32, ESP32-S3, ESP32-S31). The ESP32-S3's sets a
CoreS3's power path up, through its BSP; the others name no board.

- `board_pass` prints its identity at boot and a tick every second, all through this
  crate's console. At boot it raises the flash to QIO, splits PSRAM and checks it, starts
  the second core and arms the RTC watchdog. Its console bytes are in its module docs.
- `radio` hosts or joins a Wi-Fi network, or scans and advertises over BLE.

```sh
cargo build --profile firmware -Zbuild-std=core,alloc --example radio \
  --features identity,console,panic-handler,heap,wifi-ipv6,ble,esp32s3 --target xtensa-esp32s3-none-elf
```

## Tests

`cargo test --workspace` on the host, for everything that needs no chip or board. What
needs one is ignored:

- `hil/tests/board_pass.rs` builds that example, writes it and puts it through its verbs:
  the boot's lines, AES, the monitor's report, a flood the harness must refuse, a panic the
  next boot must report, the second core's stack guard and a wedge and a
  hang in start-up the watchdog must reset.
- `hil/tests/radio.rs` runs the other on two boards: BLE on each, and each joins the Wi-Fi
  network the other hosts.
- The harness's own, in `hil/src`, need a board running `board_pass`.

```sh
ESP32_HIL_RIG=<board> cargo test --release -p esp32-hil --test board_pass -- --ignored
ESP32_HIL_PAIR=<board>,<board> cargo test --release -p esp32-hil --test radio -- --ignored
ESP32_HIL_BOARD=<MAC|adapter-serial> ESP32_HIL_IMAGE=$PWD/work/hil/board_pass-<board>/board_pass.elf \
  ESP32_HIL_PROBE=v ESP32_HIL_PROBE_REPLY=identity: \
  cargo test --release -p esp32-hil --lib -- --ignored --test-threads=1
```

The first two take a board's name from `hil.toml` and leave their captures in `work/hil/`.

## License

MIT or Apache-2.0, at your option.
