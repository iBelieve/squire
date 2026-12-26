//! The WIT types of what a component imports and exports, in Squire's terms.
//!
//! WIT's integers are Squire's sized integers (`u32` is `U32`; `s64` is
//! `Int`), and `list<u8>` is `Bytes`. How their values cross in WebAssembly
//! is in `lang/parser/world_code.sq`.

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
/// that name in that place.
pub fn note_case_fields(defs: &mut [TypeDef]) {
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
                *record && held.strip_prefix(&**name) == Some(case)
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
