#!/usr/bin/env bash
# Build starling-componentize, StarlingMonkey's componentizer, from the
# starlingmonkey-ng repository at the commit pinned below, with its WASI
# 0.3 runtime embedded, and install it as
# target/starling/bin/starling-componentize, where tools/js/build.mjs finds
# it. starlingmonkey-ng has no releases yet, so this builds it from source
# (about 6 minutes; SpiderMonkey itself comes prebuilt). It does nothing if
# that commit is installed already. tools/build-image.sh runs it.
#
#   tools/js/install-starling.sh
#
# It needs what starlingmonkey-ng's build needs, and installs what is
# missing on Linux x86_64 and aarch64: WASI-SDK 34 (in target/starling),
# just, wasm-tools, Rust 1.98 and the beta toolchain it names (rustup).
#
# Environment:
#   WASI_SDK_PATH  a WASI-SDK 34 or later to use instead of downloading one
set -euo pipefail

# starlingmonkey-ng's main branch, 2026-11-23 ("Add initial WebCrypto
# support"). Bump it to upgrade; CI caches the build by this script's hash.
STARLING_REPO=https://github.com/bytecodealliance/starlingmonkey-ng
STARLING_COMMIT=319b23be062c0d9f37c461a889a38a4b9a2a5f00
# The versions starlingmonkey-ng's .github/tool-versions.env names at that commit.
WASI_SDK_VERSION=34
JUST_VERSION=1.58.0
WASM_TOOLS_VERSION=1.262.0
STARLING_BETA=beta-2026-10-18

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
dir="$root/target/starling"
bin="$dir/bin/starling-componentize"
stamp="$dir/installed-commit"
if [[ -x "$bin" && "$(cat "$stamp" 2>/dev/null)" == "$STARLING_COMMIT" ]]; then
    exit 0
fi
echo "building StarlingMonkey's componentizer for the TypeScript apps (once per pinned commit, about 6 minutes)" >&2
mkdir -p "$dir/tools"
export PATH="$dir/tools:$PATH"

case "$(uname -m)" in
x86_64) arch=x86_64 ;;
aarch64 | arm64) arch=arm64 ;;
*)
    echo "install-starling.sh: no prebuilt tools for $(uname -m)" >&2
    exit 1
    ;;
esac
os=linux
[[ "$(uname -s)" == Darwin ]] && os=macos

if [[ -z "${WASI_SDK_PATH:-}" ]]; then
    WASI_SDK_PATH="$dir/wasi-sdk-$WASI_SDK_VERSION.0-$arch-$os"
    # Whole, or not at all: a CI cache of target/ can bring back a
    # WASI-SDK without its C++ headers, and the build then falls back to
    # the system's clang.
    if [[ ! -x "$WASI_SDK_PATH/bin/clang++" || ! -f "$WASI_SDK_PATH/share/wasi-sysroot/include/wasm32-wasip2/eh/c++/v1/optional" ]]; then
        rm -rf "$WASI_SDK_PATH"
        echo "downloading WASI-SDK $WASI_SDK_VERSION" >&2
        curl -fsSL "https://github.com/WebAssembly/wasi-sdk/releases/download/wasi-sdk-$WASI_SDK_VERSION/wasi-sdk-$WASI_SDK_VERSION.0-$arch-$os.tar.gz" |
            tar xz -C "$dir"
    fi
fi
export WASI_SDK_PATH
if ! command -v just >/dev/null; then
    triple="$(uname -m | sed 's/arm64/aarch64/')-unknown-linux-musl"
    [[ "$os" == macos ]] && triple="$(uname -m | sed 's/arm64/aarch64/')-apple-darwin"
    curl -fsSL "https://github.com/casey/just/releases/download/$JUST_VERSION/just-$JUST_VERSION-$triple.tar.gz" |
        tar xz -C "$dir/tools" just
fi
if ! command -v wasm-tools >/dev/null; then
    name="wasm-tools-$WASM_TOOLS_VERSION-$(uname -m | sed 's/arm64/aarch64/')-$os"
    curl -fsSL "https://github.com/bytecodealliance/wasm-tools/releases/download/v$WASM_TOOLS_VERSION/$name.tar.gz" |
        tar xz -C "$dir" && mv "$dir/$name/wasm-tools" "$dir/tools/"
fi
rustup toolchain install "$STARLING_BETA" --profile minimal --target wasm32-wasip3 >&2

src="$dir/src"
if [[ ! -d "$src/.git" ]]; then
    # A checkout without its .git (a CI cache of target/ keeps files, not
    # repositories) is no use: clone afresh.
    rm -rf "$src"
    git clone --quiet "$STARLING_REPO" "$src"
fi
git -C "$src" fetch --quiet origin "$STARLING_COMMIT"
git -C "$src" checkout --quiet --detach "$STARLING_COMMIT"
# The repository's rust-toolchain.toml picks the stable toolchain; rustup
# installs it on first use.
(
    cd "$src"
    STARLING_BETA="$STARLING_BETA" CARGO_INSTALL_ROOT="$dir" just install-componentize >&2
)
echo "$STARLING_COMMIT" >"$stamp"
"$bin" --version >&2
