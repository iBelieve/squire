# Packages, run both ways

Squire programs in more than one file (`lang/src/package.rs`): folders with
a `package.sqd`. The tests in `lang/src/compile/tests.rs` run them
interpreted and compiled, as they do the files in `lang/worlds`, whose WIT
they use, and check that both print the same.

- `app`: an app (`main.sq`) with modules, two of which use each other, and
  both libraries. Its names, its modules' and the libraries' overlap.
- `service`: a service, whose `provide` blocks are in its `main.sq` and whose
  state is in modules. One block takes its types from a module and a library.
- `geometry`: a library (`lib.sq`), which passes on what a module of its
  own defines, and uses the other one.
- `text`: a library with a module in a folder.
- `rust`: a service with a Rust crate of its own, which mkimage joins with
  it (`tools/mkimage/src/squire.rs`, whose tests run it).
