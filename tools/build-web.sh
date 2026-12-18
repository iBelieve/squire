#!/usr/bin/env bash
# Build the web REPL (web/): compile the Squire language's REPL component
# (lang/) to WebAssembly, the same build the boot image gets, turn it into a
# component and transpile that with jco into JavaScript and a core module the
# browser runs, in web/public/lang/. Needs `npm ci` in web/ first.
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

cargo build --quiet --target wasm32-unknown-unknown --profile wasm -p lang

jco="$root/web/node_modules/.bin/jco"
[[ -x "$jco" ]] || {
    echo "jco is missing: run npm ci in web/ first" >&2
    exit 1
}
work="$target_dir/squire/web"
out="$root/web/public/lang"
mkdir -p "$work"
"$jco" new "$target_dir/wasm32-unknown-unknown/wasm/lang.wasm" -o "$work/lang.wasm"
rm -rf "$out"
"$jco" transpile "$work/lang.wasm" --name lang --no-typescript --quiet -o "$out"
echo "built $out"
