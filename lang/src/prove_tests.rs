//! What the prover finds, and that it finds nothing that is not so: what it
//! proves of made-up programs, whose contracts are often wrong, never fails
//! in the interpreter, which checks every contract.

use crate::check::{Body, Checker};
use crate::front::wire::{Findings, Outcome, OutcomeInPart, Shown};
use crate::types::Ty;

/// The checks of `source`, each as `squire prove` shows it, or its error.
fn try_checks(source: &str) -> Result<Vec<(String, Outcome)>, String> {
    let all = try_shown(source)?;
    Ok(all.into_iter().map(|shown| (shown.what, shown.outcome)).collect())
}

fn try_shown(source: &str) -> Result<Vec<Shown>, String> {
    Ok(proofs(source)?.contracts)
}

/// Each contract in `source`, and each check of an index or a number.
fn proofs(source: &str) -> Result<Findings, String> {
    let (mut checker, prelude) = Checker::new();
    let program = checker
        .code(source, 1, None)
        .map_err(|refusal| refusal.message())?
        .block;
    let blocks = [prelude.block, program];
    crate::comptime::build(&mut checker, &[&blocks[0], &blocks[1]], None).map_err(|e| e.to_string())?;
    crate::compile::prove(&checker, &[], true)
}

fn in_part(right: i64, all: i64) -> Outcome {
    Outcome::InPart(OutcomeInPart { right, all })
}

/// Fail unless the checks of `source` are `proved` and `checked`.
#[track_caller]
fn finds(source: &str, proved: &[&str], checked: &[&str]) {
    let found = try_checks(source).unwrap_or_else(|e| panic!("{e}\n{source}"));
    let of = |outcome: Outcome| -> Vec<&str> {
        let those = found.iter().filter(|(_, o)| *o == outcome);
        those.map(|(what, _)| what.as_str()).collect()
    };
    assert_eq!(of(Outcome::Proved), proved, "proved, of\n{source}");
    let some = found
        .iter()
        .filter(|(_, o)| matches!(o, Outcome::Checked | Outcome::InPart(_)));
    let some: Vec<&str> = some.map(|(what, _)| what.as_str()).collect();
    assert_eq!(some, checked, "checked, of\n{source}");
}

/// The mistakes in `source`, each with its line.
fn mistakes(source: &str) -> Vec<(u32, String)> {
    let found = crate::diag::check_program(source);
    let all = found.iter().map(|d| {
        assert_eq!(d.code, "never-true", "{d:?}, of\n{source}");
        (d.line, d.message.clone())
    });
    all.collect()
}

/// Fail unless `source` stops at the contract `what`, compiled too, which is
/// so checked still.
#[track_caller]
fn fails(source: &str, what: &str) {
    let found = try_checks(source).unwrap_or_else(|e| panic!("{e}\n{source}"));
    let (_, error) = crate::compile::tests::agree(source);
    let error = error.unwrap_or_else(|| panic!("it does not fail:\n{source}"));
    assert!(error.contains(what), "{error}");
    let proved = |(shown, outcome): &(String, Outcome)| shown == what && *outcome == Outcome::Proved;
    assert!(!found.iter().any(proved), "{what} is proved, of\n{source}");
}

/// A name for nothing is of any type.
#[test]
fn nothing_is_kept_by_the_name_for_nothing() {
    let source = "fn many(n: Int) -> List<Int> { [n] }
fn maybe(n: Int) -> Option<Int> { if n > 3 { Some(n) } else { None } }
fn both(n: Int) {
    let _ = many(n)
    if n > 2 {
        let _ = maybe(n)
    }
}
both(3)";
    finds(source, &[], &[]);
}

#[test]
fn where_a_check_is() {
    let source = "fn twice(n: Int) -> Int {
    n * 2
}
record Span { size: Int } where size >= 0
let span = Span { size: twice(3) }
span.size";
    let shown = try_shown(source).expect("it checks");
    let lines: Vec<u32> = shown.iter().map(|shown| shown.at.line).collect();
    assert_eq!(lines, [5], "not the line of the function it calls");
}

/// The programs in `proved`, each a piece of code from our file systems, cut
/// down: all their contracts are true, and the prover finds them all.
#[test]
fn programs_it_proves_whole() {
    let folder = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/proved");
    let mut count = 0;
    for entry in std::fs::read_dir(folder).expect("the programs") {
        let source = std::fs::read_to_string(entry.expect("a program").path()).expect("its text");
        let found = try_checks(&source).unwrap_or_else(|e| panic!("{e}\n{source}"));
        assert!(!found.is_empty());
        for (what, outcome) in found {
            assert_eq!(outcome, Outcome::Proved, "{what}, of\n{source}");
        }
        let (_, error) = crate::compile::tests::agree(&source);
        assert_eq!(error, None, "of\n{source}");
        count += 1;
    }
    assert!(count > 5, "{count} programs");
}

#[test]
fn taking_an_item() {
    let holds = "fn within(i: Int, n: Int) -> Int requires i < n { i }\n";
    // The index was right, but only once the new value is there.
    finds(
        &format!(
            "{holds}fn f(own xs: List<Int>, i: Int) -> Int {{ replace(xs[i], within(i, n: xs.len())) }}\nprint(f([1], 0))"
        ),
        &[],
        &["within requires i < n"],
    );
    finds(
        &format!(
            "{holds}fn f(own xs: List<Int>, i: Int) -> Int {{ let _ = replace(xs[i], 5)\nwithin(i, n: xs.len()) }}\nprint(f([1], 0))"
        ),
        &["within requires i < n"],
        &[],
    );
    // The list that lost its item is gone: this one is empty.
    for change in [
        "let _ = replace(xs[0], { xs = []; 1 })",
        "xs[0] = { xs = []; 1 }",
        "let _ = replace(xs[{ xs = []; 0 }], 1)",
        "xs.push({ xs = []; 1 })",
    ] {
        finds(
            &format!(
                "{holds}fn f() -> Int {{ var xs = [1]\n{change}\nwithin(i: 0, n: xs.len()) }}\nprint(f())"
            ),
            &[],
            &["within requires i < n"],
        );
    }
}

#[test]
fn a_contract_that_is_never_true() {
    let half = "fn half(n: Int) -> Int requires n > 1 && n < 1000 { n / 2 }\n";
    let here = "half requires n > 1 && n < 1000, which is never true here";
    for (code, line) in [
        ("print(half(0))", 2),
        (
            "fn f(n: Int) -> Int {\nif n < 0 { return half(n) }\nn }\nprint(f(3))",
            3,
        ),
        // Only the second half of the condition is sure to be false.
        ("fn f(n: Int) -> Int { half(max(n, 2000)) }\nprint(f(3))", 2),
        ("for i in 5..9 {\nprint(half(i - 9)) }", 3),
        // As a build does.
        ("print(1)\nprint(\n  half(1))", 4),
    ] {
        let source = format!("{half}{code}");
        assert_eq!(mistakes(&source), [(line, here.to_string())], "{source}");
        let error = crate::compile::build(&source, false, true).unwrap_err();
        assert_eq!(error, format!("type error: line {line}: {here}"));
    }
    // It can be true, or the program never comes there, or nothing is known.
    for code in [
        "for i in 0..9 { if i > 1 { print(half(i)) } }",
        "for i in 0..9 { print(half(i)) }",
        "if false { print(half(0)) }",
        "fn f(n: Int) -> Int { if n > 1 { return 1 }\nif n > 5 { return half(0) }\n2 }\nprint(f(3))",
        "fn f(n: Int) -> Int { half(n * n) }\nprint(f(0))",
    ] {
        assert_eq!(mistakes(&format!("{half}{code}")), [], "{code}");
    }
    let way = "but there is a way through it that never makes that so";
    assert_eq!(
        mistakes(
            "fn f(n: Int) -> Int\n  ensures result > 3\n{ if n < 2 { return n }\nmax(n, 4) }\nprint(f(5))"
        ),
        [(2, format!("f ensures result > 3, {way}"))]
    );
    let rules = "record Span { lo: Int, hi: Int } where lo <= hi\n\
                 class Account { var balance: Int, invariant balance >= 0 }\n\
                 fn Account.lose(self) { self.balance = -1 }\n";
    let code = "fn f(n: Int) -> Span { Span { lo: n, hi: n - 1 } }\n\
                fn g(n: Int) -> Int {\nlet a = Account { balance: 5 }\na.balance = min(n, -3)\na.lose()\na.balance }\n\
                print(f(2).lo, g(4))";
    assert_eq!(
        mistakes(&format!("{rules}{code}")),
        [
            (3, format!("Account needs balance >= 0, {way}")),
            (4, "Span needs lo <= hi, which is never true here".into()),
            (7, "Account needs balance >= 0, which is never true here".into()),
        ]
    );
    // A test may want to see it fail.
    assert_eq!(
        mistakes(&format!(
            "{half}print(half(2))\ntest \"no\" {{ let _ = half(0) }}"
        )),
        []
    );
}

#[test]
fn a_debug_build_checks_every_contract() {
    use crate::compile::Profile;
    let wit = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../wit");
    let build = |call: &str, profile| {
        let source = format!(
            "use squire:clock/Clock\nfn half(n: Int) -> Int requires n > 1 {{ n / 2 }}\n\
             fn run(args: List<Str>) -> Result<Nil, Str> {{\nprint(args.len(), Clock.now(), {call})\nOk(nil) }}\n"
        );
        crate::wit::component_as(source.as_str(), &wit, profile)
    };
    let checks = |wasm: Result<Vec<u8>, String>| {
        let wasm = wasm.unwrap_or_else(|e| panic!("{e}"));
        let title = b"half requires n > 1";
        wasm.windows(title.len()).any(|part| part == title)
    };
    assert!(checks(build("half(2)", Profile::Debug)));
    assert!(!checks(build("half(2)", Profile::Release)));
    // Nor does it look for one that is never true.
    assert!(checks(build("half(0)", Profile::Debug)));
    let error = build("half(0)", Profile::Release).unwrap_err();
    assert!(error.contains("which is never true here"), "{error}");
}

#[test]
fn what_the_caller_knows() {
    let half = "fn half(n: Int) -> Int requires n > 0 { n / 2 }\n";
    let main = |code: &str| format!("{half}{code}");
    finds(&main("print(half(3))"), &["half requires n > 0"], &[]);
    finds(
        &main("fn f(n: Int) -> Int { if n < 1 { return 0 }\nhalf(n) }\nprint(f(3))"),
        &["half requires n > 0"],
        &[],
    );
    // One call that may be wrong is enough.
    finds(
        &main("fn f(n: Int) -> Int { half(n) + half(1) }\nprint(f(3))"),
        &[],
        &["half requires n > 0"],
    );
    // A function that is a value can be called with anything.
    finds(
        &main("let f = half\nprint(f(3) + half(1))"),
        &[],
        &["half requires n > 0"],
    );
    assert_eq!(
        try_checks(half).unwrap(),
        [("half requires n > 0".to_string(), Outcome::NotCalled)]
    );
}

#[test]
fn what_a_function_gives() {
    finds(
        "fn size(n: Int) -> Int ensures result >= 0 { if n > 0 { n } else { 0 } }\n\
         fn f(n: Int) -> Int ensures result > 0 { size(n) + 1 }\nprint(f(3))",
        // `size(n) + 1` may overflow, but then f gives nothing.
        &["size ensures result >= 0", "f ensures result > 0"],
        &[],
    );
}

#[test]
fn loops_and_lists() {
    finds(
        "fn at(xs: List<Int>, i: Int) -> Int requires i >= 0 && i < xs.len() { xs[i] }\n\
         fn sum(xs: List<Int>) -> Int { var all = 0\nfor i in 0..xs.len() { all += at(xs, i) }\nall }\n\
         fn last(xs: List<Int>) -> Int { if xs.len() == 0 { return 0 }\nvar i = 0\nwhile i < xs.len() - 1 { i += 1 }\nat(xs, i) }\n\
         fn upto(n: Int) -> List<Int> requires n >= 0 ensures result.len() == n { var out: List<Int> = []\nfor i in 0..n { out.push(i) }\nout }\n\
         print(sum(upto(3)) + last([1, 2]))",
        &[
            "at requires i >= 0 && i < xs.len()",
            "upto requires n >= 0",
            "upto ensures result.len() == n",
        ],
        &[],
    );
}

#[test]
fn names_of_either_pattern_in_loops() {
    finds(
        "enum Kind { One(Int), Two(Int), None }\n\
         fn at(i: Int, n: Int) -> Int requires i >= 0 && i < n { i }\n\
         fn mixed(kind: Kind, xs: List<Int>) -> Int {\n\
         match kind {\n.One(n) | .Two(n) => {\nvar all = 0\n\
         for i in 0..xs.len() { all = all ^ at(i, n: xs.len()) ^ n }\nall\n}\n_ => 0,\n}\n}\n\
         print(mixed(Kind.One(3), [1, 2]))",
        &["at requires i >= 0 && i < n"],
        &[],
    );
}

#[test]
fn results_that_nothing_uses() {
    finds(
        "fn save(n: Int) -> Result<Int, Str> { if n > 3 { Err(\"full\") } else { Ok(n) } }\n\
         fn half(n: Int) -> Option<Int> { if n % 2 == 0 { Some(n / 2) } else { None } }\n\
         fn both(n: Int) -> Int ensures result == n { let _ = half(n)\nif n < 9 { let _ = save(n) }\nn }\n\
         print(both(4))",
        &["both ensures result == n"],
        &[],
    );
}

#[test]
fn records_objects_and_types() {
    finds(
        "record Span { from: Int, to: Int } where from <= to\n\
         fn Span.len(self) -> Int ensures result >= 0 { self.to - self.from }\n\
         fn grow(span: Span, by: Int) -> Span { Span { from: span.from, to: span.to + max(by, 0) } }\n\
         print(grow(Span { from: 1, to: 3 }, 2).len())",
        &[
            "Span.len ensures result >= 0",
            "the rules of the Span made here",
            "the rules of the Span made here",
        ],
        &[],
    );
    finds(
        "class Buffer { var items: List<Int>, var at: Int, invariant 0 <= at && at <= items.len() }\n\
         fn Buffer.next(self) -> Option<Int> { if self.at == self.items.len() { return None }\nself.at += 1\nSome(self.items[self.at - 1]) }\n\
         fn Buffer.skip(self, n: Int) { self.at += n }\n\
         let b = Buffer { items: [1, 2], at: 0 }\nb.skip(1)\nprint(b.next())",
        &[
            "the invariants that Buffer.next keeps",
            "the rules of the Buffer made here",
        ],
        &["the invariants that Buffer.skip keeps"],
    );
    finds(
        "type Port = U16 where self > 0\nfn next(p: Port) -> Port { if u16(p) < 9 { Port(u16(p) + 1) } else { p } }\nprint(next(Port(3)))",
        &["Port needs self > 0"],
        &[],
    );
}

#[test]
fn an_overflow_is_no_proof() {
    // Both are true of whole numbers, but fail to be worked out.
    fails(
        "fn f(n: Int) -> Int ensures n + 1 > n { 0 }\nprint(f(9223372036854775807))",
        "",
    );
    finds(
        "fn f(n: U8) -> Int ensures n + 1 > n { 0 }\nprint(f(3))",
        &[],
        &["f ensures n + 1 > n"],
    );
}

#[test]
fn what_others_change() {
    // Two names for one object.
    fails(
        "class C { var n: Int }\n\
         fn f(a: C, b: C) -> Int ensures result == a.n { let n = a.n\nb.n = n + 1\nn }\n\
         let c = C { n: 1 }\nprint(f(a: c, b: c))",
        "f ensures result == a.n",
    );
    // A global, by a call.
    fails(
        "var n = 1\nfn more() { n += 1 }\n\
         fn f() -> Int ensures result == n { let old_n = n\nmore()\nold_n }\nprint(f())",
        "f ensures result == n",
    );
    // A variable, by a function made here.
    fails(
        "fn one(n: Int) -> Int requires n == 1 { n }\n\
         fn f() -> Int { var n = 1\nlet more = fn() { n += 1 }\nmore()\none(n) }\nprint(f())",
        "one requires n == 1",
    );
    // A list, by a method of the object it is in.
    fails(
        "class C { var xs: List<Int> }\nfn C.pop(self) { let _ = self.xs.pop() }\n\
         fn at(xs: List<Int>, i: Int) -> Int requires i < xs.len() { xs[i] }\n\
         fn f(c: C) -> Int { if c.xs.len() == 0 { return 0 }\nc.pop()\nat(c.xs, 0) }\n\
         print(f(C { xs: [1] }))",
        "at requires i < xs.len()",
    );
    // A resource that ends.
    fails(
        "var n = 1\nresource R {}\nfn R.drop(self) { n += 1 }\nfn end(own _r: R) {}\n\
         fn f() -> Int ensures result == n { let r = R {}\nlet old_n = n\nend(r)\nold_n }\nprint(f())",
        "f ensures result == n",
    );
    fails(
        "var n = 1\nresource R {}\nfn R.drop(self) { n += 1 }\n\
         fn f() -> Int ensures result == n { let old_n = n\nif old_n > 0 { let _r = R {} }\nold_n }\nprint(f())",
        "f ensures result == n",
    );
    // What a global held ends as it gets a new value.
    for set in ["r = Some(R {})", "r = None", "set()"] {
        fails(
            &format!(
                "var n = 1\nresource R {{}}\nfn R.drop(self) {{ n += 1 }}\nvar r = Some(R {{}})\n\
                 fn set() {{ r = None }}\n\
                 fn f() -> Int ensures result == n {{ let old_n = n\n{set}\nold_n }}\nprint(f())"
            ),
            "f ensures result == n",
        );
        fails(
            &format!(
                "var n = 1\nresource R {{}}\nfn R.drop(self) {{ n += 1 }}\nvar r = Some(R {{}})\n\
                 fn set() {{ r = None }}\nfn one(x: Int) requires x == 1 {{ print(x) }}\n{set}\none(n)"
            ),
            "one requires x == 1",
        );
    }
    // Any type's method.
    fails(
        "var n = 1\ntrait T { fn go(self) }\nrecord A {}\nrecord B {}\n\
         impl T for A { fn go(self) {} }\nimpl T for B { fn go(self) { n += 1 } }\n\
         fn f<X: T>(x: X) -> Int ensures result == n { let old_n = n\nx.go()\nold_n }\nprint(f(A {}) + f(B {}))",
        "f ensures result == n",
    );
    // A function in a variable, which has the name of another function.
    fails(
        "var n = 1\nfn f() {}\nfn run(f: fn()) { await f() }\n\
         fn g() -> Int ensures result == n { let old_n = n\nrun(fn() { n += 1 })\nold_n }\nprint(g())\nf()",
        "g ensures result == n",
    );
    fails(
        "var n = 1\nfn f(x: Int) -> Int { x }\n\
         fn g(xs: List<Int>) -> Int ensures result == n { let old_n = n\n\
         print(xs.iter().map(fn(x) { n += x\nx }).to_list())\nold_n }\nprint(g([f(1)]))",
        "g ensures result == n",
    );
    // What an Iter's code does, as its items are asked for.
    fails(
        "var n = 1\nfn next(x: Int) -> Int { n += x\nx }\n\
         fn f(xs: List<Int>) -> Int ensures result == n { let old_n = n\nfor x in xs.iter().map(next) { let _ = x }\nold_n }\n\
         print(f([1, 2]))",
        "f ensures result == n",
    );
}

#[test]
fn what_other_tasks_change() {
    fails(
        "var n = 1\nfn f() -> Int ensures result == n { let old_n = n\nawait yield_now()\nold_n }\n\
         print(await at_once([fn() { await f() }, fn() { n += 1\n0 }]))",
        "f ensures result == n",
    );
}

#[test]
fn an_object_seen_while_it_is_broken() {
    // `look` is right to believe the invariant only if nobody calls it
    // before the method that broke it is done.
    fails(
        "class C { var n: Int, invariant n > 0 }\n\
         fn look(c: C) -> Int ensures result > 0 { c.n }\n\
         fn C.set(self, n: Int) -> Int { self.n = n\nlet seen = look(self)\nself.n = 1\nseen }\n\
         print(C { n: 1 }.set(0))",
        "look ensures result > 0",
    );
}

/// While one rule of an object may be broken, the others are still true, and
/// what is only about fields that never change always is.
#[test]
fn a_rule_that_is_not_broken() {
    let class = "class K { size: Int, var n: Int, var m: Int, invariant size > 0 && n > 0, invariant m > 0 }\n\
                 fn a(n: Int) -> Int requires n > 0 { n }\n\
                 fn b(n: Int) -> Int requires n > 0 { n }\n\
                 fn c(n: Int) -> Int requires n > 0 { n }\n\
                 fn look(k: K) -> Int { print(a(k.size))\nprint(b(k.m))\nc(k.n) }\n\
                 let k = K { size: 1, n: 1, m: 1 }\n";
    let breaks = |n: i32| {
        format!(
            "{class}fn K.go(self) -> Int {{ self.n = {n}\nlet x = look(self)\nself.n = 1\nx }}\nprint(k.go())"
        )
    };
    let found = try_checks(&breaks(0)).unwrap();
    let outcome = |what: &str| found.iter().find(|(shown, _)| shown == what).unwrap().1;
    assert_eq!(outcome("a requires n > 0"), Outcome::Proved);
    assert_eq!(outcome("b requires n > 0"), Outcome::Proved);
    fails(&breaks(0), "c requires n > 0");
    // Another object of the type is as good as this one.
    fails(
        &format!(
            "{class}fn other() -> Int {{ c(k.n) }}\nfn K.go(self) -> Int {{ self.n = 0\nlet x = other()\nself.n = 1\nx }}\nprint(k.go())"
        ),
        "c requires n > 0",
    );
    // One of these rules is about both.
    fails(
        "class K { size: Int, var n: Int, invariant n < size }\n\
         fn a(n: Int) -> Int requires n > 0 { n }\n\
         fn look(k: K) -> Int { a(k.size - k.n) }\n\
         fn K.go(self) -> Int { self.n = 9\nlet x = look(self)\nself.n = 0\nx }\n\
         print(K { size: 1, n: 0 }.go())",
        "a requires n > 0",
    );
}

/// A rule is not known of an object before it was checked, and what looks as
/// it is checked cannot count on it.
#[test]
fn a_lasting_rule_as_it_is_checked() {
    for rules in [
        "invariant fine(self), invariant n > 0",
        "invariant n > 0 && fine(self)",
    ] {
        let source = format!(
            "class K {{ n: Int, {rules} }}\nfn a(n: Int) -> Int requires n > 0 {{ n }}\n\
             fn fine(k: K) -> Bool {{ a(k.n) > 0 }}\nprint(K {{ n: 0 }}.n)"
        );
        let found = try_checks(&source).unwrap();
        let what = found.iter().find(|(shown, _)| shown == "a requires n > 0");
        assert!(matches!(what, Some((_, Outcome::Checked))), "{found:?}");
    }
}

/// Every field that a method changes counts, not only the first, for code that
/// a `drop` runs before it is done.
#[test]
fn a_second_field_that_breaks_a_rule() {
    let source = "class K { var a: Int, var b: Int, invariant a > 0, invariant b > 0 }\n\
                  let k = K { a: 1, b: 1 }\nresource R { n: Int }\n\
                  fn need(n: Int) -> Int requires n > 0 { n }\n\
                  fn R.drop(self) { print(need(k.b)) }\n\
                  fn K.go(self) { self.a = 2\nself.b = 0\nif self.a > 0 { let r = R { n: 1 }\nprint(r.n) }\nself.b = 1 }\n\
                  k.go()";
    fails(source, "need requires n > 0");
}

/// The same of what the language checks: an index, an overflow, a division.
#[test]
fn a_check_in_what_a_rule_calls() {
    for (rule, code, n, error) in [
        (
            "n >= 0 && n < 3",
            "let xs = [1, 2, 3]\nxs[k.n] > 0",
            "100",
            "out of range",
        ),
        ("n < 3", "k.n + 9223372036854775800 > 0", "100", "overflow"),
        ("n != 0", "5 / k.n > 0", "0", "division by zero"),
    ] {
        let source = format!(
            "class K {{ n: Int, invariant ok(self), invariant {rule} }}\nfn ok(k: K) -> Bool {{ {code} }}\n\
             fn go(n: Int) {{ let k = K {{ n: n }}\nprint(k.n) }}\ngo({n})"
        );
        let found = crate::compile::tests::agree(&source).1;
        assert!(
            found.as_ref().is_some_and(|e| e.contains(error)),
            "{found:?}\n{source}"
        );
        let [(indexes, _), (numbers, _)] = built_in(&source);
        assert_eq!((indexes, numbers), (0, 0), "{source}");
    }
}

/// What a rule calls learns nothing of the object that is being checked, also
/// where a `drop` may run anywhere.
#[test]
fn a_rule_that_calls_where_something_ends() {
    let start =
        "resource R { n: Int }\nvar count = 0\nfn R.drop(self) { count = 1 }\nfn id(n: Int) -> Int { n }\n";
    let class = "class K { var v: Int, n: Int, invariant id(v) > 0, invariant n > 0 }\n";
    fails(
        &format!(
            "{start}{class}fn K.dup(self, x: Int) -> K {{ let r = R {{ n: 1 }}\nself.v = r.n + 1\n\
             let other = K {{ v: 1, n: x }}\nself.v = 1\nother }}\n\
             fn go(x: Int) {{ print(K {{ v: 1, n: 1 }}.dup(x).n) }}\ngo(0)"
        ),
        "K needs n > 0",
    );
    // And it still finds what is right.
    let source = format!(
        "{start}class K {{ m: Int, n: Int, invariant id(m) > 0, invariant n > 0 }}\n\
         fn at(xs: List<Int>, i: Int) -> Int requires i < xs.len() {{ xs[0] + i }}\n\
         fn go(xs: List<Int>) {{ let r = R {{ n: 1 }}\nlet k = K {{ m: 1, n: 1 }}\nprint(k.n + r.n)\n\
         if xs.len() > 3 {{ print(at(xs, i: 3))\nprint(xs[2]) }} }}\ngo([1, 2, 3, 4])"
    );
    finds(
        &source,
        &["at requires i < xs.len()", "the rules of the K made here"],
        &[],
    );
}

/// What an Iter asks of a list that others can still change is asked when it
/// starts.
#[test]
fn an_iter_of_a_list_that_shrinks() {
    for g in [
        "{ yield xs[1] }",
        "{ base(xs[1]) }\nfn base(n: Int) -> Iter<Int> { yield n }",
    ] {
        let source = format!(
            "fn g(xs: List<Int>) -> Iter<Int> requires xs.len() > 1 {g}\n\
             fn go(n: Int) {{ var xs = [1, 2]\nlet it = g(xs)\nif n > 0 {{ print(xs.pop()) }}\nfor x in it {{ print(x) }} }}\n"
        );
        fails(&format!("{source}go(1)"), "g requires xs.len() > 1");
        let other = "fn other(ys: List<Int>) { for x in g(ys) { print(x) } }\nother([1, 2])\ngo(1)";
        fails(&format!("{source}{other}"), "g requires xs.len() > 1");
    }
}

/// What a function gave is not what it gives later, if a function that it is
/// passed reads what changed.
#[test]
fn a_call_that_is_passed_a_closure() {
    fails(
        "fn val(f: sync fn() -> Int) -> Int { var t = 0\nfor _i in 0..1 { t += f() }\nt }\n\
         fn need(n: Int) -> Int requires n > 0 { n }\n\
         fn go(n: Int) -> Int { var c = 1\nlet f = fn() { c }\nif val(f) > 0 { c = n\nreturn need(val(f)) }\n0 }\nprint(go(0))",
        "need requires n > 0",
    );
}

/// What hands on the Iter of another function runs as the loop starts, too.
#[test]
fn an_iter_that_is_handed_on() {
    let source = "class K { var n: Int }\nfn base(k: K) -> Iter<Int> { yield k.n }\n\
                  fn g(k: K) -> Iter<Int> requires k.n > 0 { base(k) }\n\
                  fn go(n: Int) { let k = K { n: 1 }\nlet it = g(k)\nk.n = n\nfor x in it { print(x) } }\n";
    fails(&format!("{source}go(0)"), "g requires k.n > 0");
    let other = "fn go2(k: K) { for x in g(k) { print(x) } }\ngo2(K { n: 2 })\ngo(0)";
    fails(&format!("{source}{other}"), "g requires k.n > 0");
    // It may never run.
    fails(
        "fn need(n: Int) -> Int requires n > 0 { n }\nfn base(n: Int) -> Iter<Int> { yield n }\n\
         fn g(n: Int) -> Iter<Int> { base(need(n)) }\nfn one(n: Int) -> Int requires n > 0 requires n < 9 { n }\n\
         fn go(n: Int) { let it = g(n)\nprint(one(n))\nfor x in it { print(x) } }\ngo(0)",
        "one requires n > 0",
    );
}

/// Only the calls that are not proved to be right are checked: in a call, in
/// what is compiled in place, in an Iter's code, and in what may suspend.
#[test]
fn a_call_by_itself() {
    let big = "print(\"a\")\nprint(\"b\")\nprint(\"c\")\nprint(\"d\")\nprint(\"e\")\n";
    for f in [
        "fn f(n: Int) -> Int requires n > 0 { n }".into(),
        format!("fn f(n: Int) -> Int requires n > 0 {{ {big}n }}"),
        "fn g(n: Int) -> Iter<Int> requires n > 0 { yield n }\nfn f(n: Int) -> Int { g(3).to_list()[0] + g(n).to_list()[0] }".into(),
        "fn f(n: Int) -> Int requires n > 0 { await yield_now()\nn }".into(),
        "fn g<T>(n: Int, t: T) -> T requires n > 0 { t }\nfn f(n: Int) -> Int { g(n, t: \"a\").byte_len() + g(4, t: n) }".into(),
    ] {
        let calls = "fn go(n: Int) -> Int { let a = f(3)\nprint(a)\nlet b = f(n)\nprint(b)\na + b + f(5) }\nprint(go(4))\nprint(go(0))";
        let calls = match f.contains("await") {
            true => calls.replace("f(", "await f(").replace("go(4)", "await go(4)").replace("go(0)", "await go(0)"),
            false => calls.into(),
        };
        let source = format!("{f}\n{calls}");
        let (lines, error) = crate::compile::tests::agree(&source);
        assert!(!lines.is_empty() && error.is_some_and(|e| e.contains("requires")), "{source}");
    }
    let shown =
        |source: &str| -> Vec<Outcome> { try_checks(source).unwrap().into_iter().map(|(_, o)| o).collect() };
    let f = "fn f(n: Int) -> Int requires n > 0 { n }\nfn go(n: Int) -> Int { f(3) + f(n) + f(5) }\nprint(go(4) + go(2))\n";
    assert_eq!(shown(f), [in_part(2, 3)]);
    // The value may be called with any number.
    let value = format!("{f}print([1, 0].iter().map(f).to_list())");
    assert_eq!(shown(&value), [in_part(2, 4)]);
    fails(&value, "f requires n > 0");
    // Another function of the same name, and a call that is right for only
    // one of two.
    fails(
        "fn f(n: Int, m: Int) -> Int requires n > 0 requires m > 0 { n }\n\
         fn go(n: Int) -> Int { f(n: 3, m: n) + f(n: n, m: 3) }\nprint(go(0))",
        "f requires m > 0",
    );
}

/// A way through a method that is only there if the object was broken before.
#[test]
fn a_way_that_starts_broken() {
    let source = "class K { size: Int, var xs: List<Int>, invariant size >= 4 && xs.len() == size }\n\
                  fn K.go(self) -> Int { if self.xs.len() < 4 { return 0 }\n\
                  let x = self.xs.pop()\nlook(self)\nself.xs.push(x)\nx }\n\
                  fn some(n: Int) -> Int requires n > 0 { n }\nfn look(k: K) { print(some(k.size)) }\n\
                  print(K { size: 4, xs: [1, 2, 3, 4] }.go())";
    assert_eq!(mistakes(source), []);
}

#[test]
fn a_rule_that_reads_a_variable() {
    fails(
        "var most = 9\nrecord P { n: Int } where n <= most\n\
         fn f(p: P) -> Int ensures result <= most { p.n }\n\
         let p = P { n: 5 }\nmost = 1\nprint(f(p))",
        "f ensures result <= most",
    );
}

#[test]
fn a_value_that_is_not_there_yet() {
    // Its contract fails to be worked out: MOST has no value yet.
    fails(
        "let FIRST = g()\nlet MOST = max(3, 2)\n\
         fn g() -> Int ensures result <= MOST || result > MOST { 1 }\nprint(FIRST)",
        "MOST has no value yet",
    );
}

#[test]
fn bits_and_widths() {
    finds(
        "fn small(n: Int) -> Int requires n >= 0 && n < 256 { n }\n\
         fn f(a: U8, b: U32) -> Int { small(int(a)) + small(int(b & 0xff)) + small(int(b >> 24)) }\n\
         print(f(1, 2))",
        &["small requires n >= 0 && n < 256"],
        &[],
    );
    fails(
        "fn f(a: U8) -> U8 ensures result > a { a.wrapping_add(1) }\nprint(f(255))",
        "f ensures result > a",
    );
    fails(
        "fn small(n: Int) -> Int requires n < 256 { n }\n\
         fn f(b: U32) -> Int { small(int(b << 4)) }\nprint(f(16))",
        "small requires n < 256",
    );
    fails(
        "fn f(n: Int) -> Int ensures result >= 0 { n % 4 }\nprint(f(-3))",
        "f ensures result >= 0",
    );
    fails(
        "fn f(n: Int) -> Int ensures result * 4 <= n { n / 4 }\nprint(f(-3))",
        "f ensures result * 4 <= n",
    );
}

#[test]
fn a_function_that_calls_itself() {
    fails(
        "fn f(n: Int) -> Int ensures result > 0 { if n > 0 { f(n - 1) } else { 0 } }\nprint(f(2))",
        "f ensures result > 0",
    );
    finds(
        "fn f(n: Int) -> Int ensures result > 0 { if n > 0 { f(n - 1) } else { 1 } }\nprint(f(2))",
        &["f ensures result > 0"],
        &[],
    );
}

#[test]
fn lists_are_values() {
    let at = "fn at(xs: List<Int>, i: Int) -> Int requires i < xs.len() { xs[i] }\n";
    let with = |code: &str| format!("{at}{code}");
    // Another name keeps the list as it was.
    let kept = |at: &str| {
        with(&format!(
            "class C {{ var xs: List<Int> }}\nfn C.add(self) {{ self.xs.push(1) }}\n\
             fn f(c: C) -> Int {{ if c.xs.len() != 1 {{ return 0 }}\nlet before = c.xs\nc.add()\n{at} }}\n\
             print(f(C {{ xs: [1] }}))"
        ))
    };
    finds(&kept("at(before, 0)"), &["at requires i < xs.len()"], &[]);
    fails(&kept("at(before, 1)"), "at requires i < xs.len()");
    fails(
        &with("fn f(n: Int) -> Int { var rows = [[n]]\nlet _ = rows[0].pop()\nat(rows[0], 0) }\nprint(f(3))"),
        "at requires i < xs.len()",
    );
    // An item that was changed is another one.
    fails(
        "fn one(n: Int) -> Int requires n == 1 { n }\n\
         fn f(own xs: List<Int>) -> Int { if xs.len() == 0 || xs[0] != 1 { return 0 }\nxs[0] = 2\none(xs[0]) }\nprint(f([1]))",
        "one requires n == 1",
    );
    finds(
        "fn one(n: Int) -> Int requires n == 1 { n }\n\
         fn f(xs: List<Int>) -> Int { if xs.len() == 0 || xs[0] != 1 { return 0 }\none(xs[0]) }\nprint(f([1]))",
        &["one requires n == 1"],
        &[],
    );
}

#[test]
fn keys_of_a_map() {
    let known = "fn known(m: Map<Str, Int>, k: Str) -> Int requires m.contains_key(k) { m[k] }\n";
    let with = |code: &str| format!("{known}{code}");
    finds(
        &with(
            "fn f(own m: Map<Str, Int>, k: Str) -> Int { m.insert(k, 1)\nknown(m, k) }\nprint(f(Map.new(), \"a\"))",
        ),
        &["known requires m.contains_key(k)"],
        &[],
    );
    fails(
        &with(
            "fn f(own m: Map<Str, Int>, k: Str) -> Int { m.insert(k, 1)\nlet _ = m.remove(k)\nknown(m, k) }\nprint(f(Map.new(), \"a\"))",
        ),
        "known requires m.contains_key(k)",
    );
}

#[test]
fn a_function_reads_a_variable_later() {
    fails(
        "fn pos(n: Int) -> Int requires n > 0 { n }\n\
         fn f() -> Int { var n = 1\nlet g = fn() { pos(n) }\nn = 0\ng() }\nprint(f())",
        "pos requires n > 0",
    );
}

/// A function whose promise is that `code` changes no `n`: `n` is a global,
/// `add` changes it, `keep` and what else is there do not.
fn keeps(code: &str) -> String {
    format!(
        "var n = 1\nfn add(x: Int) -> Int {{ n += x\nx }}\nfn keep(x: Int) -> Int {{ x }}\n\
         record Holds {{ code: fn(Int) -> Int }}\n\
         fn twice(g: fn(Int) -> Int) -> Int {{ await g(1) + await g(2) }}\n\
         fn through(g: fn(Int) -> Int) -> Int {{ await twice(g) }}\n\
         fn same(g: fn(Int) -> Int) -> fn(Int) -> Int {{ g }}\n\
         fn make() -> fn(Int) -> Int {{ fn(x) {{ add(x) }} }}\n\
         fn maker(m: fn() -> fn(Int) -> Int) -> Int {{ await twice(await m()) }}\n\
         fn both(a: Option<fn(Int) -> Int>) -> Int {{ await twice(a.unwrap_or(keep)) }}\n\
         fn held(h: Holds) -> Int {{ twice(h.code) }}\n\
         fn f() -> Int ensures result == n {{ let old_n = n\n{code}\nold_n }}\nprint(f())\n\
         print(twice(keep) + through(keep) + twice(same(make())) + maker(make) + both(None) + held(Holds {{ code: add }}))"
    )
}

/// Its result has the type of its own `T` where it is followed, and meets one
/// that has the caller's.
#[test]
fn what_a_generic_function_gives() {
    let source = "resource File { var n: Int }\n\
        enum Handle { File(File), Folder(Int) }\n\
        resource Desk { var all: List<Option<Handle>> }\n\
        fn failed<T>(why: Str) -> Result<T, Str> { Err(why) }\n\
        fn closed<T>() -> Result<T, Str> { failed(\"closed\") }\n\
        fn Desk.at(self, i: Int) -> lent Result<Handle, Str> {\n\
        if i >= self.all.len() { return closed() }\n\
        match self.all[i] { Some(handle) => Ok(handle), None => closed() }\n}\n\
        fn Desk.file_at(self, i: Int) -> lent Result<File, Str> {\n\
        match self.at(i)? { .File(file) => Ok(file), _ => failed(\"a folder\") }\n}\n\
        fn far(n: Int) -> Int requires n >= 0 { n }\n\
        fn Desk.far(self, i: Int) -> Result<Int, Str> { Ok(far(self.file_at(i)?.n)) }\n\
        print(Desk { all: [Some(.File(File { n: 1 })), None] }.far(0))";
    finds(source, &[], &["far requires n >= 0"]);
}

#[test]
fn code_passed_to_a_function() {
    for code in [
        "let _ = twice(keep)",
        "let _ = twice(fn(x) { x + 1 })",
        "let _ = through(keep)",
        "for x in [1, 2].iter().map(keep) { let _ = x }",
    ] {
        finds(&keeps(code), &["f ensures result == n"], &[]);
    }
    for code in [
        "let _ = twice(add)",
        "let _ = twice(fn(x) { add(x) })",
        "let _ = through(add)",
        "let _ = twice(same(add))",
        "let _ = twice(make())",
        "let _ = maker(make)",
        "let _ = maker(fn() { fn(x) { add(x) } })",
        "let _ = maker(fn() { same(add) })",
        "let _ = both(Some(add))",
        "let _ = held(Holds { code: add })",
        "let g = add\nlet _ = twice(g)",
        "let g = make()\nlet _ = g(1)",
        "for x in [1, 2].iter().filter(fn(x) { add(x) > 0 }).map(keep) { let _ = x }",
        "let _ = [1, 2].iter().map(fn(x) { [x].iter().map(add).sum() }).sum()",
        "let _ = Some(1).map(add)",
    ] {
        fails(&keeps(code), "f ensures result == n");
    }
}

#[test]
fn how_a_loop_grows() {
    // By one in each round, by the same amount, and by at least or at most
    // one.
    let of = |body: &str, ensures: &str| {
        format!(
            "fn f(xs: List<Int>, k: Int) -> Int requires k > 0 && k < 100 && xs.len() < 100 ensures {ensures} {{ {body} }}\nprint(f([1, 2, 3], 3))"
        )
    };
    let proved = |body: &str, ensures: &str| {
        let ensures_shown = format!("f ensures {ensures}");
        finds(
            &of(body, ensures),
            &["f requires k > 0 && k < 100 && xs.len() < 100", &ensures_shown],
            &[],
        );
    };
    let count = "var n = 0\nfor x in xs { if x > 1 { n += 1 } }\nn";
    proved(count, "result >= 0 && result <= xs.len()");
    fails(
        &of(count, "result < xs.len() - 1"),
        "f ensures result < xs.len() - 1",
    );
    proved("var n = 0\nfor _ in 0..5 { n += k }\nn", "result == 5 * k");
    proved(
        "var out: List<Int> = []\nfor x in xs { out.push(x)\nout.push(x) }\nout.len()",
        "result == 2 * xs.len()",
    );
    fails(
        &of(
            "var n = 0\nfor x in xs { if x == 2 { break }\nn += 1 }\nn",
            "result == xs.len()",
        ),
        "f ensures result == xs.len()",
    );
}

#[test]
fn division_and_remainder() {
    finds(
        "fn part(n: Int, of: Int) -> Int requires n >= 0 && n < 100000 && of > 0 && of < 1000 ensures result * of <= n { n / of }\n\
         fn whole(n: Int) -> Int requires n >= 0 && n < 100000 ensures result == n { n / 512 * 512 + n % 512 }\n\
         print(part(n: 7, of: 2) + whole(1000))",
        &[
            "part requires n >= 0 && n < 100000 && of > 0 && of < 1000",
            "part ensures result * of <= n",
            "whole requires n >= 0 && n < 100000",
            "whole ensures result == n",
        ],
        &[],
    );
}

#[test]
fn text_and_its_bytes() {
    finds(
        "fn f(s: Str) -> Int ensures result == s.byte_len() { bytes(s).len() }\nprint(f(\"añb\"))",
        &["f ensures result == s.byte_len()"],
        &[],
    );
    fails(
        "fn f(s: Str) -> Int ensures result == s.byte_len() { var n = 0\nfor _ in s { n += 1 }\nn }\nprint(f(\"añb\"))",
        "f ensures result == s.byte_len()",
    );
}

#[test]
fn a_rule_reads_the_length_of_a_list_of_objects() {
    let source = |body: &str| {
        format!(
            "class C {{ var n: Int }}\nclass Pool {{ var kept: List<C>, invariant kept.len() <= 2 }}\n\
             fn Pool.keep(self, own c: C) {{ {body} }}\n\
             let p = Pool {{ kept: [] }}\nfor i in 0..5 {{ p.keep(C {{ n: i }}) }}\nprint(p.kept.len())"
        )
    };
    let whole = &source("while self.kept.len() >= 2 { let _ = self.kept.pop() }\nself.kept.push(c)");
    finds(
        whole,
        &[
            "the invariants that Pool.keep keeps",
            "the rules of the Pool made here",
        ],
        &[],
    );
    fails(&source("self.kept.push(c)"), "Pool needs kept.len() <= 2");
}

#[test]
fn a_rule_reads_the_length_of_a_map() {
    let source = |body: &str| {
        format!(
            "class Seen {{ var at: Map<Int, Int>, invariant at.len() <= 2 }}\n\
             fn Seen.add(self, n: Int) {{ {body} }}\n\
             let seen = Seen {{ at: Map() }}\nfor i in 0..5 {{ seen.add(i) }}\nprint(seen.at.len())"
        )
    };
    finds(
        &source("if self.at.len() < 2 { self.at.insert(n, 1) }"),
        &[
            "the invariants that Seen.add keeps",
            "the rules of the Seen made here",
        ],
        &[],
    );
    fails(&source("self.at.insert(n, 1)"), "Seen needs at.len() <= 2");
    fails(&source("self.at[n] = 1"), "Seen needs at.len() <= 2");
}

#[test]
fn an_object_one_branch_broke() {
    fails(
        "class C { var n: Int, invariant n > 0 }\n\
         fn look(n: Int) -> Int requires n > 0 { n }\n\
         fn C.set(self, bad: Bool) -> Int { if bad { self.n = 0 }\nlet seen = look(self.n)\nself.n = 1\nseen }\n\
         print(C { n: 1 }.set(true))",
        "look requires n > 0",
    );
}

/// A function that needs a number above 0, for the tests below.
const NEED: &str = "fn need(n: Int) -> Int requires n > 0 { n }\n";

#[track_caller]
fn needs_more(code: &str) {
    fails(&format!("{NEED}{code}"), "need requires n > 0");
}

#[test]
fn a_condition_that_changes_something() {
    needs_more(
        "fn f(b: Bool) -> Int { var xs = [1]\nif b && xs.pop() == 1 { print(1) }\nneed(xs.len()) }\nprint(f(true))",
    );
    needs_more(
        "fn f(b: Bool) -> Int { var n = 1\nif b || { n = 0\nfalse } { print(1) }\nneed(n) }\nprint(f(false))",
    );
    finds(
        &format!(
            "{NEED}fn f(b: Bool) -> Int {{ var n = 0\nif b || {{ n = 5\nfalse }} {{ return 1 }}\nneed(n) }}\nprint(f(false))"
        ),
        &["need requires n > 0"],
        &[],
    );
    // A guard, whose arm is not taken for all that.
    needs_more(
        "fn f() -> Int { var xs = [1]\nmatch Some(5) { Some(k) if xs.pop() > k => 1, _ => need(xs.len()) } }\nprint(f())",
    );
    needs_more(
        "class C { var n: Int }\nfn C.less(self) -> Int { self.n -= 1\nself.n }\n\
         fn f(c: C) -> Int { c.n = 1\nmatch Some(5) { Some(k) if c.less() > k => 1, _ => need(c.n) } }\nprint(f(C { n: 1 }))",
    );
}

#[test]
fn a_loop_whose_items_are_made_by_code() {
    let program = |iter: &str| {
        format!(
            "class K {{ var n: Int }}\nfn items(k: K) -> Iter<Int> {{ yield 1\nk.n = 0\nyield 2 }}\n\
             fn f(k: K) -> Int {{ {iter}k.n = 1\nfor x in it {{ print(x) }}\nneed(k.n) }}\nprint(f(K {{ n: 1 }}))"
        )
    };
    needs_more(&program("let it = items(k)\n"));
    needs_more(
        "var n = 1\nfn items() -> Iter<Int> { yield 1\nn = 0\nyield 2 }\n\
         fn f() -> Int { let it = items()\nn = 1\nfor x in it { print(x) }\nneed(n) }\nprint(f())",
    );
}

#[test]
fn an_object_that_a_round_leaves_broken() {
    let program = |of: &str, change: &str| {
        format!(
            "class Box {{ var m: {of}, var n: Int, invariant n == m.len() }}\n\
             fn same(a: Int, b: Int) -> Int requires a == b {{ a + b }}\n\
             fn Box.fill(self) {{ for i in 0..3 {{ print(same(a: self.n, b: self.m.len()))\n{change} }}\nself.n = self.m.len() }}\n\
             let b = Box {{ m: {}, n: 0 }}\nb.fill()",
            if of == "List<Int>" { "[]" } else { "of()" }
        )
        .replace("of()", &format!("{}()", of.split('<').next().unwrap()))
    };
    for (of, change) in [
        ("Map<Int, Int>", "self.m.insert(i, i)"),
        ("Map<Int, Int>", "self.m[i] = i"),
        ("Set<Int>", "self.m.insert(i)"),
        ("List<Int>", "self.m.push(i)"),
    ] {
        fails(&program(of, change), "same requires a == b");
    }
    needs_more(
        "class Bag { var items: List<Int>, var n: Int, invariant n == items.len() }\n\
         fn Bag.drain(self) { while self.items.len() > 0 && self.items.pop() > 0 { print(need(self.items.len() + 2 - self.n)) }\n\
         self.n = self.items.len() }\nBag { items: [1, 2, 3, 4], n: 4 }.drain()",
    );
}

#[test]
fn a_function_at_the_top_level_that_changes_a_variable() {
    needs_more("for _i in 0..2 { var n = 1\nlet f = fn() { n = 0 - 5 }\nf()\nprint(need(n)) }");
    needs_more("if true { var n = 1\nlet f = fn() { print(need(n)) }\nn = 0 - 5\nf() }");
}

#[test]
fn a_change_in_what_is_changed() {
    let two = "fn two(xs: List<List<Int>>) -> Int requires xs.len() > 1 { xs.len() }\n";
    for code in ["r[0].push(r.pop()[0])", "r[0][0] = r.pop()[0]"] {
        let source = format!("{two}fn f() -> Int {{ var r = [[1], [2]]\n{code}\ntwo(r) }}\nprint(f())");
        fails(&source, "two requires xs.len() > 1");
    }
    needs_more(
        "class C { var n: Int }\nfn C.zero(self) -> Int { self.n = 0\n0 }\n\
         fn f(c: C) -> Int { c.n = 1\nc.n += c.zero()\nneed(c.n) }\nprint(f(C { n: 1 }))",
    );
    needs_more("fn f() -> Int { var n = 1\nn += { n = 0\n0 }\nneed(n) }\nprint(f())");
}

#[test]
fn numbers_of_cases() {
    finds(
        "enum Side { Left, Right }\n\
         fn at(i: Int, len: Int) -> Int requires i < len { i }\n\
         fn f(side: Side) -> Int { at(i: side.index(), len: Side.cases().len()) }\nprint(f(.Left))",
        &["at requires i < len"],
        &[],
    );
}

#[test]
fn options_and_results() {
    // The prelude's cases are where the code takes them to be.
    let checker = Checker::new().0;
    for (ty, names) in [
        (Ty::option(Ty::Int), ["Some", "None"]),
        (Ty::result(Ty::Int, Ty::Str), ["Ok", "Err"]),
    ] {
        let Ty::Named(name, _) = &ty else { unreachable!() };
        let Body::Enum(cases) = &checker.types()[name].body else {
            panic!("{name} is an enum")
        };
        let (good, bad) = ty.good_and_bad().unwrap();
        assert_eq!([&*cases[good].0, &*cases[bad].0], names);
    }

    // What a Map has.
    let get = |found: i64, none: i64, key: i64| {
        format!(
            "fn f(m: Map<Int, Int>) -> Int ensures result > 100 {{ if m.contains_key(1) {{ match m.get(1) {{ Some(_k) => {found}, None => {none} }} }} else {{ 200 }} }}\nprint(f(Map.from([({key}, 5)].iter())))"
        )
    };
    let more = "f ensures result > 100";
    finds(&get(200, 5, 1), &[more], &[]);
    fails(&get(5, 200, 1), more);

    // What `?` goes on with, and what it returns.
    let half = "fn half(n: Int) -> Option<Int> { if n > 3 { Some(n) } else { None } }\n";
    finds(
        &format!(
            "{half}fn g(n: Int) -> Option<Int> requires n > 3 ensures result != None {{ let k = half(n)?\nSome(k) }}\nprint(g(5))"
        ),
        &["g requires n > 3", "g ensures result != None"],
        &[],
    );
    fails(
        &format!(
            "{half}fn g(n: Int) -> Option<Int> ensures result != None {{ let k = half(n)?\nSome(k) }}\nprint(g(1))"
        ),
        "g ensures result != None",
    );
    let checked = "fn half(n: Int) -> Result<Int, Str> { if n > 3 { Ok(n) } else { Err(\"small\") } }\n";
    let good = "g ensures match result { Ok(_) => true, Err(_) => false }";
    fails(
        &format!(
            "{checked}fn g(n: Int) -> Result<Int, Str> ensures match result {{ Ok(_) => true, Err(_) => false }} {{ let k = half(n)?\nOk(k) }}\nprint(g(1))"
        ),
        good,
    );

    // What `take` leaves.
    let taken = |some: i64, none: i64| {
        format!(
            "fn f(n: Int) -> Int ensures result > 100 {{ var o = if n > 3 {{ Some(n) }} else {{ None }}\nlet was = take(o)\nmatch o {{ Some(_) => {some}, None => {none} + was.unwrap_or(0) * 0 }} }}\nprint(f(5))"
        )
    };
    finds(&taken(5, 200), &[more], &[]);
    fails(&taken(200, 5), more);

    // The text in the Some that `utf8` gives.
    finds(
        "fn f(b: Bytes) -> Int ensures result == b.len() { match b.utf8() { Some(s) => s.byte_len(), None => b.len() } }\nprint(f(bytes(\"a\")))",
        &["f ensures result == b.len()"],
        &[],
    );
}

#[test]
fn what_an_iter_needs_is_checked_later() {
    let k = "class K { var n: Int }\n";
    let program = |needs: &str| {
        format!(
            "{NEED}{k}var m = 1\nfn items(k: K, n: Int) -> Iter<Int> requires {needs} {{ yield n + k.n }}\n\
             fn f(k: K) -> Int {{ k.n = 1\nm = 1\nlet it = items(k: k, n: 1)\nk.n = 0\nm = 0\nit.count() }}\nprint(f(K {{ n: 1 }}))"
        )
    };
    fails(&program("k.n > 0"), "items requires k.n > 0");
    fails(&program("m > 0"), "items requires m > 0");
    finds(&program("n > 0"), &["items requires n > 0"], &[]);
    // It never asks.
    assert_eq!(
        mistakes(
            &program("n > 1")
                .replace("let it", "let _it")
                .replace("it.count()", "1")
        ),
        []
    );
}

#[test]
fn a_rule_that_takes_itself_to_be_true() {
    needs_more("record R { n: Int } where need(n) > 0\nfn f(n: Int) -> R { R { n: n } }\nprint(f(0).n)");
    needs_more(
        "class R { var n: Int, invariant ok(self), invariant n > 0 }\nfn ok(r: R) -> Bool { need(r.n) > 0 }\n\
         fn f(n: Int) -> R { R { n: n } }\nprint(f(0).n)",
    );
    needs_more("type P = Int where need(self) > 0\nfn f(n: Int) -> P { P(n) }\nprint(f(0))");
}

/// What a rule calls with the whole value may not take the rule to be true.
#[test]
fn an_index_in_what_a_rule_calls() {
    let made = "fn at(n: Int) -> At { At { items: [0, 1, 2], at: n } }\nprint(at(1).at)";
    let rule = "record At { items: List<Int>, at: Int } where self.is_held() && at >= 0 && at < items.len()";
    let index = format!("{rule}\nfn At.is_held(self) -> Bool {{ self.items[self.at] >= 0 }}\n{made}");
    assert_eq!(built_in(&index), [(0, 1), (0, 0)]);
    let number = format!("{rule}\nfn At.is_held(self) -> Bool {{ self.at + 1 > 0 }}\n{made}");
    assert_eq!(built_in(&number), [(0, 0), (0, 1)]);
    let added = format!("{rule}\nfn At.is_held(self) -> Bool {{ var n = self.at\nn += 1\nn > 0 }}\n{made}");
    assert_eq!(built_in(&added), [(0, 0), (0, 1)]);
}

#[test]
fn objects_that_are_compared() {
    let eq = "class K { var n: Int, invariant n > 0 }\n\
              impl Eq for K { fn eq(self, other: Self) -> Bool { need(self.n) == need(other.n) } }\n";
    for code in ["self == o", "[self].contains(o)", "Some(self) == Some(o)"] {
        needs_more(&format!(
            "{eq}fn K.f(self, o: K) -> Bool {{ self.n = 0\nlet b = {code}\nself.n = 1\nb }}\nprint(K {{ n: 1 }}.f(K {{ n: 2 }}))"
        ));
    }
    // It may fail, which is a reason to keep the check.
    finds(
        "class K { n: Int }\nimpl Eq for K { fn eq(self, other: Self) -> Bool { 1 / self.n == other.n } }\n\
         fn g(a: K, b: K, n: Int) -> Int requires a == b || n > 0 { n }\n\
         fn f(a: K, b: K, n: Int) -> Int { if n > 0 { return g(a: a, b: b, n: n) }\n1 }\n\
         print(f(a: K { n: 0 }, b: K { n: 1 }, n: 1))",
        &[],
        &["g requires a == b || n > 0"],
    );
}

#[test]
fn a_rule_that_reads_an_object() {
    let program = |rule: &str| {
        format!(
            "{NEED}class Limits {{ var max: Int }}\nlet CFG = Limits {{ max: 5 }}\nfn most() -> Int {{ CFG.max }}\n\
             record R {{ n: Int }} where {rule}\n\
             fn f(r: R) -> Int {{ let m = CFG.max\nneed(m - r.n + 1) }}\n\
             let r = R {{ n: 5 }}\nCFG.max = 0\nprint(f(r))"
        )
    };
    for rule in ["n <= CFG.max", "n <= most()"] {
        fails(&program(rule), "need requires n > 0");
    }
}

#[test]
fn what_a_const_is() {
    // Worked out as the program is built, so it is known, and there before
    // any code runs.
    finds(
        "record Sizes { page: Int, name: Str }\n\
         fn below(n: Int, end: Int) -> Int requires n >= 0 && n < end { n }\n\
         print(f(3))\n\
         fn half(n: Int) -> Int requires n > 1 { n / 2 }\n\
         const LIST = (0..half(16)).iter().to_list()\n\
         const SIZES = Sizes { page: 1 << 12, name: \"pages\" }\n\
         fn f(n: Int) -> Int { below(n: n & 7, end: LIST.len()) + below(n: 4095, end: SIZES.page) + below(n: 4, end: SIZES.name.byte_len()) }\n\
         comptime assert(half(LIST.len()) == 4, \"half\")",
        &["below requires n >= 0 && n < end"],
        &[],
    );
}

#[test]
fn either_of_two_trees() {
    needs_more(
        "enum Tree { Leaf(Int), Pair { left: Tree, right: Tree } }\n\
         fn f(t: Tree, n: Int) -> Int { let u = match t { .Leaf(_) => t, .Pair { left, right } => if n > 0 { left } else { right } }\n\
         match u { .Leaf(m) => need(m), .Pair { left: _, right: _ } => 1 } }\n\
         print(f(t: Tree.Leaf(0), n: 1))",
    );
}

#[test]
fn a_queue() {
    finds(
        "class Pool { var kept: List<Int>, invariant kept.len() <= 2 }\n\
         fn Pool.keep(self, n: Int) { if self.kept.len() == 2 { print(self.kept.pop_first()) }\nself.kept.push(n) }\n\
         const OPEN = 1\n\
         fn half(n: Int) -> Int requires n > 0 { n / 2 }\n\
         fn f(n: Int) -> Int { match n { OPEN => half(n), _ => 0 } }\n\
         let p = Pool { kept: [] }\nfor i in 0..4 { p.keep(f(i)) }",
        &[
            "the invariants that Pool.keep keeps",
            "half requires n > 0",
            "the rules of the Pool made here",
        ],
        &[],
    );
}

/// How many of the checks of indexes and of numbers in `source` are proved,
/// and how many there are.
#[track_caller]
fn built_in(source: &str) -> [(usize, usize); 2] {
    crate::compile::tests::agree(source);
    let all = proofs(source)
        .unwrap_or_else(|e| panic!("{e}\n{source}"))
        .built_in;
    [true, false].map(|index| {
        let of = all.iter().filter(|one| one.is_index == index);
        (of.clone().filter(|one| one.is_proved).count(), of.count())
    })
}

#[test]
fn indexes_and_numbers() {
    let all = "fn all(xs: List<Int>) -> Int { var most = 0\nfor i in 0..xs.len() { most = max(most, xs[i]) }\nmost }\n";
    for (code, indexes, numbers) in [
        ("print(all([1, 2]))", (1, 1), (0, 0)),
        // What a function asks for is known in it.
        (
            "fn at(xs: List<Int>, i: Int) -> Int requires i > 0 && i < xs.len() { xs[i - 1] + 1 }\nprint(at(xs: [1, 2], i: 1))",
            (1, 1),
            (1, 2),
        ),
        // It fails: the check stays.
        (
            "fn at(xs: List<Int>, i: Int) -> Int { xs[i] }\nprint(at(xs: [1], i: 1))",
            (0, 1),
            (0, 0),
        ),
        ("fn f(n: U8) -> U8 { n + 250 }\nprint(f(5), f(6))", (0, 0), (0, 1)),
        ("fn f(n: U8) -> U8 { n % 10 * 25 }\nprint(f(255))", (0, 0), (2, 2)),
        (
            "fn f(n: Int) -> Int { 10 / n }\nprint(f(5), f(0))",
            (0, 0),
            (0, 1),
        ),
        (
            "fn f(n: Int) -> Int { if n > 0 { 10 / n } else { -n } }\nprint(f(5), f(-9))",
            (0, 0),
            (1, 2),
        ),
        (
            "fn f(n: Int) -> U32 { u32(1) << n }\nprint(f(5), f(32))",
            (0, 0),
            (0, 1),
        ),
        (
            "fn f(n: Int) -> U32 { u32(9) << (n & 31) }\nprint(f(30), f(33))",
            (0, 0),
            (1, 1),
        ),
        // The lists on the way to one that changes.
        (
            "var g = [[1]]\nfn f(n: Int) { if n >= 0 && n < g.len() { g[n].push(1) } }\nf(0)\nprint(g)",
            (1, 1),
            (0, 0),
        ),
        (
            "var g = [[1]]\nfn f(n: Int) { if n >= 0 && n < g.len() && g[n].len() == 1 { g[n][0] = n } }\nf(0)\nprint(g)",
            (3, 3),
            (0, 0),
        ),
        (
            "var g = [[1]]\nfn f(n: Int) { g[n].push(1) }\nf(0)\nf(1)",
            (0, 1),
            (0, 0),
        ),
        (
            "fn f(i: Int) -> Int { var b = bytes(4)\nif i >= 0 && i < b.len() { b[i] = 7\nb[i] += 250 }\nint(b[0]) }\nprint(f(1), f(3), f(5))",
            (3, 3),
            (0, 1),
        ),
        (
            "class K { var xs: List<Int> }\nfn K.set(self, i: Int) { if i >= 0 && i < self.xs.len() { self.xs[i] = 7\nself.xs[i] += 9 } }\n\
             let k = K { xs: [1, 2] }\nk.set(1)\nprint(k.xs)",
            (2, 2),
            (0, 1),
        ),
        // Eight bits are eight bits, whatever is done with them.
        (
            "const TABLE = bytes(256)\nfn f(a: U8, b: U8) -> U8 { TABLE[int(a) ^ int(b)] }\nprint(f(a: 255, b: 1))",
            (1, 1),
            (0, 0),
        ),
        // An Iter of a range has numbers in the range.
        (
            "fn f(xs: List<Int>) -> Int { var all = 0\nfor i in (0..xs.len()).step_by(2) { all = all ^ xs[i] }\n\
             for i in (0..xs.len()).rev() { all = all ^ xs[i] }\nfor i in (0..xs.len()).iter() { all = all ^ xs[i] }\nall }\n\
             print(f([1, 2, 4]), f([]))",
            (3, 3),
            (0, 0),
        ),
        (
            "fn f(xs: List<Int>) -> Int { var all = 0\nfor i in (0..xs.len() + 1).step_by(2) { all = all ^ xs[i] }\nall }\n\
             print(f([1, 2, 4]), f([1, 2]))",
            (0, 1),
            (1, 1),
        ),
        // What a program has in their place gives anything.
        (
            "fn Range.step_by(self, n: Int) -> Iter<Int> { yield n }\n\
             fn f(xs: List<Int>) -> Int { var all = 0\nfor i in (0..xs.len()).step_by(2) { all = all ^ xs[i] }\nall }\n\
             print(f([1, 2, 4]), f([1]))",
            (0, 1),
            (0, 0),
        ),
        (
            "fn f(s: Str) -> Str { s.split(\",\")[0] }\nprint(f(\"\"))",
            (1, 1),
            (0, 0),
        ),
    ] {
        let source = format!("{}{code}", if code.contains("all(") { all } else { "" });
        assert_eq!(built_in(&source), [indexes, numbers], "{source}");
    }
}

/// A list that a function was lent, that a loop is at, or that an expression
/// has worked out, is shorter once other code took items off it.
#[test]
fn a_list_that_is_lent_shrinks() {
    let before = "class C { var xs: List<Int>, var rows: List<List<Int>> }\n\
                  let c = C { xs: [1, 2], rows: [[1, 2], [3]] }\n\
                  var g = [1, 2]\n\
                  fn cut() -> Int { let _ = c.xs.pop()\nlet _ = c.rows[0].pop()\ng.pop() * 0 }\n\
                  fn both() -> Int { cut() + cut() }\n";
    for code in [
        // What a function was lent, by a global and by an object.
        "fn h(xs: List<Int>) -> Int { if xs.len() == 2 { let i = both()\nxs[i] } else { 7 } }\nprint(h(g))",
        "fn h(xs: List<Int>) -> Int { if xs.len() == 2 { let i = both()\nxs[i] } else { 7 } }\nprint(h(c.xs))",
        "fn h(xs: List<Int>) -> Int { if xs.len() == 2 { let _ = g.pop()\nlet _ = g.pop()\nxs[0] } else { 7 } }\nprint(h(g))",
        "fn h(rows: List<List<Int>>) -> Int { if rows[0].len() == 2 { let i = both()\nrows[0][i] } else { 7 } }\nprint(h(c.rows))",
        "fn h(xs: List<Int>) -> Int { if xs.len() == 2 { for _ in 0..2 { let _ = cut() }\nxs[0] } else { 7 } }\nprint(h(g))",
        "fn C.h(self, xs: List<Int>) -> Int { if xs.len() == 2 { for _ in 0..2 { let _ = self.xs.pop() }\nxs[0] } else { 7 } }\nprint(c.h(c.xs))",
        "fn h<T>(xs: List<T>) -> T { let n = xs.len()\nlet i = both()\nif n == 2 { xs[i] } else { todo(\"no\") } }\nprint(h(g))",
        // Bytes that are secret in one place, and are the same ones in another.
        "class K { var key: Secret<Bytes> }\nlet k = K { key: secret(bytes([1])) }\nfn h(key: Secret<Bytes>) -> Int { if key.len() == 1 { let _ = k.key.pop()\nint(key[0].reveal()) } else { 7 } }\nprint(h(k.key))",
        // By a function that it was passed.
        "fn h(xs: List<Int>, k: fn() -> Int) -> Int { if xs.len() == 2 { let i = await k()\nxs[i] } else { 7 } }\nprint(h(xs: g, k: both))",
        // An item of a loop, and what a `match` names.
        "for r in c.rows { if r.len() == 2 { let i = both()\nprint(r[i]) } }",
        "fn f() { var rows = [[1, 2], [3]]\nfor r in rows { if r.len() == 2 { for _ in 0..2 { let _ = rows[0].pop() }\nprint(r[0]) } } }\nf()",
        "print(match g { xs => if xs.len() == 2 { let i = both()\nxs[i] } else { 7 } })",
        // What was worked out before the rest of an expression.
        "print(if g.len() == 2 { g[both()] } else { 7 })",
        "print(if c.xs.len() == 2 { c.xs[both()] } else { 7 })",
        "fn f() -> Int { var ys = [1]\nys[{ let _ = ys.pop()\n0 }] }\nprint(f())",
        "fn at(xs: List<Int>, i: Int) -> Int { if xs.len() == 2 { xs[i] } else { xs[0] } }\nprint(at(xs: g, i: both()))",
        // A list that moved is still the one that was lent.
        "fn trim(own ys: List<List<Int>>) -> Int { let _ = ys[0].pop()\nlet _ = ys[0].pop()\n0 }\nfn f() -> Int { var rows = [[1, 2]]\nfor q in rows { if q.len() == 2 { let i = trim(rows)\nreturn q[i] } }\n7 }\nprint(f())",
        "fn h(xs: List<Int>) -> Int { var q = take(c.xs)\nif xs.len() == 2 { let _ = q.pop()\nxs[1] } else { 7 } }\nprint(h(c.xs))",
        "fn h(xs: List<Int>, own ys: List<Int>) -> Int { if xs.len() == 2 { let _ = ys.pop()\nxs[1] } else { 7 } }\nprint(h(xs: c.xs, ys: take(c.xs)))",
        "fn rest() -> List<Int> { [c.xs.pop()] }\nif c.xs.len() == 2 { let q = replace(c.xs, rest())\nprint(q[1]) }",
        "fn h(xs: List<Int>) -> Int { var q = [7]\nlet _ = replace(q, take(c.xs))\nif xs.len() == 2 { let _ = q.pop()\nxs[1] } else { 7 } }\nprint(h(c.xs))",
        // A name that is not what it is elsewhere.
        "fn other(take: Int) -> Int { take + 1 }\nfn grab() { for _ in 0..1 { let _ = take(c.xs) } }\nfn h() -> Int { if c.xs.len() == 2 { grab()\nc.xs[1] } else { other(6) } }\nprint(h())",
        "fn h(xs: List<Int>, slice: sync fn() -> List<Int>) -> Int { var q = slice()\nif xs.len() == 2 { let _ = q.pop()\nxs[1] } else { 7 } }\nprint(h(xs: c.xs, slice: fn() { take(c.xs) }))",
        "fn List<Int>.reverse(self) -> List<Int> { take(c.xs) }\nfn h(xs: List<Int>) -> Int { var q = [3].reverse()\nif xs.len() == 2 { let _ = q.pop()\nxs[1] } else { 7 } }\nprint(h(c.xs))",
        "fn inner() -> Int { 0 }\nfn h() -> Int { if c.xs.len() == 2 { let i = inner()\nfn inner() -> Int { let _ = c.xs.pop()\n0 }\nc.xs[1] + i } else { 7 } }\nprint(h() + inner())",
        // An inner function that is called above it.
        "fn h(n: Int) -> Int { let ys = [1, 2]\nlet a = inner()\nif n < 0 || n >= 2 { return a }\nfn inner() -> Int { ys[n] }\ninner() }\nprint(h(5))",
        // One that changes what it was given for good.
        "fn f(own xs: List<Int>) -> Int ensures result == xs.len() { for i in 0..2 { xs.push(i) }\nxs.len() }\nfn h() -> Int { let ys = [1, 2]\nlet i = f([1, 2])\nys[i - 1] }\nprint(h())",
        // A list on the way is looked at again.
        "if c.rows.len() == 2 { c.rows[1].push({ let _ = c.rows.pop()\n5 }) }",
        "fn f() { var rows = [[1], [2]]\nrows[1][0] = { let _ = rows.pop()\n5 } }\nf()",
        // Code that runs later: a function, a `drop`, and what takes an item.
        "fn h(xs: List<Int>) -> Int { if xs.len() != 2 { return 7 }\nlet k = fn() -> Int { xs[1] }\nlet _ = cut()\nk() }\nprint(h(g))",
        "resource R { n: Int }\nfn R.drop(self) { let _ = g.pop() }\nfn h(xs: List<Int>) -> Int { if xs.len() != 2 { return 7 }\n{ let r = R { n: 1 }\nlet _ = r.n }\nxs[1] }\nprint(h(g))",
        "fn it() -> Iter<Int> { if g.len() == 2 { for i in 0..3 { yield g[1] + i } } }\nfor x in it() { print(x)\nlet _ = g.pop() }",
        // The guard of the arm before it.
        "print(if g.len() != 2 { 7 } else { match g { _ if both() == 5 => 7, ys => ys[1] } })",
        // The index is looked at before the numbers.
        "fn f(i: Int) { if i >= 0 && i <= c.xs.len() { c.xs[i - 1] /= i } }\nf(0)",
        "fn f(i: Int) { if i > -5 && i < c.xs.len() { c.xs[i] <<= i } }\nf(-1)",
        "fn at(xs: List<Int>, i: Int) -> Int requires i >= 0 && i < xs.len() { xs[i] }\nprint(if g.len() == 2 { at(xs: g, i: both()) } else { 7 })",
    ] {
        let source = format!("{before}{code}");
        let (_, error) = crate::compile::tests::agree(&source);
        let error = error.unwrap_or_else(|| panic!("it does not fail:\n{source}"));
        let Ok(found) = proofs(&source) else { continue };
        if error.contains("requires") {
            assert_eq!(found.contracts[0].outcome, Outcome::Checked, "{source}");
        }
    }
    // One of its own does not change.
    let own = "fn h(own xs: List<Int>) -> Int { if xs.len() == 2 { let i = both()\nxs[i] } else { 7 } }\nprint(h(list(g)))";
    let named = "fn h(xs: List<Int>) -> Int { let ys = xs\nif ys.len() == 2 { let i = both()\nys[i] } else { 7 } }\nprint(h(g))";
    for code in [own, named] {
        assert_eq!(built_in(&format!("{before}{code}"))[0], (1, 2), "{code}");
    }
}

/// A function with nothing to prove but an index is called with an object
/// whose rules are broken, through one that has a contract.
#[test]
fn a_broken_object_seen_by_a_small_function() {
    let source = "class K { var xs: List<Int>, var n: Int, invariant n >= 0 && n < xs.len() }\n\
                  let k = K { xs: [1], n: 0 }\n\
                  fn peek() -> Int { k.n }\n\
                  fn pick(xs: List<Int>, m: Int) -> Int requires m > 0 { let i = peek()\nif i < xs.len() { xs[i] } else { 0 } }\n\
                  fn K.go(self) -> Int { self.n = -9\nlet x = pick(xs: [1], m: 1)\nself.n = 0\nx }\n\
                  print(k.go())";
    assert_eq!(built_in(source)[0], (0, 1));
}

/// The checks of a function that is too much to follow are shown too.
#[test]
fn a_function_it_gives_up_on() {
    let much = "m = m << b\nm /= 3\nm += a\nlet _ = xs[int(m)]\n";
    let source = format!(
        "fn f(a: U8, b: U8, xs: List<Int>) -> U8 {{ var m = a\nfor _ in 0..3 {{ for _ in 0..3 {{ {much} }} }}\nm }}\nprint(f(a: 0, b: 1, xs: [1]))"
    );
    let [indexes, numbers] = built_in(&source);
    assert_eq!((indexes.1, numbers.1), (1, 3));
}

/// A method that leaves its object's rules broken for a while calls one that
/// has nothing to prove but an index.
#[test]
fn an_index_in_a_broken_object() {
    let source = "class K { var xs: List<Int>, var n: Int, invariant n >= 0 && n < xs.len() }\n\
                  fn K.now(self) -> Int { self.xs[self.n] }\n\
                  fn K.go(self) -> Int { self.n = 9\nlet x = self.now()\nself.n = 0\nx }\n\
                  print(K { xs: [1], n: 0 }.go())";
    assert_eq!(built_in(source)[0], (0, 1));
}

#[test]
fn a_long_range() {
    fails(
        "fn short(n: Int) -> Int requires n < 9_000_000_000_000 { n }\nfn f(r: Range) -> Int { short(r.len()) }\n\
         print(f(0..9_000_000_000_000))",
        "short requires n < 9_000_000_000_000",
    );
}

#[test]
fn a_rule_that_runs_before_a_global_is_there() {
    let most = "let MOST = max(3, 2)\nfn g() -> Int ensures result <= MOST || result > MOST { 1 }\n";
    let there = "MOST has no value yet";
    for (first, then) in [
        (
            "let r = R { n: 1 }\nprint(r.n)\n",
            "record R { n: Int } where n >= g()\n",
        ),
        (
            "print(K { n: 1 } == K { n: 2 })\n",
            "class K { n: Int }\nimpl Eq for K { fn eq(self, other: Self) -> Bool { g() > self.n + other.n } }\n",
        ),
        (
            "let k = K { n: 1 }\nk.n = 2\n",
            "class K { var n: Int, invariant g() > 0 && n > 0 }\n",
        ),
    ] {
        fails(&format!("{first}{most}{then}"), there);
    }
}

#[test]
fn where_the_program_never_comes() {
    let half = "fn half(n: Int) -> Int requires n > 1 { n / 2 }\n";
    for code in [
        // Both of these are not true at once, which has nothing to do with
        // what is asked.
        "fn f(a: Int, b: Int) -> Int { let c = a * 3\nif a < b { if b < c { if c < a { return half(0) } } }\n1 }\nprint(f(a: 1, b: 2))",
        "fn f(a: Int, b: Int) -> Int { if a < b { if a * 2 > b * 2 { return half(1 >> a) } }\n1 }\nprint(f(a: 1, b: 2))",
    ] {
        assert_eq!(mistakes(&format!("{half}{code}")), [], "{code}");
    }
}

/// Made-up numbers, the same ones each time for a `seed`.
struct Dice(u64);

impl Dice {
    fn below(&mut self, n: u64) -> u64 {
        // Knuth's MMIX generator; its high bits are the better ones.
        self.0 = self
            .0
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        (self.0 >> 33) % n
    }

    fn one<'a>(&mut self, of: &[&'a str]) -> &'a str {
        of[self.below(of.len() as u64) as usize]
    }
}

/// Writes a made-up program: functions with contracts on numbers, lists, a
/// record, an object and a type with a rule, that call each other.
struct Writer {
    dice: Dice,
    /// The numbers that can be read where the code is being written.
    numbers: Vec<String>,
    /// The variables that can be changed there.
    vars: Vec<String>,
    /// The functions so far, by their number.
    functions: usize,
    names: usize,
    /// Functions that ask for two numbers to be as they say, each called at
    /// one place.
    asks: String,
    /// Whether an index may be out of its list, and a number overflow.
    wild: bool,
}

impl Writer {
    /// What is asked before `i` is used as an index of `list`: that it is
    /// one, or something else.
    fn before(&mut self, i: &str, list: &str) -> String {
        if !self.wild || self.dice.below(3) == 0 {
            return format!("{i} >= 0 && {i} < {list}.len()");
        }
        match self.dice.below(5) {
            0 => format!("{i} >= 0 && {i} <= {list}.len()"),
            1 => format!("{i} < {list}.len()"),
            2 => format!("{i} >= 0"),
            _ => self.condition(1),
        }
    }

    /// A number that may be too big to be one.
    fn wild_number(&mut self, a: &str) -> String {
        let b = self.number(0);
        match self.dice.below(7) {
            0 => format!("({a} / {b})"),
            1 => format!("({a} % {b})"),
            2 => format!("({a} << {b})"),
            3 => format!("({a} * 3074457345618258602)"),
            4 => format!(
                "int(u8({a} & 255) {} u8({b} & 63))",
                self.dice.one(&["+", "-", "*", "/"])
            ),
            5 => format!(
                "int(u32({a} & 0xffff_ffff) {} u32({b} & 7))",
                self.dice.one(&["+", "-", "*", ">>"])
            ),
            _ => format!("(-{a})"),
        }
    }

    fn number(&mut self, depth: u32) -> String {
        if depth == 0 || self.dice.below(3) == 0 {
            if self.numbers.is_empty() || self.dice.below(3) == 0 {
                return self.dice.one(&["0", "1", "2", "3", "5", "8", "TEN"]).into();
            }
            let i = self.dice.below(self.numbers.len() as u64) as usize;
            return self.numbers[i].clone();
        }
        let a = self.number(depth - 1);
        if self.wild && self.dice.below(6) == 0 {
            return self.wild_number(&a);
        }
        match self.dice.below(10) {
            0..=2 => format!("({a} + {})", self.number(depth - 1)),
            3 | 4 => format!("({a} - {})", self.number(depth - 1)),
            5 => format!("({a} * {})", self.dice.one(&["2", "3", "-1"])),
            6 => format!("({a} / {})", self.dice.one(&["2", "3", "4"])),
            7 => format!("({a} % {})", self.dice.one(&["2", "3", "4"])),
            8 => format!(
                "{}({a}, {})",
                self.dice.one(&["min", "max"]),
                self.number(depth - 1)
            ),
            _ => {
                let so = self.condition(0);
                format!("(if {so} {{ {a} }} else {{ {} }})", self.number(depth - 1))
            }
        }
    }

    fn condition(&mut self, depth: u32) -> String {
        if depth == 0 || self.dice.below(3) > 0 {
            let compare = self.dice.one(&["<", "<=", ">=", ">", "==", "!=", ">=", "<="]);
            let (a, b) = (self.number(1), self.number(1));
            return format!("{a} {compare} {b}");
        }
        let (a, b) = (self.condition(depth - 1), self.condition(depth - 1));
        match self.dice.below(3) {
            0 => format!("({a}) && ({b})"),
            1 => format!("({a}) || ({b})"),
            _ => format!("!({a})"),
        }
    }

    fn name(&mut self, of: &str) -> String {
        self.names += 1;
        format!("{of}{}", self.names)
    }

    /// `code`, and then a contract that a number is still what it was, which
    /// is where the prover could be wrong about what `code` changes.
    fn asked(&mut self, code: impl FnOnce(&mut Self, &mut String), out: &mut String) {
        let (was, i) = (self.name("was"), self.names);
        let what = self.number(0);
        out.push_str(&format!("let {was} = {what}\n"));
        code(self, out);
        // Some ask the same function, which only some of its calls are right
        // for.
        if self.dice.below(3) == 0 {
            let same = self.dice.one(&["equal", "no_less", "no_more"]);
            out.push_str(&format!("let _ = {same}(a: {what}, b: {was})\n"));
            return;
        }
        out.push_str(&format!("let _ = ask{i}(a{i}: {what}, b{i}: {was})\n"));
        let is = self.dice.one(&["==", "==", ">=", "<="]);
        self.asks.push_str(&format!(
            "fn ask{i}(a{i}: Int, b{i}: Int) -> Int\nrequires a{i} {is} b{i}\n{{ a{i} }}\n"
        ));
    }

    /// Statements, in a function that has `span`, `cell` and `xs`.
    fn statements(&mut self, depth: u32, out: &mut String) {
        for _ in 0..=self.dice.below(3) {
            match self.dice.below(2) {
                0 => self.statement(depth, out),
                _ => self.asked(|writer, out| writer.statement(depth, out), out),
            }
        }
    }

    fn statement(&mut self, depth: u32, out: &mut String) {
        let known = self.numbers.len();
        let vars = self.vars.clone();
        let var = vars[self.dice.below(vars.len() as u64) as usize].clone();
        // Lists that others have too get shorter.
        if self.dice.below(8) == 0 {
            let at = self.dice.below(3);
            out.push_str(&match self.dice.below(14) {
                    0 | 1 => format!("{var} = trim()\n"),
7 => format!(
 "if xs.len() > {at} {{ var q = take(left)\nif q.len() > 0 {{ let _ = q.pop() }}\nleft = q\n{var} = xs[{at}] }}\n"
),
8 => format!("if left.len() > {at} {{ {var} = match left {{ _ if trim() == 5 => 0, l => l[{at}] }} }}\n"),
9 => format!("if xs.len() > {at} {{ let k = fn() -> Int {{ xs[{at}] }}\nlet _ = trim()\n{var} = k() }}\n"),
10 => {
 let i = self.number(0);
 let op = self.dice.one(&["/=", "<<=", "+=", "%="]);
 format!("if {i} >= -1 && {i} <= ys.len() {{ ys[{i} - {at}] {op} {i} }}\n")
}
11 => format!("if left.len() > {at} {{ let q = replace(left, [trim(), 2, 3])\n{var} = q[{at}] }}\n"),
    12 => {
 let (i, n) = (self.number(1), self.number(1));
 let so = self.before(&i, "grid");
 format!("if {so} {{ grid[{i}].push({n})\nif grid[{i}].len() > {at} {{ grid[{i}][{at}] = {n} + trim() }} }}\n")
}
13 => format!("if rest.len() > {at} {{ rest[{at}].push(trim()) }}\n"),
                2 => format!("if xs.len() > {at} {{ let i = trim()\n{var} = xs[{at} + i] }}\n"),
                    3 => format!("if left.len() > {at} {{ {var} = left[{at} + trim()] }}\n"),
                    4 => format!("for r in rest {{ if r.len() > {at} {{ let i = trim()\n{var} = r[{at} + i] }} }}\n"),
                    5 => format!("{var} = match left {{ l => if l.len() > {at} {{ let i = trim()\nl[{at} + i] }} else {{ 0 }} }}\n"),
                    _ => format!("if xs.len() > {at} {{ {var} = item(xs: xs, i: {at} + trim()) }}\n"),
                });
            return;
        }
        match self.dice.below(if depth == 0 { 16 } else { 21 }) {
            0 | 1 => out.push_str(&format!("{var} = {}\n", self.number(2))),
            2 => out.push_str(&format!(
                "{var} {} {}\n",
                self.dice.one(&["+=", "-="]),
                self.number(1)
            )),
            3 => out.push_str(&format!("ys.push({})\n", self.number(1))),
            // Up to where the list ends, and one more.
            4 if self.wild && self.dice.below(2) == 0 => {
                let list = self.dice.one(&["ys", "bag.items"]);
                let so = self.before("at", list);
                let n = self.number(0);
                let what = self.dice.one(&["=", "+="]);
                out.push_str(&format!(
                    "for at in 0..{list}.len() + 1 {{ if {so} {{ {list}[at] {what} {n}\n{var} = {list}[at] }} }}\n"
                ));
            }
            4 => {
                let i = self.number(1);
                let so = self.before(&i, "ys");
                out.push_str(&format!("if {so} {{ {var} = ys[{i}] }}\n"));
            }
            5 => {
                let n = self.number(1);
                let call = self.dice.one(&["cell.set", "cell.raise", "cell.fill"]);
                out.push_str(&format!("{call}({n})\n"));
            }
            6 => out.push_str(&format!("cell.n = {}\n", self.number(1))),
            7 => {
                let call = self.call();
                out.push_str(&format!("{var} = {call}\n"));
            }
            8 => {
                let list = self.dice.one(&["ys", "bag.items"]);
                let (i, n) = (self.number(1), self.number(1));
                let so = self.before(&i, list);
                out.push_str(&match self.dice.below(4) {
                    0 => format!("if {list}.len() > 1 {{ {var} = {list}.pop() }}\n"),
                    1 => format!("if {so} {{ {list}[{i}] = {n} }}\n"),
                    2 => format!("if {n} > 3 {{ {list} = [{i}] }}\n"),
                    _ => format!("{list}.push({n})\n{var} = {list}[{list}.len() - 1]\n"),
                });
            }
            9 => {
                let (k, n) = (self.number(0), self.number(1));
                out.push_str(&match self.dice.below(5) {
                    0 => format!("seen.insert({k}, {n})\n"),
                    1 => format!("seen[{k}] = {n}\n"),
                    2 => format!("if seen.contains_key({k}) {{ {var} = seen[{k}] }}\n"),
                    3 => format!("if seen.remove({k}) == None {{ {var} = seen.len() }}\n"),
                    _ => "if seen.len() > 2 { seen.clear() }\n".into(),
                });
            }
            10 => {
                // What the list was stays so, whatever happens to it.
                let was = self.name("was");
                out.push_str(&format!(
                    "let {was} = cell.items\ncell.fill({})\n",
                    self.number(1)
                ));
                out.push_str(&format!("{var} = {was}.len()\n"));
            }
            11 => {
                // What it is passed changes what is here.
                let n = self.number(1);
                let code = match self.dice.below(4) {
                    0 => format!("{var} = x"),
                    1 => format!("cell.n = {n}"),
                    2 => "cell.raise(x)".into(),
                    _ => "ys.push(x)".into(),
                };
                let given = format!("fn(x) {{\n{code}\nx }}");
                out.push_str(&match self.dice.below(3) {
                    0 => format!("let _ = twice({given})\n"),
                    1 => format!("let _ = twice(same({given}))\n"),
                    _ => format!("for y in [1, 2].iter().map({given}) {{ let _ = y }}\n"),
                });
            }
            12 => {
                // A condition that changes something, or a guard.
                let (n, m) = (self.number(1), self.number(0));
                let does = match self.dice.below(4) {
                    0 => format!("{{ {var} = {n}\n{var} > {m} }}"),
                    1 => format!("cell.lower({m}) > {n}"),
                    2 => format!("grid.len() > 1 && grid.pop().len() > {m}"),
                    _ => format!("bag.take({m}) > {n}"),
                };
                let so = self.condition(0);
                let then = self.number(1);
                out.push_str(&match self.dice.below(3) {
                        0 => format!("if ({so}) && {does} {{ {var} = {then} }}\n"),
                        1 => format!("if ({so}) || {does} {{ {var} = {then} }}\n"),
                        _ => {
                            let (x, y) = (self.name("x"), self.name("x"));
                            format!("{var} = match pick({n}) {{\nSome({x}) if {does} => {x}\nSome({y}) => {y} + {var}\nNone => {then}\n}}\n")
                        }
                    });
            }
            13 => {
                // An Iter that is made here and gone through later.
                let (it, x) = (self.name("it"), self.name("x"));
                let (n, m) = (self.number(1), self.number(1));
                out.push_str(&format!(
                        "let {it} = steps(cell: cell, bag: bag, k: {n})\n{var} = {m}\nfor {x} in {it} {{\n{var} += {x}\n"
                    ));
                self.numbers.push(x);
                let call = self.number(1);
                self.numbers.truncate(known);
                out.push_str(&format!("if {var} > {m} {{ bag.n = {call} }}\n}}\n"));
            }
            14 => {
                let (n, m) = (self.number(1), self.number(1));
                out.push_str(&match self.dice.below(4) {
                    0 => format!("if grid.len() > 1 {{ grid[0].push(grid.pop().len() + {n}) }}\n"),
                    1 => format!("grid.push([{n}, {m}])\n"),
                    2 => format!("if grid.len() > 0 && grid[0].len() > 0 {{ grid[0][0] = {n} }}\n"),
                    _ => format!("if grid.len() > 1 {{ {var} = grid.pop().len() }}\n"),
                });
            }
            15 => {
                let n = self.number(0);
                out.push_str(&match self.dice.below(3) {
                    0 => format!("cell.n += cell.lower({n})\n"),
                    1 => format!("{var} -= bag.take({n})\n"),
                    _ => format!("bag.n += bag.take({n})\n"),
                });
            }
            16 => {
                let so = self.condition(1);
                out.push_str(&format!("if {so} {{\n"));
                self.statements(depth - 1, out);
                if self.dice.below(2) == 0 {
                    out.push_str("} else {\n");
                    self.statements(depth - 1, out);
                }
                out.push_str("}\n");
            }
            17 => {
                let i = self.name("i");
                let to = self.dice.one(&["3", "ys.len()", "span.from", "TEN"]);
                out.push_str(&format!("for {i} in 0..min({to}, 20) {{\nlet _ = {i}\n"));
                self.numbers.push(i);
                self.statements(depth - 1, out);
                self.numbers.truncate(known);
                out.push_str("}\n");
            }
            18 => {
                // It ends, whatever its rounds do.
                let left = self.name("left");
                let so = self.condition(0);
                out.push_str(&format!(
                    "var {left} = {}\nwhile {left} > 0 && ({so}) {{\n{left} -= 1\n",
                    self.dice.one(&["2", "5", "9"])
                ));
                self.numbers.push(left);
                self.statements(depth - 1, out);
                let so = self.condition(0);
                let leaves = self.dice.one(&["break", "continue", "return 0", "ys.push(1)"]);
                out.push_str(&format!("if {so} {{ {leaves} }}\n}}\n"));
                self.numbers.truncate(known);
            }
            19 => {
                let (from, to) = (self.number(1), self.number(1));
                let new = self.name("span");
                out.push_str(&format!("let {new} = Span {{ from: {from}, to: {to} }}\n"));
                out.push_str(&format!("{var} = {new}.to - {new}.from\n"));
                self.numbers.extend([format!("{new}.from"), format!("{new}.to")]);
                self.statements(depth - 1, out);
                self.numbers.truncate(known);
            }
            _ => {
                let x = self.name("x");
                out.push_str(&format!(
                    "match pick({}) {{\nSome({x}) => {{\n{var} = {x}\n",
                    self.number(1)
                ));
                self.numbers.push(x);
                self.statements(depth - 1, out);
                self.numbers.truncate(known);
                out.push_str("}\nNone => {}\n}\n");
            }
        }
    }

    /// A call of one of the functions.
    fn call(&mut self) -> String {
        if self.functions == 0 || self.dice.below(4) == 0 {
            return format!("int(Small({}))", self.number(1));
        }
        let f = self.dice.below(self.functions as u64);
        let (n, m) = (self.number(1), self.number(1));
        let xs = self.dice.one(&["ys", "left", "xs"]);
        format!("f{f}(n: {n}, m: {m}, xs: {xs}, span: span, cell: cell)")
    }

    fn function(&mut self) -> String {
        let given = ["n", "m", "xs.len()", "span.from", "span.to", "cell.n"];
        let mut out = format!(
            "fn f{}(n: Int, m: Int, xs: List<Int>, span: Span, cell: Cell) -> Int\n",
            self.functions
        );
        self.numbers = given.map(String::from).to_vec();
        for _ in 0..self.dice.below(3) {
            out.push_str(&format!("requires {}\n", self.condition(1)));
        }
        self.numbers
            .extend(["result", "result", "result"].map(String::from));
        for _ in 0..=self.dice.below(2) {
            out.push_str(&format!("ensures {}\n", self.condition(1)));
        }
        self.numbers.truncate(given.len());
        out.push_str(&format!(
            "{{\nvar a = {}\nvar b = {}\na += n - n\nb += m - m\n",
            self.number(1),
            self.number(1)
        ));
        out.push_str("var ys = list(xs)\nys.push(span.from + cell.n)\n");
        out.push_str(
            "var seen: Map<Int, Int> = Map.new()\nseen.insert(m, 1)\nlet bag = Bag { items: [1, 2], n: a }\nbag.n += 1\nvar grid = [[m], [1, 2]]\ngrid.push([0])\n",
        );
        self.numbers.extend(
            [
                "a",
                "b",
                "ys.len()",
                "a",
                "b",
                "seen.len()",
                "bag.items.len()",
                "grid.len()",
                "bag.n",
            ]
            .map(String::from),
        );
        self.vars = vec!["a".into(), "b".into()];
        self.statements(2, &mut out);
        out.push_str(&format!(
            "let _ = (a, b, ys, seen, bag, grid)\n{}\n}}\n",
            self.number(1)
        ));
        self.functions += 1;
        out
    }

    fn program(seed: u64) -> String {
        let mut writer = Writer {
            dice: Dice(seed),
            numbers: Vec::new(),
            vars: Vec::new(),
            functions: 0,
            names: 0,
            asks: String::new(),
            wild: seed.is_multiple_of(2),
        };
        let on = |writer: &mut Writer, names: &[&str]| {
            writer.numbers = names.iter().map(|name| name.to_string()).collect();
            writer.condition(1)
        };
        let small = on(&mut writer, &["self", "self"]);
        let span = on(&mut writer, &["from", "to"]);
        let mut cell = on(&mut writer, &["n", "n", "items.len()"]);
        if writer.dice.below(2) == 0 {
            cell = format!(
                "{cell}, invariant {}",
                on(&mut writer, &["n", "items.len()", "1"])
            );
        }
        writer.numbers = vec!["self.n".into(), "k".into()];
        let (set, raised) = (writer.number(2), writer.condition(1));
        let raise = writer
            .dice
            .one(&["self.n += k", "self.n = max(self.n, k)", "self.n -= k"]);
        let some = on(&mut writer, &["x", "x", "k"]);
        let healed = writer.dice.one(&[
            "self.n = self.at.len()",
            "let _ = int(Small(self.n - self.at.len()))",
            "self.n += 1",
        ]);
        let steps = on(&mut writer, &["bag.n", "cell.n", "k", "bag.n"]);
        let mut out = format!(
            "const TEN = 10\n\
             type Small = Int where {small}\n\
             record Span {{ from: Int, to: Int }} where {span}\n\
             var left = [1, 2, 3, 4]\nvar rest = [[1, 2, 3], [4]]\n\
             fn trim() -> Int {{ if left.len() > 0 {{ let _ = left.pop() }}\nif rest[0].len() > 0 {{ rest[0].pop() * 0 }} else {{ 0 }} }}\n\
             fn item(xs: List<Int>, i: Int) -> Int {{ if i < xs.len() && i >= 0 {{ xs[i] }} else {{ -1 }} }}\n\
             class Bag {{ var items: List<Int>, var n: Int }}\n\
             class Cell {{ var n: Int, var items: List<Int>, invariant {cell} }}\n\
             fn Cell.set(self, k: Int) {{ self.n = k\nself.n = {set} }}\n\
             fn Cell.raise(self, k: Int) {{ if {raised} {{ {raise} }} }}\n\
             fn Cell.fill(self, k: Int) {{ for i in 0..min(k, 4) {{ self.items.push(i)\nself.n += i }} }}\n\
             fn Cell.lower(self, k: Int) -> Int {{ if self.n > k {{ self.n -= 1 }}\nself.n }}\n\
             fn Bag.take(self, k: Int) -> Int {{ if self.items.len() > 1 {{ self.n = k\nself.items.pop() }} else {{ k }} }}\n\
             fn Bag.drain(self, k: Int) {{ for i in 0..3 {{ if self.items.len() > 1 && self.items.pop() > k {{ self.n = i }} }} }}\n\
             class Held {{ var at: Map<Int, Int>, var n: Int, invariant n == at.len() }}\n\
             fn Held.fill(self, k: Int) {{ for i in 0..min(k, 3) {{ self.at.insert(i, k)\n{healed} }}\nself.n = self.at.len() }}\n\
             fn steps(cell: Cell, bag: Bag, k: Int) -> Iter<Int>\n             requires {steps}\n{{ yield 1\ncell.set(k)\nyield 2\nbag.n = k\nyield 3 }}\n\
             fn equal(a: Int, b: Int) -> Int\nrequires a == b\n{{ a - b }}\n\
             fn no_less(a: Int, b: Int) -> Int\nrequires a >= b\n{{ a - b }}\n\
             fn no_more(a: Int, b: Int) -> Int\nrequires a <= b\n{{ a - b }}\n\
             fn twice(g: fn(Int) -> Int) -> Int {{ await g(1) + await g(2) }}\n\
             fn same(g: fn(Int) -> Int) -> fn(Int) -> Int {{ g }}\n\
             fn pick(k: Int) -> Option<Int>\n\
             ensures Some(x) => ({some}) && x == x\n{{ if k > 3 {{ Some(k - 3) }} else if k < 0 {{ Some(k) }} else {{ None }} }}\n"
        );
        for _ in 0..3 {
            out.push_str(&writer.function());
        }
        let one = |writer: &mut Writer| {
            writer
                .dice
                .one(&["-7", "-1", "0", "1", "2", "4", "9", "30", "9223372036854775807"])
        };
        for i in 0..3 {
            let (n, m, from, to, held) = (
                one(&mut writer),
                one(&mut writer),
                one(&mut writer),
                one(&mut writer),
                one(&mut writer),
            );
            out.push_str(&format!(
                "print(f{i}(n: {n}, m: {m}, xs: [4, 5, 6], span: Span {{ from: {from}, to: {to} }}, cell: Cell {{ n: {held}, items: [] }}))\n"
            ));
        }
        writer.numbers = vec!["a".into(), "a".into(), "held.n".into(), "bag.n".into()];
        let (n, m, k) = (writer.number(1), writer.number(1), writer.number(1));
        let mut made = String::new();
        let goes = writer.dice.one(&[
            "g()\n",
            "if a > 1 { g() }\n",
            "held.fill(a)\nlet _ = g\n",
            "let _ = g\n",
        ]);
        writer.asked(|_, out| out.push_str(goes), &mut made);
        out.push_str(&format!(
            "let held = Held {{ at: Map(), n: 0 }}\nlet bag = Bag {{ items: [1, 2, 3], n: 1 }}\n\
             for i in 0..3 {{\nvar a = i\nlet g = fn() {{ a = {n} }}\nheld.fill(a)\n\
             {}\nprint(int(Small({m})))\nbag.drain(a)\nprint(int(Small({k})))\n}}\n",
            made
        ));
        out.push_str(&writer.asks);
        out
    }
}

/// A contract that failed.
enum Failed {
    /// `f1 requires n > 0`.
    Contract(String),
    /// The type whose rule was broken.
    Rule(String),
}

impl Failed {
    /// The one that `error` is of.
    fn read(error: &str) -> Option<Failed> {
        let what = error.split_once(": ").map_or(error, |(_, what)| what);
        let what = what.split(", but ").next()?;
        let (name, rest) = what.split_once(' ')?;
        match rest.split_once(' ')?.0 {
            "requires" | "ensures" => Some(Failed::Contract(what.into())),
            "needs" => Some(Failed::Rule(name.into())),
            _ => None,
        }
    }

    /// `source`, with a condition in its place that is true.
    fn without(&self, source: &str) -> String {
        let mut out = String::new();
        for line in source.lines() {
            let line = match self {
                Failed::Contract(what) if *line == what[what.find(' ').unwrap() + 1..] => {
                    format!("{} 1 == 1", line.split(' ').next().unwrap())
                }
                Failed::Rule(name) if line.split(' ').nth(1) == Some(name) => {
                    match line.split_once(" where ") {
                        Some((start, _)) if name == "Small" => format!("{start} where self == self"),
                        Some((start, _)) => format!("{start} where from <= max(from, to)"),
                        // `n == n`, for what the invariant says.
                        None => format!("{}invariant n == n }}", line.split_once("invariant ").unwrap().0),
                    }
                }
                _ => line.into(),
            };
            out.push_str(&line);
            out.push('\n');
        }
        out
    }
}

/// How many made-up programs are tried: more with `SQUIRE_PROGRAMS`.
const PROGRAMS: u64 = 12;

#[test]
fn nothing_proved_fails() {
    let number = |name: &str| std::env::var(name).ok().and_then(|n| n.parse::<u64>().ok());
    let programs = number("SQUIRE_PROGRAMS").unwrap_or(PROGRAMS);
    let first = number("SQUIRE_FIRST").unwrap_or(0);
    let (mut proved, mut all) = (0, 0);
    let (mut failures, mut others, mut skipped) = (0, 0, 0);
    let mut why = String::new();
    for seed in first..first + programs {
        let mut source = Writer::program(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15));
        let mut round = 0;
        // The checks that fail are taken out one by one, to get further.
        while round < 40 {
            // One may have a mistake of another kind: a name it never uses.
            let found = match try_checks(&source) {
                Ok(found) => found,
                Err(error) => {
                    if round == 0 {
                        skipped += 1;
                        why = format!("{error}\n{source}");
                    }
                    break;
                }
            };
            if round == 0 {
                proved += found
                    .iter()
                    .filter(|(_, outcome)| *outcome == Outcome::Proved)
                    .count();
                all += found.len();
            }
            round += 1;
            let (_, error) = crate::compile::tests::interpret(&source);
            let Some(error) = error else {
                crate::compile::tests::agree(&source);
                break;
            };
            let Some(failed) = Failed::read(&error) else {
                // An index or an overflow: a check that was left out would
                // not fail in the compiled program.
                others += 1;
                crate::compile::tests::agree(&source);
                break;
            };
            failures += 1;
            match &failed {
                Failed::Contract(what) => {
                    let known = found.iter().find(|(shown, _)| shown == what);
                    let (_, outcome) = known.unwrap_or_else(|| panic!("no {what} for {error}\n{source}"));
                    match outcome {
                        // The compiled program checks this call too.
                        Outcome::InPart(_) => drop(crate::compile::tests::agree(&source)),
                        _ => assert_eq!(*outcome, Outcome::Checked, "seed {seed}: {error}\n{source}"),
                    }
                }
                // Which of the places that check it failed, the error does
                // not say, but the compiled program does the same.
                Failed::Rule(_) => drop(crate::compile::tests::agree(&source)),
            }
            source = failed.without(&source);
        }
    }
    println!("{proved} of {all} proved, {failures} failures, {others} of other kinds, {skipped} skipped");
    // If not, these programs say nothing.
    assert!(
        skipped * 4 < programs,
        "{skipped} of {programs} skipped, as this one: {why}"
    );
    assert!(proved * 10 > all, "{proved} of {all} proved");
    assert!(failures > programs * 2, "{failures} failures in {programs}");
}

/// What each condition of an if says is known in those after it and in the
/// block, and nothing of it in the else.
#[test]
fn conditions_that_name_parts() {
    let small = "fn small(n: Int) -> Int requires n >= 0 && n < 10 { n }\n";
    let known = |code: &str| {
        finds(
            &format!("{small}{code}"),
            &["small requires n >= 0 && n < 10"],
            &[],
        )
    };
    let open = |code: &str| {
        finds(
            &format!("{small}{code}"),
            &[],
            &["small requires n >= 0 && n < 10"],
        )
    };
    known(
        "fn f(x: Option<Int>, y: Int) -> Int { if y < 10 and let Some(n) = x and n < y && n >= 0 { small(n) } else { 0 } }",
    );
    known(
        "fn f(x: Option<Int>, y: Int) -> Int { if let m = y - 1 and m > 0 && m < 5 and let Some(_) = x { small(y) } else { 0 } }",
    );
    known(
        "fn f(x: Option<Int>, y: Int) -> Int { if y >= 0 && y < 10 { if let Some(n) = x and n > y { n } else { small(y) } } else { 0 } }",
    );
    open(
        "fn f(x: Option<Int>, y: Int) -> Int { if let Some(n) = x and y >= 0 && y < 10 { n } else { small(y) } }",
    );
    open(
        "fn f(x: Option<Int>, y: Int) -> Int { if let Some(n) = x and n >= 0 && y < 10 { small(n) } else { 0 } }",
    );
    known(
        "fn f(xs: List<Int>) -> Int { var i = 0\nwhile let Some(x) = xs.get(i) and i < 9 { i += 1\nif x == 0 { return small(i) } }\n0 }",
    );
}

/// `_` is no variable, and a name in each side of an `|` is one.
#[test]
fn names_of_two_values() {
    finds(
        "fn many(n: Int) -> List<Int> { [n] }
fn maybe(n: Int) -> Option<Int> { if n > 0 { Some(n) } else { None } }
enum Way { Left(Int), Right(Int), Neither }
fn half(n: Int) -> Int requires n > 0 { n / 2 }
fn all(n: Int) {
    let _ = many(n)
    if n > 2 { let _ = maybe(n) }
}
fn of(way: Way) -> Int {
    match way {
        .Left(n) | .Right(n) if n > 0 => half(n),
        _ => 0,
    }
}
all(3)
print(of(.Left(1)), of(.Right(2)), of(.Neither))",
        &["half requires n > 0"],
        &[],
    );
}
