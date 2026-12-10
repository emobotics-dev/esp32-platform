// SPDX-License-Identifier: MIT OR Apache-2.0
//! `esp32-hil` — a hardware-in-the-loop harness for `oxibsp` boards: claim a
//! board, drive it, preserve its evidence, judge the result.
//!
//! A **host** tool (`std`, Linux), specific to no application and to no single
//! board. Dependencies are confined to parsing a command line and a config
//! file, plus two ioctls and an inotify watch; the run logic takes none, so
//! its tests are instant. The manifest says where that line falls, and why it
//! takes no path dependency on any BSP crate.
//!
//! It exists rather than a shell script because a runner's failures are
//! structural: no guaranteed release leaks a tty and makes a live board look
//! dead, truncate-then-retry destroys the evidence for the failure it is
//! recovering from, and knowledge that lives in prose has no testable unit.
//! [`Drop`] and an append-only capture make the first two guarantees rather
//! than reminders; separating decisions from I/O makes the third testable.
//!
//! ## What each board gives the harness
//!
//! [`board::Board`] has three constructors, one per board this crate knows:
//! [`board::Board::usb_jtag`] (a CoreS3's native USB-Serial-JTAG),
//! [`board::Board::cp2102n`] (an ESP32-S31-Korvo-1's onboard CP2102N) and
//! [`board::Board::at_port`] (anything else — a Fire27 behind its bridge, a
//! bench adapter). The two named constructors differ only in *how the port
//! and the default reset route are derived*; nothing past that point in this
//! crate is board-specific.
//!
//! A CoreS3 resets over JTAG through a real debug probe
//! ([`board::Reset::ProbeRs`]), so its console attach never lets go of the
//! port. A Korvo-1's console is a **CP2102N, a separate chip from the
//! ESP32-S31**: resetting the `SoC` does not re-enumerate the bridge, so it
//! defaults to [`board::Reset::SerialLines`] — the lines pulsed on the
//! descriptor already held — for the same reason a Fire27 does: the capture
//! spans the entire boot, with no release, no re-open, and no window in which
//! the board's first words go nowhere.
//!
//! ## What the board has to tell it, because nothing else can
//!
//! Two facts a capture cannot infer, so the firmware announces them and this
//! crate refuses to conclude anything past either.
//!
//! A console ring that overwrites its **oldest** bytes makes an unmarked
//! overrun indistinguishable from an image that carries no identity at all —
//! and the only symptom is a flash nobody asked for. The BSP counts the loss
//! beside the buffer and every drain writes that count straight to the wire
//! ([`markers::CONSOLE_DROP`]), so [`board::no_holes`] is evidence rather than
//! inference. Against an image built before that marker existed the check is
//! blind, not safe.
//!
//! A panicked board goes **quiet**, which every wait here reports as a
//! deadline — sending the next reader at the budget instead of at the panic.
//! A panic handler that flushes synchronously before resetting gets the
//! message to the wire anyway ([`markers::PANIC`]), and [`board::no_panic`]
//! turns it into the failure it is, on every board this crate knows.
//!
//! ## Module boundaries
//!
//! Stated so each file obviously passes or fails on sight.
//!
//! - [`wait`] — an unobservable condition as a bounded wait that says why it
//!   gave up. Knowing what the condition is fails this.
//! - [`lock`] — an exclusive claim on a named resource, and its release.
//! - [`serial`] — getting bytes off a tty.
//! - [`listen`] — bytes accumulated for a run, and the decision to stop
//!   waiting.
//! - [`markers`] — the firmware's console markers, declared once.
//! - [`identity`] — bytes into an identity, from a console line or an ELF.
//! - [`config`] — a config file in, board definitions out. A MAC, an adapter
//!   serial and a device path are all facts about a *rig*, so they live in
//!   `hil.toml` and the tooling takes a name.
//! - [`board`] — the board as a thing that can be named, restarted and asked
//!   what it is.
//! - [`flash`] — deciding whether this board needs this image, and proving the
//!   write took.
//!
//! [`report`] and [`gate`] are optional and nothing else depends on them: they
//! are for consumers wanting a *measured* run judged. What a run measures, and
//! what counts as too slow, stay with the domain that knows.

pub mod board;
pub mod config;
pub mod flash;
pub mod gate;
pub mod identity;
pub mod listen;
pub mod lock;
pub mod markers;
pub mod openocd;
pub mod report;
pub mod serial;
pub mod wait;
