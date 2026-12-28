//! The machine's cores: starting them, what each has of its own, and what
//! one asks of the others.
//!
//! The firmware starts core 0, which sets the kernel up. [`start`] then has
//! the firmware start the others (with PSCI), and each runs the scheduler's
//! tasks like core 0 does. A machine without PSCI keeps to core 0.
//!
//! One core gets another's attention with an interrupt that it sends through
//! the GIC, for three things: to run a task ([`wake`]), to stand still while
//! memory that it may use is unmapped or changes ([`with_others_stopped`]),
//! and to stop for good when the kernel panics or the machine goes off
//! ([`halt_others`]).

use crate::arch::{self, read_sysreg, write_sysreg};
use crate::{gic, mmu, schedule};
use alloc::boxed::Box;
use core::cell::UnsafeCell;
use core::hint::spin_loop;
use core::mem::{offset_of, size_of};
use core::ops::Range;
use core::sync::atomic::{AtomicBool, AtomicPtr, AtomicU8, AtomicU32, AtomicUsize, Ordering};
use squire_kernel::machine::Machine;

/// The most cores the kernel uses, which is as many as a GICv2 can have.
pub const MAX_CORES: usize = 8;

/// The interrupts that cores send each other (0 to 15 are for this).
pub const WAKE: u32 = 0;
pub const STOP: u32 = 1;
pub const HALT: u32 = 2;
/// Time has passed: whatever WebAssembly this core runs has to let others run.
pub const TICK: u32 = 3;

/// A core's stacks, each with an unmapped guard page below it, so that an
/// overflow faults instead of corrupting what lies below. The kernel runs
/// on `stack` (SP_EL0); exceptions run on their own (SP_EL1).
#[repr(C, align(4096))]
struct Stacks {
    guard: [u8; PAGE],
    stack: [u8; 512 << 10],
    exception_guard: [u8; PAGE],
    exception_stack: [u8; 64 << 10],
}

const PAGE: usize = squire_kernel::paging::PAGE_SIZE;

/// Where core 0's stacks begin, from the start of [`STACKS`], for `boot.s`.
pub const STACK_TOP: usize = offset_of!(Stacks, exception_guard);
pub const EXCEPTION_STACK_TOP: usize = size_of::<Stacks>();

struct AllStacks(UnsafeCell<[Stacks; MAX_CORES]>);

// SAFETY: only their addresses are taken here; each core uses its own.
unsafe impl Sync for AllStacks {}

/// Every core's stacks, core 0's first. The linker script puts them last, and
/// takes no room for them in the kernel's file.
#[unsafe(link_section = ".stacks")]
static STACKS: AllStacks = AllStacks(UnsafeCell::new(
    [const {
        Stacks {
            guard: [0; PAGE],
            stack: [0; 512 << 10],
            exception_guard: [0; PAGE],
            exception_stack: [0; 64 << 10],
        }
    }; MAX_CORES],
));

fn stacks(core: usize) -> usize {
    STACKS.0.get().addr() + core * size_of::<Stacks>()
}

/// The memory of every core's stacks, without the guard pages.
pub fn stack_memory() -> impl Iterator<Item = Range<usize>> {
    (0..MAX_CORES).map(stacks).flat_map(|start| {
        let stack = start + offset_of!(Stacks, stack);
        let exception_stack = start + offset_of!(Stacks, exception_stack);
        [
            stack..start + STACK_TOP,
            exception_stack..start + EXCEPTION_STACK_TOP,
        ]
    })
}

/// Whether `va` is in the guard page below one of the stacks.
pub fn is_stack_guard(va: usize) -> bool {
    let all = stacks(0)..stacks(MAX_CORES);
    all.contains(&va) && !stack_memory().any(|stack| stack.contains(&va))
}

/// What a core has of its own. TPIDR_EL1 holds the address of its own.
struct Core {
    number: AtomicUsize,
    /// Its bit at the GIC, which numbers the cores itself.
    gic_bit: AtomicU8,
    /// [`OFF`], [`ONLINE`] or [`TOO_LATE`].
    state: AtomicU8,
    /// Wasmtime's thread-local storage.
    tls: [AtomicPtr<u8>; 2],
}

/// It has not said that it started.
const OFF: u8 = 0;
/// It takes interrupts, and runs tasks.
const ONLINE: u8 = 1;
/// It took too long to start, so the kernel does without it.
const TOO_LATE: u8 = 2;

static CORES: [Core; MAX_CORES] = [const {
    Core {
        number: AtomicUsize::new(0),
        gic_bit: AtomicU8::new(0),
        state: AtomicU8::new(OFF),
        tls: [const { AtomicPtr::new(core::ptr::null_mut()) }; 2],
    }
}; MAX_CORES];

/// What this core has of its own. A task may go on on another core once it
/// has waited: do not hold on to this for longer.
fn this() -> &'static Core {
    let core = read_sysreg!(tpidr_el1) as *const Core;
    // SAFETY: `init_this` put the address of one of `CORES` there.
    unsafe { &*core }
}

/// This core's number, below [`MAX_CORES`]: 0 for the one that booted.
pub fn number() -> usize {
    this().number.load(Ordering::Relaxed)
}

/// This core's slot `slot` of Wasmtime's thread-local storage.
pub fn tls(slot: usize) -> &'static AtomicPtr<u8> {
    &this().tls[slot]
}

/// Make this core number `number`.
fn init_this(number: usize) {
    let core = &CORES[number];
    core.number.store(number, Ordering::Relaxed);
    write_sysreg!(tpidr_el1, (&raw const *core).addr() as u64);
}

/// Set up core 0. Call before anything else in this module, on core 0.
pub fn init() {
    init_this(0);
}

/// The bits at the GIC of the cores that run, but for this one.
fn others() -> u8 {
    let running = CORES
        .iter()
        .filter(|core| core.state.load(Ordering::Acquire) == ONLINE);
    let bits = running.fold(0, |bits, core| bits | core.gic_bit.load(Ordering::Relaxed));
    bits & !this().gic_bit.load(Ordering::Relaxed)
}

/// What a core that starts needs to know, for `secondary_start` in `boot.s`.
/// It reads this without its caches.
#[repr(C, align(64))]
struct Start {
    stack_top: usize,
    exception_stack_top: usize,
    mair: u64,
    tcr: u64,
    ttbr0: u64,
    ttbr1: u64,
    sctlr: u64,
    number: usize,
}

pub const START_STACK_TOP: usize = offset_of!(Start, stack_top);
pub const START_MAIR: usize = offset_of!(Start, mair);
pub const START_TTBR0: usize = offset_of!(Start, ttbr0);
pub const START_SCTLR: usize = offset_of!(Start, sctlr);

unsafe extern "C" {
    fn secondary_start();
}

/// How long a core gets to start.
const START_LIMIT_NS: u64 = 1_000_000_000;

/// How many cores run. They are numbered from 0 on.
pub fn running() -> usize {
    let running = |core: &&Core| core.state.load(Ordering::Acquire) == ONLINE;
    CORES.iter().filter(running).count()
}

/// Start the machine's other cores, and have them run tasks. Call once, on
/// core 0 with interrupts on, once the scheduler has a task that never
/// finishes. Nothing may make code executable meanwhile.
pub fn start(machine: &Machine) {
    let this = &CORES[0];
    this.gic_bit.store(gic::this_core(), Ordering::Relaxed);
    this.state.store(ONLINE, Ordering::Release);

    // Affinity fields: which core this is, as the device tree has it.
    let own = read_sysreg!(mpidr_el1) & 0xff_00ff_ffff;
    let mut running = 1;
    for mpidr in machine.psci_cores().filter(|mpidr| *mpidr != own) {
        if running == MAX_CORES {
            println!("cores: using {MAX_CORES}, the most the kernel can");
            break;
        }
        match start_one(mpidr, running) {
            Ok(()) => running += 1,
            Err(NotStarted::Firmware(error)) => {
                println!("cores: the firmware cannot start core {mpidr:#x} (PSCI error {error})");
            }
            // It may have the stacks of this number, so no other gets them.
            Err(NotStarted::TooLate) => {
                println!("cores: core {mpidr:#x} did not start in time, going on with {running}");
                break;
            }
        }
    }
}

/// Why a core does not run.
enum NotStarted {
    /// The firmware refused, with this error.
    Firmware(i64),
    TooLate,
}

/// Start the core that `mpidr` names, as core `number`, and wait until it
/// runs.
fn start_one(mpidr: u64, number: usize) -> Result<(), NotStarted> {
    let start = Box::leak(Box::new(Start {
        stack_top: stacks(number) + STACK_TOP,
        exception_stack_top: stacks(number) + EXCEPTION_STACK_TOP,
        mair: read_sysreg!(mair_el1),
        tcr: read_sysreg!(tcr_el1),
        ttbr0: read_sysreg!(ttbr0_el1),
        ttbr1: read_sysreg!(ttbr1_el1),
        sctlr: read_sysreg!(sctlr_el1),
        number,
    }));
    let address = (&raw const *start).addr();
    mmu::write_back(address..address + size_of::<Start>());
    // SAFETY: `secondary_start` is for this, and takes a `Start`, which is
    // in memory now.
    unsafe { crate::psci::cpu_on(mpidr, secondary_start as *const () as usize, address) }
        .map_err(NotStarted::Firmware)?;
    let state = &CORES[number].state;
    let deadline = schedule::now_ns() + START_LIMIT_NS;
    while state.load(Ordering::Acquire) != ONLINE {
        if schedule::now_ns() >= deadline {
            return match state.compare_exchange(OFF, TOO_LATE, Ordering::AcqRel, Ordering::Acquire) {
                Ok(_) => Err(NotStarted::TooLate),
                Err(_) => Ok(()),
            };
        }
        spin_loop();
    }
    Ok(())
}

/// Where a core that [`start`] started comes to from `boot.s`, with the MMU
/// on and interrupts masked.
#[unsafe(no_mangle)]
extern "C" fn secondary_main(number: usize) -> ! {
    init_this(number);
    gic::init_core();
    let core = this();
    core.gic_bit.store(gic::this_core(), Ordering::Relaxed);
    // From here on the others can have it stop, so before it uses anything
    // that they may unmap, it has to say that it is there.
    if core
        .state
        .compare_exchange(OFF, ONLINE, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        arch::halt();
    }
    arch::enable_irqs();
    schedule::run(number)
}

/// Have core `number` look for work, if it waits for an interrupt. May be
/// called from an interrupt handler.
pub fn wake(number: usize) {
    let core = &CORES[number];
    if !core::ptr::eq(core, this()) {
        gic::send(WAKE, core.gic_bit.load(Ordering::Relaxed));
    }
}

/// Tell the other cores that the timer ticked, but for those that wait for
/// something to do. For the timer's interrupt handler.
pub fn tick_others() {
    let busy = CORES
        .iter()
        .enumerate()
        .filter(|(number, core)| {
            core.state.load(Ordering::Acquire) == ONLINE && !schedule::is_waiting(*number)
        })
        .fold(0, |bits, (_, core)| bits | core.gic_bit.load(Ordering::Relaxed));
    let busy = busy & !this().gic_bit.load(Ordering::Relaxed);
    if busy != 0 {
        gic::send(TICK, busy);
    }
}

/// Whether a core wants the others to stand still.
static STOPPING: AtomicBool = AtomicBool::new(false);

/// The cores that do, by their bits at the GIC.
static STOPPED: AtomicU8 = AtomicU8::new(0);

/// Run `f` while every other core stands still, in an interrupt handler that
/// uses only its own stack and this module's statics. What `f` changed about
/// code or the translation tables, the others see when they go on: returning
/// from the interrupt has them fetch afresh.
///
/// `f` can take no lock and not allocate, as another core may have been
/// stopped while it does. One core at a time may call this, and any that waits
/// for its turn has to take interrupts meanwhile.
pub fn with_others_stopped<T>(f: impl FnOnce() -> T) -> T {
    let daif = arch::mask_irqs();
    let others = others();
    if others != 0 {
        STOPPING.store(true, Ordering::SeqCst);
        gic::send(STOP, others);
        while STOPPED.load(Ordering::Acquire) != others {
            // This one may be asked to halt, but not to stop.
            halt_if_asked();
            spin_loop();
        }
    }
    let result = f();
    if others != 0 {
        STOPPING.store(false, Ordering::Release);
        while STOPPED.load(Ordering::Acquire) != 0 {
            halt_if_asked();
            spin_loop();
        }
    }
    arch::restore_irqs(daif);
    result
}

/// If another core wants this one to stand still, do, until it is done.
/// Whoever spins with interrupts masked, waiting for another core, has to
/// call this: that core may be stopped, by one that waits for this one.
pub fn stop_if_asked() {
    halt_if_asked();
    if !STOPPING.load(Ordering::Acquire) {
        return;
    }
    let bit = this().gic_bit.load(Ordering::Relaxed);
    STOPPED.fetch_or(bit, Ordering::AcqRel);
    while STOPPING.load(Ordering::Acquire) {
        halt_if_asked();
        spin_loop();
    }
    arch::instruction_sync_barrier();
    STOPPED.fetch_and(!bit, Ordering::AcqRel);
}

/// The core that halts the others, plus one.
static HALTING: AtomicU32 = AtomicU32::new(0);

/// How many cores halted for it.
static HALTED: AtomicU32 = AtomicU32::new(0);

/// How long the other cores get to halt.
const HALT_LIMIT_NS: u64 = 100_000_000;

/// Stop every other core for good, for a panic, or as the machine goes off.
/// If another one is doing so already, this one halts instead. Interrupts
/// must be masked.
pub fn halt_others() {
    // Before `start`, no other core runs. Nor may this use the atomic
    // instructions below then: they only work once the MMU is on.
    if CORES[0].state.load(Ordering::Acquire) != ONLINE {
        return;
    }
    let me = number() as u32 + 1;
    match HALTING.compare_exchange(0, me, Ordering::AcqRel, Ordering::Acquire) {
        Ok(_) => {}
        // Once is enough: a panic powers off, or panics itself.
        Err(first) if first == me => return,
        Err(_) => halt_if_asked(),
    }
    let others = others();
    if others == 0 {
        return;
    }
    gic::send(HALT, others);
    // One that has interrupts masked does not hear of it, and may be stuck.
    let deadline = schedule::now_ns() + HALT_LIMIT_NS;
    while HALTED.load(Ordering::Acquire) < others.count_ones() && schedule::now_ns() < deadline {
        spin_loop();
    }
}

/// Halt if another core wants the others to.
fn halt_if_asked() {
    let first = HALTING.load(Ordering::Acquire);
    if first != 0 && first != number() as u32 + 1 {
        HALTED.fetch_add(1, Ordering::AcqRel);
        arch::halt();
    }
}

/// Called from the interrupt handler for `intid`: whether another core sent
/// it.
pub fn handle_irq(intid: u32) -> bool {
    match intid {
        // Having been interrupted is all it takes: see `schedule`'s `idle`.
        // What a tick is for, the interrupt handler does.
        WAKE | TICK => {}
        STOP | HALT => stop_if_asked(),
        _ => return false,
    }
    true
}
