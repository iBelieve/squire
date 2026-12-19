//! Core modules that components share, such as a JavaScript engine.
//!
//! Every TypeScript app carries SpiderMonkey: about 14 MB of WebAssembly
//! code, which Wasmtime would compile again for every app (minutes on the
//! device), because each app's snapshot makes its copy of the engine
//! different. So `tools/mkimage build --share` takes the engine out of
//! each app (`tools/mkimage/src/share.rs`): the app then imports it as a
//! core module named by its hash (see [`import_name`]), and carries only
//! its own snapshot.
//!
//! The boot image has each shared module at [`path`], and usually its code
//! too, precompiled on the host with Cranelift
//! ([`precompiled`](crate::precompiled)). A component that imports one is
//! compiled to the tier the module's code is: optimized if the image has
//! it precompiled, else the tier the runtime starts with, the module being
//! compiled on the device once, the first time a component needs it, for
//! every component after it. Wasmtime links them when it instantiates the
//! component, so every instance of every app runs the same engine code.
//!
//! A component's own code is never swapped for faster code in the
//! background when it imports a shared module (its module's code would have
//! to be swapped with it).

use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::fmt::Write;
use sha2::{Digest, Sha256};
use squire_engine::Tier;
use wasmtime::Module;

/// Where the boot image keeps shared modules: [`MODULES`], then the
/// module's SHA-256 in hex, then `.wasm`. Under `compiler/`, which init
/// cannot read.
pub const MODULES: &str = "compiler/modules/";

/// Where the boot image keeps the shared module `module`.
pub fn path(module: &[u8]) -> String {
    let mut path = String::with_capacity(MODULES.len() + 64 + 5);
    path.push_str(MODULES);
    for b in Sha256::digest(module) {
        let _ = write!(path, "{b:02x}");
    }
    path.push_str(".wasm");
    path
}

/// The prefix of the names components import shared modules by.
pub const IMPORT_PREFIX: &str = "shared-module-sha256-x";

/// The name a component imports the core module `module` by:
/// [`IMPORT_PREFIX`], then the module's SHA-256 in hex. A plain name of the
/// component model (kebab case, each word starting with a letter, hence the
/// `x`): its content-addressed names (`integrity=<…>`) were dropped from the
/// spec, and newer parsers refuse them.
pub fn import_name(module: &[u8]) -> String {
    let mut name = String::with_capacity(IMPORT_PREFIX.len() + 64);
    name.push_str(IMPORT_PREFIX);
    for b in Sha256::digest(module) {
        let _ = write!(name, "{b:02x}");
    }
    name
}

/// The names of the core modules that `component` imports, in order. An
/// invalid component imports none: compiling it says what is wrong.
pub(crate) fn imports(component: &[u8]) -> Vec<String> {
    use wasmparser::{Chunk, ComponentTypeRef, Parser, Payload};
    let mut names = Vec::new();
    let mut parser = Parser::new(0);
    let mut offset = 0;
    while let Ok(Chunk::Parsed { consumed, payload }) = parser.parse(&component[offset..], true) {
        offset += consumed;
        match payload {
            Payload::ComponentImportSection(imports) => {
                for import in imports.into_iter().flatten() {
                    if matches!(import.ty, ComponentTypeRef::Module(_)) {
                        names.push(String::from(import.name.name));
                    }
                }
            }
            // The parser skips nested modules and components itself; the
            // data has to follow.
            Payload::ModuleSection { unchecked_range, .. }
            | Payload::ComponentSection { unchecked_range, .. } => {
                offset = unchecked_range.end as usize;
            }
            Payload::End(_) => break,
            _ => {}
        }
    }
    names
}

/// A shared module the boot image has.
struct Entry {
    /// The name components import it by ([`import_name`]).
    name: String,
    /// Its SHA-256.
    hash: [u8; 32],
    wasm: Arc<[u8]>,
    /// Its code: precompiled in the image (optimized), or compiled on the
    /// device, one per tier.
    code: spin::Mutex<Vec<(Tier, Module)>>,
}

/// The shared modules of a boot image.
#[derive(Default)]
pub(crate) struct Modules {
    entries: Vec<Entry>,
}

impl Modules {
    /// The shared modules among `files` (the boot image).
    pub(crate) fn new(files: &[crate::File<'_>]) -> Self {
        let entries = files
            .iter()
            .filter(|f| f.name.starts_with(MODULES) && f.name.ends_with(".wasm"))
            .map(|f| Entry {
                name: import_name(f.data),
                hash: Sha256::digest(f.data).into(),
                wasm: Arc::from(f.data),
                code: spin::Mutex::new(Vec::new()),
            })
            .collect();
        Modules { entries }
    }

    /// The WebAssembly of the module whose SHA-256 is `hash`.
    pub(crate) fn by_hash(&self, hash: &[u8; 32]) -> Option<Arc<[u8]>> {
        self.entries
            .iter()
            .find(|e| e.hash == *hash)
            .map(|e| e.wasm.clone())
    }

    /// Whether `name` is one of them.
    pub(crate) fn has(&self, name: &str) -> bool {
        self.entries.iter().any(|e| e.name == name)
    }

    /// The WebAssembly of the module components import as `name`.
    pub(crate) fn wasm(&self, name: &str) -> Option<Arc<[u8]>> {
        self.entries
            .iter()
            .find(|e| e.name == name)
            .map(|e| e.wasm.clone())
    }

    /// Add the code of the module `wasm` (precompiled in the image, or
    /// just compiled), of `tier`. It is ignored if the module is not one of
    /// them.
    pub(crate) fn add(&self, wasm: &[u8], tier: Tier, module: Module) {
        let name = import_name(wasm);
        if let Some(entry) = self.entries.iter().find(|e| e.name == name) {
            let mut code = entry.code.lock();
            if !code.iter().any(|(t, _)| *t == tier) {
                code.push((tier, module));
            }
        }
    }

    /// The code of the module imported as `name`, of `tier`, if there is.
    pub(crate) fn code(&self, name: &str, tier: Tier) -> Option<Module> {
        let entry = self.entries.iter().find(|e| e.name == name)?;
        let code = entry.code.lock();
        code.iter().find(|(t, _)| *t == tier).map(|(_, m)| m.clone())
    }

    /// Whether the module imported as `name` has optimized code, which it
    /// only has when the image has it precompiled (the device does not
    /// optimize shared modules).
    pub(crate) fn optimized(&self, name: &str) -> bool {
        self.code(name, Tier::Optimized).is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::{import_name, path};

    #[test]
    fn names_carry_the_sha256() {
        // SHA-256 of "hello" is 2cf24dba…9824.
        let hex = "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824";
        assert_eq!(
            import_name(b"hello"),
            alloc::format!("shared-module-sha256-x{hex}")
        );
        assert_eq!(path(b"hello"), alloc::format!("compiler/modules/{hex}.wasm"));
    }
}
