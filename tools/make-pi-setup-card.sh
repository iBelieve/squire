#!/usr/bin/env bash
# Make an image of an SD card that sets up a Raspberry Pi 4 to load Squire
# over a network cable, from a computer that runs tools/pi-boot-server.py.
# Needed once per board. Write it to a card with Raspberry Pi Imager ("Use
# custom"), start the board with it, wait for a green screen, and take the
# card out.
#
#   tools/make-pi-setup-card.sh [out.img]
#
# It is Raspberry Pi Imager's "Network Boot" card (Misc utility images,
# Bootloader), which writes Raspberry Pi's own bootloader to the board's
# flash memory. Only the bootloader's settings differ: the board uses
# fixed addresses (tools/pi-network.sh) rather than asking for them, for
# which the computer would need a DHCP server. Imager's "SD Card Boot"
# card undoes it.
#
# The default image is target/pi/squire-pi4-setup.img. Prints the image's
# path on the last line. Needs curl, unzip, Python 3 and mtools.
set -euo pipefail

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
out="${1:-$root/target/pi/squire-pi4-setup.img}"
# shellcheck source=tools/pi-network.sh
source "$root/tools/pi-network.sh"
"$root/tools/get-pi-firmware.sh"
bootloader="$root/target/pi/bootloader"

work="$(mktemp -d -t squire-setup.XXXXXX)"
trap 'rm -rf "$work"' EXIT
cat >"$work/settings.txt" <<EOF
[all]
BOOT_UART=0
WAKE_ON_GPIO=1
# From right to left: the SD card, the network, and again.
BOOT_ORDER=0xf21
# No menu to install Raspberry Pi OS when a keyboard is plugged in.
NET_INSTALL_ENABLED=0
CLIENT_IP=$PI_ADDRESS
SUBNET=$PI_SUBNET
TFTP_IP=$PI_SERVER_ADDRESS
# How long loading one file may take, in milliseconds.
TFTP_FILE_TIMEOUT=120000
EOF
mkdir "$work/card"
unzip -q -d "$work" "$bootloader/network-boot.zip"
mcopy -s -i "$(echo "$work"/*.img)@@1M" "::/*" "$work/card/"
rm "$work/card/README.txt"
mv "$work/card/pieeprom.bin" "$work/original.bin"
python3 "$bootloader/rpi-eeprom-config" --config "$work/settings.txt" \
    --out "$work/card/pieeprom.bin" "$work/original.bin" >&2
# What the board checks the bootloader against before it writes it.
python3 - "$work/card" <<'PY'
import hashlib
import pathlib
import sys
import time

card = pathlib.Path(sys.argv[1])
digest = hashlib.sha256((card / "pieeprom.bin").read_bytes()).hexdigest()
(card / "pieeprom.sig").write_text(f"{digest}\nts: {int(time.time())}\ntarget-soc: 2711\n")
PY
"$root/tools/pack-pi-card.sh" "$work/card" "$out"
