//! The compiler component, and the tiers of code it compiles to.
//!
//! Every component is compiled on the device, by the compiler component
//! (`components/compiler`), to code of one of three tiers
//! (`squire_engine::Tier`). How the runtime uses them is its [`Code`]:
//!
//! - [`Code::Tiered`], the default where the compiler has a backend for the
//!   platform: a component is compiled with Winch first, which is several
//!   times faster than Cranelift, so that it starts soon. Once an instance
//!   of it starts, and the compiler has had nothing else to do for
//!   [`OPTIMIZE_WHEN_IDLE_NS`], it is compiled again with Cranelift in the
//!   background, by a second compiler instance, and the faster code takes
//!   the place of the baseline code (as Android's runtime does with the
//!   code its JIT compiler profiles). Wasmtime cannot swap the code of an
//!   instance that is running, so instances keep the code they started
//!   with; everything started after the swap (a new instance, an instance
//!   restarting after a trap) gets the optimized code.
//!   What Winch cannot compile (the GC proposal, for one) is compiled with
//!   Cranelift from the start.
//! - [`Code::Optimized`]: Cranelift only.
//! - [`Code::Pulley`]: Pulley bytecode, interpreted, as before native code.
//!
//! Components that the boot image carries precompiled
//! ([`precompiled`](crate::precompiled)) are not compiled at all. What it
//! compiles is kept in a [`cache`](crate::cache) for the rest of the boot,
//! and a swap updates the cache too. Once init names a store
//! (`keep-compiled`), compiled code is also kept on disk, sealed, and
//! looked up there before compiling: so a reboot skips compiling what was
//! compiled before (the storage milestone), and gets the optimized code
//! straight away if the background compiler got to it.

use crate::cache::{self, Cache};
use crate::precompiled::Precompiled;
use crate::shared::{self, Modules};
use crate::{
    BACKGROUND_COMPILER_MEMORY, BackgroundTask, COMPILER_MEMORY, Guest, OPTIMIZE_MAX_BYTES, Platform, limits,
    log, preempt_on_tick, preemptions,
};
use alloc::collections::VecDeque;
use alloc::format;
use alloc::string::{String, ToString};
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU64, Ordering};
use squire_engine::Tier;
use squire_link::Callee;
use squire_sched::Handle;
use wasmtime::component::{Component, Linker};
use wasmtime::{Engine, Module, Result, Store, StoreLimits};

/// The interface a store exports for the compile cache on disk.
const COMPILE_CACHE: &str = "squire:storage/compile-cache@0.1.0";

/// Bindings for the compiler component (`wit/compiler.wit`).
mod bindings {
    wasmtime::component::bindgen!({
        path: "../../wit/compiler.wit",
        exports: { default: async },
    });
}

use bindings::Compiler as Instance;

/// How long the compiler has to have had nothing to compile before the
/// background compiler starts optimizing, so that it never slows down
/// compiles that something is waiting for (booting, starting an app).
pub const OPTIMIZE_WHEN_IDLE_NS: u64 = 500_000_000;

/// What the runtime has components compiled to. See the module docs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Code {
    /// Pulley bytecode.
    Pulley,
    /// Native code from Cranelift.
    Optimized,
    /// Native code from Winch, then from Cranelift in the background.
    Tiered,
}

impl Code {
    /// The tier a component is compiled to first.
    fn first_tier(self) -> Tier {
        match self {
            Code::Pulley => Tier::Pulley,
            Code::Optimized => Tier::Optimized,
            Code::Tiered => Tier::Baseline,
        }
    }

    /// The setting's name, as `code=` on the kernel command line takes it.
    pub fn parse(name: &str) -> Option<Code> {
        match name {
            "pulley" => Some(Code::Pulley),
            "optimized" => Some(Code::Optimized),
            "tiered" => Some(Code::Tiered),
            _ => None,
        }
    }
}

/// The engines that compiled components run in, one per tier, and the
/// target the native ones are for.
#[derive(Clone)]
pub struct Engines {
    /// For `squire_engine::Tier::Pulley`.
    pub pulley: Engine,
    /// For `squire_engine::Tier::Baseline`, for `target`.
    pub baseline: Engine,
    /// For `squire_engine::Tier::Optimized`, for `target`.
    pub optimized: Engine,
    /// The target triple of native code, such as `aarch64-unknown-none`.
    pub target: String,
}

impl Engines {
    fn get(&self, tier: Tier) -> &Engine {
        match tier {
            Tier::Pulley => &self.pulley,
            Tier::Baseline => &self.baseline,
            Tier::Optimized => &self.optimized,
        }
    }
}

/// A compiled component, ready to instantiate. Its code can be swapped for
/// faster code of the same component later (see the module docs): clones
/// share it, and every instantiation asks for the [`Compiled::current`]
/// code.
#[derive(Clone)]
pub struct Compiled(Arc<spin::Mutex<Current>>);

struct Current {
    component: Component,
    tier: Tier,
    /// Whether it is waiting for the background compiler, or got its turn.
    queued: bool,
    /// The shared modules it imports (`crate::shared`), by import name,
    /// compiled to `tier`.
    modules: Arc<[(String, Module)]>,
}

impl Compiled {
    pub(crate) fn new(component: Component, tier: Tier) -> Self {
        Compiled(Arc::new(spin::Mutex::new(Current {
            component,
            tier,
            queued: false,
            modules: Arc::from([]),
        })))
    }

    /// Compiled code of a component that imports `modules` (shared
    /// modules, by import name, compiled to `tier` too). It keeps its
    /// code: the background compiler would have to optimize the modules
    /// with it.
    fn sharing(component: Component, tier: Tier, modules: Arc<[(String, Module)]>) -> Self {
        Compiled(Arc::new(spin::Mutex::new(Current {
            component,
            tier,
            queued: true,
            modules,
        })))
    }

    /// The best code there is for it so far, and its tier.
    pub fn current(&self) -> (Component, Tier) {
        let current = self.0.lock();
        (current.component.clone(), current.tier)
    }

    /// The shared modules it imports, by import name, which instantiating
    /// it needs (`crate::shared`).
    pub(crate) fn modules(&self) -> Arc<[(String, Module)]> {
        self.0.lock().modules.clone()
    }

    /// Take `component`, of `tier`, from now on.
    fn swap(&self, component: Component, tier: Tier) {
        let mut current = self.0.lock();
        current.component = component;
        current.tier = tier;
    }

    /// Mark it queued for the background compiler, unless it was or does
    /// not need to be. Whether it should be queued now.
    fn queue(&self) -> bool {
        let mut current = self.0.lock();
        let queue = current.tier == Tier::Baseline && !current.queued;
        current.queued = true;
        queue
    }
}

/// What the foreground compiler and the background one share.
struct Shared {
    /// What components are compiled to.
    code: Code,
    engines: Engines,
    /// The engine the compiler component runs in.
    compiler_engine: Engine,
    compiler: Component,
    platform: &'static dyn Platform,
    scheduler: Handle,
    cache: spin::Mutex<Cache<Compiled>>,
    background: spin::Mutex<Background>,
    /// The key that signs what is kept on disk, from the boot image.
    signing_key: Option<[u8; 32]>,
    /// The store that keeps compiled code on disk, once init names it.
    disk: spin::Mutex<Option<Disk>>,
    /// Components found on disk.
    on_disk: AtomicU64,
    /// The components precompiled in the boot image.
    precompiled: Precompiled,
    /// The shared modules in the boot image, and their code.
    modules: Modules,
    /// Components found among them.
    in_image: AtomicU64,
    /// Code waiting to go to disk.
    saving: spin::Mutex<Saving>,
}

/// Code waiting to go to disk, one entry at a time, so that the store's
/// other callers wait for one entry at most, never for a queue of them.
#[derive(Default)]
struct Saving {
    /// Each entry's key, tier byte and code, oldest first.
    queue: VecDeque<(cache::Key, u8, Vec<u8>)>,
    /// Whether a task is saving them.
    busy: bool,
}

/// The most bytes of an entry one call to the store's `put-part` carries
/// (`wit/storage.wit`).
const PUT_PART: usize = 256 * 1024;

/// A store that keeps compiled code on disk: an instance exporting
/// [`COMPILE_CACHE`].
#[derive(Clone)]
struct Disk {
    callee: Arc<Callee<Guest>>,
    name: String,
}

/// What was compiled and found this boot, for the log.
pub(crate) struct Stats {
    /// Components the compiler compiled.
    pub compiled: u64,
    /// Found in the compile cache in memory.
    pub in_memory: u64,
    /// Found on disk.
    pub on_disk: u64,
    /// Found precompiled in the boot image.
    pub in_image: u64,
}

/// The background compiler's work.
#[derive(Default)]
struct Background {
    /// Components to optimize, in the order they started.
    queue: VecDeque<Job>,
    /// Whether a task is working through the queue.
    working: bool,
    /// Whether the foreground compiler is compiling something.
    foreground: bool,
    /// When the foreground compiler last finished something.
    foreground_done_ns: u64,
}

struct Job {
    name: String,
    wasm: Arc<[u8]>,
    key: cache::Key,
    compiled: Compiled,
}

/// What the compiler takes from the boot image, besides its own code.
pub(crate) struct FromImage {
    /// The key that signs compiled code kept on disk ([`crate::CACHE_KEY`]).
    pub signing_key: Option<[u8; 32]>,
    /// The components precompiled in it.
    pub precompiled: Precompiled,
    /// Its shared modules, with the code it has of them.
    pub modules: Modules,
}

/// The compiler component, in a store of its own: the foreground compiler,
/// which compiles what someone is waiting for.
pub(crate) struct Compiler {
    code: Code,
    shared: Arc<Shared>,
    instance: Instance,
    store: Store<StoreLimits>,
    /// Shared modules that did not compile, by import name and tier, with
    /// how: each is tried once, not again for every component importing it
    /// (a JavaScript engine takes minutes to fail).
    failed_modules: Vec<(String, Tier, Attempt)>,
}

impl Compiler {
    /// Instantiate the compiler component, in `compiler_engine`, to compile
    /// to code of `code` for `engines`.
    pub(crate) async fn start(
        engines: Engines,
        code: Code,
        compiler_engine: &Engine,
        compiler: Component,
        platform: &'static dyn Platform,
        scheduler: Handle,
        image: FromImage,
    ) -> Result<Self> {
        let FromImage {
            signing_key,
            precompiled,
            modules,
        } = image;
        let (store, instance) = instantiate(compiler_engine, &compiler, COMPILER_MEMORY).await?;
        let fingerprint = match code {
            Code::Tiered => format!(
                "{} then {}",
                Tier::Baseline.fingerprint(Some(&engines.target)),
                Tier::Optimized.fingerprint(Some(&engines.target))
            ),
            _ => code.first_tier().fingerprint(Some(&engines.target)).to_string(),
        };
        let shared = Arc::new(Shared {
            code,
            engines,
            compiler_engine: compiler_engine.clone(),
            compiler,
            platform,
            scheduler,
            cache: spin::Mutex::new(Cache::new(&fingerprint)),
            background: spin::Mutex::default(),
            signing_key,
            disk: spin::Mutex::new(None),
            on_disk: AtomicU64::new(0),
            precompiled,
            modules,
            in_image: AtomicU64::new(0),
            saving: spin::Mutex::default(),
        });
        Ok(Compiler {
            code,
            shared,
            instance,
            store,
            failed_modules: Vec::new(),
        })
    }

    /// Compile `wasm` (a component called `name`) on the device, unless it
    /// was compiled before this boot (see [`cache`]). An error is a message
    /// for whoever asked: the compiler's own error message, or its trap
    /// (say, running out of memory on a big input).
    pub(crate) async fn compile(&mut self, name: &str, wasm: &Arc<[u8]>) -> Result<Result<Compiled, String>> {
        let imports = shared::imports(wasm);
        if !imports.is_empty() {
            return self.compile_sharing(name, wasm, &imports).await;
        }
        let platform = self.shared.platform;
        let start = platform.now_ns();
        let key = {
            let mut cache = self.shared.cache.lock();
            let key = cache.key(wasm);
            if let Some(compiled) = cache.get(&key) {
                log!(
                    platform,
                    "wasm: {name} ({} bytes) is in the compile cache ({}), found in {} us",
                    wasm.len(),
                    key.short(),
                    (platform.now_ns() - start) / 1_000,
                );
                return Ok(Ok(compiled));
            }
            key
        };
        // Precompiled code is in memory for good: the cache need not keep
        // it, nor the disk.
        if let Some(compiled) = self.shared.precompiled.get(wasm) {
            self.shared.in_image.fetch_add(1, Ordering::Relaxed);
            log!(
                platform,
                "wasm: {name} ({} bytes) is precompiled in the boot image ({} code), found in {} us",
                wasm.len(),
                compiled.current().1.name(),
                (platform.now_ns() - start) / 1_000,
            );
            return Ok(Ok(compiled));
        }
        if let Some((compiled, bytes)) = self.shared.load(name, &key).await {
            self.shared.cache.lock().insert(key, compiled.clone(), bytes);
            log!(
                platform,
                "wasm: {name} ({} bytes) was on disk ({} code, {}), loaded in {} ms",
                wasm.len(),
                compiled.current().1.name(),
                key.short(),
                (platform.now_ns() - start) / 1_000_000,
            );
            return Ok(Ok(compiled));
        }
        let mut tier = self.code.first_tier();
        let preempted_before = preemptions();
        let code = match self.compile_to(name, wasm, tier).await? {
            Attempt::Compiled(code) => code,
            // Winch compiles less of WebAssembly than Cranelift: not the GC
            // proposal, typed function references or exceptions, among
            // others (Wasmtime's docs/stability-tiers.md). What it cannot
            // compile gets Cranelift's code from the start. Winch says so
            // when it validates the component, before compiling anything,
            // so trying it first costs little. (An invalid component is
            // validated twice, and fails both times: Cranelift's error is
            // the one reported.) A trap is not Winch refusing: running out
            // of memory, say, which Cranelift would only do sooner.
            Attempt::Refused(winch) if tier == Tier::Baseline => {
                tier = Tier::Optimized;
                match self.compile_to(name, wasm, tier).await? {
                    Attempt::Compiled(code) => {
                        log!(
                            platform,
                            "wasm: Winch cannot compile {name} ({}), so Cranelift does",
                            root_cause(&winch),
                        );
                        code
                    }
                    Attempt::Refused(e) | Attempt::Trapped(e) => return Ok(Err(e)),
                }
            }
            Attempt::Refused(e) | Attempt::Trapped(e) => return Ok(Err(e)),
        };
        log!(
            platform,
            "wasm: compiled {name} ({} bytes) to {} code on the device in {} ms ({} preemptions)",
            wasm.len(),
            tier.name(),
            (platform.now_ns() - start) / 1_000_000,
            preemptions() - preempted_before,
        );
        // SAFETY: deserializing trusts the bytes to be Wasmtime output for
        // this engine. They come from the compiler component, which uses
        // the same Wasmtime and the configuration of this tier. Native code
        // and Pulley bytecode are trusted alike, so the compiler is part of
        // the trusted computing base (see the planning doc).
        let component = unsafe { Component::deserialize(self.shared.engines.get(tier), &code)? };
        let compiled = Compiled::new(component, tier);
        self.shared.cache.lock().insert(key, compiled.clone(), code.len());
        if code.len() > cache::MAX_BYTES {
            // Sealing and writing it would hold the disk (and the shell's
            // storage calls behind it) for minutes.
            if self.shared.disk.lock().is_some() {
                log!(
                    platform,
                    "wasm: {name} is too big to keep on disk ({} MiB of code)",
                    code.len() >> 20,
                );
            }
        } else {
            self.shared.save(key, tier, code);
        }
        Ok(Ok(compiled))
    }

    /// Compile `wasm` (a component called `name`), which imports the
    /// shared modules `imports` (`crate::shared`): to the tier the modules'
    /// code is, which is optimized if the boot image has all of them
    /// precompiled, else the tier components start with. A module with no
    /// code of that tier yet is compiled first, once for every component
    /// that imports it. The component is looked up as any other (the
    /// compile cache, the disk), but its code is never optimized in the
    /// background.
    async fn compile_sharing(
        &mut self,
        name: &str,
        wasm: &Arc<[u8]>,
        imports: &[String],
    ) -> Result<Result<Compiled, String>> {
        let platform = self.shared.platform;
        if let Some(missing) = imports.iter().find(|i| !self.shared.modules.has(i)) {
            return Ok(Err(format!(
                "it imports the shared module {missing}, which the boot image does not have"
            )));
        }
        let tier = match imports.iter().all(|i| self.shared.modules.optimized(i)) {
            true => Tier::Optimized,
            false => self.code.first_tier(),
        };
        // What Winch refuses, Cranelift compiles, modules and component
        // alike (they share one engine), as in `compile`.
        Ok(match self.compile_sharing_at(name, wasm, imports, tier).await? {
            Ok(compiled) => Ok(compiled),
            Err(Attempt::Refused(winch)) if tier == Tier::Baseline => {
                let result = self
                    .compile_sharing_at(name, wasm, imports, Tier::Optimized)
                    .await?;
                if result.is_ok() {
                    log!(
                        platform,
                        "wasm: Winch cannot compile {name} ({}), so Cranelift does",
                        root_cause(&winch),
                    );
                }
                result.map_err(Attempt::message)
            }
            Err(e) => Err(e.message()),
        })
    }

    /// [`Compiler::compile_sharing`] to code of `tier`. An error says
    /// whether the compiler refused or trapped.
    async fn compile_sharing_at(
        &mut self,
        name: &str,
        wasm: &Arc<[u8]>,
        imports: &[String],
        tier: Tier,
    ) -> Result<Result<Compiled, Attempt>> {
        let platform = self.shared.platform;
        let start = platform.now_ns();
        let mut modules = Vec::new();
        for import in imports {
            let module = match self.shared.modules.code(import, tier) {
                Some(module) => module,
                None => match self.compile_module(import, tier).await? {
                    Ok(module) => module,
                    Err(e) => return Ok(Err(e)),
                },
            };
            modules.push((import.clone(), module));
        }
        let modules: Arc<[(String, Module)]> = modules.into();
        let key = self.shared.cache.lock().key(wasm);
        let found = self.shared.cache.lock().get(&key);
        if let Some(compiled) = found
            && compiled.current().1 == tier
        {
            log!(
                platform,
                "wasm: {name} ({} bytes) is in the compile cache ({}), found in {} us",
                wasm.len(),
                key.short(),
                (platform.now_ns() - start) / 1_000,
            );
            return Ok(Ok(compiled));
        }
        if let Some((compiled, bytes)) = self.shared.load(name, &key).await
            && compiled.current().1 == tier
        {
            let compiled = Compiled::sharing(compiled.current().0, tier, modules);
            self.shared.cache.lock().insert(key, compiled.clone(), bytes);
            log!(
                platform,
                "wasm: {name} ({} bytes) was on disk ({} code, {}, sharing {} modules), loaded in {} ms",
                wasm.len(),
                tier.name(),
                key.short(),
                imports.len(),
                (platform.now_ns() - start) / 1_000_000,
            );
            return Ok(Ok(compiled));
        }
        let preempted_before = preemptions();
        let code = match self.compile_to(name, wasm, tier).await? {
            Attempt::Compiled(code) => code,
            failed => return Ok(Err(failed)),
        };
        log!(
            platform,
            "wasm: compiled {name} ({} bytes) to {} code on the device in {} ms ({} preemptions), sharing {} modules",
            wasm.len(),
            tier.name(),
            (platform.now_ns() - start) / 1_000_000,
            preemptions() - preempted_before,
            imports.len(),
        );
        // SAFETY: as in `compile`.
        let component = unsafe { Component::deserialize(self.shared.engines.get(tier), &code)? };
        let compiled = Compiled::sharing(component, tier, modules);
        self.shared.cache.lock().insert(key, compiled.clone(), code.len());
        if code.len() <= cache::MAX_BYTES {
            self.shared.save(key, tier, code);
        }
        Ok(Ok(compiled))
    }

    /// Compile the shared module components import as `name` to code of
    /// `tier`, and keep it for every component that imports it. It is not
    /// kept on disk: a shared module is the size of a JavaScript engine,
    /// and the boot image has it precompiled where it matters.
    async fn compile_module(&mut self, name: &str, tier: Tier) -> Result<Result<Module, Attempt>> {
        if let Some((.., failed)) = self
            .failed_modules
            .iter()
            .find(|(n, t, _)| n == name && *t == tier)
        {
            return Ok(Err(failed.clone()));
        }
        let platform = self.shared.platform;
        let start = platform.now_ns();
        let wasm = self.shared.modules.wasm(name).expect("the caller checked");
        let short = name.strip_prefix(shared::IMPORT_PREFIX).unwrap_or(name);
        let short = &short[..short.len().min(12)];
        let what = format!("the shared module {short}");
        self.shared.background.lock().foreground = true;
        let result = self
            .instance
            .call_compile_module(&mut self.store, &wasm, tier.into(), &self.shared.engines.target)
            .await;
        self.foreground_done();
        let trapped = result.is_err();
        let code = match self.result(&format!("compile {what}"), result).await? {
            Ok(code) => code,
            Err(e) => {
                let e = format!("compiling {what}: {e}");
                let failed = match trapped {
                    true => Attempt::Trapped(e),
                    false => Attempt::Refused(e),
                };
                self.failed_modules.push((name.into(), tier, failed.clone()));
                return Ok(Err(failed));
            }
        };
        log!(
            platform,
            "wasm: compiled {what} ({} bytes) to {} code on the device in {} ms",
            wasm.len(),
            tier.name(),
            (platform.now_ns() - start) / 1_000_000,
        );
        // SAFETY: as in `compile`: the compiler component's output for
        // this tier's engine.
        let module = unsafe { Module::deserialize(self.shared.engines.get(tier), &code)? };
        self.shared.modules.add(&wasm, tier, module.clone());
        Ok(Ok(module))
    }

    /// Have the foreground compiler compile `wasm` (a component called
    /// `name`) to code of `tier`.
    async fn compile_to(&mut self, name: &str, wasm: &[u8], tier: Tier) -> Result<Attempt> {
        self.shared.background.lock().foreground = true;
        let result = self
            .instance
            .call_compile_component(&mut self.store, wasm, tier.into(), &self.shared.engines.target)
            .await;
        self.foreground_done();
        let trapped = result.is_err();
        Ok(match self.result(&format!("compile {name}"), result).await? {
            Ok(code) => Attempt::Compiled(code),
            Err(e) if trapped => Attempt::Trapped(e),
            Err(e) => Attempt::Refused(e),
        })
    }

    /// A handle on what the foreground compiler shares with the
    /// background one, which needs no turn at the foreground compiler.
    pub(crate) fn optimizer(&self) -> Optimizer {
        Optimizer {
            shared: self.shared.clone(),
            code: self.code,
        }
    }
}

/// The background compiler and the compile cache, which anyone can tell
/// about started instances without waiting for the foreground compiler.
#[derive(Clone)]
pub(crate) struct Optimizer {
    shared: Arc<Shared>,
    code: Code,
}

impl Optimizer {
    /// An instance of `compiled` (called `name`, compiled from `wasm`) is
    /// starting: it is worth optimizing, if it is baseline code. Queue it
    /// for the background compiler, which starts working once the
    /// foreground compiler is idle.
    pub(crate) fn started(&self, name: &str, wasm: &Arc<[u8]>, compiled: &Compiled) {
        if self.code != Code::Tiered || !compiled.queue() {
            return;
        }
        if wasm.len() > OPTIMIZE_MAX_BYTES {
            log!(
                self.shared.platform,
                "wasm: {name} ({} bytes) is too big to optimize in the background, so it keeps its baseline code",
                wasm.len(),
            );
            return;
        }
        let key = self.shared.cache.lock().key(wasm);
        let mut background = self.shared.background.lock();
        background.queue.push_back(Job {
            name: name.to_string(),
            wasm: wasm.clone(),
            key,
            compiled: compiled.clone(),
        });
        if !background.working {
            background.working = true;
            let shared = self.shared.clone();
            let task = BackgroundTask::start();
            self.shared.scheduler.spawn(async move {
                optimize(shared).await;
                drop(task);
            });
        }
    }

    /// What was compiled and found so far.
    pub(crate) fn stats(&self) -> Stats {
        let (hits, misses) = self.shared.cache.lock().stats();
        let on_disk = self.shared.on_disk.load(Ordering::Relaxed);
        let in_image = self.shared.in_image.load(Ordering::Relaxed);
        Stats {
            compiled: misses.saturating_sub(on_disk + in_image),
            in_memory: hits,
            on_disk,
            in_image,
        }
    }

    /// Keep compiled code on disk in `callee` (called `name`) from now on.
    pub(crate) fn keep_on(&self, callee: Arc<Callee<Guest>>, name: &str) -> Result<(), String> {
        if self.shared.signing_key.is_none() {
            return Err("the boot image has no key to sign compiled code with".into());
        }
        if !["get", "put-part", "put-done"]
            .iter()
            .all(|f| callee.exports(COMPILE_CACHE, f))
        {
            return Err(format!("{name} does not export {COMPILE_CACHE}"));
        }
        *self.shared.disk.lock() = Some(Disk {
            callee,
            name: name.into(),
        });
        log!(
            self.shared.platform,
            "wasm: keeping compiled components on disk, through {name}"
        );
        Ok(())
    }
}

impl Compiler {
    /// The foreground compiler is done for now: the background compiler
    /// may start once it has been idle for [`OPTIMIZE_WHEN_IDLE_NS`].
    fn foreground_done(&self) {
        let mut background = self.shared.background.lock();
        background.foreground = false;
        background.foreground_done_ns = self.shared.platform.now_ns();
    }

    /// Compose `socket` with `plugs` (see `wit/compiler.wit`).
    pub(crate) async fn compose(
        &mut self,
        name: &str,
        socket: &[u8],
        plugs: &[Vec<u8>],
    ) -> Result<Result<Vec<u8>, String>> {
        // Foreground work, like compiling: the background compiler waits.
        self.shared.background.lock().foreground = true;
        let result = self.instance.call_compose(&mut self.store, socket, plugs).await;
        self.foreground_done();
        self.result(&format!("compose {name}"), result).await
    }

    /// What the compiler gave back for `what` ("compile x"). After a trap
    /// the compiler instance cannot be used again, so it is replaced; only
    /// failing to start it again is an error.
    async fn result(
        &mut self,
        what: &str,
        result: Result<Result<Vec<u8>, String>>,
    ) -> Result<Result<Vec<u8>, String>> {
        match result {
            Ok(result) => Ok(result),
            Err(trap) => {
                self.shared.platform.report(
                    &format!("wasm: the compiler trapped trying to {what}: "),
                    &format!("{trap:?}"),
                );
                // The cache stays: what is in it was compiled before.
                (self.store, self.instance) = instantiate(
                    &self.shared.compiler_engine,
                    &self.shared.compiler,
                    COMPILER_MEMORY,
                )
                .await?;
                Ok(Err(format!("the compiler trapped: {}", trap.root_cause())))
            }
        }
    }
}

impl Shared {
    /// The compiled code for `key` (the component `name`), if the disk
    /// has it, sealed with this boot image's key, for a tier this boot
    /// uses, and its size.
    async fn load(&self, name: &str, key: &cache::Key) -> Option<(Compiled, usize)> {
        let disk = self.disk.lock().clone()?;
        let signing_key = self.signing_key.as_ref()?;
        let entry = match disk.get(&key.hex()).await {
            Ok(entry) => entry?,
            Err(e) => {
                self.platform.report(
                    &format!("wasm: cannot look for {name} on disk in {}: ", disk.name),
                    &e,
                );
                return None;
            }
        };
        let Some((tier, code)) = cache::unseal(signing_key, key, &entry) else {
            log!(
                self.platform,
                "wasm: {name} on disk is not signed with this boot image's key: compiling it again"
            );
            return None;
        };
        let tier = match (tier, self.code) {
            (0, Code::Pulley) => Tier::Pulley,
            (1, Code::Tiered) => Tier::Baseline,
            (2, Code::Tiered | Code::Optimized) => Tier::Optimized,
            _ => return None,
        };
        // SAFETY: deserializing trusts the bytes to be Wasmtime output for
        // this engine. The HMAC says that the kernel made this entry with
        // this boot image (whose key no component can read): from the
        // compiler component's output for this component, with the
        // engine fingerprint in the key. So it is the same code
        // `Compiler::compile` would have loaded.
        let component = match unsafe { Component::deserialize(self.engines.get(tier), code) } {
            Ok(component) => component,
            Err(e) => {
                self.platform.report(
                    &format!("wasm: cannot load {name} from disk: "),
                    &format!("{e:?}"),
                );
                return None;
            }
        };
        self.on_disk.fetch_add(1, Ordering::Relaxed);
        Some((Compiled::new(component, tier), code.len()))
    }

    /// Keep `code`, of `tier`, on disk for `key`, if init named a store:
    /// in a task of its own, so that no one waits for the disk. Code for a
    /// key that is still waiting replaces what was waiting.
    fn save(self: &Arc<Self>, key: cache::Key, tier: Tier, code: Vec<u8>) {
        if self.disk.lock().is_none() || self.signing_key.is_none() {
            return;
        }
        let number = match tier {
            Tier::Pulley => 0,
            Tier::Baseline => 1,
            Tier::Optimized => 2,
        };
        let mut saving = self.saving.lock();
        match saving.queue.iter_mut().find(|(k, ..)| *k == key) {
            Some(waiting) => *waiting = (key, number, code),
            None => saving.queue.push_back((key, number, code)),
        }
        if saving.busy {
            return;
        }
        saving.busy = true;
        drop(saving);
        let shared = self.clone();
        let task = BackgroundTask::start();
        self.scheduler.spawn(async move {
            let _task = task;
            loop {
                let (key, number, code) = {
                    let mut saving = shared.saving.lock();
                    match saving.queue.pop_front() {
                        Some(next) => next,
                        None => {
                            saving.busy = false;
                            return;
                        }
                    }
                };
                let (Some(disk), Some(signing_key)) = (shared.disk.lock().clone(), shared.signing_key) else {
                    continue;
                };
                let entry = cache::seal(&signing_key, &key, number, &code);
                drop(code);
                if let Err(e) = disk.put(&key.hex(), &entry).await {
                    shared.platform.report(
                        &format!("wasm: cannot keep {} on disk in {}: ", key.short(), disk.name),
                        &e,
                    );
                }
            }
        });
    }
}

impl Disk {
    /// Call the store's `get`.
    async fn get(&self, key: &str) -> Result<Option<Vec<u8>>, String> {
        let mut live = self.callee.lock().await;
        let Some((store, instance)) = live.running() else {
            return Err(format!("it is stopped: {}", live.stopped()));
        };
        let func = typed_func::<(&str,), (Result<Option<Vec<u8>>, String>,)>(store, &instance, "get")?;
        match func.call_async(&mut *store, (key,)).await {
            Ok((result,)) => result,
            Err(trap) => Err(live.trapped(trap).await),
        }
    }

    /// Keep `entry` for `key`: the store's `put-part` for each
    /// [`PUT_PART`] bytes, then `put-done`. Each is a call of its own, so
    /// the store's other callers take turns with a big entry.
    async fn put(&self, key: &str, entry: &[u8]) -> Result<(), String> {
        let mut offset = 0u64;
        for part in entry.chunks(PUT_PART) {
            self.call::<(&str, u64, &[u8])>("put-part", (key, offset, part))
                .await?;
            offset += part.len() as u64;
        }
        if entry.is_empty() {
            self.call::<(&str, u64, &[u8])>("put-part", (key, 0, entry))
                .await?;
        }
        self.call::<(&str, u64)>("put-done", (key, offset)).await
    }

    /// Call the store's function `name`, which returns `result<_, string>`,
    /// with `params`.
    async fn call<P>(&self, name: &str, params: P) -> Result<(), String>
    where
        P: wasmtime::component::ComponentNamedList + wasmtime::component::Lower + Send + Sync,
    {
        let mut live = self.callee.lock().await;
        let Some((store, instance)) = live.running() else {
            return Err(format!("it is stopped: {}", live.stopped()));
        };
        let func = typed_func::<P, (Result<(), String>,)>(store, &instance, name)?;
        match func.call_async(&mut *store, params).await {
            Ok((result,)) => result,
            Err(trap) => Err(live.trapped(trap).await),
        }
    }
}

/// The function `name` of the store's [`COMPILE_CACHE`] export.
fn typed_func<P, R>(
    store: &mut Store<Guest>,
    instance: &wasmtime::component::Instance,
    name: &str,
) -> Result<wasmtime::component::TypedFunc<P, R>, String>
where
    P: wasmtime::component::ComponentNamedList + wasmtime::component::Lower + Send + Sync,
    R: wasmtime::component::ComponentNamedList + wasmtime::component::Lift + Send + Sync,
{
    let interface = instance
        .get_export_index(&mut *store, None, COMPILE_CACHE)
        .ok_or_else(|| format!("it does not export {COMPILE_CACHE}"))?;
    let func = instance
        .get_export_index(&mut *store, Some(&interface), name)
        .ok_or_else(|| format!("it does not export {COMPILE_CACHE}'s {name}"))?;
    instance
        .get_typed_func(&mut *store, func)
        .map_err(|e| format!("its {name} has the wrong type: {e}"))
}

/// How a compile went: the code, the compiler's error message, or its trap
/// (as a message; the compiler instance was replaced).
#[derive(Clone)]
enum Attempt {
    Compiled(Vec<u8>),
    Refused(String),
    Trapped(String),
}

impl Attempt {
    /// What went wrong, for whoever asked.
    fn message(self) -> String {
        match self {
            Attempt::Compiled(code) => format!("compiled to {} bytes", code.len()),
            Attempt::Refused(e) | Attempt::Trapped(e) => e,
        }
    }
}

/// The root cause in an error message from the compiler component, which
/// formats errors with their causes (`{:?}`), the root cause last, as in
/// "failed to parse WebAssembly module\n\nCaused by:\n    struct indexed
/// types not supported without the gc feature (at offset 0x15)".
fn root_cause(message: &str) -> &str {
    let last = message
        .lines()
        .rev()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or_default();
    // With several causes, each line starts with its number ("1: ").
    match last.split_once(": ") {
        Some((number, cause)) if number.parse::<u32>().is_ok() => cause,
        _ => last,
    }
}

impl From<Tier> for bindings::Tier {
    fn from(tier: Tier) -> Self {
        match tier {
            Tier::Pulley => bindings::Tier::Pulley,
            Tier::Baseline => bindings::Tier::Baseline,
            Tier::Optimized => bindings::Tier::Optimized,
        }
    }
}

/// A fresh instance of the compiler component, which may use `memory` bytes.
async fn instantiate(
    compiler_engine: &Engine,
    compiler: &Component,
    memory: usize,
) -> Result<(Store<StoreLimits>, Instance)> {
    let mut store = Store::new(compiler_engine, limits(memory));
    store.limiter(|limits| limits);
    preempt_on_tick(&mut store);
    let instance = Instance::instantiate_async(&mut store, compiler, &Linker::new(compiler_engine)).await?;
    Ok((store, instance))
}

/// The background compiler: a task with an instance of the compiler
/// component of its own, which optimizes what is queued, one component at
/// a time, whenever the foreground compiler has been idle for
/// [`OPTIMIZE_WHEN_IDLE_NS`]. It ends when the queue is empty, and its
/// compiler instance (and that instance's memory) goes with it.
async fn optimize(shared: Arc<Shared>) {
    let platform = shared.platform;
    let mut compiler = None;
    loop {
        // Wait for the foreground compiler to be idle.
        loop {
            let wait = {
                let background = shared.background.lock();
                let idle_since = background
                    .foreground_done_ns
                    .saturating_add(OPTIMIZE_WHEN_IDLE_NS);
                match background.foreground {
                    true => Some(OPTIMIZE_WHEN_IDLE_NS),
                    false => idle_since
                        .checked_sub(shared.scheduler.now_ns())
                        .filter(|&ns| ns > 0),
                }
            };
            match wait {
                Some(ns) => shared.scheduler.sleep(ns).await,
                None => break,
            }
        }
        let job = {
            let mut background = shared.background.lock();
            match background.queue.pop_front() {
                Some(job) => job,
                None => {
                    background.working = false;
                    return;
                }
            }
        };
        let (store, instance) = match &mut compiler {
            Some(compiler) => compiler,
            None => match instantiate(
                &shared.compiler_engine,
                &shared.compiler,
                BACKGROUND_COMPILER_MEMORY,
            )
            .await
            {
                Ok(fresh) => compiler.insert(fresh),
                Err(e) => {
                    platform.report("wasm: cannot start the background compiler: ", &format!("{e:?}"));
                    let mut background = shared.background.lock();
                    background.queue.clear();
                    background.working = false;
                    return;
                }
            },
        };
        let start = platform.now_ns();
        let result = instance
            .call_compile_component(
                &mut *store,
                &job.wasm,
                Tier::Optimized.into(),
                &shared.engines.target,
            )
            .await;
        let name = &job.name;
        let code = match result {
            Ok(Ok(code)) => code,
            Ok(Err(e)) => {
                platform.report(&format!("wasm: cannot optimize {name}: "), &e);
                continue;
            }
            Err(trap) => {
                platform.report(
                    &format!("wasm: the background compiler trapped optimizing {name}: "),
                    &format!("{trap:?}"),
                );
                compiler = None;
                continue;
            }
        };
        // SAFETY: as in `Compiler::compile`, the bytes come from the
        // compiler component, for the optimized tier's configuration.
        let component = match unsafe { Component::deserialize(&shared.engines.optimized, &code) } {
            Ok(component) => component,
            Err(e) => {
                platform.report(
                    &format!("wasm: cannot load optimized {name}: "),
                    &format!("{e:?}"),
                );
                continue;
            }
        };
        job.compiled.swap(component, Tier::Optimized);
        shared.cache.lock().resize(&job.key, code.len());
        shared.save(job.key, Tier::Optimized, code);
        log!(
            platform,
            "wasm: optimized {name} in the background in {} ms: what starts from now on runs Cranelift's code",
            (platform.now_ns() - start) / 1_000_000,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::root_cause;

    #[test]
    fn root_causes_are_the_last_line() {
        let one = "failed to parse WebAssembly module\n\nCaused by:\n    no gc (at offset 0x15)\n";
        assert_eq!(root_cause(one), "no gc (at offset 0x15)");
        let two = "outer\n\nCaused by:\n    0: middle\n    1: inner: detail";
        assert_eq!(root_cause(two), "inner: detail");
        assert_eq!(root_cause("plain: message"), "plain: message");
        assert_eq!(root_cause(""), "");
    }
}
