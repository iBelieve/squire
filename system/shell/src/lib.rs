//! The shell: what typing at Squire's serial console reaches (milestone 7).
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
//! It only knows a few commands for now; starting and stopping components
//! is milestone 8.

mod editor;

wit_bindgen::generate!({
    path: ["../../wit/console.wit", "../../wit/hw.wit", "../../wit/serial.wit"],
    world: "squire:serial/terminal-app",
    generate_all,
    // `run` is async in WIT; the shell waits only through the port, whose
    // functions are not async, so `run` is a plain function.
    sync: ["export:run"],
});

use editor::{Edit, Editor};
use squire::console::console::print;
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
                    write(PROMPT);
                    continue;
                }
            };
            for byte in bytes {
                match editor.feed(byte) {
                    Edit::Nothing => {}
                    Edit::Echo(text) => write(&text),
                    Edit::Cancel => write(&format!("^C\r\n{PROMPT}")),
                    Edit::Enter(line) => {
                        write("\r\n");
                        for out in command(&line) {
                            write(&out);
                            write("\r\n");
                        }
                        write(PROMPT);
                    }
                }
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

/// Run the command `line`, for the lines it prints.
fn command(line: &str) -> Vec<String> {
    let mut words = line.split_whitespace();
    match words.next() {
        None => Vec::new(),
        Some("help") => [
            "commands:",
            "  help         this list",
            "  echo TEXT    print TEXT",
            "Ctrl-\\ makes the serial driver trap, to see it restarted.",
        ]
        .map(String::from)
        .to_vec(),
        Some("echo") => vec![words.collect::<Vec<_>>().join(" ")],
        Some(other) => vec![format!("unknown command: {other} (try help)")],
    }
}

#[cfg(test)]
mod tests {
    use super::command;

    #[test]
    fn commands_print_lines() {
        assert_eq!(command("  echo  hello   squire "), ["hello squire"]);
        assert_eq!(command("echo"), [""]);
        assert!(command("help")[0].starts_with("commands"));
        assert!(command("").is_empty());
        assert_eq!(command("ls -l"), ["unknown command: ls (try help)"]);
    }
}
