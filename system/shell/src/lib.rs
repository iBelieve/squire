//! The shell: what typing at Squire's serial console reaches (milestone 8).
//!
//! A console app in the `squire:serial/terminal-app` world
//! (`wit/serial.wit`): besides the console, it imports a serial port, which
//! init's composition graph links to the PL011 driver component. The shell
//! reads what is typed through the driver, echoes it, edits the line
//! (backspace, Ctrl-U, Ctrl-C), and runs the line as a command when Enter
//! is pressed.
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
//! graph links to the shell (`squire:lang/repl`, see `repl.rs`). Its
//! `todo` command uses the to-do service, a component written in Squire
//! (`squire:todo/todos`, see `todo.rs`).
//!
//! It only knows a few commands for now; starting and stopping components
//! is milestone 8.

mod editor;
mod fetch;
mod repl;
mod todo;

wit_bindgen::generate!({
    path: [
        "../../wit/console.wit",
        "../../wit/hw.wit",
        "../../wit/virtio.wit",
        "../../wit/serial.wit",
        "../../wit/random.wit",
        "../../wit/clock.wit",
        "../../wit/net.wit",
        "../../wit/lang.wit",
        "../../wit/todo.wit",
        "../../wit/shell.wit",
    ],
    world: "squire:shell/shell",
    generate_all,
    // `run` is async in WIT; the shell waits only through the port, the
    // entropy driver and the language component, whose functions are not
    // async, so `run` is a plain function.
    sync: ["export:run"],
});

use editor::{Edit, Editor};
use repl::{Entered, Repl};
use squire::console::console::print;
use squire::random::entropy;
use squire::serial::port;

/// The prompt.
const PROMPT: &str = "squire> ";

/// How many reads in a row may fail before the shell gives up.
const MAX_FAILURES: u32 = 3;

struct Shell;

impl Guest for Shell {
    fn run(_args: Vec<String>) -> Result<(), String> {
        write("Squire shell. Type help for the commands.\r\n");
        write(PROMPT);
        let mut editor = Editor::default();
        // The REPL, while the `squire` command runs.
        let mut repl: Option<Repl> = None;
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
                    write(prompt(&repl));
                    continue;
                }
            };
            for byte in bytes {
                match editor.feed(byte) {
                    Edit::Nothing => {}
                    Edit::Echo(text) => write(&text),
                    Edit::Cancel => {
                        if let Some(repl) = &mut repl {
                            repl.cancel();
                        }
                        write(&format!("^C\r\n{}", prompt(&repl)));
                    }
                    Edit::Enter(line) => {
                        write("\r\n");
                        let lines = match &mut repl {
                            Some(session) => match session.enter(&line) {
                                Entered::Show(lines) => lines,
                                Entered::Quit(lines) => {
                                    repl = None;
                                    lines
                                }
                            },
                            None if line.split_whitespace().eq(["squire"]) => match Repl::open() {
                                Ok(session) => {
                                    repl = Some(session);
                                    vec![repl::GREETING.into()]
                                }
                                Err(e) => vec![format!("cannot start the Squire language: {e}")],
                            },
                            None if line.split_whitespace().next() == Some("todo") => todo::command(&line),
                            None => command(&line, &mut entropy::read, &mut fetch::get),
                        };
                        for out in lines {
                            write(&out);
                            write("\r\n");
                        }
                        write(prompt(&repl));
                    }
                }
            }
        }
    }
}

export!(Shell);

/// The prompt: the shell's, or the REPL's while it runs.
fn prompt(repl: &Option<Repl>) -> &'static str {
    match repl {
        Some(repl) => repl.prompt(),
        None => PROMPT,
    }
}

/// Send `text` to the terminal. If the port fails, say so on the console:
/// the next read finds out whether it is back.
fn write(text: &str) {
    if let Err(e) = port::write(text.as_bytes()) {
        print(&format!("cannot write to the serial port: {e}"));
    }
}

/// The most bytes `random` prints.
const MAX_RANDOM: u32 = 256;

/// Run the command `line`, for the lines it prints. `entropy` reads that
/// many bytes of entropy; `get` fetches a URL.
fn command(
    line: &str,
    entropy: &mut dyn FnMut(u32) -> Result<Vec<u8>, String>,
    get: &mut fetch::Get,
) -> Vec<String> {
    let mut words = line.split_whitespace();
    match words.next() {
        None => Vec::new(),
        Some("help") => [
            "commands:",
            "  help         this list",
            "  echo TEXT    print TEXT",
            "  random [N]   N random bytes from the entropy device (16; at most 256)",
            "  fetch URL    GET an https:// URL, if the shell was granted its host",
            "  squire       the Squire language's REPL (:quit to come back)",
            "  todo [add TEXT | done N]   the to-do list, a service written in Squire",
            "Ctrl-\\ makes the serial driver trap, to see it restarted.",
        ]
        .map(String::from)
        .to_vec(),
        Some("echo") => vec![words.collect::<Vec<_>>().join(" ")],
        Some("random") => {
            let len = match words.next().map(str::parse) {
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
        Some("fetch") => match (words.next(), words.next()) {
            (Some(url), None) => fetch::lines(url, get),
            _ => vec!["fetch takes one URL".into()],
        },
        Some(other) => vec![format!("unknown command: {other} (try help)")],
    }
}

#[cfg(test)]
mod tests {
    use super::command;

    /// Bytes counting up, as many as asked for.
    fn counting(len: u32) -> Result<Vec<u8>, String> {
        Ok((0..len).map(|i| i as u8).collect())
    }

    fn run(line: &str) -> Vec<String> {
        command(line, &mut counting, &mut |_| Err("no network in tests".into()))
    }

    #[test]
    fn commands_print_lines() {
        assert_eq!(run("  echo  hello   squire "), ["hello squire"]);
        assert_eq!(run("echo"), [""]);
        assert!(run("help")[0].starts_with("commands"));
        assert!(run("").is_empty());
        assert_eq!(run("ls -l"), ["unknown command: ls (try help)"]);
    }

    #[test]
    fn random_prints_hex_32_bytes_a_line() {
        assert_eq!(run("random 3"), ["000102"]);
        let lines = run("random 40");
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0].len(), 64);
        assert_eq!(lines[1], "2021222324252627");
        assert_eq!(run("random")[0].len(), 32);
        for bad in ["random 0", "random 257", "random x"] {
            assert_eq!(run(bad), ["random takes a count of 1 to 256"]);
        }
        let failing = |_| Err("rng trapped".to_string());
        let no_network = &mut |_: &str| Err("no network in tests".to_string());
        assert_eq!(
            command("random", &mut { failing }, no_network),
            ["no entropy: rng trapped"]
        );
    }
}
