# Third-party code

## wasmtime

Wasmtime 51.0.1 from crates.io, with one change, `wasmtime.patch`: a
`Config::winch_callable` option, so that an engine without a compiler can
load code that Winch compiled.

Wasmtime checks, when it loads precompiled code, that the code was compiled
for the engine's settings, including whether Winch compiled it (Winch calls
functions with a convention of its own). An engine says so only through
`Config::strategy`, which exists only with a compiler built in, and Wasmtime's
compilers need `std`. The kernel is `no_std` and has no compiler, so without
the patch it could never load the code that the on-device compiler produces
with Winch, the fast first tier.

The root `Cargo.toml` points `[patch.crates-io]` here. Drop this copy, the
patch and that entry once a Wasmtime release has the option (or another way
to do the same); and keep it at the exact version the workspace pins.

To update it to a new Wasmtime version:

```sh
rm -rf third_party/wasmtime
cp -r ~/.cargo/registry/src/*/wasmtime-<version> third_party/wasmtime
rm -f third_party/wasmtime/{.cargo_vcs_info.json,.cargo-ok,Cargo.lock,Cargo.toml.orig}
rm -rf third_party/wasmtime/proptest-regressions
(cd third_party/wasmtime && patch -p1 < ../wasmtime.patch)
```
