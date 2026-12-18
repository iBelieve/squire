//! The `squire` command: lines typed go to the Squire language's REPL
//! component (`lang/`), through a session it opens, until `:quit`.
//!
//! The session keeps the definitions. Lines that leave the code unfinished
//! (an open brace) are gathered until it is, or until an empty line. If the
//! language component traps, its sessions are gone: the kernel restarts it
//! and the shell opens a new session.

use crate::squire::lang::repl::{Outcome, Session, open};

pub const PROMPT: &str = "sq> ";
/// The prompt for more lines of unfinished code.
pub const MORE: &str = "..> ";

pub const GREETING: &str = "Squire language. :help for help, :quit to go back to the shell.";

/// A REPL session, and what has been typed of unfinished code.
pub struct Repl {
    session: Session,
    pending: String,
}

/// What a line did.
pub enum Entered {
    /// Show these lines, and stay.
    Show(Vec<String>),
    /// Leave the REPL, after showing these lines.
    Quit(Vec<String>),
}

impl Repl {
    pub fn open() -> Result<Repl, String> {
        Ok(Repl {
            session: open()?,
            pending: String::new(),
        })
    }

    pub fn prompt(&self) -> &'static str {
        if self.pending.is_empty() { PROMPT } else { MORE }
    }

    /// Forget unfinished code (Ctrl-C).
    pub fn cancel(&mut self) {
        self.pending.clear();
    }

    /// Take a typed `line`.
    pub fn enter(&mut self, line: &str) -> Entered {
        if self.pending.is_empty() && matches!(line.trim(), ":quit" | ":q") {
            return Entered::Quit(Vec::new());
        }
        if self.pending.is_empty() && line.trim().is_empty() {
            return Entered::Show(Vec::new());
        }
        let source = gather(&mut self.pending, line);
        match self.session.eval(&source) {
            Ok(Outcome::Incomplete) => {
                self.pending = source;
                Entered::Show(Vec::new())
            }
            Ok(Outcome::Done(lines)) => Entered::Show(lines),
            Err(e) => {
                let mut lines = vec![format!(
                    "the language component failed ({e}); your definitions are gone"
                )];
                match open() {
                    Ok(session) => {
                        self.session = session;
                        lines.push("started a new session".into());
                        Entered::Show(lines)
                    }
                    Err(e) => {
                        lines.push(format!("cannot start a new session: {e}"));
                        Entered::Quit(lines)
                    }
                }
            }
        }
    }
}

/// The source so far with `line` added, leaving `pending` empty.
fn gather(pending: &mut String, line: &str) -> String {
    let mut source = std::mem::take(pending);
    if !source.is_empty() {
        source.push('\n');
    }
    source.push_str(line);
    source
}

#[cfg(test)]
mod tests {
    use super::gather;

    #[test]
    fn lines_gather_with_newlines() {
        let mut pending = String::new();
        assert_eq!(gather(&mut pending, "fn f() {"), "fn f() {");
        pending = "fn f() {".into();
        assert_eq!(gather(&mut pending, "}"), "fn f() {\n}");
        assert!(pending.is_empty());
        // An empty line ends unfinished code: the source ends in a newline.
        pending = "[1,".into();
        assert_eq!(gather(&mut pending, ""), "[1,\n");
    }
}
