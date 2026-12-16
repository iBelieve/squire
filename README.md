# Squire OS

A small, exploratory operating system: a tiny Rust kernel hosting WebAssembly components that connect to each other through typed interfaces. No processes. Capabilities and information-flow labels instead of ambient authority.

**North star:** a personal system that serves its user, not the companies whose apps run on it.

- **Private by construction:** apps and agents can use your data but cannot carry it off without your consent.
- **Malleable:** the running system can be inspected and changed live, like a Lisp machine or Emacs.
- **Agent-native:** AI agents are first-class users with scoped, auditable access.

## Status

Milestone 4: two components talking to each other. The `ping` app imports the `pong` interface ([`wit/ping.wit`](wit/ping.wit)), which the `pong` service component exports, and the kernel links the two in two ways and times the calls:

- **Kernel links** keep each component in its own Wasmtime store, with its own memory limit, and the kernel forwards every call, swapping resource handles between the two ([`crates/link`](crates/link)). For now a trap in `pong` still traps `ping` too; kernel links are where turning it into an error for the caller, and restarting `pong`, will go.
- **Fused links** have the on-device compiler compose `ping` and `pong` into one component, so Wasmtime compiles each call into a direct adapter and no kernel code runs. The two then share one store and one fate.

Under QEMU (Pulley interpreter, release build) a call that does nothing costs about 1.2 µs over a fused link and 5.7 µs over a kernel link, against 0.8 µs for a call inside one component; see the `bench:` table on the serial console. Milestones 1 (boot on aarch64 in QEMU's `virt` machine), 2 (Wasmtime compiling on the device) and 3 (apps as components in the `squire:console` world, [`wit/console.wit`](wit/console.wit)) are done too. Next: init and composition, a root component that wires the system from a graph.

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

1. `cargo` builds `components/compiler` (Wasmtime's Cranelift compiler), the apps (`apps/hello`, `apps/ping`) and the services (`components/pong`) for `wasm32-unknown-unknown`. `wit-bindgen` generates their bindings and embeds their WIT worlds.
2. `tools/mkimage` turns them into components (packaging, not compilation), precompiles the compiler to Pulley bytecode, and packs it with the other components into `boot.img`, a tar archive.

On the device, every boot:

1. QEMU loads the kernel and hands it `boot.img` as an initrd.
2. The kernel loads the precompiled compiler component into Wasmtime.
3. The compiler compiles the services and apps to Pulley bytecode, on the device.
4. The kernel instantiates each app with the console (`squire:console/console`) and the services it imports from, and calls its `run` export with the arguments after `--` on the kernel command line. `hello` greets them through `print`.
5. `ping` imports `pong`, so it runs twice: once linked to a `pong` instance through the kernel, once composed with `pong` into one component by the compiler. The kernel times calls of each kind both ways.

The kernel and `squire-mkimage run` (the same on a host, for debugging) share this code: [`crates/runtime`](crates/runtime).

Only the compiler is compiled on the host, because the device needs a compiler to start with. Everything else is compiled by the device itself. All three Wasmtime users (mkimage, the compiler component and the kernel) share one engine configuration (`crates/engine`) and one pinned Wasmtime version.

## Repository layout

Squire is a monorepo: the kernel, the system components, the shell, built-in apps and, later, the Squire language all live here. One Cargo workspace; each crate builds for its own target.

```
kernel/      Rust no_std kernel for aarch64 (boot, memory, interrupts, Wasmtime runtime, linker, scheduler)
wit/         The Squire WIT worlds: system interfaces, resources and labels (today: the console app world and the compiler)
components/  Base components: on-device compiler and pong (today); console, storage, WASI adapter, drivers (planned)
crates/      Rust libraries shared by the kernel, components and tools (Wasmtime config, kernel links, the boot image runtime)
system/      Higher-level OS: init and supervisors, shell, file browser, providers (planned)
apps/        Built-in apps (today: hello and ping, squire:console components)
lang/        The Squire language (later)
tools/       Boot image builder (mkimage), QEMU runner, dev scripts
docs/        Design notes (planned)
```
