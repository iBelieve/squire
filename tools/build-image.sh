#!/usr/bin/env bash
# Build the boot image: compile the compiler component, init and the
# components the composition graph names to WebAssembly (with the Squire
# files among them compiled by tools/mkimage), build the TypeScript apps
# into components (tools/js/build.mjs), then have
# tools/mkimage precompile the compiler, init and the services to native
# code, and pack everything into a tar
# archive the kernel gets as its initrd.
#
#   tools/build-image.sh [--debug] [--wire] [out.img [PATH=FILE...]]
#
# With --debug, the components written in Squire check every contract as they
# run. Without it, the compiler leaves out those that it can prove.
#
# The image's services are wired here: tools/wiring works out each link of
# system/boot.sqd, which init follows at boot, from system/init.sqd,
# services/*/service.sqd and what the components import and export. That file
# is checked in, so that a change shows every link it changes; the build
# fails if it is out of date, and with --wire writes it again.
#
# Extra PATH=FILE arguments put more files in the image (tools/qemu-test.sh
# adds a test graph that way), and those that start with `disk:`, such as
# disk:user/note.txt=FILE, on the fresh disk (below). The default image is
# target/squire/boot.img.
# Prints the image's path on the last line. Does little when nothing changed.
#
# SQUIRE_SSH_KEYS names a file of the public keys that may log in over SSH:
# an ed25519 key's .pub file, or lines of them, as in an authorized_keys
# file. Without it, the image serves no SSH. The server's own key is made the
# first time, and kept in SQUIRE_SSH_HOST_KEY (default:
# ~/.config/squire/ssh-host-key), so that clients see the same machine after
# every build. The image holds that key: keep it to yourself.
#
# SQUIRE_TIME_CONFIG names a file to use instead of system/time.sqd, which
# says which time servers a machine without a clock asks.
#
# SQUIRE_MODEL_SERVER is the address and port of the server that runs the
# agent's language model, if that is not at 10.0.2.2:1234, which is port 1234
# of the host (LM Studio's) to a guest in QEMU.
#
# Next to it, it makes a fresh disk (out-fresh-disk.img, with a partition
# for Squire's store: ext4; needs e2fsprogs) holding the components in disk_files, for the
# shell to run from storage. tools/qemu-run.sh copies it to a disk of its
# own the first time.
set -euo pipefail

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$root"

# Ask cargo where it builds, so CARGO_TARGET_DIR and build.target-dir are honoured.
target_dir=$(cargo metadata --format-version 1 --no-deps |
    sed -n 's/.*"target_directory":"\([^"]*\)".*/\1/p')
[[ -n "$target_dir" ]] || {
    echo "could not find cargo's target directory" >&2
    exit 1
}
squire_profile=()
if [[ "${1:-}" == --debug ]]; then
    squire_profile=(--debug)
    shift
fi
wire=(wire --check)
if [[ "${1:-}" == --wire ]]; then
    wire=(wire)
    shift
fi
out="${1:-$target_dir/squire/boot.img}"
shift || true
mkdir -p "$(dirname "$out")"

# The components that go into the image: crate name and path in the image.
# A service's are in services/NAME/, and its drivers in services/NAME/drivers/:
# the folder decides what a component may use (tools/wiring/main.sq).
components=(
    rogue-driver=system/tests/rogue-driver.wasm
)

# The TypeScript apps (tools/js/build.mjs): path in the image, world, main
# module, and the WIT files of the world and the packages it uses.
js_apps=(
    "apps/ts-hello.wasm squire:ts-demo/hello apps/ts-hello/main.ts wit/ts-demo.wit wit/console.wit wit/clock.wit wit/gen/squire-ping.wit"
    "apps/ts-greet.wasm squire:ts-demo/greet apps/ts-greet/main.ts wit/ts-demo.wit wit/console.wit wit/clock.wit wit/gen/squire-ping.wit"
)

# The components that carry a JavaScript engine (the TypeScript apps):
# tools/mkimage takes the engine out of each (`--share`), so the image has
# one, precompiled, which every app imports, and each app only its own
# snapshot (squire_runtime::shared). About 73 MiB of native code, once.
shared=(
    apps/ts-hello.wasm
    apps/ts-greet.wasm
)

# What a fresh disk holds: file in the repository and place. A
# Squire file placed at a .wasm path is compiled; at a .sq path it stays
# source.
disk_files=(
    apps/hello.sq=user/apps/hello.wasm
    apps/spinner.sq=user/apps/spinner.wasm
    system/disk-readme.txt=user/readme.txt
    lang/examples/fib.sq=user/fib.sq
)

wasm_crates=(-p squire-compiler -p lang)
for component in "${components[@]}"; do
    wasm_crates+=(-p "${component%%=*}")
done
cargo build --quiet --target wasm32-unknown-unknown --profile wasm "${wasm_crates[@]}" >&2
cargo build --quiet --release -p squire-mkimage >&2

wasm_dir="$target_dir/wasm32-unknown-unknown/wasm"
# What says where the language model runs, and lets the models service go there.
model_files=(system/boot.sqd system/models.sqd)
model_dir="$root"
if [[ -n "${SQUIRE_MODEL_SERVER:-}" ]]; then
    [[ "$SQUIRE_MODEL_SERVER" =~ ^[0-9.]+:[0-9]+$ ]] || {
        echo "SQUIRE_MODEL_SERVER: $SQUIRE_MODEL_SERVER is not an address and a port, like 10.0.2.2:1234" >&2
        exit 1
    }
    model_dir="${out%.img}-models"
    mkdir -p "$model_dir/system"
fi
files=("system/demos.sqd=$root/system/demos.sqd")
for file in "${model_files[@]}"; do files+=("$file=$model_dir/$file"); done
files+=("system/time.sqd=${SQUIRE_TIME_CONFIG:-$root/system/time.sqd}")
for component in "${components[@]}"; do
    crate="${component%%=*}"
    files+=("${component#*=}=$wasm_dir/${crate//-/_}.wasm")
done
# The language, joined with the part of its compiler written in Squire.
lang="$target_dir/squire/lang.wasm"
"$target_dir/release/squire-mkimage" lang "$wasm_dir/lang.wasm" "$lang"
files+=("services/language/lang.wasm=$lang")
# Components written in Squire: mkimage checks each file (or package, a
# folder of files) against its WIT
# world (or the one its use lines and exports make) and compiles it to
# WebAssembly GC code.
squire_files=(
    system/init.wasm=system/init
    system/wasi.wasm=components/wasi.sq
    services/todo/todo.wasm=components/todo.sq
    services/network/egress.wasm=components/egress
    services/network/http.wasm=components/http
    services/network/netstack.wasm=components/netstack
    services/network/time.wasm=components/time
    apps/hello.wasm=apps/hello.sq
    apps/spinner.wasm=apps/spinner.sq
    apps/beat.wasm=apps/beat.sq
    apps/ping.wasm=apps/ping.sq
    apps/fetch.wasm=apps/fetch
    apps/pong.wasm=components/pong.sq
    services/random/drivers/virtio-rng.wasm=drivers/virtio-rng.sq
    services/network/drivers/virtio-net.wasm=drivers/virtio-net.sq
    services/storage/drivers/virtio-blk.wasm=drivers/virtio-blk.sq
    services/storage/disks.wasm=system/disks
    services/storage/store.wasm=system/store
    services/terminal/drivers/pl011.wasm=drivers/pl011.sq
    services/models/models.wasm=components/models
    services/agent/agent.wasm=components/agent
    services/shell/shell.wasm=system/shell
    services/ssh/sftp.wasm=components/sftp
    services/ssh/ssh.wasm=components/ssh
    services/terminal/terminal.wasm=system/terminal.sq
)
for file in "${squire_files[@]}"; do
    files+=("${file%%=*}=$root/${file#*=}")
done
"$target_dir/release/squire-mkimage" "${wire[@]}" "$root/wit" "$root/tools/wiring" "$root/system/init.sqd" \
    "$root/services" "$root/system/boot.sqd" "${files[@]}" >&2
# After the wiring, which may just have written the graph.
if [[ "$model_dir" != "$root" ]]; then
    for file in "${model_files[@]}"; do
        sed "s/10\.0\.2\.2:1234/$SQUIRE_MODEL_SERVER/" "$file" >"$model_dir/$file"
    done
fi
# StarlingMonkey's componentizer, built from source the first time (and
# again when tools/js/install-starling.sh pins a newer commit), unless
# STARLING_COMPONENTIZE names one.
if [[ -z "${STARLING_COMPONENTIZE:-}" ]]; then
    tools/js/install-starling.sh >&2
fi
if [[ ! -d tools/js/node_modules ]]; then
    npm ci --prefix tools/js --ignore-scripts --no-audit --no-fund >&2
fi
for app in "${js_apps[@]}"; do
    read -r path world main wit <<<"$app"
    js_out="$target_dir/js/${path#apps/}"
    # shellcheck disable=SC2086 # the WIT files are words of their own
    node tools/js/build.mjs --world "$world" --out "$js_out" "$main" $wit >&2
    files+=("$path=$js_out")
done

# Who may log in over SSH, and the server's own key (components/ssh).
if [[ -n "${SQUIRE_SSH_KEYS:-}" ]]; then
    grep -q '^ssh-ed25519 ' "$SQUIRE_SSH_KEYS" || {
        echo "SQUIRE_SSH_KEYS: $SQUIRE_SSH_KEYS has no line with an ed25519 public key (ssh-keygen -t ed25519 makes one)" >&2
        exit 1
    }
    host_key="${SQUIRE_SSH_HOST_KEY:-${XDG_CONFIG_HOME:-$HOME/.config}/squire/ssh-host-key}"
    ssh_conf="${out%.img}-ssh.conf"
    (
        umask 077
        if [[ ! -s "$host_key" ]]; then
            mkdir -p "$(dirname "$host_key")"
            openssl rand -hex 32 >"$host_key"
        fi
        rm -f "$ssh_conf"
        {
            echo "host-key $(<"$host_key")"
            cat "$SQUIRE_SSH_KEYS"
        } >"$ssh_conf"
    )
    files+=("system/ssh.conf=$ssh_conf")
    # The image has the key too.
    umask 077
fi

# Init and the components system/boot.sqd starts are precompiled on the
# host, so that booting compiles nothing on the device. Apps and everything
# else the device compiles, and keeps on disk for the next boot. Native
# code takes room: these come to about 17 MiB of the image.
precompile=(--precompile system/init.wasm)
disk=()
for file in "$@"; do
    if [[ "$file" == disk:* ]]; then
        disk+=("${file#disk:}")
    else
        files+=("$file")
    fi
done
while read -r path; do
    precompile+=(--precompile "$path")
done < <(sed -n 's/^    component: "\(.*\)"$/\1/p' system/boot.sqd | sort -u)
for path in "${shared[@]}"; do
    precompile+=(--share "$path")
done
"$target_dir/release/squire-mkimage" build ${squire_profile[@]+"${squire_profile[@]}"} "${precompile[@]}" --squire "$root/wit" \
    "$wasm_dir/squire_compiler.wasm" "$out" "${files[@]}" >&2

for file in "${disk_files[@]}"; do
    disk+=("${file#*=}=$root/${file%%=*}")
done
"$target_dir/release/squire-mkimage" disk ${squire_profile[@]+"${squire_profile[@]}"} "$root/wit" "$root/system/store" "${out%.img}-fresh-disk.img" "${disk[@]}" >&2
echo "$out"
