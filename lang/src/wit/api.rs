//! What an interface offers the Squire code that uses it: what `squire api
//! squire:net/Egress` prints. It is made from the [`Descriptor`] of a world
//! that imports the interface, as the code that the checker knows it by is
//! ([`Descriptor::preamble`]), so the two say the same. What `use every` makes
//! of the interface follows, from a world with such a line.

use super::{Base, CoreNames, describe_types, file_world, interface, load_wits, needs_id, package};
use crate::abi::{AbiType, TypeDef, case_fields};
use crate::check::{Checker, Purity};
use crate::diag::json_str;
use crate::export::GENERATED;
use crate::front::wire::{Api, Facts, Offer, OfferItem as Item};
use crate::module::{Descriptor, Func, FuncKind, Notes, Part, Use, heading, type_name};
use crate::package::Source;
use std::collections::{BTreeSet, HashMap};
use std::path::Path;
use wit_parser::{Docs, InterfaceId, PackageId, Resolve, Span, TypeDefKind, TypeId, TypeOwner, WorldKey};

/// What the interface `name` (`squire:net/Egress`, or with a version,
/// `squire:net/Egress@0.1`) offers, or which interfaces a package has
/// (`squire:net`), from the WIT files in `wit_dir`.
pub fn api(name: &str, wit_dir: &Path) -> Result<Api, String> {
    let (resolve, _) = load_wits(&[wit_dir])?;
    let (path, version) = match name.split_once('@') {
        Some((path, version)) => (path, Some(version)),
        None => (name, None),
    };
    if let Some(version) = version {
        let numbers: Vec<_> = version.split('.').map(str::parse::<u64>).collect();
        if numbers.len() > 3 || numbers.iter().any(Result::is_err) {
            return Err(format!("{version} is not a version, such as 0.1"));
        }
    }
    let Some((of, name)) = path.split_once('/') else {
        return Ok(of_package(&resolve, package(&resolve, path, version)?, version));
    };
    let (wit, iface) = interface(&resolve, package(&resolve, of, version)?, name)?;
    let line = Use {
        package: of.into(),
        version: version.map(String::from),
        interfaces: vec![(wit.into(), None)],
        external_id: needs_id(&resolve, iface).map(String::from),
        optional: false,
        every: false,
        line: 1,
    };
    of_interface(resolve, iface, &line).map_err(|e| format!("Squire code cannot use it: {e}"))
}

/// They, none of which is a block with others in it.
fn offers(items: Vec<Item>) -> Vec<Offer> {
    let inside = Vec::new;
    items
        .into_iter()
        .map(|item| Offer {
            item,
            inside: inside(),
        })
        .collect()
}

/// The `use` line of each interface that the package `id` has, for the
/// `version` that was asked for.
fn of_package(resolve: &Resolve, id: PackageId, version: Option<&str>) -> Api {
    let version = version.map_or(String::new(), |v| format!("@{v}"));
    let package = &resolve.packages[id];
    let mut items: Vec<Item> = (package.interfaces.values())
        .map(|id| {
            let iface = &resolve.interfaces[*id];
            let name = path(resolve, *id);
            let device = needs_id(resolve, *id).map(|id| format!(" for {}", json_str(id)));
            Item {
                signature: format!("use {name}{version}{}", device.unwrap_or_default()),
                // Its first paragraph says what it is.
                doc: text(&iface.docs).split("\n\n").next().unwrap_or_default().into(),
                name,
                ..item(resolve, "use", iface.span)
            }
        })
        .collect();
    items.sort_by(|a, b| a.name.cmp(&b.name));
    // A generated file starts by saying so, which is not about the package.
    let about = text(&package.docs);
    let generated = GENERATED.trim_start_matches("// ");
    Api {
        kind: "package".into(),
        package: Some(package.name.to_string()),
        about: if about.starts_with(generated) { "" } else { about }.into(),
        world: None,
        uses: Vec::new(),
        items: offers(items),
    }
}

/// The Squire path of the interface `id`: `squire:net/Egress`.
fn path(resolve: &Resolve, id: InterfaceId) -> String {
    let iface = &resolve.interfaces[id];
    let name = type_name(iface.name.as_deref().unwrap_or_default());
    match iface.package.map(|id| &resolve.packages[id].name) {
        Some(package) => format!("{}:{}/{name}", package.namespace, package.name),
        None => name,
    }
}

/// The world of a file whose only `use` line is `line`, if the checker takes
/// it.
fn world_with(
    resolve: &mut Resolve,
    line: &Use,
) -> Result<(Descriptor, CoreNames, HashMap<u32, TypeId>), String> {
    let base = Base::Package {
        console: false,
        exports: Vec::new(),
        runs: false,
    };
    let (world, aliases) = file_world(resolve, std::slice::from_ref(line), base)?;
    let (desc, names, types) = describe_types(resolve, world, Source::default(), &aliases, false)?;
    // What the checker refuses, no file can use.
    let (mut checker, _) = Checker::new();
    let known = checker.code(&desc.preamble(&[])?, 1, Some(&desc.host_waits()));
    known.map_err(|e| e.message())?;
    Ok((desc, names, types))
}

/// What the interface `id`, which `line` uses, offers.
fn of_interface(mut resolve: Resolve, id: InterfaceId, line: &Use) -> Result<Api, String> {
    let every = of_every(resolve.clone(), id, line);
    let (desc, names, types) = world_with(&mut resolve, line)?;
    let writer = Writer {
        resolve: &resolve,
        id,
        desc,
        imports: names.imports,
        types,
    };
    let items = writer.items();
    if items.is_empty() {
        return Err("it has no functions for that, and types come with the interfaces that use them".into());
    }
    let iface = &resolve.interfaces[id];
    let package = iface.package.ok_or("an interface with no package")?;
    let device = line
        .external_id
        .as_ref()
        .map(|id| format!(" for {}", json_str(id)));
    let used = format!("use {}{}", versioned(line), device.unwrap_or_default());
    Ok(Api {
        kind: "interface".into(),
        package: Some(resolve.packages[package].name.to_string()),
        about: text(&iface.docs).into(),
        world: None,
        uses: vec![used],
        items: offers(items).into_iter().chain(every).collect(),
    })
}

/// The interface that `line` uses, as it names it: `squire:net/Egress@0.1`.
fn versioned(line: &Use) -> String {
    let version = line.version.as_ref().map_or(String::new(), |v| format!("@{v}"));
    format!("{}{version}", line.path(&line.interfaces[0].0))
}

/// What a `use every` line makes of the interface `id`, which `line` uses: a
/// type whose values are its providers, and whose methods are its functions.
/// None if it has no functions of its own, but only those of its resources, or
/// if one of those is no method: nothing says which provider that would go to.
fn of_every(mut resolve: Resolve, id: InterfaceId, line: &Use) -> Option<Offer> {
    let mut functions = resolve.interfaces[id].functions.values();
    functions.find(|f| f.kind.resource().is_none())?;
    let line = Use {
        external_id: None,
        every: true,
        ..line.clone()
    };
    let (desc, names, _) = world_with(&mut resolve, &line).ok()?;
    let name = type_name(&line.interfaces[0].0);
    let iface = &resolve.interfaces[id];
    let provider = desc.types.iter().position(|def| def.name() == name)?;
    let kind = |f: &Func| (f.kind.resource() == Some(provider as u32)).then_some(f.kind);
    let imports = desc.imports.iter().zip(&names.imports);
    let methods = imports.filter(|(f, _)| kind(f).is_some_and(|kind| !matches!(kind, FuncKind::Drop(_))));
    let methods = methods.map(|(func, (_, wit))| {
        // `[method]block-device.sectors`
        let of_iface = wit
            .split_once('.')
            .and_then(|(_, name)| iface.functions.get(name));
        let doc = match (of_iface, func.name.as_str()) {
            (Some(_), _) => "",
            (None, "providers") => "Those that run now: it may have none.",
            (None, _) => "What the system calls it.",
        };
        Item {
            name: desc.import_name(func),
            doc: doc.into(),
            signature: desc.signature(func),
            facts: Some(outside(func)),
            ..item(&resolve, "fn", of_iface.map_or(iface.span, |f| f.span))
        }
    });
    let resource = Item {
        name,
        signature: heading(&desc.types[provider]),
        ..item(&resolve, "resource", iface.span)
    };
    let inside = std::iter::once(resource).chain(methods).collect();
    let used = versioned(&line);
    Some(Offer {
        item: Item {
            doc: "To use each component that provides it, and not only one: the functions are\nmethods of a provider then, and the types are the same.".into(),
            signature: format!("use every {used}"),
            name: used,
            ..item(&resolve, "use", iface.span)
        },
        inside,
    })
}

/// What is known of the function `func` of another component.
fn outside(func: &Func) -> Facts {
    Facts {
        purity: Some(Purity::NOT.into()),
        suspends: func.is_async,
        makes_iter: false,
    }
}

/// Makes the [`Item`]s of an interface.
struct Writer<'a> {
    resolve: &'a Resolve,
    id: InterfaceId,
    /// A world that imports it.
    desc: Descriptor,
    /// The key in the world and the WIT name of each of its imports.
    imports: Vec<(String, String)>,
    /// The WIT type that each of the world's types is.
    types: HashMap<u32, TypeId>,
}

impl Writer<'_> {
    /// Its types, each with its functions; its own functions; and the types
    /// of other interfaces that all those have in them.
    fn items(&self) -> Vec<Item> {
        let own = |t: u32| self.resolve.types[self.types[&t]].owner == TypeOwner::Interface(self.id);
        let free: Vec<usize> = (0..self.imports.len())
            .filter(|i| self.desc.imports[*i].kind == FuncKind::Free && self.interface_of(*i) == self.id)
            .collect();
        let mut reached = BTreeSet::new();
        for index in (0..self.desc.types.len() as u32).filter(|t| own(*t)) {
            self.reach(index, &mut reached);
        }
        for i in &free {
            self.reach_from(&self.desc.imports[*i], &mut reached);
        }
        // The named fields of an enum's case are shown there.
        let shown = reached.into_iter().filter(|t| !self.desc.only_fields(*t));
        let (mut ours, others): (Vec<u32>, Vec<u32>) = shown.partition(|t| own(*t));
        ours.sort_by_key(|t| {
            let name = self.resolve.types[self.types[t]].name.as_deref();
            let types = &self.resolve.interfaces[self.id].types;
            types.get_index_of(name.unwrap_or_default())
        });
        let mut items: Vec<Item> = ours.iter().flat_map(|t| self.of_type(*t, None)).collect();
        items.extend(free.iter().map(|i| self.function(*i)));
        for t in others {
            let from = match self.resolve.types[self.types[&t]].owner {
                TypeOwner::Interface(id) => Some(id),
                _ => None,
            };
            items.extend(self.of_type(t, from));
        }
        items
    }

    /// The interface that the world's import `index` is from.
    fn interface_of(&self, index: usize) -> InterfaceId {
        let key = &self.imports[index].0;
        let mut interfaces = self.resolve.interfaces.iter();
        let found = interfaces.find(|(id, iface)| {
            iface.name.is_some() && self.resolve.name_world_key(&WorldKey::Interface(*id)) == *key
        });
        found.expect("no import has a name of its own").0
    }

    /// Add the type `index` to `reached`, and all those in it.
    fn reach(&self, index: u32, reached: &mut BTreeSet<u32>) {
        if !reached.insert(index) {
            return;
        }
        match &self.desc.types[index as usize] {
            TypeDef::Record { fields, .. } => fields.iter().for_each(|(_, t)| self.reach_in(t, reached)),
            TypeDef::Enum { cases, .. } => {
                let held = cases.iter().filter_map(|(_, t)| t.as_ref());
                held.for_each(|t| self.reach_in(t, reached));
            }
            TypeDef::Resource { .. } => {
                let functions = self.desc.imports.iter();
                functions
                    .filter(|f| f.kind.resource() == Some(index))
                    .for_each(|f| self.reach_from(f, reached));
            }
        }
    }

    /// [`Self::reach`], for the types that `func` takes and gives.
    fn reach_from(&self, func: &Func, reached: &mut BTreeSet<u32>) {
        for ty in func.params.iter().chain(&func.result) {
            self.reach_in(ty, reached);
        }
    }

    /// [`Self::reach`], for the types that `ty` names.
    fn reach_in(&self, ty: &AbiType, reached: &mut BTreeSet<u32>) {
        self.desc.holds(ty, &mut |t| {
            match t {
                AbiType::Named(i) | AbiType::Own(i) | AbiType::Borrow(i) => self.reach(*i, reached),
                AbiType::Stream(k) => {
                    if let Some(error) = &self.desc.streams[*k as usize] {
                        self.reach_in(error, reached);
                    }
                }
                _ => {}
            }
            false
        });
    }

    /// The type `index` and its functions; `from` is its interface, if it is
    /// another one's.
    fn of_type(&self, index: u32, from: Option<InterfaceId>) -> Vec<Item> {
        let def = &self.desc.types[index as usize];
        let wit = &self.resolve.types[self.types[&index]];
        let mut doc = text(&wit.docs).to_string();
        if let Some(from) = from {
            let gap = if doc.is_empty() { "" } else { "\n\n" };
            doc.push_str(&format!("{gap}From `{}`.", path(self.resolve, from)));
        }
        let head = heading(def);
        let mut items = vec![Item {
            name: def.name().into(),
            doc,
            signature: match def {
                TypeDef::Resource { .. } => head,
                _ => definition(&head, &self.desc.parts(def), &self.docs(index)),
            },
            ..item(
                self.resolve,
                match def {
                    TypeDef::Record { .. } => "record",
                    TypeDef::Enum { .. } => "enum",
                    TypeDef::Resource { .. } => "resource",
                },
                wit.span,
            )
        }];
        let functions = self.desc.imports.iter().enumerate();
        // A resource drops itself.
        let functions =
            functions.filter(|(_, f)| f.kind.resource() == Some(index) && f.kind != FuncKind::Drop(index));
        items.extend(functions.map(|(i, _)| self.function(i)));
        items
    }

    /// The docs of each field or case of the type `index`, and of the named
    /// fields of each case.
    fn docs(&self, index: u32) -> Vec<(&str, Vec<&str>)> {
        let def = &self.desc.types[index as usize];
        let of_fields = |t: u32| match &self.resolve.types[self.types[&t]].kind {
            TypeDefKind::Record(r) => r.fields.iter().map(|f| text(&f.docs)).collect(),
            _ => Vec::new(),
        };
        let of_case = |at: usize| match def {
            TypeDef::Enum { cases, .. } if case_fields(&self.desc.types, def, at).is_some() => {
                match &cases[at].1 {
                    Some(AbiType::Named(t)) => of_fields(*t),
                    _ => Vec::new(),
                }
            }
            _ => Vec::new(),
        };
        match &self.resolve.types[self.types[&index]].kind {
            TypeDefKind::Enum(e) => e.cases.iter().map(|c| (text(&c.docs), Vec::new())).collect(),
            TypeDefKind::Variant(v) => {
                let cases = v.cases.iter().enumerate();
                cases.map(|(i, c)| (text(&c.docs), of_case(i))).collect()
            }
            _ => of_fields(index)
                .into_iter()
                .map(|doc| (doc, Vec::new()))
                .collect(),
        }
    }

    /// The world's import `index`.
    fn function(&self, index: usize) -> Item {
        let func = &self.desc.imports[index];
        let iface = &self.resolve.interfaces[self.interface_of(index)];
        let wit = &iface.functions[&self.imports[index].1];
        Item {
            name: self.desc.import_name(func),
            doc: Notes::removed(text(&wit.docs)),
            signature: self.desc.signature(func),
            facts: Some(outside(func)),
            ..item(self.resolve, "fn", wit.span)
        }
    }
}

/// An item that is at `span`, with nothing said of it yet.
fn item(resolve: &Resolve, kind: &'static str, span: Span) -> Item {
    // `wit/clock.wit:7:3`
    let place = resolve.source_map.render_location(span);
    let mut parts = place.rsplitn(3, ':').skip(1);
    let line = parts.next().and_then(|line| line.parse().ok());
    Item {
        kind: kind.into(),
        name: String::new(),
        doc: String::new(),
        signature: String::new(),
        file: parts.next().unwrap_or_default().into(),
        line: line.unwrap_or_default(),
        facts: None,
        contracts: Vec::new(),
    }
}

fn text(docs: &Docs) -> &str {
    docs.contents.as_deref().unwrap_or_default().trim_end()
}

/// `text` as the lines of a doc comment.
fn commented(text: &str, indent: &str) -> String {
    let line = |line: &str| match line.is_empty() {
        true => format!("{indent}///\n"),
        false => format!("{indent}/// {line}\n"),
    };
    text.split('\n').map(line).collect()
}

/// The longest definition that is on one line.
const LINE: usize = 80;

/// A definition that starts with `head` and has `parts`, whose documentation
/// is `docs`: on one line if it is short and has none.
fn definition(head: &str, parts: &[Part], docs: &[(&str, Vec<&str>)]) -> String {
    let undocumented = |docs: &[&str]| docs.iter().all(|doc| doc.is_empty());
    let inside: Vec<String> = parts.iter().map(Part::text).collect();
    let line = format!("{head} {{ {} }}", inside.join(", "));
    let plain = docs
        .iter()
        .all(|(doc, fields)| doc.is_empty() && undocumented(fields));
    if plain && line.len() <= LINE {
        return line;
    }
    let mut out = format!("{head} {{\n");
    for (part, (doc, field_docs)) in parts.iter().zip(docs) {
        comment(&mut out, doc, "    ");
        if undocumented(field_docs) {
            out.push_str(&format!("    {},\n", part.text()));
            continue;
        }
        out.push_str(&format!("    {} {{\n", part.text));
        for (field, doc) in part.fields.iter().zip(field_docs) {
            comment(&mut out, doc, "        ");
            out.push_str(&format!("        {field},\n"));
        }
        out.push_str("    },\n");
    }
    out + "}"
}

fn comment(out: &mut String, doc: &str, indent: &str) {
    if !doc.is_empty() {
        out.push_str(&commented(doc, indent));
    }
}

#[cfg(test)]
mod tests {
    use super::super::describe_as;
    use super::*;
    use crate::check::Global;
    use std::path::PathBuf;

    fn wit() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../wit")
    }

    /// What `name` is called with, to compare: its type, and what a call says
    /// of its parameters.
    fn called(checker: &Checker, name: &str) -> String {
        let global: &Global = checker.globals().get(name).unwrap_or_else(|| panic!("no {name}"));
        let def = checker.defs.function(name).expect("a function");
        let params = def.params.iter().map(|p| {
            let default = p.default.as_ref().and_then(|d| d.constant());
            let default = default.map(|d| crate::ast::Constant(&d).to_string());
            (p.name.to_string(), p.own, default)
        });
        let params: Vec<_> = params.collect();
        format!(
            "{} static: {} {params:?} {:?}",
            global.scheme, global.static_fn, def.symmetric
        )
    }

    /// Check that `api` defines what the checker knows in a file with its
    /// `use` line, and with its `use every` line, if it has one.
    fn is_what_the_checker_uses(api: &Api, resolve: &Resolve) {
        let (every, plain): (Vec<&Offer>, Vec<_>) = api.items.iter().partition(|one| one.item.kind == "use");
        let plain: Vec<&Item> = plain.into_iter().map(|one| &one.item).collect();
        for one in every {
            // The types are the same, but the interface has no functions.
            let of = type_name(api.uses[0].rsplit('/').next().unwrap());
            let free = |name: &str| name.rsplit_once('.').is_some_and(|(owner, _)| owner == of);
            let types = plain
                .iter()
                .copied()
                .filter(|item| item.kind != "fn" || !free(&item.name));
            defines(
                &one.item.signature,
                &types.chain(&one.inside).collect::<Vec<_>>(),
                resolve,
            );
        }
        defines(&api.uses[0], &plain, resolve);
    }

    /// Check that the text of `items` defines what the checker knows in a file
    /// with the `use` line `line`, and that it has every function of the
    /// interface.
    fn defines(line: &str, items: &[&Item], resolve: &Resolve) {
        let source = format!("{line}\nfn run(_args: List<Str>) -> Result<Nil, Str> {{ Ok(nil) }}\n");
        let source = Source::from(source);
        let mut resolve = resolve.clone();
        let header = source.header().unwrap();
        let (world, aliases) = file_world(&mut resolve, header.uses(), Base::App).unwrap();
        let (desc, _) = describe_as(&resolve, world, source, &aliases, false).unwrap();
        let real = crate::module::check_world(&desc)
            .unwrap_or_else(|e| panic!("{line}: {e}"))
            .checker;

        // The text, with something for what it leaves out: the code, what is
        // in a resource, and the record that stands for the interface.
        let interface = type_name(desc_name(header.uses()));
        let mut code = String::new();
        let resource = format!("resource {interface}");
        if !items.iter().any(|item| item.signature == resource) {
            code.push_str(&format!("record {interface} {{}}\n"));
        }
        for item in items {
            let rest = match (
                item.kind.as_str(),
                item.facts.as_ref().is_some_and(|f| f.suspends),
            ) {
                ("fn", true) => " { await yield_now(); todo() }",
                ("fn", false) => " { todo() }",
                ("resource", _) => " { handle: U32 }",
                _ => "",
            };
            code.push_str(&format!("{}{rest}\n", item.signature));
        }
        let (mut shown, _) = Checker::new();
        if let Err(e) = shown.code(&code, 1, Some(&[])) {
            panic!("{line}: {}\n{code}", e.message());
        }

        for item in items {
            let name = &item.name;
            if item.kind == "fn" {
                assert_eq!(called(&shown, name), called(&real, name), "{line}: {name}");
                continue;
            }
            let (ours, theirs) = (
                shown.type_info(name).unwrap(),
                real.type_info(name).expect("a type"),
            );
            assert_eq!(
                (ours.class, ours.resource),
                (theirs.class, theirs.resource),
                "{line}: {name}"
            );
            if !ours.resource {
                assert_eq!(ours.body, theirs.body, "{line}: {name}");
            }
        }
        let wanted = desc.imports.iter().filter(|f| {
            let own = f.interface.as_deref().map(type_name).as_ref() == Some(&interface);
            own && !matches!(f.kind, FuncKind::Drop(_))
        });
        for func in wanted {
            let name = desc.import_name(func);
            assert!(items.iter().any(|item| item.name == name), "{line}: no {name}");
        }
    }

    /// What the file calls the interface that it uses.
    fn desc_name(uses: &[Use]) -> &str {
        &uses[0].interfaces[0].0
    }

    #[test]
    fn every_interface_is_shown_as_the_checker_has_it() {
        let wit = wit();
        let (resolve, packages) = load_wits(&[&wit]).unwrap();
        let (mut refused, mut one_only) = (Vec::new(), Vec::new());
        for id in packages {
            for Offer { item, .. } in of_package(&resolve, id, None).items {
                match api(&item.name, &wit) {
                    Ok(api) => {
                        assert_eq!(api.uses, [item.signature]);
                        is_what_the_checker_uses(&api, &resolve);
                        if !api.items.iter().any(|one| one.item.kind == "use") {
                            one_only.push(item.name);
                        }
                    }
                    Err(e) => {
                        assert!(e.starts_with("Squire code cannot use it: "), "{e}");
                        refused.push(item.name);
                    }
                }
            }
        }
        // Two that only the compiler uses, and WASI's, with types that Squire
        // does not have.
        refused.retain(|name| !name.starts_with("wasi:"));
        refused.sort();
        assert_eq!(refused, ["squire:lifecycle/Lifecycle", "squire:link/Optional"]);
        // Those that are for one device each, make resources with functions
        // that are no methods, or have only the functions of a resource.
        one_only.retain(|name| !name.starts_with("wasi:"));
        one_only.sort();
        assert_eq!(
            one_only,
            [
                "squire:hw/Device",
                "squire:hw/Irq",
                "squire:hw/Mmio",
                "squire:init/Kernel",
                "squire:launch/Launcher",
                "squire:models/Models",
                "squire:parser/Syntax",
                "squire:ping/Pong",
                "squire:storage/Files",
                "squire:virtio/Device",
                "squire:virtio/Virtqueue"
            ]
        );
    }

    /// The API of `name`, in a folder with `files` beside Squire's console.
    fn made(test: &str, files: &[(&str, &str)], name: &str) -> Result<Api, String> {
        let dir = std::env::temp_dir().join(format!("squire-wit-api-{test}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::copy(wit().join("console.wit"), dir.join("console.wit")).unwrap();
        for (file, text) in files {
            std::fs::write(dir.join(file), text).unwrap();
        }
        let api = api(name, &dir);
        std::fs::remove_dir_all(&dir).unwrap();
        api
    }

    const SHAPES: &str = r#"package acme:shapes@0.2.0;

/// Colors.
interface colors {
  /// How it is mixed.
  record paint { red: u8, in: u8 }
  record unused { a: u8 }
}

/// Things to draw.
///
/// At length.
interface shape-store {
  use colors.{paint as tint};

  variant shape {
    /// Nothing.
    empty,
    circle(f64),
    rect(shape-rect),
    line(shape-line),
  }

  record shape-rect {
    /// Across.
    width: f64,
    height: f64,
  }

  record shape-line { length: f64 }

  /// Holds shapes.
  resource canvas {
    /// One of this size.
    constructor(size: u32);
    from-name: static func(name: string) -> result<canvas>;
    /// Put it there.
    ///
    /// @default at = 0
    draw: func(shape: shape, at: u32);
    /// @symmetric a, b
    mix: async func(a: tint, b: tint) -> tint;
  }

  /// Both in one.
  join: func(one: canvas, other: borrow<canvas>, in: tuple<bool, char>) -> canvas;
}
"#;

    #[test]
    fn an_interface_reads_as_squire_code() {
        let files = [("shapes.wit", SHAPES)];
        let want = r#"// an interface of acme:shapes@0.2.0
//
// Things to draw.
//
// At length.
use acme:shapes/ShapeStore@0.2

enum ShapeStore.Shape {
    /// Nothing.
    Empty,
    Circle(Float),
    Rect {
        /// Across.
        width: Float,
        height: Float,
    },
    Line { length: Float },
}

/// Holds shapes.
resource ShapeStore.Canvas

/// One of this size.
fn ShapeStore.Canvas.new(size: U32) -> ShapeStore.Canvas

fn ShapeStore.Canvas.from_name(name: Str) -> Result<ShapeStore.Canvas, Nil>

/// Put it there.
fn ShapeStore.Canvas.draw(self, shape: ShapeStore.Shape, at: U32 = 0) -> Nil

fn ShapeStore.Canvas.mix(self, a: Colors.Paint, b: Colors.Paint) -> Colors.Paint symmetric(a, b) // suspends

/// Both in one.
fn ShapeStore.join(own one: ShapeStore.Canvas, other: ShapeStore.Canvas, in_: (Bool, Char)) -> ShapeStore.Canvas

/// How it is mixed.
///
/// From `acme:shapes/Colors`.
record Colors.Paint { red: U8, in: U8 }
"#;
        let api = made("text", &files, "acme:shapes/ShapeStore@0.2").unwrap();
        assert_eq!(crate::front::api_text(&api), want);
        let canvas = &api.items[1].item;
        assert!(canvas.file.ends_with("shapes.wit"), "{}", canvas.file);
        let line = SHAPES
            .lines()
            .position(|l| l.contains("resource canvas"))
            .unwrap();
        assert_eq!(canvas.line as usize, line + 1);
        let json = crate::front::api_json(&api, "acme:shapes/ShapeStore@0.2", 0);
        assert!(json.contains(r#""kind":"interface","package":"acme:shapes@0.2.0""#));
        assert!(json.contains(r#""purity":"not pure","suspends":true"#));
    }

    #[test]
    fn what_use_every_makes_of_an_interface_follows_it() {
        let lamps = "package acme:lamps@0.1.0;

/// Light.
interface lamp {
  /// A color.
  record hue { red: u8 }
  resource beam { stop: func(); }

  /// Turn it on.
  ///
  /// @default level = 9
  light: async func(hue: hue, level: u32) -> beam;
}

interface switches {
  resource switch { flip: func(); }
}
";
        let files = [("lamps.wit", lamps)];
        let api = made("every", &files, "acme:lamps/Lamp@0.1").unwrap();
        let want = "\
// an interface of acme:lamps@0.1.0
//
// Light.
use acme:lamps/Lamp@0.1

/// A color.
record Lamp.Hue { red: U8 }

resource Lamp.Beam

fn Lamp.Beam.stop(self) -> Nil

/// Turn it on.
fn Lamp.light(hue: Lamp.Hue, level: U32 = 9) -> Lamp.Beam // suspends

/// To use each component that provides it, and not only one: the functions are
/// methods of a provider then, and the types are the same.
use every acme:lamps/Lamp@0.1

resource Lamp
/// Those that run now: it may have none.
fn Lamp.providers() -> List<Lamp>
/// What the system calls it.
fn Lamp.provider_name(self) -> Str
fn Lamp.light(self, hue: Lamp.Hue, level: U32 = 9) -> Lamp.Beam // suspends
";
        assert_eq!(crate::front::api_text(&api), want);
        let every = api.items.last().unwrap();
        // Where the interface has it.
        let line = lamps.lines().position(|l| l.contains("light:")).unwrap();
        assert_eq!(every.inside.last().unwrap().line as usize, line + 1);
        let json = crate::front::api_json(&api, "acme:lamps/Lamp", 0);
        assert!(json.contains(
            r#""kind":"use","name":"acme:lamps/Lamp@0.1","signature":"use every acme:lamps/Lamp@0.1""#
        ));
        assert!(
            json.contains(r#""items":[{"kind":"resource","name":"Lamp""#),
            "{json}"
        );

        // One that has only a resource's functions gives nothing to call.
        let api = made("every-none", &files, "acme:lamps/Switches").unwrap();
        assert!(api.items.iter().all(|one| one.item.kind != "use"));
    }

    #[test]
    fn a_package_lists_its_interfaces() {
        let files = [("shapes.wit", SHAPES)];
        let api = made("list", &files, "acme:shapes").unwrap();
        assert_eq!(
            crate::front::api_text(&api),
            "// package acme:shapes@0.2.0\n\n/// Colors.\nuse acme:shapes/Colors\n\n/// Things to draw.\nuse acme:shapes/ShapeStore\n"
        );
        let devices = super::api("squire:hw", &wit()).unwrap();
        assert_eq!(
            devices.items[0].item.signature,
            "use squire:hw/Device for \"dt:arm,pl011\""
        );
        let versions = [
            (
                "old.wit",
                "package acme:shapes@0.1.0;\ninterface old { f: func(); }",
            ),
            files[0],
        ];
        let old = made("versions", &versions, "acme:shapes@0.1").unwrap();
        assert_eq!(old.items[0].item.signature, "use acme:shapes/Old@0.1");
        // That a file is generated says nothing of the package in it.
        assert_eq!(super::api("squire:net", &wit()).unwrap().about, "");
    }

    #[test]
    fn a_name_that_does_not_exist_says_what_there_is() {
        let files = [("shapes.wit", SHAPES)];
        for (name, want) in [
            (
                "acme:shapes/Shapes",
                "acme:shapes@0.2.0 has no interface Shapes; it has Colors, ShapeStore",
            ),
            (
                "acme:shapes/shape-store",
                "acme:shapes@0.2.0 has no interface shape-store; it has Colors, ShapeStore",
            ),
            (
                "acme:shape",
                "there is no WIT package acme:shape; acme has acme:shapes",
            ),
            ("other:shape/Shape", "there is no WIT package other:shape"),
            (
                "acme:shapes/ShapeStore@0.1",
                "no version of WIT package acme:shapes fits @0.1",
            ),
            ("acme:shapes/ShapeStore@new", "new is not a version, such as 0.1"),
            (
                "acme:shapes/Colors",
                "Squire code cannot use it: it has no functions for that, and types come with the interfaces that use them",
            ),
        ] {
            assert_eq!(made("names", &files, name).unwrap_err(), want);
        }
    }

    #[test]
    fn what_the_checker_refuses_is_not_shown() {
        for (test, inside) in [
            (
                "twice",
                "resource pen { constructor(); new: static func() -> pen; }",
            ),
            ("default", "/// @default b = 3\nf: func(b: string);"),
        ] {
            let wit = format!("package acme:web@0.1.0;\ninterface web {{ {inside} }}");
            let error = made(test, &[("web.wit", &wit)], "acme:web/Web").unwrap_err();
            assert!(error.starts_with("Squire code cannot use it: "), "{error}");
        }
    }

    #[test]
    fn a_file_can_use_an_interface_whose_name_wit_writes_its_own_way() {
        let text = "package acme:web@0.1.0;\ninterface HTTP-client { f: func(); }";
        let api = made("names-own", &[("web.wit", text)], "acme:web/HTTPClient").unwrap();
        assert_eq!(api.uses, ["use acme:web/HTTPClient"]);
        let (mut resolve, _) = load_wits(&[&wit()]).unwrap();
        resolve.push_str("web.wit", text).unwrap();
        is_what_the_checker_uses(&api, &resolve);
    }
}
