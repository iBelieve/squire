#!/usr/bin/env bash
# The seed: the part of the compiler that is written in Squire (lang/parser: the
# lexer, the parser and packages), compiled. Building the compiler takes a
# compiled one, which is checked in (lang/parser/seed.wasm). A change to that
# part does not need a new seed: the compiler compiles it with the seed
# (lang/src/front/host.rs). Make a new one before its source uses something in
# the language that the seed cannot read, or together with a change to how it
# writes what it gives (lang/parser/wire.sq) or to its interface. One that is
# up to date also saves the compiler the time to compile it as it starts.
#
#   tools/seed.sh [COMMIT]   Make the seed with the compiler of COMMIT, one on
#                            master (by default, the last one this branch has),
#                            and record both in lang/parser/seed.txt, with
#                            the version of Rust that built the compiler:
#                            the seed has code that Rust compiled in it.
#   tools/seed.sh --verify   Make the checked-in seed again from what
#                            seed.txt records, and compare: that nothing but
#                            the source in this repository is in it.
#
# Each seed is made by a compiler with the seed before it, back to the last
# compiler that was all Rust, which made the first one (then only a lexer, in
# lang/lexer).
set -euo pipefail

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$root"
parser=lang/parser
seed=$parser/seed.wasm
record=$parser/seed.txt

# Always the same folder, for the same bytes: compilers from before
# `--remap-path-prefix` in lang/rt/link.rs put its path in what they compile.
tree=/tmp/squire-seed
mkdir "$tree" || {
    echo "if nothing else makes a seed now, delete $tree" >&2
    exit 1
}
trap 'git worktree remove --force "$tree/compiler" 2>/dev/null || true; rm -rf "$tree"' EXIT

# The SHA-256 of the files of the package in the folder $1, one after another,
# as lang/src/front/host.rs has it.
source_of() {
    (export LC_ALL=C && cat "$1"/*.sq*) | openssl dgst -sha256 -r | cut -d' ' -f1
}

# Copy the parser in the folder $1 to $tree, without its tests: they are in no
# seed, so a change to them needs none.
copy_parser() {
    mkdir -p "$tree/$parser"
    cp "$1"/*.sq* "$tree/$parser"
    rm -f "$tree/$parser"/*_test.sq
}

rust_here() { rustc --version | cut -d' ' -f2; }

# Compile the package in the folder $1 to $3 with the compiler of commit $2,
# built with version $4 of Rust.
make_seed() {
    if [[ "$4" != "$(rust_here)" ]]; then
        rustup toolchain install "$4" --profile minimal --target wasm32-unknown-unknown
        export RUSTUP_TOOLCHAIN="$4"
    fi
    git worktree add --quiet --detach "$tree/compiler" "$2"
    cp lang/examples/seed.rs "$tree/compiler/lang/examples/seed.rs"
    CARGO_TARGET_DIR="$root/target/seed" cargo run --quiet --release --all-features \
        --manifest-path "$tree/compiler/lang/Cargo.toml" --example seed -- \
        "$1" "$tree/compiler/wit" "$3"
}

if [[ "${1:-}" == --verify ]]; then
    commit="$(sed -n 's/^commit //p' "$record")"
    # The source it was made from is the parser in the commit on master that
    # added it, or for a new seed, the parser as it is.
    if git diff --quiet origin/master -- "$seed" "$record"; then
        from="$(git log -1 --format=%H origin/master -- "$seed" "$record")"
        mkdir "$tree/then"
        git archive "$from" "$parser" | tar -x -C "$tree/then"
        copy_parser "$tree/then/$parser"
    else
        from="this tree"
        copy_parser "$parser"
    fi
    [[ "$(source_of "$tree/$parser")" == "$(sed -n 's/^source //p' "$record")" ]] || {
        echo "$seed was not made from the parser in $from: run tools/seed.sh" >&2
        exit 1
    }
    make_seed "$tree/$parser" "$commit" "$tree/seed.wasm" "$(sed -n 's/^rust //p' "$record")"
    cmp "$tree/seed.wasm" "$seed" || {
        echo "$seed is not what the compiler of $commit makes of the parser in $from" >&2
        exit 1
    }
    echo "$seed is what the compiler of $commit makes of the parser in $from"
    exit
fi

commit="$(git rev-parse --verify "${1:-$(git merge-base HEAD origin/master)}^{commit}")"
rust="$(rust_here)"
copy_parser "$parser"
make_seed "$tree/$parser" "$commit" "$tree/seed.wasm" "$rust"
cp "$tree/seed.wasm" "$seed"
printf 'commit %s\nrust %s\nsource %s\n' "$commit" "$rust" "$(source_of "$tree/$parser")" >"$record"
echo "made $seed with the compiler of $commit"
