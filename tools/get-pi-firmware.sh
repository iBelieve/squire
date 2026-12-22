#!/usr/bin/env bash
# Get Raspberry Pi's own software for a Raspberry Pi 4, at the releases
# pinned below. Does nothing if it is there already. Needs curl and Python 3.
#
#   tools/get-pi-firmware.sh
#
# - target/pi/firmware: the firmware that loads the kernel, and the board's
#   device tree (tools/build-pi-files.sh).
# - target/pi/bootloader: an image of the card that writes the bootloader to
#   the board's flash memory (Raspberry Pi Imager's "Network Boot"), and the
#   program that changes its settings (tools/make-pi-setup-card.sh).
set -euo pipefail

FIRMWARE=https://raw.githubusercontent.com/raspberrypi/firmware/1.20260915/boot
BOOTLOADER=https://raw.githubusercontent.com/raspberrypi/rpi-eeprom/v2026.11.17-2711-0138c0
BOOTLOADER_CARD=https://github.com/raspberrypi/rpi-eeprom/releases/download/v2026.11.17-2711-0138c0/rpi-boot-eeprom-recovery-2026-11-17-2711-vl805-000138c0-network.zip
FILES="
560ead37044d849325755d3684ac1f74654b3ce6450604a42df6dd832cda9ede firmware/start4.elf $FIRMWARE/start4.elf
d181d5055daebac22513d6904fa9ce21d1e99b852cc391af095ade6f0b45c400 firmware/fixup4.dat $FIRMWARE/fixup4.dat
75761b73c284e26623e4d1624bff13e67bce2ae620880efd81d6571a3739fcfb firmware/bcm2711-rpi-4-b.dtb $FIRMWARE/bcm2711-rpi-4-b.dtb
ea69d22dedc607fee75eec57d8a4cc0f0eab93cd75393e61a64c49fbac912d02 firmware/overlays/disable-bt.dtbo $FIRMWARE/overlays/disable-bt.dtbo
c7283ff51f863d93a275c66e3b4cb08021a5dd4d8c1e7acc47d872fbe52d3d6b firmware/LICENCE.broadcom $FIRMWARE/LICENCE.broadcom
165506afa2d251b81424f2ec127359f188d9f831f256f959e9733075bfb1f044 bootloader/network-boot.zip $BOOTLOADER_CARD
1374a5ac161fca898b1010a882c71e10153ac2723258c3b9d2e34d5cc1a7ee74 bootloader/rpi-eeprom-config $BOOTLOADER/rpi-eeprom-config
"

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
dir="$root/target/pi"
while read -r sum file url; do
    [[ -n "$file" && ! -f "$dir/$file" ]] || continue
    mkdir -p "$(dirname "$dir/$file")"
    curl -fsSL "$url" -o "$dir/$file.new"
    python3 - "$dir/$file.new" "$sum" <<'PY'
import hashlib, sys

if hashlib.sha256(open(sys.argv[1], "rb").read()).hexdigest() != sys.argv[2]:
    sys.exit(f"{sys.argv[1]} is not the file this script expects")
PY
    mv "$dir/$file.new" "$dir/$file"
done <<<"$FILES"
