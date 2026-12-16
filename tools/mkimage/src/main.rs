//! Builds the Squire boot image, the initrd the kernel boots with.
//!
//! The image is a tar archive holding:
//!
//! - `compiler.cwasm`: the compiler component (`components/compiler`),
//!   precompiled to Pulley bytecode. This is the one thing compiled on the
//!   host: it is how the device gets a compiler in the first place.
//! - `system/init.wasm`: init, the root component (`system/init`), which
//!   the kernel compiles on the device and starts.
//! - Whatever init reads: the composition graphs (`system/boot.graph`,
//!   `system/demos.graph`), and the components they name, such as
//!   `drivers/pl011.wasm` and `apps/hello.wasm`.
//!
//! ```text
//! squire-mkimage build <compiler.wasm> <boot.img> [PATH=FILE...]
//! squire-mkimage run <boot.img> [arg...]
//! ```
//!
//! `build` puts each `FILE` in the image at `PATH`. A `.wasm` file is a core
//! module as `cargo build` produces it, with its WIT world embedded by
//! `wit-bindgen`, and is turned into a component first. That is packaging,
//! not compilation: it stays WebAssembly. Other files go in as they are. It
//! does nothing if `boot.img` was built from the same arguments (kept in
//! `boot.img.inputs`) and is newer than all of the files and this tool.
//! `run` does on the host what the kernel does at boot, with the same code
//! (`squire-runtime`, on the `squire-sched` scheduler): compile init with
//! Pulley and start it with `arg...`. A thread advances the epoch 100 times
//! a second, as the kernel's timer does. It runs until every task is done,
//! which is never if init spawned something that loops forever (Ctrl-C
//! then). It is handy for debugging. The host has no devices to give
//! drivers, so `system/boot.graph` cannot start its serial driver or the
//! shell there; `run boot.img system/demos.graph` runs the demos.

use std::collections::BTreeMap;
use std::fmt;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::{Duration, Instant, SystemTime};
use wasmtime::Engine;
use wasmtime::error::Context;
use wasmtime::{Error, Result, bail};

const USAGE: &str = "usage: squire-mkimage build <compiler.wasm> <boot.img> [PATH=FILE...]
       squire-mkimage run <boot.img> [arg...]";

fn main() -> Result<()> {
    let args: Vec<PathBuf> = std::env::args_os().skip(1).map(PathBuf::from).collect();
    match args.split_first() {
        Some((cmd, [compiler, out, files @ ..])) if cmd == "build" => {
            let files = files.iter().map(|f| parse_file(f)).collect::<Result<Vec<_>>>()?;
            build(compiler, out, &files)
        }
        Some((cmd, [image, args @ ..])) if cmd == "run" => run(image, args),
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
    if !valid || path == "compiler.cwasm" {
        bail!("{path} cannot be a path in the boot image");
    }
    Ok((path.to_string(), PathBuf::from(file)))
}

fn build(compiler: &Path, out: &Path, inputs: &[(String, PathBuf)]) -> Result<()> {
    // The argument list, so adding or removing a file forces a rebuild.
    let manifest_path = out.with_extension("img.inputs");
    let mut manifest = format!("{}\n", compiler.display());
    for (path, file) in inputs {
        manifest += &format!("{path}={}\n", file.display());
    }
    let same_inputs = fs::read_to_string(&manifest_path).is_ok_and(|m| m == manifest);
    let mut timestamps: Vec<PathBuf> = vec![compiler.to_path_buf()];
    timestamps.extend(inputs.iter().map(|(_, file)| file.clone()));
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

    for (path, file) in inputs {
        if files.iter().any(|(p, _)| p == path) {
            bail!("{path} is in the image twice");
        }
        let data = match file.extension().is_some_and(|e| e == "wasm") {
            true => componentize(file)?,
            false => fs::read(file).with_context(|| format!("reading {}", file.display()))?,
        };
        files.push((path.clone(), data));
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

/// Do what the kernel does at boot, on the host: start init with `args`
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
    let options = squire_runtime::Options { args: &args };
    let engine = Engine::new(&squire_engine::config())?;
    let ticker = engine.weak();
    std::thread::spawn(move || {
        while let Some(engine) = ticker.upgrade() {
            engine.increment_epoch();
            drop(engine);
            std::thread::sleep(TICK);
        }
    });
    let mut scheduler = squire_sched::Scheduler::new(&Host);
    // SAFETY: the image came from `build` with this same Wasmtime and
    // configuration (deserializing checks both).
    let boot = unsafe { squire_runtime::boot(&engine, &Host, scheduler.handle(), &files, &options)? };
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
            "compiler.cwasm=x",
        ] {
            assert!(parse_file(Path::new(arg)).is_err(), "{arg}");
        }
    }
}
