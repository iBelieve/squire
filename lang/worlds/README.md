# Files of a world, run both ways

A Squire file that names a WIT world on its first line, starts with
`use` lines, or is a package file (a `package` line and `interface` and
`provide` blocks) is a component of that world (`lang/src/module.rs`). The tests in `lang/src/compile/tests.rs`
run the files here interpreted (`Module`, the reference) and compiled
(`lang/parser/world_code.sq`), call their exports, give their imports'
arguments back, and check that both print the same.

- `abi.wit`: the worlds, with every WIT type a Squire file can use.
- `abi.sq`: passes each of them across the boundary, both ways.
- `drops.sq`: resources the file makes, dropped as in the REPL.
- `res.wit` + `res.sq`: resources both ways: the host's tallies, which
  the file imports (made, lent, given, kept, in lists, records, tuples
  and options), and the file's counters (a class) and files (a resource),
  which it exports. What the host and the file print shows when each
  one drops.
  The tests also run `res.sq` as a package file that serves the same
  interface in a `provide test:res/Api` block.
- `tasks.sq`: an async export that runs tasks, which wait on async imports:
  while one waits, the others run. The tests also make several calls of it
  at once, which overlap.
- `limits.sq`: time limits on work that waits for the host, and what its
  `defer`s do once it is stopped; `limits.out` is what it prints
  (`SQUIRE_BLESS=1` writes it).
- `streams.wit` + `streams.sq`: streams of bytes both ways, alone and in
  records. Compiled only: the interpreter's host has no streams. The tests
  (`lang/src/compile/stream_tests.rs`) are its host.
- `uses.sq`: an app that names no world, only `use` lines: its world is
  `squire:console/app` (from `wit/console.wit`) plus what they name.
- `twice.sq`: an app that imports one interface three times, under two
  names and as itself, and says what two of the imports are for.
- `package.sq`: a package file that defines its contracts in Squire
  (`package`, `interface Forms`, `provide Points`, and `provide
  test:abi/Swapper` serving another package's; `interface Archive` is a
  contract with a resource, which nothing here serves): the test checks
  the WIT generated from it, then runs it both ways. Some of its functions
  have optional and symmetric parameters, which the WIT notes in their
  documentation; `Host.many` in `abi.wit` has such a note written by hand.
- `respkg.sq`: a package file whose block defines a class and a resource,
  which become WIT resources (constructor, methods, a static function,
  lent and given): the test checks their WIT, then runs it both ways
  with the harness of `res.sq`.
