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
//! What it compiles is kept in a [`cache`](crate::cache) for the rest of
//! the boot, and a swap updates the cache too.

use crate::cache::{self, Cache};
use crate::{
    BACKGROUND_COMPILER_MEMORY, COMPILER_MEMORY, COMPILER_MEMORY_KEPT, OPTIMIZE_MAX_BYTES, Platform, limits,
    log, preempt_on_tick, preemptions,
};
use alloc::collections::VecDeque;
use alloc::format;
use alloc::string::{String, ToString};
use alloc::sync::Arc;
use alloc::vec::Vec;
use squire_engine::Tier;
use squire_sched::Handle;
use wasmtime::component::{Component, Linker};
use wasmtime::{Engine, ResourceLimiter, Result, Store, StoreLimits};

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
}

impl Compiled {
    fn new(component: Component, tier: Tier) -> Self {
        Compiled(Arc::new(spin::Mutex::new(Current {
            component,
            tier,
            queued: false,
        })))
    }

    /// The best code there is for it so far, and its tier.
    pub fn current(&self) -> (Component, Tier) {
        let current = self.0.lock();
        (current.component.clone(), current.tier)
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
    engines: Engines,
    /// The engine the compiler component runs in.
    compiler_engine: Engine,
    compiler: Component,
    platform: &'static dyn Platform,
    scheduler: Handle,
    cache: spin::Mutex<Cache<Compiled>>,
    background: spin::Mutex<Background>,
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

/// The compiler component, in a store of its own: the foreground compiler,
/// which compiles what someone is waiting for.
pub(crate) struct Compiler {
    code: Code,
    shared: Arc<Shared>,
    instance: Instance,
    store: Store<CompilerLimits>,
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
    ) -> Result<Self> {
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
            engines,
            compiler_engine: compiler_engine.clone(),
            compiler,
            platform,
            scheduler,
            cache: spin::Mutex::new(Cache::new(&fingerprint)),
            background: spin::Mutex::default(),
        });
        Ok(Compiler {
            code,
            shared,
            instance,
            store,
        })
    }

    /// Compile `wasm` (a component called `name`) on the device, unless it
    /// was compiled before this boot (see [`cache`]). An error is a message
    /// for whoever asked: the compiler's own error message, or its trap
    /// (say, running out of memory on a big input).
    pub(crate) async fn compile(&mut self, name: &str, wasm: &Arc<[u8]>) -> Result<Result<Compiled, String>> {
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
        Ok(Ok(compiled))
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
        if !trapped {
            self.free_memory(&format!("compiling {name}")).await?;
        }
        Ok(match self.result(&format!("compile {name}"), result).await? {
            Ok(code) => Attempt::Compiled(code),
            Err(e) if trapped => Attempt::Trapped(e),
            Err(e) => Attempt::Refused(e),
        })
    }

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
            self.shared.scheduler.spawn(optimize(shared));
        }
    }

    /// A compiler's memory only grows, so after a big job (a JavaScript
    /// engine needs about 1 GiB) a fresh compiler takes the place of one
    /// that holds more than [`COMPILER_MEMORY_KEPT`], and the memory goes
    /// back to the heap. `what` is the job, for the log ("compiling x").
    async fn free_memory(&mut self, what: &str) -> Result<()> {
        let memory = self.store.data().memory;
        if memory > COMPILER_MEMORY_KEPT {
            log!(
                self.shared.platform,
                "wasm: {what} took {} MiB of compiler memory; starting a fresh compiler to free it",
                memory >> 20,
            );
            (self.store, self.instance) = instantiate(
                &self.shared.compiler_engine,
                &self.shared.compiler,
                COMPILER_MEMORY,
            )
            .await?;
        }
        Ok(())
    }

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
        if result.is_ok() {
            self.free_memory(&format!("composing {name}")).await?;
        }
        self.result(&format!("compose {name}"), result).await
    }

    /// Lookups in the compile cache that found an entry, and lookups that
    /// did not.
    pub(crate) fn cache_stats(&self) -> (u64, u64) {
        self.shared.cache.lock().stats()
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

/// How a compile went: the code, the compiler's error message, or its trap
/// (as a message; the compiler instance was replaced).
enum Attempt {
    Compiled(Vec<u8>),
    Refused(String),
    Trapped(String),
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
) -> Result<(Store<CompilerLimits>, Instance)> {
    let mut store = Store::new(
        compiler_engine,
        CompilerLimits {
            limits: limits(memory),
            memory: 0,
        },
    );
    store.limiter(|limits| limits);
    preempt_on_tick(&mut store);
    let instance = Instance::instantiate_async(&mut store, compiler, &Linker::new(compiler_engine)).await?;
    Ok((store, instance))
}

/// A compiler instance's limits, and how much memory it has: a memory
/// only grows, so this is the most it needed so far.
pub(crate) struct CompilerLimits {
    limits: StoreLimits,
    memory: usize,
}

impl ResourceLimiter for CompilerLimits {
    fn memory_growing(&mut self, current: usize, desired: usize, maximum: Option<usize>) -> Result<bool> {
        let allowed = self.limits.memory_growing(current, desired, maximum)?;
        if allowed {
            self.memory = self.memory.max(desired);
        }
        Ok(allowed)
    }

    fn table_growing(&mut self, current: usize, desired: usize, maximum: Option<usize>) -> Result<bool> {
        self.limits.table_growing(current, desired, maximum)
    }

    fn instances(&self) -> usize {
        self.limits.instances()
    }

    fn tables(&self) -> usize {
        self.limits.tables()
    }

    fn memories(&self) -> usize {
        self.limits.memories()
    }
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
