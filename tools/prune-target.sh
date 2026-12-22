#!/usr/bin/env bash
# Take what no build used any more out of target/, before CI caches it.
# Cargo never removes the old versions of a dependency it has built, and
# Swatinem/rust-cache only knows packages by name, so each update of
# Wasmtime left the last one's build in the caches, which then took longer
# to restore and pushed each other out of the repository's 10 GB.
#
#   tools/prune-target.sh mark     before the builds (after restoring)
#   tools/prune-target.sh prune    after them
#
# Cargo reads the fingerprint of everything a build uses, fresh or not.
# `mark` makes every fingerprint look last read in 1970, and `prune` removes
# the ones that still do, with what was built for them. On a file system
# that does not record reads (noatime), it removes nothing.
set -euo pipefail

cd "$(dirname "${BASH_SOURCE[0]}")/.."
[[ -d target ]] || exit 0

# Cargo's folders: target/[TRIPLE/]PROFILE/build/PACKAGE/HASH/fingerprint.
fingerprints() {
    find target -mindepth 6 -maxdepth 7 -path '*/build/*/*/fingerprint/*' -type f "$@"
}

case "${1:-}" in
mark)
    fingerprints -exec touch -a -d @0 {} +
    ;;
prune)
    probe=$(mktemp -p target prune.XXXXXX)
    echo probe >"$probe"
    touch -a -d @0 "$probe"
    cat "$probe" >/dev/null
    read_at=$(stat -c %X "$probe")
    rm -f "$probe"
    if [[ "$read_at" == 0 ]]; then
        echo "this file system does not record reads: nothing pruned"
        exit 0
    fi
    before=$(du -sm target | cut -f1)
    # A unit is unused if none of its fingerprint files was read.
    comm -23 \
        <(fingerprints -printf '%h\n' | sort -u) \
        <(fingerprints -newerat @1 -printf '%h\n' | sort -u) |
        while read -r unit; do
            rm -rf "$(dirname "$unit")"
        done
    echo "pruned target/ from $before to $(du -sm target | cut -f1) MB"
    ;;
*)
    echo "usage: tools/prune-target.sh mark|prune" >&2
    exit 2
    ;;
esac
