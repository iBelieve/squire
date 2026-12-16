//! Showing untrusted text on the console.
//!
//! Apps print through the kernel, which labels each line with the app's
//! name. A line that carried its own line breaks or terminal escapes could
//! start a fresh line that looks like another program's output, or move the
//! cursor over the label. So control characters (and Unicode's bidirectional
//! overrides, which reorder what is shown) are shown escaped, as Rust writes
//! them in string literals (`\n`, `\u{1b}`), and very long lines are cut.

use core::fmt;

/// The most characters of one line that are shown.
pub const MAX_LINE_CHARS: usize = 1024;

/// Displays a line of untrusted text safely: see the module docs.
pub struct Untrusted<'a>(pub &'a str);

impl fmt::Display for Untrusted<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut chars = self.0.chars();
        for c in chars.by_ref().take(MAX_LINE_CHARS) {
            if is_unsafe(c) {
                write!(f, "{}", c.escape_debug())?;
            } else {
                fmt::Write::write_char(f, c)?;
            }
        }
        let rest = chars.count();
        if rest > 0 {
            write!(f, "... ({rest} more characters)")?;
        }
        Ok(())
    }
}

/// Control characters, and the formatting characters that change the
/// direction text is shown in.
fn is_unsafe(c: char) -> bool {
    c.is_control() || matches!(c, '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
}

#[cfg(test)]
mod tests {
    use super::{MAX_LINE_CHARS, Untrusted};
    use std::format;
    use std::string::{String, ToString};

    fn show(s: &str) -> String {
        Untrusted(s).to_string()
    }

    #[test]
    fn plain_text_is_unchanged() {
        assert_eq!(
            show("hello, \"Squire\" \\ ünïcødé ✓"),
            "hello, \"Squire\" \\ ünïcødé ✓"
        );
    }

    #[test]
    fn line_breaks_and_escapes_are_escaped() {
        assert_eq!(show("ok\nwasm: init finished"), "ok\\nwasm: init finished");
        assert_eq!(show("a\rb\tc\0"), "a\\rb\\tc\\0");
        assert_eq!(show("\x1b[2K\x7f\u{85}"), "\\u{1b}[2K\\u{7f}\\u{85}");
    }

    #[test]
    fn direction_overrides_are_escaped() {
        assert_eq!(show("abc\u{202e}fed"), "abc\\u{202e}fed");
        assert_eq!(show("\u{2066}x\u{2069}"), "\\u{2066}x\\u{2069}");
    }

    #[test]
    fn long_lines_are_cut() {
        let line = "x".repeat(MAX_LINE_CHARS + 5);
        assert_eq!(
            show(&line),
            format!("{}... (5 more characters)", "x".repeat(MAX_LINE_CHARS))
        );
        assert_eq!(show(&line[5..]), line[5..]);
    }
}
