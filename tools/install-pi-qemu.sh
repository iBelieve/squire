#!/usr/bin/env bash
# Get what tools/pi-test.sh needs to boot Squire on an emulated Raspberry
# Pi 4: QEMU, built from source at the version pinned below (Ubuntu 24.04's
# 8.2 has no Raspberry Pi 4), as target/pi/qemu-system-aarch64, and the
# board's device tree from the Raspberry Pi firmware, which the firmware
# passes to the kernel on a real board, as target/pi/bcm2711-rpi-4-b.dtb.
# Does nothing if both are there already.
#
#   tools/install-pi-qemu.sh
#
# Building QEMU takes about 5 minutes, and needs git, a C compiler, ninja,
# Python 3 with venv, pkg-config, flex, bison, and the headers of GLib,
# pixman and libfdt. On Ubuntu:
#
#   sudo apt-get install ninja-build python3-venv pkg-config flex bison \
#       libglib2.0-dev libpixman-1-dev libfdt-dev
set -euo pipefail

# CI caches the result by this script's hash.
QEMU_REPO=https://gitlab.com/qemu-project/qemu.git
QEMU_TAG=v11.2.0
QEMU_COMMIT=88504569ca0b866453260fbc01f7990bbbf40b47
DTB_URL=https://raw.githubusercontent.com/raspberrypi/firmware/1.20260915/boot/bcm2711-rpi-4-b.dtb
DTB_SHA256=75761b73c284e26623e4d1624bff13e67bce2ae620880efd81d6571a3739fcfb

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
dir="$root/target/pi"
stamp="$dir/installed"
if [[ "$(cat "$stamp" 2>/dev/null)" == "$QEMU_COMMIT $DTB_SHA256" ]]; then
    exit 0
fi
mkdir -p "$dir"

dtb="$dir/bcm2711-rpi-4-b.dtb"
curl -fsSL "$DTB_URL" -o "$dtb"
python3 - "$dtb" "$DTB_SHA256" <<'PY'
import hashlib, sys

if hashlib.sha256(open(sys.argv[1], "rb").read()).hexdigest() != sys.argv[2]:
    sys.exit(f"{sys.argv[1]} is not the file this script expects")
PY

echo "building QEMU $QEMU_TAG for its Raspberry Pi 4 (once per version, about 5 minutes)" >&2
src="$dir/qemu"
rm -rf "$src"
git -c advice.detachedHead=false clone --quiet --depth 1 --branch "$QEMU_TAG" "$QEMU_REPO" "$src"
if [[ "$(git -C "$src" rev-parse HEAD)" != "$QEMU_COMMIT" ]]; then
    echo "install-pi-qemu.sh: $QEMU_TAG is not commit $QEMU_COMMIT" >&2
    exit 1
fi
mkdir "$src/build"
(
    cd "$src/build"
    ../configure --target-list=aarch64-softmmu --without-default-features \
        --enable-tcg --enable-pixman --enable-fdt=system >&2
    ninja qemu-system-aarch64 >&2
)
strip -o "$dir/qemu-system-aarch64" "$src/build/qemu-system-aarch64"
rm -rf "$src"
"$dir/qemu-system-aarch64" --version >&2
echo "$QEMU_COMMIT $DTB_SHA256" >"$stamp"
