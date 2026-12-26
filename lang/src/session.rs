//! A REPL session: definitions that last from one input to the next.

use crate::ast::{Block, Expr, StmtKind};
use crate::builtins::{BUILTINS, is_internal};
use crate::check::{Body, Checked, Checker, Kind, Purity, Shown};
use crate::interp::{Interp, MAX_SESSION_LEN, Types, stays};
use crate::parser::parse;
use crate::value::Value;
use std::collections::{BTreeSet, HashMap};
use std::rc::Rc;

/// The standard library, in Squire.
pub const PRELUDE: &str = include_str!("prelude.sq");

/// What an input gave.
#[derive(Debug, PartialEq)]
pub enum Outcome {
    /// It stops too soon: more lines could finish it.
    Incomplete,
    /// It ran, or failed to: the lines to show.
    Done(Vec<String>),
}

/// The globals' values and types before an input.
type Saved = (HashMap<Rc<str>, Value>, Rc<Types>);

pub struct Session {
    checker: Checker,
    pub(crate) interp: Interp,
    /// The globals, types and traits the prelude defined.
    prelude: BTreeSet<Rc<str>>,
    /// The last syntax or type error shown, for `:explain`.
    last_error: Option<(crate::diag::Kind, String)>,
}

impl Default for Session {
    fn default() -> Session {
        let (checker, checked) = Checker::new();
        let mut session = Session {
            checker,
            interp: Interp::default(),
            prelude: BTreeSet::new(),
            last_error: None,
        };
        session.interp.max_len = MAX_SESSION_LEN;
        let out = session.run(checked, true);
        assert!(
            out.iter().all(|line| !line.contains("error")),
            "the prelude failed: {out:?}"
        );
        session.prelude = session.checker.globals().keys().cloned().collect();
        session.prelude.extend(session.checker.types().keys().cloned());
        session.prelude.extend(session.checker.traits().keys().cloned());
        session
    }
}

const HELP: &[&str] = &[
    "Squire: statically typed, with types inferred where they can be.",
    "  let x = 1                       a name for a value (let x: Float = 1.0 gives its type)",
    "  var n = 0; n = 2; n += 1        a variable, which can change",
    "  fn add(a: Int, b: Int) -> Int { a + b }    a function; its last line is its result",
    "  fn first<T>(xs: List<T>) -> T { xs[0] }    a generic function",
    "  fn wait(s: Int, tries: Int = 3) { ... }    an optional parameter: wait(5), wait(5, tries: 1)",
    "  fn copy(from: Str, to: Str) { ... }    two of one type in a row: copy(from: a, to: b)",
    "  fn mid(a: Int, b: Int) -> Int symmetric(a, b) { ... }    unless they can be swapped: mid(1, 2)",
    "  fn half(n: Int) -> Int requires n % 2 == 0 ensures result * 2 == n { n / 2 }",
    "                                  what must be true of a call, and of what it gives;",
    "                                  ensures c.count > old(c.count) compares with before",
    "  fn(x) { x * 2 }                 a function value",
    "  fn Point.norm(self) -> Int { self.x + self.y }    a method: p.norm()",
    "  if c { ... } else { ... }   while c { ... }   for x in xs { ... }   0..10",
    "  \"Hello, {name}!\"                 code in a string (write {{ for a brace)",
    "  record Point { x: Int, y: Int }  Point { x: 1, y: 2 }  p.x  Point { x: 3, ..p }",
    "  class Counter { name: Str, var count: Int }    an object that can change:",
    "                                  c.count += 1 changes it for every name it has",
    "  fn Counter.new(name: Str) -> Counter { ... }    a static function: Counter.new(\"a\")",
    "                                  Counter(\"a\") calls Counter.new too",
    "  resource File { name: Str }     one owner; File.drop(self) runs when it is done:",
    "  fn File.drop(self) { ... }        at the end of the owner's block, or drop(f)",
    "  fn close(own f: File) { ... }   own takes a resource (f cannot be used after);",
    "                                  other parameters only lend it for the call",
    "  fn wrap<T>(own x: T) -> Option<T> { Some(x) }    a generic function takes one too, if",
    "                                  its code moves it once or only looks at it",
    "  take(x.f)   replace(x.f, v)     x.f's value, leaving None or an empty list there (or putting v)",
    "                                  x.f is a var, a field or an item, as in take(xs[i])",
    "  var ys = list(xs); ys.push(1)   any name can read a list (or Bytes, Map, Set), and one that",
    "                                  changes it needs a list of its own: a copy, or take(x.f)",
    "  enum Shape { Circle(Float), Empty }    a value that is one of its cases",
    "  Shape.Circle(1.0)   .Circle(1.0)    a case; its enum can be left out where the type is known",
    "  match s { .Circle(r) => r * r, .Empty => 0.0 }    must cover every case",
    "  enum Expr { Num(Int), Add { left: Expr, right: Expr } }    a case can have named fields",
    "  match e { .Num(n) => n, .Add { left, .. } => 0 }    a pattern names fields (records' too);",
    "                                  x: 0 matches one's value, and .. ignores the rest",
    "  let Point { x, y } = p          and for Point { x, .. } in ps take a record apart",
    "  Option<T>: Some(x) or None    Result<T, E>: Ok(x) or Err(e)",
    "  f()?                            in a function: the value in a Some or Ok,",
    "                                  or return the None or Err",
    "  let b: U8 = 0xff                sized integers: U8 U16 U32 U64 S8 S16 S32 (Int is 64 bits);",
    "                                  u8(x), int(x) and the like convert, overflow is an error",
    "  a & b  a | b  a ^ b  !a  a << n  a >> n    bits; a.wrapping_add(b) wraps around",
    "  let k = secret(x)               a number, Bool or Bytes that the time compiled code takes does not show:",
    "                                  a.wrapping_add(b)  a ^ b  a.equals(b)  a.less_than(b)  c.pick(yes: a, no: b),",
    "                                  and k.reveal() is the only way out. No if, index or + takes one",
    "  [0].repeat(n)   [a, b].repeat(n)    a list's items n times over: here, a list of n zeros",
    "  xs.push(x)  xs.push_all(ys)                     add one item, or a copy of each of another list's",
    "  var p = bytes(8)  p[0]  p.u16_be(2)  p.set_le(4, u32(x))    Bytes, for binary data",
    "  p.set_bytes(2, q)  p.push_bytes(q)              write Bytes over, or after, others",
    "  record Head le { kind: U16 at 0, id: Bytes at 2..8 }    where its fields are in Bytes (le or be):",
    "                                  Head.from_bytes(p, at)?  h.write_to(p, at)  h.to_bytes()  Head.size()",
    "  let v = s.u8x16_at(i)            16 bytes of a Str or Bytes at once: m = v.equals(b) or v.less_than(b)",
    "                                  says for which (m | n, m & n, !m, m.any_set()), and m.before_first() how far",
    "  'a'  '\\n'  for c in s { ... }  c.is_ascii_digit()    Char: one character (a code point)",
    "  s.byte_len()  s.byte_at(i)  s.byte_slice(start: i, end: j)  s.byte_find(t)    a Str's UTF-8 bytes (fast)",
    "  s.char_len()  s.char_at(i)  s.substring(start: i, end: j)  s.find(t)    its characters (walk it)",
    "  s.trim()  s.lines()  s.replace(from: a, to: b)  s.parse_int()  s.starts_with(t)  s.contains(t)",
    "  s.split_once(\"=\")  s.rsplit_once(\"/\")          Some((before, after)) of the first or last one, or None",
    "  s.strip_prefix(t)  s.strip_suffix(t)            Some(the rest), or None if s has no t there",
    "  s.repeat(n)  s.pad_start(n)  s.pad_end(n, fill: '.')  s.to_ascii_lowercase()  s.to_ascii_uppercase()",
    "  let b = StrBuilder(); b.push(s); b.push_char(c); b.to_str()    build a string in a loop",
    "  xs.iter().map(f).filter(g).sum()    an Iter: items one at a time, as a loop asks",
    "                                  (iter or rev on lists and ranges, (0..n).step_by(4), s.chars();",
    "                                  map filter take skip enumerate zip zip_bytes, then sum count",
    "                                  first find position any all reduce to_list)",
    "  fn evens(n: Int) -> Iter<Int> { for i in 0..n { if i % 2 == 0 { yield i } } }",
    "                                  a function making an Iter yields its items; a loop owns",
    "                                  each one, so a resource drops as its round ends",
    "  for await row in rows() { ... }    a loop over an Iter whose code can suspend",
    "  let t = start f(x)              a Task: f(x) runs beside this code, each time it waits, until t",
    "                                  drops: await t.result(), t.is_done(), await t.stop()",
    "  let (sender, items) = pipe(broken: e)    a Stream of what other code sends: await sender.send(x),",
    "                                  then sender.end(); dropped without that, it ends with Err(e)",
    "  await until(fn() { c })         waits until other code makes c true",
    "  await within(ns, fn() { ... })    Some(what that gives), or None if it takes longer: then it stops",
    "                                  where it waits (a file needs use squire:clock/Timer for this)",
    "  await first_of([f, g])          what the first one that is done gives; the others stop",
    "  defer { ... }                   runs as its function ends: by itself, by return or ?, or stopped",
    "  await finish(fn() { ... })      work that does not stop halfway: what stops it waits until it is done",
    "  let l = Lock.new(x); await l.hold(fn(x) { ... })    x is for one task at a time, also as it waits",
    "  var m = Map(); m[key] = 1; m[key] += 1; m.get(key); m.remove(key)    a Map, in the order keys went in",
    "                                  (m.len() m.contains_key(k) m.keys() m.values() m.copy();",
    "                                  Map.from(pairs); for (key, value) in m.iter() { ... })",
    "  var s = Set(); s.insert(x); s.contains(x); a.union(b)    a Set (remove iter intersection",
    "                                  difference is_subset; Set.from(xs.iter()))",
    "  trait Show { fn show(self) -> Str }    methods a type can have (a body is a default)",
    "  impl Show for Point { fn show(self) -> Str { ... } }    gives Point the trait",
    "  impl<T: Show> Show for List<T> { ... }    for every List whose items have Show",
    "  fn show_all<T: Show>(xs: List<T>) -> Str { ... }    T must have Show: x.show()",
    "  fn f<T: Hash>(x: T)             built-in traits, which a type has if all it holds does:",
    "                                  Eq (a == b), Hash (keys of a Map, items of a Set), Ord (a < b, sort)",
    "  test \"sums\" { assert_eq([1, 2].iter().sum(), 3) }    a unit test: runs here at once, and in a",
    "                                  file with squire test (builds leave it out)",
    "  types: Nil Bool Int U8..S32 Float Char Str Bytes U8x16 Mask16 Range List<T> Map<K, V> Set<T> Iter<T>",
    "         Option<T> Result<T, E> Secret<T> fn(T) -> U",
    "Redefine a function and every caller uses the new one; a global may change",
    "its type only while nothing else uses it.",
    "Built in:",
];

const COMMANDS: &[&str] = &[
    "Commands:",
    "  :help        this help",
    "  :defs        what you have defined, and their types",
    "  :show NAME   the source of a function",
    "  :type EXPR   the type of an expression, without running it (of a function: why it is not pure, too)",
    "  :explain     why the last error is one, and how to fix it (:explain CODE, :explain all)",
    "  :reset       forget your definitions",
];

impl Session {
    /// Evaluate `source`: Squire code, or a command (`:help`). If the code
    /// stops too soon, the answer is [`Outcome::Incomplete`], unless its last
    /// line is empty: then it runs anyway, for its error.
    pub fn eval(&mut self, source: &str) -> Outcome {
        let trimmed = source.trim();
        if let Some(command) = trimmed.strip_prefix(':') {
            return Outcome::Done(self.command(command));
        }
        let outcome = self.eval_code(source, trimmed);
        if let Outcome::Done(lines) = &outcome {
            for line in lines {
                if let Some(message) = line.strip_prefix("type error: ") {
                    self.last_error = Some((crate::diag::Kind::Type, message.into()));
                } else if let Some(message) = line.strip_prefix("syntax error: ") {
                    self.last_error = Some((crate::diag::Kind::Syntax, message.into()));
                }
            }
        }
        outcome
    }

    fn eval_code(&mut self, source: &str, trimmed: &str) -> Outcome {
        let multiline = trimmed.contains('\n');
        match self.checker.code(source, 1, None) {
            Err(refusal) if refusal.incomplete && !source.ends_with('\n') => Outcome::Incomplete,
            Err(refusal) if multiline => Outcome::Done(vec![refusal.message()]),
            Err(refusal) => {
                let first = &refusal.problems[0];
                let kind = if first.is_syntax { "syntax" } else { "type" };
                Outcome::Done(vec![format!("{kind} error: {}", first.message)])
            }
            Ok(checked) => Outcome::Done(self.run(checked, multiline)),
        }
    }

    /// Run a program just checked, for the lines to show. A program that
    /// stops with an error defines nothing: its globals' types and values
    /// go back to what they were (what it printed, and changes it made
    /// inside lists, stay).
    fn run(&mut self, checked: Checked, multiline: bool) -> Vec<String> {
        let Checked { block, mut shown } = checked;
        let program = &block;
        let saved_values = (
            self.interp.globals.borrow().clone(),
            self.interp.types.borrow().clone(),
        );
        // Nobody sees the prelude defined.
        if !self.prelude.is_empty() {
            self.add_purity(program, &mut shown);
        }
        self.interp.start();
        self.interp.hoist_globals(program);
        let mut out = Vec::new();
        for (stmt, shown) in program.stmts.iter().zip(shown) {
            let result = match &stmt.kind {
                StmtKind::Test(_, body) => self.interp.run_test(body).map(|()| Value::Nil),
                _ => self.interp.run_top(stmt),
            };
            // A resource made and not kept ends after it is shown.
            let made = matches!(&stmt.kind, StmtKind::Expr(expr) if !stays(expr));
            // What a statement shows counts against the output limit too.
            let shown = match (result, shown) {
                (Err(e), _) => Err(e.report(multiline)),
                (Ok(value), Shown::Value(ty)) => {
                    let printed = self.interp.print(&format!("{} : {ty}", value.repr()));
                    let dropped = self.interp.finish_value(made.then_some(value));
                    printed.and(dropped)
                }
                (Ok(_), Shown::Defined(defined)) => {
                    let lines: Vec<String> = defined
                        .iter()
                        .map(|(name, ty)| format!("{name} : {ty}"))
                        .collect();
                    self.interp.print(&lines.join("\n"))
                }
                (Ok(_), Shown::Test(name)) => self.interp.print(&format!("test {name:?} passed")),
                (Ok(_), Shown::Note(note)) => self.interp.print(&note),
                (Ok(value), Shown::Nothing) => self.interp.finish_value(made.then_some(value)),
            };
            out.append(&mut self.interp.output.borrow_mut());
            if let Err(e) = shown {
                self.forget_input(saved_values, e, &mut out);
                return out;
            }
        }
        // What the input started runs until all of it waits or is done.
        if let Err(e) = self.interp.run_started() {
            out.append(&mut self.interp.output.borrow_mut());
            self.forget_input(saved_values, e.report(multiline), &mut out);
            return out;
        }
        // Globals defined again drop what they held, once all is done.
        let dropped = self.interp.finish();
        out.append(&mut self.interp.output.borrow_mut());
        if let Err(e) = dropped {
            out.push(as_error(e));
        }
        // Tasks among that stop.
        if let Err(e) = self.interp.run_started() {
            out.append(&mut self.interp.output.borrow_mut());
            out.push(as_error(e.report(multiline)));
            self.interp.end_tasks();
            self.interp.free_locks();
        }
        out.append(&mut self.interp.output.borrow_mut());
        out
    }

    /// Put back the globals' values and types, as `saved`, after an input that
    /// failed with `error`. Work that goes on beside the code stops with it.
    fn forget_input(&mut self, (globals, types): Saved, error: String, out: &mut Vec<String>) {
        out.push(as_error(error));
        self.interp.end_tasks();
        self.interp.free_locks();
        // Resources the failed input put in globals go with it.
        let doomed: Vec<Value> = self
            .interp
            .globals
            .borrow()
            .iter()
            .filter(|(name, value)| {
                value.resource_ptr().is_some()
                    && globals.get(*name).and_then(Value::resource_ptr) != value.resource_ptr()
            })
            .map(|(_, value)| value.clone())
            .collect();
        self.checker.undo();
        self.interp.globals.replace(globals);
        self.interp.types.replace(types);
        self.interp.start();
        doomed.into_iter().for_each(|old| self.interp.retire(old));
        let dropped = self.interp.finish();
        out.append(&mut self.interp.output.borrow_mut());
        if let Err(e) = dropped {
            out.push(as_error(e));
        }
    }

    /// A global's value, for tests.
    #[cfg(test)]
    pub fn global(&self, name: &str) -> Option<Value> {
        self.interp.globals.borrow().get(name).cloned()
    }

    fn command(&mut self, command: &str) -> Vec<String> {
        let (name, arg) = command.split_once(char::is_whitespace).unwrap_or((command, ""));
        let arg = arg.trim();
        match name {
            "help" => HELP
                .iter()
                .map(|line| line.to_string())
                .chain(
                    BUILTINS
                        .iter()
                        .filter(|b| !is_internal(b.name))
                        .map(|b| format!("  {}", b.doc)),
                )
                .chain(COMMANDS.iter().map(|line| line.to_string()))
                .collect(),
            "defs" => {
                let mut lines: Vec<String> = self
                    .checker
                    .globals()
                    .iter()
                    .filter(|(name, _)| !self.prelude.contains(*name))
                    .map(|(name, global)| match global.kind {
                        Kind::Fn => format!(
                            "{name} : {}, {}",
                            global.scheme,
                            self.checker.purity(name).brief()
                        ),
                        _ => format!("{name} : {}", global.scheme),
                    })
                    .collect();
                let types = self.checker.types().iter();
                lines.extend(
                    types
                        .filter(|(name, _)| !self.prelude.contains(*name))
                        .map(|(name, info)| {
                            let kind = match info.body {
                                Body::Record(_) if info.resource => "resource",
                                Body::Record(_) if info.class => "class",
                                Body::Record(_) => "record",
                                Body::Enum(_) => "enum",
                                Body::Refined(_) => "type",
                            };
                            format!("{kind} {name}")
                        }),
                );
                let traits = self.checker.traits().keys();
                lines.extend(
                    traits
                        .filter(|name| !self.prelude.contains(*name))
                        .map(|name| format!("trait {name}")),
                );
                lines.extend(self.checker.impls().map(|title| format!("impl {title}")));
                if lines.is_empty() {
                    lines.push("nothing defined yet".into());
                }
                // Not what only its own code calls.
                let names = self.prelude.iter().map(|name| &**name);
                let prelude: Vec<&str> = names.filter(|name| !name.starts_with("__")).collect();
                lines.push(format!("and the prelude's: {}", prelude.join(", ")));
                lines
            }
            "show" if !arg.is_empty() => {
                if let Some(b) = BUILTINS.iter().find(|b| b.name == arg) {
                    return vec![format!("{} (built in)", b.doc)];
                }
                if let Some(source) = self.checker.traits().get(arg) {
                    return source.lines().map(String::from).collect();
                }
                if let Some(info) = self.checker.type_info(arg) {
                    return info.source.lines().map(String::from).collect();
                }
                match (
                    self.checker.globals().get(arg),
                    self.interp.globals.borrow().get(arg),
                ) {
                    (Some(global), Some(Value::Fn(f))) if global.kind == Kind::Fn => {
                        f.def.source.lines().map(String::from).collect()
                    }
                    (Some(global), Some(value)) => {
                        let keyword = if global.kind == Kind::Var { "var" } else { "let" };
                        vec![format!("{keyword} {arg}: {} = {}", global.scheme, value.repr())]
                    }
                    (Some(global), None) => vec![format!("{arg} : {} has no value", global.scheme)],
                    (None, _) => vec![format!("{arg} is not defined")],
                }
            }
            "type" if self.is_fn(arg) => {
                let purity = self.checker.purity(arg);
                let why = match &purity {
                    Purity::Not(why) => format!(": it {why}"),
                    _ => String::new(),
                };
                let scheme = &self.checker.globals()[arg].scheme;
                vec![format!("{scheme}, {}{why}", purity.brief())]
            }
            "type" if !arg.is_empty() => match parse(arg) {
                Ok(block) => match &block.stmts[..] {
                    [stmt] => match &stmt.kind {
                        StmtKind::Expr(_) => match self.checker.type_of(arg) {
                            Ok(ty) => vec![ty],
                            Err(e) => vec![format!("type error: {}", e.message)],
                        },
                        _ => vec![":type takes an expression".into()],
                    },
                    _ => vec![":type takes one expression".into()],
                },
                Err(e) => vec![format!("syntax error: {}", e.message)],
            },
            "explain" => {
                use crate::diag;
                let code = match (arg, &self.last_error) {
                    ("all", _) => {
                        let codes = diag::codes().iter();
                        return codes
                            .map(|(name, title)| format!("  {name:<18} {title}"))
                            .collect();
                    }
                    ("", Some((kind, message))) => diag::classify(*kind, message),
                    ("", None) => {
                        return vec![
                            "no error to explain yet: :explain CODE explains one (:explain all lists them)"
                                .into(),
                        ];
                    }
                    (name, _) => name,
                };
                match crate::front::explain(code) {
                    Some(text) => text.lines().map(String::from).collect(),
                    None => vec![format!("no code named {code}: :explain all lists them")],
                }
            }
            "reset" => {
                self.interp.start();
                let dropped = self.interp.drop_globals();
                let stopped = self.interp.run_started().map_err(|e| e.report(false));
                let mut out = self.interp.output.take();
                out.extend([dropped, stopped].into_iter().filter_map(Result::err));
                *self = Session::default();
                out.push("forgot your definitions".into());
                out
            }
            _ => vec![format!("unknown command :{command} (try :help)")],
        }
    }

    /// The type of each function `program` defines or names, with whether it
    /// is pure: `fn(Int) -> Int, pure`.
    fn add_purity(&self, program: &Block, shown: &mut [Shown]) {
        for (stmt, shown) in program.stmts.iter().zip(shown) {
            let (name, ty) = match (&stmt.kind, shown) {
                (StmtKind::Fn(_), Shown::Defined(defined)) => {
                    let (name, ty) = &mut defined[0];
                    (&*name, ty)
                }
                (StmtKind::Expr(expr), Shown::Value(ty)) => match &expr.node {
                    Expr::Var(name) if self.is_fn(name) => (name, ty),
                    _ => continue,
                },
                _ => continue,
            };
            let purity = self.checker.purity(name);
            ty.push_str(", ");
            ty.push_str(purity.brief());
        }
    }

    /// Whether the global `name` is a function defined with `fn`.
    fn is_fn(&self, name: &str) -> bool {
        self.checker
            .globals()
            .get(name)
            .is_some_and(|global| global.kind == Kind::Fn)
    }
}

/// `e` as an error line: `error: ...`.
fn as_error(e: String) -> String {
    if e.starts_with("error: ") {
        e
    } else {
        format!("error: {e}")
    }
}
