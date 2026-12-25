//! What a checked program says besides its code, as `lang/parser/wire_checked.sq`
//! writes it: the types of its expressions, and what it defines.

use super::{Body, Facts, Global, Kind, Shown, TypeInfo};
use crate::ast::{Args, At, Block, Callee, Expr, Filled, Holds, Maker, Note, Owns, Share, StmtKind};
use crate::front::Reader;
use crate::lexer::Pos;
use crate::types::{Eff, Scheme, Ty, Width};
use std::rc::Rc;

// The parts of a note, each of which is there if its bit is.
const HAS_TYPE: u32 = 1;
const HAS_CALLEE_TYPE: u32 = 2;
const IS_ENDLESS: u32 = 4;
const ITEM_CHANGES: u32 = 8;
const IF_HELD: u32 = 16;
const SHARES: u32 = 32;
const ONLY_READ: u32 = 64;
const IS_LENT: u32 = 128;
const BORROWS: u32 = 256;

/// What an input defines.
pub struct Defined {
    /// The methods that an impl lost, its trait having dropped them.
    removed: Vec<Rc<str>>,
    /// Its globals, and for a method that a trait gives a type, the trait.
    globals: Vec<(Rc<str>, Global, Option<Rc<str>>)>,
    types: Vec<(Rc<str>, TypeInfo)>,
    /// Its impls: the trait, the type, and how to show it.
    impls: Vec<(ImplKey, Rc<str>)>,
}

/// An impl's trait and type.
type ImplKey = (Rc<str>, Rc<str>);

impl Facts {
    /// Add what an input defines.
    pub(super) fn add(&mut self, defined: Defined) {
        for name in &defined.removed {
            self.globals.remove(name);
            self.owners.remove(name);
        }
        for (name, global, owner) in defined.globals {
            match owner {
                Some(owner) => self.owners.insert(name.clone(), owner),
                None => self.owners.remove(&name),
            };
            self.globals.insert(name, global);
        }
        self.types.extend(defined.types);
        self.impls.extend(defined.impls);
    }

    /// Add the code of what an input defines.
    pub(super) fn add_code(&mut self, program: &Block) {
        for stmt in &program.stmts {
            match &stmt.kind {
                StmtKind::Type(def) => {
                    let info = self.types.get_mut(&def.name).expect("the input defines it");
                    info.source = def.source.clone();
                }
                StmtKind::Trait(def) => {
                    self.traits.insert(def.name.clone(), def.source.clone());
                }
                _ => {}
            }
        }
        for stmt in &program.stmts {
            if let StmtKind::Fn(def) = &stmt.kind
                && let Some((of, _)) = def.name.as_deref().and_then(|name| name.split_once('.'))
                && def.checks(of)
                && let Some(info) = self.types.get_mut(of)
                && info.source == def.source
            {
                info.rules = Some(def.clone());
            }
        }
        self.defs.add(program);
    }
}

/// The width of the integer that has this note.
pub fn width(note: Option<&Note>) -> Width {
    note.and_then(|note| note.ty.as_ref()?.width())
        .unwrap_or(Width::S64)
}

impl Reader<'_> {
    /// Whether this is a tree that is checked.
    pub fn is_checked(&self) -> bool {
        self.facts.is_some()
    }

    /// The note of an expression, if this is a tree that is checked.
    pub fn note(&mut self) -> Option<Box<Note>> {
        if !self.is_checked() {
            return None;
        }
        let has = self.number();
        let number = self.notes;
        self.notes += 1;
        Some(Box::new(Note {
            number,
            ty: (has & HAS_TYPE != 0).then(|| self.known_type()),
            callee: (has & HAS_CALLEE_TYPE != 0).then(|| self.known_type()),
            target: None,
            endless: has & IS_ENDLESS != 0,
            share: match has {
                _ if has & IF_HELD != 0 => Share::IfHeld,
                _ if has & SHARES != 0 => Share::Yes,
                _ => Share::No,
            },
            changes: has & ITEM_CHANGES != 0,
            only_read: has & ONLY_READ != 0,
            lent: has & IS_LENT != 0,
            borrows: has & BORROWS != 0,
        }))
    }

    /// Whether the items of the list with this note are resources.
    pub fn owns_items(&self, note: Option<&Note>) -> Owns {
        match (&self.facts, note.and_then(|note| note.ty.as_ref())) {
            (Some(facts), Some(Ty::List(item))) => facts.owns(item),
            _ => Owns::default(),
        }
    }

    /// The type of a function, and the built-in one that it stands for, if it does.
    pub fn noted_function(&mut self) -> (Option<Ty>, Option<Rc<str>>) {
        match self.is_checked() {
            true => (self.optional(Self::known_type), self.optional(Self::text)),
            false => (None, None),
        }
    }

    /// What a call runs, which has these `args`: what it leaves out goes in them.
    pub fn called(&mut self, args: &mut Args) -> Callee {
        if !self.is_checked() {
            return Callee::Builtin;
        }
        let callee = match self.number() {
            0 | 1 => Callee::Builtin,
            2 => Callee::Method(self.text()),
            3 => Callee::Static(self.text()),
            4 => Callee::Trait(self.text()),
            5 => Callee::Cases(self.text()),
            6 => Callee::CaseIndex,
            kind => panic!("the checker gave a callee of kind {kind}, which this compiler does not know"),
        };
        args.defaults = self.list(|p| (p.number() as usize, p.expr()));
        args.resources = self.type_args();
        callee
    }

    /// Whether each of some type arguments is a resource.
    fn type_args(&mut self) -> Vec<Owns> {
        self.list(|p| {
            let ty = p.known_type();
            p.facts.as_ref().map(|facts| facts.owns(&ty)).unwrap_or_default()
        })
    }

    /// What `maker { ... }` leaves out.
    pub fn filled(&mut self, maker: &Maker) -> Option<Box<Filled>> {
        let facts = self.facts.clone()?;
        let defaults = self.list(|p| (p.number() as usize, p.expr()));
        let types = self.list(Self::known_type);
        let info = match maker {
            Maker::Record(name) => facts.type_info(name),
            Maker::Case(_) => None,
        };
        let field = |(at, value): (usize, At<Expr>)| match info.map(|info| &info.body) {
            Some(Body::Record(fields)) => (fields[at].0.clone(), value),
            _ => panic!("only a record has defaults"),
        };
        Some(Box::new(Filled {
            defaults: defaults.into_iter().map(field).collect(),
            resources: match info {
                Some(info) if info.resource => types.iter().map(|ty| facts.owns(ty)).collect(),
                _ => Vec::new(),
            },
        }))
    }

    /// The `while let` that a loop over a Stream is short for, which has the loop's
    /// `body`.
    pub fn stream_loop(&mut self, body: &Rc<Block>) -> Option<Box<At<Expr>>> {
        if !self.is_checked() || !self.flag() {
            return None;
        }
        let (pos, note) = (self.pos(), self.note());
        let pattern = At::new(self.pos(), self.pattern());
        let node = Expr::WhileLet(Box::new(pattern), Box::new(self.expr()), body.clone());
        Some(Box::new(At { pos, node, note }))
    }

    fn known_type(&mut self) -> Ty {
        match self.number() {
            0 => Ty::Nil,
            1 => Ty::Bool,
            2 => Width::ALL[self.number() as usize].ty(),
            3 => Ty::Float,
            4 => Ty::Char,
            5 => Ty::Str,
            6 => Ty::Bytes,
            7 => Ty::Range,
            8 => Ty::Writer,
            9 => Ty::list(self.known_type()),
            10 => Ty::iter_eff(self.known_type(), self.effect()),
            11 => Ty::tuple(self.known_types()),
            12 => Ty::func_eff(self.known_types(), self.known_type(), self.effect()),
            13 => Ty::Named(self.text(), self.known_types().into()),
            14 => Ty::Var(self.number()),
            15 => Ty::Param(self.number()),
            16 => Ty::U8x16,
            17 => Ty::Mask16,
            18 => Ty::Lent(self.known_type().into()),
            20 => Ty::Secret(self.known_type().into()),
            19 => Ty::Started,
            kind => panic!("the checker gave a type of kind {kind}, which this compiler does not know"),
        }
    }

    fn known_types(&mut self) -> Vec<Ty> {
        self.list(Self::known_type)
    }

    fn effect(&mut self) -> Eff {
        match self.number() {
            0 => Eff::Suspends,
            1 => Eff::Params(self.list(Self::number).into()),
            2 => Eff::Node(self.number()),
            kind => panic!("the checker gave an effect of kind {kind}, which this compiler does not know"),
        }
    }

    /// What the input defines.
    pub(super) fn defined(&mut self) -> Defined {
        let removed = self.list(Self::text);
        let globals = self.list(|p| (p.text(), p.global(), p.optional(Self::text)));
        let types = self.list(|p| (p.text(), p.type_info()));
        Defined {
            removed,
            globals,
            types,
            impls: self.list(|p| ((p.text(), p.text()), p.text())),
        }
    }

    fn texts(&mut self) -> Rc<[Rc<str>]> {
        self.list(Self::text).into()
    }

    fn global(&mut self) -> Global {
        Global {
            scheme: Scheme {
                params: self.texts(),
                bounds: self.list(Self::texts).into(),
                ty: self.known_type(),
                effects: self.number(),
            },
            kind: match self.number() {
                0 => Kind::Let,
                1 => Kind::Var,
                _ => Kind::Fn,
            },
            static_fn: self.flag(),
            starts: self.flag(),
        }
    }

    fn type_info(&mut self) -> TypeInfo {
        TypeInfo {
            generics: self.texts(),
            body: match self.number() {
                0 => Body::Record(self.held_fields()),
                1 => Body::Enum(self.list(|p| (p.text(), p.held()))),
                _ => Body::Refined(self.known_type()),
            },
            class: self.flag(),
            resource: self.flag(),
            vars: self.texts(),
            // Its code comes after (`add_code`).
            rules: None,
            source: "".into(),
        }
    }

    fn held(&mut self) -> Holds<Ty> {
        match self.number() {
            0 => Holds::Nothing,
            1 => Holds::One(self.known_type()),
            _ => Holds::Fields(self.held_fields()),
        }
    }

    fn held_fields(&mut self) -> Vec<(Rc<str>, Ty)> {
        self.list(|p| (p.text(), p.known_type()))
    }

    /// What each statement gave.
    pub(super) fn shown(&mut self) -> Vec<Shown> {
        self.list(|p| match p.number() {
            0 => Shown::Nothing,
            1 => Shown::Value(p.text().to_string()),
            2 => Shown::Defined(p.list(|p| (p.text(), p.text().to_string()))),
            3 => Shown::Note(p.text()),
            _ => Shown::Test(p.text()),
        })
    }

    pub(super) fn places(&mut self) -> Vec<Pos> {
        self.list(Self::pos)
    }
}
