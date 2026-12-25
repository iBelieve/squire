#!/usr/bin/env bash
# Get the Raspberry Pi's firmware for a Raspberry Pi 4, as target/pi/firmware:
# the files that go on the SD card to load the kernel, and the board's device
# tree, at the release pinned below. Does nothing if they are there already.
# Needs curl and Python 3.
#
#   tools/get-pi-firmware.sh
set -euo pipefail

URL=https://raw.githubusercontent.com/raspberrypi/firmware/1.20260915/boot
FILES="
560ead37044d849325755d3684ac1f74654b3ce6450604a42df6dd832cda9ede start4.elf
d181d5055daebac22513d6904fa9ce21d1e99b852cc391af095ade6f0b45c400 fixup4.dat
75761b73c284e26623e4d1624bff13e67bce2ae620880efd81d6571a3739fcfb bcm2711-rpi-4-b.dtb
ea69d22dedc607fee75eec57d8a4cc0f0eab93cd75393e61a64c49fbac912d02 overlays/disable-bt.dtbo
c7283ff51f863d93a275c66e3b4cb08021a5dd4d8c1e7acc47d872fbe52d3d6b LICENCE.broadcom
"

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
dir="$root/target/pi/firmware"
while read -r sum file; do
    [[ -n "$file" && ! -f "$dir/$file" ]] || continue
    mkdir -p "$(dirname "$dir/$file")"
    curl -fsSL --retry 5 "$URL/$file" -o "$dir/$file.new"
    python3 - "$dir/$file.new" "$sum" <<'PY'
import hashlib, sys

if hashlib.sha256(open(sys.argv[1], "rb").read()).hexdigest() != sys.argv[2]:
    sys.exit(f"{sys.argv[1]} is not the file this script expects")
PY
    mv "$dir/$file.new" "$dir/$file"
done <<<"$FILES"
