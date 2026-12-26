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
//!
//! A link can lead to an instance that is not there, though: the machine
//! lacks the device it drives, or it failed to start. Its place is empty
//! ([`squire_link::Callee::empty`]), and calls to it fail. What
//! needs one that the machine cannot have is left out too, unless its import
//! says that it is optional. Such an import can also be linked to nothing.
//! What failed to start is as one that trapped: its users start, and those
//! that say it is optional find that it is not there.
//!
//! Init is a task on the kernel's scheduler, and so is each instance it
//! spawns: `spawn` runs an instance's `run` export in a task of its own,
//! which outlives init's handle to the instance. Every instance alive is in
//! the kernel's registry ([`crate::instances`]), whoever started it, so
//! names stay unique and the number of instances bounded.
//!
//! Init also says what happens when an instance traps: it stays stopped, or a
//! fresh instance of the same component, linked the same way, takes its
//! place. Init can link a driver to a device ([`crate::devices`]), which the
//! instance holds until it is gone. And it says where compiled components are
//! kept across reboots: `keep-compiled` names the store.

use crate::compiler::Compiler;
use crate::instances::{Context, Loaded, Outcome, Provided, Running, short_name};
use crate::table::Table;
use crate::{Budget, Guest, INIT, INSTANCES_MEMORY, Platform, console};
use alloc::format;
use alloc::string::{String, ToString};
use alloc::sync::Arc;
use alloc::vec::Vec;
use squire_sched::Handle;
use wasmtime::component::{HasSelf, Linker, Resource};
use wasmtime::{Result, Store, bail};

mod bindings {
    wasmtime::component::bindgen!({
        path: [
            "../../wit/console.wit",
            "../../wit/clock.wit",
            "../../wit/hw.wit",
            "../../wit/virtio.wit",
            "../../wit/launch.wit",
            "../../wit/power.wit",
            "../../wit/init.wit",
        ],
        world: "squire:init/init",
        imports: { default: async | trappable },
        exports: { default: async },
        with: {
            "squire:console/console": crate::console::squire::console::console,
            "squire:init/kernel.component": crate::instances::Loaded,
            "squire:init/kernel.instance": crate::instances::Running,
        },
    });
}

use bindings::squire::init::kernel::{self, Link, OnTrap, Provider, Started};

/// The most handles to components init may hold at once: one to each of 64,
/// and as many again for the plugs of the one it composes.
const MAX_COMPONENT_HANDLES: usize = 2 * 64;

/// The most handles to instances init may hold at once: one to each, and as
/// many again for the links of the one it starts.
const MAX_INSTANCE_HANDLES: usize = 2 * crate::instances::MAX_INSTANCES;

/// Init's store data: its own console, and what the kernel interface works
/// with.
struct Init {
    guest: Guest,
    context: Arc<Context>,
    files: Vec<(String, Arc<[u8]>)>,
    components: Table<Loaded>,
    instances: Table<Running>,
}

/// Compile init from `files` and run it with `args` after its name.
pub(crate) async fn run(
    platform: &'static dyn Platform,
    scheduler: Handle,
    mut compiler: Compiler,
    files: Vec<(String, Arc<[u8]>)>,
    args: &[String],
) -> Result<()> {
    let Some((_, wasm)) = files.iter().find(|(name, _)| name == INIT) else {
        bail!("the boot image has no {INIT}");
    };
    let (component, _) = match compiler.compile("init", wasm).await? {
        Ok(compiled) => compiled.current(),
        Err(e) => bail!("cannot compile init: {e}"),
    };
    let engine = component.engine().clone();

    let budget = Budget::new(INSTANCES_MEMORY);
    let mut linker = Linker::<Init>::new(&engine);
    console::squire::console::console::add_to_linker::<_, HasSelf<Guest>>(&mut linker, |init| {
        &mut init.guest
    })?;
    kernel::add_to_linker::<_, HasSelf<Init>>(&mut linker, |init| init)?;
    let init = Init {
        guest: Guest::new(platform, &scheduler, "init", &budget),
        context: Context::new(platform, scheduler, budget, compiler),
        files,
        components: Table::new(MAX_COMPONENT_HANDLES),
        instances: Table::new(MAX_INSTANCE_HANDLES),
    };
    let mut store = Store::new(&engine, init);
    store.limiter(|init| &mut init.guest.limits);
    crate::preempt_on_tick(&mut store);
    let init = bindings::Init::instantiate_async(&mut store, &component, &linker).await?;

    let argv: Vec<String> = core::iter::once("init".to_string())
        .chain(args.iter().cloned())
        .collect();
    crate::log!(platform, "wasm: starting init");
    let run = store
        .run_concurrent(async |accessor| init.call_run(accessor, argv).await)
        .await
        .and_then(|result| result);
    match run {
        Ok(Ok(())) => crate::log!(platform, "wasm: init finished"),
        Ok(Err(message)) => platform.report("wasm: init failed: ", &message),
        Err(trap) => platform.report("wasm: init trapped: ", &format!("{trap:?}")),
    }
    let stats = store.data().context.optimizer.stats();
    crate::log!(
        platform,
        "wasm: compiled {} components, found {} in the compile cache, {} on disk and {} precompiled in the boot image",
        stats.compiled,
        stats.in_memory,
        stats.on_disk,
        stats.in_image
    );
    Ok(())
}

fn too_many_components<T>() -> Result<T, String> {
    Err(format!(
        "too many handles to components (at most {MAX_COMPONENT_HANDLES})"
    ))
}

fn too_many_instances<T>() -> Result<T, String> {
    Err(format!(
        "too many handles to instances (at most {MAX_INSTANCE_HANDLES})"
    ))
}

impl kernel::Host for Init {
    async fn read(&mut self, path: String) -> Result<Result<String, String>> {
        let Some((_, data)) = self.files.iter().find(|(name, _)| *name == path) else {
            return Ok(Err(format!("the boot image has no {path}")));
        };
        Ok(String::from_utf8(data.to_vec()).map_err(|_| format!("{path} is not UTF-8 text")))
    }

    async fn keep_compiled(&mut self, cache: Resource<Running>) -> Result<Result<(), String>> {
        let running = self.instances.get(&cache)?;
        // A spawned instance's `run` holds its store for as long as it
        // runs, so every save (and the compiles waiting behind it) would
        // wait forever.
        if running.spawned.load(core::sync::atomic::Ordering::Relaxed) {
            return Ok(Err(format!(
                "{} was spawned, so it cannot serve the compile cache",
                running.name
            )));
        }
        let (callee, name) = (running.callee.clone(), running.name.clone());
        Ok(self.context.optimizer.keep_on(callee, &name))
    }
}

impl kernel::HostComponent for Init {
    async fn load(&mut self, path: String) -> Result<Result<Resource<Loaded>, String>> {
        let Some((_, wasm)) = self.files.iter().find(|(name, _)| *name == path) else {
            return Ok(Err(format!("the boot image has no {path}")));
        };
        let wasm = wasm.clone();
        if self.components.is_full() {
            return Ok(too_many_components());
        }
        let name = short_name(&path).to_string();
        self.components.insert(Loaded {
            name,
            wasm,
            compiled: None,
        })
    }

    async fn compose(
        &mut self,
        socket: Resource<Loaded>,
        plugs: Vec<Resource<Loaded>>,
    ) -> Result<Result<Resource<Loaded>, String>> {
        // The plugs' handles are taken, whatever becomes of the call.
        let plugs = plugs
            .iter()
            .map(|plug| self.components.remove(plug))
            .collect::<Result<Vec<_>>>()?;
        if self.components.is_full() {
            return Ok(too_many_components());
        }
        let socket = self.components.get(&socket)?;
        let (socket_name, socket_wasm) = (socket.name.clone(), socket.wasm.clone());
        let mut name = socket_name.clone();
        let mut plug_wasm = Vec::new();
        for plug in &plugs {
            name.push('+');
            name.push_str(&plug.name);
            plug_wasm.push(plug.wasm.to_vec());
        }
        crate::log!(
            self.context.platform,
            "wasm: composing {name} on the device (fused links)"
        );
        let mut compiler = self.context.compiler.lock().await;
        let wasm: Arc<[u8]> = match compiler.compose(&name, &socket_wasm, &plug_wasm).await? {
            Ok(wasm) => wasm.into(),
            Err(e) => return Ok(Err(e)),
        };
        drop(compiler);
        self.components.insert(Loaded {
            name,
            wasm,
            compiled: None,
        })
    }

    async fn imports(&mut self, component: Resource<Loaded>) -> Result<Result<Vec<String>, String>> {
        let imports = self
            .components
            .get_mut(&component)?
            .imports(&self.context)
            .await?;
        Ok(imports.map(|imports| imports.into_iter().map(|i| i.name).collect()))
    }

    async fn share(&mut self, component: Resource<Loaded>) -> Result<Result<Resource<Loaded>, String>> {
        let loaded = self.components.get(&component)?.clone();
        if self.components.is_full() {
            return Ok(too_many_components());
        }
        self.components.insert(loaded)
    }

    async fn drop(&mut self, component: Resource<Loaded>) -> Result<()> {
        self.components.remove(&component)?;
        Ok(())
    }
}

impl kernel::HostInstance for Init {
    async fn start(
        &mut self,
        name: String,
        component: Resource<Loaded>,
        links: Vec<Link>,
        on_trap: OnTrap,
    ) -> Result<Result<(Resource<Running>, Started), String>> {
        // The links' handles are taken, whatever becomes of the call.
        let mut spawned = None;
        let mut providers = Vec::new();
        let instances = &mut self.instances;
        let mut take = |instance: Resource<Running>| {
            let provider = instances.remove(&instance)?;
            // Its store is busy for as long as its `run` runs, so calls to it
            // would wait forever.
            if provider.spawned.load(core::sync::atomic::Ordering::Relaxed) {
                spawned.get_or_insert_with(|| provider.name.clone());
            }
            Result::<_>::Ok(provider)
        };
        for link in links {
            let provider = match link.provider {
                Provider::BuiltIn => Provided::Kernel,
                Provider::Device(device) => {
                    let found = self.context.platform.devices().iter().find(|d| d.name == device);
                    match found {
                        Some(device) => Provided::Device(device),
                        None => Provided::NoDevice(device),
                    }
                }
                Provider::ExportOf(instance) => take(instance)?.provided(),
                Provider::Every(instances) => {
                    let mut each = Vec::new();
                    for instance in instances {
                        let instance = take(instance)?;
                        let name = instance.name.clone();
                        // One that the machine has nothing for is none of
                        // them. One that failed is, and its calls say why.
                        if let Provided::Instance(callee) = instance.provided() {
                            each.push((name, callee));
                        }
                    }
                    Provided::Every(each)
                }
                Provider::Nothing => Provided::Nothing,
            };
            providers.push((link.name, provider));
        }
        if let Some(name) = spawned {
            return Ok(Err(format!(
                "{name} runs in a task of its own, so nothing can link to it"
            )));
        }
        if self.instances.is_full() {
            return Ok(too_many_instances());
        }
        let loaded = self.components.get_mut(&component)?;
        let restart = matches!(on_trap, OnTrap::Restart);
        match self
            .context
            .start(name, loaded, providers, restart, false, 0)
            .await?
        {
            Ok((running, outcome)) => {
                let started = match outcome {
                    Outcome::Running => Started::Running,
                    Outcome::Absent(why) => Started::Absent(why),
                    Outcome::Failed(why) => Started::Failed(why),
                };
                Ok(self
                    .instances
                    .insert(running)?
                    .map(|instance| (instance, started)))
            }
            Err(e) => Ok(Err(e)),
        }
    }

    async fn run(&mut self, instance: Resource<Running>, args: Vec<String>) -> Result<Result<(), String>> {
        let running = self.instances.get(&instance)?;
        Ok(self.context.run(running, args).await)
    }

    async fn spawn(&mut self, instance: Resource<Running>, args: Vec<String>) -> Result<Result<(), String>> {
        let running = self.instances.get(&instance)?;
        Ok(self.context.spawn(running, args).await)
    }

    async fn share(&mut self, instance: Resource<Running>) -> Result<Result<Resource<Running>, String>> {
        let running = self.instances.get(&instance)?.clone();
        if self.instances.is_full() {
            return Ok(too_many_instances());
        }
        self.instances.insert(running)
    }

    async fn drop(&mut self, instance: Resource<Running>) -> Result<()> {
        self.instances.remove(&instance)?;
        Ok(())
    }
}
