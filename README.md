# Squire OS

A small, exploratory operating system: a tiny Rust kernel hosting WebAssembly components that connect to each other through typed interfaces. No processes. Capabilities and information-flow labels instead of ambient authority.

**North star:** a personal system that serves its user, not the companies whose apps run on it.

- **Private by construction:** apps and agents can use your data but cannot carry it off without your consent.
- **Malleable:** the running system can be inspected and changed live, like a Lisp machine or Emacs.
- **Agent-native:** AI agents are first-class users with scoped, auditable access.

## Status

Milestone 6: async and scheduling. Everything runs as a task on the kernel's scheduler ([`crates/sched`](crates/sched)): init, each instance it spawns, and the kernel's own bookkeeping. Every call into WebAssembly is async (Wasmtime's `call_async`), and a guest gives the CPU back in two ways: when it waits, and when the timer interrupt advances Wasmtime's epoch, 100 times a second. So a component that loops forever without calling anything still shares the CPU. The composition graph can `spawn` an instance's `run` in a task of its own:

```
component spinner = apps/spinner.wasm
instance spinner-1 = spinner
    console <- kernel
    clock <- kernel
instance spinner-2 = spinner
    console <- kernel
    clock <- kernel
spawn spinner-1
spawn spinner-2
```

Both spinners count in a loop that never ends and never waits, and both keep printing their progress, as does everything else (the QEMU test checks it). The kernel is also an async host for the component model, the ABI that WASI 0.3 is built on: apps export `run` as an `async func`, and the kernel's timer (`squire:clock/timer`, [`wit/clock.wit`](wit/clock.wit)) is one. `beat` ([`apps/beat`](apps/beat)) waits on it twice at once, a tick every 300 ms and a tock every 500 ms, so they interleave inside one component.

Milestone 5 made init ([`system/init`](system/init)) the one component the kernel starts, with an interface no other component gets ([`wit/init.wit`](wit/init.wit)): compile a component, compose components, start an instance with each import linked to the kernel or to another instance, and run or spawn it. Init follows the **composition graph** ([`system/boot.graph`](system/boot.graph)), which is the boot configuration and the security policy in one: a component can use exactly what its links give it, and a component with an import left unlinked does not start. Take out hello's console link and hello cannot log (`system/tests/no-console.graph`, which the QEMU test checks).

The graph also wires `ping` to `pong` both ways from milestone 4: over **kernel links** to one shared `pong` instance (each component in its own Wasmtime store, the kernel forwarding every call, [`crates/link`](crates/link)), and composed with `pong` into one component on the device (**fused links**, no kernel code between them). Under QEMU (Pulley interpreter, release build) a call that does nothing costs about 2.6 µs over a fused link and 30 to 37 µs over a kernel link, against 0.8 to 1.2 µs for a call inside one component. Before milestone 6 it was 1.3 and 4.9 µs: Wasmtime's component-model concurrency, which the async host needs, keeps track of a task for every call between components, and the kernel link now waits its turn for the callee and calls it on a fiber of its own.

Milestones 1 (boot on aarch64 in QEMU's `virt` machine), 2 (Wasmtime compiling on the device), 3 (apps as components in the `squire:console` world, [`wit/console.wit`](wit/console.wit)) and 4 (two components talking) are done too. Next: the first driver as a component.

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

1. `cargo` builds `components/compiler` (Wasmtime's Cranelift compiler), init (`system/init`), the apps (`apps/hello`, `apps/ping`, `apps/spinner`, `apps/beat`) and the services (`components/pong`) for `wasm32-unknown-unknown`. `wit-bindgen` generates their bindings and embeds their WIT worlds.
2. `tools/mkimage` turns them into components (packaging, not compilation), precompiles the compiler to Pulley bytecode, and packs it with the other components and the composition graph into `boot.img`, a tar archive.

On the device, every boot:

1. QEMU loads the kernel and hands it `boot.img` as an initrd.
2. The kernel loads the precompiled compiler component into Wasmtime.
3. The compiler compiles init to Pulley bytecode, on the device, and the kernel starts it, as a task on its scheduler, with the console and `squire:init/kernel`. The words after `--` on the kernel command line are init's arguments: the graphs to follow, if not `system/boot.graph`.
4. Init follows the graph: it has the kernel compile each component it names, start instances with the links it lists, and call their `run` exports. `hello` greets its arguments through `print`.
5. `ping` imports `pong`, so the graph runs it twice: once linked to the `pong` instance through the kernel, once composed with `pong` into one component by the compiler. `ping` times calls of each kind both ways.
6. Init spawns two `spinner` instances, which run forever in tasks of their own, and runs `beat` while they do. Once init is done the spinners keep going, preempted by the timer, alongside the kernel's own task.

The kernel and `squire-mkimage run` (the same on a host, for debugging) share this code: [`crates/runtime`](crates/runtime).

Only the compiler is compiled on the host, because the device needs a compiler to start with. Everything else is compiled by the device itself. All three Wasmtime users (mkimage, the compiler component and the kernel) share one engine configuration (`crates/engine`) and one pinned Wasmtime version.

## Repository layout

Squire is a monorepo: the kernel, the system components, the shell, built-in apps and, later, the Squire language all live here. One Cargo workspace; each crate builds for its own target.

```
kernel/      Rust no_std kernel for aarch64 (boot, memory, interrupts, Wasmtime runtime, linker, scheduler)
wit/         The Squire WIT worlds: system interfaces, resources and labels (today: console, clock and timer, init, the compiler, ping, demos)
components/  Base components: on-device compiler and pong (today); console, storage, WASI adapter, drivers (planned)
crates/      Rust libraries shared by the kernel, components and tools (Wasmtime config, kernel links, the boot image runtime, the scheduler)
system/      Higher-level OS: init and the boot composition graph (today); supervisors, shell, file browser, providers (planned)
apps/        Built-in apps (today: hello, ping, spinner and beat, squire:console components)
lang/        The Squire language (later)
tools/       Boot image builder (mkimage), QEMU runner, dev scripts
docs/        Design notes (planned)
```
