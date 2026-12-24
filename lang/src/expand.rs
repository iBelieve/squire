//! What comptime made of a program, as code: `squire expand` prints it.
//!
//! Each `const` with the value it was built to, and each copy of a function
//! with comptime parameters (`show for Point`, `rotate for 7`), whose code
//! has a `comptime for`'s body once for each round. A copy is printed as the
//! checker made it: a comptime parameter's uses hold its value, and its own
//! name has a `_` before it.

use crate::ast::{
    Arm, Block, Expr, FieldsPattern, FnDef, Pattern, Piece, Stmt, StmtKind, Target, TypeExpr, UnOp,
};
use crate::check::Checker;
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
            StmtKind::Let(name, _, _, _) if stmt.comptime => {
                let value = checker
                    .built
                    .get(name)
                    .map_or_else(|| "(not built)".to_string(), |v| v.repr());
                all.push(Expanded {
                    line: stmt.pos.line,
                    name: name.to_string(),
                    code: format!("const {} = {value}", own(name)),
                });
            }
            StmtKind::Fn(def) if def.is_comptime_copy() => all.push(Expanded {
                line: def.pos.line,
                name: own(def.name.as_deref().unwrap_or("fn")).to_string(),
                code: function(def, 0),
            }),
            _ => {}
        }
    }
    all
}

/// A name without its module: `geometry/Point` is `Point`.
fn own(name: &str) -> &str {
    crate::package::own_name(name)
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

/// What a call, a method, a field, an index or `-` and `!` is applied to:
/// in parentheses if it is an operator's.
fn base(e: &Expr, depth: usize) -> String {
    match e {
        Expr::Unary(..) | Expr::Await(..) => format!("({})", expr(e, depth)),
        _ => operand(e, depth),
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
    a.given
        .iter()
        .zip(a.names.iter().chain(std::iter::repeat(&None)))
        .map(|(value, name)| match name {
            Some(name) => format!("{}: {}", name.node, expr(&value.node, depth)),
            None => expr(&value.node, depth),
        })
        .collect::<Vec<_>>()
        .join(", ")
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
        Expr::Str(s) => format!("{s:?}"),
        Expr::List(items, _) => format!("[{}]", list(items, depth)),
        Expr::Var(name) => own(name).to_string(),
        Expr::Case(case) => case.to_string(),
        Expr::Unary(UnOp::Neg, x) => format!("-{}", on(&x.node)),
        Expr::Unary(UnOp::Not, x) => format!("!{}", on(&x.node)),
        Expr::Await(x) => format!("await {}", e2(&x.node)),
        Expr::Binary(o, a, b) => format!("{} {o} {}", op(&a.node), op(&b.node)),
        Expr::And(a, b) => format!("{} && {}", op(&a.node), op(&b.node)),
        Expr::Or(a, b) => format!("{} || {}", op(&a.node), op(&b.node)),
        Expr::Range(a, b) => format!("{}..{}", op(&a.node), op(&b.node)),
        Expr::Call(callee, a, _) => format!("{}({})", on(&callee.node), args(a, depth)),
        Expr::Method(of, name, a, _) => format!("{}.{name}({})", on(&of.node), args(a, depth)),
        Expr::Index(of, index) => format!("{}[{}]", on(&of.node), e2(&index.node)),
        Expr::Block(b) | Expr::Body(b) => block(b, depth),
        Expr::If(cond, then, otherwise) => {
            let mut out = format!("if {} {}", e2(&cond.node), block(then, depth));
            if let Some(otherwise) = otherwise {
                let _ = write!(out, " else {}", e2(&otherwise.node));
            }
            out
        }
        Expr::While(cond, body) => format!("while {} {}", e2(&cond.node), block(body, depth)),
        Expr::WhileLet(p, value, body) => {
            format!(
                "while let {} = {} {}",
                pattern(&p.node),
                e2(&value.node),
                block(body, depth)
            )
        }
        Expr::For(name, items, body, _) => {
            format!("for {name} in {} {}", e2(&items.node), block(body, depth))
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
            match parts.is_empty() {
                true => format!("{maker} {{}}"),
                false => format!("{maker} {{ {} }}", parts.join(", ")),
            }
        }
        Expr::Field(of, name) => format!("{}.{name}", on(&of.node)),
        Expr::Match(subject, arms, _) => {
            let mut out = format!("match {} {{\n", e2(&subject.node));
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
        Pattern::Str(s) => format!("{s:?}"),
        Pattern::Bool(b) => b.to_string(),
        Pattern::Const(name) => own(name).to_string(),
        Pattern::Case(case, None) => case.to_string(),
        Pattern::Case(case, Some(inner)) => format!("{case}({})", pattern(inner)),
        Pattern::Fields(FieldsPattern { name, fields, rest }) => {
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

    /// What `expand` prints of a copy is code: with the copy's name made
    /// one word, it parses, and the parsed code prints the same.
    #[test]
    fn copies_print_as_code_that_parses() {
        let source = r#"record P { x: Int, y: Float }
enum Shape { Dot, Circle(Float), Box { w: Int, h: Int } }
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
    let y = if doubled.len() > a { doubled[0] } else { b }
    let nothing: Option<Int> = None
    let p = P { x: 1, y: size }
    let q = P { x: 2, ..p }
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
}
