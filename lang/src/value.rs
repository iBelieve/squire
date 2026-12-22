//! Values, and how they print.

use crate::ast::FnDef;
use crate::interp::Env;
use crate::package::own_name;
use crate::text;
use crate::types::Width;
use std::cell::RefCell;
use std::cmp::Ordering;
use std::fmt::Write as _;
use std::rc::Rc;

/// The longest text a value prints as; longer text ends in `...`.
pub const MAX_TEXT: usize = 64 * 1024;

/// How deep records and cases print and compare: a record can hold
/// another of its type (a linked list), so they nest deeper than lists,
/// which past 16 levels are likely to hold themselves.
const MAX_RECORD_DEPTH: u32 = 100;

/// How many values one comparison may look at: records can share parts,
/// so a small one can stand for a very big tree.
const MAX_COMPARE: usize = 1 << 20;

#[derive(Clone)]
pub enum Value {
    Nil,
    Bool(bool),
    Int(i64),
    /// A sized integer (never [`Width::S64`], which is `Int`): its bits,
    /// as many as it has, with the rest zero.
    Sized(Width, u64),
    Float(f64),
    Char(char),
    Str(Rc<str>),
    /// Bytes are shared and can change, like lists.
    Bytes(Rc<RefCell<Vec<u8>>>),
    /// Lists are shared and can change: `let b = a` makes `b` the same list.
    List(Rc<List>),
    /// `start..end`, end excluded.
    Range(i64, i64),
    Fn(Rc<Closure>),
    /// A record: it does not change, so it can be shared.
    Record(Rc<Record>),
    /// A tuple: `(1, "a")`. Like a record, it does not change.
    Tuple(Rc<Tuple>),
    /// A class's object: shared, and its `var` fields change, so
    /// `let b = a` makes `b` the same object. A resource is one too, but
    /// the checker lets it have only one owner at a time.
    Object(Rc<Object>),
    /// An enum's case, and the value it holds: `Some(1)`, `None`.
    Case(Rc<str>, Option<Rc<Held>>),
    /// An `Iter`: the call of the function that makes its items, which
    /// runs as they are asked for (once: the checker sees to that).
    Iter(Rc<IterCall>),
}

/// The call an `Iter` is: the function whose result is the `Iter`, and
/// its arguments until a loop takes them to run it.
pub struct IterCall {
    pub f: Value,
    pub args: RefCell<Option<Vec<Value>>>,
}

/// A record's or object's fields, named, in the order its type defines
/// them.
pub type Fields = Box<[(Rc<str>, Value)]>;

pub struct Record {
    pub name: Rc<str>,
    /// Its fields, in the order its type defines them.
    pub fields: Fields,
    /// Whether a field holds a resource: then the record is moved, never
    /// copied, and dropping it drops them.
    pub owns: bool,
}

/// A tuple's parts.
pub struct Tuple {
    pub parts: Box<[Value]>,
    /// Whether a part holds a resource: then the tuple is moved, never
    /// copied, and dropping it drops them.
    pub owns: bool,
}

impl Drop for Tuple {
    /// As a record's.
    fn drop(&mut self) {
        let parts = std::mem::take(&mut self.parts);
        drop_in_a_loop(parts.into_vec());
    }
}

/// A list's items, and whether they are resources (known from its type,
/// so even an empty list of them is moved rather than shared).
pub struct List {
    pub items: RefCell<Vec<Value>>,
    pub owns: bool,
    /// How many loops are walking the list: while any is, it cannot
    /// change, so loops need not copy it.
    pub walkers: std::cell::Cell<u32>,
}

/// What a list that cannot change says when something tries.
pub const WALKED: &str = "the list cannot change while a loop walks it";

impl List {
    /// Fail if a loop is walking the list.
    pub fn changeable(&self) -> Result<(), String> {
        match self.walkers.get() {
            0 => Ok(()),
            _ => Err(WALKED.into()),
        }
    }
}

impl std::ops::Deref for List {
    type Target = RefCell<Vec<Value>>;

    fn deref(&self) -> &Self::Target {
        &self.items
    }
}

impl Drop for Record {
    /// Drop what only this record holds in a loop, not by recursion: a
    /// linked list of records can be longer than the stack is deep.
    fn drop(&mut self) {
        let fields = std::mem::take(&mut self.fields);
        drop_in_a_loop(fields.into_vec().into_iter().map(|(_, value)| value).collect());
    }
}

/// An object of a class. Like lists, objects can hold themselves; such
/// a cycle lasts as long as the session (the compiled form's collector
/// will free it).
pub struct Object {
    pub name: Rc<str>,
    /// Its fields, in the order its class defines them.
    pub fields: RefCell<Fields>,
    /// Whether it is a resource's: one owner, and a `drop` that runs when
    /// the owner is done with it.
    pub resource: bool,
}

impl Object {
    /// The value of the field `name`.
    pub fn get(&self, name: &str) -> Option<Value> {
        self.fields
            .borrow()
            .iter()
            .find(|(f, _)| **f == *name)
            .map(|(_, v)| v.clone())
    }

    /// Set the field `name`, and return its old value (to drop after the
    /// borrow ends: dropping it may drop other objects). False if it has
    /// no such field.
    pub fn set(&self, name: &str, value: Value) -> Option<Value> {
        let mut fields = self.fields.borrow_mut();
        let slot = fields.iter_mut().find(|(f, _)| **f == *name)?;
        Some(std::mem::replace(&mut slot.1, value))
    }
}

impl Drop for Object {
    /// Like a record's: a linked list of objects can be long.
    fn drop(&mut self) {
        let fields = std::mem::take(self.fields.get_mut());
        drop_in_a_loop(fields.into_vec().into_iter().map(|(_, value)| value).collect());
    }
}

/// The value a case holds: `1` in `Some(1)`.
pub struct Held {
    value: Value,
    /// The value's [`Value::resource_ptr`], found once: a case can hold
    /// another of its type (`S(S(S(Z)))`), and walking such a chain each
    /// time made dropping or replacing one in a loop quadratic. What a
    /// case holds never changes, and neither does whether a record, list
    /// or object holds resources, so it stays right.
    resource: Option<*const ()>,
}

impl Held {
    pub fn new(value: Value) -> Rc<Held> {
        let resource = value.resource_ptr();
        Rc::new(Held { value, resource })
    }

    /// The value held.
    pub fn value(&self) -> &Value {
        &self.value
    }
}

impl std::ops::Deref for Held {
    type Target = Value;
    fn deref(&self) -> &Value {
        &self.value
    }
}

impl Drop for Held {
    /// Like a record, a case can hold another of its type
    /// (`S(S(S(Z)))`), so it drops in a loop too.
    fn drop(&mut self) {
        drop_in_a_loop(vec![std::mem::replace(&mut self.value, Value::Nil)]);
    }
}

/// Drop `stack`, and what only it holds, in a loop: each record, case
/// and list it alone holds is emptied onto the stack before it drops.
fn drop_in_a_loop(mut stack: Vec<Value>) {
    while let Some(value) = stack.pop() {
        match value {
            Value::Record(record) => {
                if let Ok(mut record) = Rc::try_unwrap(record) {
                    let fields = std::mem::take(&mut record.fields);
                    stack.extend(fields.into_vec().into_iter().map(|(_, value)| value));
                }
            }
            Value::Object(object) => {
                if let Ok(object) = Rc::try_unwrap(object) {
                    let fields = std::mem::take(&mut *object.fields.borrow_mut());
                    stack.extend(fields.into_vec().into_iter().map(|(_, value)| value));
                }
            }
            Value::Tuple(tuple) => {
                if let Ok(mut tuple) = Rc::try_unwrap(tuple) {
                    stack.extend(std::mem::take(&mut tuple.parts).into_vec());
                }
            }
            Value::Case(_, Some(held)) => {
                if let Ok(mut held) = Rc::try_unwrap(held) {
                    stack.push(std::mem::replace(&mut held.value, Value::Nil));
                }
            }
            Value::List(list) => {
                if let Ok(list) = Rc::try_unwrap(list) {
                    stack.extend(list.items.into_inner());
                }
            }
            _ => {}
        }
    }
}

/// A function and the variables it closes over (none at the top level,
/// where it finds globals by name when it runs, so redefining a function
/// changes every caller).
pub struct Closure {
    pub def: Rc<FnDef>,
    pub env: Option<Env>,
}

impl Value {
    /// Whether it is a resource, or holds one: an enum's case
    /// (`Some(log)`), a record, a tuple or a list of them. Something to drop, and
    /// to move rather than copy.
    pub fn holds_resource(&self) -> bool {
        self.resource_ptr().is_some()
    }

    /// The resource this value is, or the record or list holding
    /// resources, to tell whether two values hold the same ones.
    pub fn resource_ptr(&self) -> Option<*const ()> {
        match self {
            Value::Object(object) if object.resource => Some(Rc::as_ptr(object).cast()),
            Value::Record(record) if record.owns => Some(Rc::as_ptr(record).cast()),
            Value::Tuple(tuple) if tuple.owns => Some(Rc::as_ptr(tuple).cast()),
            Value::List(list) if list.owns => Some(Rc::as_ptr(list).cast()),
            Value::Case(_, Some(held)) => held.resource,
            _ => None,
        }
    }

    /// An integer of the type `width` holding `n`, if it fits.
    pub fn of_int(width: Width, n: i128) -> Option<Value> {
        if !width.fits(n) {
            return None;
        }
        Some(Value::of_bits(width, width.bits_of(n)))
    }

    /// An integer of the type `width` with these bits (as many as it has).
    pub fn of_bits(width: Width, bits: u64) -> Value {
        match width {
            Width::S64 => Value::Int(bits as i64),
            width => Value::Sized(width, bits & width.mask()),
        }
    }

    /// An integer's type and number.
    pub fn int(&self) -> Option<(Width, i128)> {
        match self {
            Value::Int(n) => Some((Width::S64, (*n).into())),
            Value::Sized(width, bits) => Some((*width, width.value(*bits))),
            _ => None,
        }
    }

    /// An integer's type and bits.
    pub fn bits(&self) -> Option<(Width, u64)> {
        match self {
            Value::Int(n) => Some((Width::S64, *n as u64)),
            Value::Sized(width, bits) => Some((*width, *bits)),
            _ => None,
        }
    }

    pub fn bytes(bytes: Vec<u8>) -> Value {
        Value::Bytes(Rc::new(RefCell::new(bytes)))
    }

    pub fn list(items: Vec<Value>) -> Value {
        Value::list_of(items, false)
    }

    /// A list, of resources if `owns`.
    pub fn list_of(items: Vec<Value>, owns: bool) -> Value {
        Value::List(Rc::new(List {
            items: RefCell::new(items),
            owns,
            walkers: Default::default(),
        }))
    }

    /// A tuple of `parts`.
    pub fn tuple(parts: Vec<Value>) -> Value {
        let owns = parts.iter().any(Value::holds_resource);
        Value::Tuple(Rc::new(Tuple {
            parts: parts.into(),
            owns,
        }))
    }

    pub fn str(s: &str) -> Value {
        Value::Str(s.into())
    }

    /// How `print` and `str` show the value: strings as they are.
    pub fn display(&self) -> String {
        match self {
            Value::Str(s) => s.to_string(),
            Value::Char(c) => c.to_string(),
            _ => self.repr(),
        }
    }

    /// How the REPL shows the value: strings quoted, as source text.
    pub fn repr(&self) -> String {
        let mut out = String::new();
        self.write_repr(&mut out, 0, 0);
        if out.len() > MAX_TEXT {
            let mut end = MAX_TEXT;
            while !out.is_char_boundary(end) {
                end -= 1;
            }
            out.truncate(end);
            out.push_str("...");
        }
        out
    }

    /// `depth` counts every level, `lists` only lists and objects in
    /// them, which past 16 levels likely hold themselves.
    fn write_repr(&self, out: &mut String, depth: u32, lists: u32) {
        if out.len() > MAX_TEXT {
            return;
        }
        match self {
            Value::Nil => out.push_str("nil"),
            Value::Bool(b) => _ = write!(out, "{b}"),
            Value::Int(n) => _ = write!(out, "{n}"),
            Value::Sized(width, bits) => _ = write!(out, "{}", width.value(*bits)),
            Value::Float(x) => out.push_str(&float_text(*x)),
            Value::Bytes(bytes) => {
                out.push_str("bytes([");
                for (i, byte) in bytes.borrow().iter().enumerate() {
                    if i > 0 {
                        out.push_str(", ");
                    }
                    _ = write!(out, "0x{byte:02x}");
                    if out.len() > MAX_TEXT {
                        return;
                    }
                }
                out.push_str("])");
            }
            Value::Char(c) => out.push_str(&quote_char(*c)),
            Value::Str(s) => out.push_str(&quote(s)),
            Value::List(items) => {
                // A list may hold itself.
                if lists > 16 {
                    out.push_str("[...]");
                    return;
                }
                out.push('[');
                for (i, item) in items.borrow().iter().enumerate() {
                    if i > 0 {
                        out.push_str(", ");
                    }
                    item.write_repr(out, depth + 1, lists + 1);
                    if out.len() > MAX_TEXT {
                        return;
                    }
                }
                out.push(']');
            }
            Value::Range(start, end) => _ = write!(out, "{start}..{end}"),
            Value::Record(record) => {
                if depth > MAX_RECORD_DEPTH {
                    _ = write!(out, "{} {{ ... }}", own_name(&record.name));
                    return;
                }
                _ = write!(out, "{} {{ ", own_name(&record.name));
                for (i, (field, value)) in record.fields.iter().enumerate() {
                    if i > 0 {
                        out.push_str(", ");
                    }
                    _ = write!(out, "{field}: ");
                    value.write_repr(out, depth + 1, lists);
                    if out.len() > MAX_TEXT {
                        return;
                    }
                }
                out.push_str(" }");
            }
            Value::Tuple(tuple) => {
                if depth > MAX_RECORD_DEPTH {
                    out.push_str("(...)");
                    return;
                }
                out.push('(');
                for (i, part) in tuple.parts.iter().enumerate() {
                    if i > 0 {
                        out.push_str(", ");
                    }
                    part.write_repr(out, depth + 1, lists);
                    if out.len() > MAX_TEXT {
                        return;
                    }
                }
                out.push(')');
            }
            // Map { "a": 1, "b": 2 }, Set { 1, 2 }.
            Value::Object(object) if let Some(entries) = Entries::of(object) => {
                if lists > 16 || depth > MAX_RECORD_DEPTH {
                    _ = write!(out, "{} {{ ... }}", object.name);
                    return;
                }
                _ = write!(out, "{} {{", object.name);
                let mut empty = true;
                for i in entries.numbers() {
                    out.push_str(if empty { " " } else { ", " });
                    empty = false;
                    entries.keys.borrow()[i].write_repr(out, depth + 1, lists + 1);
                    if &*object.name == "Map" {
                        out.push_str(": ");
                        entries.values.borrow()[i].write_repr(out, depth + 1, lists + 1);
                    }
                    if out.len() > MAX_TEXT {
                        return;
                    }
                }
                out.push_str(if empty { "}" } else { " }" });
            }
            Value::Object(object) => {
                if lists > 16 || depth > MAX_RECORD_DEPTH {
                    _ = write!(out, "{} {{ ... }}", own_name(&object.name));
                    return;
                }
                _ = write!(out, "{} {{ ", own_name(&object.name));
                for (i, (field, value)) in object.fields.borrow().iter().enumerate() {
                    if i > 0 {
                        out.push_str(", ");
                    }
                    _ = write!(out, "{field}: ");
                    value.write_repr(out, depth + 1, lists + 1);
                    if out.len() > MAX_TEXT {
                        return;
                    }
                }
                out.push_str(" }");
            }
            Value::Case(name, None) => out.push_str(own_name(name)),
            Value::Case(name, Some(value)) => {
                let name = own_name(name);
                if depth > MAX_RECORD_DEPTH {
                    _ = write!(out, "{name}(...)");
                    return;
                }
                _ = write!(out, "{name}(");
                value.write_repr(out, depth + 1, lists);
                out.push(')');
            }
            Value::Iter(_) => out.push_str("Iter"),
            Value::Fn(f) => {
                let params: Vec<_> = f.def.params.iter().map(|p| &*p.name).collect();
                match &f.def.name {
                    Some(name) => _ = write!(out, "fn {}({})", own_name(name), params.join(", ")),
                    None => _ = write!(out, "fn({})", params.join(", ")),
                }
            }
        }
    }
}

/// What a `text.rs` function writes into a buffer of `cap` bytes.
fn text_of(cap: usize, write: impl FnOnce(&mut text::Out)) -> String {
    let mut buf = vec![0u8; cap];
    let mut out = text::Out::new(&mut buf);
    write(&mut out);
    let len = out.len;
    buf.truncate(len);
    String::from_utf8(buf).expect("text.rs writes UTF-8")
}

/// A float as source text: always with a point or an exponent, so it
/// reads back as a float ([`text::float`], as compiled programs show it).
pub fn float_text(x: f64) -> String {
    text_of(32, |out| text::float(x, out))
}

/// A float as Rust's `{}` shows it: in full, never with an exponent.
pub fn float_plain(x: f64) -> String {
    text_of(330, |out| text::float_plain(x, out))
}

/// A character as a Squire literal: quoted, with escapes
/// ([`text::quote_char`]).
pub fn quote_char(c: char) -> String {
    text_of(16, |out| text::quote_char(u32::from(c), out))
}

/// A string as a Squire literal: quoted, with escapes ([`text::quote`]).
pub fn quote(s: &str) -> String {
    text_of(6 * s.len() + 2, |out| text::quote(s.as_bytes(), out))
}

/// A Map's entries (or a Set's items, its Map's keys), as the prelude's
/// class keeps them.
struct Entries {
    hashes: Rc<List>,
    keys: Rc<List>,
    values: Rc<List>,
    table: Rc<List>,
    tree: Rc<List>,
    root: usize,
}

/// How many places of a Map's table a search looks at, before the tree
/// (as the prelude's `Map.entry_of` and `Map.place`).
const MAX_PROBES: usize = 64;

impl Entries {
    fn of(object: &Object) -> Option<Entries> {
        let map = match &*object.name {
            "Map" => return Entries::of_map(object),
            "Set" => object.get("map")?,
            _ => return None,
        };
        match map {
            Value::Object(map) => Entries::of_map(&map),
            _ => None,
        }
    }

    fn of_map(map: &Object) -> Option<Entries> {
        let list = |name| match map.get(name) {
            Some(Value::List(list)) => Some(list),
            _ => None,
        };
        Some(Entries {
            hashes: list("hashes")?,
            keys: list("keys")?,
            values: list("values")?,
            table: list("table")?,
            tree: list("tree")?,
            root: match map.get("root") {
                Some(Value::Int(root)) => root as usize,
                _ => return None,
            },
        })
    }

    fn hash(&self, i: usize) -> i64 {
        match self.hashes.borrow()[i] {
            Value::Int(hash) => hash,
            _ => -1,
        }
    }

    /// The numbers of the entries that are not removed, in order.
    fn numbers(&self) -> impl Iterator<Item = usize> {
        (0..self.hashes.borrow().len()).filter(|&i| self.hash(i) >= 0)
    }

    /// Whether both have the same keys with the same values, in any
    /// order (the prelude's `Map.same`).
    fn same(&self, other: &Entries, depth: u32, lists: u32, work: &mut usize) -> Result<bool, String> {
        if self.numbers().count() != other.numbers().count() {
            return Ok(false);
        }
        for i in self.numbers() {
            let Some(j) = other.find(&self.keys.borrow()[i], self.hash(i), depth, lists, work)? else {
                return Ok(false);
            };
            if !equal_at(
                &self.values.borrow()[i],
                &other.values.borrow()[j],
                depth,
                lists,
                work,
            )? {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// The number of the entry with the key `key`, whose hash is `hash`
    /// (the prelude's `Map.entry_of`).
    fn find(
        &self,
        key: &Value,
        hash: i64,
        depth: u32,
        lists: u32,
        work: &mut usize,
    ) -> Result<Option<usize>, String> {
        let table = self.table.borrow();
        let start = hash as usize & (table.len() - 1);
        for at in start..start + MAX_PROBES {
            let Value::Int(number @ 1..) = table[at & (table.len() - 1)] else {
                return Ok(None);
            };
            let i = number as usize - 1;
            if self.hash(i) == hash && equal_at(key, &self.keys.borrow()[i], depth, lists, work)? {
                return Ok(Some(i));
            }
        }
        let mut number = self.root;
        while number != 0 {
            let i = number - 1;
            let order = order_at(key, &self.keys.borrow()[i], depth, work)?;
            let Value::Int(node) = self.tree.borrow()[number] else {
                break;
            };
            number = match order {
                Ordering::Less => node as usize & 0xfffff,
                Ordering::Equal => return Ok((self.hash(i) >= 0).then_some(i)),
                Ordering::Greater => (node >> 20) as usize & 0xfffff,
            };
        }
        Ok(None)
    }
}

/// Mix `part` into the hash `hash`, so that each bit of it changes about
/// half of the bits (MurmurHash3's finalizer): a Map uses the low bits.
/// Compiled programs hash the same way
/// (`$hash_mix` and `$hash_str` in rt.wat, `compile::helpers::hash`).
fn hash_mix(hash: u64, part: u64) -> u64 {
    let mut hash = hash ^ part;
    hash = (hash ^ (hash >> 33)).wrapping_mul(0xff51_afd7_ed55_8ccd);
    hash = (hash ^ (hash >> 33)).wrapping_mul(0xc4ce_b9fe_1a85_ec53);
    hash ^ (hash >> 33)
}

/// Mix `bytes` into the hash `hash`, and how many there are.
pub fn hash_bytes(hash: u64, bytes: &[u8]) -> u64 {
    let hash = bytes.iter().fold(hash, |hash, byte| {
        (hash ^ u64::from(*byte)).wrapping_mul(0x0000_0100_0000_01b3)
    });
    hash_mix(hash, bytes.len() as u64)
}

/// The hash of `value`, whose type has `Hash`: the same for equal
/// values. `work` counts what it looked at.
pub fn hash(value: &Value, work: &mut usize) -> Result<i64, String> {
    hash_at(value, 0, 0, work).map(|hash| hash as i64)
}

fn hash_at(value: &Value, hash: u64, depth: u32, work: &mut usize) -> Result<u64, String> {
    *work += 1;
    if *work > MAX_COMPARE {
        return Err("this value is too big to hash".into());
    }
    if depth > MAX_RECORD_DEPTH {
        return Err("this value is nested too deeply to hash".into());
    }
    let mut each = |values: &mut dyn Iterator<Item = &Value>, hash| {
        let mut hash = hash;
        for value in values {
            hash = hash_at(value, hash, depth + 1, work)?;
        }
        Ok::<_, String>(hash)
    };
    Ok(match value {
        Value::Nil => hash_mix(hash, 0),
        Value::Bool(b) => hash_mix(hash, u64::from(*b)),
        Value::Int(n) => hash_mix(hash, *n as u64),
        Value::Sized(width, bits) => hash_mix(hash, width.value(*bits) as u64),
        Value::Char(c) => hash_mix(hash, u64::from(*c)),
        Value::Str(s) => {
            *work += s.len() / 16;
            hash_bytes(hash, s.as_bytes())
        }
        Value::Range(start, end) => hash_mix(hash_mix(hash, *start as u64), *end as u64),
        Value::Tuple(tuple) => each(&mut tuple.parts.iter(), hash)?,
        Value::Record(record) => each(&mut record.fields.iter().map(|(_, value)| value), hash)?,
        // A case's name stands for it.
        Value::Case(name, held) => {
            let hash = hash_mix(hash, hash_bytes(0, name.as_bytes()));
            each(&mut held.iter().map(|held| held.value()), hash)?
        }
        Value::Float(_)
        | Value::Fn(_)
        | Value::Object(_)
        | Value::Iter(_)
        | Value::List(_)
        | Value::Bytes(_) => {
            return Err("this value cannot be hashed".into());
        }
    })
}

/// How `a` and `b`, of one type that has `Hash`, are ordered: `Equal`
/// only if they are equal. A Map orders keys that collide by it; compiled
/// programs do the same (`compile::helpers::order`). `work` counts what it
/// looked at.
pub fn order(a: &Value, b: &Value, work: &mut usize) -> Result<Ordering, String> {
    order_at(a, b, 0, work)
}

fn order_at(a: &Value, b: &Value, depth: u32, work: &mut usize) -> Result<Ordering, String> {
    *work += 1;
    if *work > MAX_COMPARE {
        return Err("these values are too big to compare".into());
    }
    if depth > MAX_RECORD_DEPTH {
        return Err("values nested too deeply to compare".into());
    }
    let mut each = |parts: &mut dyn Iterator<Item = (&Value, &Value)>| {
        for (a, b) in parts {
            let order = order_at(a, b, depth + 1, work)?;
            if order.is_ne() {
                return Ok(order);
            }
        }
        Ok::<_, String>(Ordering::Equal)
    };
    Ok(match (a, b) {
        (Value::Nil, Value::Nil) => Ordering::Equal,
        (Value::Bool(a), Value::Bool(b)) => a.cmp(b),
        (Value::Int(a), Value::Int(b)) => a.cmp(b),
        (Value::Sized(width, a), Value::Sized(_, b)) => width.value(*a).cmp(&width.value(*b)),
        (Value::Char(a), Value::Char(b)) => a.cmp(b),
        (Value::Str(a), Value::Str(b)) => {
            *work += a.len().min(b.len()) / 16;
            a.as_bytes().cmp(b.as_bytes())
        }
        (Value::Range(a, b), Value::Range(c, d)) => (a, b).cmp(&(c, d)),
        (Value::Tuple(a), Value::Tuple(b)) => each(&mut a.parts.iter().zip(b.parts.iter()))?,
        (Value::Record(a), Value::Record(b)) => each(
            &mut a
                .fields
                .iter()
                .zip(b.fields.iter())
                .map(|((_, a), (_, b))| (a, b)),
        )?,
        (Value::Case(a, x), Value::Case(b, y)) => match a.cmp(b) {
            Ordering::Equal => each(&mut x.iter().zip(y.iter()).map(|(x, y)| (x.value(), y.value())))?,
            order => order,
        },
        _ => return Err("these values have no order".into()),
    })
}

/// Whether `a` and `b` are equal: numbers by value (`1 == 1.0`), lists,
/// records, cases, Maps and Sets part by part, other objects only to
/// themselves. `work` counts the values it looked at.
pub fn equal(a: &Value, b: &Value, work: &mut usize) -> Result<bool, String> {
    equal_at(a, b, 0, 0, work)
}

fn equal_at(a: &Value, b: &Value, depth: u32, lists: u32, work: &mut usize) -> Result<bool, String> {
    *work += 1;
    if *work > MAX_COMPARE {
        return Err("these values are too big to compare".into());
    }
    Ok(match (a, b) {
        (Value::Nil, Value::Nil) => true,
        (Value::Bool(a), Value::Bool(b)) => a == b,
        (Value::Int(a), Value::Int(b)) => a == b,
        (Value::Sized(a, x), Value::Sized(b, y)) => a == b && x == y,
        (Value::Bytes(a), Value::Bytes(b)) => {
            if Rc::ptr_eq(a, b) {
                return Ok(true);
            }
            let (a, b) = (a.borrow(), b.borrow());
            *work += a.len().min(b.len()) / 16;
            *a == *b
        }
        (Value::Float(a), Value::Float(b)) => a == b,
        (Value::Int(a), Value::Float(b)) | (Value::Float(b), Value::Int(a)) => *a as f64 == *b,
        (Value::Char(a), Value::Char(b)) => a == b,
        (Value::Str(a), Value::Str(b)) => a == b,
        (Value::Range(a, b), Value::Range(c, d)) => (a, b) == (c, d),
        (Value::List(a), Value::List(b)) => {
            if Rc::ptr_eq(a, b) {
                return Ok(true);
            }
            if lists > 16 {
                return Err("lists nested too deeply to compare".into());
            }
            let (a, b) = (a.borrow(), b.borrow());
            if a.len() != b.len() {
                return Ok(false);
            }
            for (a, b) in a.iter().zip(b.iter()) {
                if !equal_at(a, b, depth + 1, lists + 1, work)? {
                    return Ok(false);
                }
            }
            true
        }
        (Value::Fn(a), Value::Fn(b)) => Rc::ptr_eq(a, b),
        (Value::Object(a), Value::Object(b)) => {
            if Rc::ptr_eq(a, b) {
                return Ok(true);
            }
            let (Some(a), Some(b)) = (Entries::of(a), Entries::of(b)) else {
                return Ok(false);
            };
            if lists > 16 || depth > MAX_RECORD_DEPTH {
                return Err("maps nested too deeply to compare".into());
            }
            a.same(&b, depth + 1, lists + 1, work)?
        }
        (Value::Record(a), Value::Record(b)) => {
            if Rc::ptr_eq(a, b) {
                return Ok(true);
            }
            if depth > MAX_RECORD_DEPTH {
                return Err("records nested too deeply to compare".into());
            }
            for ((_, a), (_, b)) in a.fields.iter().zip(b.fields.iter()) {
                if !equal_at(a, b, depth + 1, lists, work)? {
                    return Ok(false);
                }
            }
            true
        }
        (Value::Tuple(a), Value::Tuple(b)) => {
            if Rc::ptr_eq(a, b) {
                return Ok(true);
            }
            if depth > MAX_RECORD_DEPTH {
                return Err("tuples nested too deeply to compare".into());
            }
            for (a, b) in a.parts.iter().zip(b.parts.iter()) {
                if !equal_at(a, b, depth + 1, lists, work)? {
                    return Ok(false);
                }
            }
            true
        }
        (Value::Case(a, x), Value::Case(b, y)) => {
            if a != b {
                return Ok(false);
            }
            match (x, y) {
                (Some(x), Some(y)) => {
                    if depth > MAX_RECORD_DEPTH {
                        return Err("values nested too deeply to compare".into());
                    }
                    equal_at(x.value(), y.value(), depth + 1, lists, work)?
                }
                _ => true,
            }
        }
        _ => false,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn values_print_as_source() {
        assert_eq!(Value::Float(1.0).repr(), "1.0");
        assert_eq!(Value::Float(0.5).repr(), "0.5");
        assert_eq!(Value::Float(1e20).repr(), "1e20");
        assert_eq!(Value::Float(-2.5e-9).repr(), "-2.5e-9");
        assert_eq!(Value::Float(f64::NAN).repr(), "NaN");
        let list = Value::list(vec![Value::Int(1), Value::str("a\"b"), Value::Nil]);
        assert_eq!(list.repr(), r#"[1, "a\"b", nil]"#);
        assert_eq!(list.display(), list.repr());
        assert_eq!(Value::str("a\"b").display(), "a\"b");
        assert_eq!(Value::Range(0, 3).repr(), "0..3");
        let point = Value::Record(Rc::new(Record {
            name: "Point".into(),
            fields: Box::new([
                ("x".into(), Value::Int(1)),
                ("y".into(), Value::Case("None".into(), None)),
            ]),
            owns: false,
        }));
        assert_eq!(point.repr(), "Point { x: 1, y: None }");
        let some = Value::Case("Some".into(), Some(Held::new(Value::str("a"))));
        assert_eq!(some.display(), r#"Some("a")"#);
        assert_eq!(Value::of_int(Width::S8, -1).unwrap().repr(), "-1");
        assert_eq!(
            Value::of_int(Width::U64, u64::MAX.into()).unwrap().repr(),
            "18446744073709551615"
        );
        assert!(Value::of_int(Width::U8, 256).is_none());
        assert!(matches!(Value::of_int(Width::S64, -2), Some(Value::Int(-2))));
        assert_eq!(Value::bytes(vec![1, 255]).repr(), "bytes([0x01, 0xff])");
        assert_eq!(Value::bytes(vec![]).repr(), "bytes([])");
        let tuple = Value::tuple(vec![
            Value::Int(1),
            Value::tuple(vec![Value::str("a"), Value::Nil]),
        ]);
        assert_eq!(tuple.repr(), r#"(1, ("a", nil))"#);
        assert_eq!(equal(&tuple, &tuple.clone(), &mut 0), Ok(true));
    }

    /// The tree of a Map whose keys collide holds together, and stays
    /// shallow: a node's level is one above that of the one before it,
    /// and at least that of the one after it, but above the next after.
    #[test]
    fn colliding_keys_make_a_balanced_tree() {
        // Every key has the same hash.
        let mut session = crate::session::Session::default();
        for input in [
            "var m: Map<(Int, Int), Int> = Map()",
            "fn key(i: Int) -> (Int, Int) { (i, i.hash() ^ 5) }",
            "for i in 0..700 { m[key(i * 37 % 700)] = i }",
            "for i in 0..100 { let _ = m.remove(key(i * 5)); if i % 2 == 0 { m[key(i * 5)] = i } }",
        ] {
            let crate::session::Outcome::Done(lines) = session.eval(input) else {
                panic!("it is complete")
            };
            assert!(lines.iter().all(|line| !line.contains("error")), "{lines:?}");
        }
        let globals = session.interp.globals.borrow();
        let Value::Object(map) = &globals["m"] else {
            panic!("m is a Map")
        };
        let map = Entries::of(map).unwrap();
        assert_eq!(map.numbers().count(), 650);
        let node = |number: usize| match map.tree.borrow()[number] {
            Value::Int(node) => (
                node as usize & 0xfffff,
                (node >> 20) as usize & 0xfffff,
                node >> 40,
            ),
            _ => unreachable!(),
        };
        // Its numbers in order, each checked.
        let mut inside = Vec::new();
        let mut parts = vec![(map.root, false)];
        while let Some((number, open)) = parts.pop() {
            if number == 0 {
                continue;
            }
            if open {
                inside.push(number);
                continue;
            }
            let (before, after, level) = node(number);
            let past = node(after).1;
            assert_eq!(node(before).2, level - 1);
            assert!(node(after).2 == level || node(after).2 == level - 1);
            assert!(node(past).2 < level);
            parts.extend([(after, false), (number, true), (before, false)]);
        }
        assert!(inside.len() >= 650 - MAX_PROBES && node(map.root).2 <= 10);
        for pair in inside.windows(2) {
            let keys = map.keys.borrow();
            let order = order(&keys[pair[0] - 1], &keys[pair[1] - 1], &mut 0);
            assert_eq!(order, Ok(Ordering::Less));
        }
    }

    #[test]
    fn a_list_that_holds_itself_still_prints() {
        let list = Value::list(vec![]);
        let Value::List(items) = &list else { unreachable!() };
        items.borrow_mut().push(list.clone());
        assert!(list.repr().contains("[...]"));
        assert_eq!(equal(&list, &list.clone(), &mut 0), Ok(true));
        // Break the cycle so the test does not leak.
        items.borrow_mut().clear();
    }

    #[test]
    fn long_text_is_cut() {
        let big = Value::list(vec![Value::Int(123456); 100_000]);
        let text = big.repr();
        assert!(text.len() <= MAX_TEXT + 3 && text.ends_with("..."));
    }

    #[test]
    fn equality() {
        assert_eq!(equal(&Value::Int(1), &Value::Float(1.0), &mut 0), Ok(true));
        assert_eq!(equal(&Value::Int(1), &Value::str("1"), &mut 0), Ok(false));
        let a = Value::list(vec![Value::Int(1), Value::list(vec![Value::Nil])]);
        let b = Value::list(vec![Value::Int(1), Value::list(vec![Value::Nil])]);
        assert_eq!(equal(&a, &b, &mut 0), Ok(true));
        let byte = |n| Value::of_int(Width::U8, n).unwrap();
        assert_eq!(equal(&byte(1), &byte(1), &mut 0), Ok(true));
        assert_eq!(equal(&byte(1), &byte(2), &mut 0), Ok(false));
        assert_eq!(
            equal(&Value::bytes(vec![1, 2]), &Value::bytes(vec![1, 2]), &mut 0),
            Ok(true)
        );
        assert_eq!(
            equal(&Value::bytes(vec![1, 2]), &Value::bytes(vec![1]), &mut 0),
            Ok(false)
        );
    }
}
