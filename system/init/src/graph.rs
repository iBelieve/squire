//! The composition graph: what init starts, and how it wires it.
//!
//! A graph is a text file, one step per line, run in order:
//!
//! ```text
//! # A comment.
//! component NAME = PATH                      compile the component in PATH
//! component NAME = compose SOCKET PLUG...    fuse components (fused links)
//! instance NAME = COMPONENT [restart]        start an instance of COMPONENT
//!     IMPORT <- kernel                       link one of its imports to the kernel
//!     IMPORT <- kernel DEVICE                or to the kernel with a device
//!     IMPORT <- INSTANCE [or INSTANCE]...    or to an instance started above
//!     IMPORT <- nothing                      or to nothing, if it is optional
//! run INSTANCE [ARG...]                      call the instance's run export
//! spawn INSTANCE [ARG...]                    the same in a task of its own
//! keep-compiled INSTANCE                     keep compiled code on disk through it
//! ```
//!
//! The indented lines after an `instance` line are its links: one for each
//! of its imports, nothing more and nothing less. `IMPORT` is the
//! interface's full name (`squire:console/console@0.1.0`) or just its own
//! name (`console`) when that is unambiguous. Names are defined before they
//! are used, so the graph has no cycles, and `kernel` is not an instance
//! name, nor are `init` and `nothing`.
//!
//! A component says which of its imports it can do without (`use optional`
//! in Squire, `squire_optional::imports!` in Rust). One that is linked to
//! nothing, or to an instance that was left out, is not there for it.
//!
//! An instance with `restart` is restarted when it traps: a fresh instance
//! of the same component, linked the same way, takes its place. Without it,
//! an instance that traps stays stopped. A link to the kernel with a device
//! gives a driver the device's registers and interrupt (`device <- kernel
//! uart`), or a virtio device with its queues (`device <- kernel
//! virtio-rng`). If the machine has no such device, the instance is left
//! out, and so is each that needs it.
//!
//! A link to several instances (`link <- virtio-net or pi-ethernet`) is to
//! the first of them that is not left out: drivers for the same thing in
//! different machines.
//!
//! `run` waits for the instance's `run` export to return before the next
//! step; `spawn` does not wait, and the instance keeps running, alongside
//! the rest of the graph and after it, for as long as it likes.
//!
//! `keep-compiled` has the kernel keep the components it compiles from then
//! on in the instance's compile cache export (a store's), and look for them
//! there first, so that the next boot need not compile them.

use std::fmt;

/// A parsed graph: its steps in order.
#[derive(Debug, PartialEq)]
pub struct Graph<'a> {
    pub steps: Vec<Step<'a>>,
}

impl Graph<'_> {
    /// Whether the graph starts an instance of the component it calls
    /// `component`.
    pub fn starts(&self, component: &str) -> bool {
        self.steps
            .iter()
            .any(|step| matches!(step.kind, StepKind::Instance { component: c, .. } if c == component))
    }
}

/// One step, and the line it is on (from 1).
#[derive(Debug, PartialEq)]
pub struct Step<'a> {
    pub line: usize,
    pub kind: StepKind<'a>,
}

#[derive(Debug, PartialEq)]
pub enum StepKind<'a> {
    Component {
        name: &'a str,
        source: Source<'a>,
    },
    Instance {
        name: &'a str,
        component: &'a str,
        links: Vec<Link<'a>>,
        /// Whether it is restarted when it traps.
        restart: bool,
    },
    Run {
        instance: &'a str,
        args: Vec<&'a str>,
    },
    Spawn {
        instance: &'a str,
        args: Vec<&'a str>,
    },
    KeepCompiled {
        instance: &'a str,
    },
}

/// Where a component comes from.
#[derive(Debug, PartialEq)]
pub enum Source<'a> {
    /// A file in the boot image.
    File(&'a str),
    /// Other components, composed.
    Compose { socket: &'a str, plugs: Vec<&'a str> },
}

/// One import of an instance and who provides it.
#[derive(Debug, PartialEq)]
pub struct Link<'a> {
    /// The interface, as written: a full name or a short one.
    pub import: &'a str,
    pub provider: Provider<'a>,
}

#[derive(Debug, PartialEq)]
pub enum Provider<'a> {
    Kernel,
    /// The kernel, with the device of this name.
    Device(&'a str),
    /// The first of these that is not left out; there is at least one.
    Instances(Vec<&'a str>),
    Nothing,
}

impl fmt::Display for Link<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.provider {
            Provider::Kernel => write!(f, "{} <- kernel", self.import),
            Provider::Device(device) => write!(f, "{} <- kernel {device}", self.import),
            Provider::Instances(names) => write!(f, "{} <- {}", self.import, names.join(" or ")),
            Provider::Nothing => write!(f, "{} <- nothing", self.import),
        }
    }
}

/// An error on a line of the graph.
#[derive(Debug, PartialEq)]
pub struct Error {
    pub line: usize,
    pub message: String,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "line {}: {}", self.line, self.message)
    }
}

/// Parse and check the graph `text`.
pub fn parse(text: &str) -> Result<Graph<'_>, Error> {
    let mut steps: Vec<Step<'_>> = Vec::new();
    let mut components: Vec<&str> = Vec::new();
    let mut instances: Vec<&str> = Vec::new();
    // Whether the last step is an instance that links may follow.
    let mut in_instance = false;
    for (i, raw) in text.lines().enumerate() {
        let line = i + 1;
        let error = |message: String| Error { line, message };
        let code = raw.split('#').next().unwrap_or("");
        let words: Vec<&str> = code.split_whitespace().collect();
        if words.is_empty() {
            continue;
        }
        if code.starts_with([' ', '\t']) {
            let Some(Step {
                kind: StepKind::Instance { name, links, .. },
                ..
            }) = steps.last_mut().filter(|_| in_instance)
            else {
                return Err(error(
                    "an indented line is a link, which belongs under an instance".into(),
                ));
            };
            let malformed = || {
                error(
                    "a link is IMPORT <- kernel, IMPORT <- kernel DEVICE, IMPORT <- INSTANCE [or INSTANCE]... or IMPORT <- nothing"
                        .into(),
                )
            };
            let (import, provider) = match words.as_slice() {
                [import, "<-", "kernel"] => (*import, Provider::Kernel),
                [import, "<-", "nothing"] => (*import, Provider::Nothing),
                [import, "<-", "kernel", device] => (*import, Provider::Device(device)),
                [import, "<-", names @ ..] => {
                    let names = alternatives(names).ok_or_else(malformed)?;
                    for provider in &names {
                        check_provider(provider, name, &instances).map_err(error)?;
                    }
                    (*import, Provider::Instances(names))
                }
                _ => return Err(malformed()),
            };
            if links.iter().any(|l| l.import == import) {
                return Err(error(format!("{import} is linked twice")));
            }
            links.push(Link { import, provider });
            continue;
        }
        in_instance = false;
        let kind = match words.as_slice() {
            ["component", name, "=", "compose", socket, plugs @ ..] => {
                if plugs.is_empty() {
                    return Err(error("compose needs a socket and at least one plug".into()));
                }
                for part in core::iter::once(socket).chain(plugs) {
                    if !components.contains(part) {
                        return Err(error(format!("no component {part} is defined above")));
                    }
                }
                define(&mut components, name, "a component").map_err(error)?;
                StepKind::Component {
                    name,
                    source: Source::Compose {
                        socket,
                        plugs: plugs.to_vec(),
                    },
                }
            }
            ["component", name, "=", path] => {
                define(&mut components, name, "a component").map_err(error)?;
                StepKind::Component {
                    name,
                    source: Source::File(path),
                }
            }
            ["instance", name, "=", component, options @ ..] => {
                let restart = match options {
                    [] => false,
                    ["restart"] => true,
                    _ => return Err(error("an instance can only be followed by restart".into())),
                };
                if matches!(*name, "kernel" | "init" | "nothing") {
                    return Err(error(format!("{name} is not a name for an instance")));
                }
                if !components.contains(component) {
                    return Err(error(format!("no component {component} is defined above")));
                }
                define(&mut instances, name, "an instance").map_err(error)?;
                in_instance = true;
                StepKind::Instance {
                    name,
                    component,
                    links: Vec::new(),
                    restart,
                }
            }
            [verb @ ("run" | "spawn"), instance, args @ ..] => {
                if !instances.contains(instance) {
                    return Err(error(format!("no instance {instance} is started above")));
                }
                let args = args.to_vec();
                match *verb {
                    "run" => StepKind::Run { instance, args },
                    _ => StepKind::Spawn { instance, args },
                }
            }
            ["keep-compiled", instance] => {
                if !instances.contains(instance) {
                    return Err(error(format!("no instance {instance} is started above")));
                }
                StepKind::KeepCompiled { instance }
            }
            _ => {
                return Err(error(
                    "expected component NAME = ..., instance NAME = COMPONENT, run INSTANCE, spawn INSTANCE or keep-compiled INSTANCE"
                        .into(),
                ));
            }
        };
        steps.push(Step { line, kind });
    }
    Ok(Graph { steps })
}

/// The names in `A or B or C`.
fn alternatives<'a>(words: &[&'a str]) -> Option<Vec<&'a str>> {
    let (first, rest) = words.split_first()?;
    let mut names = vec![*first];
    for pair in rest.chunks(2) {
        let ["or", name] = *pair else { return None };
        names.push(name);
    }
    let reserved = names.iter().any(|name| matches!(*name, "kernel" | "nothing"));
    (!reserved).then_some(names)
}

/// Whether the instance `name` can have a link to `provider`.
fn check_provider(provider: &str, name: &str, instances: &[&str]) -> Result<(), String> {
    if provider == name {
        return Err(format!("{name} cannot be linked to itself"));
    }
    if !instances.contains(&provider) {
        return Err(format!("no instance {provider} is started above"));
    }
    Ok(())
}

/// Add `name` to `names`, unless it is there already.
fn define<'a>(names: &mut Vec<&'a str>, name: &'a str, what: &str) -> Result<(), String> {
    if names.contains(&name) {
        return Err(format!("there is already {what} called {name}"));
    }
    names.push(name);
    Ok(())
}

/// The full name of the import `written` (as a link names it) among a
/// component's `imports`: the same full name, or the only one whose
/// interface is called `written` (`console` for
/// `squire:console/console@0.1.0`).
pub fn resolve<'a>(written: &str, imports: &'a [String]) -> Result<&'a str, String> {
    if let Some(import) = imports.iter().find(|i| *i == written) {
        return Ok(import);
    }
    let mut matches = imports.iter().filter(|i| interface_name(i) == written);
    match (matches.next(), matches.next()) {
        (Some(import), None) => Ok(import),
        (Some(a), Some(b)) => Err(format!("{written} could be {a} or {b}: use the full name")),
        (None, _) => Err(format!("it does not import {written}")),
    }
}

/// `console` for `squire:console/console@0.1.0`.
fn interface_name(import: &str) -> &str {
    let name = import.rsplit('/').next().unwrap_or(import);
    name.split('@').next().unwrap_or(name)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn link<'a>(import: &'a str, provider: Option<&'a str>) -> Link<'a> {
        Link {
            import,
            provider: match provider {
                None => Provider::Kernel,
                Some(name) => Provider::Instances(vec![name]),
            },
        }
    }

    fn error(text: &str) -> String {
        parse(text).expect_err("the graph should not parse").to_string()
    }

    #[test]
    fn keep_compiled_names_an_instance() {
        let graph = parse(
            "component store = services/storage/store.wasm\ninstance store = store\nkeep-compiled store\n",
        )
        .unwrap();
        assert_eq!(graph.steps[2].kind, StepKind::KeepCompiled { instance: "store" });
        assert_eq!(
            error("keep-compiled store\n"),
            "line 1: no instance store is started above"
        );
        assert!(
            error("component s = s.wasm\ninstance s = s\nkeep-compiled s extra\n")
                .starts_with("line 3: expected")
        );
    }

    #[test]
    fn parses_every_kind_of_step() {
        let graph = parse(
            "# services\n\
             component pong = apps/pong.wasm\n\
             component ping = apps/ping.wasm   # an app\n\
             component both = compose ping pong\n\
             \n\
             instance pong = pong\n\
             instance ping = ping\n\
             \x20   console <- kernel\n\
             \n\
             \t# comments may sit between links\n\
             \tsquire:ping/pong@0.1.0 <- pong\n\
             \tentropy <- nothing\n\
             run ping 10 more\n\
             spawn pong forever\n\
             instance uart = pong restart\n\
             \x20   device <- kernel uart0\n",
        )
        .unwrap();
        let kinds: Vec<(usize, &StepKind)> = graph.steps.iter().map(|s| (s.line, &s.kind)).collect();
        assert_eq!(
            kinds,
            [
                (
                    2,
                    &StepKind::Component {
                        name: "pong",
                        source: Source::File("apps/pong.wasm")
                    }
                ),
                (
                    3,
                    &StepKind::Component {
                        name: "ping",
                        source: Source::File("apps/ping.wasm")
                    }
                ),
                (
                    4,
                    &StepKind::Component {
                        name: "both",
                        source: Source::Compose {
                            socket: "ping",
                            plugs: vec!["pong"]
                        }
                    }
                ),
                (
                    6,
                    &StepKind::Instance {
                        name: "pong",
                        component: "pong",
                        links: Vec::new(),
                        restart: false,
                    }
                ),
                (
                    7,
                    &StepKind::Instance {
                        name: "ping",
                        component: "ping",
                        links: vec![
                            link("console", None),
                            link("squire:ping/pong@0.1.0", Some("pong")),
                            Link {
                                import: "entropy",
                                provider: Provider::Nothing
                            },
                        ],
                        restart: false,
                    }
                ),
                (
                    13,
                    &StepKind::Run {
                        instance: "ping",
                        args: vec!["10", "more"]
                    }
                ),
                (
                    14,
                    &StepKind::Spawn {
                        instance: "pong",
                        args: vec!["forever"]
                    }
                ),
                (
                    15,
                    &StepKind::Instance {
                        name: "uart",
                        component: "pong",
                        links: vec![Link {
                            import: "device",
                            provider: Provider::Device("uart0")
                        }],
                        restart: true,
                    }
                ),
            ]
        );
    }

    #[test]
    fn a_link_can_have_alternatives() {
        let text = "component a = a.wasm\ninstance x = a\ninstance y = a\ninstance z = a\n  i <- x or y";
        let graph = parse(text).unwrap();
        let StepKind::Instance { links, .. } = &graph.steps[3].kind else {
            panic!("not an instance: {:?}", graph.steps[3]);
        };
        assert_eq!(links[0].provider, Provider::Instances(vec!["x", "y"]));
        assert_eq!(links[0].to_string(), "i <- x or y");

        let link = |link: &str| error(&text.replace("x or y", link));
        assert_eq!(link("x or w"), "line 5: no instance w is started above");
        assert_eq!(link("x or z"), "line 5: z cannot be linked to itself");
        for malformed in [
            "x or",
            "x y",
            "x and y",
            "kernel or x",
            "x or kernel",
            "x or nothing",
        ] {
            assert!(link(malformed).starts_with("line 5: a link is"), "{malformed}");
        }
    }

    #[test]
    fn an_empty_graph_has_no_steps() {
        assert_eq!(parse("\n# nothing\n").unwrap(), Graph { steps: Vec::new() });
    }

    #[test]
    fn names_are_defined_before_use() {
        assert_eq!(error("instance a = b"), "line 1: no component b is defined above");
        assert_eq!(
            error("component a = a.wasm\ninstance x = a\n  i <- y"),
            "line 3: no instance y is started above"
        );
        assert_eq!(
            error("component a = a.wasm\ninstance x = a\n  i <- x"),
            "line 3: x cannot be linked to itself"
        );
        assert_eq!(error("run x"), "line 1: no instance x is started above");
        assert_eq!(error("spawn x"), "line 1: no instance x is started above");
        assert_eq!(
            error("component a = a.wasm\ncomponent b = compose a c"),
            "line 2: no component c is defined above"
        );
    }

    #[test]
    fn names_are_unique() {
        assert_eq!(
            error("component a = a.wasm\ncomponent a = b.wasm"),
            "line 2: there is already a component called a"
        );
        assert_eq!(
            error("component a = a.wasm\ninstance x = a\ninstance x = a"),
            "line 3: there is already an instance called x"
        );
        assert_eq!(
            error("component a = a.wasm\ninstance kernel = a"),
            "line 2: kernel is not a name for an instance"
        );
        assert_eq!(
            error("component a = a.wasm\ninstance init = a"),
            "line 2: init is not a name for an instance"
        );
        assert_eq!(
            error("component a = a.wasm\ninstance nothing = a"),
            "line 2: nothing is not a name for an instance"
        );
    }

    #[test]
    fn links_belong_under_an_instance() {
        assert_eq!(
            error("  console <- kernel"),
            "line 1: an indented line is a link, which belongs under an instance"
        );
        assert_eq!(
            error("component a = a.wasm\ninstance x = a\nrun x\n  console <- kernel"),
            "line 4: an indented line is a link, which belongs under an instance"
        );
        assert_eq!(
            error("component a = a.wasm\ninstance x = a\n  console kernel"),
            "line 3: a link is IMPORT <- kernel, IMPORT <- kernel DEVICE, IMPORT <- INSTANCE [or INSTANCE]... or IMPORT <- nothing"
        );
        assert_eq!(
            error("component a = a.wasm\ninstance x = a\n  c <- kernel\n  c <- kernel"),
            "line 4: c is linked twice"
        );
    }

    #[test]
    fn malformed_steps_are_errors() {
        let expected = "expected component NAME = ..., instance NAME = COMPONENT, run INSTANCE, spawn INSTANCE or keep-compiled INSTANCE";
        assert_eq!(error("start x"), format!("line 1: {expected}"));
        assert_eq!(error("spawn"), format!("line 1: {expected}"));
        assert_eq!(error("component a a.wasm"), format!("line 1: {expected}"));
        assert_eq!(
            error("component a = a.wasm\ncomponent b = compose a"),
            "line 2: compose needs a socket and at least one plug"
        );
        assert_eq!(
            error("component a = a.wasm\ninstance x = a forever"),
            "line 2: an instance can only be followed by restart"
        );
        assert_eq!(
            error("component a = a.wasm\ninstance x = a\n  d <- kernel uart extra"),
            "line 3: a link is IMPORT <- kernel, IMPORT <- kernel DEVICE, IMPORT <- INSTANCE [or INSTANCE]... or IMPORT <- nothing"
        );
    }

    #[test]
    fn graphs_know_which_components_they_start() {
        let graph = parse(
            "component app = app.wasm\n\
             component wasi = wasi.wasm\n\
             component both = compose app wasi\n\
             instance both = both",
        )
        .unwrap();
        assert!(graph.starts("both"));
        assert!(!graph.starts("app"));
        assert!(!graph.starts("wasi"));
    }

    #[test]
    fn imports_resolve_by_full_or_short_name() {
        let imports = vec![
            "squire:console/console@0.1.0".to_string(),
            "squire:ping/pong@0.1.0".to_string(),
            "other:ping/pong".to_string(),
        ];
        assert_eq!(resolve("console", &imports), Ok("squire:console/console@0.1.0"));
        assert_eq!(
            resolve("squire:ping/pong@0.1.0", &imports),
            Ok("squire:ping/pong@0.1.0")
        );
        assert_eq!(
            resolve("pong", &imports),
            Err("pong could be squire:ping/pong@0.1.0 or other:ping/pong: use the full name".into())
        );
        assert_eq!(resolve("clock", &imports), Err("it does not import clock".into()));
    }

    #[test]
    fn links_display_as_written() {
        assert_eq!(link("console", None).to_string(), "console <- kernel");
        assert_eq!(link("pong", Some("p")).to_string(), "pong <- p");
        let device = Link {
            import: "device",
            provider: Provider::Device("uart"),
        };
        assert_eq!(device.to_string(), "device <- kernel uart");
    }
}
