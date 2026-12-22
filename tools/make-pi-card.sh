#!/usr/bin/env bash
# Make an image of an SD card that boots Squire on a Raspberry Pi 4: the
# files that tools/build-pi-files.sh builds, on a FAT32 partition.
# Write it to a card with Raspberry Pi Imager ("Use custom"), or with dd.
# Everything on the card is lost. Connect the display before the power, to
# the HDMI port next to the USB-C one.
#
#   tools/make-pi-card.sh [out.img]
#
# The default image is target/pi/squire-pi4.img. Prints the image's path on
# the last line. Needs mtools (in Ubuntu and Homebrew), and what
# tools/build-pi-files.sh needs.
set -euo pipefail

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
out="${1:-$root/target/pi/squire-pi4.img}"

files=$("$root/tools/build-pi-files.sh" | tail -n 1)
"$root/tools/pack-pi-card.sh" "$files" "$out"
