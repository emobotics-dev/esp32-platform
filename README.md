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
| `mem` | Feature `heap`: `init_heap_sized!` for the DRAM regions at the board's sizes, DMA-safe buffers, free bytes. `psram`: PSRAM mapped private or split onto the global heap, atomics kept out of it at compile time. Needs opt-level > 0 |
| `app_core` | Feature `app-core`: an esp-rtos executor started on the second core |
| `watchdog` | Feature `watchdog`: the RTC watchdog, armed at once and fed by the executor whose wedging resets the chip |
| `ppa` | Feature `ppa`, ESP32-S31: the pixel engine's fills and blends in RGB565, queued and waited for; `ppa-lvgl` puts it behind LVGL's PPA draw unit. [What the silicon does](docs/ppa.md) |
| `rmt` | Feature `rmt`: a 1-Wire bus and its DS18B20 thermometers, powered or parasitic; and an SK6812 LED strip. Each takes RMT channels the board assigns |
| `aes` | Feature `aes`: one-block AES-128 on the accelerator |

## The radio crate

`radio/` is `esp32-platform-radio`, a crate of its own: it needs esp-radio, whose
version only the esp-hal fork still carries, and an application without a radio
need not resolve it. The application patches the fork in, as it does for esp-hal.

| Module | What |
|---|---|
| `wifi` | Feature `wifi`: a network hosted or joined on a fixed channel and country, and an embassy-net stack on it. A station that loses its network joins again and reports what keeps it out. How long the driver held the stack's frames, as one line. The application names the network, its passphrase and its addresses, and enables embassy-net's protocols |
| `ble` | Feature `ble`: the controller, sized for the adverts and connections that run beside a scan, and a static random address from the chip's MAC |

## `must_spawn!` and the linker check

`must_spawn!` spawns a task or panics naming it. On Xtensa the build refuses a
linker that mislinks Espressif's GNU-assembled Wi-Fi blobs (`linker-check/`).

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
// build.rs, with esp32-platform-build as a build dependency
esp32_platform_build::emit_identity_env("s3", 8); // features tag, hash digits

// main.rs: once per binary, then print the line at boot and on request
esp32_platform::app_desc!("myapp"); // or app_desc!() for <package>/<binary>
log::info!("{}", esp32_platform::identity::line()); // or identity::log()
```

The build mark is `<prefix>/<features>/<commit><+ if dirty>`, at most 31 bytes;
a longer one does not compile. An image without this line can still be written,
with `esp32-hil --write`, but not verified.

## The firmware

`firmware/` is this crate on a chip: one image per chip (ESP32, ESP32-S3,
ESP32-S31), naming no board. It prints its identity at boot and a tick every
second, all through this crate's console. At boot it raises the flash to QIO,
splits PSRAM and checks it, starts the second core and arms the RTC watchdog.
It takes these console bytes: `v` for the identity again, `m` for the
monitor's report, `p` to panic, `f` to log more than the console holds, `R` to
reset itself, `e` for AES's known answer, `w` to wedge its executor until the
watchdog resets it, `h` for the same in its next start-up, and on the ESP32-S31 `c` for the pixel engine's check. A panic resets it, and the next
boot reports where it panicked; a flood leaves a loss mark the harness refuses
a capture for. The `alt` feature builds a
second image of the same chip, for a write that must replace the first, and
`trace` one with the monitor's trace hooks. CI builds all of them.

```sh
cd firmware && cargo build --release --features esp32s3 --target xtensa-esp32s3-none-elf
```

## Tests

`cargo test --workspace` on the host, for everything that needs no chip or
board. The harness's tests that need a board are ignored and name the rig they
need. They run against `firmware/`:

```sh
ESP32_HIL_BOARD=<MAC|adapter-serial> ESP32_HIL_IMAGE=<absolute path to the ELF> \
  ESP32_HIL_PROBE=v ESP32_HIL_PROBE_REPLY=identity: \
  cargo test --release -p esp32-hil --lib -- --ignored --test-threads=1
```

`tools/hil-radio.sh <board> <chip> <board> <chip>` is the radio crate's, on two
boards: `firmware/`'s second image, `radio`, scans and advertises over BLE on
each, and each joins the Wi-Fi network the other hosts.

`tools/hil-firmware.sh <board> <board-id> <chip>` is the whole board pass for
one chip: it builds both images, writes and replaces them, checks the boot's
lines, takes AES's answer and the monitor's report, then a flood the harness
must refuse, a panic whose breadcrumb the next boot must report and a wedge and a hang in start-up the
watchdog must reset, and ends with those tests. Its captures land in
`work/hil/firmware-<board>/`.

## License

MIT or Apache-2.0, at your option.
