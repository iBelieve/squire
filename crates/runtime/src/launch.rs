//! The launcher: starting components while the system runs, for whoever
//! init's graph gives it to (`squire:launch/launcher` in `wit/launch.wit`).
//! It is how the shell runs a component it loaded from storage.
//!
//! A launcher can only pass on what its holder was given: each import of
//! an instance it starts is linked to whatever provides the same interface
//! to its holder, and only interfaces its holder names. A device is never
//! passed on (a device has one driver), and the launcher itself is passed
//! on with what the new instance was given, so it cannot grow either.

use crate::instances::{Context, Loaded, Outcome, Provided, Running, left_open, short_name, valid_name};
use crate::table::Table;
use crate::{Guest, capabilities};
use alloc::format;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::future::{Future, poll_fn};
use core::pin::pin;
use core::sync::atomic::{AtomicUsize, Ordering};
use core::task::Poll;
use wasmtime::component::{Accessor, HasSelf, Resource};
use wasmtime::{Result, format_err};

use capabilities::squire::launch::launcher::{self, ComponentImport, InstanceInfo};

/// The most components and instances one launcher may hold at once.
const MAX_HANDLES: usize = 16;

/// A compiled component a launcher holds.
pub struct Component(Loaded);

/// An instance a launcher started.
pub struct Instance(Running);

/// Launchers are numbered from 1 (0 is init), so the registry knows who
/// started what.
static NEXT: AtomicUsize = AtomicUsize::new(1);

/// Something a launcher's holder was given.
pub(crate) struct Grant {
    /// The holder's import it is linked to.
    pub name: String,
    /// That import's interface.
    pub interface: String,
    pub provider: Provided,
}

/// Which of `grants`, those of `holder`, a new instance's import `name`, of
/// `interface`, gets: the one of that interface. If the holder was given
/// several, the one it calls by the same name.
fn grant<'a>(grants: &'a [Grant], holder: &str, name: &str, interface: &str) -> Result<&'a Grant, String> {
    let mut given = grants.iter().filter(|g| g.interface == interface);
    if let Some(same) = given.clone().find(|g| g.name == name) {
        return Ok(same);
    }
    match (given.next(), given.next()) {
        (Some(grant), None) => Ok(grant),
        (None, _) => Err(format!("{holder} has no {interface} to give")),
        (Some(_), Some(_)) => Err(format!(
            "{holder} has several {interface} to give, and none is called {name}"
        )),
    }
}

/// A launcher, in the store data of the instance that holds it.
pub(crate) struct Launcher {
    context: Arc<Context>,
    number: usize,
    /// What its holder was given, which it can pass on.
    grants: Vec<Grant>,
    components: Table<Component>,
    instances: Table<Instance>,
}

impl Launcher {
    pub(crate) fn new(context: Arc<Context>, grants: Vec<Grant>) -> Self {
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

    async fn stop(&mut self, name: String) -> Result<bool> {
        let launcher = self.launcher()?;
        Ok(launcher.context.stop(&name, launcher.number))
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
        launcher.components.insert(Component(Loaded {
            name,
            wasm,
            compiled: Some(Ok(compiled)),
        }))
    }

    async fn imports(&mut self, component: Resource<Component>) -> Result<Vec<ComponentImport>> {
        let launcher = self.launcher()?;
        let loaded = &mut launcher.components.get_mut(&component)?.0;
        // Compiled already, by `compile`.
        let imports = loaded.imports(&launcher.context).await?.unwrap_or_default();
        Ok(imports
            .into_iter()
            .map(|i| ComponentImport {
                optional: i.optional,
                name: i.name,
                interface: i.interface,
            })
            .collect())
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
        captured: bool,
    ) -> Result<Result<Resource<Instance>, String>> {
        let holder = self.name.clone();
        let launcher = self.launcher()?;
        if launcher.instances.is_full() {
            return Ok(Err(format!("too many instances (at most {MAX_HANDLES})")));
        }
        let loaded = &mut launcher.components.get_mut(&component)?.0;
        let imports = match loaded.imports(&launcher.context).await? {
            Ok(imports) => imports,
            Err(e) => return Ok(Err(e)),
        };
        let mut providers = Vec::new();
        for link in links {
            let import = imports.iter().find(|i| i.name == link);
            let interface = import.map_or(&link, |i| &i.interface);
            match grant(&launcher.grants, &holder, &link, interface) {
                Ok(grant) => providers.push((link, grant.provider.clone())),
                Err(e) => return Ok(Err(e)),
            }
        }
        // What it can do without, and was given nothing for.
        providers.extend(left_open(&imports, &providers));
        match launcher
            .context
            .start(name, loaded, providers, false, captured, launcher.number)
            .await?
        {
            Ok((running, Outcome::Running)) => launcher.instances.insert(Instance(running)),
            Ok((_, Outcome::Absent(e) | Outcome::Failed(e))) | Err(e) => Ok(Err(e)),
        }
    }

    async fn name(&mut self, instance: Resource<Instance>) -> Result<String> {
        Ok(self.launcher()?.instances.get(&instance)?.0.name.clone())
    }

    async fn spawn(&mut self, instance: Resource<Instance>, args: Vec<String>) -> Result<Result<(), String>> {
        let launcher = self.launcher()?;
        let running = &launcher.instances.get(&instance)?.0;
        Ok(launcher.context.spawn(running, args).await)
    }

    async fn done(&mut self, instance: Resource<Instance>) -> Result<Option<Result<(), String>>> {
        Ok(self.launcher()?.instances.get(&instance)?.0.output.ended())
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

impl<T> launcher::HostInstanceWithStore<T> for HasSelf<Guest> {
    /// The launcher's holder runs meanwhile, so this holds none of its
    /// state while it waits.
    async fn output(
        accessor: &Accessor<T, Self>,
        instance: Resource<Instance>,
        timeout_ns: u64,
    ) -> Result<Vec<String>> {
        let (output, sleep) = accessor.with(|mut access| -> Result<_> {
            let guest = access.get();
            let sleep = guest.scheduler.sleep(timeout_ns);
            Ok((
                guest.launcher()?.instances.get(&instance)?.0.output.clone(),
                sleep,
            ))
        })?;
        let mut sleep = pin!(sleep);
        poll_fn(|cx| match output.poll_ready(cx) {
            Poll::Ready(()) => Poll::Ready(()),
            Poll::Pending => sleep.as_mut().poll(cx),
        })
        .await;
        Ok(output.take())
    }
}

#[cfg(test)]
mod tests {
    use super::{Grant, Provided, grant};

    #[test]
    fn grants_go_by_interface() {
        let given = |name: &str, interface: &str| Grant {
            name: name.into(),
            interface: interface.into(),
            provider: Provided::Kernel,
        };
        let grants = [
            given("a:b/one@0.1.0", "a:b/one@0.1.0"),
            given("left", "a:b/two@0.1.0"),
            given("right", "a:b/two@0.1.0"),
        ];
        let name =
            |name: &str, interface: &str| grant(&grants, "shell", name, interface).map(|g| g.name.as_str());
        assert_eq!(name("a:b/one@0.1.0", "a:b/one@0.1.0"), Ok("a:b/one@0.1.0"));
        // Whatever the new instance calls it.
        assert_eq!(name("other", "a:b/one@0.1.0"), Ok("a:b/one@0.1.0"));
        assert_eq!(name("right", "a:b/two@0.1.0"), Ok("right"));
        assert_eq!(
            name("middle", "a:b/two@0.1.0").unwrap_err(),
            "shell has several a:b/two@0.1.0 to give, and none is called middle"
        );
        // A name is not enough: the interface decides.
        assert_eq!(
            name("left", "a:b/three@0.1.0").unwrap_err(),
            "shell has no a:b/three@0.1.0 to give"
        );
    }
}
