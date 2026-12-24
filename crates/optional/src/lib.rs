//! Which of its imports a component can do without, such as entropy: it
//! starts where nothing provides them. Its calls to them fail then: with an
//! error if they return a `result` whose error is a `string` or nothing, and
//! else with a trap, so it asks first (`squire:link/optional`), as Squire's
//! compiler checks.
//!
//! WIT has no way to say it, so the component has a custom section
//! ([`SECTION`]) that names them, each name on a line of its own. The
//! compiler writes it for `use optional` lines. A Rust component names its
//! own with [`imports!`], which puts the section in its core module, and the
//! image build ([`add`]) in the component made from that.
//!
//! An import can also be for every provider of an interface, not one, which
//! its ID says ([`EVERY`]).

#![no_std]

extern crate alloc;

use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;

/// The custom section's name.
pub const SECTION: &str = "squire:optional";

/// The start of the `@external-id` of an import that has every provider of an
/// interface, each a value, as the compiler makes it for `use every`. The
/// interface's full name comes after it.
pub const EVERY: &str = "every ";

/// Say which imports this crate's component can do without, by the names
/// they have in it:
///
/// ```
/// squire_optional::imports!("squire:random/entropy@0.1.0");
/// ```
#[macro_export]
macro_rules! imports {
    ($($name:literal),+ $(,)?) => {
        const _: () = {
            const NAMES: &str = concat!($($name, "\n"),+);
            #[cfg_attr(target_family = "wasm", unsafe(link_section = "squire:optional"))]
            #[used]
            static SECTION: [u8; NAMES.len()] = *NAMES.as_bytes().first_chunk().unwrap();
        };
    };
}

/// The names of the imports that `wasm`, a component or a core module, says
/// it can do without: what its own [`SECTION`] names, not that of anything
/// nested in it.
pub fn read(wasm: &[u8]) -> Result<Vec<String>, String> {
    let mut names = Vec::new();
    let mut rest = wasm.get(8..).ok_or("it is not WebAssembly")?;
    while let Some((&id, after)) = rest.split_first() {
        let (section, after) = sized(after).ok_or("a section of it is cut short")?;
        rest = after;
        // A custom section has a name first.
        if id != 0 {
            continue;
        }
        let (name, text) = sized(section).ok_or("a custom section of it has no name")?;
        if name != SECTION.as_bytes() {
            continue;
        }
        let text = core::str::from_utf8(text).map_err(|e| format!("its section {SECTION}: {e}"))?;
        for name in text.lines() {
            if !names.iter().any(|n| n == name) {
                names.push(name.to_string());
            }
        }
    }
    Ok(names)
}

/// Have `component` say that it can do without the imports `names`.
pub fn add<'a>(component: &mut Vec<u8>, names: impl IntoIterator<Item = &'a str>) {
    let mut text = String::new();
    for name in names {
        text.push_str(name);
        text.push('\n');
    }
    if text.is_empty() {
        return;
    }
    let mut section = Vec::new();
    push_sized(&mut section, SECTION.as_bytes());
    section.extend_from_slice(text.as_bytes());
    component.push(0);
    push_sized(component, &section);
}

/// The bytes at the start of `data` that have their length before them, in
/// LEB128, and what is after them.
fn sized(data: &[u8]) -> Option<(&[u8], &[u8])> {
    let mut length = 0u32;
    for (i, &byte) in data.iter().enumerate().take(5) {
        length |= u32::from(byte & 0x7f) << (7 * i);
        if byte & 0x80 == 0 {
            return data[i + 1..].split_at_checked(length as usize);
        }
    }
    None
}

/// `bytes`, with their length before them (see [`sized`]).
fn push_sized(out: &mut Vec<u8>, bytes: &[u8]) {
    let mut length = bytes.len();
    while length >= 0x80 {
        out.push(length as u8 | 0x80);
        length >>= 7;
    }
    out.push(length as u8);
    out.extend_from_slice(bytes);
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec;

    const EMPTY: &[u8] = b"\0asm\x0d\0\x01\0";

    #[test]
    fn what_is_added_is_read() {
        let mut component = EMPTY.to_vec();
        add(&mut component, []);
        assert_eq!(component, EMPTY);
        // Long enough for a length of two bytes.
        let long = "a:b/".to_string() + &"c".repeat(200);
        add(&mut component, ["a:b/c@0.1.0", &long]);
        // As a linker leaves it that does not join sections.
        add(&mut component, ["card", "a:b/c@0.1.0"]);
        assert_eq!(read(&component).unwrap(), ["a:b/c@0.1.0", &long, "card"]);
    }

    #[test]
    fn what_is_nested_speaks_for_itself() {
        let mut nested = EMPTY.to_vec();
        add(&mut nested, ["card"]);
        let mut component = EMPTY.to_vec();
        // A nested component's section.
        component.push(4);
        push_sized(&mut component, &nested);
        assert_eq!(read(&component).unwrap(), Vec::<String>::new());
        add(&mut component, ["disk"]);
        assert_eq!(read(&component).unwrap(), ["disk"]);
    }

    #[test]
    fn broken_sections_are_an_error() {
        assert!(read(b"\0asm").is_err());
        for broken in [vec![0], vec![0, 5, 1], vec![1, 0x80], vec![0, 1, 9]] {
            assert!(read(&[EMPTY, &broken].concat()).is_err(), "{broken:?}");
        }
        let mut component = EMPTY.to_vec();
        add(&mut component, ["card"]);
        let last = component.len() - 2;
        component[last] = 0xff;
        assert!(read(&component).unwrap_err().contains(SECTION));
    }
}
