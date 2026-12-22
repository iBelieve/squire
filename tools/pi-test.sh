#!/usr/bin/env bash
# Boot the kernel and the boot image that run in QEMU's `virt` machine on
# its Raspberry Pi 4 too, with the device tree of the real board, and check
# the serial output. The Raspberry Pi has its RAM, UART and interrupt
# controller elsewhere, no virtio devices, and firmware that cannot power
# it off. Init must follow system/boot.graph to its end, with the serial
# driver and the services that need no device running, and the timer must
# tick. The shell needs a disk and a network card so far, so it does not
# start.
#
#   tools/pi-test.sh [--debug]
#
# Environment:
#   SQUIRE_TEST_TIMEOUT  seconds before giving up on QEMU (default: 120;
#                        600 with --debug)
#   SQUIRE_TEST_LOG      where to keep the serial log (default: a temp file)
set -euo pipefail

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
profile=release
cargo_args=(build --release)
timeout_s="${SQUIRE_TEST_TIMEOUT:-120}"
if [[ "${1:-}" == "--debug" ]]; then
    profile=debug
    cargo_args=(build)
    timeout_s="${SQUIRE_TEST_TIMEOUT:-600}"
fi
log="${SQUIRE_TEST_LOG:-$(mktemp -t squire-pi.XXXXXX)}"

fail() {
    echo "FAIL: $*" >&2
    echo "serial log ($log):" >&2
    cat "$log" >&2
    exit 1
}

"$root/tools/install-pi-qemu.sh"
(cd "$root/kernel" && cargo "${cargo_args[@]}")
target_dir=$(cd "$root/kernel" && cargo metadata --format-version 1 --no-deps |
    sed -n 's/.*"target_directory":"\([^"]*\)".*/\1/p')
kernel="$target_dir/aarch64-unknown-none/$profile/squire-kernel"
host="$(rustc -vV | sed -n 's/^host: //p')"
"$(rustc --print sysroot)/lib/rustlib/$host/bin/llvm-objcopy" -O binary "$kernel" "$kernel.bin"
boot_image=$("$root/tools/build-image.sh")

: >"$log"
"$root/target/pi/qemu-system-aarch64" -machine raspi4b -display none -monitor none \
    -dtb "$root/target/pi/bcm2711-rpi-4-b.dtb" -kernel "$kernel.bin" -initrd "$boot_image" \
    -append "test-exit-after=2" -serial "file:$log" </dev/null &
qemu=$!
trap 'kill "$qemu" 2>/dev/null || true' EXIT

# The kernel cannot power the machine off, so it halts, and this stops QEMU.
finished="test run complete, powering off"
for ((i = 0; i < timeout_s * 10; i++)); do
    if grep -qF -e "$finished" -e "kernel panic" "$log"; then
        break
    fi
    kill -0 "$qemu" 2>/dev/null || fail "QEMU stopped"
    sleep 0.1
done

grep -qF "kernel panic" "$log" && fail "the kernel panicked"
grep -qF "$finished" "$log" || fail "not done after $timeout_s seconds"
for line in \
    "memory: 0x0\.\.0x3c000000 \(960 MiB\)" \
    "memory: 0x40000000\.\.0x80000000 \(1024 MiB\)" \
    "\[pl011\] PL011 driver ready" \
    "\[init\] started todo .*" \
    "ran 2s after init \((1[0-9]|20)[0-9] timer interrupts, [0-9]+ preemptions\)"; do
    # A busy host can make QEMU skip some of the 100 interrupts a second.
    grep -qxE -- "$line"$'\r?' "$log" || fail "missing from the log: $line"
done
echo "PASS: booted on an emulated Raspberry Pi 4 (serial log: $log)"
