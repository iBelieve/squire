# Squire kernel

A small `no_std` Rust kernel for aarch64, for QEMU's `virt` machine and the Raspberry Pi 4 (tested as QEMU emulates it; `../tools/make-pi-card.sh` makes an SD card for the real board). One kernel image runs on both: what differs between them comes from the device tree. It will host the Wasmtime runtime; everything else in Squire runs as WebAssembly components on top of it.

## What it does today

1. `boot.s` starts on core 0, drops from EL2 to EL1 if needed, enables FP/SIMD, sets up the kernel and exception stacks, relocates the kernel to where it was loaded, clears `.bss` and installs the exception vectors. The kernel carries a Linux arm64 `Image` header, so boot loaders (QEMU's included) load it 2 MiB into RAM and hand it a device tree and an initrd.
2. Reads what machine it is on from the device tree: RAM and the reserved parts of it, the command line, the PSCI method, where the boot image (initrd) is, and where the UART, the interrupt controller and the other devices it drives have their registers.
3. On a Raspberry Pi, asks the firmware for a framebuffer the size of the display.
4. Turns on the MMU with an identity map: RAM is normal cacheable memory, kernel code is read-only and executable (W^X: nothing is ever writable and executable at once), devices are device memory, and unmapped guard pages sit below the kernel stack and the exception stack. The kernel runs on SP_EL0 and takes exceptions on SP_EL1, so a stack overflow panics cleanly.
5. Prints `hello from squire`, on the PL011 UART and on the display, and sets up a bitmap frame allocator over all of RAM.
6. Gives the largest free run of RAM to the heap (so `alloc` works).
7. Configures the GICv2 and the ARM generic timer (virtual timer, 100 Hz). Each tick advances Wasmtime's epoch.
8. Creates two Wasmtime engines (`no_std`, component model), both for native aarch64 code: one for **baseline** code from Winch, which compiles fast, and one for **optimized** code from Cranelift, which runs fast. It loads the **compiler component** from the boot image into the second: Wasmtime's own compilers built as WebAssembly, precompiled to native code by `tools/mkimage`. The pages of its code become read-only and executable (`mmu::make_executable`), splitting the heap's 2 MiB blocks into pages where needed.
9. Starts **init** (`system/init.wasm` in the boot image) from the native code that the boot image has for it, or has the compiler component compile it if the image has none, with two imports: the console (`../wit/console.wit`), which prints a line labeled with the component's name, control characters escaped so no component can pass its output off as another's, and `squire:init/kernel` (`../wit/init.wit`), which only init gets. Its arguments are the words after `--` on the kernel command line.
10. Init follows the composition graph (`../system/boot.graph`, the driver and the shell; `../system/demos.graph` has the demos of milestones 3 to 6): through `squire:init/kernel` it has the kernel compile components (each once per boot: compiled components are kept in a compile cache), compose them (fused links), start instances with each import linked to the kernel (the console, a clock, a timer, a device) or to another instance (kernel links, `../crates/link`), and call their `run` exports, waiting for them (`run`) or in tasks of their own (`spawn`). The kernel starts an instance only if every import it has is linked to something that provides it with the same type. Each instance gets its own store with a 64 MiB memory limit (the compiler 256 MiB), so a guest cannot run the kernel heap dry; a step that fails or traps is reported and init carries on. An instance that traps is stopped, or restarted if the graph says `restart`; its callers' calls in progress fail, with an error result where the function has one. A driver gets a device (`src/devices.rs`, `../wit/hw.wit`): the UART's registers that the kernel shares, each access checked, and its interrupt. The interrupt handler masks the line and raises a signal (`squire_sched::Signal`), and the scheduler wakes the driver that waits for it. A virtio driver gets a virtio device instead (`../wit/virtio.wit`, `../crates/virtio`): no registers, but DMA buffers from the frame allocator that it names by handle, and queues whose rings the kernel writes; the kernel finds the devices in the device tree, drives their virtio-mmio transport, and resets a device before freeing what it had when its driver goes. The Raspberry Pi 4's USB controller works the same way (`../wit/usb.wit`, `../crates/usb`): the kernel drives the controller and owns all memory it uses, and the driver (`../drivers/usb-keyboard.sq`) finds hubs and keyboards by asking devices by number, never by address. The shell gets the launcher (`../crates/runtime/src/launch.rs`, `../wit/launch.wit`): it can have the kernel compile a component it read from storage and start it with links the shell has itself, never a device. After `keep-compiled INSTANCE`, the kernel keeps what it compiles in that instance's `squire:storage/compile-cache` (the store's), sealed with the boot image's `compiler/cache.key`, and looks there before compiling.
11. Once init has finished, watches the power button while the instances init spawned keep running: pressed, it powers the machine off once the background work (optimizing components, saving compiled code) is done.

All of this runs on the scheduler (`../crates/sched`): init's task, the tasks init spawns, and the kernel's own task (step 11). Calls into WebAssembly are async, each on a Wasmtime fiber (a stack of its own), so a guest that waits (for the timer, or for a busy component) lets the other tasks run. Each timer tick advances Wasmtime's epoch, and a guest that reaches its next function entry or loop header after that yields to the scheduler, so a guest that never waits cannot keep the CPU for more than a tick. When no task is ready, the kernel waits for the next interrupt (`wfi`).

Steps 8 to 10 are the `squire-runtime` crate (`../crates/runtime`); `wasm.rs` gives it and the scheduler the console and the clock.

Wasmtime needs very little from the kernel (`wasm.rs`): a heap, two thread-local pointers (`wasmtime_tls_get`/`set`), and pages made executable for native code (Wasmtime's `CustomCodeMemory`). It needs no other virtual memory: linear memories are plain heap allocations, and native code checks every access, so there are no guard pages around them yet. Cranelift's code raises traps by calling into Wasmtime; Winch's faults on an undefined instruction, and the kernel's exception handler hands that to Wasmtime. Fiber stacks are heap allocations too (2 MiB each, one per call in progress), without guard pages: native code checks its stack depth at every function entry.

## Layout

| File | What |
| --- | --- |
| `src/boot.s` | Entry point, EL2 to EL1, stack, `.bss` |
| `src/vectors.s`, `src/exceptions.rs` | Exception vector table and handlers |
| `src/main.rs` | `kernel_main`: the boot sequence, the scheduler and the kernel's own task |
| `src/mmu.rs` | Identity map, turning on the MMU (tables built by `paging.rs`), executable pages for native code |
| `src/wasm.rs` | Wasmtime: platform hooks, the engines, executable code memory, and the console and clock for `squire-runtime` |
| `src/output.rs` | `print!` and `println!`, to the serial console, the display and the network |
| `src/uart.rs` | PL011 serial console |
| `src/framebuffer.rs` | The display of a Raspberry Pi |
| `src/mailbox.rs` | Requests to the Raspberry Pi's firmware |
| `src/pcie.rs` | The Raspberry Pi 4's PCI Express bridge, and the USB controller behind it |
| `src/network.rs`, `src/netlog.rs` | The Raspberry Pi 4's Ethernet port, for its driver and for sending the log |
| `src/restart.rs` | The Raspberry Pi 4's watchdog, and restarting |
| `src/window.rs` | A device's registers, for the crates that drive the USB and Ethernet controllers |
| `src/uncached.rs` | Memory without caching, for those controllers: they do not see the CPU's caches |
| `src/devices.rs` | The devices drivers can get: the UART's input registers and interrupt, the virtio devices in the device tree, with DMA memory from the frame allocator, and the Raspberry Pi 4's USB controller, Ethernet port and random number generator |
| `src/frame.rs` | Physical frame allocator (on top of `bitmap.rs`) |
| `src/heap.rs` | Global allocator |
| `src/gic.rs`, `src/timer.rs` | Interrupt controller and timer |
| `src/psci.rs` | Power off through PSCI |
| `src/lib.rs`, `src/machine.rs`, `src/devicetree.rs`, `src/ranges.rs`, `src/bitmap.rs`, `src/cmdline.rs`, `src/console.rs`, `src/terminal.rs`, `src/paging.rs`, `src/bootimage.rs` | Hardware-independent code (what machine this is, the device tree reader, memory ranges, frame bitmap, command line, showing untrusted text, text on a display, translation tables, boot image tar reader), unit tested on the host |
| `font/` | The font for the display: the ASCII part of Spleen, by Frederic Cambus (BSD 2-Clause) |
| `linker.ld` | Memory layout: the kernel is linked at `0x4020_0000`, where the `virt` machine loads it, as a position-independent executable; sections page aligned |

## Running

```sh
cargo run              # debug build
cargo run --release
SQUIRE_CMDLINE="test-exit-after=3" cargo run   # power off 3 seconds after init has finished, with a count of timer interrupts and preemptions
SQUIRE_CMDLINE="-- system/demos.graph system/boot.graph" cargo run   # words after -- are init's arguments: the graphs to follow
SQUIRE_GDB=1 cargo run # wait for gdb: gdb ../target/aarch64-unknown-none/debug/squire-kernel -ex 'target remote :1234'
```

`cargo run` uses `tools/qemu-run.sh` as its runner: it turns the ELF into an `Image` with `llvm-objcopy` (rustup component `llvm-tools`), builds the boot image with `tools/build-image.sh` and boots both. Quit QEMU with Ctrl-A X.

### On a Raspberry Pi 4

`../tools/make-pi-card.sh` makes an image of an SD card, `target/pi/squire-pi4.img` (it needs mtools). Write it to a card with [Raspberry Pi Imager](https://www.raspberrypi.com/software/) ("Use custom"), connect a display to the HDMI port next to the USB-C one, plug a keyboard into any USB port, and power the board. The kernel's log shows on the display, and then the shell, which takes what is typed on the keyboard. There is no driver for the SD card yet, so nothing is saved, and commands for files fail.

With an Ethernet cable, another computer on the same network can show the kernel's log, from early boot to after a panic, and restart the board. The kernel only does this if its command line says so, because anyone on that network can then do it too:

```sh
SQUIRE_CMDLINE="log-to-network restart-from-network watchdog" ../tools/make-pi-card.sh
../tools/pi-log.py             # shows the log; needs only Python
../tools/pi-log.py --restart   # restarts the board first
```

If the cable goes straight to that computer, there is no DHCP server to give Squire an address: add one, such as `address=192.168.2.250/24`, if the computer has another in the same network. The log needs none.

`watchdog` has the board restart by itself 15 seconds after the kernel panics or hangs.

## Testing

- **Unit tests** cover the hardware-independent code in the library crate (`src/lib.rs`), built for the host: `cargo test --lib --target $(rustc -vV | sed -n 's/^host: //p')`. They also run under Miri in CI.
- **End-to-end test:** `../tools/qemu-test.sh` boots the release build and the boot image with `test-exit-after=5` and checks the serial output: init compiled on the device follows `system/demos.graph` (`hello` greets the argument the graph gives it, `ping` calls `pong` over both kinds of link and prints a complete timing table each way, two `spinner`s start looping forever, and `beat`'s ticks and tocks interleave), then `system/tests/no-console.graph`, where `hello` has no console link and so cannot start, then `system/boot.graph`, the drivers and the shell, and `system/tests/virtio.graph`, where a virtio driver that misbehaves on purpose is refused every way it tries to misuse DMA. After init, the test types commands at the serial console and checks the shell's answers (one of them reads entropy through the virtio-rng driver), then types Ctrl-\ to crash the driver and checks that the kernel restarted it and the shell still answers. It also types storage commands (the machine has a fresh virtio disk): it saves and reverts a file, and runs `hello.wasm` and spawns and stops `spinner.wasm` from the disk; then e2fsck checks the disk, and a second boot from the same disk must load the drivers and the shell from it. Both spinners must keep making progress for the seconds the kernel counts. The kernel powers off through PSCI when done, or as soon as it panics.
- **Raspberry Pi 4:** `../tools/pi-test.sh` makes an SD card image, boots what is on it (the same kernel and boot image) on QEMU's Raspberry Pi 4, with the real board's device tree, types commands into the shell on a USB keyboard behind a hub, and checks that the display and `../tools/pi-log.py` show what the serial console does. The board's Ethernet port is connected to a small network (`../tools/pi-net-peer.py`), where Squire must get an address. A second machine hangs and a third panics, and both must restart. It needs mtools. Ubuntu's QEMU has no Raspberry Pi 4, so the first run builds one (`../tools/install-pi-qemu.sh`, about 5 minutes).
- `../tools/check.sh` runs everything CI runs.

Code that touches hardware lives in the binary crate (`src/main.rs` and its modules). Keep anything that can be tested without hardware in the library, so it gets unit tests.
