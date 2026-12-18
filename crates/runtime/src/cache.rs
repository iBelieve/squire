//! The compile cache: components the compiler has compiled this boot, so
//! that the same component is compiled once (milestone 7).
//!
//! An entry is keyed by a SHA-256 hash of the component's WebAssembly and
//! of the engine fingerprint of its tiers (`squire_engine::Tier::fingerprint`:
//! the Wasmtime version, the tier, the target and the full configuration of
//! compiled code), so that a different Wasmtime, or a changed setting, can
//! never be given code compiled for another. Entries are the loaded
//! components, ready to instantiate. When the background compiler has
//! optimized a component, its entry has the optimized code
//! ([`crate::compiler`]).
//!
//! The planning doc's rules for the cache, and how they hold here:
//!
//! - Only the compiler writes it: entries go in only through
//!   `Compiler::compile`, right after the compiler component produced them.
//!   Init and the components it starts can ask for a compile, never put
//!   code in the cache.
//! - It lives in kernel memory, one per boot. Once init says where
//!   (`keep-compiled`, the storage milestone), entries are also kept on
//!   disk, in the system zone, through the store component, and looked up
//!   there when memory has none. The store and the block driver below it
//!   are not trusted with native code, so entries on disk are [`seal`]ed
//!   with an HMAC under a key in the boot image, which no component can
//!   read: an entry that does not [`unseal`] (changed, cut short, from
//!   another boot image, for another engine) is compiled again. A new
//!   compiler or engine has a new fingerprint, so its keys miss.
//! - Native code is mapped read-only and executable by the kernel, never
//!   writable (see the kernel's `wasm.rs`); Pulley bytecode is data to the
//!   CPU, never executable pages.
//! - Labels and zones do not exist yet. Once they do, the key also takes
//!   the zone of the component's source, so a component the user or an
//!   agent wrote never shares an entry with a system one.
//!
//! The cache holds at most [`MAX_BYTES`] of compiled code: the oldest
//! entries go first. A component that a running instance uses stays in
//! memory as long as the instance does, cached or not.

use alloc::collections::VecDeque;
use alloc::string::String;
use alloc::vec::Vec;
use core::fmt::Write;
use hmac::{Hmac, KeyInit, Mac};
use sha2::{Digest, Sha256};

/// The most compiled code the cache holds, in bytes.
pub const MAX_BYTES: usize = 64 << 20;

/// What a cache entry is found by: SHA-256 of the engine fingerprint and of
/// the component.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Key([u8; 32]);

impl Key {
    /// The first bytes of the hash, in hex, for the log.
    pub fn short(&self) -> impl core::fmt::Display + '_ {
        struct Short<'a>(&'a [u8]);
        impl core::fmt::Display for Short<'_> {
            fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
                self.0.iter().try_for_each(|b| write!(f, "{b:02x}"))
            }
        }
        Short(&self.0[..6])
    }

    /// The whole hash, in hex: what the store keeps an entry under.
    pub fn hex(&self) -> String {
        let mut hex = String::with_capacity(64);
        for b in self.0 {
            let _ = write!(hex, "{b:02x}");
        }
        hex
    }
}

/// What an entry kept on disk starts with, and the format's version.
const SEALED_MAGIC: &[u8; 4] = b"SQC1";

/// The size of a sealed entry's header: magic, tier, three bytes of
/// padding, the HMAC.
const SEALED_HEADER: usize = 8 + 32;

type HmacSha256 = Hmac<Sha256>;

/// Seal compiled code for `key`, of tier `tier` (a number), to keep on
/// disk: the code behind a header with an HMAC-SHA256, under
/// `signing_key`, of the cache key, the tier and the code. Only whoever
/// has the signing key can make an entry that [`unseal`] accepts.
pub fn seal(signing_key: &[u8; 32], key: &Key, tier: u8, code: &[u8]) -> Vec<u8> {
    let mut entry = Vec::with_capacity(SEALED_HEADER + code.len());
    entry.extend_from_slice(SEALED_MAGIC);
    entry.extend_from_slice(&[tier, 0, 0, 0]);
    entry.extend_from_slice(&mac(signing_key, key, tier, code).finalize().into_bytes());
    entry.extend_from_slice(code);
    entry
}

/// The tier and code of an entry [`seal`] made for `key` with
/// `signing_key`, or `None` if it is not one: made with another key, for
/// another component or engine, cut short or changed.
pub fn unseal<'a>(signing_key: &[u8; 32], key: &Key, entry: &'a [u8]) -> Option<(u8, &'a [u8])> {
    if entry.len() < SEALED_HEADER || &entry[..4] != SEALED_MAGIC || entry[5..8] != [0, 0, 0] {
        return None;
    }
    let tier = entry[4];
    let code = &entry[SEALED_HEADER..];
    mac(signing_key, key, tier, code)
        .verify_slice(&entry[8..SEALED_HEADER])
        .ok()?;
    Some((tier, code))
}

fn mac(signing_key: &[u8; 32], key: &Key, tier: u8, code: &[u8]) -> HmacSha256 {
    let mut mac = HmacSha256::new_from_slice(signing_key).expect("HMAC takes any key size");
    mac.update(&key.0);
    mac.update(&[tier]);
    mac.update(code);
    mac
}

/// Compiled components (`V`, a `Component` outside tests) by [`Key`].
pub struct Cache<V> {
    /// SHA-256 of the engine fingerprint, hashed into every key.
    fingerprint: [u8; 32],
    /// Oldest first.
    entries: VecDeque<Entry<V>>,
    bytes: usize,
    max_bytes: usize,
    hits: u64,
    misses: u64,
}

struct Entry<V> {
    key: Key,
    value: V,
    bytes: usize,
}

impl<V: Clone> Cache<V> {
    /// An empty cache for code with the engine fingerprint `fingerprint`,
    /// which holds up to [`MAX_BYTES`].
    pub fn new(fingerprint: &str) -> Self {
        Self::with_fingerprint(fingerprint, MAX_BYTES)
    }

    fn with_fingerprint(fingerprint: &str, max_bytes: usize) -> Self {
        Cache {
            fingerprint: Sha256::digest(fingerprint.as_bytes()).into(),
            entries: VecDeque::new(),
            bytes: 0,
            max_bytes,
            hits: 0,
            misses: 0,
        }
    }

    /// The key for the component `wasm`.
    pub fn key(&self, wasm: &[u8]) -> Key {
        let mut hash = Sha256::new();
        hash.update(self.fingerprint);
        hash.update(wasm);
        Key(hash.finalize().into())
    }

    /// The compiled component for `key`, if the cache has it. Counts a hit
    /// or a miss.
    pub fn get(&mut self, key: &Key) -> Option<V> {
        match self.entries.iter().find(|e| e.key == *key) {
            Some(entry) => {
                self.hits += 1;
                Some(entry.value.clone())
            }
            None => {
                self.misses += 1;
                None
            }
        }
    }

    /// Keep `value`, `bytes` of compiled code, for `key`, dropping the
    /// oldest entries to make room. Code bigger than the whole cache is not
    /// kept.
    pub fn insert(&mut self, key: Key, value: V, bytes: usize) {
        if bytes > self.max_bytes || self.entries.iter().any(|e| e.key == key) {
            return;
        }
        while self.bytes + bytes > self.max_bytes {
            let oldest = self.entries.pop_front().expect("bytes are counted for entries");
            self.bytes -= oldest.bytes;
        }
        self.bytes += bytes;
        self.entries.push_back(Entry { key, value, bytes });
    }

    /// The entry for `key` now holds `bytes` of compiled code (its code
    /// was swapped for another tier's). The oldest other entries make room
    /// if it grew; if it no longer fits at all, it goes.
    pub fn resize(&mut self, key: &Key, bytes: usize) {
        let Some(index) = self.entries.iter().position(|e| e.key == *key) else {
            return;
        };
        let entry = self.entries.remove(index).expect("the index was just found");
        self.bytes -= entry.bytes;
        self.insert(entry.key, entry.value, bytes);
    }

    /// Lookups that found an entry, and lookups that did not.
    pub fn stats(&self) -> (u64, u64) {
        (self.hits, self.misses)
    }
}

#[cfg(test)]
mod tests {
    use super::Cache;
    use alloc::format;

    #[test]
    fn the_same_component_hits() {
        let mut cache = Cache::with_fingerprint("engine", 100);
        let key = cache.key(b"hello");
        assert_eq!(cache.get(&key), None);
        cache.insert(key, "compiled hello", 10);
        assert_eq!(cache.get(&cache.key(b"hello")), Some("compiled hello"));
        assert_eq!(cache.get(&cache.key(b"hello!")), None);
        assert_eq!(cache.stats(), (1, 2));
    }

    #[test]
    fn another_engine_never_shares_entries() {
        let a = Cache::<()>::with_fingerprint("wasmtime 1 pulley", 100);
        let b = Cache::<()>::with_fingerprint("wasmtime 2 pulley", 100);
        assert!(a.key(b"hello") != b.key(b"hello"));
        assert!(a.key(b"hello") == a.key(b"hello"));
    }

    #[test]
    fn the_oldest_entries_make_room() {
        let mut cache = Cache::with_fingerprint("engine", 100);
        let [a, b, c] = [b"a", b"b", b"c"].map(|wasm| cache.key(wasm));
        cache.insert(a, 'a', 60);
        cache.insert(b, 'b', 30);
        cache.insert(c, 'c', 40);
        assert_eq!(cache.get(&a), None);
        assert_eq!(cache.get(&b), Some('b'));
        assert_eq!(cache.get(&c), Some('c'));
        assert_eq!(cache.bytes, 70);
        // Too big to keep at all, and nothing is dropped for it.
        let d = cache.key(b"d");
        cache.insert(d, 'd', 101);
        assert_eq!(cache.get(&d), None);
        assert_eq!(cache.get(&b), Some('b'));
    }

    #[test]
    fn resized_entries_make_room_or_go() {
        let mut cache = Cache::with_fingerprint("engine", 100);
        let [a, b] = [b"a", b"b"].map(|wasm| cache.key(wasm));
        cache.insert(a, 'a', 40);
        cache.insert(b, 'b', 40);
        // b grows: a, the oldest, makes room.
        cache.resize(&b, 70);
        assert_eq!(cache.get(&a), None);
        assert_eq!(cache.get(&b), Some('b'));
        assert_eq!(cache.bytes, 70);
        // Bigger than the whole cache: it goes.
        cache.resize(&b, 101);
        assert_eq!(cache.get(&b), None);
        assert_eq!(cache.bytes, 0);
        // Unknown keys are ignored.
        cache.resize(&a, 10);
        assert_eq!(cache.bytes, 0);
    }

    #[test]
    fn sealed_entries_open_only_with_their_key() {
        let cache = Cache::<()>::with_fingerprint("engine", 100);
        let (a, b) = (cache.key(b"a"), cache.key(b"b"));
        let signing = [7; 32];
        let entry = super::seal(&signing, &a, 1, b"code");
        assert_eq!(super::unseal(&signing, &a, &entry), Some((1, &b"code"[..])));
        // Another key, another component, or any change: not ours.
        assert_eq!(super::unseal(&[8; 32], &a, &entry), None);
        assert_eq!(super::unseal(&signing, &b, &entry), None);
        for i in 0..entry.len() {
            let mut changed = entry.clone();
            changed[i] ^= 1;
            assert_eq!(super::unseal(&signing, &a, &changed), None, "byte {i}");
        }
        assert_eq!(super::unseal(&signing, &a, &entry[..entry.len() - 1]), None);
        assert_eq!(super::unseal(&signing, &a, b"SQC1"), None);
        assert_eq!(a.hex().len(), 64);
    }

    #[test]
    fn keys_print_short() {
        let cache = Cache::<()>::with_fingerprint("engine", 100);
        assert_eq!(format!("{}", cache.key(b"x").short()).len(), 12);
    }
}
