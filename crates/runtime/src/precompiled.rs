//! Components precompiled on the host, in the boot image.
//!
//! Init, the block driver and the store start before the store can give
//! back what was compiled in an earlier boot, so they would be compiled on
//! the device at every boot, and the rest of what boot starts (the network,
//! the language, the shell) is what someone waits for. So
//! `tools/mkimage` compiles such components on the host, with Cranelift,
//! and puts their code in the boot image, at [`path`]: under `compiler/`,
//! which init cannot read, named by a SHA-256 of the component. When init
//! asks for a component whose hash has code there, it gets that code, and
//! the device compiles nothing.
//!
//! The code is trusted because the boot image is, as the compiler
//! component itself is: it is not sealed, and never goes to disk (it is
//! in the image at every boot). Wasmtime refuses code from another
//! Wasmtime version, target or configuration when loading it, and the
//! kernel then compiles the component on the device after all. It is
//! optimized code ([`Tier::Optimized`]): the background compiler has
//! nothing to do for it. With `code=pulley` it is not used.

use crate::compiler::{Code, Compiled, Engines};
use crate::shared::Modules;
use crate::{File, Platform, log};
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;
use core::fmt::Write;
use sha2::{Digest, Sha256};
use squire_engine::Tier;
use wasmtime::component::Component;

/// Where the boot image keeps precompiled components (see [`path`]).
pub const PRECOMPILED: &str = "compiler/precompiled/";

/// Where the boot image keeps the code of the component `wasm`, if it was
/// precompiled: [`PRECOMPILED`], then the component's SHA-256 in hex, then
/// `.cwasm`.
pub fn path(wasm: &[u8]) -> String {
    let mut path = String::with_capacity(PRECOMPILED.len() + 64 + 6);
    path.push_str(PRECOMPILED);
    for b in Sha256::digest(wasm) {
        let _ = write!(path, "{b:02x}");
    }
    path.push_str(".cwasm");
    path
}

/// The precompiled components of a boot image, loaded, by the SHA-256 of
/// each component.
pub(crate) struct Precompiled {
    entries: Vec<([u8; 32], Compiled)>,
}

impl Precompiled {
    /// None.
    pub(crate) fn none() -> Self {
        Precompiled { entries: Vec::new() }
    }

    /// Load the precompiled components among `files` into `engines`, if
    /// components are native code for the device: the code was compiled
    /// for `squire_engine::DEVICE_TARGET`. Code that will not load is
    /// reported and left out (the device compiles the component then).
    /// The code of shared modules (`crate::shared`), named by the hash of
    /// one of `modules`, goes to `modules`.
    ///
    /// # Safety
    ///
    /// The files under [`PRECOMPILED`] are loaded as Wasmtime output for
    /// `engines.optimized`, which Wasmtime cannot fully check: they must
    /// come from a boot image made by `tools/mkimage`, which is as trusted
    /// as the kernel.
    pub(crate) unsafe fn load(
        engines: &Engines,
        code: Code,
        platform: &'static dyn Platform,
        files: &[File<'_>],
        modules: &Modules,
    ) -> Self {
        let mut precompiled = Self::none();
        if code == Code::Pulley || engines.target != squire_engine::DEVICE_TARGET {
            return precompiled;
        }
        let start = platform.now_ns();
        let mut bytes = 0;
        let (mut modules_loaded, mut module_bytes) = (0, 0);
        for file in files {
            let Some(hash) = file
                .name
                .strip_prefix(PRECOMPILED)
                .and_then(|name| name.strip_suffix(".cwasm"))
                .and_then(parse_hash)
            else {
                continue;
            };
            // A shared module's code (`crate::shared`), which the image
            // has the module of by the same hash.
            if let Some(module) = modules.by_hash(&hash) {
                // SAFETY: as for components, below.
                match unsafe { wasmtime::Module::deserialize(&engines.optimized, file.data) } {
                    Ok(code) => {
                        modules_loaded += 1;
                        module_bytes += file.data.len();
                        modules.add(&module, Tier::Optimized, code);
                    }
                    Err(e) => platform.report(
                        &format!("wasm: cannot load {} from the boot image: ", file.name),
                        &format!("{e:?}"),
                    ),
                }
                continue;
            }
            // SAFETY: the caller vouches for the boot image (see above);
            // mkimage compiled this code for the optimized tier's
            // configuration and the device's target, and Wasmtime checks
            // the version and configuration it was compiled with.
            match unsafe { Component::deserialize(&engines.optimized, file.data) } {
                Ok(component) => {
                    bytes += file.data.len();
                    precompiled
                        .entries
                        .push((hash, Compiled::new(component, Tier::Optimized)));
                }
                Err(e) => platform.report(
                    &format!("wasm: cannot load {} from the boot image: ", file.name),
                    &format!("{e:?}"),
                ),
            }
        }
        if modules_loaded > 0 {
            log!(
                platform,
                "wasm: loaded {modules_loaded} shared modules precompiled in the boot image ({} KiB of {} code) in {} ms",
                module_bytes >> 10,
                Tier::Optimized.name(),
                (platform.now_ns() - start) / 1_000_000,
            );
        }
        if !precompiled.entries.is_empty() {
            log!(
                platform,
                "wasm: loaded {} components precompiled in the boot image ({} KiB of {} code) in {} ms",
                precompiled.entries.len(),
                bytes >> 10,
                Tier::Optimized.name(),
                (platform.now_ns() - start) / 1_000_000,
            );
        }
        precompiled
    }

    /// The precompiled code of the component `wasm`, if the boot image
    /// has it.
    pub(crate) fn get(&self, wasm: &[u8]) -> Option<Compiled> {
        if self.entries.is_empty() {
            return None;
        }
        let hash: [u8; 32] = Sha256::digest(wasm).into();
        self.entries
            .iter()
            .find(|(h, _)| *h == hash)
            .map(|(_, compiled)| compiled.clone())
    }
}

/// The 32 bytes of a SHA-256 written in 64 lowercase hex digits.
pub(crate) fn parse_hash(hex: &str) -> Option<[u8; 32]> {
    let digits = hex.as_bytes();
    if digits.len() != 64 {
        return None;
    }
    let digit = |d: u8| match d {
        b'0'..=b'9' => Some(d - b'0'),
        b'a'..=b'f' => Some(d - b'a' + 10),
        _ => None,
    };
    let mut hash = [0; 32];
    for (byte, pair) in hash.iter_mut().zip(digits.chunks(2)) {
        *byte = (digit(pair[0])? << 4) | digit(pair[1])?;
    }
    Some(hash)
}

#[cfg(test)]
mod tests {
    use super::{PRECOMPILED, parse_hash, path};

    #[test]
    fn paths_name_the_components_hash() {
        let path = path(b"hello");
        // SHA-256 of "hello".
        let hex = "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824";
        assert_eq!(path, alloc::format!("{PRECOMPILED}{hex}.cwasm"));
        let hash = parse_hash(hex).unwrap();
        assert_eq!(hash[0], 0x2c);
        assert_eq!(hash[31], 0x24);
    }

    #[test]
    fn only_whole_lowercase_hashes_parse() {
        let hex = "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824";
        assert!(parse_hash(&hex[1..]).is_none());
        assert!(parse_hash(&alloc::format!("{hex}0")).is_none());
        assert!(parse_hash(&hex.to_uppercase()).is_none());
        assert!(parse_hash(&hex.replace('2', "g")).is_none());
    }
}
