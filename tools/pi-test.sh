#!/usr/bin/env bash
# Make an SD card for a Raspberry Pi 4 (tools/make-pi-card.sh) and boot what
# is on it in QEMU's Raspberry Pi 4, with the device tree of the real board.
# It is the same kernel that runs in QEMU's `virt` machine, but its boot
# image is compressed, and without the TypeScript apps; and the Raspberry Pi
# has its RAM, UART and interrupt controller elsewhere, no virtio devices, a
# screen, and no PSCI: a power manager turns it off. (QEMU does not run the
# real firmware: it loads the files itself and answers the kernel's requests
# for a framebuffer.) Init must follow system/boot.graph to its end, leaving out
# the drivers of the devices it does not have, the shell must greet, and the
# timer must tick; and the screen must show the same lines as the serial
# console.
#
#   tools/pi-test.sh
#
# Environment:
#   SQUIRE_TEST_TIMEOUT  seconds before giving up on QEMU (default: 120)
#   SQUIRE_TEST_LOG      where to keep the serial log (default: a temp file)
set -euo pipefail

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
timeout_s="${SQUIRE_TEST_TIMEOUT:-120}"
log="${SQUIRE_TEST_LOG:-$(mktemp -t squire-pi.XXXXXX)}"

fail() {
    echo "FAIL: $*" >&2
    echo "serial log ($log):" >&2
    cat "$log" >&2
    exit 1
}

"$root/tools/install-pi-qemu.sh"
work="$(mktemp -d -t squire-pi.XXXXXX)"
qemu=
cleanup() {
    [[ -n "$qemu" ]] && kill "$qemu" 2>/dev/null
    rm -rf "$work"
}
trap cleanup EXIT
"$root/tools/make-pi-card.sh" "$work/card.img"
mcopy -i "$work/card.img@@1M" ::/kernel8.img ::/squire.img.gz ::/bcm2711-rpi-4-b.dtb "$work/"

: >"$log"
"$root/target/pi/qemu-system-aarch64" -machine raspi4b -display none -monitor none \
    -global bcm2835-fb.xres=1920 -global bcm2835-fb.yres=1080 \
    -dtb "$work/bcm2711-rpi-4-b.dtb" -kernel "$work/kernel8.img" -initrd "$work/squire.img.gz" \
    -append "test-exit-after=2" -no-shutdown -serial "file:$log" \
    -qmp "unix:$work/qmp.sock,server=on,wait=off" </dev/null &
qemu=$!

# With -no-shutdown, QEMU stays when the machine is off, for the screen to be
# read.
finished="test run complete, powering off"
for ((i = 0; i < timeout_s * 10; i++)); do
    if grep -qF -e "$finished" -e "kernel panic" "$log"; then
        break
    fi
    kill -0 "$qemu" 2>/dev/null || fail "QEMU stopped"
    sleep 0.1
done

grep -qF "kernel panic" "$log" && fail "the kernel panicked"
grep -qF "$finished" "$log" || fail "not done after $timeout_s seconds"
for line in \
    "memory: 0x1000\.\.0x3c000000 \(959 MiB\)" \
    "memory: 0x40000000\.\.0x80000000 \(1024 MiB\)" \
    "screen: 120 columns, 33 rows" \
    "boot image: unpacked to [0-9]+ KiB in [0-9]+ ms" \
    "\[pl011\] PL011 driver ready" \
    "\[init\] left out virtio-blk: the machine has no virtio-blk" \
    "\[init\] left out virtio-net: the machine has no virtio-net" \
    "\[init\] left out virtio-rng: the machine has no virtio-rng" \
    "Squire shell\. Type help for the commands\." \
    "ran [0-9]+s after init \([0-9]{3,} timer interrupts, [0-9]+ preemptions\)"; do
    # About 200 interrupts in 2 seconds; a busy host can make both more.
    grep -qxE -- "$line"$'\r?' "$log" || fail "missing from the log: $line"
done

# The end of the log, in lines of the screen's width; its last line is empty.
tr -d '\r' <"$log" | fold -w 120 | sed 's/ *$//' | tail -n 32 >"$work/expected"
echo >>"$work/expected"
# The kernel prints to the serial console first, so give it a moment.
sleep 1
"$root/tools/read-screen.py" "$work/qmp.sock" >"$work/screen" || fail "could not read the screen"
diff "$work/expected" "$work/screen" >&2 || fail "the screen (>) does not show the end of the log (<)"
python3 - "$work/qmp.sock" <<'PY' || fail "the kernel did not power the machine off"
import json, socket, sys

qmp = socket.socket(socket.AF_UNIX)
qmp.connect(sys.argv[1])
replies = qmp.makefile("rw")
replies.readline()  # QEMU's greeting
for command in ("qmp_capabilities", "query-status"):
    replies.write(json.dumps({"execute": command}) + "\n")
    replies.flush()
    while "return" not in (reply := json.loads(replies.readline())):
        pass
sys.exit(reply["return"]["status"] != "shutdown")
PY
echo "PASS: booted on an emulated Raspberry Pi 4 (serial log: $log)"
