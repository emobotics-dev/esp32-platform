# esp32-platform

What every ESP32 application needs beside its board.

**What belongs here:** it may know the chip, and neither a board nor an
application. Pins, displays and power chips are a BSP's. What an application
does with a crash or a measurement is the application's.

An application depends on this crate and on its board's BSP. A BSP does not
depend on this crate, so either can change without the other.

| Module | What |
|---|---|
| `console` | The markers a board's console prints for a host to judge a capture by |
| `crash` | The crashes a board survived by restarting itself: counted, kept in RTC RAM until someone acknowledges them, and the markers a test harness recognises one by |
| `trng` | A sample of the TRNG's words, printed on request for a host to judge their entropy |
| `turn` | Turns at one resource for a fixed set of users, round robin, on atomics |

Planned, from the code `m5stack-core`, `korvo1-bsp` and `oxicharge` each carry:
the panic handler, hang detection, the console, heap and PSRAM set-up, stack and
task measurement, the flash mode and the firmware's identity.

## The HIL harness

`hil/` is `esp32-hil`, a host tool (Linux) and library that claims a board,
resets it, writes an image only when the board runs another, keeps every byte
it prints and judges the capture. It is the harness `m5stack-core` and
`korvo1-bsp` each carried, as one crate. A board is addressed by the USB device
its console is: the chip's own USB-Serial-JTAG, a CP2102N, or any bridge by its
`by-id` path. Which boards a bench has is in `hil.toml`, see
[`hil.toml.example`](hil.toml.example).

```sh
cargo run --release -p esp32-hil -- --board s3 --ensure-image <ELF> --capture 20
cargo run --release -p esp32-hil -- --help
```

A BSP or an application that drives a board carries no copy and no pin of it.
Whoever runs the board installs it, and it is `esp32-hil` on their `PATH`:

```sh
cargo install --locked --git https://github.com/emobotics-dev/esp32-platform.git esp32-hil
```

## The firmware

`firmware/` is this crate on a chip: one image per chip (ESP32, ESP32-S3,
ESP32-S31), naming no board. It prints its identity at boot and a tick every
second, and takes three console bytes: `v` for the identity again, `p` to
panic, `R` to reset itself. The `alt` feature builds a second image of the same
chip, for a write that must replace the first. CI builds all of them.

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

## License

MIT or Apache-2.0, at your option.
