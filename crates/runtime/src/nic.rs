//! Network cards for driver components: `squire:nic` (`wit/nic.wit`). The
//! platform drives the card ([`NetworkCard`]), and shares it with the
//! driver. This only finds the driver's card, and waits as the scheduler
//! does.

use crate::Guest;
use crate::capabilities::named_imports::squire::nic::card;
use crate::devices::{Device, Kind, Slot, Waiting};
use alloc::string::String;
use alloc::vec::Vec;
use wasmtime::component::{Accessor, HasSelf};
use wasmtime::{Result, bail};

/// The most frames one `receive` returns.
const MAX_FRAMES: usize = 16;

/// A network card that the platform drives.
pub trait NetworkCard: Sync {
    fn mac(&self) -> [u8; 6];

    /// The link's speed in words, if there is a link.
    fn link(&self) -> Option<String>;

    /// Send a frame. Whether the card took it: it has no room, or no link,
    /// if not. An error if the frame is wrong.
    fn send(&self, frame: &[u8]) -> Result<bool, String>;

    /// Whether there is a frame to receive.
    fn has_frames(&self) -> bool;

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

    fn link(&mut self, slot: Slot) -> Result<Option<String>> {
        Ok(self.network_card(slot)?.1.link())
    }

    fn send(&mut self, slot: Slot, frame: Vec<u8>) -> Result<Result<bool, String>> {
        Ok(self.network_card(slot)?.1.send(&frame))
    }

    fn receive(&mut self, slot: Slot) -> Result<Vec<Vec<u8>>> {
        let (_, card) = self.network_card(slot)?;
        Ok(core::iter::from_fn(|| card.receive()).take(MAX_FRAMES).collect())
    }
}

impl<T> card::HostWithStore<T> for HasSelf<Guest> {
    /// The driver runs meanwhile, so this holds none of its state while it
    /// waits.
    async fn arrival(accessor: &Accessor<T, Self>, slot: Slot, timeout_ns: u64) -> Result<()> {
        let (device, card, scheduler, waiting) = accessor.with(|mut access| -> Result<_> {
            let guest = access.get();
            let (device, card) = guest.network_card(slot)?;
            let waiting = guest.devices[slot.0 as usize].waiting.clone();
            Ok((device, card, guest.scheduler.clone(), waiting))
        })?;
        let _waiting = Waiting::start(device, waiting)?;
        let deadline = scheduler.now_ns().saturating_add(timeout_ns);
        loop {
            // Before looking, so that a frame that comes after raises it.
            card.acknowledge();
            if card.has_frames() || scheduler.now_ns() >= deadline {
                return Ok(());
            }
            device.interrupted_by(&scheduler, deadline).await;
        }
    }
}
