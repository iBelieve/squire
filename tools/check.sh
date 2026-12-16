#!/usr/bin/env bash
# Run the same checks as CI: formatting, lints, unit tests (also under Miri
# if a nightly toolchain with Miri is installed), cargo-deny and ShellCheck
# when installed, and the QEMU end-to-end test.
#
#   tools/check.sh [--fix]    --fix applies rustfmt instead of checking it
set -euo pipefail

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$root/kernel"
host="$(rustc -vV | sed -n 's/^host: //p')"

step() { printf '\n==> %s\n' "$*"; }

step "rustfmt"
if [[ "${1:-}" == "--fix" ]]; then
    cargo fmt
else
    cargo fmt --check
fi

step "clippy (kernel, aarch64)"
cargo clippy --all-features -- -D warnings

step "clippy (unit tests, $host)"
cargo clippy --lib --tests --target "$host" -- -D warnings

step "unit tests ($host)"
cargo test --lib --target "$host"

if cargo +nightly miri --version >/dev/null 2>&1; then
    step "unit tests under Miri"
    cargo +nightly miri test --lib --target "$host"
else
    step "skipping Miri (rustup +nightly component add miri)"
fi

if command -v cargo-deny >/dev/null; then
    step "cargo deny"
    cargo deny check
else
    step "skipping cargo deny (cargo install --locked cargo-deny)"
fi

if command -v shellcheck >/dev/null; then
    step "shellcheck"
    shellcheck "$root"/tools/*.sh
else
    step "skipping shellcheck (not installed)"
fi

step "QEMU end-to-end test"
"$root/tools/qemu-test.sh"
