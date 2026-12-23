//! USB host controllers for driver components: `squire:usb` (`wit/usb.wit`)
//! on top of [`squire_usb`], which drives the controller and owns its
//! memory. This only finds the driver's controller, and waits as the
//! scheduler does.

use crate::Guest;
use crate::capabilities::named_imports::squire::usb::host;
use crate::capabilities::squire::usb::host as wit;
use crate::devices::{Device, Kind, Slot};
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;
use squire_sched::Handle;
use squire_usb::{Controller, Dma, Event, Hub, InterruptEndpoint, Parent, Registers, Request, Speed};
use wasmtime::{Result, bail};

/// Waits for a controller's interrupt, or for time to pass.
struct Waiter {
    scheduler: Handle,
    device: &'static Device,
}

impl squire_usb::Wait for Waiter {
    async fn interrupt(&self, timeout_ns: u64) {
        let deadline = self.scheduler.now_ns().saturating_add(timeout_ns);
        self.device.interrupted_by(&self.scheduler, deadline).await;
    }

    fn now(&self) -> u64 {
        self.scheduler.now_ns()
    }

    async fn sleep(&self, ns: u64) {
        self.scheduler.sleep(ns).await;
    }
}

impl Guest {
    /// The USB controller in `slot`: its registers and its memory.
    fn usb(&self, slot: Slot) -> Result<(&'static Device, &'static dyn Registers, &'static dyn Dma)> {
        let device = self.device(slot)?;
        match device.kind {
            Kind::Usb { registers, dma } => Ok((device, registers, dma)),
            _ => bail!("{} is not a USB controller", device.name),
        }
    }

    /// The controller in `slot`, if the driver started it, and how to wait
    /// for it.
    fn controller(&mut self, slot: Slot) -> Result<Result<(&mut Controller, Waiter), String>> {
        let (device, ..) = self.usb(slot)?;
        let scheduler = self.scheduler.clone();
        let controller = self.devices[slot.0 as usize].controller.as_mut();
        Ok(controller
            .map(|c| (c, Waiter { scheduler, device }))
            .ok_or_else(|| format!("{} is not started", device.name)))
    }
}

/// The controller and the waiter, or return why there is none to the driver.
macro_rules! controller {
    ($guest:expr, $slot:expr) => {
        match $guest.controller($slot)? {
            Ok(both) => both,
            Err(e) => return Ok(Err(e)),
        }
    };
}

fn request(control: &wit::Control) -> Request {
    Request {
        kind: control.kind,
        request: control.request,
        value: control.value,
        index: control.index,
    }
}

impl host::Host for Guest {
    async fn start(&mut self, slot: Slot) -> Result<Result<u8, String>> {
        let (device, registers, dma) = self.usb(slot)?;
        if self.devices[slot.0 as usize].controller.is_some() {
            return Ok(Err(format!("{} is started already", device.name)));
        }
        let scheduler = self.scheduler.clone();
        let waiter = Waiter { scheduler, device };
        Ok(match Controller::start(registers, dma, &waiter).await {
            Ok(controller) => {
                let ports = controller.ports();
                self.devices[slot.0 as usize].controller = Some(controller);
                Ok(ports)
            }
            Err(e) => Err(e),
        })
    }

    async fn connected(&mut self, slot: Slot, port: u8) -> Result<Result<bool, String>> {
        let (controller, _) = controller!(self, slot);
        Ok(controller.connected(port))
    }

    async fn reset_port(&mut self, slot: Slot, port: u8) -> Result<Result<wit::Speed, String>> {
        let (controller, waiter) = controller!(self, slot);
        let speed = controller.reset_port(&waiter, port).await;
        Ok(speed.map(|speed| match speed {
            Speed::Full => wit::Speed::Full,
            Speed::Low => wit::Speed::Low,
            Speed::High => wit::Speed::High,
            Speed::Super => wit::Speed::Super,
        }))
    }

    async fn attach(
        &mut self,
        slot: Slot,
        hub: Option<u8>,
        port: u8,
        speed: wit::Speed,
    ) -> Result<Result<u8, String>> {
        let (controller, waiter) = controller!(self, slot);
        let speed = match speed {
            wit::Speed::Full => Speed::Full,
            wit::Speed::Low => Speed::Low,
            wit::Speed::High => Speed::High,
            wit::Speed::Super => Speed::Super,
        };
        let parent = hub.map(|device| Parent { device, port });
        Ok(controller.attach(&waiter, parent, port, speed).await)
    }

    async fn detach(&mut self, slot: Slot, device: u8) -> Result<Result<(), String>> {
        let (controller, waiter) = controller!(self, slot);
        Ok(controller.detach(&waiter, device).await)
    }

    async fn request_in(
        &mut self,
        slot: Slot,
        device: u8,
        control: wit::Control,
        len: u16,
    ) -> Result<Result<Vec<u8>, String>> {
        let (controller, waiter) = controller!(self, slot);
        let request = request(&control);
        Ok(controller.request_in(&waiter, device, request, len).await)
    }

    async fn request_out(
        &mut self,
        slot: Slot,
        device: u8,
        control: wit::Control,
        data: Vec<u8>,
    ) -> Result<Result<(), String>> {
        let (controller, waiter) = controller!(self, slot);
        let request = request(&control);
        Ok(controller.request_out(&waiter, device, request, &data).await)
    }

    async fn configure(
        &mut self,
        slot: Slot,
        device: u8,
        value: u8,
        endpoints: Vec<wit::Endpoint>,
        hub: Option<wit::Hub>,
    ) -> Result<Result<(), String>> {
        let (controller, waiter) = controller!(self, slot);
        let endpoints: Vec<_> = endpoints
            .iter()
            .map(|e| InterruptEndpoint {
                number: e.number,
                max_packet: e.max_packet,
                interval: e.interval,
            })
            .collect();
        let hub = hub.map(|h| Hub {
            ports: h.ports,
            think_time: h.think_time,
        });
        Ok(controller
            .configure(&waiter, device, value, &endpoints, hub)
            .await)
    }

    async fn next_event(
        &mut self,
        slot: Slot,
        timeout_ns: u64,
    ) -> Result<Result<Option<wit::Event>, String>> {
        let (controller, waiter) = controller!(self, slot);
        let event = controller.next_event(&waiter, timeout_ns).await;
        Ok(event.map(|event| {
            event.map(|event| match event {
                Event::PortChanged(port) => wit::Event::PortChanged(port),
                Event::Report {
                    device,
                    endpoint,
                    bytes,
                } => wit::Event::Reported(wit::Report {
                    device,
                    endpoint,
                    data: bytes,
                }),
                Event::Failed {
                    device,
                    endpoint,
                    error,
                } => wit::Event::Failed(wit::Failure {
                    device,
                    endpoint,
                    error,
                }),
            })
        }))
    }
}
