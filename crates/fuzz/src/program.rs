//! The programs that take the inputs (`programs/`), compiled to run here.

use crate::cover::{COUNTS, Covered, covered};
use std::fs;
use std::path::{Path, PathBuf};
use wasmtime::{
    Caller, Config, Engine, Extern, Linker, Module, Store, StoreLimits, StoreLimitsBuilder, Trap,
};

/// A program to feed: a folder in `programs/`.
pub struct Target {
    pub name: &'static str,
    /// The component whose modules it uses, if those are in no library: a folder
    /// of `components/`.
    component: Option<&'static str>,
    /// The files of tests there that it uses too, without the `_test`.
    helpers: &'static [&'static str],
    /// The longest input that is of use.
    pub longest: usize,
    /// How many steps of WebAssembly it may take, and how many more for each byte.
    steps: u64,
    steps_per_byte: u64,
}

pub const TARGETS: [Target; 7] = [
    Target {
        name: "dns",
        component: None,
        helpers: &[],
        longest: 4096,
        steps: 2_000_000,
        steps_per_byte: 20_000,
    },
    Target {
        name: "http",
        component: None,
        helpers: &[],
        longest: 4096,
        steps: 2_000_000,
        steps_per_byte: 20_000,
    },
    Target {
        name: "time",
        component: Some("time"),
        helpers: &[],
        longest: 64,
        steps: 2_000_000,
        steps_per_byte: 20_000,
    },
    Target {
        name: "x509",
        component: None,
        helpers: &[],
        longest: 4096,
        steps: 30_000_000,
        steps_per_byte: 100_000,
    },
    Target {
        name: "tls",
        component: None,
        helpers: &[],
        longest: 4096,
        steps: 100_000_000,
        steps_per_byte: 100_000,
    },
    Target {
        name: "ssh",
        component: Some("ssh"),
        helpers: &["client"],
        longest: 4096,
        steps: 100_000_000,
        steps_per_byte: 100_000,
    },
    Target {
        name: "netstack",
        component: Some("netstack"),
        helpers: &[],
        longest: 2048,
        steps: 50_000_000,
        steps_per_byte: 200_000,
    },
];

/// The most memory that a program may have: that of a component on the device.
const MEMORY: usize = 64 << 20;

/// What is wrong with how a program took an input.
#[derive(Debug, Clone, PartialEq)]
pub enum Fault {
    /// It stopped: what it printed last, and why.
    Stopped(String),
    /// It took more steps than its input may cost.
    Slow,
}

impl std::fmt::Display for Fault {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Fault::Stopped(why) => write!(f, "it stopped: {why}"),
            Fault::Slow => write!(f, "it takes too many steps"),
        }
    }
}

struct Host {
    line: String,
    limits: StoreLimits,
}

/// What a run came to.
pub struct Run {
    /// How often each place of the code ran, up to 255.
    pub counts: Vec<u8>,
    pub steps: u64,
    pub fault: Option<Fault>,
}

pub struct Program {
    engine: Engine,
    module: Module,
    linker: Linker<Host>,
    places: usize,
    pub numbers: Vec<u64>,
    steps: u64,
    steps_per_byte: u64,
}

fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

/// A folder that goes away again.
struct Folder(PathBuf);

impl Drop for Folder {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Copy the Squire files in `from` that `name` gives a new name.
fn copy(from: &Path, to: &Path, name: impl Fn(&str) -> Option<String>) -> std::io::Result<()> {
    for file in fs::read_dir(from)? {
        let path = file?.path();
        if let Some(name) = path.file_name().and_then(|n| n.to_str()).and_then(&name) {
            fs::copy(&path, to.join(name))?;
        }
    }
    Ok(())
}

impl Target {
    pub fn find(name: &str) -> Option<&'static Target> {
        TARGETS.iter().find(|target| target.name == name)
    }

    /// The inputs that are kept: good ones to begin with, and those that found a
    /// fault once.
    pub fn corpus(&self) -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("corpus")
            .join(self.name)
    }

    /// The program's folder, put together: as deep in the repository as the one in
    /// `programs/`, as its manifest says where the libraries are from there.
    fn folder(&self) -> std::io::Result<Folder> {
        let programs = Path::new(env!("CARGO_MANIFEST_DIR")).join("programs");
        let to = root().join(format!("target/fuzz/{}/{}", std::process::id(), self.name));
        fs::create_dir_all(&to)?;
        let folder = Folder(to);
        let same = |name: &str| Some(name.to_string());
        copy(&programs.join(self.name), &folder.0, same)?;
        fs::copy(programs.join("feed.sq"), folder.0.join("feed.sq"))?;
        if let Some(component) = self.component {
            copy(&root().join("components").join(component), &folder.0, |name| {
                let module = name.strip_suffix(".sq")?;
                match module.strip_suffix("_test") {
                    Some(helper) => self.helpers.contains(&helper).then(|| format!("{helper}.sq")),
                    None => (module != "main").then(|| name.to_string()),
                }
            })?;
        }
        Ok(folder)
    }

    /// Compile its program.
    pub fn program(&self) -> Result<Program, String> {
        let folder = self.folder().map_err(|e| format!("{}: {e}", self.name))?;
        let source = lang::package::Source::load(&folder.0)?;
        let (_, _, desc, names) = lang::wit::world(source, &root().join("wit"))?;
        // With all its checks, those too that the prover would leave out: if it
        // is wrong about one, this finds that.
        let core = lang::compile::world_module(&desc, &names, lang::compile::Profile::Debug)
            .map_err(|e| desc.source.locate(e))?;
        let Covered {
            wasm,
            places,
            numbers,
        } = covered(&core)?;
        let shown = |e: wasmtime::Error| format!("{}: {e:?}", self.name);
        let engine = Engine::new(&config()).map_err(shown)?;
        let module = Module::new(&engine, &wasm).map_err(shown)?;
        let linker = linker(&engine, &module).map_err(shown)?;
        Ok(Program {
            engine,
            module,
            linker,
            places,
            numbers,
            steps: self.steps,
            steps_per_byte: self.steps_per_byte,
        })
    }
}

fn config() -> Config {
    let mut config = Config::new();
    config.wasm_gc(true);
    config.wasm_function_references(true);
    config.wasm_exceptions(true);
    config.wasm_multibyte_array_access(true);
    config.consume_fuel(true);
    config
}

/// What the program imports: the console. It needs nothing else, as `run` never
/// waits.
fn linker(engine: &Engine, module: &Module) -> wasmtime::Result<Linker<Host>> {
    let mut linker = Linker::new(engine);
    linker.func_wrap(
        "squire:console/console@0.1.0",
        "print",
        |mut caller: Caller<'_, Host>, at: u32, size: u32| {
            let line = read(&mut caller, at, size)?;
            caller.data_mut().line = String::from_utf8_lossy(&line).into_owned();
            Ok(())
        },
    )?;
    linker.define_unknown_imports_as_traps(module)?;
    Ok(linker)
}

fn read(caller: &mut Caller<'_, Host>, at: u32, size: u32) -> wasmtime::Result<Vec<u8>> {
    let memory = caller.get_export("memory").and_then(Extern::into_memory);
    let mut bytes = vec![0; size as usize];
    memory
        .expect("its memory")
        .read(&*caller, at as usize, &mut bytes)?;
    Ok(bytes)
}

impl Program {
    /// Give it `input`, in an instance of its own.
    pub fn run(&self, input: &[u8]) -> Run {
        let limits = StoreLimitsBuilder::new().memory_size(MEMORY).build();
        let host = Host {
            line: String::new(),
            limits,
        };
        let mut store = Store::new(&self.engine, host);
        store.limiter(|host| &mut host.limits);
        let fuel = self.steps + self.steps_per_byte * input.len() as u64;
        store.set_fuel(fuel).expect("steps are counted");
        let mut counts = vec![0; self.places];
        let result = self.call(&mut store, input, &mut counts);
        let steps = fuel - store.get_fuel().expect("steps are counted");
        let fault = result.err().map(|error| match error.downcast_ref::<Trap>() {
            Some(Trap::OutOfFuel) => Fault::Slow,
            _ => {
                let line = &store.data().line;
                let why = error.root_cause().to_string();
                Fault::Stopped(if line.is_empty() {
                    why
                } else {
                    format!("{line} ({why})")
                })
            }
        });
        Run { counts, steps, fault }
    }

    fn call(&self, store: &mut Store<Host>, input: &[u8], counts: &mut [u8]) -> wasmtime::Result<()> {
        let instance = self.linker.instantiate(&mut *store, &self.module)?;
        let made = instance.get_memory(&mut *store, COUNTS).expect("its counts");
        let memory = instance.get_memory(&mut *store, "memory").expect("its memory");
        let allocate = instance.get_typed_func::<(u32, u32, u32, u32), u32>(&mut *store, "cabi_realloc")?;
        // Its one argument, in hexadecimal: a list of one string.
        let text: String = input.iter().map(|byte| format!("{byte:02x}")).collect();
        let at = allocate.call(&mut *store, (0, 0, 1, text.len() as u32))?;
        memory.write(&mut *store, at as usize, text.as_bytes())?;
        let list = allocate.call(&mut *store, (0, 0, 4, 8))?;
        let ends = [at.to_le_bytes(), (text.len() as u32).to_le_bytes()].concat();
        memory.write(&mut *store, list as usize, &ends)?;
        let run = instance.get_typed_func::<(u32, u32), u32>(&mut *store, "run")?;
        let result = run.call(&mut *store, (list, 1));
        counts.copy_from_slice(&made.data(&*store)[..counts.len()]);
        // Its result: whether that is an error, and then where the text is.
        let mut raw = [0; 12];
        memory.read(&*store, result? as usize, &mut raw)?;
        let number = |at: usize| u32::from_le_bytes(raw[at..at + 4].try_into().expect("4 bytes"));
        if raw[0] == 0 {
            return Ok(());
        }
        let mut why = vec![0; number(8) as usize];
        memory.read(&*store, number(4) as usize, &mut why)?;
        Err(wasmtime::Error::msg(String::from_utf8_lossy(&why).into_owned()))
    }
}
