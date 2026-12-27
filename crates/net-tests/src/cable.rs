//! The cable between the stack and Linux, and the DHCP server on it.

use crate::tap::Tap;
use crate::{LINUX, STACK};
use std::cmp::Reverse;
use std::collections::BinaryHeap;
use std::time::{Duration, Instant};

/// What happens to frames, each way: how many of a thousand it happens to.
#[derive(Clone, Copy, Default)]
pub struct Faults {
    pub lost: usize,
    pub repeated: usize,
    /// They come up to 3 ms later, so after others that were sent later.
    pub late: usize,
    /// On the way to the stack, some of their bytes change, or their end is
    /// gone, with checksums that are right: as someone would make them who
    /// means harm.
    pub forged: usize,
    /// No ICMP gets to the stack, as if a firewall dropped it.
    pub silent: bool,
    /// How long each takes at least, as over a long way.
    pub delay: Duration,
}

/// Frames on their way: when each arrives, and its number, which keeps those
/// that arrive at once in order.
#[derive(Default)]
struct Way {
    frames: BinaryHeap<Reverse<(Instant, u64, Vec<u8>)>>,
    count: u64,
}

impl Way {
    fn put(&mut self, frame: Vec<u8>, faults: Faults, rng: &mut Rng) {
        if rng.happens(faults.lost) {
            return;
        }
        let copies = 1 + usize::from(rng.happens(faults.repeated));
        for _ in 0..copies {
            let delay = if rng.happens(faults.late) {
                rng.below(3000)
            } else {
                0
            };
            let at = Instant::now() + faults.delay + Duration::from_micros(delay as u64);
            self.count += 1;
            self.frames.push(Reverse((at, self.count, frame.clone())));
        }
    }

    /// The next frame, if it has arrived.
    fn next(&mut self) -> Option<Vec<u8>> {
        let Reverse((at, ..)) = self.frames.peek()?;
        if *at > Instant::now() {
            return None;
        }
        self.frames.pop().map(|Reverse((_, _, frame))| frame)
    }
}

pub struct Cable {
    pub tap: Tap,
    pub faults: Faults,
    rng: Rng,
    to_linux: Way,
    to_stack: Way,
    /// How many frames the stack was given.
    pub given: u64,
}

impl Cable {
    pub fn new(tap: Tap, seed: u64) -> Cable {
        Cable {
            tap,
            faults: Faults::default(),
            rng: Rng(seed),
            to_linux: Way::default(),
            to_stack: Way::default(),
            given: 0,
        }
    }

    /// Move on what has arrived, at either end.
    pub fn carry(&mut self) {
        while let Some(frame) = self.tap.receive() {
            self.put_to_stack(frame);
        }
        while let Some(frame) = self.to_linux.next() {
            self.tap.send(&frame);
        }
    }

    fn put_to_stack(&mut self, mut frame: Vec<u8>) {
        const ICMP: u8 = 1;
        if self.faults.silent && frame.len() > 23 && frame[12..14] == [8, 0] && frame[23] == ICMP {
            return;
        }
        if self.rng.happens(self.faults.forged) {
            forge(&mut frame, &mut self.rng);
        }
        self.to_stack.put(frame, self.faults, &mut self.rng);
    }

    /// A frame from the stack.
    pub fn send(&mut self, frame: Vec<u8>) {
        if self.rng.happens(self.faults.forged) && frame.len() >= 42 && frame[12..14] == [8, 0] {
            let news = too_large(&frame, &mut self.rng);
            self.put_to_stack(news);
        }
        match dhcp_answer(&frame) {
            Some(answer) => self.put_to_stack(answer),
            None => self.to_linux.put(frame, self.faults, &mut self.rng),
        }
        self.carry();
    }

    /// Whether there is a frame for the stack.
    pub fn has_arrived(&self) -> bool {
        let first = self.to_stack.frames.peek();
        first.is_some_and(|Reverse((at, ..))| *at <= Instant::now())
    }

    /// The frames for the stack: as many as the driver's queue holds.
    pub fn receive(&mut self) -> Vec<Vec<u8>> {
        self.carry();
        let frames: Vec<_> = std::iter::from_fn(|| self.to_stack.next()).take(16).collect();
        self.given += frames.len() as u64;
        frames
    }
}

/// What a router would say of `frame` if it were too large, with some size
/// that it may be.
fn too_large(frame: &[u8], rng: &mut Rng) -> Vec<u8> {
    let [high, low] = [0u16, 1, 68, 552, 1000, 1499, 1500, 65535][rng.below(8)].to_be_bytes();
    let mut news = vec![3, 4, 0, 0, 0, 0, high, low];
    news.extend(&frame[14..42]);
    let sum = checksum(&[&news]);
    news[2..4].copy_from_slice(&sum);
    let mut header = vec![0x45, 0, 0, 56, 0, 0, 0, 0, 64, 1, 0, 0];
    header.extend(LINUX);
    header.extend(&frame[26..30]);
    let sum = checksum(&[&header]);
    header[10..12].copy_from_slice(&sum);
    let mut out = frame[6..12].to_vec();
    out.extend([2, 0, 0, 0, 0, 1, 8, 0]);
    out.extend(header);
    out.extend(news);
    out
}

/// What a DHCP server answers to `frame`, if that asks one.
fn dhcp_answer(frame: &[u8]) -> Option<Vec<u8>> {
    // An IPv4 header without options, a UDP header to port 67, and a message
    // whose first option is its type.
    if frame.len() < 285 || frame[12..14] != [8, 0] || frame[23] != 17 || frame[36..38] != [0, 67] {
        return None;
    }
    let kind = match frame[42 + 240..42 + 243] {
        [53, 1, 1] => 2,
        [53, 1, 3] => 5,
        _ => return None,
    };
    let mut message = vec![2, 1, 6, 0];
    // The request's number, its flags, and the client's address.
    message.extend(&frame[42 + 4..42 + 16]);
    message.extend(STACK);
    message.extend([0; 8]);
    message.extend(&frame[42 + 28..42 + 44]);
    message.extend([0; 192]);
    message.extend([99, 130, 83, 99, 53, 1, kind, 51, 4, 0, 1, 0, 0]);
    message.extend([1, 4, 255, 255, 255, 0]);
    for option in [54, 3, 6] {
        message.extend([option, 4]);
        message.extend(LINUX);
    }
    message.push(255);
    let size = |more: usize| ((message.len() + more) as u16).to_be_bytes();
    let mut header = vec![0x45, 0];
    header.extend(size(28));
    header.extend([0, 0, 0, 0, 64, 17, 0, 0]);
    header.extend(LINUX);
    header.extend([255; 4]);
    let sum = checksum(&[&header]);
    header[10..12].copy_from_slice(&sum);
    let mut answer = frame[6..12].to_vec();
    answer.extend([2, 0, 0, 0, 0, 1, 8, 0]);
    answer.extend(header);
    answer.extend([0, 67, 0, 68]);
    answer.extend(size(8));
    answer.extend([0, 0]);
    answer.extend(message);
    Some(answer)
}

/// The internet's checksum of `parts`, each but the last of an even size.
fn checksum(parts: &[&[u8]]) -> [u8; 2] {
    let pairs = parts.iter().flat_map(|part| part.chunks(2));
    let mut sum: u32 = pairs
        .map(|pair| u32::from(u16::from_be_bytes([pair[0], pair.get(1).copied().unwrap_or(0)])))
        .sum();
    while sum > 0xffff {
        sum = (sum & 0xffff) + (sum >> 16);
    }
    (!(sum as u16)).to_be_bytes()
}

/// Change some bytes of `frame` after its addresses, most of them in the
/// headers, or cut off its end, and make its checksums right again.
fn forge(frame: &mut Vec<u8>, rng: &mut Rng) {
    if rng.below(8) == 0 {
        frame.truncate(rng.below(frame.len() + 1));
    }
    if frame.len() < 34 {
        return;
    }
    for _ in 0..1 + rng.below(3) {
        let at = 12 + rng.below(frame.len().min(80) - 12);
        frame[at] = [0, 1, 0x7f, 0x80, 0xff, rng.below(256) as u8][rng.below(6)];
    }
    if rng.below(2) == 0 {
        // A length that is right again leads further in.
        let size = (frame.len() - 14) as u16;
        frame[16..18].copy_from_slice(&size.to_be_bytes());
        frame[14] = 0x45;
    }
    let (head, data) = frame.split_at_mut(34);
    head[24..26].fill(0);
    let sum = checksum(&[&head[14..]]);
    head[24..26].copy_from_slice(&sum);
    let at = match head[23] {
        1 => 2,
        6 => 16,
        17 => 6,
        _ => return,
    };
    if data.len() < at + 2 {
        return;
    }
    data[at..at + 2].fill(0);
    let size = (data.len() as u16).to_be_bytes();
    let sum = match head[23] {
        1 => checksum(&[data]),
        protocol => checksum(&[&head[26..34], &[0, protocol], &size, data]),
    };
    data[at..at + 2].copy_from_slice(&sum);
}

/// Xorshift: numbers that look random, the same every time.
struct Rng(u64);

impl Rng {
    fn below(&mut self, end: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 % end as u64) as usize
    }

    /// Whether something happens that does `often` in a thousand times.
    fn happens(&mut self, often: usize) -> bool {
        self.below(1000) < often
    }
}
