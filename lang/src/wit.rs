//! WIT worlds in Squire's terms, for the host tools (`squire-mkimage`):
//! read the WIT files, turn a world into a [`Descriptor`] and its core
//! names, and compile a world's Squire file to a component of that world
//! ([`component`]).

use crate::abi::{AbiType, TypeDef, note_case_fields};
use crate::ast::{AVAILABLE, Block, StmtKind, TypeBody, TypeExpr, WHY_MISSING};
use crate::compile::Profile;
use crate::module::{
    CoreNames, Descriptor, ExportedResource, Func, FuncKind, Header, LINK, Notes, StreamNames, Use,
    field_name, param_name, type_name, value_name,
};
use crate::package::{Source, Wrong, short_name};
use crate::parser::{Asks, Mention};
use squire_optional::EVERY;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::Path;
use wit_parser::{
    FunctionKind, InterfaceId, PackageId, Resolve, Type, TypeDefKind, TypeId, WorldItem, WorldKey,
};

mod api;
pub use api::api;

/// The world of a Squire file, from the WIT files in `wit_dir`: the WIT,
/// the world, its descriptor (with the file) and core names.
pub fn world(
    source: impl Into<Source>,
    wit_dir: &Path,
) -> Result<(Resolve, wit_parser::WorldId, Descriptor, CoreNames), String> {
    let source = source.into();
    let (resolve, packages) = load_wits_for(&[wit_dir], own_package(&source)?.as_deref())?;
    world_in(source, resolve, &packages)
}

/// The package a package file's exports are in (`squire:todo`), if it
/// is one.
pub fn own_package(source: &Source) -> Result<Option<String>, String> {
    Ok(match source.header().map_err(|e| source.locate(e))? {
        Header::Package(package, _) => Some(package.name),
        _ => None,
    })
}

/// The packages whose interfaces a package file uses or serves
/// (`squire:clock`): those whose WIT its own is made with.
pub fn needs(source: &Source) -> Result<HashSet<String>, String> {
    let (read, _) = source.read(&HashSet::new()).map_err(Wrong::message)?;
    let blocks = read.exports.iter().flat_map(|e| &e.interfaces);
    let served = blocks.filter_map(|block| match &block.kind {
        crate::export::Kind::Serves(one) => Some(one),
        _ => None,
    });
    Ok(read
        .header
        .uses()
        .iter()
        .chain(served)
        .map(|one| one.package.clone())
        .collect())
}

/// The world of a Squire file, from the WIT `resolve` holds (`packages`
/// being those a `world` line may name): the world it names, or for a
/// file with `use` lines, [`APP_WORLD`] with an import of each interface
/// they name.
pub fn world_in(
    source: impl Into<Source>,
    resolve: Resolve,
    packages: &[PackageId],
) -> Result<(Resolve, wit_parser::WorldId, Descriptor, CoreNames), String> {
    let source = source.into();
    world_of(&source, resolve, packages).map_err(|e| source.locate(e))
}

/// [`world_in`], its errors' lines counted through all of `source`'s files.
fn world_of(
    source: &Source,
    mut resolve: Resolve,
    packages: &[PackageId],
) -> Result<(Resolve, wit_parser::WorldId, Descriptor, CoreNames), String> {
    match source.header()? {
        Header::World(name) => {
            let named = resolve
                .select_world(packages, Some(&name))
                .map_err(|e| format!("finding world {name}: {e:#}"))?;
            for (key, item) in &resolve.worlds[named].imports {
                let WorldItem::Interface { id, external_id: None, .. } = item else {
                    continue;
                };
                if let Some(example) = needs_id(&resolve, *id) {
                    return Err(format!(
                        "world {name}: its import {} has to say what it is for, such as `@external-id(\"{example}\")`",
                        resolve.name_world_key(key)
                    ));
                }
            }
            let world = with_lifecycle(&mut resolve, named).map_err(|e| format!("world {name}: {e}"))?;
            let (desc, names) = describe(&resolve, world, source.clone())
                .map_err(|e| format!("world {name}: {e}"))?;
            Ok((resolve, world, desc, names))
        }
        Header::Uses(uses) => {
            let (world, aliases) = file_world(&mut resolve, &uses, Base::App)?;
            let (desc, names) = describe_as(&resolve, world, source.clone(), &aliases, false)?;
            unused(source, &resolve, &desc)?;
            Ok((resolve, world, desc, names))
        }
        Header::Package(..) => {
            let file = package_file_in(source, "the file", resolve, true)?;
            Ok((file.resolve, file.world, file.desc, file.names))
        }
        Header::Program if source.is_library() => {
            Err("this package is a library (its root is lib.sq): build a package that uses it".into())
        }
        Header::Program => Err(
            "this file is a program: it names no world and uses no interface, so `squire build` compiles it as one (or start it with `use` lines to use services)".into(),
        ),
    }
}

/// The tests in a component's file `source`, checked against the WIT files
/// in `wit_dir`.
pub fn suite(source: &Source, wit_dir: &Path) -> Result<crate::testing::Suite, String> {
    let desc = descriptor(source, wit_dir)?.map_err(|e| source.locate(e))?;
    crate::testing::Suite::of_world(desc)
}

/// The contracts of a component's file `source`, and which of them compiled
/// code does not check.
pub fn proofs(source: &Source, wit_dir: &Path) -> Result<crate::front::wire::Findings, String> {
    let desc = descriptor(source, wit_dir)?.map_err(|e| source.locate(e))?;
    crate::testing::world_proofs(&desc)
}

/// What comptime made of a component's file (`squire expand`).
pub fn expanded(source: &Source, wit_dir: &Path) -> Result<Vec<crate::front::wire::Expanded>, String> {
    let desc = descriptor(source, wit_dir)?.map_err(|e| source.locate(e))?;
    crate::testing::world_expanded(&desc)
}

/// Every error in a component's file `source` (one with a `world`, `use`
/// or `package` line), with the WIT files in `wit_dir`, for `squire
/// check`: every type error in its code, or else the one error there is
/// (in its header lines, or with the world). An error only if the WIT
/// files cannot be read.
pub fn diagnostics(source: &Source, wit_dir: &Path) -> Result<Vec<crate::diag::Diagnostic>, String> {
    Ok(match checked_file(source, wit_dir, true)? {
        Ok(checked) => checked.diagnostics(),
        Err(errors) => errors,
    })
}

/// A world file's own code, parsed and checked against the WIT files in
/// `wit_dir`, as [`crate::module::checked_file`] gives it; or its errors.
pub fn checked_file(
    source: &Source,
    wit_dir: &Path,
    prove: bool,
) -> Result<Result<crate::diag::Checked, Vec<crate::diag::Diagnostic>>, String> {
    // Every error there is before the world matters.
    if let Err(wrong) = source.read(&HashSet::new()) {
        return Ok(Err(wrong.diagnostics()));
    }
    Ok(match descriptor(source, wit_dir)? {
        Ok(desc) => crate::module::checked_file(&desc, prove),
        Err(message) => Err(vec![crate::diag::Diagnostic::from_message(&message)]),
    })
}

/// What a world file is (its world, imports and exports), or the error
/// that says why it is not one; an error of its own if the WIT files in
/// `wit_dir` cannot be read.
fn descriptor(source: &Source, wit_dir: &Path) -> Result<Result<Descriptor, String>, String> {
    let (resolve, packages) = load_wits_for(&[wit_dir], own_package(source).ok().flatten().as_deref())?;
    let desc = match source.header() {
        // Which exports suspend comes from checking the code, which stops
        // at its first error: if it has one, check it for every error
        // with no export taken to suspend.
        Ok(Header::Package(..)) => match package_file_in(source, "the file", resolve.clone(), true) {
            Ok(file) => Ok(file.desc),
            Err(_) => package_file_in(source, "the file", resolve, false).map(|s| s.desc),
        },
        _ => world_of(source, resolve, &packages).map(|(_, _, desc, _)| desc),
    };
    Ok(desc)
}

/// The world a file with `use` lines builds on: an app on the console,
/// which exports `run`.
pub const APP_WORLD: (&str, &str) = ("squire:console", "app");

/// The package of `namespace:name` that `version` asks for (any, if
/// none): the newest one that fits, as Cargo picks (`0.1` takes `0.1.x`,
/// `1.2` takes `1.x` from `1.2.0`).
fn package(resolve: &Resolve, name: &str, version: Option<&str>) -> Result<PackageId, String> {
    let mut found: Vec<(PackageId, Option<semver::Version>)> = resolve
        .packages
        .iter()
        .filter(|(_, p)| format!("{}:{}", p.name.namespace, p.name.name) == name)
        .map(|(id, p)| (id, p.name.version.clone()))
        .collect();
    if found.is_empty() {
        let namespace = name.split(':').next().unwrap_or_default();
        let mut known: Vec<String> = resolve
            .packages
            .iter()
            .filter(|(_, p)| p.name.namespace == namespace)
            .map(|(_, p)| format!("{}:{}", p.name.namespace, p.name.name))
            .collect();
        known.sort();
        known.dedup();
        return Err(match known.is_empty() {
            true => format!("there is no WIT package {name}"),
            false => format!(
                "there is no WIT package {name}; {namespace} has {}",
                known.join(", ")
            ),
        });
    }
    if let Some(wanted) = version {
        let parts: Vec<u64> = wanted.split('.').map(|n| n.parse().unwrap_or(0)).collect();
        let at = |i: usize| parts.get(i).copied().unwrap_or(0);
        let low = semver::Version::new(at(0), at(1), at(2));
        found.retain(|(_, v)| {
            v.as_ref().is_some_and(|v| {
                // Cargo's caret: the first number that is not 0 stays.
                let same = match (parts.len(), low.major, low.minor) {
                    (1, 0, _) => v.major == 0,
                    (2, 0, 0) => v.major == 0 && v.minor == 0,
                    (3.., 0, 0) => v.major == 0 && v.minor == 0 && v.patch == low.patch,
                    (_, 0, _) => v.major == 0 && v.minor == low.minor,
                    _ => v.major == low.major,
                };
                same && *v >= low
            })
        });
        if found.is_empty() {
            return Err(format!("no version of WIT package {name} fits @{wanted}"));
        }
    }
    found.sort_by(|a, b| a.1.cmp(&b.1));
    Ok(found.last().expect("one at least").0)
}

/// The WIT name and the ID of the interface of `package` that Squire calls
/// `name`.
fn interface<'a>(
    resolve: &'a Resolve,
    package: PackageId,
    name: &str,
) -> Result<(&'a str, InterfaceId), String> {
    let package = &resolve.packages[package];
    let mut interfaces = package.interfaces.iter();
    if let Some((wit, id)) = interfaces.find(|(wit, _)| type_name(wit) == name) {
        return Ok((wit, *id));
    }
    let mut has: Vec<String> = package.interfaces.keys().map(|k| type_name(k)).collect();
    has.sort();
    let has = match has.is_empty() {
        true => "none".into(),
        false => has.join(", "),
    };
    Err(format!("{} has no interface {name}; it has {has}", package.name))
}

/// The lifecycle's WIT, for a WIT folder without it.
const LIFECYCLE_WIT: &str = include_str!("../../wit/lifecycle.wit");

/// [`LINK`]'s WIT, likewise.
const LINK_WIT: &str = include_str!("../../wit/link.wit");

/// The full name of the interface whose `start` runs a file's top-level
/// code ([`crate::module::LIFECYCLE`]), which every file's component
/// exports: `squire:lifecycle/lifecycle@0.1.0`.
fn lifecycle(resolve: &mut Resolve) -> Result<String, String> {
    built_in(resolve, crate::module::LIFECYCLE, LIFECYCLE_WIT)
}

/// The full name of the interface `path`, which the compiler itself uses. A
/// WIT folder need not have it: `resolve` gets Squire's own then, `wit`.
fn built_in(resolve: &mut Resolve, path: &str, wit: &str) -> Result<String, String> {
    let (package_name, iface) = path.split_once('/').expect("a path");
    let id = match package(resolve, package_name, None) {
        Ok(id) => id,
        Err(_) => resolve
            .push_str(format!("{package_name}.wit"), wit)
            .map_err(|e| format!("{e:#}"))?,
    };
    let name = &resolve.packages[id].name;
    if !resolve.packages[id].interfaces.contains_key(iface) {
        return Err(format!("{} has no interface {iface}", name));
    }
    Ok(match &name.version {
        Some(v) => format!("{path}@{v}"),
        None => path.to_string(),
    })
}

/// The line of an import's doc comment in WIT that says its component can do
/// without it, as notes on a function do ([`Notes`]): WIT has no attribute
/// to say it with. The component says it in a section
/// ([`squire_optional`]).
const OPTIONAL: &str = "@optional";

/// The clock's timer, which the time limits of a file that uses it wait with.
const TIMER: &str = "squire:clock/timer";

/// Whether the import `item` says that its component can do without it.
fn is_optional(item: &WorldItem) -> bool {
    let WorldItem::Interface { docs, .. } = item else {
        return false;
    };
    let mut lines = docs.contents.iter().flat_map(|docs| docs.lines());
    lines.any(|line| line.trim() == OPTIONAL)
}

/// The interfaces that `roots` take types from, and those that these do, and
/// so on, with `roots`.
fn with_deps(resolve: &Resolve, roots: impl Iterator<Item = InterfaceId>) -> HashSet<InterfaceId> {
    let mut found = HashSet::new();
    let mut todo: Vec<InterfaceId> = roots.collect();
    while let Some(id) = todo.pop() {
        if found.insert(id) {
            todo.extend(resolve.interface_direct_deps(id));
        }
    }
    found
}

/// The interfaces that are only types, and that those named `exports` take types
/// from: a component exports them too, as WIT would have it import them
/// otherwise, and nothing need provide them. Not those that it imports anyway,
/// with the interfaces it uses or with one that `exports` need and that is more
/// than types: WIT has no world that both imports and exports such types.
fn types_of_exports(
    resolve: &Resolve,
    exports: &[String],
    used: impl Iterator<Item = InterfaceId>,
) -> Vec<String> {
    let exported = |id: &InterfaceId| resolve.id_of(*id).is_some_and(|name| exports.contains(&name));
    let is_types = |id: &InterfaceId| {
        let interface = &resolve.interfaces[*id];
        let mut types = interface.types.values();
        interface.functions.is_empty()
            && !types.any(|ty| matches!(resolve.types[*ty].kind, TypeDefKind::Resource))
    };
    let roots = resolve.interfaces.iter().map(|(id, _)| id).filter(exported);
    let needed = with_deps(resolve, roots);
    let more_than_types = needed.iter().copied().filter(|id| !is_types(id) && !exported(id));
    let imported = with_deps(resolve, used.chain(more_than_types));
    let mut found: Vec<String> = needed
        .iter()
        .filter(|id| is_types(id) && !exported(id) && !imported.contains(id))
        .filter_map(|id| resolve.id_of(*id))
        .collect();
    found.sort();
    found
}

/// The world `named`, which a file names, and the export that runs its
/// top-level code: a world of its own that includes it.
fn with_lifecycle(resolve: &mut Resolve, named: wit_parser::WorldId) -> Result<wit_parser::WorldId, String> {
    let lifecycle = lifecycle(resolve)?;
    let link = match resolve.worlds[named].imports.values().any(is_optional) {
        true => format!("  import {};\n", built_in(resolve, LINK, LINK_WIT)?),
        false => String::new(),
    };
    let world = &resolve.worlds[named];
    let package = world.package.ok_or("a world with no package")?;
    let name = &resolve.packages[package].name;
    let path = match &name.version {
        Some(v) => format!("{}:{}/{}@{v}", name.namespace, name.name, world.name),
        None => format!("{}:{}/{}", name.namespace, name.name, world.name),
    };
    let text = format!(
        "package squire-build:named;\n\nworld file {{\n  include {path};\n{link}  export {lifecycle};\n}}\n"
    );
    let package = resolve
        .push_str("the file's world.wit", &text)
        .map_err(|e| format!("{e:#}"))?;
    resolve
        .select_world(&[package], Some("file"))
        .map_err(|e| format!("{e:#}"))
}

/// An ID that an import of `iface` could be for, if its WIT says that an
/// import of it has to have one, by a line of its doc comment: `needs-id:
/// virtio:rng`. (WIT has no attribute to say it with.) Without an ID,
/// nobody would link such an import: the kernel gives a device only to one
/// that says which device it is for.
fn needs_id(resolve: &Resolve, iface: InterfaceId) -> Option<&str> {
    let docs = resolve.interfaces[iface].docs.contents.as_deref()?;
    docs.lines()
        .find_map(|line| line.trim().strip_prefix("needs-id:"))
        .map(str::trim)
}

/// What a file's world has besides its `use` lines' imports.
enum Base {
    /// [`APP_WORLD`]: the file is an app.
    App,
    /// A package file: these exports, and the console, if it prints. If it
    /// `runs`, it is an app too.
    Package {
        console: bool,
        runs: bool,
        exports: Vec<String>,
    },
}

/// Whether a package file is an app too: it has a `fn run(args: List<Str>)`
/// of its own, which init calls to configure a service.
fn runs(program: &Block) -> bool {
    let words = TypeExpr::Named("List".into(), vec![TypeExpr::Named("Str".into(), vec![])]);
    program.stmts.iter().any(|stmt| {
        matches!(&stmt.kind, StmtKind::Fn(def)
            if def.name.as_deref() == Some("run")
                && matches!(&def.params[..], [args] if args.ty.as_ref() == Some(&words)))
    })
}

/// Make the world of a file with `use` lines in `resolve`: `base` and
/// each interface the lines name, with what a line says it is for as its
/// `@external-id`, and [`OPTIONAL`] in the docs of a `use optional` line's.
///
/// A line's `as Tasks` is only the file's name for the interface, which it
/// imports as itself, unless the import needs a name of its own to be told
/// from others: when the file uses the interface on several lines, or says
/// what this one is for. Then it is a named import (`import tablet:
/// squire:virtio/device`), which the composition graph links by that name.
///
/// A `use every` line imports an interface of the file's own instead, which
/// [`every`] makes, with [`EVERY`] and the interface's name as its ID.
///
/// Also the name that each interface that is imported as itself goes by in the
/// file: the type name that a line gives it, or its own in WIT.
fn file_world(
    resolve: &mut Resolve,
    uses: &[Use],
    base: Base,
) -> Result<(wit_parser::WorldId, HashMap<InterfaceId, String>), String> {
    // `squire:todo/todos@0.1.0`: a package's name, with the version last.
    let path = |resolve: &Resolve, id: PackageId, item: &str| {
        let name = &resolve.packages[id].name;
        match &name.version {
            Some(v) => format!("{}:{}/{item}@{v}", name.namespace, name.name),
            None => format!("{}:{}/{item}", name.namespace, name.name),
        }
    };
    let console = package(resolve, APP_WORLD.0, None)?;
    let mut text = "package squire-build:uses;\n\nworld file {\n".to_string();
    match &base {
        Base::App | Base::Package { runs: true, .. } => {
            text.push_str(&format!("  include {};\n", path(resolve, console, APP_WORLD.1)));
        }
        Base::Package { console: true, .. } => {
            text.push_str(&format!("  import {};\n", path(resolve, console, "console")));
        }
        Base::Package { .. } => {}
    }
    if let Base::Package { exports, .. } = &base {
        for export in exports {
            text.push_str(&format!("  export {export};\n"));
        }
    }
    text.push_str(&format!("  export {};\n", lifecycle(resolve)?));
    if uses.iter().any(|one| one.optional) {
        text.push_str(&format!("  import {};\n", built_in(resolve, LINK, LINK_WIT)?));
    }
    // Each interface the lines name, and what a line says of it.
    let mut found = Vec::new();
    for one in uses {
        let at = |e: String| format!("line {}: {e}", one.line);
        let id = package(resolve, &one.package, one.version.as_deref()).map_err(at)?;
        for (name, alias) in &one.interfaces {
            let (wit, iface) = interface(resolve, id, &type_name(name)).map_err(at)?;
            found.push((one, wit.to_string(), alias.as_ref(), id, iface));
        }
    }
    if let Base::Package { exports, .. } = &base {
        let used = found.iter().map(|f| f.4);
        for types in types_of_exports(resolve, exports, used) {
            text.push_str(&format!("  export {types};\n"));
        }
    }
    let mut aliases = HashMap::new();
    let mut plain = HashMap::new();
    let mut types = HashMap::new();
    let mut every_ids = HashMap::new();
    // Each line's import in the world, and what the line says of it.
    let mut said = Vec::new();
    for (one, name, alias, id, iface) in &found {
        let (alias, id, iface) = (*alias, *id, *iface);
        let at = |e: String| format!("line {}: {e}", one.line);
        let times = found.iter().filter(|f| f.4 == iface).count();
        if one.external_id.is_none()
            && let Some(example) = needs_id(resolve, iface)
        {
            return Err(at(format!(
                "{} has to say what it is for: add `for` and an ID to a use line of its own, such as `use {} for \"{example}\"`",
                one.path(name),
                one.path(name)
            )));
        }
        let path = path(resolve, id, name);
        let key = match alias {
            _ if one.every => {
                if let Some(other) = found.iter().find(|f| f.4 == iface && f.0.line != one.line) {
                    return Err(at(format!(
                        "{} is used on line {} too: a file uses one provider, or each there is",
                        one.path(name),
                        other.0.line
                    )));
                }
                let ty = alias.cloned().unwrap_or_else(|| type_name(name));
                let wit = crate::export::wit_name(&ty).map_err(at)?;
                let made = every(resolve, iface, &path, &wit)
                    .map_err(|e| at(format!("use every {}: {e}", one.path(name))))?;
                text.push_str(&format!("  import %{wit}: {made}"));
                every_ids.insert(wit.clone(), format!("{EVERY}{path}"));
                WorldKey::Name(wit)
            }
            Some(alias) if times > 1 || one.external_id.is_some() => {
                let wit = crate::export::wit_name(alias).map_err(at)?;
                text.push_str(&format!("  import {wit}: {path};\n"));
                WorldKey::Name(wit)
            }
            _ => {
                if let Some(line) = plain.insert(iface, one.line) {
                    return Err(at(format!(
                        "{} is used on line {line} already: to import it twice, give each a name with `as`",
                        one.path(name)
                    )));
                }
                aliases.insert(iface, alias.cloned().unwrap_or_else(|| name.clone()));
                text.push_str(&format!("  import {path};\n"));
                WorldKey::Interface(iface)
            }
        };
        said.push((key, one));
        // Two interfaces under one name would be one Squire type.
        let ty = alias.cloned().unwrap_or_else(|| type_name(name));
        if let Some(line) = types.insert(ty.clone(), one.line) {
            return Err(at(format!(
                "line {line} names an interface {ty} already: give this one another name with `as`"
            )));
        }
    }
    text.push_str("}\n");
    let package = resolve
        .push_str("the file's use lines.wit", &text)
        .map_err(|e| format!("the file's use lines: {e:#}"))?;
    let world = resolve
        .select_world(&[package], Some("file"))
        .map_err(|e| format!("the file's use lines: {e:#}"))?;
    // Set here, not in the text: WIT drops an import's ID if an interface
    // before it, whose types come from this one, has brought it already.
    for (key, one) in said {
        let Some(WorldItem::Interface {
            external_id, docs, ..
        }) = resolve.worlds[world].imports.get_mut(&key)
        else {
            unreachable!("the world imports what the lines name");
        };
        *external_id = match &key {
            WorldKey::Name(wit) if one.every => every_ids.remove(wit),
            _ => one.external_id.clone(),
        };
        if one.optional {
            docs.contents = Some(OPTIONAL.to_string());
        }
    }
    // An interface that WIT added, as one of an optional interface's types
    // is from it, is optional too, unless something the file needs has
    // types from it as well.
    let lines = |optional| {
        found
            .iter()
            .filter(move |f| f.0.optional == optional)
            .map(|f| f.4)
    };
    let exports = resolve.worlds[world].exports.values();
    let exports = exports.filter_map(|item| match item {
        WorldItem::Interface { id, .. } => Some(*id),
        _ => None,
    });
    let needed = with_deps(resolve, lines(false).chain(exports));
    let optional = with_deps(resolve, lines(true));
    for item in resolve.worlds[world].imports.values_mut() {
        if let WorldItem::Interface { id, docs, .. } = item
            && optional.contains(id)
            && !needed.contains(id)
        {
            docs.contents = Some(OPTIONAL.to_string());
        }
    }
    // Nor may a line name an interface as the world does another one: the
    // console an app has.
    for (key, item) in &resolve.worlds[world].imports {
        let (WorldKey::Interface(_), WorldItem::Interface { id, .. }) = (key, item) else {
            continue;
        };
        let iface = &resolve.interfaces[*id];
        let Some(name) = iface.name.as_deref().map(type_name) else {
            continue;
        };
        // (One with every provider only brings its types.)
        if !plain.contains_key(id)
            && !found.iter().any(|f| f.0.every && f.4 == *id)
            && !iface.functions.is_empty()
            && let Some(line) = types.get(&name)
        {
            return Err(format!(
                "line {line}: the file has an interface {name} already, {}: give this one another name with `as`",
                resolve.name_world_key(key)
            ));
        }
    }
    // An interface that one with every provider has types from comes from all
    // those providers, and nothing says whose its functions would be.
    for (every, every_name, _, _, iface) in found.iter().filter(|f| f.0.every) {
        let types_from = with_deps(resolve, [*iface].into_iter());
        for (one, name, _, _, other) in found.iter().filter(|f| !f.0.every) {
            let mut functions = resolve.interfaces[*other].functions.values();
            let own =
                functions.find(|f| !matches!(f.kind, FunctionKind::Method(_) | FunctionKind::AsyncMethod(_)));
            if let Some(own) = own.filter(|_| types_from.contains(other)) {
                return Err(format!(
                    "line {}: {1} comes from each provider of {2} (line {3}), which has types from it, so nothing says whose {4} to call: `use every {1}` too",
                    one.line,
                    one.path(name),
                    every.path(every_name),
                    every.line,
                    own.name
                ));
            }
        }
    }
    // Each import of an interface has resources of its own, which one
    // Squire type cannot tell apart. (WIT may have added an import too: of
    // an interface whose types another one uses.)
    for (one, name, _, _, iface) in found {
        let imports = resolve.worlds[world].imports.values();
        let times = imports
            .filter(|item| matches!(item, WorldItem::Interface { id, .. } if *id == iface))
            .count();
        let resources = resolve.interfaces[iface].types.values();
        let mut resources = resources.filter(|t| matches!(resolve.types[**t].kind, TypeDefKind::Resource));
        if times > 1 && resources.next().is_some() {
            return Err(format!(
                "line {}: {} is imported twice, and it defines resources: Squire cannot tell those of one import from the other's yet",
                one.line,
                one.path(&name)
            ));
        }
    }
    Ok((world, aliases))
}

/// The interface that a `use every` line imports for `iface`, whose full name
/// is `path`: a resource `name` whose values are the providers of `iface`,
/// and whose methods are its functions. It uses the types of `iface`, so they
/// are the same types wherever the file gets them.
fn every(resolve: &Resolve, iface: InterfaceId, path: &str, name: &str) -> Result<String, String> {
    let iface = &resolve.interfaces[iface];
    let mut text = String::from("interface {\n");
    if iface.types.contains_key(name) {
        return Err(format!(
            "it has a type {0} of its own: give its providers another name, as in `use every .. as {0}Provider`",
            type_name(name)
        ));
    }
    if !iface.types.is_empty() {
        let types: Vec<String> = iface.types.keys().map(|ty| format!("%{ty}")).collect();
        // (The version goes before the list.)
        text.push_str(&format!("    use {path}.{{{}}};\n", types.join(", ")));
    }
    text.push_str(&format!(
        "    resource %{name} {{\n      providers: static func() -> list<%{name}>;\n      provider-name: func() -> string;\n"
    ));
    for f in iface.functions.values() {
        let start = match f.kind {
            FunctionKind::Freestanding => "func",
            FunctionKind::AsyncFreestanding => "async func",
            FunctionKind::Method(_) | FunctionKind::AsyncMethod(_) => continue,
            _ => {
                return Err(format!(
                    "nothing says which provider its {} would go to: only functions, and methods of its resources, can have several",
                    f.name
                ));
            }
        };
        if ["providers", "provider-name", "drop"].contains(&f.name.as_str()) {
            return Err(format!(
                "its function {0} would hide the one that each provider has",
                f.name
            ));
        }
        for line in f.docs.contents.as_deref().unwrap_or_default().lines() {
            text.push_str(&format!("      /// {line}\n"));
        }
        let params = f
            .params
            .iter()
            .map(|p| Ok(format!("%{}: {}", p.name, type_text(resolve, &p.ty)?)))
            .collect::<Result<Vec<_>, String>>()?;
        let result = match &f.result {
            Some(ty) => format!(" -> {}", type_text(resolve, ty)?),
            None => String::new(),
        };
        text.push_str(&format!(
            "      %{}: {start}({}){result};\n",
            f.name,
            params.join(", ")
        ));
    }
    text.push_str("    }\n  }\n");
    Ok(text)
}

/// `ty` as WIT text, in an interface that uses the types with a name.
fn type_text(resolve: &Resolve, ty: &Type) -> Result<String, String> {
    let text = |ty: &Type| type_text(resolve, ty);
    Ok(match ty {
        Type::Bool => "bool".into(),
        Type::U8 => "u8".into(),
        Type::U16 => "u16".into(),
        Type::U32 => "u32".into(),
        Type::U64 => "u64".into(),
        Type::S8 => "s8".into(),
        Type::S16 => "s16".into(),
        Type::S32 => "s32".into(),
        Type::S64 => "s64".into(),
        Type::F32 => "f32".into(),
        Type::F64 => "f64".into(),
        Type::Char => "char".into(),
        Type::String => "string".into(),
        Type::ErrorContext => "error-context".into(),
        Type::Id(id) => {
            let def = &resolve.types[*id];
            if let Some(name) = &def.name {
                return Ok(format!("%{name}"));
            }
            match &def.kind {
                TypeDefKind::Type(ty) => text(ty)?,
                TypeDefKind::Option(ty) => format!("option<{}>", text(ty)?),
                TypeDefKind::List(ty) => format!("list<{}>", text(ty)?),
                TypeDefKind::Result(r) => match (&r.ok, &r.err) {
                    (None, None) => "result".into(),
                    (Some(ok), None) => format!("result<{}>", text(ok)?),
                    (None, Some(err)) => format!("result<_, {}>", text(err)?),
                    (Some(ok), Some(err)) => format!("result<{}, {}>", text(ok)?, text(err)?),
                },
                TypeDefKind::Tuple(t) => {
                    let parts = t.types.iter().map(text).collect::<Result<Vec<_>, _>>()?;
                    format!("tuple<{}>", parts.join(", "))
                }
                TypeDefKind::Stream(Some(ty)) => format!("stream<{}>", text(ty)?),
                TypeDefKind::Future(Some(ty)) => format!("future<{}>", text(ty)?),
                TypeDefKind::Handle(wit_parser::Handle::Own(id)) => text(&Type::Id(*id))?,
                TypeDefKind::Handle(wit_parser::Handle::Borrow(id)) => {
                    format!("borrow<{}>", text(&Type::Id(*id))?)
                }
                kind => return Err(format!("Squire modules cannot use {} types yet", kind.as_str())),
            }
        }
    })
}

/// A package file's world, made from its exports ([`crate::export`]).
pub struct PackageFile {
    pub resolve: Resolve,
    pub world: wit_parser::WorldId,
    pub desc: Descriptor,
    pub names: CoreNames,
    /// The WIT package its `interface` and `provide Name` blocks make, as
    /// `squire-mkimage wit` writes it, with `path` (the file's) in its
    /// header; none if it has none of those.
    pub wit: Option<String>,
}

/// The world of a package file `source` (at `path`, for the generated
/// WIT's header), from the WIT `resolve` holds, which must not hold the
/// package it defines (see [`load_wits_for`]).
pub fn package_file(source: impl Into<Source>, path: &str, resolve: Resolve) -> Result<PackageFile, String> {
    let source = source.into();
    package_file_in(&source, path, resolve, true).map_err(|e| source.locate(e))
}

/// The resources of the interfaces that `uses` name, for
/// [`crate::export::wit`].
fn used_resources(resolve: &Resolve, uses: &[Use]) -> Result<crate::export::Used, String> {
    let mut used = HashMap::new();
    for one in uses.iter().filter(|one| !one.every) {
        let at = |e: String| format!("line {}: {e}", one.line);
        let id = package(resolve, &one.package, one.version.as_deref()).map_err(at)?;
        let name = &resolve.packages[id].name;
        let version = name.version.as_ref().map(|v| format!("@{v}")).unwrap_or_default();
        for (wanted, alias) in &one.interfaces {
            let (wit, iface) = interface(resolve, id, &type_name(wanted)).map_err(at)?;
            let path = format!("{}:{}/{wit}{version}", name.namespace, name.name);
            let types = resolve.interfaces[iface].types.iter();
            let resources = types.filter(|(_, t)| matches!(resolve.types[**t].kind, TypeDefKind::Resource));
            let here = alias.clone().unwrap_or_else(|| type_name(wanted));
            let named = |resource: &str| format!("{here}.{}", type_name(resource));
            used.extend(resources.map(|(resource, _)| (named(resource), path.clone())));
        }
    }
    Ok(used)
}

/// [`package_file`]; without `check`, the file's code is not checked to see
/// which exports suspend (they are taken not to), so that
/// [`diagnostics`] finds every error in it.
fn package_file_in(
    source: &Source,
    path: &str,
    resolve: Resolve,
    check: bool,
) -> Result<PackageFile, String> {
    let (read, program) = source.read(&HashSet::new()).map_err(Wrong::message)?;
    let (Header::Package(package, uses), Some(exports)) = (&read.header, read.exports) else {
        return Err("this is no package file: nothing in it is a provide or interface block".into());
    };
    let console = source.prints()?;
    use crate::export::Kind;
    // What `provide squire:hw/Rng` blocks serve: `squire:hw/rng@0.1.0`.
    let mut served = HashMap::new();
    for block in &exports.interfaces {
        let Kind::Serves(one) = &block.kind else { continue };
        let at = |e: String| format!("line {}: {e}", block.line);
        if one.package == package.name {
            return Err(at(format!(
                "{} is this package's own: serve it with provide {} {{ ... }}",
                one.path(&one.interfaces[0].0),
                block.name
            )));
        }
        let id = self::package(&resolve, &one.package, one.version.as_deref()).map_err(at)?;
        let (wit, _) = interface(&resolve, id, &type_name(&one.interfaces[0].0)).map_err(at)?;
        let name = &resolve.packages[id].name;
        let version = name.version.as_ref().map(|v| format!("@{v}")).unwrap_or_default();
        served.insert(
            block.name.clone(),
            format!("{}:{}/{wit}{version}", name.namespace, name.name),
        );
    }
    let used = used_resources(&resolve, uses)?;
    let make = |suspends: &dyn Fn(&str) -> bool| -> Result<PackageFile, String> {
        let mut resolve = resolve.clone();
        let wit = crate::export::wit(package, &exports, &used, &program, suspends, path)?;
        if let Some(wit) = &wit {
            resolve
                .push_str(format!("{path} (generated WIT)"), wit)
                .map_err(|e| format!("the WIT made from {path}: {e:#}\n{wit}"))?;
        }
        let exported = exports
            .interfaces
            .iter()
            .filter(|i| i.served())
            .map(|i| match served.get(&i.name) {
                Some(path) => Ok(path.clone()),
                None => Ok(format!(
                    "{}/{}@{}",
                    package.name,
                    crate::export::wit_name(&i.name)?,
                    package.version
                )),
            })
            .collect::<Result<_, String>>()?;
        let (world, aliases) = file_world(
            &mut resolve,
            uses,
            Base::Package {
                console,
                runs: runs(&program),
                exports: exported,
            },
        )?;
        let (mut desc, names) = describe_as(&resolve, world, source.clone(), &aliases, true)?;
        desc.defined = exports.types().map(|(ty, _)| ty.to_string()).collect();
        let contracts = exports.interfaces.iter().filter(|b| b.generated());
        desc.contracts = contracts.map(|b| b.name.clone()).collect();
        for block in exports.interfaces.iter().filter(|b| !b.served()) {
            let functions = block.fns.iter().map(|(f, _)| format!("{}.{f}", block.name));
            let methods = block.methods.iter().map(|(ty, f, _)| format!("{ty}.{f}"));
            desc.described.extend(functions.chain(methods));
        }
        // A provide block for another package's interface has its functions
        // and resources, no more.
        for block in exports.interfaces.iter().filter(|b| served.contains_key(&b.name)) {
            let funcs = || {
                desc.exports.iter().filter(|func| {
                    func.interface.as_deref().map(type_name).as_deref() == Some(block.name.as_str())
                })
            };
            let unknown = |line: u32, what: String| {
                Err(format!(
                    "line {line}: {} has no {what}: a provide block for it defines what its contract has",
                    block.name
                ))
            };
            for (f, line) in &block.fns {
                if !funcs().any(|func| func.kind == FuncKind::Free && func.name == *f) {
                    return unknown(*line, format!("function {f}"));
                }
            }
            let module = format!("[export]{}", served[&block.name]);
            let resources: Vec<&str> = names
                .resources
                .iter()
                .filter(|r| r.module == module)
                .map(|r| desc.types[r.index as usize].name())
                .collect();
            for resource in &resources {
                if !block.types.iter().any(|(ty, _)| ty == resource) {
                    return Err(format!(
                        "line {}: {} hands out a {short}, so its provide block has to say what one is: class {short} {{ ... }}, or resource {short} {{ ... }}",
                        block.line,
                        block.name,
                        short = short_name(resource)
                    ));
                }
            }
            for (ty, line) in &block.types {
                if !resources.contains(&ty.as_str()) {
                    return unknown(*line, format!("resource {}", short_name(ty)));
                }
            }
            for (ty, f, line) in &block.methods {
                let full = format!("{ty}.{f}");
                // A resource's own drop is not the contract's.
                let its_drop = f == "drop"
                    && program.stmts.iter().any(|s| {
                        matches!(&s.kind, StmtKind::Type(def)
                            if *def.name == **ty && matches!(def.body, TypeBody::Resource(_)))
                    });
                if !its_drop && !funcs().any(|func| func.squire_name(&desc) == full) {
                    return unknown(*line, format!("function {}.{f}", short_name(ty)));
                }
            }
        }
        Ok(PackageFile {
            resolve,
            world,
            desc,
            names,
            wit,
        })
    };
    let first = make(&|_| false)?;
    // An exported function that can suspend is an `async func`.
    let globals: Vec<String> = first
        .desc
        .exports
        .iter()
        .map(|f| first.desc.export_name(f))
        .collect();
    let suspending = match check {
        true => crate::module::suspends(&first.desc, &globals)?,
        false => vec![false; globals.len()],
    };
    let file = match suspending.iter().any(|s| *s) {
        false => first,
        true => {
            let mut file = make(&|name| globals.iter().zip(&suspending).any(|(g, s)| *s && g == name))?;
            // Which exports are async says nothing about its code.
            file.desc.known = first.desc.known;
            file
        }
    };
    unused(source, &file.resolve, &file.desc)?;
    Ok(file)
}

/// Every WIT file in each of `paths` (as [`load_wits`]), but for those
/// `squire-mkimage wit` generated for the package `skip` (`squire:todo`),
/// which a package file's own build makes again.
pub fn load_wits_for(paths: &[&Path], skip: Option<&str>) -> Result<(Resolve, Vec<PackageId>), String> {
    load(paths, skip)
}

/// Check a file's `use` lines against what it calls: an error for a
/// line the file calls nothing of (a file asks for no more than it
/// needs), and for a call of an interface the file does not use, saying
/// which line to add.
fn unused(source: &Source, resolve: &Resolve, desc: &Descriptor) -> Result<(), String> {
    let limits = source.has_limits()?;
    source
        .calls()?
        .iter()
        .try_for_each(|file| unused_in(file, resolve, desc, limits))
}

fn unused_in(file: &Asks, resolve: &Resolve, desc: &Descriptor, has_limits: bool) -> Result<(), String> {
    // What only a test calls, the component does not need.
    let called = |ty: &str| file.mentions.iter().any(|m| !m.tested && *m.of == *ty);
    // But for types of the other interfaces it uses, which come along anyway: a fake of
    // those needs their names.
    let known = |one: &Use, name: &str| {
        let path = format!("{}/{name}", one.package);
        let mut all = resolve.interfaces.iter().map(|(id, _)| id);
        all.find(|id| {
            resolve
                .id_of(*id)
                .is_some_and(|i| i.split('@').next() == Some(&*path))
        })
    };
    let used = || {
        file.uses
            .iter()
            .flat_map(|one| one.interfaces.iter().filter_map(|(name, _)| known(one, name)))
    };
    let faked = |ty: &str, id: Option<InterfaceId>| {
        file.mentions.iter().any(|m| *m.of == *ty)
            && id.is_some_and(|id| with_deps(resolve, used().filter(|other| *other != id)).contains(&id))
    };
    for one in &file.uses {
        for (name, alias) in &one.interfaces {
            let ty = alias.clone().unwrap_or_else(|| type_name(name));
            // Time limits wait with the clock's timer, by whatever name.
            let limits = has_limits && one.path(name) == "squire:clock/Timer";
            if !called(&ty) && !limits && !faked(&ty, known(one, name)) {
                return Err(format!(
                    "line {}: the file uses {} but never calls it ({ty}.name(...)): take the use line out, so the file asks only for what it needs",
                    one.line,
                    one.path(name)
                ));
            }
        }
    }
    // `Todos.add(...)` where `Todos` is no type of the file's, nor of its
    // world, but an interface it could use.
    let imported: Vec<String> = desc
        .imports
        .iter()
        .filter_map(|f| f.interface.as_deref().map(type_name))
        .chain(desc.types.iter().map(|t| t.name().to_string()))
        .chain(file.taken.iter().map(|(_, name)| name.clone()))
        .chain(
            file.uses
                .iter()
                .flat_map(|one| &one.interfaces)
                .map(|(name, alias)| alias.clone().unwrap_or_else(|| type_name(name))),
        )
        .collect();
    for Mention {
        of: ty, line, name, ..
    } in &file.mentions
    {
        // The checker says when a limit lacks its timer.
        if **name == *crate::package::LIMITS {
            continue;
        }
        if imported.iter().any(|i| **i == **ty) || file.defined.iter().any(|d| d.is_type && d.name == *ty) {
            continue;
        }
        let mut could: Vec<String> = resolve
            .interfaces
            .iter()
            .filter(|(_, i)| i.name.as_deref().is_some_and(|n| type_name(n) == **ty))
            .filter_map(|(_, i)| {
                let p = &resolve.packages[i.package?].name;
                let name = i.name.as_deref()?;
                (p.namespace != "squire-build")
                    .then(|| format!("use {}:{}/{}", p.namespace, p.name, type_name(name)))
            })
            .collect();
        could.sort();
        could.dedup();
        if !could.is_empty() {
            return Err(format!(
                "line {}: {ty} is an interface the file does not use: add `{}` at the top of the file",
                line,
                could.join("` or `")
            ));
        }
    }
    Ok(())
}

/// Compile the Squire file `source` to a component of the world it names
/// (from the WIT files in `wit_dir`), as a release build.
pub fn component(source: impl Into<Source>, wit_dir: &Path) -> Result<Vec<u8>, String> {
    component_as(source, wit_dir, Profile::Release)
}

/// [`component`], as the build that `profile` says.
pub fn component_as(source: impl Into<Source>, wit_dir: &Path, profile: Profile) -> Result<Vec<u8>, String> {
    let source = source.into();
    let (resolve, packages) = load_wits_for(&[wit_dir], own_package(&source)?.as_deref())?;
    compiled_in(source, resolve, &packages, profile)
}

/// Compile the Squire file `source` to a component of its world, from
/// the WIT `resolve` holds (see [`world_in`]), as a release build.
pub fn component_in(
    source: impl Into<Source>,
    resolve: Resolve,
    packages: &[PackageId],
) -> Result<Vec<u8>, String> {
    compiled_in(source, resolve, packages, Profile::Release)
}

fn compiled_in(
    source: impl Into<Source>,
    resolve: Resolve,
    packages: &[PackageId],
    profile: Profile,
) -> Result<Vec<u8>, String> {
    let (resolve, world, desc, names) = world_in(source, resolve, packages)?;
    let core = crate::compile::world_module(&desc, &names, profile).map_err(|e| desc.source.locate(e))?;
    componentize(core, &resolve, world)
}

/// A core module of `world` as a component, which says what it can do
/// without.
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
    let mut component = wit_component::ComponentEncoder::default()
        .module(&core)
        .and_then(|encoder| encoder.validate(true).encode())
        .map_err(|e| format!("making a component: {e:#}"))?;
    let imports = resolve.worlds[world].imports.iter();
    let optional: Vec<String> = imports
        .filter(|(_, item)| is_optional(item))
        .map(|(key, _)| resolve.name_world_key(key))
        .collect();
    squire_optional::add(&mut component, optional.iter().map(String::as_str));
    Ok(component)
}

/// Every WIT file in each of `paths`, each a folder of them or a WIT
/// file: each is a package, pushed once the packages it uses are in.
pub fn load_wits(paths: &[&Path]) -> Result<(Resolve, Vec<wit_parser::PackageId>), String> {
    load(paths, None)
}

fn load(paths: &[&Path], skip: Option<&str>) -> Result<(Resolve, Vec<wit_parser::PackageId>), String> {
    let mut pending = Vec::new();
    for path in paths {
        if !path.is_dir() {
            pending.push(path.to_path_buf());
            continue;
        }
        let entries = fs::read_dir(path)
            .and_then(|entries| {
                entries
                    .map(|entry| entry.map(|e| e.path()))
                    .collect::<Result<Vec<_>, _>>()
            })
            .map_err(|e| format!("reading {}: {e}", path.display()))?;
        pending.extend(entries);
    }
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
    if let Some(skip) = skip {
        // Generated files say so on their first line (`crate::export::wit`).
        pending.retain(|p| {
            let text = fs::read_to_string(p).unwrap_or_default();
            !(text.starts_with(crate::export::GENERATED)
                && text.lines().any(|l| {
                    l.strip_prefix("package ").is_some_and(|rest| {
                        rest.starts_with(&format!("{skip}@")) || rest == format!("{skip};")
                    })
                }))
        });
    }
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
            // Without the skipped package, the files that use it (or use
            // those) cannot load; a package file needs none of them.
            if skip.is_some() {
                break;
            }
            return Err(last_error.unwrap_or_default());
        }
    }
    Ok((resolve, packages))
}

/// The world in Squire's terms.
pub fn describe(
    resolve: &Resolve,
    world_id: wit_parser::WorldId,
    source: Source,
) -> Result<(Descriptor, CoreNames), String> {
    describe_as(resolve, world_id, source, &HashMap::new(), false)
}

/// The interfaces that the program in `source` asks why they are missing,
/// `Clock.why_missing()`.
fn asks_why(source: &Source) -> Result<HashSet<String>, String> {
    let files = source.calls()?;
    let mentions = files.iter().flat_map(|file| &file.mentions);
    Ok(mentions
        .filter(|m| !m.tested && &*m.name == WHY_MISSING)
        .map(|m| m.of.to_string())
        .collect())
}

/// The world in Squire's terms, each interface in `aliases` going by the
/// type name it gives; for a `package_file`, whose exports are static
/// functions of their interfaces (`Todos.add`).
pub fn describe_as(
    resolve: &Resolve,
    world_id: wit_parser::WorldId,
    source: Source,
    aliases: &HashMap<InterfaceId, String>,
    package_file: bool,
) -> Result<(Descriptor, CoreNames), String> {
    let (desc, names, _) = describe_types(resolve, world_id, source, aliases, package_file)?;
    Ok((desc, names))
}

/// [`describe_as`], with the WIT type that each of [`Descriptor::types`] is, by
/// its index there.
fn describe_types(
    resolve: &Resolve,
    world_id: wit_parser::WorldId,
    source: Source,
    aliases: &HashMap<InterfaceId, String>,
    package_file: bool,
) -> Result<(Descriptor, CoreNames, HashMap<u32, TypeId>), String> {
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
        names: InterfaceNames::new(resolve, world, aliases, package_file)?,
        defs: Vec::new(),
        ids: HashMap::new(),
        exported_interfaces: exported_interfaces.clone(),
        streams: Vec::new(),
        stream_ids: Vec::new(),
    };
    let mut desc = Descriptor {
        source,
        package_file,
        ..Descriptor::default()
    };
    let mut names = CoreNames::default();
    // The interfaces that it uses with `use every`. Such an interface comes
    // itself only for its types and their methods: its functions are those of
    // each provider.
    let every: HashSet<&str> = world
        .imports
        .values()
        .filter_map(|item| match item {
            WorldItem::Interface { external_id, .. } => external_id.as_deref()?.strip_prefix(EVERY),
            _ => None,
        })
        .collect();
    // What a file asks of its links, and which interfaces it asks why they are
    // missing: only then does it have the type of the answer.
    let mut imported = world.imports.iter().filter_map(|(key, item)| match item {
        WorldItem::Interface { id, .. } => Some((resolve.name_world_key(key), *id)),
        _ => None,
    });
    let link = imported.find(|(name, _)| name.split('@').next() == Some(LINK));
    let asks_why = match &link {
        Some(_) => asks_why(&desc.source)?,
        None => HashSet::new(),
    };
    for (imports, items) in [(true, &world.imports), (false, &world.exports)] {
        for (key, item) in items {
            let (interface, funcs, iface_id): (Option<String>, Vec<&wit_parser::Function>, _) = match item {
                WorldItem::Interface { id, .. } => {
                    let iface = &resolve.interfaces[*id];
                    let name = match key {
                        WorldKey::Name(name) => name.clone(),
                        // A file can use what it serves, by another name.
                        WorldKey::Interface(_) => match aliases.get(id).filter(|_| imports) {
                            Some(alias) => alias.clone(),
                            None => iface.name.clone().ok_or("an anonymous interface")?,
                        },
                    };
                    (Some(name), iface.functions.values().collect(), Some(*id))
                }
                WorldItem::Function(f) => (None, vec![f], None),
                // Types come along with the functions that use them.
                WorldItem::Type { .. } => continue,
            };
            let of_every = imports && every.contains(resolve.name_world_key(key).as_str());
            let funcs: Vec<_> = funcs
                .into_iter()
                .filter(|f| {
                    !of_every || matches!(f.kind, FunctionKind::Method(_) | FunctionKind::AsyncMethod(_))
                })
                .collect();
            if imports
                && let Some(id) = iface_id
                && exported_interfaces.contains(&id)
            {
                let iface = &resolve.interfaces[id];
                let used_as = interface.as_deref().map(type_name);
                let shown = used_as.as_deref().unwrap_or("an interface");
                let is_resource = |t: &TypeId| matches!(resolve.types[*t].kind, TypeDefKind::Resource);
                if iface.types.values().any(is_resource) {
                    return Err(format!(
                        "the world imports and exports {shown}: Squire cannot tell their resources apart yet"
                    ));
                }
                if !of_every && used_as == iface.name.as_deref().map(type_name) {
                    return Err(format!(
                        "the world imports and exports {shown}: give the one it uses another name, as in `use .. as Other`"
                    ));
                }
            }
            let module = match item {
                WorldItem::Interface { .. } => resolve.name_world_key(key),
                _ => "$root".to_string(),
            };
            // The top-level code's export: not the file's to define.
            if !imports && module.split('@').next() == Some(crate::module::LIFECYCLE) {
                names.lifecycle = Some(format!("{module}#start"));
                continue;
            }
            // What `available Clock` asks: not the file's to call.
            if imports && module.split('@').next() == Some(LINK) {
                continue;
            }
            let interface = interface.as_deref().map(value_name).transpose()?;
            if imports && !is_optional(item) && !of_every && module.split('@').next() == Some(TIMER) {
                desc.timer.clone_from(&interface);
            }
            if imports
                && is_optional(item)
                && let Some(name) = &interface
                && funcs
                    .iter()
                    .any(|f| !matches!(f.kind, FunctionKind::Method(_) | FunctionKind::AsyncMethod(_)))
                && let Some((link, link_id)) = &link
            {
                desc.optional.push((name.clone(), module.clone()));
                let mut asks = vec![(AVAILABLE, "is-available", AbiType::Bool)];
                let own = funcs.iter().any(|f| f.name == "why-missing");
                if !own && asks_why.contains(&type_name(name)) {
                    let why = &resolve.interfaces[*link_id].functions["why-missing"];
                    let why = why.result.as_ref().ok_or("why-missing gives no reason")?;
                    asks.push((WHY_MISSING, "why-missing", types.abi(why)?));
                }
                for (name, wit_name, result) in asks {
                    desc.imports.push(Func {
                        interface: interface.clone(),
                        name: name.into(),
                        params: vec![AbiType::String],
                        names: vec!["name".into()],
                        notes: Notes::default(),
                        result: Some(result),
                        kind: FuncKind::Link,
                        is_async: false,
                    });
                    names.imports.push((link.clone(), wit_name.into()));
                }
            }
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
                            names: vec!["self".into()],
                            notes: Notes::default(),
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
                let param_names: Vec<String> = f
                    .params
                    .iter()
                    .enumerate()
                    .map(|(i, p)| match kind {
                        FuncKind::Method(_) if i == 0 => "self".into(),
                        _ => param_name(&p.name),
                    })
                    .collect();
                let docs = f.docs.contents.as_deref().unwrap_or_default();
                let params: Vec<AbiType> = f
                    .params
                    .iter()
                    .map(|p| types.abi(&p.ty))
                    .collect::<Result<_, _>>()?;
                let notes = Notes::read(docs, &param_names, &params, &types.defs)
                    .map_err(|e| format!("{}: {e}", f.name))?;
                let func = Func {
                    interface: interface.clone(),
                    name,
                    params,
                    names: param_names,
                    notes,
                    result: f.result.as_ref().map(|t| types.abi(t)).transpose()?,
                    kind,
                    is_async: matches!(
                        f.kind,
                        FunctionKind::AsyncFreestanding
                            | FunctionKind::AsyncMethod(_)
                            | FunctionKind::AsyncStatic(_)
                    ),
                };
                // Each kind of stream it passes first: the intrinsics for
                // those are named after a function that does.
                let found = f.find_futures_and_streams(resolve);
                for (stream, future) in types.stream_ids.drain(..) {
                    let place = |id| found.iter().position(|t| *t == id);
                    names.streams.push(StreamNames {
                        module: if imports {
                            module.clone()
                        } else {
                            format!("[export]{module}")
                        },
                        func: f.name.clone(),
                        stream: place(stream).ok_or("a stream that its function does not pass")?,
                        future: place(future).ok_or("a future that its function does not pass")?,
                    });
                }
                if imports {
                    desc.imports.push(func);
                    names.imports.push((module.clone(), f.name.clone()));
                } else {
                    // A file defines each export once, by its name in
                    // Squire: a package file's are named after their interface.
                    desc.types = types.defs.clone();
                    let squire = desc.export_name(&func);
                    if desc.exports.iter().any(|e| desc.export_name(e) == squire) {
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
    for (other, id) in &types.names.others {
        for ty in resolve.interfaces[*id].types.values() {
            if let Some(index) = types.ids.get(ty) {
                let name = types.defs[*index as usize].name();
                desc.aliases
                    .push((format!("{other}.{}", short_name(name)), name.to_string()));
            }
        }
    }
    desc.types = types.defs;
    desc.streams = types.streams;
    note_case_fields(&mut desc.types);
    let ids = types.ids.into_iter().map(|(id, index)| (index, id));
    Ok((desc, names, ids.collect()))
}

/// WIT types to [`AbiType`]s, each record, variant and resource once.
struct Types<'a> {
    resolve: &'a Resolve,
    names: InterfaceNames,
    defs: Vec<TypeDef>,
    ids: HashMap<TypeId, u32>,
    /// The interfaces the world exports: a resource defined in one is
    /// the file's.
    exported_interfaces: Vec<InterfaceId>,
    /// The kinds of streams ([`Descriptor::streams`]), and the types of the
    /// stream and the future of those found since it was last emptied.
    streams: Vec<Option<AbiType>>,
    stream_ids: Vec<(TypeId, TypeId)>,
}

/// What a file calls the interfaces of its world, whose types it names after
/// them: `Todos.Item`.
#[derive(Default)]
struct InterfaceNames {
    names: HashMap<InterfaceId, String>,
    /// The other names of those that it has twice: imported by two names, or
    /// imported and served.
    others: Vec<(String, InterfaceId)>,
}

impl InterfaceNames {
    /// Those of `world`: what the file's lines and blocks say, `aliases` among
    /// them, and for the others, which only bring types that those have in
    /// them, their own.
    ///
    /// The types of an interface that a file with a `world` line exports have no
    /// interface's name, as the file defines them outside any block.
    fn new(
        resolve: &Resolve,
        world: &wit_parser::World,
        aliases: &HashMap<InterfaceId, String>,
        package_file: bool,
    ) -> Result<InterfaceNames, String> {
        let mut all = InterfaceNames::default();
        // One that needs no `use` line has its name last.
        let mut unsaid = Vec::new();
        for (key, item) in &world.imports {
            let WorldItem::Interface { id, external_id, .. } = item else {
                continue;
            };
            let every = external_id.as_deref().and_then(|id| id.strip_prefix(EVERY));
            match (key, every, aliases.get(id)) {
                (WorldKey::Name(name), Some(path), _) => {
                    let mut interfaces = resolve.interfaces.iter().map(|(id, _)| id);
                    let of = interfaces.find(|id| resolve.id_of(*id).as_deref() == Some(path));
                    all.add(of.ok_or("providers of an unknown interface")?, type_name(name));
                }
                (WorldKey::Name(name), None, _) => all.add(*id, type_name(name)),
                (_, _, Some(alias)) => all.add(*id, type_name(alias)),
                _ => unsaid.push(*id),
            }
        }
        let exports = world.exports.values().filter_map(|item| match item {
            WorldItem::Interface { id, .. } if package_file => Some(*id),
            _ => None,
        });
        let own_name =
            |id: InterfaceId| type_name(resolve.interfaces[id].name.as_deref().unwrap_or_default());
        for id in exports {
            all.add(id, own_name(id));
        }
        for id in unsaid {
            if all.names.contains_key(&id) {
                continue;
            }
            // Two packages can have one of a name.
            let mut name = own_name(id);
            if all.has(&name)
                && let Some(package) = resolve.interfaces[id].package
            {
                let package = &resolve.packages[package].name;
                name = format!(
                    "{}{}{name}",
                    type_name(&package.namespace),
                    type_name(&package.name)
                );
            }
            while all.has(&name) {
                name.push('X');
            }
            all.add(id, name);
        }
        Ok(all)
    }

    fn has(&self, name: &str) -> bool {
        self.names.values().any(|n| n == name) || self.others.iter().any(|(n, _)| n == name)
    }

    fn add(&mut self, id: InterfaceId, name: String) {
        match self.names.get(&id) {
            None => _ = self.names.insert(id, name),
            Some(known) if *known == name => {}
            Some(_) => self.others.push((name, id)),
        }
    }

    /// The Squire name of the type `def`: `Todos.Item`.
    fn of_type(&self, resolve: &Resolve, def: &wit_parser::TypeDef) -> Option<String> {
        let name = type_name(def.name.as_deref()?);
        let wit_parser::TypeOwner::Interface(id) = def.owner else {
            return Some(name);
        };
        // What says why an import is missing, which no line uses.
        if resolve
            .id_of(id)
            .is_some_and(|id| id.split('@').next() == Some(LINK))
        {
            return Some(name);
        }
        Some(match self.names.get(&id) {
            Some(interface) => format!("{interface}.{name}"),
            None => name,
        })
    }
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
        let name = self
            .names
            .of_type(self.resolve, def)
            .ok_or("a resource with no name")?;
        let imported = match def.owner {
            wit_parser::TypeOwner::Interface(i) => !self.exported_interfaces.contains(&i),
            _ => return Err(format!("{name}: Squire uses only resources of interfaces")),
        };
        let index = self.defs.len() as u32;
        self.defs.push(TypeDef::Resource { name, imported });
        self.ids.insert(id, index);
        Ok(index)
    }

    /// What `ty` is, whatever other names it has.
    fn plain(&self, ty: &Type) -> Option<(TypeId, &TypeDefKind)> {
        let Type::Id(mut id) = *ty else {
            return None;
        };
        while let TypeDefKind::Type(Type::Id(of)) = &self.resolve.types[id].kind {
            id = *of;
        }
        Some((id, &self.resolve.types[id].kind))
    }

    /// The Stream that a tuple of `parts` is, if it is one.
    fn stream(&mut self, parts: &[Type]) -> Result<Option<AbiType>, String> {
        let [stream, future] = parts else {
            return Ok(None);
        };
        let (
            Some((stream, TypeDefKind::Stream(Some(Type::U8)))),
            Some((future, TypeDefKind::Future(Some(end)))),
        ) = (self.plain(stream), self.plain(future))
        else {
            return Ok(None);
        };
        let Some((_, TypeDefKind::Result(wit_parser::Result_ { ok: None, err }))) = self.plain(end) else {
            return Ok(None);
        };
        let err = *err;
        let error = err.as_ref().map(|t| self.abi(t)).transpose()?;
        let index = match self.streams.iter().position(|e| *e == error) {
            Some(index) => index,
            None => {
                self.streams.push(error);
                self.stream_ids.push((stream, future));
                self.streams.len() - 1
            }
        };
        Ok(Some(AbiType::Stream(index as u32)))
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
                let name = self.names.of_type(self.resolve, def);
                let name = || name.ok_or("a type with no name");
                let new = match &def.kind {
                    TypeDefKind::Type(t) => return self.abi(t),
                    TypeDefKind::Option(t) => return Ok(AbiType::Option(Box::new(self.abi(t)?))),
                    TypeDefKind::List(t) => return Ok(AbiType::List(Box::new(self.abi(t)?))),
                    TypeDefKind::Result(r) => {
                        let ok = r.ok.as_ref().map(|t| self.abi(t).map(Box::new)).transpose()?;
                        let err = r.err.as_ref().map(|t| self.abi(t).map(Box::new)).transpose()?;
                        return Ok(AbiType::Result(ok, err));
                    }
                    TypeDefKind::Tuple(t) if let Some(stream) = self.stream(&t.types)? => return Ok(stream),
                    TypeDefKind::Tuple(t) if t.types.len() < 2 => {
                        return Err("a Squire tuple has two parts or more, so Squire modules cannot use WIT's shorter ones".into());
                    }
                    TypeDefKind::Tuple(t) => {
                        let parts = t.types.iter().map(|t| self.abi(t));
                        return Ok(AbiType::Tuple(parts.collect::<Result<_, _>>()?));
                    }
                    TypeDefKind::Record(r) => TypeDef::Record {
                        name: name()?,
                        fields: r
                            .fields
                            .iter()
                            .map(|f| Ok((field_name(&f.name), self.abi(&f.ty)?)))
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
                        with_fields: vec![false; v.cases.len()],
                    },
                    TypeDefKind::Enum(e) => TypeDef::Enum {
                        name: name()?,
                        cases: e.cases.iter().map(|c| (type_name(&c.name), None)).collect(),
                        with_fields: vec![false; e.cases.len()],
                    },
                    TypeDefKind::Handle(wit_parser::Handle::Own(r)) => {
                        return Ok(AbiType::Own(self.resource(*r)?));
                    }
                    TypeDefKind::Handle(wit_parser::Handle::Borrow(r)) => {
                        return Ok(AbiType::Borrow(self.resource(*r)?));
                    }
                    TypeDefKind::Resource => return Ok(AbiType::Own(self.resource(*id)?)),
                    TypeDefKind::Stream(_) | TypeDefKind::Future(_) => {
                        return Err(format!(
                            "{}: Squire modules cannot use {} types yet, but for a Stream<Bytes, E>: a tuple<stream<u8>, future<result<_, e>>>",
                            def.name.as_deref().unwrap_or("a type"),
                            def.kind.as_str()
                        ));
                    }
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
