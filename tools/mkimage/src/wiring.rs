//! `wire`: writes the composition graph init follows at boot
//! (`system/boot.sqd`) from what the services in the boot image provide and
//! use. The Squire package `tools/wiring` works it out, with rules its main.sq
//! explains; this runs it, and tells it what each component imports and
//! exports.

use crate::{load, parse_file, squire};
use bindings::exports::squire::wiring::wiring::{Component, DataFile, Import, TypesOf};
use lang::compile::Profile;
use squire_optional::EVERY;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use wasmtime::error::Context;
use wasmtime::{Engine, Error, Result, Store, bail};
use wit_parser::decoding::{DecodedWasm, decode};
use wit_parser::{WorldItem, WorldKey};

mod bindings {
    wasmtime::component::bindgen!({
        inline: "
            package squire:wiring-host;
            world exports {
                export squire:wiring/wiring@0.1.0;
            }
        ",
        path: ["../../wit/gen/squire-wiring.wit"],
        world: "squire:wiring-host/exports",
    });
}

/// Write the graph for the services among `files` (`PATH=FILE`, as for
/// `build`) to `graph`, from the init file `init` and the `service.sqd` of
/// each service in `services`, as the package `wiring` works it out; with
/// `check`, fail if it is not what is there.
pub fn wire(
    wiring: &Path,
    init: &Path,
    services: &Path,
    graph: &Path,
    files: &[PathBuf],
    wit: &Path,
    check: bool,
) -> Result<()> {
    let read = |file: &Path| -> Result<DataFile> {
        Ok(DataFile {
            path: file.display().to_string(),
            text: fs::read_to_string(file).with_context(|| format!("reading {}", file.display()))?,
        })
    };
    let mut manifests = Vec::new();
    for entry in fs::read_dir(services).with_context(|| format!("reading {}", services.display()))? {
        manifests.push(read(&entry?.path().join("service.sqd"))?);
    }
    let mut components = Vec::new();
    for file in files {
        let (path, file) = parse_file(file)?;
        if path.starts_with("services/") {
            // Both builds import and export the same, and this one is quicker.
            let wasm = load(&file, Some(wit), Profile::Debug)?;
            components.push(component(&path, &wasm)?);
        }
    }
    let text = Wiring::new(wiring, wit)?.wire(&read(init)?, &manifests, &components)?;
    if fs::read_to_string(graph).ok().as_deref() == Some(text.as_str()) {
        return Ok(());
    }
    if check {
        bail!(
            "{} is out of date: run tools/build-image.sh --wire to write it again, and check the links that changed",
            graph.display()
        );
    }
    fs::write(graph, text).with_context(|| format!("writing {}", graph.display()))?;
    eprintln!("wrote {}", graph.display());
    Ok(())
}

/// The Squire package that works out the graph, running.
struct Wiring {
    store: Store<()>,
    instance: bindings::Exports,
}

impl Wiring {
    /// The package in the folder `package`, compiled with the WIT in `wit`.
    fn new(package: &Path, wit: &Path) -> Result<Wiring> {
        let wasm = squire::compile(package, wit, Profile::Release)?;
        let engine = Engine::new(&squire_engine::Tier::Optimized.config(None)?)?;
        let component = wasmtime::component::Component::new(&engine, wasm)?;
        let mut store = Store::new(&engine, ());
        // Nothing moves the engine's epoch on.
        store.set_epoch_deadline(1);
        let linker = wasmtime::component::Linker::new(&engine);
        let instance = bindings::Exports::instantiate(&mut store, &component, &linker)?;
        Ok(Wiring { store, instance })
    }

    fn wire(&mut self, init: &DataFile, services: &[DataFile], components: &[Component]) -> Result<String> {
        let wiring = self.instance.squire_wiring_wiring();
        wiring
            .call_wire(&mut self.store, init, services, components)?
            .map_err(Error::msg)
    }
}

/// What the component `wasm`, at `path` in the image, imports and exports.
fn component(path: &str, wasm: &[u8]) -> Result<Component> {
    let decoded = decode(wasm).map_err(|e| Error::msg(format!("{path}: {e:#}")))?;
    let DecodedWasm::Component(resolve, world) = decoded else {
        bail!("{path} is a WIT package, not a component");
    };
    let world = &resolve.worlds[world];
    let interface = |key: &WorldKey, id| {
        resolve.id_of(id).with_context(|| {
            format!(
                "{path}: {} is an interface without a name",
                resolve.name_world_key(key)
            )
        })
    };
    let mut component = Component {
        path: path.into(),
        imports: Vec::new(),
        exports: Vec::new(),
        runs: false,
    };
    // The imports that have types from each interface: their own interface, and
    // whether they take every provider of it.
    let mut types_of: BTreeMap<_, BTreeSet<(bool, String)>> = BTreeMap::new();
    for item in world.imports.values() {
        if let WorldItem::Interface { id, external_id, .. } = item {
            let every = external_id.as_deref().and_then(|id| id.strip_prefix(EVERY));
            let user = match every {
                Some(every) => every.into(),
                None => resolve.id_of(*id).unwrap_or_default(),
            };
            let mut todo = vec![*id];
            while let Some(id) = todo.pop() {
                for from in resolve.interface_direct_deps(id) {
                    types_of
                        .entry(from)
                        .or_default()
                        .insert((every.is_some(), user.clone()));
                    todo.push(from);
                }
            }
        }
    }
    let optional = squire_optional::read(wasm).map_err(|e| Error::msg(format!("{path}: {e}")))?;
    for (key, item) in &world.imports {
        match item {
            WorldItem::Interface { id, external_id, .. } => {
                let name = resolve.name_world_key(key);
                let every = external_id.as_deref().and_then(|id| id.strip_prefix(EVERY));
                component.imports.push(Import {
                    interface: match every {
                        Some(every) => every.into(),
                        None => interface(key, *id)?,
                    },
                    every: every.is_some(),
                    types_of: types_of
                        .get(id)
                        .into_iter()
                        .flatten()
                        .map(|(every, interface)| TypesOf {
                            interface: interface.clone(),
                            every: *every,
                        })
                        .collect(),
                    device: external_id.clone().filter(|_| every.is_none()),
                    optional: optional.contains(&name),
                    name,
                });
            }
            WorldItem::Function(f) => bail!(
                "{path} imports the function {}: only interfaces can be linked",
                f.name
            ),
            WorldItem::Type { .. } => {}
        }
    }
    if let Some(name) = optional
        .iter()
        .find(|name| component.imports.iter().all(|i| i.name != **name))
    {
        bail!("{path} says it can do without {name}, which it does not import");
    }
    for (key, item) in &world.exports {
        match item {
            WorldItem::Interface { id, .. } => component.exports.push(interface(key, *id)?),
            WorldItem::Function(f) => component.runs |= f.name == "run",
            WorldItem::Type { .. } => {}
        }
    }
    Ok(component)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What the kernel provides is what `wit/init.wit` says it does.
    #[test]
    fn the_kernel_provides_its_capabilities() {
        let root = Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/../.."));
        let wit = root.join("wit");
        let (resolve, _) = lang::wit::load_wits_for(&[&wit], None).unwrap();
        let (_, world) = resolve
            .worlds
            .iter()
            .find(|(_, w)| w.name == "capabilities")
            .unwrap();
        let imports = world.imports.values().filter_map(|item| match item {
            WorldItem::Interface { id, .. } => Some(*id),
            _ => None,
        });
        // The interfaces that only have a device's types come with the device.
        let of_devices: Vec<_> = imports
            .clone()
            .flat_map(|id| resolve.interface_direct_deps(id))
            .collect();
        let capabilities = imports
            .filter(|id| !of_devices.contains(id))
            .map(|id| resolve.id_of(id).unwrap());
        let mut wiring = Wiring::new(&root.join("tools/wiring"), &wit).unwrap();
        let file = |path: &str, text: &str| DataFile {
            path: path.into(),
            text: text.into(),
        };
        let port = "test:port/port@0.1.0";
        let component = |path: &str, import: &str, runs: bool| Component {
            path: path.into(),
            imports: vec![Import {
                name: import.into(),
                interface: import.into(),
                every: false,
                types_of: Vec::new(),
                device: Some("virtio:blk".into()),
                optional: false,
            }],
            exports: if runs { Vec::new() } else { vec![port.into()] },
            runs,
        };
        for capability in capabilities {
            let is_device = capability.contains("/device@");
            let components = match is_device {
                true => vec![
                    component("services/app/app.wasm", port, true),
                    component("services/app/drivers/driver.wasm", &capability, false),
                ],
                false => vec![component("services/app/app.wasm", &capability, true)],
            };
            let mut link = |init: &str| {
                let services = [file("services/app/service.sqd", "")];
                let graph = wiring.wire(&file("init.sqd", init), &services, &components);
                graph.map_err(|e| e.to_string())
            };
            let graph = link("start app").or_else(|e| {
                // It says how to give a restricted one.
                let give = e.split('`').nth(1).unwrap_or_else(|| panic!("{e}"));
                link(&format!("start app {{ {give} }}"))
            });
            let from = if is_device { ".Device(" } else { ".Kernel" };
            assert!(graph.clone().unwrap().contains(from), "{capability}: {graph:?}");
        }
    }
}
