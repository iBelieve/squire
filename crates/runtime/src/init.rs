//! Init, the root component, and the kernel interface only it gets
//! (`squire:init/kernel` in `wit/init.wit`).
//!
//! Init reads the composition graph and asks for the rest through that
//! interface: compile a component, compose components, start an instance
//! with each import linked to the kernel or to another instance, run an
//! instance. The kernel holds every component and instance; init holds
//! handles to them.
//!
//! The kernel still checks what init asks: an instance starts only if every
//! import it has is linked, each to something that provides it with the
//! same type (see [`squire_link`]). A component cannot be started with an
//! import left open, so taking a link out of the graph takes the capability
//! away.

use crate::{Budget, Compiler, Guest, INIT, INSTANCES_MEMORY, Limits, Platform, console, link_to_kernel};
use alloc::format;
use alloc::rc::Rc;
use alloc::string::{String, ToString};
use alloc::vec::Vec;
use squire_link::{Callee, Links};
use wasmtime::component::{Component, HasSelf, Linker, Resource};
use wasmtime::{Engine, Result, Store, bail, format_err};

mod bindings {
    wasmtime::component::bindgen!({
        path: ["../../wit/console.wit", "../../wit/clock.wit", "../../wit/init.wit"],
        world: "squire:init/init",
        imports: { default: trappable },
        with: {
            "squire:console/console": crate::console::squire::console::console,
            "squire:init/kernel.component": super::Loaded,
            "squire:init/kernel.instance": super::Running,
        },
    });
}

use bindings::squire::init::kernel::{self, Link, Provider};

/// The most instances init may hold handles to at once. Their memory is
/// bounded by `INSTANCES_MEMORY`, which they share; this bounds the rest
/// (stores, links, the kernel's tables).
pub const MAX_INSTANCES: usize = 32;

/// The longest name an instance can have.
pub const MAX_NAME: usize = 64;

/// The most components init may hold at once.
pub const MAX_COMPONENTS: usize = 64;

/// A compiled component that init holds a handle to.
pub struct Loaded {
    /// A short name for the log, such as `hello` for `apps/hello.wasm`.
    name: String,
    /// Its WebAssembly, for composing.
    wasm: Rc<[u8]>,
    component: Component,
}

/// A running instance that init holds a handle to, and its name.
pub struct Running(Rc<Callee<Guest>>, String);

/// Init's store data: its own console, and what the kernel interface works
/// with.
struct Init {
    guest: Guest,
    engine: Engine,
    platform: &'static dyn Platform,
    compiler: Compiler,
    files: Vec<(String, Rc<[u8]>)>,
    /// The memory instances share.
    budget: Budget,
    components: Table<Loaded>,
    instances: Table<Running>,
}

/// Compile init from `files` and run it with `args` after its name.
pub fn run(
    engine: &Engine,
    platform: &'static dyn Platform,
    mut compiler: Compiler,
    files: Vec<(String, Rc<[u8]>)>,
    args: &[&str],
) -> Result<()> {
    let Some((_, wasm)) = files.iter().find(|(name, _)| name == INIT) else {
        bail!("the boot image has no {INIT}");
    };
    let component = match compiler.compile("init", wasm)? {
        Ok(component) => component,
        Err(e) => bail!("cannot compile init: {e}"),
    };

    let budget = Budget::new(INSTANCES_MEMORY);
    let mut linker = Linker::<Init>::new(engine);
    console::squire::console::console::add_to_linker::<_, HasSelf<Guest>>(&mut linker, |init| {
        &mut init.guest
    })?;
    kernel::add_to_linker::<_, HasSelf<Init>>(&mut linker, |init| init)?;
    let init = Init {
        guest: Guest {
            name: "init".into(),
            limits: Limits::new(&budget),
            links: Links::new(),
            platform,
        },
        engine: engine.clone(),
        platform,
        compiler,
        files,
        budget,
        components: Table::new(MAX_COMPONENTS),
        instances: Table::new(MAX_INSTANCES),
    };
    let mut store = Store::new(engine, init);
    store.limiter(|init| &mut init.guest.limits);
    crate::count_epochs(&mut store);
    let init = bindings::Init::instantiate(&mut store, &component, &linker)?;

    let argv: Vec<String> = core::iter::once("init")
        .chain(args.iter().copied())
        .map(ToString::to_string)
        .collect();
    crate::log!(platform, "wasm: starting init");
    match init.call_run(&mut store, &argv) {
        Ok(Ok(())) => crate::log!(platform, "wasm: init finished"),
        Ok(Err(message)) => platform.report("wasm: init failed: ", &message),
        Err(trap) => platform.report("wasm: init trapped: ", &format!("{trap:?}")),
    }
    Ok(())
}

impl kernel::Host for Init {
    fn read(&mut self, path: String) -> Result<Result<String, String>> {
        let Some((_, data)) = self.files.iter().find(|(name, _)| *name == path) else {
            return Ok(Err(format!("the boot image has no {path}")));
        };
        Ok(String::from_utf8(data.to_vec()).map_err(|_| format!("{path} is not UTF-8 text")))
    }
}

impl kernel::HostComponent for Init {
    fn load(&mut self, path: String) -> Result<Result<Resource<Loaded>, String>> {
        let Some((_, wasm)) = self.files.iter().find(|(name, _)| *name == path) else {
            return Ok(Err(format!("the boot image has no {path}")));
        };
        let wasm = wasm.clone();
        if self.components.is_full() {
            return Ok(Err(format!("too many components (at most {MAX_COMPONENTS})")));
        }
        let name = short_name(&path).to_string();
        let component = match self.compiler.compile(&name, &wasm)? {
            Ok(component) => component,
            Err(e) => return Ok(Err(e)),
        };
        self.components.insert(Loaded {
            name,
            wasm,
            component,
        })
    }

    fn compose(
        &mut self,
        socket: Resource<Loaded>,
        plugs: Vec<Resource<Loaded>>,
    ) -> Result<Result<Resource<Loaded>, String>> {
        if self.components.is_full() {
            return Ok(Err(format!("too many components (at most {MAX_COMPONENTS})")));
        }
        let socket = self.components.get(&socket)?;
        let (socket_name, socket_wasm) = (socket.name.clone(), socket.wasm.clone());
        let mut name = socket_name.clone();
        let mut plug_wasm = Vec::new();
        for plug in &plugs {
            let plug = self.components.get(plug)?;
            name.push('+');
            name.push_str(&plug.name);
            plug_wasm.push(plug.wasm.to_vec());
        }
        crate::log!(
            self.platform,
            "wasm: composing {name} on the device (fused links)"
        );
        let wasm: Rc<[u8]> = match self.compiler.compose(&name, &socket_wasm, &plug_wasm)? {
            Ok(wasm) => wasm.into(),
            Err(e) => return Ok(Err(e)),
        };
        let component = match self.compiler.compile(&name, &wasm)? {
            Ok(component) => component,
            Err(e) => return Ok(Err(e)),
        };
        self.components.insert(Loaded {
            name,
            wasm,
            component,
        })
    }

    fn imports(&mut self, component: Resource<Loaded>) -> Result<Vec<String>> {
        let component = &self.components.get(&component)?.component;
        Ok(component
            .component_type()
            .imports(&self.engine)
            .map(|(name, _)| name.to_string())
            .collect())
    }

    fn drop(&mut self, component: Resource<Loaded>) -> Result<()> {
        self.components.remove(&component)?;
        Ok(())
    }
}

impl kernel::HostInstance for Init {
    fn start(
        &mut self,
        name: String,
        component: Resource<Loaded>,
        links: Vec<Link>,
    ) -> Result<Result<Resource<Running>, String>> {
        let component = self.components.get(&component)?.component.clone();
        if self.instances.is_full() {
            return Ok(Err(format!("too many instances (at most {MAX_INSTANCES})")));
        }
        // The console labels an instance's lines with its name, so it has
        // to be plain and its own.
        if !valid_name(&name) {
            return Ok(Err(format!(
                "an instance name is 1 to {MAX_NAME} letters, digits and - _ + ."
            )));
        }
        if name == "init" || self.instances.values().any(|running| running.1 == name) {
            return Ok(Err(format!("the name {name} is taken")));
        }
        let mut providers = Vec::new();
        for link in links {
            let provider = match link.provider {
                Provider::Kernel => None,
                Provider::Instance(instance) => Some(self.instances.get(&instance)?.0.clone()),
            };
            providers.push((link.name, provider));
        }
        match start(
            &self.engine,
            self.platform,
            &self.budget,
            &name,
            &component,
            providers,
        ) {
            Ok(callee) => self.instances.insert(Running(callee, name)),
            Err(e) => Ok(Err(e)),
        }
    }

    fn run(&mut self, instance: Resource<Running>, args: Vec<String>) -> Result<Result<(), String>> {
        let callee = self.instances.get(&instance)?.0.clone();
        let Ok(mut store) = callee.store() else {
            return Ok(Err("it is busy".into()));
        };
        let name = store.data().name.clone();
        let app = match console::App::new(&mut *store, &callee.instance()) {
            Ok(app) => app,
            Err(e) => return Ok(Err(format!("{name} is not an app: {}", e.root_cause()))),
        };
        match app.call_run(&mut *store, &args) {
            Ok(result) => Ok(result),
            Err(trap) => {
                self.platform
                    .report(&format!("wasm: {name} trapped: "), &format!("{trap:?}"));
                Ok(Err(format!("trapped: {}", trap.root_cause())))
            }
        }
    }

    fn drop(&mut self, instance: Resource<Running>) -> Result<()> {
        self.instances.remove(&instance)?;
        Ok(())
    }
}

/// Start an instance of `component` called `name`, with each of its imports
/// linked to what `links` says: the kernel (`None`) or a running instance.
/// An error is a message for init.
fn start(
    engine: &Engine,
    platform: &'static dyn Platform,
    budget: &Budget,
    name: &str,
    component: &Component,
    links: Vec<(String, Option<Rc<Callee<Guest>>>)>,
) -> Result<Rc<Callee<Guest>>, String> {
    let imports: Vec<String> = component
        .component_type()
        .imports(engine)
        .map(|(name, _)| name.to_string())
        .collect();
    for (i, (interface, _)) in links.iter().enumerate() {
        if !imports.contains(interface) {
            return Err(format!("{name} does not import {interface}"));
        }
        if links[..i].iter().any(|(other, _)| other == interface) {
            return Err(format!("{interface} is linked twice"));
        }
    }
    if let Some(open) = imports.iter().find(|i| !links.iter().any(|(l, _)| l == *i)) {
        return Err(format!("nothing is linked to its import {open}"));
    }

    let mut linker = Linker::new(engine);
    let mut kernel_links = Links::new();
    for (interface, provider) in links {
        let linked = match provider {
            None => link_to_kernel(&mut linker, &interface),
            Some(callee) => {
                let id = kernel_links.add(callee);
                kernel_links.link(&mut linker, component, &interface, id, |guest: &mut Guest| {
                    &mut guest.links
                })
            }
        };
        linked.map_err(|e| format!("cannot link {interface}: {}", e.root_cause()))?;
    }
    let mut store = Guest::store(engine, platform, name, budget);
    store.data_mut().links = kernel_links;
    let instance = linker
        .instantiate(&mut store, component)
        .map_err(|e| format!("{}", e.root_cause()))?;
    Ok(Callee::new(store, instance))
}

/// Whether `name` can name an instance.
fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= MAX_NAME
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '+' | '.'))
}

/// `apps/hello.wasm` is `hello`.
fn short_name(path: &str) -> &str {
    let name = path.rsplit('/').next().unwrap_or(path);
    name.strip_suffix(".wasm").unwrap_or(name)
}

/// What init holds handles to, by their representation.
struct Table<T> {
    slots: Vec<Option<T>>,
    free: Vec<u32>,
    max: usize,
}

impl<T: 'static> Table<T> {
    fn new(max: usize) -> Self {
        Table {
            slots: Vec::new(),
            free: Vec::new(),
            max,
        }
    }

    fn is_full(&self) -> bool {
        self.slots.len() - self.free.len() >= self.max
    }

    /// Insert `value`, for a handle to it (`Ok(Ok(handle))`, as the kernel
    /// interface's functions return it).
    fn insert<E>(&mut self, value: T) -> Result<Result<Resource<T>, E>> {
        let slot = match self.free.pop() {
            Some(slot) => {
                self.slots[slot as usize] = Some(value);
                slot
            }
            None => {
                self.slots.push(Some(value));
                u32::try_from(self.slots.len() - 1)?
            }
        };
        Ok(Ok(Resource::new_own(slot)))
    }

    fn values(&self) -> impl Iterator<Item = &T> {
        self.slots.iter().flatten()
    }

    fn get(&self, handle: &Resource<T>) -> Result<&T> {
        self.slots
            .get(handle.rep() as usize)
            .and_then(Option::as_ref)
            .ok_or_else(|| format_err!("an unknown handle"))
    }

    fn remove(&mut self, handle: &Resource<T>) -> Result<T> {
        let value = self
            .slots
            .get_mut(handle.rep() as usize)
            .and_then(Option::take)
            .ok_or_else(|| format_err!("an unknown handle"))?;
        self.free.push(handle.rep());
        Ok(value)
    }
}

#[cfg(test)]
mod tests {
    use super::{Table, short_name, valid_name};
    use wasmtime::component::Resource;

    #[test]
    fn short_names_drop_the_directory_and_extension() {
        assert_eq!(short_name("apps/hello.wasm"), "hello");
        assert_eq!(short_name("a/b/c.wasm"), "c");
        assert_eq!(short_name("pong.wasm"), "pong");
        assert_eq!(short_name("system/boot.graph"), "boot.graph");
    }

    #[test]
    fn instance_names_are_plain() {
        assert!(valid_name("ping+pong"));
        assert!(valid_name("hello-2.x_y"));
        for name in ["", "a b", "a\u{1b}[2J", "a\nb", "naïve", &"x".repeat(65)] {
            assert!(!valid_name(name), "{name:?}");
        }
    }

    #[test]
    fn tables_reuse_slots_and_refuse_unknown_handles() {
        let mut table = Table::new(2);
        let a: Resource<&str> = table.insert::<()>("a").unwrap().unwrap();
        let b = table.insert::<()>("b").unwrap().unwrap();
        assert!(table.is_full());
        assert_eq!(*table.get(&b).unwrap(), "b");
        assert_eq!(table.remove(&a).unwrap(), "a");
        assert!(table.get(&a).is_err());
        assert!(table.remove(&a).is_err());
        assert!(!table.is_full());
        let c = table.insert::<()>("c").unwrap().unwrap();
        assert_eq!(c.rep(), a.rep());
        assert!(table.get(&Resource::new_own(7)).is_err());
    }
}
