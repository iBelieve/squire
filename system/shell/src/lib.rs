//! The shell: what typing at Squire's serial console reaches (milestone 8,
//! and the storage milestone).
//!
//! A console app in the `squire:shell/shell` world (`wit/shell.wit`):
//! besides the console, it imports a serial port, which init's composition
//! graph links to the PL011 driver component. The shell reads what is
//! typed through the driver, echoes it, edits the line (backspace, Ctrl-U,
//! Ctrl-C), and runs the line as a command when Enter is pressed.
//!
//! When the driver traps (Ctrl-\ makes it), the read in progress fails
//! with an error rather than a trap: the shell says so on the console and
//! carries on, and its next calls reach the driver the kernel restarted.
//! If the port keeps failing, the shell gives up.
//!
//! It also imports entropy (`squire:shell/shell` in `wit/shell.wit`),
//! which the graph links to the virtio-rng driver component, for its
//! `random` command (the virtio foundation milestone), and egress, for its
//! `fetch` command (the network milestone): it reaches the hosts its
//! egress instance was granted, and nothing else.
//!
//! Its `squire` command starts the Squire language's REPL, a component the
//! graph links to the shell (`squire:lang/repl`, see `repl.rs`), and
//! `squire build` compiles a Squire program in storage, through the same
//! component (`squire:lang/compiler`), to a component that `run` starts.
//!
//! For the storage milestone it imports the clock, for `uptime`; storage,
//! through the store component: the zones, and folder and file handles
//! from them; and the kernel's launcher, to compile components it reads
//! from storage and start, run and stop them while the system runs.
//!
//! For the taint and grants milestone it is the trusted console: init's
//! graph starts it `trusted`, so reading the user's files does not taint
//! it, and links it to the kernel's grants, so that the user can release
//! labeled data to hosts, see the audit log, label files and grant folders
//! to apps (`grants.rs`).
//!
//! What the shell starts gets only some of the shell's own capabilities:
//! the console, the clock and entropy, if it imports them. Nothing else:
//! no storage, no serial port, no launcher.
//!
//! The shell's place in storage is a stack of folder handles, starting at
//! the user's zone. A folder handle cannot name its parent, so `cd ..`
//! goes back to the handle below on the stack.

mod editor;
mod fetch;
mod grants;
mod repl;

wit_bindgen::generate!({
    path: [
        "../../wit/console.wit",
        "../../wit/clock.wit",
        "../../wit/hw.wit",
        "../../wit/virtio.wit",
        "../../wit/serial.wit",
        "../../wit/random.wit",
        "../../wit/taint.wit",
        "../../wit/net.wit",
        "../../wit/lang.wit",
        "../../wit/block.wit",
        "../../wit/storage.wit",
        "../../wit/launch.wit",
        "../../wit/shell.wit",
    ],
    world: "squire:shell/shell",
    generate_all,
    // `run` is async in WIT; the shell waits only through functions that
    // are not async (the port, the drivers, the language component, the
    // store and the launcher), so `run` is a plain function.
    sync: ["export:run"],
});

use editor::{Edit, Editor};
use repl::{Entered, Repl};
use squire::clock::clock;
use squire::console::console::print;
use squire::lang::compiler;
use squire::launch::launcher::{self, Component, Instance};
use squire::random::entropy;
use squire::serial::port;
use squire::storage::files::{File, Folder, Kind};
use squire::storage::zones;

/// The prompt, after the folder's name.
const PROMPT: &str = "> ";

/// The prompt when there is no storage.
const NO_STORAGE_PROMPT: &str = "squire> ";

/// How many reads in a row may fail before the shell gives up.
const MAX_FAILURES: u32 = 3;

/// The interfaces the shell passes on to what it starts, when they import
/// them.
const GIVES: [&str; 3] = [
    "squire:console/console@0.1.0",
    "squire:clock/clock@0.1.0",
    "squire:random/entropy@0.1.0",
];

/// The commands that use the shell's folder: when one fails, the store may
/// have restarted.
const STORAGE_COMMANDS: [&str; 15] = [
    "ls", "cd", "cat", "write", "mkdir", "rm", "mv", "versions", "revert", "run", "spawn", "zone", "squire",
    "label", "labels",
];

/// The most bytes `cat` prints.
const MAX_CAT: usize = 4096;

struct Shell;

/// What the shell keeps between commands.
#[derive(Default)]
struct State {
    /// The folder it is in, on top of the folders it came through, with
    /// their names: the first is a zone. The names are kept so that the
    /// prompt needs no call to the store, which may have restarted.
    folders: Vec<(Folder, String)>,
    /// What it spawned, to stop.
    spawned: Vec<Instance>,
    /// The REPL, while the `squire` command runs.
    repl: Option<Repl>,
}

impl Guest for Shell {
    fn run(_args: Vec<String>) -> Result<(), String> {
        write("Squire shell. Type help for the commands.\r\n");
        let mut state = State::default();
        if let Err(e) = state.go_to_zone("user", None) {
            print(&format!("no storage: {e}"));
        }
        write(&state.prompt());
        let mut editor = Editor::default();
        let mut failures = 0;
        loop {
            let bytes = match port::read() {
                Ok(bytes) => {
                    failures = 0;
                    bytes
                }
                Err(e) => {
                    failures += 1;
                    if failures >= MAX_FAILURES {
                        return Err(format!("the serial port failed {failures} times in a row: {e}"));
                    }
                    print(&format!("lost the serial port, trying again: {e}"));
                    editor = Editor::default();
                    // The console's line put the cursor on a line of its own.
                    write(&state.prompt());
                    continue;
                }
            };
            // What to send to the terminal, gathered into as few writes as
            // can be: each call to the driver waits its turn for the CPU.
            let mut out = String::new();
            for byte in bytes {
                match editor.feed(byte) {
                    Edit::Nothing => {}
                    Edit::Echo(text) => out += &text,
                    Edit::Cancel => {
                        if let Some(repl) = &mut state.repl {
                            repl.cancel();
                        }
                        out += &format!("^C\r\n{}", state.prompt());
                    }
                    Edit::Enter(line) => {
                        // The line as typed shows before the command runs.
                        out += "\r\n";
                        write(&core::mem::take(&mut out));
                        for line in state.enter(&line) {
                            out += &line;
                            out += "\r\n";
                        }
                        out += &state.prompt();
                    }
                }
            }
            if !out.is_empty() {
                write(&out);
            }
        }
    }
}

export!(Shell);

/// Send `text` to the terminal. If the port fails, say so on the console:
/// the next read finds out whether it is back.
fn write(text: &str) {
    if let Err(e) = port::write(text.as_bytes()) {
        print(&format!("cannot write to the serial port: {e}"));
    }
}

/// The help text.
const HELP: [&str; 36] = [
    "commands:",
    "  help              this list",
    "  echo TEXT         print TEXT",
    "  random [N]        N random bytes from the entropy device (16; at most 256)",
    "  fetch URL         GET an https:// URL, if the shell was granted its host",
    "  squire            the Squire language's REPL (:quit to come back)",
    "  squire build FILE.sq [OUT.wasm]   compile a Squire program, for run",
    "  uptime            time since boot",
    "storage (paths are relative to the folder you are in):",
    "  ls [PATH]         what is in a folder",
    "  cd [PATH | ..]    go into a folder, back out of one, or to the zone's top",
    "  zone user|system|app NAME   go to a zone",
    "  cat FILE          print a file",
    "  write FILE TEXT   save TEXT as FILE's newest version",
    "  mkdir PATH        make a folder",
    "  rm PATH           remove a file or empty folder",
    "  mv FILE NEWPATH   move a file",
    "  versions FILE     a file's versions and labels",
    "  revert FILE N     make version N the newest again",
    "  labels PATH       a file's or folder's labels",
    "  label PATH LABEL  add a label (a folder's go to the files made in it)",
    "labels and grants (reading labeled data taints a component):",
    "  taint NAME        the labels an instance holds",
    "  grant APP LABEL HOST [once]   let APP send data labeled LABEL to HOST",
    "  revoke N          take back grant N",
    "  grants            the grants in force, and folders granted to apps",
    "  audit             what labeled data went where, or was refused",
    "  grant-folder APP PATH   give APP a folder of your files, by its name",
    "  revoke-folder APP NAME  take it back",
    "components:",
    "  ps                the instances alive",
    "  run FILE [ARGS]   compile the component FILE, run it, and wait",
    "  spawn FILE [ARGS] the same, without waiting",
    "  stop NAME         stop an instance you spawned",
    "What you start gets the console, the clock and entropy, if it wants them.",
    "Ctrl-\\ makes the serial driver trap, to see it restarted.",
];

impl State {
    /// The prompt: the REPL's while it runs, or the folder the shell is in.
    fn prompt(&self) -> String {
        if let Some(repl) = &self.repl {
            return repl.prompt().into();
        }
        if self.folders.is_empty() {
            return NO_STORAGE_PROMPT.into();
        }
        let path: Vec<&str> = self.folders.iter().map(|(_, name)| name.as_str()).collect();
        format!("{}{PROMPT}", path.join("/"))
    }

    /// Take the line `line`: for the REPL while it runs, else a command.
    fn enter(&mut self, line: &str) -> Vec<String> {
        if let Some(session) = &mut self.repl {
            return match session.enter(line) {
                Entered::Show(lines) => lines,
                Entered::Quit(lines) => {
                    self.repl = None;
                    lines
                }
            };
        }
        if line.split_whitespace().eq(["squire"]) {
            return match Repl::open() {
                Ok(session) => {
                    self.repl = Some(session);
                    vec![repl::GREETING.into()]
                }
                Err(e) => vec![format!("cannot start the Squire language: {e}")],
            };
        }
        self.command(line)
    }

    /// Run the command `line`, for the lines it prints.
    fn command(&mut self, line: &str) -> Vec<String> {
        let words: Vec<&str> = line.split_whitespace().collect();
        let Some((&verb, args)) = words.split_first() else {
            return Vec::new();
        };
        let result = match verb {
            "help" => Ok(HELP.map(String::from).to_vec()),
            "echo" => Ok(vec![args.join(" ")]),
            "random" => Ok(random(args.first().copied(), &mut entropy::read)),
            "fetch" => match args {
                [url] => Ok(fetch::lines(url, &mut fetch::get)),
                _ => Ok(vec!["fetch takes one URL".into()]),
            },
            "uptime" => Ok(vec![uptime(clock::now())]),
            "ls" => self.ls(args),
            "cd" => self.cd(args).map(|()| Vec::new()),
            "zone" => match args {
                [zone] => self.go_to_zone(zone, None),
                [zone, name] => self.go_to_zone(zone, Some(name)),
                _ => Err("zone takes user, system, or app and a name".into()),
            }
            .map(|()| Vec::new()),
            "cat" => self.cat(args),
            "write" => self.write(args),
            "mkdir" => one(args, "mkdir takes a path")
                .and_then(|path| self.here()?.create_folder(path))
                .map(|_| Vec::new()),
            "rm" => one(args, "rm takes a path")
                .and_then(|path| self.here()?.remove(path))
                .map(|()| Vec::new()),
            "mv" => match args {
                [from, to] => self.here().and_then(|f| f.rename(from, to)).map(|()| Vec::new()),
                _ => Err("mv takes a file and its new path".into()),
            },
            "versions" => self.versions(args),
            "revert" => self.revert(args),
            "labels" => self.here().and_then(|here| grants::labels(here, args)),
            "label" => self.here().and_then(|here| grants::label(here, args)),
            "taint" => grants::taint(args),
            "grant" => grants::grant(args),
            "revoke" => grants::revoke(args),
            "grants" => grants::list(),
            "audit" => Ok(grants::audit()),
            "grant-folder" => grants::grant_folder(args),
            "revoke-folder" => grants::revoke_folder(args),
            "ps" => {
                self.forget_done();
                Ok(ps(&launcher::instances()))
            }
            "run" => self.start(args, false),
            "spawn" => self.start(args, true),
            "stop" => self.stop(args),
            "squire" => match args {
                ["build", source] => self.build(source, &wasm_name(source)),
                ["build", source, out] => self.build(source, out),
                _ => Err("squire takes nothing (for the REPL), or build FILE.sq [OUT.wasm]".into()),
            },
            other => return vec![format!("unknown command: {other} (try help)")],
        };
        match result {
            Ok(lines) => lines,
            Err(e) => {
                // A compile error can take more than one line.
                let mut lines: Vec<String> = format!("{verb}: {e}").lines().map(String::from).collect();
                if STORAGE_COMMANDS.contains(&verb) {
                    lines.extend(self.check_storage());
                }
                lines
            }
        }
    }

    /// The folder the shell is in.
    fn here(&self) -> Result<&Folder, String> {
        self.folders
            .last()
            .map(|(folder, _)| folder)
            .ok_or_else(|| "there is no storage".to_string())
    }

    fn go_to_zone(&mut self, zone: &str, name: Option<&str>) -> Result<(), String> {
        let folder = match (zone, name) {
            ("user", None) => zones::user()?,
            ("system", None) => zones::system()?,
            ("app", Some(name)) => zones::app(name)?,
            _ => return Err("the zones are user, system, and app NAME".into()),
        };
        let name = folder.name()?;
        self.folders = vec![(folder, name)];
        Ok(())
    }

    /// After a storage command failed: if the store restarted, its handles
    /// are gone, so go back to the user's zone (or try to, if there was no
    /// storage). The line to print about it, if anything changed.
    fn check_storage(&mut self) -> Option<String> {
        if let Some((folder, _)) = self.folders.last()
            && folder.entries().is_ok()
        {
            return None;
        }
        let had = !self.folders.is_empty();
        match self.go_to_zone("user", None) {
            Ok(()) => Some(format!(
                "{}: back in {}",
                match had {
                    true => "the store restarted",
                    false => "found the storage",
                },
                self.folders[0].1
            )),
            Err(e) if had => {
                self.folders.clear();
                Some(format!("lost the storage: {e}"))
            }
            Err(_) => None,
        }
    }

    fn ls(&self, args: &[&str]) -> Result<Vec<String>, String> {
        let entries = match args {
            [] => self.here()?.entries()?,
            [path] => self.here()?.open_folder(path)?.entries()?,
            _ => return Err("ls takes at most one path".into()),
        };
        Ok(entries
            .into_iter()
            .map(|e| match e.kind {
                Kind::Folder => format!("{}/", e.name),
                Kind::File(info) => format!("{:<24} {:>9} bytes  v{}", e.name, info.size, info.versions),
            })
            .collect())
    }

    fn cd(&mut self, args: &[&str]) -> Result<(), String> {
        match args {
            [] => self.folders.truncate(1),
            [".."] if self.folders.len() > 1 => {
                self.folders.pop();
            }
            [".."] => return Err("this is the top of the zone".into()),
            [path] => {
                let folder = self.here()?.open_folder(path)?;
                let name = folder.name()?;
                self.folders.push((folder, name));
            }
            _ => return Err("cd takes at most one path".into()),
        }
        Ok(())
    }

    fn cat(&self, args: &[&str]) -> Result<Vec<String>, String> {
        let file = self.here()?.open_file(one(args, "cat takes a file")?, false)?;
        Ok(text_lines(&file.read()?))
    }

    fn write(&self, args: &[&str]) -> Result<Vec<String>, String> {
        let [path, text @ ..] = args else {
            return Err("write takes a file and its text".into());
        };
        let file = self.here()?.open_file(path, true)?;
        let version = file.write(text.join(" ").as_bytes())?;
        Ok(vec![format!("saved {} version {version}", name_of(&file, path))])
    }

    fn versions(&self, args: &[&str]) -> Result<Vec<String>, String> {
        let file = self
            .here()?
            .open_file(one(args, "versions takes a file")?, false)?;
        let mut lines = vec![format!("labels: {}", file.labels()?.join(", "))];
        for v in file.versions()? {
            lines.push(format!("v{:<4} {:>9} bytes  {}", v.number, v.size, &v.hash[..16]));
        }
        Ok(lines)
    }

    fn revert(&self, args: &[&str]) -> Result<Vec<String>, String> {
        let [path, n] = args else {
            return Err("revert takes a file and a version number".into());
        };
        let n = n.parse().map_err(|_| format!("not a version number: {n}"))?;
        let file = self.here()?.open_file(path, false)?;
        let version = file.revert(n)?;
        Ok(vec![format!(
            "{} version {version} is version {n} again",
            name_of(&file, path)
        )])
    }

    /// Drop the handles of spawned instances whose `run` is over, which
    /// is all that keeps them (and their memory).
    fn forget_done(&mut self) {
        self.spawned.retain(|i| !i.done());
    }

    /// Compile the component in a file, start it, and run it, waiting for
    /// it unless `spawn`.
    fn start(&mut self, args: &[&str], spawn: bool) -> Result<Vec<String>, String> {
        self.forget_done();
        let Some((&path, rest)) = args.split_first() else {
            return Err("give it a component's file".into());
        };
        let file = self.here()?.open_file(path, false)?;
        let wasm = file.read()?;
        let start = clock::now();
        let file_name = name_of(&file, path);
        let component = Component::compile(&file_name, &wasm)?;
        let links = links_for(&component.imports())?;
        let taken: Vec<String> = launcher::instances().into_iter().map(|i| i.name).collect();
        let name = instance_name(&file_name, &taken);
        let instance = Instance::start(&name, &component, &links)?;
        let mut lines = vec![format!(
            "started {name} in {} ms ({})",
            (clock::now() - start) / 1_000_000,
            match links.is_empty() {
                true => "no links".to_string(),
                false => links.iter().map(|l| short(l)).collect::<Vec<_>>().join(", "),
            }
        )];
        let mut argv = vec![name.clone()];
        argv.extend(rest.iter().map(ToString::to_string));
        if spawn {
            instance.spawn(&argv)?;
            lines.push(format!("{name} runs in the background: stop {name} stops it"));
            self.spawned.push(instance);
        } else {
            let result = instance.run(&argv);
            lines.push(match result {
                Ok(()) => format!("{name} finished"),
                Err(e) => format!("{name} failed: {e}"),
            });
        }
        Ok(lines)
    }

    /// Compile the Squire program in the file `source` to a component, and
    /// save it as the file `out`.
    fn build(&self, source: &str, out: &str) -> Result<Vec<String>, String> {
        let here = self.here()?;
        let file = here.open_file(source, false)?;
        let text = String::from_utf8(file.read()?).map_err(|_| format!("{source} is not UTF-8 text"))?;
        let start = clock::now();
        let wasm = compiler::build(&text)?;
        let ms = (clock::now() - start) / 1_000_000;
        let file = here.open_file(out, true)?;
        let version = file.write(&wasm)?;
        Ok(vec![format!(
            "built {} version {version} ({} KiB) in {ms} ms: run {out} runs it",
            name_of(&file, out),
            wasm.len().div_ceil(1024)
        )])
    }

    fn stop(&mut self, args: &[&str]) -> Result<Vec<String>, String> {
        let name = one(args, "stop takes an instance's name")?;
        self.forget_done();
        let Some(i) = self.spawned.iter().position(|i| i.name() == name) else {
            return Err(format!("you spawned no {name} that still runs"));
        };
        let instance = self.spawned.remove(i);
        instance.stop();
        Ok(vec![format!(
            "stopping {name}: it stops at the next timer tick it runs in"
        )])
    }
}

/// `file`'s name, or the last name in `path`, which opened it.
fn name_of(file: &File, path: &str) -> String {
    file.name()
        .unwrap_or_else(|_| path.rsplit('/').next().unwrap_or(path).into())
}

/// The one argument in `args`, or the error `usage`.
fn one<'a>(args: &[&'a str], usage: &str) -> Result<&'a str, String> {
    match args {
        [arg] => Ok(arg),
        _ => Err(usage.into()),
    }
}

/// `fib.wasm` for `fib.sq`, and `notes.wasm` for `notes`: where `squire
/// build` saves the component, unless told.
fn wasm_name(source: &str) -> String {
    format!("{}.wasm", source.strip_suffix(".sq").unwrap_or(source))
}

/// The links to give a component with `imports`: those of [`GIVES`] it
/// imports. An error names what else it wants.
fn links_for(imports: &[String]) -> Result<Vec<String>, String> {
    let others: Vec<&str> = imports
        .iter()
        .filter(|i| !GIVES.contains(&i.as_str()))
        .map(|i| short(i))
        .collect();
    if !others.is_empty() {
        return Err(format!(
            "it wants {}, and the shell gives only the console, the clock and entropy",
            others.join(", ")
        ));
    }
    Ok(imports.to_vec())
}

/// `console` for `squire:console/console@0.1.0`.
fn short(interface: &str) -> &str {
    let name = interface.rsplit('/').next().unwrap_or(interface);
    name.split('@').next().unwrap_or(name)
}

/// A name for an instance of the component in `file`, not among `taken`:
/// `hello` for `hello.wasm`, or `hello-2` and so on.
fn instance_name(file: &str, taken: &[String]) -> String {
    let base: String = file
        .strip_suffix(".wasm")
        .unwrap_or(file)
        .chars()
        .map(
            |c| match c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') {
                true => c,
                false => '_',
            },
        )
        .take(48)
        .collect();
    let base = if base.is_empty() { "component".into() } else { base };
    (1..)
        .map(|n| match n {
            1 => base.clone(),
            n => format!("{base}-{n}"),
        })
        .find(|name| !taken.contains(name))
        .expect("some name is free")
}

/// `ps`'s lines.
fn ps(instances: &[launcher::InstanceInfo]) -> Vec<String> {
    let mut lines = vec![format!("{:<24} {:<16} {}", "NAME", "COMPONENT", "")];
    for i in instances {
        let mut notes = Vec::new();
        if i.spawned {
            notes.push("running");
        }
        if i.mine {
            notes.push("started here");
        }
        lines.push(format!("{:<24} {:<16} {}", i.name, i.component, notes.join(", ")));
    }
    lines
}

/// `uptime`'s line, for `now` nanoseconds.
fn uptime(now: u64) -> String {
    let seconds = now / 1_000_000_000;
    format!(
        "up {}:{:02}:{:02}",
        seconds / 3600,
        seconds / 60 % 60,
        seconds % 60
    )
}

/// A file's contents as lines of text: invalid UTF-8 shown as U+FFFD, at
/// most [`MAX_CAT`] bytes.
fn text_lines(data: &[u8]) -> Vec<String> {
    let shown = &data[..data.len().min(MAX_CAT)];
    let mut lines: Vec<String> = String::from_utf8_lossy(shown).lines().map(String::from).collect();
    if data.len() > MAX_CAT {
        lines.push(format!("({} more bytes)", data.len() - MAX_CAT));
    }
    lines
}

/// The most bytes `random` prints.
const MAX_RANDOM: u32 = 256;

/// `random`'s lines, for the count `arg`, reading entropy with `entropy`.
fn random(arg: Option<&str>, entropy: &mut dyn FnMut(u32) -> Result<Vec<u8>, String>) -> Vec<String> {
    let len = match arg.map(str::parse) {
        None => 16,
        Some(Ok(n @ 1..=MAX_RANDOM)) => n,
        Some(_) => return vec![format!("random takes a count of 1 to {MAX_RANDOM}")],
    };
    match entropy(len) {
        Ok(bytes) => bytes
            .chunks(32)
            .map(|line| line.iter().map(|b| format!("{b:02x}")).collect())
            .collect(),
        Err(e) => vec![format!("no entropy: {e}")],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Bytes counting up, as many as asked for.
    fn counting(len: u32) -> Result<Vec<u8>, String> {
        Ok((0..len).map(|i| i as u8).collect())
    }

    #[test]
    fn random_prints_hex_32_bytes_a_line() {
        assert_eq!(random(Some("3"), &mut counting), ["000102"]);
        let lines = random(Some("40"), &mut counting);
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0].len(), 64);
        assert_eq!(lines[1], "2021222324252627");
        assert_eq!(random(None, &mut counting)[0].len(), 32);
        for bad in ["0", "257", "x"] {
            assert_eq!(
                random(Some(bad), &mut counting),
                ["random takes a count of 1 to 256"]
            );
        }
        let failing = |_| Err("rng trapped".to_string());
        assert_eq!(random(None, &mut { failing }), ["no entropy: rng trapped"]);
    }

    #[test]
    fn components_get_only_what_the_shell_gives() {
        let imports = |names: &[&str]| names.iter().map(ToString::to_string).collect::<Vec<_>>();
        let console = imports(&["squire:console/console@0.1.0"]);
        assert_eq!(links_for(&console), Ok(console.clone()));
        assert_eq!(links_for(&[]), Ok(vec![]));
        let greedy = imports(&[
            "squire:console/console@0.1.0",
            "squire:storage/zones@0.1.0",
            "squire:serial/port@0.1.0",
        ]);
        assert_eq!(
            links_for(&greedy),
            Err("it wants zones, port, and the shell gives only the console, the clock and entropy".into())
        );
    }

    #[test]
    fn instance_names_are_free_and_plain() {
        let taken = ["hello".to_string(), "hello-2".to_string()];
        assert_eq!(instance_name("hello.wasm", &[]), "hello");
        assert_eq!(instance_name("hello.wasm", &taken), "hello-3");
        assert_eq!(instance_name("my app!.wasm", &[]), "my_app_");
        assert_eq!(instance_name(".wasm", &[]), "component");
    }

    #[test]
    fn small_helpers() {
        assert_eq!(uptime(3_725_000_000_000), "up 1:02:05");
        assert_eq!(short("squire:storage/files@0.1.0"), "files");
        assert_eq!(text_lines(b"a\nb\xff\n"), ["a", "b\u{fffd}"]);
        let long = text_lines(&[b'x'; MAX_CAT + 10]);
        assert_eq!(long.last().unwrap(), "(10 more bytes)");
        assert_eq!(one(&["a"], "usage"), Ok("a"));
        assert_eq!(one(&[], "usage"), Err("usage".into()));
        assert_eq!(wasm_name("fib.sq"), "fib.wasm");
        assert_eq!(wasm_name("dir/notes"), "dir/notes.wasm");
    }
}
