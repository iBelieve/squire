#!/usr/bin/env bash
# Make an image of an SD card that boots Squire on a Raspberry Pi 4: the
# firmware, the release kernel and the boot image, on a FAT32 partition, and
# Squire's storage, for the files it keeps, on another.
# Write it to a card with Raspberry Pi Imager ("Use custom"), or with dd.
# Everything on the card is lost. Connect the display before the power, to
# the HDMI port next to the USB-C one.
#
#   tools/make-pi-card.sh [--storage-only] [out.img]
#
# With --storage-only, the card has just the storage. A board that boots over
# the network can keep it in: there is nothing on it to boot, so the board's
# firmware goes on to the network.
#
# SQUIRE_CMDLINE has options for the kernel (kernel/src/main.rs lists them);
# they are in cmdline.txt on the card. With "log-to-network
# restart-from-network watchdog", tools/pi-log.py shows the kernel's log on
# another computer on the same network, and can restart the board: only for a
# network where everyone may do that.
#
# The default image is target/pi/squire-pi4.img, or target/pi/squire-storage.img
# with --storage-only. Prints the image's path on
# the last line. Needs mtools (in Ubuntu and Homebrew), and what
# tools/build-image.sh needs.
set -euo pipefail

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
name=squire-pi4
if [[ "${1:-}" == --storage-only ]]; then
    name=squire-storage
    shift
fi
out="${1:-$root/target/pi/$name.img}"
# With SSH the card has the server's secret key (tools/build-image.sh).
[[ -z "${SQUIRE_SSH_KEYS:-}" ]] || umask 077

if [[ "$name" == squire-storage ]]; then
    boot_image=$("$root/tools/build-image.sh" | tail -n 1)
    mkdir -p "$(dirname "$out")"
    "$root/tools/partition-card.py" "$out" "${boot_image%.img}-fresh-disk.img"
    echo "$out"
    exit 0
fi
command -v mformat >/dev/null || {
    echo "make-pi-card.sh: needs mtools" >&2
    exit 1
}

"$root/tools/get-pi-firmware.sh"
(cd "$root/kernel" && cargo build --release) >&2
target_dir=$(cd "$root/kernel" && cargo metadata --format-version 1 --no-deps |
    sed -n 's/.*"target_directory":"\([^"]*\)".*/\1/p')
host="$(rustc -vV | sed -n 's/^host: //p')"
boot_image=$("$root/tools/build-image.sh" | tail -n 1)
storage="${boot_image%.img}-fresh-disk.img"

work="$(mktemp -d -t squire-card.XXXXXX)"
trap 'rm -rf "$work"' EXIT
"$(rustc --print sysroot)/lib/rustlib/$host/bin/llvm-objcopy" -O binary \
    "$target_dir/aarch64-unknown-none/release/squire-kernel" "$work/kernel8.img"
cat >"$work/config.txt" <<'EOF'
# Squire on a Raspberry Pi 4 (tools/make-pi-card.sh).
arm_64bit=1
kernel=kernel8.img
# Well past the kernel and the memory it clears when it starts.
initramfs squire.img 0x08000000

# A picture that fills the screen, even if the display wakes up late.
hdmi_force_hotplug=1
disable_overscan=1

# The kernel's serial port on the header's pins, not on the Bluetooth chip.
dtoverlay=disable-bt
enable_uart=1
EOF

echo "${SQUIRE_CMDLINE:-}" >"$work/cmdline.txt"

rm -f "$out"
"$root/tools/partition-card.py" "$out" "$storage" 512
partition="$out@@1M"
mformat -i "$partition" -F -c 8 -H 2048 -T $(((512 << 20) / 512)) -h 255 -s 63 -v SQUIRE ::
mcopy -i "$partition" -s "$root/target/pi/firmware"/* "$work"/{kernel8.img,config.txt,cmdline.txt} ::/
mcopy -i "$partition" "$boot_image" ::/squire.img
echo "$out"
