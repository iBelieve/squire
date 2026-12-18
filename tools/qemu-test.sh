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
# its console link: init cannot start it, so it cannot log. Last,
# system/tests/cache.graph composes ping with pong again, which the kernel
# finds in its compile cache rather than compiling it twice (milestone 7).
# Everything is compiled to native code with Winch first; components that
# start are compiled again with Cranelift in the background.
#
# With init done, the kernel counts seconds while the spinners keep running:
# both must keep making progress, which only the timer preempting them
# allows (milestone 6). Meanwhile the test types into the serial console:
# commands for the shell, then Ctrl-\, which makes the driver trap. It
# traps in Winch's code (it started before its optimized code was ready),
# which raises traps by faulting, so the kernel hands the fault to
# Wasmtime. The kernel restarts the driver (with Cranelift's code if that is
# ready by then), the shell carries on, and the next command works
# (milestone 8). The background compiler shares the CPU with the spinners,
# so the test runs long enough after init for it to optimize the driver.
# The kernel powers off by itself after that (`test-exit-after`), and on
# panic.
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
# Compiling nine components on the device takes about 10 seconds with Winch
# (20 to Pulley, 3 to 4 minutes with the compiler on Pulley too), and CI
# runners can be 2.5 times slower than that.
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
test_graphs=(system/tests/no-console.graph system/tests/cache.graph)
# The driver and the shell first: compiling them is quicker before the
# demos' spinners share the CPU.
graphs="system/boot.graph system/demos.graph ${test_graphs[*]}"
image_files=()
for graph in "${test_graphs[@]}"; do
    image_files+=("$graph=$root/$graph")
done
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

# Type at the serial console: the shell's commands, and Ctrl-\ to crash
# the driver. Each step waits for the one before to show. Writes
# $typing/done when it is through.
typist() {
    wait_for_line "wasm: init failed: 2 steps failed" || return 0
    printf 'help\r'
    wait_for_line "  echo TEXT    print TEXT" || return 0
    printf 'ech\x7fho hello,  squire\r'
    wait_for_line "hello, squire" || return 0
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
    run_with_timeout "$timeout_s" "$root/tools/qemu-run.sh" "$kernel" <&3 >"$log" 2>"$qemu_stderr" || status=$?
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
    "wasm: init failed: 2 steps failed"
    "wasm: compiled 9 components, found 1 in the compile cache"
    # help
    "commands:"
    "  echo TEXT    print TEXT"
    # echo, typed with a typo and a backspace
    "hello, squire"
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
# Everything was compiled with Winch first, and the driver again with
# Cranelift in the background (the shell too, if there was time).
compiled=$(grep -cE "^wasm: compiled [^ ]+ \([0-9]+ bytes\) to " <<<"$serial" || true)
baseline=$(grep -cE "^wasm: compiled [^ ]+ \([0-9]+ bytes\) to baseline \(Winch\) code on the device in " <<<"$serial" || true)
((compiled == 9 && baseline == 9)) || fail "expected 9 components compiled to baseline code, got $baseline of $compiled"
grep -qE "^wasm: optimized pl011 in the background in [0-9]+ ms" <<<"$serial" ||
    fail "expected the driver to be optimized in the background"
[[ $(grep -cF "wasm: compiled ping+pong (" <<<"$serial") -eq 1 ]] ||
    fail "ping+pong was compiled more than once"
grep -qE "^wasm: ping\+pong \([0-9]+ bytes\) is in the compile cache \([0-9a-f]{12}\)" <<<"$serial" ||
    fail "expected ping+pong from the compile cache"
# The milestone 6 check: with init done, both spinners kept counting, each
# printing a line about once a second, though neither ever waits. Their
# counts only go up.
after_init=$(sed -n '/^wasm: init failed: 2 steps failed$/,$p' <<<"$serial")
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
# Nothing failed but what the test graph makes fail.
failures=$(grep -E "^(wasm: |\[init\] ).*(cannot|failed|trapped|did not)" <<<"$serial" || true)
expected_failures="[init] line 6: cannot start hello: nothing is linked to its import squire:console/console@0.1.0
[init] line 7: the instance hello did not start
wasm: init failed: 2 steps failed
wasm: serial trapped: wasm trap: wasm \`unreachable\` instruction executed"
[[ "$failures" == "$expected_failures" ]] || fail "unexpected failures:
$failures"

echo "PASS: kernel booted; the native compiler compiled each component once to Winch's code (ping+pong the second time came from the compile cache) and the driver again to Cranelift's in the background; init ran hello, linked ping to pong both ways and timed the calls, ran beat's two timers at once, could not start hello without its console link; typing reached the shell through the driver component, which trapped in Winch's code on Ctrl-\\ and was restarted while the shell carried on; two endless spinners both made progress for ${seconds}s after init, and the kernel powered off"
