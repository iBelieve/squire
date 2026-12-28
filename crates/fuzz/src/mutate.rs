//! Makes new inputs out of old ones.

/// Random numbers that are the same each time for the same seed (xorshift64*).
pub struct Random(u64);

impl Random {
    pub fn new(seed: u64) -> Random {
        // The state must not be 0, and seeds close to each other should differ.
        Random(seed.wrapping_add(1).wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1)
    }

    pub fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }

    /// One below `end`, or 0.
    pub fn below(&mut self, end: usize) -> usize {
        (self.next() >> 16) as usize % end.max(1)
    }

    /// A size up to `most`, more often a small one.
    fn size(&mut self, most: usize) -> usize {
        let bits = self.below(most.max(1).ilog2() as usize + 1) + 1;
        (1 + self.below(1 << bits)).min(most)
    }
}

/// Sizes and numbers that code often gets wrong.
const ODD: [u64; 16] = [
    0,
    1,
    2,
    3,
    4,
    7,
    8,
    16,
    0x7f,
    0x80,
    0xff,
    0x100,
    0x7fff,
    0xffff,
    0x7fff_ffff,
    0xffff_ffff,
];

/// `input` with one to eight changes. `other` is another input to take parts of,
/// and `numbers` are those in the program's code. It has `most` bytes at most.
pub fn mutated(random: &mut Random, input: &[u8], other: &[u8], numbers: &[u64], most: usize) -> Vec<u8> {
    let mut data = input.to_vec();
    for _ in 0..1 << random.below(4) {
        change(random, &mut data, other, numbers);
    }
    data.truncate(most);
    data
}

fn change(random: &mut Random, data: &mut Vec<u8>, other: &[u8], numbers: &[u64]) {
    let at = random.below(data.len() + 1);
    let left = data.len() - at;
    match random.below(10) {
        0 if left > 0 => data[at] ^= 1 << random.below(8),
        1 if left > 0 => data[at] = random.next() as u8,
        2 if left > 0 => {
            let more = random.below(33) as u8;
            data[at] = data[at].wrapping_add(more).wrapping_sub(16);
        }
        3 if left > 0 => {
            let size = random.size(left);
            data.drain(at..at + size);
        }
        4 => {
            let size = random.size(64);
            let byte = random.next() as u8;
            data.splice(at..at, std::iter::repeat_n(byte, size));
        }
        5 if left > 0 => {
            // A part again, here or elsewhere.
            let size = random.size(left);
            let part = data[at..at + size].to_vec();
            let to = random.below(data.len() + 1);
            data.splice(to..to, part);
        }
        6 if !other.is_empty() => {
            let from = random.below(other.len());
            let part = &other[from..from + random.size(other.len() - from)];
            let gone = random.below(2) * part.len().min(left);
            data.splice(at..at + gone, part.iter().copied());
        }
        7 | 8 => {
            let all = if random.below(2) == 0 || numbers.is_empty() {
                &ODD[..]
            } else {
                numbers
            };
            let number = all[random.below(all.len())];
            let size = 1 << random.below(4);
            // Both ways, though networks have the large end first.
            let mut part = number.to_be_bytes()[8 - size..].to_vec();
            if random.below(4) == 0 {
                part.reverse();
            }
            let gone = if random.below(3) > 0 { size.min(left) } else { 0 };
            data.splice(at..at + gone, part);
        }
        _ => {
            let size = random.size(16);
            let part: Vec<u8> = (0..size).map(|_| random.next() as u8).collect();
            data.splice(at..at, part);
        }
    }
}
