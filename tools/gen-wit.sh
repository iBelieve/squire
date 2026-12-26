#!/usr/bin/env bash
# Write the WIT of every Squire package in the repository to wit/gen: each
# file that starts with a `package` line, and each folder with a
# package.sqd (see lang/src/package.rs), that defines contracts in
# `interface` and `provide Name` blocks (see lang/src/export.rs). Other
# components, in any language, import those contracts through that WIT, so
# it is checked in; the unit tests fail if it is out of date
# (squire-mkimage's generated_wit_is_up_to_date), and this script writes
# it again.
#
#   tools/gen-wit.sh            Write it.
#   tools/gen-wit.sh --check    Fail if it is out of date instead.
set -euo pipefail
root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$root"
cargo run --quiet --release -p squire-mkimage -- wit "$@" wit components apps drivers lang/parser system tools/wiring
