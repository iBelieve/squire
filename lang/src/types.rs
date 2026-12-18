//! Types, as the checker works with them.

use std::fmt;
use std::rc::Rc;

/// A type.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Ty {
    Nil,
    Bool,
    Int,
    Float,
    Str,
    /// `start..end`: a range of Ints.
    Range,
    List(Rc<Ty>),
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

impl Ty {
    pub fn list(item: Ty) -> Ty {
        Ty::List(Rc::new(item))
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
            Ty::Fn(params, ret) => ret.has_vars() || params.iter().any(Ty::has_vars),
            Ty::Named(_, args) => args.iter().any(Ty::has_vars),
            _ => false,
        }
    }

    /// Whether the type mentions the record or enum `name`.
    pub fn mentions(&self, name: &str) -> bool {
        match self {
            Ty::List(item) => item.mentions(name),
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
            Ty::Float => f.write_str("Float"),
            Ty::Str => f.write_str("Str"),
            Ty::Range => f.write_str("Range"),
            Ty::List(item) => write!(f, "List<{}>", show(item)),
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
    }
}
