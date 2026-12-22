//! The component model's canonical ABI, for Squire values: how a value of
//! a WIT type is laid out in linear memory and in core WebAssembly
//! parameters and results, so that a Squire module (see [`crate::module`])
//! can take its exports' arguments and call its imports.
//!
//! The rules are the component model's (`CanonicalABI.md`): a function's
//! parameters are passed as flat core values, up to 16 of them, and
//! through memory past that; a result is one flat value, or a pointer to
//! memory if it flattens to more. Flat values travel here as `u64` slots
//! holding their bits, zero-extended: `i32` and `f32` in the low 32 bits.
//! A variant's cases share slots, joined to a wider type where they
//! differ, and with this representation the conversions that joining
//! needs leave the bits as they are.
//!
//! WIT's integers are Squire's sized integers (`u32` is `U32`; `s64` is
//! `Int`), and `list<u8>` is `Bytes`.

use crate::types::Width;
use crate::value::{Held, Value};
use std::rc::Rc;

/// A WIT type, as a module's imports and exports use it.
#[derive(Debug, Clone, PartialEq)]
pub enum AbiType {
    Bool,
    S8,
    U8,
    S16,
    U16,
    S32,
    U32,
    S64,
    U64,
    F32,
    F64,
    /// A Unicode scalar value: a Squire `Char`.
    Char,
    String,
    List(Box<AbiType>),
    Option(Box<AbiType>),
    /// `result<T, E>`; a missing type is Squire's `Nil`.
    Result(Option<Box<AbiType>>, Option<Box<AbiType>>),
    /// A tuple of two or more: laid out as a record of its parts.
    Tuple(Vec<AbiType>),
    /// A record or variant, by its index in the module's [`TypeDef`]s.
    Named(u32),
    /// A handle owning a resource, by its index in the module's
    /// [`TypeDef`]s (a [`TypeDef::Resource`]): Squire's resource value,
    /// moved across.
    Own(u32),
    /// A handle lending a resource for the call: Squire's resource value,
    /// lent.
    Borrow(u32),
    /// `tuple<stream<u8>, future<result<_, E>>>`: Squire's
    /// `Stream<Bytes, E>`, by its index in the module's streams (a type of
    /// error each, [`crate::module::Descriptor::streams`]).
    Stream(u32),
}

/// A record or variant (or WIT `enum`) of a module's imports and exports,
/// with its Squire names.
#[derive(Debug, Clone, PartialEq)]
pub enum TypeDef {
    Record {
        name: String,
        fields: Vec<(String, AbiType)>,
    },
    /// A WIT `variant` or `enum`: a Squire `enum`.
    Enum {
        name: String,
        cases: Vec<(String, Option<AbiType>)>,
        /// Whether each case has named fields, which WIT holds in a record
        /// ([`note_case_fields`]).
        with_fields: Vec<bool>,
    },
    /// A WIT `resource`. One the world imports is a Squire resource
    /// holding its handle, which only generated code sees
    /// ([`IMPORTED_HANDLE`]), with methods that call the imports. One it
    /// exports is a class or resource the file defines; the component
    /// keeps each one it hands out in a table, its index the handle's
    /// representation.
    Resource { name: String, imported: bool },
}

/// Find the cases with named fields of the enums in `defs`: `Rect { width:
/// Float, height: Float }` of `Shape`. WIT has no such cases, so there it
/// is `rect(shape-rect)`, holding a record named after the enum and the
/// case. The name alone says so, both ways: the build writes such a record
/// for a case with named fields, and refuses a type of a program's own with
/// that name in that place. But a case whose name is a type's too (`taken`
/// says which others there are) just holds the record, `Rect(ShapeRect)`,
/// as `Rect { ... }` could be either.
pub fn note_case_fields(defs: &mut [TypeDef], taken: impl Fn(&str) -> bool) {
    let names: Vec<(String, bool)> = defs
        .iter()
        .map(|d| (d.name().to_string(), matches!(d, TypeDef::Record { .. })))
        .collect();
    for def in defs {
        let TypeDef::Enum {
            name,
            cases,
            with_fields,
        } = def
        else {
            continue;
        };
        *with_fields = cases
            .iter()
            .map(|(case, holds)| {
                let Some(AbiType::Named(i)) = holds else {
                    return false;
                };
                let (held, record) = &names[*i as usize];
                *record
                    && held.strip_prefix(&**name) == Some(case)
                    && !taken(case)
                    && !names.iter().any(|(n, _)| n == case)
            })
            .collect();
    }
}

/// The named fields of the case at `case` of the enum `def`, if it has them
/// ([`note_case_fields`]).
pub fn case_fields<'a>(defs: &'a [TypeDef], def: &TypeDef, case: usize) -> Option<&'a [(String, AbiType)]> {
    match def {
        TypeDef::Enum {
            cases, with_fields, ..
        } if with_fields[case] => match &cases[case].1 {
            Some(AbiType::Named(i)) => match &defs[*i as usize] {
                TypeDef::Record { fields, .. } => Some(fields),
                _ => None,
            },
            _ => None,
        },
        _ => None,
    }
}

/// The field of an imported resource holding its handle. Only generated
/// code can name a field starting with `__`.
pub const IMPORTED_HANDLE: &str = "__handle";

impl TypeDef {
    pub fn name(&self) -> &str {
        match self {
            TypeDef::Record { name, .. } | TypeDef::Enum { name, .. } | TypeDef::Resource { name, .. } => {
                name
            }
        }
    }
}

/// Why these functions, which the interpreter's values cross with, pass no
/// streams.
const ONLY_COMPILED: &str =
    "only the compiler's glue passes streams: in the interpreter they cross as they are";

/// A core WebAssembly value type, as flat values have.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Core {
    I32,
    I64,
    F32,
    F64,
}

/// The most flat values a function's parameters take before they go
/// through memory, and its results.
pub const MAX_FLAT_PARAMS: usize = 16;
/// The same for the parameters of an async import, called with the async
/// ABI.
pub const MAX_FLAT_ASYNC_PARAMS: usize = 4;
pub const MAX_FLAT_RESULTS: usize = 1;

/// What a record or tuple holds, in order.
#[derive(Clone, Copy)]
pub enum Parts<'a> {
    /// A record's name and fields.
    Record(&'a str, &'a [(String, AbiType)]),
    Tuple(&'a [AbiType]),
}

impl<'a> Parts<'a> {
    fn len(self) -> usize {
        match self {
            Parts::Record(_, fields) => fields.len(),
            Parts::Tuple(parts) => parts.len(),
        }
    }

    /// The parts' types.
    pub fn types(self) -> impl Iterator<Item = &'a AbiType> {
        (0..self.len()).map(move |i| match self {
            Parts::Record(_, fields) => &fields[i].1,
            Parts::Tuple(parts) => &parts[i],
        })
    }

    /// The record or tuple of `values`.
    fn value(self, values: Vec<Value>) -> Value {
        match self {
            Parts::Record(name, fields) => {
                let names = fields.iter().map(|(field, _)| Rc::from(field.as_str()));
                Value::record(name.into(), names.zip(values).collect())
            }
            Parts::Tuple(_) => Value::tuple(values),
        }
    }

    /// The values in `value`, if it is such a record or tuple.
    fn values(self, value: &Value) -> Result<Vec<&Value>, String> {
        match (self, value) {
            (Parts::Record(name, fields), Value::Record(r))
                if *r.name == *name && r.fields.len() == fields.len() =>
            {
                Ok(r.fields.iter().map(|(_, v)| v).collect())
            }
            (Parts::Tuple(parts), Value::Tuple(t)) if t.parts.len() == parts.len() => {
                Ok(t.parts.iter().collect())
            }
            (Parts::Record(name, _), v) => Err(format!("expected a {name}, not {}", v.repr())),
            (Parts::Tuple(parts), v) => Err(format!("expected a tuple of {}, not {}", parts.len(), v.repr())),
        }
    }
}

/// The cases of a variant-like type: its payloads, in order.
enum Cases<'a> {
    Option(&'a AbiType),
    Result(Option<&'a AbiType>, Option<&'a AbiType>),
    /// An enum's: its cases, and whether each has named fields.
    Enum(&'a [(String, Option<AbiType>)], &'a [bool]),
}

impl<'a> Cases<'a> {
    fn len(&self) -> usize {
        match self {
            Cases::Option(_) | Cases::Result(..) => 2,
            Cases::Enum(cases, _) => cases.len(),
        }
    }

    fn payload(&self, case: usize) -> Option<&'a AbiType> {
        match self {
            Cases::Option(t) => (case == 1).then_some(*t),
            Cases::Result(ok, err) => [*ok, *err][case],
            Cases::Enum(cases, _) => cases[case].1.as_ref(),
        }
    }

    fn name(&self, case: usize) -> &'a str {
        match self {
            Cases::Option(_) => ["None", "Some"][case],
            Cases::Result(..) => ["Ok", "Err"][case],
            Cases::Enum(cases, _) => &cases[case].0,
        }
    }
}

/// The types a module's [`AbiType::Named`] refer to, and the ABI's rules
/// over them.
#[derive(Clone, Copy)]
pub struct Abi<'a> {
    pub defs: &'a [TypeDef],
}

/// Values a lift or lower allocated, to free later: pointer, size, align.
pub type Allocs = Vec<(u32, u32, u32)>;

/// A component's linear memory, and its allocator (`cabi_realloc`).
pub trait Memory {
    fn read(&self, ptr: u32, out: &mut [u8]) -> Result<(), String>;
    fn write(&mut self, ptr: u32, data: &[u8]) -> Result<(), String>;
    fn alloc(&mut self, size: u32, align: u32) -> Result<u32, String>;
    /// Free what [`alloc`](Self::alloc) (or `cabi_realloc`) gave.
    fn free(&mut self, ptr: u32, size: u32, align: u32);

    /// The value of a resource of type `t` (an index in the module's
    /// [`TypeDef`]s, a [`TypeDef::Resource`] named `name`), from the core
    /// value `bits`: an imported resource's handle, or for an exported
    /// one, a handle if `own` and its representation if lent. An
    /// imported one is a Squire resource holding its handle; only the
    /// component's table has an exported one ([`crate::module::Module`]).
    fn lift_resource(
        &mut self,
        t: u32,
        name: &str,
        imported: bool,
        own: bool,
        bits: u32,
    ) -> Result<Value, String> {
        _ = (t, own);
        match imported {
            true => Ok(imported_resource(name, bits)),
            false => Err(format!("{name} is exported, and only a module has its table")),
        }
    }

    /// The core value of the resource `value`, of type `t`: the handle of
    /// an imported one; a new handle owning an exported one.
    fn lower_resource(
        &mut self,
        t: u32,
        name: &str,
        imported: bool,
        own: bool,
        value: &Value,
    ) -> Result<u32, String> {
        _ = (t, own);
        match imported {
            true => imported_handle(name, value),
            false => Err(format!("{name} is exported, and only a module has its table")),
        }
    }
}

/// An imported resource holding `handle`.
pub fn imported_resource(name: &str, handle: u32) -> Value {
    let fields: Vec<(Rc<str>, Value)> =
        vec![(IMPORTED_HANDLE.into(), Value::Sized(Width::U32, handle.into()))];
    Value::Object(Rc::new(crate::value::Object {
        name: name.into(),
        fields: std::cell::RefCell::new(fields.into()),
        resource: true,
    }))
}

/// The handle an imported resource holds.
pub fn imported_handle(name: &str, value: &Value) -> Result<u32, String> {
    if let Value::Object(object) = value
        && *object.name == *name
        && let Some(Value::Sized(Width::U32, handle)) = object.get(IMPORTED_HANDLE)
    {
        return Ok(handle as u32);
    }
    Err(format!("expected a {name}, not {}", value.repr()))
}

fn align_to(n: u32, align: u32) -> u32 {
    n.div_ceil(align) * align
}

fn join(a: Core, b: Core) -> Core {
    match (a, b) {
        _ if a == b => a,
        (Core::I32, Core::F32) | (Core::F32, Core::I32) => Core::I32,
        _ => Core::I64,
    }
}

fn discriminant_size(cases: usize) -> u32 {
    match cases {
        0..=256 => 1,
        257..=65536 => 2,
        _ => 4,
    }
}

impl<'a> Abi<'a> {
    fn def(&self, index: u32) -> &'a TypeDef {
        &self.defs[index as usize]
    }

    /// What `ty` holds, if it is a record or a tuple.
    pub fn parts(&self, ty: &'a AbiType) -> Option<Parts<'a>> {
        match ty {
            AbiType::Tuple(parts) => Some(Parts::Tuple(parts)),
            AbiType::Named(i) => match self.def(*i) {
                TypeDef::Record { name, fields } => Some(Parts::Record(name, fields)),
                TypeDef::Enum { .. } | TypeDef::Resource { .. } => None,
            },
            _ => None,
        }
    }

    fn cases(&self, ty: &'a AbiType) -> Option<Cases<'a>> {
        match ty {
            AbiType::Option(t) => Some(Cases::Option(t)),
            AbiType::Result(ok, err) => Some(Cases::Result(ok.as_deref(), err.as_deref())),
            AbiType::Named(i) => match self.def(*i) {
                TypeDef::Enum {
                    cases, with_fields, ..
                } => Some(Cases::Enum(cases, with_fields)),
                TypeDef::Record { .. } | TypeDef::Resource { .. } => None,
            },
            _ => None,
        }
    }

    /// The core types `ty` flattens to.
    pub fn flatten(&self, ty: &AbiType, out: &mut Vec<Core>) {
        use AbiType::*;
        match ty {
            Bool | S8 | U8 | S16 | U16 | S32 | U32 | Char | Own(_) | Borrow(_) => out.push(Core::I32),
            S64 | U64 => out.push(Core::I64),
            F32 => out.push(Core::F32),
            F64 => out.push(Core::F64),
            // (A stream is two handles.)
            String | List(_) | Stream(_) => out.extend([Core::I32, Core::I32]),
            _ if let Some(parts) = self.parts(ty) => {
                parts.types().for_each(|t| self.flatten(t, out));
            }
            _ => {
                let cases = self.cases(ty).expect("a variant");
                out.push(Core::I32);
                let mut joined: Vec<Core> = Vec::new();
                for case in 0..cases.len() {
                    let mut flat = Vec::new();
                    if let Some(t) = cases.payload(case) {
                        self.flatten(t, &mut flat);
                    }
                    for (i, core) in flat.into_iter().enumerate() {
                        match joined.get_mut(i) {
                            Some(j) => *j = join(*j, core),
                            None => joined.push(core),
                        }
                    }
                }
                out.extend(joined);
            }
        }
    }

    pub fn flat(&self, ty: &AbiType) -> Vec<Core> {
        let mut out = Vec::new();
        self.flatten(ty, &mut out);
        out
    }

    /// The flat parameters of a function taking `params`, and whether
    /// they go through memory instead (then the one flat parameter is a
    /// pointer to them, laid out as a record).
    pub fn flat_params(&self, params: &[AbiType]) -> (Vec<Core>, bool) {
        self.flat_params_up_to(params, MAX_FLAT_PARAMS)
    }

    /// [`flat_params`](Self::flat_params), for an async import.
    pub fn flat_async_params(&self, params: &[AbiType]) -> (Vec<Core>, bool) {
        self.flat_params_up_to(params, MAX_FLAT_ASYNC_PARAMS)
    }

    fn flat_params_up_to(&self, params: &[AbiType], most: usize) -> (Vec<Core>, bool) {
        let mut flat = Vec::new();
        params.iter().for_each(|t| self.flatten(t, &mut flat));
        if flat.len() > most {
            (vec![Core::I32], true)
        } else {
            (flat, false)
        }
    }

    /// The flat results of a function returning `result`, and whether the
    /// result goes through memory instead.
    pub fn flat_results(&self, result: Option<&AbiType>) -> (Vec<Core>, bool) {
        let flat = result.map(|t| self.flat(t)).unwrap_or_default();
        if flat.len() > MAX_FLAT_RESULTS {
            (vec![Core::I32], true)
        } else {
            (flat, false)
        }
    }

    /// The size and alignment of `ty` in memory.
    pub fn layout(&self, ty: &AbiType) -> (u32, u32) {
        use AbiType::*;
        match ty {
            Bool | S8 | U8 => (1, 1),
            S16 | U16 => (2, 2),
            S32 | U32 | F32 | Char | Own(_) | Borrow(_) => (4, 4),
            S64 | U64 | F64 => (8, 8),
            String | List(_) | Stream(_) => (8, 4),
            _ if let Some(parts) = self.parts(ty) => self.record_layout(parts.types()),
            _ => {
                let cases = self.cases(ty).expect("a variant");
                let (offset, size, align) = self.variant_layout(&cases);
                (align_to(offset + size, align), align)
            }
        }
    }

    /// A record's size and alignment.
    fn record_layout<'t>(&self, fields: impl Iterator<Item = &'t AbiType>) -> (u32, u32) {
        let (mut size, mut align) = (0, 1);
        for t in fields {
            let (s, a) = self.layout(t);
            size = align_to(size, a) + s;
            align = align.max(a);
        }
        (align_to(size, align), align)
    }

    /// A variant's payload offset, largest payload and alignment.
    fn variant_layout(&self, cases: &Cases) -> (u32, u32, u32) {
        let disc = discriminant_size(cases.len());
        let (mut size, mut align) = (0, 1);
        for case in 0..cases.len() {
            if let Some(t) = cases.payload(case) {
                let (s, a) = self.layout(t);
                size = size.max(s);
                align = align.max(a);
            }
        }
        (align_to(disc, align), size, align.max(disc))
    }

    /// The layout of a list of parameters stored in memory.
    pub fn params_layout(&self, params: &[AbiType]) -> (u32, u32) {
        self.record_layout(params.iter())
    }

    // Lifting: core values and memory to Squire values.

    /// Lift a value of `ty` from flat values; `owned` frees the memory
    /// strings and lists point to once read (it was allocated for us).
    pub fn lift_flat(
        &self,
        mem: &mut dyn Memory,
        ty: &AbiType,
        flat: &mut &[u64],
        owned: bool,
    ) -> Result<Value, String> {
        use AbiType::*;
        let mut next = || -> std::result::Result<u64, std::string::String> {
            let (first, rest) = flat.split_first().ok_or("too few flat values")?;
            *flat = rest;
            Ok(*first)
        };
        Ok(match ty {
            Bool => Value::Bool(next()? as u32 != 0),
            S8 | U8 | S16 | U16 | S32 | U32 | S64 | U64 => Value::of_bits(width(ty), next()?),
            F32 => Value::Float(f32::from_bits(next()? as u32) as f64),
            F64 => Value::Float(f64::from_bits(next()?)),
            Char => char_value(next()? as u32)?,
            Own(t) | Borrow(t) => self.lift_resource(mem, ty, *t, next()? as u32)?,
            Stream(_) => return Err(ONLY_COMPILED.into()),
            String | List(_) => {
                let ptr = next()? as u32;
                let len = next()? as u32;
                self.lift_buffer(mem, ty, ptr, len, owned)?
            }
            _ if let Some(parts) = self.parts(ty) => {
                let mut values = Vec::with_capacity(parts.len());
                for t in parts.types() {
                    values.push(self.lift_flat(mem, t, flat, owned)?);
                }
                parts.value(values)
            }
            _ => {
                let cases = self.cases(ty).expect("a variant");
                let case = next()? as u32 as usize;
                if case >= cases.len() {
                    return Err(format!("case {case} is out of range"));
                }
                let width = self.flat(ty).len() - 1;
                let (mut payload, rest) = flat.split_at_checked(width).ok_or("too few flat values")?;
                *flat = rest;
                let held = match cases.payload(case) {
                    Some(t) => Some(self.lift_flat(mem, t, &mut payload, owned)?),
                    None => None,
                };
                case_value(&cases, case, held)
            }
        })
    }

    /// The resource of type `t` whose handle (or representation) is
    /// `bits`.
    fn lift_resource(&self, mem: &mut dyn Memory, ty: &AbiType, t: u32, bits: u32) -> Result<Value, String> {
        let TypeDef::Resource { name, imported } = self.def(t) else {
            return Err("a handle of a type that is not a resource".into());
        };
        mem.lift_resource(t, name, *imported, matches!(ty, AbiType::Own(_)), bits)
    }

    /// The handle (or representation) of the resource `value`, of type
    /// `t`.
    fn lower_resource(
        &self,
        mem: &mut dyn Memory,
        ty: &AbiType,
        t: u32,
        value: &Value,
    ) -> Result<u32, String> {
        let TypeDef::Resource { name, imported } = self.def(t) else {
            return Err("a handle of a type that is not a resource".into());
        };
        mem.lower_resource(t, name, *imported, matches!(ty, AbiType::Own(_)), value)
    }

    /// A string or list at `ptr`, `len` bytes or items long.
    fn lift_buffer(
        &self,
        mem: &mut dyn Memory,
        ty: &AbiType,
        ptr: u32,
        len: u32,
        owned: bool,
    ) -> Result<Value, String> {
        match ty {
            AbiType::String => {
                let mut bytes = vec![0; len as usize];
                mem.read(ptr, &mut bytes)?;
                if owned {
                    mem.free(ptr, len, 1);
                }
                let text = std::string::String::from_utf8(bytes).map_err(|_| "a string is not UTF-8")?;
                Ok(Value::str(&text))
            }
            AbiType::List(item) if **item == AbiType::U8 => {
                let mut bytes = vec![0; len as usize];
                mem.read(ptr, &mut bytes)?;
                if owned {
                    mem.free(ptr, len, 1);
                }
                Ok(Value::bytes(bytes))
            }
            AbiType::List(item) => {
                let (size, align) = self.layout(item);
                let mut items = Vec::new();
                for i in 0..len {
                    items.push(self.load(mem, item, ptr + i * size, owned)?);
                }
                if owned {
                    mem.free(ptr, size * len, align);
                }
                Ok(Value::list(items))
            }
            _ => unreachable!("a string or list"),
        }
    }

    /// Load a value of `ty` from memory at `ptr`.
    pub fn load(&self, mem: &mut dyn Memory, ty: &AbiType, ptr: u32, owned: bool) -> Result<Value, String> {
        use AbiType::*;
        let (size, align) = self.layout(ty);
        if !ptr.is_multiple_of(align) {
            return Err(format!("a pointer is not aligned to {align}"));
        }
        let mut bytes = [0u8; 8];
        let mut int = |mem: &mut dyn Memory, len: usize| -> std::result::Result<u64, std::string::String> {
            mem.read(ptr, &mut bytes[..len])?;
            Ok(u64::from_le_bytes(bytes))
        };
        Ok(match ty {
            Bool => Value::Bool(int(mem, 1)? != 0),
            S8 | U8 | S16 | U16 | S32 | U32 | S64 | U64 => {
                Value::of_bits(width(ty), int(mem, size as usize)?)
            }
            F32 => Value::Float(f32::from_bits(int(mem, 4)? as u32) as f64),
            F64 => Value::Float(f64::from_bits(int(mem, 8)?)),
            Char => char_value(int(mem, 4)? as u32)?,
            Own(t) | Borrow(t) => {
                let bits = int(mem, 4)? as u32;
                self.lift_resource(mem, ty, *t, bits)?
            }
            Stream(_) => return Err(ONLY_COMPILED.into()),
            String | List(_) => {
                let words = int(mem, 8)?;
                self.lift_buffer(mem, ty, words as u32, (words >> 32) as u32, owned)?
            }
            _ if let Some(parts) = self.parts(ty) => {
                let mut values = Vec::with_capacity(parts.len());
                let mut offset = 0;
                for t in parts.types() {
                    let (s, a) = self.layout(t);
                    offset = align_to(offset, a);
                    values.push(self.load(mem, t, ptr + offset, owned)?);
                    offset += s;
                }
                parts.value(values)
            }
            _ => {
                let cases = self.cases(ty).expect("a variant");
                let disc = discriminant_size(cases.len()) as usize;
                let case = int(mem, disc)? as usize;
                if case >= cases.len() {
                    return Err(format!("case {case} is out of range"));
                }
                let (offset, _, _) = self.variant_layout(&cases);
                let held = match cases.payload(case) {
                    Some(t) => Some(self.load(mem, t, ptr + offset, owned)?),
                    None => None,
                };
                debug_assert!(offset < size || cases.payload(case).is_none());
                case_value(&cases, case, held)
            }
        })
    }

    // Lowering: Squire values to core values and memory.

    /// Lower `value`, of type `ty`, to flat values; what it allocates goes
    /// in `allocs`.
    pub fn lower_flat(
        &self,
        mem: &mut dyn Memory,
        ty: &AbiType,
        value: &Value,
        out: &mut Vec<u64>,
        allocs: &mut Allocs,
    ) -> Result<(), String> {
        use AbiType::*;
        match ty {
            Bool => out.push(as_bool(value)? as u64),
            // A signed integer is an `i32` holding the same number.
            S8 | S16 | S32 => out.push(int_bits(ty, value).map(|b| width(ty).value(b) as i32 as u32 as u64)?),
            U8 | U16 | U32 | S64 | U64 => out.push(int_bits(ty, value)?),
            F32 => out.push((as_float(value)? as f32).to_bits() as u64),
            F64 => out.push(as_float(value)?.to_bits()),
            Char => out.push(as_char(value)? as u64),
            Own(t) | Borrow(t) => out.push(self.lower_resource(mem, ty, *t, value)?.into()),
            Stream(_) => return Err(ONLY_COMPILED.into()),
            String | List(_) => {
                let (ptr, len) = self.lower_buffer(mem, ty, value, allocs)?;
                out.extend([ptr as u64, len as u64]);
            }
            _ if let Some(parts) = self.parts(ty) => {
                let values = parts.values(value)?;
                for (t, v) in parts.types().zip(values) {
                    self.lower_flat(mem, t, v, out, allocs)?;
                }
            }
            _ => {
                let cases = self.cases(ty).expect("a variant");
                let (case, held) = which_case(&cases, value)?;
                out.push(case as u64);
                let width = self.flat(ty).len() - 1;
                let start = out.len();
                if let Some(t) = cases.payload(case) {
                    let held = held.ok_or("a case without its value")?;
                    self.lower_flat(mem, t, held, out, allocs)?;
                }
                out.resize(start + width, 0);
            }
        }
        Ok(())
    }

    /// A string or list, copied into memory: its pointer and length.
    fn lower_buffer(
        &self,
        mem: &mut dyn Memory,
        ty: &AbiType,
        value: &Value,
        allocs: &mut Allocs,
    ) -> Result<(u32, u32), String> {
        match (ty, value) {
            (AbiType::List(item), Value::Bytes(bytes)) if **item == AbiType::U8 => {
                let bytes = bytes.borrow();
                let len = u32::try_from(bytes.len()).map_err(|_| "a list is too long")?;
                let ptr = mem.alloc(len, 1)?;
                allocs.push((ptr, len, 1));
                mem.write(ptr, &bytes)?;
                Ok((ptr, len))
            }
            (AbiType::String, Value::Str(s)) => {
                let len = u32::try_from(s.len()).map_err(|_| "a string is too long")?;
                let ptr = mem.alloc(len, 1)?;
                allocs.push((ptr, len, 1));
                mem.write(ptr, s.as_bytes())?;
                Ok((ptr, len))
            }
            (AbiType::List(item), Value::List(items)) => {
                // Copied first: lowering an item cannot change the list,
                // but a list may hold itself.
                let items: Vec<Value> = items.borrow().clone();
                let (size, align) = self.layout(item);
                let len = u32::try_from(items.len()).map_err(|_| "a list is too long")?;
                let bytes = size.checked_mul(len).ok_or("a list is too long")?;
                let ptr = mem.alloc(bytes, align)?;
                allocs.push((ptr, bytes, align));
                for (i, v) in items.iter().enumerate() {
                    self.store(mem, item, v, ptr + i as u32 * size, allocs)?;
                }
                Ok((ptr, len))
            }
            _ => Err(format!("expected a {}, not {}", type_word(ty), value.repr())),
        }
    }

    /// Store `value`, of type `ty`, in memory at `ptr`.
    pub fn store(
        &self,
        mem: &mut dyn Memory,
        ty: &AbiType,
        value: &Value,
        ptr: u32,
        allocs: &mut Allocs,
    ) -> Result<(), String> {
        use AbiType::*;
        let put = |mem: &mut dyn Memory, bits: u64, len: usize| mem.write(ptr, &bits.to_le_bytes()[..len]);
        match ty {
            Bool => put(mem, as_bool(value)? as u64, 1),
            S8 | U8 | S16 | U16 | S32 | U32 | S64 | U64 => {
                put(mem, int_bits(ty, value)?, self.layout(ty).0 as usize)
            }
            F32 => put(mem, (as_float(value)? as f32).to_bits() as u64, 4),
            F64 => put(mem, as_float(value)?.to_bits(), 8),
            Char => put(mem, as_char(value)? as u64, 4),
            Own(t) | Borrow(t) => {
                let bits = self.lower_resource(mem, ty, *t, value)?;
                put(mem, bits.into(), 4)
            }
            Stream(_) => Err(ONLY_COMPILED.into()),
            String | List(_) => {
                let (p, len) = self.lower_buffer(mem, ty, value, allocs)?;
                put(mem, p as u64 | (len as u64) << 32, 8)
            }
            _ if let Some(parts) = self.parts(ty) => {
                let values = parts.values(value)?;
                let mut offset = 0;
                for (t, v) in parts.types().zip(values) {
                    let (s, a) = self.layout(t);
                    offset = align_to(offset, a);
                    self.store(mem, t, v, ptr + offset, allocs)?;
                    offset += s;
                }
                Ok(())
            }
            _ => {
                let cases = self.cases(ty).expect("a variant");
                let (case, held) = which_case(&cases, value)?;
                put(mem, case as u64, discriminant_size(cases.len()) as usize)?;
                let (offset, _, _) = self.variant_layout(&cases);
                match cases.payload(case) {
                    Some(t) => self.store(
                        mem,
                        t,
                        held.ok_or("a case without its value")?,
                        ptr + offset,
                        allocs,
                    ),
                    None => Ok(()),
                }
            }
        }
    }
}

/// The sized integer type a WIT integer type is.
fn width(ty: &AbiType) -> Width {
    match ty {
        AbiType::S8 => Width::S8,
        AbiType::U8 => Width::U8,
        AbiType::S16 => Width::S16,
        AbiType::U16 => Width::U16,
        AbiType::S32 => Width::S32,
        AbiType::U32 => Width::U32,
        AbiType::S64 => Width::S64,
        AbiType::U64 => Width::U64,
        _ => unreachable!("an integer type"),
    }
}

fn char_value(c: u32) -> Result<Value, String> {
    let c = char::from_u32(c).ok_or_else(|| format!("{c:#x} is not a character"))?;
    Ok(Value::Char(c))
}

fn case_value(cases: &Cases, case: usize, held: Option<Value>) -> Value {
    // `Ok` and `Err` always hold a value in Squire: nil if WIT's has none.
    let held = match (cases, held) {
        (Cases::Result(..), None) => Some(Value::Nil),
        (_, held) => held,
    };
    let named = matches!(cases, Cases::Enum(_, with_fields) if with_fields[case]);
    let hold = if named { Held::named } else { Held::new };
    Value::Case(cases.name(case).into(), held.map(hold))
}

fn type_word(ty: &AbiType) -> &'static str {
    match ty {
        AbiType::Bool => "Bool",
        AbiType::F32 | AbiType::F64 => "Float",
        AbiType::Char => "Char",
        AbiType::String => "Str",
        AbiType::List(item) if **item == AbiType::U8 => "Bytes",
        AbiType::List(_) => "List",
        AbiType::Option(_) | AbiType::Result(..) | AbiType::Named(_) => "case or record",
        AbiType::Own(_) | AbiType::Borrow(_) => "resource",
        AbiType::Stream(_) => "Stream",
        AbiType::Tuple(_) => "tuple",
        _ => "Int",
    }
}

fn as_bool(value: &Value) -> Result<bool, String> {
    match value {
        Value::Bool(b) => Ok(*b),
        v => Err(format!("expected a Bool, not {}", v.repr())),
    }
}

fn as_float(value: &Value) -> Result<f64, String> {
    match value {
        Value::Float(x) => Ok(*x),
        v => Err(format!("expected a Float, not {}", v.repr())),
    }
}

fn as_char(value: &Value) -> Result<u32, String> {
    match value {
        Value::Char(c) => Ok(*c as u32),
        v => Err(format!("expected a Char, not {}", v.repr())),
    }
}

/// The bits of an integer of the type `ty`.
fn int_bits(ty: &AbiType, value: &Value) -> Result<u64, String> {
    match value.bits() {
        Some((w, bits)) if w == width(ty) => Ok(bits),
        _ => Err(format!("expected a {}, not {}", width(ty).ty(), value.repr())),
    }
}

fn which_case<'v>(cases: &Cases, value: &'v Value) -> Result<(usize, Option<&'v Value>), String> {
    if let Value::Case(name, held) = value
        && let Some(case) = (0..cases.len()).find(|&c| cases.name(c) == &**name)
    {
        return Ok((case, held.as_deref().map(Held::value)));
    }
    Err(format!("expected a case of the type, not {}", value.repr()))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Memory for tests: a byte array and an allocator that never reuses.
    #[derive(Default)]
    pub struct TestMemory {
        pub bytes: Vec<u8>,
        pub live: Vec<(u32, u32, u32)>,
    }

    impl Memory for TestMemory {
        fn read(&self, ptr: u32, out: &mut [u8]) -> Result<(), String> {
            let start = ptr as usize;
            let bytes = self.bytes.get(start..start + out.len()).ok_or("out of bounds")?;
            out.copy_from_slice(bytes);
            Ok(())
        }
        fn write(&mut self, ptr: u32, data: &[u8]) -> Result<(), String> {
            let start = ptr as usize;
            let bytes = self
                .bytes
                .get_mut(start..start + data.len())
                .ok_or("out of bounds")?;
            bytes.copy_from_slice(data);
            Ok(())
        }
        fn alloc(&mut self, size: u32, align: u32) -> Result<u32, String> {
            let ptr = align_to(self.bytes.len().max(8) as u32, align);
            self.bytes.resize((ptr + size) as usize, 0xaa);
            self.live.push((ptr, size, align));
            Ok(ptr)
        }
        fn free(&mut self, ptr: u32, size: u32, align: u32) {
            let i = self.live.iter().position(|&a| a == (ptr, size, align));
            self.live
                .remove(i.expect("freed what was allocated, as allocated"));
        }
    }

    fn defs() -> Vec<TypeDef> {
        vec![
            TypeDef::Record {
                name: "Item".into(),
                fields: vec![
                    ("id".into(), AbiType::U32),
                    ("text".into(), AbiType::String),
                    ("done".into(), AbiType::Bool),
                ],
            },
            TypeDef::Enum {
                name: "Shape".into(),
                cases: vec![
                    ("Circle".into(), Some(AbiType::F32)),
                    ("Square".into(), Some(AbiType::S64)),
                    ("Empty".into(), None),
                ],
                with_fields: vec![false; 3],
            },
        ]
    }

    fn round_trip(abi: Abi, ty: &AbiType, text: &str, value: Value) {
        let mut mem = TestMemory::default();
        // Through flat values.
        let mut flat = Vec::new();
        let mut allocs = Vec::new();
        abi.lower_flat(&mut mem, ty, &value, &mut flat, &mut allocs)
            .unwrap();
        assert_eq!(flat.len(), abi.flat(ty).len());
        assert_eq!(mem.live, allocs);
        let back = abi.lift_flat(&mut mem, ty, &mut &flat[..], true).unwrap();
        assert_eq!(back.repr(), text);
        assert!(
            mem.live.is_empty(),
            "everything lowered was freed: {:?}",
            mem.live
        );
        // Through memory.
        let (size, align) = abi.layout(ty);
        let ptr = mem.alloc(size, align).unwrap();
        let mut allocs = Vec::new();
        abi.store(&mut mem, ty, &value, ptr, &mut allocs).unwrap();
        let back = abi.load(&mut mem, ty, ptr, true).unwrap();
        assert_eq!(back.repr(), text);
        assert_eq!(mem.live, vec![(ptr, size, align)]);
    }

    #[test]
    fn values_round_trip() {
        let defs = defs();
        let abi = Abi { defs: &defs };
        let item = Value::record(
            "Item".into(),
            [
                ("id".into(), Value::Sized(Width::U32, 7)),
                ("text".into(), Value::str("milk")),
                ("done".into(), Value::Bool(true)),
            ]
            .into(),
        );
        let items = AbiType::List(Box::new(AbiType::Named(0)));
        round_trip(
            abi,
            &items,
            "[Item { id: 7, text: \"milk\", done: true }]",
            Value::list(vec![item]),
        );
        let shape = AbiType::Named(1);
        let circle = Value::Case("Circle".into(), Some(Held::new(Value::Float(1.5))));
        round_trip(abi, &shape, "Circle(1.5)", circle);
        let square = Value::Case("Square".into(), Some(Held::new(Value::Int(-3))));
        round_trip(abi, &shape, "Square(-3)", square);
        round_trip(abi, &shape, "Empty", Value::Case("Empty".into(), None));
        let result = AbiType::Result(None, Some(Box::new(AbiType::String)));
        let err = Value::Case("Err".into(), Some(Held::new(Value::str("no"))));
        round_trip(abi, &result, "Err(\"no\")", err);
        let ok = Value::Case("Ok".into(), Some(Held::new(Value::Nil)));
        round_trip(abi, &result, "Ok(nil)", ok);
        let opt = AbiType::Option(Box::new(AbiType::Char));
        round_trip(
            abi,
            &opt,
            "Some('é')",
            Value::Case("Some".into(), Some(Held::new(Value::Char('é')))),
        );
        let pairs = AbiType::List(Box::new(AbiType::Tuple(vec![AbiType::U8, AbiType::String])));
        let pair = |n, text| Value::tuple(vec![Value::Sized(Width::U8, n), Value::str(text)]);
        round_trip(
            abi,
            &pairs,
            "[(1, \"a\"), (2, \"\")]",
            Value::list(vec![pair(1, "a"), pair(2, "")]),
        );
        let s8 = |n| Value::of_int(Width::S8, n).unwrap();
        round_trip(abi, &AbiType::S8, "-128", s8(-128));
        let u64 = Value::of_int(Width::U64, u64::MAX.into()).unwrap();
        round_trip(abi, &AbiType::U64, "18446744073709551615", u64);
        round_trip(abi, &AbiType::S64, "-9", Value::Int(-9));
        let bytes = AbiType::List(Box::new(AbiType::U8));
        round_trip(abi, &bytes, "bytes([0x01, 0xff])", Value::bytes(vec![1, 255]));
    }

    #[test]
    fn signed_integers_flatten_to_the_same_number() {
        let abi = Abi { defs: &[] };
        let mut mem = TestMemory::default();
        let mut out = Vec::new();
        let minus_one = Value::of_int(Width::S8, -1).unwrap();
        abi.lower_flat(&mut mem, &AbiType::S8, &minus_one, &mut out, &mut Vec::new())
            .unwrap();
        assert_eq!(out, [0xffff_ffff]);
    }

    #[test]
    fn layouts_follow_the_canonical_abi() {
        let defs = defs();
        let abi = Abi { defs: &defs };
        // id: u32 at 0, text at 4, done at 12: 13, aligned to 16.
        assert_eq!(abi.layout(&AbiType::Named(0)), (16, 4));
        // The same without a name.
        let item = AbiType::Tuple(vec![AbiType::U32, AbiType::String, AbiType::Bool]);
        assert_eq!(abi.layout(&item), (16, 4));
        assert_eq!(abi.flat(&item), abi.flat(&AbiType::Named(0)));
        // A u8 discriminant, then the payload at 8.
        assert_eq!(abi.layout(&AbiType::Named(1)), (16, 8));
        // f32 and s64 join to i64.
        assert_eq!(abi.flat(&AbiType::Named(1)), vec![Core::I32, Core::I64]);
        let result = AbiType::Result(None, Some(Box::new(AbiType::String)));
        assert_eq!(abi.flat(&result), vec![Core::I32, Core::I32, Core::I32]);
        assert_eq!(abi.layout(&result), (12, 4));
        assert_eq!(abi.flat_results(Some(&result)), (vec![Core::I32], true));
    }

    #[test]
    fn values_of_another_type_are_errors() {
        let abi = Abi { defs: &[] };
        let mut mem = TestMemory::default();
        let mut out = Vec::new();
        let err = abi.lower_flat(
            &mut mem,
            &AbiType::U8,
            &Value::Int(256),
            &mut out,
            &mut Vec::new(),
        );
        assert_eq!(err.err().unwrap(), "expected a U8, not 256");
        let err = abi.lower_flat(
            &mut mem,
            &AbiType::U8,
            &Value::Sized(Width::U16, 1),
            &mut out,
            &mut Vec::new(),
        );
        assert!(err.is_err());
        let err = abi.lift_flat(&mut mem, &AbiType::Char, &mut &[0xd800][..], false);
        assert!(err.is_err());
    }
}
