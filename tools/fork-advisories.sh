#!/usr/bin/env bash
# Look for published security problems in the crates that come from Squire's
# Wasmtime fork. `cargo deny` compares only crates from crates.io with the
# list of those, so it says nothing about a fork's. This asks it about a
# package that depends on the releases which the fork's crates are based on.
#
#   tools/fork-advisories.sh [PATH OF cargo-deny]
set -euo pipefail

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
deny="${1:-cargo-deny}"
# In the repository, so that it finds deny.toml.
folder="$root/target/fork-advisories"
mkdir -p "$folder/src"
: >"$folder/src/lib.rs"

{
    printf '[package]\nname = "fork-advisories"\nversion = "0.0.0"\nedition = "2024"\nlicense = "MIT"\npublish = false\n\n'
    # Not a part of Squire's workspace, whose patches are not wanted here.
    printf '[workspace]\n\n[dependencies]\n'
    awk '
        $1 == "name" { name = $3 }
        $1 == "version" { version = $3 }
        $1 == "source" && /git\+https:\/\/github.com\/iBelieve\/wasmtime/ {
            gsub(/"/, "", name); gsub(/"/, "", version)
            printf "%s = { version = \"=%s\", default-features = false }\n", name, version
            found = 1
        }
        END { exit !found }
    ' "$root/Cargo.lock"
} >"$folder/Cargo.toml"

rm -f "$folder/Cargo.lock"
"$deny" --manifest-path "$folder/Cargo.toml" check advisories
