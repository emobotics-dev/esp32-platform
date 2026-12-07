# esp32-platform

What every ESP32 application needs beside its board.

**What belongs here:** it may know the chip, and neither a board nor an
application. Pins, displays and power chips are a BSP's. What an application
does with a crash or a measurement is the application's.

An application depends on this crate and on its board's BSP. A BSP does not
depend on this crate, so either can change without the other.

| Module | What |
|---|---|
| `crash` | The crashes a board survived by restarting itself: counted, kept in RTC RAM until someone acknowledges them, and the markers a test harness recognises one by |
| `trng` | A sample of the TRNG's words, printed on request for a host to judge their entropy |

Planned, from the code `m5stack-core`, `korvo1-bsp` and `oxicharge` each carry:
the panic handler, hang detection, the console, heap and PSRAM set-up, stack and
task measurement, the flash mode, the firmware's identity, and the host tools
that flash a board and judge its log.

## Tests

`cargo test` on the host, for everything that needs no chip.

## License

MIT or Apache-2.0, at your option.
