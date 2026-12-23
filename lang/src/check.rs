//! The type checker: every input is checked before any of it runs. It is
//! written in Squire (`lang/parser/checker.sq`, which says how types work):
//! this keeps what the rest of the compiler, in Rust, needs of what it
//! finds: what the inputs so far define ([`Facts`]), and each input's
//! code with its types ([`crate::ast::Note`]).
//!
//! What is left here is that contracts only look at values, and which
//! methods check what is true of their object ([`crate::rules`]) as they
//! return, as [`crate::purity`] is still in Rust.

pub(crate) mod reader;

use crate::ast::{
    At, Block, Contract, Expr, FnDef, Holds, ImplDef, Node, Owns, StmtKind, TypeExpr, walk, walk_expr,
};
use crate::front::{self, Encoded, Problem, Refusal, Sources, World};
use crate::lexer::Pos;
use crate::package::AllFaked;
use crate::purity::{Defs, Pass, Purity};
use crate::rules;
use crate::session::PRELUDE;
use crate::types::{Scheme, Ty};
use std::cell::RefCell;
use std::collections::{BTreeMap, HashSet};
use std::rc::Rc;

/// How a name was defined.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// By `let` (or a parameter, a loop's variable, a pattern): a name for
    /// a value, which cannot be assigned.
    Let,
    /// By `var`: a variable, which can be assigned.
    Var,
    /// By `fn`: redefined only by another `fn`.
    Fn,
}

/// A global: its type, and how calls of it go.
#[derive(Debug, Clone)]
pub struct Global {
    pub scheme: Scheme,
    pub kind: Kind,
    /// Whether it is a static function, `fn Counter.new(...)`, called on
    /// the type rather than on a value.
    pub static_fn: bool,
}

/// What a top-level statement gave, for the REPL to show.
#[derive(Debug, Clone, PartialEq)]
pub enum Shown {
    /// Nothing to show.
    Nothing,
    /// An expression's value has this type.
    Value(String),
    /// Globals were defined with these types: more than one by taking a value
    /// apart.
    Defined(Vec<(Rc<str>, String)>),
    /// Something else to say: `record Point`.
    Note(Rc<str>),
    /// A test, by its name: it runs at once.
    Test(Rc<str>),
}

/// What a record, class or enum holds, in [`Ty`]s: [`Ty::Param`] for its
/// type parameters.
#[derive(Debug, Clone, PartialEq)]
pub enum Body {
    /// A record's fields, or a class's.
    Record(Vec<(Rc<str>, Ty)>),
    Enum(Vec<(Rc<str>, Holds<Ty>)>),
    /// `type Port = U16 where self != 0`: the type it is some of the values
    /// of. Code runs with that one ([`Facts::plain`]).
    Refined(Ty),
}

impl Body {
    /// What the case `name` holds, if this is an enum that has it.
    pub fn case(&self, name: &str) -> Option<&Holds<Ty>> {
        match self {
            Body::Enum(cases) => Some(&cases.iter().find(|(c, _)| **c == *name)?.1),
            Body::Record(_) | Body::Refined(_) => None,
        }
    }

    /// The types its fields or cases hold, in order.
    pub fn types(&self) -> impl Iterator<Item = &Ty> {
        let (fields, cases, refined) = match self {
            Body::Record(fields) => (&fields[..], &[][..], None),
            Body::Enum(cases) => (&[][..], &cases[..], None),
            Body::Refined(base) => (&[][..], &[][..], Some(base)),
        };
        let held = cases.iter().flat_map(|(_, holds)| holds.types());
        fields.iter().map(|(_, ty)| ty).chain(held).chain(refined)
    }
}

/// A record, class or enum.
#[derive(Debug, Clone)]
pub struct TypeInfo {
    /// The names of its type parameters, as its definition gives them.
    pub generics: Rc<[Rc<str>]>,
    pub body: Body,
    /// Whether it is a class (or a resource): an object that can change,
    /// not a value.
    pub class: bool,
    /// Whether it is a resource: one owner, and dropped when that owner is
    /// done with it.
    pub resource: bool,
    /// A class's `var` fields, which can be assigned.
    pub vars: Rc<[Rc<str>]>,
    /// The function that checks what is true of every value of it, if
    /// something is said to be ([`crate::rules`]).
    pub rules: Option<Rc<FnDef>>,
    /// Its definition, for `:show`.
    pub source: Rc<str>,
}

/// The method of an `impl Eq`, which says when two objects of a class are
/// equal.
pub const EQ: &str = "eq";

/// The prelude's resource that is a WIT stream.
pub(crate) const STREAM: &str = "Stream";

/// What kind of thing holding others a type is, if it is one that can
/// change in place and moves to a new name: a list, Bytes, a Map or a
/// Set.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Collection {
    List,
    Bytes,
    Map,
    Set,
}

/// The kind of [`Collection`] the type `ty` is.
pub fn collection(ty: &Ty) -> Option<Collection> {
    match ty {
        Ty::List(_) => Some(Collection::List),
        Ty::Bytes => Some(Collection::Bytes),
        Ty::Named(name, _) if &**name == "Map" => Some(Collection::Map),
        Ty::Named(name, _) if &**name == "Set" => Some(Collection::Set),
        _ => None,
    }
}

/// The key and value types of the type `ty`, if it is a Map.
pub fn map_types(ty: &Ty) -> Option<(Ty, Ty)> {
    match (collection(ty), ty) {
        (Some(Collection::Map), Ty::Named(_, args)) => Some((args[0].clone(), args[1].clone())),
        _ => None,
    }
}

/// How many types within types [`Facts::holds`] looks into, before it takes
/// a type to hold everything.
const MAX_HELD: usize = 500;

/// What the inputs so far define.
#[derive(Debug, Clone, Default)]
pub struct Facts {
    globals: BTreeMap<Rc<str>, Global>,
    types: BTreeMap<Rc<str>, TypeInfo>,
    /// Each trait's definition, for `:show`.
    traits: BTreeMap<Rc<str>, Rc<str>>,
    /// Each impl, by its trait and its type's name, as `:defs` shows it: `Show
    /// for List<T>`.
    impls: BTreeMap<(Rc<str>, Rc<str>), Rc<str>>,
    /// The trait each impl's method comes from, by the method's global
    /// name: `Point.show` is `Show`'s.
    owners: BTreeMap<Rc<str>, Rc<str>>,
    /// The code of the functions, for [`crate::purity`].
    pub(crate) defs: Defs,
}

impl Facts {
    /// The trait that gives the global `name`, a method, if one does.
    pub fn owner(&self, name: &str) -> Option<&Rc<str>> {
        self.owners.get(name)
    }

    /// Every type's method `method` that a trait gives it, by global name.
    pub fn trait_methods_named(&self, method: &str) -> Vec<Rc<str>> {
        let named = |name: &&Rc<str>| name.split_once('.').is_some_and(|(_, m)| m == method);
        self.owners.keys().filter(named).cloned().collect()
    }

    pub fn globals(&self) -> &BTreeMap<Rc<str>, Global> {
        &self.globals
    }

    /// The definitions of the traits defined so far.
    pub fn traits(&self) -> &BTreeMap<Rc<str>, Rc<str>> {
        &self.traits
    }

    /// The impls defined so far: `Show for Point`.
    pub fn impls(&self) -> impl Iterator<Item = &Rc<str>> {
        self.impls.values()
    }

    /// The records and enums defined so far, the prelude's too.
    pub fn types(&self) -> &BTreeMap<Rc<str>, TypeInfo> {
        &self.types
    }

    /// The record or enum `name`.
    pub fn type_info(&self, name: &str) -> Option<&TypeInfo> {
        self.types.get(name)
    }

    /// The type that `def` gives a trait.
    pub fn impl_target(&self, def: &ImplDef) -> Ty {
        let param = |name| def.generics.iter().position(|g| g == name);
        let mut args =
            (def.args.iter()).map(|name| Ty::Param(param(name).expect("a type parameter's name") as u32));
        match &*def.target {
            "List" => Ty::list(args.next().expect("a list has items")),
            name => Ty::built_in(name).unwrap_or_else(|| Ty::Named(def.target.clone(), args.collect())),
        }
    }

    /// The type that `ty` is some of the values of, if it is made with a
    /// `where`.
    fn refined(&self, ty: &Ty) -> Option<&Ty> {
        let Ty::Named(name, _) = ty else {
            return None;
        };
        match &self.types.get(name)?.body {
            Body::Refined(base) => Some(base),
            _ => None,
        }
    }

    /// `ty` as code runs with it: a Port, anywhere in it, is a U16.
    pub fn plain(&self, ty: &Ty) -> Ty {
        match ty {
            Ty::List(item) => Ty::list(self.plain(item)),
            Ty::Iter(item, eff) => Ty::iter_eff(self.plain(item), eff.clone()),
            Ty::Tuple(parts) => Ty::Tuple(parts.iter().map(|p| self.plain(p)).collect()),
            Ty::Fn(params, ret, eff) => Ty::func_eff(
                params.iter().map(|p| self.plain(p)).collect(),
                self.plain(ret),
                eff.clone(),
            ),
            Ty::Named(name, args) => match self.refined(ty) {
                Some(base) => base.clone(),
                None => Ty::Named(name.clone(), args.iter().map(|a| self.plain(a)).collect()),
            },
            ty => ty.clone(),
        }
    }

    /// Whether values of `ty` are resources or hold one (an Option of one,
    /// an enum with a case that holds one, a record with a field that
    /// does, a list of them): moved, never copied.
    pub fn affine(&self, ty: &Ty) -> bool {
        self.affine_in(ty, None, &mut Vec::new())
    }

    /// The same, if the type parameter `resource` stands for a resource.
    fn affine_in(&self, ty: &Ty, resource: Option<u32>, seen: &mut Vec<Rc<str>>) -> bool {
        let (name, args) = match ty {
            // A list of resources owns them.
            Ty::List(item) => return self.affine_in(item, resource, seen),
            // So does a tuple, as a record.
            Ty::Tuple(parts) => return parts.iter().any(|p| self.affine_in(p, resource, seen)),
            Ty::Named(name, args) => (name, args),
            Ty::Param(i) => return resource == Some(*i),
            _ => return false,
        };
        if args.iter().any(|a| self.affine_in(a, resource, seen)) {
            return true;
        }
        if seen.contains(name) {
            return false;
        }
        let Some(info) = self.types.get(name) else {
            return false;
        };
        if info.resource {
            return true;
        }
        seen.push(name.clone());
        // A record holding one owns it; a class cannot hold one.
        !info.class && (info.body.types()).any(|ty| self.affine_in(&replace_params(ty, args), resource, seen))
    }

    /// Whether `ty`, in a generic function, is or holds a resource.
    fn owns(&self, ty: &Ty) -> Owns {
        let mut params = Vec::new();
        params_in(ty, &mut params);
        let given = |i: &u32| self.affine_in(ty, Some(*i), &mut Vec::new());
        Owns {
            always: self.affine(ty),
            params: (params.iter().filter(|i| given(i)))
                .fold(0, |bits, i| bits | crate::ast::param_bit(*i as usize)),
        }
    }

    /// Whether a value of type `ty` can have a list in it that another
    /// value has too: a list itself (or Bytes, a Map, a Set), or one in a
    /// tuple, a record or an enum's case. Not one in a class's object,
    /// which every name for the object reaches there. A type parameter can.
    pub fn has_lists(&self, ty: &Ty) -> bool {
        self.finds(ty, &mut Vec::new(), &|ty| {
            matches!(ty, Ty::Param(_)) || collection(ty).is_some()
        })
    }

    /// Whether a value of type `ty` can hold one of type `other`, however
    /// deep, but not in a list.
    pub fn holds(&self, ty: &Ty, other: &Ty) -> bool {
        self.finds(ty, &mut Vec::new(), &|ty| ty == other)
    }

    /// Whether `test` holds for `ty` or a type a value of it can hold, but
    /// for those in a list, a class's object or one of the types in `seen`.
    fn finds(&self, ty: &Ty, seen: &mut Vec<Ty>, test: &dyn Fn(&Ty) -> bool) -> bool {
        if test(ty) {
            return true;
        }
        if collection(ty).is_some() || seen.contains(ty) {
            return false;
        }
        // Types of ever more parts, each in the next, may never end.
        if seen.len() > MAX_HELD {
            return true;
        }
        seen.push(ty.clone());
        self.parts_of(ty).iter().any(|part| self.finds(part, seen, test))
    }

    /// The types of what a value of type `ty` holds; none for a class.
    fn parts_of(&self, ty: &Ty) -> Vec<Ty> {
        let (name, args) = match ty {
            Ty::Tuple(parts) => return parts.to_vec(),
            Ty::Named(name, args) => (name, args),
            _ => return Vec::new(),
        };
        match self.type_info(name) {
            Some(info) if !info.class => info.body.types().map(|ty| replace_params(ty, args)).collect(),
            _ => Vec::new(),
        }
    }
}

/// Checks one input after another, each with what those before it define.
pub struct Checker {
    part: front::Checker,
    facts: Rc<Facts>,
    /// As they were before the last input that checked.
    before: Rc<Facts>,
    /// Where the last input calls `todo()`: code not written yet, which runs (and
    /// fails there), and which `squire check` lists and CI refuses (see
    /// [`crate::diag::in_ci`]).
    todos: Vec<Pos>,
    /// Whether each import of the world waits.
    pub(crate) host_async: Vec<bool>,
    /// The values of the program's `const`s, once [`crate::comptime::build`]
    /// worked them out.
    pub built: Rc<crate::comptime::Constants>,
}

/// An input that is right.
pub struct Checked {
    pub block: Block,
    /// What each statement gave.
    pub shown: Vec<Shown>,
}

thread_local! {
    /// A checker that knows the prelude, for others to start from, and what it found
    /// in it: checking that takes longer than checking most programs.
    static BEGUN: RefCell<Option<(front::Checker, Encoded)>> = const { RefCell::new(None) };
}

fn no_prelude(refusal: &Refusal) -> ! {
    match refusal.problems.first() {
        Some(problem) => panic!("the prelude does not check: {problem}"),
        None => panic!("the prelude does not check"),
    }
}

impl std::ops::Deref for Checker {
    type Target = Facts;

    fn deref(&self) -> &Facts {
        &self.facts
    }
}

impl Checker {
    /// One that knows only the prelude, and that.
    pub fn new() -> (Checker, Checked) {
        let (part, prelude) = BEGUN.with_borrow_mut(|slot| {
            if !slot.as_ref().is_some_and(|(part, _)| part.works()) {
                *slot = None;
            }
            let (part, prelude) = slot.get_or_insert_with(|| {
                let mut part = front::Checker::default();
                let prelude = part.code(PRELUDE, 1, None).unwrap_or_else(|e| no_prelude(&e));
                (part, prelude)
            });
            (part.fork(), prelude.clone())
        });
        let mut checker = Checker {
            part,
            facts: Rc::default(),
            before: Rc::default(),
            todos: Vec::new(),
            host_async: Vec::new(),
            built: Rc::default(),
        };
        let prelude = checker.keep(Ok(prelude), &[PRELUDE]);
        let prelude = prelude.unwrap_or_else(|e| no_prelude(&e));
        (checker, prelude)
    }

    /// Check a program that is no file, whose first line is number `line`. On success
    /// its globals are defined; on failure nothing changes, and the error is the
    /// first found. If it is the code made for a world's imports, `waits` says
    /// whether each of them waits.
    pub fn code(&mut self, source: &str, line: u32, waits: Option<&[bool]>) -> Result<Checked, Refusal> {
        let result = self.part.code(source, line, waits);
        self.keep(result, &[source])
    }

    /// Read a program's files, to check them with [`Checker::files`]. `world` names
    /// what its imports define. Gives the program's fakes.
    pub fn read(&mut self, sources: &Sources, world: &[&str], tests: bool) -> Result<AllFaked, Vec<Problem>> {
        let read = self.part.read(sources, world, tests, crate::sqd::READER)?;
        Ok(read.reader("").faked())
    }

    /// Check the program last read, whose files have these `texts`, for all that is
    /// wrong with it, or only the first thing found.
    ///
    /// The checks over the whole input (which calls need `await`, integer
    /// literals that fit no type, the traits that calls need, Iters that recurse)
    /// run only once no statement has an error: a skipped statement
    /// leaves them too little to go on, and they would report errors that
    /// only follow from it.
    pub fn files(&mut self, texts: &[&str], world: Option<&World>, all: bool) -> Result<Checked, Refusal> {
        let result = self.part.files(world, all);
        let mut texts = texts.to_vec();
        texts.push(crate::sqd::READER);
        texts.extend(world.map(|world| world.preamble.as_str()));
        self.keep(result, &texts)
    }

    /// Forget what the last input defined, as it then failed to run.
    pub fn undo(&mut self) {
        self.part.undo();
        self.facts = self.before.clone();
    }

    /// The type of an expression, without running it (`:type`).
    pub fn type_of(&mut self, source: &str) -> Result<String, Problem> {
        self.part.type_of(source)
    }

    /// The `todo()`s of the last input.
    pub fn todos(&self) -> &[Pos] {
        &self.todos
    }

    /// Keep what an input, whose files have these `texts`, defines, if it is right.
    fn keep(&mut self, result: Result<Encoded, Refusal>, texts: &[&str]) -> Result<Checked, Refusal> {
        let given = result.inspect_err(|refusal| self.todos.clone_from(&refusal.todos))?;
        let mut reader = given.checked(self.facts.clone());
        let defined = reader.defined();
        let mut facts = Facts::clone(&self.facts);
        facts.add(defined);
        let facts = Rc::new(facts);
        reader.facts = Some(facts.clone());
        let checked = Checked {
            block: reader.placed(texts),
            shown: reader.shown(),
        };
        self.todos = reader.places();
        drop(reader);
        self.before = std::mem::replace(&mut self.facts, facts);
        let changed = self.facts.defs.changed_by(&checked.block);
        Rc::get_mut(&mut self.facts)
            .expect("no reader has them any more")
            .add_code(&checked.block);
        let right = self.contracts_are_pure(&checked.block, changed);
        let right = right.and_then(|()| self.consts_are_pure(&checked.block));
        let right = right.and_then(|()| self.eqs_are_pure(&checked.block));
        match right.and_then(|()| self.note_keepers(&checked.block)) {
            Ok(()) => Ok(checked),
            Err(problem) => {
                self.undo();
                Err(Refusal {
                    problems: vec![problem],
                    todos: self.todos.clone(),
                    incomplete: false,
                })
            }
        }
    }

    /// Fail if a class's `eq` is not pure, or one from before is not any
    /// more, now that `program` is defined: `==` looks at its values, however
    /// often it calls `eq` for that.
    fn eqs_are_pure(&self, program: &Block) -> Result<(), Problem> {
        for (_, class) in self.impls.keys().filter(|(of, _)| &**of == "Eq") {
            let why = match Pass::new(self).function(&format!("{class}.{EQ}").into()) {
                Purity::Pure => continue,
                Purity::IfPassed => "calls a function that a value holds".into(),
                Purity::Not(why) => why.to_string(),
            };
            let here = program.stmts.iter().find_map(|stmt| match &stmt.kind {
                StmtKind::Impl(def) if &*def.trait_name == "Eq" && def.target == *class => {
                    def.methods.first().map(|method| method.pos)
                }
                _ => None,
            });
            // The code of one from before is not this input's.
            let last = program.stmts.last().map(|stmt| stmt.pos);
            return Err(wrong(
                here.or(last).unwrap_or_default(),
                format!(
                    "{class}.{EQ} says whether two values are equal, so it can only look at them, but it {why}"
                ),
            ));
        }
        Ok(())
    }

    /// Fail if a `const` or a `comptime assert` in `program` is not pure: it
    /// is worked out as the program is built ([`crate::comptime`]). The
    /// checker saw that it reads only other consts, and holds only data.
    fn consts_are_pure(&self, program: &Block) -> Result<(), Problem> {
        let mut pass = Pass::new(self);
        for stmt in program.stmts.iter().filter(|s| s.comptime) {
            let (what, expr) = match &stmt.kind {
                StmtKind::Let(name, _, value, _) => {
                    (format!("const {}", crate::package::own_name(name)), value)
                }
                StmtKind::Expr(call) => ("comptime assert".to_string(), call),
                _ => continue,
            };
            if let Err(why) = pass.must_be_pure(&[], expr) {
                return Err(wrong(
                    why.pos,
                    format!(
                        "{what} is worked out as the program is built, so it only works with values, but {why}"
                    ),
                ));
            }
        }
        Ok(())
    }

    /// Fail if a contract in `program` is not pure, or one from before is not
    /// any more, as `changed` says can be.
    fn contracts_are_pure(&self, program: &Block, changed: bool) -> Result<(), Problem> {
        let mut looks: Vec<(String, &At<Expr>)> = Vec::new();
        looks_in(program, &mut looks);
        for stmt in &program.stmts {
            match &stmt.kind {
                StmtKind::Impl(def) => def.methods.iter().for_each(|m| looks_in(&m.body, &mut looks)),
                StmtKind::Trait(def) => def.methods.iter().for_each(|m| looks_in(&m.def.body, &mut looks)),
                _ => {}
            }
        }
        let new = looks.len();
        if changed {
            self.defs.all().for_each(|def| looks_in(&def.body, &mut looks));
        }
        let mut pass = Pass::new(self);
        for (i, (of, expr)) in looks.iter().enumerate() {
            let Some(names) = expr.note.as_ref().and_then(|note| note.looks.as_ref()) else {
                continue;
            };
            if let Err(why) = pass.must_be_pure(names, expr) {
                // The code of one from before is not this input's.
                let last = || program.stmts.last().map_or(why.pos, |stmt| stmt.pos);
                return Err(wrong(
                    if i < new { why.pos } else { last() },
                    format!("a contract only looks at values, but {of} {why}"),
                ));
            }
        }
        Ok(())
    }
}

impl Facts {
    /// Whether the type `name` is a class with `invariant`s.
    fn is_ruled_class(&self, name: &str) -> bool {
        self.types
            .get(name)
            .is_some_and(|info| info.class && info.rules.is_some())
    }

    /// Fail if a rule of the type `name` reads an object in it: that can
    /// change without its rules being checked.
    fn rules_stay_true(&self, name: &Rc<str>) -> Result<(), Problem> {
        let info = &self.types[name];
        let (Some(def), Body::Record(fields)) = (&info.rules, &info.body) else {
            return Ok(());
        };
        let changing: Vec<(&Rc<str>, Rc<str>)> = fields
            .iter()
            .filter_map(|(field, ty)| Some((field, self.changing_in(ty, &mut Vec::new())?)))
            .collect();
        for rule in rules::rules(def) {
            let mut read = None;
            // The whole of self is all of its fields, but for where it is
            // only what one field is of.
            let mut whole = 0;
            // What stays so whatever happens to the field it is of: how many
            // items it has, and a field of its object that no code can set.
            let mut steady: HashSet<*const Expr> = HashSet::new();
            let type_of = |place: &Expr| match place {
                Expr::Field(base, field) if is_self(base) => {
                    fields.iter().find(|(f, _)| f == field).map(|(_, ty)| ty)
                }
                _ => None,
            };
            walk_expr(&rule.condition, true, &mut |node, _| match node {
                Node::Expr(Expr::Field(object, of))
                    if type_of(object).is_some_and(|ty| self.is_fixed(ty, of)) =>
                {
                    steady.insert(&raw const object.node);
                }
                Node::Expr(Expr::Method(list, name, ..))
                    if &**name == "len" && type_of(list).is_some_and(|ty| collection(ty).is_some()) =>
                {
                    steady.insert(&raw const list.node);
                }
                Node::Expr(e @ Expr::Field(base, field)) if is_self(base) => {
                    whole -= 1;
                    if !steady.contains(&(&raw const *e)) {
                        read = read.or_else(|| changing.iter().find(|(f, _)| *f == field));
                    }
                }
                Node::Expr(expr) if is_self(expr) => whole += 1,
                _ => {}
            });
            if whole > 0 {
                read = read.or(changing.first());
            }
            if let Some((field, class)) = read {
                return Err(wrong(
                    rule.condition.pos,
                    format!(
                        "{} cannot be kept: {field} holds an object ({class}) that can change with nothing to check this",
                        rule.title
                    ),
                ));
            }
        }
        Ok(())
    }

    /// Whether the field `of` of an object of type `ty` stays what it is made
    /// with, as does all in it.
    fn is_fixed(&self, ty: &Ty, of: &str) -> bool {
        let Ty::Named(name, _) = ty else {
            return false;
        };
        let Some(info) = self.types.get(name).filter(|info| info.class) else {
            return false;
        };
        let Body::Record(fields) = &info.body else {
            return false;
        };
        let field = fields.iter().find(|(field, _)| &**field == of);
        !info.vars.iter().any(|var| **var == *of)
            && field.is_some_and(|(_, ty)| self.changing_in(ty, &mut Vec::new()).is_none())
    }

    /// A class with a field that can change that values of `ty` are, or
    /// hold. A Map is a value, for all that the prelude has a class for it.
    fn changing_in(&self, ty: &Ty, seen: &mut Vec<Ty>) -> Option<Rc<str>> {
        let Ty::Named(name, args) = ty else {
            return match ty {
                Ty::List(item) => self.changing_in(item, seen),
                Ty::Tuple(parts) => parts.iter().find_map(|part| self.changing_in(part, seen)),
                _ => None,
            };
        };
        if seen.contains(ty) {
            return None;
        }
        seen.push(ty.clone());
        let info = self.type_info(name)?;
        let args = args.iter().find_map(|arg| self.changing_in(arg, seen));
        if collection(ty).is_some() {
            return args;
        }
        if info.class && !info.vars.is_empty() {
            return Some(name.clone());
        }
        args.or_else(|| info.body.types().find_map(|part| self.changing_in(part, seen)))
    }
}

impl Checker {
    /// Note which methods in `program` can change an object that has
    /// `invariant`s, which they check when they return.
    fn note_keepers(&self, program: &Block) -> Result<(), Problem> {
        let mut methods: Vec<&Rc<FnDef>> = Vec::new();
        for stmt in &program.stmts {
            match &stmt.kind {
                StmtKind::Fn(def) => methods.push(def),
                StmtKind::Impl(def) => methods.extend(&def.methods),
                StmtKind::Type(def) => self.rules_stay_true(&def.name)?,
                _ => {}
            }
        }
        let mut pass = Pass::new(self);
        for def in methods {
            let Some(name) = &def.name else { continue };
            let of_ruled = name
                .split_once('.')
                .is_some_and(|(ty, _)| self.is_ruled_class(ty));
            if !of_ruled || def.is_static() || !pass.changes_self(name) {
                continue;
            }
            let Ty::Fn(params, ret, _) = &self.globals[name].scheme.ty else {
                continue;
            };
            // One that takes a resource for good leaves none to check.
            if def.params[0].own && self.affine(&params[0]) {
                continue;
            }
            let later = match &**ret {
                Ty::Iter(..) => Some("makes an Iter"),
                Ty::Named(ty, _) if &**ty == STREAM && crate::ast::yields(&def.body) => {
                    Some("writes a Stream")
                }
                _ => None,
            };
            if let Some(later) = later {
                return Err(wrong(
                    def.pos,
                    format!(
                        "{name} {later}, so it returns before its changes, and the invariant could not be checked after them: change the object in a method that gives a list"
                    ),
                ));
            }
            def.keeps.set(true);
        }
        Ok(())
    }
}

pub(crate) fn wrong(pos: Pos, message: String) -> Problem {
    Problem {
        pos,
        message,
        is_syntax: false,
    }
}

/// Whether `expr` is the object that the method it is in is called on.
pub fn is_self(expr: &Expr) -> bool {
    matches!(expr, Expr::Var(name) if &**name == "self")
}

/// Add the conditions and the `old(...)`s of the contracts in `block`, with
/// what to call each in an error.
fn looks_in<'a>(block: &'a Block, looks: &mut Vec<(String, &'a At<Expr>)>) {
    walk(block, true, &mut |node, _| match node {
        Node::Stmt(StmtKind::Contract(contract)) => {
            let Contract { title, condition, .. } = &**contract;
            let of = title.split(' ').next().unwrap_or_default();
            looks.push((format!("that of {of}"), condition));
        }
        // No name in the source is like it.
        Node::Stmt(StmtKind::Let(name, _, value, _)) if name.contains('(') => {
            looks.push((name.to_string(), value));
        }
        _ => {}
    });
}

/// `ty` with each type parameter replaced by its type in `with`.
pub fn replace_params(ty: &Ty, with: &[Ty]) -> Ty {
    match ty {
        Ty::Param(i) => with[*i as usize].clone(),
        Ty::List(item) => Ty::list(replace_params(item, with)),
        Ty::Iter(item, eff) => Ty::iter_eff(replace_params(item, with), eff.clone()),
        Ty::Tuple(parts) => Ty::Tuple(parts.iter().map(|p| replace_params(p, with)).collect()),
        Ty::Fn(params, ret, eff) => Ty::func_eff(
            params.iter().map(|p| replace_params(p, with)).collect(),
            replace_params(ret, with),
            eff.clone(),
        ),
        Ty::Named(name, args) => Ty::Named(
            name.clone(),
            args.iter().map(|a| replace_params(a, with)).collect(),
        ),
        ty => ty.clone(),
    }
}

/// The name methods of `ty` go under: `List` for `List<Int>`. Tuples,
/// functions, unknowns and type parameters have none.
pub fn type_key(ty: &Ty) -> Option<&str> {
    Some(match ty {
        Ty::Nil => "Nil",
        Ty::Bool => "Bool",
        Ty::Int => "Int",
        Ty::Sized(width) => width.name(),
        Ty::Bytes => "Bytes",
        Ty::U8x16 => "U8x16",
        Ty::Mask16 => "Mask16",
        Ty::Float => "Float",
        Ty::Char => "Char",
        Ty::Str => "Str",
        Ty::Range => "Range",
        Ty::List(_) => "List",
        Ty::Iter(..) => "Iter",
        Ty::Named(name, _) => name,
        Ty::Tuple(_) | Ty::Fn(..) | Ty::Var(_) | Ty::Param(_) | Ty::Writer => return None,
    })
}

/// Whether the type `te` names `Iter`.
fn names_iter(te: &TypeExpr) -> bool {
    match te {
        TypeExpr::Named(name, args) => &**name == "Iter" || args.iter().any(names_iter),
        TypeExpr::Fn(params, ret, _) => {
            params.iter().any(names_iter) || ret.as_deref().is_some_and(names_iter)
        }
        TypeExpr::Tuple(parts) => parts.iter().any(names_iter),
    }
}

/// Whether `def`'s signature names `Iter`.
pub fn mentions_iter(def: &FnDef) -> bool {
    let names = names_iter;
    def.receiver.as_ref().is_some_and(names)
        || def.params.iter().any(|p| p.ty.as_ref().is_some_and(names))
        || def.ret.as_ref().is_some_and(names)
}

/// Add the type parameters that `ty` holds to `out`.
fn params_in(ty: &Ty, out: &mut Vec<u32>) {
    match ty {
        Ty::Param(i) => out.push(*i),
        Ty::List(item) | Ty::Iter(item, _) => params_in(item, out),
        Ty::Tuple(parts) | Ty::Named(_, parts) => parts.iter().for_each(|p| params_in(p, out)),
        _ => {}
    }
}

/// Whether a function's parameter `own` has the name `wanted` that a
/// contract gives it.
pub(crate) fn same_param(wanted: &str, own: &str) -> bool {
    own == wanted || own.strip_prefix('_') == Some(wanted)
}
