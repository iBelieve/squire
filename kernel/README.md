# Squire kernel

A small `no_std` Rust kernel for aarch64. It boots, sets up memory, interrupts and a scheduler, and runs everything else in Squire as WebAssembly components on [Wasmtime](https://wasmtime.dev). One kernel image runs on QEMU's `virt` machine and on the Raspberry Pi 4 (tested as QEMU emulates it); what differs between them comes from the device tree.

## Booting

1. `boot.s` starts on core 0 with the MMU off, sets up the stacks and exception vectors, and relocates the kernel to where it was loaded. The kernel has a Linux arm64 `Image` header, so boot loaders treat it as Linux: they hand it a device tree, a command line and an initrd, which holds the boot image.
2. It reads what machine it is on from the device tree. On a Raspberry Pi, it also asks the firmware for a framebuffer.
3. It turns on the MMU with an identity map. Kernel code is read-only, and no page is ever writable and executable at once. Unmapped guard pages below the stacks turn an overflow into a clean panic.
4. It sets up the frame allocator, the heap, the interrupt controller and a timer that ticks 100 times a second.
5. It creates two Wasmtime engines: one for code from Winch, which compiles fast, and one for code from Cranelift, which runs fast.
6. It loads the compiler component from the boot image and starts **init**, which follows a graph (`../system/boot.sqd`) to start everything else.

## Running components

The [`squire-runtime`](../crates/runtime) crate does most of this work: it compiles components, links and starts them, and restarts those that crash. The kernel gives it a console, a clock, devices and executable memory (`src/wasm.rs`).

- **Scheduling:** everything runs as tasks on one core ([`squire-sched`](../crates/sched)). A component that waits lets others run. One that does not wait is preempted at the next timer tick.
- **Memory:** each component instance has its own memory with a limit, so one cannot use up the kernel's heap. Native code checks the bounds of every access, because there are no guard pages around component memory yet.
- **Traps:** a component that traps is stopped, or restarted if the graph says so. Winch's code traps by faulting, and the exception handler passes those faults to Wasmtime.
- **Devices:** a driver gets only the device it is linked to. For the UART, that is a few registers and the interrupt (`src/devices.rs`). For a virtio device it is buffers and queues that the kernel owns, never a physical address ([`squire-virtio`](../crates/virtio)). The Raspberry Pi 4's USB controller works the same way: its driver asks USB devices by number ([`squire-usb`](../crates/usb)). Its SD card slot is registers again, but not those that make its controller read or write memory.
- **Power:** pressing the power button turns the machine off once the code it has compiled is on disk. The shell's `shutdown` and `reboot` ask for the same through `squire:power`. A Raspberry Pi cannot cut its own power, so there `shutdown` leaves it halted until it is plugged in again.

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
| `src/sd_card.rs` | Power and a clock for the Raspberry Pi 4's SD card slot |
| `src/restart.rs` | The Raspberry Pi 4's watchdog, and restarting |
| `src/window.rs` | A device's registers, for the crates that drive the USB and Ethernet controllers |
| `src/uncached.rs` | Memory without caching, for those controllers: they do not see the CPU's caches |
| `src/devices.rs` | The devices drivers can get: the UART's input registers and interrupt, the virtio devices in the device tree, with DMA memory from the frame allocator, and the Raspberry Pi 4's USB controller, Ethernet port, SD card slot and random number generator |
| `src/frame.rs` | Physical frame allocator (on top of `bitmap.rs`) |
| `src/heap.rs` | Global allocator |
| `src/gic.rs`, `src/timer.rs` | Interrupt controller and timer |
| `src/rtc.rs` | Real-time clock |
| `src/power.rs`, `src/psci.rs`, `src/restart.rs`, `src/power_button.rs` | Power off and restart, through PSCI or a Raspberry Pi's power manager, and the power button |
| `src/lib.rs`, `src/machine.rs`, `src/devicetree.rs`, `src/ranges.rs`, `src/bitmap.rs`, `src/cmdline.rs`, `src/console.rs`, `src/terminal.rs`, `src/paging.rs`, `src/bootimage.rs` | Hardware-independent code (what machine this is, the device tree reader, memory ranges, frame bitmap, command line, showing untrusted text, text on a display, translation tables, boot image tar reader), unit tested on the host |
| `font/` | The font for the display: the ASCII part of Spleen, by Frederic Cambus (BSD 2-Clause) |
| `linker.ld` | Memory layout: the kernel is linked at `0x4020_0000`, where the `virt` machine loads it, as a position-independent executable; sections page aligned |

## Running

```sh
cargo run              # debug build
cargo run --release
SQUIRE_CMDLINE="test-exit-after=3" cargo run   # power off 3 seconds after init has finished
SQUIRE_CMDLINE="-- system/demos.sqd system/boot.sqd" cargo run   # words after -- are init's arguments: the graphs to follow
SQUIRE_GDB=1 cargo run # wait for gdb: gdb ../target/aarch64-unknown-none/debug/squire-kernel -ex 'target remote :1234'
```

`cargo run` uses `tools/qemu-run.sh` as its runner: it turns the ELF into an `Image` with `llvm-objcopy` (rustup component `llvm-tools`), builds the boot image with `tools/build-image.sh` and boots both. Quit QEMU with the shell's `shutdown`, or Ctrl-A X.

### On a Raspberry Pi 4

`../tools/make-pi-card.sh` makes an image of an SD card, `target/pi/squire-pi4.img` (it needs mtools). Write it to a card with [Raspberry Pi Imager](https://www.raspberrypi.com/software/) ("Use custom"), connect a display to the HDMI port next to the USB-C one, plug a keyboard into any USB port, and power the board. The kernel's log shows on the display, and then the shell, which takes what is typed on the keyboard. Files are kept on the card, in a partition of its own that `make-pi-card.sh` puts there. The card has a GPT, which the bootloader in the board only reads since September 2020: if an older board does not start from it, update its bootloader first, with "Misc utility images" in Raspberry Pi Imager. [The card's driver](../drivers/pi-sd-card) never touches the rest of a card, and does not use a card without that partition.

A board that boots over the network can keep files too: `../tools/make-pi-card.sh --storage-only` makes an image of a card with nothing but that partition, `target/pi/squire-storage.img`. There is nothing on it to boot, so the board should go on to the network with the card in (not tried on a real board yet).

With an Ethernet cable, another computer on the same network can show the kernel's log, from early boot to after a panic, and restart the board. The kernel only does this if its command line says so, because anyone on that network can then do it too:

```sh
SQUIRE_CMDLINE="log-to-network restart-from-network watchdog" ../tools/make-pi-card.sh
../tools/pi-log.py             # shows the log; needs only Python
../tools/pi-log.py --restart   # restarts the board first
```

`watchdog` has the board restart by itself 15 seconds after the kernel panics or hangs.

## Testing

- **Unit tests** cover the hardware-independent code in the library crate (`src/lib.rs`), built for the host: `cargo test --lib --target $(rustc -vV | sed -n 's/^host: //p')`. They also run under Miri in CI.
- **End-to-end test:** `../tools/qemu-test.sh` boots the kernel and the boot image in QEMU, types at the serial console, crashes a driver on purpose, checks the disk afterwards, and boots again from the same disk. The comment at the top of the script lists what it checks.
- **Raspberry Pi 4:** `../tools/pi-test.sh` makes an SD card image, boots what is on it (the same kernel and boot image) on QEMU's Raspberry Pi 4, with the real board's device tree, types commands into the shell on a USB keyboard behind a hub, checks that a file it saved is on the card and that the rest of the card did not change, and checks that the display and `../tools/pi-log.py` show what the serial console does. The board's Ethernet port is connected to a small network (`../tools/pi-net-peer.py`). A second machine hangs and a third panics, and both must restart. It needs mtools and e2fsprogs. Ubuntu's QEMU has no Raspberry Pi 4, so the first run builds one (`../tools/install-pi-qemu.sh`, about 5 minutes).
- `../tools/check.sh` runs everything CI runs.

Code that touches hardware lives in the binary crate (`src/main.rs` and its modules). Keep anything that can be tested without hardware in the library, so it gets unit tests.
