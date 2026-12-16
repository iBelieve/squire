# Squire kernel

A small `no_std` Rust kernel for aarch64, targeting QEMU's `virt` machine. It will host the Wasmtime runtime; everything else in Squire runs as WebAssembly components on top of it.

## What it does today (milestone 1)

1. `boot.S` starts on core 0, drops from EL2 to EL1 if needed, enables FP/SIMD, sets up a stack, clears `.bss` and installs the exception vectors.
2. Prints `hello from squire` on the PL011 UART.
3. Reads RAM size, the command line and the PSCI method from the device tree.
4. Sets up a bitmap frame allocator over all of RAM, then an 8 MiB heap from it (so `alloc` works).
5. Configures the GICv2 and the ARM generic timer (virtual timer, 100 Hz) and prints a line every second.

The MMU is still off, so physical addresses are used directly. Turning it on (with an identity map first) comes with milestone 2, since Wasmtime needs guard pages and executable memory.

## Layout

| File | What |
| --- | --- |
| `src/boot.S` | Entry point, EL2 to EL1, stack, `.bss` |
| `src/vectors.S`, `src/exceptions.rs` | Exception vector table and handlers |
| `src/main.rs` | `kernel_main`: the boot sequence and tick loop |
| `src/uart.rs` | PL011 serial console, `print!` and `println!` |
| `src/dtb.rs` | Device tree probing |
| `src/frame.rs` | Physical frame allocator (on top of `bitmap.rs`) |
| `src/heap.rs` | Global allocator |
| `src/gic.rs`, `src/timer.rs` | Interrupt controller and timer |
| `src/psci.rs` | Power off through PSCI |
| `src/lib.rs`, `src/bitmap.rs`, `src/cmdline.rs` | Hardware-independent code, unit tested on the host |
| `linker.ld` | Memory layout: the kernel is linked at `0x4020_0000` |

## Running

```sh
cargo run              # debug build
cargo run --release
SQUIRE_CMDLINE="test-exit-after=3" cargo run   # power off after 3 seconds
SQUIRE_GDB=1 cargo run # wait for gdb: gdb target/aarch64-unknown-none/debug/squire-kernel -ex 'target remote :1234'
```

`cargo run` uses `tools/qemu-run.sh` as its runner. Quit QEMU with Ctrl-A X.

## Testing

- **Unit tests** cover the hardware-independent code in the library crate (`src/lib.rs`), built for the host: `cargo test --lib --target $(rustc -vV | sed -n 's/^host: //p')`. They also run under Miri in CI.
- **End-to-end test:** `../tools/qemu-test.sh` boots the release build with `test-exit-after=3` and checks the serial output. The kernel powers off through PSCI when done, or as soon as it panics.
- `../tools/check.sh` runs everything CI runs.

Code that touches hardware lives in the binary crate (`src/main.rs` and its modules). Keep anything that can be tested without hardware in the library, so it gets unit tests.
