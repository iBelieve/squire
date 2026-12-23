//! What the controller reads and writes: pages of DMA memory, and rings of
//! TRBs (transfer request blocks) in them.

use squire_virtio::{Dma, PAGE_SIZE, Region};

/// A page of memory the controller reaches too, freed when dropped.
pub struct Page {
    /// Always there until it is dropped.
    region: Option<Region>,
    dma: &'static dyn Dma,
}

impl Page {
    pub fn new(dma: &'static dyn Dma) -> Option<Page> {
        let region = Some(dma.alloc(1)?);
        Some(Page { region, dma })
    }

    fn region(&self) -> &Region {
        self.region.as_ref().expect("there until dropped")
    }

    /// Its address for the controller.
    pub fn phys(&self) -> u64 {
        self.region().phys
    }

    /// Keep its memory forever: the controller may still use it.
    pub fn leak(&mut self) {
        self.region = None;
    }

    fn word(&self, offset: usize) -> *mut u32 {
        assert!(offset.is_multiple_of(4) && offset < PAGE_SIZE);
        // SAFETY: in the page, as just checked.
        unsafe { self.region().virt.as_ptr().add(offset).cast() }
    }

    pub fn read32(&self, offset: usize) -> u32 {
        // SAFETY: an aligned word of the page. The controller may write it
        // at any time, hence volatile.
        unsafe { self.word(offset).read_volatile() }
    }

    pub fn write32(&mut self, offset: usize, value: u32) {
        // SAFETY: as in `read32`.
        unsafe { self.word(offset).write_volatile(value) }
    }

    pub fn write64(&mut self, offset: usize, value: u64) {
        self.write32(offset, value as u32);
        self.write32(offset + 4, (value >> 32) as u32);
    }

    /// Copy out the bytes at its start.
    pub fn read(&self, bytes: &mut [u8]) {
        for (i, chunk) in bytes.chunks_mut(4).enumerate() {
            chunk.copy_from_slice(&self.read32(i * 4).to_le_bytes()[..chunk.len()]);
        }
    }

    /// Copy `bytes` to its start, zeros after them up to a whole word.
    pub fn write(&mut self, bytes: &[u8]) {
        for (i, chunk) in bytes.chunks(4).enumerate() {
            let mut word = [0; 4];
            word[..chunk.len()].copy_from_slice(chunk);
            self.write32(i * 4, u32::from_le_bytes(word));
        }
    }

    pub fn clear(&mut self) {
        for offset in (0..PAGE_SIZE).step_by(4) {
            self.write32(offset, 0);
        }
    }
}

impl Drop for Page {
    fn drop(&mut self) {
        if let Some(region) = self.region.take() {
            // SAFETY: from this allocator, and unused: the kernel's code
            // drops a page only once the controller is done with it.
            unsafe { self.dma.free(region) };
        }
    }
}

/// The words of a TRB. The lowest bit of the last is the cycle bit, which
/// says whether the TRB is new.
pub type Trb = [u32; 4];

pub const TRB_SIZE: usize = 16;
/// TRBs in a ring's one page.
pub const TRBS: usize = PAGE_SIZE / TRB_SIZE;
const CYCLE: u32 = 1;
const TYPE_SHIFT: u32 = 10;
const LINK: u32 = 6 << TYPE_SHIFT;
/// On a link TRB: the cycle bit's meaning flips past it.
const TOGGLE_CYCLE: u32 = 1 << 1;

/// The last word of a TRB of type `kind`, with `flags`.
pub const fn control(kind: u32, flags: u32) -> u32 {
    kind << TYPE_SHIFT | flags
}

/// The type of a TRB.
pub const fn kind(trb: &Trb) -> u32 {
    trb[3] >> TYPE_SHIFT & 0x3f
}

/// A ring that the kernel puts TRBs in and the controller takes them from.
/// It has far more room than there are TRBs in flight.
pub struct Ring {
    page: Page,
    next: usize,
    cycle: u32,
}

impl Ring {
    pub fn new(dma: &'static dyn Dma) -> Option<Ring> {
        let page = Page::new(dma)?;
        Some(Ring {
            page,
            next: 0,
            cycle: CYCLE,
        })
    }

    pub fn page(&mut self) -> &mut Page {
        &mut self.page
    }

    /// Where the controller goes on, with the cycle bit it expects there.
    pub fn dequeue(&self) -> u64 {
        (self.page.phys() + (self.next * TRB_SIZE) as u64) | u64::from(self.cycle)
    }

    /// Add `trb`, and return its address, which events name it by.
    pub fn push(&mut self, trb: Trb) -> u64 {
        if self.next == TRBS - 1 {
            let start = self.page.phys();
            let link = [start as u32, (start >> 32) as u32, 0, LINK | TOGGLE_CYCLE];
            self.put(link);
            self.next = 0;
            self.cycle ^= CYCLE;
        }
        let address = self.page.phys() + (self.next * TRB_SIZE) as u64;
        self.put(trb);
        self.next += 1;
        address
    }

    /// Write `trb` at the next place, its cycle bit last: that is what
    /// hands it to the controller.
    fn put(&mut self, trb: Trb) {
        let at = self.next * TRB_SIZE;
        for (i, word) in trb[..3].iter().enumerate() {
            self.page.write32(at + i * 4, *word);
        }
        core::sync::atomic::fence(core::sync::atomic::Ordering::Release);
        self.page.write32(at + 12, trb[3] & !CYCLE | self.cycle);
    }
}

/// The ring that the controller puts events in.
pub struct EventRing {
    page: Page,
    next: usize,
    cycle: u32,
}

impl EventRing {
    pub fn new(dma: &'static dyn Dma) -> Option<EventRing> {
        let page = Page::new(dma)?;
        Some(EventRing {
            page,
            next: 0,
            cycle: CYCLE,
        })
    }

    pub fn page(&mut self) -> &mut Page {
        &mut self.page
    }

    /// The address of the next event, for the controller to know how far
    /// the kernel got.
    pub fn dequeue(&self) -> u64 {
        self.page.phys() + (self.next * TRB_SIZE) as u64
    }

    pub fn pop(&mut self) -> Option<Trb> {
        let at = self.next * TRB_SIZE;
        if self.page.read32(at + 12) & CYCLE != self.cycle {
            return None;
        }
        core::sync::atomic::fence(core::sync::atomic::Ordering::Acquire);
        let trb = core::array::from_fn(|i| self.page.read32(at + i * 4));
        self.next += 1;
        if self.next == TRBS {
            self.next = 0;
            self.cycle ^= CYCLE;
        }
        Some(trb)
    }
}
