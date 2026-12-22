//! Init: the root component.
//!
//! The kernel starts init at boot, and nothing else. Init reads the
//! composition graph (`system/boot.graph`, unless its arguments name other
//! files in the boot image, which it follows one after the other), then
//! follows it step by step: compile
//! components, compose them, start instances with each import linked to the
//! kernel or to another instance, and run them. It does all of that through
//! `squire:init/kernel` (`wit/init.wit`), an interface no other component
//! gets.
//!
//! `system/boot.graph` is generated: squire-mkimage works out its links from
//! `system/init.sqd` and what each service provides and uses.
//!
//! So the graph is both the boot configuration and the security policy:
//! a component can do exactly what its links in the graph let it do. Take
//! out its link to the console and it cannot log; in fact it cannot start,
//! because a component only runs with every import linked.
//!
//! An instance can be restarted when it traps, a driver linked to a device,
//! and the kernel told to keep compiled code on disk through a store; see
//! `graph`.
//!
//! A machine need not have every device the graph names. A driver without
//! its device is left out, which is no failure, and so is what needs it. A
//! component that can do without another says that the import is optional: it
//! starts all the same, and asks whether it is there. The network stack does
//! so for its driver, so a machine with no network card has everything
//! above the stack, and its shell's `fetch` says why it cannot.
//! An instance that fails to start is as one that trapped: its step failed,
//! but what uses it starts. Its calls fail, unless the import is optional:
//! then it is not there. Steps that run or use an
//! instance that was left out are left out too. A link that names several
//! drivers is to the one that was not left out.
//!
//! A step that fails is reported and the others still run (one that names a
//! component that did not load, or an instance whose links were wrong,
//! fails too). A graph that does not parse
//! runs no steps at all. Once a graph's last step has run, init lets go of
//! its instances: those that were spawned keep running in tasks of their own,
//! and the rest stop.

mod graph;

wit_bindgen::generate!({
    path: [
        "../../wit/console.wit",
        "../../wit/clock.wit",
        "../../wit/hw.wit",
        "../../wit/virtio.wit",
        "../../wit/usb.wit",
        "../../wit/nic.wit",
        "../../wit/launch.wit",
        "../../wit/init.wit",
    ],
    world: "squire:init/init",
    generate_all,
    // `run` is async in WIT; init waits only through the kernel interface,
    // whose functions are not async, so `run` is a plain function.
    sync: ["export:run"],
});

use graph::{Graph, Provider, Source, StepKind};
use squire::console::console::print;
use squire::init::kernel::{self, Component, Instance, Started};

/// The graph to follow unless init's arguments name others.
const DEFAULT_GRAPH: &str = "system/boot.graph";

struct Init;

impl Guest for Init {
    fn run(args: Vec<String>) -> Result<(), String> {
        let default = [DEFAULT_GRAPH.to_string()];
        let paths = match args.get(1..) {
            Some(paths) if !paths.is_empty() => paths,
            _ => &default,
        };
        let mut components = Components::default();
        let mut failed = 0;
        for path in paths {
            failed += follow_file(path, &mut components);
        }
        match failed {
            0 => Ok(()),
            1 => Err("1 step failed".into()),
            n => Err(format!("{n} steps failed")),
        }
    }
}

export!(Init);

/// The components init has, by index. Each file is loaded (and compiled)
/// once, however many graphs name it.
#[derive(Default)]
struct Components {
    all: Vec<Component>,
    /// Indexes into `all` of the files compiled so far, by path.
    files: Vec<(String, usize)>,
}

impl Components {
    /// The component in the boot image file `path`, loaded: the kernel
    /// compiles it when it is first needed.
    fn load(&mut self, path: &str) -> Result<usize, String> {
        if let Some(&(_, i)) = self.files.iter().find(|(p, _)| p == path) {
            return Ok(i);
        }
        let component = Component::load(path).map_err(|e| format!("cannot load {path}: {e}"))?;
        self.all.push(component);
        self.files.push((path.into(), self.all.len() - 1));
        Ok(self.all.len() - 1)
    }
}

/// Read, parse and follow the graph in the boot image file `path`, and
/// return how many steps failed. A graph that cannot be read or parsed
/// counts as one.
fn follow_file(path: &str, components: &mut Components) -> usize {
    let text = match kernel::read(path) {
        Ok(text) => text,
        Err(e) => {
            print(&format!("cannot follow {path}: {e}"));
            return 1;
        }
    };
    match graph::parse(&text) {
        Ok(graph) => {
            print(&format!("following {path} ({} steps)", graph.steps.len()));
            follow(&graph, components)
        }
        Err(e) => {
            print(&format!("cannot follow {path}: {e}"));
            1
        }
    }
}

/// An instance the graph started, or its empty place.
struct Place {
    instance: Instance,
    /// Whether the machine has nothing for it to run for.
    absent: bool,
}

/// Do `step` with the instance `name`, unless it was left out.
fn with_instance(
    name: &str,
    instances: &[(&str, Place)],
    step: impl FnOnce(&Instance) -> Result<(), String>,
) -> Result<(), String> {
    match find(instances, name, "instance")? {
        Place { absent: true, .. } => Ok(()),
        Place { instance, .. } => step(instance),
    }
}

/// Run the steps of `graph` in order, and return how many failed.
fn follow(graph: &Graph<'_>, components: &mut Components) -> usize {
    // The graph's names for components (indexes in `components`) and its
    // instances.
    let mut named: Vec<(&str, usize)> = Vec::new();
    let mut instances: Vec<(&str, Place)> = Vec::new();
    let mut failed = 0;
    for step in &graph.steps {
        let result = match &step.kind {
            StepKind::Component { name, source } => load(source, &named, components).and_then(|component| {
                named.push((name, component));
                // The kernel compiles a component when it is first needed.
                // One this graph starts is compiled now, in the graph's
                // order; one it only composes into others never is (a
                // JavaScript app's engine takes minutes).
                match graph.starts(name) {
                    true => components.all[component]
                        .imports()
                        .map(drop)
                        .map_err(|e| format!("cannot compile {name}: {e}")),
                    false => Ok(()),
                }
            }),
            StepKind::Instance {
                name,
                component,
                links,
                restart,
            } => find(&named, component, "component")
                .and_then(|&component| start(name, &components.all[component], links, *restart, &instances))
                .and_then(|(instance, started)| {
                    let (absent, result) = match started {
                        Started::Running => {
                            let wiring: Vec<String> = links.iter().map(ToString::to_string).collect();
                            let restarts = if *restart { " (restarts if it traps)" } else { "" };
                            match wiring.is_empty() {
                                true => print(&format!("started {name}{restarts}, with no links")),
                                false => print(&format!("started {name}{restarts}: {}", wiring.join(", "))),
                            }
                            (false, Ok(()))
                        }
                        Started::Absent(why) => {
                            print(&format!("left out {name}: {why}"));
                            (true, Ok(()))
                        }
                        Started::Failed(why) => (false, Err(format!("cannot start {name}: {why}"))),
                    };
                    instances.push((name, Place { instance, absent }));
                    result
                }),
            StepKind::Run { instance, args } => run(instance, args, &instances),
            StepKind::Spawn { instance, args } => spawn(instance, args, &instances),
            StepKind::KeepCompiled { instance } => with_instance(instance, &instances, |cache| {
                kernel::keep_compiled(cache)
                    .map_err(|e| format!("cannot keep compiled code in {instance}: {e}"))
            }),
        };
        if let Err(message) = result {
            print(&format!("line {}: {message}", step.line));
            failed += 1;
        }
    }
    failed
}

/// Compile or compose a component, for its index in `components`.
fn load(source: &Source<'_>, named: &[(&str, usize)], components: &mut Components) -> Result<usize, String> {
    match source {
        Source::File(path) => components.load(path),
        Source::Compose { socket, plugs } => {
            let socket = &components.all[*find(named, socket, "component")?];
            let plugs = plugs
                .iter()
                .map(|plug| Ok(&components.all[*find(named, plug, "component")?]))
                .collect::<Result<Vec<_>, String>>()?;
            let composed = Component::compose(socket, &plugs).map_err(|e| format!("cannot compose: {e}"))?;
            components.all.push(composed);
            Ok(components.all.len() - 1)
        }
    }
}

/// Start the instance `name` of `component`, linked as `links` say, and
/// restarted when it traps if `restart`. Whether it runs comes with it.
fn start(
    name: &str,
    component: &Component,
    links: &[graph::Link<'_>],
    restart: bool,
    instances: &[(&str, Place)],
) -> Result<(Instance, Started), String> {
    let imports = component
        .imports()
        .map_err(|e| format!("cannot start {name}: {e}"))?;
    let mut resolved = Vec::new();
    for link in links {
        let import =
            graph::resolve(link.import, &imports).map_err(|e| format!("cannot start {name}: {e}"))?;
        let provider = match &link.provider {
            Provider::Kernel => kernel::Provider::Kernel,
            Provider::Device(device) => kernel::Provider::Device(device.to_string()),
            Provider::Nothing => kernel::Provider::Nothing,
            Provider::Instances(names) => kernel::Provider::Instance(&present(names, instances)?.instance),
        };
        resolved.push(kernel::Link {
            name: import.to_string(),
            provider,
        });
    }
    let on_trap = match restart {
        true => kernel::OnTrap::Restart,
        false => kernel::OnTrap::Stop,
    };
    Instance::start(name, component, &resolved, on_trap).map_err(|e| format!("cannot start {name}: {e}"))
}

/// The first of the instances `names` that was not left out, or the first if
/// they all were.
fn present<'a>(names: &[&str], instances: &'a [(&str, Place)]) -> Result<&'a Place, String> {
    let places = names
        .iter()
        .map(|name| find(instances, name, "instance"))
        .collect::<Result<Vec<_>, _>>()?;
    let there = places.iter().find(|place| !place.absent);
    Ok(there.unwrap_or(&places[0]))
}

/// Run the instance `name` with `args` after its name, and wait for it.
fn run(name: &str, args: &[&str], instances: &[(&str, Place)]) -> Result<(), String> {
    with_instance(name, instances, |instance| {
        instance
            .run(&argv(name, args))
            .map_err(|e| format!("{name} failed: {e}"))?;
        print(&format!("{name} finished"));
        Ok(())
    })
}

/// Run the instance `name` with `args` after its name in a task of its
/// own, without waiting for it.
fn spawn(name: &str, args: &[&str], instances: &[(&str, Place)]) -> Result<(), String> {
    with_instance(name, instances, |instance| {
        instance
            .spawn(&argv(name, args))
            .map_err(|e| format!("cannot spawn {name}: {e}"))?;
        print(&format!("spawned {name}"));
        Ok(())
    })
}

/// An instance's arguments: its name, then `args`.
fn argv(name: &str, args: &[&str]) -> Vec<String> {
    core::iter::once(name)
        .chain(args.iter().copied())
        .map(ToString::to_string)
        .collect()
}

/// The component or instance called `name`. Missing only if the step that
/// made it failed.
fn find<'a, T>(items: &'a [(&str, T)], name: &str, what: &str) -> Result<&'a T, String> {
    items
        .iter()
        .find(|(n, _)| *n == name)
        .map(|(_, item)| item)
        .ok_or_else(|| format!("the {what} {name} did not start"))
}
