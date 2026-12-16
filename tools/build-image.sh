#!/usr/bin/env bash
# Build the boot image: compile the compiler component and the apps to
# WebAssembly, then have tools/mkimage precompile the compiler to Pulley and
# pack everything into a tar archive the kernel gets as its initrd.
#
#   tools/build-image.sh [out.img]    (default: target/squire/boot.img)
#
# Prints the image's path on the last line. Does little when nothing changed.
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
mkdir -p "$(dirname "$out")"

# The apps that go into the image, as crate names.
apps=(hello)

wasm_crates=(-p squire-compiler)
for app in "${apps[@]}"; do
    wasm_crates+=(-p "$app")
done
cargo build --quiet --target wasm32-unknown-unknown --profile wasm "${wasm_crates[@]}" >&2
cargo build --quiet --release -p squire-mkimage >&2

wasm_dir="$target_dir/wasm32-unknown-unknown/wasm"
app_files=()
for app in "${apps[@]}"; do
    app_files+=("$wasm_dir/${app//-/_}.wasm")
done
"$target_dir/release/squire-mkimage" build "$wasm_dir/squire_compiler.wasm" "$out" "${app_files[@]}" >&2
echo "$out"
