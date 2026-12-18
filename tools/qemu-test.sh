#!/usr/bin/env bash
# End-to-end test: build the kernel and the boot image, boot them in QEMU,
# type into it and check the serial output. The compiler component, running
# as native code, compiles init on the device, and init follows four
# composition graphs. First system/boot.graph: the PL011 driver component,
# linked to the UART, and the shell reading through it (milestone 8). Then system/demos.graph: hello
# greets the argument the graph gives it through its console link; ping
# calls a shared pong instance over kernel links, then a copy of itself
# composed with pong on the device (fused links), timing its calls both
# ways; two spinners loop forever in tasks of their own, never waiting, and
# beat waits on the timer twice at once inside one component, while init
# waits for it. Then system/tests/no-console.graph, the same hello without
# its console link: init cannot start it, so it cannot log. Then
# system/tests/cache.graph composes ping with pong again, which the kernel
# finds in its compile cache rather than compiling it twice (milestone 7).
# Last, system/tests/virtio.graph runs a virtio driver that misbehaves on
# purpose, on a second entropy device: the kernel refuses everything it
# tries, and resets the device before freeing a buffer the device had (the
# virtio foundation). Then system/tests/gc.graph runs a component that uses
# the WebAssembly GC proposal (system/tests/gc.wat): its objects outlive
# garbage collections, and a second instance that keeps everything alive
# traps when its GC heap reaches its store's memory limit. Everything is
# compiled to native code with Winch first; components that start are
# compiled again with Cranelift in the background. Winch cannot compile GC
# code, so the GC component gets Cranelift's code from the start.
#
# With init done, the kernel counts seconds while the spinners keep running:
# both must keep making progress, which only the timer preempting them
# allows (milestone 6). Meanwhile the test types into the serial console:
# commands for the shell, one of which reads entropy through the virtio-rng
# driver, then Ctrl-\, which makes the serial driver trap. It traps in
# Winch's code (it started before its optimized code was ready), which
# raises traps by faulting, so the kernel hands the fault to Wasmtime. The
# kernel restarts the driver (with Cranelift's code if that is ready by
# then), the shell carries on, and the next command works (milestone 8).
# The background compiler shares the CPU with the spinners, so the test runs
# long enough after init for it to optimize the driver. The kernel powers
# off by itself after that (`test-exit-after`), and on panic.
#
#   tools/qemu-test.sh [--debug]
#
# Environment:
#   SQUIRE_TEST_SECONDS  seconds to run after init, at least 2 (default: 15)
#   SQUIRE_TEST_TIMEOUT  seconds before giving up on QEMU (default: 600)
#   SQUIRE_TEST_LOG      where to keep the serial log (default: a temp file)
set -euo pipefail

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
profile=release
if [[ "${1:-}" == "--debug" ]]; then
    profile=debug
fi
seconds="${SQUIRE_TEST_SECONDS:-15}"
# Compiling eleven components on the device takes about 15 seconds with
# Winch (30 to Pulley, several minutes with the compiler on Pulley too), and
# CI runners can be 2.5 times slower than that.
timeout_s="${SQUIRE_TEST_TIMEOUT:-600}"
log="${SQUIRE_TEST_LOG:-$(mktemp -t squire-qemu.XXXXXX)}"

fail() {
    echo "FAIL: $*" >&2
    exit 1
}

[[ "$seconds" =~ ^([2-9]|[1-9][0-9]+)$ ]] || fail "SQUIRE_TEST_SECONDS must be a whole number of at least 2"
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
test_graphs=(system/tests/no-console.graph system/tests/cache.graph system/tests/virtio.graph system/tests/gc.graph)
# The driver and the shell first: compiling them is quicker before the
# demos' spinners share the CPU.
graphs="system/boot.graph system/demos.graph ${test_graphs[*]}"
image_files=()
for graph in "${test_graphs[@]}"; do
    image_files+=("$graph=$root/$graph")
done
image_files+=("system/tests/gc.wasm=$root/system/tests/gc.wat")
boot_image=$("$root/tools/build-image.sh" "$target_dir/squire/test.img" "${image_files[@]}")

# Run a command, killing it after $1 seconds. Returns 124 on timeout, like
# GNU timeout (which stock macOS lacks).
run_with_timeout() {
    local limit=$1 flag pid watchdog status=0
    shift
    flag=$(mktemp -t squire-timeout.XXXXXX)
    rm -f "$flag"
    # Without job control, a command in the background reads /dev/null
    # unless it is told otherwise: keep this function's stdin.
    "$@" <&0 &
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

# Whether the serial log has a line with exactly $1 on it, $2 times or more
# (default once).
has_line() {
    [[ $(tr -d '\r' <"$log" | grep -cxF -- "$1") -ge "${2:-1}" ]]
}

# Wait until has_line "$@", or give up after the time QEMU has left.
wait_for_line() {
    until has_line "$@"; do
        [[ -e "$typing/qemu-done" ]] && return 1
        sleep 0.1
    done
}

# Wait until the serial log has a line matching the extended regular
# expression $1, or give up after the time QEMU has left.
wait_for_match() {
    until tr -d '\r' <"$log" | grep -qE -- "$1"; do
        [[ -e "$typing/qemu-done" ]] && return 1
        sleep 0.1
    done
}

# Type at the serial console: the shell's commands, and Ctrl-\ to crash
# the driver. Each step waits for the one before to show. Writes
# $typing/done when it is through.
typist() {
    wait_for_line "wasm: init failed: 8 steps failed" || return 0
    printf 'help\r'
    wait_for_line "  echo TEXT    print TEXT" || return 0
    printf 'ech\x7fho hello,  squire\r'
    wait_for_line "hello, squire" || return 0
    printf 'random 40\r'
    wait_for_match "^[0-9a-f]{16}\$" || return 0
    printf 'oops\x15unknown\r'
    wait_for_line "unknown command: unknown (try help)" || return 0
    printf '\x1c'
    wait_for_line "[serial] PL011 driver ready" 2 || return 0
    printf 'echo still here\r'
    wait_for_line "still here" || return 0
    touch "$typing/done"
}

echo "booting $kernel in QEMU (log: $log)"
qemu_stderr="$(mktemp -t squire-qemu-stderr.XXXXXX)"
typing="$(mktemp -d -t squire-typing.XXXXXX)"
mkfifo "$typing/keys"
# Held open for reading and writing, so neither end waits for the other to
# open it, and QEMU never reads an end of file.
exec 3<>"$typing/keys"
: >"$log"
typist >&3 &
typist_pid=$!
status=0
# The serial console is QEMU's stdin and stdout (-nographic): keys from the
# typist, output to the log.
SQUIRE_CMDLINE="test-exit-after=$seconds -- $graphs" SQUIRE_IMAGE="$boot_image" \
    run_with_timeout "$timeout_s" "$root/tools/qemu-run.sh" "$kernel" -device virtio-rng-device <&3 >"$log" 2>"$qemu_stderr" || status=$?
touch "$typing/qemu-done"
wait "$typist_pid" || true
exec 3>&-
typed=no
[[ -e "$typing/done" ]] && typed=yes
rm -rf "$typing"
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
[[ "$typed" == yes ]] || fail "the typing did not get through before the kernel powered off"

# Lines (or the start of them) that must appear, in this order.
expected=(
    "hello from squire"
    "mmu: on"
    "heap: ok"
    "timer: 100 Hz"
    "wasm: loaded the compiler component"
    "wasm: compiled init ("
    "wasm: starting init"
    "[init] following system/boot.graph"
    "wasm: compiled pl011 ("
    "[init] started serial (restarts if it traps): console <- kernel, device <- kernel uart"
    "wasm: compiled shell ("
    "[init] started shell: console <- kernel, port <- serial"
    "[init] spawned shell"
    "[init] following system/demos.graph"
    "wasm: compiled hello ("
    "[init] started hello: console <- kernel"
    "[hello] hello from a WebAssembly component!"
    "[hello] hello, Squire!"
    "[hello] fib(90) = 2880067194370816120"
    "[init] hello finished"
    "wasm: compiled pong ("
    "wasm: compiled ping ("
    "[init] started pong, with no links"
    "[init] started ping: console <- kernel, clock <- kernel, pong <- pong"
    "[ping] pong echoed \"hello from ping\""
    "[ping] pong's counter: 40 + 2 = 42"
    "[ping] calls to pong, in ns per call"
    "[init] ping finished"
    "wasm: composing ping+pong on the device (fused links)"
    "wasm: compiled ping+pong ("
    "[init] started ping-fused: console <- kernel, clock <- kernel"
    "[ping-fused] pong echoed \"hello from ping\""
    "[ping-fused] pong's counter: 40 + 2 = 42"
    "[ping-fused] calls to pong, in ns per call"
    "[init] ping-fused finished"
    "wasm: compiled spinner ("
    "wasm: compiled beat ("
    "[init] started spinner-1: console <- kernel, clock <- kernel"
    "[init] started spinner-2: console <- kernel, clock <- kernel"
    "[init] spawned spinner-1"
    "[init] spawned spinner-2"
    "[init] started beat: console <- kernel, timer <- kernel"
    # Two loops at once inside beat: ticks every 300 ms, tocks every 500 ms.
    "[beat] tick 1"
    "[beat] tock 1"
    "[beat] tick 2"
    "[beat] tick 3"
    "[beat] tock 2"
    "[beat] tick 4"
    "[beat] 4 ticks and 2 tocks, at the same time"
    "[init] beat finished"
    "[init] following system/tests/no-console.graph"
    "[init] line 6: cannot start hello: nothing is linked to its import squire:console/console@0.1.0"
    "[init] line 7: the instance hello did not start"
    # The same composition again: found in the compile cache (milestone 7).
    "[init] following system/tests/cache.graph"
    "wasm: composing ping+pong on the device (fused links)"
    "wasm: ping+pong ("
    # A virtio driver that misbehaves on purpose, on the second entropy
    # device: every attempt is refused, and the device is reset before a
    # buffer it had is freed.
    "[init] following system/tests/virtio.graph"
    "wasm: compiled rogue-driver ("
    "[init] started rogue (restarts if it traps): console <- kernel, device <- kernel virtio-rng-2"
    "[rogue] asking for indirect descriptors: feature bit 28 is the kernel's, not the driver's (0 to 23)"
    "[rogue] asking for virtio 1.0: feature bit 32 is the kernel's, not the driver's (0 to 23)"
    "[rogue] asking for device feature 0: the device does not offer feature bit 0"
    "[rogue] read 64 bytes of entropy through the queue"
    "[rogue] allocated 16 buffers of 64 KiB, then: a driver's buffers come to at most 1024 KiB"
    "[rogue] asking the device to write 4096 bytes into a 16-byte buffer"
    "wasm: reset virtio-rng-2 as its driver went (requests in flight: 0)"
    "wasm: rogue trapped: rogue submitted a bad chain: part 0 of the chain uses 4096 bytes of a 16-byte buffer (1 to its size)"
    "wasm: restarted rogue (1 of at most 5 restarts a minute)"
    "[rogue] reading a buffer the device has, through its old handle"
    "wasm: reset virtio-rng-2 as its driver went (requests in flight: 1)"
    "wasm: rogue trapped: unknown handle index"
    "wasm: restarted rogue (2 of at most 5 restarts a minute)"
    "[rogue] trapping while the device has a buffer"
    "wasm: reset virtio-rng-2 as its driver went (requests in flight: 1)"
    "wasm: restarted rogue (3 of at most 5 restarts a minute)"
    "[rogue] read 64 bytes of entropy through the queue"
    "[init] line 22: cannot start rogue-2: cannot link squire:virtio/device@0.1.0: the device virtio-rng has a driver already"
    "[init] line 27: cannot start rogue-3: uart provides squire:hw/device@0.1.0, not squire:virtio/device@0.1.0"
    # A component that uses the GC proposal: Winch cannot compile it, so
    # Cranelift does. Its objects outlive collections and moves, and a
    # second instance that keeps everything alive traps when its GC heap
    # reaches the store's memory limit.
    "[init] following system/tests/gc.graph"
    "wasm: Winch cannot compile gc ("
    "wasm: compiled gc ("
    "[init] started gc: console <- kernel"
    "[gc] kept the list 1..1000 through a million cells of garbage: it sums to 500500"
    "[gc] and 256 lists of up to 255 cells, in an array: they sum to 2796160"
    "[gc] shapes: 3, areas by call_ref: 54, circles: 1; i31ref: -42; nulls: 1; others: 1"
    "[gc] exceptions: check(5) returned 5, check(-7) threw -7"
    "[init] gc finished"
    "[init] started gc-hog: console <- kernel"
    "[gc-hog] keeping 64 KiB arrays alive until the GC heap is full"
    "wasm: gc-hog trapped: GC heap out of memory: "
    "[init] line 15: gc-hog failed: trapped: GC heap out of memory: "
    "wasm: init failed: 8 steps failed"
    "wasm: compiled 12 components, found 1 in the compile cache"
    # help
    "commands:"
    "  echo TEXT    print TEXT"
    # echo, typed with a typo and a backspace
    "hello, squire"
    # random: 40 bytes from the entropy driver, through its virtqueue
    "[rng] virtio-rng driver ready (a queue of 4)"
    # a line erased with Ctrl-U, then an unknown command
    "unknown command: unknown (try help)"
    # Ctrl-\: the driver traps, the kernel restarts it, the shell carries on
    "[serial] Ctrl-\\ typed: trapping on purpose"
    "wasm: serial trapped: "
    "wasm: restarted serial (1 of at most 5 restarts a minute), running "
    "[shell] lost the serial port, trying again: serial trapped: "
    "[serial] PL011 driver ready"
    "still here"
)
expected+=("tick ${seconds}s (" "test run complete")
line=0
for pattern in "${expected[@]}"; do
    found=$(tr -d '\r' <"$log" | tail -n "+$((line + 1))" | grep -n -m1 -F -- "$pattern" | cut -d: -f1 || true)
    [[ -n "$found" ]] || fail "expected \"$pattern\" in the output (in order)"
    line=$((line + found))
done

serial=$(tr -d '\r' <"$log")
# Every call was timed over both kinds of link.
for app in ping ping-fused; do
    for row in "local call (baseline)" "pong.nop" "counter.add" "new counter + drop" "echo, 16 B string" "echo, 4 KiB string"; do
        grep -qE "^\[$app\]   ${row//[().+]/.} +[0-9]+\$" <<<"$serial" ||
            fail "expected a timing for \"$row\" from $app"
    done
done
# Without its console link, hello printed nothing: its greeting appears
# once, from demos.graph. Init compiled it once for both graphs.
[[ $(grep -cF "[hello] hello, Squire!" <<<"$serial") -eq 1 ]] ||
    fail "hello greeted without a console link"
[[ $(grep -cF "wasm: compiled hello (" <<<"$serial") -eq 1 ]] ||
    fail "hello was compiled more than once"
# The compiler ran as native code, and ping+pong, composed twice, was
# compiled once: the second time came from the compile cache.
grep -qE "^wasm: loaded the compiler component \([0-9]+ KiB of native aarch64 code\)" <<<"$serial" ||
    fail "expected the native compiler"
# Everything was compiled with Winch first but the GC component, which
# Winch cannot compile, and the driver again with Cranelift in the
# background (the shell too, if there was time).
compiled=$(grep -cE "^wasm: compiled [^ ]+ \([0-9]+ bytes\) to " <<<"$serial" || true)
baseline=$(grep -cE "^wasm: compiled [^ ]+ \([0-9]+ bytes\) to baseline \(Winch\) code on the device in " <<<"$serial" || true)
((compiled == 12 && baseline == 11)) || fail "expected 11 of 12 components compiled to baseline code, got $baseline of $compiled"
grep -qE "^wasm: compiled gc \([0-9]+ bytes\) to optimized \(Cranelift\) code on the device in " <<<"$serial" ||
    fail "expected the GC component compiled with Cranelift"
grep -qiE "^wasm: Winch cannot compile gc \(.*\bgc\b" <<<"$serial" ||
    fail "expected Winch to refuse the GC component for its GC"
grep -qE "^wasm: optimized pl011 in the background in [0-9]+ ms" <<<"$serial" ||
    fail "expected the driver to be optimized in the background"
[[ $(grep -cF "wasm: compiled ping+pong (" <<<"$serial") -eq 1 ]] ||
    fail "ping+pong was compiled more than once"
grep -qE "^wasm: ping\+pong \([0-9]+ bytes\) is in the compile cache \([0-9a-f]{12}\)" <<<"$serial" ||
    fail "expected ping+pong from the compile cache"
# The milestone 6 check: with init done, both spinners kept counting, each
# printing a line about once a second, though neither ever waits. Their
# counts only go up.
after_init=$(sed -n '/^wasm: init failed: 8 steps failed$/,$p' <<<"$serial")
# The shell printed 40 random bytes, 32 to a line. Other tasks (the
# spinners, the background compiler) may log between the two lines.
sed -En '/^[0-9a-f]{64}$/,$p' <<<"$serial" | grep -qxE "[0-9a-f]{16}" ||
    fail "expected 40 random bytes from the shell's random command"
# The driver started (and once more after its restart), and the shell
# greeted.
has_line "[serial] PL011 driver ready" 2 || fail "expected the driver to start twice"
has_line "Squire shell. Type help for the commands." || fail "expected the shell's greeting"
# The shell's lines came out whole: the kernel's lines do not cut into
# them.
for shell_line in "hello, squire" "still here" "unknown command: unknown (try help)"; do
    has_line "$shell_line" || fail "expected the shell's line \"$shell_line\" whole"
done
# The driver trapped once and was restarted once.
[[ $(grep -c "^wasm: restarted serial " <<<"$serial") -eq 1 ]] || fail "expected one restart of the driver"
# The rogue driver's buffer was in flight when it trapped on purpose (the
# kernel counts what the driver has not taken back), and the kernel reset
# the device before the trap was even reported.
grep -B1 -F "wasm: rogue trapped: wasm trap: wasm \`unreachable\` instruction executed" <<<"$serial" |
    grep -qxF "wasm: reset virtio-rng-2 as its driver went (requests in flight: 1)" ||
    fail "expected the rogue driver's buffer in flight when it trapped"
for spinner in spinner-1 spinner-2; do
    rounds=$(sed -n "s/^\[$spinner\] [0-9]* s: \([0-9]*\) rounds\$/\1/p" <<<"$after_init")
    lines=$(grep -c . <<<"$rounds" || true)
    ((lines >= seconds - 1)) ||
        fail "$spinner made progress $lines times in the ${seconds}s after init, expected at least $((seconds - 1))"
    sort -n -c <<<"$rounds" 2>/dev/null || fail "$spinner's count went down"
done
# And the kernel counted preemptions while it ran.
grep -qE "^tick ${seconds}s \([0-9]+ timer interrupts, [1-9][0-9]* preemptions\)\$" <<<"$serial" ||
    fail "expected preemptions in the last tick line"
# Nothing failed but what the test graph makes fail. (That Winch cannot
# compile the GC component was checked above.)
failures=$(grep -E "^(wasm: |\[init\] ).*(cannot|failed|trapped|did not)" <<<"$serial" |
    grep -vF "wasm: Winch cannot compile gc (" || true)
expected_failures="[init] line 6: cannot start hello: nothing is linked to its import squire:console/console@0.1.0
[init] line 7: the instance hello did not start
wasm: rogue trapped: rogue submitted a bad chain: part 0 of the chain uses 4096 bytes of a 16-byte buffer (1 to its size)
[init] line 15: rogue failed: trapped: rogue submitted a bad chain: part 0 of the chain uses 4096 bytes of a 16-byte buffer (1 to its size)
wasm: rogue trapped: unknown handle index 2
[init] line 16: rogue failed: trapped: unknown handle index 2
wasm: rogue trapped: wasm trap: wasm \`unreachable\` instruction executed
[init] line 17: rogue failed: trapped: wasm trap: wasm \`unreachable\` instruction executed
[init] line 22: cannot start rogue-2: cannot link squire:virtio/device@0.1.0: the device virtio-rng has a driver already
[init] line 27: cannot start rogue-3: uart provides squire:hw/device@0.1.0, not squire:virtio/device@0.1.0
wasm: gc-hog trapped: GC heap out of memory: no capacity for allocation of 131112 bytes
[init] line 15: gc-hog failed: trapped: GC heap out of memory: no capacity for allocation of 131112 bytes
wasm: init failed: 8 steps failed
wasm: serial trapped: wasm trap: wasm \`unreachable\` instruction executed"
[[ "$failures" == "$expected_failures" ]] || fail "unexpected failures:
$failures"

echo "PASS: kernel booted; the native compiler compiled each component once to Winch's code (ping+pong the second time came from the compile cache) and the driver again to Cranelift's in the background; init ran hello, linked ping to pong both ways and timed the calls, ran beat's two timers at once, could not start hello without its console link; a rogue virtio driver was refused every way it tried to misuse DMA, and the device was reset under a buffer it had; a component using WebAssembly GC ran on Cranelift's code, its objects outliving collections, and one that filled its GC heap trapped at its memory limit; typing reached the shell through the driver component, which trapped in Winch's code on Ctrl-\\ and was restarted while the shell carried on, and the shell read entropy through the virtio-rng driver; two endless spinners both made progress for ${seconds}s after init, and the kernel powered off"
