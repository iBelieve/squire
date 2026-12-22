#!/usr/bin/env bash
# Make an SD card for a Raspberry Pi 4 (tools/make-pi-card.sh) and boot
# what is on it in QEMU's Raspberry Pi 4, with the device tree of the real
# board. It is the same kernel and boot image that run in QEMU's `virt`
# machine, but the Raspberry Pi has its RAM, UART and interrupt controller
# elsewhere, no virtio devices, a screen, and no PSCI: a power manager turns
# it off. (QEMU does not run the real firmware: it loads the files itself and
# answers the kernel's requests for a framebuffer.) Three machines:
#
# - The first has the card in its slot. It must follow system/boot.graph to
#   its end, and leave out what needs a device that is not there: virtio's
#   disk, network and entropy. It must keep a file on the card, in Squire's
#   partition and nowhere else. Its own network card has a network
#   (tools/pi-net-peer.py), where it must get an address. The test types into
#   the shell on a USB keyboard, which is plugged into a hub, as everything
#   is on the real board; the screen must show the same lines as the serial
#   console, and so must tools/pi-log.py, over the network. Then the shell's
#   `shutdown` turns it off.
# - The second has no card, which must not keep it from starting. Then it
#   hangs, and its watchdog must restart it.
# - The third has an option that makes its kernel panic. tools/pi-log.py must
#   show that, and be able to restart it.
#
#   tools/pi-test.sh
#
# Environment:
#   SQUIRE_TEST_TIMEOUT  seconds before giving up on QEMU (default: 120)
#   SQUIRE_TEST_LOG      where to keep the first machine's serial log, and the
#                        others' as *.hang and *.panic (default: a temp file)
set -euo pipefail

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
timeout_s="${SQUIRE_TEST_TIMEOUT:-120}"
log="${SQUIRE_TEST_LOG:-$(mktemp -t squire-pi.XXXXXX)}"
banner="hello from squire"

# Say what went wrong, with the serial log $2, or the first machine's.
fail() {
    local serial="${2:-$log}"
    echo "FAIL: $1" >&2
    echo "serial log ($serial):" >&2
    cat "$serial" >&2
    exit 1
}

"$root/tools/install-pi-qemu.sh"
work="$(mktemp -d -t squire-pi.XXXXXX)"
started=()
cleanup() {
    [[ ${#started[@]} -gt 0 ]] && kill "${started[@]}" 2>/dev/null
    rm -rf "$work"
}
trap cleanup EXIT
SQUIRE_CMDLINE="log-to-network restart-from-network" "$root/tools/make-pi-card.sh" "$work/card.img"
mcopy -i "$work/card.img@@1M" ::/kernel8.img ::/squire.img ::/bcm2711-rpi-4-b.dtb ::/cmdline.txt "$work/"
# The slot takes cards of whole powers of 2. (The image is smaller than the
# card on a real board too.)
truncate -s 4G "$work/card.img"
# Where Squire's partition is: after the boot partition, to the last MiB.
storage_mib=513
storage_size_mib=256
# What is on the card but for that.
others() {
    dd if="$work/card.img" bs=1M count="$storage_mib" status=none | sha256sum
    dd if="$work/card.img" bs=1M skip="$((storage_mib + storage_size_mib))" count=16 status=none | sha256sum
}
others_before=$(others)

# QEMU puts a card for its `-drive if=sd` on the controller that earlier
# boards have for it (the board has that one too, for Wi-Fi). This is the
# Raspberry Pi 4's, the first of the two.
slot=/generic-sdhci/sd-bus

# Boot a Raspberry Pi with the serial log $1, the kernel's options $2, and
# more arguments for QEMU.
boot() {
    local serial=$1 options=$2
    shift 2
    : >"$serial"
    "$root/target/pi/qemu-system-aarch64" -machine raspi4b -display none -monitor none \
        -dtb "$work/bcm2711-rpi-4-b.dtb" -kernel "$work/kernel8.img" -append "$options" \
        -serial "file:$serial" "$@" </dev/null &
    started+=($!)
}

# Connect the machine whose sockets are $1.* to a network, for the arguments
# for QEMU in `network`.
connect() {
    "$root/tools/pi-net-peer.py" "$1.qemu" "$1.peer" 127.0.0.1 127.0.0.2 &
    started+=($!)
    # shellcheck disable=SC2054 # the commas are for QEMU
    network=(
        -netdev "dgram,id=cable,local.type=unix,local.path=$1.qemu,remote.type=unix,remote.path=$1.peer"
        -net nic,netdev=cable
    )
}

# Wait until the serial log $1 has a line that matches the extended regular
# expression $2, or $3 of them. The last line counts too, though it has no
# end yet.
wait_for() {
    local i pid
    for ((i = 0; i < timeout_s * 10; i++)); do
        [[ $(tr -d '\r' <"$1" | grep -cxE -- "$2") -ge ${3:-1} ]] && return
        for pid in "${started[@]}"; do
            kill -0 "$pid" 2>/dev/null || fail "QEMU or the network stopped" "$1"
        done
        sleep 0.1
    done
    fail "not in the log after $timeout_s seconds: $2" "$1"
}

boot "$log.hang" "watchdog=3 test-hang-after=0" -initrd "$work/squire.img"

connect "$work/first"
first_network=$!
"$root/tools/pi-log.py" --to 127.0.0.2 >"$work/log" 2>"$work/notes" &
pi_log=$!
started+=("$pi_log")
boot "$log" "$(cat "$work/cmdline.txt")" -initrd "$work/squire.img" "${network[@]}" \
    -global bcm2835-fb.xres=1920 -global bcm2835-fb.yres=1080 \
    -drive "if=none,id=card,format=raw,file=$work/card.img" -device "sd-card,drive=card,bus=$slot" \
    -device qemu-xhci,bus=pcie.1 -device usb-hub,port=1 -device usb-kbd,port=1.3 \
    -qmp "unix:$work/qmp.sock,server=on,wait=off" -no-shutdown
first=$!

wait_for "$log" "Files> "
type_keys() {
    "$root/tools/type-keys.py" "$work/qmp.sock" "$1"
}
type_keys 'echo Typed onn\b a "USB" keyboard!\nrandom 4\nwrite pi.txt on the card\n'
wait_for "$log" 'Typed on a "USB" keyboard!'
# The keyboard forgets what is typed if nobody asks it for long, as while
# the shell waits for the card.
wait_for "$log" "saved pi.txt version 1"
type_keys 'cat pi.txt\n'
wait_for "$log" "on the card"
type_keys 'fetch https://example.com/\nuptime\n'
wait_for "$log" "up 0:00:[0-9]{2}"
for line in \
    "memory: 0x1000\.\.0x800000 \(7 MiB\)" \
    "memory: 0xa00000\.\.0x3c000000 \(950 MiB\)" \
    "memory: 0x40000000\.\.0x80000000 \(1024 MiB\)" \
    "screen: 120 columns, 33 rows" \
    "usb: a controller, interrupt 175" \
    "\[pl011\] PL011 driver ready" \
    "sd-card: a slot, interrupt 158" \
    "\[pi-sd-card\] SD card driver ready: 256 MiB for Squire, on a card of 4096 MiB" \
    "\[store\] opened the disk \(256 MiB\)" \
    "on the card" \
    "ethernet: a port, interrupt 189" \
    "\[pi-rng\] random number generator ready" \
    "\[pi-ethernet\] Ethernet driver ready: MAC 52:54:00:12:34:56, .*" \
    "\[netstack\] address 10\.0\.2\.15/24 from DHCP, gateway 10\.0\.2\.2, DNS 10\.0\.2\.2" \
    "[0-9a-f]{8}" \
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
    tail -n 33 >"$work/expected"
echo >>"$work/expected"
"$root/tools/read-screen.py" "$work/qmp.sock" >"$work/screen" || fail "could not read the screen"
diff "$work/expected" "$work/screen" >&2 || fail "the screen (>) does not show the end of the log (<)"

# The same over the network.
tr -d '\r' <"$log" >"$work/expected"
for ((i = 0; i < 50; i++)); do
    cmp -s "$work/expected" "$work/log" && break
    sleep 0.1
done
diff "$work/expected" "$work/log" >&2 || fail "tools/pi-log.py (>) does not show the log (<)"

"$root/tools/type-keys.py" "$work/qmp.sock" 'shutdown\n'
wait_for "$log" "powering off"
# With -no-shutdown, QEMU stays when the machine is off.
sleep 0.5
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

# The machine and its network are not needed any more, and the port is.
stop() {
    kill "$@" 2>/dev/null
    wait "$@" 2>/dev/null || true
    local pid keep=()
    for pid in "${started[@]}"; do
        [[ " $* " == *" $pid "* ]] || keep+=("$pid")
    done
    started=("${keep[@]}")
}
stop "$pi_log" "$first" "$first_network"

# The file is on the card, in a file system that is whole once its journal
# is done, as Linux does when it mounts it, and the rest of the card is as it
# was.
[[ "$(others)" == "$others_before" ]] || fail "something wrote to the card outside Squire's partition"
PATH="$PATH:/sbin:/usr/sbin:/opt/homebrew/opt/e2fsprogs/sbin:/usr/local/opt/e2fsprogs/sbin"
dd if="$work/card.img" of="$work/storage.img" bs=1M skip="$storage_mib" count="$storage_size_mib" conv=sparse status=none
e2fsck -y -E journal_only "$work/storage.img" >"$work/e2fsck" 2>&1 || [[ $? -eq 1 ]] ||
    fail "e2fsck could not do the journal of the card's file system: $(cat "$work/e2fsck")"
e2fsck -fn "$work/storage.img" >"$work/e2fsck" 2>&1 ||
    fail "the card's file system is damaged: $(cat "$work/e2fsck")"
blob=$(debugfs -R "cat /squire/zones/user/pi.txt" "$work/storage.img" 2>/dev/null | tail -n 1 | cut -d' ' -f1)
[[ "$(debugfs -R "cat /squire/blobs/${blob:0:2}/$blob" "$work/storage.img" 2>/dev/null)" == "on the card" ]] ||
    fail "the file the shell wrote is not on the card"

# The kernel's first line comes again after the hang.
wait_for "$log.hang" "hanging, as test-hang-after says"
wait_for "$log.hang" "$banner" 2
grep -qF "there is no SD card that works: the SD card does not answer" "$log.hang" ||
    fail "the machine without a card does not say so" "$log.hang"

connect "$work/panic"
boot "$log.panic" "log-to-network restart-from-network test-hang-after=never" "${network[@]}"
wait_for "$log.panic" "kernel panic.*"
"$root/tools/pi-log.py" --to 127.0.0.2 --restart --for 1 >"$work/log" 2>"$work/notes" ||
    fail "could not restart after a panic: $(cat "$work/notes")" "$log.panic"
wait_for "$log.panic" "$banner" 2
grep -q "kernel panic" "$work/log" || fail "tools/pi-log.py does not show the panic" "$log.panic"

echo "PASS: an emulated Raspberry Pi 4 boots, takes typing, keeps a file on its SD card, sends its log, and restarts (serial log: $log)"
