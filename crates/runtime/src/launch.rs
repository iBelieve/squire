//! The launcher: starting components while the system runs, for whoever
//! init's graph gives it to (`squire:launch/launcher` in
//! `wit/launch.wit`; the storage milestone). It is how the shell runs a
//! component it loaded from storage.
//!
//! A launcher can only pass on what its holder was given: each import of
//! an instance it starts is linked to whatever provides the same interface
//! to its holder, and only interfaces its holder names. A device is never
//! passed on (a device has one driver), and the launcher itself is passed
//! on with what the new instance was given, so it cannot grow either.

use crate::instances::{Context, Loaded, Provided, Running, short_name, valid_name};
use crate::table::Table;
use crate::{Guest, capabilities};
use alloc::format;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicUsize, Ordering};
use wasmtime::component::Resource;
use wasmtime::{Result, format_err};

use capabilities::squire::launch::launcher::{self, InstanceInfo};

/// The most components and instances one launcher may hold at once.
const MAX_HANDLES: usize = 16;

/// A compiled component a launcher holds.
pub struct Component(Loaded);

/// An instance a launcher started.
pub struct Instance(Running);

/// Launchers are numbered from 1 (0 is init), so the registry knows who
/// started what.
static NEXT: AtomicUsize = AtomicUsize::new(1);

/// A launcher, in the store data of the instance that holds it.
pub(crate) struct Launcher {
    context: Arc<Context>,
    number: usize,
    /// What its holder was given, which it can pass on.
    grants: Vec<(String, Provided)>,
    components: Table<Component>,
    instances: Table<Instance>,
}

impl Launcher {
    pub(crate) fn new(context: Arc<Context>, grants: Vec<(String, Provided)>) -> Self {
        Launcher {
            context,
            number: NEXT.fetch_add(1, Ordering::Relaxed),
            grants,
            components: Table::new(MAX_HANDLES),
            instances: Table::new(MAX_HANDLES),
        }
    }
}

impl Guest {
    fn launcher(&mut self) -> Result<&mut Launcher> {
        self.launcher
            .as_mut()
            .ok_or_else(|| format_err!("{} has no launcher", self.name))
    }
}

impl launcher::Host for Guest {
    async fn instances(&mut self) -> Result<Vec<InstanceInfo>> {
        let launcher = self.launcher()?;
        Ok(launcher
            .context
            .instances()
            .into_iter()
            .map(|i| InstanceInfo {
                name: i.name,
                component: i.component,
                spawned: i.spawned,
                mine: i.owner == launcher.number,
            })
            .collect())
    }
}

impl launcher::HostComponent for Guest {
    async fn compile(&mut self, name: String, wasm: Vec<u8>) -> Result<Result<Resource<Component>, String>> {
        let launcher = self.launcher()?;
        let name: String = short_name(&name).into();
        if !valid_name(&name) {
            return Ok(Err(format!("{name:?} cannot name a component")));
        }
        if launcher.components.is_full() {
            return Ok(Err(format!("too many components (at most {MAX_HANDLES})")));
        }
        let wasm: Arc<[u8]> = wasm.into();
        let compiled = match launcher
            .context
            .compiler
            .lock()
            .await
            .compile(&name, &wasm)
            .await?
        {
            Ok(compiled) => compiled,
            Err(e) => return Ok(Err(e)),
        };
        launcher
            .components
            .insert(Component(Loaded { name, wasm, compiled }))
    }

    async fn imports(&mut self, component: Resource<Component>) -> Result<Vec<String>> {
        Ok(self.launcher()?.components.get(&component)?.0.imports())
    }

    async fn drop(&mut self, component: Resource<Component>) -> Result<()> {
        self.launcher()?.components.remove(&component)?;
        Ok(())
    }
}

impl launcher::HostInstance for Guest {
    async fn start(
        &mut self,
        name: String,
        component: Resource<Component>,
        links: Vec<String>,
    ) -> Result<Result<Resource<Instance>, String>> {
        let holder = self.name.clone();
        // What it starts may hold what its holder knows: its labels.
        let labels = self.taint.labels();
        let launcher = self.launcher()?;
        if launcher.instances.is_full() {
            return Ok(Err(format!("too many instances (at most {MAX_HANDLES})")));
        }
        let mut providers = Vec::new();
        for link in links {
            let Some((_, provider)) = launcher.grants.iter().find(|(i, _)| *i == link) else {
                return Ok(Err(format!("{holder} has no {link} to give")));
            };
            providers.push((link, provider.clone()));
        }
        let loaded = &launcher.components.get(&component)?.0;
        let started = launcher
            .context
            .start(name, loaded, providers, false, launcher.number, false, &labels)
            .await;
        match started {
            Ok(running) => launcher.instances.insert(Instance(running)),
            Err(e) => Ok(Err(e)),
        }
    }

    async fn name(&mut self, instance: Resource<Instance>) -> Result<String> {
        Ok(self.launcher()?.instances.get(&instance)?.0.name.clone())
    }

    /// The arguments carry the holder's data to the instance, and what
    /// `run` returns carries the instance's back, so labels go both ways.
    async fn run(&mut self, instance: Resource<Instance>, args: Vec<String>) -> Result<Result<(), String>> {
        let taint = self.taint.clone();
        let launcher = self.launcher()?;
        let running = &launcher.instances.get(&instance)?.0;
        running.taint.add(&taint.labels());
        let result = launcher.context.run(running, args).await;
        taint.add(&running.taint.labels());
        Ok(result)
    }

    /// The arguments carry the holder's labels to the instance. Nothing
    /// comes back but whether it started.
    async fn spawn(&mut self, instance: Resource<Instance>, args: Vec<String>) -> Result<Result<(), String>> {
        let taint = self.taint.clone();
        let launcher = self.launcher()?;
        let running = &launcher.instances.get(&instance)?.0;
        running.taint.add(&taint.labels());
        Ok(launcher.context.spawn(running, args).await)
    }

    async fn done(&mut self, instance: Resource<Instance>) -> Result<bool> {
        Ok(self
            .launcher()?
            .instances
            .get(&instance)?
            .0
            .done
            .load(Ordering::Relaxed))
    }

    async fn stop(&mut self, instance: Resource<Instance>) -> Result<()> {
        let running = &self.launcher()?.instances.get(&instance)?.0;
        running.stop.store(true, Ordering::Relaxed);
        Ok(())
    }

    async fn drop(&mut self, instance: Resource<Instance>) -> Result<()> {
        self.launcher()?.instances.remove(&instance)?;
        Ok(())
    }
}
