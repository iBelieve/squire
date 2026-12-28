//! Which functions are pure, as the REPL shows it: `lang/parser/purity.sq` works it
//! out.

use crate::ast::StmtKind;
use crate::session::{Outcome, Session};

/// A session with `source` in it.
fn session(source: &str) -> Session {
    let mut session = Session::default();
    let Outcome::Done(lines) = session.eval(source) else {
        panic!("incomplete: {source}");
    };
    assert!(!lines.iter().any(|l| l.contains("error")), "{lines:?}\n{source}");
    session
}

/// What `:type` says of `name`, without its type.
fn pure(session: &mut Session, name: &str) -> String {
    let Outcome::Done(lines) = session.eval(&format!(":type {name}")) else {
        panic!("a command is complete");
    };
    let at = lines[0].find(", pure").or_else(|| lines[0].find(", not pure"));
    format!("{name} is {}", &lines[0][at.expect("its purity") + 2..])
}

/// Check what is said of `f` in each `(source, ...)`: what comes after
/// "f is ".
fn says(cases: &[(&str, &str)]) {
    let mut wrong = Vec::new();
    for (source, want) in cases {
        let got = pure(&mut session(source), "f");
        if got != format!("f is {want}") {
            wrong.push(format!("{source}\n  got  {got}\n  want f is {want}"));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n\n"));
}

const COUNTER: &str = "class Counter { var n: Int }
fn Counter.bump(self) -> Nil { self.n += 1 }
";

#[test]
fn code_that_only_works_out_its_result_is_pure() {
    says(&[
        ("fn f(a: Int) -> Int { a * 2 + 1 }", "pure"),
        // It may fail, and read what can change.
        ("fn f(a: Int) -> Int { assert(a > 0, \"no\"); 10 / a }", "pure"),
        ("var n = 0\nfn f() -> Int { n }", "pure"),
        (
            "fn f(n: Int) -> Int { if n < 2 { n } else { f(n - 1) + f(n - 2) } }",
            "pure",
        ),
        // What it changes, it made.
        (
            "fn f(n: Int) -> List<Int> { var out = []; for i in 0..n { out.push(i) }; out }",
            "pure",
        ),
        (
            "fn f(s: Str) -> Str { let b = StrBuilder(); b.push(s); b.push(s); b.to_str() }",
            "pure",
        ),
        (
            "fn f(xs: List<Str>) -> Int { var m = Map(); for x in xs { m[x] = 1; m[x] += 1; m.insert(x, 3) }; m.len() }",
            "pure",
        ),
        (
            "fn f(xs: List<Int>) -> List<Int> { var ys = list(xs); ys.push(1); ys.sort() }",
            "pure",
        ),
        (
            "fn f(xs: List<Int>) -> Int { xs.iter().map(fn(x) { x * 2 }).filter(fn(x) { x > 2 }).sum() }",
            "pure",
        ),
        (
            "fn f(xs: List<Int>) -> Int { var n = 0; let add = fn(x) { n += x }; for x in xs { add(x) }; n }",
            "pure",
        ),
        (
            "fn f(b: Bytes) -> Bytes { var c = bytes(b); c[0] = 1; c }",
            "pure",
        ),
        // A list it owns is its own to change.
        ("fn f(own xs: List<Int>) -> List<Int> { xs.push(1); xs }", "pure"),
        ("fn f() -> Int { let _g = fn(x: Int) { print(x); 1 }; 2 }", "pure"),
    ]);
}

#[test]
fn code_that_does_more_is_not() {
    says(&[
        ("fn f() -> Nil { print(1) }", "not pure: it prints"),
        (
            "fn a() -> Nil { print(1) }\nfn b() -> Nil { a() }\nfn f() -> Int { b(); 1 }",
            "not pure: it calls b, which calls a, which prints",
        ),
        ("var n = 0\nfn f() -> Nil { n += 1 }", "not pure: it changes n"),
        (
            "var xs = [1]\nfn f() -> Nil { xs.push(1) }",
            "not pure: it changes xs",
        ),
        (
            "fn f() -> Nil { await yield_now() }",
            "not pure: it lets other tasks run",
        ),
        (
            "fn f(xs: List<Int>) -> Int { xs.iter().map(print).count() }",
            "not pure: it calls a function, which prints",
        ),
    ]);
}

#[test]
fn changes_to_what_it_is_given_count() {
    let counter = |rest: &str| -> &'static str { format!("{COUNTER}{rest}").leak() };
    says(&[
        (
            counter("fn f(c: Counter) -> Nil { c.n = 1 }"),
            "not pure: it changes c",
        ),
        (
            counter("fn f(c: Counter) -> Nil { c.bump() }"),
            "not pure: it calls Counter.bump, which changes self",
        ),
        (
            counter("fn f() -> Int { let c = Counter { n: 0 }; c.bump(); c.n }"),
            "pure",
        ),
        // Through other names, lists, records and calls.
        (
            counter("fn f(cs: List<Counter>) -> Nil { for c in cs { c.bump() } }"),
            "not pure: it calls Counter.bump, which changes self",
        ),
        (
            counter("fn f(c: Counter) -> Nil { var cs = []; cs.push(c); cs[0].n = 2 }"),
            "not pure: it changes cs",
        ),
        (
            counter(
                "record Pair { a: Counter, b: Int }\nfn f(c: Counter) -> Nil { let p = Pair { a: c, b: 1 }; p.a.n = 2 }",
            ),
            "not pure: it changes p",
        ),
        (
            counter("fn id(c: Counter) -> Counter { c }\nfn f(c: Counter) -> Nil { id(c).n = 1 }"),
            "not pure: it changes something it did not make",
        ),
        (
            counter("fn f(c: Counter) -> Nil { var m = Map(); m.insert(1, c); m[1].n = 1 }"),
            "not pure: it changes m",
        ),
        (
            counter("fn f(c: Counter) -> Nil { let g = fn() { c.n += 1 }; g() }"),
            "not pure: it changes c",
        ),
        // What a return gives, when a contract looks at it first.
        (
            counter(
                "fn id(c: Counter) -> Counter ensures result.n == old(c.n) { if c.n > 0 { return c }; Counter { n: c.n } }\nfn f(c: Counter) -> Nil { id(c).n = 1 }",
            ),
            "not pure: it changes something it did not make",
        ),
        (
            counter(
                "fn f(c: Counter) -> Counter ensures result.n > 0 { let d = Counter { n: 1 }; if c.n > 0 { return d }; d.bump(); d }",
            ),
            "pure",
        ),
        // A new one put in what it made is not the one it was given.
        (
            counter("fn f(c: Counter) -> Int { let cs = [Counter { n: c.n }]; cs[0].n = 2; cs[0].n }"),
            "pure",
        ),
        // The items of a group are not the group.
        (
            "record P { k: Int, tags: List<Str> }\nfn f(ps: List<P>) -> Int { var g = Map(); for p in ps { if !g.contains_key(p.k) { g[p.k] = [] }; g[p.k].push(p.k) }; g.len() }",
            "pure",
        ),
    ]);
}

#[test]
fn reading_a_stream_counts_and_writing_one_may_not() {
    says(&[
        (
            "fn f(n: Int) -> Stream<Int, Str> { for i in 0..n { yield i } }",
            "pure",
        ),
        (
            "fn f() -> Stream<Int, Str> { print(1); yield 1 }",
            "not pure: it prints",
        ),
        (
            "fn f(s: Stream<Int, Str>) -> Nil { while let Some(_) = await s.next() { } }",
            "not pure: it calls Stream.next, which runs what writes the Stream",
        ),
        // The loop owns the Stream, and drops it.
        (
            "fn count(n: Int) -> Stream<Int, Str> { for i in 0..n { yield i } }\nfn f() -> Int { var n = 0; for await _ in count(3) { n += 1 }; n }",
            "not pure: it calls Stream.drop, which ends what writes the Stream",
        ),
        (
            "fn f(own s: Stream<Int, Str>) -> Int { 1 }",
            "not pure: it calls Stream.drop, which ends what writes the Stream",
        ),
    ]);
}

#[test]
fn what_a_returned_closure_gives_back_counts() {
    let counter = |rest: &str| -> &'static str { format!("{COUNTER}{rest}").leak() };
    says(&[
        (
            counter(
                "fn mk(a: Counter) -> fn() -> Counter { fn() { a } }\nfn f(a: Counter) -> Nil { mk(a)().n = 1 }",
            ),
            "not pure: it changes something it did not make",
        ),
        (
            counter(
                "fn mk(own xs: List<Counter>) -> fn() -> Counter { fn() { xs[0] } }\nfn f(a: Counter) -> Nil { mk([a])().n = 1 }",
            ),
            "not pure: it changes something it did not make",
        ),
    ]);
}

#[test]
fn a_type_parameter_can_be_anything() {
    let counter = |rest: &str| -> &'static str { format!("{COUNTER}{rest}").leak() };
    const RUNNER: &str = "trait Runner { fn go(self) -> Nil }
record B { press: fn() -> Nil }
impl Runner for B { fn go(self) -> Nil { let g = self.press; g() } }
";
    let runner = |rest: &str| -> &'static str { format!("{RUNNER}{rest}").leak() };
    const HAS: &str = "trait Has { fn k(self) -> Counter }
record H { c: Counter }
impl Has for H { fn k(self) -> Counter { self.c } }
fn t<T: Has>(x: T) -> Nil { x.k().n = 7 }
";
    let has = |rest: &str| counter(&format!("{HAS}{rest}"));
    says(&[
        (
            runner("fn f<T: Runner>(x: T) -> Nil { x.go() }"),
            "pure if its arguments are",
        ),
        (
            runner(
                "fn g<T: Runner>(x: T) -> Nil { x.go() }\nfn f() -> Nil { g(B { press: fn() { print(1) } }) }",
            ),
            "not pure: it prints",
        ),
        (
            has("fn f(h: H) -> Nil { t(h) }"),
            "not pure: it calls t, which changes something it did not make",
        ),
        (
            has("fn f<T: Has>(x: T) -> Nil { x.k().n = 7 }"),
            "not pure: it changes something it did not make",
        ),
        (
            counter(
                "fn g<T>(x: T, g: fn(T) -> Counter) -> Nil { (await g(x)).n = 1 }\nfn id(c: Counter) -> Counter { c }\nfn f(c: Counter) -> Nil { g(c, id) }",
            ),
            "not pure: it calls g, which changes something it did not make",
        ),
        // It ends what it is given for good, which can have a drop.
        (
            "fn f<T>(own x: T) -> Nil { drop(x) }",
            "pure if its arguments are",
        ),
        // Its caller has nothing to do with that, but for what it made.
        (
            "fn eat<T>(own x: T) -> Nil { drop(x) }\nfn f(n: Int) -> Nil { eat(n) }",
            "pure",
        ),
        (
            "resource R { n: Int }\nfn R.drop(self) { print(self.n) }\nfn eat<T>(own x: T) -> Nil { drop(x) }\nfn f() -> Nil { eat(R { n: 1 }) }",
            "not pure: it calls R.drop, which prints",
        ),
    ]);
}

#[test]
fn an_iter_it_is_passed_runs_as_it_is_read() {
    says(&[
        (
            "fn f(xs: Iter<Int>) -> Int { var n = 0; for await x in xs { n += x }; n }",
            "pure if its arguments are",
        ),
        (
            "fn f(xs: Iter<Int>) -> Int { await xs.sum() }",
            "pure if its arguments are",
        ),
        // It reads one through another.
        (
            "fn g(xs: Iter<Int>) -> Int { await xs.sum() }\nfn f(xs: Iter<Int>) -> Int { await g(xs.map(fn(x) { x + 1 })) }",
            "pure if its arguments are",
        ),
        // Making the Iter counts what it does.
        (
            "fn pr() -> Iter<Int> { print(1); yield 1 }\nfn f() -> Int { pr().sum() }",
            "not pure: it calls pr, which prints",
        ),
        // Nothing runs to read a list's.
        ("fn f<T>(xs: List<T>) -> Int { xs.iter().count() }", "pure"),
        ("fn f(gs: List<fn() -> Int>) -> Int { gs.iter().count() }", "pure"),
        // The loop ends each resource.
        (
            "resource R { n: Int }\nfn R.drop(self) { print(self.n) }\nfn f(rs: Iter<R>) -> Int { var n = 0; for await r in rs { n += r.n }; n }",
            "not pure: it calls R.drop, which prints",
        ),
    ]);
}

#[test]
fn what_a_closure_is_given_runs_no_code() {
    let counter = |code: &str| format!("{COUNTER}{code}");
    says(&[
        // A plain value can neither run code nor change where others see it.
        (
            "fn f(rows: List<List<Int>>) -> List<List<Int>> { rows.iter().map(fn(row) { row }).to_list() }",
            "pure",
        ),
        // Not when another function gives it back either.
        (
            "fn g(row: List<Int>) -> List<(Int, Int)> { row.iter().enumerate().map(fn(n) { n }).to_list() }\nfn f(rows: List<List<Int>>) -> Int { rows.iter().map(g).to_list().len() }",
            "pure",
        ),
        // Nor once it is kept in an object that changes.
        (
            "class Box { var items: List<List<Int>>, var n: Int }\nfn Box.add(self, rows: List<List<Int>>) -> Nil { self.items = rows.iter().map(fn(r) { r }).to_list(); self.n += 1 }\nfn f(rows: List<List<Int>>) -> Int { let b = Box { items: [], n: 0 }; b.add(rows); b.add(rows); b.n }",
            "pure",
        ),
        // An object it is given runs no code as it is read...
        (
            &counter("fn f(cs: List<Counter>) -> Int { cs.iter().map(fn(c) { c.n }).to_list().len() }"),
            "pure",
        ),
        // ...but is not the closure's to change.
        (
            &counter(
                "fn f(cs: List<Counter>) -> Int { cs.iter().map(fn(c) { c.bump(); c.n }).to_list().len() }",
            ),
            "not pure: it calls Counter.bump, which changes self",
        ),
        (
            &counter(
                "fn f(cs: List<Counter>) -> Nil { let firsts = cs.iter().map(fn(c) { c }).to_list(); firsts[0].bump() }",
            ),
            "not pure: it calls Counter.bump, which changes self",
        ),
        (
            &counter(
                "fn g(cs: List<Counter>) -> List<Counter> { cs.iter().map(fn(c) { c }).to_list() }\nfn f(cs: List<Counter>) -> Nil { g(cs)[0].bump() }",
            ),
            "not pure: it calls Counter.bump, which changes self",
        ),
    ]);
}

#[test]
fn an_impl_can_come_before_its_trait() {
    let mut session = session(
        "record P { x: Int }\ntrait T { fn a(self) -> Int }\nimpl T for P { fn a(self) -> Int { 2 } }\nfn f(p: P) -> Int { p.a() }",
    );
    assert_eq!(pure(&mut session, "f"), "f is pure");
    session.eval("impl T for P { }\ntrait T { fn a(self) -> Int { print(1); 1 } }");
    assert_eq!(
        pure(&mut session, "f"),
        "f is not pure: it calls P.a, which prints"
    );
}

#[test]
fn functions_it_is_passed_decide() {
    says(&[
        (
            "fn f(g: fn(Int) -> Int) -> Int { await g(1) }",
            "pure if its arguments are",
        ),
        (
            "fn a(g: fn(Int) -> Int) -> Int { await g(1) }\nfn f() -> Int { a(fn(x) { x + 1 }) }",
            "pure",
        ),
        (
            "fn a(g: fn(Int) -> Int) -> Int { await g(1) }\nfn f() -> Int { a(fn(x) { print(x); x }) }",
            "not pure: it prints",
        ),
        (
            "fn a(g: fn(Int) -> Int) -> Int { await g(1) }\nfn b(x: Int) -> Int { x }\nfn f() -> Int { a(b) }",
            "pure",
        ),
        (
            "fn a(g: fn(Int) -> Int) -> Int { await g(1) }\nfn b(x: Int) -> Int { print(x); x }\nfn f() -> Int { a(b) }",
            "not pure: it calls b, which prints",
        ),
        (
            "fn mk(g: fn() -> Nil) -> fn() -> Nil { fn() { await g() } }\nfn f(g: fn() -> Nil) -> Nil { await mk(g)() }",
            "pure if its arguments are",
        ),
        // One made by a function that is itself passed on.
        (
            "fn make() -> fn() -> Nil { fn() { print(1) } }\nfn run(m: fn() -> fn() -> Nil) -> Nil { let g = await m(); await g() }\nfn f() -> Nil { run(make) }",
            "not pure: it calls a function, which prints",
        ),
        // One kept in an object, and called by its method.
        (
            "class Button { var press: fn() -> Nil }\nfn Button.click(self) -> Nil { let g = self.press; g() }\nfn f() -> Nil { let b = Button { press: fn() { } }; b.press = fn() { print(1) }; b.click() }",
            "not pure: it prints",
        ),
        // Functions made elsewhere.
        (
            "fn make() -> fn() -> Int { fn() { 1 } }\nfn f() -> Int { make()() }",
            "pure",
        ),
        (
            "fn make() -> fn() -> Nil { fn() { print(1) } }\nfn f() -> Nil { make()() }",
            "not pure: it calls a function, which prints",
        ),
        (
            "fn wrap(g: fn() -> Int) -> fn() -> Int { fn() { await g() } }\nfn f(h: fn() -> Int) -> Int { await wrap(h)() }",
            "pure if its arguments are",
        ),
    ]);
}

#[test]
fn traits_and_drops_count() {
    let shout = "trait Shout {
    fn shout(self) -> Int
    fn twice(self) -> Int { self.shout() + self.shout() } }
record A { x: Int }
record B { x: Int }
impl Shout for A { fn shout(self) -> Int { self.x } }
fn f<T: Shout>(x: T) -> Int { x.twice() }
";
    says(&[
        (shout, "pure"),
        // Any type can come.
        (
            format!("{shout}impl Shout for B {{ fn shout(self) -> Int {{ print(1); 1 }} }}").leak(),
            "not pure: it calls A.twice, which calls B.shout, which prints",
        ),
        // A resource's drop runs at the end of its owner.
        (
            "resource File { n: Int }\nfn File.drop(self) { print(self.n) }\nfn f() -> Int { let a = File { n: 1 }; a.n }",
            "not pure: it calls File.drop, which prints",
        ),
        (
            "resource File { n: Int }\nfn File.drop(self) { print(self.n) }\nfn f(own a: File) -> Int { a.n }",
            "not pure: it calls File.drop, which prints",
        ),
        (
            "resource File { n: Int }\nfn File.drop(self) { print(self.n) }\nfn f(a: File) -> Int { a.n }",
            "pure",
        ),
    ]);
}

#[test]
fn defining_a_function_again_changes_its_callers() {
    let mut session = session("fn a() -> Int { 1 }\nfn f() -> Int { a() }");
    assert_eq!(pure(&mut session, "f"), "f is pure");
    session.eval("fn a() -> Int { print(1); 1 }");
    assert_eq!(pure(&mut session, "f"), "f is not pure: it calls a, which prints");
    // An input that fails defines nothing.
    session.eval("fn a() -> Int { 1 }\n1 / 0");
    assert_eq!(pure(&mut session, "f"), "f is not pure: it calls a, which prints");
}

#[test]
fn the_repl_shows_it_after_the_type() {
    let mut session = session("var n = 0");
    let mut says = |input: &str| match session.eval(input) {
        Outcome::Done(lines) => lines[0].clone(),
        Outcome::Incomplete => panic!("incomplete: {input}"),
    };
    assert_eq!(
        says("fn twice(x: Int) -> Int { x * 2 }"),
        "twice : fn(Int) -> Int, pure"
    );
    assert_eq!(says("fn count() -> Nil { n += 1 }"), "count : fn(), not pure");
    assert_eq!(
        says("fn run(g: fn(Int) -> Int) -> Int { await g(n) }"),
        "run : fn(fn(Int) -> Int) -> Int, pure if its arguments are"
    );
    assert_eq!(
        says("fn wait() -> Nil { await yield_now() }"),
        "wait : fn(), suspends, not pure"
    );
    assert_eq!(says("twice"), "fn twice(x) : fn(Int) -> Int, pure");
    assert_eq!(says(":type twice"), "fn(Int) -> Int, pure");
    assert_eq!(says(":type count"), "fn(), not pure: it changes n");
    assert_eq!(says(":defs"), "count : fn(), not pure");
    // Only a function defined with `fn` has it.
    assert_eq!(says("let f = fn(x: Int) { x }"), "f : fn(Int) -> Int");
}

/// Which functions of the prelude are not pure: a change to it, or to
/// `lang/parser/purity.sq`, shows here.
#[test]
fn the_prelude() {
    let mut session = session("1");
    let block = crate::parser::parse(crate::session::PRELUDE).unwrap();
    let mut found = Vec::new();
    for stmt in &block.stmts {
        // A function with a comptime parameter is checked in its copies, so
        // `:type` says only its signature.
        if let StmtKind::Fn(def) = &stmt.kind
            && !def.source.contains("<comptime ")
        {
            let line = pure(&mut session, def.name.as_ref().unwrap());
            if !line.ends_with("is pure") {
                found.push(line);
            }
        }
    }
    let want = "\
List.sort_by is pure if its arguments are
Iter.map is pure if its arguments are
Iter.filter is pure if its arguments are
Iter.flatten is pure if its arguments are
Iter.take is pure if its arguments are
Iter.skip is pure if its arguments are
Iter.chunks is pure if its arguments are
Iter.enumerate is pure if its arguments are
Iter.zip is pure if its arguments are
Iter.zip_bytes is pure if its arguments are
Iter.reduce is pure if its arguments are
Iter.sum is pure if its arguments are
Iter.count is pure if its arguments are
Iter.find is pure if its arguments are
Iter.position is pure if its arguments are
Iter.first is pure if its arguments are
Iter.any is pure if its arguments are
Iter.all is pure if its arguments are
Iter.to_list is pure if its arguments are
Set.from is pure if its arguments are
Set.insert is not pure: it calls Set.add, which changes self
Set.add is not pure: it changes self
Set.remove is not pure: it calls Set.leave_out, which changes self
Set.leave_out is not pure: it changes self
Set.pack is not pure: it changes self
Set.clear is not pure: it changes self
Set.place is not pure: it changes self
Set.rebuild is not pure: it changes self
Map.from is pure if its arguments are
Map.insert is not pure: it calls Set.add, which changes self
Map.remove is not pure: it calls Set.leave_out, which changes self
Map.pack is not pure: it changes self
Map.clear is not pure: it calls Set.clear, which changes self
Lock.hold is not pure: it calls __finish
finish is not pure: it calls __finish
first_of is not pure: it calls __stop_others
__wait is not pure: it lets other tasks run
__limit_cleanup is not pure: it calls __cleanup_limit
Task.result is not pure: it calls Task.done, which lets other tasks run
Task.stop is not pure: it calls __end
Task.done is not pure: it lets other tasks run
Task.drop is not pure: it calls __end
Stream.next is not pure: it runs what writes the Stream
Stream.drop is not pure: it ends what writes the Stream
pipe is not pure: it calls PipeReader.items, which lets other tasks run
PipeReader.items is not pure: it lets other tasks run
PipeReader.drop is not pure: it changes self
Sender.send is not pure: it lets other tasks run
Sender.end is not pure: it changes self
Sender.drop is not pure: it changes self
Option.map is pure if its arguments are
Option.and_then is pure if its arguments are
Option.ok_or is pure if its arguments are
Option.expect is pure if its arguments are
Result.expect is pure if its arguments are
Result.ok is pure if its arguments are
Result.map is pure if its arguments are
Result.map_err is pure if its arguments are
Result.and_then is pure if its arguments are
StrBuilder.push is not pure: it changes self
StrBuilder.push_char is not pure: it changes self";
    assert_eq!(found.join("\n"), want);
}
