//! The Squire kernel.
//!
//! Boots on aarch64, in QEMU's `virt` machine and on the Raspberry Pi 4 (what
//! differs is in the device tree), prints to the PL011 UART, sets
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
//!   at most (while the tasks it spawned keep running); also power off on
//!   panic. Used by the end-to-end test in `tools/qemu-test.sh`, which
//!   presses the power button sooner, once its typing is through. Before
//!   powering off, the kernel prints what the timer did meanwhile.
//! - `address=A.B.C.D/N`: the IP address of the network port and the length
//!   of its network's prefix, for a network without DHCP, such as a cable to
//!   one other computer. It has no router and no DNS servers.
//! - `log-to-network`: broadcast the log on the local network, for
//!   `tools/pi-log.py` (`network.rs`). Anyone on that network can read it.
//! - `restart-from-network`: restart when `tools/pi-log.py --restart` says
//!   so. Anyone on the local network can.
//! - `watchdog` or `watchdog=N`: restart after a panic, or when tasks have
//!   not run, for N seconds (`restart.rs`; default and at most 15).
//! - `test-hang-after=N`: hang N seconds after init has finished, for
//!   testing the watchdog.
//!
//! All but the last need a Raspberry Pi 4.
//!
//! The power button (QEMU's `system_powerdown`) powers the machine off once
//! the work in the background is done: once what the kernel optimized is
//! on disk, so that the next boot finds it there.
//!
//! Words after a lone `--` are arguments for init: the composition graphs to
//! follow, if not the default `system/boot.graph`.

#![no_std]
#![no_main]

extern crate alloc;

#[macro_use]
mod output;

mod arch;
mod devices;
mod exceptions;
mod frame;
mod framebuffer;
mod gic;
mod heap;
mod mailbox;
mod mmu;
mod network;
mod panic;
mod pcie;
mod power_button;
mod psci;
mod restart;
mod rtc;
mod timer;
mod uart;
mod uncached;
mod wasm;
mod window;

use alloc::{boxed::Box, vec::Vec};
use core::arch::global_asm;
use squire_kernel::{bootimage::BootImage, cmdline, machine, machine::Machine};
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
    // SAFETY: `boot.s` passes what the boot loader passed it, and the frame
    // allocator keeps that memory reserved forever.
    let tree = unsafe { machine::tree(dtb_ptr) };
    // First of all, so that a panic from here on shows.
    if let Some(uart) = machine::uart(&tree) {
        output::init_uart(&uart);
    }
    let mut machine = Machine::new(tree, dtb_ptr);
    machine.set_uncached_apart(frame::kernel_image(), uncached::SIZE);
    let machine = machine;
    // Nothing else can print, or take a lock, before the MMU is on (`output.rs`).
    let framebuffer = framebuffer::init(&machine);
    mmu::init(&machine, framebuffer.as_ref().map(|f| f.memory()));
    network::set_options(machine.bootargs);
    output::init(framebuffer);
    println!();
    println!("hello from squire");

    psci::init(machine.psci);
    let exit_after = cmdline::get(machine.bootargs, "test-exit-after");
    panic::power_off_on_panic(exit_after.is_some() && psci::available());
    let exit_after: Option<u64> = exit_after.map(|s| s.parse().expect("bad test-exit-after"));

    for ram in machine.ram.as_slice() {
        println!(
            "memory: {:#x}..{:#x} ({} MiB)",
            ram.start,
            ram.end,
            ram.len() >> 20
        );
    }
    if let Some((columns, rows)) = output::screen_size() {
        println!("screen: {columns} columns, {rows} rows");
    }
    println!("device tree at {:#x}", machine.dtb.start);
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
    if let Some(memory) = &machine.uncached {
        uncached::init(memory);
    }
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

    gic::init(machine.gic.as_ref().expect("the device tree has no GICv2"));
    rtc::init(machine.rtc.as_ref());
    power_button::init(machine.power_button.as_ref());
    restart::init(machine.power_manager.as_ref());
    let watchdog = cmdline::get(machine.bootargs, "watchdog").map(|seconds| match seconds {
        "" => restart::MAX_SECONDS,
        n => n.parse().expect("bad watchdog"),
    });
    if let Some(seconds) = watchdog {
        assert!(
            (2..=restart::MAX_SECONDS).contains(&seconds),
            "watchdog takes 2 to {} seconds",
            restart::MAX_SECONDS
        );
        match restart::start_watchdog(seconds) {
            true => println!("watchdog: restarts after {seconds} s without a sign of life"),
            false => println!("watchdog: this machine has none"),
        }
    }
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
            match wasm::boot(BootImage::new(bytes), &args, scheduler.handle()) {
                Ok(boot) => Some(boot),
                Err(e) => panic!("cannot load the boot image: {e:?}"),
            }
        }
        None => {
            println!("wasm: no boot image (QEMU -initrd), nothing to run");
            None
        }
    };
    if let Some(seconds) = watchdog {
        let handle = scheduler.handle();
        handle.spawn(restart::keep_from_restarting(handle.clone(), seconds));
    }
    let hang_after = cmdline::get(machine.bootargs, "test-hang-after");
    let hang_after: Option<u64> = hang_after.map(|s| s.parse().expect("bad test-hang-after"));
    let handle = scheduler.handle();
    scheduler.handle().spawn(async move {
        if let Some(boot) = boot
            && let Err(e) = boot.await
        {
            panic!("running the boot image failed: {e:?}");
        }
        if let Some(seconds) = hang_after {
            handle.sleep(seconds * 1_000_000_000).await;
            println!("hanging, as test-hang-after says");
            // With interrupts, so that this last line gets out.
            loop {
                arch::wait_for_interrupt();
            }
        }
        if exit_after.is_some() || power_button::present() {
            power_off_when_done(handle, exit_after).await;
        }
        // Stay alive, so the scheduler keeps idling when nothing else runs.
        core::future::pending::<()>().await;
    });
    scheduler.run();
    unreachable!("the kernel's own task never finishes");
}

/// How often the kernel looks at the power button, and, once it is
/// pressed, whether the work in the background is done.
const POWER_POLL_NS: u64 = 100_000_000;

/// The kernel's own task, once init has finished: power off once the power
/// button was pressed and the work in the background is done (compiled
/// code optimized and on disk), or, with `test-exit-after`, `exit_after`
/// seconds from now at the latest, while the instances that init spawned
/// keep running. In a test run it prints what the timer did meanwhile.
/// Without either, the kernel prints nothing once init has finished: the
/// console is the shell's.
async fn power_off_when_done(scheduler: Handle, exit_after: Option<u64>) {
    let (start_ns, start_ticks) = (scheduler.now_ns(), timer::ticks());
    let start_preemptions = squire_runtime::preemptions();
    let deadline = exit_after.map(|seconds| start_ns + seconds * 1_000_000_000);
    let mut pressed = false;
    loop {
        scheduler.sleep(POWER_POLL_NS).await;
        if !pressed && power_button::pressed() {
            pressed = true;
            println!("power button: powering off once the work in the background is done");
        }
        if pressed && squire_runtime::background_idle() {
            break;
        }
        if deadline.is_some_and(|deadline| scheduler.now_ns() >= deadline) {
            break;
        }
    }
    if exit_after.is_some() {
        println!(
            "ran {}s after init ({} timer interrupts, {} preemptions)",
            (scheduler.now_ns() - start_ns) / 1_000_000_000,
            timer::ticks() - start_ticks,
            squire_runtime::preemptions() - start_preemptions,
        );
        println!("test run complete, powering off");
    } else {
        println!("powering off");
    }
    psci::system_off();
}
