//! Values, and how they print.

use crate::ast::{CaseName, FnDef};
use crate::interp::{Env, Made, Work, Writer};
use crate::package::{case_name, own_name};
use crate::text;
use crate::types::Width;
use std::cell::{Cell, RefCell, RefMut};
use std::cmp::Ordering;
use std::fmt::Write as _;
use std::rc::Rc;

/// The longest text a value prints as; longer text ends in `...`.
pub const MAX_TEXT: usize = 64 * 1024;

/// `text`, cut after `most` bytes (on a character's edge) and ending in
/// `...` if it is longer.
pub fn clip(mut text: String, most: usize) -> String {
    if text.len() > most {
        text.truncate(text.floor_char_boundary(most));
        text.push_str("...");
    }
    text
}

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
    Bytes(Rc<RefCell<Rc<Vec<u8>>>>),
    /// Sixteen bytes, which do not change.
    U8x16(Rc<[u8; 16]>),
    /// Which of sixteen bytes something holds for: the first is the lowest bit.
    Mask16(u16),
    /// Lists are shared and can change: `let b = a` makes `b` the same list.
    List(Rc<List>),
    /// An integer, a Bool or Bytes that nothing but `reveal` takes out: it does
    /// not show.
    Secret(Rc<Value>),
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
    /// An enum's case, and what it holds: `Some(1)`, `None`,
    /// `Rect { width: 1, height: 2 }`.
    Case(Rc<str>, Option<Rc<Held>>),
    /// An `Iter`: the call of the function that makes its items, which
    /// runs as they are asked for (once: the checker sees to that).
    Iter(Rc<IterCall>),
    /// What writes a Stream: in the prelude's `Stream`, its only owner.
    Writer(Rc<Writer>),
    /// What the prelude's `Task` holds.
    Started(Rc<Work>),
    /// A resource, or a list of them, that a function lent: only where
    /// something holds it, as what reads that gets the resource.
    Loan(Rc<Loan>),
}

/// One use of a resource, or of a list of them, which its owner so keeps
/// until this ends.
pub struct Loan {
    of: Value,
    ended: Cell<bool>,
}

impl Loan {
    /// End it, if it has not: gives whether it did.
    pub fn end(&self) -> bool {
        let ends = !self.ended.replace(true);
        if ends && let Some(uses) = self.of.uses() {
            uses.set(uses.get() - 1);
        }
        ends
    }
}

impl Drop for Loan {
    fn drop(&mut self) {
        self.end();
    }
}

/// The call an `Iter` is: the function whose result is the `Iter`, and
/// its arguments until a loop takes them to run it.
pub struct IterCall {
    /// The type parameters (as bits) of `f` that stand for resources.
    pub resources: u64,
    /// Whether something else owns its items, which it only lends.
    pub lends: bool,
    /// Whether what uses it holds each of those as a [`Loan`], so that it
    /// can lend it on.
    pub loans: Cell<bool>,
    pub f: Value,
    pub args: RefCell<Option<Vec<Value>>>,
    /// The resources that the calls that made it use, until the loop or the
    /// call that uses it takes them, to give up when it is done.
    pub made: RefCell<Made>,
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
    /// Other lists can have the same items: the first to change copies them.
    pub items: RefCell<Rc<Vec<Value>>>,
    pub owns: bool,
    /// How many loops are walking the list where it is (see
    /// [`crate::interp`]'s `lend`).
    pub walkers: Cell<u32>,
    /// How many times it is lent now, if it is of resources.
    pub lent: Cell<u32>,
}

impl List {
    /// The items, to change: this list's alone.
    pub fn change(&self) -> RefMut<'_, Vec<Value>> {
        let mut items = self.items.borrow_mut();
        if Rc::get_mut(&mut items).is_none() {
            *items = Rc::new(copied(&items));
        }
        RefMut::map(items, |items| Rc::get_mut(items).expect("just made"))
    }
}

/// Copies of a list's items, for another list: an item that is a list
/// then has two names.
pub fn copied(items: &[Value]) -> Vec<Value> {
    items.iter().map(Value::second_name).collect()
}

impl std::ops::Deref for List {
    type Target = RefCell<Rc<Vec<Value>>>;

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
    /// For a generic resource, its type parameters (as bits) that stand
    /// for resources, for its `drop`.
    pub resources: u64,
    /// How many times it is lent now (see [`crate::interp`]'s `lend`).
    pub lent: Cell<u32>,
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

/// What a case holds: `1` in `Some(1)`, or the fields of `Rect { width:
/// 1, height: 2 }`, as a record.
pub struct Held {
    value: Value,
    /// Whether the value is the case's own named fields (a record no
    /// program sees), rather than one value.
    named: bool,
    /// The value's [`Value::resource_ptr`], found once: a case can hold
    /// another of its type (`S(S(S(Z)))`), and walking such a chain each
    /// time made dropping or replacing one in a loop quadratic. What a
    /// case holds never changes, and neither does whether a record, list
    /// or object holds resources, so it stays right.
    resource: Option<*const ()>,
    /// Whether the value is or holds a [`Loan`].
    has_loan: bool,
}

impl Held {
    pub fn new(value: Value) -> Rc<Held> {
        Held::of(value, false)
    }

    fn of(value: Value, named: bool) -> Rc<Held> {
        Rc::new(Held {
            resource: value.resource_ptr(),
            has_loan: value.has_loan(),
            value,
            named,
        })
    }

    /// The `fields` of the case `case` of the enum `owner`: a record named
    /// as the one that stands for them in WIT (`ShapeRect`).
    pub fn with_fields(case: &CaseName, fields: Fields) -> Rc<Held> {
        let value = Value::record(case.full().replace('.', "").into(), fields);
        Held::named(value)
    }

    /// The fields of a case, already a record.
    pub fn named(value: Value) -> Rc<Held> {
        Held::of(value, true)
    }

    /// The case's named fields, if it has them.
    pub fn fields(&self) -> Option<&Record> {
        match &self.value {
            Value::Record(record) if self.named => Some(record),
            _ => None,
        }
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
                if let Ok(list) = Rc::try_unwrap(list)
                    && let Ok(items) = Rc::try_unwrap(list.items.into_inner())
                {
                    stack.extend(items);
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
    /// The record `name` with `fields`, in the order its type defines them.
    pub fn record(name: Rc<str>, fields: Fields) -> Value {
        let owns = fields.iter().any(|(_, value)| value.holds_resource());
        Value::Record(Rc::new(Record { name, fields, owns }))
    }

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
            Value::Loan(loan) => loan.of.resource_ptr(),
            _ => None,
        }
    }

    /// How many times this resource, or list of them, is lent now.
    pub fn uses(&self) -> Option<&Cell<u32>> {
        match self {
            Value::Object(object) if object.resource => Some(&object.lent),
            Value::List(list) if list.owns => Some(&list.lent),
            _ => None,
        }
    }

    /// Whether it is or holds a [`Loan`].
    pub fn has_loan(&self) -> bool {
        match self {
            Value::Loan(_) => true,
            Value::Record(record) if record.owns => record.fields.iter().any(|(_, value)| value.has_loan()),
            Value::Tuple(tuple) if tuple.owns => tuple.parts.iter().any(Value::has_loan),
            Value::Case(_, Some(held)) => held.has_loan,
            _ => false,
        }
    }

    /// The value with each resource in it (but for those in another's
    /// fields, or in a list) lent once more.
    pub fn loaned(&self) -> Value {
        self.with_resources(&|resource| {
            let of = resource.seen();
            let uses = of.uses().expect("a resource, or a list of them");
            uses.set(uses.get() + 1);
            let ended = Cell::new(false);
            Value::Loan(Rc::new(Loan { of, ended }))
        })
    }

    /// The value as code that does not hold it sees it: with the resources
    /// themselves in it, where it has loans of them.
    pub fn seen(&self) -> Value {
        match self {
            Value::Loan(loan) => loan.of.clone(),
            value if value.has_loan() => value.with_resources(&Value::seen),
            value => value.clone(),
        }
    }

    /// The value with `change` of each resource, or list of them, that it
    /// is or has in it.
    fn with_resources(&self, change: &impl Fn(&Value) -> Value) -> Value {
        if !self.holds_resource() {
            return self.clone();
        }
        let fields = |record: &Record| {
            let changed = |(name, value): &(Rc<str>, Value)| (name.clone(), value.with_resources(change));
            Value::record(record.name.clone(), record.fields.iter().map(changed).collect())
        };
        match self {
            Value::Record(record) => fields(record),
            Value::Tuple(tuple) => Value::tuple(
                tuple
                    .parts
                    .iter()
                    .map(|part| part.with_resources(change))
                    .collect(),
            ),
            Value::Case(case, Some(held)) => Value::Case(
                case.clone(),
                Some(match held.fields() {
                    Some(record) => Held::named(fields(record)),
                    None => Held::new(held.value().with_resources(change)),
                }),
            ),
            resource => change(resource),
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
        Value::Bytes(Rc::new(RefCell::new(Rc::new(bytes))))
    }

    /// `value`, as a secret.
    pub fn secret(value: Value) -> Value {
        Value::Secret(Rc::new(value))
    }

    /// What the value is a secret of, or itself.
    pub fn open(&self) -> &Value {
        match self {
            Value::Secret(of) => of,
            value => value,
        }
    }

    /// Another name for the value. For a list (or Bytes, a Map or a Set)
    /// that is a list with the same items, and the first of the two to
    /// change copies them.
    pub fn second_name(&self) -> Value {
        match self {
            Value::List(list) if !list.owns => Value::List(Rc::new(List {
                items: RefCell::new(list.borrow().clone()),
                owns: false,
                walkers: Default::default(),
                lent: Default::default(),
            })),
            Value::Bytes(bytes) => Value::Bytes(Rc::new(RefCell::new(bytes.borrow().clone()))),
            Value::Secret(of) => Value::secret(of.second_name()),
            Value::Object(object) if matches!(&*object.name, "Map" | "Set") => {
                let fields = object.fields.borrow();
                Value::Object(Rc::new(Object {
                    name: object.name.clone(),
                    fields: RefCell::new(fields.iter().map(|(f, v)| (f.clone(), v.second_name())).collect()),
                    resource: object.resource,
                    resources: object.resources,
                    lent: Default::default(),
                }))
            }
            value => value.clone(),
        }
    }

    /// What `take` leaves where it takes the value from: None, or an empty
    /// list, Bytes, Map or Set.
    pub fn emptied(&self) -> Value {
        match self {
            Value::List(list) => Value::list_of(Vec::new(), list.owns),
            Value::Bytes(_) => Value::bytes(Vec::new()),
            Value::Secret(of) => Value::secret(of.emptied()),
            // A Map's lists and how many keys it has, or a Set's Map.
            Value::Object(object) => Value::Object(Rc::new(Object {
                name: object.name.clone(),
                fields: RefCell::new(
                    object
                        .fields
                        .borrow()
                        .iter()
                        .map(|(f, v)| (f.clone(), v.emptied()))
                        .collect(),
                ),
                resource: false,
                resources: 0,
                lent: Default::default(),
            })),
            Value::Int(_) => Value::Int(0),
            _ => Value::Case("Option.None".into(), None),
        }
    }

    /// Give a list items of its own, as code is to change one where it is:
    /// `xs[0].push(1)`.
    pub fn own_items(&self) {
        if let Value::List(list) = self
            && !list.owns
        {
            drop(list.change());
        }
    }

    /// The length of a list or Bytes that shares its items, so that the
    /// next change copies them.
    pub fn shared_len(&self) -> Option<usize> {
        match self.open() {
            Value::List(list) => {
                let items = list.borrow();
                (Rc::strong_count(&items) > 1).then(|| items.len())
            }
            Value::Bytes(bytes) => {
                let bytes = bytes.borrow();
                (Rc::strong_count(&bytes) > 1).then(|| bytes.len())
            }
            _ => None,
        }
    }

    pub fn list(items: Vec<Value>) -> Value {
        Value::list_of(items, false)
    }

    /// A list, of resources if `owns`.
    pub fn list_of(items: Vec<Value>, owns: bool) -> Value {
        Value::List(Rc::new(List {
            items: RefCell::new(Rc::new(items)),
            owns,
            walkers: Default::default(),
            lent: Default::default(),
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

    /// It as code that makes it (`squire expand`), or why there is none.
    pub fn as_code(&self) -> Result<String, &'static str> {
        let mut code = String::new();
        match value_code(self, &mut code) {
            true => Ok(code),
            false if code.len() > LONGEST => Err("is too long to show"),
            false => Err("holds what code cannot write"),
        }
    }

    /// How the REPL shows the value: strings quoted, as source text.
    pub fn repr(&self) -> String {
        let mut out = String::new();
        self.write_repr(&mut out, 0, 0);
        clip(out, MAX_TEXT)
    }

    /// `depth` counts every level, `lists` only lists and objects in
    /// them, which past 16 levels likely hold themselves.
    fn write_repr(&self, out: &mut String, depth: u32, lists: u32) {
        if out.len() > MAX_TEXT {
            return;
        }
        match self {
            Value::Secret(_) => out.push_str("secret"),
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
            Value::U8x16(bytes) => {
                out.push_str("u8x16([");
                for (i, byte) in bytes.iter().enumerate() {
                    _ = write!(out, "{}0x{byte:02x}", if i > 0 { ", " } else { "" });
                }
                out.push_str("])");
            }
            // The first byte's comes first.
            Value::Mask16(bits) => _ = write!(out, "mask16({:016b})", bits.reverse_bits()),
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
            Value::Record(record) => write_fields(own_name(&record.name), record, out, depth, lists),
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
            Value::Case(name, None) => out.push_str(case_name(name)),
            Value::Case(name, Some(value)) => {
                if let Some(record) = value.fields() {
                    return write_fields(case_name(name), record, out, depth, lists);
                }
                let name = case_name(name);
                if depth > MAX_RECORD_DEPTH {
                    _ = write!(out, "{name}(...)");
                    return;
                }
                _ = write!(out, "{name}(");
                value.write_repr(out, depth + 1, lists);
                out.push(')');
            }
            Value::Iter(_) => out.push_str("Iter"),
            Value::Writer(_) => out.push_str("Writer"),
            Value::Started(_) => out.push_str("Task"),
            Value::Loan(loan) => loan.of.write_repr(out, depth, lists),
            Value::Fn(f) => out.push_str(&f.def.shown()),
        }
    }
}

/// Write `name { field: value, ... }`: a record, or a case with named
/// fields.
fn write_fields(name: &str, record: &Record, out: &mut String, depth: u32, lists: u32) {
    if depth > MAX_RECORD_DEPTH {
        _ = write!(out, "{name} {{ ... }}");
        return;
    }
    _ = write!(out, "{name} {{ ");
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
}

/// How many places of a Map's table a search looks at, before the tree
/// (as the prelude's `Map.search` and `Map.place`).
const MAX_PROBES: i64 = 64;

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
    fn same<E>(
        &self,
        other: &Entries,
        depth: u32,
        lists: u32,
        comparing: &mut Comparing<E>,
    ) -> Result<bool, Stopped<E>> {
        if self.numbers().count() != other.numbers().count() {
            return Ok(false);
        }
        for i in self.numbers() {
            let Some(j) = other.find(&self.keys.borrow()[i], self.hash(i), depth, lists, comparing)? else {
                return Ok(false);
            };
            if !equal_at(
                &self.values.borrow()[i],
                &other.values.borrow()[j],
                depth,
                lists,
                comparing,
            )? {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// The number of the entry with the key `key` (the prelude's
    /// `Map.search`). `code` is its hash, or 0 if that is not worked out.
    fn find<E>(
        &self,
        key: &Value,
        code: i64,
        depth: u32,
        lists: u32,
        comparing: &mut Comparing<E>,
    ) -> Result<Option<usize>, Stopped<E>> {
        let table = self.table.borrow();
        if table.is_empty() {
            for i in self.numbers() {
                if equal_at(key, &self.keys.borrow()[i], depth, lists, comparing)? {
                    return Ok(Some(i));
                }
            }
            return Ok(None);
        }
        let code = match code {
            // The limit on work is for comparing: compiled programs hash the
            // key too, and have no limit.
            0 => hash(key, &mut 0).map_err(|_| Stopped::TooMuch("a key is too big to hash"))? & i64::MAX,
            code => code,
        };
        let mask = table.len() as i64 - 1;
        let mut at = code & mask;
        for step in 1..=MAX_PROBES {
            let number = int_at(&table, at);
            if number == 0 {
                return Ok(None);
            }
            let i = number as usize - 1;
            if self.hash(i) == code && equal_at(key, &self.keys.borrow()[i], depth, lists, comparing)? {
                return Ok(Some(i));
            }
            at = (at + step) & mask;
        }
        let tree = self.tree.borrow();
        let node = |number: usize| int_at(&tree, number as i64);
        let mut number = node(0) as usize;
        while number != 0 {
            let i = number - 1;
            let order = compare(
                key,
                &self.keys.borrow()[i],
                Floats::Placed,
                &by_name,
                comparing.work,
            )
            .map_err(Stopped::TooMuch)?;
            number = match order {
                Some(Ordering::Less) => (node(number) & BEFORE) as usize,
                Some(Ordering::Equal) if self.hash(i) >= 0 => return Ok(Some(i)),
                _ => (node(number) >> 20 & BEFORE) as usize,
            };
        }
        Ok(None)
    }
}

/// Item `i` of a Map's list of Ints, or 0 past its end.
fn int_at(list: &[Value], i: i64) -> i64 {
    match list.get(i as usize) {
        Some(Value::Int(n)) => *n,
        _ => 0,
    }
}

/// Put entry `number` in a Map's tree at the end of `path` (the prelude's
/// `Map.search` and `Map.place`). Compiled programs do it as `$graft` in
/// rt.wat, which says how the tree stays balanced.
pub fn graft(tree: &mut [Value], path: i64, number: i64) {
    let top = int_at(tree, 0);
    tree[0] = Value::Int(graft_at(tree, top, path, number));
}

/// A Map's tree node is `before | after << 20 | level << 40`.
const BEFORE: i64 = 0xfffff;
const AFTER: i64 = BEFORE << 20;

fn graft_at(tree: &mut [Value], mut top: i64, path: i64, number: i64) -> i64 {
    if top == 0 {
        tree[number as usize] = Value::Int(1 << 40);
        return number;
    }
    let mut node = int_at(tree, top);
    let level = node >> 40;
    if path & 1 == 0 {
        let next = graft_at(tree, node & BEFORE, path >> 1, number);
        node = node & !BEFORE | next;
        let other = int_at(tree, next);
        if other >> 40 == level {
            // The one before it is level with it, so goes on top of it.
            tree[top as usize] = Value::Int(node & !BEFORE | other >> 20 & BEFORE);
            node = other & !AFTER | top << 20;
            top = next;
        }
    } else {
        let next = graft_at(tree, node >> 20 & BEFORE, path >> 1, number);
        node = node & !AFTER | next << 20;
    }
    let next = node >> 20 & BEFORE;
    let other = int_at(tree, next);
    if int_at(tree, other >> 20 & BEFORE) >> 40 == level {
        // Of three level in a row, the middle one goes on top, a level up.
        tree[top as usize] = Value::Int(node & !AFTER | (other & BEFORE) << 20);
        tree[next as usize] = Value::Int((other & !BEFORE | top) + (1 << 40));
        return next;
    }
    tree[top as usize] = Value::Int(node);
    top
}

/// Mix `part` into the hash `hash`, so that each bit of it changes about
/// half of the bits (MurmurHash3's finalizer): a Map uses the low bits.
/// Compiled programs hash the same way
/// (`$hash_mix` and `$hash_str` in rt.wat, `lang/parser/comparing.sq`).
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
    hash_at(value, 0, 0, 0, work).map(|hash| hash as i64)
}

/// `depth` and `lists` count as for [`equal_at`], so that a value with a hash
/// is one that can be compared.
fn hash_at(value: &Value, hash: u64, depth: u32, lists: u32, work: &mut usize) -> Result<u64, String> {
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
            hash = hash_at(value, hash, depth + 1, lists, work)?;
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
        Value::Bytes(bytes) => {
            let bytes = bytes.borrow();
            *work += bytes.len() / 16;
            hash_bytes(hash, &bytes)
        }
        // How long it is, so that where one list ends and the next starts counts.
        Value::List(list) => {
            if lists > 16 {
                return Err("this value is nested too deeply to hash".into());
            }
            let items = list.borrow();
            let mut hash = hash_mix(hash, items.len() as u64);
            for item in items.iter() {
                hash = hash_at(item, hash, depth + 1, lists + 1, work)?;
            }
            hash
        }
        Value::Tuple(tuple) => each(&mut tuple.parts.iter(), hash)?,
        Value::Record(record) => each(&mut record.fields.iter().map(|(_, value)| value), hash)?,
        // A case's own name stands for it.
        Value::Case(name, held) => {
            let hash = hash_mix(hash, hash_bytes(0, case_name(name).as_bytes()));
            match held.as_ref().and_then(|held| held.fields()) {
                Some(record) => each(&mut record.fields.iter().map(|(_, value)| value), hash)?,
                None => each(&mut held.iter().map(|held| held.value()), hash)?,
            }
        }
        Value::Float(_)
        | Value::Fn(_)
        | Value::Object(_)
        | Value::Iter(_)
        | Value::Writer(_)
        | Value::Started(_)
        | Value::Loan(_)
        | Value::U8x16(_)
        | Value::Mask16(_)
        | Value::Secret(_) => {
            return Err("this value cannot be hashed".into());
        }
    })
}

/// How [`compare`] orders Floats.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Floats {
    /// As numbers, like `<`: NaN is not before, after or equal to anything.
    Numbers,
    /// Each at a place of its own, like `sort`: -0.0 before 0.0, and NaNs
    /// at the ends.
    Placed,
}

/// How [`compare`] orders two different cases of an enum, given their whole
/// names.
pub type Cases<'a> = dyn Fn(&str, &str) -> Ordering + 'a;

/// The [`Cases`] of a Map's keys: no program sees how a Map orders them, so
/// it takes the names. (Compiled programs take the order of declaration.)
pub fn by_name(a: &str, b: &str) -> Ordering {
    a.cmp(b)
}

/// Which of two values of one type that has `Ord`, or is a Map's key, comes
/// first: of records and tuples, by the first field or part that differs; of
/// lists, by the first item, or the one that ends first; of enums, by the
/// case, as `cases` says, and then by what it holds.
/// None if that is a NaN, as [`Floats::Numbers`]. It adds the values and
/// bytes it looked at to `work`, and fails if there are too many values or
/// they are nested too deeply.
pub fn compare(
    a: &Value,
    b: &Value,
    floats: Floats,
    cases: &Cases,
    work: &mut usize,
) -> Result<Option<Ordering>, &'static str> {
    Comparison {
        floats,
        cases,
        values: 0,
        work,
    }
    .order(a, b, 0, 0)
}

struct Comparison<'a> {
    floats: Floats,
    cases: &'a Cases<'a>,
    /// How many values it looked at.
    values: usize,
    work: &'a mut usize,
}

impl Comparison<'_> {
    /// [`compare`], of values that are `depth` deep in those it was given, and
    /// `lists` lists deep.
    fn order(
        &mut self,
        a: &Value,
        b: &Value,
        depth: u32,
        lists: u32,
    ) -> Result<Option<Ordering>, &'static str> {
        self.values += 1;
        *self.work += 1;
        if self.values > MAX_COMPARE {
            return Err("these values are too big to compare");
        }
        if depth > MAX_RECORD_DEPTH {
            return Err("values nested too deeply to compare");
        }
        Ok(match (a, b) {
            (Value::Float(a), Value::Float(b)) if self.floats == Floats::Placed => Some(a.total_cmp(b)),
            (Value::Float(a), Value::Float(b)) => a.partial_cmp(b),
            (Value::Nil, Value::Nil) => Some(Ordering::Equal),
            (Value::Bool(a), Value::Bool(b)) => Some(a.cmp(b)),
            (Value::Char(a), Value::Char(b)) => Some(a.cmp(b)),
            (Value::Range(a, b), Value::Range(c, d)) => Some((a, b).cmp(&(c, d))),
            (Value::Case(a, _), Value::Case(b, _)) if a != b => Some((self.cases)(a, b)),
            (Value::Case(_, Some(a)), Value::Case(_, Some(b))) => {
                // Named fields are the case's own, no deeper than it.
                let inner = if a.named { depth } else { depth + 1 };
                self.order(a.value(), b.value(), inner, lists)?
            }
            (Value::Case(..), Value::Case(..)) => Some(Ordering::Equal),
            (Value::Str(a), Value::Str(b)) => {
                *self.work += a.len().min(b.len());
                Some(a.cmp(b))
            }
            (Value::Bytes(a), Value::Bytes(b)) => {
                let (a, b) = (a.borrow(), b.borrow());
                *self.work += a.len().min(b.len());
                Some(a.cmp(&*b))
            }
            (Value::List(a), Value::List(b)) => {
                if lists > 16 {
                    return Err("lists nested too deeply to compare");
                }
                let (a, b) = (a.borrow(), b.borrow());
                match self.first(&mut a.iter().zip(b.iter()), depth, lists + 1)? {
                    // The one that ends first.
                    Some(Ordering::Equal) => Some(a.len().cmp(&b.len())),
                    decided => decided,
                }
            }
            (Value::Tuple(a), Value::Tuple(b)) => {
                self.first(&mut a.parts.iter().zip(&b.parts), depth, lists)?
            }
            (Value::Record(a), Value::Record(b)) => {
                let fields = a.fields.iter().zip(&b.fields);
                self.first(&mut fields.map(|((_, a), (_, b))| (a, b)), depth, lists)?
            }
            _ => match (a.int(), b.int()) {
                (Some((_, a)), Some((_, b))) => Some(a.cmp(&b)),
                _ => None,
            },
        })
    }

    /// How the first of `pairs` that differs compares. They are the parts of
    /// two values that are `depth` deep.
    fn first(
        &mut self,
        pairs: &mut dyn Iterator<Item = (&Value, &Value)>,
        depth: u32,
        lists: u32,
    ) -> Result<Option<Ordering>, &'static str> {
        for (a, b) in pairs {
            match self.order(a, b, depth + 1, lists)? {
                Some(Ordering::Equal) => {}
                decided => return Ok(decided),
            }
        }
        Ok(Some(Ordering::Equal))
    }
}

/// A sorted copy of `items`, equal ones in the order they were. `follows`
/// says whether its first argument comes after its second, and can fail
/// (the standard library's sorts take no comparison that does).
pub fn sorted(
    items: &[Value],
    follows: &mut dyn FnMut(&Value, &Value) -> Result<bool, &'static str>,
) -> Result<Vec<Value>, &'static str> {
    if items.len() < 2 {
        return Ok(items.to_vec());
    }
    let (left, right) = items.split_at(items.len() / 2);
    let left = sorted(left, follows)?;
    let mut left = left.into_iter().peekable();
    let mut out = Vec::with_capacity(items.len());
    for item in sorted(right, follows)? {
        while let Some(first) = left.peek()
            && !follows(first, &item)?
        {
            out.extend(left.next());
        }
        out.push(item);
    }
    out.extend(left);
    Ok(out)
}

/// How `equal` compares two different objects of a class that says when two
/// are: with its `impl Eq`. It gets how deep in the values they are.
pub type ByEq<'a, E> = dyn FnMut(&Rc<Object>, &Rc<Object>, u32) -> Result<bool, E> + 'a;

/// Why two values could not be compared.
#[derive(Debug, PartialEq)]
pub enum Stopped<E> {
    /// They are too big, or nested too deeply.
    TooMuch(&'static str),
    /// An `eq` failed.
    Eq(E),
}

struct Comparing<'a, E> {
    /// How many values it looked at.
    work: &'a mut usize,
    by_eq: &'a mut ByEq<'a, E>,
}

/// Whether `a` and `b` are equal: numbers by value (`1 == 1.0`), lists,
/// records, cases, Maps and Sets part by part, other objects as `by_eq`
/// says (one is always equal to itself). `work` counts the values it
/// looked at.
pub fn equal<'a, E>(
    a: &Value,
    b: &Value,
    work: &'a mut usize,
    by_eq: &'a mut ByEq<'a, E>,
) -> Result<bool, Stopped<E>> {
    equal_at(a, b, 0, 0, &mut Comparing { work, by_eq })
}

fn equal_at<E>(
    a: &Value,
    b: &Value,
    depth: u32,
    lists: u32,
    comparing: &mut Comparing<E>,
) -> Result<bool, Stopped<E>> {
    *comparing.work += 1;
    if *comparing.work > MAX_COMPARE {
        return Err(Stopped::TooMuch("these values are too big to compare"));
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
            *comparing.work += a.len().min(b.len()) / 16;
            *a == *b
        }
        // Only for what a property says of a function: code cannot ask.
        (Value::Secret(a), Value::Secret(b)) => equal_at(a, b, depth, lists, comparing)?,
        (Value::U8x16(a), Value::U8x16(b)) => a == b,
        (Value::Mask16(a), Value::Mask16(b)) => a == b,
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
                return Err(Stopped::TooMuch("lists nested too deeply to compare"));
            }
            let (a, b) = (a.borrow(), b.borrow());
            if a.len() != b.len() {
                return Ok(false);
            }
            for (a, b) in a.iter().zip(b.iter()) {
                if !equal_at(a, b, depth + 1, lists + 1, comparing)? {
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
                return (comparing.by_eq)(a, b, depth).map_err(Stopped::Eq);
            };
            if lists > 16 || depth > MAX_RECORD_DEPTH {
                return Err(Stopped::TooMuch("maps nested too deeply to compare"));
            }
            a.same(&b, depth + 1, lists + 1, comparing)?
        }
        (Value::Record(a), Value::Record(b)) => {
            if Rc::ptr_eq(a, b) {
                return Ok(true);
            }
            if depth > MAX_RECORD_DEPTH {
                return Err(Stopped::TooMuch("records nested too deeply to compare"));
            }
            for ((_, a), (_, b)) in a.fields.iter().zip(b.fields.iter()) {
                if !equal_at(a, b, depth + 1, lists, comparing)? {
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
                return Err(Stopped::TooMuch("tuples nested too deeply to compare"));
            }
            for (a, b) in a.parts.iter().zip(b.parts.iter()) {
                if !equal_at(a, b, depth + 1, lists, comparing)? {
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
                        return Err(Stopped::TooMuch("values nested too deeply to compare"));
                    }
                    // Named fields are the case's own, no deeper than it.
                    let inner = if x.named { depth } else { depth + 1 };
                    equal_at(x.value(), y.value(), inner, lists, comparing)?
                }
                _ => true,
            }
        }
        _ => false,
    })
}

/// How long a const's value can be, as code, to be shown.
const LONGEST: usize = 64 * 1024;

/// A value as code that makes it, written into `out`: false if it is too
/// long to show, or holds what code cannot write (a function, an object).
fn value_code(value: &Value, out: &mut String) -> bool {
    let shown = match value {
        Value::Nil => {
            out.push_str("nil");
            true
        }
        Value::Bool(_) | Value::Int(_) | Value::Float(_) | Value::Char(_) | Value::Range(..) => {
            out.push_str(&value.repr());
            true
        }
        Value::Sized(width, bits) => {
            let _ = write!(out, "{}({})", width.name().to_lowercase(), width.value(*bits));
            true
        }
        Value::Str(text) => {
            let _ = write!(out, "\"{}\"", in_quotes(text));
            true
        }
        Value::Bytes(bytes) => {
            out.push_str("bytes([");
            for (i, byte) in bytes.borrow().iter().enumerate() {
                let _ = write!(out, "{}u8({byte})", if i > 0 { ", " } else { "" });
                if out.len() > LONGEST {
                    return false;
                }
            }
            out.push_str("])");
            true
        }
        Value::List(items) => {
            out.push('[');
            let shown = values_code(items.borrow().iter(), out);
            out.push(']');
            shown
        }
        Value::Tuple(tuple) => {
            out.push('(');
            let shown = values_code(tuple.parts.iter(), out);
            out.push(')');
            shown
        }
        Value::Record(record) => {
            out.push_str(own_name(&record.name));
            fields_code(&record.fields, out)
        }
        Value::Case(name, held) => {
            let (of, case) = name.rsplit_once('.').unwrap_or(("", name));
            match own_name(of) {
                "" | "Option" | "Result" => out.push_str(case),
                of => {
                    let _ = write!(out, "{of}.{case}");
                }
            }
            match held {
                None => true,
                Some(held) if let Some(record) = held.fields() => fields_code(&record.fields, out),
                Some(held) => {
                    out.push('(');
                    let shown = value_code(held.value(), out);
                    out.push(')');
                    shown
                }
            }
        }
        _ => false,
    };
    shown && out.len() <= LONGEST
}

/// Values as code, with commas between.
fn values_code<'a>(values: impl Iterator<Item = &'a Value>, out: &mut String) -> bool {
    for (i, value) in values.enumerate() {
        if i > 0 {
            out.push_str(", ");
        }
        if !value_code(value, out) || out.len() > LONGEST {
            return false;
        }
    }
    true
}

/// A record's fields as code: ` { x: 1, y: 2 }`.
fn fields_code(fields: &[(Rc<str>, Value)], out: &mut String) -> bool {
    out.push_str(" {");
    for (i, (name, value)) in fields.iter().enumerate() {
        out.push_str(if i > 0 { ", " } else { " " });
        let _ = write!(out, "{name}: ");
        if !value_code(value, out) {
            return false;
        }
    }
    out.push_str(if fields.is_empty() { "}" } else { " }" });
    true
}

/// The text of a string literal between its quotes: with `{` and `}` doubled, as they start
/// and end code in it.
fn in_quotes(text: &str) -> String {
    let quoted = format!("{text:?}");
    quoted[1..quoted.len() - 1].replace('{', "{{").replace('}', "}}")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Whether two values without objects are equal.
    fn same(a: &Value, b: &Value) -> Result<bool, Stopped<()>> {
        equal(a, b, &mut 0, &mut |_, _, _| Err(()))
    }

    #[test]
    fn consts_show_values_as_code() {
        let source = "record P { x: Int, y: Str }\nenum Kind { File, Folder { size: Int } }\nconst A = \"{{x}}\\n\"\nconst B: List<U32> = [u32(1), u32(2)]\nconst C = P { x: -1, y: \"\" }\nconst D = (Kind.Folder { size: 2 }, Kind.File, Some('a'), 1.5)\nconst E = bytes([u8(1), u8(255)])\nconst F = bytes(100000)\nprint(A, B, C, D, E, F)\n";
        let all = crate::testing::expanded(&source.into()).unwrap();
        let codes: Vec<String> = all.into_iter().map(|one| one.code).collect();
        assert_eq!(
            codes,
            [
                "const A = \"{{x}}\\n\"",
                "const B: List<U32> = [u32(1), u32(2)]",
                "const C = P { x: -1, y: \"\" }",
                "const D = (Kind.Folder { size: 2 }, Kind.File, Some('a'), 1.5)",
                "const E = bytes([u8(1), u8(255)])",
                "// F is too long to show",
            ]
        );
    }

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
                ("y".into(), Value::Case("Option.None".into(), None)),
            ]),
            owns: false,
        }));
        assert_eq!(point.repr(), "Point { x: 1, y: None }");
        let some = Value::Case("Option.Some".into(), Some(Held::new(Value::str("a"))));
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
        assert_eq!(same(&tuple, &tuple.clone()), Ok(true));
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
        let root = node(0).0;
        let mut parts = vec![(root, false)];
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
        assert!(inside.len() >= 650 - MAX_PROBES as usize && node(root).2 <= 10);
        for pair in inside.windows(2) {
            let keys = map.keys.borrow();
            let order = compare(
                &keys[pair[0] - 1],
                &keys[pair[1] - 1],
                Floats::Placed,
                &by_name,
                &mut 0,
            )
            .unwrap();
            // A key put back goes after its removed entry.
            assert!(order == Some(Ordering::Less) || map.hash(pair[0] - 1) < 0);
        }
    }

    #[test]
    fn a_list_that_holds_itself_still_prints() {
        let list = Value::list(vec![]);
        let Value::List(items) = &list else { unreachable!() };
        items.change().push(list.clone());
        assert!(list.repr().contains("[...]"));
        assert_eq!(same(&list, &list.clone()), Ok(true));
        // Break the cycle so the test does not leak.
        items.change().clear();
    }

    #[test]
    fn long_text_is_cut() {
        let big = Value::list(vec![Value::Int(123456); 100_000]);
        let text = big.repr();
        assert!(text.len() <= MAX_TEXT + 3 && text.ends_with("..."));
    }

    #[test]
    fn equality() {
        assert_eq!(same(&Value::Int(1), &Value::Float(1.0)), Ok(true));
        assert_eq!(same(&Value::Int(1), &Value::str("1")), Ok(false));
        let a = Value::list(vec![Value::Int(1), Value::list(vec![Value::Nil])]);
        let b = Value::list(vec![Value::Int(1), Value::list(vec![Value::Nil])]);
        assert_eq!(same(&a, &b), Ok(true));
        let byte = |n| Value::of_int(Width::U8, n).unwrap();
        assert_eq!(same(&byte(1), &byte(1)), Ok(true));
        assert_eq!(same(&byte(1), &byte(2)), Ok(false));
        assert_eq!(
            same(&Value::bytes(vec![1, 2]), &Value::bytes(vec![1, 2])),
            Ok(true)
        );
        assert_eq!(same(&Value::bytes(vec![1, 2]), &Value::bytes(vec![1])), Ok(false));
    }
}
