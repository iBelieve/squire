//! The Squire kernel.
//!
//! Boots on aarch64 in QEMU's `virt` machine, prints to the PL011 UART, sets
//! up a frame allocator, the MMU and a heap, takes a periodic interrupt from
//! the ARM generic timer through the GIC (milestone 1), then has the
//! on-device compiler component compile the WebAssembly components in the
//! boot image and runs them on Wasmtime (milestones 2 and 3), linking apps
//! to the services they import and timing calls between them (milestone 4).
//!
//! Kernel command line options (QEMU `-append`):
//!
//! - `test-exit-after=N`: after running the boot image, power off after N
//!   seconds of ticking; also power off on panic. Used by the end-to-end
//!   test in `tools/qemu-test.sh`.
//! - `bench-iterations=N`: how many calls of each kind to time when
//!   measuring calls between components (default 1000).
//!
//! Words after a lone `--` are arguments for the apps.

#![no_std]
#![no_main]

extern crate alloc;

#[macro_use]
mod uart;

mod arch;
mod dtb;
mod exceptions;
mod frame;
mod gic;
mod heap;
mod mmu;
mod panic;
mod psci;
mod timer;
mod wasm;

use alloc::{boxed::Box, vec::Vec};
use core::arch::global_asm;
use squire_kernel::{bootimage::BootImage, cmdline};

global_asm!(include_str!("boot.s"));
global_asm!(include_str!("vectors.s"));

/// Timer interrupts per second, which is also how often Wasmtime's epoch
/// advances.
const TICK_HZ: u64 = 100;

/// Calls of each kind to time between components, unless the command line
/// says otherwise (`bench-iterations`).
const BENCH_ITERATIONS: u32 = 1000;

/// Rust entry point, called from `boot.s` on core 0 at EL1 with the MMU off
/// and interrupts masked, with the device tree's address.
#[unsafe(no_mangle)]
extern "C" fn kernel_main(dtb_ptr: usize) -> ! {
    uart::init();
    println!();
    println!("hello from squire");

    let machine = dtb::Machine::probe(dtb_ptr);
    psci::init(machine.psci);
    let exit_after = cmdline::get(machine.bootargs, "test-exit-after");
    panic::power_off_on_panic(exit_after.is_some() && psci::available());
    let exit_after: Option<u64> = exit_after.map(|s| s.parse().expect("bad test-exit-after"));
    let bench_iterations: u32 = cmdline::get(machine.bootargs, "bench-iterations")
        .map_or(BENCH_ITERATIONS, |s| s.parse().expect("bad bench-iterations"));

    println!(
        "memory: {:#x}..{:#x} ({} MiB), device tree at {:#x}",
        machine.ram.start,
        machine.ram.end,
        (machine.ram.end - machine.ram.start) >> 20,
        machine.dtb.start,
    );
    if !machine.bootargs.is_empty() {
        println!("command line: {}", machine.bootargs);
    }
    if let Some(initrd) = &machine.initrd {
        println!(
            "boot image: {:#x}..{:#x} ({} KiB)",
            initrd.start,
            initrd.end,
            (initrd.end - initrd.start) >> 10
        );
    }

    frame::init(&machine);
    frame::self_test();
    mmu::init(&machine);
    heap::init();
    {
        let v: Vec<u64> = (1..=10).collect();
        let b = Box::new(v.iter().sum::<u64>());
        assert_eq!(*b, 55);
        println!("heap: ok");
    }
    let (free, total) = frame::stats();
    println!(
        "frames: {free} of {total} free ({} MiB)",
        (free * frame::FRAME_SIZE) >> 20
    );

    gic::init();
    timer::init(TICK_HZ);
    arch::enable_irqs();
    println!("timer: {TICK_HZ} Hz, counter at {} Hz", timer::counter_freq());

    wasm::init();
    match &machine.initrd {
        Some(initrd) => {
            // SAFETY: the boot loader loaded the boot image here; the frame
            // allocator keeps it reserved forever and nothing writes to it.
            let bytes =
                unsafe { core::slice::from_raw_parts(initrd.start as *const u8, initrd.end - initrd.start) };
            let args: Vec<&str> = cmdline::program_args(machine.bootargs).collect();
            if let Err(e) = wasm::run_boot_image(BootImage::new(bytes), &args, bench_iterations) {
                panic!("running the boot image failed: {e:?}");
            }
        }
        None => println!("wasm: no boot image (QEMU -initrd), nothing to run"),
    }

    // Count seconds of ticking from here, after the boot image ran.
    let start = timer::ticks();
    let mut last_second = 0;
    loop {
        let ticks = timer::ticks() - start;
        let second = ticks / TICK_HZ;
        if second != last_second {
            last_second = second;
            println!("tick {second}s ({ticks} timer interrupts)");
            if exit_after.is_some_and(|n| second >= n) {
                println!("test run complete, powering off");
                psci::system_off();
            }
        }
        arch::wait_for_interrupt();
    }
}
