#!/usr/bin/env bash
# Write the WIT of every Squire service in the repository to wit/gen: each
# file that starts with a `package` line and defines contracts in
# `interface` and `service Name` blocks (see lang/src/export.rs). Other
# components, in any
# language, import a service through that WIT, so it is checked in; the
# unit tests fail if it is out of date (squire-mkimage's
# generated_wit_is_up_to_date), and this script writes it again.
#
#   tools/gen-wit.sh
set -euo pipefail
root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$root"
mapfile -t files < <(find components apps drivers system -name '*.sq' | sort)
cargo run --quiet --release -p squire-mkimage -- wit wit "${files[@]}"
