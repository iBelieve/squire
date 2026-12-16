//! Builds the Squire boot image, the initrd the kernel boots with.
//!
//! The image is a tar archive holding:
//!
//! - `compiler.cwasm`: the compiler component (`components/compiler`),
//!   precompiled to Pulley bytecode. This is the one thing compiled on the
//!   host: it is how the device gets a compiler in the first place.
//! - `apps/*.wasm`: apps, as WebAssembly components in the `squire:console`
//!   world (`wit/console.wit`). The kernel compiles them on the device with
//!   the compiler component and runs them.
//!
//! ```text
//! squire-mkimage build <compiler.wasm> <boot.img> [app.wasm...]
//! squire-mkimage run <boot.img> [arg...]
//! ```
//!
//! `build` takes the compiler and the apps as the core modules `cargo build`
//! produces, with their WIT embedded by `wit-bindgen`, and turns them into
//! components first. That is packaging, not compilation: the apps stay
//! WebAssembly. It does nothing if `boot.img` was built
//! from the same list of inputs (kept in `boot.img.inputs`) and is newer than
//! all of them and this tool. `run` does on the host what the kernel does
//! at boot (Pulley, compile, run each app with `arg...`), which is handy for
//! debugging.

use std::collections::BTreeMap;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::{Instant, SystemTime};
use wasmtime::component::{Component, HasSelf, Linker};
use wasmtime::error::Context;
use wasmtime::{Engine, Store, UpdateDeadline};
use wasmtime::{Error, Result, bail};

mod compiler {
    wasmtime::component::bindgen!({ path: "../../wit/compiler.wit" });
}

mod console {
    wasmtime::component::bindgen!({ path: "../../wit/console.wit", world: "app" });
}

const USAGE: &str = "usage: squire-mkimage build <compiler.wasm> <boot.img> [app.wasm...]
       squire-mkimage run <boot.img> [arg...]";

fn main() -> Result<()> {
    let args: Vec<PathBuf> = std::env::args_os().skip(1).map(PathBuf::from).collect();
    match args.split_first() {
        Some((cmd, rest)) if cmd == "build" && rest.len() >= 2 => build(&rest[0], &rest[1], &rest[2..]),
        Some((cmd, [image, args @ ..])) if cmd == "run" => run(image, args),
        _ => bail!("{USAGE}"),
    }
}

fn build(compiler: &Path, out: &Path, apps: &[PathBuf]) -> Result<()> {
    let mut inputs = vec![compiler.to_path_buf()];
    inputs.extend_from_slice(apps);
    // The input list, so adding or removing an app forces a rebuild.
    let manifest_path = out.with_extension("img.inputs");
    let manifest: String = inputs.iter().map(|p| format!("{}\n", p.display())).collect();
    let same_inputs = fs::read_to_string(&manifest_path).is_ok_and(|m| m == manifest);
    let mut timestamps = inputs.clone();
    timestamps.push(std::env::current_exe()?);
    if same_inputs && is_up_to_date(out, &timestamps)? {
        eprintln!("{} is up to date", out.display());
        return Ok(());
    }

    let mut files = Vec::new();
    let component = componentize(compiler)?;
    let engine = Engine::new(&squire_engine::config())?;
    let start = Instant::now();
    let cwasm = engine
        .precompile_component(&component)
        .context("precompiling the compiler")?;
    eprintln!(
        "precompiled the compiler ({} KiB) to {} ({} KiB) in {:.1?}",
        component.len() >> 10,
        squire_engine::TARGET,
        cwasm.len() >> 10,
        start.elapsed()
    );
    files.push(("compiler.cwasm".to_string(), cwasm));

    for app in apps {
        let name = app
            .file_name()
            .and_then(|n| n.to_str())
            .filter(|n| n.ends_with(".wasm"))
            .with_context(|| format!("{} is not a .wasm file", app.display()))?;
        files.push((format!("apps/{name}"), componentize(app)?));
    }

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
    fs::write(&manifest_path, manifest)?;
    eprintln!("wrote {} ({} files)", out.display(), files.len());
    Ok(())
}

/// Turn the core module at `path`, which carries its WIT world in a custom
/// section (as `wit-bindgen` puts it there), into a component.
fn componentize(path: &Path) -> Result<Vec<u8>> {
    let core = fs::read(path).with_context(|| format!("reading {}", path.display()))?;
    wit_component::ComponentEncoder::default()
        .module(&core)
        .and_then(|encoder| encoder.validate(true).encode())
        .map_err(|e| Error::msg(format!("turning {} into a component: {e:#}", path.display())))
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

/// Do what the kernel does at boot, on the host: run each app with `args`
/// after its name.
fn run(image: &Path, args: &[PathBuf]) -> Result<()> {
    let files = read_image(image)?;
    let engine = Engine::new(&squire_engine::config())?;
    let cwasm = files
        .get("compiler.cwasm")
        .context("the image has no compiler.cwasm")?;
    // SAFETY: the image came from `build` with this same Wasmtime and
    // configuration (deserializing checks both).
    let component = unsafe { Component::deserialize(&engine, cwasm)? };
    let mut store = Store::new(&engine, ());
    // The kernel's engine counts epochs, so compiled code checks them; with
    // no deadline callback, reaching the (zero) deadline would trap.
    store.epoch_deadline_callback(|_| Ok(UpdateDeadline::Continue(1)));
    let compiler = compiler::Compiler::instantiate(&mut store, &component, &Linker::new(&engine))?;

    let mut linker = Linker::<Console>::new(&engine);
    console::App::add_to_linker::<_, HasSelf<_>>(&mut linker, |console| console)?;
    for (path, wasm) in files.iter().filter(|(path, _)| path.starts_with("apps/")) {
        let start = Instant::now();
        let compiled = compiler
            .call_compile_component(&mut store, wasm)?
            .map_err(Error::msg)
            .with_context(|| format!("compiling {path}"))?;
        eprintln!("compiled {path} in {:.1?}", start.elapsed());
        // SAFETY: as above; this came from the compiler component.
        let component = unsafe { Component::deserialize(&engine, &compiled)? };
        let name = path.trim_start_matches("apps/").trim_end_matches(".wasm");
        let mut store = Store::new(&engine, Console { name: name.into() });
        store.epoch_deadline_callback(|_| Ok(UpdateDeadline::Continue(1)));
        let app = console::App::instantiate(&mut store, &component, &linker)?;
        let argv: Vec<String> = std::iter::once(name.to_string())
            .chain(args.iter().map(|arg| arg.to_string_lossy().into_owned()))
            .collect();
        app.call_run(&mut store, &argv)
            .with_context(|| format!("running {path}"))?
            .map_err(Error::msg)
            .with_context(|| format!("{path} failed"))?;
    }
    Ok(())
}

/// The host side of `squire:console/console`: print to stdout.
struct Console {
    name: String,
}

impl console::squire::console::console::Host for Console {
    fn print(&mut self, line: String) {
        // Like the kernel, show control characters escaped, so a line
        // cannot start a new one or drive the terminal.
        let line: String = line
            .chars()
            .map(|c| match c.is_control() {
                true => c.escape_debug().to_string(),
                false => c.to_string(),
            })
            .collect();
        println!("[{}] {line}", self.name);
    }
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
