//! Init: the root component (milestone 5).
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
//! So the graph is both the boot configuration and the security policy:
//! a component can do exactly what its links in the graph let it do. Take
//! out its link to the console and it cannot log; in fact it cannot start,
//! because a component only runs with every import linked.
//!
//! An instance can be restarted when it traps (milestone 8), a driver
//! linked to a device, and the kernel told to keep compiled code on disk
//! through a store (the storage milestone); see `graph`.
//!
//! A step that fails is reported and the others still run (an instance that
//! did not start fails the steps that use it). A graph that does not parse
//! runs no steps at all. Once a graph's last step has run, init lets go of
//! its instances, but for those a later graph uses (init reads every graph
//! before it follows the first): those that were spawned keep running in
//! tasks of their own (milestone 6), and the rest stop.

mod graph;

wit_bindgen::generate!({
    path: [
        "../../wit/console.wit",
        "../../wit/clock.wit",
        "../../wit/hw.wit",
        "../../wit/virtio.wit",
        "../../wit/launch.wit",
        "../../wit/taint.wit",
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
use squire::init::kernel::{self, Component, Instance};
use squire::taint::grants;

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
        // Read and parse them all first, so that the instances a later
        // graph uses are kept for it.
        let texts: Vec<Result<String, String>> = paths.iter().map(|path| kernel::read(path)).collect();
        let mut defined: Vec<String> = Vec::new();
        let mut graphs = Vec::new();
        for (path, text) in paths.iter().zip(&texts) {
            let graph = text
                .as_ref()
                .map_err(Clone::clone)
                .and_then(|text| graph::parse_after(text, &defined).map_err(|e| e.to_string()));
            if let Ok(graph) = &graph {
                for step in &graph.steps {
                    if let StepKind::Instance { name, .. } = step.kind {
                        defined.push(name.to_string());
                    }
                }
            }
            graphs.push((path, graph));
        }
        let mut kept: Vec<(String, Instance)> = Vec::new();
        for (i, (path, graph)) in graphs.iter().enumerate() {
            let graph = match graph {
                Ok(graph) => graph,
                Err(e) => {
                    print(&format!("cannot follow {path}: {e}"));
                    failed += 1;
                    continue;
                }
            };
            print(&format!("following {path} ({} steps)", graph.steps.len()));
            let later: Vec<&str> = graphs[i + 1..]
                .iter()
                .filter_map(|(_, g)| g.as_ref().ok())
                .flat_map(|g| g.earlier.iter().copied())
                .collect();
            failed += follow(graph, &mut components, &mut kept, &later);
        }
        match failed {
            0 => Ok(()),
            1 => Err("1 step failed".into()),
            n => Err(format!("{n} steps failed")),
        }
    }
}

export!(Init);

/// The components init has, by index. Each file is compiled once, however
/// many graphs name it.
#[derive(Default)]
struct Components {
    all: Vec<Component>,
    /// Indexes into `all` of the files compiled so far, by path.
    files: Vec<(String, usize)>,
}

impl Components {
    /// The component in the boot image file `path`, compiled.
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

/// Run the steps of `graph` in order, and return how many failed. It may
/// use the instances of earlier graphs in `kept`; then those that the
/// graphs after it use, `later`, go into `kept` in place of any of the
/// same name, and the rest are let go.
fn follow(
    graph: &Graph<'_>,
    components: &mut Components,
    kept: &mut Vec<(String, Instance)>,
    later: &[&str],
) -> usize {
    // The graph's names for components (indexes in `components`) and its
    // instances: its own first, then the earlier graphs' that it uses.
    let mut named: Vec<(&str, usize)> = Vec::new();
    let mut instances = Instances {
        own: Vec::new(),
        kept,
    };
    let mut failed = 0;
    for step in &graph.steps {
        let result = match &step.kind {
            StepKind::Component { name, source } => {
                load(source, &named, components).map(|component| named.push((name, component)))
            }
            StepKind::Instance {
                name,
                component,
                links,
                restart,
                trusted,
            } => find(&named, component, "component")
                .and_then(|&component| {
                    let options = Options {
                        restart: *restart,
                        trusted: *trusted,
                    };
                    start(name, &components.all[component], links, options, &instances)
                })
                .map(|instance| {
                    let wiring: Vec<String> = links.iter().map(ToString::to_string).collect();
                    let restarts = match (*restart, *trusted) {
                        (false, false) => "",
                        (true, false) => " (restarts if it traps)",
                        (false, true) => " (trusted with labeled data)",
                        (true, true) => " (restarts if it traps, trusted with labeled data)",
                    };
                    match wiring.is_empty() {
                        true => print(&format!("started {name}{restarts}, with no links")),
                        false => print(&format!("started {name}{restarts}: {}", wiring.join(", "))),
                    }
                    instances.own.push((name.to_string(), instance));
                }),
            StepKind::Run { instance, args } => run(instance, args, &instances),
            StepKind::Spawn { instance, args } => spawn(instance, args, &instances),
            StepKind::KeepCompiled { instance } => instances.find(instance).and_then(|cache| {
                kernel::keep_compiled(cache)
                    .map_err(|e| format!("cannot keep compiled code in {instance}: {e}"))
            }),
            StepKind::Grant {
                app,
                label,
                host,
                once,
            } => {
                let duration = match once {
                    true => grants::Duration::Once,
                    false => grants::Duration::Session,
                };
                grants::give(app, label, host, duration)
                    .map(|id| print(&format!("grant {id}: {label} may go to {host} for {app}")))
                    .map_err(|e| format!("cannot grant {label} to {host} for {app}: {e}"))
            }
        };
        if let Err(message) = result {
            print(&format!("line {}: {message}", step.line));
            failed += 1;
        }
    }
    let own = instances.own;
    for (name, instance) in own {
        if later.contains(&name.as_str()) {
            kept.retain(|(n, _)| *n != name);
            kept.push((name, instance));
        }
    }
    kept.retain(|(n, _)| later.contains(&n.as_str()));
    failed
}

/// The instances a graph can use: its own, then those init kept from
/// earlier graphs.
struct Instances<'k> {
    own: Vec<(String, Instance)>,
    kept: &'k [(String, Instance)],
}

impl Instances<'_> {
    /// The instance called `name`: the graph's own, or the latest of that
    /// name an earlier graph defined. Missing only if the step that
    /// started it failed.
    fn find(&self, name: &str) -> Result<&Instance, String> {
        self.own
            .iter()
            .rev()
            .chain(self.kept.iter().rev())
            .find(|(n, _)| n == name)
            .map(|(_, instance)| instance)
            .ok_or_else(|| format!("the instance {name} did not start"))
    }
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

/// How an instance is started.
struct Options {
    /// Restarted when it traps.
    restart: bool,
    /// Trusted with labeled data.
    trusted: bool,
}

/// Start the instance `name` of `component`, linked as `links` say, as
/// `options` say.
fn start(
    name: &str,
    component: &Component,
    links: &[graph::Link<'_>],
    options: Options,
    instances: &Instances<'_>,
) -> Result<Instance, String> {
    let imports = component.imports();
    let mut resolved = Vec::new();
    for link in links {
        let import =
            graph::resolve(link.import, &imports).map_err(|e| format!("cannot start {name}: {e}"))?;
        let provider = match link.provider {
            Provider::Kernel => kernel::Provider::Kernel,
            Provider::Device(device) => kernel::Provider::Device(device.to_string()),
            Provider::Instance(instance) => kernel::Provider::Instance(instances.find(instance)?),
        };
        resolved.push(kernel::Link {
            name: import.to_string(),
            provider,
        });
    }
    let on_trap = match options.restart {
        true => kernel::OnTrap::Restart,
        false => kernel::OnTrap::Stop,
    };
    Instance::start(name, component, &resolved, on_trap, options.trusted)
        .map_err(|e| format!("cannot start {name}: {e}"))
}

/// Run the instance `name` with `args` after its name, and wait for it.
fn run(name: &str, args: &[&str], instances: &Instances<'_>) -> Result<(), String> {
    let instance = instances.find(name)?;
    instance
        .run(&argv(name, args))
        .map_err(|e| format!("{name} failed: {e}"))?;
    print(&format!("{name} finished"));
    Ok(())
}

/// Run the instance `name` with `args` after its name in a task of its
/// own, without waiting for it.
fn spawn(name: &str, args: &[&str], instances: &Instances<'_>) -> Result<(), String> {
    let instance = instances.find(name)?;
    instance
        .spawn(&argv(name, args))
        .map_err(|e| format!("cannot spawn {name}: {e}"))?;
    print(&format!("spawned {name}"));
    Ok(())
}

/// An instance's arguments: its name, then `args`.
fn argv(name: &str, args: &[&str]) -> Vec<String> {
    core::iter::once(name)
        .chain(args.iter().copied())
        .map(ToString::to_string)
        .collect()
}

/// The component called `name`. Missing only if the step that made it
/// failed.
fn find<'a, T>(items: &'a [(&str, T)], name: &str, what: &str) -> Result<&'a T, String> {
    items
        .iter()
        .find(|(n, _)| *n == name)
        .map(|(_, item)| item)
        .ok_or_else(|| format!("the {what} {name} did not start"))
}
