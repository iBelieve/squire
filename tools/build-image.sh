#!/usr/bin/env bash
# Build the boot image: compile the compiler component, init and the
# components the composition graph names to WebAssembly (with the Squire
# files among them packed into the language's interpreter), build the
# TypeScript apps into components (tools/js/build.mjs), then have
# tools/mkimage precompile the compiler (to native code and to Pulley) and
# the components in `precompiled` (to native code), and pack everything
# into a tar archive the kernel gets as its initrd.
#
#   tools/build-image.sh [out.img [PATH=FILE...]]
#
# Extra PATH=FILE arguments put more files in the image (tools/qemu-test.sh
# adds a test graph that way). The default image is target/squire/boot.img.
# Prints the image's path on the last line. Does little when nothing changed.
#
# Next to it, it makes a fresh disk (out-fresh-disk.img, ext4 with Squire's store
# on it; needs e2fsprogs) holding the components in disk_files, for the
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
out="${1:-$target_dir/squire/boot.img}"
shift || true
mkdir -p "$(dirname "$out")"

# The components that go into the image: crate name and path in the image.
components=(
    init=system/init.wasm
    hello=apps/hello.wasm
    ping=apps/ping.wasm
    pong=services/pong.wasm
    spinner=apps/spinner.wasm
    beat=apps/beat.wasm
    pl011=drivers/pl011.wasm
    virtio-rng=drivers/virtio-rng.wasm
    virtio-net=drivers/virtio-net.wasm
    netstack=services/netstack.wasm
    egress=services/egress.wasm
    fetch=apps/fetch.wasm
    lang=system/lang.wasm
    shell=system/shell.wasm
    rogue-driver=system/tests/rogue-driver.wasm
    virtio-blk=drivers/virtio-blk.wasm
    store=system/store.wasm
    wasi-adapter=system/wasi.wasm
)

# The TypeScript apps (tools/js/build.mjs): path in the image, world, main
# module, and the WIT files of the world and the packages it uses.
js_apps=(
    "apps/ts-hello.wasm squire:ts-demo/hello apps/ts-hello/main.ts wit/ts-demo.wit wit/console.wit wit/clock.wit wit/ping.wit"
    "apps/ts-greet.wasm squire:ts-demo/greet apps/ts-greet/main.ts wit/ts-demo.wit wit/console.wit wit/clock.wit wit/ping.wit"
)

# The components that carry a JavaScript engine (the TypeScript apps):
# tools/mkimage takes the engine out of each (`--share`), so the image has
# one, precompiled, which every app imports, and each app only its own
# snapshot (squire_runtime::shared). About 73 MiB of native code, once.
shared=(
    apps/ts-hello.wasm
    apps/ts-greet.wasm
)

# The components precompiled on the host, by their path in the image:
# init and the services system/boot.graph starts, so that booting compiles
# nothing on the device. Apps and everything else the device compiles, and
# keeps on disk for the next boot. Native code takes room: these come to
# about 22 MiB of the image (each Squire service brings an interpreter, about
# 5.5 MiB of native code).
precompiled=(
    system/init.wasm
    drivers/virtio-blk.wasm
    system/store.wasm
    drivers/pl011.wasm
    drivers/virtio-rng.wasm
    system/lang.wasm
    services/todo.wasm
    drivers/virtio-net.wasm
    services/netstack.wasm
    services/egress.wasm
    system/shell.wasm
)

# What a fresh disk holds: crate (or file in the repository) and place.
disk_files=(
    hello=user/apps/hello.wasm
    spinner=user/apps/spinner.wasm
    system/disk-readme.txt=user/readme.txt
    lang/examples/fib.sq=user/fib.sq
)

wasm_crates=(-p squire-compiler)
for component in "${components[@]}"; do
    wasm_crates+=(-p "${component%%=*}")
done
for file in "${disk_files[@]}"; do
    [[ "$file" == */*=* ]] || wasm_crates+=(-p "${file%%=*}")
done
cargo build --quiet --target wasm32-unknown-unknown --profile wasm "${wasm_crates[@]}" >&2
# The Squire interpreter for Squire files, built on its own: in one build
# with the REPL component, cargo would give it the REPL's exports too.
cargo build --quiet --target wasm32-unknown-unknown --profile wasm -p lang-runtime >&2
cargo build --quiet --release -p squire-mkimage >&2

wasm_dir="$target_dir/wasm32-unknown-unknown/wasm"
files=("system/boot.graph=$root/system/boot.graph" "system/demos.graph=$root/system/demos.graph")
for component in "${components[@]}"; do
    crate="${component%%=*}"
    files+=("${component#*=}=$wasm_dir/${crate//-/_}.wasm")
done
# Components written in Squire: mkimage checks each file and packs it into
# the interpreter.
squire_files=(
    services/todo.wasm=components/todo.sq
)
for file in "${squire_files[@]}"; do
    files+=("${file%%=*}=$root/${file#*=}")
done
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

precompile=()
for path in "${precompiled[@]}"; do
    precompile+=(--precompile "$path")
done
for path in "${shared[@]}"; do
    precompile+=(--share "$path")
done
"$target_dir/release/squire-mkimage" build "${precompile[@]}" --squire "$wasm_dir/lang_runtime.wasm" "$root/wit" \
    "$wasm_dir/squire_compiler.wasm" "$out" "${files[@]}" "$@" >&2

disk=()
for file in "${disk_files[@]}"; do
    source="${file%%=*}"
    if [[ "$source" == */* ]]; then
        disk+=("${file#*=}=$root/$source")
    else
        disk+=("${file#*=}=$wasm_dir/${source//-/_}.wasm")
    fi
done
"$target_dir/release/squire-mkimage" disk "${out%.img}-fresh-disk.img" "${disk[@]}" >&2
echo "$out"
