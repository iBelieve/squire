//! Runs a Squire boot image on Wasmtime.
//!
//! The kernel and `squire-mkimage run` (the same thing on a host, for
//! debugging) both call [`run_boot_image`]; only printing and the clock
//! differ, and those come from a [`Platform`].
//!
//! The boot image holds:
//!
//! - `compiler.cwasm`: the compiler component, already compiled to Pulley.
//!   It compiles everything else on the device, and composes components.
//! - `services/*.wasm`: components that provide interfaces to apps.
//! - `apps/*.wasm`: components in the `squire:console/app` world
//!   (`wit/console.wit`), which may also import interfaces that services
//!   export.
//!
//! Each app runs in a store of its own, with the kernel's console as its
//! `squire:console/console` import. An app that imports interfaces from
//! services is run twice, to compare the two ways of linking components
//! (milestone 4):
//!
//! - with **kernel links** ([`squire_link`]): each service in a store of its
//!   own, the kernel forwarding every call;
//! - with **fused links**: the compiler component composes the app and its
//!   services into one component, so calls between them need no kernel code.
//!
//! Apps that export the `squire:ping/bench` interface (`wit/ping.wit`) are
//! also timed in both, see `bench.rs`.

#![no_std]

extern crate alloc;

mod bench;

use alloc::borrow::ToOwned;
use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;
use core::fmt;
use core::sync::atomic::{AtomicU64, Ordering};
use squire_link::{Links, ProviderId};
use wasmtime::component::{Component, HasSelf, Instance, Linker};
use wasmtime::{Engine, Result, Store, StoreLimits, StoreLimitsBuilder, UpdateDeadline, bail};

/// Bindings for the compiler component (`wit/compiler.wit`).
mod compiler {
    wasmtime::component::bindgen!({ path: "../../wit/compiler.wit" });
}

/// Bindings for apps (`wit/console.wit`).
mod console {
    wasmtime::component::bindgen!({ path: "../../wit/console.wit", world: "app" });
}

/// What the runtime needs from wherever it runs.
pub trait Platform: Sync {
    /// Print a line of the runtime's own.
    fn log(&self, line: fmt::Arguments<'_>);

    /// Print a line that the guest `name` printed through its console. It
    /// is untrusted: the platform has to show it safely, on one line.
    fn guest_line(&self, name: &str, line: &str);

    /// Print `text` after `prefix`. The text may come from a guest (an error
    /// message, a trap with its backtrace) and span lines: the platform has
    /// to show each line safely, the ones after the first indented.
    fn report(&self, prefix: &str, text: &str);

    /// A clock for timing, in nanoseconds from any starting point.
    fn now_ns(&self) -> u64;
}

macro_rules! log {
    ($platform:expr, $($arg:tt)*) => { $platform.log(format_args!($($arg)*)) };
}
pub(crate) use log;

/// One file in the boot image.
#[derive(Clone, Copy)]
pub struct File<'a> {
    pub name: &'a str,
    pub data: &'a [u8],
}

/// How to run the boot image.
pub struct Options<'a> {
    /// Arguments for every app, after its name.
    pub args: &'a [&'a str],
    /// Calls of each kind to time in benchmarks.
    pub bench_iterations: u32,
}

/// The name of the console interface, which the kernel itself provides.
const CONSOLE: &str = "squire:console/console@0.1.0";

/// Each app's (and service's) memory limit.
pub const APP_MEMORY: usize = 64 << 20;

/// The compiler's memory limit. It is trusted code, but its input is not.
pub const COMPILER_MEMORY: usize = 256 << 20;

/// Epoch deadlines reached by guests, counted for the log. A guest that
/// reaches its deadline is where a scheduler will preempt it later
/// (milestone 6); for now it just carries on.
static YIELDS: AtomicU64 = AtomicU64::new(0);

/// Epoch deadlines reached by guests so far.
pub fn yields() -> u64 {
    YIELDS.load(Ordering::Relaxed)
}

/// Compile and run every app in the boot image `files`. An app that fails to
/// compile, link or run is reported and does not stop the others; only a
/// broken boot image, or a compiler that will not start, is an error.
///
/// # Safety
///
/// `compiler.cwasm` in `files` is loaded as Wasmtime output for `engine`,
/// which Wasmtime cannot fully check: it must have been made by
/// `tools/mkimage` with this Wasmtime version and `squire_engine::config()`.
/// The boot image is as trusted as the kernel.
pub unsafe fn run_boot_image(
    engine: &Engine,
    platform: &'static dyn Platform,
    files: &[File<'_>],
    options: &Options<'_>,
) -> Result<()> {
    let start = platform.now_ns();
    let Some(cwasm) = files.iter().find(|f| f.name == "compiler.cwasm") else {
        bail!("the boot image has no compiler.cwasm");
    };
    // SAFETY: the caller vouches for the boot image (see above).
    let compiler_component = unsafe { Component::deserialize(engine, cwasm.data)? };
    let (compiler, compiler_store) = start_compiler(engine, &compiler_component)?;
    log!(
        platform,
        "wasm: loaded the compiler component ({} KiB of Pulley bytecode) in {} ms",
        cwasm.data.len() >> 10,
        (platform.now_ns() - start) / 1_000_000
    );

    let mut console = Linker::<Guest>::new(engine);
    console::App::add_to_linker::<_, HasSelf<_>>(&mut console, |guest| guest)?;
    let mut boot = Boot {
        engine,
        platform,
        compiler_component,
        compiler,
        compiler_store,
        console,
    };

    let mut services = Vec::new();
    for (name, wasm) in in_dir(files, "services/") {
        if let Some(component) = boot.compile(name, wasm)? {
            services.push(Service {
                name,
                wasm,
                component,
            });
        }
    }
    for (name, wasm) in in_dir(files, "apps/") {
        if let Some(component) = boot.compile(name, wasm)? {
            boot.run_app(name, wasm, &component, &services, options)?;
        }
    }
    Ok(())
}

/// Instantiate the compiler component in a store of its own.
fn start_compiler(
    engine: &Engine,
    component: &Component,
) -> Result<(compiler::Compiler, Store<StoreLimits>)> {
    let mut store = Store::new(engine, limits(COMPILER_MEMORY));
    store.limiter(|limits| limits);
    count_epochs(&mut store);
    let compiler = compiler::Compiler::instantiate(&mut store, component, &Linker::new(engine))?;
    Ok((compiler, store))
}

/// The `*.wasm` files in `dir` (which ends in `/`), by name without the
/// directory and extension.
fn in_dir<'a>(files: &'a [File<'a>], dir: &'a str) -> impl Iterator<Item = (&'a str, &'a [u8])> + 'a {
    files.iter().filter_map(move |file| {
        let name = file.name.strip_prefix(dir)?.strip_suffix(".wasm")?;
        Some((name, file.data))
    })
}

/// A compiled service.
struct Service<'a> {
    name: &'a str,
    /// Its WebAssembly, for composing.
    wasm: &'a [u8],
    component: Component,
}

/// A service an app uses, and the interfaces it uses from it.
struct Provider<'s, 'a> {
    service: &'s Service<'a>,
    interfaces: Vec<String>,
}

struct Boot<'e> {
    engine: &'e Engine,
    platform: &'static dyn Platform,
    compiler_component: Component,
    compiler: compiler::Compiler,
    compiler_store: Store<StoreLimits>,
    /// A linker that provides the console.
    console: Linker<Guest>,
}

impl Boot<'_> {
    /// Compile `wasm` (a component called `name`) on the device. A
    /// compilation error, or a trap in the compiler (say, running out of
    /// memory on a big input), is reported and gives `None`.
    fn compile(&mut self, name: &str, wasm: &[u8]) -> Result<Option<Component>> {
        let start = self.platform.now_ns();
        let yields_before = yields();
        let result = self
            .compiler
            .call_compile_component(&mut self.compiler_store, wasm);
        let Some(compiled) = self.compiler_result(&format!("compile {name}"), result)? else {
            return Ok(None);
        };
        log!(
            self.platform,
            "wasm: compiled {name} ({} bytes) on the device in {} ms ({} epoch ticks)",
            wasm.len(),
            (self.platform.now_ns() - start) / 1_000_000,
            yields() - yields_before,
        );
        // SAFETY: deserializing trusts the bytes to be Wasmtime output for
        // this engine. They come from the compiler component, which uses
        // the same Wasmtime and configuration. Pulley bytecode is trusted
        // like native code, so the compiler is part of the trusted
        // computing base (see the planning doc).
        Ok(Some(unsafe { Component::deserialize(self.engine, &compiled)? }))
    }

    /// Run the app `name` (compiled to `component` from `wasm`), linked to
    /// the services it imports from, both ways if it imports any.
    fn run_app(
        &mut self,
        name: &str,
        wasm: &[u8],
        component: &Component,
        services: &[Service<'_>],
        options: &Options<'_>,
    ) -> Result<()> {
        let providers = match self.providers(component, services) {
            Ok(providers) => providers,
            Err(e) => {
                self.report(&format!("wasm: cannot run {name}: "), &e);
                return Ok(());
            }
        };
        if providers.is_empty() {
            match self.instantiate(name, component, &[]) {
                Ok((mut store, instance, _)) => self.run(name, &mut store, &instance, options.args),
                Err(e) => self.report(&format!("wasm: cannot start {name}: "), &format!("{e:?}")),
            }
            return Ok(());
        }
        let names = providers
            .iter()
            .map(|p| p.service.name)
            .collect::<Vec<_>>()
            .join(", ");

        log!(self.platform, "wasm: running {name} with kernel links to {names}");
        let mut kernel = None;
        match self.instantiate(name, component, &providers) {
            Ok((mut store, instance, ids)) => {
                self.run(name, &mut store, &instance, options.args);
                let pong = providers
                    .iter()
                    .zip(ids)
                    .find_map(|(p, id)| p.interfaces.iter().any(|i| i == bench::PONG).then_some(id));
                kernel = self.bench(name, &mut store, &instance, options, pong);
            }
            Err(e) => self.report(&format!("wasm: cannot link {name}: "), &format!("{e:?}")),
        }

        log!(
            self.platform,
            "wasm: composing {name} with {names} on the device (fused links)"
        );
        let plugs: Vec<Vec<u8>> = providers.iter().map(|p| p.service.wasm.to_vec()).collect();
        let mut fused = None;
        let result = self.compiler.call_compose(&mut self.compiler_store, wasm, &plugs);
        if let Some(composed) = self.compiler_result(&format!("compose {name}"), result)? {
            let composed_name = format!("{name}+{}", names.replace(", ", "+"));
            if let Some(composed) = self.compile(&composed_name, &composed)? {
                match self.instantiate(name, &composed, &[]) {
                    Ok((mut store, instance, _)) => {
                        self.run(name, &mut store, &instance, options.args);
                        fused = self.bench(name, &mut store, &instance, options, None);
                    }
                    Err(e) => self.report(
                        &format!("wasm: cannot start {composed_name}: "),
                        &format!("{e:?}"),
                    ),
                }
            }
        }

        if fused.is_some() || kernel.is_some() {
            bench::print(
                self.platform,
                name,
                &names,
                options.bench_iterations,
                fused,
                kernel,
            );
        }
        Ok(())
    }

    /// What the compiler gave back for `what` ("compile x"): the output, or
    /// `None` after reporting its error message or trap. After a trap the
    /// compiler instance cannot be used again, so it is replaced; only
    /// failing to start it again is an error.
    fn compiler_result(
        &mut self,
        what: &str,
        result: Result<Result<Vec<u8>, String>>,
    ) -> Result<Option<Vec<u8>>> {
        match result {
            Ok(Ok(output)) => Ok(Some(output)),
            Ok(Err(e)) => {
                self.report(&format!("wasm: cannot {what}: "), &e);
                Ok(None)
            }
            Err(trap) => {
                self.report(
                    &format!("wasm: the compiler trapped trying to {what}: "),
                    &format!("{trap:?}"),
                );
                (self.compiler, self.compiler_store) = start_compiler(self.engine, &self.compiler_component)?;
                Ok(None)
            }
        }
    }

    /// The services that provide what `component` imports, apart from the
    /// console. An error names an import nothing provides, or one that more
    /// than one service provides (which to use is for the composition graph
    /// to say, from milestone 5).
    fn providers<'s, 'a>(
        &self,
        component: &Component,
        services: &'s [Service<'a>],
    ) -> Result<Vec<Provider<'s, 'a>>, String> {
        let mut providers: Vec<Provider<'s, 'a>> = Vec::new();
        for (import, _) in component.component_type().imports(self.engine) {
            if import == CONSOLE {
                continue;
            }
            let mut candidates = services.iter().filter(|s| {
                s.component
                    .component_type()
                    .get_export(self.engine, import)
                    .is_some()
            });
            let Some(service) = candidates.next() else {
                return Err(format!("nothing provides {import}"));
            };
            if let Some(other) = candidates.next() {
                return Err(format!(
                    "both {} and {} provide {import}",
                    service.name, other.name
                ));
            }
            match providers.iter_mut().find(|p| core::ptr::eq(p.service, service)) {
                Some(provider) => provider.interfaces.push(import.to_owned()),
                None => providers.push(Provider {
                    service,
                    interfaces: alloc::vec![import.to_owned()],
                }),
            }
        }
        Ok(providers)
    }

    /// Instantiate `component` as `name` in a new store, with an instance of
    /// each of `providers`, each in a store of its own, linked to it through
    /// the kernel. Also returns the links' names for the providers, in order.
    fn instantiate(
        &self,
        name: &str,
        component: &Component,
        providers: &[Provider<'_, '_>],
    ) -> Result<(Store<Guest>, Instance, Vec<ProviderId>)> {
        let mut ids = Vec::new();
        let mut links = Links::new();
        let mut linker = self.console.clone();
        for provider in providers {
            let mut store = self.store(provider.service.name);
            let instance = self
                .console
                .instantiate(&mut store, &provider.service.component)?;
            let id = links.add(store, instance);
            ids.push(id);
            for interface in &provider.interfaces {
                links.link(&mut linker, component, interface, id, |guest: &mut Guest| {
                    &mut guest.links
                })?;
            }
        }
        let mut store = self.store(name);
        store.data_mut().links = links;
        let instance = linker.instantiate(&mut store, component)?;
        Ok((store, instance, ids))
    }

    /// A store for the guest `name`, with its memory limit.
    fn store(&self, name: &str) -> Store<Guest> {
        let guest = Guest {
            name: name.into(),
            limits: limits(APP_MEMORY),
            links: Links::new(),
            platform: self.platform,
        };
        let mut store = Store::new(self.engine, guest);
        store.limiter(|guest| &mut guest.limits);
        count_epochs(&mut store);
        store
    }

    /// Call the app's `run` export with `name` and `args` as its arguments,
    /// and report how it went.
    fn run(&self, name: &str, store: &mut Store<Guest>, instance: &Instance, args: &[&str]) {
        let argv: Vec<String> = core::iter::once(name)
            .chain(args.iter().copied())
            .map(ToString::to_string)
            .collect();
        let result =
            console::App::new(&mut *store, instance).and_then(|app| app.call_run(&mut *store, &argv));
        match result {
            Ok(Ok(())) => log!(self.platform, "wasm: {name} finished"),
            Ok(Err(message)) => self.report(&format!("wasm: {name} failed: "), &message),
            Err(e) => self.report(&format!("wasm: {name} trapped: "), &format!("{e:?}")),
        }
    }

    /// Time the app's calls, if it offers a benchmark. Errors are reported.
    fn bench(
        &self,
        name: &str,
        store: &mut Store<Guest>,
        instance: &Instance,
        options: &Options<'_>,
        provider: Option<ProviderId>,
    ) -> Option<bench::Results> {
        if !bench::offered(store, instance) {
            return None;
        }
        match bench::run(self.platform, store, instance, options.bench_iterations, provider) {
            Ok(results) => Some(results),
            Err(e) => {
                self.report(&format!("bench: {name} failed: "), &format!("{e:?}"));
                None
            }
        }
    }

    /// Log `text`, which may be untrusted and span lines, after `prefix`.
    fn report(&self, prefix: &str, text: &str) {
        self.platform.report(prefix, text);
    }
}

/// A guest's store data: its name, memory limit and kernel links.
struct Guest {
    name: String,
    limits: StoreLimits,
    links: Links<Guest>,
    platform: &'static dyn Platform,
}

impl console::squire::console::console::Host for Guest {
    fn print(&mut self, line: String) {
        self.platform.guest_line(&self.name, &line);
    }
}

/// Let a store's guests run indefinitely, counting each epoch they cross.
fn count_epochs<T: 'static>(store: &mut Store<T>) {
    store.set_epoch_deadline(1);
    store.epoch_deadline_callback(|_| {
        YIELDS.fetch_add(1, Ordering::Relaxed);
        Ok(UpdateDeadline::Continue(1))
    });
}

/// Limits for a store, so a guest cannot run the kernel heap dry: Wasmtime
/// allocates linear memories and tables on the heap, and an allocation
/// failure there panics the kernel. With `memory_may_move`, growing a
/// memory briefly needs its old and new size at once.
fn limits(memory_size: usize) -> StoreLimits {
    StoreLimitsBuilder::new()
        .memory_size(memory_size)
        .memories(4)
        .instances(32)
        .tables(32)
        .table_elements(1 << 16)
        .build()
}

#[cfg(test)]
mod tests {
    use super::{File, in_dir};
    use alloc::vec::Vec;

    #[test]
    fn finds_wasm_files_in_a_directory() {
        let files = [
            File {
                name: "compiler.cwasm",
                data: b"c",
            },
            File {
                name: "apps/hello.wasm",
                data: b"h",
            },
            File {
                name: "apps/notes.txt",
                data: b"n",
            },
            File {
                name: "services/pong.wasm",
                data: b"p",
            },
            File {
                name: "apps/x/y.wasm",
                data: b"y",
            },
        ];
        let apps: Vec<_> = in_dir(&files, "apps/").collect();
        assert_eq!(apps, [("hello", &b"h"[..]), ("x/y", &b"y"[..])]);
        let services: Vec<_> = in_dir(&files, "services/").collect();
        assert_eq!(services, [("pong", &b"p"[..])]);
    }
}
