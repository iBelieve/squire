//! The Squire kernel.
//!
//! Milestone 1: boot on aarch64 in QEMU's `virt` machine, print to the PL011
//! UART, set up a physical frame allocator and a heap, and take a periodic
//! interrupt from the ARM generic timer through the GIC.
//!
//! Kernel command line options (QEMU `-append`):
//!
//! - `test-exit-after=N`: power off after N seconds of ticking, and on
//!   panic. Used by the end-to-end test in `tools/qemu-test.sh`.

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
mod panic;
mod psci;
mod timer;

use alloc::{boxed::Box, vec::Vec};
use core::arch::global_asm;
use squire_kernel::cmdline;

global_asm!(include_str!("boot.S"));
global_asm!(include_str!("vectors.S"));

/// Timer interrupts per second. This also sets the granularity of Wasmtime
/// epochs once components run.
const TICK_HZ: u64 = 100;

/// Rust entry point, called from `boot.S` on core 0 at EL1 with the MMU off
/// and interrupts masked.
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

    frame::init(&machine);
    frame::self_test();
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

    let mut last_second = 0;
    loop {
        let ticks = timer::ticks();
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
