//! DNS lookups of IPv4 addresses (RFC 1035): the query egress sends, and
//! the reply it reads.
//!
//! A reply counts only if it answers the query: the same ID (random, from
//! the entropy driver) and the same question. Its A records count only if
//! they are for the name asked, or for a name it is an alias of (CNAME),
//! so a reply cannot slip in addresses for other names.

use std::net::Ipv4Addr;

/// Record types and the class.
const TYPE_A: u16 = 1;
const TYPE_CNAME: u16 = 5;
const CLASS_IN: u16 = 1;

/// The most bytes in a name's labels, with their lengths, and the most
/// aliases on the way to an address. A reply can have 64 KiB, and its names
/// can share their bytes: without limits a small reply would take far more
/// memory than it has bytes.
const MAX_NAME: usize = 254;
const MAX_ALIASES: usize = 16;

/// The reply's answer: the addresses, and how long they may be kept.
#[derive(Debug, PartialEq, Eq)]
pub struct Answer {
    pub addresses: Vec<Ipv4Addr>,
    /// Seconds: the lowest of the records' times to live.
    pub ttl: u32,
}

/// A query for `name`'s IPv4 addresses, with ID `id`, asking the server to
/// recurse.
pub fn query(id: u16, name: &str) -> Vec<u8> {
    let mut message = Vec::with_capacity(18 + name.len());
    message.extend_from_slice(&id.to_be_bytes());
    // Flags: a standard query, recursion desired.
    message.extend_from_slice(&0x0100u16.to_be_bytes());
    // One question, no answers, authorities or additional records.
    message.extend_from_slice(&[0, 1, 0, 0, 0, 0, 0, 0]);
    for label in name.split('.') {
        message.push(label.len() as u8);
        message.extend_from_slice(label.as_bytes());
    }
    message.push(0);
    message.extend_from_slice(&TYPE_A.to_be_bytes());
    message.extend_from_slice(&CLASS_IN.to_be_bytes());
    message
}

/// Reading a message.
struct Reader<'a> {
    message: &'a [u8],
    at: usize,
}

impl Reader<'_> {
    fn bytes(&mut self, len: usize) -> Result<&[u8], String> {
        let bytes = self
            .message
            .get(self.at..self.at + len)
            .ok_or("a DNS reply cut short")?;
        self.at += len;
        Ok(bytes)
    }

    fn u16(&mut self) -> Result<u16, String> {
        let bytes = self.bytes(2)?;
        Ok(u16::from_be_bytes([bytes[0], bytes[1]]))
    }

    fn u32(&mut self) -> Result<u32, String> {
        let bytes = self.bytes(4)?;
        Ok(u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
    }

    /// A name, following compression pointers, in lower case.
    fn name(&mut self) -> Result<String, String> {
        let mut labels: Vec<String> = Vec::new();
        let mut at = self.at;
        // Where reading carries on: after the first pointer, if any.
        let mut resume = None;
        // Each pointer must point back, so a loop cannot go on forever.
        let mut limit = at;
        let mut size = 0;
        loop {
            let len = *self.message.get(at).ok_or("a DNS reply cut short")? as usize;
            match len {
                0 => {
                    self.at = resume.unwrap_or(at + 1);
                    return Ok(labels.join("."));
                }
                1..=63 => {
                    size += 1 + len;
                    if size > MAX_NAME {
                        return Err("a DNS reply with a name that is too long".into());
                    }
                    let label = self
                        .message
                        .get(at + 1..at + 1 + len)
                        .ok_or("a DNS reply cut short")?;
                    labels.push(String::from_utf8_lossy(label).to_ascii_lowercase());
                    at += 1 + len;
                }
                0xc0.. => {
                    let low = *self.message.get(at + 1).ok_or("a DNS reply cut short")? as usize;
                    let target = ((len & 0x3f) << 8) | low;
                    if target >= limit {
                        return Err("a DNS reply with a bad name pointer".into());
                    }
                    resume.get_or_insert(at + 2);
                    limit = target;
                    at = target;
                }
                _ => return Err("a DNS reply with a bad name".into()),
            }
        }
    }
}

/// The answer in `reply` to the query for `name` with ID `id`. `Ok(None)`
/// if it is no reply to that query at all (to be ignored: anyone can send
/// a datagram), and also if it is malformed, so that one bad datagram
/// cannot end the lookup while the real reply is on its way.
pub fn answer(reply: &[u8], id: u16, name: &str) -> Result<Option<Answer>, String> {
    read(reply, id, name).unwrap_or(Ok(None))
}

/// [`answer`], with `Err` outside for a malformed reply, and `Err` inside
/// for a reply that says the lookup failed.
fn read(reply: &[u8], id: u16, name: &str) -> Result<Result<Option<Answer>, String>, String> {
    let mut reader = Reader {
        message: reply,
        at: 0,
    };
    if reader.u16()? != id {
        return Ok(Ok(None));
    }
    let flags = reader.u16()?;
    let questions = reader.u16()?;
    let answers = reader.u16()?;
    reader.bytes(4)?;
    // Our question, back: otherwise it answers something else.
    if flags & 0x8000 == 0 || questions != 1 {
        return Ok(Ok(None));
    }
    if reader.name()? != name || reader.u16()? != TYPE_A || reader.u16()? != CLASS_IN {
        return Ok(Ok(None));
    }
    match flags & 0x000f {
        0 => {}
        3 => return Ok(Err(format!("{name} does not exist (DNS)"))),
        rcode => {
            return Ok(Err(format!(
                "the DNS server failed to look up {name} (error {rcode})"
            )));
        }
    }
    if flags & 0x0200 != 0 {
        return Ok(Err(format!("the DNS reply for {name} was cut short")));
    }
    let mut names = vec![name.to_string()];
    let mut addresses = Vec::new();
    let mut ttl = u32::MAX;
    for _ in 0..answers {
        let owner = reader.name()?;
        let record_type = reader.u16()?;
        let class = reader.u16()?;
        let record_ttl = reader.u32()?;
        let len = reader.u16()? as usize;
        let start = reader.at;
        let ours = class == CLASS_IN && names.contains(&owner);
        match record_type {
            TYPE_A if ours && len == 4 => {
                let bytes = reader.bytes(4)?;
                addresses.push(Ipv4Addr::new(bytes[0], bytes[1], bytes[2], bytes[3]));
                ttl = ttl.min(record_ttl);
            }
            TYPE_CNAME if ours => {
                if names.len() > MAX_ALIASES {
                    return Err("a DNS reply with too many aliases".into());
                }
                let alias = reader.name()?;
                names.push(alias);
                ttl = ttl.min(record_ttl);
            }
            _ => {}
        }
        reader.at = start;
        reader.bytes(len)?;
    }
    if addresses.is_empty() {
        return Ok(Err(format!("{name} has no IPv4 address (DNS)")));
    }
    Ok(Ok(Some(Answer { addresses, ttl })))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A reply to `query`, with `records` after the question.
    fn reply(query: &[u8], rcode: u16, records: &[&[u8]]) -> Vec<u8> {
        let mut reply = query.to_vec();
        reply[2..4].copy_from_slice(&(0x8180 | rcode).to_be_bytes());
        reply[6..8].copy_from_slice(&(records.len() as u16).to_be_bytes());
        for record in records {
            reply.extend_from_slice(record);
        }
        reply
    }

    /// An A record for the question's name (a pointer to offset 12).
    fn a(address: [u8; 4], ttl: u32) -> Vec<u8> {
        let mut record = vec![0xc0, 12, 0, 1, 0, 1];
        record.extend_from_slice(&ttl.to_be_bytes());
        record.extend_from_slice(&[0, 4]);
        record.extend_from_slice(&address);
        record
    }

    #[test]
    fn queries_are_well_formed() {
        assert_eq!(
            query(0x1234, "squire.test"),
            b"\x12\x34\x01\x00\x00\x01\x00\x00\x00\x00\x00\x00\x06squire\x04test\x00\x00\x01\x00\x01"
        );
    }

    #[test]
    fn a_records_answer() {
        let q = query(7, "squire.test");
        let r = reply(&q, 0, &[&a([10, 0, 2, 2], 300), &a([10, 0, 2, 3], 60)]);
        assert_eq!(
            answer(&r, 7, "squire.test").unwrap(),
            Some(Answer {
                addresses: vec![Ipv4Addr::new(10, 0, 2, 2), Ipv4Addr::new(10, 0, 2, 3)],
                ttl: 60
            })
        );
    }

    #[test]
    fn aliases_are_followed_and_strangers_ignored() {
        let q = query(7, "www.squire.test");
        // www.squire.test is an alias of web.test, which has an address;
        // other.test's address does not count.
        let mut cname = vec![0xc0, 12, 0, 5, 0, 1, 0, 0, 0, 30, 0, 10];
        cname.extend_from_slice(b"\x03web\x04test\x00");
        let web = q.len() + 12;
        let web_a = vec![0xc0, web as u8, 0, 1, 0, 1, 0, 0, 0, 90, 0, 4, 1, 2, 3, 4];
        let mut other = b"\x05other\x04test\x00\x00\x01\x00\x01\x00\x00\x00\x5a\x00\x04".to_vec();
        other.extend_from_slice(&[6, 6, 6, 6]);
        let r = reply(&q, 0, &[&cname, &other, &web_a]);
        let answer = answer(&r, 7, "www.squire.test").unwrap().unwrap();
        assert_eq!(answer.addresses, [Ipv4Addr::new(1, 2, 3, 4)]);
        assert_eq!(answer.ttl, 30);
    }

    #[test]
    fn replies_to_other_queries_are_ignored() {
        let q = query(7, "squire.test");
        let r = reply(&q, 0, &[&a([10, 0, 2, 2], 300)]);
        assert_eq!(answer(&r, 8, "squire.test").unwrap(), None);
        assert_eq!(answer(&r, 7, "other.test").unwrap(), None);
        assert_eq!(answer(&q, 7, "squire.test").unwrap(), None, "a query is no reply");
        assert_eq!(answer(&[1], 7, "squire.test").unwrap(), None);
    }

    #[test]
    fn errors_say_what_went_wrong() {
        let q = query(7, "nowhere.test");
        assert_eq!(
            answer(&reply(&q, 3, &[]), 7, "nowhere.test").unwrap_err(),
            "nowhere.test does not exist (DNS)"
        );
        assert_eq!(
            answer(&reply(&q, 2, &[]), 7, "nowhere.test").unwrap_err(),
            "the DNS server failed to look up nowhere.test (error 2)"
        );
        assert_eq!(
            answer(&reply(&q, 0, &[]), 7, "nowhere.test").unwrap_err(),
            "nowhere.test has no IPv4 address (DNS)"
        );
        let mut cut = reply(&q, 0, &[&a([1, 2, 3, 4], 1)]);
        cut.truncate(cut.len() - 2);
        // A malformed reply is ignored: the real one may still come.
        assert_eq!(answer(&cut, 7, "nowhere.test"), Ok(None));
        assert_eq!(
            read(&cut, 7, "nowhere.test").unwrap_err(),
            "a DNS reply cut short"
        );
    }

    #[test]
    fn long_names_and_many_aliases_are_refused() {
        let q = query(7, "squire.test");
        // An alias to a name of `labels` times 63 letters.
        let long = |labels: usize| {
            let mut name = [&[63u8][..], &[b'x'; 63]].concat().repeat(labels);
            name.push(0);
            let mut record = vec![0xc0, 12, 0, 5, 0, 1, 0, 0, 0, 9];
            record.extend((name.len() as u16).to_be_bytes());
            record.extend(name);
            record
        };
        let address = a([1, 2, 3, 4], 9);
        assert!(read(&reply(&q, 0, &[&long(3), &address]), 7, "squire.test").is_ok());
        assert_eq!(
            read(&reply(&q, 0, &[&long(4), &address]), 7, "squire.test").unwrap_err(),
            "a DNS reply with a name that is too long"
        );
        let alias: &[u8] = &[0xc0, 12, 0, 5, 0, 1, 0, 0, 0, 9, 0, 2, 0xc0, 12];
        let mut records = vec![alias; 16];
        records.push(&address);
        assert!(read(&reply(&q, 0, &records), 7, "squire.test").is_ok());
        records.insert(0, alias);
        assert_eq!(
            read(&reply(&q, 0, &records), 7, "squire.test").unwrap_err(),
            "a DNS reply with too many aliases"
        );
    }

    #[test]
    fn pointer_loops_are_refused() {
        let q = query(7, "squire.test");
        // A record whose name points at itself.
        let at = q.len() as u8;
        let r = reply(&q, 0, &[&[0xc0, at, 0, 1, 0, 1, 0, 0, 0, 1, 0, 4, 1, 2, 3, 4]]);
        assert_eq!(answer(&r, 7, "squire.test"), Ok(None));
        assert_eq!(
            read(&r, 7, "squire.test").unwrap_err(),
            "a DNS reply with a bad name pointer"
        );
    }
}
