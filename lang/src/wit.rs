//! WIT worlds in Squire's terms, for the host tools (`squire-mkimage`):
//! read the WIT files, turn a world into a [`Descriptor`] and its core
//! names, and compile a world's Squire file to a component of that world
//! ([`component`]).

use crate::abi::{AbiType, TypeDef};
use crate::module::{
    CoreNames, Descriptor, ExportedResource, Func, FuncKind, type_name, value_name, world_of,
};
use std::collections::HashMap;
use std::fs;
use std::path::Path;
use wit_parser::{FunctionKind, InterfaceId, Resolve, Type, TypeDefKind, TypeId, WorldItem, WorldKey};

/// The world a Squire file names, from the WIT files in `wit_dir`: the
/// WIT, the world, its descriptor (with the file) and core names.
pub fn world(
    source: &str,
    wit_dir: &Path,
) -> Result<(Resolve, wit_parser::WorldId, Descriptor, CoreNames), String> {
    let (name, _) = world_of(source)?;
    let (resolve, packages) = load_wit(wit_dir)?;
    let world = resolve
        .select_world(&packages, Some(name))
        .map_err(|e| format!("finding world {name}: {e:#}"))?;
    let (desc, names) =
        describe(&resolve, world, source.to_string()).map_err(|e| format!("world {name}: {e}"))?;
    Ok((resolve, world, desc, names))
}

/// Compile the Squire file `source` to a component of the world it names
/// (from the WIT files in `wit_dir`).
pub fn component(source: &str, wit_dir: &Path) -> Result<Vec<u8>, String> {
    let (resolve, world, desc, names) = self::world(source, wit_dir)?;
    let core = crate::compile::world_module(&desc, &names)?;
    componentize(core, &resolve, world)
}

/// A core module of `world` as a component.
pub fn componentize(
    mut core: Vec<u8>,
    resolve: &Resolve,
    world: wit_parser::WorldId,
) -> Result<Vec<u8>, String> {
    wit_component::embed_component_metadata(
        &mut core,
        resolve,
        world,
        wit_component::StringEncoding::UTF8,
        false,
    )
    .map_err(|e| format!("{e:#}"))?;
    wit_component::ComponentEncoder::default()
        .module(&core)
        .and_then(|encoder| encoder.validate(true).encode())
        .map_err(|e| format!("making a component: {e:#}"))
}

/// Every WIT file in `dir`, each a package, pushed once the packages it
/// uses are in.
pub fn load_wit(dir: &Path) -> Result<(Resolve, Vec<wit_parser::PackageId>), String> {
    let mut pending: Vec<_> = fs::read_dir(dir)
        .and_then(|entries| {
            entries
                .map(|entry| entry.map(|e| e.path()))
                .collect::<Result<Vec<_>, _>>()
        })
        .map_err(|e| format!("reading {}: {e}", dir.display()))?;
    // Packages from elsewhere, such as WASI's (wit/wasi), are a folder
    // down.
    for folder in pending.clone().iter().filter(|p| p.is_dir()) {
        let entries = fs::read_dir(folder)
            .and_then(|entries| {
                entries
                    .map(|entry| entry.map(|e| e.path()))
                    .collect::<Result<Vec<_>, _>>()
            })
            .map_err(|e| format!("reading {}: {e}", folder.display()))?;
        pending.extend(entries);
    }
    pending.retain(|p| p.extension().is_some_and(|e| e == "wit"));
    pending.sort();
    let mut resolve = Resolve::default();
    let mut packages = Vec::new();
    while !pending.is_empty() {
        let mut last_error = None;
        let before = pending.len();
        pending.retain(|path| {
            let mut attempt = resolve.clone();
            match attempt.push_file(path) {
                Ok(id) => {
                    resolve = attempt;
                    packages.push(id);
                    false
                }
                Err(e) => {
                    last_error = Some(format!("{}: {e:#}", path.display()));
                    true
                }
            }
        });
        if pending.len() == before {
            return Err(last_error.unwrap_or_default());
        }
    }
    Ok((resolve, packages))
}

/// The world in Squire's terms.
pub fn describe(
    resolve: &Resolve,
    world_id: wit_parser::WorldId,
    source: String,
) -> Result<(Descriptor, CoreNames), String> {
    let world = &resolve.worlds[world_id];
    let exported_interfaces: Vec<InterfaceId> = world
        .exports
        .values()
        .filter_map(|item| match item {
            WorldItem::Interface { id, .. } => Some(*id),
            _ => None,
        })
        .collect();
    let mut types = Types {
        resolve,
        defs: Vec::new(),
        ids: HashMap::new(),
        exported_interfaces: exported_interfaces.clone(),
    };
    let mut desc = Descriptor {
        source,
        ..Descriptor::default()
    };
    let mut names = CoreNames::default();
    for (imports, items) in [(true, &world.imports), (false, &world.exports)] {
        for (key, item) in items {
            let (interface, funcs, iface_id): (Option<String>, Vec<&wit_parser::Function>, _) = match item {
                WorldItem::Interface { id, .. } => {
                    let iface = &resolve.interfaces[*id];
                    let name = match key {
                        WorldKey::Name(name) => name.clone(),
                        WorldKey::Interface(_) => iface.name.clone().ok_or("an anonymous interface")?,
                    };
                    (Some(name), iface.functions.values().collect(), Some(*id))
                }
                WorldItem::Function(f) => (None, vec![f], None),
                // Types come along with the functions that use them.
                WorldItem::Type { .. } => continue,
            };
            if imports
                && let Some(id) = iface_id
                && exported_interfaces.contains(&id)
            {
                return Err(format!(
                    "the world imports and exports {}: Squire cannot tell their resources apart yet",
                    interface.as_deref().unwrap_or("an interface")
                ));
            }
            let module = match item {
                WorldItem::Interface { .. } => resolve.name_world_key(key),
                _ => "$root".to_string(),
            };
            let interface = interface.as_deref().map(value_name).transpose()?;
            // Each resource the interface defines: a Squire type, and for
            // an imported one, its drop; for an exported one, its
            // intrinsics and destructor.
            if let Some(id) = iface_id {
                for (wit_name, type_id) in &resolve.interfaces[id].types {
                    if !matches!(resolve.types[*type_id].kind, TypeDefKind::Resource) {
                        continue;
                    }
                    let t = types.resource(*type_id)?;
                    if imports {
                        desc.imports.push(Func {
                            interface: interface.clone(),
                            name: "drop".into(),
                            params: vec![AbiType::Borrow(t)],
                            result: None,
                            kind: FuncKind::Drop(t),
                            is_async: false,
                        });
                        names
                            .imports
                            .push((module.clone(), format!("[resource-drop]{wit_name}")));
                    } else {
                        names.resources.push(ExportedResource {
                            index: t,
                            module: format!("[export]{module}"),
                            name: wit_name.clone(),
                            dtor: format!("{module}#[dtor]{wit_name}"),
                        });
                    }
                }
            }
            for f in funcs {
                let mut resource = |id: &TypeId| types.resource_of(*id);
                let kind = match &f.kind {
                    FunctionKind::Freestanding | FunctionKind::AsyncFreestanding => FuncKind::Free,
                    FunctionKind::Constructor(id) => FuncKind::Constructor(resource(id)?),
                    FunctionKind::Method(id) | FunctionKind::AsyncMethod(id) => {
                        FuncKind::Method(resource(id)?)
                    }
                    FunctionKind::Static(id) | FunctionKind::AsyncStatic(id) => {
                        FuncKind::Static(resource(id)?)
                    }
                    _ => {
                        return Err(format!(
                            "{}: Squire modules cannot use getters and setters yet",
                            f.name
                        ));
                    }
                };
                let name = match kind {
                    FuncKind::Constructor(_) => "new".to_string(),
                    _ => value_name(f.item_name())?,
                };
                if matches!(kind, FuncKind::Method(_) | FuncKind::Static(_)) && name == "drop" {
                    return Err(format!(
                        "{}: drop is the name of a resource's drop in Squire",
                        f.name
                    ));
                }
                let func = Func {
                    interface: interface.clone(),
                    name,
                    params: f
                        .params
                        .iter()
                        .map(|p| types.abi(&p.ty))
                        .collect::<Result<_, _>>()?,
                    result: f.result.as_ref().map(|t| types.abi(t)).transpose()?,
                    kind,
                    is_async: matches!(
                        f.kind,
                        FunctionKind::AsyncFreestanding
                            | FunctionKind::AsyncMethod(_)
                            | FunctionKind::AsyncStatic(_)
                    ),
                };
                if imports {
                    desc.imports.push(func);
                    names.imports.push((module.clone(), f.name.clone()));
                } else {
                    desc.types = types.defs.clone();
                    let squire = func.squire_name(&desc);
                    if desc.exports.iter().any(|e| e.squire_name(&desc) == squire) {
                        return Err(format!("the world exports two functions named {squire}"));
                    }
                    desc.exports.push(func);
                    names.exports.push(match item {
                        WorldItem::Interface { .. } => format!("{module}#{}", f.name),
                        _ => f.name.clone(),
                    });
                }
            }
        }
    }
    desc.types = types.defs;
    Ok((desc, names))
}

/// WIT types to [`AbiType`]s, each record, variant and resource once.
struct Types<'a> {
    resolve: &'a Resolve,
    defs: Vec<TypeDef>,
    ids: HashMap<TypeId, u32>,
    /// The interfaces the world exports: a resource defined in one is
    /// the file's.
    exported_interfaces: Vec<InterfaceId>,
}

impl Types<'_> {
    /// The resource type `id` names (through `use`s), as a type index.
    fn resource_of(&mut self, id: TypeId) -> Result<u32, String> {
        let mut id = id;
        while let TypeDefKind::Type(Type::Id(next)) = self.resolve.types[id].kind {
            id = next;
        }
        self.resource(id)
    }

    /// The resource type `id`, as a type index.
    fn resource(&mut self, id: TypeId) -> Result<u32, String> {
        let mut id = id;
        while let TypeDefKind::Type(Type::Id(next)) = self.resolve.types[id].kind {
            id = next;
        }
        if let Some(index) = self.ids.get(&id) {
            return Ok(*index);
        }
        let def = &self.resolve.types[id];
        if !matches!(def.kind, TypeDefKind::Resource) {
            return Err(format!(
                "{} is not a resource",
                def.name.as_deref().unwrap_or("a type")
            ));
        }
        let name = type_name(def.name.as_deref().ok_or("a resource with no name")?);
        let imported = match def.owner {
            wit_parser::TypeOwner::Interface(i) => !self.exported_interfaces.contains(&i),
            _ => return Err(format!("{name}: Squire uses only resources of interfaces")),
        };
        let index = self.defs.len() as u32;
        self.defs.push(TypeDef::Resource { name, imported });
        self.ids.insert(id, index);
        Ok(index)
    }

    fn abi(&mut self, ty: &Type) -> Result<AbiType, String> {
        Ok(match ty {
            Type::Bool => AbiType::Bool,
            Type::U8 => AbiType::U8,
            Type::U16 => AbiType::U16,
            Type::U32 => AbiType::U32,
            Type::U64 => AbiType::U64,
            Type::S8 => AbiType::S8,
            Type::S16 => AbiType::S16,
            Type::S32 => AbiType::S32,
            Type::S64 => AbiType::S64,
            Type::F32 => AbiType::F32,
            Type::F64 => AbiType::F64,
            Type::Char => AbiType::Char,
            Type::String => AbiType::String,
            Type::ErrorContext => return Err("Squire modules cannot use error-context yet".into()),
            Type::Id(id) => {
                if let Some(index) = self.ids.get(id) {
                    return Ok(AbiType::Named(*index));
                }
                let def = &self.resolve.types[*id];
                let name = || def.name.as_deref().map(type_name).ok_or("a type with no name");
                let new = match &def.kind {
                    TypeDefKind::Type(t) => return self.abi(t),
                    TypeDefKind::Option(t) => return Ok(AbiType::Option(Box::new(self.abi(t)?))),
                    TypeDefKind::List(t) => return Ok(AbiType::List(Box::new(self.abi(t)?))),
                    TypeDefKind::Result(r) => {
                        let ok = r.ok.as_ref().map(|t| self.abi(t).map(Box::new)).transpose()?;
                        let err = r.err.as_ref().map(|t| self.abi(t).map(Box::new)).transpose()?;
                        return Ok(AbiType::Result(ok, err));
                    }
                    TypeDefKind::Record(r) => TypeDef::Record {
                        name: name()?,
                        fields: r
                            .fields
                            .iter()
                            .map(|f| Ok((value_name(&f.name)?, self.abi(&f.ty)?)))
                            .collect::<Result<_, String>>()?,
                    },
                    TypeDefKind::Variant(v) => TypeDef::Enum {
                        name: name()?,
                        cases: v
                            .cases
                            .iter()
                            .map(|c| {
                                Ok((
                                    type_name(&c.name),
                                    c.ty.as_ref().map(|t| self.abi(t)).transpose()?,
                                ))
                            })
                            .collect::<Result<_, String>>()?,
                    },
                    TypeDefKind::Enum(e) => TypeDef::Enum {
                        name: name()?,
                        cases: e.cases.iter().map(|c| (type_name(&c.name), None)).collect(),
                    },
                    TypeDefKind::Handle(wit_parser::Handle::Own(r)) => {
                        return Ok(AbiType::Own(self.resource(*r)?));
                    }
                    TypeDefKind::Handle(wit_parser::Handle::Borrow(r)) => {
                        return Ok(AbiType::Borrow(self.resource(*r)?));
                    }
                    TypeDefKind::Resource => return Ok(AbiType::Own(self.resource(*id)?)),
                    kind => {
                        return Err(format!(
                            "{}: Squire modules cannot use {} types yet",
                            def.name.as_deref().unwrap_or("a type"),
                            kind.as_str()
                        ));
                    }
                };
                let index = self.defs.len() as u32;
                self.defs.push(new);
                self.ids.insert(*id, index);
                AbiType::Named(index)
            }
        })
    }
}
