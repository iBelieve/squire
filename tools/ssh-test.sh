#!/usr/bin/env bash
# Log in to a running Squire over SSH with OpenSSH's client, and check what
# a login can do: a command and how it ended, a program and its output, a
# script, and a terminal with Ctrl-C and Ctrl-D. A key that Squire was not
# given gets nowhere. tools/qemu-test.sh runs this.
#
#   tools/ssh-test.sh PORT KEY [HOST]
#
# KEY is the private key's file, whose public key the image was built with
# (SQUIRE_SSH_KEYS, see tools/build-image.sh). HOST is localhost if not given.
# The user's zone needs the programs of a fresh disk in apps/.
set -euo pipefail

(($# == 2 || $# == 3)) || {
    echo "usage: $0 PORT KEY [HOST]" >&2
    exit 2
}
port=$1 key=$2 host=${3:-localhost}

work="$(mktemp -d -t squire-ssh.XXXXXX)"
trap 'rm -rf "$work"' EXIT

fail() {
    echo "FAIL: $*" >&2
    if [[ -s "$work/errors" ]]; then
        sed 's/^/  ! /' "$work/errors" >&2
    fi
    exit 1
}

# Nothing of the user's: no configuration, agent or known hosts. The first
# login learns the server's key, and the rest expect the same one.
options=(
    -F none -p "$port" -o "UserKnownHostsFile=$work/known-hosts" -o StrictHostKeyChecking=accept-new
    -o IdentitiesOnly=yes -o IdentityAgent=none -o BatchMode=yes -o ConnectTimeout=20
)

# Run ssh with the arguments $@: its output is in $output, and its status in
# $status.
squire() {
    status=0
    output=$(ssh "${options[@]}" -i "$key" "$@" 2>"$work/errors" | tr -d '\r') || status=$?
    ((status != 255)) || fail "ssh $* did not connect"
}

expect() {
    [[ "$output" == "$1" && "$status" == "$2" ]] ||
        fail "expected \"$1\" and status $2, got \"$output\" and status $status"
}

squire "$host" echo hello, squire </dev/null
expect "hello, squire" 0
squire "$host" cat no-such-file </dev/null
[[ "$output" == "cat: "* && "$status" == 1 ]] || fail "expected cat to fail, got \"$output\" and status $status"

# What a program prints goes to the login that ran it.
squire "$host" run apps/hello.wasm SSH </dev/null
[[ "$output" == "started hello in "*$'\n[hello] hello, SSH!\n'*"hello finished" && "$status" == 0 ]] ||
    fail "expected hello's output, got \"$output\" and status $status"

# A command that is not there fails, and so does a script whose last command
# did, whatever it ends with.
squire "$host" rnu </dev/null
expect "unknown command: rnu (try help)" 1
squire -T "$host" < <(printf 'rnu\nexit\n')
expect "unknown command: rnu (try help)" 1

# One login can stop what another spawned.
squire "$host" spawn apps/spinner.wasm </dev/null
[[ "$output" == *"runs in the background: "* && "$status" == 0 ]] || fail "expected spinner to run, got \"$output\""
name=$(sed -n 's/ runs in the background: .*//p' <<<"$output")
squire "$host" stop "$name" </dev/null
expect "stopping $name: it stops at the next timer tick it runs in" 0

# A script, whose last line has no end.
squire -T "$host" < <(printf 'write ssh.txt over SSH\ncat ssh.txt\nrm ssh.txt')
expect $'saved ssh.txt version 1\nover SSH' 0

# Another key does not get in, and neither does a password.
ssh-keygen -q -t ed25519 -N '' -f "$work/other-key"
status=0
ssh "${options[@]}" -i "$work/other-key" "$host" echo got in >"$work/output" 2>"$work/errors" </dev/null || status=$?
[[ "$status" == 255 && ! -s "$work/output" ]] || fail "a key that Squire was not given got in"
grep -qF "Permission denied (publickey)" "$work/errors" || fail "expected the key to be refused"

# On a terminal: the greeting, a prompt, what is typed, Ctrl-C, and Ctrl-D,
# which leaves the REPL and then the shell.
wait_for() {
    local i
    for ((i = 0; i < 600; i++)); do
        ! tr -d '\r' <"$work/terminal" | grep -qE -- "$1" || return 0
        sleep 0.1
    done
    sed 's/^/  | /' "$work/terminal" >&2
    echo "expected \"$1\" on the terminal" >>"$work/typing-failed"
    return 1
}
type_keys() {
    wait_for "^Squire shell. Type help for the commands." || return 0
    printf 'ech\x7fho typed\r'
    wait_for "^typed\$" || return 0
    printf 'run apps/spinner.wasm\r'
    wait_for "^\[spinner(-[0-9]+)?\] 1 s: " || return 0
    printf '\x03'
    wait_for "^stopped spinner" || return 0
    printf 'squire\r'
    wait_for '^sq> ' || return 0
    printf '\x04'
    wait_for '^sq> :quit' || return 0
    printf '\x04'
}
: >"$work/terminal"
status=0
type_keys | ssh "${options[@]}" -i "$key" -tt "$host" >"$work/terminal" 2>"$work/errors" || status=$?
[[ ! -e "$work/typing-failed" ]] || fail "$(<"$work/typing-failed")"
((status == 0)) || fail "expected Ctrl-D to end the login with status 0, got $status"

# One command on a terminal: Ctrl-C stops it, and its lines end as a
# terminal needs.
type_ctrl_c() {
    wait_for "^\[spinner(-[0-9]+)?\] 1 s: " || return 0
    printf '\x03'
}
: >"$work/terminal"
status=0
type_ctrl_c | ssh "${options[@]}" -i "$key" -tt "$host" run apps/spinner.wasm >"$work/terminal" 2>"$work/errors" ||
    status=$?
[[ ! -e "$work/typing-failed" ]] || fail "$(<"$work/typing-failed")"
((status == 1)) || fail "expected Ctrl-C to stop the command with status 1, got $status"
! grep -qv $'\r$' "$work/terminal" || fail "a line for a terminal has no carriage return"
echo "PASS: SSH to $host port $port"
