#!/usr/bin/env bash
# Log in to a running Squire over SSH with OpenSSH's client, and check what
# a login can do: a command and how it ended, a program and its output, a
# script, files copied both ways, and a terminal with Ctrl-C and Ctrl-D. A
# key that Squire was not given gets nowhere. tools/qemu-test.sh runs this.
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
    -F none -o "Port=$port" -o "UserKnownHostsFile=$work/known-hosts" -o StrictHostKeyChecking=accept-new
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

# Files, both ways: a program that then runs, a folder, and one that is too
# large to be kept in memory. Each copy is a new version.
copy() {
    scp -q "${options[@]}" -i "$key" "$@" >"$work/errors" 2>&1 || fail "scp $* failed"
}
copy "$host:apps/hello.wasm" "$work/copied.wasm"
copy "$work/copied.wasm" "$host:apps/"
squire "$host" run apps/copied.wasm scp </dev/null
[[ "$output" == *"hello, scp!"* && "$status" == 0 ]] || fail "expected the copy to run, got \"$output\""
mkdir -p "$work/tree/inside"
head -c 1048576 /dev/urandom >"$work/tree/big"
echo small >"$work/tree/inside/small"
: >"$work/tree/empty"
copy -r "$work/tree" "$host:ssh-tree"
copy -r "$work/tree" "$host:"
copy -r "$host:/user/ssh-tree" "$work/back"
diff -r "$work/tree" "$work/back" || fail "the files changed on the way"
copy "$work/tree/inside/small" "$host:ssh-tree/big"
squire "$host" versions ssh-tree/big </dev/null
[[ "$output" == *"v1 "*"1048576 bytes"*"v2 "*"6 bytes"* ]] || fail "expected two versions, got \"$output\""
if scp -q "${options[@]}" -i "$key" "$work/tree/empty" "$host:missing/" 2>"$work/errors"; then
    fail "a file was copied to a folder that is not there"
fi
squire "$host" ls </dev/null
[[ "$output" != *missing* ]] || fail "a file took the name of a folder that is not there"
head -c 3000000 /dev/urandom >"$work/large"
copy "$work/large" "$host:ssh-tree/inside/small"
copy "$host:ssh-tree/inside/small" "$work/large-back"
cmp "$work/large" "$work/large-back" || fail "the large file changed on the way"
# The same with parts of 128 KiB and as many on their way as sftp can have,
# which come faster than they are saved.
printf 'put %s ssh-tree/large\nget ssh-tree/large %s\n' "$work/large" "$work/large-back" |
    sftp -q -B 131072 -R 256 "${options[@]}" -i "$key" -b - "$host" >"$work/output" 2>"$work/errors" ||
    fail "sftp failed with large parts"
cmp "$work/large" "$work/large-back" || fail "the large file changed on the way with large parts"
# With -p a copy from Squire keeps its date, to the second: two copies have the
# same one. sftp shows it as the shell and ls do, all in UTC. A machine
# without a clock has no dates.
squire "$host" ls ssh-tree </dev/null
date=$(sed -n 's/^\(....-..-.. ..:..\)  large .*/\1/p' <<<"$output")
if [[ -n "$date" ]]; then
    copy -p "$host:ssh-tree/large" "$work/dated-1"
    printf 'get -p ssh-tree/large %s\nls -l ssh-tree\n' "$work/dated-2" |
        sftp -q "${options[@]}" -i "$key" -b - "$host" >"$work/output" 2>"$work/errors" || fail "sftp failed with dates"
    [[ ! "$work/dated-1" -nt "$work/dated-2" && ! "$work/dated-1" -ot "$work/dated-2" ]] ||
        fail "two copies of a file have different dates"
    # shellcheck disable=SC2012 # the name is the test's own
    kept=$(LC_ALL=C TZ=UTC ls -l "$work/dated-1" | awk '{ print $6, $7, $8 }')
    listed=$(awk '$NF ~ /large$/ && /^-/ { print $6, $7, $8 }' "$work/output")
    [[ -n "$listed" && "$listed" == "$kept" && "$date" == *" ${kept##* }" ]] ||
        fail "expected the date $date, got \"$listed\" from sftp and \"$kept\" on the copy"
fi
# One that breaks off leaves the file as it was. At this speed (2 Mbit/s) it
# takes 12 seconds, and is past the first 1 MiB when it stops.
copy "$work/tree/inside/small" "$host:ssh-tree/inside/small"
if timeout 6 scp -q -l 2000 "${options[@]}" -i "$key" "$work/large" "$host:ssh-tree/inside/small" 2>"$work/errors"; then
    fail "a copy did not break off"
fi
squire "$host" cat ssh-tree/inside/small </dev/null
expect small 0
if scp -q "${options[@]}" -i "$key" "$work/tree/empty" "$host:/system-file" 2>"$work/errors"; then
    fail "a file was saved outside the zones"
fi

# A FAT volume, if the machine has one, is a folder beside the zones.
squire "$host" places </dev/null
volume=$(sed -n 's/^\(fat[0-9.]*\): .* bytes$/\1/p' <<<"$output" | head -n 1)
if [[ -n "$volume" ]]; then
    copy -r "$work/tree" "$host:/$volume/ssh-tree"
    copy "$work/large" "$host:/$volume/ssh-tree/large"
    copy -r "$host:/$volume/ssh-tree" "$work/fat-back"
    cp "$work/large" "$work/tree/large"
    diff -r "$work/tree" "$work/fat-back" || fail "the files changed on the way to $volume"
    printf 'ls -1 /\ncd /%s/ssh-tree\nrename large moved\nrm moved\nrm big\nrm empty\nrm inside/small\nrmdir inside\nrmdir /%s/ssh-tree\n' \
        "$volume" "$volume" |
        sftp -q "${options[@]}" -i "$key" -b - "$host" >"$work/output" 2>"$work/errors" || fail "sftp failed on $volume"
    grep -q "$volume" "$work/output" || fail "sftp does not list $volume"
fi

# Take all of it away again, with sftp's own commands.
sftp -q "${options[@]}" -i "$key" -b - "$host" >"$work/output" 2>"$work/errors" <<'END' || fail "sftp failed"
rename ssh-tree/inside/small ssh-tree/moved
ls -1 ssh-tree
rm ssh-tree/big
rm ssh-tree/empty
rm ssh-tree/large
rm ssh-tree/moved
rmdir ssh-tree/inside
rmdir ssh-tree
rm tree/inside/small
rmdir tree/inside
rm tree/*
rmdir tree
rm apps/copied.wasm
END
listed=$(grep -v '^sftp>' "$work/output" | grep -v '^Removing')
[[ "$listed" == $'ssh-tree/big\nssh-tree/empty\nssh-tree/inside\nssh-tree/large\nssh-tree/moved' ]] ||
    fail "expected sftp to list ssh-tree, got \"$listed\""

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
