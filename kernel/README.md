# Squire kernel

A small `no_std` Rust kernel for aarch64, targeting QEMU's `virt` machine. It will host the Wasmtime runtime; everything else in Squire runs as WebAssembly components on top of it.

## What it does today

1. `boot.s` starts on core 0, drops from EL2 to EL1 if needed, enables FP/SIMD, sets up the kernel and exception stacks, clears `.bss` and installs the exception vectors. The kernel carries a Linux arm64 `Image` header, so boot loaders (QEMU's included) load it 2 MiB into RAM and hand it a device tree and an initrd.
2. Prints `hello from squire` on the PL011 UART.
3. Reads RAM, the command line, the PSCI method and the boot image (initrd) location from the device tree.
4. Sets up a bitmap frame allocator over all of RAM.
5. Turns on the MMU with an identity map: RAM is normal cacheable memory, kernel code is read-only and the only executable memory (W^X), devices are device memory, and unmapped guard pages sit below the kernel stack and the exception stack. The kernel runs on SP_EL0 and takes exceptions on SP_EL1, so a stack overflow panics cleanly.
6. Gives the largest free run of RAM to the heap (so `alloc` works).
7. Configures the GICv2 and the ARM generic timer (virtual timer, 100 Hz). Each tick advances Wasmtime's epoch.
8. Creates a Wasmtime engine (`no_std`, Pulley interpreter, component model) and loads the **compiler component** from the boot image. It is Wasmtime's own Cranelift compiler built as WebAssembly, precompiled to Pulley bytecode by `tools/mkimage`.
9. Has the compiler component compile every service (`services/*.wasm`) and app (`apps/*.wasm`) in the boot image on the device, then runs each app in the `squire:console/app` world (`../wit/console.wit`). The kernel implements the console, `console.print`, which prints a line labeled with the app's name, and calls the app's `run` export with the words after `--` on the kernel command line as its arguments. Lines are shown with control characters escaped, so an app cannot pass its output off as another's. Each app and service gets its own store with a 64 MiB memory limit (the compiler 256 MiB), so a guest cannot run the kernel heap dry; an app that fails or traps is reported and the kernel carries on.
10. An app that imports interfaces a service exports, like `ping` (which imports `pong`, `../wit/ping.wit`), runs twice: first with **kernel links** (the service in a store of its own, the kernel forwarding each call, `../crates/link`), then with **fused links** (the compiler composes app and service into one component on the device, so calls between them run no kernel code). `ping` also offers a benchmark, so the kernel times each kind of call both ways and prints a `bench:` table (`bench-iterations=N` calls each, default 1000).
11. Prints a line every second.

Steps 8 to 10 are the `squire-runtime` crate (`../crates/runtime`), which `squire-mkimage run` shares; `wasm.rs` gives it the console and the clock.

Wasmtime needs very little from the kernel (`wasm.rs`): a heap, two thread-local pointers (`wasmtime_tls_get`/`set`) and no virtual memory. Linear memories are plain heap allocations, and Pulley bounds-checks every access, so there are no guard pages around them yet; those come with native code.

## Layout

| File | What |
| --- | --- |
| `src/boot.s` | Entry point, EL2 to EL1, stack, `.bss` |
| `src/vectors.s`, `src/exceptions.rs` | Exception vector table and handlers |
| `src/main.rs` | `kernel_main`: the boot sequence and tick loop |
| `src/mmu.rs` | Identity map and turning on the MMU (tables built by `paging.rs`) |
| `src/wasm.rs` | Wasmtime: platform hooks, the engine, and the console and clock for `squire-runtime` |
| `src/uart.rs` | PL011 serial console, `print!` and `println!` |
| `src/dtb.rs` | Device tree probing |
| `src/frame.rs` | Physical frame allocator (on top of `bitmap.rs`) |
| `src/heap.rs` | Global allocator |
| `src/gic.rs`, `src/timer.rs` | Interrupt controller and timer |
| `src/psci.rs` | Power off through PSCI |
| `src/lib.rs`, `src/bitmap.rs`, `src/cmdline.rs`, `src/console.rs`, `src/paging.rs`, `src/bootimage.rs` | Hardware-independent code (frame bitmap, command line, showing untrusted text, translation tables, boot image tar reader), unit tested on the host |
| `linker.ld` | Memory layout: the kernel is linked at `0x4020_0000`, sections page aligned |

## Running

```sh
cargo run              # debug build
cargo run --release
SQUIRE_CMDLINE="test-exit-after=3" cargo run   # power off 3 seconds after running the boot image
SQUIRE_CMDLINE="-- Squire" cargo run           # words after -- are the apps' arguments
SQUIRE_CMDLINE="bench-iterations=10000" cargo run --release   # time 10000 calls of each kind
SQUIRE_GDB=1 cargo run # wait for gdb: gdb ../target/aarch64-unknown-none/debug/squire-kernel -ex 'target remote :1234'
```

`cargo run` uses `tools/qemu-run.sh` as its runner: it turns the ELF into an `Image` with `llvm-objcopy` (rustup component `llvm-tools`), builds the boot image with `tools/build-image.sh` and boots both. Quit QEMU with Ctrl-A X.

Debug builds compile the Pulley interpreter with optimizations (see the root `Cargo.toml`); otherwise compiling even a tiny module on the device takes minutes.

## Testing

- **Unit tests** cover the hardware-independent code in the library crate (`src/lib.rs`), built for the host: `cargo test --lib --target $(rustc -vV | sed -n 's/^host: //p')`. They also run under Miri in CI.
- **End-to-end test:** `../tools/qemu-test.sh` boots the release build and the boot image with `test-exit-after=3` and checks the serial output, including the output of the `hello` component compiled on the device, greeting the argument the test passes on the command line, `ping` calling `pong` over both kinds of link, and a complete `bench:` table. The kernel powers off through PSCI when done, or as soon as it panics.
- `../tools/check.sh` runs everything CI runs.

Code that touches hardware lives in the binary crate (`src/main.rs` and its modules). Keep anything that can be tested without hardware in the library, so it gets unit tests.
