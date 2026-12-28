# syntax=docker/dockerfile:1
# SPDX-License-Identifier: MIT OR Apache-2.0
# esp32-platform's development environment, standalone: it builds with plain podman or
# docker and names no tool that may run in it. The toolchain is CI's, copied from the
# prebuilt esp-dev image (ci-images). Keep the tag in step with ci.yml's esp-ci.
FROM ghcr.io/emobotics-dev/ci-images/esp-dev:v10 AS toolchain

FROM debian:trixie-slim

# git, openssh-client, curl: cargo's git dependencies and the forge.
# build-essential: the host linker, for tests and the HIL harness.
# libudev1, libusb-1.0-0: espflash, probe-rs and OpenOCD, which the harness runs.
# adb, ffmpeg: a phone as the camera on a board's display, and reading its recordings.
# python3-png, python3-lz4: LVGL's LVGLImage.py, which oxivgl's build scripts run, so the
# BSP examples built here can be put on a board.
# docker-clean deletes every .deb after install and would empty the cache mounts.
RUN --mount=type=cache,target=/var/cache/apt,sharing=locked \
    --mount=type=cache,target=/var/lib/apt/lists,sharing=locked \
    rm -f /etc/apt/apt.conf.d/docker-clean \
    && apt-get update && apt-get install -y --no-install-recommends \
        ca-certificates \
        curl \
        git \
        openssh-client \
        build-essential \
        libudev1 \
        libusb-1.0-0 \
        adb \
        ffmpeg \
        python3 \
        python3-png \
        python3-lz4

# rustup (stable, nightly with Miri, esp), cargo with espflash and probe-rs, and Miri's
# sysroot. Owned by uid 1000, the developer, whatever tool adds that user.
# OpenOCD: the harness's recovery route for an ESP32-S3 that probe-rs cannot reach.
# esp-llvm: the ld.lld that esp-env.sh names, which links the examples for the Xtensa chips.
# Left in esp-dev: the rest of ESP-IDF, and gdb.
COPY --from=toolchain --chown=1000:1000 /opt/rustup /opt/rustup
COPY --from=toolchain --chown=1000:1000 /opt/cargo /opt/cargo
COPY --from=toolchain --chown=1000:1000 /opt/miri-cache /opt/miri-cache
COPY --from=toolchain /opt/esp/tools/tools/openocd-esp32 /opt/esp/tools/tools/openocd-esp32
COPY --from=toolchain /opt/esp-llvm /opt/esp-llvm
COPY --from=toolchain /opt/esp-env.sh /opt/esp-env.sh

# /opt/esp-env.sh carries MIRI_SYSROOT and the toolchain's paths; every login shell reads it.
ENV PATH="/opt/cargo/bin:${PATH}" \
    RUSTUP_HOME=/opt/rustup \
    CARGO_HOME=/opt/cargo
RUN printf '%s\n' '. /opt/esp-env.sh' > /etc/profile.d/esp32-platform-toolchain.sh

# esp-hal formats with `cargo +nightly fmt`; the toolchain image's nightly carries no rustfmt.
RUN rustup component add --toolchain nightly rustfmt \
    && chown -R 1000:1000 /opt/rustup /opt/cargo

# scrcpy records a phone's camera, for a board's display under test. The release is
# pinned by checksum. Its bundled adb is dropped for the system one.
ARG SCRCPY_VERSION=4.1
ARG SCRCPY_SHA256=ad56ae8bfeedf41e824945c11dbf55fcb092b3e615b9b486f48a50e30d389635
RUN curl -fsSL -o /tmp/scrcpy.tar.gz \
        "https://github.com/Genymobile/scrcpy/releases/download/v${SCRCPY_VERSION}/scrcpy-linux-x86_64-v${SCRCPY_VERSION}.tar.gz" \
    && echo "${SCRCPY_SHA256}  /tmp/scrcpy.tar.gz" | sha256sum -c - \
    && mkdir -p /opt/scrcpy \
    && tar xzf /tmp/scrcpy.tar.gz -C /opt/scrcpy --strip-components=1 \
    && rm -f /tmp/scrcpy.tar.gz /opt/scrcpy/adb \
    && ln -sf /opt/scrcpy/scrcpy /usr/local/bin/scrcpy \
    && chmod -R a+rX /opt/scrcpy
ENV ADB=/usr/bin/adb

WORKDIR /workspace
