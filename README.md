# Squire OS

A small, exploratory operating system: a tiny Rust kernel hosting WebAssembly components that connect to each other through typed interfaces. No processes. Capabilities and information-flow labels instead of ambient authority.

**North star:** a personal system that serves its user, not the companies whose apps run on it.

- **Private by construction:** apps and agents can use your data but cannot carry it off without your consent.
- **Malleable:** the running system can be inspected and changed live, like a Lisp machine or Emacs.
- **Agent-native:** AI agents are first-class users with scoped, auditable access.

## Status

Milestone 1: a Rust kernel boots on aarch64 in QEMU's `virt` machine, prints to the serial console, has a heap and a frame allocator, and takes timer interrupts. Next: embed Wasmtime and run a first `.wasm` module.

This is a hobby project, built for fun and curiosity.

## Getting started

You need [rustup](https://rustup.rs) and QEMU (`qemu-system-aarch64`: `brew install qemu` or `apt install qemu-system-arm`).

```sh
cd kernel
cargo run --release       # boot in QEMU; quit with Ctrl-A X
```

```sh
tools/check.sh            # everything CI runs: fmt, clippy, unit tests, Miri, cargo-deny, ShellCheck, QEMU boot test
tools/qemu-test.sh        # just the QEMU end-to-end boot test
```

See [kernel/README.md](kernel/README.md) for more.

## Repository layout (planned)

Squire is a monorepo: the kernel, the system components, the shell, built-in apps and, later, the Squire language all live here.

```
kernel/      Rust no_std kernel for aarch64 (boot, memory, interrupts, Wasmtime runtime, linker, scheduler)
wit/         The Squire WIT world: system interfaces, resources and labels
components/  Base components: console, storage, WASI adapter, on-device compiler, drivers
system/      Higher-level OS: init and supervisors, shell, file browser, providers
apps/        Built-in apps
lang/        The Squire language (later)
tools/       Boot image builder, QEMU runner, dev scripts
docs/        Design notes
```
