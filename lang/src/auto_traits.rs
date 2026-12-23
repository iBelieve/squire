//! `Eq`, `Hash` and `Ord`: the traits a type has by what it is made of.
//!
//! Nothing implements them, but for a class's `Eq`: a record, enum or tuple
//! has `Eq` or `Hash` if everything it holds does, so `==` and `hash` always
//! agree, and no type can get them wrong. A record or tuple has `Ord` in the
//! same way, and its first field or part that differs decides. An object of
//! a class can change and has an identity (`a === b`), so only the class can
//! say when two are equal:
//! `impl Eq for Name { fn eq(self, other: Name) -> Bool { ... } }`.
//! It has no `Hash`. What can change (a list, Bytes, a Map, a Set) has no
//! `Hash`: a Map could not find a key that changed. `==` needs `Eq`, `<` and `sort` need
//! `Ord`, and the keys of a `Map` and the items of a `Set` need `Hash`.
//! A type parameter has one if its bounds say so: `fn f<T: Hash>(x: T)`.

use crate::check::{Body, Checker, Needs, collection, impl_tag, replace_params};
use crate::package::own_name;
use crate::types::Ty;
use std::collections::BTreeSet;
use std::rc::Rc;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Auto {
    /// `a == b` compares two of them.
    Eq,
    /// `x.hash()` gives a number that is the same for equal ones. It has
    /// `Eq` too.
    Hash,
    /// `a < b` orders two of them. It has `Eq` too.
    Ord,
}

/// The method of an `impl Eq`.
pub const EQ: &str = "eq";

impl Auto {
    pub const ALL: [Auto; 3] = [Auto::Eq, Auto::Hash, Auto::Ord];

    pub fn name(self) -> &'static str {
        match self {
            Auto::Eq => "Eq",
            Auto::Hash => "Hash",
            Auto::Ord => "Ord",
        }
    }

    pub fn named(name: &str) -> Option<Auto> {
        Auto::ALL.into_iter().find(|t| t.name() == name)
    }

    /// Whether a type parameter with these bounds has the trait.
    fn bound_by(self, bounds: &[Rc<str>]) -> bool {
        bounds
            .iter()
            .any(|b| **b == *self.name() || (self == Auto::Eq && Auto::named(b).is_some()))
    }

    /// Fail unless `ty` (solved) has the trait, saying why it does not.
    /// `needs` has the type parameters in force. What it relies on goes in
    /// `looked`. An unknown in it is not held against it.
    pub fn check(self, checker: &Checker, ty: &Ty, needs: &Needs, looked: &mut Looked) -> Result<(), String> {
        let generics = needs.generics;
        let mut search = Search {
            which: self,
            checker,
            needs,
            looked,
        };
        let Some((part, why)) = search.lacking(ty) else {
            return Ok(());
        };
        let name = self.name();
        let shown = ty.show(generics);
        if let Ty::Param(_) = part {
            let param = part.show(generics).to_string();
            if param == "Self" {
                return Err(format!(
                    "Self does not implement {name}, as a trait cannot ask for it (not yet): leave this method without a body, and write it in each impl"
                ));
            }
            return Err(format!(
                "{param} does not implement {name}: require it, like <{param}: {name}>"
            ));
        }
        let holds = match part == *ty {
            true => String::new(),
            false => format!("it holds a {}, and ", part.show(generics)),
        };
        Err(format!("{shown} does not implement {name}: {holds}{why}"))
    }
}

/// What a search for a type's traits looked at.
#[derive(Default)]
pub struct Looked {
    /// The types it looked into and the impls it relies on: a change to one
    /// may take the trait away.
    pub uses: BTreeSet<Rc<str>>,
    /// The types it looked into for each trait: one that holds itself has
    /// the trait if the rest of it does.
    seen: Vec<(Auto, Ty)>,
}

struct Search<'a> {
    which: Auto,
    checker: &'a Checker,
    needs: &'a Needs<'a>,
    looked: &'a mut Looked,
}

impl Search<'_> {
    /// The part of `ty` (or all of it) that lacks the trait, and why.
    fn lacking(&mut self, ty: &Ty) -> Option<(Ty, String)> {
        let no = |why: &str| Some((ty.clone(), why.into()));
        if self.which == Auto::Ord {
            match ty {
                Ty::Int | Ty::Sized(_) | Ty::Float | Ty::Char | Ty::Str | Ty::Var(_) => return None,
                Ty::Param(i) if self.bound(*i) => return None,
                Ty::Bool => {
                    return no(
                        "neither true nor false comes first by itself: say which with x.sort_true_first() or x.sort_false_first()",
                    );
                }
                // By what they hold, below.
                Ty::Tuple(_) => {}
                Ty::Named(name, _) if self.is_record(name) => {}
                _ => {
                    return no(
                        "only integers, Floats, Chars, Strs, and tuples and records of them have an order",
                    );
                }
            }
        }
        match ty {
            Ty::Nil | Ty::Bool | Ty::Int | Ty::Sized(_) | Ty::Char | Ty::Str | Ty::Range | Ty::Var(_) => None,
            Ty::Float if self.which == Auto::Hash => {
                no("Floats cannot be keys: NaN is not even equal to itself")
            }
            Ty::List(_) | Ty::Bytes if self.which == Auto::Hash => {
                no("a list or Bytes can change, so it cannot be a key: use a tuple, or a Str made from it")
            }
            Ty::Float | Ty::Bytes => None,
            Ty::Param(i) if self.bound(*i) => None,
            Ty::Param(_) => no(""),
            Ty::Fn(..) => no("functions cannot be compared"),
            Ty::Writer => no("Streams cannot be compared"),
            Ty::Iter(..) => {
                no("an Iter cannot be compared: compare its items, like a.to_list() == b.to_list()")
            }
            Ty::List(item) => self.lacking(item),
            Ty::Tuple(parts) => parts.iter().find_map(|part| self.lacking(part)),
            Ty::Named(name, args) => {
                if self
                    .looked
                    .seen
                    .iter()
                    .any(|(which, seen)| *which == self.which && seen == ty)
                {
                    return None;
                }
                self.looked.uses.insert(name.clone());
                let info = self.checker.type_info(name)?;
                if collection(ty).is_some() {
                    return match self.which {
                        Auto::Hash => no("a Map or a Set can change, so it cannot be a key"),
                        _ => args.iter().find_map(|arg| self.lacking(arg)),
                    };
                }
                if info.resource {
                    return no("resources cannot be compared");
                }
                if info.class {
                    return match self.which {
                        Auto::Hash => no(
                            "an object of a class can change, so it cannot be a key: use a field that names it, like an id",
                        ),
                        _ => self.class_lacks_eq(ty, name, args),
                    };
                }
                self.looked.seen.push((self.which, ty.clone()));
                info.body
                    .types()
                    .find_map(|held| self.lacking(&replace_params(held, args)))
            }
        }
    }

    /// The part of an object of the class `name` that lacks `Eq`, and why:
    /// all of it, without an `impl Eq`, or what that asks of `args`.
    fn class_lacks_eq(&mut self, ty: &Ty, name: &Rc<str>, args: &[Ty]) -> Option<(Ty, String)> {
        let eq: Rc<str> = Auto::Eq.name().into();
        let Some(info) = self.checker.impl_of(&eq, name) else {
            let params = self.checker.type_info(name)?.generics.join(", ");
            let own = own_name(name);
            let (outer, of) = match args {
                [] => (String::new(), own.to_string()),
                _ => (
                    format!("<{}: {eq}>", params.replace(", ", &format!(": {eq}, "))),
                    format!("{own}<{params}>"),
                ),
            };
            let why = format!(
                "a class says when two are equal, with impl{outer} {eq} for {of} {{ fn {EQ}(self, other: {of}) -> Bool {{ ... }} }}, and === asks whether they are the same object"
            );
            return Some((ty.clone(), why));
        };
        self.looked.uses.insert(impl_tag(&eq, name));
        for (arg, traits) in args.iter().zip(&info.arg_bounds) {
            for needed in traits.iter() {
                if *needed == eq {
                    if let Some(lacking) = self.lacking(arg) {
                        return Some(lacking);
                    }
                    continue;
                }
                if let Err(why) = self.checker.satisfies(arg, needed, self.needs, self.looked) {
                    return Some((ty.clone(), format!("{why} (impl {} needs it)", info.title)));
                }
            }
        }
        None
    }

    fn is_record(&mut self, name: &Rc<str>) -> bool {
        // Another kind of type may become a record, and the other way round.
        self.looked.uses.insert(name.clone());
        self.checker
            .type_info(name)
            .is_some_and(|info| !info.class && !info.resource && matches!(info.body, Body::Record(_)))
    }

    fn bound(&self, param: u32) -> bool {
        self.needs
            .bounds
            .get(param as usize)
            .is_some_and(|bounds| self.which.bound_by(bounds))
    }
}
