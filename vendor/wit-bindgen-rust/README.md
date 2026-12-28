# wit-bindgen-rust 0.64.1, patched

The crate from crates.io, with one fix (`patch.diff`), used through
`[patch.crates-io]` in the workspace's Cargo.toml. Its tests are left out.

0.64.1 makes Rust that does not compile (E0506) for an exported function
that is lent a list of resources, such as paint's `draw`, which is lent each
image's `shared-buffer` in its list of shapes: every handle in the list went
into one local, which the next one overwrote while the first was still
borrowed. The fix keeps each handle in a box of its own until the call
returns.

Drop this folder, and its lines in Cargo.toml, once a wit-bindgen release
has the fix.
