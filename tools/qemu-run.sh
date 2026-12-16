#!/usr/bin/env bash
# Boot a Squire kernel ELF in QEMU's aarch64 `virt` machine, with the serial
# console on this terminal. Press Ctrl-A X to quit QEMU.
#
#   tools/qemu-run.sh <kernel-elf> [extra QEMU args...]
#
# This is also the `cargo run` runner for the kernel (kernel/.cargo/config.toml),
# so `cd kernel && cargo run` builds and boots it.
#
# Environment:
#   SQUIRE_CMDLINE  kernel command line (QEMU -append)
#   SQUIRE_GDB=1    wait for a debugger on localhost:1234 before booting
#   SQUIRE_SERIAL   send the serial console here (a file) instead of the terminal
#   QEMU            QEMU binary to use (default: qemu-system-aarch64)
set -euo pipefail

if [[ $# -lt 1 ]]; then
    echo "usage: $0 <kernel-elf> [extra QEMU args...]" >&2
    exit 2
fi
kernel="$1"
shift

args=(
    -machine "virt,gic-version=2"
    -cpu cortex-a72
    -m 512M
    -nic none
    -kernel "$kernel"
)
if [[ -n "${SQUIRE_SERIAL:-}" ]]; then
    args+=(-display none -monitor none -serial "file:$SQUIRE_SERIAL")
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
