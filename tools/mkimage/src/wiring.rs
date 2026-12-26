//! `wire`: works out how the services in the boot image are linked, and
//! writes the composition graph init follows at boot (`system/boot.sqd`, a
//! data file: `system/init/graph.sq` has its schema).
//!
//! A service is a folder of components, `services/NAME/` in the image: its
//! drivers in `drivers/`, the rest beside it. Its `service.sqd`
//! (`services/NAME/service.sqd` in the repository) says what it provides,
//! and everything else in the folder is private to it:
//!
//! ```text
//! provide Files                           any component may link to it
//! provide Zones { restricted: true }      only one the init file gives it to
//! provide Egress { per_app: true }        each service using it gets an instance,
//!                                         which this service's others use for it
//! ```
//!
//! The init file (`system/init.sqd`) holds only what the system decides:
//!
//! ```text
//! start shell {                           start the service at boot
//!     give Launcher                       a restricted interface it gets
//!     allow "example.com"                 a host its egress lets it reach
//!     config: "system/shell.conf"         a file in the image whose text it
//!                                         gets; without the file, it does
//!                                         not run
//! }
//! ```
//!
//! Both are data files (`lang::data`), with their schemas in
//! `lang/schemas`. They name an interface as Squire code does, by its own
//! name (`Files`) or its full one (`"squire:storage/Files"`).
//!
//! The rest follows from what each component imports and exports. An import
//! is linked to the first of these that has it:
//!
//! 1. The kernel: the console and the clocks for anyone, a device only for
//!    a driver (its import says which, by ID), and the launcher, the
//!    machine's power and setting the clock only for a service they are given
//!    to.
//! 2. Another component of the same service, except for a driver. One that
//!    is not a driver goes before a driver that exports the same: it stands
//!    between the driver and the others, as `disks` does.
//! 3. The one service that provides it, if it is not restricted, or is
//!    given.
//!
//! An import that takes every provider (`use every`) is linked to all that
//! step 2, or else step 3, finds, which can be none. So are the interfaces
//! that it has types from, if its providers export them. A driver among them
//! gets an instance for each device of its kind that the machine has.
//!
//! What a service is given, or allowed, is also for the instances of per-app
//! components that work for it: they serve nobody else.
//!
//! An optional import (`use optional`) that no service in the image provides,
//! or whose restricted interface is not given, is linked to `.Nothing`: the
//! graph shows it, and the component starts without it.
//!
//! Anything else is an error, and so no image: an import nobody provides,
//! one that two could, or one its component may not have. What the graph
//! starts is what the init file's services need, and the compile cache,
//! which the kernel uses if a service provides it.

use crate::{load, parse_file};
use lang::ast::At;
use lang::compile::Profile;
use lang::data::{self, Schema, Value};
use lang::diag::{DATA_FILE, Diagnostic, Kind};
use lang::module::type_name;
use squire_optional::EVERY;
use squire_runtime::{
    CLOCK, CONSOLE, DEVICE, DEVICE_TYPES, LAUNCHER, LINK, POWER, SET_CLOCK, TIMER, VIRTIO_DEVICE,
    VIRTIO_TYPES, WALL_CLOCK,
};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write;
use std::fs;
use std::path::{Path, PathBuf};
use wasmtime::error::Context;
use wasmtime::{Error, Result, bail};
use wit_parser::decoding::{DecodedWasm, decode};
use wit_parser::{WorldItem, WorldKey};

/// What the kernel provides to every component.
const KERNEL: [&str; 4] = [CONSOLE, CLOCK, TIMER, WALL_CLOCK];

/// What the kernel provides only to a service it is given to.
const KERNEL_RESTRICTED: [&str; 3] = [LAUNCHER, POWER, SET_CLOCK];

/// The interface the kernel keeps compiled code through.
const COMPILE_CACHE: &str = "squire:storage/compile-cache";

/// The interface that `allow` configures the provider of.
const EGRESS: &str = "squire:net/egress";

/// Write the graph for the services among `files` (`PATH=FILE`, as for
/// `build`) to `graph`, from the init file `init` and the `service.sqd` of
/// each service in `services`; with `check`, fail if it is not what is there.
pub fn wire(
    init: &Path,
    services: &Path,
    graph: &Path,
    files: &[PathBuf],
    wit: &Path,
    check: bool,
) -> Result<()> {
    let read = |file: &Path| fs::read_to_string(file).with_context(|| format!("reading {}", file.display()));
    let starts = parse_init(&read(init)?).map_err(|e| shown(&e, init))?;

    let mut found = BTreeMap::new();
    for entry in fs::read_dir(services).with_context(|| format!("reading {}", services.display()))? {
        let folder = entry?.path();
        let file = folder.join("service.sqd");
        let name = folder
            .file_name()
            .and_then(|n| n.to_str())
            .with_context(|| format!("{} is not UTF-8", folder.display()))?;
        let provides = parse_service(&read(&file)?).map_err(|e| shown(&e, &file))?;
        found.insert(name.to_string(), (provides, Vec::new()));
    }
    for file in files {
        let (path, file) = parse_file(file)?;
        let (service, name, driver) = match path.split('/').collect::<Vec<_>>().as_slice() {
            ["services", service, name] => (service.to_string(), name.to_string(), false),
            ["services", service, "drivers", name] => (service.to_string(), name.to_string(), true),
            ["services", ..] => {
                bail!(
                    "{path}: a service's component is services/SERVICE/NAME.wasm or services/SERVICE/drivers/NAME.wasm"
                )
            }
            _ => continue,
        };
        let Some((_, components)) = found.get_mut(&service) else {
            bail!("{path}: {} has no {service}/service.sqd", services.display());
        };
        let name = name
            .strip_suffix(".wasm")
            .with_context(|| format!("{path} is not a component"))?;
        // Both builds import and export the same, and this one is quicker.
        let component = load(&file, Some(wit), Profile::Debug)?;
        components.push(Component::decode(name, &path, driver, &component)?);
    }
    let services = found
        .into_iter()
        .map(|(name, (provides, components))| Service::new(name, &provides, components))
        .collect::<Result<Vec<_>>>()?;

    let text = link(&services, &starts)?;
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

/// What a service provides: a `provide` line of its `service.sqd`.
#[derive(Clone, Debug, PartialEq)]
struct Provides {
    /// As written, or in [`Service`] the interface's full name.
    interface: String,
    restricted: bool,
    per_app: bool,
}

/// A service the init file starts.
#[derive(Debug, PartialEq)]
struct Start {
    service: String,
    give: Vec<String>,
    allow: Vec<String>,
    /// The file in the image whose text is its argument.
    config: Option<String>,
}

/// What the data file `text`, which is named like `name`, holds.
fn read_data(name: &str, text: &str) -> Result<At<Value>, Vec<Diagnostic>> {
    data::read(text, &Schema::of_file(name).expect("the system knows it"))
}

/// The strings that `items` hold, or an error for each that is there
/// twice, which `twice` words.
fn once<'a>(
    items: impl Iterator<Item = &'a At<Value>>,
    twice: &str,
    errors: &mut Vec<Diagnostic>,
) -> Vec<String> {
    let mut found: Vec<String> = Vec::new();
    for item in items {
        let text = item.str();
        if found.iter().any(|f| f == text) {
            errors.push(Diagnostic::coded(
                Kind::Type,
                DATA_FILE,
                item.pos,
                format!("{text} is {twice} twice"),
            ));
        }
        found.push(text.into());
    }
    found
}

fn parse_service(text: &str) -> Result<Vec<Provides>, Vec<Diagnostic>> {
    let file = read_data("service.sqd", text)?;
    let provide = file.field("provide").list();
    let mut errors = Vec::new();
    let names = once(provide.iter().map(|p| p.field("name")), "provided", &mut errors);
    let provides = provide.iter().zip(names).map(|(p, interface)| Provides {
        interface,
        restricted: p.field("restricted").bool(),
        per_app: p.field("per_app").bool(),
    });
    let provides = provides.collect();
    errors.is_empty().then_some(provides).ok_or(errors)
}

fn parse_init(text: &str) -> Result<Vec<Start>, Vec<Diagnostic>> {
    let file = read_data("init.sqd", text)?;
    let start = file.field("start").list();
    let mut errors = Vec::new();
    let names = once(start.iter().map(|s| s.field("name")), "started", &mut errors);
    for host in start.iter().flat_map(|s| s.field("allow").list()) {
        if !is_host(host.str()) {
            errors.push(Diagnostic::coded(
                Kind::Type,
                DATA_FILE,
                host.pos,
                format!(
                    "{:?} is not a host, like \"example.com\" or \"*.example.com\"",
                    host.str()
                ),
            ));
        }
    }
    let starts = start
        .iter()
        .zip(names)
        .map(|(s, service)| Start {
            service,
            give: once(s.field("give").list().iter(), "given", &mut errors),
            allow: once(s.field("allow").list().iter(), "allowed", &mut errors),
            config: Some(s.field("config").str())
                .filter(|path| !path.is_empty())
                .map(Into::into),
        })
        .collect();
    errors.is_empty().then_some(starts).ok_or(errors)
}

/// Whether `text` could be a host, or `*.` and a domain, and not a
/// word that means something else to egress, which checks the rest.
fn is_host(text: &str) -> bool {
    let name = text.strip_prefix("*.").unwrap_or(text);
    !name.is_empty()
        && !matches!(name, "allow" | "trust" | "dns")
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_' | ':'))
}

/// The errors in the data file `file`, a line each.
fn shown(errors: &[Diagnostic], file: &Path) -> Error {
    let file = file.display().to_string();
    let lines: Vec<String> = errors.iter().map(|e| e.show(&file)).collect();
    Error::msg(lines.join("\n"))
}

/// An import of a component.
#[derive(Clone, Debug)]
struct Import {
    /// The interface's full name, or the name the component gave it.
    name: String,
    /// The interface's full name; after [`EVERY`], if the import takes every
    /// provider of it.
    interface: String,
    /// The other imports that have types from this one, by their interface, as
    /// above.
    types_of: Vec<String>,
    /// The device it is for.
    external_id: Option<String>,
    /// Whether its component can do without it.
    optional: bool,
}

#[derive(Debug)]
struct Component {
    /// Its file's name in the image, without `.wasm`.
    name: String,
    /// Where it is in the image.
    path: String,
    /// Whether it is in the service's `drivers/`.
    driver: bool,
    imports: Vec<Import>,
    /// The interfaces it exports, by full name.
    exports: Vec<String>,
    /// Whether it exports `run`: it is started, or configured, by calling
    /// it.
    runs: bool,
}

impl Component {
    /// What the component `wasm` imports and exports.
    fn decode(name: &str, path: &str, driver: bool, wasm: &[u8]) -> Result<Component> {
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
            name: name.into(),
            path: path.into(),
            driver,
            imports: Vec::new(),
            exports: Vec::new(),
            runs: false,
        };
        // The interfaces that each import has types from.
        let mut types_of: BTreeMap<_, BTreeSet<String>> = BTreeMap::new();
        for item in world.imports.values() {
            if let WorldItem::Interface { id, external_id, .. } = item {
                let user = match external_id {
                    Some(every) if every.starts_with(EVERY) => every.clone(),
                    _ => resolve.id_of(*id).unwrap_or_default(),
                };
                let mut todo = vec![*id];
                while let Some(id) = todo.pop() {
                    for from in resolve.interface_direct_deps(id) {
                        types_of.entry(from).or_default().insert(user.clone());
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
                    component.imports.push(Import {
                        interface: match external_id {
                            Some(every) if every.starts_with(EVERY) => every.clone(),
                            _ => interface(key, *id)?,
                        },
                        types_of: types_of.get(id).into_iter().flatten().cloned().collect(),
                        external_id: external_id.clone(),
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

    /// How the graph names its import `import`: by the interface's own
    /// name, if only one import has it.
    fn written<'a>(&self, import: &'a Import) -> &'a str {
        let short = short_name(&import.name);
        match self
            .imports
            .iter()
            .filter(|i| short_name(&i.name) == short)
            .count()
        {
            1 => short,
            _ => &import.name,
        }
    }
}

#[derive(Debug)]
struct Service {
    name: String,
    /// By full name, each with the number of the component that exports it.
    provides: Vec<(Provides, usize)>,
    components: Vec<Component>,
}

impl Service {
    fn new(name: String, provides: &[Provides], components: Vec<Component>) -> Result<Service> {
        let mut resolved = Vec::new();
        for p in provides {
            let exported = components
                .iter()
                .enumerate()
                .flat_map(|(i, c)| c.exports.iter().map(move |e| (i, e)))
                .filter(|(_, e)| is_named(e, &p.interface))
                .collect::<Vec<_>>();
            let (component, interface) = match *exported.as_slice() {
                [one] => one,
                [] => bail!(
                    "the service {name} provides {}, but none of its components exports it",
                    p.interface
                ),
                [(a, x), (b, y), ..] => bail!(
                    "the service {name} provides {}, which could be {x} of {} or {y} of {}",
                    p.interface,
                    components[a].name,
                    components[b].name
                ),
            };
            resolved.push((
                Provides {
                    interface: interface.clone(),
                    ..*p
                },
                component,
            ));
        }
        for (p, component) in &resolved {
            if let Some((q, _)) = resolved
                .iter()
                .find(|(q, c)| c == component && q.per_app != p.per_app)
            {
                bail!(
                    "the service {name} provides {} and {} from {}: both have to be per app, or neither",
                    squire_name(&p.interface),
                    squire_name(&q.interface),
                    components[*component].name
                );
            }
        }
        Ok(Service {
            name,
            provides: resolved,
            components,
        })
    }

    /// Whether each service that uses the component gets an instance of it.
    fn is_per_app(&self, component: usize) -> bool {
        self.provides.iter().any(|(p, c)| *c == component && p.per_app)
    }
}

/// `files` for `squire:storage/files@0.1.0`.
fn short_name(interface: &str) -> &str {
    let name = interface.rsplit('/').next().unwrap_or(interface);
    name.split('@').next().unwrap_or(name)
}

/// `Files` for `squire:storage/files@0.1.0`: its name in Squire.
fn squire_name(interface: &str) -> String {
    type_name(short_name(interface))
}

/// Whether `written`, as in a data file, names `interface`: `Files`,
/// `squire:storage/Files` or `squire:storage/Files@0.1.0`.
fn is_named(interface: &str, written: &str) -> bool {
    let (written, version) = match written.split_once('@') {
        Some((name, version)) => (name, Some(version)),
        None => (written, None),
    };
    let (path, its_version) = interface.split_once('@').unwrap_or((interface, ""));
    let name = squire_name(path);
    let full = path
        .rsplit_once('/')
        .map(|(package, _)| format!("{package}/{name}"));
    (written == name || full.as_deref() == Some(written)) && version.is_none_or(|v| v == its_version)
}

/// Whether `interface` is some version of `unversioned`.
fn is_version_of(interface: &str, unversioned: &str) -> bool {
    interface.split('@').next() == Some(unversioned)
}

/// The kernel's name for the first device with the ID `id`. Until init
/// matches drivers to the devices the machine has, the graph names them.
fn device_name(id: &str) -> Option<String> {
    match id {
        "dt:arm,pl011" => Some("uart".into()),
        _ => id.strip_prefix("virtio:").map(|kind| format!("virtio-{kind}")),
    }
}

/// A component of a service, by their numbers.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Place {
    service: usize,
    component: usize,
}

/// Who an instance of a per-app component is for: the service that uses it,
/// by number, after those it is for itself if that one is per app too. The
/// components of one service that are per app work for the same app.
/// Empty for an instance that is shared.
type Client = Vec<usize>;

/// Who an instance of another component of the same service is for, if `user`
/// is whom one of another service's would be for: one that is per app itself
/// uses the same app's.
fn same_client(user: &[usize]) -> &[usize] {
    match user {
        [client @ .., _] if !client.is_empty() => client,
        _ => user,
    }
}

/// An instance the graph starts.
struct Instance<'a> {
    place: Place,
    client: Client,
    name: String,
    /// Its component's path.
    component: &'a str,
    restart: bool,
    /// Whether it is there for each device of its kind.
    each_device: bool,
    keep_compiled: bool,
    /// What it is linked to: each interface, and who provides it, as the
    /// graph writes that.
    links: Vec<(String, String)>,
    /// What the graph says of how it runs, if it does.
    run: Vec<String>,
}

/// `text` as a value in a data file.
fn quoted(text: &str) -> String {
    let mut out = String::from("\"");
    for c in text.chars() {
        match c {
            '"' | '\\' => out.extend(['\\', c]),
            '{' | '}' => out.extend([c, c]),
            '\n' => out.push_str("\\n"),
            c => out.push(c),
        }
    }
    out + "\""
}

/// `name` as what follows an item's word, which needs quotes only if it is
/// not one word of letters, digits and `_`.
fn item(name: &str) -> String {
    let plain = name.starts_with(|c: char| c.is_ascii_alphabetic())
        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
    // The words for a Bool are none.
    match plain && !matches!(name, "true" | "false") {
        true => name.into(),
        false => quoted(name),
    }
}

/// The graph as a data file.
fn written(instances: &[Instance]) -> String {
    let mut out = String::from(HEADER);
    let mut line = |text: String| out.extend([&*text, "\n"]);
    for instance in instances {
        line(format!("\ninstance {} {{", item(&instance.name)));
        line(format!("    component: {}", quoted(instance.component)));
        if instance.restart {
            line("    restart: true".into());
        }
        if instance.each_device {
            line("    each_device: true".into());
        }
        if instance.keep_compiled {
            line("    keep_compiled: true".into());
        }
        for (interface, provider) in &instance.links {
            line(format!("    link {} {{ from: {provider} }}", item(interface)));
        }
        match &instance.run[..] {
            [] => {}
            [how] => line(format!("    run {{ {how} }}")),
            several => {
                line("    run {".into());
                for how in several {
                    line(format!("        {how}"));
                }
                line("    }".into());
            }
        }
        line("}".into());
    }
    out
}

/// The composition graph for `services`, starting `starts`.
fn link(services: &[Service], starts: &[Start]) -> Result<String> {
    let mut linker = Linker {
        services,
        starts,
        started: Vec::new(),
        instances: Vec::new(),
        starting: Vec::new(),
        devices: Vec::new(),
        used: Vec::new(),
        allowed: Vec::new(),
    };
    linker.link()?;
    Ok(written(&linker.instances))
}

const HEADER: &str = "\
schema squire:init-service/graph/Graph

// Generated by squire-mkimage from system/init.sqd, what the services provide
// (services/NAME/service.sqd) and what their components import and export.
// Do not edit: change those and run tools/build-image.sh --wire.
//
// Init follows it at boot (system/init/graph.sq says what it can hold). Its
// links are all that each component can use, so a change here is a change in
// what a component can do.
";

struct Linker<'a> {
    services: &'a [Service],
    starts: &'a [Start],
    /// The component each of `starts` runs.
    started: Vec<Place>,
    /// Those in the graph so far.
    instances: Vec<Instance<'a>>,
    /// Those whose providers are being started, outermost first.
    starting: Vec<Place>,
    /// The devices linked so far, and to which component.
    devices: Vec<(String, &'a str)>,
    /// The `give`s used so far: the service, and the interface as written.
    used: Vec<(&'a str, &'a str)>,
    /// The services whose `allow` has configured their egress.
    allowed: Vec<&'a str>,
}

impl<'a> Linker<'a> {
    fn link(&mut self) -> Result<()> {
        let (services, starts) = (self.services, self.starts);
        let mut names: Vec<&Component> = Vec::new();
        for component in services.iter().flat_map(|s| &s.components) {
            if component.name == "init" {
                bail!(
                    "{}: {} is not a name for a component",
                    component.path,
                    component.name
                );
            }
            if let Some(other) = names.iter().find(|c| c.name == component.name) {
                bail!("{} and {} have the same name", other.path, component.path);
            }
            names.push(component);
        }
        for start in starts {
            self.started.push(self.started_component(&start.service)?);
        }

        // The compile cache first, so that what is compiled after it can
        // come from the disk.
        let caches = self.providers(|interface| is_version_of(interface, COMPILE_CACHE));
        if let Some((_, place)) = self.only(COMPILE_CACHE, &caches)? {
            let cache = self.provided(place, &[])?;
            self.named(&cache).keep_compiled = true;
        }
        for (place, start) in self.started.clone().into_iter().zip(starts) {
            let name = self.instance(place, Vec::new())?;
            let mut how = vec!["background: true".to_string()];
            if let Some(path) = &start.config {
                how.push(format!("config: {}", quoted(path)));
            }
            self.named(&name).run = how;
        }
        // Once everything is linked: another service may be what starts a
        // component that uses them.
        for start in starts {
            for give in &start.give {
                if !self.used.contains(&(start.service.as_str(), give.as_str())) {
                    bail!(
                        "the init file gives {give} to {}, which does not use it, or could use it anyway",
                        start.service
                    );
                }
            }
            if !start.allow.is_empty() && !self.allowed.contains(&start.service.as_str()) {
                bail!(
                    "the init file allows {} hosts, but neither it nor what it uses needs Egress for it",
                    start.service
                );
            }
        }
        Ok(())
    }

    /// The instance called `name`, which the graph has.
    fn named(&mut self, name: &str) -> &mut Instance<'a> {
        let mut instances = self.instances.iter_mut();
        instances.find(|i| i.name == name).expect("it was just started")
    }

    /// The component that starting the service `name` runs.
    fn started_component(&self, name: &str) -> Result<Place> {
        let Some(service) = self.services.iter().position(|s| s.name == name) else {
            bail!("the init file starts {name}, but there is no such service");
        };
        let components = &self.services[service].components;
        let mut runs =
            (0..components.len()).filter(|&c| components[c].runs && !self.services[service].is_per_app(c));
        match (runs.next(), runs.next()) {
            (Some(component), None) => Ok(Place { service, component }),
            (None, _) => bail!("the init file starts {name}, but none of its components exports run"),
            (Some(a), Some(b)) => bail!(
                "the init file starts {name}, but {} and {} both export run",
                components[a].name,
                components[b].name
            ),
        }
    }

    fn component(&self, place: Place) -> &'a Component {
        &self.services[place.service].components[place.component]
    }

    /// Who provides an interface that `wanted` accepts.
    fn providers(&self, wanted: impl Fn(&str) -> bool) -> Vec<(&'a Provides, Place)> {
        let mut found = Vec::new();
        for (service, s) in self.services.iter().enumerate() {
            for (provides, component) in &s.provides {
                if wanted(&provides.interface) {
                    let component = *component;
                    found.push((provides, Place { service, component }));
                }
            }
        }
        found
    }

    /// The only one of `providers`, if there is one.
    fn only(
        &self,
        interface: &str,
        providers: &[(&'a Provides, Place)],
    ) -> Result<Option<(&'a Provides, Place)>> {
        match *providers {
            [] => Ok(None),
            [one] => Ok(Some(one)),
            [(_, a), (_, b), ..] => bail!(
                "the services {} and {} both provide {interface}: only one may",
                self.services[a.service].name,
                self.services[b.service].name
            ),
        }
    }

    /// Put an instance of the component at `place` in the graph, for
    /// `client` if it is per app, after what it is linked to. Returns its
    /// name; there is only one.
    fn instance(&mut self, place: Place, client: Client) -> Result<String> {
        let started = |i: &&Instance| i.place == place && i.client == client;
        if let Some(instance) = self.instances.iter().find(started) {
            return Ok(instance.name.clone());
        }
        let component = self.component(place);
        if let Some(first) = self.starting.iter().position(|p| *p == place) {
            let mut cycle: Vec<&str> = self.starting[first..]
                .iter()
                .map(|&p| self.component(p).name.as_str())
                .collect();
            cycle.push(&component.name);
            bail!(
                "components use each other in a circle, so none can start first: {}",
                cycle.join(" uses ")
            );
        }
        self.starting.push(place);

        // Who the instances of per-app components it uses are for.
        let mut user = client.clone();
        user.push(place.service);
        let mut links = Vec::new();
        for import in &component.imports {
            if let Some(provider) = self
                .provider(place, import, &user)
                .with_context(|| format!("linking {} of {}", import.name, component.path))?
            {
                links.push((component.written(import).to_string(), provider));
            }
        }
        links.sort();
        self.starting.pop();

        let allow = match component.exports.iter().any(|e| is_version_of(e, EGRESS)) {
            true => self.allow(component, &client)?,
            false => &[],
        };
        let mut name = String::new();
        for &service in &client {
            write!(name, "{}-", self.services[service].name)?;
        }
        name += &component.name;
        if self.instances.iter().any(|i| i.name == name) {
            bail!("two instances would be called {name}: rename a component");
        }
        let mut run = Vec::new();
        if !allow.is_empty() {
            run.push("arg allow".to_string());
            run.extend(allow.iter().map(|host| format!("arg {}", quoted(host))));
        }
        self.instances.push(Instance {
            place,
            client,
            name: name.clone(),
            component: &component.path,
            // One that was run is not: it would come back without running,
            // or without its configuration.
            restart: !self.started.contains(&place) && allow.is_empty(),
            each_device: false,
            keep_compiled: false,
            links,
            run,
        });
        Ok(name)
    }

    /// The hosts that the egress `component` lets `client` reach: those of
    /// the service it works for in the end. Only one the init file starts can
    /// be allowed any: another's egress would refuse every host, so it is an
    /// error.
    fn allow(&mut self, component: &Component, client: &[usize]) -> Result<&'a [String]> {
        let name = match *client {
            [] => bail!(
                "{} has to be provided per app: each client has its own hosts",
                squire_name(EGRESS)
            ),
            [service, ..] => self.services[service].name.as_str(),
        };
        let Some(start) = self.starts.iter().find(|s| s.service == name) else {
            bail!("{name} uses Egress, but the init file does not start it, so cannot allow it any hosts");
        };
        if !start.allow.is_empty() && !component.runs {
            bail!(
                "{} takes no hosts to allow: it does not export run",
                component.path
            );
        }
        self.allowed.push(&start.service);
        Ok(&start.allow)
    }

    /// Who the graph links `import` of the component at `place` to,
    /// started if it is an instance. `None` if another of its links covers
    /// it. `user` is who a per-app provider's instance would be for.
    fn provider(&mut self, place: Place, import: &Import, user: &[usize]) -> Result<Option<String>> {
        let component = self.component(place);
        let interface = import.interface.as_str();
        let short = squire_name(interface);

        for (device, types) in [(DEVICE, DEVICE_TYPES), (VIRTIO_DEVICE, VIRTIO_TYPES)] {
            // The types of a device's resources come with the device.
            if types.contains(&interface) && component.imports.iter().any(|i| i.interface == device) {
                return Ok(None);
            }
            if interface == device {
                return self.device(component, import).map(Some);
            }
        }
        if interface == LINK {
            // The kernel gives it to whoever imports it.
            return Ok(None);
        }
        if KERNEL.contains(&interface) {
            return Ok(Some(".Kernel".into()));
        }
        let nothing = || Ok(Some(".Nothing".into()));
        if KERNEL_RESTRICTED.contains(&interface) {
            if import.optional && !self.is_given(user[0], interface) {
                return nothing();
            }
            self.check_given(place, user[0], interface)?;
            return Ok(Some(".Kernel".into()));
        }

        if let Some(interface) = interface.strip_prefix(EVERY) {
            let each = self.each(place, interface);
            let names = self.started(place, interface, &each, user)?;
            for (provider, name) in each.iter().zip(&names) {
                self.named(name).each_device = self.has_device(*provider);
            }
            return Ok(Some(every(&names)));
        }
        // What another import has types from comes with it, from whoever
        // provides that.
        let mut with: Vec<Place> = Vec::new();
        let mut takes_every = false;
        for other in &import.types_of {
            let (other, is_every) = match other.strip_prefix(EVERY) {
                Some(other) => (other, true),
                None => (other.as_str(), false),
            };
            takes_every |= is_every;
            for provider in self.each(place, other) {
                if !with.contains(&provider) {
                    with.push(provider);
                }
            }
        }
        // One that only hands on what it has from others brings those along.
        let makers = self.makers(&with, interface);
        takes_every |= makers != with;
        with = makers;
        let export = |p: &Place| self.component(*p).exports.iter().any(|e| e == interface);
        if with.iter().all(export) {
            if takes_every && (!with.is_empty() || self.each(place, interface).len() != 1) {
                let each = self.started(place, interface, &with, user)?;
                return Ok(Some(every(&each)));
            }
            if let [_] = with[..]
                && !import.optional
            {
                let each = self.started(place, interface, &with, user)?;
                return Ok(Some(format!(".Instance({})", quoted(&each[0]))));
            }
        }

        let own = &self.services[place.service];
        if !component.driver {
            match *self.inside(place, interface) {
                [] => {}
                [component] => {
                    let service = place.service;
                    return self.linked(Place { service, component }, same_client(user));
                }
                [a, b, ..] => bail!(
                    "{} and {} of its service both export {short}",
                    own.components[a].name,
                    own.components[b].name
                ),
            }
        }
        let providers = self.providers(|i| i == interface);
        if let Some((provides, provider)) = self.only(&short, &providers)? {
            if provides.restricted {
                if import.optional && !self.is_given(user[0], interface) {
                    return nothing();
                }
                self.check_given(place, user[0], interface)?;
            }
            return self.linked(provider, user);
        }
        let private = self.services.iter().find(|s| {
            s.components
                .iter()
                .any(|c| c.exports.iter().any(|e| e == interface))
        });
        match private {
            Some(s) => bail!(
                "{short} is private to the service {}, whose service.sqd does not provide it",
                s.name
            ),
            None if import.optional => nothing(),
            None => bail!("no service in the image provides {interface}"),
        }
    }

    /// Whether the component at `place` is the driver of a device.
    fn has_device(&self, place: Place) -> bool {
        let mut imports = self.component(place).imports.iter();
        imports.any(|i| [DEVICE, VIRTIO_DEVICE].contains(&i.interface.as_str()))
    }

    /// The components of the same service that the one at `place`, which is no
    /// driver, could have `interface` from, by number.
    fn inside(&self, place: Place, interface: &str) -> Vec<usize> {
        let components = &self.services[place.service].components;
        let exports = |c: &usize| components[*c].exports.iter().any(|e| e == interface);
        let mut inside: Vec<usize> = (0..components.len())
            .filter(|c| *c != place.component && exports(c))
            .collect();
        if inside.iter().any(|&c| !components[c].driver) {
            // Unless this one stands there itself.
            let between = exports(&place.component);
            inside.retain(|&c| components[c].driver == between);
        }
        inside
    }

    /// Every provider of `interface` for the component at `place`, but itself:
    /// those of its own service, or if it has none, one of each service that
    /// provides it.
    fn each(&self, place: Place, interface: &str) -> Vec<Place> {
        let service = place.service;
        if !self.component(place).driver {
            let inside = self.inside(place, interface);
            if !inside.is_empty() {
                let place = |component| Place { service, component };
                return inside.into_iter().map(place).collect();
            }
        }
        let providers = self.providers(|i| i == interface);
        let providers = providers.into_iter().map(|(_, provider)| provider);
        providers.filter(|&provider| provider != place).collect()
    }

    /// The components that make the resources of `interface` that `each` of
    /// these gives out: themselves, or if they only have them from others, those.
    fn makers(&self, each: &[Place], interface: &str) -> Vec<Place> {
        let mut found = each.to_vec();
        let mut makers = Vec::new();
        let mut next = 0;
        while let Some(&place) = found.get(next) {
            next += 1;
            let component = self.component(place);
            let exports = component.exports.iter().any(|e| e == interface);
            match component.imports.iter().find(|i| i.interface == interface) {
                Some(import) if !exports => {
                    for other in &import.types_of {
                        let other = other.strip_prefix(EVERY).unwrap_or(other);
                        for provider in self.each(place, other) {
                            if !found.contains(&provider) {
                                found.push(provider);
                            }
                        }
                    }
                }
                _ => makers.push(place),
            }
        }
        makers
    }

    /// The instances of `each` of these providers of `interface`, by name, for
    /// the component at `place`.
    fn started(
        &mut self,
        place: Place,
        interface: &str,
        each: &[Place],
        user: &[usize],
    ) -> Result<Vec<String>> {
        let mut names = Vec::new();
        for &provider in each {
            let inside = provider.service == place.service;
            let provided = self.services[provider.service].provides.iter();
            let restricted = provided
                .filter(|(p, _)| p.interface == interface)
                .any(|(p, _)| p.restricted);
            if restricted && !inside {
                self.check_given(place, user[0], interface)?;
            }
            let user = if inside { same_client(user) } else { user };
            names.push(self.provided(provider, user)?);
        }
        Ok(names)
    }

    /// The instance at `provider`, as a link names it.
    fn linked(&mut self, provider: Place, user: &[usize]) -> Result<Option<String>> {
        let name = self.provided(provider, user)?;
        Ok(Some(format!(".Instance({})", quoted(&name))))
    }

    /// The instance at `provider`, for `user` if it is per app.
    fn provided(&mut self, provider: Place, user: &[usize]) -> Result<String> {
        if self.started.contains(&provider) {
            bail!(
                "{} runs from boot on, so it cannot serve calls",
                self.component(provider).name
            );
        }
        let per_app = self.services[provider.service].is_per_app(provider.component);
        self.instance(provider, if per_app { user.to_vec() } else { Vec::new() })
    }

    /// The kernel's device for `import`, a device import of `component`.
    fn device(&mut self, component: &'a Component, import: &Import) -> Result<String> {
        if !component.driver {
            bail!("only a component in a service's drivers/ folder gets a device");
        }
        let Some(id) = &import.external_id else {
            bail!("the import does not say which device it is for");
        };
        let Some(device) = device_name(id) else {
            bail!("the kernel has no device for {id}");
        };
        if let Some((_, other)) = self.devices.iter().find(|(d, _)| *d == device) {
            bail!("the device for {id} is linked to {other} already");
        }
        self.devices.push((device.clone(), &component.name));
        Ok(format!(".Device({})", quoted(&device)))
    }

    /// Whether the init file gives `interface` to the service that the
    /// instance of the component at `place` works for.
    fn is_given(&self, service: usize, interface: &str) -> bool {
        let service = &self.services[service].name;
        let start = self.starts.iter().find(|s| s.service == *service);
        start.is_some_and(|s| s.give.iter().any(|g| is_named(interface, g)))
    }

    /// Fail unless the init file gives the restricted `interface` to the
    /// service that the instance of the component at `place` works for.
    fn check_given(&mut self, place: Place, service: usize, interface: &str) -> Result<()> {
        let short = squire_name(interface);
        if self.component(place).driver {
            bail!("{short} is restricted, and a driver is given nothing restricted");
        }
        let service = &self.services[service].name;
        let Some(start) = self.starts.iter().find(|s| s.service == *service) else {
            bail!("{short} is restricted, and the init file does not start {service}, so gives it nothing");
        };
        let Some(give) = start.give.iter().find(|g| is_named(interface, g)) else {
            bail!("{short} is restricted: it needs `give {short}` under `start {service}` in the init file");
        };
        self.used.push((service, give));
        Ok(())
    }
}

/// A link to every one of the instances `names`.
fn every(names: &[String]) -> String {
    let names: Vec<String> = names.iter().map(|name| quoted(name)).collect();
    format!(".Every([{}])", names.join(", "))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A component at `path` (in `services/`) with these imports, by the
    /// interface, `INTERFACE for ID`, `optional INTERFACE`, `every INTERFACE`
    /// or `INTERFACE with every INTERFACE` (for one it has types from; more
    /// can follow, after `with`), and
    /// these exports. `run` is the function.
    fn component(path: &str, imports: &[&str], exports: &[&str]) -> Component {
        let name = path.rsplit('/').next().unwrap();
        Component {
            name: name.into(),
            path: format!("services/{path}.wasm"),
            driver: path.contains("/drivers/"),
            imports: imports
                .iter()
                .map(|import| {
                    let path = import.strip_prefix("optional ");
                    let (import, optional) = (path.unwrap_or(import), path.is_some());
                    let mut parts = import.split(" with ");
                    let import = parts.next().unwrap();
                    let types_of = parts.map(ToString::to_string);
                    let types_of = types_of.collect();
                    let (interface, id) = match import.split_once(" for ") {
                        Some((interface, id)) => (interface, Some(id.to_string())),
                        None => (import, None),
                    };
                    Import {
                        // (A component calls one with every provider as it
                        // likes.)
                        name: interface.trim_start_matches(EVERY).into(),
                        interface: interface.into(),
                        types_of,
                        external_id: id,
                        optional,
                    }
                })
                .collect(),
            exports: exports
                .iter()
                .filter(|e| **e != "run")
                .map(ToString::to_string)
                .collect(),
            runs: exports.contains(&"run"),
        }
    }

    fn service(name: &str, provides: &str, components: Vec<Component>) -> Service {
        try_service(name, provides, components).unwrap()
    }

    fn try_service(name: &str, provides: &str, components: Vec<Component>) -> Result<Service> {
        Service::new(name.into(), &parse_service(provides).unwrap(), components)
    }

    const BLOCK: &str = "squire:block/block-device@0.1.0";
    const FILES: &str = "squire:storage/files@0.1.0";
    const ZONES: &str = "squire:storage/zones@0.1.0";
    const CACHE: &str = "squire:storage/compile-cache@0.1.0";
    const NET: &str = "squire:net/egress@0.1.0";
    const DISK: &str = "squire:virtio/device@0.1.0 for virtio:blk";

    fn storage() -> Service {
        service(
            "storage",
            "provide Files\nprovide Zones { restricted: true }\nprovide CompileCache { restricted: true }",
            vec![
                component("storage/store", &[CONSOLE, BLOCK], &[FILES, ZONES, CACHE]),
                component(
                    "storage/drivers/virtio-blk",
                    &[
                        CONSOLE,
                        "squire:virtio/dma@0.1.0",
                        "squire:virtio/virtqueue@0.1.0",
                        DISK,
                    ],
                    &[BLOCK],
                ),
            ],
        )
    }

    fn network() -> Service {
        service(
            "network",
            "provide Egress { per_app: true }",
            vec![component("network/egress", &[CONSOLE], &["run", NET])],
        )
    }

    /// A service that is an app of the same name, with these imports.
    fn app(name: &str, imports: &[&str]) -> Service {
        service(
            name,
            "",
            vec![component(&format!("{name}/{name}"), imports, &["run"])],
        )
    }

    fn graph(services: &[Service], init: &str) -> Result<String> {
        let graph = link(services, &parse_init(init).unwrap())?;
        Ok(graph.strip_prefix(HEADER).unwrap().to_string())
    }

    fn error(services: &[Service], init: &str) -> String {
        format!("{:#}", graph(services, init).expect_err("it should not link"))
    }

    #[test]
    fn links_follow_from_imports_and_exports() {
        let services = [
            storage(),
            network(),
            app("shell", &[CONSOLE, FILES, ZONES, NET, LAUNCHER]),
        ];
        assert_eq!(
            graph(
                &services,
                "start shell { give Launcher, give Zones, allow \"example.com\", allow \"*.example.com\" }"
            )
            .unwrap(),
            "
instance \"virtio-blk\" {
    component: \"services/storage/drivers/virtio-blk.wasm\"
    restart: true
    link console { from: .Kernel }
    link device { from: .Device(\"virtio-blk\") }
}

instance store {
    component: \"services/storage/store.wasm\"
    restart: true
    keep_compiled: true
    link \"block-device\" { from: .Instance(\"virtio-blk\") }
    link console { from: .Kernel }
}

instance \"shell-egress\" {
    component: \"services/network/egress.wasm\"
    link console { from: .Kernel }
    run {
        arg allow
        arg \"example.com\"
        arg \"*.example.com\"
    }
}

instance shell {
    component: \"services/shell/shell.wasm\"
    link console { from: .Kernel }
    link egress { from: .Instance(\"shell-egress\") }
    link files { from: .Instance(\"store\") }
    link launcher { from: .Kernel }
    link zones { from: .Instance(\"store\") }
    run { background: true }
}
"
        );
    }

    /// A component that serves what a driver does, by using the driver,
    /// stands between it and the rest of the service.
    #[test]
    fn a_component_can_stand_before_a_driver() {
        let storage = service(
            "storage",
            "provide Files",
            vec![
                component("storage/store", &[BLOCK], &[FILES]),
                component("storage/disks", &[BLOCK], &[BLOCK]),
                component("storage/drivers/virtio-blk", &[DISK], &[BLOCK]),
            ],
        );
        assert_eq!(
            graph(&[storage, app("shell", &[FILES])], "start shell").unwrap(),
            r#"
instance "virtio-blk" {
    component: "services/storage/drivers/virtio-blk.wasm"
    restart: true
    link device { from: .Device("virtio-blk") }
}

instance disks {
    component: "services/storage/disks.wasm"
    restart: true
    link "block-device" { from: .Instance("virtio-blk") }
}

instance store {
    component: "services/storage/store.wasm"
    restart: true
    link "block-device" { from: .Instance("disks") }
}

instance shell {
    component: "services/shell/shell.wasm"
    link files { from: .Instance("store") }
    run { background: true }
}
"#
        );
    }

    /// `use every`: the providers in the same service, or else in all others,
    /// and the interfaces that come with their types.
    #[test]
    fn an_import_can_have_every_provider() {
        const VOLUMES: &str = "squire:storage/volumes@0.1.0";
        let every = format!("every {VOLUMES}");
        let files = format!("{FILES} with {every}");
        let system = |name: &str, provides: &str| {
            let system = component(&format!("{name}/{name}"), &[], &[VOLUMES, FILES]);
            service(name, provides, vec![system])
        };
        let links = |services: &[Service], init: &str| {
            let graph = graph(services, init).unwrap();
            let (_, shell) = graph.split_once("instance shell {\n").unwrap();
            let links = shell.lines().filter(|line| line.contains("link"));
            links.map(|line| line.trim().to_string()).collect::<Vec<_>>()
        };
        let shell = || app("shell", &[&every, &files]);
        let open = "provide Volumes";
        assert_eq!(
            links(
                &[system("fat", open), system("ext4", open), shell()],
                "start shell"
            ),
            [
                r#"link files { from: .Every(["fat", "ext4"]) }"#,
                r#"link volumes { from: .Every(["fat", "ext4"]) }"#,
            ]
        );
        assert_eq!(
            links(&[shell()], "start shell"),
            [
                "link files { from: .Every([]) }",
                "link volumes { from: .Every([]) }"
            ]
        );
        // One of them has to be given.
        let services = [
            system("fat", open),
            system("ext4", "provide Volumes { restricted: true }"),
            shell(),
        ];
        let refused = error(&services, "start shell");
        assert!(refused.contains("Volumes is restricted"), "{refused}");
        let given = links(&services, "start shell { give Volumes }");
        assert_eq!(given[1], r#"link volumes { from: .Every(["fat", "ext4"]) }"#);
        // Those of the same service come before others, and what stands
        // between them and the rest uses every driver.
        let block = format!("every {BLOCK}");
        let drivers = service(
            "shell",
            "",
            vec![
                component("shell/shell", &[&block], &["run"]),
                component("shell/disks", &[&block], &[BLOCK]),
                component("shell/drivers/card", &[], &[BLOCK]),
                component("shell/drivers/stick", &[DISK], &[BLOCK]),
            ],
        );
        let graph = graph(&[drivers, system("fat", open)], "start shell").unwrap();
        let every: Vec<&str> = graph.lines().filter(|line| line.contains(".Every")).collect();
        assert_eq!(
            every,
            [
                r#"    link "block-device" { from: .Every(["card", "stick"]) }"#,
                r#"    link "block-device" { from: .Every(["disks"]) }"#,
            ]
        );
        // The machine can have more than one of the device.
        let each = graph.lines().filter(|line| line.contains("each_device"));
        assert_eq!(each.count(), 1);
        let (_, stick) = graph.split_once("instance stick {\n").unwrap();
        assert!(stick.starts_with("    component: \"services/shell/drivers/stick.wasm\"\n    restart: true\n    each_device: true\n"), "{stick}");
    }

    /// The interfaces that come with the types of `use every`: they have to be
    /// given like any other, and have the providers of all that use them.
    #[test]
    fn types_come_from_every_provider() {
        const VOLUMES: &str = "squire:storage/volumes@0.1.0";
        const ARCHIVES: &str = "squire:storage/archives@0.1.0";
        let system = |name: &str, provides: &str, exports: &[&str]| {
            let system = component(&format!("{name}/{name}"), &[], exports);
            service(name, provides, vec![system])
        };
        let (volumes, archives) = (format!("every {VOLUMES}"), format!("every {ARCHIVES}"));
        let files = format!("{FILES} with {volumes}");
        let files_link = |services: &[Service], init: &str| {
            let graph = graph(services, init).unwrap();
            let (_, shell) = graph.split_once("instance shell {\n").unwrap();
            let link = shell.lines().find(|line| line.contains("link files"));
            link.unwrap().trim().to_string()
        };

        // A restricted one needs a `give` of its own.
        let services = [
            system(
                "fat",
                "provide Volumes\nprovide Files { restricted: true }",
                &[VOLUMES, FILES],
            ),
            app("shell", &[&volumes, &files]),
        ];
        let refused = error(&services, "start shell");
        assert!(refused.contains("Files is restricted"), "{refused}");
        assert_eq!(
            files_link(&services, "start shell { give Files }"),
            r#"link files { from: .Every(["fat"]) }"#
        );

        // Two that share it.
        let both = format!("{files} with {archives}");
        let services = [
            system("fat", "provide Volumes", &[VOLUMES, FILES]),
            system("tar", "provide Archives", &[ARCHIVES, FILES]),
            app("shell", &[&volumes, &archives, &both]),
        ];
        assert_eq!(
            files_link(&services, "start shell"),
            r#"link files { from: .Every(["fat", "tar"]) }"#
        );

        // One that all of another's come from as well.

        let both = format!("{files} with {ZONES}");
        let services = [
            system("fat", "provide Volumes", &[VOLUMES, FILES]),
            system("store", "provide Zones", &[ZONES, FILES]),
            app("shell", &[&volumes, ZONES, &both]),
            app("clock", &[ZONES, &format!("{FILES} with {ZONES}")]),
        ];
        assert_eq!(
            files_link(&services, "start clock\nstart shell"),
            r#"link files { from: .Every(["fat", "store"]) }"#
        );
        let clock = graph(&services, "start clock").unwrap();
        assert!(
            clock.contains(r#"link files { from: .Instance("store") }"#),
            "{clock}"
        );

        // With no volumes, there can still be files.
        let services = [
            system("store", "provide Files", &[FILES]),
            app("shell", &[&volumes, &files]),
        ];
        assert_eq!(
            files_link(&services, "start shell"),
            "link files { from: .Instance(\"store\") }"
        );
    }

    /// Who gets files from a component that opens those of others is linked to
    /// the others for what is done with them.
    #[test]
    fn types_come_from_whoever_makes_them() {
        const VOLUMES: &str = "squire:storage/volumes@0.1.0";
        const PLACES: &str = "squire:storage/places@0.1.0";
        let volumes = format!("every {VOLUMES}");
        let from_both = format!("{FILES} with {ZONES} with {volumes}");
        let storage = |places: &[&str]| {
            service(
                "storage",
                "provide Places",
                vec![
                    component("storage/store", &[], &[ZONES, FILES]),
                    component("storage/fat", &[], &[VOLUMES, FILES]),
                    component("storage/files", places, &[PLACES]),
                ],
            )
        };
        let shell = || app("shell", &[PLACES, &format!("{FILES} with {PLACES}")]);
        let links = |places: &[&str]| {
            let graph = graph(&[storage(places), shell()], "start shell").unwrap();
            let (_, shell) = graph.split_once("instance shell {\n").unwrap();
            shell
                .lines()
                .skip(1)
                .take(2)
                .map(|line| line.trim().to_string())
                .collect::<Vec<_>>()
        };
        let places = r#"link places { from: .Instance("files") }"#;
        assert_eq!(
            links(&[ZONES, &volumes, &from_both]),
            [r#"link files { from: .Every(["store", "fat"]) }"#, places]
        );
        assert_eq!(
            links(&[ZONES, &format!("{FILES} with {ZONES}")]),
            [r#"link files { from: .Every(["store"]) }"#, places]
        );
    }

    /// One that stands for all the others is not one of them.
    #[test]
    fn every_provider_is_every_other_one() {
        let every = format!("every {BLOCK}");
        let services = [
            service(
                "card",
                "provide BlockDevice",
                vec![component("card/card", &[], &[BLOCK])],
            ),
            service(
                "mirror",
                "provide BlockDevice",
                vec![component("mirror/mirror", &[&every], &[BLOCK, "run"])],
            ),
        ];
        let graph = graph(&services, "start mirror").unwrap();
        assert!(
            graph.contains(r#"link "block-device" { from: .Every(["card"]) }"#),
            "{graph}"
        );
    }

    /// Each service using a per-app one gets an instance of it, with its
    /// own hosts; they share everything else. One allowed no hosts gets an
    /// egress that was never configured, which refuses every host.
    #[test]
    fn per_app_services_have_an_instance_for_each_user() {
        let services = [network(), app("mail", &[NET]), app("chat", &[NET])];
        assert_eq!(
            graph(&services, "start mail { allow \"mail.example\" }\nstart chat").unwrap(),
            "
instance \"mail-egress\" {
    component: \"services/network/egress.wasm\"
    link console { from: .Kernel }
    run {
        arg allow
        arg \"mail.example\"
    }
}

instance mail {
    component: \"services/mail/mail.wasm\"
    link egress { from: .Instance(\"mail-egress\") }
    run { background: true }
}

instance \"chat-egress\" {
    component: \"services/network/egress.wasm\"
    restart: true
    link console { from: .Kernel }
}

instance chat {
    component: \"services/chat/chat.wasm\"
    link egress { from: .Instance(\"chat-egress\") }
    run { background: true }
}
"
        );
    }

    /// The components of a service that are per app are the app's together:
    /// its HTTP goes out through its own egress, and its raw connections
    /// through the same one.
    #[test]
    fn per_app_components_of_a_service_are_the_same_app_s() {
        let http = "squire:net/http@0.1.0";
        let network = service(
            "network",
            "provide Http { per_app: true }\nprovide Egress { per_app: true }",
            vec![
                component("network/egress", &[], &["run", NET]),
                component("network/http", &[NET], &[http]),
            ],
        );
        let services = [network, app("shell", &[http]), app("chat", &[http, NET])];
        assert_eq!(
            graph(
                &services,
                "start shell { allow \"a.example\" }\nstart chat { allow \"b.example\" }"
            )
            .unwrap(),
            "
instance \"shell-egress\" {
    component: \"services/network/egress.wasm\"
    run {
        arg allow
        arg \"a.example\"
    }
}

instance \"shell-http\" {
    component: \"services/network/http.wasm\"
    restart: true
    link egress { from: .Instance(\"shell-egress\") }
}

instance shell {
    component: \"services/shell/shell.wasm\"
    link http { from: .Instance(\"shell-http\") }
    run { background: true }
}

instance \"chat-egress\" {
    component: \"services/network/egress.wasm\"
    run {
        arg allow
        arg \"b.example\"
    }
}

instance \"chat-http\" {
    component: \"services/network/http.wasm\"
    restart: true
    link egress { from: .Instance(\"chat-egress\") }
}

instance chat {
    component: \"services/chat/chat.wasm\"
    link egress { from: .Instance(\"chat-egress\") }
    link http { from: .Instance(\"chat-http\") }
    run { background: true }
}
"
        );
    }

    /// What a service is given and allowed goes for the per-app components
    /// that work for it, however far down.
    #[test]
    fn what_works_for_a_service_gets_what_it_is_given() {
        let shells = "squire:shells/shells@0.1.0";
        let shell = service(
            "shell",
            "provide Shells { restricted: true, per_app: true }",
            vec![component("shell/shell", &[ZONES, NET, LAUNCHER], &[shells])],
        );
        let services = [
            storage(),
            network(),
            shell,
            app("terminal", &[shells]),
            app("ssh", &[shells]),
        ];
        let given = "give Launcher, give Zones, give Shells";
        let init = format!(
            "start terminal {{ {given}, allow \"a.example\" }}\nstart ssh {{ {given}, config: \"system/keys\" }}"
        );
        let linked = graph(&services, &init).unwrap();
        assert!(
            linked.ends_with(
                "
instance \"terminal-shell-egress\" {
    component: \"services/network/egress.wasm\"
    link console { from: .Kernel }
    run {
        arg allow
        arg \"a.example\"
    }
}

instance \"terminal-shell\" {
    component: \"services/shell/shell.wasm\"
    restart: true
    link egress { from: .Instance(\"terminal-shell-egress\") }
    link launcher { from: .Kernel }
    link zones { from: .Instance(\"store\") }
}

instance terminal {
    component: \"services/terminal/terminal.wasm\"
    link shells { from: .Instance(\"terminal-shell\") }
    run { background: true }
}

instance \"ssh-shell-egress\" {
    component: \"services/network/egress.wasm\"
    restart: true
    link console { from: .Kernel }
}

instance \"ssh-shell\" {
    component: \"services/shell/shell.wasm\"
    restart: true
    link egress { from: .Instance(\"ssh-shell-egress\") }
    link launcher { from: .Kernel }
    link zones { from: .Instance(\"store\") }
}

instance ssh {
    component: \"services/ssh/ssh.wasm\"
    link shells { from: .Instance(\"ssh-shell\") }
    run {
        background: true
        config: \"system/keys\"
    }
}
"
            ),
            "{linked}"
        );
        assert!(
            error(&services, "start terminal { give Shells, give Zones }").ends_with(
                "Launcher is restricted: it needs `give Launcher` under `start terminal` in the init file"
            )
        );
    }

    /// A service cannot get hosts that are not its own, nor an egress that
    /// nothing could configure.
    #[test]
    fn only_started_services_are_allowed_hosts() {
        let http = "squire:http/http@0.1.0";
        let services = [
            network(),
            service(
                "http",
                "provide Http",
                vec![component("http/http", &[NET], &[http])],
            ),
            app("shell", &[http]),
            app("shell-http", &[NET]),
        ];
        let message = error(
            &services,
            "start \"shell-http\" { allow \"secret.example\" }\nstart shell",
        );
        assert!(
            message.ends_with(
                "http uses Egress, but the init file does not start it, so cannot allow it any hosts"
            ),
            "{message}"
        );
        let shared = service(
            "network",
            "provide Egress",
            vec![component("network/egress", &[], &["run", NET])],
        );
        assert!(error(&[shared, app("shell", &[NET])], "start shell").contains("has to be provided per app"));
    }

    /// What a component can do without need not be there, or be given; the
    /// graph says that nothing is.
    #[test]
    fn optional_imports_can_have_no_provider() {
        let optional = |interface: &str| format!("optional {interface}");
        let (files, zones, launcher) = (optional(FILES), optional(ZONES), optional(LAUNCHER));
        let shell = || app("shell", &[&files, &zones, &launcher, LINK]);
        let links = |services: &[Service], init: &str| {
            let graph = graph(services, init).unwrap();
            let (_, links) = graph.split_once("shell.wasm\"\n").unwrap();
            links.to_string()
        };
        assert_eq!(
            links(&[shell()], "start shell"),
            "    link files { from: .Nothing }\n    link launcher { from: .Nothing }\n    link zones { from: .Nothing }\n    run { background: true }
}
"
        );
        // Provided, but not given.
        assert_eq!(
            links(&[storage(), shell()], "start shell"),
            "    link files { from: .Instance(\"store\") }\n    link launcher { from: .Nothing }\n    link zones { from: .Nothing }\n    run { background: true }
}
"
        );
        assert_eq!(
            links(&[storage(), shell()], "start shell { give Zones, give Launcher }"),
            "    link files { from: .Instance(\"store\") }\n    link launcher { from: .Kernel }\n    link zones { from: .Instance(\"store\") }\n    run { background: true }
}
"
        );
        // One that is there, but private, is a mistake.
        let block = optional(BLOCK);
        assert!(error(&[storage(), app("shell", &[&block])], "start shell").contains("is private to"));
        assert_eq!(LINK.split('@').next(), Some(lang::module::LINK));
    }

    /// The order of the start lines does not matter, even if a service's
    /// component is there for another service.
    #[test]
    fn gives_may_be_used_by_a_component_started_later() {
        let search = "squire:search/search@0.1.0";
        let notes = || {
            service(
                "notes",
                "provide Search",
                vec![
                    component("notes/notes", &[], &["run"]),
                    component("notes/indexer", &[ZONES], &[search]),
                ],
            )
        };
        for init in [
            "start notes { give Zones }\nstart shell",
            "start shell\nstart notes { give Zones }",
        ] {
            graph(&[storage(), notes(), app("shell", &[search])], init).unwrap();
        }
    }

    /// A component that could run, but serves calls instead, is restarted.
    #[test]
    fn what_is_not_run_is_restarted() {
        let search = "squire:search/search@0.1.0";
        let services = [
            service(
                "search",
                "provide Search",
                vec![component("search/search", &[], &["run", search])],
            ),
            app("shell", &[search]),
        ];
        let graph = graph(&services, "start shell").unwrap();
        assert!(graph.contains("search.wasm\"\n    restart: true\n"), "{graph}");
        assert!(graph.contains("shell.wasm\"\n    link"), "{graph}");
    }

    #[test]
    fn a_provider_is_there_and_the_only_one() {
        assert_eq!(
            error(&[app("shell", &[FILES])], "start shell"),
            "linking squire:storage/files@0.1.0 of services/shell/shell.wasm: \
             no service in the image provides squire:storage/files@0.1.0"
        );
        let other = service(
            "other",
            "provide Files",
            vec![component("other/other", &[], &[FILES])],
        );
        assert_eq!(
            error(&[storage(), other, app("shell", &[FILES])], "start shell"),
            "linking squire:storage/files@0.1.0 of services/shell/shell.wasm: \
             the services storage and other both provide Files: only one may"
        );
        let twins = service(
            "twins",
            "",
            vec![
                component("twins/main", &[FILES], &["run"]),
                component("twins/a", &[], &[FILES]),
                component("twins/b", &[], &[FILES]),
            ],
        );
        assert!(error(&[twins], "start twins").ends_with("a and b of its service both export Files"));
    }

    #[test]
    fn a_service_s_insides_are_private() {
        let message = error(&[storage(), app("shell", &[BLOCK])], "start shell");
        assert!(message.ends_with(
            "BlockDevice is private to the service storage, whose service.sqd does not provide it"
        ));
    }

    #[test]
    fn restricted_interfaces_are_given() {
        let services = [storage(), app("shell", &[ZONES, LAUNCHER])];
        assert!(
            error(&services, "start shell { give Launcher }")
                .ends_with("Zones is restricted: it needs `give Zones` under `start shell` in the init file")
        );
        assert!(error(&services, "start shell { give Zones }").ends_with(
            "Launcher is restricted: it needs `give Launcher` under `start shell` in the init file"
        ));
        // By a service that is only used, not started.
        let indexer = service(
            "indexer",
            "provide Search",
            vec![component(
                "indexer/indexer",
                &[ZONES],
                &["squire:search/search@0.1.0"],
            )],
        );
        let user = app("shell", &["squire:search/search@0.1.0"]);
        assert!(
            error(&[storage(), indexer, user], "start shell")
                .ends_with("the init file does not start indexer, so gives it nothing")
        );
    }

    #[test]
    fn what_the_init_graph_says_is_used() {
        assert_eq!(
            error(
                &[storage(), app("shell", &[FILES])],
                "start shell { give Files, give Launcher }"
            ),
            "the init file gives Files to shell, which does not use it, or could use it anyway"
        );
        assert_eq!(
            error(&[app("shell", &[])], "start shell { allow \"example.com\" }"),
            "the init file allows shell hosts, but neither it nor what it uses needs Egress for it"
        );
        assert_eq!(
            error(&[], "start shell"),
            "the init file starts shell, but there is no such service"
        );
        assert_eq!(
            error(&[storage()], "start storage"),
            "the init file starts storage, but none of its components exports run"
        );
    }

    #[test]
    fn devices_are_for_drivers() {
        assert!(
            error(&[app("shell", &[DISK])], "start shell")
                .ends_with("only a component in a service's drivers/ folder gets a device")
        );
        let driver = |import: &str| {
            service(
                "shell",
                "",
                vec![
                    component("shell/shell", &[BLOCK], &["run"]),
                    component("shell/drivers/disk", &[import], &[BLOCK]),
                ],
            )
        };
        assert!(
            error(&[driver(VIRTIO_DEVICE)], "start shell")
                .ends_with("the import does not say which device it is for")
        );
        assert!(
            error(
                &[driver("squire:virtio/device@0.1.0 for pci:8086,100e")],
                "start shell"
            )
            .ends_with("the kernel has no device for pci:8086,100e")
        );
        assert!(
            error(&[storage(), driver(DISK)], "start shell")
                .ends_with("the device for virtio:blk is linked to virtio-blk already")
        );
        assert!(
            error(&[driver(LAUNCHER)], "start shell { give Launcher }")
                .ends_with("Launcher is restricted, and a driver is given nothing restricted")
        );
        assert!(
            error(&[app("shell", &[POWER])], "start shell")
                .ends_with("Power is restricted: it needs `give Power` under `start shell` in the init file")
        );
    }

    /// A driver uses what services provide, not the insides of its own.
    #[test]
    fn drivers_do_not_use_their_service_s_insides() {
        let inside = "squire:shell/inside@0.1.0";
        let shell = service(
            "shell",
            "",
            vec![
                component("shell/shell", &[BLOCK], &["run"]),
                component("shell/helper", &[], &[inside]),
                component("shell/drivers/disk", &[inside], &[BLOCK]),
            ],
        );
        assert!(error(&[shell], "start shell").contains("Inside is private to the service shell"));
    }

    #[test]
    fn components_do_not_use_each_other_in_a_circle() {
        let (x, y) = ("squire:x/x@0.1.0", "squire:y/y@0.1.0");
        let services = [
            service("a", "provide X", vec![component("a/a", &[y], &[x])]),
            service("b", "provide Y", vec![component("b/b", &[x], &[y])]),
            app("shell", &[x]),
        ];
        assert!(
            error(&services, "start shell")
                .ends_with("components use each other in a circle, so none can start first: a uses b uses a")
        );
    }

    /// A component the graph spawns serves no calls (`wit/init.wit`).
    #[test]
    fn nothing_links_to_what_runs_from_boot_on() {
        let x = "squire:x/x@0.1.0";
        let services = [
            service(
                "server",
                "provide X",
                vec![component("server/server", &[], &["run", x])],
            ),
            app("shell", &[x]),
        ];
        assert!(
            error(&services, "start shell\nstart server")
                .ends_with("server runs from boot on, so it cannot serve calls")
        );
    }

    #[test]
    fn names_are_clear() {
        let twice = [
            service("a", "", vec![component("a/same", &[], &[])]),
            service("b", "", vec![component("b/same", &[], &[])]),
        ];
        assert_eq!(
            error(&twice, ""),
            "services/a/same.wasm and services/b/same.wasm have the same name"
        );
        assert_eq!(
            error(&[service("a", "", vec![component("a/init", &[], &[])])], ""),
            "services/a/init.wasm: init is not a name for a component"
        );
        // Two interfaces of one name are written in full.
        let (one, two) = ("squire:one/port@0.1.0", "squire:two/port@0.1.0");
        let services = [
            service(
                "p",
                "provide \"squire:one/Port\"\nprovide \"squire:two/Port\"",
                vec![component("p/p", &[], &[one, two])],
            ),
            app("shell", &[one, two]),
        ];
        let graph = graph(&services, "start shell").unwrap();
        assert!(
            graph.contains(&format!(
                "    link \"{one}\" {{ from: .Instance(\"p\") }}\n    link \"{two}\" {{ from: .Instance(\"p\") }}\n"
            )),
            "{graph}"
        );
    }

    #[test]
    fn services_provide_what_one_component_exports() {
        let provided = |provides: &str| {
            let components = vec![
                component("s/a", &[], &[FILES, ZONES, BLOCK]),
                component("s/b", &[], &[BLOCK]),
            ];
            try_service("s", provides, components)
                .expect_err("it should not load")
                .to_string()
        };
        assert_eq!(
            provided("provide Egress"),
            "the service s provides Egress, but none of its components exports it"
        );
        assert_eq!(
            provided("provide BlockDevice"),
            format!("the service s provides BlockDevice, which could be {BLOCK} of a or {BLOCK} of b")
        );
        assert_eq!(
            provided("provide Files { per_app: true }\nprovide Zones"),
            "the service s provides Files and Zones from a: both have to be per app, or neither"
        );
    }

    #[test]
    fn repeats_are_errors() {
        let file = Path::new("a.sqd");
        let service = |text: &str| shown(&parse_service(text).unwrap_err(), file).to_string();
        assert_eq!(
            service("provide A\nprovide A { restricted: true }"),
            "a.sqd:2:9: type error[data-file]: A is provided twice"
        );
        let init = |text: &str| shown(&parse_init(text).unwrap_err(), file).to_string();
        assert_eq!(
            init("start shell { give A, give B, give A }\nstart shell"),
            "a.sqd:2:7: type error[data-file]: shell is started twice\n\
             a.sqd:1:36: type error[data-file]: A is given twice"
        );
    }

    #[test]
    fn allowed_hosts_are_hosts() {
        let allow = |host: &str| parse_init(&format!("start shell {{ allow \"{host}\" }}"));
        for host in ["example.com", "*.example.com", "10.0.2.2", "my-host"] {
            assert!(allow(host).is_ok(), "{host}");
        }
        for host in [
            "",
            "*.",
            "a.com b.com",
            "a.com # x",
            "a.com\\nrun shell-egress dns 1.2.3.4",
            "dns",
        ] {
            let errors = allow(host).unwrap_err();
            assert!(errors[0].message.contains("is not a host"), "{host}");
        }
    }

    #[test]
    fn interfaces_go_by_their_squire_names() {
        for name in [
            "CompileCache",
            "squire:storage/CompileCache",
            "squire:storage/CompileCache@0.1.0",
        ] {
            assert!(is_named(CACHE, name), "{name}");
        }
        for name in [
            "compile-cache",
            "CompileCache@0.2.0",
            "squire:net/CompileCache",
            CACHE,
        ] {
            assert!(!is_named(CACHE, name), "{name}");
        }
    }

    /// What the kernel provides here is what `wit/init.wit` says it does.
    #[test]
    fn the_kernel_provides_its_capabilities() {
        let wit = Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/../../wit"));
        let (resolve, _) = lang::wit::load_wits_for(&[wit], None).unwrap();
        let (_, world) = resolve
            .worlds
            .iter()
            .find(|(_, w)| w.name == "capabilities")
            .unwrap();
        let mut capabilities: Vec<String> = world
            .imports
            .iter()
            .filter_map(|(_, item)| match item {
                WorldItem::Interface { id, .. } => resolve.id_of(*id),
                _ => None,
            })
            .collect();
        capabilities.sort();
        let mut known = [
            &KERNEL[..],
            &KERNEL_RESTRICTED,
            &[DEVICE, VIRTIO_DEVICE],
            &DEVICE_TYPES,
            &VIRTIO_TYPES,
        ]
        .concat();
        known.sort();
        assert_eq!(capabilities, known);
    }
}
