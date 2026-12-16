//! Line editing: what each typed byte does to the line.
//!
//! The terminal sends bytes as they are typed and shows only what the
//! shell echoes. Printable ASCII goes into the line and is echoed;
//! backspace (DEL or BS) takes the last character back, Ctrl-U the whole
//! line, Ctrl-C cancels it, and Enter (CR, LF or CR LF) ends it. Escape
//! sequences (arrow keys and the like) and other bytes are ignored, so
//! nothing the shell echoes can move the cursor around or change the
//! terminal.

/// The longest line, in bytes.
pub const MAX_LINE: usize = 256;

/// What a byte did.
#[derive(Debug, PartialEq, Eq)]
pub enum Edit {
    Nothing,
    /// Show this.
    Echo(String),
    /// The line was cancelled (Ctrl-C).
    Cancel,
    /// Enter was pressed: run this line.
    Enter(String),
}

/// The line being typed.
#[derive(Default)]
pub struct Editor {
    line: String,
    /// Whether the last byte was CR, so an LF right after it is part of
    /// the same Enter.
    after_cr: bool,
    escape: Escape,
}

/// Where in an escape sequence the editor is.
#[derive(Default, Clone, Copy, PartialEq, Eq)]
enum Escape {
    #[default]
    None,
    /// After ESC.
    Started,
    /// After ESC [ or ESC O, until a final byte (@ to ~).
    Sequence,
}

/// Erase one character before the cursor.
const RUB_OUT: &str = "\u{8} \u{8}";

impl Editor {
    /// Take one typed `byte`.
    pub fn feed(&mut self, byte: u8) -> Edit {
        let after_cr = core::mem::replace(&mut self.after_cr, byte == b'\r');
        match self.escape {
            Escape::Started => {
                self.escape = match byte {
                    b'[' | b'O' => Escape::Sequence,
                    _ => Escape::None,
                };
                return Edit::Nothing;
            }
            Escape::Sequence => {
                if (0x40..=0x7e).contains(&byte) {
                    self.escape = Escape::None;
                }
                return Edit::Nothing;
            }
            Escape::None => {}
        }
        match byte {
            b'\n' if after_cr => Edit::Nothing,
            b'\r' | b'\n' => Edit::Enter(core::mem::take(&mut self.line)),
            0x7f | 0x08 => match self.line.pop() {
                Some(_) => Edit::Echo(RUB_OUT.into()),
                None => Edit::Nothing,
            },
            // Ctrl-U
            0x15 => {
                let n = self.line.len();
                self.line.clear();
                match n {
                    0 => Edit::Nothing,
                    _ => Edit::Echo(RUB_OUT.repeat(n)),
                }
            }
            // Ctrl-C
            0x03 => {
                self.line.clear();
                Edit::Cancel
            }
            0x1b => {
                self.escape = Escape::Started;
                Edit::Nothing
            }
            b' '..=b'~' if self.line.len() < MAX_LINE => {
                self.line.push(char::from(byte));
                Edit::Echo(char::from(byte).into())
            }
            _ => Edit::Nothing,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{Edit, Editor, MAX_LINE};

    fn feed(editor: &mut Editor, bytes: &[u8]) -> Vec<Edit> {
        bytes
            .iter()
            .map(|&b| editor.feed(b))
            .filter(|e| *e != Edit::Nothing)
            .collect()
    }

    fn echo(s: &str) -> Edit {
        Edit::Echo(s.into())
    }

    #[test]
    fn typing_echoes_and_enter_ends_the_line() {
        let mut editor = Editor::default();
        assert_eq!(
            feed(&mut editor, b"hi\r"),
            [echo("h"), echo("i"), Edit::Enter("hi".into())]
        );
        // CR LF is one Enter; a lone LF is one too.
        assert_eq!(feed(&mut editor, b"\nx\n"), [echo("x"), Edit::Enter("x".into())]);
        assert_eq!(
            feed(&mut editor, b"\r\r"),
            [Edit::Enter("".into()), Edit::Enter("".into())]
        );
    }

    #[test]
    fn backspace_and_ctrl_u_erase() {
        let mut editor = Editor::default();
        assert_eq!(
            feed(&mut editor, b"ab\x7f\x08\x08c\r"),
            [
                echo("a"),
                echo("b"),
                echo("\u{8} \u{8}"),
                echo("\u{8} \u{8}"),
                echo("c"),
                Edit::Enter("c".into())
            ]
        );
        assert_eq!(
            feed(&mut editor, b"ab\x15\x15\r"),
            [
                echo("a"),
                echo("b"),
                echo("\u{8} \u{8}\u{8} \u{8}"),
                Edit::Enter("".into())
            ]
        );
    }

    #[test]
    fn ctrl_c_cancels_the_line() {
        let mut editor = Editor::default();
        assert_eq!(
            feed(&mut editor, b"ab\x03c\r"),
            [
                echo("a"),
                echo("b"),
                Edit::Cancel,
                echo("c"),
                Edit::Enter("c".into())
            ]
        );
    }

    #[test]
    fn escape_sequences_and_control_bytes_are_ignored() {
        let mut editor = Editor::default();
        // Up arrow, F1, Alt-x, a bell, a tab and a byte that is not ASCII.
        assert_eq!(
            feed(&mut editor, b"\x1b[A\x1bOP\x1bxa\x07\t\xc3\r"),
            [echo("a"), Edit::Enter("a".into())]
        );
        // A long sequence with parameters.
        assert_eq!(
            feed(&mut editor, b"\x1b[1;5Cb\r"),
            [echo("b"), Edit::Enter("b".into())]
        );
    }

    #[test]
    fn lines_have_a_limit() {
        let mut editor = Editor::default();
        let long = vec![b'x'; MAX_LINE + 10];
        assert_eq!(feed(&mut editor, &long).len(), MAX_LINE);
        let Some(Edit::Enter(line)) = feed(&mut editor, b"\r").pop() else {
            panic!("no line");
        };
        assert_eq!(line.len(), MAX_LINE);
    }
}
