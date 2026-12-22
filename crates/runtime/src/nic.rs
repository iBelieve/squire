//! Network cards for driver components: `squire:nic` (`wit/nic.wit`). The
//! platform drives the card ([`NetworkCard`]), and shares it with the
//! driver. This only finds the driver's card, and waits as the scheduler
//! does.

use crate::Guest;
use crate::capabilities::named_imports::squire::nic::card;
use crate::devices::{Device, Kind, Slot};
use alloc::string::String;
use alloc::vec::Vec;
use wasmtime::{Result, bail};

/// The most frames one `receive` returns.
const MAX_FRAMES: usize = 16;

/// A network card that the platform drives.
pub trait NetworkCard: Sync {
    fn mac(&self) -> [u8; 6];

    /// The IP address and prefix length it is to have, as written, if whoever
    /// set the machine up chose one.
    fn address(&self) -> Option<&str>;

    /// The link's speed in words, if there is a link.
    fn link(&self) -> Option<String>;

    /// Send a frame, or say why not.
    fn send(&self, frame: &[u8]) -> Result<(), String>;

    /// The oldest frame that arrived and is still there.
    fn receive(&self) -> Option<Vec<u8>>;

    /// Lower the card's interrupt, which the next frame raises again.
    fn acknowledge(&self);
}

impl Guest {
    /// The network card in `slot`.
    fn network_card(&self, slot: Slot) -> Result<(&'static Device, &'static dyn NetworkCard)> {
        let device = self.device(slot)?;
        match device.kind {
            Kind::NetworkCard(card) => Ok((device, card)),
            _ => bail!("{} is not a network card", device.name),
        }
    }
}

impl card::Host for Guest {
    fn mac(&mut self, slot: Slot) -> Result<Vec<u8>> {
        Ok(self.network_card(slot)?.1.mac().into())
    }

    fn address(&mut self, slot: Slot) -> Result<Option<String>> {
        Ok(self.network_card(slot)?.1.address().map(Into::into))
    }

    fn link(&mut self, slot: Slot) -> Result<Option<String>> {
        Ok(self.network_card(slot)?.1.link())
    }

    fn send(&mut self, slot: Slot, frame: Vec<u8>) -> Result<Result<(), String>> {
        Ok(self.network_card(slot)?.1.send(&frame))
    }

    async fn receive(&mut self, slot: Slot, timeout_ns: u64) -> Result<Vec<Vec<u8>>> {
        let (device, card) = self.network_card(slot)?;
        let deadline = self.scheduler.now_ns().saturating_add(timeout_ns);
        loop {
            // Before looking, so that a frame that comes after raises it.
            card.acknowledge();
            let frames: Vec<_> = core::iter::from_fn(|| card.receive()).take(MAX_FRAMES).collect();
            if !frames.is_empty() || self.scheduler.now_ns() >= deadline {
                return Ok(frames);
            }
            device.interrupted_by(&self.scheduler, deadline).await;
        }
    }
}
