//! Builds the Squire boot image, the initrd the kernel boots with.
//!
//! The image is a tar archive holding:
//!
//! - `compiler.cwasm`: the compiler component (`components/compiler`),
//!   precompiled to Pulley bytecode. This is the one thing compiled on the
//!   host: it is how the device gets a compiler in the first place.
//! - `apps/*.wasm`: WebAssembly modules, as they are. The kernel compiles
//!   them on the device with the compiler component and runs them.
//!
//! ```text
//! squire-mkimage build <compiler.wasm> <boot.img> [app.wasm...]
//! squire-mkimage run <boot.img>
//! ```
//!
//! `build` takes the compiler as the core module `cargo build` produces and
//! turns it into a component first. It does nothing if `boot.img` was built
//! from the same list of inputs (kept in `boot.img.inputs`) and is newer than
//! all of them and this tool. `run` does on the host what the kernel does
//! at boot (Pulley, compile, run), which is handy for debugging.

use std::collections::BTreeMap;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::{Instant, SystemTime};
use wasmtime::component::{Component, Linker as ComponentLinker};
use wasmtime::error::Context;
use wasmtime::{Caller, Engine, Extern, Linker, Module, Store, UpdateDeadline};
use wasmtime::{Error, Result, bail};

wasmtime::component::bindgen!({ path: "../../wit/compiler.wit" });

const USAGE: &str = "usage: squire-mkimage build <compiler.wasm> <boot.img> [app.wasm...]
       squire-mkimage run <boot.img>";

fn main() -> Result<()> {
    let args: Vec<PathBuf> = std::env::args_os().skip(1).map(PathBuf::from).collect();
    match args.split_first() {
        Some((cmd, rest)) if cmd == "build" && rest.len() >= 2 => build(&rest[0], &rest[1], &rest[2..]),
        Some((cmd, [image])) if cmd == "run" => run(image),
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
    let core = fs::read(compiler).with_context(|| format!("reading {}", compiler.display()))?;
    let component = wit_component::ComponentEncoder::default()
        .module(&core)
        .and_then(|encoder| encoder.validate(true).encode())
        .map_err(|e| Error::msg(format!("turning the compiler into a component: {e:#}")))?;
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
        let wasm = fs::read(app).with_context(|| format!("reading {}", app.display()))?;
        files.push((format!("apps/{name}"), wasm));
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

/// Do what the kernel does at boot, on the host.
fn run(image: &Path) -> Result<()> {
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
    let compiler = Compiler::instantiate(&mut store, &component, &ComponentLinker::new(&engine))?;

    for (path, wasm) in files.iter().filter(|(path, _)| path.starts_with("apps/")) {
        let start = Instant::now();
        let compiled = compiler
            .call_compile(&mut store, wasm)?
            .map_err(Error::msg)
            .with_context(|| format!("compiling {path}"))?;
        eprintln!("compiled {path} in {:.1?}", start.elapsed());
        // SAFETY: as above; this came from the compiler component.
        let module = unsafe { Module::deserialize(&engine, &compiled)? };
        let mut linker = Linker::new(&engine);
        linker.func_wrap("squire", "log", log)?;
        let mut store = Store::new(&engine, ());
        store.epoch_deadline_callback(|_| Ok(UpdateDeadline::Continue(1)));
        let instance = linker.instantiate(&mut store, &module)?;
        instance
            .get_typed_func::<(), ()>(&mut store, "run")?
            .call(&mut store, ())
            .with_context(|| format!("running {path}"))?;
    }
    Ok(())
}

fn log(mut caller: Caller<'_, ()>, ptr: u32, len: u32) -> Result<()> {
    let Some(Extern::Memory(memory)) = caller.get_export("memory") else {
        bail!("squire.log: the module exports no memory");
    };
    let mut buf = vec![0; len as usize];
    memory.read(&caller, ptr as usize, &mut buf)?;
    println!("{}", String::from_utf8_lossy(&buf));
    Ok(())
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
