# Packages, run both ways

Squire programs in more than one file (`lang/src/package.rs`): folders with
a `package.sqd`. The tests in `lang/src/compile/tests.rs` run them
interpreted and compiled, as they do the files in `lang/worlds`, whose WIT
they use, and check that both print the same.

- `app`: an app (`main.sq`) with modules, two of which use each other, and
  both libraries. Its names, its modules' and the libraries' overlap.
- `service`: a service, whose `provide` block is in its `main.sq` and whose
  state is in a module.
- `geometry`: a library (`lib.sq`), which passes on what a module of its
  own defines, and uses the other one.
- `http`: the tests of [`lib/http`](../../lib/http): what it makes of URLs
  and of responses, whole, cut anywhere, and broken.
- `shell`: the tests of [`lib/terminal`](../../lib/terminal) and of the
  shell's names and links ([`system/shell/pure`](../../system/shell/pure)).
- `text`: a library with a module in a folder.
