//! What a call can change, and which objects it can look at, for every
//! function of a program: what the prover knew of those is gone after it.
//!
//! `lang/parser/purity.sq` asks a finer question, of a few functions at a time.
//! Here one set for each function does, by the names of fields and the types
//! of lists: a call that sets a `Reader`'s `at` may have set any Reader's.

use super::linear::{HashMap, HashSet};
use crate::ast::{
    Args, At, BinOp, Block, Callee, Expr, FnDef, Maker, Node, Stmt, StmtKind, Target, walk, walk_expr,
    walk_stmt, yields,
};
use crate::builtins::{self, Builtin, Does};
use crate::check::{Body, Checker, EQ, Kind, collection, is_self};
use crate::rules::KEEPER;
use crate::types::{Eff, Ty};
use std::collections::{BTreeMap, BTreeSet};
use std::rc::Rc;

/// The lists, Bytes, Maps and Sets that some code changes where they are, by
/// their types: whoever was lent one sees it.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Lists {
    /// Those that may be longer or shorter after it.
    sized: HashSet<Ty>,
    /// Those with other items in them.
    written: HashSet<Ty>,
}

/// What of a value may be something else, as its list was changed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Touched {
    No,
    /// What is in it, but not how much.
    Items,
    All,
}

impl Lists {
    /// Those of the type `ty`, if it is one of these, change: also in length,
    /// if `sized`.
    pub fn note(&mut self, ty: Option<&Ty>, sized: bool) {
        // A secret of Bytes is the same Bytes.
        let ty = ty.unwrap_or(&Ty::Param(0)).open();
        if is_counted(ty) || matches!(ty, Ty::Param(_) | Ty::Var(_)) {
            match sized {
                true => self.sized.insert(ty.clone()),
                false => self.written.insert(ty.clone()),
            };
        }
    }

    fn add(&mut self, other: &Lists) {
        self.sized.extend(other.sized.iter().cloned());
        self.written.extend(other.written.iter().cloned());
    }

    pub fn none(&self) -> bool {
        self.sized.is_empty() && self.written.is_empty()
    }

    /// What of a `ty` that was lent these change. A list that is in a record
    /// or an enum's case does not change there.
    pub fn touch(&self, ty: &Ty) -> Touched {
        if self.none() {
            return Touched::No;
        }
        if self.sized.iter().any(|list| may_be(list, ty)) {
            return Touched::All;
        }
        let within = |ty: &Ty| self.touch(ty) != Touched::No;
        let inside = match ty.open() {
            // Which type it is, nothing here says.
            Ty::Nil => return Touched::All,
            Ty::List(item) => within(item),
            Ty::Named(_, args) if is_counted(ty) => args.iter().any(within),
            Ty::Tuple(parts) if parts.iter().any(within) => return Touched::All,
            _ => false,
        };
        match inside || self.written.iter().any(|list| may_be(list, ty)) {
            true => Touched::Items,
            false => Touched::No,
        }
    }
}

/// Whether a `ty` holds a list that can change where it is.
pub fn lends(ty: &Ty) -> bool {
    match ty {
        Ty::Nil | Ty::Param(_) | Ty::Var(_) => true,
        Ty::Tuple(parts) => parts.iter().any(lends),
        _ => is_counted(ty),
    }
}

/// Whether the types may be the same, for some type parameters.
fn may_be(a: &Ty, b: &Ty) -> bool {
    let all = |a: &[Ty], b: &[Ty]| a.len() == b.len() && a.iter().zip(b).all(|(a, b)| may_be(a, b));
    match (a.open(), b.open()) {
        (Ty::Param(_) | Ty::Var(_), _) | (_, Ty::Param(_) | Ty::Var(_)) => true,
        (Ty::List(a), Ty::List(b)) => may_be(a, b),
        (Ty::Tuple(a), Ty::Tuple(b)) => all(a, b),
        (Ty::Named(of, a), Ty::Named(as_, b)) => of == as_ && all(a, b),
        (Ty::Fn(..), Ty::Fn(..)) | (Ty::Iter(..), Ty::Iter(..)) => true,
        (a, b) => a == b,
    }
}

/// What some code can change, and what it can look at.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Changes {
    /// Anything: it waits, and other code runs meanwhile.
    pub all: bool,
    /// Fields, each by its class and name.
    pub fields: BTreeSet<(Rc<str>, Rc<str>)>,
    /// Global variables.
    pub globals: BTreeSet<Rc<str>>,
    /// The lists that others may have too.
    pub lists: Lists,
    /// Whether what it gives may come from outside the program, so that it
    /// is not the same each time.
    pub outside: bool,
    /// Whether it reads something that may change of what is global: a
    /// variable, or an object.
    pub reads: bool,
    /// Whether it reads something of any object that may change.
    pub looks: bool,
    /// Whether it has a contract to prove, or needs one to be true.
    pub proves: bool,
    /// The classes with `invariant`s whose objects it uses.
    pub uses: BTreeSet<Rc<str>>,
    /// Whether a resource may end in it, whose `drop` changes what it can. A
    /// value of a type parameter does not count: the code that knows it is
    /// one has it too.
    pub ends: bool,
}

impl Changes {
    pub fn add(&mut self, other: &Changes) {
        self.all |= other.all;
        self.outside |= other.outside;
        self.ends |= other.ends;
        self.reads |= other.reads;
        self.looks |= other.looks;
        self.proves |= other.proves;
        self.fields.extend(other.fields.iter().cloned());
        self.globals.extend(other.globals.iter().cloned());
        self.lists.add(&other.lists);
        self.uses.extend(other.uses.iter().cloned());
    }

    /// Whether it changes nothing.
    pub fn none(&self) -> bool {
        !self.all && self.fields.is_empty() && self.globals.is_empty() && self.lists.none()
    }
}

/// What some code does itself, and what it calls.
#[derive(Debug, Clone, Default)]
pub struct Doing {
    pub own: Changes,
    /// The functions it calls, by global name.
    pub calls: BTreeSet<Rc<str>>,
    /// Whether it calls a function that is a value, or runs the code of an
    /// Iter: which one, nothing here says.
    pub values: bool,
    /// Whether it calls what it was passed. What that changes is counted
    /// where it is passed ([`Program::passes`]).
    pub passed: bool,
    /// The variables it assigns, or whose list it changes: a function's own,
    /// or a global.
    pub assigned: BTreeSet<Rc<str>>,
    /// The lists it changes that it made itself ([`Program::is_fresh`]).
    pub lists: Lists,
    /// The `drop`s of the resources it has: whoever has one of them, some
    /// code that ran made it.
    drops: BTreeSet<Rc<str>>,
    /// The functions that check the rules of what it makes or changes.
    keepers: BTreeSet<Rc<str>>,
}

impl Doing {
    fn add(&mut self, other: &Doing) {
        self.own.add(&other.own);
        self.calls.extend(other.calls.iter().cloned());
        self.values |= other.values;
        self.passed |= other.passed;
        self.drops.extend(other.drops.iter().cloned());
        self.keepers.extend(other.keepers.iter().cloned());
    }
}

/// Note the parts of `expr`, which a function gives, that are made for that:
/// `R {}` in `Ok(R {})`.
fn note_given(expr: &Expr, given: &mut HashSet<*const Expr>) {
    match expr {
        Expr::Block(block) => {
            if let Some(StmtKind::Expr(last)) = block.stmts.last().map(|stmt| &stmt.kind) {
                note_given(&last.node, given);
            }
        }
        Expr::If(_, then, otherwise) => {
            if let Some(StmtKind::Expr(last)) = then.stmts.last().map(|stmt| &stmt.kind) {
                note_given(&last.node, given);
            }
            if let Some(otherwise) = otherwise {
                note_given(&otherwise.node, given);
            }
        }
        Expr::IfAll(all, otherwise) => {
            note_given(&all.node, given);
            note_given(&otherwise.node, given);
        }
        Expr::Call(callee, args, _) if matches!(callee.node, Expr::Case(_)) => {
            // Nothing after it can fail.
            if let [one] = &args.given[..] {
                note_given(&one.node, given);
                given.insert(&raw const callee.node);
            }
        }
        Expr::Record(..) | Expr::Case(_) => {}
        _ => return,
    }
    given.insert(&raw const *expr);
}

/// The methods of a Map and a Set that change it.
pub const COLLECTION_CHANGES: &[&str] = &[
    "Map.insert",
    "Map.remove",
    "Map.clear",
    "Set.insert",
    "Set.remove",
    "Set.clear",
];

/// The `drop`s that change nothing the program can see. A Stream's ends its
/// writer, where it waits, and a Task's its work: what those had drops, as
/// others do. The ends of a pipe change what is between them, which only the
/// prelude's code uses.
const UNSEEN: &[&str] = &["Stream.drop", "Task.drop", "Sender.drop", "PipeReader.drop"];

/// The name that stands for every function that is a value.
const VALUES: &str = "(values)";

pub struct Program<'a> {
    pub checker: &'a Checker,
    pub fns: &'a std::collections::HashMap<Rc<str>, Rc<FnDef>>,
    /// Those of the prelude, whose code comes first.
    prelude: &'a std::collections::HashSet<*const FnDef>,
    /// The names of parameters and variables anywhere in the prelude, and in
    /// the program: a call of one may be of the function in it.
    locals: [HashSet<Rc<str>>; 2],
    /// Those of them that are not only parameters.
    bound: [HashSet<Rc<str>>; 2],
    by_name: HashMap<Rc<str>, Changes>,
    /// The functions that can count on the `invariant`s of objects: no code
    /// that broke one calls them ([`Changes::uses`]).
    counting: HashSet<*const FnDef>,
    /// Where code changes a variable whose list the function itself made.
    fresh: HashSet<*const Expr>,
    /// What can change at any time: a resource's `drop` runs wherever it
    /// ends.
    pub any_time: Changes,
    pub nothing: Changes,
    /// Where each global gets its value: by the place of its statement.
    defined: HashMap<Rc<str>, usize>,
    /// The types whose rules read a global variable: they can stop being
    /// true with nothing to check them.
    pub unsteady: BTreeSet<Rc<str>>,
    /// The first statement at the top level that each function can run in,
    /// for those that run in any.
    runs: HashMap<Rc<str>, usize>,
    /// What code that is not known can change.
    anything: Changes,
    /// Which rules of each type with any are only about what never changes,
    /// and so are true of each there is.
    lasting: HashMap<Rc<str>, Vec<bool>>,
}

impl<'a> Program<'a> {
    pub fn new(
        checker: &'a Checker,
        fns: &'a std::collections::HashMap<Rc<str>, Rc<FnDef>>,
        prelude: &'a std::collections::HashSet<*const FnDef>,
        blocks: &[&'a Block],
    ) -> Program<'a> {
        let mut program = Program {
            checker,
            fns,
            prelude,
            locals: Default::default(),
            bound: Default::default(),
            by_name: HashMap::default(),
            counting: HashSet::default(),
            fresh: HashSet::default(),
            any_time: Changes::default(),
            nothing: Changes::default(),
            unsteady: BTreeSet::new(),
            lasting: HashMap::default(),
            defined: HashMap::default(),
            runs: HashMap::default(),
            anything: Changes {
                all: true,
                ..Changes::default()
            },
        };
        program.work_out(blocks);
        program
    }

    /// Whether the code of `def` can count on the `invariant`s of objects.
    pub fn counts_on(&self, def: &FnDef) -> bool {
        self.counting.contains(&(&raw const *def))
    }

    pub fn is_prelude(&self, def: &Rc<FnDef>) -> bool {
        self.prelude.contains(&Rc::as_ptr(def))
    }

    /// The function that `name` is, if it is one: `inside` the prelude, one
    /// of its own.
    pub fn function(&self, name: &str, inside: bool) -> Option<&'a Rc<FnDef>> {
        self.fns.get(name).filter(|def| !inside || self.is_prelude(def))
    }

    /// What a call of the function `name` can change.
    pub fn of(&self, name: &str) -> &Changes {
        self.by_name.get(name).unwrap_or(&self.anything)
    }

    /// What a call of a function that is a value can.
    pub fn of_values(&self) -> &Changes {
        self.of(VALUES)
    }

    /// What code that is not known can.
    pub fn anything(&self) -> &Changes {
        &self.anything
    }

    /// What `does` can, with all it calls.
    pub fn of_code(&self, does: &Doing) -> Changes {
        let mut all = does.own.clone();
        does.calls.iter().for_each(|name| all.add(self.of(name)));
        if does.values || does.passed {
            all.add(self.of_values());
        }
        all
    }

    /// What a call can change that passes `args`: what the functions and
    /// Iters among them do.
    pub fn of_passed(&self, args: &[&At<Expr>], inside: bool) -> Changes {
        let mut does = Doing::default();
        for arg in args {
            if matches!(arg.known_ty(), None | Some(Ty::Fn(..) | Ty::Iter(..))) {
                // What made it gave it what it was passed.
                self.scan_expr(arg, inside, &mut does);
                self.passes(arg, inside, &mut does);
            }
        }
        self.of_code(&does)
    }

    /// If `arg` is a function or an Iter, what it does counts here, where it is
    /// passed to a function or gone through.
    pub fn passes(&self, arg: &At<Expr>, inside: bool, does: &mut Doing) {
        self.passes_as(arg, arg.known_ty(), inside, does);
    }

    fn passes_as(&self, arg: &Expr, ty: Option<&Ty>, inside: bool, does: &mut Doing) {
        if !matches!(ty, None | Some(Ty::Fn(..) | Ty::Iter(..))) {
            return;
        }
        match arg {
            Expr::Await(inner) => self.passes(inner, inside, does),
            Expr::Fn(def) => {
                let body = self.scan(&def.body, inside);
                does.add(&body);
                does.assigned.extend(body.assigned);
                let ty = def.ty.as_ref().or(ty);
                if ty.is_none_or(gives_code) {
                    self.gives(def, inside, does);
                }
                does.own.all |= !matches!(ty, Some(Ty::Fn(_, _, Eff::Params(_))));
                does.own.ends |= ty.is_none_or(|ty| self.takes_resource(ty));
            }
            Expr::Var(name) if self.is_local(name, inside) => {
                match self.bound[usize::from(!inside)].contains(name) {
                    true => does.values = true,
                    false => does.passed = true,
                }
                if self.function(name, inside).is_some() {
                    does.calls.insert(name.clone());
                }
            }
            Expr::Var(name) if self.function(name, inside).is_some() => {
                does.calls.insert(name.clone());
            }
            // The call counts by itself, with what is passed to it. But it
            // may give code that a value passed to it holds.
            Expr::Call(_, args, _) => {
                does.values |= args.all().iter().any(|arg| self.holds_code(arg));
            }
            Expr::Method(base, _, args, _) => {
                does.values |= self.holds_code(base) || args.all().iter().any(|arg| self.holds_code(arg));
            }
            _ => does.values = true,
        }
    }

    /// What the function or Iter that `def` gives does counts too: it runs
    /// where that is passed on, or gone through.
    fn gives(&self, def: &FnDef, inside: bool, does: &mut Doing) {
        walk(&def.body, false, &mut |node, at| {
            if let Node::Expr(e) = node
                && matches!(at.ty, Some(Ty::Fn(..) | Ty::Iter(..)))
            {
                self.passes_as(e, at.ty, inside, does);
            }
        });
    }

    /// Whether `e` is a value with functions or Iters in it.
    fn holds_code(&self, e: &At<Expr>) -> bool {
        fn within(ty: &Ty) -> bool {
            match ty {
                Ty::Fn(..) | Ty::Iter(..) => true,
                Ty::List(item) => within(item),
                Ty::Tuple(tys) | Ty::Named(_, tys) => tys.iter().any(within),
                _ => false,
            }
        }
        e.known_ty()
            .is_some_and(|ty| !matches!(ty, Ty::Fn(..) | Ty::Iter(..)) && within(ty))
    }

    /// Whether `name` may be a variable, `inside` the prelude or not.
    fn is_local(&self, name: &str, inside: bool) -> bool {
        self.locals[usize::from(!inside)].contains(name)
    }

    /// Whether the variable `name` in code, an expression, is only ever for
    /// lists that the function it is in made: nothing else had them before,
    /// such as who lent the function a parameter. One that is moved out of
    /// some place, or that a call gives, may be someone's.
    pub fn is_fresh(&self, name: &Expr) -> bool {
        self.fresh.contains(&(&raw const *name))
    }

    /// Whether `value`, in the prelude if `inside`, is a list that nothing else
    /// has, or only what would copy it to change it.
    fn makes_list(&self, value: &Expr, inside: bool) -> bool {
        let builtin = |name: &str| matches!(name, "list" | "bytes" | "sort" | "split" | "slice");
        // A program can have its own in place of the prelude's.
        let makes = |name: &str| {
            matches!(
                name,
                "List.repeat"
                    | "List.reverse"
                    | "List.sort_by"
                    | "Iter.to_list"
                    | "Map.new"
                    | "Map.copy"
                    | "Set.new"
            ) && self.fns.get(name).is_some_and(|def| self.is_prelude(def))
        };
        match value {
            Expr::List(..) => true,
            Expr::Call(_, _, Some(name)) => makes(name),
            Expr::Call(callee, _, None) => match &callee.node {
                Expr::Var(name) => {
                    let own = self.is_local(name, inside) || self.function(name, inside).is_some();
                    makes(name) || builtin(name) && !own
                }
                _ => false,
            },
            Expr::Method(_, name, _, Callee::Builtin) => builtin(name),
            Expr::Method(_, _, _, Callee::Method(name) | Callee::Static(name)) => makes(name),
            _ => false,
        }
    }

    /// Find those in `def`, and in the functions made there.
    fn note_fresh(&mut self, def: &FnDef, inside: bool) {
        let mut made: HashMap<&str, bool> = HashMap::default();
        let mut others: Vec<&str> = def.params.iter().map(|param| &*param.name).collect();
        let mut inner = Vec::new();
        walk(&def.body, false, &mut |node, _| match node {
            Node::Stmt(StmtKind::Let(name, _, value, _)) => {
                *made.entry(name).or_insert(true) &= self.makes_list(&value.node, inside);
            }
            Node::Stmt(StmtKind::Assign(Target::Var(name), None, value)) => {
                *made.entry(name).or_insert(false) &= self.makes_list(&value.node, inside);
            }
            // `replace(name, value)`.
            Node::Expr(Expr::Call(callee, args, None)) => {
                if let (Expr::Var(name), [place, value]) = (&callee.node, &args.given[..])
                    && builtins::is_place_form(name, 2)
                    && let Expr::Var(name) = &place.node
                {
                    *made.entry(name).or_insert(false) &= self.makes_list(&value.node, inside);
                }
            }
            Node::Stmt(StmtKind::Unpack(pattern, _)) => others.extend(pattern.names().iter().map(|n| &***n)),
            Node::Stmt(StmtKind::LetElse(pattern, ..)) => {
                others.extend(pattern.node.names().iter().map(|n| &***n));
            }
            Node::Expr(Expr::WhileLet(pattern, ..)) => {
                others.extend(pattern.node.names().iter().map(|n| &***n));
            }
            Node::Expr(Expr::For(name, ..)) => others.push(name),
            Node::Expr(Expr::Match(_, arms, _)) => {
                for arm in arms {
                    others.extend(arm.pattern.names().iter().map(|n| &***n));
                }
            }
            Node::Expr(Expr::Fn(def)) | Node::Stmt(StmtKind::Fn(def)) => inner.push(def.clone()),
            _ => {}
        });
        for name in others {
            made.insert(name, false);
        }
        // A function made here may be what changes it.
        for def in &inner {
            walk(&def.body, true, &mut |node, _| match node {
                Node::Expr(Expr::Var(name)) | Node::Stmt(StmtKind::Assign(Target::Var(name), ..)) => {
                    if let Some(fresh) = made.get_mut(&**name) {
                        *fresh = false;
                    }
                }
                _ => {}
            });
        }
        walk(&def.body, false, &mut |node, _| {
            if let Node::Expr(e @ Expr::Var(name)) = node
                && made.get(&**name) == Some(&true)
            {
                self.fresh.insert(&raw const *e);
            }
        });
        inner.iter().for_each(|def| self.note_fresh(def, inside));
    }

    /// Note the names of the parameters and variables in `stmts`.
    fn note_locals(&mut self, stmts: &[Stmt], inside: bool) {
        let locals = &mut self.bound[usize::from(!inside)];
        let params = &mut self.locals[usize::from(!inside)];
        let mut visit = |node: Node<'_>, _| match node {
            Node::Stmt(StmtKind::Fn(def)) | Node::Expr(Expr::Fn(def)) => {
                params.extend(def.params.iter().map(|param| param.name.clone()));
                locals.extend(def.name.clone());
            }
            Node::Stmt(StmtKind::Assign(Target::Var(name), ..)) => {
                locals.insert(name.clone());
            }
            Node::Stmt(StmtKind::Let(name, ..)) | Node::Expr(Expr::For(name, ..)) => {
                locals.insert(name.clone());
            }
            Node::Stmt(StmtKind::Unpack(pattern, _)) => locals.extend(pattern.names().into_iter().cloned()),
            Node::Stmt(StmtKind::LetElse(pattern, ..)) => locals.extend(pattern.names().into_iter().cloned()),
            Node::Expr(Expr::WhileLet(pattern, ..)) => locals.extend(pattern.names().into_iter().cloned()),
            Node::Expr(Expr::Match(_, arms, _)) => {
                for arm in arms {
                    locals.extend(arm.pattern.names().into_iter().cloned());
                }
            }
            _ => {}
        };
        stmts.iter().for_each(|stmt| walk_stmt(stmt, true, &mut visit));
        params.extend(locals.iter().cloned());
    }

    fn work_out(&mut self, blocks: &[&'a Block]) {
        for def in self.fns.values() {
            let inside = self.is_prelude(def);
            self.note_locals(&def.body.stmts, inside);
            let params = def.params.iter().map(|param| param.name.clone());
            self.locals[usize::from(!inside)].extend(params);
        }
        for block in blocks.iter().skip(1) {
            // A top-level function's name is no variable.
            let code = block
                .stmts
                .iter()
                .filter(|stmt| !matches!(stmt.kind, StmtKind::Fn(_)));
            code.for_each(|stmt| self.note_locals(std::slice::from_ref(stmt), false));
        }
        for def in self.fns.values() {
            self.note_fresh(def, self.is_prelude(def));
        }
        let mut each: BTreeMap<Rc<str>, Doing> = BTreeMap::new();
        let mut values = Doing::default();
        // What the functions made in each, or named, do.
        let mut made: BTreeMap<Rc<str>, Doing> = BTreeMap::new();
        for (name, def) in self.fns {
            let inside = self.is_prelude(def);
            let mut does = self.scan(&def.body, inside);
            if let Some(global) = self.checker.globals().get(name) {
                does.own.ends |= self.takes_resource(&global.scheme.ty);
                if gives_code(&global.scheme.ty) {
                    self.gives(def, inside, &mut does);
                }
            }
            let of = made.entry(name.clone()).or_default();
            self.values_in(&def.body.stmts, inside, of);
            values.add(of);
            if matches!(
                &self.checker.globals().get(name).map(|g| &g.scheme.ty),
                Some(Ty::Fn(_, _, Eff::Suspends))
            ) {
                does.own.all = true;
            }
            does.own.proves = self.worth(&def.body);
            if def.keeps.get()
                && let Some((class, _)) = name.rsplit_once('.')
            {
                self.keeps(class, &mut does);
            }
            // One with nothing to prove assumes nothing of them.
            if !does.own.proves && !def.keeps.get() {
                does.own.uses.clear();
            } else {
                self.counting.insert(Rc::as_ptr(def));
            }
            // Its code runs as its items are asked for.
            let ty = self.checker.globals().get(name).map(|global| &global.scheme.ty);
            let makes_iter = matches!(ty, Some(Ty::Fn(_, ret, _)) if matches!(**ret, Ty::Iter(..)));
            if yields(&def.body) || makes_iter {
                values.calls.insert(name.clone());
            }
            each.insert(name.clone(), does);
        }
        for (i, block) in blocks.iter().enumerate() {
            // The functions there are above.
            for stmt in block
                .stmts
                .iter()
                .filter(|stmt| !matches!(stmt.kind, StmtKind::Fn(_)))
            {
                self.values_in(std::slice::from_ref(stmt), i == 0, &mut values);
            }
        }
        each.insert(VALUES.into(), values);
        let mut now: HashMap<Rc<str>, Changes> = each
            .iter()
            .map(|(name, does)| (name.clone(), does.own.clone()))
            .collect();
        // Whether what each can change was found to be more, last time.
        let mut grew: HashSet<&str> = each.keys().map(|name| &**name).collect();
        while !grew.is_empty() {
            let mut next: HashSet<&str> = HashSet::default();
            for (name, does) in &each {
                let mut all: Option<Changes> = None;
                let values = does.values.then_some(VALUES);
                for callee in does.calls.iter().map(|callee| &**callee).chain(values) {
                    let more = match now.get(callee) {
                        Some(_) if !grew.contains(callee) => continue,
                        Some(more) => more,
                        None => &self.anything,
                    };
                    all.get_or_insert_with(|| now[name].clone()).add(more);
                }
                if let Some(all) = all
                    && all != now[name]
                {
                    now.insert(name.clone(), all);
                    next.insert(name);
                }
            }
            grew = next;
        }
        for (name, changes) in &now {
            if name.ends_with(".drop") && !UNSEEN.contains(&&**name) {
                self.any_time.add(changes);
            }
        }
        for changes in now.values_mut() {
            if changes.ends {
                changes.add(&self.any_time);
            }
        }
        self.by_name = now;
        self.unsteady = (self.checker.types().iter())
            .filter(|(_, info)| {
                info.rules.as_ref().is_some_and(|rules| {
                    let does = self.of_code(&self.scan(&rules.body, false));
                    // What proves something of its parameter takes the rules
                    // to be true, that are not known to be yet.
                    does.reads
                        || does.proves
                            && crate::rules::rules(rules).any(|rule| looks_at(&rule.condition, None))
                })
            })
            .map(|(name, _)| name.clone())
            .collect();
        for (name, info) in self.checker.types() {
            let Some(rules) = &info.rules else { continue };
            // What looks at all of the object as one of them is checked cannot
            // count on the others.
            let looks = crate::rules::rules(rules).any(|rule| looks_at(&rule.condition, None));
            let steady = !looks && !self.unsteady.contains(name);
            let parts = crate::rules::parts(rules).into_iter();
            let lasting = parts.map(|(_, part)| steady && self.is_steady(part, false));
            let lasting = lasting.collect();
            self.lasting.insert(name.clone(), lasting);
        }
        self.order(blocks, &each, &made);
    }

    /// Whether the rule at the place `i` of the type `name` is only about what
    /// never changes.
    pub fn lasts(&self, name: &str, i: usize) -> bool {
        self.lasting.get(name).is_some_and(|rules| rules[i])
    }

    /// The rules of the type `name`: of those that say something of its field
    /// `field`, if that is given.
    pub fn rules_of(&self, name: &str, field: Option<&str>) -> Vec<(Rc<str>, usize)> {
        let Some((name, info)) = self.checker.types().get_key_value(name) else {
            return Vec::new();
        };
        let rules = info.rules.iter().flat_map(|rules| crate::rules::parts(rules));
        let about = rules
            .enumerate()
            .filter(|(_, (_, part))| field.is_none() || looks_at(part, field));
        about.map(|(i, _)| (name.clone(), i)).collect()
    }

    /// Those that can stop being true with nothing to check them.
    pub fn unsteady_rules(&self) -> impl Iterator<Item = (Rc<str>, usize)> {
        self.unsteady.iter().flat_map(|name| self.rules_of(name, None))
    }

    /// Find where each global gets its value, and which functions can run
    /// before that.
    fn order(
        &mut self,
        blocks: &[&'a Block],
        each: &BTreeMap<Rc<str>, Doing>,
        made: &BTreeMap<Rc<str>, Doing>,
    ) {
        for (i, stmt) in blocks.iter().flat_map(|block| &block.stmts).enumerate() {
            // It ran as the program was built.
            if stmt.comptime {
                continue;
            }
            let mut does = Doing::default();
            match &stmt.kind {
                StmtKind::Type(_)
                | StmtKind::Trait(_)
                | StmtKind::Impl(_)
                | StmtKind::Fn(_)
                | StmtKind::Test(..) => {
                    continue;
                }
                StmtKind::Let(name, _, value, _) => {
                    self.scan_expr(value, false, &mut does);
                    self.defined.insert(name.clone(), i);
                }
                kind => {
                    if let StmtKind::Unpack(pattern, _) = kind {
                        let names = pattern.names().into_iter().cloned();
                        self.defined.extend(names.map(|name| (name, i)));
                    }
                    walk_stmt(stmt, false, &mut |node, at| {
                        self.scan_node(&node, at.ty, false, &mut does)
                    });
                }
            }
            // A function that is a value runs only if something that ran
            // made it one.
            self.values_in(std::slice::from_ref(stmt), false, &mut does);
            if does.calls.is_empty() && does.drops.is_empty() && does.keepers.is_empty() && !does.own.all {
                continue;
            }
            let mut waits = does.own.all;
            let mut next: Vec<Rc<str>> = (does.calls.into_iter())
                .chain(does.drops)
                .chain(does.keepers)
                .collect();
            while let Some(name) = next.pop() {
                if self.runs.contains_key(&name) {
                    continue;
                }
                self.runs.insert(name.clone(), i);
                for does in [each.get(&name), made.get(&name)].into_iter().flatten() {
                    waits |= does.own.all;
                    let runs = does.calls.iter().chain(&does.drops).chain(&does.keepers);
                    next.extend(runs.cloned());
                }
            }
            // Anything can run while it waits.
            if waits {
                for name in each.keys() {
                    self.runs.entry(name.clone()).or_insert(i);
                }
            }
        }
    }

    /// Whether the global `name` is sure to have its value while the
    /// statement at the place `during`, or a later one, runs: a `const` is.
    pub fn has_value(&self, name: &str, during: usize) -> bool {
        self.checker.built.contains_key(name) || self.defined.get(name).is_some_and(|at| *at < during)
    }

    /// The first statement at the top level that the function `name` can run
    /// in: past them all, if it runs in none.
    pub fn first_run(&self, name: &str) -> usize {
        self.runs.get(name).copied().unwrap_or(usize::MAX)
    }

    /// Add what the functions made in `stmts` do, and those it uses as
    /// values: any call of a value may be of one of them. `inside` says
    /// whether this is the prelude's code.
    fn values_in<'s>(&self, stmts: &'s [Stmt], inside: bool, values: &mut Doing) {
        let mut inner: Vec<&'s FnDef> = Vec::new();
        let mut callees: HashSet<*const Expr> = HashSet::default();
        let mut named: Vec<(*const Expr, Rc<str>)> = Vec::new();
        let mut visit = |node: Node<'s>, _| match node {
            Node::Expr(Expr::Fn(def)) => inner.push(def),
            // The program's own functions are statements too.
            Node::Stmt(StmtKind::Fn(def)) if def.name.as_ref().is_none_or(|n| !self.is_global(n, def)) => {
                inner.push(def);
            }
            Node::Expr(Expr::Call(callee, ..)) => {
                callees.insert(&callee.node);
            }
            Node::Expr(e @ Expr::Var(name)) if self.function(name, inside).is_some() => {
                named.push((e, name.clone()));
            }
            _ => {}
        };
        stmts.iter().for_each(|stmt| walk_stmt(stmt, true, &mut visit));
        for def in inner {
            let does = self.scan(&def.body, inside);
            if let Some(ty) = &def.ty {
                values.own.all |= matches!(ty, Ty::Fn(_, _, Eff::Suspends));
                values.own.ends |= self.takes_resource(ty);
            }
            values.own.add(&does.own);
            values.calls.extend(does.calls);
            values.drops.extend(does.drops);
            values.keepers.extend(does.keepers);
        }
        values.calls.extend(
            named
                .into_iter()
                .filter(|(at, _)| !callees.contains(at))
                .map(|(_, name)| name),
        );
    }

    /// Whether a `ty` is dropped when its owner is done with it. A type
    /// parameter may be.
    pub fn is_ended(&self, ty: &Ty) -> bool {
        ty.is_generic() || self.checker.affine(ty)
    }

    /// Whether functions of the type `ty` take something that is.
    fn takes_resource(&self, ty: &Ty) -> bool {
        matches!(ty, Ty::Fn(params, ..) if params.iter().any(|ty| self.checker.affine(ty)))
    }

    /// Whether a resource may end in the code of `def` or what that makes,
    /// not counting what it calls: `ty` is its type. If `any`, a value of a
    /// type parameter may be one.
    pub fn ends_in(&self, def: &FnDef, ty: Option<&Ty>, any: bool) -> bool {
        let ended = |ty: &Ty| self.checker.affine(ty) || any && ty.is_generic();
        let mut ends = matches!(ty, Some(Ty::Fn(params, ..)) if params.iter().any(ended));
        // What it makes only to give it to its caller does not end here.
        let mut given: HashSet<*const Expr> = HashSet::default();
        if let Some(StmtKind::Expr(last)) = def.body.stmts.last().map(|stmt| &stmt.kind) {
            note_given(&last.node, &mut given);
        }
        walk(&def.body, true, &mut |node, at| match node {
            Node::Stmt(StmtKind::Return(Some(value))) => note_given(&value.node, &mut given),
            Node::Expr(e) => ends |= !given.contains(&(&raw const *e)) && at.ty.is_some_and(ended),
            _ => {}
        });
        ends
    }

    fn is_global(&self, name: &str, def: &FnDef) -> bool {
        self.fns
            .get(name)
            .is_some_and(|known| std::ptr::eq(&raw const **known, def))
    }

    /// What `block` does, but for the functions made in it. `inside` says
    /// whether it is the prelude's.
    pub fn scan(&self, block: &Block, inside: bool) -> Doing {
        let mut does = Doing::default();
        walk(block, false, &mut |node, at| {
            self.scan_node(&node, at.ty, inside, &mut does)
        });
        does
    }

    /// The variables that `stmts` assign or change, and the functions made
    /// in them.
    pub fn assigned(&self, stmts: &[Stmt], inside: bool) -> BTreeSet<Rc<str>> {
        let mut does = Doing::default();
        for stmt in stmts {
            walk_stmt(stmt, true, &mut |node, at| {
                self.scan_node(&node, at.ty, inside, &mut does)
            });
        }
        does.assigned
    }

    /// What asking `iter` for its next item does, in a loop.
    pub fn goes_through(&self, iter: &At<Expr>, inside: bool, does: &mut Doing) {
        match iter.known_ty() {
            // It runs the code that makes the items.
            Some(Ty::Iter(..)) => self.passes(iter, inside, does),
            Some(ty) if is_list(ty) || matches!(ty, Ty::Str | Ty::Range) => {}
            // A Stream, where this waits, so any other code can run.
            _ => does.own.all = true,
        }
    }

    /// Call `see` with each place that `node` changes a part of, as its
    /// code says it.
    pub fn changed_places(&self, node: &Node<'_>, see: &mut impl FnMut(&At<Expr>)) {
        let mut lent = |name: &str, args: &Args| {
            let Some(def) = self.fns.get(name) else { return };
            let own = def.params.len().saturating_sub(args.all().len());
            let params = def.params[own..].iter().zip(args.all());
            params
                .filter(|(param, _)| param.changes)
                .for_each(|(_, arg)| see(arg));
        };
        match node {
            Node::Expr(Expr::Call(_, args, Some(name))) => lent(name, args),
            Node::Expr(Expr::Call(callee, args, None)) => {
                let Expr::Var(name) = &callee.node else { return };
                lent(name, args);
                let changes = || builtins::find(name).is_some_and(|b| b.effect == Does::Changes);
                if builtins::is_place_form(name, args.given.len()) || changes() {
                    args.given.first().into_iter().for_each(see);
                }
            }
            Node::Expr(Expr::Method(base, name, args, callee)) => match callee {
                Callee::Builtin => {
                    if builtins::find(name).is_some_and(|b| b.effect == Does::Changes) {
                        see(base);
                    }
                }
                Callee::Method(f) | Callee::Static(f) => {
                    lent(f, args);
                    if COLLECTION_CHANGES.contains(&&**f) {
                        see(base);
                    }
                }
                Callee::Trait(_) | Callee::Cases(_) | Callee::CaseIndex => {}
            },
            Node::Stmt(StmtKind::Assign(Target::Index(list, _), ..)) => see(list),
            _ => {}
        }
    }

    pub fn scan_expr(&self, expr: &At<Expr>, inside: bool, does: &mut Doing) {
        walk_expr(expr, false, &mut |node, at| {
            self.scan_node(&node, at.ty, inside, does)
        });
    }

    fn scan_node(&self, node: &Node<'_>, ty: Option<&Ty>, inside: bool, does: &mut Doing) {
        match node {
            Node::Stmt(StmtKind::Assign(target, op, _)) => match target {
                Target::Var(name) => self.sets_var(name, does),
                Target::Field(base, field) => {
                    self.sets_field(base, field, does);
                    if let Some(Ty::Named(name, _)) = base.known_ty() {
                        self.keeps(name, does);
                    }
                }
                Target::Index(list, _) => {
                    self.sets(list, !list.known_ty().is_some_and(is_list), does);
                    if list
                        .known_ty()
                        .is_none_or(|ty| collection(ty).is_some_and(|_| !is_list(ty)))
                    {
                        does.calls.insert("Map.insert".into());
                        if op.is_some() {
                            does.calls.insert("Map.at".into());
                        }
                    }
                }
            },
            Node::Expr(e) => {
                let reads = matches!(e, Expr::Var(name) if self.may_change(name));
                does.own.reads |= reads;
                does.own.looks |=
                    reads || matches!(e, Expr::Field(base, field) if self.is_changed(base, field));
                if let Expr::Record(Maker::Record(name), ..) = e {
                    self.keeps(name, does);
                }
                does.own.ends |= ty.is_some_and(|ty| self.checker.affine(ty));
                if let Some(Ty::Named(name, _)) = ty {
                    if self
                        .checker
                        .types()
                        .get(name)
                        .is_some_and(|info| info.class && info.rules.is_some())
                    {
                        does.own.uses.insert(name.clone());
                    }
                    let drop = format!("{name}.drop");
                    if self.fns.contains_key(&*drop) {
                        does.drops.insert(drop.into());
                    }
                }
                self.scan_call(e, inside, does);
            }
            Node::Stmt(_) => {}
        }
    }

    fn is_var(&self, name: &str) -> bool {
        self.checker
            .globals()
            .get(name)
            .is_some_and(|global| global.kind == Kind::Var)
    }

    /// Whether `name` is a global that may not stay as it is: a variable, or
    /// one with an object in it that can change.
    fn may_change(&self, name: &str) -> bool {
        !self.fns.contains_key(name)
            && (self.checker.globals().get(name)).is_some_and(|global| {
                let mut seen = HashSet::default();
                let mut any = |ty: &Ty| match ty {
                    Ty::Fn(..) => true,
                    Ty::Named(name, _) => {
                        (self.checker.types().get(name)).is_none_or(|info| !info.vars.is_empty())
                    }
                    _ => false,
                };
                global.kind == Kind::Var || self.has(&global.scheme.ty, &mut any, &mut seen)
            })
    }

    /// Whether a `ty` may have a function or an Iter in it, which can read what
    /// changes.
    pub fn has_code(&self, ty: &Ty) -> bool {
        let mut any = |ty: &Ty| matches!(ty, Ty::Fn(..) | Ty::Iter(..));
        self.has(ty, &mut any, &mut HashSet::default())
    }

    /// Whether the field `field` of `base` is one of an object, and can
    /// change.
    fn is_changed(&self, base: &At<Expr>, field: &Rc<str>) -> bool {
        match base.known_ty() {
            Some(Ty::Named(name, _)) => {
                (self.checker.types().get(name)).is_none_or(|info| info.class && info.vars.contains(field))
            }
            Some(Ty::Tuple(_)) => false,
            _ => true,
        }
    }

    /// Whether a `ty` is or holds what `any` looks for, or what is not known.
    fn has<'t>(&'t self, ty: &'t Ty, any: &mut impl FnMut(&Ty) -> bool, seen: &mut HashSet<&'t str>) -> bool {
        if any(ty) || matches!(ty, Ty::Param(_) | Ty::Var(_)) {
            return true;
        }
        match ty {
            Ty::List(item) | Ty::Iter(item, _) => self.has(item, any, seen),
            Ty::Tuple(tys) => tys.iter().any(|ty| self.has(ty, any, seen)),
            Ty::Named(name, tys) => {
                if tys.iter().any(|ty| self.has(ty, any, seen)) {
                    return true;
                }
                let Some(info) = self.checker.types().get(name) else {
                    return true;
                };
                if !seen.insert(name) {
                    return false;
                }
                // What it says of its own parameters is in `tys`.
                let mut held = |ty: &'t Ty| !matches!(ty, Ty::Param(_)) && self.has(ty, any, seen);
                match &info.body {
                    Body::Record(fields) => fields.iter().any(|(_, ty)| held(ty)),
                    Body::Enum(cases) => cases.iter().any(|(_, holds)| holds.types().any(&mut held)),
                    Body::Refined(ty) => held(ty),
                }
            }
            _ => false,
        }
    }

    /// What `a == b` runs, for two of the type `ty`: the `eq` of a class.
    pub fn equals(&self, ty: Option<&Ty>) -> Vec<Rc<str>> {
        let mut any = |ty: &Ty| matches!(ty, Ty::Named(name, _) if self.is_class(name));
        let mut eqs = self.checker.trait_methods_named(EQ);
        if eqs.is_empty() || ty.is_some_and(|ty| !self.has(ty, &mut any, &mut HashSet::default())) {
            eqs.clear();
        }
        eqs
    }

    /// Whether `condition` is the same whenever it is worked out, for the
    /// same parameters.
    pub fn is_steady(&self, condition: &At<Expr>, inside: bool) -> bool {
        let mut does = Doing::default();
        self.scan_expr(condition, inside, &mut does);
        !self.of_code(&does).looks
    }

    /// The rules of the type `name`, if it has any, are checked.
    fn keeps(&self, name: &str, does: &mut Doing) {
        if self.has_rules(name) {
            does.keepers.insert(format!("{name}.{KEEPER}").into());
        }
    }

    fn sets_var(&self, name: &Rc<str>, does: &mut Doing) {
        does.assigned.insert(name.clone());
        if self.is_var(name) {
            does.own.globals.insert(name.clone());
        }
    }

    /// The list at `place` changes there, also in length if `sized`. One that
    /// a call gives is in no place.
    fn sets(&self, place: &At<Expr>, sized: bool, does: &mut Doing) {
        let ty = place.known_ty();
        match self.is_fresh(&place.node) {
            true => does.lists.note(ty, sized),
            false => does.own.lists.note(ty, sized),
        }
        let mut place = place;
        loop {
            place = match &place.node {
                Expr::Var(name) => {
                    self.sets_var(name, does);
                    return;
                }
                Expr::Field(base, field) => match base.known_ty() {
                    Some(Ty::Named(name, _)) if !self.is_class(name) => base,
                    Some(Ty::Tuple(_)) => base,
                    _ => {
                        self.sets_field(base, field, does);
                        return;
                    }
                },
                Expr::Index(base, _) => base,
                _ => return,
            }
        }
    }

    pub fn is_class(&self, name: &str) -> bool {
        self.checker.types().get(name).is_some_and(|info| info.class)
    }

    fn sets_field(&self, base: &At<Expr>, field: &Rc<str>, does: &mut Doing) {
        match base.known_ty() {
            Some(Ty::Named(class, _)) => {
                does.own.fields.insert((class.clone(), field.clone()));
            }
            _ => does.own.all = true,
        }
    }

    fn scan_call(&self, e: &Expr, inside: bool, does: &mut Doing) {
        match e {
            Expr::Binary(BinOp::Eq | BinOp::Ne, a, _) => does.calls.extend(self.equals(a.known_ty())),
            Expr::For(_, iter, ..) => self.goes_through(iter, inside, does),
            // Whether it waits is in the type of the function it is in. If
            // that depends on what it calls, that is a value.
            Expr::Await(_) => does.passed = true,
            Expr::Call(callee, ..) if matches!(&callee.node, Expr::Var(name) if &**name == crate::module::HOST) =>
            {
                does.own.outside = true;
            }
            Expr::Call(callee, args, made) => {
                args.all().iter().for_each(|arg| self.passes(arg, inside, does));
                if let Some(name) = made {
                    does.calls.insert(name.clone());
                    self.sets_lent(name, args, does);
                    return;
                }
                match &callee.node {
                    Expr::Case(_) => {}
                    Expr::Var(name) if self.is_local(name, inside) => {
                        match self.bound[usize::from(!inside)].contains(name) {
                            true => does.values = true,
                            false => does.passed = true,
                        }
                        // Or it is not, where that has no such variable.
                        if self.function(name, inside).is_some() {
                            does.calls.insert(name.clone());
                        } else if builtins::is_place_form(name, args.given.len()) {
                            self.sets(&args.given[0], true, does);
                        } else if let Some(builtin) = builtins::find(name) {
                            self.scan_builtin(builtin, args.given.first(), does);
                        }
                    }
                    Expr::Var(name) if self.function(name, inside).is_some() => {
                        does.calls.insert(name.clone());
                    }
                    Expr::Var(name) if builtins::is_place_form(name, args.given.len()) => {
                        self.sets(&args.given[0], true, does);
                    }
                    Expr::Var(name) => match builtins::find(name) {
                        Some(builtin) => self.scan_builtin(builtin, args.given.first(), does),
                        None => does.values = true,
                    },
                    _ => does.values = true,
                }
            }
            Expr::Method(base, name, args, callee) => {
                self.passes(base, inside, does);
                args.all().iter().for_each(|arg| self.passes(arg, inside, does));
                match callee {
                    Callee::Builtin => match builtins::find(name) {
                        Some(builtin) => self.scan_builtin(builtin, Some(base), does),
                        None => does.values = true,
                    },
                    Callee::Method(f) | Callee::Static(f) => {
                        does.calls.insert(f.clone());
                        if COLLECTION_CHANGES.contains(&&**f) {
                            self.sets(base, true, does);
                        }
                        self.sets_lent(f, args, does);
                    }
                    Callee::Trait(f) => {
                        let method = f.rsplit_once('.').map_or(&**f, |(_, m)| m);
                        does.calls.extend(self.checker.trait_methods_named(method));
                    }
                    Callee::Cases(_) | Callee::CaseIndex => {}
                }
            }
            _ => {}
        }
    }

    fn scan_builtin(&self, builtin: &Builtin, first: Option<&At<Expr>>, does: &mut Doing) {
        match builtin.effect {
            Does::Nothing | Does::Prints => {}
            Does::Runs => does.values = true,
            Does::Waits => does.own.all = true,
            Does::Changes => {
                if let Some(list) = first {
                    let sized = !matches!(builtin.name, "set_be" | "set_le" | "set_bytes");
                    self.sets(list, sized, does);
                }
            }
        }
    }

    /// The function `name` changes the Bytes it is lent as `args`, if any: a
    /// layout's `write_to` does.
    fn sets_lent(&self, name: &str, args: &Args, does: &mut Doing) {
        let Some(def) = self.fns.get(name) else { return };
        let own = def.params.len().saturating_sub(args.all().len());
        for (param, arg) in def.params[own..].iter().zip(args.all()) {
            if param.changes {
                self.sets(arg, false, does);
            }
        }
    }

    /// Whether code has anything to prove: a contract, a call of a function
    /// that has one, or something made that has rules.
    pub fn worth(&self, block: &Block) -> bool {
        let mut worth = false;
        let mut asks = |name: &str| {
            worth |= self
                .fns
                .get(name)
                .is_some_and(|def| !super::before_code(def).is_empty());
        };
        let mut more = false;
        walk(block, true, &mut |node, _| match node {
            Node::Stmt(StmtKind::Contract(_)) => more = true,
            Node::Stmt(StmtKind::Assign(Target::Field(base, _), ..)) => {
                more |= matches!(base.known_ty().cloned().unwrap_or(Ty::Nil), Ty::Named(name, _) if self.has_rules(&name));
            }
            Node::Expr(Expr::Record(Maker::Record(name), ..)) => more |= self.has_rules(name),
            Node::Expr(Expr::Call(callee, _, made)) => match (made, &callee.node) {
                (Some(name), _) | (None, Expr::Var(name)) => asks(name),
                _ => {}
            },
            Node::Expr(Expr::Method(base, _, _, callee)) => {
                // It may change an object it is in a method of.
                more |= matches!(base.known_ty().cloned().unwrap_or(Ty::Nil), Ty::Named(name, _)
                    if self.has_rules(&name) && self.checker.types()[&name].class);
                if let Callee::Method(name) | Callee::Static(name) = callee {
                    asks(name);
                }
            }
            _ => {}
        });
        worth || more
    }

    /// Whether an `invariant` of the type `name` may say something of its
    /// field `field`.
    pub fn is_ruled(&self, name: &str, field: &str) -> bool {
        let Some(rules) = self
            .checker
            .types()
            .get(name)
            .and_then(|info| info.rules.as_ref())
        else {
            return false;
        };
        crate::rules::rules(rules).any(|rule| looks_at(&rule.condition, Some(field)))
    }

    fn has_rules(&self, name: &str) -> bool {
        self.checker
            .types()
            .get(name)
            .is_some_and(|info| info.rules.is_some())
    }
}

/// Whether `rule` may say something of the field `field`, or of `self` as a
/// whole.
fn looks_at(condition: &At<Expr>, field: Option<&str>) -> bool {
    // Each `self` that is not in a `self.field` may be all of it.
    let (mut whole, mut ruled) = (0, false);
    walk_expr(condition, true, &mut |node, _| match node {
        Node::Expr(Expr::Field(base, name)) if is_self(base) => {
            whole -= 1;
            ruled |= Some(&**name) == field;
        }
        Node::Expr(expr) if is_self(expr) => whole += 1,
        _ => {}
    });
    ruled || whole > 0
}

/// Whether it is a list, or Bytes.
pub fn is_list(ty: &Ty) -> bool {
    matches!(ty.open(), Ty::List(_) | Ty::Bytes)
}

/// Whether it is one of the values that have a length: a list, Bytes, a Map
/// or a Set.
pub fn is_counted(ty: &Ty) -> bool {
    collection(ty.open()).is_some()
}

/// Whether a function of type `ty` gives a function or an Iter.
fn gives_code(ty: &Ty) -> bool {
    matches!(ty, Ty::Fn(_, ret, _) if matches!(**ret, Ty::Fn(..) | Ty::Iter(..)))
}
