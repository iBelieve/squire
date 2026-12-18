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
//! - It lives in kernel memory, one per boot, and is gone at the next boot
//!   (so a new compiler or engine starts empty). Persisting it in the system
//!   zone, hash-checked on load, comes with storage.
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
    fn keys_print_short() {
        let cache = Cache::<()>::with_fingerprint("engine", 100);
        assert_eq!(format!("{}", cache.key(b"x").short()).len(), 12);
    }
}
