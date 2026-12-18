//! The Squire kernel.
//!
//! Boots on aarch64 in QEMU's `virt` machine, prints to the PL011 UART, sets
//! up a frame allocator, the MMU and a heap, takes a periodic interrupt from
//! the ARM generic timer through the GIC (milestone 1), then has the
//! on-device compiler component compile init, the root component, and
//! starts it on Wasmtime. Init follows the composition graph in the boot
//! image to compile, link and run everything else (milestones 2 to 5).
//! Everything runs as tasks on the scheduler (`squire-sched`), and the timer
//! preempts guests that run for longer than a tick (milestone 6). The
//! compiler runs as native code, and compiles each component once per boot
//! (milestone 7), to native code: Winch's first, Cranelift's once it is
//! worth it. Drivers are components too: init can give one a device's
//! registers and interrupt, such as the UART's input (milestone 8), or a
//! virtio device, whose queues and DMA memory the kernel keeps (the virtio
//! foundation).
//!
//! Kernel command line options (QEMU `-append`):
//!
//! - `test-exit-after=N`: once init has finished, power off after N seconds
//!   (while the tasks it spawned keep running); also power off on panic.
//!   Used by the end-to-end test in `tools/qemu-test.sh`. Implies `ticks`.
//! - `ticks`: once init has finished, print a line every second with what
//!   the timer did meanwhile. Off by default, so that it does not write over
//!   what is typed at the shell.
//! - `compiler=pulley`: run the compiler component as Pulley bytecode
//!   instead of native code, to compare compile times (milestone 7).
//! - `code=tiered|optimized|pulley`: what components are compiled to.
//!   Tiered, the default: native code from Winch, which compiles fast, and
//!   from Cranelift in the background once they start, swapped in for what
//!   starts later. Optimized: Cranelift only. Pulley: bytecode, interpreted,
//!   as before components ran native code.
//!
//! Words after a lone `--` are arguments for init: the composition graphs to
//! follow, if not the default `system/boot.graph`.

#![no_std]
#![no_main]

extern crate alloc;

#[macro_use]
mod uart;

mod arch;
mod devices;
mod dtb;
mod exceptions;
mod frame;
mod gic;
mod heap;
mod mmu;
mod panic;
mod psci;
mod rtc;
mod timer;
mod wasm;

use alloc::{boxed::Box, vec::Vec};
use core::arch::global_asm;
use squire_kernel::{bootimage::BootImage, cmdline};
use squire_sched::{Handle, Scheduler};

global_asm!(include_str!("boot.s"));
global_asm!(include_str!("vectors.s"));

/// Timer interrupts per second, which is also how often Wasmtime's epoch
/// advances.
const TICK_HZ: u64 = 100;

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
    let ticks = exit_after.is_some() || cmdline::get(machine.bootargs, "ticks").is_some();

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
    rtc::init(machine.rtc);
    devices::init(&machine);
    timer::init(TICK_HZ);
    arch::enable_irqs();
    println!("timer: {TICK_HZ} Hz, counter at {} Hz", timer::counter_freq());

    wasm::init();
    let mut scheduler = Scheduler::new(wasm::clock());
    let boot = match &machine.initrd {
        Some(initrd) => {
            // SAFETY: the boot loader loaded the boot image here; the frame
            // allocator keeps it reserved forever and nothing writes to it.
            let bytes =
                unsafe { core::slice::from_raw_parts(initrd.start as *const u8, initrd.end - initrd.start) };
            let args: Vec<&str> = cmdline::program_args(machine.bootargs).collect();
            let compiler = cmdline::get(machine.bootargs, "compiler");
            let code = cmdline::get(machine.bootargs, "code");
            match wasm::boot(BootImage::new(bytes), compiler, code, &args, scheduler.handle()) {
                Ok(boot) => Some(boot),
                Err(e) => panic!("cannot load the boot image: {e:?}"),
            }
        }
        None => {
            println!("wasm: no boot image (QEMU -initrd), nothing to run");
            None
        }
    };
    let handle = scheduler.handle();
    scheduler.handle().spawn(async move {
        if let Some(boot) = boot
            && let Err(e) = boot.await
        {
            panic!("running the boot image failed: {e:?}");
        }
        count_seconds(handle, ticks, exit_after).await;
    });
    scheduler.run();
    unreachable!("the kernel's own task never finishes");
}

/// The kernel's own task, once init has finished: if `ticks`, print a line
/// every second, with what the timer did meanwhile, and power off after
/// `exit_after` seconds if given. Instances that init spawned keep running
/// alongside.
async fn count_seconds(scheduler: Handle, ticks: bool, exit_after: Option<u64>) {
    if !ticks {
        // Nothing to count or print: the shell has the console to itself.
        return core::future::pending().await;
    }
    let (start_ns, start_ticks) = (scheduler.now_ns(), timer::ticks());
    let start_preemptions = squire_runtime::preemptions();
    for second in 1.. {
        scheduler.sleep_until(start_ns + second * 1_000_000_000).await;
        println!(
            "tick {second}s ({} timer interrupts, {} preemptions)",
            timer::ticks() - start_ticks,
            squire_runtime::preemptions() - start_preemptions,
        );
        if exit_after.is_some_and(|n| second >= n) {
            println!("test run complete, powering off");
            psci::system_off();
        }
    }
}
