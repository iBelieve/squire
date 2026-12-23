//! `Settings.from_sqd(text)`: a data file ([`crate::data`]) as a record, in
//! a program.
//!
//! Every record that is data has the function: one whose fields are numbers,
//! strings, characters, Bools, Options, lists, enums and other such records.
//! It gives a `Result<Settings, Str>`, whose error says what is wrong with
//! the file, and on which line.
//!
//! Nothing is there for it at run time but Squire code. For each record a
//! program calls `from_sqd` on, [`add`] adds that function to the program,
//! and one that reads each type it holds, all in terms of `sqd.sq`, which it
//! adds too. A program that has no such call gets none of it.

use crate::ast::{
    Args, At, Block, CaseName, Expr, Fields, FnDef, Holds, Maker, Mutable, Node, Param, Pos, Stmt, StmtKind,
    TypeBody, TypeDef, TypeExpr, walk,
};
use crate::package::own_name;
use crate::types::Width;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;

/// The function's name.
const FROM_SQD: &str = "from_sqd";

/// What the functions made here call.
const READER: &str = include_str!("sqd.sq");

/// Where its names are. No module of a program has a space in its name.
const MODULE: &str = "sqd reader";

/// The first line of the code added, past all those of the program.
pub const LINE: u32 = 1 << 29;

/// Add to `block`, a program (whose names are its own: [`crate::package`]),
/// what its calls of `from_sqd` need. `package` is what a data file calls
/// the program's own package, if it is one. The errors are those of types
/// that no data file can hold.
pub fn add(block: &mut Block, package: Option<&str>) -> Result<(), Vec<(Pos, String)>> {
    let calls = calls(block);
    if calls.is_empty() {
        return Ok(());
    }
    let mut readers = Readers {
        types: HashMap::new(),
        checks: HashSet::new(),
        made: HashMap::new(),
        stmts: Vec::new(),
    };
    let mut defined = Vec::new();
    for stmt in &block.stmts {
        match &stmt.kind {
            StmtKind::Type(def) => {
                readers.types.insert(def.name.clone(), def.clone());
            }
            StmtKind::Fn(def) if def.is_check() => readers.checks.extend(def.name.clone()),
            StmtKind::Fn(def) => defined.extend(def.name.clone()),
            _ => {}
        }
    }
    let mut errors = Vec::new();
    for (name, pos) in calls {
        let full: Rc<str> = format!("{name}.{FROM_SQD}").into();
        // The checker says what is wrong with a name that is no type's.
        let Some(def) = readers.types.get(&name).cloned() else {
            continue;
        };
        if defined.contains(&full) {
            continue;
        }
        defined.push(full.clone());
        if !matches!(def.body, TypeBody::Record(_)) {
            errors.push((
                pos,
                format!("a data file holds a record, which {} is not", own_name(&name)),
            ));
            continue;
        }
        let ty = TypeExpr::Named(name.clone(), Vec::new());
        match readers.reader(&ty) {
            Ok(reader) => {
                // A library's names say which package they are from.
                let schema = match (name.contains(':'), package) {
                    (true, _) => name.to_string(),
                    (false, Some(package)) => format!("{package}/{name}"),
                    (false, None) => String::new(),
                };
                let args = vec![var("text"), var(&reader), str(&schema)];
                readers.function(
                    full,
                    Some(ty.clone()),
                    "text",
                    "Str",
                    &ty,
                    call(&in_reader("read_sqd"), args),
                );
            }
            Err(why) => errors.push((pos, format!("no data file can hold a {}: {why}", own_name(&name)))),
        }
    }
    if !errors.is_empty() {
        return Err(errors);
    }
    block
        .stmts
        .extend(crate::package::added(MODULE, READER, LINE).stmts);
    block.stmts.append(&mut readers.stmts);
    Ok(())
}

/// The names `from_sqd` is called on in `block`, its tests too, and where.
fn calls(block: &Block) -> Vec<(Rc<str>, Pos)> {
    let mut calls = Vec::new();
    let mut find = |node: Node<'_>, _: Pos| {
        if let Node::Expr(Expr::Method(base, method, ..)) = node
            && &**method == FROM_SQD
            && let Expr::Var(name) = &base.node
        {
            calls.push((name.clone(), base.pos));
        }
    };
    walk(block, true, &mut find);
    for stmt in &block.stmts {
        match &stmt.kind {
            StmtKind::Test(_, body) => crate::ast::walk_expr(body, true, &mut find),
            StmtKind::Impl(def) => def.methods.iter().for_each(|m| walk(&m.body, true, &mut find)),
            StmtKind::Trait(def) => {
                def.methods
                    .iter()
                    .for_each(|m| walk(&m.def.body, true, &mut find));
            }
            _ => {}
        }
    }
    calls
}

struct Readers {
    /// The program's types.
    types: HashMap<Rc<str>, Rc<TypeDef>>,
    /// The checks that some of them come with ([`crate::rules`]).
    checks: HashSet<Rc<str>>,
    /// The function that reads each type, by how it is written.
    made: HashMap<String, Rc<str>>,
    stmts: Vec<Stmt>,
}

impl Readers {
    /// The function that reads a `ty`, or why no data file can hold one.
    fn reader(&mut self, ty: &TypeExpr) -> Result<Rc<str>, String> {
        let (name, args) = match ty {
            TypeExpr::Named(name, args) => (name, args),
            TypeExpr::Fn(..) => return Err("a function is not data".into()),
            TypeExpr::Tuple(_) => return Err("a tuple is not data".into()),
        };
        let built_in = match &**name {
            "Bool" | "Float" | "Char" | "Str" => true,
            name => Width::named(name).is_some(),
        };
        if built_in {
            return Ok(in_reader(&format!("sqd_{}", name.to_lowercase())));
        }
        let written = written(ty);
        if let Some(made) = self.made.get(&written) {
            return Ok(made.clone());
        }
        // No name in a program has a space.
        let reader: Rc<str> = format!("sqd {written}").into();
        // First, as a type can hold itself.
        self.made.insert(written, reader.clone());
        let body = match (&**name, args.as_slice()) {
            ("Option", [held]) => call(
                &in_reader("sqd_option"),
                vec![var("value"), var(&self.reader(held)?)],
            ),
            ("List", [item]) => call(
                &in_reader("sqd_list"),
                vec![var("value"), var(&self.reader(item)?)],
            ),
            _ => {
                let Some(def) = self.types.get(name).cloned() else {
                    return Err(format!("a {} is not data", own_name(name)));
                };
                if !def.generics.is_empty() {
                    return Err(format!("{} has type parameters", own_name(name)));
                }
                // What a file says can break it, which is no fault of the
                // program's.
                let checked = self.checks.contains(&*format!("{name}.{}", crate::rules::KEEPER));
                if checked || matches!(def.body, TypeBody::Refined(_)) {
                    return Err(format!(
                        "{} has a where, which what is in the file may break: read a plain value, and check it",
                        own_name(name)
                    ));
                }
                match &def.body {
                    TypeBody::Record(fields) => {
                        let maker = Maker::Record(name.clone());
                        self.fields(maker, own_name(name), var("value"), fields, &def.defaults)?
                    }
                    TypeBody::Enum(cases) => self.cases(name, cases)?,
                    TypeBody::Class(_) | TypeBody::Resource(_) | TypeBody::Refined(_) => {
                        return Err(format!("a {} is not data", own_name(name)));
                    }
                }
            }
        };
        self.function(reader.clone(), None, "value", &in_reader("SqdValue"), ty, body);
        Ok(reader)
    }

    /// `maker { ... }`, a record or a case, whose `fields` the value `from`
    /// sets. Errors call it `of`.
    fn fields(
        &mut self,
        maker: Maker,
        of: &str,
        from: At<Expr>,
        fields: &[(Rc<str>, TypeExpr)],
        defaults: &Fields,
    ) -> Result<At<Expr>, String> {
        let names = fields.iter().map(|(field, _)| str(field)).collect();
        let read = tried(method(from, "fields", vec![str(of), list(names)]));
        let mut values = Vec::new();
        for (field, ty) in fields {
            // A list has a line for each of its items.
            let (how, ty) = match ty {
                TypeExpr::Named(list, args) if &**list == "List" && args.len() == 1 => ("items", &args[0]),
                _ => ("one", ty),
            };
            let reader = var(&self.reader(ty)?);
            let value = tried(method(var("fields"), how, vec![str(field), reader]));
            let default = defaults.iter().find(|(f, _)| f == field);
            let value = match default.and_then(|(_, default)| default.constant()) {
                Some(default) => at(Expr::If(
                    Box::new(method(var("fields"), "has", vec![str(field)])),
                    block(vec![StmtKind::Expr(value)]),
                    Some(Box::new(at(Expr::Block(block(vec![StmtKind::Expr(at(
                        default,
                    ))]))))),
                )),
                None => value,
            };
            values.push((field.clone(), value));
        }
        let made = at(Expr::Record(maker, values, None, Default::default()));
        Ok(at(Expr::Block(block(vec![
            StmtKind::Let(used_if("fields", !fields.is_empty()), None, read, Mutable(false)),
            StmtKind::Expr(ok(made)),
        ]))))
    }

    /// The case of the enum `name` that the value is, one of `cases`.
    fn cases(&mut self, name: &Rc<str>, cases: &[(Rc<str>, Holds<TypeExpr>)]) -> Result<At<Expr>, String> {
        let held = || tried(method(var("value"), "held", vec![]));
        let mut written = Vec::new();
        let mut made = Vec::new();
        for (case, holds) in cases {
            let maker = CaseName::of(
                name.clone(),
                case.clone(),
                format!("{}.{case}", own_name(name)).into(),
            );
            let (shape, value) = match holds {
                Holds::Nothing => (format!(".{case}"), ok(at(Expr::Case(maker)))),
                Holds::One(ty) => {
                    let value = tried(at(Expr::Call(
                        Box::new(var(&self.reader(ty)?)),
                        Args::plain(vec![held()]),
                        Default::default(),
                    )));
                    let maker = Box::new(at(Expr::Case(maker)));
                    let made = Expr::Call(maker, Args::plain(vec![value]), Default::default());
                    (format!(".{case}(...)"), ok(at(made)))
                }
                Holds::Fields(fields) => {
                    let value = self.fields(Maker::Case(maker), case, held(), fields, &Vec::new())?;
                    (format!(".{case} {{ ... }}"), value)
                }
            };
            written.push(str(&shape));
            made.push((shape, value));
        }
        let mut made = made.into_iter().rev();
        // `one_of` fails unless it is one of them, so the last needs no test.
        let (_, last) = made
            .next()
            .ok_or_else(|| format!("{} has no cases", own_name(name)))?;
        let chosen = made.fold(last, |otherwise, (shape, value)| {
            let is = Expr::Binary(
                crate::ast::BinOp::Eq,
                Box::new(var("case")),
                Box::new(str(&shape)),
            );
            at(Expr::If(
                Box::new(at(is)),
                block(vec![StmtKind::Expr(value)]),
                Some(Box::new(at(Expr::Block(block(vec![StmtKind::Expr(otherwise)]))))),
            ))
        });
        let case = tried(method(var("value"), "one_of", vec![list(written)]));
        Ok(at(Expr::Block(block(vec![
            StmtKind::Let(used_if("case", cases.len() > 1), None, case, Mutable(false)),
            StmtKind::Expr(chosen),
        ]))))
    }

    /// `fn name(param: takes) -> Result<gives, Str> { body }`.
    fn function(
        &mut self,
        name: Rc<str>,
        receiver: Option<TypeExpr>,
        param: &str,
        takes: &str,
        gives: &TypeExpr,
        body: At<Expr>,
    ) {
        let named = |name: &str, args| TypeExpr::Named(name.into(), args);
        let def = FnDef {
            source: name.clone(),
            name: Some(name),
            receiver,
            generics: Vec::new(),
            bounds: Vec::new(),
            params: vec![Param {
                name: param.into(),
                ty: Some(named(takes, Vec::new())),
                own: false,
                default: None,
                changes: false,
            }],
            ret: Some(named("Result", vec![gives.clone(), named("Str", Vec::new())])),
            symmetric: Vec::new(),
            requires: Vec::new(),
            body: block(vec![StmtKind::Expr(body)]),
            pos: POS,
            builtin: None,
            layout: false,
            keeps: Default::default(),
        };
        self.stmts.push(stmt(StmtKind::Fn(Rc::new(def))));
    }
}

/// The name of what sqd.sq calls `name`.
fn in_reader(name: &str) -> Rc<str> {
    format!("{MODULE}/{name}").into()
}

/// The name of a local, which says if nothing uses it.
fn used_if(name: &str, used: bool) -> Rc<str> {
    if used {
        name.into()
    } else {
        format!("_{name}").into()
    }
}

/// A type as code writes it.
fn written(ty: &TypeExpr) -> String {
    match ty {
        TypeExpr::Named(name, args) => {
            let args: Vec<String> = args.iter().map(written).collect();
            format!("{name}<{}>", args.join(", "))
        }
        // None is data, so nobody asks.
        TypeExpr::Fn(..) | TypeExpr::Tuple(_) => String::new(),
    }
}

/// Where the functions made here are.
const POS: Pos = Pos { line: LINE, col: 1 };

fn at(expr: Expr) -> At<Expr> {
    At::new(POS, expr)
}

fn stmt(kind: StmtKind) -> Stmt {
    Stmt {
        pos: POS,
        end: POS.line,
        public: false,
        kind,
    }
}

fn block(kinds: Vec<StmtKind>) -> Block {
    Block {
        stmts: kinds.into_iter().map(stmt).collect(),
    }
}

fn var(name: &str) -> At<Expr> {
    at(Expr::Var(name.into()))
}

fn str(text: &str) -> At<Expr> {
    at(Expr::Str(text.into()))
}

fn list(items: Vec<At<Expr>>) -> At<Expr> {
    at(Expr::List(items, Default::default()))
}

fn call(name: &str, args: Vec<At<Expr>>) -> At<Expr> {
    at(Expr::Call(
        Box::new(var(name)),
        Args::plain(args),
        Default::default(),
    ))
}

fn method(base: At<Expr>, name: &str, args: Vec<At<Expr>>) -> At<Expr> {
    at(Expr::Method(
        Box::new(base),
        name.into(),
        Args::plain(args),
        Default::default(),
    ))
}

fn tried(expr: At<Expr>) -> At<Expr> {
    at(Expr::Try(Box::new(expr)))
}

fn ok(value: At<Expr>) -> At<Expr> {
    let ok = CaseName::of("Result".into(), "Ok".into(), "Ok".into());
    at(Expr::Call(
        Box::new(at(Expr::Case(ok))),
        Args::plain(vec![value]),
        Default::default(),
    ))
}

#[cfg(test)]
mod tests {
    use crate::data::{Schema, Value};
    use crate::package::Source;
    use crate::testing::Suite;

    const TYPES: &str = "
        enum Level { Low, High }
        enum From { Kernel, Device(Str), Area { width: U8, at: List<Int> }, Size(Size), Maybe(Option<Int>) }
        record Size { width: U8, height: U8 = 2 }
        record Skip { deep: Bool = false, name: Str }
        record Rule { pattern: Str }
        record Tree { name: Str, tree: List<Tree> = [] }
        record Settings {
            folder: Str = \"/\"
            level: Level = .Low
            from: From = .Device(\"a\")
            area: From = .Area { width: 1, at: [2] }
            size: Size = Size { width: 1 }
            ratio: Float = -0.5
            letter: Char = 'x'
            byte: U8 = ','
            whole: Int = 0
            small: S8 = 0
            big: U64 = 0
            note: Option<Str> = Some(\"none\")
            ports: List<List<Int>> = [[1]]
            skip: List<Skip> = []
            host: List<Str> = []
            rule: List<Rule> = []
            tree: List<Tree> = []
        }";

    /// What a test that prints `Settings.from_sqd(text)` prints for each of
    /// `texts`.
    fn in_squire(texts: &[&str]) -> Vec<String> {
        let quoted: Vec<String> = texts
            .iter()
            .map(|text| format!("{text:?}").replace('{', "{{").replace('}', "}}"))
            .collect();
        let source = format!(
            "{TYPES}
            test \"read\" {{
                for text in [{}] {{
                    match Settings.from_sqd(text) {{
                        Ok(settings) => print(\"{{settings}}\"),
                        Err(why) => print(why),
                    }}
                }}
            }}",
            quoted.join(", ")
        );
        // Built without optimizing, the interpreter needs a big stack.
        let read = move || {
            let suite = Suite::of_program(&Source::from(source)).unwrap();
            let ran = suite.interpret(0);
            assert_eq!(ran.failure, None);
            ran.printed
        };
        let thread = std::thread::Builder::new().stack_size(256 << 20);
        thread.spawn(read).unwrap().join().unwrap()
    }

    fn shown(value: &Value, ty: &str) -> String {
        match value {
            Value::Bool(b) => b.to_string(),
            Value::Int(n) => n.to_string(),
            Value::Float(x) => format!("{x:?}"),
            Value::Char(c) => format!("{c:?}"),
            Value::Str(text) => format!("{text:?}"),
            Value::Case(name, None) => name.to_string(),
            Value::Case(name, Some(held)) => match &held.node {
                fields @ Value::Record(_) if &**name == "Area" => shown(fields, name),
                held => format!("{name}({})", shown(held, "Size")),
            },
            Value::Option(None) => "None".into(),
            Value::Option(Some(held)) => format!("Some({})", shown(held, "")),
            Value::List(items) => {
                let items: Vec<String> = items.iter().map(|i| shown(i, ty)).collect();
                format!("[{}]", items.join(", "))
            }
            Value::Record(fields) => {
                let fields: Vec<String> = fields
                    .iter()
                    .map(|(field, value)| {
                        let ty = field[..1].to_uppercase() + &field[1..];
                        format!("{field}: {}", shown(value, &ty))
                    })
                    .collect();
                format!("{ty} {{ {} }}", fields.join(", "))
            }
        }
    }

    /// A program reads a file as the tools do, and refuses it for a reason
    /// they give too.
    #[test]
    fn programs_read_what_the_tools_do() {
        let files = [
            "",
            "// Only a comment.",
            "folder: \"/a {{b}} \\n\\\"\\u{e9}\\\\\" // c\nlevel: .High\n\nsize: {\n  width: 3, height: 4\n}\n",
            "ratio: 1.5\nletter: '\\''\nbyte: 'a'",
            "ratio: -1_0.2_5\nletter: 'é'\nbyte: 0xff\nwhole: -0b1_01\nsmall: -128\nbig: 18446744073709551615",
            "whole: -9223372036854775808",
            "whole: 9223372036854775807\nsmall: 127\nbig: 0o17",
            "note: None\nskip \"*.tmp\"\nhost example\nskip \"*.o\" { deep: true }\nhost \"b.c\"\nrule { pattern: \"x\" }",
            "ports [\n  1,\n  -2,\n]\nports []\nnote: \"hi\"",
            "from: .Kernel, area: .Device(\"x\")",
            "from: .Area {\n width: 2\n at 1\n at 2\n}\narea: .Size({ width: 1 })",
            "from: .Maybe(None)\narea: .Maybe( 3 )",
            "tree a { tree b { tree c, tree d }, tree e }",
            "folder: r\"\\d{4}\\\" // c\nnote: r#\"say \"é\"\"#\nskip r\"*.tmp\" { deep: true }",
            "folder: r##\"\"#\"##\nskip r\nskip r { deep: true }",
            "skip use\nskip match { deep: true, }",
            "schema acme:backup/Settings",
            // What is wrong.
            "level: Medium",
            "level: .Medium",
            "level: .High(1)",
            "from: .Device",
            "from: .Kernel { }",
            "from: .Device(1)",
            "from: .Area { width: 1 }",
            "from: .Area { width: 1, at 1, far: 2 }",
            "from: .Size { width: 1 }",
            "from: .Device(\"a\"",
            "size: { width: 256 }",
            "small: -129",
            "whole: 9223372036854775808",
            "big: -1",
            "byte: 'é'",
            "size: { width: 1, depth: 1 }",
            "size: 1",
            "skip",
            "skip { deep: true }",
            "skip a { deep: 1 }",
            "skip a { name: \"b\" }",
            "host: \"x\"",
            "folder \"/a\"",
            "ratio: 1",
            "folder: \"\"\nfolder: \"\"",
            "host a { b: 1 }",
            "host",
            "note: hi",
            "color: 1",
            "rule \"x\"",
            "ports 1",
            "ports [1, \"a\"]",
            "folder: \"a{1 + 1}\"",
            "folder: \"a",
            "folder: \"\\q\"",
            "folder: r\"a\nnote: \"b\"",
            "folder: r#\"a\"",
            "folder: r#a",
            "r\"a\"",
            "folder: r \"a\"",
            "folder: f()",
            "folder:\n",
            "folder: -\"a\"",
            "size: { width: 1",
            "ports [1 2]",
            "1: 2",
            "letter: ''",
            "whole: 1.",
            "whole: 0x",
            "whole: 99999999999999999999",
        ];
        let block = crate::parser::parse(TYPES).unwrap();
        let schema = Schema::new("acme:backup/Settings", "Settings", &block).unwrap();
        let printed = in_squire(&files);
        assert_eq!(printed.len(), files.len());
        for (file, printed) in files.iter().zip(printed) {
            match crate::data::read(file, &schema) {
                Ok(value) => assert_eq!(printed, shown(&value, "Settings"), "{file}"),
                Err(errors) => {
                    let place = printed.split(": ").next().unwrap();
                    let mut lines = errors.iter().map(|e| format!("line {}", e.line));
                    assert!(
                        lines.any(|line| line == place),
                        "{file}: {printed}, not {errors:?}"
                    );
                    // Those about the file's own words, not its values, are
                    // told in fewer words.
                    let same = errors
                        .iter()
                        .any(|e| printed == format!("line {}: {}", e.line, e.message));
                    let syntax = errors[0].kind == crate::diag::Kind::Syntax;
                    let rule = printed.contains("can follow `rule`");
                    assert!(same || syntax || rule, "{file}: {printed}, not {errors:?}");
                }
            }
        }
    }

    #[test]
    fn a_file_that_nests_too_deeply_is_refused() {
        let deep = ["ports ".to_string() + &"[".repeat(500), "tree a {".repeat(500)];
        for printed in in_squire(&[&deep[0], &deep[1]]) {
            assert_eq!(printed, "line 1: this is nested too deeply");
        }
    }

    #[test]
    fn only_records_of_data_have_it() {
        let error = |code: &str| match Suite::of_program(&Source::from(code)) {
            Ok(_) => panic!("{code} is fine"),
            Err(e) => e,
        };
        for (types, why) in [
            ("enum T { A }", "a data file holds a record, which T is not"),
            ("record T { a: fn() -> Int }", "a function is not data"),
            ("record T { a: (Int, Int) }", "a tuple is not data"),
            ("record T { a: Map<Str, Int> }", "a Map is not data"),
            ("record T { a: U }\nclass U { b: Int }", "a U is not data"),
            (
                "record T { a: U }\ntype U = Int where self > 0",
                "U has a where, which",
            ),
            ("record T { a: Int } where a > 0", "T has a where, which"),
            (
                "record U<A> { a: A }\nrecord T { a: U<Int> }",
                "U has type parameters",
            ),
        ] {
            let found = error(&format!("{types}\nfn f(s: Str) {{ let _ = T.from_sqd(s) }}"));
            assert!(found.contains(why), "{types}: {found}");
        }
        // One of its own is what is called.
        let own = "record T { a: Int }\nfn T.from_sqd(_text: Str) -> Int { 1 }\ntest \"t\" { assert_eq(T.from_sqd(\"\"), 1) }";
        let suite = Suite::of_program(&Source::from(own)).unwrap();
        assert_eq!(suite.interpret(0).failure, None);
    }

    /// Runs the tests of `code`, interpreted.
    fn passes(code: &str) {
        let suite = Suite::of_program(&Source::from(code)).unwrap_or_else(|e| panic!("{code}: {e}"));
        assert_eq!(suite.interpret(0).failure, None, "{code}");
        // What is added is not the program's to test.
        let scored = suite.risks();
        assert!(scored.iter().all(|risk| risk.pos.line < super::LINE), "{code}");
    }

    #[test]
    fn a_type_can_have_little_in_it() {
        passes(
            "enum One { Only }
            enum Held { Only(Int) }
            enum Named { Only { n: Int } }
            record Empty {}
            record T { one: One, held: Held, named: Named, empty: Empty }
            test \"t\" {
                let read = T.from_sqd(\"one: .Only\\nheld: .Only(2)\\nnamed: .Only {{ n: 3 }}\\nempty: {{}}\")?
                assert_eq(read, T { one: .Only, held: .Only(2), named: .Only { n: 3 }, empty: Empty {} })
                assert(Empty.from_sqd(\"\") is Ok(_), \"it is empty\")
            }",
        );
    }

    #[test]
    fn a_program_can_have_names_that_the_reader_has() {
        passes(
            "record SqdValue { a: Int }
            enum SqdNode { Bool, Name }
            let MAX = 1
            fn read_sqd(x: Int) -> Int { x }
            fn sqd_int(x: Int) -> Int { x + MAX }
            test \"t\" {
                assert_eq(SqdValue.from_sqd(\"a: 2\"), Ok(SqdValue { a: read_sqd(sqd_int(1)) }))
                assert_eq(SqdNode.Bool == .Name, false)
            }",
        );
    }

    #[test]
    fn a_global_can_be_read_from_a_file() {
        passes(
            "record T { a: List<Int> = [] }
            let CONFIG = T.from_sqd(\"a 1\\na 2\")
            test \"t\" { assert_eq(CONFIG, Ok(T { a: [1, 2] })) }",
        );
    }
}
