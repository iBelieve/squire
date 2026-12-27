//! The Squire kernel.
//!
//! Boots on aarch64, in QEMU's `virt` machine and on the Raspberry Pi 4 (what
//! differs is in the device tree), prints to the PL011 UART, sets up a frame
//! allocator, the MMU and a heap, takes a periodic interrupt from the ARM
//! generic timer through the GIC, then starts init, the root component, on
//! Wasmtime. Init follows the composition graph in the boot image to link and
//! run everything else, and has the on-device compiler component compile what
//! the boot image does not have as native code: with Winch first, and with
//! Cranelift once it is worth it. Everything runs as tasks on the scheduler
//! (`squire-sched`), on every core that the firmware can start (`cores.rs`),
//! and the timer preempts guests that run for longer than a
//! tick. Drivers are components too: init can give one a device's registers and
//! interrupt, such as the UART's input, or a virtio device, whose queues and
//! DMA memory the kernel keeps.
//!
//! Kernel command line options (QEMU `-append`):
//!
//! - `test-exit-after=N`: once init has finished, power off after N seconds
//!   at most (while the tasks it spawned keep running); also power off on
//!   panic. Used by the end-to-end test in `tools/qemu-test.sh`, which
//!   presses the power button sooner, once its typing is through. Before
//!   powering off, the kernel prints what the timer and the cores did
//!   meanwhile.
//! - `test-no-rtc`: do without the real-time clock, as on a machine that has
//!   none.
//!
//! The power button (QEMU's `system_powerdown`) powers the machine off once
//! what the kernel has compiled is on disk, so that the next boot finds it
//! there. It does not wait for code that is still being optimized, or for
//! any component. A component linked to `squire:power/power`, as the shell
//! is, can ask for the same, or for a restart.
//!
//! Words after a lone `--` are arguments for init: the composition graphs to
//! follow, if not the default `system/boot.sqd`.

#![no_std]
#![no_main]

extern crate alloc;

#[macro_use]
mod output;

mod arch;
mod cores;
mod devices;
mod exceptions;
mod frame;
mod framebuffer;
mod gc_heap;
mod gic;
mod heap;
mod mmu;
mod panic;
mod power;
mod power_button;
mod psci;
mod restart;
mod rtc;
mod schedule;
mod timer;
mod uart;
mod wasm;

use alloc::{boxed::Box, format, string::String, vec::Vec};
use core::arch::global_asm;
use spin::Once;
use squire_kernel::{bootimage::BootImage, cmdline, machine, machine::Machine};
use squire_runtime::PowerChange;
use squire_sched::Handle;

global_asm!(
    include_str!("boot.s"),
    STACK_TOP = const cores::STACK_TOP,
    EXCEPTION_STACK_TOP = const cores::EXCEPTION_STACK_TOP,
    START_STACK_TOP = const cores::START_STACK_TOP,
    START_MAIR = const cores::START_MAIR,
    START_TTBR0 = const cores::START_TTBR0,
    START_SCTLR = const cores::START_SCTLR,
);
global_asm!(include_str!("vectors.s"));

/// Timer interrupts per second, which is also how often Wasmtime's epoch
/// advances.
const TICK_HZ: u64 = 100;

/// Rust entry point, called from `boot.s` on core 0 at EL1 with the MMU off
/// and interrupts masked, with the device tree's address.
#[unsafe(no_mangle)]
extern "C" fn kernel_main(dtb_ptr: usize) -> ! {
    cores::init();
    // SAFETY: `boot.s` passes what the boot loader passed it, and the frame
    // allocator keeps that memory reserved forever.
    let tree = unsafe { machine::tree(dtb_ptr) };
    // First of all, so that a panic from here on shows.
    if let Some(uart) = machine::uart(&tree) {
        output::init_uart(&uart);
    }
    let machine = Machine::new(tree, dtb_ptr);
    // Nothing else can print, or take a lock, before the MMU is on (`output.rs`).
    let framebuffer = framebuffer::init(&machine);
    mmu::init(&machine, framebuffer.as_ref().map(|f| f.memory()));
    output::init(framebuffer);
    println!();
    println!("hello from squire");

    power::init(&machine);
    let exit_after = cmdline::get(machine.bootargs, "test-exit-after");
    panic::power_off_on_panic(exit_after.is_some() && power::available());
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
    frame::self_test();
    heap::init();
    {
        let v: Vec<u64> = (1..=10).collect();
        let b = Box::new(v.iter().sum::<u64>());
        assert_eq!(*b, 55);
        println!("heap: ok");
    }
    mmu::init_upper();
    gc_heap::self_test();
    let (free, total) = frame::stats();
    println!(
        "frames: {free} of {total} free ({} MiB)",
        (free * frame::FRAME_SIZE) >> 20
    );

    gic::init(machine.gic.as_ref().expect("the device tree has no GICv2"));
    // To test a machine without one: QEMU's `virt` always has it.
    let no_rtc = cmdline::get(machine.bootargs, "test-no-rtc").is_some();
    rtc::init(machine.rtc.as_ref().filter(|_| !no_rtc));
    power_button::init(machine.power_button.as_ref());
    devices::init(&machine);
    timer::init(TICK_HZ);
    arch::enable_irqs();
    println!("timer: {TICK_HZ} Hz, counter at {} Hz", timer::counter_freq());

    let scheduler = schedule::init();
    scheduler.spawn(change_power_when_asked(scheduler.clone(), exit_after));
    cores::start(&machine);
    println!("cores: {}", cores::running());

    wasm::init();
    let boot = match &machine.initrd {
        Some(initrd) => {
            // SAFETY: the boot loader loaded the boot image here; the frame
            // allocator keeps it reserved forever and nothing writes to it.
            let bytes =
                unsafe { core::slice::from_raw_parts(initrd.start as *const u8, initrd.end - initrd.start) };
            let args: Vec<&str> = cmdline::program_args(machine.bootargs).collect();
            match wasm::boot(BootImage::new(bytes), &args, scheduler.clone()) {
                Ok(boot) => Some(boot),
                Err(e) => panic!("cannot load the boot image: {e:?}"),
            }
        }
        None => {
            println!("wasm: no boot image (QEMU -initrd), nothing to run");
            None
        }
    };
    let handle = scheduler.clone();
    scheduler.spawn(async move {
        if let Some(boot) = boot
            && let Err(e) = boot.await
        {
            panic!("running the boot image failed: {e:?}");
        }
        INIT_FINISHED.call_once(|| Counts::now(&handle));
    });
    schedule::run(0)
}

/// What the timer and the cores have done so far.
struct Counts {
    ns: u64,
    ticks: u64,
    preemptions: u64,
    /// For how long each core has waited for something to do.
    waited: [u64; cores::MAX_CORES],
}

impl Counts {
    fn now(scheduler: &Handle) -> Counts {
        Counts {
            ns: scheduler.now_ns(),
            ticks: timer::ticks(),
            preemptions: squire_runtime::preemptions(),
            waited: schedule::waited(),
        }
    }
}

/// The counts when init had finished, once it has.
static INIT_FINISHED: Once<Counts> = Once::new();

/// How often the kernel looks at the power button and for requests, and,
/// once there is one, whether compiled code is saved.
const POWER_POLL_NS: u64 = 100_000_000;

/// The longest that compiled code gets to be saved in once the machine is to
/// power off or restart: the disk may have stopped answering.
const SAVE_LIMIT_NS: u64 = 30_000_000_000;

/// The kernel's own task: power off or restart once that was asked for (with
/// the power button, or by a component) and compiled code is saved, or, with
/// `test-exit-after`, power off `exit_after` seconds after init has finished
/// at the latest. Whatever else runs is cut off. In a test run it prints
/// what the timer and the cores did since init finished. Until then, the kernel prints
/// nothing once init has finished: the console is the shell's.
async fn change_power_when_asked(scheduler: Handle, exit_after: Option<u64>) {
    let mut save_deadline = None;
    let change = loop {
        scheduler.sleep(POWER_POLL_NS).await;
        if power_button::pressed() {
            power::request(PowerChange::Off);
            println!("power button: powering off once compiled code is saved");
        }
        let now = scheduler.now_ns();
        if let Some(change) = power::requested() {
            let deadline = *save_deadline.get_or_insert(now + SAVE_LIMIT_NS);
            if squire_runtime::compiled_code_is_saved() {
                break change;
            }
            if now >= deadline {
                println!("giving up on saving compiled code");
                break change;
            }
        }
        if let (Some(seconds), Some(start)) = (exit_after, INIT_FINISHED.get())
            && now >= start.ns + seconds * 1_000_000_000
        {
            break PowerChange::Off;
        }
    };
    if exit_after.is_some() {
        if let Some(start) = INIT_FINISHED.get() {
            let end = Counts::now(&scheduler);
            println!(
                "ran {}s after init ({} timer interrupts, {} preemptions)",
                (end.ns - start.ns) / 1_000_000_000,
                end.ticks - start.ticks,
                end.preemptions - start.preemptions,
            );
            let busy = (0..cores::running()).map(|core| {
                let waited = end.waited[core].saturating_sub(start.waited[core]);
                format!(" {}%", 100 - (waited * 100 / (end.ns - start.ns).max(1)).min(100))
            });
            println!("cores: busy{}", busy.collect::<String>());
        }
        println!("test run complete, {}", change.doing());
    } else {
        println!("{}", change.doing());
    }
    power::apply(change)
}
