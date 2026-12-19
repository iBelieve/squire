//! Keys to text, for text fields: a US keyboard's layout.

/// What a key does in a text field.
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Action {
    Char(char),
    Backspace,
    /// To the window's next text field.
    Tab,
}

const KEY_BACKSPACE: u16 = 14;
const KEY_TAB: u16 = 15;
const KEY_LEFTCTRL: u16 = 29;
const KEY_LEFTSHIFT: u16 = 42;
const KEY_RIGHTSHIFT: u16 = 54;
const KEY_LEFTALT: u16 = 56;
const KEY_SPACE: u16 = 57;
const KEY_RIGHTCTRL: u16 = 97;
const KEY_RIGHTALT: u16 = 100;

/// Rows of keys by their first code: unshifted, shifted.
const ROWS: [(u16, &str, &str); 5] = [
    (2, "1234567890-=", "!@#$%^&*()_+"),
    (16, "qwertyuiop[]", "QWERTYUIOP{}"),
    (30, "asdfghjkl;'`", "ASDFGHJKL:\"~"),
    (43, "\\zxcvbnm,./", "|ZXCVBNM<>?"),
    (KEY_SPACE, " ", " "),
];

/// Which modifiers are down.
#[derive(Default)]
pub struct Keys {
    shift: [bool; 2],
    ctrl: [bool; 2],
    alt: [bool; 2],
}

impl Keys {
    /// Key `code` went down (1), repeated (2) or went up (0): what that
    /// does, if anything.
    pub fn key(&mut self, code: u16, value: i32) -> Option<Action> {
        let down = value != 0;
        match code {
            KEY_LEFTSHIFT => self.shift[0] = down,
            KEY_RIGHTSHIFT => self.shift[1] = down,
            KEY_LEFTCTRL => self.ctrl[0] = down,
            KEY_RIGHTCTRL => self.ctrl[1] = down,
            KEY_LEFTALT => self.alt[0] = down,
            KEY_RIGHTALT => self.alt[1] = down,
            _ => {}
        }
        if !down || self.ctrl.contains(&true) || self.alt.contains(&true) {
            return None;
        }
        match code {
            KEY_BACKSPACE => return Some(Action::Backspace),
            KEY_TAB => return Some(Action::Tab),
            _ => {}
        }
        let shifted = self.shift.contains(&true);
        ROWS.iter().find_map(|&(first, plain, shift)| {
            let row = if shifted { shift } else { plain };
            let at = usize::from(code.checked_sub(first)?);
            row.chars().nth(at).map(Action::Char)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn letters_digits_and_shift() {
        let mut keys = Keys::default();
        assert_eq!(keys.key(16, 1), Some(Action::Char('q')));
        assert_eq!(keys.key(2, 1), Some(Action::Char('1')));
        assert_eq!(keys.key(KEY_LEFTSHIFT, 1), None);
        assert_eq!(keys.key(30, 1), Some(Action::Char('A')));
        assert_eq!(keys.key(13, 2), Some(Action::Char('+')));
        assert_eq!(keys.key(KEY_LEFTSHIFT, 0), None);
        assert_eq!(keys.key(44, 1), Some(Action::Char('z')));
        assert_eq!(keys.key(43, 1), Some(Action::Char('\\')));
        assert_eq!(keys.key(KEY_SPACE, 1), Some(Action::Char(' ')));
        assert_eq!(keys.key(44, 0), None);
        assert_eq!(keys.key(KEY_BACKSPACE, 1), Some(Action::Backspace));
        assert_eq!(keys.key(KEY_LEFTCTRL, 1), None);
        assert_eq!(keys.key(44, 1), None);
        // Keys past a row's end (Enter, after `]`) are nothing.
        assert_eq!(keys.key(KEY_LEFTCTRL, 0), None);
        assert_eq!(keys.key(28, 1), None);
    }
}
