//! Strings made of parts: `"{name}: {n}"`, a part of another string, a
//! number as text.
//!
//! What a string is made of is evaluated first, in order, into locals: its
//! [`Part`]s, which nothing can change any more. Then either the string is
//! made of them, copying each once, or `b.push_str(...)` adds each to the
//! Bytes as it is, and no string is made at all. As `StrBuilder.push` is
//! small, it is compiled in place and gets the parts ([`small`]),
//! so building text costs what is added to it, however it is written:
//! `out.push("{n}, ")` need not be `out.push(str(n))` and `out.push(", ")`.
//!
//! What a program can see is the same as if the string was made first: it
//! fails with the same message if that would be too long ($fail_added in
//! `rt.wat`), and before anything else runs that could be seen
//! ([`check_length`](FnGen::check_length)).

use super::*;
use crate::interp::MAX_LEN;

/// The longest text put in the code itself, 8 bytes at a time, where it is
/// added to others. A longer one is a string, made once.
const SHORT: usize = 16;

/// A part of a string. Its values are in locals that nothing sets again, or
/// numbers in the code.
#[derive(Clone)]
pub(in crate::compile) enum Part {
    Text(String),
    /// A string, number, character or Bool.
    Value(Binding, Ty),
    /// The bytes of a string from `start` to `end`, which are checked.
    Slice {
        of: Binding,
        start: Binding,
        end: Binding,
    },
}

impl Part {
    /// Whether it is a whole string.
    fn is_string(&self) -> bool {
        matches!(self, Part::Text(_) | Part::Value(_, Ty::Str))
    }
}

impl FnGen {
    /// Whether the string `e` is made of parts, rather than there already.
    fn has_parts(&self, c: &Compiler, e: &At<Expr>) -> bool {
        match &e.node {
            Expr::Str(_) | Expr::Interp(_) => true,
            Expr::Var(name) => matches!(self.lookup(name), Some(Binding::Text(_))),
            Expr::Call(callee, args, _) => matches!(&callee.node, Expr::Var(name)
                if &**name == "str"
                    && args.given.len() == 1
                    && self.lookup(name).is_none()
                    && !c.globals.contains_key(name)
                    && !c.fns.contains_key(name)),
            Expr::Method(_, name, _, Callee::Builtin) => &**name == "byte_slice",
            _ => false,
        }
    }

    /// The parts of the string `e`, evaluated, if it is made of some. Adds
    /// the locals that hold them to `locals`.
    pub(super) fn text_parts(
        &mut self,
        c: &mut Compiler,
        e: &At<Expr>,
        locals: &mut Vec<u32>,
    ) -> Result<Option<Vec<Part>>, String> {
        if !self.has_parts(c, e) {
            return Ok(None);
        }
        let mut parts = Vec::new();
        self.add_parts(c, e, &mut parts, locals)?;
        Ok(Some(parts))
    }

    /// Evaluate what `e`, which [`has_parts`](Self::has_parts), is made of,
    /// and add it to `parts`.
    fn add_parts(
        &mut self,
        c: &mut Compiler,
        e: &At<Expr>,
        parts: &mut Vec<Part>,
        locals: &mut Vec<u32>,
    ) -> Gen {
        note(|| coverage::expr(e).into());
        match &e.node {
            Expr::Str(s) => add_text(parts, s),
            Expr::Interp(pieces) => self.add_pieces(c, pieces, parts, locals)?,
            Expr::Var(name) => {
                let Some(Binding::Text(of)) = self.lookup(name) else {
                    unreachable!("a name for parts")
                };
                for part in of.iter() {
                    add_part(parts, part.clone());
                }
            }
            Expr::Call(_, args, _) => {
                self.note_builtin(c, "str", &[&args.given[0]]);
                self.add_shown(c, &args.given[0], parts, locals)?;
            }
            Expr::Method(of, name, args, callee) => {
                coverage::args(args);
                note(|| coverage::callee(callee).into());
                let (start, end) = (&args.given[0], &args.given[1]);
                self.note_builtin(c, name, &[of, start, end]);
                let of = self.operand(c, of, locals)?;
                let start = self.operand(c, start, locals)?;
                let end = self.operand(c, end, locals)?;
                for value in [&of, &start, &end] {
                    self.get(value);
                }
                self.emit(I::Call(rt::func::check_byte_slice));
                parts.push(Part::Slice { of, start, end });
            }
            _ => unreachable!("not made of parts"),
        }
        Ok(())
    }

    fn add_pieces(
        &mut self,
        c: &mut Compiler,
        pieces: &[Piece],
        parts: &mut Vec<Part>,
        locals: &mut Vec<u32>,
    ) -> Gen {
        // This string's own: if it is itself a piece of a longer one, that
        // one's length counts only once this is whole.
        let mut own = Vec::new();
        for piece in pieces {
            note(|| coverage::piece(piece).into());
            match piece {
                Piece::Text(s) => add_text(&mut own, s),
                Piece::Code(e) => {
                    if !self.is_quiet(c, e) {
                        self.check_length(c, &own)?;
                    }
                    self.add_shown(c, e, &mut own, locals)?;
                }
            }
        }
        for part in own {
            add_part(parts, part);
        }
        Ok(())
    }

    /// Whether nobody can tell when `e` is evaluated and shown.
    pub(super) fn is_quiet(&self, c: &Compiler, e: &At<Expr>) -> bool {
        let ty = self.shown_ty(e);
        let simple = ty.width().is_some() || matches!(ty, Ty::Str | Ty::Bool | Ty::Char | Ty::Float);
        simple && self.only_reads(c, e)
    }

    /// Fail if a string of `parts` would be too long: before something else
    /// runs that a program can see, as making the string first would. Most
    /// strings need no check, or only the sum of a few lengths.
    pub(super) fn check_length(&mut self, c: &mut Compiler, parts: &[Part]) -> Gen {
        // What the parts that are no strings add at most.
        let mut others = 0_u64;
        let mut exact = true;
        let mut strings = 0;
        for part in parts {
            match part {
                Part::Text(s) => others += s.len() as u64,
                Part::Value(_, Ty::Str) | Part::Slice { .. } => strings += 1,
                Part::Value(..) => {
                    others += 32;
                    exact = false;
                }
            }
        }
        // One string is never too long by itself.
        let most = MAX_LEN as u64;
        if others + strings * most <= most {
            return Ok(());
        }
        self.lengths(others, parts);
        self.emit(I::I64Const(MAX_LEN as i64));
        self.emit(I::I64GtU);
        self.open(I::If(BlockType::Empty));
        if exact {
            self.emit(I::I32Const(2));
            self.emit(I::Call(rt::func::fail_too_long));
        } else {
            // Making it tells.
            self.make_text(c, parts)?;
            self.emit(I::Drop);
        }
        self.close();
        Ok(())
    }

    /// The lengths of the strings in `parts`, and `others`, together: in 64
    /// bits, as those of 16 strings can be too much for 32.
    fn lengths(&mut self, others: u64, parts: &[Part]) {
        self.emit(I::I64Const(others as i64));
        for part in parts {
            match part {
                Part::Value(value, Ty::Str) => {
                    self.get(value);
                    self.emit(I::ArrayLen);
                }
                Part::Slice { start, end, .. } => {
                    self.get(end);
                    self.wrap();
                    self.get(start);
                    self.wrap();
                    self.emit(I::I32Sub);
                }
                _ => continue,
            }
            self.emit(I::I64ExtendI32U);
            self.emit(I::I64Add);
        }
    }

    /// Fail if the strings in `parts` are too long together, whatever the
    /// others add, before all are copied: Bytes that hold more than two of
    /// the longest strings take more memory than there may be. What makes
    /// the text finds out about the rest at its end.
    fn refuse_long(&mut self, parts: &[Part]) {
        let strings = parts
            .iter()
            .filter(|p| matches!(p, Part::Value(_, Ty::Str) | Part::Slice { .. }));
        if strings.count() <= 2 {
            return;
        }
        self.lengths(0, parts);
        self.emit(I::I64Const(MAX_LEN as i64));
        self.emit(I::I64GtU);
        self.open(I::If(BlockType::Empty));
        self.emit(I::I32Const(2));
        self.emit(I::Call(rt::func::fail_too_long));
        self.close();
    }

    /// Evaluate `e` and add its text, as `str(e)` gives it, to `parts`.
    fn add_shown(
        &mut self,
        c: &mut Compiler,
        e: &At<Expr>,
        parts: &mut Vec<Part>,
        locals: &mut Vec<u32>,
    ) -> Gen {
        let ty = self.shown_ty(e);
        if ty == Ty::Str && self.has_parts(c, e) {
            return self.add_parts(c, e, parts, locals);
        }
        if ty.width().is_some() || matches!(ty, Ty::Str | Ty::Bool | Ty::Char | Ty::Float) {
            let value = self.operand(c, e, locals)?;
            parts.push(Part::Value(value, ty));
            return Ok(());
        }
        // What it shows can change, so its text is made now, once.
        let text = reference(rt::ty::bytes);
        let sites = self.can_suspend() && self.has_sites(c, e);
        self.resumable(c, sites, Some(text), |f, c| {
            f.expr(c, e)?;
            // A resource made just to show ends once shown.
            if !stays(e) && c.checker.affine(&ty) {
                let v = f.local(c.val(&ty));
                f.emit(I::LocalTee(v));
                f.display(c, &ty)?;
                f.emit(I::LocalGet(v));
                let held = f.held(c, e);
                let drop = helpers::drop(c, &held)?;
                f.emit(I::Call(drop));
                return Ok(());
            }
            f.display(c, &ty)
        })?;
        let value = self.hold(text, locals);
        parts.push(Part::Value(value, Ty::Str));
        Ok(())
    }

    /// Evaluate `e` and keep its value.
    fn operand(&mut self, c: &mut Compiler, e: &At<Expr>, locals: &mut Vec<u32>) -> Result<Binding, String> {
        self.expr(c, e)?;
        let val = c.val(&self.ty(e));
        Ok(self.hold(val, locals))
    }

    /// Take the value on the stack off it, into a local for `locals` unless
    /// it is a number.
    fn hold(&mut self, val: ValType, locals: &mut Vec<u32>) -> Binding {
        if let Some(number) = self.take_number() {
            return Binding::Constant(number);
        }
        let local = self.free_local(val);
        self.emit(I::LocalSet(local));
        locals.push(local);
        Binding::Local(local)
    }

    /// The string `"{a}, {b}"` of these `pieces`.
    pub(super) fn interpolated(&mut self, c: &mut Compiler, pieces: &[Piece]) -> Gen {
        let (mut parts, mut locals) = (Vec::new(), Vec::new());
        self.add_pieces(c, pieces, &mut parts, &mut locals)?;
        self.make_text(c, &parts)?;
        self.free_locals(locals);
        Ok(())
    }

    /// Make a string of `parts`.
    pub(super) fn make_text(&mut self, c: &mut Compiler, parts: &[Part]) -> Gen {
        match parts {
            [] => self.text(c, ""),
            [part] => self.part(c, part)?,
            [a, b] if a.is_string() && b.is_string() => {
                self.part(c, a)?;
                self.part(c, b)?;
                self.emit(I::Call(rt::func::concat));
            }
            _ => {
                self.refuse_long(parts);
                self.emit(I::Call(rt::func::text_start));
                let text = self.free_local(reference(rt::ty::buf));
                self.emit(I::LocalSet(text));
                self.add_all(c, text, parts);
                self.emit(I::Call(rt::func::text_made));
                self.free_locals(vec![text]);
            }
        }
        Ok(())
    }

    /// The string that is just `part`.
    fn part(&mut self, c: &mut Compiler, part: &Part) -> Gen {
        match part {
            Part::Text(s) => self.text(c, s),
            Part::Value(value, ty) => {
                self.get(value);
                self.display(c, ty)?;
            }
            Part::Slice { of, start, end } => {
                self.get(of);
                self.get(start);
                self.wrap();
                self.get(end);
                self.wrap();
                self.emit(I::Call(rt::func::substr));
            }
        }
        Ok(())
    }

    /// `bytes.push_str(text)`, adding each part of `text` if it is made of
    /// some. If it is not, this makes no code and gives false.
    pub(super) fn push_text(
        &mut self,
        c: &mut Compiler,
        bytes: &At<Expr>,
        text: &At<Expr>,
    ) -> Result<bool, String> {
        if changes_late(bytes, &[bytes, text]) {
            return Ok(false);
        }
        if !self.has_parts(c, text) {
            return Ok(false);
        }
        let mut locals = Vec::new();
        let Binding::Local(b) = self.operand(c, bytes, &mut locals)? else {
            unreachable!("Bytes are not a number")
        };
        let mut parts = Vec::new();
        self.add_parts(c, text, &mut parts, &mut locals)?;
        self.refuse_long(&parts);
        let len = |f: &mut FnGen| {
            f.emit(I::LocalGet(b));
            f.emit(I::StructGet {
                struct_type_index: rt::ty::buf,
                field_index: 0,
            });
        };
        let was = self.free_local(ValType::I32);
        locals.push(was);
        len(self);
        self.emit(I::LocalSet(was));
        self.add_all(c, b, &parts);
        len(self);
        self.emit(I::I32Const(MAX_LEN as i32));
        self.emit(I::I32GtU);
        self.open(I::If(BlockType::Empty));
        self.emit(I::LocalGet(b));
        self.emit(I::LocalGet(was));
        self.emit(I::Call(rt::func::fail_added));
        self.close();
        self.free_locals(locals);
        Ok(true)
    }

    /// Add each of `parts` to the Bytes in the local `b`.
    fn add_all(&mut self, c: &mut Compiler, b: u32, parts: &[Part]) {
        for part in parts {
            match part {
                Part::Text(s) if s.len() <= SHORT => {
                    for piece in s.as_bytes().chunks(8) {
                        self.emit(I::LocalGet(b));
                        self.emit(I::I64Const(packed(piece)));
                        self.emit(I::I32Const(piece.len() as i32));
                        self.emit(I::Call(rt::func::add_short));
                    }
                }
                Part::Text(s) => {
                    self.emit(I::LocalGet(b));
                    self.text(c, s);
                    self.emit(I::Call(rt::func::add_str));
                }
                Part::Value(value, Ty::Bool) => {
                    self.emit(I::LocalGet(b));
                    for (yes, no) in [
                        (I::I64Const(packed(b"true")), I::I64Const(packed(b"false"))),
                        (I::I32Const(4), I::I32Const(5)),
                    ] {
                        self.emit(yes);
                        self.emit(no);
                        self.get(value);
                        self.emit(I::Select);
                    }
                    self.emit(I::Call(rt::func::add_short));
                }
                Part::Value(value, ty) => {
                    self.emit(I::LocalGet(b));
                    self.get(value);
                    self.emit(I::Call(match ty {
                        Ty::Str => rt::func::add_str,
                        Ty::Float => rt::func::add_float,
                        Ty::Char => rt::func::add_char,
                        ty if ty.width() == Some(Width::U64) => rt::func::add_u64,
                        _ => rt::func::add_int,
                    }));
                }
                Part::Slice { of, start, end } => {
                    self.emit(I::LocalGet(b));
                    self.get(of);
                    self.get(start);
                    self.wrap();
                    self.get(end);
                    self.wrap();
                    self.get(start);
                    self.wrap();
                    self.emit(I::I32Sub);
                    self.emit(I::Call(rt::func::add_part));
                }
            }
        }
    }
}

/// Add the text `s` to `parts`: to the last one, if that is text too.
fn add_text(parts: &mut Vec<Part>, s: &str) {
    match parts.last_mut() {
        _ if s.is_empty() => {}
        Some(Part::Text(before)) => before.push_str(s),
        _ => parts.push(Part::Text(s.to_string())),
    }
}

/// Add `part` to `parts`.
fn add_part(parts: &mut Vec<Part>, part: Part) {
    match part {
        Part::Text(s) => add_text(parts, &s),
        part => parts.push(part),
    }
}

/// These (at most 8) bytes as a number, the first the lowest.
fn packed(bytes: &[u8]) -> i64 {
    let mut all = [0; 8];
    all[..bytes.len()].copy_from_slice(bytes);
    i64::from_le_bytes(all)
}
