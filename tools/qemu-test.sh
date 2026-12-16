#!/usr/bin/env bash
# End-to-end test: build the kernel, boot it in QEMU and check the serial
# output. The kernel powers off by itself after a few seconds of ticking
# (`test-exit-after`), and on panic.
#
#   tools/qemu-test.sh [--debug]
#
# Environment:
#   SQUIRE_TEST_SECONDS  seconds of ticking to wait for (default: 3)
#   SQUIRE_TEST_TIMEOUT  seconds before giving up on QEMU (default: 60)
#   SQUIRE_TEST_LOG      where to keep the serial log (default: a temp file)
set -euo pipefail

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
profile=release
if [[ "${1:-}" == "--debug" ]]; then
    profile=debug
fi
seconds="${SQUIRE_TEST_SECONDS:-3}"
timeout_s="${SQUIRE_TEST_TIMEOUT:-60}"
log="${SQUIRE_TEST_LOG:-$(mktemp -t squire-qemu.XXXXXX)}"

# Build from kernel/ so its .cargo/config.toml (target, runner) applies.
cargo_args=(build)
if [[ "$profile" == release ]]; then
    cargo_args+=(--release)
fi
(cd "$root/kernel" && cargo "${cargo_args[@]}")
kernel="$root/kernel/target/aarch64-unknown-none/$profile/squire-kernel"

echo "booting $kernel in QEMU (log: $log)"
qemu_stderr="$(mktemp -t squire-qemu-stderr.XXXXXX)"
status=0
SQUIRE_CMDLINE="test-exit-after=$seconds" SQUIRE_SERIAL="$log" \
    timeout "$timeout_s" "$root/tools/qemu-run.sh" "$kernel" </dev/null >"$qemu_stderr" 2>&1 || status=$?
tr -d '\r' <"$log" 2>/dev/null | sed 's/^/  | /'
if [[ -s "$qemu_stderr" ]]; then
    echo "QEMU output:"
    sed 's/^/  ! /' "$qemu_stderr"
fi

fail() {
    echo "FAIL: $*" >&2
    exit 1
}

if [[ $status -eq 124 ]]; then
    fail "QEMU did not power off within ${timeout_s}s"
elif [[ $status -ne 0 ]]; then
    fail "QEMU exited with status $status"
fi
if grep -q "kernel panic" "$log"; then
    fail "the kernel panicked"
fi

# Lines that must appear, in this order.
expected=(
    "hello from squire"
    "heap: ok"
    "timer: 100 Hz"
    "tick 1s"
    "tick ${seconds}s"
    "test run complete"
)
line=0
for pattern in "${expected[@]}"; do
    found=$(tr -d '\r' <"$log" | tail -n "+$((line + 1))" | grep -n -m1 -F -- "$pattern" | cut -d: -f1 || true)
    [[ -n "$found" ]] || fail "expected \"$pattern\" in the output (in order)"
    line=$((line + found))
done

echo "PASS: kernel booted, ticked for ${seconds}s and powered off"
