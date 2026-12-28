#!/usr/bin/env bash
# Boot a Squire kernel in QEMU's aarch64 `virt` machine, with the serial
# console on this terminal. The shell's `shutdown` quits QEMU, and so does Ctrl-A X.
#
#   tools/qemu-run.sh <kernel-elf> [extra QEMU args...]
#
# This is also the `cargo run` runner for the kernel (kernel/.cargo/config.toml),
# so `cd kernel && cargo run` builds and boots it.
#
# The machine has a virtio entropy device, a virtio network card on
# QEMU's user networking, which reaches the internet through the host, a
# virtio GPU with a virtio keyboard and tablet (the graphics milestone), and
# a virtio disk (virtio-mmio version 2: QEMU's default for `virt` is the
# legacy version 1, which the kernel does not drive). The disk is
# target/squire/disk.img, next to the boot image, which keeps what is
# written to it from one boot to the next; the first boot gets a copy of
# the fresh disk tools/build-image.sh makes. It has four cores.
#
# The kernel boots as a Linux arm64 Image, made from the ELF with llvm-objcopy
# (rustup component llvm-tools), so QEMU loads the boot image as its initrd.
# The boot image is built with tools/build-image.sh unless SQUIRE_IMAGE names
# one: a debug image for a debug kernel (one in a folder named debug).
#
# Environment:
#   SQUIRE_CMDLINE  kernel command line (QEMU -append)
#   SQUIRE_IMAGE    boot image to use instead of building one
#   SQUIRE_DISK     disk image to use instead of disk.img next to the boot
#                   image (made from the fresh disk if it does not exist)
#   SQUIRE_SSH_PORT port on this machine's loopback that reaches Squire's SSH,
#                   if the boot image has keys for it (SQUIRE_SSH_KEYS, see
#                   tools/build-image.sh): ssh -p PORT localhost
#   SQUIRE_WITHOUT  devices to leave out of the machine: any of rng, net and
#                   disk, separated by spaces
#   SQUIRE_CORES    how many cores the machine has (default: 4)
#   SQUIRE_GDB=1    wait for a debugger on localhost:1234 before booting
#   SQUIRE_SERIAL   send the serial console here (a file) instead of the terminal
#   SQUIRE_DISPLAY=1  show the screen in a window (otherwise there is none:
#                   the GPU draws, and nobody sees it)
#   QEMU            QEMU binary to use (default: qemu-system-aarch64)
set -euo pipefail

if [[ $# -lt 1 ]]; then
    echo "usage: $0 <kernel-elf> [extra QEMU args...]" >&2
    exit 2
fi
root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
kernel="$1"
shift

sysroot="$(rustc --print sysroot)"
host="$(rustc -vV | sed -n 's/^host: //p')"
objcopy="$sysroot/lib/rustlib/$host/bin/llvm-objcopy"
if [[ ! -x "$objcopy" ]]; then
    echo "llvm-objcopy not found; install it with: rustup component add llvm-tools" >&2
    exit 1
fi
image="$kernel.bin"
# Renamed into place whole: tools/qemu-test.sh starts several of these at once.
"$objcopy" -O binary "$kernel" "$image.$$"
mv "$image.$$" "$image"

without=" ${SQUIRE_WITHOUT:-} "
for device in $without; do
    [[ "$device" =~ ^(rng|net|disk)$ ]] || {
        echo "SQUIRE_WITHOUT takes rng, net and disk, not $device" >&2
        exit 2
    }
done

# A debug kernel gets a debug image, whose Squire code checks every contract.
build_image=("$root/tools/build-image.sh")
[[ "$kernel" != */debug/* ]] || build_image+=(--debug)
boot_image="${SQUIRE_IMAGE:-$("${build_image[@]}")}"
disk="${SQUIRE_DISK:-$(dirname "$boot_image")/disk.img}"
if [[ "$without" != *" disk "* && ! -e "$disk" ]]; then
    fresh="${boot_image%.img}-fresh-disk.img"
    [[ -e "$fresh" ]] || fresh="$(dirname "$("${build_image[@]}")")/boot-fresh-disk.img"
    cp "$fresh" "$disk"
    echo "made $disk, a copy of $fresh" >&2
fi

netdev="user,id=net0"
if [[ -n "${SQUIRE_SSH_PORT:-}" ]]; then
    netdev+=",hostfwd=tcp:127.0.0.1:$SQUIRE_SSH_PORT-:22"
fi

args=(
    -machine "virt,gic-version=2"
    -cpu cortex-a72
    -smp "${SQUIRE_CORES:-4}"
    -m 1G
    -global virtio-mmio.force-legacy=false
    -nic none
    -device virtio-gpu-device
    -device virtio-keyboard-device
    -device virtio-tablet-device
    -kernel "$image"
    -initrd "$boot_image"
)
[[ "$without" == *" rng "* ]] || args+=(-device virtio-rng-device)
[[ "$without" == *" net "* ]] || args+=(-netdev "$netdev" -device "virtio-net-device,netdev=net0")
[[ "$without" == *" disk "* ]] ||
    args+=(-drive "file=$disk,if=none,format=raw,id=disk" -device "virtio-blk-device,drive=disk")
if [[ -n "${SQUIRE_SERIAL:-}" ]]; then
    args+=(-display none -monitor none -serial "file:$SQUIRE_SERIAL")
elif [[ "${SQUIRE_DISPLAY:-}" == 1 ]]; then
    # A window for the screen; the serial console stays on this terminal
    # (Ctrl-A C for QEMU's monitor).
    args+=(-serial mon:stdio)
else
    args+=(-nographic)
fi
if [[ -n "${SQUIRE_CMDLINE:-}" ]]; then
    args+=(-append "$SQUIRE_CMDLINE")
fi
if [[ "${SQUIRE_GDB:-0}" == 1 ]]; then
    echo "waiting for gdb on localhost:1234" >&2
    args+=(-s -S)
fi

exec "${QEMU:-qemu-system-aarch64}" "${args[@]}" "$@"
