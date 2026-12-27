#!/usr/bin/env bash
# The firmware's board pass: builds both images for <chip>, writes and replaces
# them, checks its boot (QIO, PSRAM, second core, watchdog), takes the monitor
# report, AES, the pixel engine (ESP32-S31), the cores' wakes of each other, a stream, a flood, a software reset, a panic,
# the second core's stack guard and stack pointer monitor, a wedge, a hang in start-up, and (ESP32-S3) a USB re-enumeration,
# then the on-target tests.
# usage: tools/hil-firmware.sh <board> <board-id> <esp32|esp32s3|esp32s31>
# <board> is a hil.toml name; <board-id> the MAC or adapter serial the tests take.
set -u
cd "$(dirname "$0")/.."
[ $# -eq 3 ] || { sed -n 2,7p "$0"; exit 2; }
board=$1 id=$2 chip=$3
case $chip in
  esp32) target=xtensa-esp32-none-elf ;;
  esp32s3) target=xtensa-esp32s3-none-elf ;;
  esp32s31) target=riscv32imafc-unknown-none-elf ;;
  *) echo "unknown chip $chip"; exit 2 ;;
esac
out=$PWD/work/hil/firmware-$board
mkdir -p "$out"
main=$out/fw-$chip.elf alt=$out/fw-$chip-alt.elf
H=${ESP32_HIL:-target/release/esp32-hil}
step() { echo "== $*"; "$@"; local rc=$?; echo "rc=$rc"; [ $rc -eq 0 ] || { echo "STOPPED"; exit $rc; }; }
build() { (cd firmware && cargo build -q --release --features "$1" --target $target) && cp "firmware/target/$target/release/esp32-platform-fw" "$2"; }
step cargo build -q --release -p esp32-hil
step build "$chip,alt" "$alt"
step build "$chip" "$main"
step $H --board "$board" --write "$alt" --await-boot "firmware (alt)" --out "$out/write"
step $H --board "$board" --ensure-image "$main" --banner "esp32-platform firmware" --await-boot "tick 1" --out "$out/ensure"
step $H --board "$board" --ensure-image "$main" --banner "esp32-platform firmware" --out "$out/ensure-again"
# The boot: each moved piece's line, in the capture that waited for the first tick.
echo "== boot"
t=$(ls "$out"/ensure/*transcript.log | tail -1)
want=("psram: ok" "app core: up on AppCpu" "[wdt] armed")
[ "$chip" = esp32 ] || want+=("flash: fetch mode qio")
# The S3 image is the CoreS3's: its PMIC input limit runs.
[ "$chip" = esp32s3 ] && want+=("PMIC: VBUS input limit")
for line in "${want[@]}"; do
  grep -aqF "$line" "$t" && echo "boot: $line" || { echo "boot: no \"$line\" in $t"; echo STOPPED; exit 1; }
done
step $H --board "$board" --expect-image "$main" --await-boot "tick 1" --send e --capture 3 --until "aes: ok" --out "$out/aes"
[ "$chip" = esp32s31 ] && step $H --board "$board" --expect-image "$main" --await-boot "tick 1" --send c --capture 60 --until "ppa: lvgl ok" --out "$out/ppa"
step $H --board "$board" --expect-image "$main" --await-boot "tick 1" --send x --capture 10 --until "wakes: 20000 round trips" --out "$out/wakes"
step $H --board "$board" --expect-image "$main" --await-boot "tick 1" --send m --capture 5 --until "stack: main" --out "$out/report"
# The second core's paint: what its executor used, not the hand-off under it.
t=$(ls "$out"/report/*transcript.log | tail -1)
read -r used size < <(grep -aoE "stack: app core [0-9]+/[0-9]+ B" "$t" | tail -1 | grep -oE "[0-9]+" | xargs)
[ -n "$size" ] && [ $((used * 2)) -lt "$size" ] && echo "stack: app core $used/$size B" \
  || { echo "stack: app core \"${used:-}/${size:-}\" in $t, expected under half"; echo STOPPED; exit 1; }
# Nothing is lost at the port's own pace: a lost USB packet leaves no mark, only a hole.
echo "== stream"
$H --board "$board" --expect-image "$main" --await-boot "tick 1" --send n --capture 60 --until "stream: done" --out "$out/stream" >"$out/stream.log" 2>&1
rc=$?; t=$(ls "$out"/stream/*transcript.log | tail -1)
whole=$(grep -aoE "stream [0-9]{4} (padding ){8}whole" "$t" | sort -u | wc -l)
echo "stream: $whole of 2000 lines whole"
[ $rc -eq 0 ] && [ "$whole" -eq 2000 ] || { echo "stream: rc=$rc, expected every line"; echo STOPPED; exit 1; }
# A flood must make the harness refuse the capture, naming the shed lines.
echo "== flood"
$H --board "$board" --expect-image "$main" --await-boot "tick 1" --send f --capture 4 --out "$out/flood" >"$out/flood.log" 2>&1
rc=$?; grep -E "CONSOLE-(SHED|DROP|UNREAD)" "$out/flood.log" | head -3 | cut -c1-200
[ $rc -ne 0 ] && grep -q "CONSOLE-SHED" "$out/flood.log" || { echo "flood: rc=$rc, expected a refusal naming CONSOLE-SHED"; echo STOPPED; exit 1; }
# The last reset and the uptime before it, out of RTC RAM: the harness's own reset is followed by ours.
echo "== restart"
last_reset() {  # $1=transcript $2=reason $3=least uptime, $4=most
  local s
  s=$(grep -aoE "last reset by $2: last alive [0-9]+ s" "$1" | tail -1 | grep -oE "[0-9]+ s$" | cut -d' ' -f1)
  [ -n "$s" ] && [ "$s" -ge "$3" ] && [ "$s" -le "$4" ] && echo "restart: $2, last alive $s s" \
    || { echo "restart: \"${s:-}\" s in $1, expected $3 to $4 after $2"; echo STOPPED; exit 1; }
}
step $H --board "$board" --expect-image "$main" --await-boot "tick 6" --send R --capture 10 --until "last reset by CoreSw" --out "$out/restart"
last_reset "$(ls "$out"/restart/*transcript.log | tail -1)" CoreSw 4 7
# A panic: the print, the watchdog's reset, and the breadcrumb at the next boot.
echo "== panic"
$H --board "$board" --expect-image "$main" --await-boot "tick 1" --send p --capture 10 --until "[bc] previous panic" --out "$out/panic" >"$out/panic.log" 2>&1
rc=$?; t=$(ls "$out"/panic/*transcript.log | tail -1)
grep -aE "\[PANIC\]|\[bc\] previous panic" "$t" | cut -c1-200
[ $rc -ne 0 ] && grep -aq "\[PANIC\]" "$t" && grep -aq "\[bc\] previous panic" "$t" || { echo "panic: rc=$rc, expected the panic and its breadcrumb"; echo STOPPED; exit 1; }
grep -aqE "\[CRASH\] 1 since .*asked to on the console" "$t" || { echo "panic: not in the crash record"; echo STOPPED; exit 1; }
# The second core's stack guard: its watchpoint takes a write to the word, and none just above it.
echo "== guard"
$H --board "$board" --expect-image "$main" --await-boot "tick 1" --send g --capture 10 --until "[bc] previous panic" --out "$out/guard" >"$out/guard.log" 2>&1
rc=$?; t=$(ls "$out"/guard/*transcript.log | tail -1)
grep -aE "guard: |guard value|\[PANIC\]" "$t" | cut -c1-200
[ $rc -ne 0 ] && grep -aq "guard: the word above it is free" "$t" && grep -aqE "write to (the|a) stack guard value" "$t" || { echo "guard: rc=$rc, expected the write above to pass and the guard's to panic"; echo STOPPED; exit 1; }
# An overflow of the second core's stack: the monitor on its stack pointer panics. The ESP32 has none.
if [ "$chip" != esp32 ]; then
  echo "== overflow"
  $H --board "$board" --expect-image "$main" --await-boot "tick 1" --send o --capture 10 --until "[bc] previous panic" --out "$out/overflow" >"$out/overflow.log" 2>&1
  rc=$?; t=$(ls "$out"/overflow/*transcript.log | tail -1)
  grep -aE "overflow: |Stack overflow" "$t" | cut -c1-200
  [ $rc -ne 0 ] && grep -aE "\[AppCpu\] Stack overflow: SP fell below" "$t" | grep -aqvF "at PC 0x00000000" && grep -aqF "[bc] previous panic" "$t" || { echo "overflow: rc=$rc, expected the monitor's panic on the second core, with its PC, and a reset"; echo STOPPED; exit 1; }
fi
# A wedged executor: the watchdog it stopped feeding resets the chip, no panic did, and the crash record says so.
echo "== wedge"
$H --board "$board" --expect-image "$main" --await-boot "tick 1" --send w --capture 15 --until "last reset by Sys" --out "$out/wedge" >"$out/wedge.log" 2>&1
rc=$?; t=$(ls "$out"/wedge/*transcript.log | tail -1)
grep -aE "reset: " "$t" | tail -1 | cut -c1-200
[ $rc -eq 0 ] && grep -aqE "\[CRASH\] 1 since .*reset by Sys(RtcWdt|Rwdt)" "$t" && ! grep -aq "\[PANIC\]" "$t" || { echo "wedge: rc=$rc, expected the RTC watchdog's reset in the crash record and no panic"; echo STOPPED; exit 1; }
last_reset "$t" "Sys(RtcWdt|Rwdt)" 0 3
# A hang in start-up, before any task has fed the watchdog: armed already, it resets the chip.
echo "== start-up hang"
$H --board "$board" --expect-image "$main" --await-boot "tick 1" --send h --capture 15 --until "last reset by Sys" --out "$out/hang" >"$out/hang.log" 2>&1
rc=$?; t=$(ls "$out"/hang/*transcript.log | tail -1)
grep -aE "reset: " "$t" | tail -1 | cut -c1-200
[ $rc -eq 0 ] && grep -aqE "\[CRASH\] 1 since .*reset by Sys(RtcWdt|Rwdt)" "$t" && ! grep -aq "\[PANIC\]" "$t" || { echo "start-up hang: rc=$rc, expected the RTC watchdog's reset in the crash record and no panic"; echo STOPPED; exit 1; }
# ESP32-S3: USB detached, so the device re-enumerates and the claim must follow it.
if [ "$chip" = esp32s3 ]; then
  echo "== re-enumeration"
  $H --board "$board" --expect-image "$main" --await-boot "tick 1" --send u --capture 15 --until "usb: attached" --out "$out/reenum" >"$out/reenum.log" 2>&1
  rc=$?; grep -E "new node|claimed" "$out/reenum.log" | cut -c1-200
  [ $rc -eq 0 ] && grep -q "the device's new node" "$out/reenum.log" || { echo "reenum: rc=$rc, expected the claim to follow the new node"; echo STOPPED; exit 1; }
fi
step env ESP32_HIL_BOARD="$id" ESP32_HIL_IMAGE="$main" ESP32_HIL_PROBE=m ESP32_HIL_PROBE_REPLY="stack: main" \
  cargo test -q --release -p esp32-hil --lib -- --ignored --test-threads=1
echo PASSED
