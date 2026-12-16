#!/usr/bin/env bash
# End-to-end test: build the kernel and the boot image, boot them in QEMU and
# check the serial output: the compiler component compiles the components on
# the device; hello greets its command line argument through the console
# import; ping calls pong, first over kernel links and then composed with it
# on the device (fused links), and the kernel times both; then the timer
# ticks. The kernel powers off by itself after a few seconds of ticking
# (`test-exit-after`), and on panic.
#
#   tools/qemu-test.sh [--debug]
#
# Environment:
#   SQUIRE_TEST_SECONDS  seconds of ticking to wait for, at least 1 (default: 3)
#   SQUIRE_TEST_TIMEOUT  seconds before giving up on QEMU (default: 120)
#   SQUIRE_TEST_LOG      where to keep the serial log (default: a temp file)
set -euo pipefail

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
profile=release
if [[ "${1:-}" == "--debug" ]]; then
    profile=debug
fi
seconds="${SQUIRE_TEST_SECONDS:-3}"
timeout_s="${SQUIRE_TEST_TIMEOUT:-120}"
log="${SQUIRE_TEST_LOG:-$(mktemp -t squire-qemu.XXXXXX)}"

fail() {
    echo "FAIL: $*" >&2
    exit 1
}

[[ "$seconds" =~ ^[1-9][0-9]*$ ]] || fail "SQUIRE_TEST_SECONDS must be a whole number of at least 1"
[[ "$timeout_s" =~ ^[1-9][0-9]*$ ]] || fail "SQUIRE_TEST_TIMEOUT must be a whole number of at least 1"

# Build from kernel/ so its .cargo/config.toml (target, runner) applies.
cargo_args=(build)
if [[ "$profile" == release ]]; then
    cargo_args+=(--release)
fi
(cd "$root/kernel" && cargo "${cargo_args[@]}")
# Ask cargo where it built, so CARGO_TARGET_DIR and build.target-dir are honoured.
target_dir=$(cd "$root/kernel" && cargo metadata --format-version 1 --no-deps |
    sed -n 's/.*"target_directory":"\([^"]*\)".*/\1/p')
[[ -n "$target_dir" ]] || fail "could not find cargo's target directory"
kernel="$target_dir/aarch64-unknown-none/$profile/squire-kernel"
[[ -f "$kernel" ]] || fail "no kernel at $kernel after building"
boot_image=$("$root/tools/build-image.sh")

# Run a command, killing it after $1 seconds. Returns 124 on timeout, like
# GNU timeout (which stock macOS lacks).
run_with_timeout() {
    local limit=$1 flag pid watchdog status=0
    shift
    flag=$(mktemp -t squire-timeout.XXXXXX)
    rm -f "$flag"
    "$@" &
    pid=$!
    (
        for ((i = 0; i < limit * 10; i++)); do
            kill -0 "$pid" 2>/dev/null || exit 0
            sleep 0.1
        done
        touch "$flag"
        kill "$pid" 2>/dev/null
    ) &
    watchdog=$!
    wait "$pid" || status=$?
    wait "$watchdog" || true
    if [[ -e "$flag" ]]; then
        rm -f "$flag"
        return 124
    fi
    return "$status"
}

echo "booting $kernel in QEMU (log: $log)"
qemu_stderr="$(mktemp -t squire-qemu-stderr.XXXXXX)"
status=0
SQUIRE_CMDLINE="test-exit-after=$seconds -- Squire" SQUIRE_SERIAL="$log" SQUIRE_IMAGE="$boot_image" \
    run_with_timeout "$timeout_s" "$root/tools/qemu-run.sh" "$kernel" </dev/null >"$qemu_stderr" 2>&1 || status=$?
tr -d '\r' <"$log" 2>/dev/null | sed 's/^/  | /'
if [[ -s "$qemu_stderr" ]]; then
    echo "QEMU output:"
    sed 's/^/  ! /' "$qemu_stderr"
fi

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
    "mmu: on"
    "heap: ok"
    "timer: 100 Hz"
    "wasm: loaded the compiler component"
    "wasm: compiled pong ("
    "wasm: compiled hello ("
    "[hello] hello from a WebAssembly component!"
    "[hello] hello, Squire!"
    "[hello] fib(90) = 2880067194370816120"
    "wasm: hello finished"
    "wasm: compiled ping ("
    "wasm: running ping with kernel links to pong"
    "[ping] pong echoed \"hello from ping\""
    "[ping] pong's counter: 40 + 2 = 42"
    "wasm: ping finished"
    "wasm: composing ping with pong on the device (fused links)"
    "wasm: compiled ping+pong ("
    "[ping] pong echoed \"hello from ping\""
    "[ping] pong's counter: 40 + 2 = 42"
    "wasm: ping finished"
    "bench: calls from ping to pong"
    "tick 1s"
)
if ((seconds > 1)); then
    expected+=("tick ${seconds}s")
fi
expected+=("test run complete")
line=0
for pattern in "${expected[@]}"; do
    found=$(tr -d '\r' <"$log" | tail -n "+$((line + 1))" | grep -n -m1 -F -- "$pattern" | cut -d: -f1 || true)
    [[ -n "$found" ]] || fail "expected \"$pattern\" in the output (in order)"
    line=$((line + found))
done

# Every call was timed over both kinds of link.
serial=$(tr -d '\r' <"$log")
for row in "local call (baseline)" "pong.nop" "counter.add" "new counter + drop" "echo, 16 B string" "echo, 4 KiB string"; do
    grep -qE "^bench:   ${row//[().+]/.} +[0-9]+ +[0-9]+\$" <<<"$serial" ||
        fail "expected a fused and a kernel link timing for \"$row\""
done
grep -qE "^bench:   kernel calls pong\.nop +- +[0-9]+\$" <<<"$serial" ||
    fail "expected a timing for the kernel calling pong"
if grep -qE "^(wasm|bench): .*(cannot|failed|trapped)" <<<"$serial"; then
    fail "a component failed"
fi

echo "PASS: kernel booted, compiled and ran hello, linked ping to pong both ways and timed the calls, ticked for ${seconds}s and powered off"
