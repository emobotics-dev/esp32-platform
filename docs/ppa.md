<!-- SPDX-License-Identifier: MIT OR Apache-2.0 -->
# The ESP32-S31's PPA: what the silicon does

Findings from bringing the engine up on a Korvo-1, where ESP-IDF v5.5.1's
ESP32-P4 driver was the only reference. The PPA reports `DATE=0x20241220`.

## Register facts the reference does not give away

- **The mode and `update` go in two writes.** In one, the engine samples a
  configuration still changing and never starts: no error, no interrupt. It
  showed as the first fill after boot stalling, and as a fill stalling after
  two blends.
- **A8 is colour mode 6**, not the 4 of ESP-IDF's public enum. 4 is the palette
  mode, which blends a plausible wrong colour instead of failing.
- **`blend_fix_pixel` is always ARGB8888**, whatever the output's mode.
- **The 2D-DMA's RX EOF ends an op.** The PPA's own interrupt stays silent.

## Scale-rotate-mirror does not work

The engine drains the whole source and never emits output: the RX channel gets
no descriptor through its port (`rx dscr=0`, `inlink_park=1`), and no parameter
error is raised. Descriptor layout, `peri_sel`, port mode, block size, burst and
macro-block encodings match ESP-IDF field by field; five scale and rotation
settings, 2D-DMA channel 0 and starting the DMA before the PPA change nothing.

Untried: an S31 errata or a later ESP-IDF, and the RX channel in memory-to-memory
mode, to show it can take a descriptor through the port at all. LVGL's draw unit
registers a client for it and never uses it: it is for rotating a whole display.

## What it is worth

An op costs a register program, a DMA start and an interrupt, and cache
maintenance for every line it touches. A full-screen fill repays that, a glyph
does not. In `lv_demo_benchmark` at 800x480, sending images and glyphs to the
engine as well as fills did not move the frame rate (15 fps, 2026).

LVGL's unit claims square, opaque, single-colour fills and untransformed images,
nothing else. An RGB888 image passes its test and is not supported here, so it
is not drawn: convert such an asset to RGB565 or ARGB8888.
