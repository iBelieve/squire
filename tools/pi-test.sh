#!/usr/bin/env bash
# Make an SD card for a Raspberry Pi 4 (tools/make-pi-card.sh) and boot
# what is on it in QEMU's Raspberry Pi 4, with the device tree of the real
# board. It is the same kernel and boot image that run in QEMU's `virt`
# machine, but the Raspberry Pi has its RAM, UART and interrupt controller
# elsewhere, no virtio devices, a screen, and no PSCI: a power manager turns
# it off. (QEMU does not run the real firmware: it loads the files itself and
# answers the kernel's requests for a framebuffer.) Init must follow
# system/boot.sqd to its end, and leave out what needs a device that is
# not there: the disk, the network and entropy. Then the test types into the
# shell on a USB keyboard, which is plugged into a hub, as everything is on
# the real board, and shuts down with it. The screen must show the same lines
# as the serial console.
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
mcopy -i "$work/card.img@@1M" ::/kernel8.img ::/squire.img ::/bcm2711-rpi-4-b.dtb "$work/"

: >"$log"
"$root/target/pi/qemu-system-aarch64" -machine raspi4b -display none -monitor none \
    -global bcm2835-fb.xres=1920 -global bcm2835-fb.yres=1080 \
    -dtb "$work/bcm2711-rpi-4-b.dtb" -kernel "$work/kernel8.img" -initrd "$work/squire.img" \
    -device qemu-xhci,bus=pcie.1 -device usb-hub,port=1 -device usb-kbd,port=1.3 \
    -no-shutdown -serial "file:$log" \
    -qmp "unix:$work/qmp.sock,server=on,wait=off" </dev/null &
qemu=$!

# Wait until the log has a line that matches the extended regular expression
# $1. The last line counts too, though it has no end yet.
wait_for() {
    local i
    for ((i = 0; i < timeout_s * 10; i++)); do
        tr -d '\r' <"$log" | grep -qxE -- "$1" && return
        grep -qF "kernel panic" "$log" && fail "the kernel panicked"
        kill -0 "$qemu" 2>/dev/null || fail "QEMU stopped"
        sleep 0.1
    done
    fail "not in the log after $timeout_s seconds: $1"
}

wait_for "squire> "
"$root/tools/type-keys.py" "$work/qmp.sock" 'echo Typed onn\b a "USB" keyboard!\nuptime\n'
wait_for 'Typed on a "USB" keyboard!'
wait_for "up 0:00:[0-9]{2}"
# With -no-shutdown, QEMU stays when the machine is off, for the screen to be
# read.
"$root/tools/type-keys.py" "$work/qmp.sock" 'shutdown\n'
wait_for "test run complete, powering off"
for line in \
    "memory: 0x1000\.\.0x800000 \(7 MiB\)" \
    "memory: 0xa00000\.\.0x3c000000 \(950 MiB\)" \
    "memory: 0x40000000\.\.0x80000000 \(1024 MiB\)" \
    "screen: 120 columns, 33 rows" \
    "usb: a controller, interrupt 175" \
    "\[pl011\] PL011 driver ready" \
    "\[usb-keyboard\] keyboard 2 in port 3 of hub 1" \
    "\[init\] left out virtio-blk: the machine has no virtio-blk" \
    "\[init\] left out virtio-net: the machine has no virtio-net" \
    "\[init\] left out virtio-rng: the machine has no virtio-rng"; do
    grep -qxE -- "$line"$'\r?' "$log" || fail "missing from the log: $line"
done

# The end of the log, in lines of the screen's width, without what was taken
# back with Backspace. (The kernel prints to the serial console first, so
# give it a moment.)
sleep 1
tr -d '\r' <"$log" | sed -E ':again; s/[^\x08]\x08//; t again' | fold -w 120 | sed 's/ *$//' |
    tail -n 32 >"$work/expected"
echo >>"$work/expected"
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
echo "PASS: booted and typed on an emulated Raspberry Pi 4 (serial log: $log)"
