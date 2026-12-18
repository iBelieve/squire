# Squire OS

A small, exploratory operating system: a tiny Rust kernel hosting WebAssembly components that connect to each other through typed interfaces. No processes. Capabilities and information-flow labels instead of ambient authority.

**North star:** a personal system that serves its user, not the companies whose apps run on it.

- **Private by construction:** apps and agents can use your data but cannot carry it off without your consent.
- **Malleable:** the running system can be inspected and changed live, like a Lisp machine or Emacs.
- **Agent-native:** AI agents are first-class users with scoped, auditable access.

## Status

Tiered compiles: components run as **native code**, compiled on the device by **Winch** first and by **Cranelift** in the background. Winch, Wasmtime's single-pass compiler, compiles about 3 to 4 times faster than Cranelift, so components start soon; once an instance of a component starts and the compiler has been idle for half a second, a second compiler instance recompiles it with Cranelift and swaps the result into the compile cache, so everything that starts afterwards (a new instance, an instance restarting after a trap) runs the faster code. Running instances keep their code: Wasmtime cannot swap code under them. Winch's code raises traps by faulting (an undefined instruction where the trap is), so the kernel's exception handler hands faults in WebAssembly code to Wasmtime's trap handler. Loading Winch's code without a compiler built in takes a small Wasmtime patch, so Squire builds Wasmtime from its fork, [iBelieve/wasmtime](https://github.com/iBelieve/wasmtime) (branch `squire_patched`: a Wasmtime release plus Squire's patches, one commit each). `code=optimized` (Cranelift only) and `code=pulley` (the interpreter, as before) are there to compare:

| QEMU, release kernel | `code=tiered` (Winch first) | `code=optimized` (Cranelift) | `code=pulley` |
| --- | --- | --- | --- |
| compile init (48 KB) | 1.5 s | 4.1 s | 2.8 s |
| compile hello (21 KB) | 0.3 s | 1.3 s | 0.8 s |
| call in one component | 91 ns | 59 ns | 765 ns |
| fused call to pong.nop | 0.12 µs | 0.09 µs | 2.5 µs |

Calls over fused links are nearly as fast in Winch's code as in Cranelift's because of a second patch in Squire's Wasmtime fork: Winch now handles the fused adapter's task bookkeeping inline, as Cranelift does, rather than calling the host on every call (5.7 µs before).

Milestone 7: compile once, compile fast. The compiler component now runs as **native aarch64 code** instead of Pulley bytecode: the boot image carries it precompiled both ways, and the kernel makes the pages of its code read-only and executable (and plain data again when it is unloaded). Native code needs nothing else from the kernel: with signals-based traps off, it checks bounds and raises traps by calling into Wasmtime, as Pulley does. What it compiles is still Pulley bytecode. Every component it compiles goes into a **compile cache** for the rest of the boot ([`crates/runtime/src/cache.rs`](crates/runtime/src/cache.rs)), keyed by a SHA-256 of the component and of the Wasmtime version and engine configuration, so the same component is compiled once. The QEMU test composes `ping` with `pong` twice and checks the second comes from the cache.

| init (48 KB) compiled with | Pulley compiler | native compiler |
| --- | --- | --- |
| host (`squire-mkimage run`, x86_64) | 2.2 s | 0.13 s |
| QEMU (release kernel, TCG on x86_64) | 53.6 s | 3.2 s |

`compiler=pulley` on the kernel command line (or `squire-mkimage run --compiler pulley`) brings back the Pulley compiler to compare. The compiler is still the one thing compiled on the host; persisting the cache across boots comes with storage.

Milestone 8, built before 7: the first driver as a component. The PL011 UART driver ([`drivers/pl011`](drivers/pl011)) is an ordinary component. The kernel gives it a device ([`wit/hw.wit`](wit/hw.wit)): the UART's registers, only those it needs and only the bits it may write (the kernel keeps the line setup for its own console), and its interrupt line, which the driver waits on. Typing at the serial console reaches the **shell** ([`system/shell`](system/shell)) through the driver, over a kernel link to `squire:serial/port` ([`wit/serial.wit`](wit/serial.wit)). The composition graph ([`system/boot.graph`](system/boot.graph)) is now just that:

```
component pl011 = drivers/pl011.wasm
instance serial = pl011 restart
    console <- kernel
    device <- kernel uart

component shell = system/shell.wasm
instance shell = shell
    console <- kernel
    port <- serial
spawn shell
```

Typing Ctrl-\ makes the driver trap on purpose. The planning doc's crash decision is now built: the instance is gone, the call in progress fails, and its supervisor decides on a restart. The shell's `read` returns `result<list<u8>, string>`, so the shell gets an error rather than trapping too; `restart` in the graph has the kernel start a fresh driver in its place (at most 5 times a minute), and the shell carries on with it. The QEMU test types commands, crashes the driver and checks the shell still answers.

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

Milestone 5 made init ([`system/init`](system/init)) the one component the kernel starts, with an interface no other component gets ([`wit/init.wit`](wit/init.wit)): compile a component, compose components, start an instance with each import linked to the kernel or to another instance, and run or spawn it. Init follows the **composition graph** (the demos are in [`system/demos.graph`](system/demos.graph)), which is the boot configuration and the security policy in one: a component can use exactly what its links give it, and a component with an import left unlinked does not start. Take out hello's console link and hello cannot log (`system/tests/no-console.graph`, which the QEMU test checks).

The graph also wires `ping` to `pong` both ways from milestone 4: over **kernel links** to one shared `pong` instance (each component in its own Wasmtime store, the kernel forwarding every call, [`crates/link`](crates/link)), and composed with `pong` into one component on the device (**fused links**, no kernel code between them). Under QEMU (Pulley interpreter, release build) a call that does nothing costs about 2.6 µs over a fused link and 27 to 37 µs over a kernel link, against 0.8 to 1.2 µs for a call inside one component. Before milestone 6 it was 1.3 and 4.9 µs: Wasmtime's component-model concurrency, which the async host needs, keeps track of a task for every call between components, and the kernel link now waits its turn for the callee and calls it on a fiber of its own.

Milestones 1 (boot on aarch64 in QEMU's `virt` machine), 2 (Wasmtime compiling on the device), 3 (apps as components in the `squire:console` world, [`wit/console.wit`](wit/console.wit)) and 4 (two components talking) are done too. Next: a tiny shell that starts and stops components, and storage.

This is a hobby project, built for fun and curiosity.

## Getting started

You need [rustup](https://rustup.rs) and QEMU (`qemu-system-aarch64`: `brew install qemu` or `apt install qemu-system-arm`). `rust-toolchain.toml` pulls in the targets and components (aarch64, wasm32, `llvm-tools`).

```sh
cd kernel
cargo run --release       # build the kernel and boot image, boot in QEMU to the shell; quit with Ctrl-A X
SQUIRE_CMDLINE="-- system/demos.graph system/boot.graph" cargo run --release   # the demos too
```

```sh
tools/check.sh            # everything CI runs: fmt, clippy, unit tests, Miri, cargo-deny, ShellCheck, QEMU boot test
tools/qemu-test.sh        # just the QEMU end-to-end boot test
tools/build-image.sh      # just the boot image (target/squire/boot.img)
```

See [kernel/README.md](kernel/README.md) for more.

## How a program gets to run

On the host, once per build:

1. `cargo` builds `components/compiler` (Wasmtime's Cranelift and Winch compilers), init and the shell (`system/init`, `system/shell`), the driver (`drivers/pl011`), the apps (`apps/hello`, `apps/ping`, `apps/spinner`, `apps/beat`) and the services (`components/pong`) for `wasm32-unknown-unknown`. `wit-bindgen` generates their bindings and embeds their WIT worlds.
2. `tools/mkimage` turns them into components (packaging, not compilation), precompiles the compiler to native aarch64 code (and to Pulley bytecode, to compare with), and packs it with the other components and the composition graphs into `boot.img`, a tar archive.

On the device, every boot:

1. QEMU loads the kernel and hands it `boot.img` as an initrd.
2. The kernel loads the precompiled compiler component into Wasmtime, in an engine of its own for native code, with its code pages made executable.
3. The compiler compiles init to native code with Winch, on the device, and the kernel starts it, as a task on its scheduler, with the console and `squire:init/kernel`. The words after `--` on the kernel command line are init's arguments: the graphs to follow, if not `system/boot.graph`.
4. Init follows the graph: it has the kernel compile each component it names (each once: the kernel keeps what it compiled in a cache for the rest of the boot; what starts is compiled again with Cranelift in the background), start instances with the links it lists, and call their `run` exports. In `system/boot.graph` that is the driver, linked to the UART, and the shell, linked to the driver, spawned to run forever.
5. Typing raises the UART's interrupt. The kernel masks it and raises a signal that the scheduler sees on its next pass; it wakes the driver, which was waiting for it inside the shell's `read`. The driver reads the bytes and returns them to the shell, which echoes them through the driver's `write`.

With `system/demos.graph`, `hello` greets its arguments, `ping` calls `pong` over both kinds of link and times them, two `spinner`s run forever in tasks of their own, and `beat` waits on two timers at once.

The kernel and `squire-mkimage run` (the same on a host, for debugging) share this code: [`crates/runtime`](crates/runtime).

Only the compiler is compiled on the host, because the device needs a compiler to start with. Everything else is compiled by the device itself. All three Wasmtime users (mkimage, the compiler component and the kernel) share one engine configuration (`crates/engine`) and one pinned Wasmtime version.

## Repository layout

Squire is a monorepo: the kernel, the system components, the shell, built-in apps and, later, the Squire language all live here. One Cargo workspace; each crate builds for its own target.

```
kernel/      Rust no_std kernel for aarch64 (boot, memory, interrupts, Wasmtime runtime, linker, scheduler)
wit/         The Squire WIT worlds: system interfaces, resources and labels (today: console, clock and timer, devices, serial ports, init, the compiler, ping, demos)
components/  Base components: on-device compiler and pong (today); console, storage, WASI adapter (planned)
drivers/     Drivers, as components: the PL011 UART (today)
crates/      Rust libraries shared by the kernel, components and tools (Wasmtime config, kernel links, the boot image runtime, the scheduler)
system/      Higher-level OS: init, the composition graphs and the shell (today); file browser, providers (planned)
apps/        Built-in apps (today: hello, ping, spinner and beat, squire:console components)
lang/        The Squire language (later)
tools/       Boot image builder (mkimage), QEMU runner, dev scripts
docs/        Design notes (planned)
```
