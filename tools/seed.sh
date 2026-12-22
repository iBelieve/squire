#!/usr/bin/env bash
# The seed: the lexer (lang/lexer/lexer.sq), compiled. The compiler's lexer
# is written in Squire, so building the compiler takes a compiled one, which
# is checked in (lang/lexer/seed.wasm). A changed lexer does not need a new
# seed: the build compiles lexer.sq with the seed's (lang/src/lexer/host.rs).
# Make a new one before lexer.sq uses something in the language that the
# seed's lexer cannot read, or together with a change to its interface.
#
#   tools/seed.sh [COMMIT]   Make the seed with the compiler of COMMIT, one on
#                            master (by default, the last one this branch has),
#                            and record both in lang/lexer/seed.txt.
#   tools/seed.sh --verify   Make the checked-in seed again from what
#                            seed.txt records, and compare: that nothing but
#                            the source in this repository is in it.
#
# Each seed is made by a compiler with the seed before it, back to the last
# compiler that was all Rust, which made the first one.
set -euo pipefail

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$root"
seed=lang/lexer/seed.wasm
record=lang/lexer/seed.txt

tree="$(mktemp -d)"
trap 'git worktree remove --force "$tree/compiler" 2>/dev/null || true; rm -rf "$tree"' EXIT

sha256() {
    openssl dgst -sha256 -r "$1" | cut -d' ' -f1
}

# Compile the file $1 to $3 with the compiler of commit $2.
make_seed() {
    git worktree add --quiet --detach "$tree/compiler" "$2"
    cp lang/examples/seed.rs "$tree/compiler/lang/examples/seed.rs"
    CARGO_TARGET_DIR="$root/target/seed" cargo run --quiet --release --all-features \
        --manifest-path "$tree/compiler/lang/Cargo.toml" --example seed -- \
        "$1" "$tree/compiler/wit" "$3"
}

if [[ "${1:-}" == --verify ]]; then
    commit="$(sed -n 's/^commit //p' "$record")"
    # The source it was made from is the lexer in the commit on master that
    # added it, or for a new seed, the lexer as it is.
    if git diff --quiet origin/master -- "$seed" "$record"; then
        from="$(git log -1 --format=%H origin/master -- "$seed" "$record")"
        git show "$from:lang/lexer/lexer.sq" >"$tree/lexer.sq"
    else
        from="this tree"
        cp lang/lexer/lexer.sq "$tree/lexer.sq"
    fi
    [[ "$(sha256 "$tree/lexer.sq")" == "$(sed -n 's/^source //p' "$record")" ]] || {
        echo "$seed was not made from the lexer in $from: run tools/seed.sh" >&2
        exit 1
    }
    make_seed "$tree/lexer.sq" "$commit" "$tree/seed.wasm"
    cmp "$tree/seed.wasm" "$seed" || {
        echo "$seed is not what the compiler of $commit makes of the lexer in $from" >&2
        exit 1
    }
    echo "$seed is what the compiler of $commit makes of the lexer in $from"
    exit
fi

commit="$(git rev-parse --verify "${1:-$(git merge-base HEAD origin/master)}^{commit}")"
make_seed "$root/lang/lexer/lexer.sq" "$commit" "$tree/seed.wasm"
cp "$tree/seed.wasm" "$seed"
printf 'commit %s\nsource %s\n' "$commit" "$(sha256 lang/lexer/lexer.sq)" >"$record"
echo "made $seed with the compiler of $commit"
