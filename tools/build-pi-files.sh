#!/usr/bin/env bash
# Build the files that boot Squire on a Raspberry Pi 4, as target/pi/boot:
# the board's firmware and its settings, the release kernel, and the boot
# image. tools/make-pi-card.sh puts them on an SD card, and
# tools/pi-boot-server.py sends them to the board over the network.
#
#   tools/build-pi-files.sh
#
# The boot image has no TypeScript apps, and it is compressed: the board's
# firmware loads files over the network slowly, and gives up on big ones.
#
# Environment:
#   SQUIRE_CMDLINE  the kernel's command line (default: empty)
#
# Prints the folder on the last line. Needs what tools/build-image.sh needs.
set -euo pipefail

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
out="$root/target/pi/boot"

"$root/tools/get-pi-firmware.sh"
(cd "$root/kernel" && cargo build --release) >&2
target_dir=$(cd "$root/kernel" && cargo metadata --format-version 1 --no-deps |
    sed -n 's/.*"target_directory":"\([^"]*\)".*/\1/p')
host="$(rustc -vV | sed -n 's/^host: //p')"
boot_image=$("$root/tools/build-image.sh" --pi "$target_dir/pi/squire.img" | tail -n 1)

# Made next to the old folder and renamed, so that a board that starts
# meanwhile does not get half of each.
new="$out.new"
rm -rf "$new"
mkdir -p "$new"
cp -R "$root/target/pi/firmware"/* "$new/"
"$(rustc --print sysroot)/lib/rustlib/$host/bin/llvm-objcopy" -O binary \
    "$target_dir/aarch64-unknown-none/release/squire-kernel" "$new/kernel8.img"
gzip -nc "$boot_image" >"$new/squire.img.gz"
printf '%s\n' "${SQUIRE_CMDLINE:-}" >"$new/cmdline.txt"
cat >"$new/config.txt" <<'EOF'
# Squire on a Raspberry Pi 4 (tools/build-pi-files.sh).
arm_64bit=1
kernel=kernel8.img
# Well past the kernel and the memory it clears when it starts.
initramfs squire.img.gz 0x08000000

# A picture that fills the screen, even if the display wakes up late.
hdmi_force_hotplug=1
disable_overscan=1

# The kernel's serial port on the header's pins, not on the Bluetooth chip.
dtoverlay=disable-bt
enable_uart=1
EOF
rm -rf "$out"
mv "$new" "$out"
echo "$out"
