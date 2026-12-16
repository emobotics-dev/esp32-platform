#!/usr/bin/env bash
# The radio crate's board pass, on two boards: BLE on each, then Wi-Fi with the
# first as the access point and the second as the station, then the other way round.
# usage: tools/hil-radio.sh <board> <esp32|esp32s3|esp32s31> <board> <esp32|esp32s3|esp32s31>
# A <board> is a hil.toml name.
set -u
cd "$(dirname "$0")/.."
[ $# -eq 4 ] || { sed -n 2,6p "$0"; exit 2; }
a=$1 a_chip=$2 b=$3 b_chip=$4
out=$PWD/work/hil/radio-$a-$b
mkdir -p "$out"
H=${ESP32_HIL:-target/release/esp32-hil}
BANNER="esp32-platform radio"
step() { echo "== $*"; "$@"; local rc=$?; echo "rc=$rc"; [ $rc -eq 0 ] || { echo "STOPPED"; exit $rc; }; }
target() {
  case $1 in
    esp32) echo xtensa-esp32-none-elf ;;
    esp32s3) echo xtensa-esp32s3-none-elf ;;
    esp32s31) echo riscv32imafc-unknown-none-elf ;;
    *) echo "unknown chip $1" >&2; return 2 ;;
  esac
}
build() {
  local t; t=$(target "$1") || return 2
  (cd firmware && cargo build -q --release --bin radio --features "$1" --target "$t") && cp "firmware/target/$t/release/radio" "$out/$1.elf"
}
ask() { # <board> <chip> <byte> <seconds> <until> <dir>
  "$H" --board "$1" --expect-image "$out/$2.elf" --await-boot "$BANNER" --send "$3" --capture "$4" --until "$5" --out "$out/$6"
}
wifi() { # <host> <chip> <station> <chip> <dir>
  # The station's answers end the pass: the host's capture is stopped with it.
  # Not through `ask`: the signal must reach the harness, not a subshell around it.
  "$H" --board "$1" --expect-image "$out/$2.elf" --await-boot "$BANNER" --send h --capture 120 --until "never printed" \
    --out "$out/$5-host" >"$out/$5-host.log" 2>&1 &
  local host=$!
  ask "$3" "$4" j 90 "wifi: ok" "$5-station"
  local rc=$?
  # TERM: a script's background job ignores INT.
  kill -TERM $host 2>/dev/null
  wait $host 2>/dev/null
  return $rc
}
step cargo build -q --release -p esp32-hil
step build "$a_chip"
step build "$b_chip"
step "$H" --board "$a" --ensure-image "$out/$a_chip.elf" --banner "$BANNER" --out "$out/write-$a"
step "$H" --board "$b" --ensure-image "$out/$b_chip.elf" --banner "$BANNER" --out "$out/write-$b"
step ask "$a" "$a_chip" b 30 "ble: ok" "ble-$a"
step ask "$b" "$b_chip" b 30 "ble: ok" "ble-$b"
step wifi "$a" "$a_chip" "$b" "$b_chip" "$a-hosts"
step wifi "$b" "$b_chip" "$a" "$a_chip" "$b-hosts"
echo PASSED
