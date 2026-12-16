//! Builds the Squire boot image, the initrd the kernel boots with.
//!
//! The image is a tar archive holding:
//!
//! - `compiler.cwasm`: the compiler component (`components/compiler`),
//!   precompiled to Pulley bytecode. This is the one thing compiled on the
//!   host: it is how the device gets a compiler in the first place.
//! - `services/*.wasm`: components that export interfaces for apps to use
//!   (`pong`, in `wit/ping.wit`).
//! - `apps/*.wasm`: apps, as WebAssembly components in the `squire:console`
//!   world (`wit/console.wit`), which may also import what services export.
//!   The kernel compiles them and the services on the device with the
//!   compiler component, links them and runs them.
//!
//! ```text
//! squire-mkimage build <compiler.wasm> <boot.img> [app.wasm...] [--services service.wasm...]
//! squire-mkimage run <boot.img> [arg...]
//! ```
//!
//! `build` takes the compiler, the apps and the services as the core modules
//! `cargo build` produces, with their WIT embedded by `wit-bindgen`, and
//! turns them into components first. That is packaging, not compilation:
//! they stay WebAssembly. It does nothing if `boot.img` was built from the
//! same list of inputs (kept in `boot.img.inputs`) and is newer than all of
//! them and this tool. `run` does on the host what the kernel does at boot,
//! with the same code (`squire-runtime`): Pulley, compile, link, run each
//! app with `arg...` and time calls between components (as many of each as
//! `SQUIRE_BENCH_ITERATIONS` says, default 1000). It is handy for debugging.

use std::collections::BTreeMap;
use std::fmt;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::{Instant, SystemTime};
use wasmtime::Engine;
use wasmtime::error::Context;
use wasmtime::{Error, Result, bail};

const USAGE: &str =
    "usage: squire-mkimage build <compiler.wasm> <boot.img> [app.wasm...] [--services service.wasm...]
       squire-mkimage run <boot.img> [arg...]";

fn main() -> Result<()> {
    let args: Vec<PathBuf> = std::env::args_os().skip(1).map(PathBuf::from).collect();
    match args.split_first() {
        Some((cmd, rest)) if cmd == "build" && rest.len() >= 2 => {
            let (apps, services) = split_services(&rest[2..]);
            build(&rest[0], &rest[1], apps, services)
        }
        Some((cmd, [image, args @ ..])) if cmd == "run" => run(image, args),
        _ => bail!("{USAGE}"),
    }
}

/// Split `build`'s file arguments into apps and the services after
/// `--services`.
fn split_services(files: &[PathBuf]) -> (&[PathBuf], &[PathBuf]) {
    match files.iter().position(|f| f == "--services") {
        Some(i) => (&files[..i], &files[i + 1..]),
        None => (files, &[]),
    }
}

fn build(compiler: &Path, out: &Path, apps: &[PathBuf], services: &[PathBuf]) -> Result<()> {
    let mut inputs = vec![compiler.to_path_buf()];
    inputs.extend_from_slice(apps);
    inputs.push("--services".into());
    inputs.extend_from_slice(services);
    // The input list, so adding or removing an app forces a rebuild.
    let manifest_path = out.with_extension("img.inputs");
    let manifest: String = inputs.iter().map(|p| format!("{}\n", p.display())).collect();
    let same_inputs = fs::read_to_string(&manifest_path).is_ok_and(|m| m == manifest);
    let mut timestamps: Vec<PathBuf> = inputs.iter().filter(|p| *p != "--services").cloned().collect();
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

    for (dir, paths) in [("services", services), ("apps", apps)] {
        for path in paths {
            let name = path
                .file_name()
                .and_then(|n| n.to_str())
                .filter(|n| n.ends_with(".wasm"))
                .with_context(|| format!("{} is not a .wasm file", path.display()))?;
            files.push((format!("{dir}/{name}"), componentize(path)?));
        }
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
    let files: Vec<squire_runtime::File<'_>> = files
        .iter()
        .map(|(name, data)| squire_runtime::File { name, data })
        .collect();
    let args: Vec<String> = args
        .iter()
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let bench_iterations = match std::env::var("SQUIRE_BENCH_ITERATIONS") {
        Ok(n) => n.parse::<u32>().context("SQUIRE_BENCH_ITERATIONS")?,
        Err(_) => 1000,
    };
    let options = squire_runtime::Options {
        args: &args,
        bench_iterations,
    };
    let engine = Engine::new(&squire_engine::config())?;
    // SAFETY: the image came from `build` with this same Wasmtime and
    // configuration (deserializing checks both).
    unsafe { squire_runtime::run_boot_image(&engine, &Host, &files, &options) }
}

/// The terminal and the host's clock, for the runtime.
struct Host;

impl squire_runtime::Platform for Host {
    fn log(&self, line: fmt::Arguments<'_>) {
        println!("{line}");
    }

    fn guest_line(&self, name: &str, line: &str) {
        println!("[{name}] {}", escape(line));
    }

    fn report(&self, prefix: &str, text: &str) {
        let mut lines = text.lines();
        println!("{prefix}{}", escape(lines.next().unwrap_or("")));
        for line in lines {
            println!("    {}", escape(line));
        }
    }

    fn now_ns(&self) -> u64 {
        static START: OnceLock<Instant> = OnceLock::new();
        START.get_or_init(Instant::now).elapsed().as_nanos() as u64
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
    use super::split_services;
    use std::path::PathBuf;

    fn paths(names: &[&str]) -> Vec<PathBuf> {
        names.iter().map(PathBuf::from).collect()
    }

    #[test]
    fn services_follow_the_flag() {
        let files = paths(&["a.wasm", "b.wasm", "--services", "s.wasm"]);
        let (apps, services) = split_services(&files);
        assert_eq!(apps, paths(&["a.wasm", "b.wasm"]));
        assert_eq!(services, paths(&["s.wasm"]));
    }

    #[test]
    fn without_the_flag_everything_is_an_app() {
        let files = paths(&["a.wasm"]);
        assert_eq!(split_services(&files), (&files[..], &[][..]));
        let (apps, services) = split_services(&[]);
        assert!(apps.is_empty() && services.is_empty());
    }
}
