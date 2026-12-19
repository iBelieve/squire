# Files of a world, run both ways

A Squire file that names a WIT world on its first line is a component of
that world (`lang/src/module.rs`). The tests in `lang/src/compile/tests.rs`
run the files here interpreted (`Module`, the reference) and compiled
(`lang/src/compile/wit.rs`), call their exports, give their imports'
arguments back, and check that both print the same.

- `abi.wit`: the worlds, with every WIT type a Squire file can use.
- `abi.sq`: passes each of them across the boundary, both ways.
- `drops.sq`: resources the file makes, dropped as in the REPL.
- `res.wit` + `res.sq`: resources both ways: the host's tallies, which
  the file imports (made, lent, given, kept, in lists, records and
  options), and the file's counters (a class) and files (a resource),
  which it exports. What the host and the file print shows when each
  one drops.
- `tasks.sq`: an async export that runs tasks, which wait on an async
  import.
