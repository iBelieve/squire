//! The Raspberry Pi 4's Ethernet port. The kernel drives it
//! (`squire-genet`) and shares it: a driver component sends and receives
//! frames (`squire:nic/card`), and the kernel sends its own log.
//!
//! What the kernel does with it by itself runs in the timer's interrupt
//! handler ([`tick`]): notice the cable, send the log, and see to requests
//! (`squire_kernel::netlog`). So the log goes out from early boot, and still
//! does when a task hangs; and after a panic, [`run_after_panic`] goes on
//! with it. The handler never waits for a lock: if what it interrupted has
//! one, the next tick is soon enough. Nothing here prints, for the same
//! reason.

use crate::uncached::UncachedDma;
use crate::window::Window;
use crate::{restart, timer};
use alloc::boxed::Box;
use alloc::string::{String, ToString};
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, Ordering};
use spin::{Mutex, MutexGuard, Once};
use squire_genet::{Card, SendError};
use squire_kernel::cmdline;
use squire_kernel::machine::Ethernet;
use squire_kernel::netlog::{self, Log, Request};
use squire_runtime::nic::NetworkCard;

/// The log, to send. Taken with the console's lock or [`PORT`]'s held, never
/// the other way round.
static LOG: Mutex<Log> = Mutex::new(Log::new());

/// Whether the command line says to send the log, and to restart when asked
/// over the network.
static SENDS_LOG: AtomicBool = AtomicBool::new(false);
static RESTARTS: AtomicBool = AtomicBool::new(false);

struct Port {
    card: Card,
    /// A number for this boot, which the packets carry.
    boot: u32,
    /// When to look at the cable next.
    next_check_ns: u64,
}

/// The IP address and prefix length the port is to have, as the command line
/// says it.
static ADDRESS: Once<&'static str> = Once::new();

static PORT: Mutex<Option<Port>> = Mutex::new(None);

/// How often to look at the cable, with a link and without one.
const CHECK_NS: u64 = 1_000_000_000;
const CHECK_UNLINKED_NS: u64 = 100_000_000;

/// The most packets of the log that go out in one tick.
const MAX_PACKETS: usize = 8;

/// Read the options on the command line. From now on, what is printed goes
/// in the log.
pub fn set_options(cmdline: &'static str) {
    let has = |option| cmdline::get(cmdline, option).is_some();
    SENDS_LOG.store(has("log-to-network"), Ordering::Relaxed);
    RESTARTS.store(has("restart-from-network"), Ordering::Relaxed);
    if let Some(address) = cmdline::get(cmdline, "address") {
        ADDRESS.call_once(|| address);
    }
}

/// Add to the log what the console prints.
pub fn log(text: &str) {
    if SENDS_LOG.load(Ordering::Relaxed) {
        LOG.lock().push(text.as_bytes());
    }
}

/// Start the port. Call with interrupts masked, before anything uses it.
pub fn init(ethernet: &Ethernet) -> Result<(), &'static str> {
    // SAFETY: the device tree says that these are the controller's
    // registers, the memory map has them, and only the card uses them.
    let registers = unsafe { Window::new(ethernet.registers.clone()) };
    let card = Card::start(Box::leak(Box::new(registers)), &UncachedDma, ethernet.mac)?;
    // The counter's lowest bits differ from boot to boot: it counts 54
    // million times a second.
    let boot = timer::counter() as u32;
    *PORT.lock() = Some(Port {
        card,
        boot,
        next_check_ns: 0,
    });
    Ok(())
}

fn now_ns() -> u64 {
    (u128::from(timer::counter()) * 1_000_000_000 / u128::from(timer::counter_freq())) as u64
}

/// Do what there is to do now. Call a few times a second or more, from an
/// interrupt handler.
pub fn tick() {
    if let Some(mut port) = PORT.try_lock()
        && let Some(port) = &mut *port
    {
        port.run();
    }
}

impl Port {
    fn run(&mut self) {
        let now_ns = now_ns();
        if now_ns >= self.next_check_ns {
            self.card.check_link();
            let wait = match self.card.link() {
                Some(_) => CHECK_NS,
                None => CHECK_UNLINKED_NS,
            };
            self.next_check_ns = now_ns + wait;
        }

        let (mut asked_for_log, mut asked_to_restart) = (false, false);
        self.card.look(|frame| match netlog::request(frame) {
            Some(Request::Log) => asked_for_log = true,
            Some(Request::Restart) => asked_to_restart = true,
            None => {}
        });
        if asked_to_restart && RESTARTS.load(Ordering::Relaxed) {
            restart::restart();
        }
        if SENDS_LOG.load(Ordering::Relaxed)
            && self.card.link().is_some()
            && let Some(mut log) = LOG.try_lock()
        {
            if asked_for_log {
                log.send_again();
            }
            self.send(&mut log, now_ns);
        }
    }

    /// Send what is new in the log, if there is a link and room for it.
    fn send(&mut self, log: &mut Log, now_ns: u64) {
        let mut frame = [0; netlog::MAX_FRAME];
        for _ in 0..MAX_PACKETS {
            // Leave most of the room for the driver.
            if self.card.unsent() >= 16 {
                return;
            }
            let Some(len) = log.next_frame(now_ns, self.boot, self.card.mac(), &mut frame) else {
                return;
            };
            // There is a link and room, and the size is right.
            self.card.send(&frame[..len]).ok();
        }
    }
}

/// Before a panic prints: free the log, if what panicked had it.
///
/// # Safety
///
/// Only for a panic, with interrupts masked: whatever the panic interrupted
/// must never run again.
pub unsafe fn free_log() {
    if LOG.is_locked() {
        // SAFETY: whatever has the lock never runs again, says the caller.
        unsafe { LOG.force_unlock() };
    }
}

/// After a panic: go on sending the log and seeing to requests, for good,
/// if there is a network port and the command line says to.
///
/// # Safety
///
/// Only for a panic, with interrupts masked: whatever the panic interrupted
/// must never run again.
pub unsafe fn run_after_panic() {
    if !SENDS_LOG.load(Ordering::Relaxed) && !RESTARTS.load(Ordering::Relaxed) {
        return;
    }
    if PORT.is_locked() {
        // SAFETY: whatever has the lock never runs again, says the caller.
        unsafe { PORT.force_unlock() };
    }
    if PORT.lock().is_none() {
        return;
    }
    loop {
        tick();
        timer::delay_us(10_000);
    }
}

/// The port as its driver gets it.
pub struct SharedPort;

/// The port, once [`init`] started it: a driver only gets it then. The
/// timer's handler does not take the lock by waiting, so it cannot get stuck
/// on this.
fn port() -> MutexGuard<'static, Option<Port>> {
    PORT.lock()
}

const STARTED: &str = "the port is started before a driver gets it";

impl NetworkCard for SharedPort {
    fn mac(&self) -> [u8; 6] {
        port().as_ref().expect(STARTED).card.mac()
    }

    fn address(&self) -> Option<&str> {
        ADDRESS.get().copied()
    }

    fn link(&self) -> Option<String> {
        let link = port().as_ref().expect(STARTED).card.link();
        link.map(|link| link.to_string())
    }

    fn send(&self, frame: &[u8]) -> Result<(), String> {
        let sent = port().as_mut().expect(STARTED).card.send(frame);
        sent.map_err(|e| match e {
            SendError::BadSize(size) => alloc::format!(
                "a frame is {} to {} bytes, not {size}",
                squire_genet::MIN_FRAME,
                squire_genet::MAX_FRAME
            ),
            SendError::NoLink => "no network cable is connected, or its link is not up yet".into(),
            SendError::Busy => "the network card is not sending".into(),
        })
    }

    fn receive(&self) -> Option<Vec<u8>> {
        port().as_mut().expect(STARTED).card.receive()
    }

    fn acknowledge(&self) {
        port().as_ref().expect(STARTED).card.acknowledge();
    }
}
