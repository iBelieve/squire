#!/usr/bin/env bash
# Build the web REPL (web/): compile the Squire language's component
# (lang/, the same build the boot image gets, joined with its lexer, parser
# and checker, which are written in Squire) and the web printer
# (web/printer/) to WebAssembly, turn each into a component and transpile it
# with jco into JavaScript and core modules the browser runs, in
# web/public/lang/ and web/public/printer/.
# Needs `npm ci` in web/ first.
#
#   tools/build-web.sh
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

cargo build --quiet --target wasm32-unknown-unknown --profile wasm -p lang -p web-printer
cargo build --quiet --release -p squire-mkimage

jco="$root/web/node_modules/.bin/jco"
[[ -x "$jco" ]] || {
    echo "jco is missing: run npm ci in web/ first" >&2
    exit 1
}
work="$target_dir/squire/web"
mkdir -p "$work"
wasm_dir="$target_dir/wasm32-unknown-unknown/wasm"
"$target_dir/release/squire-mkimage" lang --browser "$wasm_dir/lang.wasm" "$work/lang.wasm"
"$jco" new "$wasm_dir/web_printer.wasm" -o "$work/printer.wasm"
for name in lang printer; do
    out="$root/web/public/$name"
    rm -rf "$out"
    "$jco" transpile "$work/$name.wasm" --name "$name" --no-typescript --quiet -o "$out"
    echo "built $out"
done
