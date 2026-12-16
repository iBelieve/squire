# Squire OS

A small, exploratory operating system: a tiny Rust kernel hosting WebAssembly components that connect to each other through typed interfaces. No processes. Capabilities and information-flow labels instead of ambient authority.

**North star:** a personal system that serves its user, not the companies whose apps run on it.

- **Private by construction:** apps and agents can use your data but cannot carry it off without your consent.
- **Malleable:** the running system can be inspected and changed live, like a Lisp machine or Emacs.
- **Agent-native:** AI agents are first-class users with scoped, auditable access.

## Status

Milestone 3: apps are WebAssembly components. The boot image carries Wasmtime's own compiler, built as a WebAssembly component and precompiled to Pulley bytecode; at boot the kernel uses it to compile the `hello` app component on the device, then runs it in the `squire:console` WIT world ([`wit/console.wit`](wit/console.wit)). Strings cross the boundary both ways: the kernel hands `hello` its arguments from the command line, and `hello` prints through the console import. Milestones 1 (boot on aarch64 in QEMU's `virt` machine, serial console, frame allocator, heap, timer interrupts) and 2 (Wasmtime compiling on the device) are done too. Next: two components talking to each other, linked inside the kernel.

This is a hobby project, built for fun and curiosity.

## Getting started

You need [rustup](https://rustup.rs) and QEMU (`qemu-system-aarch64`: `brew install qemu` or `apt install qemu-system-arm`). `rust-toolchain.toml` pulls in the targets and components (aarch64, wasm32, `llvm-tools`).

```sh
cd kernel
cargo run --release       # build the kernel and boot image, boot in QEMU; quit with Ctrl-A X
```

```sh
tools/check.sh            # everything CI runs: fmt, clippy, unit tests, Miri, cargo-deny, ShellCheck, QEMU boot test
tools/qemu-test.sh        # just the QEMU end-to-end boot test
tools/build-image.sh      # just the boot image (target/squire/boot.img)
```

See [kernel/README.md](kernel/README.md) for more.

## How a program gets to run

On the host, once per build:

1. `cargo` builds `components/compiler` (Wasmtime's Cranelift compiler) and `apps/hello` for `wasm32-unknown-unknown`. `wit-bindgen` generates their bindings and embeds their WIT worlds.
2. `tools/mkimage` turns both into components (packaging, not compilation), precompiles the compiler to Pulley bytecode, and packs it with the `hello` component into `boot.img`, a tar archive.

On the device, every boot:

1. QEMU loads the kernel and hands it `boot.img` as an initrd.
2. The kernel loads the precompiled compiler component into Wasmtime.
3. The compiler compiles the `hello` component to Pulley bytecode, on the device.
4. The kernel instantiates it with the one import its world allows, `squire:console/console`, and calls its `run` export with the arguments after `--` on the kernel command line. `hello` greets them through `print`.

Only the compiler is compiled on the host, because the device needs a compiler to start with. Everything else is compiled by the device itself. All three Wasmtime users (mkimage, the compiler component and the kernel) share one engine configuration (`crates/engine`) and one pinned Wasmtime version.

## Repository layout

Squire is a monorepo: the kernel, the system components, the shell, built-in apps and, later, the Squire language all live here. One Cargo workspace; each crate builds for its own target.

```
kernel/      Rust no_std kernel for aarch64 (boot, memory, interrupts, Wasmtime runtime, linker, scheduler)
wit/         The Squire WIT worlds: system interfaces, resources and labels (today: the console app world and the compiler)
components/  Base components: on-device compiler (today); console, storage, WASI adapter, drivers (planned)
crates/      Rust libraries shared by the kernel, components and tools (today: the Wasmtime engine config)
system/      Higher-level OS: init and supervisors, shell, file browser, providers (planned)
apps/        Built-in apps (today: hello, a squire:console component)
lang/        The Squire language (later)
tools/       Boot image builder (mkimage), QEMU runner, dev scripts
docs/        Design notes (planned)
```
