//! The built-in functions. Their type rules are in `lang/parser/builtins.sq`,
//! how the interpreter runs them in `run_builtins.sq`, and how the compiler
//! compiles them in `builtin_code.sq`. The test programs in `lang/programs` must
//! call each with every kind of argument its type rule takes, and run the
//! same both ways (`compile::tests`).

/// A built-in function.
pub struct Builtin {
    pub name: &'static str,
    /// Whether it is a method, called on its first argument (`xs.len()`),
    /// rather than a function (`print(x)`). Only special forms, `min` and
    /// `max` (which treat their arguments alike) and conversions named
    /// after the type they make (`u8(x)`, `str(x)`) are functions; a call in the other form is a type error, so each
    /// has one way to write it.
    pub method: bool,
    /// What a call does besides giving a result, for the prover
    /// ([`crate::prove`]; `Builtin.does` in `lang/parser/builtins.sq` says it for the checker).
    pub effect: Does,
    /// Its signature and what it does, for `:help`.
    pub doc: &'static str,
}

/// What a call of a built-in does, besides giving a result or failing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Does {
    Nothing,
    /// It changes its first argument, and puts the others in it.
    Changes,
    /// It calls the functions in its first argument.
    Runs,
    /// It prints.
    Prints,
    /// It lets other code run: other tasks, or what writes a Stream.
    Waits,
}

pub fn find(name: &str) -> Option<&'static Builtin> {
    BUILTINS.iter().find(|b| b.name == name)
}

/// Whether nothing else can be called `name`: it is a built-in's, and not a
/// method that only some types have (`only_on` in `lang/parser/builtins.sq`).
pub fn is_taken(name: &str) -> bool {
    const OF_SOME: [&str; 9] = [
        "equals",
        "less_than",
        "any_set",
        "before_first",
        "reveal",
        "pick",
        "low_u8",
        "low_u16",
        "low_u32",
    ];
    find(name).is_some() && !OF_SOME.contains(&name)
}

/// Whether the built-in `name` is one only the prelude calls.
pub fn is_internal(name: &str) -> bool {
    name.starts_with("__")
}

/// Built-in functions that change the place their first argument names
/// (a `var`, a `var` field, or an item `xs[i]`), with how many arguments each takes:
/// `take(x.f)` gives back what is there and leaves None or an empty list
/// (Bytes, Map or Set), and
/// `replace(x.f, v)` gives back the old value and puts `v` there. They
/// are not in [`BUILTINS`], so a program may define its own.
pub const PLACE_FORMS: &[(&str, usize)] = &[("take", 1), ("replace", 2)];

/// Whether a call of `name` with `args` arguments is one of [`PLACE_FORMS`].
pub fn is_place_form(name: &str, args: usize) -> bool {
    PLACE_FORMS.contains(&(name, args))
}

pub const BUILTINS: &[Builtin] = &[
    Builtin {
        name: "print",
        method: false,
        effect: Does::Prints,
        doc: "print(a, b, ...)    print values, separated by spaces",
    },
    Builtin {
        name: "drop",
        method: false,
        effect: Does::Nothing,
        doc: "drop(x)             end the resource x now (its drop method runs)",
    },
    Builtin {
        name: "str",
        method: false,
        effect: Does::Nothing,
        doc: "str(x) -> Str       x as text",
    },
    Builtin {
        name: "len",
        method: true,
        effect: Does::Nothing,
        doc: "xs.len() -> Int     the length of a list, Bytes or range (a string has byte_len and char_len)",
    },
    Builtin {
        name: "byte_len",
        method: true,
        effect: Does::Nothing,
        doc: "s.byte_len() -> Int  how many bytes the string s's UTF-8 takes",
    },
    Builtin {
        name: "char_len",
        method: true,
        effect: Does::Nothing,
        doc: "s.char_len() -> Int  how many characters the string s holds (walks it)",
    },
    Builtin {
        name: "byte_at",
        method: true,
        effect: Does::Nothing,
        doc: "s.byte_at(i) -> U8  byte i of the string s's UTF-8",
    },
    Builtin {
        name: "char_at",
        method: true,
        effect: Does::Nothing,
        doc: "s.char_at(i) -> Char   character i of the string s (walks it)",
    },
    Builtin {
        name: "char_at_byte",
        method: true,
        effect: Does::Nothing,
        doc: "s.char_at_byte(i) -> Char   the character starting at byte i of the string s",
    },
    Builtin {
        name: "byte_slice",
        // It charges for the part it copies, not the whole string.
        method: true,
        effect: Does::Nothing,
        doc: "s.byte_slice(start: a, end: b) -> Str   bytes a to b (not included) of the string s",
    },
    Builtin {
        name: "substring",
        method: true,
        effect: Does::Nothing,
        doc: "s.substring(start: a, end: b) -> Str   characters a to b (not included) of the string s",
    },
    Builtin {
        name: "push",
        method: true,
        effect: Does::Changes,
        doc: "xs.push(x)          add x to the end of the list (or Bytes) xs",
    },
    Builtin {
        name: "push_all",
        // It charges for the items it copies.
        method: true,
        effect: Does::Changes,
        doc: "xs.push_all(more)   add a copy of each item of the list more to the end of the list xs",
    },
    Builtin {
        name: "insert",
        // It charges for the items it moves: few near the end.
        method: true,
        effect: Does::Changes,
        doc: "xs.insert(i, x)     put x in the list xs before item i (or at the end, if i is its length)",
    },
    Builtin {
        name: "push_str",
        // It charges for what it copies: not for the Bytes, which can be
        // long, so that building a string costs what is pushed.
        method: true,
        effect: Does::Changes,
        doc: "b.push_str(s)       add the UTF-8 bytes of the string s to the end of the Bytes b",
    },
    Builtin {
        name: "push_bytes",
        // As push_str, it charges for what it copies.
        method: true,
        effect: Does::Changes,
        doc: "b.push_bytes(more)  add a copy of the Bytes more to the end of the Bytes b",
    },
    Builtin {
        name: "pop",
        method: true,
        effect: Does::Changes,
        doc: "xs.pop() -> T       take the last item off the list (or Bytes) xs",
    },
    Builtin {
        name: "pop_first",
        // As insert, it charges for the items it moves.
        method: true,
        effect: Does::Changes,
        doc: "xs.pop_first() -> T take the first item off the list (or Bytes) xs, as from a queue",
    },
    Builtin {
        name: "list",
        method: false,
        effect: Does::Nothing,
        doc: "list(x) -> List     a new list of a range's Ints, a string's characters, a list's items or Bytes' U8s",
    },
    Builtin {
        name: "int",
        method: false,
        effect: Does::Nothing,
        doc: "int(x) -> Int       an integer, a Float (rounded toward zero), a Char's code point or a Str as an Int",
    },
    Builtin {
        name: "float",
        method: false,
        effect: Does::Nothing,
        doc: "float(x) -> Float   an integer or a Str as a Float",
    },
    Builtin {
        name: "join",
        method: true,
        effect: Does::Nothing,
        doc: "xs.join(sep) -> Str   the strings in xs with sep between",
    },
    Builtin {
        name: "split",
        method: true,
        effect: Does::Nothing,
        doc: "s.split(sep) -> List<Str>   s cut at each sep",
    },
    Builtin {
        name: "abs",
        method: true,
        effect: Does::Nothing,
        doc: "x.abs()             the size of an integer or Float",
    },
    Builtin {
        name: "min",
        method: false,
        effect: Does::Nothing,
        doc: "min(a, b)           the smaller of two ordered values, like integers, Strs or tuples of them",
    },
    Builtin {
        name: "max",
        method: false,
        effect: Does::Nothing,
        doc: "max(a, b)           the larger of two ordered values, like integers, Strs or tuples of them",
    },
    Builtin {
        name: "sqrt",
        method: true,
        effect: Does::Nothing,
        doc: "x.sqrt() -> Float   the square root of a Float",
    },
    Builtin {
        name: "sort",
        method: true,
        effect: Does::Nothing,
        doc: "xs.sort() -> List   a sorted copy of a list of ordered values, like integers, Strs or tuples of them",
    },
    Builtin {
        name: "slice",
        // It charges for the part it copies, not the whole list.
        method: true,
        effect: Does::Nothing,
        doc: "xs.slice(start: a, end: b)   items a to b (not included) of a list or Bytes, also written xs[a..b]",
    },
    Builtin {
        name: "assert",
        method: false,
        effect: Does::Nothing,
        doc: "assert(ok: Bool, why: Str)   stop with an error unless ok",
    },
    Builtin {
        name: "todo",
        method: false,
        effect: Does::Nothing,
        doc: "todo() or todo(note: Str)   code not written yet: fits any type and fails when it runs; squire check lists it, and CI refuses it",
    },
    Builtin {
        name: "panic",
        method: false,
        effect: Does::Nothing,
        doc: "panic(why: Str)   stop the program with the message why: nothing after it runs, so it fits any type",
    },
    Builtin {
        name: "embed_bytes",
        method: false,
        effect: Does::Nothing,
        doc: "embed_bytes(path: Str) -> Bytes   in a const: the bytes of a file beside this one, read as the program is built",
    },
    Builtin {
        name: "embed_text",
        method: false,
        effect: Does::Nothing,
        doc: "embed_text(path: Str) -> Str   in a const: the text of a file beside this one (UTF-8), read as the program is built",
    },
    Builtin {
        name: "yield_now",
        method: false,
        effect: Does::Waits,
        doc: "yield_now()         let the other tasks waiting to run run first (it suspends: await yield_now())",
    },
    Builtin {
        name: "at_once",
        method: false,
        effect: Does::Runs,
        doc: "at_once(fs) -> List<T>  run the functions fs at once, for their results in order: each runs until it first waits, in turn, then all wait for the slowest (await it if any can suspend)",
    },
    Builtin {
        name: "__look",
        method: false,
        effect: Does::Waits,
        doc: "__look(is_first)    wait until another task ran, to look for something again; not is_first if this task only looked since the last time",
    },
    Builtin {
        name: "__written",
        method: false,
        effect: Does::Waits,
        doc: "__written(w) -> Bool  run the Stream's writer w until it yields (true) or ends",
    },
    Builtin {
        name: "__item",
        method: false,
        effect: Does::Nothing,
        doc: "__item(w) -> T      what the writer w yielded",
    },
    Builtin {
        name: "__outcome",
        method: false,
        effect: Does::Nothing,
        doc: "__outcome(w) -> Result<Nil, E>  how the writer w, which ended, did",
    },
    Builtin {
        name: "__stop",
        method: false,
        effect: Does::Waits,
        doc: "__stop(w)           end the writer w at the yield where it waits",
    },
    Builtin {
        name: "__done",
        method: false,
        effect: Does::Nothing,
        doc: "__done(t) -> Bool   whether the work t that start started is done",
    },
    Builtin {
        name: "__result",
        method: false,
        effect: Does::Nothing,
        doc: "__result(t) -> T    what the work t, which is done, gave",
    },
    Builtin {
        name: "__end",
        method: false,
        effect: Does::Runs,
        doc: "__end(t)            ask the work t to stop where it waits",
    },
    Builtin {
        name: "__stop_others",
        method: false,
        effect: Does::Waits,
        doc: "__stop_others(cleanup)  ask the tasks that one at_once started with the running one to stop, with so many nanoseconds for their defers",
    },
    Builtin {
        name: "__cleanup_limit",
        method: false,
        effect: Does::Runs,
        doc: "__cleanup_limit() -> Int  how long the defers of stopped work can take, which the running task waits for",
    },
    Builtin {
        name: "__cleanup_over",
        method: false,
        effect: Does::Runs,
        doc: "__cleanup_over()    end the defers of stopped work, which took too long",
    },
    Builtin {
        name: "__finish",
        method: false,
        effect: Does::Runs,
        doc: "__finish(starts)    the running task does not stop from __finish(true) until __finish(false), and whether it is to stop where it waits next",
    },
    Builtin {
        name: "u8",
        method: false,
        effect: Does::Nothing,
        doc: "u8(x) -> U8         an integer as a U8 (0 to 255); an error if it does not fit",
    },
    Builtin {
        name: "u16",
        method: false,
        effect: Does::Nothing,
        doc: "u16(x) -> U16       an integer as a U16; also u32, u64, s8, s16, s32 and int",
    },
    Builtin {
        name: "u32",
        method: false,
        effect: Does::Nothing,
        doc: "u32(x) -> U32       an integer as a U32",
    },
    Builtin {
        name: "u64",
        method: false,
        effect: Does::Nothing,
        doc: "u64(x) -> U64       an integer as a U64",
    },
    Builtin {
        name: "s8",
        method: false,
        effect: Does::Nothing,
        doc: "s8(x) -> S8         an integer as an S8 (-128 to 127)",
    },
    Builtin {
        name: "s16",
        method: false,
        effect: Does::Nothing,
        doc: "s16(x) -> S16       an integer as an S16",
    },
    Builtin {
        name: "s32",
        method: false,
        effect: Does::Nothing,
        doc: "s32(x) -> S32       an integer as an S32",
    },
    Builtin {
        name: "char",
        method: false,
        effect: Does::Nothing,
        doc: "char(n) -> Char     the character with code point n; an error if there is none",
    },
    Builtin {
        name: "signed",
        method: true,
        effect: Does::Nothing,
        doc: "x.signed()          the same bits as a signed integer: S8 for a U8, Int for a U64",
    },
    Builtin {
        name: "unsigned",
        method: true,
        effect: Does::Nothing,
        doc: "x.unsigned()        the same bits as an unsigned integer: U8 for an S8, U64 for an Int",
    },
    Builtin {
        name: "wrapping_add",
        method: true,
        effect: Does::Nothing,
        doc: "a.wrapping_add(b)   a + b, wrapping around instead of overflowing",
    },
    Builtin {
        name: "wrapping_sub",
        method: true,
        effect: Does::Nothing,
        doc: "a.wrapping_sub(b)   a - b, wrapping around instead of overflowing",
    },
    Builtin {
        name: "wrapping_mul",
        method: true,
        effect: Does::Nothing,
        doc: "a.wrapping_mul(b)   a * b, wrapping around instead of overflowing",
    },
    Builtin {
        name: "hex",
        method: true,
        effect: Does::Nothing,
        doc: "x.hex() -> Str      an integer's bits or Bytes in hex; a sized integer has all its digits",
    },
    Builtin {
        name: "hash",
        method: true,
        effect: Does::Nothing,
        doc: "x.hash() -> Int     a number that is the same for equal values: what a Map finds its keys by",
    },
    Builtin {
        name: "__key_order",
        method: true,
        effect: Does::Nothing,
        doc: "x.__key_order(y) -> Int   below 0, 0 or above 0: an order for a Map's keys, whatever their type",
    },
    Builtin {
        name: "__graft",
        method: false,
        effect: Does::Changes,
        doc: "__graft(tree, path, number)    put an entry in a Map's tree",
    },
    Builtin {
        name: "bytes",
        method: false,
        effect: Does::Nothing,
        doc: "bytes(x) -> Bytes   new Bytes: x zeros (an Int), a List<U8>'s, a Str's UTF-8, or a copy",
    },
    Builtin {
        name: "utf8",
        method: true,
        effect: Does::Nothing,
        doc: "b.utf8() -> Option<Str>   Bytes as text, or None if they are not UTF-8",
    },
    Builtin {
        name: "u16_be",
        method: true,
        effect: Does::Nothing,
        doc: "b.u16_be(at) -> U16   the big-endian U16 at byte at of b; also u32_be, u64_be",
    },
    Builtin {
        name: "u16_le",
        method: true,
        effect: Does::Nothing,
        doc: "b.u16_le(at) -> U16   the little-endian U16 at byte at of b; also u32_le, u64_le",
    },
    Builtin {
        name: "u32_be",
        method: true,
        effect: Does::Nothing,
        doc: "b.u32_be(at) -> U32",
    },
    Builtin {
        name: "u32_le",
        method: true,
        effect: Does::Nothing,
        doc: "b.u32_le(at) -> U32",
    },
    Builtin {
        name: "u64_be",
        method: true,
        effect: Does::Nothing,
        doc: "b.u64_be(at) -> U64",
    },
    Builtin {
        name: "u64_le",
        method: true,
        effect: Does::Nothing,
        doc: "b.u64_le(at) -> U64",
    },
    Builtin {
        name: "set_be",
        method: true,
        effect: Does::Changes,
        doc: "b.set_be(at, x)     write the integer x into b at byte at, big-endian, in as many bytes as its type has",
    },
    Builtin {
        name: "set_le",
        method: true,
        effect: Does::Changes,
        doc: "b.set_le(at, x)     write x little-endian, like set_be",
    },
    Builtin {
        name: "set_bytes",
        // It charges for what it copies.
        method: true,
        effect: Does::Changes,
        doc: "b.set_bytes(at, from)   write the Bytes from over those of b from byte at on",
    },
    Builtin {
        name: "u8x16_at",
        method: true,
        effect: Does::Nothing,
        doc: "s.u8x16_at(i) -> U8x16   the 16 bytes from byte i on of s, a string or Bytes",
    },
    Builtin {
        name: "secret",
        method: false,
        effect: Does::Nothing,
        doc: "secret(x)           an integer, a Bool or Bytes as a Secret, which code can calculate with but not show, not even by how long it takes",
    },
    Builtin {
        name: "reveal",
        method: true,
        effect: Does::Nothing,
        doc: "x.reveal()          what the Secret x is a secret of, once it is no secret any more",
    },
    Builtin {
        name: "pick",
        method: true,
        effect: Does::Nothing,
        doc: "cond.pick(yes: a, no: b)   a if the Secret<Bool> cond is true, or b, without showing which: numbers, Bools, or records and tuples of secret ones",
    },
    Builtin {
        name: "low_u8",
        method: true,
        effect: Does::Nothing,
        doc: "x.low_u8() -> U8    the low 8 bits of an integer",
    },
    Builtin {
        name: "low_u16",
        method: true,
        effect: Does::Nothing,
        doc: "x.low_u16() -> U16  the low 16 bits of an integer",
    },
    Builtin {
        name: "low_u32",
        method: true,
        effect: Does::Nothing,
        doc: "x.low_u32() -> U32  the low 32 bits of an integer",
    },
    Builtin {
        name: "equals",
        method: true,
        effect: Does::Nothing,
        doc: "v.equals(b)         which of the 16 bytes v are the U8 b, as a Mask16; or whether two secrets are equal, as a Secret<Bool>",
    },
    Builtin {
        name: "less_than",
        method: true,
        effect: Does::Nothing,
        doc: "v.less_than(b)      which of the 16 bytes v are less than the U8 b, as a Mask16; or whether one secret is less than another, as a Secret<Bool>",
    },
    Builtin {
        name: "any_set",
        method: true,
        effect: Does::Nothing,
        doc: "m.any_set() -> Bool   whether the Mask16 m holds for any byte",
    },
    Builtin {
        name: "before_first",
        method: true,
        effect: Does::Nothing,
        doc: "m.before_first() -> Int   how many bytes come before the first that the Mask16 m holds for: 16 if there is none",
    },
];

#[cfg(test)]
mod tests {
    use super::BUILTINS;

    #[test]
    fn names_are_unique_and_documented() {
        for (i, b) in BUILTINS.iter().enumerate() {
            // Documented the way it is called: `xs.len()`, `print(...)`.
            let usage = match b.method {
                true => b.doc.split_once('.').map(|(_, call)| call).unwrap_or(""),
                false => b.doc,
            };
            assert!(usage.starts_with(&format!("{}(", b.name)), "{}", b.name);
            assert!(b.doc.contains(')'), "{}", b.name);
            assert!(BUILTINS[..i].iter().all(|other| other.name != b.name));
        }
    }
}
