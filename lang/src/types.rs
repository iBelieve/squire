//! Types, as the checker works with them.

use std::fmt;
use std::rc::Rc;

/// A type.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Ty {
    Nil,
    Bool,
    /// A 64-bit signed integer (WIT's `s64`): the integer to use unless a
    /// size matters.
    Int,
    /// An integer of a given size, as WIT has them: `U8`, `S16`.
    Sized(Width),
    Float,
    /// A Unicode scalar value (WIT's `char`): `'a'`.
    Char,
    Str,
    /// A buffer of bytes (WIT's `list<u8>`), which can change.
    Bytes,
    /// `start..end`: a range of Ints.
    Range,
    List(Rc<Ty>),
    /// `(Int, Str)`: two or more values, together.
    Tuple(Rc<[Ty]>),
    /// Parameters and result.
    Fn(Rc<[Ty]>, Rc<Ty>),
    /// A record or enum, by name, with its type arguments:
    /// `Option<Int>`, `Contact`.
    Named(Rc<str>, Rc<[Ty]>),
    /// An unknown the checker is solving for.
    Var(u32),
    /// A generic function's type parameter, by its index: inside the
    /// function a type of its own, and at each call whatever fits.
    Param(u32),
}

/// The size of an integer type, and whether it is signed. [`Width::S64`]
/// is `Int`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Width {
    U8,
    U16,
    U32,
    U64,
    S8,
    S16,
    S32,
    S64,
}

impl Width {
    /// The sized integer types, by name.
    pub const ALL: [Width; 8] = [
        Width::U8,
        Width::U16,
        Width::U32,
        Width::U64,
        Width::S8,
        Width::S16,
        Width::S32,
        Width::S64,
    ];

    /// Its type's name; `Int` for [`Width::S64`].
    pub fn name(self) -> &'static str {
        match self {
            Width::U8 => "U8",
            Width::U16 => "U16",
            Width::U32 => "U32",
            Width::U64 => "U64",
            Width::S8 => "S8",
            Width::S16 => "S16",
            Width::S32 => "S32",
            Width::S64 => "Int",
        }
    }

    /// Its type's name with "a" or "an" before it: "a U8", "an S8".
    pub fn a_name(self) -> String {
        let name = self.name();
        let article = if name.starts_with(['I', 'S']) { "an" } else { "a" };
        format!("{article} {name}")
    }

    /// The width a type's name names: `U8`, or `Int`.
    pub fn named(name: &str) -> Option<Width> {
        Width::ALL.into_iter().find(|w| w.name() == name)
    }

    /// Its type.
    pub fn ty(self) -> Ty {
        match self {
            Width::S64 => Ty::Int,
            width => Ty::Sized(width),
        }
    }

    pub fn bits(self) -> u32 {
        match self {
            Width::U8 | Width::S8 => 8,
            Width::U16 | Width::S16 => 16,
            Width::U32 | Width::S32 => 32,
            Width::U64 | Width::S64 => 64,
        }
    }

    pub fn signed(self) -> bool {
        matches!(self, Width::S8 | Width::S16 | Width::S32 | Width::S64)
    }

    /// The same size, signed the other way: `S16` for `U16`.
    pub fn flip(self) -> Width {
        match self {
            Width::U8 => Width::S8,
            Width::U16 => Width::S16,
            Width::U32 => Width::S32,
            Width::U64 => Width::S64,
            Width::S8 => Width::U8,
            Width::S16 => Width::U16,
            Width::S32 => Width::U32,
            Width::S64 => Width::U64,
        }
    }

    pub fn min(self) -> i128 {
        if self.signed() {
            -(1 << (self.bits() - 1))
        } else {
            0
        }
    }

    pub fn max(self) -> i128 {
        if self.signed() {
            (1 << (self.bits() - 1)) - 1
        } else {
            (1 << self.bits()) - 1
        }
    }

    pub fn fits(self, n: i128) -> bool {
        (self.min()..=self.max()).contains(&n)
    }

    /// Its bits, as many as it has, with the rest zero.
    pub fn mask(self) -> u64 {
        u64::MAX >> (64 - self.bits())
    }

    /// The number that `bits` (as many as it has) stand for.
    pub fn value(self, bits: u64) -> i128 {
        let bits = bits & self.mask();
        if self.signed() && bits >> (self.bits() - 1) & 1 == 1 {
            bits as i128 - (1i128 << self.bits())
        } else {
            bits as i128
        }
    }

    /// `n`'s low bits, as many as it has: two's complement, cut to size.
    pub fn bits_of(self, n: i128) -> u64 {
        n as u64 & self.mask()
    }
}

impl Ty {
    /// An integer type's width.
    pub fn width(&self) -> Option<Width> {
        match self {
            Ty::Int => Some(Width::S64),
            Ty::Sized(width) => Some(*width),
            _ => None,
        }
    }

    pub fn list(item: Ty) -> Ty {
        Ty::List(Rc::new(item))
    }

    pub fn tuple(parts: Vec<Ty>) -> Ty {
        Ty::Tuple(parts.into())
    }

    pub fn func(params: Vec<Ty>, ret: Ty) -> Ty {
        Ty::Fn(params.into(), Rc::new(ret))
    }

    pub fn named(name: &str, args: Vec<Ty>) -> Ty {
        Ty::Named(name.into(), args.into())
    }

    pub fn option(item: Ty) -> Ty {
        Ty::named("Option", vec![item])
    }

    pub fn result(ok: Ty, err: Ty) -> Ty {
        Ty::named("Result", vec![ok, err])
    }

    /// Whether the type holds an unknown.
    pub fn has_vars(&self) -> bool {
        match self {
            Ty::Var(_) => true,
            Ty::List(item) => item.has_vars(),
            Ty::Tuple(parts) => parts.iter().any(Ty::has_vars),
            Ty::Fn(params, ret) => ret.has_vars() || params.iter().any(Ty::has_vars),
            Ty::Named(_, args) => args.iter().any(Ty::has_vars),
            _ => false,
        }
    }

    /// Whether the type mentions the record or enum `name`.
    pub fn mentions(&self, name: &str) -> bool {
        match self {
            Ty::List(item) => item.mentions(name),
            Ty::Tuple(parts) => parts.iter().any(|p| p.mentions(name)),
            Ty::Fn(params, ret) => ret.mentions(name) || params.iter().any(|p| p.mentions(name)),
            Ty::Named(n, args) => **n == *name || args.iter().any(|a| a.mentions(name)),
            _ => false,
        }
    }

    /// The type as source text, with `names` for type parameters.
    pub fn show<'a>(&'a self, names: &'a [Rc<str>]) -> Show<'a> {
        Show { ty: self, names }
    }
}

/// A type with names for its type parameters, for printing.
pub struct Show<'a> {
    ty: &'a Ty,
    names: &'a [Rc<str>],
}

impl fmt::Display for Show<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let show = |ty| Show {
            ty,
            names: self.names,
        };
        match self.ty {
            Ty::Nil => f.write_str("Nil"),
            Ty::Bool => f.write_str("Bool"),
            Ty::Int => f.write_str("Int"),
            Ty::Sized(width) => f.write_str(width.name()),
            Ty::Bytes => f.write_str("Bytes"),
            Ty::Float => f.write_str("Float"),
            Ty::Char => f.write_str("Char"),
            Ty::Str => f.write_str("Str"),
            Ty::Range => f.write_str("Range"),
            Ty::List(item) => write!(f, "List<{}>", show(item)),
            Ty::Tuple(parts) => {
                f.write_str("(")?;
                for (i, part) in parts.iter().enumerate() {
                    if i > 0 {
                        f.write_str(", ")?;
                    }
                    write!(f, "{}", show(part))?;
                }
                f.write_str(")")
            }
            Ty::Fn(params, ret) => {
                f.write_str("fn(")?;
                for (i, param) in params.iter().enumerate() {
                    if i > 0 {
                        f.write_str(", ")?;
                    }
                    write!(f, "{}", show(param))?;
                }
                f.write_str(")")?;
                if **ret != Ty::Nil {
                    write!(f, " -> {}", show(ret))?;
                }
                Ok(())
            }
            Ty::Named(name, args) => {
                f.write_str(name)?;
                if !args.is_empty() {
                    f.write_str("<")?;
                    for (i, arg) in args.iter().enumerate() {
                        if i > 0 {
                            f.write_str(", ")?;
                        }
                        write!(f, "{}", show(arg))?;
                    }
                    f.write_str(">")?;
                }
                Ok(())
            }
            Ty::Var(_) => f.write_str("_"),
            Ty::Param(i) => match self.names.get(*i as usize) {
                Some(name) => f.write_str(name),
                None => write!(f, "T{i}"),
            },
        }
    }
}

impl fmt::Display for Ty {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.show(&[]).fmt(f)
    }
}

/// A type that may be generic: `fn<T>(List<T>) -> T`.
#[derive(Debug, Clone, PartialEq)]
pub struct Scheme {
    /// The names of its type parameters: [`Ty::Param`] indexes them.
    pub params: Rc<[Rc<str>]>,
    /// The traits each type parameter must have: `fn<T: Show>`.
    pub bounds: Bounds,
    pub ty: Ty,
}

/// The traits each of a function's type parameters must have, by index.
pub type Bounds = Rc<[Rc<[Rc<str>]>]>;

impl Scheme {
    pub fn mono(ty: Ty) -> Scheme {
        Scheme {
            params: Rc::new([]),
            bounds: Rc::new([]),
            ty,
        }
    }

    /// Whether its type or its bounds mention the type or trait `name`.
    pub fn mentions(&self, name: &str) -> bool {
        self.ty.mentions(name) || self.bounds.iter().any(|b| b.iter().any(|t| **t == *name))
    }
}

impl fmt::Display for Scheme {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.params.is_empty() {
            return self.ty.fmt(f);
        }
        // `fn<T: Show, U>(...)`
        let text = self.ty.show(&self.params).to_string();
        let rest = text.strip_prefix("fn").unwrap_or(&text);
        let params: Vec<String> = self
            .params
            .iter()
            .enumerate()
            .map(|(i, name)| match self.bounds.get(i) {
                Some(bounds) if !bounds.is_empty() => format!("{name}: {}", bounds.join(" + ")),
                _ => name.to_string(),
            })
            .collect();
        write!(f, "fn<{}>{rest}", params.join(", "))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn types_print_as_source() {
        let ty = Ty::func(
            vec![Ty::list(Ty::Int), Ty::func(vec![Ty::Int], Ty::Bool)],
            Ty::Nil,
        );
        assert_eq!(ty.to_string(), "fn(List<Int>, fn(Int) -> Bool)");
        let scheme = Scheme {
            params: Rc::new(["T".into()]),
            bounds: Rc::new([Rc::new([])]),
            ty: Ty::func(vec![Ty::list(Ty::Param(0))], Ty::Param(0)),
        };
        assert_eq!(scheme.to_string(), "fn<T>(List<T>) -> T");
        let scheme = Scheme {
            params: Rc::new(["T".into(), "U".into()]),
            bounds: Rc::new([Rc::new(["Show".into(), "Eq".into()]), Rc::new([])]),
            ty: Ty::func(vec![Ty::Param(0), Ty::Param(1)], Ty::Str),
        };
        assert_eq!(scheme.to_string(), "fn<T: Show + Eq, U>(T, U) -> Str");
        assert_eq!(
            Ty::result(Ty::option(Ty::Int), Ty::Str).to_string(),
            "Result<Option<Int>, Str>"
        );
        assert_eq!(Ty::list(Width::U8.ty()).to_string(), "List<U8>");
        assert_eq!(Width::S64.ty(), Ty::Int);
    }

    #[test]
    fn widths_hold_their_numbers() {
        assert_eq!((Width::U8.min(), Width::U8.max()), (0, 255));
        assert_eq!((Width::S8.min(), Width::S8.max()), (-128, 127));
        assert_eq!(Width::U64.max(), u64::MAX as i128);
        assert_eq!(Width::S64.min(), i64::MIN as i128);
        assert_eq!(Width::S8.bits_of(-1), 0xff);
        assert_eq!(Width::S8.value(0xff), -1);
        assert_eq!(Width::U8.value(0xff), 255);
        assert_eq!(Width::S64.value(u64::MAX), -1);
        assert_eq!(Width::U64.value(u64::MAX), u64::MAX as i128);
        assert!(Width::U16.fits(65535) && !Width::U16.fits(65536) && !Width::U16.fits(-1));
        for w in Width::ALL {
            assert_eq!(Width::named(w.name()), Some(w));
            assert_eq!(w.flip().flip(), w);
            assert_eq!(w.value(w.bits_of(w.min())), w.min());
            assert_eq!(w.value(w.bits_of(w.max())), w.max());
        }
    }
}
