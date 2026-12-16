# Squire OS

A small, exploratory operating system: a tiny Rust kernel hosting WebAssembly components that connect to each other through typed interfaces. No processes. Capabilities and information-flow labels instead of ambient authority.

**North star:** a personal system that serves its user, not the companies whose apps run on it.

- **Private by construction:** apps and agents can use your data but cannot carry it off without your consent.
- **Malleable:** the running system can be inspected and changed live, like a Lisp machine or Emacs.
- **Agent-native:** AI agents are first-class users with scoped, auditable access.

## Status

Milestone 5: init and composition. The kernel starts one component, **init** ([`system/init`](system/init)), and gives it an interface no other component gets ([`wit/init.wit`](wit/init.wit)): compile a component, compose components, start an instance with each import linked to the kernel or to another instance, and run it. Init reads the **composition graph** ([`system/boot.graph`](system/boot.graph)) and does what it says:

```
component hello = apps/hello.wasm
instance hello = hello
    console <- kernel
run hello Squire
```

So the graph is the boot configuration and the security policy in one: a component can use exactly what its links give it, and a component with an import left unlinked does not start. Take out hello's console link and hello cannot log (`system/tests/no-console.graph`, which the QEMU test checks). The kernel's own capabilities, the console and a clock, are imports like any other.

The graph also wires `ping` to `pong` both ways from milestone 4: over **kernel links** to one shared `pong` instance (each component in its own Wasmtime store, the kernel forwarding every call, [`crates/link`](crates/link)), and composed with `pong` into one component on the device (**fused links**, no kernel code between them). `ping` times its calls itself with the clock it is linked to. Under QEMU (Pulley interpreter, release build) a call that does nothing costs about 1.3 µs over a fused link and 4.9 µs over a kernel link, against 0.7 to 1 µs for a call inside one component.

Milestones 1 (boot on aarch64 in QEMU's `virt` machine), 2 (Wasmtime compiling on the device), 3 (apps as components in the `squire:console` world, [`wit/console.wit`](wit/console.wit)) and 4 (two components talking) are done too. Next: async and scheduling.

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

1. `cargo` builds `components/compiler` (Wasmtime's Cranelift compiler), init (`system/init`), the apps (`apps/hello`, `apps/ping`) and the services (`components/pong`) for `wasm32-unknown-unknown`. `wit-bindgen` generates their bindings and embeds their WIT worlds.
2. `tools/mkimage` turns them into components (packaging, not compilation), precompiles the compiler to Pulley bytecode, and packs it with the other components and the composition graph into `boot.img`, a tar archive.

On the device, every boot:

1. QEMU loads the kernel and hands it `boot.img` as an initrd.
2. The kernel loads the precompiled compiler component into Wasmtime.
3. The compiler compiles init to Pulley bytecode, on the device, and the kernel starts it with the console and `squire:init/kernel`. The words after `--` on the kernel command line are init's arguments: the graphs to follow, if not `system/boot.graph`.
4. Init follows the graph: it has the kernel compile each component it names, start instances with the links it lists, and call their `run` exports. `hello` greets its arguments through `print`.
5. `ping` imports `pong`, so the graph runs it twice: once linked to the `pong` instance through the kernel, once composed with `pong` into one component by the compiler. `ping` times calls of each kind both ways.

The kernel and `squire-mkimage run` (the same on a host, for debugging) share this code: [`crates/runtime`](crates/runtime).

Only the compiler is compiled on the host, because the device needs a compiler to start with. Everything else is compiled by the device itself. All three Wasmtime users (mkimage, the compiler component and the kernel) share one engine configuration (`crates/engine`) and one pinned Wasmtime version.

## Repository layout

Squire is a monorepo: the kernel, the system components, the shell, built-in apps and, later, the Squire language all live here. One Cargo workspace; each crate builds for its own target.

```
kernel/      Rust no_std kernel for aarch64 (boot, memory, interrupts, Wasmtime runtime, linker, scheduler)
wit/         The Squire WIT worlds: system interfaces, resources and labels (today: console, clock, init, the compiler, ping)
components/  Base components: on-device compiler and pong (today); console, storage, WASI adapter, drivers (planned)
crates/      Rust libraries shared by the kernel, components and tools (Wasmtime config, kernel links, the boot image runtime)
system/      Higher-level OS: init and the boot composition graph (today); supervisors, shell, file browser, providers (planned)
apps/        Built-in apps (today: hello and ping, squire:console components)
lang/        The Squire language (later)
tools/       Boot image builder (mkimage), QEMU runner, dev scripts
docs/        Design notes (planned)
```
