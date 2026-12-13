// SPDX-License-Identifier: MIT OR Apache-2.0
//! `esp32-hil` — a hardware-in-the-loop harness for ESP32 boards: claim a
//! board, drive it, preserve its evidence, judge the result.
//!
//! A **host** tool (`std`, Linux), specific to no application and to no board.
//! Its dependencies parse a command line and a config file, make two ioctls
//! and an inotify watch, and bring `esp32-platform`'s markers; the run logic
//! takes none, so its tests are instant.
//!
//! It exists rather than a shell script because a runner's failures are
//! structural: no guaranteed release leaks a tty and makes a live board look
//! dead, truncate-then-retry destroys the evidence for the failure it is
//! recovering from, and knowledge that lives in prose has no testable unit.
//! [`Drop`] and an append-only capture make the first two guarantees rather
//! than reminders; separating decisions from I/O makes the third testable.
//!
//! ## How a board is addressed
//!
//! By the USB device its console is, never by a board's name:
//!
//! - [`board::Board::usb_jtag`]: the chip's own USB-Serial-JTAG, named by MAC.
//!   It carries a debug probe, so the board resets over JTAG
//!   ([`board::Reset::ProbeRs`]) and the capture never lets go of the port.
//! - [`board::Board::cp2102n`]: a CP2102N bridge, named by its USB serial.
//! - [`board::Board::at_port`]: any other bridge, by its `by-id` path.
//!
//! A bridge is a separate chip from the `SoC` and does not reset with it, so
//! the last two reset by [`board::Reset::SerialLines`]: the lines are pulsed
//! on the descriptor already held and the capture spans the whole boot.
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
//! turns it into the failure it is.
//!
//! ## Module boundaries
//!
//! Stated so each file obviously passes or fails on sight.
//!
//! - [`wait`] — an unobservable condition as a bounded wait that says why it
//!   gave up. Knowing what the condition is fails this.
//! - [`lock`] — an exclusive claim on a named resource, and its release.
//! - [`claim`] — the same claim on the board's USB device, which every
//!   container on the machine sees.
//! - [`symbols`] — the code a trap names, from the image's ELF.
//! - [`runlog`] — one set of files per run, the latest linked, the oldest dropped.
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
pub mod claim;
pub mod config;
pub mod flash;
pub mod gate;
pub mod identity;
pub mod listen;
pub mod lock;
pub mod markers;
pub mod openocd;
pub mod report;
pub mod runlog;
pub mod serial;
pub mod symbols;
mod usb;
pub mod wait;
