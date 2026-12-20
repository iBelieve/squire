# Files of a world, run both ways

A Squire file that names a WIT world on its first line, starts with
`use` lines, or is a service (a `package` line and `interface` and
`service` blocks) is a component of that world (`lang/src/module.rs`). The tests in `lang/src/compile/tests.rs`
run the files here interpreted (`Module`, the reference) and compiled
(`lang/src/compile/wit.rs`), call their exports, give their imports'
arguments back, and check that both print the same.

- `abi.wit`: the worlds, with every WIT type a Squire file can use.
- `abi.sq`: passes each of them across the boundary, both ways.
- `drops.sq`: resources the file makes, dropped as in the REPL.
- `tasks.sq`: an async export that runs tasks, which wait on an async
  import.
- `uses.sq`: an app that names no world, only `use` lines: its world is
  `squire:console/app` (from `wit/console.wit`) plus what they name.
- `service.sq`: a service that defines its contracts in Squire
  (`package`, `interface Forms`, `service Points`, and `service
  test:abi/Swapper` serving another package's): the test checks the WIT
  generated from it, then runs it both ways.
