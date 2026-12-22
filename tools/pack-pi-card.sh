#!/usr/bin/env bash
# Make an image of an SD card for a Raspberry Pi with the files in a folder,
# on a FAT32 partition. Prints the image's path on the last line. Needs
# mtools (in Ubuntu and Homebrew).
#
#   tools/pack-pi-card.sh FOLDER out.img
set -euo pipefail

files="$1"
out="$2"
command -v mformat >/dev/null || {
    echo "pack-pi-card.sh: needs mtools" >&2
    exit 1
}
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
