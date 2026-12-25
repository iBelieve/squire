//! What comptime made of a program, as code: `squire expand` prints it.
//!
//! Each `const` with the value it was built to, and each copy of a function
//! with comptime parameters (`show for Point`, `rotate for 7`), whose code
//! has a `comptime for`'s body once for each round. A copy is printed as the
//! checker made it: a comptime parameter's uses hold its value, and its own
//! name has a `_` before it.

use crate::ast::{
    Arm, At, Block, Expr, FieldsPattern, FnDef, Maker, Node, Pattern, Piece, Stmt, StmtKind, Target,
    TypeExpr, UnOp,
};
use crate::check::Checker;
use crate::package::own_name;
use crate::value::Value;
use std::fmt::Write;

/// One thing comptime made: where its source is, and its code.
#[derive(Debug, PartialEq)]
pub struct Expanded {
    /// The line of what it is made from.
    pub line: u32,
    /// The const's or the copy's name.
    pub name: String,
    pub code: String,
}

/// What comptime made of `blocks`, the program's own code, which `checker`
/// checked and built: in the order of the code.
pub fn expand(checker: &Checker, blocks: &[Block]) -> Vec<Expanded> {
    expand_all(checker, &blocks.iter().collect::<Vec<_>>())
}

/// [`expand`] of blocks held apart.
pub fn expand_all(checker: &Checker, blocks: &[&Block]) -> Vec<Expanded> {
    let mut all = Vec::new();
    for stmt in blocks.iter().flat_map(|b| &b.stmts) {
        match &stmt.kind {
            StmtKind::Let(name, ty, _, _) if stmt.comptime => {
                let ty = ty.as_ref().map_or(String::new(), |t| format!(": {}", ty_code(t)));
                let code = match checker.built.get(name) {
                    None => format!("// {} is not built", own(name)),
                    Some(built) => {
                        let mut value = String::new();
                        let shown = value_code(built, &mut value);
                        match value.len() > LONGEST {
                            _ if shown => format!("const {}{ty} = {value}", own(name)),
                            true => format!("// {}{ty} is too long to show", own(name)),
                            false => format!("// {}{ty} holds what code cannot write", own(name)),
                        }
                    }
                };
                all.push(Expanded {
                    line: stmt.pos.line,
                    name: own(name),
                    code,
                });
            }
            StmtKind::Fn(def) if def.is_comptime_copy() => all.push(Expanded {
                line: def.pos.line,
                name: own(def.name.as_deref().unwrap_or("fn")),
                code: function(def, 0),
            }),
            _ => {}
        }
    }
    all
}

/// A name without its module: `geometry/Point` is `Point`. A copy's,
/// `geometry/show for Point`, loses only its function's module: the values
/// after ` for ` can hold a `/`.
fn own(name: &str) -> String {
    match name.split_once(" for ") {
        Some((of, made_for)) => format!("{} for {made_for}", own_name(of)),
        None => own_name(name).to_string(),
    }
}

/// How long a const's value can be, as code, to be shown.
const LONGEST: usize = 64 * 1024;

/// A value as code that makes it, written into `out`: false if it is too
/// long to show, or holds what code cannot write (a function, an object).
fn value_code(value: &Value, out: &mut String) -> bool {
    let shown = match value {
        Value::Nil => {
            out.push_str("nil");
            true
        }
        Value::Bool(_) | Value::Int(_) | Value::Float(_) | Value::Char(_) | Value::Range(..) => {
            out.push_str(&value.repr());
            true
        }
        Value::Sized(width, bits) => {
            let _ = write!(out, "{}({})", width.name().to_lowercase(), width.value(*bits));
            true
        }
        Value::Str(text) => {
            let _ = write!(out, "\"{}\"", in_quotes(text));
            true
        }
        Value::Bytes(bytes) => {
            out.push_str("bytes([");
            for (i, byte) in bytes.borrow().iter().enumerate() {
                let _ = write!(out, "{}u8({byte})", if i > 0 { ", " } else { "" });
                if out.len() > LONGEST {
                    return false;
                }
            }
            out.push_str("])");
            true
        }
        Value::List(items) => {
            out.push('[');
            let shown = values_code(items.borrow().iter(), out);
            out.push(']');
            shown
        }
        Value::Tuple(tuple) => {
            out.push('(');
            let shown = values_code(tuple.parts.iter(), out);
            out.push(')');
            shown
        }
        Value::Record(record) => {
            out.push_str(&own(&record.name));
            fields_code(&record.fields, out)
        }
        Value::Case(name, held) => {
            let (of, case) = name.rsplit_once('.').unwrap_or(("", name));
            match own_name(of) {
                "" | "Option" | "Result" => out.push_str(case),
                of => {
                    let _ = write!(out, "{of}.{case}");
                }
            }
            match held {
                None => true,
                Some(held) if let Some(record) = held.fields() => fields_code(&record.fields, out),
                Some(held) => {
                    out.push('(');
                    let shown = value_code(held.value(), out);
                    out.push(')');
                    shown
                }
            }
        }
        _ => false,
    };
    shown && out.len() <= LONGEST
}

/// Values as code, with commas between.
fn values_code<'a>(values: impl Iterator<Item = &'a Value>, out: &mut String) -> bool {
    for (i, value) in values.enumerate() {
        if i > 0 {
            out.push_str(", ");
        }
        if !value_code(value, out) || out.len() > LONGEST {
            return false;
        }
    }
    true
}

/// A record's fields as code: ` { x: 1, y: 2 }`.
fn fields_code(fields: &[(std::rc::Rc<str>, Value)], out: &mut String) -> bool {
    out.push_str(" {");
    for (i, (name, value)) in fields.iter().enumerate() {
        out.push_str(if i > 0 { ", " } else { " " });
        let _ = write!(out, "{name}: ");
        if !value_code(value, out) {
            return false;
        }
    }
    out.push_str(if fields.is_empty() { "}" } else { " }" });
    true
}

fn pad(depth: usize) -> String {
    "    ".repeat(depth)
}

/// A function, as code: its signature and its body.
pub fn function(def: &FnDef, depth: usize) -> String {
    let mut out = String::from("fn");
    if let Some(name) = &def.name {
        let _ = write!(out, " {}", own(name));
    }
    if !def.generics.is_empty() {
        let generics: Vec<String> = def
            .generics
            .iter()
            .zip(def.bounds.iter().chain(std::iter::repeat(&Vec::new())))
            .map(|(g, bounds)| match bounds.is_empty() {
                true => g.to_string(),
                false => format!("{g}: {}", bounds.join(" + ")),
            })
            .collect();
        let _ = write!(out, "<{}>", generics.join(", "));
    }
    let params: Vec<String> = def
        .params
        .iter()
        .map(|p| {
            let mut one = String::new();
            if p.own {
                one.push_str("own ");
            }
            one.push_str(&p.name);
            if let Some(ty) = &p.ty {
                let _ = write!(one, ": {}", ty_code(ty));
            }
            if let Some(default) = &p.default {
                let _ = write!(one, " = {}", expr(&default.node, depth));
            }
            one
        })
        .collect();
    let _ = write!(out, "({})", params.join(", "));
    if let Some(ret) = &def.ret {
        let _ = write!(out, " -> {}", ty_code(ret));
    }
    let _ = write!(out, " {}", block(&def.body, depth));
    out
}

/// A type as code writes it.
fn ty_code(ty: &TypeExpr) -> String {
    let all = |types: &[TypeExpr]| types.iter().map(ty_code).collect::<Vec<_>>().join(", ");
    match ty {
        TypeExpr::Named(name, args) if args.is_empty() => own(name).to_string(),
        TypeExpr::Named(name, args) => format!("{}<{}>", own(name), all(args)),
        TypeExpr::Fn(params, ret, sync) => {
            let sync = if sync.0 { "sync " } else { "" };
            let ret = ret
                .as_ref()
                .map_or(String::new(), |r| format!(" -> {}", ty_code(r)));
            format!("{sync}fn({}){ret}", all(params))
        }
        TypeExpr::Tuple(parts) => format!("({})", all(parts)),
        TypeExpr::Lent(ty) => format!("lent {}", ty_code(ty)),
    }
}

/// A block, in braces, its statements a line each, `depth` in.
fn block(b: &Block, depth: usize) -> String {
    if b.stmts.is_empty() {
        return "{}".into();
    }
    let mut out = String::from("{\n");
    for s in &b.stmts {
        let _ = writeln!(out, "{}{}", pad(depth + 1), stmt(s, depth + 1));
    }
    out.push_str(&pad(depth));
    out.push('}');
    out
}

fn stmt(s: &Stmt, depth: usize) -> String {
    let e = |x: &Expr| expr(x, depth);
    match &s.kind {
        StmtKind::Let(name, ty, value, mutable) => {
            let word = if s.comptime {
                "const"
            } else if mutable.0 {
                "var"
            } else {
                "let"
            };
            let ty = ty.as_ref().map_or(String::new(), |t| format!(": {}", ty_code(t)));
            format!("{word} {name}{ty} = {}", e(&value.node))
        }
        StmtKind::Unpack(p, value) => format!("let {} = {}", pattern(p), e(&value.node)),
        StmtKind::LetElse(p, value, otherwise) => {
            format!(
                "let {} = {} else {}",
                pattern(&p.node),
                e(&value.node),
                block(otherwise, depth)
            )
        }
        StmtKind::Fn(def) => function(def, depth),
        StmtKind::Assign(target, op, value) => {
            let target = match target {
                Target::Var(name) => name.to_string(),
                Target::Index(list, index) => format!("{}[{}]", base(&list.node, depth), e(&index.node)),
                Target::Field(of, field) => format!("{}.{field}", base(&of.node, depth)),
            };
            let op = op.map_or(String::new(), |op| op.to_string());
            format!("{target} {op}= {}", e(&value.node))
        }
        StmtKind::Return(None) => "return".into(),
        StmtKind::Return(Some(value)) => format!("return {}", e(&value.node)),
        StmtKind::Yield(value) => format!("yield {}", e(&value.node)),
        StmtKind::Break => "break".into(),
        StmtKind::Continue => "continue".into(),
        StmtKind::ToElse => unreachable!("Expr::IfAll shows its conditions as one"),
        StmtKind::Expr(value) if s.comptime => format!("comptime {}", e(&value.node)),
        StmtKind::Expr(value) => e(&value.node),
        StmtKind::Contract(c) => {
            let word = if c.ensures { "ensures" } else { "requires" };
            format!("{word} {}", e(&c.condition.node))
        }
        StmtKind::Test(name, body) => format!("test {name:?} {}", e(&body.node)),
        StmtKind::Type(def) => format!("// type {}", own(&def.name)),
        StmtKind::Trait(def) => format!("// trait {}", own(&def.name)),
        StmtKind::Impl(def) => format!("// impl {} for {}", def.trait_name, own(&def.target)),
    }
}

/// An operand of a binary operator: in parentheses if it is an operator's
/// itself, so that it reads as it is grouped.
fn operand(e: &Expr, depth: usize) -> String {
    let code = expr(e, depth);
    match e {
        Expr::Binary(..) | Expr::And(..) | Expr::Or(..) | Expr::Range(..) => format!("({code})"),
        _ => code,
    }
}

/// What a call, a method, a field, an index, `await` or `-` and `!` is
/// applied to: in parentheses if it is an operator's, or a number with a
/// `-`, which the parser keeps as one.
fn base(e: &Expr, depth: usize) -> String {
    match e {
        Expr::Unary(..) | Expr::Await(..) | Expr::Start(..) => format!("({})", expr(e, depth)),
        Expr::Int(n, _) if *n < 0 => format!("({})", expr(e, depth)),
        Expr::Float(x) if x.is_sign_negative() || !x.is_finite() => format!("({})", expr(e, depth)),
        _ => operand(e, depth),
    }
}

/// The value an `if`, `while`, `for` or `match` looks at: in parentheses
/// if it has a record in it, which the parser would take for the block.
fn head(e: &At<Expr>, depth: usize) -> String {
    let mut record = false;
    crate::ast::walk_expr(e, false, &mut |node, _| {
        if let Node::Expr(at) = node
            && let Expr::Record(..) = at
        {
            record = true;
        }
    });
    match record {
        true => format!("({})", expr(&e.node, depth)),
        false => expr(&e.node, depth),
    }
}

/// A record's or a case's name as code writes it, without its module.
fn maker(maker: &Maker) -> String {
    match maker {
        Maker::Record(name) => own(name),
        Maker::Case(case) => case.to_string(),
    }
}

/// The text of a string literal between its quotes, as it is written in
/// an interpolated string: `{` and `}` doubled.
fn in_quotes(text: &str) -> String {
    let quoted = format!("{text:?}");
    quoted[1..quoted.len() - 1].replace('{', "{{").replace('}', "}}")
}

fn list(items: &[crate::ast::At<Expr>], depth: usize) -> String {
    items
        .iter()
        .map(|i| expr(&i.node, depth))
        .collect::<Vec<_>>()
        .join(", ")
}

fn args(a: &crate::ast::Args, depth: usize) -> String {
    args_of_task(a, &[], depth)
}

/// Those of a call that a task makes, with what it keeps for them as the
/// values that `start` was given ([`given`]).
fn args_of_task(a: &crate::ast::Args, kept: &[(&str, &Expr)], depth: usize) -> String {
    a.given
        .iter()
        .zip(a.names.iter().chain(std::iter::repeat(&None)))
        .map(|(value, name)| match name {
            Some(name) => format!("{}: {}", name.node, expr(given(&value.node, kept), depth)),
            None => expr(given(&value.node, kept), depth),
        })
        .collect::<Vec<_>>()
        .join(", ")
}

/// `e`, or the value that `start` was given for it, if it is a parameter of
/// the function that the parser made of a started call (`parser/start.sq`).
fn given<'a>(e: &'a Expr, kept: &[(&str, &'a Expr)]) -> &'a Expr {
    match e {
        Expr::Var(name) => kept
            .iter()
            .find(|(n, _)| *n == &**name)
            .map_or(e, |(_, value)| value),
        _ => e,
    }
}

/// `start f(x)`, whose call the parser made one of a function literal.
fn start(call: &Expr, depth: usize) -> Option<String> {
    let Expr::Call(made, passed, _) = call else {
        return None;
    };
    let Expr::Fn(def) = &made.node else { return None };
    let Some(StmtKind::Expr(body)) = def.body.stmts.last().map(|stmt| &stmt.kind) else {
        return None;
    };
    let Expr::Await(call) = &body.node else {
        return None;
    };
    let names = def.params.iter().map(|param| &*param.name);
    let kept: Vec<(&str, &Expr)> = names.zip(passed.given.iter().map(|value| &value.node)).collect();
    let on = |e| base(given(e, &kept), depth);
    Some(match &call.node {
        Expr::Call(f, a, _) => format!("start {}({})", on(&f.node), args_of_task(a, &kept, depth)),
        Expr::Method(of, name, a, _) => {
            format!("start {}.{name}({})", on(&of.node), args_of_task(a, &kept, depth))
        }
        _ => return None,
    })
}

/// An expression as code, `depth` in.
pub fn expr(e: &Expr, depth: usize) -> String {
    let op = |x: &Expr| operand(x, depth);
    let on = |x: &Expr| base(x, depth);
    let e2 = |x: &Expr| expr(x, depth);
    match e {
        Expr::Nil => "nil".into(),
        Expr::Bool(b) => b.to_string(),
        Expr::Int(n, _) => n.to_string(),
        Expr::Float(x) if x.fract() == 0.0 && x.is_finite() => format!("{x:.1}"),
        Expr::Float(x) => x.to_string(),
        Expr::Char(c, _) => format!("{c:?}"),
        Expr::Str(s) => format!("\"{}\"", in_quotes(s)),
        Expr::List(items, _) => format!("[{}]", list(items, depth)),
        Expr::Var(name) => own(name).to_string(),
        Expr::Case(case) => case.to_string(),
        Expr::Unary(UnOp::Neg, x) => format!("-{}", on(&x.node)),
        Expr::Unary(UnOp::Not, x) => format!("!{}", on(&x.node)),
        Expr::Await(x) => format!("await {}", on(&x.node)),
        Expr::Start(call) => start(&call.node, depth).unwrap_or_else(|| e2(&call.node)),
        Expr::Binary(o, a, b) => format!("{} {o} {}", op(&a.node), op(&b.node)),
        Expr::And(a, b) => format!("{} && {}", op(&a.node), op(&b.node)),
        Expr::Or(a, b) => format!("{} || {}", op(&a.node), op(&b.node)),
        Expr::Range(a, b) => format!("{}..{}", op(&a.node), op(&b.node)),
        Expr::Call(callee, a, _) => format!("{}({})", on(&callee.node), args(a, depth)),
        Expr::Method(of, name, a, _) => format!("{}.{name}({})", on(&of.node), args(a, depth)),
        Expr::Index(of, index) => format!("{}[{}]", on(&of.node), e2(&index.node)),
        Expr::Block(b) | Expr::Body(b) => block(b, depth),
        // The code after it, in the block around it.
        Expr::Defer(body, cleanup) => {
            let mut out = format!("defer {}", block(cleanup, depth));
            for s in &body.stmts {
                let _ = write!(out, "\n{}{}", pad(depth), stmt(s, depth));
            }
            out
        }
        Expr::If(cond, then, otherwise) => {
            let mut out = format!("if {} {}", head(cond, depth), block(then, depth));
            if let Some(otherwise) = otherwise {
                let _ = write!(out, " else {}", e2(&otherwise.node));
            }
            out
        }
        Expr::IfAll(all, otherwise) => {
            let mut conditions = Vec::new();
            let then = if_all(all, depth, &mut conditions).expect("ifs in each other");
            let otherwise = e2(&otherwise.node);
            format!("if {} {then} else {otherwise}", conditions.join(" and "))
        }
        Expr::While(cond, body) => format!("while {} {}", head(cond, depth), block(body, depth)),
        Expr::WhileLet(p, value, body) => {
            format!(
                "while let {} = {} {}",
                pattern(&p.node),
                head(value, depth),
                block(body, depth)
            )
        }
        Expr::For(name, items, body, _) => {
            format!("for {name} in {} {}", head(items, depth), block(body, depth))
        }
        Expr::Fn(def) => function(def, depth),
        Expr::Interp(pieces) => {
            let mut out = String::from("\"");
            for piece in pieces {
                match piece {
                    Piece::Text(text) => out.push_str(&in_quotes(text)),
                    // A comptime value that is a string, as `{f.name}` is in a copy.
                    Piece::Code(code) if let Expr::Str(text) = &code.node => out.push_str(&in_quotes(text)),
                    Piece::Code(code) => {
                        let _ = write!(out, "{{{}}}", e2(&code.node));
                    }
                }
            }
            out.push('"');
            out
        }
        Expr::Record(maker, fields, base, _) => {
            let mut parts: Vec<String> = fields
                .iter()
                .map(|(n, v)| format!("{n}: {}", e2(&v.node)))
                .collect();
            if let Some(base) = base {
                parts.push(format!("..{}", e2(&base.node)));
            }
            let maker = self::maker(maker);
            match parts.is_empty() {
                true => format!("{maker} {{}}"),
                false => format!("{maker} {{ {} }}", parts.join(", ")),
            }
        }
        Expr::Field(of, name) => format!("{}.{name}", on(&of.node)),
        Expr::Match(subject, arms, _) => {
            let mut out = format!("match {} {{\n", head(subject, depth));
            for a in arms {
                let _ = writeln!(out, "{}{},", pad(depth + 1), arm(a, depth + 1));
            }
            out.push_str(&pad(depth));
            out.push('}');
            out
        }
        Expr::Try(x) => format!("{}?", on(&x.node)),
        Expr::Tuple(items) => format!("({})", list(items, depth)),
    }
}

/// Add the conditions of the ifs in each other that an [`Expr::IfAll`] starts
/// with, as they were written, and give the code of the block after them. None
/// if `e` is no such if.
fn if_all(e: &At<Expr>, depth: usize, conditions: &mut Vec<String>) -> Option<String> {
    let to_else = |e: &Expr| matches!(e, Expr::Block(b) if matches!(&b.stmts[..], [only] if matches!(only.kind, StmtKind::ToElse)));
    let then = match &e.node {
        Expr::If(cond, then, Some(otherwise)) if to_else(&otherwise.node) => {
            conditions.push(match &cond.node {
                Expr::Or(..) => format!("({})", expr(&cond.node, depth)),
                _ => head(cond, depth),
            });
            then
        }
        Expr::Match(value, arms, _) => match &arms[..] {
            [fits, other] if to_else(&other.body.node) => {
                conditions.push(format!("let {} = {}", pattern(&fits.pattern), head(value, depth)));
                match &fits.body.node {
                    Expr::Block(then) => then,
                    _ => return None,
                }
            }
            _ => return None,
        },
        // A name that always fits, for the conditions after it.
        Expr::Block(b) => {
            let [named, next] = &b.stmts[..] else { return None };
            let (StmtKind::Let(..) | StmtKind::Unpack(..), StmtKind::Expr(next)) = (&named.kind, &next.kind)
            else {
                return None;
            };
            let so_far = conditions.len();
            conditions.push(stmt(named, depth));
            let then = if_all(next, depth, conditions);
            if then.is_none() {
                conditions.truncate(so_far);
            }
            return then;
        }
        _ => return None,
    };
    if let [only] = &then.stmts[..]
        && let StmtKind::Expr(next) = &only.kind
        && let Some(then) = if_all(next, depth, conditions)
    {
        return Some(then);
    }
    Some(block(then, depth))
}

fn arm(a: &Arm, depth: usize) -> String {
    let guard = a
        .guard
        .as_ref()
        .map_or(String::new(), |g| format!(" if {}", expr(&g.node, depth)));
    format!("{}{guard} => {}", pattern(&a.pattern), expr(&a.body.node, depth))
}

fn pattern(p: &Pattern) -> String {
    let all = |ps: &[Pattern], sep: &str| ps.iter().map(pattern).collect::<Vec<_>>().join(sep);
    match p {
        Pattern::Any => "_".into(),
        Pattern::Bind(name) => name.to_string(),
        Pattern::Int(n) => n.to_string(),
        Pattern::Char(c) => format!("{c:?}"),
        Pattern::Range(range) => range.to_string(),
        Pattern::Str(s) => format!("\"{}\"", in_quotes(s)),
        Pattern::Bool(b) => b.to_string(),
        Pattern::Const(name) => own(name).to_string(),
        Pattern::Case(case, None) => case.to_string(),
        Pattern::Case(case, Some(inner)) => format!("{case}({})", pattern(inner)),
        Pattern::Fields(FieldsPattern { name, fields, rest }) => {
            let name = maker(name);
            let mut parts: Vec<String> = fields
                .iter()
                .map(|(f, p)| format!("{f}: {}", pattern(p)))
                .collect();
            if *rest {
                parts.push("..".into());
            }
            format!("{name} {{ {} }}", parts.join(", "))
        }
        Pattern::Tuple(parts) => format!("({})", all(parts, ", ")),
        Pattern::Or(either) => all(either, " | "),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn expanded(source: &str) -> Vec<(String, String)> {
        let (checker, blocks) = crate::testing::checked_program(source).expect("it checks");
        expand(&checker, &blocks[1..])
            .into_iter()
            .map(|e| (e.name, e.code))
            .collect()
    }

    #[test]
    fn consts_and_copies_are_shown_as_code() {
        let source = "const N = 2 + 1\nconst NAMES = [\"a\", \"b\"]\nrecord P { x: Int, y: Int }\nfn total<comptime T>(value: T) -> Int {\n    var sum = 0\n    comptime for f in T.fields { sum += value.field(f) }\n    sum\n}\nfn rotate(x: U32, comptime by: U32) -> U32 { (x >> by) | (x << (32 - by)) }\nprint(N, NAMES, total(P { x: 1, y: 2 }), rotate(x: 1, by: 3))\n";
        let all = expanded(source);
        let names: Vec<&str> = all.iter().map(|(n, _)| n.as_str()).collect();
        assert_eq!(names, ["N", "NAMES", "total for P", "rotate for 3"]);
        assert_eq!(all[0].1, "const N = 3");
        assert_eq!(all[1].1, "const NAMES = [\"a\", \"b\"]");
        assert_eq!(
            all[2].1,
            "fn total for P(value: P) -> Int {\n    var sum = 0\n    {\n        {\n            sum += value.x\n        }\n        {\n            sum += value.y\n        }\n        nil\n    }\n    sum\n}"
        );
        assert_eq!(
            all[3].1,
            "fn rotate for 3(x: U32, _by: U32) -> U32 {\n    (x >> u32(3)) | (x << (32 - u32(3)))\n}"
        );
    }

    #[test]
    fn several_conditions_are_one_if() {
        let source = "fn f(x: Option<Int>, comptime n: Int) -> Int {\n    if let Some(a) = x and let b = a + n and (b > 3 || b < 0) && b != 7 { if b > 5 { b } else { a } } else { 0 }\n}\nprint(f(Some(4), n: 1))\n";
        let all = expanded(source);
        assert_eq!(
            all[0].1,
            "fn f for 1(x: Option<Int>, _n: Int) -> Int {\n    if let Some(a) = x and let b = a + int(1) and ((b > 3) || (b < 0)) && (b != 7) {\n        if b > 5 {\n            b\n        } else {\n            a\n        }\n    } else {\n        0\n    }\n}"
        );
    }

    /// Consts' values are code too: strings with braces, sized numbers,
    /// records, cases, tuples and bytes.
    #[test]
    fn consts_show_values_as_code() {
        let source = "record P { x: Int, y: Str }\nenum Kind { File, Folder { size: Int } }\nconst A = \"{{x}}\\n\"\nconst B: List<U32> = [u32(1), u32(2)]\nconst C = P { x: -1, y: \"\" }\nconst D = (Kind.Folder { size: 2 }, Kind.File, Some('a'), 1.5)\nconst E = bytes([u8(1), u8(255)])\nconst F = bytes(100000)\nprint(A, B, C, D, E, F)\n";
        let codes: Vec<String> = expanded(source).into_iter().map(|(_, code)| code).collect();
        assert_eq!(
            codes[..5],
            [
                "const A = \"{{x}}\\n\"",
                "const B: List<U32> = [u32(1), u32(2)]",
                "const C = P { x: -1, y: \"\" }",
                "const D = (Kind.Folder { size: 2 }, Kind.File, Some('a'), 1.5)",
                "const E = bytes([u8(1), u8(255)])",
            ]
        );
        assert_eq!(codes[5], "// F is too long to show");
    }

    /// A copy's name keeps a value with a `/` in it; a record from another
    /// module is named as code there names it.
    #[test]
    fn names_lose_only_their_module() {
        let files = [
            ("package.sqd", "package: \"squire:p@0.1.0\""),
            (
                "main.sq",
                "use @/a/Url\nfn route(comptime path: Str) -> Url { Url { host: path } }\nprint(route(path: \"/api/users\").host)\n",
            ),
            ("a.sq", "pub record Url { host: Str }\n"),
        ];
        let source = crate::package::Source::of_files("p", &files).unwrap();
        let all = crate::testing::expanded(&source).unwrap();
        let copy = all
            .iter()
            .find(|e| e.name.starts_with("route"))
            .expect("the copy");
        assert_eq!(copy.name, "route for \"/api/users\"");
        assert_eq!(
            copy.code,
            "fn route for \"/api/users\"(_path: Str) -> Url {\n    Url { host: \"/api/users\" }\n}"
        );
    }

    /// What `expand` prints of a copy is code: with the copy's name made
    /// one word, it parses, and the parsed code prints the same.
    #[test]
    fn copies_print_as_code_that_parses() {
        let source = r#"record P { x: Int, y: Float }
enum Shape { Dot, Circle(Float), Box { w: Int, h: Int } }
fn p_of(x: Int) -> P { P { x, y: 2.0 } }
fn all<comptime T>(value: T, shape: Shape, items: List<Int>) -> Result<Str, Str> {
    let out = StrBuilder()
    comptime for f in T.fields {
        out.push("{f.name}={value.field(f)} {{x}}\n\t\"q\"")
    }
    let (a, b) = (1, -2)
    let Some(first) = items.first() else { return Err("none") }
    let size = match shape {
        .Dot => 0.5,
        .Circle(r) if r > 1.0 && !(r > 9.0) => r * 2.0,
        .Circle(_) => 1.0,
        .Box { w, .. } => float(w),
    }
    var i = 0
    while i < 3 || false { i += 1; if i == 2 { continue } else if i > 5 { break } }
    for n in 0..first { i -= n }
    let doubled = items.iter().map(fn(n: Int) -> Int { n * 2 }).to_list()
    let c = match 'x' { 'a'..='z' => 1, _ => 2 }
    let braces = match "{{" { "{{" => r"{x}", _ => "a{{b}}" }
    if p_of(1) == (P { x: 1, y: 2.0 }) { print((-3).abs(), (-1.5).abs(), braces) }
    let y = if doubled.len() > a { doubled[0] } else { b }
    let nothing: Option<Int> = None
    if let Some(n) = nothing and n > 1 and let (d, e) = (n, n) and (d > 2 || e > 3) { print(d) } else if a > 1 { print(a) } else { print(0) }
    let p = P { x: 1, y: size }
    let q = P { x: 2, ..p }
    let (point, length) = (start p_of(x: first + 1), start items.len())
    print(point.is_done(), length.is_done())
    print(q.x, c, y, nothing, [1, 2].len(), "a" + "b", int(size) % 2, i)
    Ok(out.to_str())
}
test "it runs" {
    assert_eq(all(P { x: 1, y: 2.0 }, shape: .Dot, items: [1]) is Ok(_), true)
}
"#;
        let all = expanded(source);
        let code = &all
            .iter()
            .find(|(name, _)| name == "all for P")
            .expect("the copy")
            .1;
        let one_word = code.replacen("all for P(", "all_for_p(", 1);
        let parsed = crate::parser::parse(&one_word).unwrap_or_else(|e| panic!("{e:?}\n{one_word}"));
        let StmtKind::Fn(def) = &parsed.stmts[0].kind else {
            panic!("a function")
        };
        assert_eq!(function(def, 0), one_word);
    }

    /// What reflection makes of a copy, an `is` and the cases' own fields
    /// among it, is code that parses too.
    #[test]
    fn copies_with_cases_print_as_code_that_parses() {
        let source = r#"enum Shape { Dot, Circle(Int), Box { w: Int, h: Int } }
fn sizes<comptime T>(x: T) -> List<Int> {
    var out: List<Int> = []
    match T.kind {
        .Enum => {
            comptime for c in T.cases {
                if x.is(c) {
                    comptime for f in c.fields { out.push(x.field(f)) }
                } else if c.holds == "nothing" {
                    out.push(0)
                }
                if !x.is(c) { out.push(-1) }
                let made: T = c.make(f, 7)
                if made.is(c) { out.push(1) }
            }
        }
        _ => out.push(2),
    }
    out
}
print(sizes(Shape.Box { w: 1, h: 2 }))
"#;
        let all = expanded(source);
        let code = &all
            .iter()
            .find(|(name, _)| name == "sizes for Shape")
            .expect("the copy")
            .1;
        let one_word = code.replacen("sizes for Shape(", "sizes_for_shape(", 1);
        let parsed = crate::parser::parse(&one_word).unwrap_or_else(|e| panic!("{e:?}\n{one_word}"));
        let StmtKind::Fn(def) = &parsed.stmts[0].kind else {
            panic!("a function")
        };
        assert_eq!(function(def, 0), one_word);
    }
}
