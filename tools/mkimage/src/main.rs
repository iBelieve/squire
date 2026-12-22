//! Builds the Squire boot image, the initrd the kernel boots with.
//!
//! The image is a tar archive holding:
//!
//! - `compiler/aarch64.cwasm`: the compiler component
//!   (`components/compiler`), precompiled to native aarch64 code for the
//!   kernel, and `compiler/pulley.cwasm`, the same precompiled to Pulley
//!   bytecode, to compare with (kernel command line `compiler=pulley`).
//!   This is how the device gets a compiler in the first place.
//! - `compiler/precompiled/HASH.cwasm`: the components that `build`'s
//!   `--precompile` names, precompiled to native aarch64 code with
//!   Cranelift, each named by the SHA-256 of the component
//!   (`squire_runtime::precompiled`): init and the services every boot
//!   starts, so the device does not compile them at every boot.
//! - `compiler/modules/HASH.wasm`: the shared modules (a JavaScript
//!   engine) that `build`'s `--share` took out of the components carrying
//!   them, each once, named by its SHA-256 (`squire_runtime::shared`); their
//!   code is under `compiler/precompiled/` too, by the same hash.
//! - `system/init.wasm`: init, the root component (`system/init`), which
//!   the kernel starts (precompiled, or compiled on the device).
//! - Whatever init reads: the composition graphs (`system/boot.graph`,
//!   `system/demos.graph`), and the components they name, such as
//!   `services/shell/shell.wasm` and `apps/hello.wasm`.
//!
//! - `compiler/cache.key`: 32 random bytes, new with every image, which the
//!   kernel seals compiled code with before it keeps it on disk, and checks
//!   when it loads it back (`crates/runtime/src/cache.rs`). Init cannot
//!   read anything under `compiler/`.
//!
//! ```text
//! squire-mkimage build [--precompile PATH]... [--share PATH]... [--squire <wit-dir>] <compiler.wasm> <boot.img> [PATH=FILE...]
//! squire-mkimage disk [--size MIB] [--squire <wit-dir>] <disk.img> [PLACE=FILE...]
//! squire-mkimage run [--compiler native|pulley] [--code tiered|optimized|pulley] <boot.img> [arg...]
//! squire-mkimage wit [--check] <wit-dir> <file.sq or folder>...
//! squire-mkimage wire [--check] <wit-dir> <init.sqd> <services-dir> <boot.graph> [PATH=FILE...]
//! ```
//!
//! `wit` writes the WIT package of each Squire package file among the files
//! (a file that starts with a `package` line and defines contracts in
//! `interface` and `provide Name` blocks) to `<wit-dir>/gen/NAMESPACE-NAME.wit`, where other
//! components, in any language, find it. With `--check` it changes
//! nothing and fails if a file there is not what it would write, or is
//! left over from a package file that is gone (`squire.rs`).
//!
//! `wire` works out how the services in the image are linked, from what
//! their components (the `FILE`s at `services/...`, made into components
//! as `build` does) import and export, the `service.sqd` files in
//! `<services-dir>` and the init file, and writes the graph init follows
//! at boot to `<boot.graph>`. An import that nothing may provide is an
//! error. With `--check` it changes nothing and fails if `<boot.graph>` is
//! not what it would write (`wiring.rs`).
//!
//! `build` puts each `FILE` in the image at `PATH`, and precompiles each
//! component at a `PATH` that `--precompile` names. For each component at a
//! `PATH` that `--share` names (a TypeScript app), it takes the JavaScript
//! engine out of the component and puts it in the image once, precompiled,
//! for the component to import (`share.rs`). A `.wasm` file is a core
//! module as `cargo build` produces it, with its WIT world embedded by
//! `wit-bindgen`, and is turned into a component first. That is packaging,
//! not compilation: it stays WebAssembly. A `.wasm` file that is a
//! component already, such as a TypeScript app `tools/js/build.mjs`
//! built, goes in as it is. A `.wat` file is a component in
//! the WebAssembly text format, such as a hand-written test
//! (`system/tests/gc.wat`), and goes in as binary WebAssembly, again
//! packaging only. A `.sq` file is a Squire module, which goes in as a
//! component of the WIT world it names, or of the app world its `use`
//! lines make (see `squire.rs`; `--squire` is the directory of WIT files
//! the world and interfaces are in), compiled to WebAssembly GC
//! code; it must type-check. Other files go in as they are. It
//! does nothing if `boot.img` was built from the same arguments (kept in
//! `boot.img.inputs`) and is newer than all of the files and this tool.
//! `disk` makes a fresh disk image (256 MiB unless `--size` says, sparse)
//! for the virtio-blk driver: ext4, made by `mke2fs` from e2fsprogs, with
//! Squire's store on it (`crates/store`) holding each `FILE` at `PLACE`:
//! `user/PATH`, `system/PATH` or `apps/NAME/PATH`, turning `.wasm` files
//! into components as `build` does, and compiling a `.sq` file placed at a
//! `.wasm` path as `build` does (with `--squire`); a `.sq` file placed at a
//! `.sq` path stays source, for the shell's `squire build`. Like `build`,
//! it does nothing if the image is up to date.
//! `run` does on the host what the kernel does at boot, with the same code
//! (`squire-runtime`, on the `squire-sched` scheduler): have the compiler
//! compile init and start it with `arg...`. The compiler runs as native
//! code for the host by default, compiled from the `compiler.wasm` the
//! image was built from (and kept next to the image), or as the image's
//! Pulley bytecode with `--compiler pulley`. It compiles components as the
//! kernel does (`--code`, like the kernel's `code=`): to native code for the
//! host, Winch's first and Cranelift's in the background, by default on an
//! aarch64 host; to Pulley bytecode by default on any other, because the
//! compiler component only has aarch64 backends. A thread advances the
//! epoch 100 times a second, as the kernel's timer does. It runs until every task is
//! done, which is never if init spawned something that loops forever
//! (Ctrl-C then). It is handy for debugging, and for timing compiles on the
//! host. The host has no devices to give drivers, so `system/boot.graph`
//! cannot start its serial driver or the shell there; `run boot.img
//! system/demos.graph` runs the demos.

use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fmt;
use std::fs;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime};

mod disk;
mod share;
mod squire;
mod wiring;
use wasmtime::Engine;
use wasmtime::error::Context;
use wasmtime::{Error, Result, bail};

const USAGE: &str = "usage: squire-mkimage build [--precompile PATH]... [--share PATH]... [--squire <wit-dir>] <compiler.wasm> <boot.img> [PATH=FILE...]
       squire-mkimage disk [--size MIB] [--squire <wit-dir>] <disk.img> [PLACE=FILE...]
       squire-mkimage lang [--browser] <lang.wasm> <out.wasm>
       squire-mkimage run [--compiler native|pulley] [--code tiered|optimized|pulley] <boot.img> [arg...]
       squire-mkimage wit [--check] <wit-dir> <file.sq or folder>...
       squire-mkimage wire [--check] <wit-dir> <init.sqd> <services-dir> <boot.graph> [PATH=FILE...]";

fn main() -> Result<()> {
    let args: Vec<PathBuf> = std::env::args_os().skip(1).map(PathBuf::from).collect();
    match args.split_first() {
        Some((cmd, mut args)) if cmd == "build" => {
            let (mut precompile, mut share) = (Vec::new(), Vec::new());
            while let [flag, path, rest @ ..] = args
                && (flag == "--precompile" || flag == "--share")
            {
                let path = path.to_str().context(USAGE)?.to_string();
                match flag == "--share" {
                    true => share.push(path),
                    false => precompile.push(path),
                }
                args = rest;
            }
            let (squire, args) = match args {
                [flag, wit, rest @ ..] if flag == "--squire" => (Some(wit.as_path()), rest),
                args => (None, args),
            };
            let [compiler, out, files @ ..] = args else {
                bail!("{USAGE}");
            };
            let files = files.iter().map(|f| parse_file(f)).collect::<Result<Vec<_>>>()?;
            build(compiler, out, &files, &precompile, &share, squire)
        }
        Some((cmd, args)) if cmd == "wit" => {
            let (check, args) = match args {
                [flag, rest @ ..] if flag == "--check" => (true, rest),
                args => (false, args),
            };
            let [wit, files @ ..] = args else {
                bail!("{USAGE}");
            };
            squire::wit(wit, files, check)
        }
        Some((cmd, args)) if cmd == "wire" => {
            let (check, args) = match args {
                [flag, rest @ ..] if flag == "--check" => (true, rest),
                args => (false, args),
            };
            let [wit, init, services, graph, files @ ..] = args else {
                bail!("{USAGE}");
            };
            wiring::wire(init, services, graph, files, wit, check)
        }
        Some((cmd, mut args)) if cmd == "disk" => {
            let mut mib = disk::DEFAULT_MIB;
            if let [flag, value, rest @ ..] = args
                && flag == "--size"
            {
                mib = value.to_str().and_then(|v| v.parse().ok()).context(USAGE)?;
                args = rest;
            }
            let (wit, args) = match args {
                [flag, wit, rest @ ..] if flag == "--squire" => (Some(wit.as_path()), rest),
                args => (None, args),
            };
            let [out, files @ ..] = args else {
                bail!("{USAGE}");
            };
            let files = files.iter().map(|f| parse_file(f)).collect::<Result<Vec<_>>>()?;
            make_disk(out, mib, &files, wit)
        }
        Some((cmd, args)) if cmd == "lang" => match args {
            [flag, core, out] if flag == "--browser" => join_lang(core, out, true),
            [core, out] => join_lang(core, out, false),
            _ => bail!("{USAGE}"),
        },
        Some((cmd, mut args)) if cmd == "run" => {
            let mut kind = Kind::Native;
            // Native code only where the compiler component has a backend.
            let mut code = match cfg!(target_arch = "aarch64") {
                true => squire_runtime::Code::Tiered,
                false => squire_runtime::Code::Pulley,
            };
            while let [flag, value, rest @ ..] = args
                && flag.to_str().is_some_and(|f| f.starts_with("--"))
            {
                match (flag.to_str(), value.to_str()) {
                    (Some("--compiler"), Some("native")) => kind = Kind::Native,
                    (Some("--compiler"), Some("pulley")) => kind = Kind::Pulley,
                    (Some("--code"), Some(value)) if let Some(c) = squire_runtime::Code::parse(value) => {
                        code = c
                    }
                    _ => bail!("{USAGE}"),
                }
                args = rest;
            }
            let [image, args @ ..] = args else {
                bail!("{USAGE}");
            };
            run(image, kind, code, args)
        }
        _ => bail!("{USAGE}"),
    }
}

/// `PATH=FILE`, as the path in the image and the file to put there.
fn parse_file(arg: &Path) -> Result<(String, PathBuf)> {
    let arg = arg
        .to_str()
        .with_context(|| format!("{} is not UTF-8", arg.display()))?;
    let Some((path, file)) = arg.split_once('=') else {
        bail!("{arg} is not PATH=FILE\n{USAGE}");
    };
    let valid = !path.is_empty()
        && !path.starts_with('/')
        && path
            .split('/')
            .all(|part| !part.is_empty() && part != "." && part != "..");
    if !valid || path.starts_with("compiler/") {
        bail!("{path} cannot be a path in the boot image");
    }
    Ok((path.to_string(), PathBuf::from(file)))
}

/// The manifest of `out`: what it is made from, one line per input after
/// `first`. `None` if `out` was made from the same and is newer than every
/// file of `inputs`, `extra` and this tool: then there is nothing to do.
fn manifest(
    out: &Path,
    first: &str,
    inputs: &[(String, PathBuf)],
    extra: &[PathBuf],
) -> Result<Option<String>> {
    let mut manifest = format!("{first}\n");
    let mut timestamps: Vec<PathBuf> = extra.to_vec();
    for (path, file) in inputs {
        manifest += &format!("{path}={}\n", file.display());
        if is_squire(file) {
            // Every file of a package, and of the libraries it uses.
            let source = squire::load(file)?;
            // Cargo knows what each Rust crate is made of. The module's hash
            // and not its time, as Cargo can put back an older one.
            for folder in source.crates() {
                let module = fs::read(squire::build_crate(&folder)?)?;
                let hash: String = Sha256::digest(&module)
                    .iter()
                    .map(|b| format!("{b:02x}"))
                    .collect();
                manifest += &format!("  {} {hash}\n", folder.display());
            }
            for part in source.paths() {
                if part != *file {
                    manifest += &format!("  {}\n", part.display());
                }
                timestamps.push(part);
            }
        } else {
            timestamps.push(file.clone());
        }
    }
    // The argument list, so adding or removing a file forces a rebuild.
    let same_inputs = fs::read_to_string(manifest_path(out)).is_ok_and(|m| m == manifest);
    timestamps.push(std::env::current_exe()?);
    if same_inputs && is_up_to_date(out, &timestamps)? {
        eprintln!("{} is up to date", out.display());
        return Ok(None);
    }
    Ok(Some(manifest))
}

/// Whether an input is Squire: a file, or a package's folder.
fn is_squire(file: &Path) -> bool {
    file.is_dir() || file.extension().is_some_and(|e| e == "sq")
}

/// Where `out`'s manifest is kept.
fn manifest_path(out: &Path) -> PathBuf {
    out.with_extension("img.inputs")
}

fn build(
    compiler: &Path,
    out: &Path,
    inputs: &[(String, PathBuf)],
    precompile: &[String],
    share: &[String],
    squire: Option<&Path>,
) -> Result<()> {
    // The compiler's full path: `run` finds it here, from any directory.
    let compiler = &fs::canonicalize(compiler).with_context(|| format!("reading {}", compiler.display()))?;
    // The compiler first: `run` reads it from the manifest's first line.
    let mut first = compiler.display().to_string();
    for path in precompile {
        first += &format!("\nprecompile {path}");
    }
    for path in share {
        first += &format!("\nshare {path}");
    }
    let mut extra = vec![compiler.clone()];
    if let Some(wit) = squire {
        first += &format!("\nsquire {}", wit.display());
        for entry in fs::read_dir(wit).with_context(|| format!("reading {}", wit.display()))? {
            extra.push(entry?.path());
        }
    }
    let Some(manifest) = manifest(out, &first, inputs, &extra)? else {
        return Ok(());
    };

    let mut files = Vec::new();
    for (path, file) in inputs {
        if files.iter().any(|(p, _)| p == path) {
            bail!("{path} is in the image twice");
        }
        files.push((path.clone(), load(file, squire)?));
    }

    // The engines the components in `share` carry, taken out of them:
    // each goes in the image once, and is precompiled.
    let mut modules: Vec<Vec<u8>> = Vec::new();
    for path in share {
        let Some((_, data)) = files.iter_mut().find(|(p, _)| p == path) else {
            bail!("--share {path}: the image has no {path}");
        };
        let start = Instant::now();
        let split = share::split(data).with_context(|| format!("--share {path}"))?;
        eprintln!(
            "took the engine ({} KiB, {}) out of {path} ({} KiB left) in {:.1?}",
            split.engine.len() >> 10,
            &squire_runtime::shared::path(&split.engine)[squire_runtime::shared::MODULES.len()..][..12],
            split.component.len() >> 10,
            start.elapsed(),
        );
        *data = split.component;
        if !modules.contains(&split.engine) {
            modules.push(split.engine);
        }
    }
    for module in &modules {
        files.push((squire_runtime::shared::path(module), module.clone()));
    }

    let mut components = Vec::new();
    for path in precompile {
        let Some((_, file)) = inputs.iter().find(|(p, _)| p == path) else {
            bail!("--precompile {path}: the image has no {path}");
        };
        if !is_squire(file) && !file.extension().is_some_and(|e| e == "wasm" || e == "wat") {
            bail!("--precompile {path}: {} is not a component", file.display());
        }
        let (_, data) = files
            .iter()
            .find(|(p, _)| p == path)
            .expect("every input is in files");
        // The same component twice has one place in the image.
        if !components.iter().any(|(_, d)| d == data) {
            components.push((path.as_str(), data.as_slice()));
        }
    }
    let cache_dir = out.parent().unwrap_or(Path::new("."));
    let modules: Vec<&[u8]> = modules.iter().map(Vec::as_slice).collect();
    let mut precompiled = precompile_all(compiler, &components, &modules, cache_dir)?;
    precompiled.push((squire_runtime::CACHE_KEY.to_string(), cache_key()?));
    files.splice(0..0, precompiled);

    // Write next to the output and rename, so a failed build never leaves a
    // truncated image that looks up to date.
    let tmp = out.with_extension("img.tmp");
    let mut tar = tar::Builder::new(fs::File::create(&tmp)?);
    for (name, data) in &files {
        let mut header = tar::Header::new_ustar();
        header.set_size(data.len() as u64);
        header.set_mode(0o644);
        header.set_entry_type(tar::EntryType::Regular);
        tar.append_data(&mut header, name, data.as_slice())?;
    }
    tar.into_inner()?.sync_all()?;
    fs::rename(&tmp, out)?;
    fs::write(manifest_path(out), manifest)?;
    eprintln!("wrote {} ({} files)", out.display(), files.len());
    Ok(())
}

/// A new key for sealing compiled code: 32 bytes from the host's random
/// number generator.
fn cache_key() -> Result<Vec<u8>> {
    let mut key = vec![0; 32];
    fs::File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut key))
        .context("reading /dev/urandom")?;
    Ok(key)
}

/// `disk`: make the disk image `out`, `mib` MiB, with `inputs` in its
/// zones.
fn make_disk(out: &Path, mib: u64, inputs: &[(String, PathBuf)], wit: Option<&Path>) -> Result<()> {
    let mut first = format!("disk {mib} MiB");
    let mut extra = Vec::new();
    if let Some(wit) = wit {
        first += &format!("\nsquire {}", wit.display());
        for entry in fs::read_dir(wit).with_context(|| format!("reading {}", wit.display()))? {
            extra.push(entry?.path());
        }
    }
    let Some(manifest) = manifest(out, &first, inputs, &extra)? else {
        return Ok(());
    };
    let mut files = Vec::new();
    for (place, file) in inputs {
        disk::parse_place(place)?;
        let extension = |p: &Path, e: &str| p.extension().is_some_and(|x| x == e);
        let data = if extension(file, "wasm") {
            componentize(file)?
        } else if file.is_dir() || extension(file, "sq") && extension(Path::new(place), "wasm") {
            // A Squire file placed as a component is compiled, as a package
            // is; placed as a `.sq` file, it is source for the shell's
            // `squire build`.
            let Some(wit) = wit else {
                bail!(
                    "{}: compiling a Squire file needs --squire\n{USAGE}",
                    file.display()
                );
            };
            squire::compile(file, wit)?
        } else {
            if extension(file, "sq") {
                squire::refuse_todos(file, wit)?;
            }
            fs::read(file).with_context(|| format!("reading {}", file.display()))?
        };
        files.push((place.clone(), data));
    }
    disk::build(out, mib, &files)?;
    fs::write(manifest_path(out), manifest)?;
    eprintln!("wrote {} ({mib} MiB, {} files)", out.display(), files.len());
    Ok(())
}

/// What `build` precompiles on the host, at their paths in the image: the
/// compiler component, as native code for the kernel and as Pulley
/// bytecode, and each of `components` (path in the image, component) as
/// native code for the kernel, optimized (Cranelift's), at
/// `squire_runtime::precompiled::path`. They compile at once, each on a
/// thread of its own.
///
/// Each is kept in `cache_dir`, with a key beside it (`.key`): a SHA-256
/// of what it was compiled from and the engine's compatibility hash
/// (Wasmtime's version and configuration). A build whose source and
/// engine match the key reuses the file, so a boot image whose other files
/// changed (tools/qemu-test.sh writes a new network test graph every run)
/// is packed again without compiling again. The compiler's are
/// `compiler-aarch64.cwasm` and `compiler-pulley.cwasm`; a component's is
/// under `precompiled/`, named after its path in the image ([`cache_name`]).
fn precompile_all(
    compiler: &Path,
    components: &[(&str, &[u8])],
    modules: &[&[u8]],
    cache_dir: &Path,
) -> Result<Vec<(String, Vec<u8>)>> {
    let device = || squire_engine::Tier::Optimized.config(Some(squire_engine::DEVICE_TARGET));
    let compiler_wasm = fs::read(compiler).with_context(|| format!("reading {}", compiler.display()))?;
    // Turned into a component only if a target needs compiling, once for
    // both.
    let compiler_component: Arc<Mutex<Option<Vec<u8>>>> = Arc::default();
    let mut jobs = Vec::new();
    for (path, target, config) in [
        (
            squire_runtime::NATIVE_COMPILER,
            squire_engine::DEVICE_TARGET,
            squire_engine::compiler_config(Some(squire_engine::DEVICE_TARGET))?,
        ),
        (
            squire_runtime::PULLEY_COMPILER,
            squire_engine::PULLEY_TARGET,
            squire_engine::config(),
        ),
    ] {
        let component = compiler_component.clone();
        jobs.push(Precompile {
            path: path.to_string(),
            what: format!("the compiler for {target}"),
            config,
            source_hash: sha256_hex(&compiler_wasm),
            cached: cache_dir.join(path.replace('/', "-")),
            component: Box::new(move || {
                // Held while turning it into a component, so the other
                // target waits for it rather than doing the same.
                let mut component = component.lock().expect("componentizing panicked");
                if component.is_none() {
                    *component = Some(componentize(compiler)?);
                }
                Ok(component.clone().expect("just made"))
            }),
            module: false,
        });
    }
    for &(path, component) in components {
        let component = component.to_vec();
        jobs.push(Precompile {
            path: squire_runtime::precompiled::path(&component),
            what: format!("{path} for {}", squire_engine::DEVICE_TARGET),
            config: device()?,
            source_hash: sha256_hex(&component),
            cached: cache_dir.join("precompiled").join(cache_name(path)),
            component: Box::new(move || Ok(component)),
            module: false,
        });
    }
    for &module in modules {
        let module = module.to_vec();
        let hex = sha256_hex(&module);
        jobs.push(Precompile {
            path: squire_runtime::precompiled::path(&module),
            what: format!(
                "the shared module {} for {}",
                &hex[..12],
                squire_engine::DEVICE_TARGET
            ),
            config: device()?,
            source_hash: hex.clone(),
            cached: cache_dir.join("precompiled").join(format!("module-{hex}.cwasm")),
            component: Box::new(move || Ok(module)),
            module: true,
        });
    }
    std::thread::scope(|scope| {
        let threads: Vec<_> = jobs
            .into_iter()
            .map(|job| scope.spawn(move || job.run()))
            .collect();
        threads
            .into_iter()
            .map(|thread| thread.join().expect("precompiling panicked"))
            .collect()
    })
}

/// Something `build` precompiles (see [`precompile_all`]).
struct Precompile<'a> {
    /// Where its code goes in the image.
    path: String,
    /// What it is, for the log.
    what: String,
    config: wasmtime::Config,
    /// SHA-256 of what it is compiled from, in hex.
    source_hash: String,
    /// Where its code is kept between builds.
    cached: PathBuf,
    /// The component, made only if it needs compiling.
    component: Box<dyn FnOnce() -> Result<Vec<u8>> + Send + 'a>,
    /// Whether it is a core module (a shared one), not a component.
    module: bool,
}

impl Precompile<'_> {
    /// Its path in the image and its code: kept from an earlier build, or
    /// compiled now.
    fn run(self) -> Result<(String, Vec<u8>)> {
        let Precompile {
            path,
            what,
            config,
            source_hash,
            cached,
            component,
            module,
        } = self;
        let engine = Engine::new(&config)?;
        let mut engine_hash = DefaultHasher::new();
        engine.precompile_compatibility_hash().hash(&mut engine_hash);
        let key = format!("{source_hash} {:016x}\n", engine_hash.finish());
        let key_path = cached.with_extension("cwasm.key");
        if fs::read_to_string(&key_path).is_ok_and(|k| k == key)
            && let Ok(cwasm) = fs::read(&cached)
        {
            eprintln!("{what} is up to date ({})", cached.display());
            return Ok((path, cwasm));
        }
        let component = component()?;
        let start = Instant::now();
        let cwasm = match module {
            true => engine.precompile_module(&component),
            false => engine.precompile_component(&component),
        }
        .with_context(|| format!("precompiling {what}"))?;
        eprintln!(
            "precompiled {what} ({} KiB) to {} KiB in {:.1?}",
            component.len() >> 10,
            cwasm.len() >> 10,
            start.elapsed()
        );
        // The key goes first and comes back last, so an interrupted build
        // never leaves a key for other code. Each is written next to its
        // place and renamed, so neither is ever left truncated.
        if let Some(dir) = cached.parent() {
            fs::create_dir_all(dir)?;
        }
        let _ = fs::remove_file(&key_path);
        let id = std::process::id();
        let tmp = cached.with_extension(format!("cwasm.{id}.tmp"));
        fs::write(&tmp, &cwasm)?;
        fs::rename(&tmp, &cached)?;
        let tmp = cached.with_extension(format!("cwasm.key.{id}.tmp"));
        fs::write(&tmp, &key)?;
        fs::rename(&tmp, &key_path)?;
        Ok((path, cwasm))
    }
}

/// The name of the file that keeps the code of the component at `path` in
/// the image between builds: `path` with `%` and `/` escaped as `%25` and
/// `%2F` (one-to-one, so two components never share a file), and
/// `.cwasm`.
fn cache_name(path: &str) -> String {
    format!("{}.cwasm", path.replace('%', "%25").replace('/', "%2F"))
}

/// SHA-256 of `data`, in hex.
fn sha256_hex(data: &[u8]) -> String {
    Sha256::digest(data).iter().map(|b| format!("{b:02x}")).collect()
}

/// What goes in the image for `file`: a component for a `.wasm`, `.wat` or
/// `.sq` file or a Squire package's folder (with the WIT files in `wit`),
/// anything else as it is.
fn load(file: &Path, wit: Option<&Path>) -> Result<Vec<u8>> {
    match file.extension().and_then(|e| e.to_str()) {
        Some("wasm") => componentize(file),
        Some("wat") => wat::parse_file(file).map_err(|e| Error::msg(format!("{e:#}"))),
        _ if is_squire(file) => match wit {
            Some(wit) => squire::compile(file, wit),
            None => bail!("{}: a Squire file needs --squire\n{USAGE}", file.display()),
        },
        _ => fs::read(file).with_context(|| format!("reading {}", file.display())),
    }
}

/// Turn the core module at `path`, which carries its WIT world in a custom
/// section (as `wit-bindgen` puts it there), into a component.
fn componentize(path: &Path) -> Result<Vec<u8>> {
    let core = fs::read(path).with_context(|| format!("reading {}", path.display()))?;
    if is_component(&core) {
        return Ok(core);
    }
    wit_component::ComponentEncoder::default()
        .module(&core)
        .and_then(|encoder| encoder.validate(true).encode())
        .map_err(|e| Error::msg(format!("turning {} into a component: {e:#}", path.display())))
}

/// Make the language component at `out`: the part of it written in Rust (the
/// core module at `core`) joined with the part written in Squire, the lexer.
/// `browser` keeps the Squire part to what browsers can run.
fn join_lang(core: &Path, out: &Path, browser: bool) -> Result<()> {
    let lexer = match browser {
        true => lang::lexer::component_for_browsers(),
        false => lang::lexer::component(),
    };
    let joined = squire_compose::compose(componentize(core)?, vec![lexer.map_err(Error::msg)?])
        .map_err(|e| Error::msg(format!("joining {} with the lexer: {e}", core.display())))?;
    // Written only if it changed: the boot image is made again when a file
    // that goes into it is newer.
    if fs::read(out).is_ok_and(|old| old == joined) {
        return Ok(());
    }
    if let Some(dir) = out.parent() {
        fs::create_dir_all(dir)?;
    }
    fs::write(out, joined).with_context(|| format!("writing {}", out.display()))
}

/// Whether `wasm` is a component already (a TypeScript app, which
/// `tools/js/build.mjs` builds), not a core module: its preamble's layer
/// field (the last two of its eight bytes) is 1.
fn is_component(wasm: &[u8]) -> bool {
    wasm.starts_with(b"\0asm") && wasm.get(6..8) == Some(&[1, 0])
}

/// Whether `out` exists and is newer than every input.
fn is_up_to_date(out: &Path, inputs: &[PathBuf]) -> Result<bool> {
    let Ok(built) = fs::metadata(out).and_then(|m| m.modified()) else {
        return Ok(false);
    };
    for input in inputs {
        let modified: SystemTime = fs::metadata(input)
            .and_then(|m| m.modified())
            .with_context(|| format!("reading {}", input.display()))?;
        if modified >= built {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Which compiler `run` uses.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    /// Native code for the host, compiled from the compiler component the
    /// image was built from.
    Native,
    /// The Pulley bytecode in the image.
    Pulley,
}

/// Do what the kernel does at boot, on the host: have the compiler of
/// `kind` compile init to code of `code`, and start init with `args` after
/// its name.
fn run(image: &Path, kind: Kind, code: squire_runtime::Code, args: &[PathBuf]) -> Result<()> {
    use squire_engine::Tier;
    let files = read_image(image)?;
    let host = target_lexicon::HOST.to_string();
    let engines = squire_runtime::Engines {
        pulley: Engine::new(&squire_engine::config())?,
        baseline: Engine::new(&Tier::Baseline.config(Some(&host))?)?,
        optimized: Engine::new(&Tier::Optimized.config(Some(&host))?)?,
        target: host,
    };
    let engine = &engines.pulley;
    let (compiler_engine, compiler_code, compiler_kind) = match kind {
        Kind::Native => {
            let engine = Engine::new(&squire_engine::compiler_config(None)?)?;
            let code = host_compiler(image, &engine)?;
            (engine, code, "native host")
        }
        Kind::Pulley => {
            let Some(code) = files.get(squire_runtime::PULLEY_COMPILER) else {
                bail!("{} has no {}", image.display(), squire_runtime::PULLEY_COMPILER);
            };
            (engine.clone(), code.clone(), "Pulley")
        }
    };
    let files: Vec<squire_runtime::File<'_>> = files
        .iter()
        .map(|(name, data)| squire_runtime::File { name, data })
        .collect();
    let args: Vec<String> = args
        .iter()
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let options = squire_runtime::Options { args: &args, code };
    // One ticker per engine (the Pulley compiler runs in the Pulley engine).
    let mut tickers = vec![&engines.pulley, &engines.baseline, &engines.optimized];
    if !Engine::same(&compiler_engine, &engines.pulley) {
        tickers.push(&compiler_engine);
    }
    for engine in tickers {
        let ticker = engine.weak();
        std::thread::spawn(move || {
            while let Some(engine) = ticker.upgrade() {
                engine.increment_epoch();
                drop(engine);
                std::thread::sleep(TICK);
            }
        });
    }
    let compiler = squire_runtime::CompilerCode {
        kind: compiler_kind,
        code: &compiler_code,
        engine: &compiler_engine,
    };
    let mut scheduler = squire_sched::Scheduler::new(&Host);
    // SAFETY: the compiler's code came from `build` or `host_compiler` with
    // this same Wasmtime and configuration (deserializing checks both).
    let boot = unsafe {
        squire_runtime::boot(
            engines.clone(),
            compiler,
            &Host,
            scheduler.handle(),
            &files,
            &options,
        )?
    };
    let failed = std::sync::Arc::new(std::sync::Mutex::new(None));
    let result = failed.clone();
    scheduler.handle().spawn(async move {
        if let Err(e) = boot.await {
            *result.lock().unwrap() = Some(e);
        }
    });
    scheduler.run();
    match failed.lock().unwrap().take() {
        Some(e) => Err(e),
        None => Ok(()),
    }
}

/// The compiler component as native code for the host, for `engine`. It is
/// compiled from the `compiler.wasm` that `image` was built from (the first
/// line of `boot.img.inputs`, a full path) and kept next to the image, as
/// `boot.img.host-compiler.cwasm`, until either changes.
fn host_compiler(image: &Path, engine: &Engine) -> Result<Vec<u8>> {
    let manifest_path = image.with_extension("img.inputs");
    let manifest = fs::read_to_string(&manifest_path)
        .with_context(|| format!("reading {} to find the compiler", manifest_path.display()))?;
    let Some(compiler) = manifest.lines().next() else {
        bail!("{} is empty", manifest_path.display());
    };
    let compiler = PathBuf::from(compiler);
    let cached = image.with_extension("img.host-compiler.cwasm");
    if is_up_to_date(
        &cached,
        &[compiler.clone(), image.to_path_buf(), std::env::current_exe()?],
    )? {
        return Ok(fs::read(&cached)?);
    }
    let component = componentize(&compiler)?;
    let start = Instant::now();
    let code = engine
        .precompile_component(&component)
        .context("precompiling the compiler for the host")?;
    eprintln!(
        "precompiled the compiler to native code for the host ({} KiB) in {:.1?}",
        code.len() >> 10,
        start.elapsed()
    );
    // Write next to it and rename, so an interrupted run never leaves a
    // truncated file that looks up to date.
    let tmp = cached.with_extension("cwasm.tmp");
    fs::write(&tmp, &code)?;
    fs::rename(&tmp, &cached)?;
    Ok(code)
}

/// How often the epoch advances, like the kernel's timer.
const TICK: Duration = Duration::from_millis(10);

/// The terminal and the host's clock, for the runtime and the scheduler.
struct Host;

impl squire_sched::Clock for Host {
    fn now_ns(&self) -> u64 {
        static START: OnceLock<Instant> = OnceLock::new();
        START.get_or_init(Instant::now).elapsed().as_nanos() as u64
    }

    fn idle(&self, until: Option<u64>) {
        let wait = until.map_or(TICK, |until| {
            Duration::from_nanos(until.saturating_sub(self.now_ns())).min(TICK)
        });
        std::thread::sleep(wait);
    }
}

impl squire_runtime::Platform for Host {
    fn unix_time(&self) -> u64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs())
    }

    fn log(&self, line: fmt::Arguments<'_>) {
        println!("{line}");
    }

    fn guest_line(&self, name: &str, line: &str) {
        println!("[{}] {}", escape(name), escape(line));
    }

    fn report(&self, prefix: &str, text: &str) {
        let mut lines = text.lines();
        println!("{prefix}{}", escape(lines.next().unwrap_or("")));
        for line in lines {
            println!("    {}", escape(line));
        }
    }
}

/// Like the kernel, show control characters escaped, so a line cannot start
/// a new one or drive the terminal.
fn escape(line: &str) -> String {
    line.chars()
        .map(|c| match c.is_control() {
            true => c.escape_debug().to_string(),
            false => c.to_string(),
        })
        .collect()
}

fn read_image(path: &Path) -> Result<BTreeMap<String, Vec<u8>>> {
    let mut files = BTreeMap::new();
    let file = fs::File::open(path).with_context(|| format!("reading {}", path.display()))?;
    for entry in tar::Archive::new(file).entries()? {
        let mut entry = entry?;
        let name = entry.path()?.to_string_lossy().into_owned();
        let mut data = Vec::new();
        entry.read_to_end(&mut data)?;
        files.insert(name, data);
    }
    Ok(files)
}

#[cfg(test)]
mod tests {
    use super::parse_file;
    use std::path::{Path, PathBuf};

    #[test]
    fn files_go_where_their_argument_says() {
        let (path, file) = parse_file(Path::new("apps/hello.wasm=target/hello.wasm")).unwrap();
        assert_eq!(path, "apps/hello.wasm");
        assert_eq!(file, PathBuf::from("target/hello.wasm"));
        // Only the first `=` splits.
        let (path, file) = parse_file(Path::new("a=b=c")).unwrap();
        assert_eq!((path.as_str(), file), ("a", PathBuf::from("b=c")));
    }

    /// The engine fingerprint names the Wasmtime version that the workspace
    /// pins.
    #[test]
    fn the_engine_knows_its_wasmtime_version() {
        let manifest = include_str!("../../../Cargo.toml");
        let pinned = format!("wasmtime = {{ version = \"={}\"", squire_engine::WASMTIME_VERSION);
        assert!(manifest.contains(&pinned), "Cargo.toml does not pin {pinned}");
    }

    #[test]
    fn components_never_share_a_cache_file() {
        use super::cache_name;
        assert_eq!(cache_name("system/init.wasm"), "system%2Finit.wasm.cwasm");
        assert_ne!(cache_name("system/init.wasm"), cache_name("system-init.wasm"));
        assert_ne!(cache_name("a%2Fb"), cache_name("a/b"));
    }

    #[test]
    fn paths_stay_inside_the_image() {
        for arg in [
            "hello.wasm",
            "=x",
            "/etc/passwd=x",
            "../x=x",
            "a//b=x",
            "./a=x",
            "a/=x",
            "compiler/aarch64.cwasm=x",
            "compiler/x=x",
        ] {
            assert!(parse_file(Path::new(arg)).is_err(), "{arg}");
        }
    }
}
