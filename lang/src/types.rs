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
    /// Sixteen bytes that code works on at once: `s.u8x16_at(i)`.
    U8x16,
    /// Which of sixteen bytes something holds for: `v.equals(' ')`.
    Mask16,
    /// `start..end`: a range of Ints.
    Range,
    List(Rc<Ty>),
    /// `Iter<T>`: items made one at a time, as code asks for them, by a
    /// function that yields them. It is used once, where it was made.
    Iter(Rc<Ty>, Eff),
    /// What writes a Stream, in the prelude's `Stream`: the call of the
    /// function that yields its items, under way.
    Writer,
    /// `(Int, Str)`: two or more values, together.
    Tuple(Rc<[Ty]>),
    /// Parameters, result, and whether calling it can suspend the caller
    /// (see [`Eff`]).
    Fn(Rc<[Ty]>, Rc<Ty>, Eff),
    /// `lent File`: what a function that lends what it gives has as its
    /// result. The compiler also has it for values that are a loan, whose
    /// drop ends a use of each resource in them.
    Lent(Rc<Ty>),
    /// A record or enum, by name, with its type arguments:
    /// `Option<Int>`, `Contact`.
    Named(Rc<str>, Rc<[Ty]>),
    /// An unknown the checker is solving for.
    Var(u32),
    /// A generic function's type parameter, by its index: inside the
    /// function a type of its own, and at each call whatever fits.
    Param(u32),
}

/// Whether calling a function can suspend: wait (for a timer, another
/// component, another task) while other tasks run. Nothing in the source
/// says so: the checker works it out (`crate::effects`), from what each
/// function calls. A function that calls one it was passed suspends if
/// that one does, so a function type in a top-level function's parameters
/// is one of its effect parameters, chosen at each call like a type
/// parameter: `List<T>.map` with a function that suspends suspends, and
/// with one that does not, does not.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Eff {
    /// Not known yet: a node of the checker's effect graph.
    Node(u32),
    /// It can suspend.
    Suspends,
    /// It suspends if any of these effect parameters (of the function
    /// whose type or code this is) does; never, if there are none.
    Params(Rc<[u32]>),
}

impl Eff {
    /// It never suspends.
    pub fn never() -> Eff {
        Eff::Params(Rc::new([]))
    }

    pub fn is_never(&self) -> bool {
        matches!(self, Eff::Params(p) if p.is_empty())
    }

    /// Whether it suspends, given whether each effect parameter does.
    pub fn suspends_with(&self, effs: &[bool]) -> bool {
        match self {
            Eff::Suspends => true,
            Eff::Params(ps) => ps.iter().any(|p| effs.get(*p as usize).copied().unwrap_or(true)),
            Eff::Node(_) => true,
        }
    }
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

    /// The built-in type `name`, if it is one that takes no types: `Bool`, `U8`.
    pub fn built_in(name: &str) -> Option<Ty> {
        Some(match name {
            "Nil" => Ty::Nil,
            "Bool" => Ty::Bool,
            "Float" => Ty::Float,
            "Char" => Ty::Char,
            "Str" => Ty::Str,
            "Bytes" => Ty::Bytes,
            "U8x16" => Ty::U8x16,
            "Mask16" => Ty::Mask16,
            "Range" => Ty::Range,
            _ => Width::named(name)?.ty(),
        })
    }

    pub fn list(item: Ty) -> Ty {
        Ty::List(Rc::new(item))
    }

    /// An Iter whose items never suspend as they are made.
    pub fn iter(item: Ty) -> Ty {
        Ty::Iter(Rc::new(item), Eff::never())
    }

    /// An Iter that may suspend as it makes its items: `eff` says.
    pub fn iter_eff(item: Ty, eff: Eff) -> Ty {
        Ty::Iter(Rc::new(item), eff)
    }

    pub fn tuple(parts: Vec<Ty>) -> Ty {
        Ty::Tuple(parts.into())
    }

    /// A function type that never suspends.
    pub fn func(params: Vec<Ty>, ret: Ty) -> Ty {
        Ty::Fn(params.into(), Rc::new(ret), Eff::never())
    }

    /// A function type with the effect `eff`.
    pub fn func_eff(params: Vec<Ty>, ret: Ty, eff: Eff) -> Ty {
        Ty::Fn(params.into(), Rc::new(ret), eff)
    }

    /// `ty`, lent. What is in it is too, so that says it no more.
    pub fn lent(ty: &Ty) -> Ty {
        Ty::Lent(Rc::new(ty.given()))
    }

    /// The type, if it is lent as a whole, without saying so.
    pub fn unlent(self) -> Ty {
        match self {
            Ty::Lent(ty) => (*ty).clone(),
            ty => ty,
        }
    }

    /// The type without what it says is lent.
    pub fn given(&self) -> Ty {
        match self {
            Ty::Lent(ty) => ty.given(),
            Ty::List(item) => Ty::list(item.given()),
            Ty::Iter(item, eff) => Ty::iter_eff(item.given(), eff.clone()),
            Ty::Tuple(parts) => Ty::Tuple(parts.iter().map(Ty::given).collect()),
            Ty::Fn(params, ret, eff) => Ty::Fn(
                params.iter().map(Ty::given).collect(),
                Rc::new(ret.given()),
                eff.clone(),
            ),
            Ty::Named(name, args) => Ty::Named(name.clone(), args.iter().map(Ty::given).collect()),
            ty => ty.clone(),
        }
    }

    /// Whether something in the type is lent.
    pub fn has_lent(&self) -> bool {
        match self {
            Ty::Lent(_) => true,
            Ty::List(item) | Ty::Iter(item, _) => item.has_lent(),
            Ty::Tuple(parts) | Ty::Named(_, parts) => parts.iter().any(Ty::has_lent),
            Ty::Fn(params, ret, _) => ret.has_lent() || params.iter().any(Ty::has_lent),
            _ => false,
        }
    }

    /// The type with every function's effect taken out (as never), and
    /// whatever says that it is lent: what it is as data, since a function
    /// value is the same whether it suspends or not, and a value whether it
    /// is lent.
    pub fn erased(&self) -> Ty {
        match self {
            Ty::List(item) => Ty::list(item.erased()),
            Ty::Iter(item, _) => Ty::iter(item.erased()),
            Ty::Tuple(parts) => Ty::Tuple(parts.iter().map(Ty::erased).collect()),
            Ty::Fn(params, ret, _) => Ty::func(params.iter().map(Ty::erased).collect(), ret.erased()),
            Ty::Named(name, args) => Ty::Named(name.clone(), args.iter().map(Ty::erased).collect()),
            Ty::Lent(ty) => ty.erased(),
            ty => ty.clone(),
        }
    }

    /// The effect of calling it, if it is a function.
    pub fn eff(&self) -> Option<&Eff> {
        match self {
            Ty::Fn(_, _, eff) => Some(eff),
            _ => None,
        }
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
            Ty::List(item) | Ty::Lent(item) => item.has_vars(),
            Ty::Iter(item, _) => item.has_vars(),
            Ty::Tuple(parts) => parts.iter().any(Ty::has_vars),
            Ty::Fn(params, ret, _) => ret.has_vars() || params.iter().any(Ty::has_vars),
            Ty::Named(_, args) => args.iter().any(Ty::has_vars),
            _ => false,
        }
    }

    /// Whether the type holds the type parameter `i`.
    pub fn has_param(&self, i: u32) -> bool {
        match self {
            Ty::Param(p) => *p == i,
            Ty::List(item) | Ty::Iter(item, _) | Ty::Lent(item) => item.has_param(i),
            Ty::Tuple(parts) | Ty::Named(_, parts) => parts.iter().any(|p| p.has_param(i)),
            Ty::Fn(params, ret, _) => ret.has_param(i) || params.iter().any(|p| p.has_param(i)),
            _ => false,
        }
    }

    /// Whether type parameters are only where a value of the type shows what
    /// stands for them, not in a list or an object. The checker has the same
    /// rule (`lang/parser/loans.sq`).
    pub fn shows_params(&self) -> bool {
        match self {
            Ty::Param(_) => true,
            Ty::Tuple(parts) => parts.iter().all(Ty::shows_params),
            Ty::Named(name, parts) if ["Option", "Result"].contains(&&**name) => {
                parts.iter().all(Ty::shows_params)
            }
            ty => !ty.is_generic(),
        }
    }

    /// Whether it is not the same in each copy of a generic function.
    pub fn is_generic(&self) -> bool {
        match self {
            Ty::Param(_) | Ty::Var(_) => true,
            Ty::List(item) | Ty::Iter(item, _) | Ty::Lent(item) => item.is_generic(),
            Ty::Tuple(parts) | Ty::Named(_, parts) => parts.iter().any(Ty::is_generic),
            Ty::Fn(params, ret, _) => ret.is_generic() || params.iter().any(Ty::is_generic),
            _ => false,
        }
    }

    /// Whether the type mentions the record or enum `name`.
    pub fn mentions(&self, name: &str) -> bool {
        match self {
            Ty::List(item) | Ty::Lent(item) => item.mentions(name),
            Ty::Iter(item, _) => item.mentions(name),
            Ty::Tuple(parts) => parts.iter().any(|p| p.mentions(name)),
            Ty::Fn(params, ret, _) => ret.mentions(name) || params.iter().any(|p| p.mentions(name)),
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
            Ty::U8x16 => f.write_str("U8x16"),
            Ty::Mask16 => f.write_str("Mask16"),
            Ty::Float => f.write_str("Float"),
            Ty::Char => f.write_str("Char"),
            Ty::Str => f.write_str("Str"),
            Ty::Range => f.write_str("Range"),
            Ty::Writer => f.write_str("Writer"),
            Ty::List(item) => write!(f, "List<{}>", show(item)),
            Ty::Iter(item, _) => write!(f, "Iter<{}>", show(item)),
            Ty::Lent(ty) => write!(f, "lent {}", show(ty)),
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
            Ty::Fn(params, ret, _) => {
                f.write_str("fn(")?;
                for (i, param) in params.iter().enumerate() {
                    if i > 0 {
                        f.write_str(", ")?;
                    }
                    // As in lang/parser/types.sq.
                    if matches!(param, Ty::Fn(_, _, eff) if eff.is_never()) {
                        f.write_str("sync ")?;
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
    /// How many effect parameters it has: [`Eff::Params`] indexes them.
    pub effects: u32,
}

/// The traits each of a function's type parameters must have, by index.
pub type Bounds = Rc<[Rc<[Rc<str>]>]>;

impl Scheme {
    pub fn mono(ty: Ty) -> Scheme {
        Scheme {
            params: Rc::new([]),
            bounds: Rc::new([]),
            ty,
            effects: 0,
        }
    }

    /// Whether calling it suspends whatever it is passed: its effect is
    /// [`Eff::Suspends`].
    pub fn suspends(&self) -> bool {
        matches!(self.ty.eff(), Some(Eff::Suspends))
    }

    /// Whether its type or its bounds mention the type or trait `name`.
    pub fn mentions(&self, name: &str) -> bool {
        self.ty.mentions(name) || self.bounds.iter().any(|b| b.iter().any(|t| **t == *name))
    }
}

impl fmt::Display for Scheme {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.show_type(f)?;
        if self.suspends() {
            // Calling one making an Iter runs nothing: using the Iter does.
            match &self.ty {
                Ty::Fn(_, ret, _) if matches!(**ret, Ty::Iter(..)) => f.write_str(", its items suspend")?,
                _ => f.write_str(", suspends")?,
            }
        }
        Ok(())
    }
}

impl Scheme {
    fn show_type(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.params.is_empty() {
            return fmt::Display::fmt(&self.ty, f);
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
        assert_eq!(ty.to_string(), "fn(List<Int>, sync fn(Int) -> Bool)");
        let scheme = Scheme {
            params: Rc::new(["T".into()]),
            bounds: Rc::new([Rc::new([])]),
            ty: Ty::func(vec![Ty::list(Ty::Param(0))], Ty::Param(0)),
            effects: 0,
        };
        assert_eq!(scheme.to_string(), "fn<T>(List<T>) -> T");
        let scheme = Scheme {
            params: Rc::new(["T".into(), "U".into()]),
            bounds: Rc::new([Rc::new(["Show".into(), "Eq".into()]), Rc::new([])]),
            ty: Ty::func(vec![Ty::Param(0), Ty::Param(1)], Ty::Str),
            effects: 0,
        };
        assert_eq!(scheme.to_string(), "fn<T: Show + Eq, U>(T, U) -> Str");
        let waits = Scheme::mono(Ty::func_eff(vec![Ty::Int], Ty::Nil, Eff::Suspends));
        assert_eq!(waits.to_string(), "fn(Int), suspends");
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
