#!/usr/bin/env bash
# Build the web REPL (web/): compile the Squire language's component
# (lang/, the same build the boot image gets) and the web printer
# (web/printer/) to WebAssembly, turn each into a component and transpile it
# with jco into JavaScript and a core module the browser runs, in
# web/public/lang/ and web/public/printer/. Needs `npm ci` in web/ first.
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

jco="$root/web/node_modules/.bin/jco"
[[ -x "$jco" ]] || {
    echo "jco is missing: run npm ci in web/ first" >&2
    exit 1
}
work="$target_dir/squire/web"
mkdir -p "$work"
# crate=name: the crate, and the directory in web/public/ it goes to.
for component in lang=lang web_printer=printer; do
    crate="${component%%=*}"
    name="${component#*=}"
    out="$root/web/public/$name"
    "$jco" new "$target_dir/wasm32-unknown-unknown/wasm/$crate.wasm" -o "$work/$name.wasm"
    rm -rf "$out"
    "$jco" transpile "$work/$name.wasm" --name "$name" --no-typescript --quiet -o "$out"
    echo "built $out"
done
