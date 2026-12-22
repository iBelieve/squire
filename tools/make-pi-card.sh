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
# With SSH the card has the server's secret key (tools/build-image.sh).
[[ -z "${SQUIRE_SSH_KEYS:-}" ]] || umask 077
command -v mformat >/dev/null || {
    echo "make-pi-card.sh: needs mtools" >&2
    exit 1
}

files=$("$root/tools/build-pi-files.sh" | tail -n 1)
mkdir -p "$(dirname "$out")"

# One partition, 1 MiB into the card.
rm -f "$out"
python3 - "$out" <<'PY'
import struct
import sys

SECTOR, START, SECTORS = 512, 2048, (512 << 20) // 512
# Not the boot partition of a PC (0), type 0x0c (FAT32), and no addresses as
# cylinders, heads and sectors.
partition = struct.pack("<B3sB3sII", 0, b"\xfe\xff\xff", 0x0C, b"\xfe\xff\xff", START, SECTORS)
with open(sys.argv[1], "wb") as card:
    card.seek(446)
    card.write(partition)
    card.seek(510)
    card.write(b"\x55\xaa")
    card.truncate((START + SECTORS) * SECTOR)
PY
partition="$out@@1M"
mformat -i "$partition" -F -c 8 -H 2048 -T $(((512 << 20) / 512)) -h 255 -s 63 -v SQUIRE ::
mcopy -i "$partition" -s "$files"/* ::/
echo "$out"
