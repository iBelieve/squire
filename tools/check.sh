#!/usr/bin/env bash
# Run the same checks as CI: formatting, lints, unit tests (also under Miri
# if a nightly toolchain with Miri is installed), the Raspberry Pi boot
# server's tests, cargo-deny and ShellCheck when installed, the web REPL's
# tests when npm is installed, the QEMU end-to-end test, and a boot on an
# emulated Raspberry Pi 4.
#
#   tools/check.sh [--fix]    --fix applies rustfmt instead of checking it,
#                             and writes the package files' WIT (tools/gen-wit.sh)
#                             and links (tools/build-image.sh --wire)
set -euo pipefail

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$root"
host="$(rustc -vV | sed -n 's/^host: //p')"

step() { printf '\n==> %s\n' "$*"; }

step "rustfmt"
if [[ "${1:-}" == "--fix" ]]; then
    cargo fmt --all
    step "generated WIT"
    tools/gen-wit.sh
    step "generated wiring"
    tools/build-image.sh --wire
else
    cargo fmt --all --check
fi

# The kernel builds from kernel/, so its .cargo/config.toml (target) applies.
step "clippy (kernel, aarch64)"
(cd kernel && cargo clippy --all-features -- -D warnings)

step "clippy (kernel unit tests, $host)"
(cd kernel && cargo clippy --lib --tests --target "$host" -- -D warnings)

step "rustdoc (kernel)"
(cd kernel && RUSTDOCFLAGS="-D warnings" cargo doc --no-deps --document-private-items)

step "clippy (WebAssembly: compiler component and apps)"
cargo clippy --target wasm32-unknown-unknown -p squire-compiler -p squire-store -p init -p store -p netstack -p egress -p lang -p test-upper -p web-printer -p rogue-driver -p wasi-adapter -- -D warnings

step "clippy (host tools, $host)"
cargo clippy --all-targets -p squire-mkimage -p squire-cli -p squire-engine -p squire-compiler -p squire-compose -p squire-link -p squire-runtime -p squire-sched -p squire-virtio -p squire-store -p init -p store -p netstack -p egress -p lang -p test-upper -p web-printer -p rogue-driver -p wasi-adapter -- -D warnings

step "unit tests ($host)"
# The store's tests check its disks with e2fsprogs; they skip without it
# unless SQUIRE_REQUIRE_JUDGES=1.
(cd kernel && cargo test --lib --target "$host")
cargo test -p squire-mkimage -p squire-cli -p squire-engine -p squire-compiler -p squire-compose -p squire-link -p squire-runtime -p squire-sched -p squire-virtio -p squire-store -p init -p store -p netstack -p egress -p lang -p test-upper -p web-printer -p rogue-driver -p wasi-adapter

step "unit tests of the Squire code"
cargo run -p squire-cli -- test apps components drivers lib system lang/examples lang/lexer lang/packages/geometry lang/packages/text

step "Raspberry Pi boot server"
tools/pi-boot-server-test.py

if cargo +nightly miri --version >/dev/null 2>&1; then
    step "kernel, scheduler and virtio unit tests under Miri"
    (cd kernel && cargo +nightly miri test --lib --target "$host")
    cargo +nightly miri test -p squire-sched -p squire-virtio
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
    shellcheck "$root"/tools/*.sh "$root"/tools/js/*.sh
else
    step "skipping shellcheck (not installed)"
fi

if command -v npm >/dev/null; then
    step "web REPL"
    (cd web && npm ci --silent)
    "$root/tools/build-web.sh"
    (cd web && npm test)
    # The browser test needs Chromium: Playwright's own, or CHROMIUM_PATH.
    if [[ -n "${CHROMIUM_PATH:-}" ]] ||
        (cd web && node -e 'process.exit(require("fs").existsSync(require("playwright").chromium.executablePath()) ? 0 : 1)'); then
        (cd web && npm run test:browser)
    else
        step "skipping the web REPL's browser test (cd web && npx playwright install chromium)"
    fi
else
    step "skipping the web REPL (npm not installed)"
fi

step "QEMU end-to-end test"
"$root/tools/qemu-test.sh"

step "Raspberry Pi 4 boot test"
"$root/tools/pi-test.sh"
