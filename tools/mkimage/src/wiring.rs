//! `wire`: works out how the services in the boot image are linked, and
//! writes the composition graph init follows at boot (`system/boot.graph`).
//!
//! A service is a folder of components, `services/NAME/` in the image: its
//! drivers in `drivers/`, the rest beside it. Its `service` file
//! (`services/NAME/service` in the repository) says what it provides, and
//! everything else in the folder is private to it:
//!
//! ```text
//! # A comment.
//! provides files                  any component may link to it
//! provides zones restricted       only one the init graph gives it to
//! provides egress per app         each service using it gets an instance
//! ```
//!
//! The init graph (`system/init.graph`) holds only what the system decides:
//!
//! ```text
//! start shell                     start the service at boot
//!     give launcher zones         the restricted interfaces it gets
//!     allow example.com           the hosts its egress lets it reach
//! ```
//!
//! An interface is named as in the composition graph: by its full name
//! (`squire:storage/files@0.1.0`) or just its own (`files`).
//!
//! The rest follows from what each component imports and exports. An import
//! is linked to the first of these that has it:
//!
//! 1. The kernel: the console and the clocks for anyone, a device only for
//!    a driver (its import says which, by ID), and the launcher only for a
//!    service it is given to.
//! 2. Another component of the same service, except for a driver.
//! 3. The one service that provides it, if it is not restricted, or is
//!    given.
//!
//! Anything else is an error, and so no image: an import nobody provides,
//! one that two could, or one its component may not have. What the graph
//! starts is what the init graph's services need, and the compile cache,
//! which the kernel uses if a service provides it.

use crate::{load, parse_file};
use squire_runtime::{
    CLOCK, CONSOLE, DEVICE, DEVICE_TYPES, LAUNCHER, TIMER, VIRTIO_DEVICE, VIRTIO_TYPES, WALL_CLOCK,
};
use std::collections::BTreeMap;
use std::fmt::Write;
use std::fs;
use std::path::{Path, PathBuf};
use wasmtime::error::Context;
use wasmtime::{Error, Result, bail};
use wit_parser::decoding::{DecodedWasm, decode};
use wit_parser::{WorldItem, WorldKey};

/// What the kernel provides to every component.
const KERNEL: [&str; 4] = [CONSOLE, CLOCK, TIMER, WALL_CLOCK];

/// The interface the kernel keeps compiled code through.
const COMPILE_CACHE: &str = "squire:storage/compile-cache";

/// The interface that `allow` configures the provider of.
const EGRESS: &str = "squire:net/egress";

/// Write the graph for the services among `files` (`PATH=FILE`, as for
/// `build`) to `graph`, from the init graph `init` and the `service` files
/// in `services`; with `check`, fail if it is not what is there.
pub fn wire(
    init: &Path,
    services: &Path,
    graph: &Path,
    files: &[PathBuf],
    wit: &Path,
    check: bool,
) -> Result<()> {
    let read = |file: &Path| fs::read_to_string(file).with_context(|| format!("reading {}", file.display()));
    let starts = parse_init(&read(init)?).with_context(|| format!("in {}", init.display()))?;

    let mut found = BTreeMap::new();
    for entry in fs::read_dir(services).with_context(|| format!("reading {}", services.display()))? {
        let folder = entry?.path();
        let file = folder.join("service");
        let name = folder
            .file_name()
            .and_then(|n| n.to_str())
            .with_context(|| format!("{} is not UTF-8", folder.display()))?;
        let provides = parse_service(&read(&file)?).with_context(|| format!("in {}", file.display()))?;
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
            bail!("{path}: {} has no {service}/service", services.display());
        };
        let name = name
            .strip_suffix(".wasm")
            .with_context(|| format!("{path} is not a component"))?;
        components.push(Component::decode(name, &path, driver, &load(&file, Some(wit))?)?);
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

/// A `provides` line of a `service` file.
#[derive(Clone, Debug, PartialEq)]
struct Provides {
    /// As written, or in [`Service`] the interface's full name.
    interface: String,
    restricted: bool,
    per_app: bool,
}

/// A `start` line of the init graph, and those under it.
#[derive(Debug, Default, PartialEq)]
struct Start {
    service: String,
    give: Vec<String>,
    allow: Vec<String>,
}

/// The lines of `text` that say something: number, whether it is indented,
/// and words.
fn lines(text: &str) -> impl Iterator<Item = (usize, bool, Vec<&str>)> {
    text.lines().enumerate().filter_map(|(i, line)| {
        let code = line.split('#').next().unwrap_or("");
        let words: Vec<&str> = code.split_whitespace().collect();
        (!words.is_empty()).then(|| (i + 1, code.starts_with([' ', '\t']), words))
    })
}

fn parse_service(text: &str) -> Result<Vec<Provides>> {
    let mut provides: Vec<Provides> = Vec::new();
    for (line, _, words) in lines(text) {
        let (interface, restricted, per_app) = match *words.as_slice() {
            ["provides", interface] => (interface, false, false),
            ["provides", interface, "restricted"] => (interface, true, false),
            ["provides", interface, "per", "app"] => (interface, false, true),
            ["provides", interface, "restricted", "per", "app"] => (interface, true, true),
            _ => bail!("line {line}: expected provides INTERFACE [restricted] [per app]"),
        };
        if provides.iter().any(|p| p.interface == interface) {
            bail!("line {line}: {interface} is provided twice");
        }
        provides.push(Provides {
            interface: interface.into(),
            restricted,
            per_app,
        });
    }
    Ok(provides)
}

fn parse_init(text: &str) -> Result<Vec<Start>> {
    let mut starts: Vec<Start> = Vec::new();
    for (line, indented, words) in lines(text) {
        match (indented, words.as_slice()) {
            (false, ["start", service]) => {
                if starts.iter().any(|s| s.service == *service) {
                    bail!("line {line}: {service} is started twice");
                }
                starts.push(Start {
                    service: service.to_string(),
                    ..Start::default()
                });
            }
            (true, [verb @ ("give" | "allow"), what @ ..]) if !what.is_empty() => {
                let Some(start) = starts.last_mut() else {
                    bail!("line {line}: {verb} belongs under a start line");
                };
                let list = match *verb {
                    "give" => &mut start.give,
                    _ => &mut start.allow,
                };
                for word in what {
                    if list.iter().any(|w| w == word) {
                        bail!("line {line}: {word} is there twice");
                    }
                    list.push(word.to_string());
                }
            }
            _ => bail!(
                "line {line}: expected start SERVICE, or under it, indented, give INTERFACE... or allow HOST..."
            ),
        }
    }
    Ok(starts)
}

/// An import of a component.
#[derive(Clone, Debug)]
struct Import {
    /// The interface's full name, or the name the component gave it.
    name: String,
    /// The interface's full name.
    interface: String,
    /// The device it is for.
    external_id: Option<String>,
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
        for (key, item) in &world.imports {
            match item {
                WorldItem::Interface { id, external_id, .. } => component.imports.push(Import {
                    name: resolve.name_world_key(key),
                    interface: interface(key, *id)?,
                    external_id: external_id.clone(),
                }),
                WorldItem::Function(f) => bail!(
                    "{path} imports the function {}: only interfaces can be linked",
                    f.name
                ),
                WorldItem::Type { .. } => {}
            }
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
                    short_name(&p.interface),
                    short_name(&q.interface),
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

/// Whether `written`, a full name or a short one, names `interface`.
fn is_named(interface: &str, written: &str) -> bool {
    interface == written || short_name(interface) == written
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
/// by number, after those it is for itself if that one is per app too.
/// Empty for an instance that is shared.
type Client = Vec<usize>;

/// An instance the graph starts.
struct Instance {
    place: Place,
    client: Client,
    name: String,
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
        graph: HEADER.into(),
    };
    linker.link()?;
    Ok(linker.graph)
}

const HEADER: &str = "\
# Generated by squire-mkimage from system/init.graph, the services' service
# files (services/NAME/service) and what their components import and export.
# Do not edit: change those and run tools/build-image.sh --wire.
#
# Init follows it at boot (system/init has the syntax). Its links are all
# that each component can use, so a change here is a change in what a
# component can do.
";

struct Linker<'a> {
    services: &'a [Service],
    starts: &'a [Start],
    /// The component each of `starts` runs.
    started: Vec<Place>,
    /// Those in the graph so far.
    instances: Vec<Instance>,
    /// Those whose providers are being started, outermost first.
    starting: Vec<Place>,
    /// The devices linked so far, and to which component.
    devices: Vec<(String, &'a str)>,
    /// The `give`s used so far: the service, and the interface as written.
    used: Vec<(&'a str, &'a str)>,
    /// The services whose `allow` has configured their egress.
    allowed: Vec<&'a str>,
    graph: String,
}

impl<'a> Linker<'a> {
    fn link(&mut self) -> Result<()> {
        let (services, starts) = (self.services, self.starts);
        let mut names: Vec<&Component> = Vec::new();
        for component in services.iter().flat_map(|s| &s.components) {
            if matches!(&*component.name, "kernel" | "init") {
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
            writeln!(self.graph, "keep-compiled {cache}")?;
        }
        for place in self.started.clone() {
            let name = self.instance(place, Vec::new())?;
            writeln!(self.graph, "spawn {name}")?;
        }
        // Once everything is linked: another service may be what starts a
        // component that uses them.
        for start in starts {
            for give in &start.give {
                if !self.used.contains(&(start.service.as_str(), give.as_str())) {
                    bail!(
                        "the init graph gives {give} to {}, which does not use it, or could use it anyway",
                        start.service
                    );
                }
            }
            if !start.allow.is_empty() && !self.allowed.contains(&start.service.as_str()) {
                bail!(
                    "the init graph allows {} hosts, but it does not use egress",
                    start.service
                );
            }
        }
        Ok(())
    }

    /// The component that starting the service `name` runs.
    fn started_component(&self, name: &str) -> Result<Place> {
        let Some(service) = self.services.iter().position(|s| s.name == name) else {
            bail!("the init graph starts {name}, but there is no such service");
        };
        let components = &self.services[service].components;
        let mut runs =
            (0..components.len()).filter(|&c| components[c].runs && !self.services[service].is_per_app(c));
        match (runs.next(), runs.next()) {
            (Some(component), None) => Ok(Place { service, component }),
            (None, _) => bail!("the init graph starts {name}, but none of its components exports run"),
            (Some(a), Some(b)) => bail!(
                "the init graph starts {name}, but {} and {} both export run",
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
                links.push(format!("{} <- {provider}", component.written(import)));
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
        self.graph.push('\n');
        if !self.instances.iter().any(|i| i.place == place) {
            writeln!(self.graph, "component {} = {}", component.name, component.path)?;
        }
        // An instance that was run is not restarted: it would come back
        // without running, or without its configuration.
        let restart = match self.started.contains(&place) || !allow.is_empty() {
            true => "",
            false => " restart",
        };
        writeln!(self.graph, "instance {name} = {}{restart}", component.name)?;
        for link in links {
            writeln!(self.graph, "    {link}")?;
        }
        if !allow.is_empty() {
            writeln!(self.graph, "run {name} allow {}", allow.join(" "))?;
        }
        self.instances.push(Instance {
            place,
            client,
            name: name.clone(),
        });
        Ok(name)
    }

    /// The hosts that the egress `component` lets `client` reach. Only a
    /// service the init graph starts can be allowed any: another's egress
    /// would refuse every host, so it is an error.
    fn allow(&mut self, component: &Component, client: &[usize]) -> Result<&'a [String]> {
        let name = match *client {
            [] => bail!(
                "{} has to be provided per app: each client has its own hosts",
                short_name(EGRESS)
            ),
            [.., service] => self.services[service].name.as_str(),
        };
        let start = self
            .starts
            .iter()
            .find(|s| client.len() == 1 && s.service == name);
        let Some(start) = start else {
            bail!("{name} uses egress, but the init graph does not start it, so cannot allow it any hosts");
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
        let short = short_name(interface);

        for (device, types) in [(DEVICE, DEVICE_TYPES), (VIRTIO_DEVICE, VIRTIO_TYPES)] {
            // The types of a device's resources come with the device.
            if types.contains(&interface) && component.imports.iter().any(|i| i.interface == device) {
                return Ok(None);
            }
            if interface == device {
                return self.device(component, import).map(Some);
            }
        }
        if KERNEL.contains(&interface) {
            return Ok(Some("kernel".into()));
        }
        if interface == LAUNCHER {
            self.check_given(place, interface)?;
            return Ok(Some("kernel".into()));
        }

        let own = &self.services[place.service];
        if !component.driver {
            let inside: Vec<usize> = (0..own.components.len())
                .filter(|&c| c != place.component && own.components[c].exports.iter().any(|e| e == interface))
                .collect();
            match *inside.as_slice() {
                [] => {}
                [component] => {
                    let service = place.service;
                    return self.provided(Place { service, component }, user).map(Some);
                }
                [a, b, ..] => bail!(
                    "{} and {} of its service both export {short}",
                    own.components[a].name,
                    own.components[b].name
                ),
            }
        }
        let providers = self.providers(|i| i == interface);
        if let Some((provides, provider)) = self.only(short, &providers)? {
            if provides.restricted {
                self.check_given(place, interface)?;
            }
            return self.provided(provider, user).map(Some);
        }
        let private = self.services.iter().find(|s| {
            s.components
                .iter()
                .any(|c| c.exports.iter().any(|e| e == interface))
        });
        match private {
            Some(s) => bail!(
                "{short} is private to the service {}, whose service file does not provide it",
                s.name
            ),
            None => bail!("no service in the image provides {interface}"),
        }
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
        Ok(format!("kernel {device}"))
    }

    /// Fail unless the init graph gives the restricted `interface` to the
    /// service of the component at `place`.
    fn check_given(&mut self, place: Place, interface: &str) -> Result<()> {
        let short = short_name(interface);
        if self.component(place).driver {
            bail!("{short} is restricted, and a driver is given nothing restricted");
        }
        let service = &self.services[place.service].name;
        let Some(start) = self.starts.iter().find(|s| s.service == *service) else {
            bail!("{short} is restricted, and the init graph does not start {service}, so gives it nothing");
        };
        let Some(give) = start.give.iter().find(|g| is_named(interface, g)) else {
            bail!("{short} is restricted: it needs `give {short}` under `start {service}` in the init graph");
        };
        self.used.push((service, give));
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A component at `path` (in `services/`) with these imports, by the
    /// interface, or `INTERFACE for ID`, and these exports. `run` is the
    /// function.
    fn component(path: &str, imports: &[&str], exports: &[&str]) -> Component {
        let name = path.rsplit('/').next().unwrap();
        Component {
            name: name.into(),
            path: format!("services/{path}.wasm"),
            driver: path.contains("/drivers/"),
            imports: imports
                .iter()
                .map(|import| {
                    let (interface, id) = match import.split_once(" for ") {
                        Some((interface, id)) => (interface, Some(id.to_string())),
                        None => (*import, None),
                    };
                    Import {
                        name: interface.into(),
                        interface: interface.into(),
                        external_id: id,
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
            "provides files\nprovides zones restricted\nprovides compile-cache restricted\n",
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
            "provides egress per app",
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
        let graph = link(services, &parse_init(init)?)?;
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
                "start shell  # at boot\n    give launcher zones\n    allow example.com *.example.com\n"
            )
            .unwrap(),
            "
component virtio-blk = services/storage/drivers/virtio-blk.wasm
instance virtio-blk = virtio-blk restart
    console <- kernel
    device <- kernel virtio-blk

component store = services/storage/store.wasm
instance store = store restart
    block-device <- virtio-blk
    console <- kernel
keep-compiled store

component egress = services/network/egress.wasm
instance shell-egress = egress
    console <- kernel
run shell-egress allow example.com *.example.com

component shell = services/shell/shell.wasm
instance shell = shell
    console <- kernel
    egress <- shell-egress
    files <- store
    launcher <- kernel
    zones <- store
spawn shell
"
        );
    }

    /// Each service using a per-app one gets an instance of it, with its
    /// own hosts; they share everything else. One allowed no hosts gets an
    /// egress that was never configured, which refuses every host.
    #[test]
    fn per_app_services_have_an_instance_for_each_user() {
        let services = [network(), app("mail", &[NET]), app("chat", &[NET])];
        assert_eq!(
            graph(&services, "start mail\n    allow mail.example\nstart chat\n").unwrap(),
            "
component egress = services/network/egress.wasm
instance mail-egress = egress
    console <- kernel
run mail-egress allow mail.example

component mail = services/mail/mail.wasm
instance mail = mail
    egress <- mail-egress
spawn mail

instance chat-egress = egress restart
    console <- kernel

component chat = services/chat/chat.wasm
instance chat = chat
    egress <- chat-egress
spawn chat
"
        );
    }

    /// A service cannot get hosts that are not its own, nor an egress that
    /// nothing could configure.
    #[test]
    fn only_started_services_are_allowed_hosts() {
        let http = "squire:http/http@0.1.0";
        for provides in ["provides http", "provides http per app"] {
            let services = [
                network(),
                service("http", provides, vec![component("http/http", &[NET], &[http])]),
                app("shell", &[http]),
                app("shell-http", &[NET]),
            ];
            let message = error(&services, "start shell-http\n  allow secret.example\nstart shell");
            assert!(
                message.ends_with(
                    "http uses egress, but the init graph does not start it, so cannot allow it any hosts"
                ),
                "{message}"
            );
        }
        let shared = service(
            "network",
            "provides egress",
            vec![component("network/egress", &[], &["run", NET])],
        );
        assert!(error(&[shared, app("shell", &[NET])], "start shell").contains("has to be provided per app"));
    }

    /// The order of the start lines does not matter, even if a service's
    /// component is there for another service.
    #[test]
    fn gives_may_be_used_by_a_component_started_later() {
        let search = "squire:search/search@0.1.0";
        let notes = || {
            service(
                "notes",
                "provides search",
                vec![
                    component("notes/notes", &[], &["run"]),
                    component("notes/indexer", &[ZONES], &[search]),
                ],
            )
        };
        for init in [
            "start notes\n  give zones\nstart shell",
            "start shell\nstart notes\n  give zones",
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
                "provides search",
                vec![component("search/search", &[], &["run", search])],
            ),
            app("shell", &[search]),
        ];
        let graph = graph(&services, "start shell").unwrap();
        assert!(graph.contains("instance search = search restart\n"), "{graph}");
        assert!(graph.contains("instance shell = shell\n"), "{graph}");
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
            "provides files",
            vec![component("other/other", &[], &[FILES])],
        );
        assert_eq!(
            error(&[storage(), other, app("shell", &[FILES])], "start shell"),
            "linking squire:storage/files@0.1.0 of services/shell/shell.wasm: \
             the services storage and other both provide files: only one may"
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
        assert!(error(&[twins], "start twins").ends_with("a and b of its service both export files"));
    }

    #[test]
    fn a_service_s_insides_are_private() {
        let message = error(&[storage(), app("shell", &[BLOCK])], "start shell");
        assert!(message.ends_with(
            "block-device is private to the service storage, whose service file does not provide it"
        ));
    }

    #[test]
    fn restricted_interfaces_are_given() {
        let services = [storage(), app("shell", &[ZONES, LAUNCHER])];
        assert!(
            error(&services, "start shell\n  give launcher").ends_with(
                "zones is restricted: it needs `give zones` under `start shell` in the init graph"
            )
        );
        assert!(error(&services, "start shell\n  give zones").ends_with(
            "launcher is restricted: it needs `give launcher` under `start shell` in the init graph"
        ));
        // By a service that is only used, not started.
        let indexer = service(
            "indexer",
            "provides search",
            vec![component(
                "indexer/indexer",
                &[ZONES],
                &["squire:search/search@0.1.0"],
            )],
        );
        let user = app("shell", &["squire:search/search@0.1.0"]);
        assert!(
            error(&[storage(), indexer, user], "start shell")
                .ends_with("the init graph does not start indexer, so gives it nothing")
        );
    }

    #[test]
    fn what_the_init_graph_says_is_used() {
        assert_eq!(
            error(
                &[storage(), app("shell", &[FILES])],
                "start shell\n  give files launcher"
            ),
            "the init graph gives files to shell, which does not use it, or could use it anyway"
        );
        assert_eq!(
            error(&[app("shell", &[])], "start shell\n  allow example.com"),
            "the init graph allows shell hosts, but it does not use egress"
        );
        assert_eq!(
            error(&[], "start shell"),
            "the init graph starts shell, but there is no such service"
        );
        assert_eq!(
            error(&[storage()], "start storage"),
            "the init graph starts storage, but none of its components exports run"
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
            error(&[driver(LAUNCHER)], "start shell\n  give launcher")
                .ends_with("launcher is restricted, and a driver is given nothing restricted")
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
        assert!(error(&[shell], "start shell").contains("inside is private to the service shell"));
    }

    #[test]
    fn components_do_not_use_each_other_in_a_circle() {
        let (x, y) = ("squire:x/x@0.1.0", "squire:y/y@0.1.0");
        let services = [
            service("a", "provides x", vec![component("a/a", &[y], &[x])]),
            service("b", "provides y", vec![component("b/b", &[x], &[y])]),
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
                "provides x",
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
            error(&[service("a", "", vec![component("a/kernel", &[], &[])])], ""),
            "services/a/kernel.wasm: kernel is not a name for a component"
        );
        // Two interfaces of one name are written in full.
        let (one, two) = ("squire:one/port@0.1.0", "squire:two/port@0.1.0");
        let services = [
            service(
                "p",
                &format!("provides {one}\nprovides {two}"),
                vec![component("p/p", &[], &[one, two])],
            ),
            app("shell", &[one, two]),
        ];
        let graph = graph(&services, "start shell").unwrap();
        assert!(
            graph.contains(&format!("    {one} <- p\n    {two} <- p\n")),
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
            provided("provides egress"),
            "the service s provides egress, but none of its components exports it"
        );
        assert_eq!(
            provided("provides block-device"),
            format!("the service s provides block-device, which could be {BLOCK} of a or {BLOCK} of b")
        );
        assert_eq!(
            provided("provides files per app\nprovides zones"),
            "the service s provides files and zones from a: both have to be per app, or neither"
        );
    }

    #[test]
    fn malformed_lines_are_errors() {
        let service = |text: &str| parse_service(text).unwrap_err().to_string();
        assert_eq!(
            service("# files\nprovide files"),
            "line 2: expected provides INTERFACE [restricted] [per app]"
        );
        assert_eq!(
            service("provides a\nprovides a restricted"),
            "line 2: a is provided twice"
        );
        let init = |text: &str| parse_init(text).unwrap_err().to_string();
        let expected = "expected start SERVICE, or under it, indented, give INTERFACE... or allow HOST...";
        assert_eq!(init("give zones"), format!("line 1: {expected}"));
        assert_eq!(init("start shell\n  give"), format!("line 2: {expected}"));
        assert_eq!(init("  give zones"), "line 1: give belongs under a start line");
        assert_eq!(init("start shell\nstart shell"), "line 2: shell is started twice");
        assert_eq!(init("start shell\n  give a b a"), "line 2: a is there twice");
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
            &[LAUNCHER, DEVICE, VIRTIO_DEVICE],
            &DEVICE_TYPES,
            &VIRTIO_TYPES,
        ]
        .concat();
        known.sort();
        assert_eq!(capabilities, known);
    }
}
