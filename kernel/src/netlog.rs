//! The kernel's log over the network: what goes in a packet, and what the
//! kernel does when a packet asks. The network code (`network.rs`) has the
//! rest, and `tools/pi-log.py` is the other side.
//!
//! The log goes out in UDP broadcasts from address 0.0.0.0, as DHCP's
//! first packets do, so it needs no address and no answers, and works from
//! early boot on and after a panic. A packet says which boot it is from and
//! where in the log its text starts, so the other side can put them
//! together, whatever got lost or came twice. Each packet repeats as much
//! of what came before as fits. When nothing is new, the last one goes out
//! again every second: that shows that the kernel is alive.
//!
//! The other side can ask for all that the kernel still has, and to restart
//! the machine.

/// The UDP port of both sides.
pub const PORT: u16 = 6666;

/// How much of the log the kernel keeps.
const KEPT: usize = 64 << 10;

/// What a packet's payload starts with; then comes the number of the boot
/// (4 bytes), and the place of the text in the log (8 bytes), the most
/// significant byte first.
const MAGIC: [u8; 4] = *b"SqLg";
const TEXT_AT: usize = MAGIC.len() + 4 + 8;

/// The Ethernet, IPv4 and UDP headers.
const PAYLOAD_AT: usize = 14 + 20 + 8;

/// The most text in a packet.
const MAX_TEXT: usize = 1200;

/// The largest frame that [`Log::next_frame`] makes.
pub const MAX_FRAME: usize = PAYLOAD_AT + TEXT_AT + MAX_TEXT;

/// How long a little text waits for more, and how long the last packet
/// waits before it goes out again.
const GATHER_NS: u64 = 50_000_000;
const REPEAT_NS: u64 = 1_000_000_000;

/// The end of the log, and how much of it went out.
pub struct Log {
    text: [u8; KEPT],
    /// How long the log is, with what is not kept any more.
    len: u64,
    sent: u64,
    last_sent_ns: u64,
}

impl Log {
    pub const fn new() -> Log {
        Log {
            text: [0; KEPT],
            len: 0,
            sent: 0,
            last_sent_ns: 0,
        }
    }

    /// Add to the log.
    pub fn push(&mut self, text: &[u8]) {
        for &byte in text {
            self.text[(self.len % KEPT as u64) as usize] = byte;
            self.len += 1;
        }
    }

    /// Where what is kept starts.
    fn start(&self) -> u64 {
        self.len.saturating_sub(KEPT as u64)
    }

    /// Whether there is text that did not go out yet.
    pub fn has_unsent(&self) -> bool {
        self.sent != self.len
    }

    /// Send all that is kept again.
    pub fn send_again(&mut self) {
        self.sent = self.start();
    }

    /// Put the next frame to send in `frame`, and return its length, or
    /// nothing if it is not time for one. `now_ns` is the time since any
    /// fixed point. The frame counts as sent, so only call this if it can be.
    pub fn next_frame(
        &mut self,
        now_ns: u64,
        boot: u32,
        mac: [u8; 6],
        frame: &mut [u8; MAX_FRAME],
    ) -> Option<usize> {
        // What was not sent in time is lost.
        self.sent = self.sent.max(self.start());
        let wait = match self.len - self.sent {
            0 => REPEAT_NS,
            new if new < MAX_TEXT as u64 => GATHER_NS,
            _ => 0,
        };
        if now_ns.saturating_sub(self.last_sent_ns) < wait {
            return None;
        }
        let end = self.len.min(self.sent + MAX_TEXT as u64);
        let start = end.saturating_sub(MAX_TEXT as u64).max(self.start());
        let text_len = (end - start) as usize;
        let len = PAYLOAD_AT + TEXT_AT + text_len;

        write_headers(frame, mac, TEXT_AT + text_len);
        let payload = &mut frame[PAYLOAD_AT..len];
        payload[..4].copy_from_slice(&MAGIC);
        payload[4..8].copy_from_slice(&boot.to_be_bytes());
        payload[8..16].copy_from_slice(&start.to_be_bytes());
        for (at, byte) in (start..end).zip(&mut payload[TEXT_AT..]) {
            *byte = self.text[(at % KEPT as u64) as usize];
        }
        self.sent = end;
        self.last_sent_ns = now_ns;
        Some(len)
    }
}

impl Default for Log {
    fn default() -> Self {
        Log::new()
    }
}

/// Write the headers of a UDP broadcast with `len` bytes of payload.
fn write_headers(frame: &mut [u8; MAX_FRAME], mac: [u8; 6], len: usize) {
    let (ethernet, rest) = frame.split_at_mut(14);
    ethernet[..6].fill(0xff);
    ethernet[6..12].copy_from_slice(&mac);
    ethernet[12..].copy_from_slice(&[0x08, 0x00]);

    let (ip, udp) = rest.split_at_mut(20);
    let len = (8 + len) as u16;
    // Version 4, no options.
    ip.fill(0);
    ip[0] = 0x45;
    ip[2..4].copy_from_slice(&(20 + len).to_be_bytes());
    ip[8] = 64; // the time to live
    ip[9] = UDP;
    ip[16..20].fill(0xff);
    let sum: u32 = ip
        .chunks(2)
        .map(|word| u32::from(u16::from_be_bytes([word[0], word[1]])))
        .sum();
    let sum = (sum & 0xffff) + (sum >> 16);
    let sum = !((sum & 0xffff) + (sum >> 16)) as u16;
    ip[10..12].copy_from_slice(&sum.to_be_bytes());

    udp[..2].copy_from_slice(&PORT.to_be_bytes());
    udp[2..4].copy_from_slice(&PORT.to_be_bytes());
    udp[4..6].copy_from_slice(&len.to_be_bytes());
    // No checksum: Ethernet has one of its own.
    udp[6..8].fill(0);
}

/// The protocol number of UDP in an IPv4 header.
const UDP: u8 = 17;

/// What a packet can ask the kernel for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Request {
    /// All of the log that is kept.
    Log,
    /// To restart the machine.
    Restart,
}

/// What the Ethernet frame `frame` asks for, if it is a request.
pub fn request(frame: &[u8]) -> Option<Request> {
    let ip = frame.get(14..)?;
    if frame[12..14] != [0x08, 0x00] || ip.first()? >> 4 != 4 {
        return None;
    }
    let header = usize::from(ip[0] & 0xf) * 4;
    // Not part of a packet that was cut up.
    let whole = ip.get(6)? & 0x3f == 0 && *ip.get(7)? == 0;
    if header < 20 || !whole || *ip.get(9)? != UDP {
        return None;
    }
    let udp = ip.get(header..)?;
    if udp.get(2..4)? != PORT.to_be_bytes() {
        return None;
    }
    let len = usize::from(u16::from_be_bytes([*udp.get(4)?, *udp.get(5)?]));
    match udp.get(8..len)? {
        b"squire log" => Some(Request::Log),
        b"squire restart" => Some(Request::Restart),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::vec::Vec;

    const MAC: [u8; 6] = [2, 0, 0, 0, 0, 1];
    const SECOND: u64 = 1_000_000_000;

    /// The next packet: where its text starts, and the text.
    fn next(log: &mut Log, now_ns: u64) -> Option<(u64, Vec<u8>)> {
        let mut frame = [0; MAX_FRAME];
        let len = log.next_frame(now_ns, 0x0102_0304, MAC, &mut frame)?;
        let payload = &frame[PAYLOAD_AT..len];
        assert_eq!(payload[..8], *b"SqLg\x01\x02\x03\x04");
        let start = u64::from_be_bytes(payload[8..16].try_into().unwrap());
        Some((start, payload[16..].into()))
    }

    #[test]
    fn frames_are_udp_broadcasts() {
        let mut log = Log::new();
        log.push(b"hello");
        let mut frame = [0xaa; MAX_FRAME];
        let len = log.next_frame(SECOND, 1, MAC, &mut frame).unwrap();
        assert_eq!(len, 42 + 16 + 5);
        assert_eq!(frame[..14], *b"\xff\xff\xff\xff\xff\xff\x02\0\0\0\0\x01\x08\0");
        let ip = &frame[14..34];
        assert_eq!(ip[2..4], 49u16.to_be_bytes());
        assert_eq!(ip[12..], [0, 0, 0, 0, 255, 255, 255, 255]);
        // With its checksum in it, a header adds up to all ones.
        let sum: u32 = ip
            .chunks(2)
            .map(|w| u32::from(u16::from_be_bytes([w[0], w[1]])))
            .sum();
        assert_eq!((sum & 0xffff) + (sum >> 16), 0xffff);
        assert_eq!(frame[34..42], [0x1a, 0x0a, 0x1a, 0x0a, 0, 29, 0, 0]);
    }

    #[test]
    fn text_gathers_and_the_last_packet_repeats() {
        let mut log = Log::new();
        assert_eq!(next(&mut log, SECOND), Some((0, Vec::new())), "it is alive");
        log.push(b"one ");
        assert!(log.has_unsent());
        assert_eq!(next(&mut log, SECOND + GATHER_NS - 1), None);
        assert_eq!(next(&mut log, SECOND + GATHER_NS), Some((0, b"one ".into())));
        assert!(!log.has_unsent());
        log.push(b"two");
        // With what came before.
        assert_eq!(next(&mut log, 2 * SECOND), Some((0, b"one two".into())));
        assert_eq!(next(&mut log, 3 * SECOND - 1), None);
        assert_eq!(next(&mut log, 3 * SECOND), Some((0, b"one two".into())));
    }

    #[test]
    fn long_text_goes_out_at_once_in_order() {
        let mut log = Log::new();
        let text: Vec<u8> = (0..5000u32).map(|i| (i % 251) as u8).collect();
        log.push(&text);
        let mut got = Vec::new();
        for now in [SECOND, SECOND, SECOND, SECOND, SECOND + GATHER_NS] {
            let (start, part) = next(&mut log, now).unwrap();
            assert!(part.len() == MAX_TEXT && start <= got.len() as u64);
            got.truncate(start as usize);
            got.extend(part);
        }
        assert_eq!(got, text);
        assert_eq!(next(&mut log, SECOND + GATHER_NS), None);
    }

    #[test]
    fn only_the_end_of_a_long_log_is_kept() {
        let mut log = Log::new();
        for i in 0..KEPT / 8 + 100 {
            log.push(std::format!("{i:07}\n").as_bytes());
        }
        let (start, text) = next(&mut log, SECOND).unwrap();
        assert_eq!(start, 800);
        assert!(text.starts_with(b"0000100\n"));
        while next(&mut log, 2 * SECOND).is_some() {}
        log.send_again();
        assert_eq!(next(&mut log, 3 * SECOND), Some((start, text)));
    }

    #[test]
    fn requests_are_whole_udp_packets_for_the_port() {
        let packet = |payload: &[u8]| {
            let mut frame = [0; MAX_FRAME];
            write_headers(&mut frame, MAC, payload.len());
            frame[PAYLOAD_AT..][..payload.len()].copy_from_slice(payload);
            // As short frames come: with zeros at the end.
            frame[..(PAYLOAD_AT + payload.len()).max(60)].to_vec()
        };
        assert_eq!(request(&packet(b"squire log")), Some(Request::Log));
        let restart = packet(b"squire restart");
        assert_eq!(request(&restart), Some(Request::Restart));
        assert_eq!(request(&packet(b"squire restart now")), None);
        assert_eq!(request(&packet(b"")), None);
        // Cut short anywhere, or changed, it is none, and no panic.
        for len in 0..PAYLOAD_AT + 14 {
            assert_eq!(request(&restart[..len]), None);
        }
        let changes = [(12, 0x86), (14, 0x65), (14, 0x44), (20, 0x20), (21, 1), (23, 6)];
        for (at, value) in changes.into_iter().chain([(36, 0), (38, 0xff), (39, 3)]) {
            let mut other = restart.clone();
            other[at] = value;
            assert_eq!(request(&other), None, "byte {at} is {value:#x}");
        }
    }
}
