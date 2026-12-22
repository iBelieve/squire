#!/usr/bin/env bash
# End-to-end test: build the kernel and the boot image, boot them in QEMU,
# type into it and check the serial output. It boots four machines at the
# same time, all but the last with a disk of its own. On each, init follows
# system/boot.graph (the drivers, the store, the network and the shell),
# and then:
#
# - shell: system/tests/ts.graph, two TypeScript apps, each composed with
#   the WASI adapter, that run on one copy of SpiderMonkey, a shared module
#   the boot image has precompiled. Then the test types into the serial
#   console: commands for the shell (one reads entropy through the
#   virtio-rng driver, one fetches from a host the shell was not granted,
#   three use the to-do service), a session with the Squire language's
#   REPL, and Ctrl-\, which makes the serial driver trap: the kernel
#   restarts it, and the shell carries on. It saves files and reverts one,
#   runs hello.wasm from the disk, spawns spinner.wasm and stops it, and
#   compiles fib.sq with `squire build` and runs it. Then the same disk
#   boots again: the file saved in the first boot is there, and what the
#   device compiled comes from the compile cache on the disk.
# - demos: system/demos.graph. hello greets the argument the graph gives it;
#   ping calls a shared pong instance over kernel links, then a copy of
#   itself composed with pong on the device (fused links), timing its calls
#   both ways; two spinners loop forever in tasks of their own, never
#   waiting, and beat waits on the timer twice at once inside one component.
#   Then no-console.graph, the same hello without its console link, which
#   init cannot start, and cache.graph, which composes ping with pong again:
#   the kernel finds it in its compile cache. With init done, both spinners
#   must keep making progress, which only the timer preempting them allows,
#   and the shell must answer meanwhile. This machine is apart because the
#   spinners slow down everything else on it.
# - tests: virtio.graph runs a virtio driver that misbehaves on purpose, on
#   a second entropy device: the kernel refuses everything it tries, and
#   resets the device before freeing a buffer the device had; it also
#   refuses to link the entropy driver to a network card. net.graph is the
#   network end to end without the internet: on a second network card, a
#   stack, an egress and an HTTP instance of their own fetch a page over TLS
#   from a DNS and an HTTPS server this script runs on the host
#   (tools/net-test-server.py), with a certificate from a root made for the
#   test; a host with the wrong certificate and one that was never granted
#   are refused, the latter before it is even looked up. gc.graph runs a
#   component that uses the WebAssembly GC proposal (system/tests/gc.wat):
#   its objects outlive garbage collections, and a second instance that
#   keeps everything alive traps when its GC heap reaches its store's memory
#   limit. In squire.graph, a console app uses the to-do service, both
#   written in Squire, and another calls a service that waits on the timer,
#   several calls at once, until the service traps. crash.graph runs a component that traps on purpose in
#   Winch's code, three ways (system/tests/crash.wat): Winch's code raises
#   traps by faulting, so the kernel hands each fault to Wasmtime, which
#   reports the trap the instruction raised. A GPU's driver that misbehaves
#   on purpose, on a second GPU, is refused 3D and trapped when it makes its
#   own attach request. Meanwhile the test works the windows the compositor
#   shows on the test's GPU, with QEMU's tablet and keyboard, over QMP
#   (tools/qmp.py): it clicks counter's button twice, tabs to its text field
#   and types a name, draws a black line on sketch's canvas, clicks its Red
#   button and draws a red line. Then it saves the screen and checks its
#   pixels: the lines, the paper, the title bars, the name in the field.
# - bare: a machine with no network card and no disk. Init leaves their
#   drivers out, the shell starts all the same, and `fetch` and `ls` say what
#   is missing.
#
# Init and the services boot.graph starts come precompiled in the boot image
# (Cranelift's code, compiled on the host); everything else is compiled on
# the device, with Winch first, and components that start are compiled again
# with Cranelift in the background. Winch cannot compile GC code, so the GC
# component and the components written in Squire get Cranelift's code from
# the start.
#
# When a machine is through, the test presses its power button (QMP's
# system_powerdown), and the kernel powers off as soon as the work in the
# background is done: what it optimized is on disk. It also powers off on
# panic, and by itself after `test-exit-after` seconds, which is only a
# limit. After QEMU powers off, e2fsck checks the disk (and, with
# SQUIRE_TEST_MOUNT=1 and sudo, Linux mounts the shell machine's and checks
# the saved file's blob).
#
#   tools/qemu-test.sh [--debug]
#
# Environment:
#   SQUIRE_TEST_SECONDS  seconds after init before the kernel powers off,
#                        if the power button has not been pressed by then
#                        (default: 360; 600 with --debug)
#   SQUIRE_TEST_TIMEOUT  seconds before giving up on QEMU (default: 600;
#                        1800 with --debug)
#   SQUIRE_TEST_LOG      where to keep the shell machine's serial log
#                        (default: a temp file); the others' go next to it
#                        (.demos, .tests, .bare, and .second for the
#                        second boot)
#   SQUIRE_TEST_MOUNT=1  also mount the disk with Linux (needs sudo)
set -euo pipefail

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
profile=release
if [[ "${1:-}" == "--debug" ]]; then
    profile=debug
fi
# Only limits, for a run that gets stuck: the test presses the power button
# when a machine is through.
if [[ "$profile" == debug ]]; then
    seconds="${SQUIRE_TEST_SECONDS:-600}"
    timeout_s="${SQUIRE_TEST_TIMEOUT:-1800}"
else
    seconds="${SQUIRE_TEST_SECONDS:-360}"
    timeout_s="${SQUIRE_TEST_TIMEOUT:-600}"
fi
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

# The network test's far end: a root and a certificate for squire.test made
# for this run, and the DNS and HTTPS servers, on the host's loopback.
net="$(mktemp -d -t squire-net.XXXXXX)"
server_pid=
cleanup() {
    [[ -n "$server_pid" ]] && kill "$server_pid" 2>/dev/null
    rm -rf "$net"
}
trap cleanup EXIT
cat >"$net/root.cnf" <<'CNF'
[req]
distinguished_name = dn
prompt = no
x509_extensions = ext
[dn]
CN = Squire network test root
[ext]
basicConstraints = critical,CA:TRUE
keyUsage = critical,keyCertSign
subjectKeyIdentifier = hash
CNF
cat >"$net/server.cnf" <<'CNF'
[req]
distinguished_name = dn
prompt = no
[dn]
CN = squire.test
[ext]
subjectAltName = DNS:squire.test
basicConstraints = critical,CA:FALSE
keyUsage = critical,digitalSignature
extendedKeyUsage = serverAuth
CNF
{
    openssl ecparam -name prime256v1 -genkey -noout -out "$net/root.key" &&
        openssl req -x509 -new -key "$net/root.key" -sha256 -days 2 -config "$net/root.cnf" -out "$net/root.pem" &&
        openssl ecparam -name prime256v1 -genkey -noout -out "$net/server.key" &&
        openssl req -new -key "$net/server.key" -config "$net/server.cnf" -out "$net/server.csr" &&
        openssl x509 -req -in "$net/server.csr" -CA "$net/root.pem" -CAkey "$net/root.key" -CAcreateserial \
            -sha256 -days 1 -extfile "$net/server.cnf" -extensions ext -out "$net/server.pem"
} >/dev/null 2>&1 || fail "openssl could not make the test certificates"
python3 "$root/tools/net-test-server.py" "$net/server.pem" "$net/server.key" "$net" &
server_pid=$!
for ((i = 0; i < 100; i++)); do
    [[ -s "$net/ports" ]] && break
    sleep 0.1
done
read -r https_port dns_port <"$net/ports" || fail "the network test's servers did not start"
test_root=$(openssl x509 -in "$net/root.pem" -outform DER | base64 | tr -d '\n')
long_body=$(printf 'x%.0s' {1..40000})
sed -e "s/@LONG_BODY@/$long_body/g" -e "s/@HTTPS_PORT@/$https_port/g" -e "s/@DNS_PORT@/$dns_port/g" -e "s|@TEST_ROOT@|$test_root|g" \
    "$root/system/tests/net.graph" >"$net/net.graph"

# The machines, booted at the same time, and what init follows on each. The
# demos have one to themselves: their spinners never stop, and slow down
# everything that shares a CPU with them.
shell_graphs="system/boot.graph system/tests/ts.graph"
demos_graphs="system/boot.graph system/demos.graph system/tests/no-console.graph system/tests/cache.graph"
tests_graphs="system/boot.graph system/tests/virtio.graph system/tests/net.graph system/tests/gc.graph system/tests/squire.graph system/tests/crash.graph"
image_files=()
for graph in $shell_graphs $demos_graphs $tests_graphs; do
    case "$graph" in
    # In every image.
    system/boot.graph | system/demos.graph) ;;
    system/tests/net.graph) image_files+=("$graph=$net/net.graph") ;;
    *) image_files+=("$graph=$root/$graph") ;;
    esac
done
image_files+=("system/tests/gc.wasm=$root/system/tests/gc.wat" "system/tests/crash.wasm=$root/system/tests/crash.wat")
image_files+=("system/tests/todo-client.wasm=$root/system/tests/todo-client.sq")
image_files+=("system/tests/alarm.wasm=$root/system/tests/alarm.sq" "system/tests/alarm-client.wasm=$root/system/tests/alarm-client.sq")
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

# Press the machine's power button through QEMU's QMP socket: the kernel
# powers off once the work in the background is done. If that fails, the
# kernel still powers off after `test-exit-after`, only later.
press_power_button() {
    python3 - "$typing/qmp.sock" <<'PY' >/dev/null || echo "could not press the power button (QMP)" >&2
import json, socket, sys

qmp = socket.socket(socket.AF_UNIX)
qmp.connect(sys.argv[1])
replies = qmp.makefile("rw")
replies.readline()  # QEMU's greeting
for command in ("qmp_capabilities", "system_powerdown"):
    replies.write(json.dumps({"execute": command}) + "\n")
    replies.flush()
    while True:  # skip events until the reply
        reply = json.loads(replies.readline())
        if "error" in reply:
            sys.exit(f"{command}: {reply['error']}")
        if "return" in reply:
            break
PY
}

# Type at the serial console: the shell's commands, and Ctrl-\ to crash
# the driver. Each step waits for the one before to show. Writes
# $typing/done when it is through, and presses the power button.
shell_typist() {
    wait_for_line "wasm: init finished" || return 0
    printf 'help\r'
    wait_for_line "  echo TEXT         print TEXT" || return 0
    printf 'ech\x7fho hello,  squire\r'
    wait_for_line "hello, squire" || return 0
    printf 'random 40\r'
    wait_for_match "^[0-9a-f]{16}\$" || return 0
    printf 'oops\x15unknown\r'
    wait_for_line "unknown command: unknown (try help)" || return 0
    printf 'fetch https://not-granted.test/\r'
    wait_for_line "fetch: not-granted.test is not granted" || return 0
    # The to-do service, written in Squire.
    printf 'todo add write a service in Squire\r'
    wait_for_line "[ ] 1 write a service in Squire" || return 0
    printf 'todo done 1\r'
    wait_for_line "[x] 1 write a service in Squire" || return 0
    printf 'todo done 7\r'
    wait_for_line "todo: there is no item 7" || return 0
    # The Squire language's REPL: a function typed over three lines, then
    # called through the prelude's Iter map; a type error caught before
    # anything runs; endless recursion stopped before the stack runs out.
    # Then data types, and a class whose object changes.
    printf 'squire\r'
    wait_for_line "Squire language. :help for help, :quit to go back to the shell." || return 0
    printf 'fn fib(n: Int) -> Int {\r'
    printf '  if n < 2 { n } else { fib(n - 1) + fib(n - 2) }\r'
    printf '}\r'
    wait_for_line "fib : fn(Int) -> Int" || return 0
    printf '[1, 2, 3].iter().map(fn(x) { fib(x + 10) }).to_list()\r'
    wait_for_line "[89, 144, 233] : List<Int>" || return 0
    printf 'fib("x")\r'
    wait_for_line "type error: argument 1 of fib should be Int, not Str" || return 0
    printf 'fn deep(n: Int) -> Int { 1 + deep(n + 1) }\r'
    wait_for_line "deep : fn(Int) -> Int" || return 0
    printf 'deep(0)\r'
    wait_for_match "^error: nested too deeply: is there endless recursion\\? \\(in deep line 1" || return 0
    # A small address book: a record, an Option instead of nil, a match.
    printf 'record P { name: Str, mail: Option<Str> }\r'
    wait_for_line "record P" || return 0
    printf 'let ps = [P { name: "Ada", mail: Some("a@x") }, P { name: "Al", mail: None }]\r'
    wait_for_line "ps : List<P>" || return 0
    printf 'ps.iter().map(fn(p) { match p.mail { Some(m) => m, None => "{p.name}: none" } }).to_list()\r'
    wait_for_line '["a@x", "Al: none"] : List<Str>' || return 0
    # Sized integers and Bytes: a UDP header decoded into a record, and
    # a U8 that overflows.
    printf 'record Udp { src: U16, dst: U16, len: U16 }\r'
    wait_for_line "record Udp" || return 0
    printf 'fn udp(b: Bytes) -> Udp { Udp { src: b.u16_be(0), dst: b.u16_be(2), len: b.u16_be(4) } }\r'
    wait_for_line "udp : fn(Bytes) -> Udp" || return 0
    printf 'udp(bytes([0x30, 0x39, 0x00, 0x35, 0x00, 0x08]))\r'
    wait_for_line "Udp { src: 12345, dst: 53, len: 8 } : Udp" || return 0
    printf 'u8(255) + 1\r'
    wait_for_line "error: U8 overflow in +" || return 0
    # A trait, an impl of it, and generic code bounded by it.
    printf 'trait Hi { fn hi(self) -> Str }\r'
    wait_for_line "trait Hi" || return 0
    printf 'impl Hi for P { fn hi(self) -> Str { "hi {self.name}" } }\r'
    wait_for_line "impl Hi for P" || return 0
    printf 'fn his<T: Hi>(xs: List<T>) -> Str { xs.iter().map(fn(x) { x.hi() }).to_list().join(", ") }\r'
    wait_for_line "his : fn<T: Hi>(List<T>) -> Str" || return 0
    printf 'his(ps)\r'
    wait_for_line '"hi Ada, hi Al" : Str' || return 0
    printf 'class C { var n: Int }\r'
    wait_for_line "class C" || return 0
    printf 'fn C.up(self) { self.n += 1 }\r'
    wait_for_line "C.up : fn(C)" || return 0
    printf 'let c = C { n: 1 }; c.up(); c.n\r'
    wait_for_line "2 : Int" || return 0
    # A resource: its drop method runs when its owner's block ends.
    printf 'resource R { n: Int }\r'
    wait_for_line "resource R" || return 0
    printf 'fn R.drop(self) { print("bye {self.n}") }\r'
    wait_for_line "R.drop : fn(R)" || return 0
    printf '{ let r = R { n: 7 }; r.n + 1 }\r'
    wait_for_line "bye 7" || return 0
    wait_for_line "8 : Int" || return 0
    printf ':quit\r'
    printf 'echo back in the shell\r'
    wait_for_line "back in the shell" || return 0
    printf '\x1c'
    wait_for_line "[pl011] PL011 driver ready" 2 || return 0
    printf 'echo still here\r'
    wait_for_line "still here" || return 0
    # Storage: the shell starts in the user's zone.
    printf 'ls\r'
    wait_for_match "^readme\\.txt +562 bytes  v1\$" || return 0
    printf 'cat readme.txt\r'
    wait_for_line "This is Squire's disk: an ext4 file system with Squire's store on it." || return 0
    printf 'write note.txt first\r'
    wait_for_line "saved note.txt version 1" || return 0
    printf 'write note.txt second\r'
    wait_for_line "saved note.txt version 2" || return 0
    printf 'cat note.txt\r'
    wait_for_line "second" || return 0
    printf 'revert note.txt 1\r'
    wait_for_line "note.txt version 3 is version 1 again" || return 0
    printf 'versions note.txt\r'
    wait_for_line "labels: private" || return 0
    printf 'revert note.txt x\r'
    wait_for_line "revert: not a version number: x" || return 0
    # Folders: a file moved into one, and both removed.
    printf 'mkdir box\r'
    printf 'write draft.txt a draft\r'
    printf 'mv draft.txt box/moved.txt\r'
    printf 'cd box\r'
    printf 'ls\r'
    wait_for_match "^moved\\.txt +7 bytes  v1\$" || return 0
    printf 'rm moved.txt\r'
    printf 'cd ..\r'
    printf 'rm box\r'
    printf 'cd box\r'
    wait_for_match "^cd: .*box" || return 0
    printf 'zone system\r'
    printf 'cd ..\r'
    wait_for_line "cd: this is the top of the zone" || return 0
    printf 'zone user\r'
    # Ctrl-C cancels the line, and uptime counts hours, minutes and seconds.
    printf 'cancelled\x03uptime\r'
    wait_for_match "^up 0:[0-9]{2}:[0-9]{2}\$" || return 0
    # Components from the disk, while the system runs.
    printf 'cd apps\r'
    printf 'run hello.wasm disk\r'
    wait_for_line "hello finished" || return 0
    printf 'spawn spinner.wasm\r'
    wait_for_line "spinner runs in the background: stop spinner stops it" || return 0
    printf 'ps\r'
    wait_for_match "^spinner +spinner +running, started here\$" || return 0
    wait_for_match "^\\[spinner\\] 1 s: [0-9]+ rounds\$" || return 0
    printf 'stop spinner\r'
    wait_for_line "wasm: stopped spinner" || return 0
    # A Squire program compiled on the device, by the language component,
    # to a WebAssembly GC component, which the shell then runs.
    printf 'cd ..\r'
    printf 'squire build fib.sq\r'
    wait_for_match "^built fib\\.wasm version 1 \\([0-9]+ KiB\\) in [0-9]+ ms: run fib\\.wasm runs it\$" || return 0
    printf 'run fib.wasm\r'
    wait_for_line "fib finished" || return 0
    touch "$typing/done"
    press_power_button
}

# On the demos' machine, the shell answers while the spinners keep the CPU
# busy, and they get to print a few more lines each.
demos_typist() {
    local lines
    wait_for_match "^wasm: init failed: " || return 0
    lines=$(grep -c "^\[spinner-2\] " "$log" || true)
    printf 'echo typed under load\r'
    wait_for_line "typed under load" || return 0
    until [[ $(grep -c "^\[spinner-2\] " "$log" || true) -ge $((lines + 5)) ]]; do
        [[ -e "$typing/qemu-done" ]] && return 0
        sleep 0.1
    done
    touch "$typing/done"
    press_power_button
}

# On the tests' machine there is nothing to type, but the painter works
# the windows meanwhile.
tests_typist() {
    painter </dev/null >"$typing/painter.log" 2>&1 &
    wait_for_match "^wasm: init failed: " || return 0
    until [[ -e "$typing/painted" ]]; do
        [[ -e "$typing/qemu-done" ]] && return 0
        sleep 0.1
    done
    touch "$typing/done"
    press_power_button
}

# Where the compositor put the content of the window titled $1, from its
# log line: "X Y".
content_corner() {
    tr -d '\r' <"$log" |
        sed -nE "s/^\[compositor\] opened \"$1\", its content at \(([0-9]+), ([0-9]+)\)\$/\1 \2/p" | head -n 1
}

# Work the windows through QEMU's tablet and keyboard, from its QMP
# socket. A window's first node is at its content's corner, and the
# second of sketch's (its buttons) is under its 480x320 canvas, 8 pixels
# down. Then save the screen (the test's own GPU) next to the log, for
# the checks after QEMU powers off. Writes $typing/painted when it is
# through. Runs alongside the tests' typist, which waits for it.
painter() {
    local qmp=(python3 "$root/tools/qmp.py" "$typing/qmp.sock")
    wait_for_line "[sketch] ready: a 480x320 page" || return 0
    wait_for_line "[counter] ready" || return 0
    local sx sy cx cy
    read -r sx sy <<<"$(content_corner Sketch)"
    read -r cx cy <<<"$(content_corner Counter)"
    # Counter: "Add one" twice, then Tab to the name field, and a name.
    "${qmp[@]}" click $((cx + 10)) $((cy + 10)) || return 0
    wait_for_line "[counter] clicked 1 times" || return 0
    "${qmp[@]}" click $((cx + 10)) $((cy + 10)) || return 0
    wait_for_line "[counter] clicked 2 times" || return 0
    "${qmp[@]}" key tab || return 0
    "${qmp[@]}" type squire || return 0
    wait_for_line "[counter] hello, squire" || return 0
    # Sketch: a black line, Red, a red line.
    "${qmp[@]}" drag $((sx + 100)) $((sy + 100)) $((sx + 400)) $((sy + 100)) || return 0
    wait_for_match "^\[sketch\] stroke of [0-9]+ points, to \(400, 100\)\$" || return 0
    "${qmp[@]}" click $((sx + 80)) $((sy + 338)) || return 0
    wait_for_line "[sketch] ink red" || return 0
    "${qmp[@]}" drag $((sx + 100)) $((sy + 200)) $((sx + 400)) $((sy + 200)) || return 0
    wait_for_match "^\[sketch\] stroke of [0-9]+ points, to \(400, 200\)\$" || return 0
    # The canvas is painted after the stroke's events are handled.
    sleep 2
    "${qmp[@]}" screendump "$log.screen.ppm" test-gpu || return 0
    touch "$typing/painted"
}

bare_typist() {
    wait_for_line "Squire shell. Type help for the commands." || return 0
    printf 'fetch https://example.com/\r'
    wait_for_match "^fetch: .*virtio-net is not there: the machine has no virtio-net\$" || return 0
    printf 'ls\r'
    wait_for_line "ls: there is no storage" || return 0
    printf 'random 8\r'
    wait_for_match "^[0-9a-f]{16}\$" || return 0
    touch "$typing/done"
    press_power_button
}

# The second boot's typing: the file saved in the first boot is there, and
# hello.wasm runs from the disk again.
second_typist() {
    wait_for_line "Squire shell. Type help for the commands." || return 0
    printf 'cat note.txt\r'
    wait_for_line "first" || return 0
    printf 'cd apps\r'
    printf 'run hello.wasm again\r'
    wait_for_line "hello finished" || return 0
    touch "$typing/done"
    press_power_button
}

# Boot with the kernel command line $1, typing with the function $2 (into
# $log), and fail unless QEMU powered off with the typing done. Any more
# arguments go to QEMU.
boot() {
    local cmdline=$1 typist_fn=$2 status=0 typed=no typist_pid qemu_stderr
    shift 2
    echo "booting $kernel in QEMU (log: $log)"
    qemu_stderr="$(mktemp -t squire-qemu-stderr.XXXXXX)"
    typing="$(mktemp -d -t squire-typing.XXXXXX)"
    mkfifo "$typing/keys"
    # Held open for reading and writing, so neither end waits for the other
    # to open it, and QEMU never reads an end of file.
    exec 3<>"$typing/keys"
    : >"$log"
    "$typist_fn" >&3 &
    typist_pid=$!
    # The serial console is QEMU's stdin and stdout (-nographic): keys from
    # the typist, output to the log. The typist presses the power button
    # through QMP.
    SQUIRE_CMDLINE="$cmdline" SQUIRE_IMAGE="$boot_image" SQUIRE_DISK="$disk" \
        run_with_timeout "$timeout_s" "$root/tools/qemu-run.sh" "$kernel" \
        -qmp "unix:$typing/qmp.sock,server=on,wait=off" "$@" <&3 >"$log" 2>"$qemu_stderr" || status=$?
    touch "$typing/qemu-done"
    wait "$typist_pid" || true
    exec 3>&-
    [[ -e "$typing/done" ]] && typed=yes
    if [[ -s "$typing/painter.log" ]]; then
        echo "Painter output:"
        sed 's/^/  ! /' "$typing/painter.log"
    fi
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
}

# The disk is whole after QEMU powers off: e2fsck finds nothing to fix.
check_disk() {
    local e2fsck copy
    e2fsck=$(PATH="$PATH:/sbin:/usr/sbin:/opt/homebrew/opt/e2fsprogs/sbin:/usr/local/opt/e2fsprogs/sbin" command -v e2fsck) ||
        fail "e2fsck is needed to check the disk (install e2fsprogs)"
    # The power can go off in the middle of a change (the compile cache
    # saves in the background), leaving it in the journal: on a copy,
    # e2fsck recovers the journal first, as Linux would on mount, and then
    # checks the disk as recovered.
    copy="$log.disk"
    cp --sparse=always "$disk" "$copy"
    "$e2fsck" -y -E journal_only "$copy" >"$log.e2fsck" 2>&1 || {
        (($? <= 1)) || {
            sed 's/^/  ! /' "$log.e2fsck"
            fail "e2fsck could not recover the disk's journal"
        }
    }
    "$e2fsck" -fn "$copy" >"$log.e2fsck" 2>&1 || {
        sed 's/^/  ! /' "$log.e2fsck"
        fail "e2fsck found the disk damaged"
    }
    rm -f "$log.e2fsck" "$copy"
}

# Init and what system/boot.graph starts, which tools/build-image.sh has
# precompiled.
precompiled=(init)
while read -r name; do
    precompiled+=("$name")
done < <(sed -n 's/^component \(.*\) = .*/\1/p' "$root/system/boot.graph")

# What every machine prints first, in this order: the kernel starts, and init
# follows system/boot.graph.
expected_boot=(
    "hello from squire"
    "heap: ok"
    "timer: 100 Hz"
    "wasm: loaded the compiler component"
    "wasm: loaded ${#precompiled[@]} components precompiled in the boot image ("
    "wasm: init ("
    "wasm: starting init"
    "[init] following system/boot.graph"
    "wasm: virtio-blk ("
    # The block driver, written in Squire, sets its device up as it starts,
    # as the entropy driver below does.
    "[virtio-blk] virtio-blk driver ready: 256 MiB"
    "[init] started virtio-blk (restarts if it traps): console <- kernel, device <- kernel virtio-blk"
    "wasm: store ("
    "[init] started store (restarts if it traps): block-device <- virtio-blk, console <- kernel"
    "wasm: keeping compiled components on disk, through store"
    # The serial driver, written in Squire, sets the UART up as it starts:
    # its top-level code, which the kernel runs before init's step is done.
    "wasm: pl011 ("
    "[pl011] PL011 driver ready"
    "[init] started pl011 (restarts if it traps): console <- kernel, device <- kernel uart"
    "wasm: lang ("
    "[init] started lang (restarts if it traps), with no links"
    # The entropy driver, written in Squire, does the same.
    "[virtio-rng] virtio-rng driver ready (a queue of 4)"
    "[init] started virtio-rng (restarts if it traps): console <- kernel, device <- kernel virtio-rng"
    # The network: driver, stack, and the shell's egress, configured.
    "wasm: virtio-net ("
    "[virtio-net] virtio-net driver ready: MAC "
    "[init] started virtio-net (restarts if it traps): console <- kernel, device <- kernel virtio-net"
    "wasm: netstack ("
    "[init] started netstack (restarts if it traps): clock <- kernel, console <- kernel, entropy <- virtio-rng, link <- virtio-net"
    "wasm: egress ("
    "[init] started shell-egress: clock <- kernel, console <- kernel, entropy <- virtio-rng, sockets <- netstack, wall-clock <- kernel"
    "[shell-egress] configured: 4 grants, 0 extra roots, DNS from DHCP"
    "wasm: http ("
    "[init] started shell-http (restarts if it traps): clock <- kernel, egress <- shell-egress"
    # The to-do service, written in Squire.
    "wasm: todo ("
    "[init] started todo (restarts if it traps): console <- kernel"
    "wasm: shell ("
    "[init] started shell: clock <- kernel, compiler <- lang, console <- kernel, entropy <- virtio-rng, files <- store, http <- shell-http, launcher <- kernel, port <- pl011, repl <- lang, todos <- todo, zones <- store"
    "[init] spawned shell"
    # Graphics: the GPU's and the input devices' drivers and the compositor
    # (paint, in Rust, joined into it), and two apps with windows, in Squire.
    "wasm: virtio-gpu ("
    "[virtio-gpu] virtio-gpu driver ready: 1280x800"
    "[init] started virtio-gpu (restarts if it traps): console <- kernel, device <- kernel virtio-gpu"
    "wasm: virtio-input ("
    "[virtio-input] virtio-input driver ready: QEMU Virtio Tablet"
    "[init] started virtio-input (restarts if it traps): console <- kernel, first <- kernel virtio-input, second <- kernel virtio-input-2"
    "wasm: compositor ("
    "[compositor] showing windows on a 1280x800 screen"
    "[init] started compositor (restarts if it traps): console <- kernel, display <- virtio-gpu, keyboard <- virtio-input, pointer <- virtio-input"
    "wasm: sketch ("
    "[init] started sketch: console <- kernel, windows <- compositor"
    "[init] spawned sketch"
    "wasm: counter ("
    "[init] started counter: console <- kernel, windows <- compositor"
    "[init] spawned counter"
)

# Then, on the shell's machine: the TypeScript apps, and what is typed.
expected_shell=(
    # TypeScript (system/tests/ts.graph): each app composed with the WASI
    # adapter, and only that composition compiled, without SpiderMonkey,
    # which both import from the boot image, precompiled.
    "[init] following system/tests/ts.graph"
    "[rng-4] virtio-rng driver ready (a queue of 4)"
    "[init] started rng-4 (restarts if it traps): console <- kernel, device <- kernel virtio-rng-4"
    "wasm: compiled pong ("
    "[init] started ts-pong, with no links"
    "wasm: composing ts-hello+wasi on the device (fused links)"
    "wasm: compiled ts-hello+wasi ("
    "wasm: instantiated ts-hello in "
    "[init] started ts-hello: console <- kernel, clock <- kernel, timer <- kernel, wall-clock <- kernel, entropy <- rng-4, pong <- ts-pong"
    "[ts-hello] hello, TypeScript, from TypeScript: waited "
    "[ts-hello] the counter was dropped at the end of its block (using)"
    "[init] ts-hello finished"
    "wasm: composing ts-greet+wasi on the device (fused links)"
    "wasm: compiled ts-greet+wasi ("
    "wasm: instantiated ts-greet in "
    "[init] started ts-greet: console <- kernel, clock <- kernel, timer <- kernel, wall-clock <- kernel, entropy <- rng-4"
    "[ts-greet] hello, TypeScript; bonjour, TypeScript; こんにちは, TypeScript (3 languages, from the snapshot)"
    "[init] ts-greet finished"
    "wasm: init finished"
    # help
    "commands:"
    "  echo TEXT         print TEXT"
    # echo, typed with a typo and a backspace
    "hello, squire"
    # a line erased with Ctrl-U, then an unknown command
    "unknown command: unknown (try help)"
    # fetch from a host the shell's egress was not granted
    "fetch: not-granted.test is not granted"
    # the to-do service, written in Squire
    "[todo] added item 1"
    "[ ] 1 write a service in Squire"
    "[x] 1 write a service in Squire"
    "todo: there is no item 7"
    # the Squire language's REPL
    "Squire language. :help for help, :quit to go back to the shell."
    "fib : fn(Int) -> Int"
    "[89, 144, 233] : List<Int>"
    "type error: argument 1 of fib should be Int, not Str"
    "deep : fn(Int) -> Int"
    "error: nested too deeply: is there endless recursion? (in deep line 1"
    "record P"
    "ps : List<P>"
    '["a@x", "Al: none"] : List<Str>'
    "record Udp"
    "udp : fn(Bytes) -> Udp"
    "Udp { src: 12345, dst: 53, len: 8 } : Udp"
    "error: U8 overflow in +"
    "trait Hi"
    "impl Hi for P"
    "his : fn<T: Hi>(List<T>) -> Str"
    '"hi Ada, hi Al" : Str'
    "back in the shell"
    # Ctrl-\: the driver traps, the kernel restarts it, the shell carries on
    "[pl011] read: error: assert: Ctrl-\\ typed"
    "wasm: pl011 trapped: "
    "[pl011] PL011 driver ready"
    "wasm: restarted pl011 (1 of at most 5 restarts a minute), running "
    "[shell] lost the serial port, trying again: pl011 trapped: "
    "still here"
    # storage
    "This is Squire's disk: an ext4 file system with Squire's store on it."
    "saved note.txt version 1"
    "saved note.txt version 2"
    "note.txt version 3 is version 1 again"
    "labels: private"
    "v1            5 bytes  a7937b64b8caa58f"
    "v2            6 bytes  16367aacb67a4a01"
    "v3            5 bytes  a7937b64b8caa58f"
    # hello.wasm from the disk
    "wasm: compiled hello ("
    "[hello] hello, disk!"
    "hello finished"
    "started spinner in "
    "spinner runs in the background: stop spinner stops it"
    "wasm: stopped spinner"
    # fib.sq, compiled by squire build and run: Winch cannot compile GC
    # code, so Cranelift does
    "built fib.wasm version 1 ("
    "wasm: Winch cannot compile fib"
    "[fib] fib(25) = 75025"
    "[fib] the first 12: [0, 1, 1, 2, 3, 5, 8, 13, 21, 34, 55, 89]"
    "fib finished"
)

# On the demos' machine.
expected_demos=(
    "[init] following system/demos.graph"
    "wasm: compiled hello ("
    "[init] started hello: console <- kernel"
    "[hello] hello from a WebAssembly component!"
    "[hello] hello, Squire!"
    "[hello] fib(90) = 2880067194370816120"
    "[init] hello finished"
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
    # Two loops at once inside beat: ticks every 300 ms, tocks every 500 ms
    # (tock 2 and tick 3, 100 ms apart, can swap when the CPU is busy:
    # checked below).
    "[beat] tick 1"
    "[beat] tock 1"
    "[beat] tick 2"
    "[beat] tick 4"
    "[beat] 4 ticks and 2 tocks, at the same time"
    "[init] beat finished"
    "[init] following system/tests/no-console.graph"
    "[init] line 6: cannot start hello: nothing is linked to its import squire:console/console@0.1.0"
    "[init] line 7: the instance hello did not start"
    # The same composition again: found in the compile cache.
    "[init] following system/tests/cache.graph"
    "wasm: composing ping+pong on the device (fused links)"
    "wasm: ping+pong ("
    "[init] started ping-cached: console <- kernel, clock <- kernel"
    "typed under load"
)

# On the tests' machine.
expected_tests=(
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
    "[init] line 36: cannot start rng-net: its import squire:virtio/device@0.1.0 is for virtio:rng, and virtio-net-2 is virtio:net"
    # A GPU's driver that misbehaves on purpose, on the second GPU.
    "wasm: compiled rogue-gpu ("
    "[init] started rogue-gpu (restarts if it traps): console <- kernel, device <- kernel virtio-gpu-2"
    "[rogue-gpu] asking for 3D (virgl): feature bit 0 needs requests the kernel does not allow drivers"
    "[rogue-gpu] asking for blob resources: feature bit 3 needs requests the kernel does not allow drivers"
    "[rogue-gpu] allocated 2 backings of 16 MiB, then: a GPU's driver has at most 16 backings of 32 MiB in all"
    "[rogue-gpu] created resource 1 (reply 0x1100); the kernel attached a backing of 16384 bytes to it"
    "[rogue-gpu] attaching a backing to resource 99: the GPU refused to attach memory to resource 99 (reply 0x1203)"
    "[rogue-gpu] attaching the kernel's code to a resource, by address"
    "wasm: reset virtio-gpu-2 as its driver went (requests in flight: 0)"
    "wasm: rogue-gpu trapped: rogue-gpu submitted a bad chain: request 0x0106 on queue 0 is not one a GPU's driver may make"
    "wasm: restarted rogue-gpu (1 of at most 5 restarts a minute)"
    # The network, end to end, on the second card: a page over TLS from
    # the test's HTTPS server, found through its DNS server.
    "[init] following system/tests/net.graph"
    "[rng-3] virtio-rng driver ready (a queue of 4)"
    "[init] started rng-3 (restarts if it traps): console <- kernel, device <- kernel virtio-rng-3"
    "[nic-2] virtio-net driver ready: MAC "
    "[init] started nic-2 (restarts if it traps): console <- kernel, device <- kernel virtio-net-2"
    "[init] started net-2 (restarts if it traps): console <- kernel, clock <- kernel, entropy <- rng-3, link <- nic-2"
    "[init] started test-egress: console <- kernel, clock <- kernel, wall-clock <- kernel, entropy <- rng-3, sockets <- net-2"
    "[test-egress] configured: 2 grants, 1 extra roots, DNS from 10.0.2.2:$dns_port"
    "[init] started test-http (restarts if it traps): clock <- kernel, egress <- test-egress"
    "wasm: compiled fetch ("
    "[init] started fetch: console <- kernel, http <- test-http"
    "[net-2] address 10.0.2.15/24 from DHCP, gateway 10.0.2.2, DNS 10.0.2.3"
    "[test-egress] connected to squire.test (10.0.2.2:$https_port) with TLS 1.3, TLS13_"
    "[fetch] 200 OK (57 bytes)"
    "[fetch] hello from the Squire test server"
    "[fetch] third line"
    "[init] fetch finished"
    # A request with a body and headers of its own.
    "[fetch] 5 bytes of text/plain, X-Test squire: hello"
    # One that is sent in pieces.
    "[fetch] 40000 bytes of text/plain, X-Test long: xxx"
    # A response whose parts reach fetch while the rest is still to come.
    "[fetch] first"
    "[fetch] second"
    "[fetch] (13 bytes in 2 parts)"
    "[fetch] https://squire.test:$https_port/hello: 200 OK (57 bytes)"
    "[fetch] https://squire.test:$https_port/slow: 200 OK (13 bytes)"
    # A certificate for another name, and a name never granted.
    "[init] line 61: fetch failed: TLS with wrong-name.test failed: invalid peer certificate: not for this host"
    "[init] line 65: fetch failed: elsewhere.test is not granted"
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
    # Squire modules: an app written in Squire uses the to-do service,
    # also written in Squire, through records, results and lists.
    "[init] following system/tests/squire.graph"
    # The client, compiled to WebAssembly GC code: Winch cannot compile it.
    "wasm: Winch cannot compile todo-client ("
    "wasm: compiled todo-client ("
    "[init] started todo-list: console <- kernel"
    "[init] started todo-client: console <- kernel, entropy <- nothing, todos <- todo-list"
    "[todo-list] added item 1"
    "[todo-list] added item 2"
    "[todo-client] refused: say what to do: todo add TEXT"
    "[todo-client] refused: there is no item 99"
    "[todo-client] [x] 1 milk"
    "[todo-client] [ ] 2 eggs"
    "[todo-client] no entropy: nothing provides it"
    "[init] todo-client finished"
    # A service whose calls overlap: each returns when it is due, and a
    # trap ends those that wait, and not their caller.
    "wasm: compiled alarm ("
    "wasm: compiled alarm-client ("
    "[init] started alarm: console <- kernel, timer <- kernel"
    "[init] started alarm-client: console <- kernel, alarm <- alarm"
    "[alarm] slow waits"
    "[alarm] quick waits"
    "[alarm-client] asleep: 2 waiting"
    "[alarm] quick rings"
    "[alarm-client] quick: 1 waiting"
    "[alarm] slow rings"
    "[alarm-client] slow: 0 waiting"
    "[alarm] later waits"
    "[alarm] smash: error: assert: smashed"
    "wasm: alarm trapped: "
    "[alarm-client] smash failed: alarm trapped: "
    "[alarm-client] late failed: alarm trapped: "
    "[alarm-client] later failed: alarm trapped: "
    "[alarm-client] asleep now failed: alarm trapped: "
    "[init] alarm-client finished"
    # Traps in Winch's code: each fault reaches Wasmtime as its trap.
    "[init] following system/tests/crash.graph"
    "wasm: compiled crash ("
    "[init] started unreachable: console <- kernel"
    "[init] started memory: console <- kernel"
    "[init] started divide: console <- kernel"
    "[unreachable] trapping with unreachable"
    "wasm: unreachable trapped: wasm trap: wasm \`unreachable\` instruction executed"
    "[memory] trapping with a load past the end of memory"
    "wasm: memory trapped: wasm trap: out of bounds memory access"
    "[divide] trapping with a division by zero"
    "wasm: divide trapped: wasm trap: integer divide by zero"
)

# The lines (or the start of them) in $@ must appear in $log, in this order.
expect_in_order() {
    local line=0 pattern found
    for pattern in "$@"; do
        found=$(tr -d '\r' <"$log" | tail -n "+$((line + 1))" | grep -n -m1 -F -- "$pattern" | cut -d: -f1 || true)
        [[ -n "$found" ]] || fail "expected \"$pattern\" in the output (in order)"
        line=$((line + found))
    done
}

# Init and the components of system/boot.graph came precompiled in the boot
# image, and the device compiled none of them.
check_precompiled() {
    local name
    for name in "${precompiled[@]}"; do
        grep -qE "^wasm: $name \([0-9]+ bytes\) is precompiled in the boot image \(optimized \(Cranelift\) code\), found in [0-9]+ us\$" <<<"$serial" ||
            fail "expected $name precompiled in the boot image"
        ! grep -qE "^wasm: compiled $name \(" <<<"$serial" || fail "$name was compiled on the device"
    done
}

# Nothing failed but what the test graphs make fail: $1. (Which components
# Winch cannot compile shows in what check_compiled checks.)
check_failures() {
    local failures
    failures=$(grep -E "^(wasm: |\[init\] ).*(cannot|failed|trapped|did not)" <<<"$serial" |
        grep -v "^wasm: Winch cannot compile " || true)
    [[ "$failures" == "$1" ]] || fail "unexpected failures:
$failures"
}

# The device compiled each of the components in $1 once, to Winch's code
# (baseline), and each of those in $2 once, to Cranelift's (optimized), and
# no others.
check_compiled() {
    local compiled want name
    compiled=$(sed -nE "s/^wasm: compiled ([^ ]+) \([0-9]+ bytes\) to (baseline \(Winch\)|optimized \(Cranelift\)) code on the device in .*/\1 \2/p" <<<"$serial" | sort)
    want=$(
        {
            for name in $1; do echo "$name baseline (Winch)"; done
            for name in $2; do echo "$name optimized (Cranelift)"; done
        } | sort
    )
    [[ "$compiled" == "$want" ]] || fail "expected the device to compile:
$want
but it compiled:
$compiled"
}

# Boot the machine $1 with a fresh disk, following the graphs $2, and check
# what every machine must show, then the lines in the rest of the arguments.
# Sets $serial, and $ran: how many seconds the kernel ran after init.
first_boot() {
    local machine=$1 graphs=$2
    shift 2
    [[ "$machine" == shell ]] || log="$log.$machine"
    disk="$target_dir/squire/test-disk-$machine.img"
    cp "${boot_image%.img}-fresh-disk.img" "$disk"
    rm -f "$log.screen.ppm"
    boot "test-exit-after=$seconds -- $graphs" "${machine}_typist" \
        -device virtio-rng-device -device virtio-rng-device -device virtio-rng-device \
        -device virtio-gpu-device,id=test-gpu \
        -netdev "user,id=testnet" -device "virtio-net-device,netdev=testnet"
    check_disk
    expect_in_order "${expected_boot[@]}" "$@" \
        "power button: powering off once the work in the background is done" "ran " "test run complete"
    serial=$(tr -d '\r' <"$log")
    grep -qE "^wasm: loaded the compiler component \([0-9]+ KiB of native aarch64 code\)" <<<"$serial" ||
        fail "expected the native compiler"
    check_precompiled
    # The store opened the disk (with nothing to compile, init may start
    # everything before it says so), and the shell greeted.
    has_line "[store] opened the disk (256 MiB)" || fail "expected the store to open the disk"
    has_line "Squire shell. Type help for the commands." || fail "expected the shell's greeting"
    # How long the kernel ran after init: until the test pressed the power
    # button and the work in the background was done.
    ran=$(sed -nE 's/^ran ([0-9]+)s after init \([0-9]+ timer interrupts, [0-9]+ preemptions\)$/\1/p' <<<"$serial")
    [[ -n "$ran" ]] || fail "expected how long the kernel ran after init in its last line"
    ((ran < seconds)) || fail "the kernel ran all ${seconds}s after init: the power button did not power it off"
}

shell_machine() {
    local app size waited shell_line mnt copy newest blob ts_lines rest want name
    first_boot shell "$shell_graphs" "${expected_shell[@]}"
    check_compiled "" "pong ts-hello+wasi ts-greet+wasi hello spinner fib"
    check_failures "wasm: pl011 trapped: wasm trap: wasm \`unreachable\` instruction executed"
    # The TypeScript apps were only composed, so only the compositions were
    # compiled, and without SpiderMonkey: the boot image has it once, as a
    # shared module, precompiled, and the device never compiled it. Each app
    # compiled to Cranelift's code (the engine's tier), less than 12 MB with
    # its snapshot (it was 22 MB, engine and all), and linked the engine. The
    # hello app's wait took at least the 50 ms it asked for.
    grep -qE "^wasm: loaded 1 shared modules precompiled in the boot image \([0-9]+ KiB of optimized \(Cranelift\) code\)" <<<"$serial" ||
        fail "expected the shared JavaScript engine precompiled in the boot image"
    ! grep -qF "wasm: compiled the shared module" <<<"$serial" ||
        fail "the device compiled the shared JavaScript engine"
    for app in ts-hello ts-greet; do
        ! grep -qF "wasm: compiled $app (" <<<"$serial" ||
            fail "the TypeScript app $app was compiled by itself, not only composed"
        size=$(sed -nE "s/^wasm: compiled $app\+wasi \(([0-9]+) bytes\) to optimized \(Cranelift\) code on the device in [0-9]+ ms \([0-9]+ preemptions\), sharing 1 modules\$/\1/p" <<<"$serial")
        [[ -n "$size" ]] || fail "expected $app+wasi compiled to optimized code, sharing the engine"
        ((size < 12000000)) || fail "expected $app+wasi without its engine, not $size bytes"
    done
    waited=$(sed -nE 's/^\[ts-hello\] hello, TypeScript, from TypeScript: waited ([0-9]+) ms.*/\1/p' <<<"$serial")
    [[ -n "$waited" && "$waited" -ge 50 ]] || fail "expected the TypeScript app to wait at least 50 ms, not ${waited:-?}"
    # The shell printed 40 random bytes, 32 to a line. Other tasks may
    # log between the two lines.
    sed -En '/^[0-9a-f]{64}$/,$p' <<<"$serial" | grep -qxE "[0-9a-f]{16}" ||
        fail "expected 40 random bytes from the shell's random command"
    # The store opened the disk (with nothing to compile, init may start
    # everything before it says so).
    has_line "[store] opened the disk (256 MiB)" || fail "expected the store to open the disk"
    # The driver started (and once more after its restart), and the shell
    # greeted.
    has_line "[pl011] PL011 driver ready" 2 || fail "expected the driver to start twice"
    has_line "Squire shell. Type help for the commands." || fail "expected the shell's greeting"
    # The shell's lines came out whole: the kernel's lines do not cut into
    # them.
    for shell_line in "hello, squire" "still here" "unknown command: unknown (try help)" "[89, 144, 233] : List<Int>"; do
        has_line "$shell_line" || fail "expected the shell's line \"$shell_line\" whole"
    done
    # The driver trapped once and was restarted once.
    [[ $(grep -c "^wasm: restarted pl011 " <<<"$serial") -eq 1 ]] || fail "expected one restart of the driver"
    # The shell stopped the spinner it spawned (its line and the kernel's may
    # come in either order).
    has_line "stopping spinner: it stops at the next timer tick it runs in" || fail "expected the shell to stop spinner"
    [[ $(grep -c "^\[spinner\] " <<<"$serial") -ge 1 ]] || fail "expected the spinner from the disk to run"
    if [[ "${SQUIRE_TEST_MOUNT:-0}" == 1 ]]; then
        # Linux reads the disk too: note.txt's pointer file names its newest
        # version's blob, whose SHA-256 is its name.
        # On a copy, mounted read-write: if the power went off in the middle
        # of a change, Linux replays the journal Squire wrote.
        mnt=$(mktemp -d -t squire-mnt.XXXXXX)
        copy="$log.mount.img"
        cp --sparse=always "$disk" "$copy"
        sudo mount -o loop "$copy" "$mnt"
        newest=$(sudo tail -n 1 "$mnt/squire/zones/user/note.txt" | cut -d' ' -f1)
        blob="$mnt/squire/blobs/${newest:0:2}/$newest"
        [[ "$(sudo cat "$blob")" == first ]] || fail "expected note.txt's newest blob to say \"first\" under Linux"
        [[ "$(sudo sha256sum "$blob" | cut -d' ' -f1)" == "$newest" ]] || fail "note.txt's blob is not named by its SHA-256 under Linux"
        sudo umount "$mnt"
        rmdir "$mnt"
        rm -f "$copy"
        echo "Linux mounted the disk and read the saved file's blob"
    fi

    # Second boot, the same disk, with the TypeScript apps too: everything
    # boot.graph starts comes from the boot image again, so the device compiles
    # nothing to boot; pong and the two apps (which link the engine from the
    # boot image), and hello.wasm, which the first boot compiled and kept on
    # disk, come from the disk. When the first boot powered off before it saved
    # Cranelift's code, the second optimizes hello again in the background and
    # saves it through the store, and the shell waits its turn at the store: on
    # a slow CI runner, that can take more than 5 seconds. The typing presses
    # the power button too.
    log="$log.second"
    # The same entropy devices: ts.graph's driver takes the fourth.
    boot "test-exit-after=$seconds -- system/boot.graph system/tests/ts.graph" second_typist \
        -device virtio-rng-device -device virtio-rng-device -device virtio-rng-device
    check_disk
    expect_in_order \
        "wasm: virtio-blk (" \
        "wasm: store (" \
        "wasm: keeping compiled components on disk, through store" \
        "wasm: pl011 (" \
        "wasm: lang (" \
        "wasm: virtio-rng (" \
        "wasm: shell (" \
        "first" \
        "wasm: hello (" \
        "[hello] hello, again!" \
        "hello finished" \
        "power button: powering off once the work in the background is done" \
        "test run complete"
    serial=$(tr -d '\r' <"$log")
    check_precompiled
    # The shell runs hello.wasm while init loads the TypeScript apps, so hello
    # may be counted or not.
    grep -qE "^wasm: compiled 0 components, found 0 in the compile cache, [34] on disk and ${#precompiled[@]} precompiled in the boot image\$" <<<"$serial" ||
        fail "expected the second boot to compile nothing"
    for name in pong hello; do
        grep -qE "^wasm: $name \([0-9]+ bytes\) was on disk \((baseline \(Winch\)|optimized \(Cranelift\)) code, [0-9a-f]{12}\), loaded in [0-9]+ ms\$" <<<"$serial" ||
            fail "expected $name from the disk in the second boot"
    done
    # The TypeScript apps too, each with the engine from the boot image, in
    # init's order (the shell's lines come in between).
    ts_lines=(
        "wasm: ts-hello+wasi ("
        "[ts-hello] the counter was dropped at the end of its block (using)"
        "wasm: ts-greet+wasi ("
        "[ts-greet] hello, TypeScript; bonjour, TypeScript; こんにちは, TypeScript (3 languages, from the snapshot)"
        "wasm: init finished"
    )
    rest=$serial
    for want in "${ts_lines[@]}"; do
        [[ "$rest" == *"$want"* ]] || fail "expected \"$want\" in the second boot's output (in init's order)"
        rest=${rest#*"$want"}
    done
    for app in ts-hello ts-greet; do
        grep -qE "^wasm: $app\+wasi \([0-9]+ bytes\) was on disk \(optimized \(Cranelift\) code, [0-9a-f]{12}, sharing 1 modules\), loaded in [0-9]+ ms\$" <<<"$serial" ||
            fail "expected $app+wasi from the disk in the second boot"
    done
    check_failures ""
}

demos_machine() {
    local app row beat spinner rounds lines after_init
    first_boot demos "$demos_graphs" "${expected_demos[@]}"
    check_compiled "" "beat hello pong ping ping+pong spinner"
    check_failures "[init] line 6: cannot start hello: nothing is linked to its import squire:console/console@0.1.0
[init] line 7: the instance hello did not start
wasm: init failed: 2 steps failed"
    # Every call was timed over both kinds of link.
    for app in ping ping-fused; do
        for row in "local call (baseline)" "pong.nop" "counter.add" "new counter + drop" "echo, 16 B string" "echo, 4 KiB string"; do
            grep -qE "^\[$app\]   ${row//[().+]/.} +[0-9]+\$" <<<"$serial" ||
                fail "expected a timing for \"$row\" from $app"
        done
    done
    for beat in "tick 3" "tock 2"; do
        has_line "[beat] $beat" || fail "expected beat's $beat"
    done
    # Without its console link, hello printed nothing: its greeting appears
    # once, from demos.graph.
    [[ $(grep -cF "[hello] hello, Squire!" <<<"$serial") -eq 1 ]] ||
        fail "hello greeted without a console link"
    # ping+pong, composed twice, came from the compile cache the second time.
    grep -qE "^wasm: ping\+pong \([0-9]+ bytes\) is in the compile cache \([0-9a-f]{12}\)" <<<"$serial" ||
        fail "expected ping+pong from the compile cache"
    # With init done, both spinners kept counting, each printing a line
    # about once a second, though neither ever waits. Their counts only go
    # up.
    grep -qE "^ran [0-9]+s after init \([0-9]+ timer interrupts, [1-9][0-9]* preemptions\)\$" <<<"$serial" ||
        fail "expected the kernel to count preemptions after init"
    after_init=$(sed -n '/^wasm: init failed: /,$p' <<<"$serial")
    for spinner in spinner-1 spinner-2; do
        rounds=$(sed -n "s/^\[$spinner\] [0-9]* s: \([0-9]*\) rounds\$/\1/p" <<<"$after_init")
        lines=$(grep -c . <<<"$rounds" || true)
        ((lines >= ran - 1)) ||
            fail "$spinner made progress $lines times in the ${ran}s after init, expected at least $((ran - 1))"
        sort -n -c <<<"$rounds" 2>/dev/null || fail "$spinner's count went down"
    done
}

tests_machine() {
    local dns_asked request_line connections
    first_boot tests "$tests_graphs" "${expected_tests[@]}"
    check_compiled "rogue-driver rogue-gpu crash" "fetch gc todo-client alarm alarm-client"
    check_failures "wasm: rogue trapped: rogue submitted a bad chain: part 0 of the chain uses 4096 bytes of a 16-byte buffer (1 to its size)
[init] line 15: rogue failed: trapped: rogue submitted a bad chain: part 0 of the chain uses 4096 bytes of a 16-byte buffer (1 to its size)
wasm: rogue trapped: unknown handle index 2
[init] line 16: rogue failed: trapped: unknown handle index 2
wasm: rogue trapped: wasm trap: wasm \`unreachable\` instruction executed
[init] line 17: rogue failed: trapped: wasm trap: wasm \`unreachable\` instruction executed
[init] line 22: cannot start rogue-2: cannot link squire:virtio/device@0.1.0: the device virtio-rng has a driver already
[init] line 27: cannot start rogue-3: uart provides squire:hw/device@0.1.0, not squire:virtio/device@0.1.0
[init] line 36: cannot start rng-net: its import squire:virtio/device@0.1.0 is for virtio:rng, and virtio-net-2 is virtio:net
wasm: rogue-gpu trapped: rogue-gpu submitted a bad chain: request 0x0106 on queue 0 is not one a GPU's driver may make
[init] line 55: rogue-gpu failed: trapped: rogue-gpu submitted a bad chain: request 0x0106 on queue 0 is not one a GPU's driver may make
[init] line 61: fetch failed: TLS with wrong-name.test failed: invalid peer certificate: not for this host
[init] line 65: fetch failed: elsewhere.test is not granted
wasm: gc-hog trapped: GC heap out of memory: no capacity for allocation of 131120 bytes
[init] line 15: gc-hog failed: trapped: GC heap out of memory: no capacity for allocation of 131120 bytes
wasm: alarm trapped: wasm trap: wasm \`unreachable\` instruction executed
wasm: unreachable trapped: wasm trap: wasm \`unreachable\` instruction executed
[init] line 17: unreachable failed: trapped: wasm trap: wasm \`unreachable\` instruction executed
wasm: memory trapped: wasm trap: out of bounds memory access
[init] line 18: memory failed: trapped: wasm trap: out of bounds memory access
wasm: divide trapped: wasm trap: integer divide by zero
[init] line 19: divide failed: trapped: wasm trap: integer divide by zero
wasm: init failed: 13 steps failed"
    grep -qiE "^wasm: Winch cannot compile gc \(.*\bgc\b" <<<"$serial" ||
        fail "expected Winch to refuse the GC component for its GC"
    grep -qE "^wasm: optimized [^ ]+ in the background in [0-9]+ ms" <<<"$serial" ||
        fail "expected a component optimized in the background"
    # The rogue driver's buffer was in flight when it trapped on purpose (the
    # kernel counts what the driver has not taken back), and the kernel reset
    # the device before the trap was even reported.
    grep -B1 -F "wasm: rogue trapped: wasm trap: wasm \`unreachable\` instruction executed" <<<"$serial" |
        grep -qxF "wasm: reset virtio-rng-2 as its driver went (requests in flight: 1)" ||
        fail "expected the rogue driver's buffer in flight when it trapped"
    # The network test's servers saw what they should have: DNS questions for
    # the granted names only (egress never looked up the name it was not
    # granted), and fetch's request.
    dns_asked=$(sort -u "$net/dns.log" 2>/dev/null | tr '\n' ' ')
    [[ "$dns_asked" == "squire.test wrong-name.test " ]] ||
        fail "expected DNS questions for squire.test and wrong-name.test only, got: $dns_asked"
    for request_line in "GET /hello HTTP/1.1" "Host: squire.test:$https_port" "User-Agent: Squire"; do
        grep -qxF "$request_line" "$net/http.log" 2>/dev/null || fail "expected \"$request_line\" in the HTTPS server's log"
    done
    # All of fetch's requests went over one connection, but for the one made
    # at the same time as another.
    connections=$(grep -cxF connected "$net/http.log" 2>/dev/null || true)
    [[ "$connections" == 2 ]] || fail "expected 2 connections to the HTTPS server, got ${connections:-none}"
    check_screen
}

# The input driver found both devices, and the screen QEMU saved shows
# sketch's two lines on its paper, its window on top with the keyboard (its
# title bar blue, counter's grey), the desktop around them, and the name
# typed into counter's field (dark pixels where it is).
check_screen() {
    local sx sy cx cy check x y want what got dark
    has_line "[virtio-input] virtio-input driver ready: QEMU Virtio Keyboard" ||
        fail "expected the keyboard's driver ready"
    [[ -s "$log.screen.ppm" ]] || fail "QEMU did not save the screen"
    read -r sx sy <<<"$(content_corner Sketch)"
    read -r cx cy <<<"$(content_corner Counter)"
    for check in "$((sx + 250)) $((sy + 100)) 202020 the_black_line" "$((sx + 250)) $((sy + 200)) d03030 the_red_line" \
        "$((sx + 250)) $((sy + 150)) f5f0e6 paper" "$((sx + 250)) $((sy + 300)) f5f0e6 paper" \
        "$((sx + 50)) $((sy - 27)) 3a5f8f sketch's_title_bar" "$((cx + 50)) $((cy - 27)) d6d3cc counter's_title_bar" \
        "1275 795 2b3a4a the_desktop"; do
        read -r x y want what <<<"$check"
        got=$(python3 "$root/tools/qmp.py" pixel "$log.screen.ppm" "$x" "$y")
        [[ "$got" == "$want" ]] || fail "expected ${what//_/ } (#$want) at ($x, $y) of the screen, got #$got"
    done
    # Counter's field is its third node: under the buttons' row and a line of
    # text. "squire" in it takes more dark pixels than the caret alone.
    dark=$(python3 "$root/tools/qmp.py" dark "$log.screen.ppm" $((cx + 4)) $((cy + 70)) 200 22)
    ((dark > 60)) || fail "expected the name in counter's text field, found $dark dark pixels there"
}

# No network card and no disk: init leaves out the two drivers, and starts
# what uses them.
bare_machine() {
    local want
    log="$log.bare"
    disk="" # it has none
    SQUIRE_WITHOUT="net disk" boot "test-exit-after=$seconds -- system/boot.graph" bare_typist
    serial=$(tr -d '\r' <"$log")
    for want in \
        "[init] left out virtio-blk: the machine has no virtio-blk" \
        "[init] started store (restarts if it traps): block-device <- virtio-blk, console <- kernel" \
        "[init] left out virtio-net: the machine has no virtio-net" \
        "[init] shell-egress finished" \
        "[init] spawned shell" \
        "wasm: init finished"; do
        has_line "$want" || fail "expected \"$want\""
    done
    check_failures ""
}

# Boot the machines at the same time, and show what each did when it is done.
results="$(mktemp -d -t squire-machines.XXXXXX)"
machines=(shell demos tests bare)
pids=()
for machine in "${machines[@]}"; do
    ("${machine}_machine") >"$results/$machine" 2>&1 &
    pids+=("$!")
done
failed=()
for i in "${!machines[@]}"; do
    wait "${pids[i]}" || failed+=("${machines[i]}")
    echo "== the ${machines[i]} machine"
    cat "$results/${machines[i]}"
done
rm -rf "$results"
((${#failed[@]} == 0)) || fail "on these machines (see above): ${failed[*]}"

cat <<'PASS'
PASS: on four machines at once, the kernel booted, with init and the services precompiled in the boot image.
- shell: two TypeScript apps shared one engine; the shell ran commands, Squire code, and programs from the disk, and carried on after its serial driver trapped; e2fsck found the disk whole, and a second boot compiled nothing and found the saved file.
- demos: ping called pong over both kinds of link, and two endless spinners made progress while the shell answered.
- tests: a rogue driver and a rogue GPU driver were refused, a page came over TLS, GC programs ran, a service took calls while others waited, and traps in Winch's code reached Wasmtime; the tablet and keyboard worked two Squire apps' windows, which the compositor, in Squire, showed on the screen.
- bare: with no network card and no disk, the shell started, and said what was missing.
PASS
