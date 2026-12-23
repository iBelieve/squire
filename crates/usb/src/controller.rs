//! The controller itself. Section numbers are of the xHCI specification,
//! revision 1.2.

use crate::memory::{EventRing, Page, Ring, TRBS, Trb, control, kind};
use crate::{Registers, Wait};
use alloc::boxed::Box;
use alloc::collections::VecDeque;
use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;
use squire_virtio::{Dma, PAGE_SIZE};

// Capability registers (5.3).
const CAPLENGTH: usize = 0x00;
const HCSPARAMS1: usize = 0x04;
const HCSPARAMS2: usize = 0x08;
const HCCPARAMS1: usize = 0x10;
const DBOFF: usize = 0x14;
const RTSOFF: usize = 0x18;

/// Contexts take 64 bytes, not 32.
const HCC_CSZ: u32 = 1 << 2;

// Operational registers (5.4), from CAPLENGTH.
const USBCMD: usize = 0x00;
const USBSTS: usize = 0x04;
const CRCR: usize = 0x18;
const DCBAAP: usize = 0x30;
const CONFIG: usize = 0x38;
const PORTSC: usize = 0x400;
const PORT_STRIDE: usize = 0x10;

const CMD_RUN: u32 = 1 << 0;
const CMD_RESET: u32 = 1 << 1;
const CMD_INTERRUPTS: u32 = 1 << 2;
const STS_HALTED: u32 = 1 << 0;
const STS_SYSTEM_ERROR: u32 = 1 << 2;
const STS_EVENT: u32 = 1 << 3;
const STS_NOT_READY: u32 = 1 << 11;

const PORT_CONNECTED: u32 = 1 << 0;
const PORT_ENABLED: u32 = 1 << 1;
const PORT_RESET: u32 = 1 << 4;
const PORT_POWER: u32 = 1 << 9;
const PORT_SPEED_SHIFT: u32 = 10;
/// What changed: written as 1 to clear.
const PORT_CHANGES: u32 = 0x7f << 17;
/// Of these: something was plugged in or pulled out.
const PORT_PLUGGED: u32 = 1 << 17;
/// The bits to write back as they are: the power, the indicator, and what
/// wakes the system. Others do something when written as 1.
const PORT_KEEP: u32 = PORT_POWER | 0b11 << 14 | 0b111 << 25;

// The first interrupter's registers (5.5.2), from RTSOFF.
const IMAN: usize = 0x20;
const IMOD: usize = 0x24;
const ERSTSZ: usize = 0x28;
const ERSTBA: usize = 0x30;
const ERDP: usize = 0x38;
const IMAN_PENDING: u32 = 1 << 0;
const IMAN_ENABLE: u32 = 1 << 1;
const ERDP_BUSY: u32 = 1 << 3;

// TRB types (6.4.6).
const NORMAL: u32 = 1;
const SETUP_STAGE: u32 = 2;
const DATA_STAGE: u32 = 3;
const STATUS_STAGE: u32 = 4;
const ENABLE_SLOT: u32 = 9;
const DISABLE_SLOT: u32 = 10;
const ADDRESS_DEVICE: u32 = 11;
const CONFIGURE_ENDPOINT: u32 = 12;
const EVALUATE_CONTEXT: u32 = 13;
const RESET_ENDPOINT: u32 = 14;
const STOP_ENDPOINT: u32 = 15;
const SET_DEQUEUE: u32 = 16;
const TRANSFER_EVENT: u32 = 32;
const COMMAND_EVENT: u32 = 33;
const PORT_EVENT: u32 = 34;

// TRB flags (6.4.1).
const ON_SHORT: u32 = 1 << 2;
const ON_COMPLETION: u32 = 1 << 5;
const IMMEDIATE: u32 = 1 << 6;
const DIRECTION_IN: u32 = 1 << 16;
const SLOT_SHIFT: u32 = 24;
const ENDPOINT_SHIFT: u32 = 16;

// Completion codes (6.4.5).
const SUCCESS: u32 = 1;
const STALL: u32 = 6;
const SHORT_PACKET: u32 = 13;

// Endpoint types, in an endpoint context (6.2.3).
const CONTROL: u32 = 4;
const INTERRUPT_IN: u32 = 7;

/// The control endpoint's number, in contexts and doorbells: each other
/// endpoint has twice its number, and one more if it goes in.
const CONTROL_DCI: usize = 1;

const MS: u64 = 1_000_000;
/// How long the controller gets for a command, or a reset.
const COMMAND_TIMEOUT: u64 = 2_000 * MS;
/// How long a device gets for a control request (USB 2.0, 9.2.6.4: 5 s).
const REQUEST_TIMEOUT: u64 = 5_000 * MS;
const RESET_TIMEOUT: u64 = 800 * MS;

/// The most devices at once, however many the controller could have.
const MAX_DEVICES: usize = 32;

/// How fast a device talks. The numbers are the controller's (7.2.2.1.1).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Speed {
    Full = 1,
    Low = 2,
    High = 3,
    Super = 4,
}

impl Speed {
    fn from_port(portsc: u32) -> Option<Speed> {
        Some(match portsc >> PORT_SPEED_SHIFT & 0xf {
            1 => Speed::Full,
            2 => Speed::Low,
            3 => Speed::High,
            4..=7 => Speed::Super,
            _ => return None,
        })
    }
}

/// The hub a device is plugged into.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Parent {
    pub device: u8,
    /// The hub's port, from 1.
    pub port: u8,
}

/// What the controller has to know about a device that is a hub.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Hub {
    pub ports: u8,
    /// Its transaction translator's think time, 0 to 3.
    pub think_time: u8,
}

/// An endpoint that a device sends reports on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct InterruptEndpoint {
    /// Its number, 1 to 15, without the direction.
    pub number: u8,
    pub max_packet: u16,
    /// `bInterval`, as in its descriptor.
    pub interval: u8,
}

/// A control request, as in its setup packet (USB 2.0, 9.3), but for the
/// direction and the length, which follow from what is asked.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Request {
    /// `bmRequestType`, without the direction.
    pub kind: u8,
    pub request: u8,
    pub value: u16,
    pub index: u16,
}

const GET_DESCRIPTOR: u8 = 6;
const SET_ADDRESS: u8 = 5;
const SET_CONFIGURATION: u8 = 9;
const DEVICE_DESCRIPTOR: u16 = 1;

/// What happened, that the driver did not wait for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Event {
    /// Something was plugged into this root port, or pulled out.
    PortChanged(u8),
    /// A device's endpoint sent this.
    Report {
        device: u8,
        endpoint: u8,
        bytes: Vec<u8>,
    },
    /// A device's endpoint failed, as when it is pulled out. It sends no
    /// more until the device is attached again.
    Failed { device: u8, endpoint: u8, error: String },
}

/// An endpoint's ring, and the memory its data goes through.
struct Endpoint {
    ring: Ring,
    data: Page,
}

impl Endpoint {
    fn new(dma: &'static dyn Dma) -> Result<Endpoint, String> {
        let both = Ring::new(dma).zip(Page::new(dma));
        let (ring, data) = both.ok_or_else(no_memory)?;
        Ok(Endpoint { ring, data })
    }
}

struct Interrupts {
    number: u8,
    max_packet: u16,
    endpoint: Endpoint,
}

struct Device {
    speed: Speed,
    /// The way to it from the root port: each hub's port, 4 bits each.
    route: u32,
    /// How many hubs are on the way.
    depth: u32,
    root_port: u8,
    /// The high-speed hub that translates for it (slot and port), if it is
    /// slower and behind one.
    translator: Option<Parent>,
    /// The context the controller keeps.
    output: Page,
    /// The context the kernel tells the controller changes with.
    input: Page,
    control: Endpoint,
    interrupts: Vec<Interrupts>,
}

impl Device {
    fn pages(&mut self) -> impl Iterator<Item = &mut Page> {
        let endpoints = core::iter::once(&mut self.control)
            .chain(self.interrupts.iter_mut().map(|i| &mut i.endpoint))
            .flat_map(|e| [e.ring.page(), &mut e.data]);
        [&mut self.output, &mut self.input].into_iter().chain(endpoints)
    }
}

/// How a control request ended.
struct Finished {
    code: u32,
    /// How many bytes of the data were left out.
    left: u32,
}

fn no_memory() -> String {
    "no memory for the USB controller".to_string()
}

fn describe(code: u32) -> String {
    match code {
        2 => "a data buffer error".to_string(),
        3 => "the device sent too much".to_string(),
        4 => "the device does not answer".to_string(),
        STALL => "the device refused".to_string(),
        _ => format!("error {code}"),
    }
}

/// A started controller.
pub struct Controller {
    registers: &'static dyn Registers,
    dma: &'static dyn Dma,
    operational: usize,
    runtime: usize,
    doorbells: usize,
    context_size: usize,
    ports: u8,
    commands: Ring,
    events: EventRing,
    /// The table of the event ring's one segment.
    segments: Page,
    /// The addresses of the devices' contexts, by slot.
    contexts: Page,
    /// Memory the controller wants for itself, and the table of it.
    scratch: Vec<Page>,
    /// By slot number, from 1.
    devices: Vec<Option<Box<Device>>>,
    /// The end of the command that runs: its code and slot.
    command_done: Option<(u32, u8)>,
    /// The device whose control request runs, and its data stage's TRB.
    requesting: Option<(u8, u64)>,
    request_left: u32,
    request_done: Option<Finished>,
    pending: VecDeque<Event>,
    /// The controller stopped answering.
    broken: bool,
}

impl Controller {
    /// Reset the controller and start it. The first events are the ports
    /// that have something plugged in.
    pub async fn start(
        registers: &'static dyn Registers,
        dma: &'static dyn Dma,
        wait: &impl Wait,
    ) -> Result<Controller, String> {
        let first = registers.read32(CAPLENGTH);
        if first == !0 {
            return Err("the USB controller does not answer".to_string());
        }
        let (slots, ports) = {
            let params = registers.read32(HCSPARAMS1);
            (params as usize & 0xff, (params >> 24) as u8)
        };
        let wide = registers.read32(HCCPARAMS1) & HCC_CSZ != 0;
        let params = registers.read32(HCSPARAMS2);
        let scratch_pages = ((params >> 21 & 0x1f) << 5 | params >> 27) as usize;
        // Its table is one page.
        if scratch_pages > PAGE_SIZE / 8 {
            return Err(no_memory());
        }

        let mut scratch = Vec::new();
        if scratch_pages > 0 {
            let mut table = Page::new(dma).ok_or_else(no_memory)?;
            for i in 0..scratch_pages {
                let page = Page::new(dma).ok_or_else(no_memory)?;
                table.write64(i * 8, page.phys());
                scratch.push(page);
            }
            scratch.push(table);
        }
        let mut contexts = Page::new(dma).ok_or_else(no_memory)?;
        if let Some(table) = scratch.last() {
            contexts.write64(0, table.phys());
        }
        let mut controller = Controller {
            registers,
            dma,
            operational: (first & 0xff) as usize,
            runtime: (registers.read32(RTSOFF) & !0x1f) as usize,
            doorbells: (registers.read32(DBOFF) & !0b11) as usize,
            context_size: if wide { 64 } else { 32 },
            ports,
            commands: Ring::new(dma).ok_or_else(no_memory)?,
            events: EventRing::new(dma).ok_or_else(no_memory)?,
            segments: Page::new(dma).ok_or_else(no_memory)?,
            contexts,
            scratch,
            devices: (0..=slots.min(MAX_DEVICES)).map(|_| None).collect(),
            command_done: None,
            requesting: None,
            request_left: 0,
            request_done: None,
            pending: VecDeque::new(),
            broken: false,
        };
        controller.set_up(wait).await?;
        Ok(controller)
    }

    /// Reset the controller, tell it where its memory is, and run it (4.2).
    async fn set_up(&mut self, wait: &impl Wait) -> Result<(), String> {
        let command = self.operational(USBCMD);
        self.set_operational(USBCMD, command & !CMD_RUN);
        self.until(wait, |c| c.operational(USBSTS) & STS_HALTED != 0)
            .await?;
        self.set_operational(USBCMD, CMD_RESET);
        self.until(wait, |c| {
            c.operational(USBCMD) & CMD_RESET == 0 && c.operational(USBSTS) & STS_NOT_READY == 0
        })
        .await?;

        self.set_operational(CONFIG, (self.devices.len() - 1) as u32);
        self.set_operational64(DCBAAP, self.contexts.phys());
        self.set_operational64(CRCR, self.commands.dequeue());

        let ring = self.events.page().phys();
        self.segments.write64(0, ring);
        self.segments.write32(8, TRBS as u32);
        self.set_runtime(ERSTSZ, 1);
        self.set_runtime64(ERDP, ring);
        self.set_runtime64(ERSTBA, self.segments.phys());
        // At most an interrupt every 250 us.
        self.set_runtime(IMOD, 1000);
        self.set_runtime(IMAN, IMAN_PENDING | IMAN_ENABLE);
        self.set_operational(USBCMD, CMD_RUN | CMD_INTERRUPTS);
        self.until(wait, |c| c.operational(USBSTS) & STS_HALTED == 0)
            .await?;

        for port in 1..=self.ports {
            self.set_port(port, PORT_POWER);
        }
        // The time a port gets to notice what is plugged in, and that to
        // settle (USB 2.0, 7.1.7.3).
        wait.sleep(200 * MS).await;
        self.process();
        self.pending.clear();
        for port in 1..=self.ports {
            self.set_port(port, self.port(port) & PORT_CHANGES);
            if self.port(port) & PORT_CONNECTED != 0 {
                self.pending.push_back(Event::PortChanged(port));
            }
        }
        Ok(())
    }

    /// Wait for something that raises no interrupt.
    async fn until(&mut self, wait: &impl Wait, done: impl Fn(&Self) -> bool + Send) -> Result<(), String> {
        for _ in 0..COMMAND_TIMEOUT / MS {
            if done(self) {
                return Ok(());
            }
            wait.sleep(MS).await;
        }
        self.broken = true;
        Err("the USB controller does not start".to_string())
    }

    /// Read an operational register until `done`, but not forever.
    fn spin(&self, offset: usize, done: impl Fn(u32) -> bool) -> bool {
        (0..1_000_000).any(|_| done(self.operational(offset)))
    }

    fn operational(&self, offset: usize) -> u32 {
        self.registers.read32(self.operational + offset)
    }

    fn set_operational(&self, offset: usize, value: u32) {
        self.registers.write32(self.operational + offset, value);
    }

    fn set_operational64(&self, offset: usize, value: u64) {
        self.set_operational(offset, value as u32);
        self.set_operational(offset + 4, (value >> 32) as u32);
    }

    fn set_runtime(&self, offset: usize, value: u32) {
        self.registers.write32(self.runtime + offset, value);
    }

    fn set_runtime64(&self, offset: usize, value: u64) {
        self.set_runtime(offset, value as u32);
        self.set_runtime(offset + 4, (value >> 32) as u32);
    }

    fn port(&self, port: u8) -> u32 {
        self.operational(PORTSC + (port as usize - 1) * PORT_STRIDE)
    }

    /// Write the bits `set` of a port's register, and leave the rest.
    fn set_port(&self, port: u8, set: u32) {
        let keep = self.port(port) & PORT_KEEP;
        self.set_operational(PORTSC + (port as usize - 1) * PORT_STRIDE, keep | set);
    }

    fn ring_doorbell(&self, slot: u8, dci: usize) {
        self.registers
            .write32(self.doorbells + slot as usize * 4, dci as u32);
    }

    /// Take in what the controller reported.
    fn process(&mut self) {
        let status = self.operational(USBSTS);
        if status == !0 || status & STS_SYSTEM_ERROR != 0 {
            self.broken = true;
            return;
        }
        // Before looking, so that what comes after raises it again.
        self.set_operational(USBSTS, STS_EVENT);
        self.set_runtime(IMAN, IMAN_PENDING | IMAN_ENABLE);
        while let Some(event) = self.events.pop() {
            let (code, slot) = (event[2] >> 24, (event[3] >> SLOT_SHIFT) as u8);
            match kind(&event) {
                COMMAND_EVENT => self.command_done = Some((code, slot)),
                TRANSFER_EVENT => {
                    let dci = event[3] >> ENDPOINT_SHIFT & 0x1f;
                    let trb = u64::from(event[1]) << 32 | u64::from(event[0]);
                    self.transferred(slot, dci as usize, trb, code, event[2] & 0xff_ffff);
                }
                PORT_EVENT => {
                    let port = (event[0] >> 24) as u8;
                    if port == 0 || port > self.ports {
                        continue;
                    }
                    let changes = self.port(port) & PORT_CHANGES;
                    self.set_port(port, changes);
                    // The end of a reset is one too.
                    if changes & PORT_PLUGGED == 0 {
                        continue;
                    }
                    let event = Event::PortChanged(port);
                    if !self.pending.contains(&event) {
                        self.pending.push_back(event);
                    }
                }
                _ => {}
            }
        }
        let dequeue = self.events.dequeue() | u64::from(ERDP_BUSY);
        self.set_runtime64(ERDP, dequeue);
    }

    /// A transfer ended, with `left` bytes of it not transferred.
    fn transferred(&mut self, slot: u8, dci: usize, trb: u64, code: u32, left: u32) {
        if dci == CONTROL_DCI {
            let Some((device, data)) = self.requesting else {
                return;
            };
            if device != slot {
                return;
            }
            if trb == data && matches!(code, SUCCESS | SHORT_PACKET) {
                // The status stage's event is still to come.
                self.request_left = left;
            } else {
                let left = self.request_left;
                self.request_done = Some(Finished { code, left });
            }
            return;
        }
        let Some(Some(device)) = self.devices.get(slot as usize) else {
            return;
        };
        let Some(interrupts) = device
            .interrupts
            .iter()
            .find(|i| i.number as usize * 2 + 1 == dci)
        else {
            return;
        };
        let endpoint = interrupts.number;
        let event = if matches!(code, SUCCESS | SHORT_PACKET) {
            let len = u32::from(interrupts.max_packet).saturating_sub(left);
            let mut bytes = alloc::vec![0; len as usize];
            interrupts.endpoint.data.read(&mut bytes);
            Event::Report {
                device: slot,
                endpoint,
                bytes,
            }
        } else {
            Event::Failed {
                device: slot,
                endpoint,
                error: describe(code),
            }
        };
        self.pending.push_back(event);
    }

    /// Take in events until `done` gives something, for `timeout` at most.
    async fn wait_for<T>(
        &mut self,
        wait: &impl Wait,
        timeout: u64,
        mut done: impl FnMut(&mut Self) -> Option<T> + Send,
    ) -> Result<Option<T>, String> {
        let deadline = wait.now().saturating_add(timeout);
        loop {
            self.process();
            if self.broken {
                return Err("the USB controller stopped".to_string());
            }
            if let Some(result) = done(self) {
                return Ok(Some(result));
            }
            let left = deadline.saturating_sub(wait.now());
            if left == 0 {
                return Ok(None);
            }
            wait.interrupt(left).await;
        }
    }

    /// Have the controller run a command, and return its slot.
    async fn command(&mut self, wait: &impl Wait, trb: Trb) -> Result<u8, String> {
        self.command_done = None;
        self.commands.push(trb);
        self.ring_doorbell(0, 0);
        match self
            .wait_for(wait, COMMAND_TIMEOUT, |c| c.command_done.take())
            .await?
        {
            Some((SUCCESS, slot)) => Ok(slot),
            Some((code, _)) => Err(describe(code)),
            None => {
                self.broken = true;
                Err("the USB controller stopped".to_string())
            }
        }
    }

    /// How many ports the controller has: its root hub's.
    pub fn ports(&self) -> u8 {
        self.ports
    }

    fn check_port(&self, port: u8) -> Result<(), String> {
        if port == 0 || port > self.ports {
            return Err(format!("the USB controller has ports 1 to {}", self.ports));
        }
        Ok(())
    }

    /// Whether something is plugged into a root port.
    pub fn connected(&self, port: u8) -> Result<bool, String> {
        self.check_port(port)?;
        Ok(self.port(port) & PORT_CONNECTED != 0)
    }

    /// Reset what is plugged into a root port, so that it can be attached,
    /// and find how fast it talks.
    pub async fn reset_port(&mut self, wait: &impl Wait, port: u8) -> Result<Speed, String> {
        self.check_port(port)?;
        self.set_port(port, PORT_RESET);
        for _ in 0..RESET_TIMEOUT / (10 * MS) {
            // This is also the time the device gets to recover.
            wait.sleep(10 * MS).await;
            let status = self.port(port);
            if status & PORT_CONNECTED == 0 {
                return Err("nothing is plugged in".to_string());
            }
            if status & PORT_RESET == 0 && status & PORT_ENABLED != 0 {
                wait.sleep(10 * MS).await;
                return Speed::from_port(status).ok_or_else(|| "it has an unknown speed".to_string());
            }
        }
        Err("it does not answer a reset".to_string())
    }

    fn device(&mut self, number: u8) -> Result<&mut Device, String> {
        self.devices
            .get_mut(number as usize)
            .and_then(|d| d.as_deref_mut())
            .ok_or_else(|| format!("there is no USB device {number}"))
    }

    /// Give the device that was just reset an address, and return its
    /// number. It is on a hub's port, or on root port `port`.
    pub async fn attach(
        &mut self,
        wait: &impl Wait,
        parent: Option<Parent>,
        port: u8,
        speed: Speed,
    ) -> Result<u8, String> {
        let (route, depth, root_port, translator) = match parent {
            None => {
                self.check_port(port)?;
                (0, 0, port, None)
            }
            Some(at) => {
                let hub = self.device(at.device)?;
                if hub.depth == 5 || at.port == 0 {
                    return Err("USB allows no more hubs in a row than 5".to_string());
                }
                let slow = matches!(speed, Speed::Low | Speed::Full);
                let translator = match hub.speed {
                    Speed::High if slow => Some(at),
                    _ => hub.translator,
                };
                let route = hub.route | u32::from(at.port.min(15)) << (4 * hub.depth);
                (route, hub.depth + 1, hub.root_port, translator)
            }
        };
        let device = Device {
            speed,
            route,
            depth,
            root_port,
            translator,
            output: Page::new(self.dma).ok_or_else(no_memory)?,
            input: Page::new(self.dma).ok_or_else(no_memory)?,
            control: Endpoint::new(self.dma)?,
            interrupts: Vec::new(),
        };
        let slot = self.command(wait, [0, 0, 0, control(ENABLE_SLOT, 0)]).await?;
        if slot == 0 || slot as usize >= self.devices.len() {
            return Err("the USB controller has no room for another device".to_string());
        }
        self.contexts.write64(slot as usize * 8, device.output.phys());
        self.devices[slot as usize] = Some(Box::new(device));
        match self.address(wait, slot).await {
            Ok(()) => Ok(slot),
            Err(e) => {
                self.detach(wait, slot).await?;
                Err(e)
            }
        }
    }

    /// Set up slot `slot`'s control endpoint, and give the device its
    /// address (4.3.3, 4.3.4).
    async fn address(&mut self, wait: &impl Wait, slot: u8) -> Result<(), String> {
        let context_size = self.context_size;
        let device = self.device(slot)?;
        let max_packet = match device.speed {
            Speed::Low => 8,
            // It may be less: the device says.
            Speed::Full | Speed::High => 64,
            Speed::Super => 512,
        };
        write_slot_context(device, context_size, None);
        write_control_context(device, context_size, max_packet);
        self.context_command(wait, slot, ADDRESS_DEVICE, 0b11).await?;
        wait.sleep(2 * MS).await;

        if self.device(slot)?.speed != Speed::Full {
            return Ok(());
        }
        // The first 8 bytes of its descriptor come in one packet however
        // small its packets are, and the last of them says how small.
        let request = Request {
            kind: 0,
            request: GET_DESCRIPTOR,
            value: DEVICE_DESCRIPTOR << 8,
            index: 0,
        };
        let start = self.request_in(wait, slot, request, 8).await?;
        let max_packet = match start.get(7) {
            Some(size @ (8 | 16 | 32 | 64)) => u32::from(*size),
            _ => return Err("its descriptor is damaged".to_string()),
        };
        if max_packet != 64 {
            write_control_context(self.device(slot)?, context_size, max_packet);
            self.context_command(wait, slot, EVALUATE_CONTEXT, 0b10).await?;
        }
        Ok(())
    }

    /// Run a command that takes the device's input context, of which it is
    /// to look at the parts `add`: a bit for each context (6.2.5.1).
    async fn context_command(
        &mut self,
        wait: &impl Wait,
        slot: u8,
        command: u32,
        add: u32,
    ) -> Result<(), String> {
        let input = &mut self.device(slot)?.input;
        input.write32(0, 0);
        input.write32(4, add);
        let at = input.phys();
        let last = control(command, u32::from(slot) << SLOT_SHIFT);
        self.command(wait, [at as u32, (at >> 32) as u32, 0, last])
            .await?;
        Ok(())
    }

    /// Forget a device: it was pulled out, or the driver is done with it.
    /// Those behind it, if it is a hub, must be detached first.
    pub async fn detach(&mut self, wait: &impl Wait, number: u8) -> Result<(), String> {
        self.device(number)?;
        let last = control(DISABLE_SLOT, u32::from(number) << SLOT_SHIFT);
        self.command(wait, [0, 0, 0, last]).await?;
        self.contexts.write64(number as usize * 8, 0);
        self.devices[number as usize] = None;
        self.pending.retain(
            |event| !matches!(event, Event::Report { device, .. } | Event::Failed { device, .. } if *device == number),
        );
        Ok(())
    }

    /// Send a request that asks for `len` bytes, and return what came,
    /// which can be less.
    pub async fn request_in(
        &mut self,
        wait: &impl Wait,
        number: u8,
        request: Request,
        len: u16,
    ) -> Result<Vec<u8>, String> {
        check_len(len as usize)?;
        // With no data, a device does not look at the direction.
        check_request(request)?;
        let left = self.request(wait, number, request, len, true).await?;
        let mut bytes = alloc::vec![0; (len as usize).saturating_sub(left as usize)];
        self.device(number)?.control.data.read(&mut bytes);
        Ok(bytes)
    }

    /// Send a request with `data`, which can be empty.
    pub async fn request_out(
        &mut self,
        wait: &impl Wait,
        number: u8,
        request: Request,
        data: &[u8],
    ) -> Result<(), String> {
        check_len(data.len())?;
        check_request(request)?;
        self.device(number)?.control.data.write(data);
        self.request(wait, number, request, data.len() as u16, false)
            .await?;
        Ok(())
    }

    /// Run a control request (4.11.2.2), and return how many bytes of its
    /// data were left out.
    async fn request(
        &mut self,
        wait: &impl Wait,
        number: u8,
        request: Request,
        len: u16,
        inward: bool,
    ) -> Result<u32, String> {
        let endpoint = &mut self.device(number)?.control;
        let direction = if inward { DIRECTION_IN } else { 0 };
        let kind = request.kind & 0x7f | u8::from(inward) << 7;
        let stages = match (len, inward) {
            (0, _) => 0,
            (_, false) => 2 << 16,
            (_, true) => 3 << 16,
        };
        endpoint.ring.push([
            u32::from(kind) | u32::from(request.request) << 8 | u32::from(request.value) << 16,
            u32::from(request.index) | u32::from(len) << 16,
            8,
            control(SETUP_STAGE, IMMEDIATE) | stages,
        ]);
        let mut data = 0;
        if len > 0 {
            let at = endpoint.data.phys();
            data = endpoint.ring.push([
                at as u32,
                (at >> 32) as u32,
                u32::from(len),
                control(DATA_STAGE, ON_SHORT) | direction,
            ]);
        }
        // The status stage goes the other way.
        let status = if len > 0 && inward { 0 } else { DIRECTION_IN };
        endpoint
            .ring
            .push([0, 0, 0, control(STATUS_STAGE, ON_COMPLETION) | status]);
        self.requesting = Some((number, data));
        self.request_left = 0;
        self.request_done = None;
        self.ring_doorbell(number, CONTROL_DCI);
        let finished = self
            .wait_for(wait, REQUEST_TIMEOUT, |c| c.request_done.take())
            .await?;
        self.requesting = None;
        match finished {
            Some(Finished { code: SUCCESS, left }) => Ok(left),
            Some(Finished { code, .. }) => {
                self.restart_control(wait, number, RESET_ENDPOINT).await?;
                Err(describe(code))
            }
            None => {
                self.restart_control(wait, number, STOP_ENDPOINT).await?;
                Err("the device does not answer".to_string())
            }
        }
    }

    /// Make a control endpoint work again after a request that failed: end
    /// what it does with `command`, and have it go on with the next request
    /// (4.6.8, 4.6.10).
    async fn restart_control(&mut self, wait: &impl Wait, number: u8, command: u32) -> Result<(), String> {
        let endpoint = u32::from(number) << SLOT_SHIFT | (CONTROL_DCI as u32) << ENDPOINT_SHIFT;
        // This fails if the endpoint is not in the state that needs it.
        let _ = self.command(wait, [0, 0, 0, control(command, endpoint)]).await;
        let next = self.device(number)?.control.ring.dequeue();
        let last = control(SET_DEQUEUE, endpoint);
        self.command(wait, [next as u32, (next >> 32) as u32, 0, last])
            .await?;
        Ok(())
    }

    /// Choose the device's configuration `value` (from its descriptor), say
    /// what the controller has to know if it is a hub, and start reading
    /// `endpoints`, whose reports come as events. Once per device.
    pub async fn configure(
        &mut self,
        wait: &impl Wait,
        number: u8,
        value: u8,
        endpoints: &[InterruptEndpoint],
        hub: Option<Hub>,
    ) -> Result<(), String> {
        let (dma, context_size) = (self.dma, self.context_size);
        let device = self.device(number)?;
        if !device.interrupts.is_empty() {
            return Err("the device has a configuration already".to_string());
        }
        // The slot's context, and each endpoint's.
        let mut add = 0b1_u32;
        let mut interrupts = Vec::new();
        for e in endpoints {
            let max_packet = e.max_packet & 0x7ff;
            let dci = e.number as u32 * 2 + 1;
            if !(1..=15).contains(&e.number) || max_packet == 0 || max_packet > 1024 || add & 1 << dci != 0 {
                return Err("a bad endpoint".to_string());
            }
            add |= 1 << dci;
            interrupts.push(Interrupts {
                number: e.number,
                max_packet,
                endpoint: Endpoint::new(dma)?,
            });
        }
        device.input.clear();
        // The last context there is.
        let entries = add.ilog2().max(1);
        for (e, i) in endpoints.iter().zip(&interrupts) {
            let at = context_size * (e.number as usize * 2 + 2);
            let max_packet = u32::from(i.max_packet);
            device.input.write32(at, interval(device.speed, e.interval) << 16);
            // Up to 3 errors in a row before it gives up.
            device
                .input
                .write32(at + 4, 3 << 1 | INTERRUPT_IN << 3 | max_packet << 16);
            device.input.write64(at + 8, i.endpoint.ring.dequeue());
            device.input.write32(at + 16, max_packet | max_packet << 16);
        }
        write_slot_context(device, context_size, hub);
        device.input.write32(
            context_size,
            device.input.read32(context_size) & !(0x1f << 27) | entries << 27,
        );
        // The device keeps them even if the command fails: the controller
        // may have their addresses.
        device.interrupts = interrupts;
        self.context_command(wait, number, CONFIGURE_ENDPOINT, add)
            .await?;

        let request = Request {
            kind: 0,
            request: SET_CONFIGURATION,
            value: u16::from(value),
            index: 0,
        };
        self.request(wait, number, request, 0, false).await?;
        for e in endpoints {
            self.read_report(number, e.number)?;
        }
        Ok(())
    }

    /// Ask for an endpoint's next report.
    fn read_report(&mut self, number: u8, endpoint: u8) -> Result<(), String> {
        let device = self.device(number)?;
        if let Some(i) = device.interrupts.iter_mut().find(|i| i.number == endpoint) {
            let at = i.endpoint.data.phys();
            i.endpoint.ring.push([
                at as u32,
                (at >> 32) as u32,
                u32::from(i.max_packet),
                control(NORMAL, ON_SHORT | ON_COMPLETION),
            ]);
            self.ring_doorbell(number, endpoint as usize * 2 + 1);
        }
        Ok(())
    }

    /// Wait for the next event, for `timeout_ns` at most.
    pub async fn next_event(&mut self, wait: &impl Wait, timeout_ns: u64) -> Result<Option<Event>, String> {
        let event = self.wait_for(wait, timeout_ns, |c| c.pending.pop_front()).await?;
        if let Some(Event::Report { device, endpoint, .. }) = &event {
            self.read_report(*device, *endpoint)?;
        }
        Ok(event)
    }
}

impl Drop for Controller {
    fn drop(&mut self) {
        // Reset it, which ends all it does with memory, before the memory
        // goes back. There is no waiting here but in a loop: a reset takes
        // microseconds, or a few milliseconds.
        self.set_operational(USBCMD, 0);
        let halted = self.spin(USBSTS, |status| status & STS_HALTED != 0);
        self.set_operational(USBCMD, CMD_RESET);
        let reset = self.spin(USBCMD, |command| command & CMD_RESET == 0);
        if halted && reset {
            return;
        }
        let devices = self.devices.iter_mut().flatten().flat_map(|d| d.pages());
        [
            self.commands.page(),
            self.events.page(),
            &mut self.segments,
            &mut self.contexts,
        ]
        .into_iter()
        .chain(&mut self.scratch)
        .chain(devices)
        .for_each(Page::leak);
    }
}

/// Fail for the requests that change what the controller has to know.
fn check_request(request: Request) -> Result<(), String> {
    if request.kind & 0x7f == 0 && matches!(request.request, SET_ADDRESS | SET_CONFIGURATION) {
        return Err("the kernel sends this request itself".to_string());
    }
    Ok(())
}

fn check_len(len: usize) -> Result<(), String> {
    if len > PAGE_SIZE {
        return Err(format!("a request has at most {PAGE_SIZE} bytes of data"));
    }
    Ok(())
}

/// The slot context (6.2.2), in the input context: where the device is.
fn write_slot_context(device: &mut Device, context_size: usize, hub: Option<Hub>) {
    let at = context_size;
    let is_hub = u32::from(hub.is_some()) << 26;
    // One endpoint: the control endpoint.
    let route = device.route | (device.speed as u32) << 20 | is_hub | 1 << 27;
    let ports = hub.map_or(0, |h| u32::from(h.ports) << 24);
    let translator = device
        .translator
        .map_or(0, |t| u32::from(t.device) | u32::from(t.port) << 8);
    let think_time = hub.map_or(0, |h| u32::from(h.think_time & 0b11) << 16);
    device.input.write32(at, route);
    device
        .input
        .write32(at + 4, u32::from(device.root_port) << 16 | ports);
    device.input.write32(at + 8, translator | think_time);
    device.input.write32(at + 12, 0);
}

/// The control endpoint's context (6.2.3), in the input context.
fn write_control_context(device: &mut Device, context_size: usize, max_packet: u32) {
    let at = context_size * 2;
    device.input.write32(at, 0);
    device
        .input
        .write32(at + 4, 3 << 1 | CONTROL << 3 | max_packet << 16);
    device.input.write64(at + 8, device.control.ring.dequeue());
    device.input.write32(at + 16, 8);
}

/// How often to ask an interrupt endpoint, as the controller wants it: a
/// power of two of 125 us (6.2.3.6).
fn interval(speed: Speed, interval: u8) -> u32 {
    match speed {
        // In milliseconds.
        Speed::Low | Speed::Full => (u32::from(interval.max(1)).ilog2() + 3).min(10),
        // A power of two already, from 1.
        Speed::High | Speed::Super => u32::from(interval.clamp(1, 16)) - 1,
    }
}
