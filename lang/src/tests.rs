//! Whole programs through a session: parse, check, run, show.

use crate::session::{Outcome, Session};

/// Evaluate each input in one session, for the lines of the last.
fn eval(inputs: &[&str]) -> Vec<String> {
    let mut session = Session::default();
    let mut last = Vec::new();
    for input in inputs {
        match session.eval(input) {
            Outcome::Done(lines) => {
                for line in &lines {
                    has_a_code(line);
                }
                last = lines.iter().map(|line| without_purity(line).into()).collect();
            }
            Outcome::Incomplete => panic!("{input:?} is incomplete"),
        }
    }
    last
}

/// `line`, without the end that says whether a function is pure: that has
/// tests of its own, in `purity_tests.rs`.
fn without_purity(line: &str) -> &str {
    [", not pure", ", pure", ", pure if its arguments are"]
        .iter()
        .find_map(|end| line.strip_suffix(end))
        .unwrap_or(line)
}

/// Every type error has a code of its own (see `crate::diag`).
fn has_a_code(line: &str) {
    let Some(message) = line.strip_prefix("type error: ") else {
        return;
    };
    let code = crate::diag::classify(crate::diag::Kind::Type, message);
    assert!(
        code != "type",
        "no code for this error: add one in lang/parser/codes.sq: {message}"
    );
}

fn one(input: &str) -> String {
    let lines = eval(&[input]);
    assert_eq!(lines.len(), 1, "{input:?} gave {lines:?}");
    lines[0].clone()
}

#[test]
fn expressions_show_their_value_and_type() {
    assert_eq!(one("1 + 2 * 3"), "7 : Int");
    assert_eq!(one("7 / 2"), "3 : Int");
    assert_eq!(one("-7 % 3"), "-1 : Int");
    assert_eq!(one("1.5 * 2.0"), "3.0 : Float");
    assert_eq!(one("\"a\" + \"b\""), "\"ab\" : Str");
    assert_eq!(one("[1, 2] + [3]"), "[1, 2, 3] : List<Int>");
    assert_eq!(one("1 < 2 && !(2 == 3)"), "true : Bool");
    assert_eq!(one("0..3"), "0..3 : Range");
    assert_eq!(one("if 1 > 2 { \"yes\" } else { \"no\" }"), "\"no\" : Str");
    assert_eq!(one("fn(x: Int) { x }"), "fn(x) : fn(Int) -> Int");
    assert_eq!(one("print(\"hi\", 1, [true])"), "hi 1 [true]");
    assert!(eval(&["nil"]).is_empty());
}

#[test]
fn definitions_last_and_show_their_types() {
    assert_eq!(one("let x = 41"), "x : Int");
    assert_eq!(eval(&["var x = 41", "x += 1", "x"]), ["42 : Int"]);
    assert_eq!(
        eval(&[
            "fn fib(n: Int) -> Int { if n < 2 { n } else { fib(n - 1) + fib(n - 2) } }",
            "fib(20)"
        ]),
        ["6765 : Int"]
    );
    // The result type can be inferred.
    assert_eq!(
        one("fn double(x: Float) { x * 2.0 }"),
        "double : fn(Float) -> Float"
    );
    assert_eq!(
        one("fn first<T>(xs: List<T>) -> T { xs[0] }"),
        "first : fn<T>(List<T>) -> T"
    );
    assert_eq!(
        eval(&["fn first<T>(xs: List<T>) -> T { xs[0] }", "first([\"a\"])"]),
        ["\"a\" : Str"]
    );
}

#[test]
fn the_prelude_works() {
    assert_eq!(
        one("[1, 2, 3].iter().map(fn(x) { x * 10 }).to_list()"),
        "[10, 20, 30] : List<Int>"
    );
    assert_eq!(
        one("list(0..10).iter().filter(fn(x) { x % 2 == 0 }).sum()"),
        "20 : Int"
    );
    assert_eq!(
        one("[\"a\", \"b\"].iter().map(fn(s) { s + \"!\" }).to_list().reverse()"),
        "[\"b!\", \"a!\"] : List<Str>"
    );
    assert_eq!(one("[1, 2].contains(2)"), "true : Bool");
    assert_eq!(
        one("[3, 1, 2].sort().iter().map(str).to_list().join(\",\")"),
        "\"1,2,3\" : Str"
    );
    assert_eq!(
        one("[3, 1, 2].sort().iter().map(fn(x) { str(x) }).to_list().join(\",\")"),
        "\"1,2,3\" : Str"
    );
}

#[test]
fn loops_and_closures() {
    let program = "
        var total = 0
        for i in 0..5 {
            if i == 3 { continue }
            total += i
        }
        var n = 0
        while true {
            n += 1
            if n > 10 { break }
        }
        var adders = []
        for i in 0..3 { adders.push(fn(x: Int) { x + i }) }
        print(total, n, adders.iter().map(fn(f) { f(10) }).to_list())
    ";
    assert_eq!(
        eval(&[program]),
        [
            "total : Int",
            "n : Int",
            "adders : List<fn(Int) -> Int>",
            "7 11 [10, 11, 12]"
        ]
    );
}

#[test]
fn closures_count() {
    let program = "
        fn counter() -> fn() -> Int {
            var n = 0
            fn() { n += 1; n }
        }
        let c = counter()
        c(); c()
        c()
    ";
    assert_eq!(eval(&[program]).last().unwrap(), "3 : Int");
}

#[test]
fn an_underscore_is_no_name() {
    let error = "type error: _ is no name: it drops a value on purpose, so give the value a name to use it";
    for code in [
        "fn f() -> Int { let _ = 5; _ + 1 }",
        "fn f() { var _ = 5; _ = 7 }",
        "record P { x: Int }; fn f(p: P) -> Int { let _ = p; _.x }",
    ] {
        assert_eq!(eval(&[code]).last().unwrap(), error, "{code}");
    }
    assert_eq!(eval(&["let _ = 5", "_ + 1"]).last().unwrap(), error);
}

#[test]
fn type_errors_stop_a_program_before_it_runs() {
    assert_eq!(
        one("1 + \"a\""),
        "type error: cannot use + on Int and Str: str(x) makes a string"
    );
    assert_eq!(
        one("1 + 1.5"),
        "type error: cannot use + on Int and Float: float(x) and int(x) convert"
    );
    assert_eq!(
        one("print(\"ran\"); 1 + true"),
        "type error: cannot use + on Int and Bool"
    );
    assert_eq!(
        one("if 1 { 2 }"),
        "type error: the condition should be Bool, not Int"
    );
    assert_eq!(one("let x: Int = \"a\""), "type error: x should be Int, not Str");
    assert_eq!(one("y"), "type error: y is not defined");
    assert_eq!(
        one("fn f(x) { x }"),
        "type error: f: give the parameter x a type, like x: Int"
    );
    assert_eq!(
        one("[1, \"a\"]"),
        "type error: item 1 of the list should be Int, not Str"
    );
    assert_eq!(
        one("let xs = []"),
        "type error: cannot tell the type of xs (List<_>): add a type, like let xs: List<Int> = []"
    );
    assert_eq!(one("let xs: List<Int> = []"), "xs : List<Int>");
    assert_eq!(one("break"), "type error: break outside a loop");
    assert_eq!(one("return 1"), "type error: return outside a function");
    assert_eq!(
        one("fn f(x: Int) -> Str { x }"),
        "type error: f should return Str, but its last line is Int"
    );
    assert_eq!(
        one("(1).len()"),
        "type error: len: takes a list, Bytes or range, not Int"
    );
    assert_eq!(
        one("let print = 1"),
        "type error: print is built in: pick another name"
    );
    assert_eq!(
        one("let f = print"),
        "type error: print is built in: call it, or pass fn(x) { print(x) } instead"
    );
    // A built-in function's name is a function only where one is wanted.
    assert_eq!(
        one("print(u32)"),
        "type error: u32 is built in: call it, or pass fn(x) { u32(x) } instead"
    );
    assert_eq!(
        one("[true].iter().map(assert).count()"),
        "type error: assert is built in: call it, or pass fn(x) { assert(x) } instead"
    );
    assert_eq!(
        one(r#"["a"].iter().map(u32).to_list()"#),
        "type error: u32: the argument or a Char should be an integer, not Str"
    );
    assert_eq!(
        one("[1].iter().map(max).to_list()"),
        "type error: argument 1 of Iter.map should be fn(Int) -> _, not fn(_, _) -> _"
    );
    assert_eq!(
        one("fn f(x: Int) -> Int { x }; f(1, 2)"),
        "type error: f takes 1 argument, not 2"
    );
    assert_eq!(
        one("fn f<T>(x: T) -> T { x + x }"),
        "type error: cannot use + on T"
    );
    assert_eq!(
        one("fn f<T>(x: T) -> Int { x }"),
        "type error: f should return Int, but its last line is T"
    );
    assert_eq!(
        one("1.x()"),
        "type error: Int has no method x: fn Int.x(self) defines one"
    );
    assert_eq!(
        one("let a = 1\nlet b: Str = a"),
        "type error: line 2: b should be Str, not Int"
    );
}

#[test]
fn a_failed_check_changes_nothing() {
    assert_eq!(eval(&["let x = 1", "let x = 2; x + \"\"", "x"]), ["1 : Int"]);
}

#[test]
fn redefinitions_keep_callers_checked() {
    let f = "fn f(x: Int) -> Int { x + 1 }";
    let g = "fn g() -> Int { f(1) }";
    // Same type: allowed, and g calls the new f.
    assert_eq!(
        eval(&[f, g, "fn f(x: Int) -> Int { x * 10 }", "g()"]),
        ["10 : Int"]
    );
    // A new type under a user: refused.
    assert_eq!(
        eval(&[f, g, "fn f(x: Str) -> Str { x }"]),
        [
            "type error: f would change type from fn(Int) -> Int to fn(Str) -> Str, but g uses it: redefine it too, in the same input"
        ]
    );
    // Both at once: fine.
    assert_eq!(
        eval(&[
            f,
            g,
            "fn f(x: Str) -> Str { x }\nfn g() -> Str { f(\"new\") }",
            "g()"
        ]),
        ["\"new\" : Str"]
    );
    // Nobody uses it: fine.
    assert_eq!(eval(&["let x = 1", "let x = \"one\"", "x"]), ["\"one\" : Str"]);
}

#[test]
fn a_field_s_default_is_a_constant_of_its_type() {
    for (input, error) in [
        (
            "record P { x: Int = f() }",
            "the default of x is not a constant: a literal, an enum's case, or a list, tuple or record of them",
        ),
        (
            "record P { x: Bool = !true }",
            "the default of x is not a constant",
        ),
        (
            "record P { x: Int = \"a\" }",
            "the default of x should be Int, not Str",
        ),
        (
            "record P { q: Q = Q {} }; record Q { p: List<P> = [P {}] }",
            "is made with that default again, without end: give the field a value there",
        ),
    ] {
        let found = one(input);
        assert!(found.contains(error), "{input}: {found}");
        let code = crate::diag::classify(crate::diag::Kind::Type, &found);
        assert_eq!(code, "default-value", "{found}");
    }
    assert_eq!(
        one("record P { x: Int = 1, y: Int }; P {}"),
        "type error: P needs y too (or ..other to copy the rest from another P)"
    );
    assert!(one("enum E { A = 1 }").starts_with("syntax error"));
}

/// Code that leaves a field out was checked with its default.
#[test]
fn a_default_that_changes_takes_its_users_along() {
    let (one, make) = ("record P { x: Int = 1 }", "fn f() -> P { P {} }");
    for new in ["record P { x: Int = 2 }", "record P { x: Int }"] {
        let lines = eval(&[one, make, new]);
        assert!(
            lines[0].contains("P would change, but f uses it: redefine it too"),
            "{lines:?}"
        );
        assert_eq!(eval(&[one, make, new, "f()"]), ["P { x: 1 } : P"]);
    }
    assert_eq!(eval(&[one, make, "\n\nrecord P { x: Int = 1 }"]), ["record P"]);
}

/// A parameter with a default is optional, and what a call names has to be
/// right.
#[test]
fn calls_name_their_arguments() {
    let copy = "fn copy(from: Str, to: Str, retries: Int = 3, fast: Bool = false) -> Str { from + to + \"{retries} {fast}\" }";
    for (call, error) in [
        (
            "copy(\"a\", \"b\")",
            "name this argument of copy, as from: ... (from and to are of one type, so nothing would tell if they were swapped)",
        ),
        (
            "copy(from: \"a\", \"b\")",
            "name this argument of copy, as to: ... (to and from are of one type",
        ),
        // A variable names its own parameter only.
        (
            "let to = \"a\"; let from = \"b\"; copy(to, from)",
            "name this argument of copy, as from: ...",
        ),
        ("copy(to: \"a\", from: \"b\")", "copy needs its argument from too"),
        ("copy(from: \"a\")", "copy needs its argument to too"),
        (
            "copy(from: \"a\", to: \"b\", 5)",
            "retries is optional in copy, so name it: retries: ...",
        ),
        (
            "copy(from: \"a\", to: \"b\", fast: true, retries: 5)",
            "retries goes before fast: arguments are in the order of copy's parameters",
        ),
        (
            "copy(from: \"a\", to: \"b\", to: \"c\")",
            "copy gets its argument to twice",
        ),
        (
            "copy(from: \"a\", to: \"b\", tries: 5)",
            "copy has no parameter tries, only from, to, retries, fast",
        ),
        (
            "copy(from: \"a\", to: \"b\", retries: 1, fast: true, 5)",
            "copy takes 4 arguments at most, not 5",
        ),
        (
            "copy(from: \"a\", to: 5)",
            "the argument to of copy should be Str, not Int",
        ),
        (
            "let g = copy; g(from: \"a\", to: \"b\", 1, true)",
            "g has no names for its arguments: leave out from:",
        ),
        (
            "fn f() -> Int { 1 }; f(x: 1)",
            "f has no parameter x: it takes none",
        ),
        (
            "[1, 2].slice(0, 1)",
            "name this argument of slice, as start: ... (start and end are of one type",
        ),
        (
            "\"abc\"[0..1]",
            "s.byte_slice(start: a, end: b) or s.substring(start: a, end: b)",
        ),
        (
            "[1, 2].push(item: 1)",
            "push has no names for its arguments: leave out item:",
        ),
        ("Some(x: 1)", "Some has no names for its arguments: leave out x:"),
        ("nope(x: 1)", "no function named nope"),
        (
            "fn f(n: Int, at: Int = nope) -> Int { n + at }",
            "the default of at is not a constant: a literal, an enum's case",
        ),
        (
            "fn f(n: Int, at: Int = \"a\") -> Int { n + at }",
            "the default of at should be Int, not Str",
        ),
        (
            "fn f<T>(n: Int, at: List<T> = [1]) -> Int { n + at.len() }",
            "the default of at should be",
        ),
        (
            "trait T { fn f(self, n: Int = 1) -> Int }; impl T for Int { fn f(self, n: Int = 1) -> Int { self + n } }",
            "Int.f takes its arguments as trait T says: leave out what it says of n, its default",
        ),
        (
            "trait T { fn f(self, a: Int, b: Int) -> Int }; impl T for Int { fn f(self, a: Int, b: Int) -> Int symmetric(a, b) { self + a + b } }",
            "Int.f takes its arguments as trait T says: leave out what it says of a, its symmetric",
        ),
        (
            "trait T { fn f(self, a: Int, b: Int) -> Int }; impl T for Int { fn f(self, b: Int, a: Int) -> Int { self + a - b } }",
            "Int.f has b where trait T has a: calls go by the trait's names, so use them here too",
        ),
        (
            "trait T { fn f(self, a: Int, b: Int) -> Int }; fn g<X: T>(x: X) -> Int { x.f(1, 2) }",
            "name this argument of T.f, as a: ...",
        ),
    ] {
        let found = eval(&[copy, call]).pop().unwrap();
        assert!(found.contains(error), "{call}: {found}");
        let code = crate::diag::classify(crate::diag::Kind::Type, &found);
        let want = match error {
            e if e.starts_with("the default of") => "default-value",
            e if e.contains("should be") => "type-mismatch",
            e if e.contains("no function named") => "undefined",
            e if e.contains("at most") => code,
            e if e.contains("s.byte_slice") => "string-units",
            e if e.contains("as trait T says") => "trait-rules",
            _ => "argument-names",
        };
        assert_eq!(code, want, "{found}");
    }
    // A required argument needs no name, whatever a variable is called.
    let setup = "fn f(n: Int, size: Int = 1) -> Int { n * 10 + size }; let size = 4";
    assert_eq!(eval(&[setup, "f(size)"]), ["41 : Int"]);
    assert_eq!(eval(&[setup, "f(1, size)"]), ["14 : Int"]);
}

#[test]
fn optional_and_symmetric_parameters_are_written_so() {
    for (input, error) in [
        (
            "fn f(a: Int = 1, b: Str) {}",
            "b is required, so it goes before a, which has a default",
        ),
        (
            "let f = fn(a: Int = 1) { a }",
            "only a named function's parameters can be optional",
        ),
        (
            "fn f(a: Int, b: Int) symmetric(a, c) {}",
            "symmetric names parameters, and c is not one",
        ),
        (
            "fn f(a: Int, b: Int) symmetric(a) {}",
            "symmetric names two or more parameters that can be swapped, like symmetric(a, b)",
        ),
        (
            "fn f(a: Int, b: Str, c: Int) symmetric(a, c) {}",
            "symmetric is for parameters of one type side by side, in order: a and c are not",
        ),
        (
            "fn f(a: Int, b: Int) symmetric(b, a) {}",
            "symmetric is for parameters of one type side by side, in order: b and a are not",
        ),
        (
            "fn f(a: Int, b: Int = 1) symmetric(a, b) {}",
            "b has a default, so a call names it anyway: leave it out of symmetric",
        ),
    ] {
        let found = one(input);
        assert!(found.starts_with("syntax error"), "{input}: {found}");
        assert!(found.contains(error), "{input}: {found}");
    }
}

/// Code that calls a function was checked with its names and defaults.
#[test]
fn argument_names_that_change_take_their_users_along() {
    let (one, user) = (
        "fn f(a: Int, b: Int = 1) -> Int { a + b }",
        "fn g() -> Int { f(1) }",
    );
    for new in [
        "fn f(a: Int, b: Int = 2) -> Int { a + b }",
        "fn f(a: Int, c: Int = 1) -> Int { a + c }",
        "fn f(a: Int, b: Int) -> Int { a + b }",
    ] {
        let line = eval(&[one, user, new]).pop().unwrap();
        assert!(
            line.contains("would change the names or defaults its calls rely on, but g uses it"),
            "{new}: {line}"
        );
    }
    // A name no call has to give can change.
    let same = "fn f(x: Int, b: Int = 1) -> Int { x * b }";
    assert_eq!(eval(&[one, user, same, "g()"]).pop().unwrap(), "1 : Int");
}

/// A constant shown as code reads back as itself.
#[test]
fn constants_show_as_code() {
    use crate::ast::{Constant, StmtKind};
    for text in [
        "nil",
        "true",
        "\"\\u{200d}{{\\u{1b}}}\"",
        "'\\u{7d}'",
        "-3",
        "9223372036854775807",
        "1.0",
        "-2.5",
        "100000000000000000000000000.0",
        "0.00000000000000000001",
        "'\\''",
        "'{'",
        "\"a \\\"q\\\" {{x}} \\n\"",
        "[]",
        "[1, 2]",
        "(1, \"a\")",
        "None",
        "Some(.End(-1))",
        "P { x: 1, q: [Q {}] }",
    ] {
        let parsed = |text: &str| {
            let mut block = crate::parser::parse(&format!("{text}\n")).unwrap();
            match block.stmts.pop().unwrap().kind {
                StmtKind::Expr(e) => e.constant().unwrap_or_else(|| panic!("{text}")),
                _ => panic!("{text}"),
            }
        };
        let (value, shown) = (parsed(text), Constant(&parsed(text)).to_string());
        assert!(value.same_constant(&parsed(&shown)), "{text}: {shown}");
    }
}

#[test]
fn only_a_field_is_named_like_a_keyword() {
    assert_eq!(eval(&["record R { use: Int }; R { use: 1 }.use"])[1], "1 : Int");
    for input in ["let use: Int = 1", "fn f(use: Int) -> Int { 1 }"] {
        assert_eq!(
            one(input),
            "syntax error: use is a keyword, so only a field can have that name"
        );
    }
}

#[test]
fn run_time_errors_say_where() {
    assert_eq!(
        one("[1, 2][5]"),
        "error: index 5 is out of range (the length is 2)"
    );
    assert_eq!(one("1 / 0"), "error: division by zero");
    assert_eq!(one("9223372036854775807 + 1"), "error: Int overflow in +");
    assert_eq!(
        one("[0].iter().filter(fn(x) { x > 0 }).to_list().pop()"),
        "error: pop: the list is empty"
    );
    assert_eq!(
        eval(&[
            "fn get(xs: List<Int>, i: Int) -> Int {\n  let x = xs[i]\n  x\n}",
            "fn f() -> Int { get([1], 3) }",
            "f()"
        ]),
        ["error: index 3 is out of range (the length is 1) (in get line 2, called from f line 1)"]
    );
    assert_eq!(
        eval(&["print(\"before\")\n[1][1]\nprint(\"after\")"]),
        [
            "before",
            "error: index 1 is out of range (the length is 1) (line 2)"
        ]
    );
    assert_eq!(
        one("assert(1 > 2, \"one is not more than two\")"),
        "error: assert: one is not more than two"
    );
}

#[test]
fn runaway_programs_are_stopped() {
    assert_eq!(
        one("while true {}"),
        "error: stopped after 50000000 steps: is there an endless loop?"
    );
    assert_eq!(
        eval(&["var s = \"x\"; while true { s = s + s }"]),
        ["s : Str", "error: strings can be at most 1 MiB"]
    );
    assert_eq!(
        eval(&["var xs = [0]; while true { xs = xs + xs }"]),
        ["xs : List<Int>", "error: lists can hold at most 1048576 items"]
    );
    let lines = eval(&["for _ in 0..100000 { print(\"spam\") }"]);
    assert_eq!(lines.last().unwrap(), "error: print: printed more than 64 KiB");
    assert!(lines.len() < 15_000);
}

/// Deep recursion fits the stack the component gets (`STACK_SIZE`): run it
/// on a thread with that stack. A debug build on the host has far bigger
/// frames than optimized WebAssembly, so debug builds get more; the QEMU
/// test recurses as deep as it can in the real component.
#[test]
fn deep_recursion_fits_the_stack() {
    let stack = if cfg!(debug_assertions) {
        8 * crate::STACK_SIZE
    } else {
        crate::STACK_SIZE
    };
    let thread = std::thread::Builder::new()
        .stack_size(stack)
        .spawn(|| {
            assert_eq!(
                eval(&["fn f(n: Int) -> Int { f(n + 1) }", "f(0)"]),
                ["error: nested too deeply: is there endless recursion? (in f line 1, called from f line 1, called from f line 1, called from f line 1, called from f line 1, called from f line 1, called from f line 1, called from f line 1)"]
            );
            let program = "fn deep(n: Int) -> Int { if n == 0 { 0 } else { 1 + deep(n - 1) } }";
            let lines = eval(&[program, "deep(100000)"]);
            assert!(lines[0].starts_with("error: nested too deeply"), "{lines:?}");
            assert_eq!(eval(&[program, "deep(150)"]), ["150 : Int"]);
            // Deep expressions too.
            let nested = format!("{}1{}", "[".repeat(60), "]".repeat(60));
            assert!(eval(&[&nested])[0].starts_with("[[[["));
        })
        .unwrap();
    thread.join().unwrap();
}

#[test]
fn unfinished_input_asks_for_more() {
    let mut session = Session::default();
    assert_eq!(session.eval("fn f(x: Int) -> Int {"), Outcome::Incomplete);
    assert_eq!(
        session.eval("fn f(x: Int) -> Int {\n  x * 2"),
        Outcome::Incomplete
    );
    assert_eq!(
        session.eval("fn f(x: Int) -> Int {\n  x * 2\n}"),
        Outcome::Done(vec!["f : fn(Int) -> Int, pure".into()])
    );
    // An empty last line runs it anyway, for its error.
    let Outcome::Done(lines) = session.eval("[1, 2\n") else {
        panic!()
    };
    assert_eq!(lines, ["syntax error: expected ], found the end of the input"]);
}

#[test]
fn commands() {
    let mut session = Session::default();
    let lines = |session: &mut Session, input| match session.eval(input) {
        Outcome::Done(lines) => lines,
        Outcome::Incomplete => panic!(),
    };
    assert!(
        lines(&mut session, ":help")
            .iter()
            .any(|l| l.contains("xs.push(x)"))
    );
    assert_eq!(lines(&mut session, ":defs")[0], "nothing defined yet");
    lines(&mut session, "fn sq(x: Int) -> Int {\n  x * x\n}\nlet n = 3");
    assert_eq!(
        lines(&mut session, ":defs")[..2],
        ["n : Int", "sq : fn(Int) -> Int, pure"]
    );
    assert_eq!(
        lines(&mut session, ":show sq"),
        ["fn sq(x: Int) -> Int {", "  x * x", "}"]
    );
    assert_eq!(lines(&mut session, ":show n"), ["let n: Int = 3"]);
    assert!(lines(&mut session, ":show Iter.map")[0].starts_with("fn Iter<T>.map<U>"));
    assert_eq!(lines(&mut session, ":type sq(n) > 2"), ["Bool"]);
    assert_eq!(lines(&mut session, ":type [].len()"), ["Int"]);
    assert_eq!(lines(&mut session, ":reset"), ["forgot your definitions"]);
    assert_eq!(lines(&mut session, "n"), ["type error: n is not defined"]);
    assert_eq!(
        lines(&mut session, ":what"),
        ["unknown command :what (try :help)"]
    );
}

// Regressions from the review of the first version.

#[test]
fn a_name_is_defined_once_per_block() {
    assert_eq!(
        one("let f = 1\nfn f() -> Int { 1 }"),
        "type error: line 2: f is defined twice here: assign it with f = ..., or pick another name"
    );
    assert_eq!(
        one("{ let f = 1; fn f() -> Int { 1 }; f }"),
        "type error: f is defined twice here: assign it with f = ..., or pick another name"
    );
    // A closure keeps the variable it captured: a second let of the same
    // name in one scope is refused rather than overwriting it.
    assert_eq!(
        one("{ let x = 1; let f = fn() { x }; let x = \"s\"; f() }"),
        "type error: x is defined twice here: assign it with x = ..., or pick another name"
    );
    assert_eq!(
        one("fn f(x: Int) -> Int { let x = 2; x }"),
        "type error: x is already defined here: assign it with x = ..., or pick another name"
    );
    // An inner block may not hide it either.
    assert_eq!(
        one("{ let x = 1; let f = fn() { x }; { let x = \"s\" }; f() }"),
        "type error: x is already defined on line 1: pick another name for this one"
    );
    // Nor may a parameter, also of a function inside a loop.
    assert_eq!(
        one("for x in [1] { let f = fn(x: Int) { x }; let _ = f(x) }"),
        "type error: x is already defined on line 1: pick another name for this one"
    );
}

#[test]
fn types_cannot_grow_without_bound() {
    let mut inputs = vec![
        "fn d<T>(x: T) -> fn(T, T) -> T { fn(_a, _b) { x } }",
        "let v0 = 1",
    ];
    let lets: Vec<String> = (1..20).map(|i| format!("let v{i} = d(v{})", i - 1)).collect();
    inputs.extend(lets.iter().map(String::as_str));
    let mut session = Session::default();
    let mut all = Vec::new();
    for input in inputs {
        let Outcome::Done(lines) = session.eval(input) else {
            panic!()
        };
        all.extend(lines);
    }
    let big = all
        .iter()
        .position(|l| l.contains("too big"))
        .expect("a type too big");
    assert_eq!(
        all[big],
        "type error: this expression's type is too big (more than 200 parts)"
    );
    // Up to there, every type was shown whole and small.
    assert!(all[..big].iter().all(|l| l.len() < 2000));
}

#[test]
fn a_global_keeps_its_type_under_its_users() {
    // A function earlier in the same input uses the old type.
    assert_eq!(
        eval(&["let y = 1", "fn f() -> Int { y + 1 }\nlet y = \"s\""]),
        [
            "type error: line 2: y would change type from Int to Str, but f uses it: redefine it too, in the same input, after it"
        ]
    );
    // A function stored by an expression uses it.
    assert_eq!(
        eval(&[
            "let y = 1",
            "var fs: List<fn() -> Int> = []",
            "fs.push(fn() { y })",
            "let y = \"s\""
        ]),
        [
            "type error: y would change type from Int to Str, but code stored by an earlier input uses it: redefine it too, in the same input, after it"
        ]
    );
    // A value computed from it once does not.
    assert_eq!(
        eval(&["let a = 1", "let b = a + 1", "let a = \"x\"", "b"]),
        ["2 : Int"]
    );
}

#[test]
fn an_input_that_fails_defines_nothing() {
    assert_eq!(eval(&["let y = 1", "1 / 0; let y = \"s\"", "y + 1"]), ["2 : Int"]);
    assert_eq!(
        eval(&["let z = 5; [0][1]", "z"]),
        ["type error: z is not defined"]
    );
    assert_eq!(eval(&["let x = 1", "x = 2; 1 / 0", "x"]), ["1 : Int"]);
}

#[test]
fn nested_functions_keep_type_parameters() {
    assert_eq!(
        eval(&[
            "fn outer<T>(x: T) -> T {\n  fn inner(y: Int) -> Int { y }\n  let z: T = x\n  let _ = inner(1)\n  z\n}",
            "outer(\"a\")"
        ]),
        ["\"a\" : Str"]
    );
}

#[test]
fn big_copies_count_as_many_steps() {
    let lines = eval(&["let xs = list(0..1000000)", "while true { let _ = xs + [] }"]);
    assert_eq!(
        lines,
        ["error: stopped after 50000000 steps: is there an endless loop?"]
    );
    // So does the copy a change makes of a list with two names.
    let lines = eval(&[
        "class K { var xs: List<Int> }",
        "fn K.all(self) -> List<Int> { self.xs }",
        "let k = K { xs: list(0..500000) }",
        "while true { let _ = k.all(); k.xs[0] = 1 }",
    ]);
    assert_eq!(
        lines[lines.len() - 1],
        "error: stopped after 50000000 steps: is there an endless loop?"
    );
    // Constant-time built-ins stay cheap on long lists: map pushes 100000
    // times without paying for the list's length each time.
    let lines = eval(&["let s = (0..100000).iter().map(fn(_) { \"x\" }).to_list().join(\"\")"]);
    assert_eq!(lines, ["s : Str"]);
    // A walk of a long string pays for its length.
    let lines = eval(&[
        "let s = (0..100000).iter().map(fn(_) { \"x\" }).to_list().join(\"\")",
        "while true { let _ = s.char_len() }",
    ]);
    assert_eq!(
        lines,
        ["error: stopped after 50000000 steps: is there an endless loop?"]
    );
}

#[test]
fn shown_values_count_as_output() {
    let lines = eval(&["let xs = list(0..100000)", "xs; xs; xs; xs; xs"]);
    assert_eq!(lines.last().unwrap(), "error: printed more than 64 KiB");
    assert!(lines.iter().map(String::len).sum::<usize>() < 4 * 64 * 1024);
}

#[test]
fn ranges_are_not_limited_to_usize() {
    assert_eq!(one("(0..10000000000).len()"), "10000000000 : Int");
    assert_eq!(one("(0..10000000000)[5000000000]"), "5000000000 : Int");
    assert_eq!(
        one("(-9223372036854775807..9223372036854775807).len()"),
        "9223372036854775807 : Int"
    );
}

#[test]
fn let_names_a_value_and_var_a_variable() {
    assert_eq!(
        eval(&["let x = 1", "x = 2"]),
        ["type error: x cannot change: define it with var x = ... to make it a variable"]
    );
    assert_eq!(eval(&["var x = 1", "x += 2; x"]), ["3 : Int"]);
    assert_eq!(
        one("fn f(n: Int) -> Int { n += 1; n }"),
        "type error: n cannot change: define it with var n = ... to make it a variable"
    );
    assert_eq!(
        one("for i in 0..3 { i = 0 }"),
        "type error: i cannot change: define it with var i = ... to make it a variable"
    );
    // A list named by let cannot change inside either.
    assert_eq!(
        eval(&["let xs = [1]", "xs.push(2); xs"]),
        [
            "type error: xs is not a var, so the list in it cannot change: define it with var xs = ..., take it with own, or change a copy: var copy = list(xs)"
        ]
    );
    assert_eq!(eval(&["var xs = [1]", "xs.push(2); xs"]), ["[1, 2] : List<Int>"]);
    assert_eq!(eval(&["var n = 1", ":show n"]), ["var n: Int = 1"]);
}

#[test]
fn strings_count_bytes_and_chars_are_their_own_type() {
    assert_eq!(one("'é'"), "'é' : Char");
    assert_eq!(one("\"héllo\".byte_len()"), "6 : Int");
    assert_eq!(one("\"héllo\".char_len()"), "5 : Int");
    assert_eq!(one("\"héllo\".char_at(1)"), "'é' : Char");
    assert_eq!(one("\"héllo\".substring(start: 1, end: 3)"), "\"él\" : Str");
    assert_eq!(one("\"héllo\".find(\"l\")"), "Some(2) : Option<Int>");
    assert_eq!(one("\"héllo\".byte_find(\"l\")"), "Some(3) : Option<Int>");
    assert_eq!(
        one("\"héllo\".len()"),
        "type error: len: a string counts in bytes or in characters: say which, with s.byte_len() or s.char_len(), s.byte_slice(start: a, end: b) or s.substring(start: a, end: b)"
    );
    assert_eq!(one("list(\"hé\")"), "['h', 'é'] : List<Char>");
    assert_eq!(
        one("\"abc\"[0]"),
        "type error: a string counts in bytes or in characters: say which, with s.byte_at(i) or s.char_at(i) (or for c in s)"
    );
    assert_eq!(one("'a' + 'b'").split(':').next(), Some("type error"));
    assert_eq!(one("'a' == \"a\"").split(':').next(), Some("type error"));
    assert_eq!(one("\" 12 \".trim().parse_int()"), "Ok(12) : Result<Int, Str>");
    assert!(one("record Char { code: Int }").starts_with("type error"));
    // Building and cutting up a long string costs what is pushed and cut,
    // not the whole string each time.
    assert_eq!(
        eval(&[
            "let b = StrBuilder()",
            "for _ in 0..200000 { b.push_char('x'); b.push(\"\\n\") }",
            "[b.byte_len(), b.to_str().lines().len()]"
        ]),
        ["[400000, 200000] : List<Int>"]
    );
}

#[test]
fn strings_can_hold_code() {
    assert_eq!(
        eval(&["let name = \"Ada\"", "\"Hi, {name}! {1 + 1} {[1, 2]} {{ok}}\""]),
        ["\"Hi, Ada! 2 [1, 2] {ok}\" : Str"]
    );
    assert_eq!(one(r#""{["a", "b"].join(", ")}""#), r#""a, b" : Str"#);
    assert_eq!(one(r#""{nope}""#), "type error: nope is not defined");
    assert_eq!(
        one(r#""{1 +}""#),
        "syntax error: expected an expression, found the end of the input"
    );
    assert_eq!(
        one(r#""a } b""#),
        "syntax error: a } on its own in a string: write }} for one"
    );
    // A string in the code follows the same rule for braces.
    assert_eq!(one(r#""{["a", "b"].join("}}")}""#), r#""a}b" : Str"#);
    assert_eq!(
        one(r#""{["a", "b"].join("}")}""#),
        "syntax error: a } on its own in a string: write }} for one"
    );
}

#[test]
fn records() {
    let point = "record Point { x: Int, y: Int }";
    assert_eq!(one(point), "record Point");
    assert_eq!(
        eval(&[point, "let p = Point { x: 1, y: 2 }", "p"]),
        ["Point { x: 1, y: 2 } : Point"]
    );
    // Fields in any order, the short form, and copying the rest.
    assert_eq!(
        eval(&[point, "let y = 5", "Point { y, x: 3 }"]),
        ["Point { x: 3, y: 5 } : Point"]
    );
    assert_eq!(
        eval(&[
            point,
            "let p = Point { x: 1, y: 2 }",
            "[p.x + p.y, Point { y: 9, ..p }.y]"
        ]),
        ["[3, 9] : List<Int>"]
    );
    assert_eq!(
        eval(&[point, "Point { x: 1, y: 2 } == Point { y: 2, x: 1 }"]),
        ["true : Bool"]
    );
    assert_eq!(
        eval(&[point, "Point { x: 1 }"]),
        ["type error: Point needs y too (or ..other to copy the rest from another Point)"]
    );
    assert_eq!(
        eval(&[point, "Point { x: 1, y: 2, z: 3 }"]),
        ["type error: Point has no field z (its fields: x, y)"]
    );
    assert_eq!(
        eval(&[point, "Point { x: 1, y: \"2\" }"]),
        ["type error: the field y should be Int, not Str"]
    );
    assert_eq!(
        eval(&[point, "let p = Point { x: 1, y: 2 }", "p.x = 3"]),
        ["type error: a record's fields do not change: make a new one, like Point { x: ..., ..p }"]
    );
    // After if, while, for and match, a brace starts the block.
    assert_eq!(
        eval(&[
            point,
            "let p = Point { x: 1, y: 2 }",
            "if p == (Point { x: 1, y: 2 }) { \"same\" } else { \"not\" }"
        ]),
        ["\"same\" : Str"]
    );
    // A record can hold itself, through an Option or a List.
    assert_eq!(
        eval(&[
            "record Node { value: Int, next: Option<Node> }",
            "Node { value: 1, next: Some(Node { value: 2, next: None }) }.next"
        ]),
        ["Some(Node { value: 2, next: None }) : Option<Node>"]
    );
    assert_eq!(eval(&[point, ":show Point"]), [point]);
    assert_eq!(
        one("record point { x: Int }"),
        "type error: type names start with a capital letter, like Point"
    );
    assert_eq!(
        one("record Int { x: Int }"),
        "type error: Int is built in: pick another name"
    );
    assert_eq!(
        one("fn f() { record P { x: Int } }"),
        "type error: records, classes and enums are defined at the top level, not inside a block"
    );
}

#[test]
fn enums_and_match() {
    let shape = "enum Shape { Circle(Float), Square(Float), Empty }";
    let area = "fn area(s: Shape) -> Float {\n  match s {\n    .Circle(r) => 3.0 * r * r\n    .Square(w) => w * w\n    .Empty => 0.0\n  }\n}";
    assert_eq!(one(shape), "enum Shape");
    assert_eq!(
        eval(&[
            shape,
            area,
            "[Shape.Circle(1.0), .Square(2.0), .Empty].iter().map(area).to_list()"
        ]),
        ["[3.0, 4.0, 0.0] : List<Float>"]
    );
    assert_eq!(
        eval(&[
            shape,
            "fn f(s: Shape) -> Int { match s { .Circle(_) => 1, .Empty => 0 } }"
        ]),
        ["type error: this match does not cover .Square(_): add an arm for it"]
    );
    assert_eq!(
        one("match Some(Some(1)) { Some(Some(x)) => x, None => 0 }"),
        "type error: this match does not cover Some(None): add an arm for it"
    );
    assert_eq!(
        one("match Some(Some(1)) { Some(Some(x)) => x, _ => 0 }"),
        "1 : Int"
    );
    assert_eq!(
        one("match 1 > 2 { true => \"yes\" }"),
        "type error: this match does not cover false: add an arm for it"
    );
    assert_eq!(
        one("match 3 { 1 => \"one\", 2 => \"two\" }"),
        "type error: this match does not cover every Int: add an arm _ => ..."
    );
    assert_eq!(one("match 3 { 1 => \"one\", n => \"{n}\" }"), "\"3\" : Str");
    assert_eq!(one("match \"b\" { \"a\" => 1, \"b\" => 2, _ => 3 }"), "2 : Int");
    assert_eq!(one("match -2 { -2 => true, _ => false }"), "true : Bool");
    assert_eq!(
        one("match Some(1) { Some(x) => x, None => \"none\" }"),
        "type error: the arms of this match give different types, Int and Str: end them all with the same type"
    );
    assert_eq!(
        eval(&[shape, "match Shape.Circle(1.0) { .Circle => 1, _ => 0 }"]),
        ["type error: .Circle holds a value: match it with .Circle(x), or .Circle(_) to ignore it"]
    );
    assert_eq!(
        eval(&[shape, "match Some(1) { .Circle(_) => 1, _ => 0 }"]),
        ["type error: Option has no case Circle (its cases: None, Some)"]
    );
    assert_eq!(
        one("match 1 { One => 1 }"),
        "type error: One is not defined: in a pattern, a name with a capital is a const, and a new name starts with a small letter"
    );
    // Two enums can share a case.
    assert_eq!(
        eval(&[
            shape,
            "enum Other { Circle }",
            "(Other.Circle, Shape.Circle(1.0))"
        ]),
        ["(Circle, Circle(1.0)) : (Other, Shape)"]
    );
    assert_eq!(
        one("enum V { a }"),
        "type error: case names start with a capital letter, like A"
    );
    assert_eq!(
        one("enum V { A(Int, Int) }"),
        "syntax error: a case holds one value in ( ): name several, like A { a: Int, b: Str }"
    );
    assert_eq!(
        eval(&[shape, "Shape.Circle"]),
        ["type error: Shape.Circle holds a value: write Shape.Circle(x), or pass fn(x) { Shape.Circle(x) }"]
    );
    assert_eq!(
        eval(&[shape, "Shape.Empty(1)"]),
        ["type error: Shape.Empty holds no value: write just Shape.Empty"]
    );
}

/// `.Red` where the type is known, `Color.Red` anywhere.
#[test]
fn cases_have_a_dot() {
    let defs = "enum Color { Red, Green }; enum Light { Red, Lit(Color), Mix { a: Color, b: Color } }; record Pen { color: Color, spare: Option<Color> = Some(.Green) }; class Can { var color: Color }; fn name(c: Color) -> Str { match c { .Red => \"r\", Color.Green => \"g\" } }; fn id<T>(x: T) -> T { x }";
    // What tells the type: a parameter, a field, a let, a result, the other
    // side of ==, what a list or a case holds, and all of it further in.
    for (input, shown) in [
        ("name(.Red)", "\"r\" : Str"),
        ("name(if true { .Red } else { .Green })", "\"r\" : Str"),
        ("name(match 1 { 1 => .Green, _ => { .Red } })", "\"g\" : Str"),
        (
            "Pen { color: .Red }",
            "Pen { color: Red, spare: Some(Green) } : Pen",
        ),
        ("Color.Red == .Red", "true : Bool"),
        (
            "Light.Mix { a: .Red, b: .Green }",
            "Mix { a: Red, b: Green } : Light",
        ),
        ("Light.Lit(.Red)", "Lit(Red) : Light"),
        ("[Color.Red, .Green]", "[Red, Green] : List<Color>"),
        ("[Color.Red].contains(.Green)", "false : Bool"),
        ("(fn(_c: Color) -> Light { .Red })(.Green)", "Red : Light"),
        ("id(Color.Red)", "Red : Color"),
        ("Some(Color.Red) == Some(.Green)", "false : Bool"),
        ("(Light.Red, Color.Red)", "(Red, Red) : (Light, Color)"),
        (
            "[1, 2].iter().map(fn(n) -> Color { if n == 1 { .Red } else { .Green } }).to_list()",
            "[Red, Green] : List<Color>",
        ),
    ] {
        assert_eq!(eval(&[defs, input]), [shown], "{input}");
    }
    for (input, shown) in [
        ("let c: Color = .Red", "c : Color"),
        ("let cs: List<Color> = [.Red, .Green]", "cs : List<Color>"),
        (
            "let t: (Option<Color>, Light) = (Some(.Red), .Lit(.Red))",
            "t : (Option<Color>, Light)",
        ),
        (
            "fn f() -> Result<List<Color>, Light> { if true { return Err(.Red) }; Ok([.Green]) }",
            "f : fn() -> Result<List<Color>, Light>",
        ),
        ("fn f(c: Can) { c.color = .Green }", "f : fn(Can)"),
        (
            "fn f(c: Color = .Red, l: Light = .Lit(.Green)) -> Bool { c == .Red && l == .Red }",
            "f : fn(Color, Light) -> Bool",
        ),
        (
            "fn f(p: (Color, Light)) -> Int { match p { (.Red, .Red) => 1, (_, .Lit(.Red | .Green)) => 2, _ => 3 } }",
            "f : fn((Color, Light)) -> Int",
        ),
    ] {
        assert_eq!(eval(&[defs, input]), [shown], "{input}");
    }
    // A line that starts with a case is a match's next arm, not a chain.
    assert_eq!(
        eval(&[
            defs,
            "match Color.Green {\n  .Red => [1]\n    .iter()\n    .sum()\n  .Green => 7\n}"
        ]),
        ["7 : Int"]
    );
    for (input, error) in [
        (
            "let c = .Red",
            "nothing here says which enum .Red is a case of: write Color.Red or Light.Red",
        ),
        (
            "id(.Green)",
            "nothing here says which enum .Green is a case of: write Color.Green",
        ),
        (
            "Red",
            "Red is not defined: the case of Color is .Red, or Color.Red where nothing says its type",
        ),
        ("name(.Blue)", "Color has no case Blue (its cases: Red, Green)"),
        ("Color.Blue", "Color has no case Blue (its cases: Red, Green)"),
        ("Colour.Red", "unknown type Colour"),
        ("name(Light.Red)", "argument 1 of name should be Color, not Light"),
        (
            "let n: Int = .Red",
            ".Red is an enum's case, but this should be a Int",
        ),
        (
            "match Color.Red { Light.Red => 1, _ => 2 }",
            "Light.Red is a case of Light, but this matches a Color",
        ),
        ("Pen.Red", "Pen is no enum, so it has no case Red"),
    ] {
        assert_eq!(eval(&[defs, input]), [format!("type error: {error}")], "{input}");
    }
    assert_eq!(
        eval(&[defs, "match Color.Red { Red => 1, _ => 2 }"]),
        [
            "type error: Red is not defined: the case of Color is .Red, or Color.Red where nothing says its type"
        ]
    );
}

/// The prelude defines Option and Result, and its enums' cases need no dot.
#[test]
fn the_prelude_s_cases_need_no_dot() {
    assert_eq!(one(":show Option"), "enum Option<T> { None, Some(T) }");
    assert_eq!(
        one("[Some(1), .Some(2), Option.Some(3), None, .None].len()"),
        "5 : Int"
    );
    assert_eq!(
        eval(&[
            "enum Fit { None, Some(Int) }",
            "(Fit.None, Fit.Some(1), None == Some(1))"
        ]),
        ["(None, Some(1), false) : (Fit, Fit, Bool)"]
    );
    // Functions cannot have names that calls take for cases.
    assert_eq!(
        one("fn Some(x: Int) -> Int { x }"),
        "syntax error: function names start with a lowercase letter, like some"
    );
    assert_eq!(
        eval(&["record Q { a: Int }", "fn Q.New() -> Q { Q { a: 1 } }"])[0],
        "syntax error: function names start with a lowercase letter, like new"
    );
    assert_eq!(
        one("trait T { fn Go(self) -> Int }"),
        "syntax error: function names start with a lowercase letter, like go"
    );
    // Without its dot, it is the prelude's.
    assert_eq!(
        eval(&["enum Fit { None, Some(Int) }", "let f: Fit = None"]),
        ["type error: f should be Fit, not Option<_>"]
    );
    assert_eq!(
        one("enum Option { A }"),
        "type error: Option is built in: pick another name"
    );
    assert_eq!(
        one("record Err { x: Int }"),
        "syntax error: Err is Result.Err: pick another name"
    );
}

#[test]
fn option_result_and_the_question_mark() {
    assert_eq!(
        one("[1, 2, 3].iter().find(fn(x) { x > 1 })"),
        "Some(2) : Option<Int>"
    );
    assert_eq!(one("[1, 2, 3].get(5).unwrap_or(0)"), "0 : Int");
    let parse = "fn digit(s: Str) -> Result<Int, Str> {\n  match s { \"0\" => Ok(0), \"1\" => Ok(1), _ => Err(\"not a digit: {s}\") }\n}";
    let sum = "fn add(a: Str, b: Str) -> Result<Int, Str> { Ok(digit(a)? + digit(b)?) }";
    assert_eq!(
        eval(&[parse, sum, "add(a: \"1\", b: \"1\")"]),
        ["Ok(2) : Result<Int, Str>"]
    );
    assert_eq!(
        eval(&[parse, sum, "add(a: \"1\", b: \"x\")"]),
        ["Err(\"not a digit: x\") : Result<Int, Str>"]
    );
    // ? returns before the rest runs.
    assert_eq!(
        eval(&[
            "fn f(x: Option<Int>) -> Option<Int> { let v = x?; print(\"got {v}\"); Some(v) }",
            "f(None); f(Some(1))"
        ]),
        ["None : Option<Int>", "got 1", "Some(1) : Option<Int>"]
    );
    assert_eq!(
        one("Some(1)?"),
        "type error: ? returns early, so it works only inside a function"
    );
    assert_eq!(
        one("fn f() -> Int { Some(1)? }"),
        "type error: ? on an Option returns None, but this function returns Int"
    );
    assert_eq!(
        one("fn f(r: Result<Int, Int>) -> Result<Int, Str> { Ok(r?) }"),
        "type error: ? on a Result<Int, Int> returns its Err, but this function returns Result<Int, Str>"
    );
    assert_eq!(
        one("fn f() -> Int { 1? }"),
        "type error: ? works on an Option or a Result, not a Int"
    );
    assert_eq!(one("Some(1) == Some(1)"), "true : Bool");
    assert_eq!(one("Ok(1) == Err(\"x\")"), "false : Bool");
}

#[test]
fn a_type_changes_along_with_its_users() {
    let v1 = "record Contact { name: Str }";
    let v2 = "record Contact { name: Str, email: Option<Str> }";
    let user = "fn name(c: Contact) -> Str { c.name }";
    // Nothing uses it: fine.
    assert_eq!(
        eval(&[v1, v2, "Contact { name: \"a\", email: None }.email"]),
        ["None : Option<Str>"]
    );
    // The same definition again changes nothing.
    assert_eq!(
        eval(&[v1, user, v1, "name(Contact { name: \"a\" })"]),
        ["\"a\" : Str"]
    );
    assert_eq!(
        eval(&[v1, user, v2]),
        ["type error: Contact would change, but name uses it: redefine it too, in the same input"]
    );
    // Code that only makes or reads one inside counts too, and so do values.
    assert_eq!(
        eval(&[
            v1,
            "fn make() -> Str { Contact { name: \"a\" }.name }",
            "let c = Contact { name: \"b\" }",
            v2
        ]),
        ["type error: Contact would change, but c, make use it: redefine them too, in the same input"]
    );
    // So do values of the types that hold it.
    assert_eq!(
        eval(&[
            "record Point { x: Int }",
            "record Line { a: Point }",
            "let l = Line { a: Point { x: 1 } }",
            "record Point { y: Str }"
        ]),
        ["type error: Point would change, but l uses it: redefine it too, in the same input"]
    );
    assert_eq!(
        eval(&[
            "enum E { A, B }",
            "enum F { G(E) }",
            "record R { f: Option<F> }",
            "let r = R { f: None }",
            "enum E { A }"
        ]),
        ["type error: E would change, but r uses it: redefine it too, in the same input"]
    );
    assert_eq!(
        eval(&[
            v1,
            user,
            &format!("{v2}\n{user}"),
            "name(Contact { name: \"a\", email: None })"
        ]),
        ["\"a\" : Str"]
    );
}

#[test]
fn an_address_book_without_nil() {
    let lines = eval(&[
        "record Contact { name: Str, email: Option<Str> }",
        "var book = [Contact { name: \"Ada\", email: Some(\"ada@example.com\") }]",
        "book.push(Contact { name: \"Alan\", email: None })",
        "fn lookup(name: Str) -> Result<Contact, Str> {\n  match book.iter().find(fn(c) { c.name == name }) {\n    Some(c) => Ok(c)\n    None => Err(\"no one named {name}\")\n  }\n}",
        "fn email(name: Str) -> Result<Str, Str> {\n  let c = lookup(name)?\n  match c.email {\n    Some(e) => Ok(e)\n    None => Err(\"{name} has no email\")\n  }\n}",
        "[\"Ada\", \"Alan\", \"Bob\"].iter().map(email).to_list()",
    ]);
    assert_eq!(
        lines,
        [
            r#"[Ok("ada@example.com"), Err("Alan has no email"), Err("no one named Bob")] : List<Result<Str, Str>>"#
        ]
    );
}

#[test]
fn a_map_stays_whole_when_a_key_has_no_hash() {
    // One nested too deeply for a hash goes in while the map is small. The
    // key that makes it need a table is refused then, before any change.
    let mut inputs = vec![
        "enum T { Leaf(Int), Node(T) }",
        "fn deep(n: Int) -> T { var t = T.Leaf(0); for _ in 0..n { t = T.Node(t) }; t }",
        "var m: Map<T, Int> = Map()",
        "m[deep(300)] = 1",
        "for i in 1..8 { m[T.Leaf(i)] = i }",
        "m[T.Leaf(8)] = 8",
    ];
    let lines = eval(&inputs);
    assert!(
        lines[0].starts_with("error: hash: this value is nested too deeply to hash"),
        "{lines:?}"
    );
    inputs.push("(m.len(), m.keys().count(), m.get(T.Leaf(7)), m.contains_key(T.Leaf(8)))");
    assert!(eval(&inputs)[0].starts_with("(8, 8, Some(7), false) : "));
}

#[test]
fn lists_nest_as_deep_in_a_key_as_in_a_comparison() {
    // Nine keys, so that the map hashes them.
    let tree = "enum Tree { Leaf(Int), Of(List<Tree>) }\nfn tree(i: Int, n: Int) -> Tree { var out = Tree.Leaf(i); for _ in 0..n { out = .Of([out]) }; out }";
    let nested = |lists: usize| {
        let key = |i: &str| format!("tree(i: {i}, n: {lists})");
        let (key, one_key) = (key("i"), key("1"));
        eval(&[
            tree,
            &format!("{{ var m = Map(); for i in 0..9 {{ m[{key}] = i }}; ({one_key} == {one_key}, m.get({one_key})) }}"),
        ])
        .remove(0)
    };
    assert_eq!(nested(99), "(true, Some(1)) : (Bool, Option<Int>)");
    let refused = nested(101);
    assert!(refused.contains("nested too deeply"), "{refused}");
}

#[test]
fn maps_with_long_keys_compare() {
    // Their keys' hashes are known, and do not count as work to compare.
    let lines = eval(&[
        "let long = [\"0123456789abcdef\"].repeat(32768).join(\"\")",
        "var m: Map<Str, Int> = Map()",
        "for i in 0..40 { m[long + str(i)] = i }",
        "m == m.copy()",
    ]);
    assert_eq!(lines.last().unwrap(), "true : Bool");
}

#[test]
fn long_chains_of_records_print_compare_and_go() {
    let node = "record Node { value: Int, next: Option<Node> }";
    let chain = |n: u32| {
        format!(
            "fn chain(n: Int) -> Option<Node> {{ var head = None; for i in 0..n {{ head = Some(Node {{ value: i, next: head }}) }}; head }}\nlet a = chain({n})"
        )
    };
    // Equal chains compare equal, and deep ones are refused, not crashed on.
    assert_eq!(eval(&[node, &chain(50), "a == chain(50)"]), ["true : Bool"]);
    assert_eq!(
        eval(&[node, &chain(500), "a == chain(500)"]),
        ["error: records nested too deeply to compare"]
    );
    let tree = "enum Tree { Leaf, Of(List<Tree>) }\nfn tree(n: Int) -> Tree { var out = Tree.Leaf; for _ in 0..n { out = .Of([out]) }; out }";
    assert_eq!(eval(&[tree, "tree(64) == tree(64)"]), ["true : Bool"]);
    assert_eq!(
        eval(&[tree, "tree(150) == tree(150)"]),
        ["error: lists nested too deeply to compare"]
    );
    let lines = eval(&[node, &chain(200), "a"]);
    assert!(lines[0].contains("Node { ... }"), "{lines:?}");
    // A long chain goes without running out of stack, of records or of
    // cases.
    let mut session = Session::default();
    session.eval(node);
    session.eval(&chain(200_000));
    session.eval("enum Nat { S(Nat), Z }");
    session.eval("fn nat(n: Int) -> Nat { var x = .Z; for i in 0..n { x = .S(x) }; x }\nlet b = nat(200000)");
    session.eval("fn wrapped(n: Int) -> List<Option<List<Int>>> { var x = [None]; for i in 0..n { x = [Some(x)] }; x }");
    assert_eq!(
        session.eval(":reset"),
        Outcome::Done(vec!["forgot your definitions".into()])
    );
    // Lists in deep records are not mistaken for lists that hold
    // themselves.
    let node = "record N { items: List<Int>, next: Option<N> }";
    let chain = "fn chain(n: Int) -> Option<N> { var head = None; for i in 0..n { head = Some(N { items: [i], next: head }) }; head }";
    assert_eq!(eval(&[node, chain, "chain(30) == chain(30)"]), ["true : Bool"]);
    let lines = eval(&[node, chain, "chain(20)"]);
    assert!(!lines[0].contains("[...]"), "{lines:?}");
}

#[test]
fn built_ins_are_called_one_way() {
    // A built-in is a method or a function, never both, so each call has
    // one way to write it; the error shows that way.
    assert_eq!(one("len([1])"), "type error: len is a method: write xs.len()");
    assert_eq!(
        one("slice([1], 0, 1)"),
        "type error: slice is a method: write xs.slice(start: a, end: b)"
    );
    assert_eq!(
        one("[1].print()"),
        "type error: print is a function, not a method: write print(a, b, ...)"
    );
    assert_eq!(
        one("(5).u8()"),
        "type error: u8 is a function, not a method: write u8(x)"
    );
    assert_eq!(
        one("(1).min(2)"),
        "type error: min is a function, not a method: write min(a, b)"
    );
    assert_eq!(
        one("[[1]].iter().map(len).to_list()"),
        "type error: len is a built-in method: call it, or pass fn(x) { x.len() } instead"
    );
    assert_eq!(
        one("[1].len"),
        "type error: a List<Int> has no field len: call the method, like x.len()"
    );
    assert_eq!(one("(1).str"), "type error: a Int has no field str");
    // Their names stay taken.
    assert_eq!(
        one("fn len(x: Int) -> Int { x }"),
        "type error: len is built in: pick another name"
    );
    assert_eq!(one("[1, 2].len()"), "2 : Int");
}

#[test]
fn methods_belong_to_their_type() {
    let types = "record Cat { name: Str }\nrecord Car { name: Str, year: Int }";
    let methods = "fn Cat.describe(self) -> Str { \"{self.name} the cat\" }\nfn Car.describe(self) -> Str { \"a {self.year} {self.name}\" }";
    // The same name on two types, and as a global function too.
    assert_eq!(
        eval(&[
            types,
            methods,
            "fn describe() -> Str { \"neither\" }",
            "[Cat { name: \"Tom\" }.describe(), Car { name: \"Mini\", year: 1965 }.describe(), describe()]"
        ]),
        [r#"["Tom the cat", "a 1965 Mini", "neither"] : List<Str>"#]
    );
    // Built-in types take methods too, generic or for one instance.
    assert_eq!(
        eval(&[
            "fn List<T>.second(self) -> Option<T> { self.get(1) }",
            "[[1, 2].second(), [3].second()]"
        ]),
        ["[Some(2), None] : List<Option<Int>>"]
    );
    assert_eq!(
        eval(&["fn Str.shout(self) -> Str { \"{self}!\" }", "\"hi\".shout()"]),
        ["\"hi!\" : Str"]
    );
    assert_eq!(
        one("[\"a\"].iter().sum()"),
        "type error: Iter.sum works on Iter<Int>, not Iter<Str>"
    );
    assert_eq!(
        eval(&[types, "Cat { name: \"Tom\" }.year()"]),
        ["type error: Cat has no method year: fn Cat.year(self) defines one"]
    );
    assert_eq!(
        eval(&[types, "fn f(_c: Cat) -> Int { 1 }", "Cat { name: \"Tom\" }.f()"]),
        ["type error: Cat has no method f: f(x) calls the function f"]
    );
    // A built-in type's methods do not take a built-in method's name, so
    // xs.len() always means the built-in, whatever is defined later.
    assert_eq!(
        one("fn List<T>.len(self) -> Str { \"x\" }"),
        "type error: len is a built-in method (xs.len()): List cannot have one of its own, so pick another name"
    );
    assert_eq!(
        one("fn Int.hex(self) -> Int { 5 }"),
        "type error: hex is a built-in method (x.hex()): Int cannot have one of its own, so pick another name"
    );
    assert_eq!(
        eval(&[
            "trait Sorts { fn sort(self) -> Int }",
            "impl<T> Sorts for List<T> { fn sort(self) -> Int { 1 } }"
        ])[0],
        "type error: sort is a built-in method (xs.sort()): List cannot have one of its own, so pick another name"
    );
    // A type of one's own may: the built-in does not take it.
    assert_eq!(
        eval(&[
            types,
            "fn Cat.len(self) -> Int { 9 }",
            "Cat { name: \"Tom\" }.len()"
        ]),
        ["9 : Int"]
    );
    // A method can be redefined live, and its callers follow.
    assert_eq!(
        eval(&[
            types,
            methods,
            "fn hello(c: Cat) -> Str { c.describe() }",
            "fn Cat.describe(self) -> Str { \"{self.name}, a cat\" }",
            "hello(Cat { name: \"Tom\" })"
        ]),
        ["\"Tom, a cat\" : Str"]
    );
    assert_eq!(
        one("fn Cat.x(c) -> Int { 1 }"),
        "type error: Cat.x: give the parameter c a type, or name it self to make Cat.x a method"
    );
    assert_eq!(
        one("fn f(self) -> Int { 1 }"),
        "syntax error: self is a method's first parameter: fn Point.norm(self) -> Int"
    );
    assert_eq!(
        eval(&[types, "fn f() { fn Cat.x(self) {} }"]),
        ["type error: methods are defined at the top level, not inside a block"]
    );
    assert_eq!(
        one("[1].len"),
        "type error: a List<Int> has no field len: call the method, like x.len()"
    );
    assert_eq!(
        one("fn Nope.x(self) {}"),
        "type error: unknown type Nope (the types: Nil, Bool, Int, U8, U16, U32, U64, S8, S16, S32, Float, Char, Str, Bytes, U8x16, Mask16, Range, List<T>, Secret<T>, Option<T>, Result<T, E>, (T, U), fn(T) -> U, and records and enums)"
    );
}

#[test]
fn sized_integers() {
    assert_eq!(one("let b: U8 = 200"), "b : U8");
    assert_eq!(eval(&["let b: U8 = 200", "b + 55"]), ["255 : U8"]);
    assert_eq!(eval(&["let b: U8 = 200", "b + 56"]), ["error: U8 overflow in +"]);
    assert_eq!(
        one("let b: U8 = 256"),
        "type error: 256 does not fit in a U8 (0 to 255)"
    );
    assert_eq!(
        one("let b: U8 = -1"),
        "type error: -1 does not fit in a U8 (0 to 255)"
    );
    assert_eq!(eval(&["let s: S8 = -128", "s"]), ["-128 : S8"]);
    assert_eq!(eval(&["let s: S8 = -128", "-s"]), ["error: S8 overflow in -"]);
    assert_eq!(
        one("10000000000000000000"),
        "type error: 10000000000000000000 does not fit in an Int (-9223372036854775808 to 9223372036854775807): a U64 holds it"
    );
    assert_eq!(one("u64(0xFFFF_FFFF_FFFF_FFFF)"), "18446744073709551615 : U64");
    assert_eq!(one("-9223372036854775808"), "-9223372036854775808 : Int");
    // A literal takes the type it is used as; with nothing to say, Int.
    assert_eq!(one("u8(1) + 1"), "2 : U8");
    assert_eq!(one("1 + u16(2)"), "3 : U16");
    assert_eq!(one("let xs: List<U8> = [1, 2]"), "xs : List<U8>");
    assert_eq!(one("let xss: List<List<U8>> = [[1]]"), "xss : List<List<U8>>");
    assert_eq!(one("fn f() -> U32 { 7 }"), "f : fn() -> U32");
    assert_eq!(one("[u8(3), 1, 2].sort()"), "[1, 2, 3] : List<U8>");
    assert_eq!(one("min(u8(3), 2)"), "2 : U8");
    assert_eq!(one("u8(7) / 2 < 4"), "true : Bool");
    // No implicit conversions.
    assert_eq!(
        eval(&["let a: U8 = 1", "let b: U16 = 2", "a + b"]),
        ["type error: cannot use + on U8 and U16: int(x), u8(x), s32(x) and the like convert"]
    );
    assert_eq!(
        one("u8(1) + 1.0"),
        "type error: cannot use + on U8 and Float: float(x) converts"
    );
    assert_eq!(one("let s: Str = 1"), "type error: s should be Str, not Int");
    assert_eq!(one("-u8(1)"), "type error: cannot negate a U8: it has no sign");
    // Conversions check that the number fits.
    assert_eq!(one("u8(300)"), "type error: 300 does not fit in a U8 (0 to 255)");
    assert_eq!(
        eval(&["let n = 300", "u8(n)"]),
        ["error: u8: 300 does not fit in a U8 (0 to 255)"]
    );
    assert_eq!(one("int(u64(5)) + 1"), "6 : Int");
    // A conversion leaves the type of what it converts alone.
    assert_eq!(
        eval(&["fn z() -> S8 { let a = 100; let b = a + a; s8(b) }", "z()"]),
        ["error: s8: 200 does not fit in an S8 (-128 to 127) (in z line 1)"]
    );
    assert_eq!(
        eval(&[
            "fn g() -> Int { var n = 7; n += 1; let b = u8(n); n + int(b) }",
            "g()"
        ]),
        ["16 : Int"]
    );
    // Negating an integer whose type is inferred later still needs a sign.
    assert_eq!(
        one("fn h() -> U8 { let a = 1; -a }"),
        "type error: cannot negate a U8: it has no sign"
    );
    assert_eq!(one("fn k() -> S8 { let a = 1; -a }"), "k : fn() -> S8");
    assert_eq!(
        one("int(u64(0xFFFF_FFFF_FFFF_FFFF))"),
        "error: int: 18446744073709551615 does not fit in an Int (-9223372036854775808 to 9223372036854775807)"
    );
    assert_eq!(one("float(s16(-3))"), "-3.0 : Float");
    assert_eq!(one("s8(-5).abs()"), "5 : S8");
    assert_eq!(one("u8(255).signed()"), "-1 : S8");
    assert_eq!(one("(-1).unsigned()"), "18446744073709551615 : U64");
    assert_eq!(
        one("(-1).signed()"),
        "type error: signed: takes an unsigned integer, not Int"
    );
    assert_eq!(one("u8(250).wrapping_add(10)"), "4 : U8");
    assert_eq!(one("u8(3).wrapping_sub(4)"), "255 : U8");
    assert_eq!(
        one("u64(0xFFFF_FFFF_FFFF_FFFF).wrapping_mul(0xFFFF_FFFF_FFFF_FFFF)"),
        "1 : U64"
    );
    assert_eq!(one("s8(127).wrapping_add(1)"), "-128 : S8");
    assert_eq!(one("u16(0xab).hex()"), "\"00ab\" : Str");
    assert_eq!(one("(255).hex()"), "\"ff\" : Str");
    assert_eq!(one("s8(-1).hex()"), "\"ff\" : Str");
    // Patterns can be of any integer type, and must fit it.
    assert_eq!(
        one("match u8(3) { 0 => \"zero\", 3 => \"three\", _ => \"other\" }"),
        "\"three\" : Str"
    );
    assert_eq!(
        one("match u8(3) { 300 => 1, _ => 2 }"),
        "type error: 300 does not fit in a U8 (0 to 255)"
    );
    assert_eq!(
        one("match \"a\" { 1 => 1, _ => 2 }"),
        "type error: the pattern 1 is an Int, but this matches a Str"
    );
    // Traits on sized types and Bytes.
    assert_eq!(
        eval(&[
            "trait Size { fn size(self) -> Int }",
            "impl Size for U16 { fn size(self) -> Int { 2 } }",
            "impl Size for Bytes { fn size(self) -> Int { self.len() } }",
            "fn total<T: Size>(xs: List<T>) -> Int { xs.iter().map(fn(x) { x.size() }).sum() }",
            "[total([u16(1), 2]), total([bytes(3)])]"
        ]),
        ["[4, 3] : List<Int>"]
    );
    // Methods on sized types and Bytes.
    assert_eq!(
        eval(&[
            "fn U8.is_digit(self) -> Bool { self >= 0x30 && self <= 0x39 }",
            "fn Bytes.digits(self) -> Int { var n = 0; for b in self { if b.is_digit() { n += 1 } }; n }",
            "bytes(\"a1b22\").digits()"
        ]),
        ["3 : Int"]
    );
    assert_eq!(
        eval(&[
            "fn total(xs: List<U8>) -> U32 {\n  var t: U32 = 0\n  for x in xs { t += u32(x) }\n  t\n}",
            "total([1, 2, 255])"
        ]),
        ["258 : U32"]
    );
}

#[test]
fn bit_operators() {
    assert_eq!(one("0xf0 | 0x0f"), "255 : Int");
    assert_eq!(one("0xff & 0b1010"), "10 : Int");
    assert_eq!(one("0xff ^ 0x0f"), "240 : Int");
    assert_eq!(one("1 << 4"), "16 : Int");
    assert_eq!(one("-16 >> 2"), "-4 : Int");
    assert_eq!(one("!0"), "-1 : Int");
    assert_eq!(one("!u8(0x0f)"), "240 : U8");
    // Shifts drop the bits shifted out; >> keeps a signed number's sign.
    assert_eq!(one("u8(0x81) << 1"), "2 : U8");
    assert_eq!(one("u8(0xf0) >> 4"), "15 : U8");
    assert_eq!(one("s8(-16) >> 2"), "-4 : S8");
    assert_eq!(one("u16(1) << u8(15)"), "32768 : U16");
    assert_eq!(one("u8(1) << 8"), "error: cannot shift a U8 by 8: it has 8 bits");
    assert_eq!(one("1 << -1"), "error: cannot shift an Int by -1: it has 64 bits");
    // They bind tighter than comparisons, as in Rust.
    assert_eq!(one("6 & 4 == 4"), "true : Bool");
    assert_eq!(one("1 | 2 ^ 3 & 4 << 1"), "3 : Int");
    assert_eq!(
        eval(&[
            "var f: U8 = 1",
            "f <<= 3",
            "f |= 1",
            "f ^= 0xff",
            "f &= 0x7f",
            "f >>= 1",
            "f"
        ]),
        ["59 : U8"]
    );
    assert_eq!(one("1.5 & 1.0"), "type error: & works on integers, not Float");
    assert_eq!(
        one("1 << 1.0"),
        "type error: << shifts by an integer, not a Float"
    );
}

#[test]
fn bytes() {
    assert_eq!(one("let b = bytes(4)"), "b : Bytes");
    assert_eq!(one("bytes(2)"), "bytes([0x00, 0x00]) : Bytes");
    assert_eq!(one("bytes(\"hi\")"), "bytes([0x68, 0x69]) : Bytes");
    assert_eq!(one("bytes([1, 0xff])"), "bytes([0x01, 0xff]) : Bytes");
    assert_eq!(
        one("bytes([256])"),
        "type error: 256 does not fit in a U8 (0 to 255)"
    );
    assert_eq!(one("bytes(\"hé\").utf8()"), "Some(\"hé\") : Option<Str>");
    assert_eq!(one("bytes([0xff]).utf8()"), "None : Option<Str>");
    assert_eq!(
        eval(&["var b = bytes(2)", "b[0] = 0xab", "b[1] += 1", "b"]),
        ["bytes([0xab, 0x01]) : Bytes"]
    );
    assert_eq!(
        eval(&["var b = bytes(2)", "b[1] = 256"]),
        ["type error: 256 does not fit in a U8 (0 to 255)"]
    );
    assert_eq!(
        eval(&["let b = bytes(2)", "b[2]"]),
        ["error: index 2 is out of range (the length is 2)"]
    );
    assert_eq!(
        one("bytes([1, 2]) + bytes([3])"),
        "bytes([0x01, 0x02, 0x03]) : Bytes"
    );
    assert_eq!(
        one("bytes([1, 2, 3]).slice(start: 1, end: 3)"),
        "bytes([0x02, 0x03]) : Bytes"
    );
    assert_eq!(one("list(bytes([1, 2]))"), "[1, 2] : List<U8>");
    assert_eq!(one("bytes([1, 2]) == bytes([1, 2])"), "true : Bool");
    assert_eq!(one("bytes([0xde, 0xad, 1]).hex()"), "\"dead01\" : Str");
    assert_eq!(
        eval(&[
            "var b = bytes(0)",
            "b.push(7)",
            "b.push(9)",
            "[b.len(), int(b.pop()), b.len()]"
        ]),
        ["[2, 9, 1] : List<Int>"]
    );
    assert_eq!(
        eval(&["var t = 0", "for x in bytes([1, 2, 3]) { t += int(x) }", "t"]),
        ["6 : Int"]
    );
    // Bytes can change, like lists, so they have one name at a time: a
    // global keeps them, and a second name copies them.
    assert_eq!(
        eval(&["var a = bytes(1)", "var b = a"]),
        ["type error: a is a global var, so what it holds stays in it: keep a copy: bytes(a)"]
    );
    assert_eq!(
        eval(&["let a = bytes(1)", "var b = bytes(a)", "b[0] = 1", "a"]),
        ["bytes([0x00]) : Bytes"]
    );
    assert_eq!(one("bytes(-1)"), "error: bytes: cannot make -1 bytes");
}

#[test]
fn numbers_in_bytes() {
    let b = "let b = bytes([0x12, 0x34, 0x56, 0x78, 0x9a, 0xbc, 0xde, 0xf0])";
    assert_eq!(eval(&[b, "b.u16_be(0)"]), ["4660 : U16"]);
    assert_eq!(eval(&[b, "b.u16_le(0).hex()"]), ["\"3412\" : Str"]);
    assert_eq!(eval(&[b, "b.u32_be(4).hex()"]), ["\"9abcdef0\" : Str"]);
    assert_eq!(eval(&[b, "b.u32_le(4).hex()"]), ["\"f0debc9a\" : Str"]);
    assert_eq!(eval(&[b, "b.u64_be(0).hex()"]), ["\"123456789abcdef0\" : Str"]);
    assert_eq!(eval(&[b, "b.u64_le(0).hex()"]), ["\"f0debc9a78563412\" : Str"]);
    assert_eq!(eval(&[b, "b.u16_be(6).signed()"]), ["-8464 : S16"]);
    assert_eq!(
        eval(&[b, "b.u32_be(5)"]),
        ["error: u32_be: 4 bytes at 5 are not within the 8 there are"]
    );
    assert_eq!(
        eval(&[b, "b.u16_be(-1)"]),
        ["error: u16_be: 2 bytes at -1 are not within the 8 there are"]
    );
    assert_eq!(
        eval(&[
            "var b = bytes(17)",
            "b.set_be(0, u16(0x1234))",
            "b.set_le(2, u16(0x1234))",
            "b.set_be(4, u32(0xdeadbeef))",
            "let n = -2",
            "b.set_le(8, n)",
            "b.set_be(16, s8(-1))",
            "b.hex()"
        ]),
        ["\"12343412deadbeeffeffffffffffffffff\" : Str"]
    );
    assert_eq!(
        eval(&["var b = bytes(4)", "b.set_be(0, 1)"]),
        ["type error: set_be: cannot tell how many bytes to write: give the value a type, like u16(x)"]
    );
    assert_eq!(
        eval(&["var b = bytes(4)", "b.set_be(2, u32(1))"]),
        ["error: set_be: 4 bytes at 2 are not within the 4 there are"]
    );
}

#[test]
fn a_binary_packet_decodes_into_a_record() {
    assert_eq!(
        eval(&[
            "record Udp { src: U16, dst: U16, len: U16, sum: U16 }",
            "fn udp(b: Bytes) -> Option<Udp> {\n  if b.len() < 8 { return None }\n  Some(Udp { src: b.u16_be(0), dst: b.u16_be(2), len: b.u16_be(4), sum: b.u16_be(6) })\n}",
            "udp(bytes([0x30, 0x39, 0x00, 0x35, 0x00, 0x08, 0x00, 0x00]))"
        ]),
        ["Some(Udp { src: 12345, dst: 53, len: 8, sum: 0 }) : Option<Udp>"]
    );
}

/// Every line of every input.
fn transcript(inputs: &[&str]) -> Vec<String> {
    let mut session = Session::default();
    let mut out = Vec::new();
    for input in inputs {
        out.push(format!("sq> {input}"));
        match session.eval(input) {
            Outcome::Done(lines) => out.extend(lines),
            Outcome::Incomplete => out.push("(incomplete)".into()),
        }
    }
    out
}

const SHOW: &str = "trait Show {
  fn show(self) -> Str
  fn loud(self) -> Str { self.show() + \"!\" }
}
record Point { x: Int, y: Int }
impl Show for Point {
  fn show(self) -> Str { \"({self.x}, {self.y})\" }
}
impl Show for Int { fn show(self) -> Str { str(self) } }
impl<T: Show> Show for List<T> {
  fn show(self) -> Str { \"[\" + self.iter().map(fn(x) { x.show() }).to_list().join(\", \") + \"]\" }
}";

#[test]
fn traits_give_types_methods() {
    assert_eq!(
        eval(&[SHOW]),
        [
            "trait Show",
            "record Point",
            "impl Show for Point",
            "impl Show for Int",
            "impl Show for List<T>"
        ]
    );
    // Methods from an impl, and from the trait's default, which calls
    // the type's own.
    assert_eq!(
        eval(&[
            SHOW,
            "[Point { x: 1, y: 2 }.show(), Point { x: 1, y: 2 }.loud(), 3.loud()]"
        ]),
        [r#"["(1, 2)", "(1, 2)!", "3!"] : List<Str>"#]
    );
    // An impl for every List whose items have Show.
    assert_eq!(
        eval(&[SHOW, "[[1, 2], [3]].loud()"]),
        ["\"[[1, 2], [3]]!\" : Str"]
    );
    assert_eq!(
        eval(&[SHOW, "[\"a\"].show()"]),
        ["type error: Str does not implement Show: impl Show for Str { ... } adds it"]
    );
    assert_eq!(
        eval(&[SHOW, "fn f<T: Show>(x: T) -> Str { x.show() }", "f([\"a\"])"]),
        [
            "type error: Str does not implement Show: impl Show for Str { ... } adds it (impl Show for List<T> needs it, for List<Str>)"
        ]
    );
    // Self is the type the impl is for; in the trait, whichever type has it.
    assert_eq!(
        eval(&[
            "trait Same {\n  fn eq(self, other: Self) -> Bool\n  fn ne(self, other: Self) -> Bool { !self.eq(other) }\n}",
            "enum Color { Red, Green }",
            "impl Same for Color { fn eq(self, other: Self) -> Bool { str(self) == str(other) } }",
            "[Color.Red.eq(.Red), Color.Red.ne(.Red), Color.Red.ne(.Green)]"
        ]),
        ["[true, false, true] : List<Bool>"]
    );
    // A trait's method can be generic itself.
    assert_eq!(
        eval(&[
            "trait Each { fn each<U>(self, f: fn(Int) -> U) -> List<U> }",
            "impl Each for Range {\n  fn each<U>(self, f: fn(Int) -> U) -> List<U> {\n    var out = []\n    for i in self { out.push(await f(i)) }\n    out\n  }\n}",
            "fn strs<T: Each>(x: T) -> List<Str> { x.each(fn(i) { str(i) }) }",
            "[(0..3).each(fn(i) { i * 2 }).len(), strs(1..3).len()]"
        ]),
        ["[3, 2] : List<Int>"]
    );
    // Classes implement traits too, and their objects dispatch.
    assert_eq!(
        eval(&[
            SHOW,
            "class Counter { var n: Int }",
            "impl Show for Counter { fn show(self) -> Str { \"#{self.n}\" } }",
            "fn all<T: Show>(xs: List<T>) -> Str { xs.iter().map(fn(x) { x.loud() }).to_list().join(\" \") }",
            "let c = Counter { n: 1 }; c.n += 1; all([c, Counter { n: 5 }])"
        ]),
        ["c : Counter", "\"#2! #5!\" : Str"]
    );
    // A trait with no methods marks types.
    assert_eq!(
        eval(&[
            "trait Small {}",
            "impl Small for Bool {}",
            "fn keep<T: Small>(x: T) -> T { x }",
            "keep(true)"
        ]),
        ["true : Bool"]
    );
    assert_eq!(
        eval(&["trait Small {}", "fn keep<T: Small>(x: T) -> T { x }", "keep(1)"]),
        ["type error: Int does not implement Small: impl Small for Int { ... } adds it"]
    );
}

#[test]
fn bounds_let_generic_code_call_trait_methods() {
    let all =
        "fn all<T: Show>(xs: List<T>) -> Str { xs.iter().map(fn(x) { x.loud() }).to_list().join(\" \") }";
    assert_eq!(eval(&[SHOW, all]), ["all : fn<T: Show>(List<T>) -> Str"]);
    // Each value runs its own type's method.
    assert_eq!(
        eval(&[
            SHOW,
            all,
            "[all([1, 2]), all([Point { x: 0, y: 0 }]), all([[3]])]"
        ]),
        [r#"["1! 2!", "(0, 0)!", "[3]!"] : List<Str>"#]
    );
    assert_eq!(
        eval(&[SHOW, all, "all([\"a\"])"]),
        ["type error: Str does not implement Show: impl Show for Str { ... } adds it"]
    );
    assert_eq!(
        eval(&[SHOW, all, "all([])"]),
        ["type error: cannot tell which type should implement Show here: add a type"]
    );
    // Through enums too, and impls for generic enums.
    assert_eq!(
        eval(&[
            SHOW,
            all,
            "enum Shape { Dot, Line(Int) }",
            "impl Show for Shape { fn show(self) -> Str { match self { .Dot => \".\", .Line(n) => str(n) } } }",
            "impl<T: Show> Show for Option<T> { fn show(self) -> Str { match self { Some(x) => x.show(), None => \"none\" } } }",
            "all([Some(Shape.Dot), Some(.Line(2)), None])"
        ]),
        ["\".! 2! none!\" : Str"]
    );
    // Without a bound, the method is unknown, and a bound must be passed on.
    assert_eq!(
        eval(&[SHOW, "fn f<T>(x: T) -> Str { x.show() }"]),
        ["type error: T has no method show: require a trait that has it, like <T: Show>"]
    );
    assert_eq!(
        eval(&[SHOW, all, "fn f<T>(x: T) -> Str { all([x]) }"]),
        ["type error: T does not implement Show: require it, like <T: Show>"]
    );
    assert_eq!(
        eval(&[SHOW, all, "fn f<T: Show>(x: T) -> Str { all([x, x]) }", "f(7)"]),
        ["\"7! 7!\" : Str"]
    );
    // Several bounds, and a name two of them share.
    assert_eq!(
        eval(&[
            SHOW,
            "trait Size { fn size(self) -> Int }",
            "impl Size for Int { fn size(self) -> Int { self } }",
            "fn both<T: Show + Size>(x: T) -> Str { \"{x.show()} is {x.size()}\" }",
            "both(4)"
        ]),
        ["\"4 is 4\" : Str"]
    );
    assert_eq!(
        eval(&[
            SHOW,
            "trait Other { fn show(self) -> Int }",
            "fn f<T: Show + Other>(x: T) -> Str { x.show() }"
        ]),
        ["type error: show is a method of both Show and Other: which one T means is unclear"]
    );
    // Without a matching trait method, built-ins still work on T.
    assert_eq!(
        eval(&[SHOW, "fn f<T: Show>(x: T) -> Str { str(x) }", "f(1)"]),
        ["\"1\" : Str"]
    );
}

#[test]
fn impls_must_match_their_trait() {
    assert_eq!(
        eval(&[SHOW, "impl Show for Point { fn show(self) -> Int { 1 } }"]),
        ["type error: Point.show should be fn(Point) -> Str, as trait Show says, not fn(Point) -> Int"]
    );
    assert_eq!(
        eval(&[SHOW, "impl Show for Bool {}"]),
        ["type error: impl Show for Bool needs show"]
    );
    assert_eq!(
        eval(&[
            SHOW,
            "impl Show for Bool {\n  fn show(self) -> Str { \"b\" }\n  fn other(self) {}\n}"
        ]),
        ["type error: line 3: Show has no method other (its methods: show, loud)"]
    );
    assert_eq!(
        eval(&[SHOW, "impl Show for Nope { fn show(self) -> Str { \"\" } }"]),
        ["type error: unknown type Nope"]
    );
    assert_eq!(
        eval(&["record Point { x: Int }", "impl Point for Int {}"]),
        ["type error: Point is a type, not a trait"]
    );
    assert_eq!(one("impl Nope for Int {}"), "type error: unknown trait Nope");
    assert_eq!(
        one("impl Show for List<Int> {}"),
        "syntax error: an impl is for every List: write impl<T> Show for List<T> (one for List<Int> alone is not supported)"
    );
    assert_eq!(
        one("impl<T> Show for Int {}"),
        "syntax error: the type parameter T is not in Int's type: give it as Int<T>"
    );
    assert_eq!(
        eval(&[SHOW, "impl Show for List { fn show(self) -> Str { \"\" } }"]),
        ["type error: List takes 1 type argument"]
    );
    assert_eq!(
        one("trait T { fn f(x: Int) -> Int }"),
        "syntax error: a method's first parameter is self: fn Point.norm(self) -> Int"
    );
    assert_eq!(
        one("trait T { fn f(self) -> Int\n  fn f(self) -> Int }"),
        "syntax error: line 2: T has two methods named f"
    );
    // Bounds are sets: their order does not matter.
    assert_eq!(
        eval(&[
            SHOW,
            "trait Same {}",
            "trait Each { fn each<U: Show + Same>(self, u: U) }",
            "impl Each for Point { fn each<U: Same + Show>(self, _u: U) {} }"
        ]),
        ["impl Each for Point"]
    );
    // Two traits cannot give a type one method name.
    assert_eq!(
        eval(&[
            SHOW,
            "trait Other { fn show(self) -> Int }",
            "impl Other for Point { fn show(self) -> Int { 1 } }"
        ]),
        [
            "type error: Point already has a method show from impl Show for Point: two traits cannot give a type the same method"
        ]
    );
    // A trait's method is changed in its impl, not by fn.
    assert_eq!(
        eval(&[SHOW, "fn Point.show(self) -> Str { \"p\" }"]),
        ["type error: Point.show is Show's method for Point: change it in impl Show for Point { ... }"]
    );
    assert_eq!(
        eval(&[
            SHOW,
            "fn f() { impl Show for Bool { fn show(self) -> Str { \"\" } } }"
        ]),
        ["type error: impls are defined at the top level, not inside a block"]
    );
    assert_eq!(
        one("fn f() { trait T {} }"),
        "type error: traits are defined at the top level, not inside a block"
    );
    // Traits and types are apart.
    assert_eq!(
        eval(&[SHOW, "fn f(x: Show) {}"]),
        [
            "type error: Show is a trait, not a type: take a type parameter that has it, like fn f<T: Show>(x: T)"
        ]
    );
    assert_eq!(
        eval(&[SHOW, "fn f<T: Point>(x: T) {}"]),
        ["type error: Point is a type, not a trait: T must be a trait's, like T: Show"]
    );
    assert_eq!(
        eval(&[SHOW, "record Show { x: Int }"]),
        ["type error: Show is a trait: pick another name"]
    );
    assert_eq!(
        eval(&[SHOW, "trait Point {}"]),
        ["type error: Point is a type: pick another name for the trait"]
    );
    assert_eq!(
        one("fn f(x: Int) -> Self { x }"),
        "type error: Self is the type a trait or impl is for: use it only in one"
    );
}

#[test]
fn traits_and_impls_change_live() {
    // An impl defined again changes what its callers run, generic or not.
    assert_eq!(
        eval(&[
            SHOW,
            "fn f<T: Show>(x: T) -> Str { x.show() }",
            "fn g(p: Point) -> Str { p.show() }",
            "impl Show for Point { fn show(self) -> Str { \"P\" } }",
            "[f(Point { x: 1, y: 2 }), g(Point { x: 1, y: 2 }), Point { x: 1, y: 2 }.loud()]"
        ]),
        [r#"["P", "P", "P!"] : List<Str>"#]
    );
    // A trait defined again, the same but for a default's body, gives
    // the new default to the types that use it.
    assert_eq!(
        eval(&[
            SHOW,
            "trait Show {\n  fn show(self) -> Str\n  fn loud(self) -> Str { self.show() + \"!!\" }\n}",
            "3.loud()"
        ]),
        ["\"3!!\" : Str"]
    );
    // An impl can take the default back, or give its own.
    assert_eq!(
        eval(&[
            SHOW,
            "impl Show for Int {\n  fn show(self) -> Str { str(self) }\n  fn loud(self) -> Str { \"LOUD\" }\n}",
            "fn f<T: Show>(x: T) -> Str { x.loud() }",
            "f(1)"
        ]),
        ["\"LOUD\" : Str"]
    );
    // A trait that changes takes its impls and users along.
    assert_eq!(
        eval(&[SHOW, "trait Show { fn show(self) -> Int }"]),
        [
            "type error: Show would change, but impl Show for Int, impl Show for List<T>, impl Show for Point use it: redefine them too, in the same input"
        ]
    );
    assert_eq!(
        eval(&[
            "trait Show { fn show(self) -> Str }",
            "fn f<T: Show>(x: T) -> Str { x.show() }",
            "trait Show { fn show(self) -> Int }"
        ]),
        ["type error: Show would change, but f uses it: redefine it too, in the same input"]
    );
    assert_eq!(
        eval(&[
            "trait Show { fn show(self) -> Str }",
            "impl Show for Int { fn show(self) -> Str { \"\" } }",
            "trait Show { fn show(self) -> Int }\nimpl Show for Int { fn show(self) -> Int { self } }",
            "5.show() + 1"
        ]),
        ["6 : Int"]
    );
    // So does a type, with its impls.
    assert_eq!(
        eval(&[SHOW, "record Point { x: Int }"]),
        [
            "type error: Point would change, but impl Show for Point uses it: redefine it too, in the same input"
        ]
    );
    assert_eq!(
        eval(&[
            SHOW,
            "record Point { x: Int }\nimpl Show for Point { fn show(self) -> Str { str(self.x) } }",
            "Point { x: 4 }.loud()"
        ]),
        ["\"4!\" : Str"]
    );
    // An impl whose type's arguments need more takes its users along.
    assert_eq!(
        eval(&[
            SHOW,
            "trait Small {}",
            "fn f() -> Str { [1].show() }",
            "impl<T: Show + Small> Show for List<T> { fn show(self) -> Str { \"\" } }"
        ]),
        [
            "type error: List.show would change type from fn<T: Show>(List<T>) -> Str to fn<T: Show + Small>(List<T>) -> Str, but f uses it: redefine it too, in the same input"
        ]
    );
    assert_eq!(
        eval(&[
            "trait Small {}\ntrait Big {}",
            "impl<T> Small for List<T> {}",
            "fn f<T: Small>(_x: T) -> Int { 1 }",
            "fn g() -> Int { f([1]) }",
            "let k = fn() { f([2]) }",
            "var fs = [fn() { f([3]) }]",
            "fs.push(fn() { f([4]) })",
            "impl<T: Big> Small for List<T> {}"
        ]),
        [
            "type error: impl Small for List<T> would change, but fs, g, k, code stored by an earlier input use it: redefine them too, in the same input"
        ]
    );
    // Code that relies on an impl through a generic call is noted, so
    // an impl that asks more of its type's arguments takes it along.
    assert_eq!(
        eval(&[
            SHOW,
            "trait Small {}",
            "fn f<T: Show>(x: T) -> Str { x.show() }",
            "fn g() -> Str { f([Point { x: 1, y: 2 }]) }",
            "impl<T: Show + Small> Show for List<T> { fn show(self) -> Str { \"\" } }\nfn f<T: Show>(_x: T) -> Str { \"\" }"
        ]),
        [
            "type error: line 1: impl Show for List<T> would change, but g uses it: redefine it too, in the same input"
        ]
    );
    // An impl may ask less.
    assert_eq!(
        eval(&[
            "trait Small {}\ntrait Big {}",
            "impl<T: Big> Small for List<T> {}",
            "fn f<T: Small>(_x: T) -> Int { 1 }",
            "impl<T> Small for List<T> {}",
            "f([1])"
        ]),
        ["1 : Int"]
    );
    // A method a trait drops leaves its types, if nothing uses it.
    assert_eq!(
        eval(&[
            SHOW,
            "trait Show { fn show(self) -> Str }\nimpl Show for Point { fn show(self) -> Str { \"p\" } }\nimpl Show for Int { fn show(self) -> Str { \"i\" } }\nimpl<T: Show> Show for List<T> { fn show(self) -> Str { \"l\" } }",
            "Point { x: 1, y: 2 }.loud()"
        ]),
        ["type error: Point has no method loud: fn Point.loud(self) defines one"]
    );
    assert_eq!(
        eval(&[
            SHOW,
            "fn h(p: Point) -> Str { p.loud() }",
            "trait Show { fn show(self) -> Str }\nimpl Show for Point { fn show(self) -> Str { \"p\" } }\nimpl Show for Int { fn show(self) -> Str { \"i\" } }\nimpl<T: Show> Show for List<T> { fn show(self) -> Str { \"l\" } }"
        ]),
        [
            "type error: line 2: Point.loud would go, its trait no longer having it, but h uses it: redefine it too, in the same input"
        ]
    );
    // A default does not replace a method the type has of its own.
    assert_eq!(
        eval(&[
            "record Point { x: Int }",
            "fn Point.loud(self) -> Str { \"mine\" }",
            "trait Show {\n  fn show(self) -> Str\n  fn loud(self) -> Str { self.show() + \"!\" }\n}",
            "impl Show for Point { fn show(self) -> Str { \"p\" } }"
        ]),
        [
            "type error: Point has a method loud of its own, which Show's default would replace: give impl Show for Point its own loud"
        ]
    );
    assert_eq!(
        eval(&[
            "record Point { x: Int }",
            "fn Point.loud(self) -> Str { \"mine\" }",
            "trait Show {\n  fn show(self) -> Str\n  fn loud(self) -> Str { self.show() + \"!\" }\n}",
            "impl Show for Point {\n  fn show(self) -> Str { \"p\" }\n  fn loud(self) -> Str { \"mine\" }\n}",
            "Point { x: 1 }.loud()"
        ]),
        ["\"mine\" : Str"]
    );
    // A default method's code is checked once, and its uses kept.
    assert_eq!(
        eval(&[
            "fn n() -> Int { 1 }",
            "trait T { fn t(self) -> Int { n() } }",
            "fn n() -> Str { \"\" }"
        ]),
        [
            "type error: n would change type from fn() -> Int to fn() -> Str, but trait T uses it: redefine it too, in the same input"
        ]
    );
    // An input that fails defines none of it.
    assert_eq!(
        eval(&[
            "trait T { fn t(self) -> Int }",
            "impl T for Int { fn t(self) -> Int { 1 / 0 } }\n5.t()",
            ":defs"
        ])[..2],
        [
            "trait T",
            "and the prelude's: Bool.sort_false_first, Bool.sort_true_first, Bytes.chunks, Bytes.iter, Char.is_ascii, Char.is_ascii_alphabetic, Char.is_ascii_alphanumeric, Char.is_ascii_digit, Char.is_ascii_hexdigit, Char.is_ascii_lowercase, Char.is_ascii_uppercase, Char.is_ascii_whitespace, Char.len_utf8, Char.to_ascii_lowercase, Char.to_ascii_uppercase, Char.to_digit, Eq, FirstDone, Iter.all, Iter.any, Iter.chunks, Iter.count, Iter.enumerate, Iter.filter, Iter.find, Iter.first, Iter.flatten, Iter.map, Iter.position, Iter.reduce, Iter.skip, Iter.sum, Iter.take, Iter.to_list, Iter.zip, Iter.zip_bytes, List.contains, List.first, List.get, List.iter, List.last, List.repeat, List.rev, List.reverse, List.sort_by, Located, Lock, Lock.hold, Lock.new, Map, Map.at, Map.clear, Map.contains_key, Map.copy, Map.from, Map.get, Map.insert, Map.iter, Map.keys, Map.len, Map.new, Map.pack, Map.remove, Map.same, Map.values, Option, Option.and_then, Option.expect, Option.map, Option.ok_or, Option.unwrap_or, PipeReader, PipeReader.drop, PipeReader.items, PipeState, Range.iter, Range.rev, Range.step_by, Result, Result.and_then, Result.expect, Result.map, Result.map_err, Result.ok, Sender, Sender.drop, Sender.end, Sender.send, Set, Set.add, Set.clear, Set.code, Set.contains, Set.copy, Set.difference, Set.entry_of, Set.from, Set.insert, Set.intersection, Set.is_subset, Set.iter, Set.leave_out, Set.len, Set.new, Set.pack, Set.place, Set.rebuild, Set.remove, Set.same, Set.search, Set.union, Str.around_byte, Str.byte_find, Str.byte_find_from, Str.chars, Str.contains, Str.ends_with, Str.find, Str.holds_at_byte, Str.lines, Str.pad_end, Str.pad_start, Str.parse_int, Str.repeat, Str.replace, Str.rsplit_once, Str.split_once, Str.starts_with, Str.strip_prefix, Str.strip_suffix, Str.to_ascii_lowercase, Str.to_ascii_uppercase, Str.trim, Str.trim_end, Str.trim_start, Str.with_other_case, StrBuilder, StrBuilder.byte_len, StrBuilder.new, StrBuilder.push, StrBuilder.push_char, StrBuilder.to_str, Stream, Stream.drop, Stream.next, Task, Task.done, Task.drop, Task.is_done, Task.result, Task.stop, U8.is_ascii_alphabetic, U8.is_ascii_alphanumeric, U8.is_ascii_digit, U8.is_ascii_whitespace, assert_eq, finish, first_of, pipe, sqd_decimal, sqd_escaped, sqd_hex",
        ]
    );
}

#[test]
fn classes() {
    let counter = "class Counter {\n  let name: Str\n  var count: Int\n}";
    let new = "fn Counter.new(name: Str) -> Counter { Counter { name, count: 0 } }";
    let bump = "fn Counter.bump(self) { self.count += 1 }";
    assert_eq!(one(counter), "class Counter");
    assert_eq!(eval(&[counter, new]), ["Counter.new : fn(Str) -> Counter"]);
    // Two names for one object: a change through one shows through both.
    assert_eq!(
        eval(&[
            counter,
            new,
            bump,
            "let c = Counter.new(\"clicks\")",
            "let d = c",
            "d.bump()",
            "d.count += 10",
            "c"
        ]),
        ["Counter { name: \"clicks\", count: 11 } : Counter"]
    );
    // Calling the type calls its new.
    assert_eq!(
        eval(&[counter, new, bump, "let c = Counter(\"b\")", "c.bump()", "c"]),
        ["Counter { name: \"b\", count: 1 } : Counter"]
    );
    // An object has an identity.
    assert_eq!(
        eval(&[
            counter,
            new,
            "let c = Counter.new(\"a\")",
            "[c === c, c === Counter.new(\"a\")]"
        ]),
        ["[true, false] : List<Bool>"]
    );
    // A closure, a list and a copy.
    assert_eq!(
        eval(&[
            counter,
            new,
            "let c = Counter.new(\"a\")",
            "let inc = fn() { c.count += 1 }",
            "inc()",
            "let cs = [c, Counter { count: 5, ..c }]",
            "cs[1].count *= 2",
            "[c.count, cs[0].count, cs[1].count]"
        ]),
        ["[1, 1, 10] : List<Int>"]
    );
    // An object can hold itself.
    assert_eq!(
        eval(&[
            "class Node { value: Int, var next: Option<Node> }",
            "let n = Node { value: 1, next: None }",
            "n.next = Some(n)",
            "n.next.unwrap_or(n).value"
        ]),
        ["1 : Int"]
    );
    assert_eq!(
        eval(&[counter, ":show Counter"]),
        counter.lines().collect::<Vec<_>>()
    );
    assert!(eval(&[counter, ":defs"]).contains(&"class Counter".to_string()));
}

#[test]
fn byte_layouts() {
    let extent = "record Extent le { block: U32 at 0, length: U16 at 4 }";
    let e = "let e = Extent { block: 1, length: 2 }";
    assert_eq!(
        eval(&[extent, e, "e.to_bytes()"]),
        ["bytes([0x01, 0x00, 0x00, 0x00, 0x02, 0x00]) : Bytes"]
    );
    // The Bytes it writes into have to be ones that can change.
    let last = |lines: &[&str]| eval(lines).pop().unwrap();
    assert_eq!(
        last(&[extent, e, "let b = bytes(6)", "e.write_to(b, 0)"]),
        "type error: b is not a var, so the Bytes in it cannot change: define it with var b = ..., take it with own, or change a copy: var copy = bytes(b)"
    );
    assert!(last(&[extent, "fn put(e: Extent, b: Bytes) { e.write_to(b, 0) }"]).contains("b is not a var"));
    // Defined again without a layout, it loses the functions, unless code
    // uses them.
    let plain = "record Extent { start: U32 }";
    assert_eq!(
        last(&[extent, plain, "Extent.size()"]),
        "type error: Extent has no static function size: fn Extent.size(...) defines one"
    );
    assert_eq!(
        last(&[extent, "fn f() -> Int { Extent.size() }", plain]),
        "type error: Extent.size would go, its type no longer giving it, but f uses it: redefine it too, in the same input"
    );
    assert_eq!(
        eval(&[
            extent,
            "record Extent be { start: U16 at 2 }",
            "Extent { start: 1 }.to_bytes()"
        ]),
        ["bytes([0x00, 0x00, 0x00, 0x01]) : Bytes"]
    );
    // Code that lends it Bytes that cannot change does not keep doing so.
    assert_eq!(
        last(&[
            "record E { a: U32 }",
            "fn E.write_to(self, raw: Bytes, at: Int) -> Nil { print(self.a, raw, at) }",
            "let b = bytes(4)",
            "fn f() { E { a: 1 }.write_to(b, 0) }",
            "record E le { a: U32 at 0 }",
        ]),
        "type error: E.write_to would change the Bytes it is given, but f uses it: redefine it too, in the same input"
    );
    // Its functions are taken.
    assert!(
        last(&[&format!("{extent}; fn Extent.size() -> Int {{ 1 }}")])
            .contains("Extent.size is defined twice"),
    );
}

#[test]
fn byte_layout_errors() {
    let error = |source: &str| crate::parser::parse(source).unwrap_err().to_string();
    for (source, message) in [
        (
            "record R { a: U8 at 0 }",
            "say the order of the numbers' bytes, for its fields to have places: record R le { ... }, or be",
        ),
        (
            "record R le { a: U8 }",
            "expected at, and the byte a is at, found }",
        ),
        ("record R le { a: U8 at x }", "expected a byte's number, found x"),
        (
            "record R le { a: Str at 0 }",
            "a field of a byte layout is an integer or Bytes: a is neither",
        ),
        (
            "record R le { a: Bytes at 4 }",
            "expected where a ends, like at 4..20, found }",
        ),
        (
            "record R le { a: Bytes at 4..4 }",
            "a has no bytes: its range is empty",
        ),
        (
            "record R le { a: U32 at 0, b: U8 at 3 }",
            "b (bytes 3..4) overlaps a (bytes 0..4)",
        ),
        (
            "record R le { a: U8 at 268435456 }",
            "a ends past 268435456, the most Bytes can hold",
        ),
        (
            "record R le { a: U8 at 0xffff_ffff_ffff_ffff }",
            "a ends past 268435456, the most Bytes can hold",
        ),
        ("record R le { }", "R has no fields, so it has no byte layout"),
        (
            "record R<T> le { a: U8 at 0 }",
            "only a plain record, with no type parameters, has a byte layout",
        ),
        (
            "class R le { a: U8 at 0 }",
            "only a plain record, with no type parameters, has a byte layout",
        ),
        (
            "enum R le { A }",
            "only a plain record, with no type parameters, has a byte layout",
        ),
    ] {
        assert_eq!(error(source), format!("line 1: {message}"), "{source}");
    }
}

#[test]
fn class_errors() {
    let counter = "class Counter { name: Str, var count: Int }";
    let new = "fn Counter.new(name: Str) -> Counter { Counter { name, count: 0 } }";
    let bump = "fn Counter.bump(self) { self.count += 1 }";
    let c = "let c = Counter.new(\"a\")";
    assert_eq!(
        eval(&[counter, new, c, "c.name = \"b\""]),
        ["type error: the field name of Counter does not change: declare it var name to make it change"]
    );
    assert_eq!(
        eval(&[counter, new, c, "c.count = \"b\""]),
        ["type error: the field count should be Int, not Str"]
    );
    assert_eq!(
        eval(&[counter, new, c, "c.new(\"b\")"]),
        ["type error: Counter.new is a static function: call it on the type, like Counter.new(...)"]
    );
    assert_eq!(
        eval(&[counter, bump, "Counter.bump()"]),
        ["type error: Counter.bump is a method: call it on a Counter, like x.bump()"]
    );
    assert_eq!(
        eval(&[counter, "Counter.make()"]),
        ["type error: Counter has no static function make: fn Counter.make(...) defines one"]
    );
    assert_eq!(
        eval(&[counter, new, "Counter.new(1)"]),
        ["type error: argument 1 of Counter.new should be Str, not Int"]
    );
    assert_eq!(
        eval(&[counter, new, "let f = Counter"]),
        ["type error: Counter is a type: call Counter.new(...), or make one with Counter { ... }"]
    );
    assert_eq!(
        eval(&[counter, "Counter(\"a\")"]),
        [
            "type error: Counter(...) calls Counter.new, which is not defined: fn Counter.new(...) defines it, or make one with Counter { ... }"
        ]
    );
    assert_eq!(
        eval(&[counter, new, "Counter(1)"]),
        ["type error: argument 1 of Counter.new should be Str, not Int"]
    );
    // A static function is for a type that exists.
    assert_eq!(
        one("fn Nope.make() -> Int { 1 }"),
        "type error: unknown type Nope (the types: Nil, Bool, Int, U8, U16, U32, U64, S8, S16, S32, Float, Char, Str, Bytes, U8x16, Mask16, Range, List<T>, Secret<T>, Option<T>, Result<T, E>, (T, U), fn(T) -> U, and records and enums)"
    );
    // A static function does not hide a built-in method of its name.
    assert_eq!(
        eval(&["fn List<T>.len() -> Int { 0 }", "[1, 2].len()"]),
        ["2 : Int"]
    );
    // A case named like a type is another thing.
    assert_eq!(
        eval(&[
            "record Empty { x: Int }",
            "enum E { Empty, Full }",
            "fn E.d(self) -> Int { 1 }",
            "E.Empty.d()"
        ]),
        ["1 : Int"]
    );
    // A type that becomes a class, or loses a var, takes its users along.
    assert_eq!(
        eval(&[
            "record P { x: Int }",
            "let p = P { x: 1 }",
            "class P { var x: Int }"
        ]),
        ["type error: P would change, but p uses it: redefine it too, in the same input"]
    );
    assert_eq!(
        eval(&[
            "class C { var n: Int }",
            "fn C.up(self) { self.n += 1 }",
            "class C { n: Int }"
        ]),
        ["type error: C would change, but C.up uses it: redefine it too, in the same input"]
    );
    assert_eq!(
        one("record Point { x: Int, var y: Int }"),
        "syntax error: a record's fields do not change: make Point a class to give it var fields"
    );
    assert_eq!(
        one("fn Point.norm(x: Int, self) -> Int { x }"),
        "syntax error: self is a method's first parameter: fn Point.norm(self) -> Int"
    );
}

#[test]
fn traits_in_commands() {
    assert_eq!(
        eval(&[SHOW, ":show Show"]),
        [
            "trait Show {",
            "  fn show(self) -> Str",
            "  fn loud(self) -> Str { self.show() + \"!\" }",
            "}"
        ]
    );
    let defs = eval(&[SHOW, ":defs"]);
    for line in [
        "Point.loud : fn(Point) -> Str",
        "List.show : fn<T: Show>(List<T>) -> Str",
        "trait Show",
        "impl Show for List<T>",
    ] {
        assert!(defs.iter().any(|l| l == line), "{line:?} not in {defs:?}");
    }
    assert_eq!(
        eval(&[SHOW, ":show Point.loud"]),
        ["fn loud(self) -> Str { self.show() + \"!\" }"]
    );
}

#[test]
fn static_functions() {
    // On records and built-in types too.
    assert_eq!(
        eval(&[
            "record Point { x: Int, y: Int }",
            "fn Point.origin() -> Point { Point { x: 0, y: 0 } }",
            "Point.origin()"
        ]),
        ["Point { x: 0, y: 0 } : Point"]
    );
    assert_eq!(
        eval(&["fn List<T>.of(x: T) -> List<T> { [x, x] }", "List.of(\"a\")"]),
        ["[\"a\", \"a\"] : List<Str>"]
    );
    // A variable named like a type is a value, not the type.
    assert_eq!(
        eval(&[
            "record Point { x: Int, y: Int }",
            "fn Point.origin() -> Point { Point { x: 0, y: 0 } }",
            "fn Point.sum(self) -> Int { self.x + self.y }",
            "let Point = 3",
        ]),
        ["Point : Int"]
    );
}

#[test]
fn is_asks_whether_a_value_fits() {
    let red = "enum Color { Red, Blue(Int), Rgb { r: Int } }";
    for (code, want) in [
        (
            "fn f(c: Color) -> Bool { c is .Red | .Blue(1) }",
            "f : fn(Color) -> Bool",
        ),
        ("fn f(c: Color) { if c is .Red { print(1) } }", "f : fn(Color)"),
        (
            "fn f(c: Color) { if c is Color.Rgb { print(1) } }",
            "type error: ",
        ),
        (
            "fn f(c: Color) -> Bool { c is .Blue(n) }",
            "syntax error: is only asks whether a value fits, so it cannot name n: write _ for a part that can be anything, == to compare with a value, or let pattern = value as the condition to use the parts",
        ),
        (
            "fn f(a: Int, b: Int) -> Bool { a is b }",
            "syntax error: is only asks whether a value fits, so it cannot name b",
        ),
        (
            "fn f(c: Color) -> Bool { c is _ }",
            "type error: this pattern fits every Color, so this is always true: leave it out",
        ),
        (
            "fn f(c: Bool) -> Bool { c is true | false }",
            "type error: this pattern fits every Bool, so this is always true",
        ),
        ("fn f(c: Int) -> Bool { c is .Red }", "type error: "),
        (
            "fn f(c: Int) -> Bool { 1 < c is 2 }",
            "syntax error: comparisons do not chain: use && between them",
        ),
        (
            "fn f(c: Int) -> Bool { c is 2 is true }",
            "syntax error: comparisons do not chain: use && between them",
        ),
        (
            "fn f(c: Int) -> Bool { c is 2 == true }",
            "syntax error: comparisons do not chain: use && between them",
        ),
        (
            "fn f(c: Color) -> Bool { !c is .Red }",
            "syntax error: ! comes before is here: write !(x is .Red), or (!x) is 1",
        ),
        (
            "fn f(n: Int) -> Bool { !n is 1 }",
            "syntax error: ! comes before is here: write !(x is .Red), or (!x) is 1",
        ),
        (
            "fn f(n: Int) -> Bool { !n & 1 is 0 && (!n) is 1 }",
            "f : fn(Int) -> Bool",
        ),
        ("fn f(c: Color) -> Bool { !(c is .Red) }", "f : fn(Color) -> Bool"),
        (
            "record P { x: Int }; fn f(p: P) { if p is P { x: 1 } { print(1) } }",
            "syntax error: { starts the block here: put the test in parentheses, like (x is P { ... })",
        ),
        (
            "fn f(c: Color) { if c is .Rgb { .. } { print(1) } }",
            "syntax error: { starts the block here: put the test in parentheses, like (x is .Rgb { ... })",
        ),
        (
            "fn f(c: Color) { if c is .Rgb { r: 1 } { print(1) } }",
            "syntax error: { starts the block here: put the test in parentheses, like (x is .Rgb { ... })",
        ),
        (
            "fn f(c: Color) { if (c is .Rgb { r: 1 }) { print(1) } }",
            "f : fn(Color)",
        ),
        (
            "fn f(c: Color) -> Bool { c is }",
            "syntax error: expected a pattern",
        ),
    ] {
        let results = eval(&[red, code]);
        let got = results.last().expect("a result");
        assert!(got.starts_with(want), "{code}: {got}");
    }
    // It leaves a variable's resource there, and one that was moved is gone.
    for (code, want) in [
        (
            "fn f(own a: Option<File>) -> Bool { let there = a is Some(_); drop(a); there }",
            "f : fn(Option<File>) -> Bool",
        ),
        (
            "fn f(own a: Option<File>) -> Bool { drop(a); a is Some(_) }",
            "type error: a was moved on line 1, so it cannot be used after that",
        ),
    ] {
        let results = eval(&["resource File { name: Str }", code]);
        assert_eq!(results.last().expect("a result"), want, "{code}");
    }
}

#[test]
fn if_let_and_let_else_try_a_pattern() {
    for (code, want) in [
        (
            "fn f(x: Option<Int>) -> Int { if let Some(n) = x { n } else { 0 } }",
            "f : fn(Option<Int>) -> Int",
        ),
        (
            "fn f(x: Option<Int>) { if let Some(n) = x { print(n) } }",
            "f : fn(Option<Int>)",
        ),
        (
            "fn f(x: Option<Int>) -> Int { let Some(n) = x else { return 0 }; n }",
            "f : fn(Option<Int>) -> Int",
        ),
        (
            "fn f(x: Option<Int>) -> Int { let Some(n) = x else { todo() }; n }",
            "f : fn(Option<Int>) -> Int",
        ),
        (
            "fn f(x: Option<Int>) -> Int { let Some(n) = x else { while true { print(1) } }; n }",
            "f : fn(Option<Int>) -> Int",
        ),
        (
            "fn f(x: Option<Int>) -> Int { let Some(n) = x\nelse { return 0 }\nn }",
            "f : fn(Option<Int>) -> Int",
        ),
        (
            "fn f(x: Option<Int>) -> Int { if let Some(n) = x { n } else { \"none\" } }",
            "type error: the branches of this if give different types, Int and Str: end both with the same type",
        ),
        (
            "fn f(x: Option<Int>) { if let Some(n) = x { n } }",
            "type error: the Int this gives is not used: use it, or drop it on purpose with let _ = ...",
        ),
        (
            "fn f(x: Option<Int>) -> Int { if let y = x { 1 } else { 0 } }",
            "type error: this pattern fits every Option<Int>, so there is no else to go to: use a plain let",
        ),
        (
            "fn f(x: Option<Int>) -> Int { let y = x else { return 0 }; 1 }",
            "type error: this pattern fits every Option<Int>, so there is no else to go to: use a plain let",
        ),
        (
            "fn f(x: (Int, Int)) -> Int { let (a, b) = x else { return 0 }; a + b }",
            "type error: this pattern fits every (Int, Int), so there is no else to go to: use a plain let",
        ),
        (
            "fn f(x: Option<Int>) -> Int { let Some(n) = x else { print(1) }; n }",
            "type error: the else of this let goes on, with no value for its names: end it with return, break or continue",
        ),
        (
            "fn f(x: Option<Int>) -> Int { let Some(n) = x else { return n }; n }",
            "type error: n is not defined",
        ),
        (
            "fn f(x: Option<Int>) -> Int { let Some(n) = x; n }",
            "syntax error: let and for take a tuple or a record apart into names and _, like (a, _) or Point { x, y }: match on it to look at its parts",
        ),
        (
            "let Some(n) = Some(1) else { print(1) }",
            "syntax error: let ... else goes in a function or a loop, which its else leaves: at the top level, match on the value",
        ),
        (
            "fn f(x: Option<Int>) -> Int { var Some(n) = x else { return 0 }; n }",
            "syntax error: var takes nothing apart: let (a, b) = ... or let Point { x, y } = ..., then var c = a",
        ),
    ] {
        assert_eq!(eval(&[code]), [want], "{code}");
    }
    // A resource it names is the block's, and what its else moves is not
    // moved after it.
    for (code, want) in [
        (
            "fn f(own a: File, x: Option<Int>) -> Str { let Some(_) = x else { end(a); return \"\" }; a.name }",
            "f : fn(File, Option<Int>) -> Str",
        ),
        (
            "fn f(own a: Option<File>) -> Str { let Some(f) = a else { return \"\" }; end(f); f.name }",
            "type error: f was moved on line 1, so it cannot be used after that",
        ),
    ] {
        let lines = ["resource File { name: Str }", "fn end(own f: File) {}", code];
        assert_eq!(eval(&lines), [want], "{code}");
    }
}

#[test]
fn an_arm_takes_several_patterns() {
    let shape = "enum Shape { Dot, Circle(Int), Square(Int), Named(Str) }";
    let run = |code: &str| {
        eval(&[
            shape,
            &format!("fn f(s: Shape) -> Int {{ match s {{ {code} }} }}"),
        ])
    };
    let f = "f : fn(Shape) -> Int";
    assert_eq!(run(".Dot | .Named(_) => 0, .Circle(n) | .Square(n) => n"), [f]);
    // Every case still has to be there.
    assert_eq!(
        run(".Dot | .Circle(_) => 0, .Named(_) => 1"),
        ["type error: this match does not cover .Square(_): add an arm for it"]
    );
    assert_eq!(
        run(".Dot | .Named(_) | .Circle(1 | 2) | .Square(_) => 0"),
        ["type error: this match does not cover .Circle(_): add an arm for it"]
    );
    // Each names the same things.
    let some = |name: &str| {
        format!(
            "type error: only some of the patterns between | name {name}: name it in each, or write _ for it"
        )
    };
    assert_eq!(
        run(".Dot | .Circle(n) | .Square(n) => n, .Named(_) => 0"),
        [some("n")]
    );
    assert_eq!(
        run(".Circle(n) | .Square(m) => n, .Dot | .Named(_) => 0"),
        [some("n")]
    );
    assert_eq!(
        run(".Circle(n) | .Square(n) | .Named(n) => 1, .Dot => 0"),
        [
            "type error: n is a different type in the patterns between |, Int and Str: use another name in an arm of its own"
        ]
    );
    assert_eq!(
        run(".Circle(n) | .Square(n) => 1, .Dot | .Named(_) => 0"),
        ["type error: n is never used: use it, delete it, or name it _n"]
    );
    assert_eq!(
        eval(&["match (1, 2) { (x, 1 | x) => x, _ => 0 }"]),
        ["type error: x is already defined on line 1: pick another name for this one"]
    );
    // Tuples and Bools are covered part by part.
    let both = |code: &str| {
        eval(&[&format!(
            "fn g(a: Bool, b: Option<Bool>) -> Int {{ match (a, b) {{ {code} }} }}"
        )])
    };
    assert_eq!(
        both("(true, _) | (false, None) => 1, (_, Some(true | false)) => 2"),
        ["g : fn(Bool, Option<Bool>) -> Int"]
    );
    assert_eq!(
        both("(true, _) | (_, Some(true)) => 1, (_, None) => 2"),
        ["type error: this match does not cover (false, Some(false)): add an arm for it"]
    );
    // It can always fit, but let and for take one pattern.
    assert_eq!(
        eval(&["while let true | false = true { }"]),
        [
            "type error: this pattern fits every Bool, so the while let would never end: use while true, with a let in it"
        ]
    );
    let taken = eval(&["let (a, 1 | _) = (1, 2)"]);
    assert!(
        taken[0].starts_with("syntax error: let and for take a tuple or a record apart"),
        "{taken:?}"
    );
}

#[test]
fn a_character_literal_is_a_byte_where_one_is_wanted() {
    assert_eq!(eval(&["let b = u8(120)", "b == 'x'"]), ["true : Bool"]);
    assert_eq!(
        eval(&[
            "fn f(b: U8) -> Int { match b { 'x' | '\\n' => 1, _ => 2 } }",
            "f('\\n')"
        ]),
        ["1 : Int"]
    );
    assert_eq!(eval(&["'x'"]), ["'x' : Char"]);
    // Only one that is one byte, and only a literal.
    let long = "type error: 'é' is more than one byte, so it is not a U8: only an ASCII character can be one";
    assert_eq!(eval(&["u8(1) == 'é'"]), [long]);
    assert_eq!(eval(&["match u8(1) { 'é' => 1, _ => 2 }"]), [long]);
    assert_eq!(eval(&["let b: U8 = 'é'"]), [long]);
    assert_eq!(
        eval(&["fn f(c: Char, b: U8) -> Bool { c == b }"]),
        ["type error: cannot use == on Char and U8"]
    );
    assert_eq!(
        eval(&["let n: Int = 'x'"]),
        ["type error: n should be Int, not Char"]
    );
    assert_eq!(eval(&["'x' + 1"]), ["type error: cannot use + on Char and Int"]);
    assert_eq!(
        eval(&["1 << 'x'"]),
        ["type error: << shifts by an integer, not a Char"]
    );
    // Where nothing says, it is a Char, in errors too.
    assert_eq!(
        eval(&["'x'()"]),
        ["type error: this function is a Char, not a function"]
    );
    assert_eq!(eval(&["'x'[0]"]), ["type error: cannot index a Char"]);
}

#[test]
fn an_arm_has_ranges() {
    let run = |ty: &str, code: &str| eval(&[&format!("fn f(n: {ty}) -> Int {{ match n {{ {code} }} }}")]);
    // Every number has to be there: an arm that is missing says which.
    assert_eq!(run("U8", "0..=127 => 0, 128.. => 1"), ["f : fn(U8) -> Int"]);
    assert_eq!(
        run("U8", "0..100 => 0, 120..=255 => 1"),
        ["type error: this match does not cover 100..=119: add an arm for it"]
    );
    assert_eq!(
        run("Int", "..10 => 0, 11.. => 1"),
        ["type error: this match does not cover 10: add an arm for it"]
    );
    assert_eq!(
        run("Int", "0..10 => 0, 10 => 1"),
        ["type error: this match does not cover every Int: add an arm _ => ..."]
    );
    // A .. that misses one number before the next arm.
    let gap = "type error: 0..9 leaves out 9, and no arm has it, though one starts at 10: write 0..=9, or give 9 an arm";
    assert_eq!(run("Int", "0..9 => 0, 10..=20 => 1, _ => 2"), [gap]);
    assert_eq!(run("Int", "0..9 | 10 => 0, _ => 2"), [gap]);
    assert_eq!(
        eval(&["match (1, Some(5)) { (_, Some(0..9)) => 1, (2, Some(10..)) => 2, _ => 3 }"]),
        [gap]
    );
    for fine in [
        "0..9 => 0, m if m == 9 => 1, 10..=20 => 3, _ => 2",
        "0..9 => 0, 9..=20 => 1, _ => 2",
        "0..9 => 0, 10..=20 => 1, 9 => 3, _ => 2",
        "0..9 => 0, 11..=20 => 1, _ => 2",
        "0..9 => 0, _ => 2",
    ] {
        assert_eq!(run("Int", fine), ["f : fn(Int) -> Int"], "{fine}");
    }
    assert_eq!(
        run("Int", "0..9 => 0, 10..=20 => 1, 40.. if true => 2, _ => 3"),
        [gap]
    );
    // Ranges for different values are not next to each other.
    let pair = |code: &str| {
        eval(&[&format!(
            "fn f(p: (Int, Option<Bool>)) -> Int {{ match p {{ {code}, _ => 0 }} }}"
        )])
    };
    assert_eq!(
        pair("(0..9, Some(true)) => 1, (10..20, Some(false) | None) => 2"),
        ["f : fn((Int, Option<Bool>)) -> Int"]
    );
    assert_eq!(pair("(0..9, Some(true)) => 1, (10..20, Some(_)) => 2"), [gap]);
    // A type that is not known yet can turn out to be a U64.
    assert_eq!(
        eval(&["let f = fn(n) { match n { ..0 => 1, 0..=9223372036854775807 => 2 } }"]),
        ["type error: this match does not cover every Int: add an arm _ => ..."]
    );
    assert_eq!(
        eval(&["{ let f = fn(n) { match n { ..0 => 1, 0.. => 2 } }; f(u64(0xffff_ffff_ffff_ffff)) }"]),
        ["2 : Int"]
    );
    // The numbers are of the type matched.
    assert!(run("U8", "0..=300 => 0, _ => 1")[0].starts_with("type error: 300 does not fit in a U8"));
    assert_eq!(
        run("Char", "1..=3 => 0, _ => 1"),
        ["type error: the pattern 1 is an Int, but this matches a Char"]
    );
    assert_eq!(
        run("U8", "'a'..='é' => 0, _ => 1"),
        ["type error: 'é' is more than one byte, so it is not a U8: only an ASCII character can be one"]
    );
    for (pattern, error) in [
        (
            "'0'..'9'",
            "'0'..'9' leaves out its last character: write '0'..='9' (characters take only ..=)",
        ),
        ("5..5", "nothing is in 5..5: a range goes from low to high"),
        (
            "'z'..='a'",
            "nothing is in 'z'..='a': a range goes from low to high",
        ),
        (
            "0..='9'",
            "a range is between two numbers, or between two characters",
        ),
        ("1..=", "expected the end of the range, after ..="),
        ("..", "expected where the range starts or ends"),
    ] {
        let found = run("Int", &format!("{pattern} => 0, _ => 1"));
        assert!(found[0].contains(error), "{pattern}: {found:?}");
    }
}

#[test]
fn an_arm_has_a_guard() {
    let run = |code: &str| eval(&[&format!("fn f(o: Option<Int>) -> Int {{ match o {{ {code} }} }}")]);
    assert_eq!(
        run("Some(n) if n > 3 => n, Some(_) | None => 0"),
        ["f : fn(Option<Int>) -> Int"]
    );
    // It may be false, so its arm covers nothing for sure.
    assert_eq!(
        run("Some(n) if n > 3 => n, None => 0"),
        ["type error: this match does not cover Some(_): add an arm for it"]
    );
    assert_eq!(
        run("Some(n) if n => n, _ => 0"),
        ["type error: the condition of this arm should be Bool, not Int"]
    );
    // It only looks at what the pattern names; what it moves of the rest is
    // gone for the arms after it.
    let eat = "fn eat(own f: File) -> Bool { f.name == \"\" }";
    let moved = eval(&[
        FILE,
        eat,
        "fn f(own a: File) -> Int { match a { b if eat(b) => 1, _ => 2 } }",
    ]);
    assert!(moved[0].starts_with("type error: b "), "{moved:?}");
    assert_eq!(
        eval(&[
            FILE,
            eat,
            "fn f(n: Int, own a: File) -> Bool { match n { 1 if eat(a) => true, _ => eat(a) } }"
        ]),
        ["type error: a was moved on line 1, so it cannot be used after that"]
    );
    assert_eq!(
        eval(&[
            FILE,
            eat,
            "fn f(n: Int, own a: File) -> Bool { match n { 1 if n > 2 => eat(a), _ => eat(a) } }"
        ]),
        ["f : fn(Int, File) -> Bool"]
    );
}

#[test]
fn what_never_ends_does_not_undo_a_move() {
    for (code, want) in [
        (
            "fn f(own r: R, b: Bool) -> Str { eat(r); let _ = b && while true { return \"\" }; r.n }",
            "type error: r was moved on line 1, so it cannot be used after that",
        ),
        (
            "fn f(own r: R) -> Str { eat(r); let g = fn() { while true { print(1) } }; g(); r.n }",
            "type error: r was moved on line 1, so it cannot be used after that",
        ),
        (
            "fn f(own r: R) -> Str { eat(r); fn g() { while true { print(1) } }; g(); r.n }",
            "type error: r was moved on line 1, so it cannot be used after that",
        ),
        // What the right moves as it leaves is not moved after it.
        (
            "fn f(own r: R, b: Bool) -> Str { let _ = b && { eat(r); return \"\" }; r.n }",
            "f : fn(R, Bool) -> Str",
        ),
    ] {
        let lines = ["resource R { n: Str }", "fn eat(own r: R) {}", code];
        assert_eq!(eval(&lines), [want], "{code}");
    }
}

#[test]
fn contracts_say_what_is_true_of_a_call() {
    let half = "fn half(n: Int) -> Int\n    requires n % 2 == 0 // even\n    ensures result * 2 == n\n{\n    n / 2\n}";
    assert_eq!(
        eval(&[half, "half(3)"]),
        ["error: half requires n % 2 == 0, but n is 3 (in half line 2)"]
    );
    let class = "class A { var n: Int, var xs: List<Int> }";
    let changes =
        "fn A.bump(self) -> Int { self.n += 1; self.n }; fn noisy(n: Int) -> Bool { print(n); true }";
    let cases = [
        (
            "fn f(n: Int) requires n {}",
            "type error: a contract's condition should be Bool, not Int",
        ),
        // Only an ensures has the result and old values.
        (
            "fn f(n: Int) -> Int requires result > 0 { n }",
            "type error: result is not defined",
        ),
        (
            "fn f(n: Int) requires old(n) > 0 {}",
            "type error: no function named old",
        ),
        (
            "fn f(result: Int) ensures result == nil {}",
            "syntax error: in an ensures, result is what the function gives: pick another name for the parameter",
        ),
        // Its own code's names are not its contract's.
        (
            "fn f() -> Int ensures m == 1 { let m = 1; m }",
            "type error: m is not defined",
        ),
        (
            "fn f(a: A) ensures old(a).n == a.n {}",
            "type error: old(a) would be the same A as at the end, with its changes: take the old value of what matters in it, like old(x.count)",
        ),
        (
            "fn f(a: A) ensures old([(1, a)]).len() == a.n {}",
            "type error: old([(1, a)]) would be the same A as at the end, with its changes: take the old value of what matters in it, like old(x.count)",
        ),
        ("fn f(a: A) ensures old(a.xs) == a.xs { a.n = 1 }", ""),
        (
            "fn f(n: Option<Int>, a: Option<A>) ensures old((n, a)).0 == n {}",
            "type error: old((n, a)) would be the same A as at the end, with its changes: take the old value of what matters in it, like old(x.count)",
        ),
        // A condition only looks.
        (
            "fn f(n: Option<Int>) -> Option<Int> requires n? > 0 { n }",
            "type error: a contract only looks at values: it cannot leave the function with ?",
        ),
        (
            "fn f(n: Int) requires { if n == 1 { return }; true } { print(n) }",
            "type error: a contract only looks at values: it cannot return",
        ),
        (
            "fn f(n: Int) ensures { await yield_now(); true } { print(n) }",
            "type error: a contract only looks at values: it cannot wait",
        ),
        (
            "fn f(n: Int) requires n > 0 && noisy(n) { print(n) }",
            "type error: a contract only looks at values, but that of f calls noisy, which prints",
        ),
        (
            "fn A.f(self) ensures self.bump() > 0 { print(1) }",
            "type error: a contract only looks at values, but that of A.f calls A.bump, which changes self",
        ),
        (
            "fn f(a: A) ensures old(a.bump()) > 0 { print(1) }",
            "type error: a contract only looks at values, but old(a.bump()) calls A.bump, which changes self",
        ),
        (
            "trait T { fn t(self) -> Int }; impl T for A { fn t(self) -> Int ensures self.bump() == result { 1 } }",
            "type error: a contract only looks at values, but that of A.t calls A.bump, which changes self",
        ),
        (
            "fn f(n: Int) { fn g(m: Int) requires noisy(m + n) { print(m) }; g(1) }",
            "type error: a contract only looks at values, but that of g calls noisy, which prints",
        ),
        // Nothing says that a function it is given only looks.
        (
            "fn f(n: Int, ok: fn(Int) -> Bool) requires ok(n) { print(n) }",
            "type error: ok can suspend if this function is passed one that does, so its call needs `await` before it, unless its parameter's type is sync fn(...)",
        ),
        (
            "fn f(n: Int, ok: sync fn(Int) -> Bool) requires ok(n) { print(n) }",
            "type error: a contract only looks at values, but that of f calls ok, which could do anything",
        ),
        // What it makes itself can change.
        (
            "fn f(xs: List<Int>) ensures { var ys = list(xs); ys.push(1); ys.len() > 0 } { print(xs) }",
            "",
        ),
        (
            "fn f(n: Int) -> Option<Int> ensures Ok(m) => m > n { Some(n) }",
            "type error: Ok is a case of Result<_, _>, but this matches a Option<Int>",
        ),
        (
            "fn f(n: Int) -> Option<Int> ensures Some(m) => m { Some(n) }",
            "type error: a contract's condition should be Bool, not Int",
        ),
        (
            "fn f(n: Option<Int>) requires Some(m) => m > 0 { print(n) }",
            "syntax error: a pattern before => is for what the function gives, as in ensures Some(x) => x > 0",
        ),
        // What an Iter's function gives comes after it returns.
        (
            "fn f(n: Int) -> Iter<Int> ensures n > 0 { yield n }",
            "type error: f cannot have ensures: it makes an Iter, whose items come after it returns",
        ),
        ("fn f(n: Int) -> Iter<Int> requires n > 0 { yield n }", ""),
        // The rest of the function's rules hold in the code between them.
        (
            "fn f(xs: List<Int>) -> List<Int> ensures result.len() > 0 { xs }",
            "",
        ),
        (
            "fn f(own xs: List<Int>) -> List<Int> ensures xs.len() > 0 { xs }",
            "",
        ),
        // old(...) knows no name of the condition's own.
        (
            "fn f(x: Int, own xs: List<Int>) -> List<Int> ensures result.iter().all(fn(x) { old(x) > 0 }) { [x] }",
            "syntax error: old(...) is what something was when the function was called, so it cannot use x, which the condition names",
        ),
        (
            "fn f(n: Int) -> Option<Int> ensures Some(m) => old(\"{m}\") == \"1\" { Some(n) }",
            "syntax error: old(...) is what something was when the function was called, so it cannot use m, which the condition names",
        ),
        (
            "fn f(n: Option<Int>) -> Bool ensures match n { Some(m) => old(m) > 0, None => true } { true }",
            "syntax error: old(...) is what something was when the function was called, so it cannot use m, which the condition names",
        ),
        (
            "fn f(n: Int) -> Int ensures old(result) > 0 { n }",
            "syntax error: old(...) is what something was when the function was called, so it cannot use result, which the condition names",
        ),
        (
            "fn f(xs: List<Int>) -> Bool ensures xs.iter().all(fn(x) { x > 0 }) || old(xs.iter().any(fn(x) { x < 0 })) { true }",
            "",
        ),
        // A way out before the last line counts too.
        (
            "fn keep(own xs: List<Int>) -> Int { xs.len() }; fn f(own xs: List<Int>, quick: Bool) -> Int ensures xs.len() > 0 { if quick { return keep(xs) }; 1 }",
            "type error: xs was moved on line 1, so it cannot be used after that: to keep using it, move a copy there: list(xs)",
        ),
        (
            "fn keep(own xs: List<Int>) -> Result<Int, Str> { Ok(xs.len()) }; fn f(own xs: List<Int>, quick: Bool) -> Result<Int, Str> ensures xs.len() > 0 { if quick { return Ok(keep(xs)? + 1) }; Ok(1) }",
            "type error: xs was moved on line 1, so it cannot be used after that: to keep using it, move a copy there: list(xs)",
        ),
        (
            "fn keep(own xs: List<Int>) -> Int { xs.len() }; fn f(own xs: List<Int>, own ys: List<Int>, quick: Bool) -> Int ensures ys.len() >= 0 { if quick { return keep(xs) }; keep(xs) }",
            "",
        ),
        (
            "fn f(n: Int) -> Int ensures n > 0 { \"a\" }",
            "type error: f should return Int, but its last line is Str",
        ),
        // Whose calls no one can check.
        (
            "let f = fn(n: Int) requires n > 0 { print(n) }",
            "syntax error: only a function with a name has requires and ensures",
        ),
        (
            "trait T { fn t(self) requires true }",
            "syntax error: T.t is a trait's method, and what calls one may not know whose it is, so it cannot have requires: check inside it, and give an Err or a None",
        ),
        (
            "trait T { fn t(self) -> Int ensures result > 0 }",
            "syntax error: T.t has no code here, so it has nothing to ensure: put ensures on the methods of its impls",
        ),
        (
            "resource R { n: Int }; fn R.drop(self) requires self.n > 0 { print(1) }",
            "type error: R.drop runs by itself, so it cannot have requires: no call is wrong",
        ),
    ];
    for (code, want) in cases {
        let got = eval(&[class, changes, code]);
        match want {
            "" => assert!(!got.iter().any(|line| line.contains("error")), "{code}: {got:?}"),
            want => assert_eq!(got, [want], "{code}"),
        }
    }
    // What a function calls can change after it, and then it is as it was.
    let small = "fn small(n: Int) -> Bool { n < 9 }";
    let pick = "fn pick(n: Int) -> Int requires small(n) { n }";
    let noisy = "fn small(n: Int) -> Bool { print(n); n < 9 }";
    assert_eq!(
        eval(&[small, pick, noisy]),
        ["type error: a contract only looks at values, but that of pick calls small, which prints"]
    );
    assert_eq!(eval(&[small, pick, noisy, "pick(2)"]), ["2 : Int"]);
}

#[test]
fn types_say_what_is_true_of_their_values() {
    let port = "type Port = U16 where self != 0";
    let cases = [
        (
            "let p: Port = 0",
            "type error: 0 is not a value of Port: Port needs self != 0",
        ),
        (
            "let x: U16 = 5; let p: Port = x",
            "type error: p should be Port, not U16",
        ),
        (
            "fn f(p: Port) -> Port { p + 1 }; print(f(3))",
            "type error: f should return Port, but its last line is U16",
        ),
        (
            "let p: Port = 70000",
            "type error: 70000 does not fit in a U16 (0 to 65535)",
        ),
        ("let p: Port = \"a\"", "type error: p should be Port, not Str"),
        (
            "type Finite = Float where self - self == 0.0; let _: Finite = 1.5; let _: List<Finite> = [-2.0]",
            "",
        ),
        (
            "type Half = Float where self * 2.0 == 1.0 && self + 1.0 == 1.5 && self / 0.5 == 1.0; let _: Half = 0.5; let _: Half = 0.25",
            "type error: 0.25 is not a value of Half: Half needs self * 2.0 == 1.0 && self + 1.0 == 1.5 && self / 0.5 == 1.0",
        ),
        ("let p = Port(0)", ""),
        (
            "fn Port.new(x: U16) -> Int { 1 }",
            "type error: Port.new comes with the type Port, whose where it checks: pick another name",
        ),
        (
            "let p: List<Port> = [1, 0]",
            "type error: 0 is not a value of Port: Port needs self != 0",
        ),
        (
            "fn f(xs: List<U16>) -> Int { xs.len() }; let p: List<Port> = [1]; print(f(p))",
            "type error: argument 1 of f should be List<U16>, not List<Port>",
        ),
        (
            "type L = List<Int> where self.len() > 0",
            "type error: a type with a where is made of numbers, Chars or Strs, not List<Int>: a record can have a where too",
        ),
        (
            "type L = Int where self",
            "type error: a contract's condition should be Bool, not Int",
        ),
        (
            "type L = Int; 1",
            "syntax error: expected where, and what is true of every L, like where self != 0, found ;",
        ),
        (
            "type l = Int where self > 0",
            "syntax error: type names start with a capital letter: l does not",
        ),
        (
            "fn ok(n: Int) -> Bool { n > 0 }; type L = Int where ok(self); let l: L = 5",
            "type error: whether 5 is a value of L is known only when the program runs: write L(5), which fails if it is not",
        ),
        (
            "fn ok(n: Int) -> Bool { print(n);  n > 0 }; type L = Int where ok(self)",
            "type error: a contract only looks at values, but that of L calls ok, which prints",
        ),
        ("record S { a: Int } where b > 0", "type error: b is not defined"),
        (
            "record S { a: Int } where a",
            "type error: a contract's condition should be Bool, not Int",
        ),
        (
            "record S le { a: U8 at 0 } where a > 0",
            "syntax error: a record with a byte layout takes no where: check what S.decode gives",
        ),
        (
            "class C { var n: Int, invariant n > 0, var m: Int }",
            "syntax error: an invariant goes after all the fields of C",
        ),
        (
            "class C { var n: Int, invariant n > 0 }; fn C.items(self) -> Iter<Int> { self.n = 0;  yield 1 }",
            "type error: C.items makes an Iter, so it returns before its changes, and the invariant could not be checked after them: change the object in a method that gives a list",
        ),
        (
            "class C { var n: Int, invariant n > 0 }; fn C.items(self) -> Stream<Int, Str> { self.n = 0;  yield 1 }",
            "type error: C.items writes a Stream, so it returns before its changes, and the invariant could not be checked after them: change the object in a method that gives a list",
        ),
        (
            "type Digit = Char where self is '0'..='9' | '_'; let _ = ['1' == Digit('1')]; let _d: Digit = 'a'",
            "type error: 'a' is not a value of Digit: Digit needs self is '0'..='9' | '_'",
        ),
        (
            "class C { var n: Int, invariant self.bump() > 0 }; fn C.bump(self) -> Int { self.n += 1;  self.n }",
            "type error: a contract only looks at values, but that of C calls C.bump, which changes self",
        ),
        (
            "type P = Int where self > 0 && self < 10; fn f(p: P) -> Str { match p { 1 => \"a\" } }",
            "type error: this match does not cover every P: add an arm _ => ...",
        ),
        (
            "let p = Port.from(1); match p { Some(0) => print(1), _ => print(2) }",
            "",
        ),
        (
            "print(Port)",
            "type error: Port is a type: make one with Port(x), or Port.from(x)",
        ),
        ("let p: Port = 3; print(p.x)", "type error: a U16 has no field x"),
        (
            "let p: Port = 3; print(p.foo())",
            "type error: Port has no method foo: fn Port.foo(self) defines one",
        ),
        ("let type = 3; print(type)", ""),
        (
            "enum E { A } where true",
            "syntax error: expected the end of the line or ;, found where",
        ),
        // A class's list in a field changes in its own methods only.
        (
            "class C { var xs: List<Int>, invariant xs.len() > 0 }; let c = C { xs: [1] }; c.xs.push(2)",
            "type error: C has an invariant, so only its own methods change what is in its xs: add one that does this",
        ),
        // Nor is a field changed in a way that nothing would check.
        (
            "class C { var n: Int, invariant n > 0 }; let c = C { n: 1 }; let _ = replace(c.n, -5)",
            "type error: C has an invariant, so only its own methods change its n like this: assign to it, or add a method that does this",
        ),
        (
            "class C { var n: Option<Int>, invariant n is Some(_) }; let c = C { n: Some(1) }; print(take(c.n))",
            "type error: C has an invariant, so only its own methods change its n like this: assign to it, or add a method that does this",
        ),
        (
            "class C { var n: Int, invariant n > 0 }; fn C.swap(self, n: Int) -> Int { replace(self.n, n) }",
            "",
        ),
        (
            "class C { var n: Int, invariant n > 0 }; fn C.later(self) -> fn() -> Nil { fn() { self.n = -5 } }",
            "type error: C has an invariant, which its methods check as they return, but the function in this one can run after that: change it in the method itself, in a for loop, say",
        ),
        (
            "class C { var xs: List<Int>, invariant xs.len() > 0 }; fn C.later(self) -> fn() -> Nil { fn() { self.xs.push(5) } }",
            "type error: C has an invariant, so only its own methods change what is in its xs: add one that does this",
        ),
        (
            "resource R { var n: Int, invariant n > 0 }; fn R.reset(own self) -> R { self.n = -5; self }",
            "type error: R has an invariant, which its methods check as they return, but this one takes its object for good: take self without own",
        ),
        // Nor can a rule be about what changes by itself.
        (
            "class Inner { var n: Int }; record Outer { inner: Inner } where inner.n > 0",
            "type error: Outer needs inner.n > 0 cannot be kept: inner holds an object (Inner) that can change with nothing to check this",
        ),
        (
            "class Inner { var n: Int }; class C { inners: Map<Str, Inner>, invariant self.count() > 0 }; fn C.count(self) -> Int { self.inners.len() }",
            "type error: C needs self.count() > 0 cannot be kept: inners holds an object (Inner) that can change with nothing to check this",
        ),
        (
            "class C { names: Map<Str, Int>, invariant self.count() > 0 }; fn C.count(self) -> Int { self.names.len() }",
            "",
        ),
        (
            "class Fixed { n: Int }; class C { fixed: Fixed, names: Map<Str, Int>, var n: Int, invariant n > fixed.n }",
            "",
        ),
        // What a call gives is looked at once.
        (
            "class C { var n: Int, invariant n > 0 }; fn make(own xs: List<Int>) -> C { C { n: xs.len() } }; fn f(own xs: List<Int>) { make(xs).n = 1 }",
            "",
        ),
        (
            "trait T { fn t(self) }; impl T for Port { fn t(self) { print(1) } }",
            "type error: Port has the traits that U16 has: write impl T for U16",
        ),
        ("var p: Port = 1; p += 1", "type error: p should be Port, not U16"),
    ];
    for (code, want) in cases {
        let got = eval(&[port, code]);
        match want {
            "" => {
                assert!(
                    !got.iter().any(|line| line.contains("type error")),
                    "{code}: {got:?}"
                )
            }
            want => assert_eq!(got, [want], "{code}"),
        }
    }
    // One that takes its object checks it too, as others can have it.
    let class = "class C { var n: Int, invariant n > 0 }";
    let reset = "fn C.reset(own self) -> C { self.n = -5; self }";
    assert_eq!(
        eval(&[class, reset, "C { n: 1 }.reset()"]),
        ["error: C needs n > 0, but n is -5 (in C.reset line 1)"]
    );
    // A match's names, a let's and a loop's are not the fields.
    let node = "record Node { id: Int, up: Option<Int> } where match up { Some(id) => id > 0, None => true }";
    assert_eq!(
        eval(&[node, "Node { id: 5, up: Some(-1) }"]),
        ["error: Node needs match up { Some(id) => id > 0, None => true }, but that is false"]
    );
    let line = "record Line { a: Int, b: Int } where { let (b, a) = (a, b); a > b }";
    assert_eq!(eval(&[line, "Line { a: 1, b: 2 }.b"]), ["2 : Int"]);
    let sums = "record Sums { a: Int, all: List<(Int, Int)> } where { var ok = true; for (a, b) in all { ok = ok && a > b }; ok }";
    assert_eq!(eval(&[sums, "Sums { a: 0, all: [(2, 1)] }.a"]), ["0 : Int"]);
    // Code and values of a type hold for its rules as they were.
    let below = "type Port = U16 where self < 80";
    for (first, user) in [(port, "let p: Port = 80"), (port, "fn p() -> Port { 80 }")] {
        assert_eq!(
            eval(&[first, user, below]),
            ["type error: Port would change, but p uses it: redefine it too, in the same input"]
        );
        assert_eq!(eval(&[first, user, first]), ["type Port"]);
    }
    let class = "class S { var n: Int }";
    let kept = "class S { var n: Int, invariant n > 0 }";
    let set = "fn S.set(self) { self.n = 0 }";
    assert_eq!(
        eval(&[class, set, kept]),
        ["type error: S would change, but S.set uses it: redefine it too, in the same input"]
    );
    assert_eq!(
        eval(&[class, set, &format!("{kept}; {set}; S {{ n: 1 }}.set()")]),
        [
            "class S",
            "S.set : fn(S)",
            "error: S needs n > 0, but n is 0 (in S.set line 1)"
        ]
    );
    // What a rule calls can change, but still only looks.
    let (ok, list) = ("fn ok(n: Int) -> Bool { n > 0 }", "type L = Int where ok(self)");
    assert_eq!(
        eval(&[ok, list, "fn ok(n: Int) -> Bool { print(n); n > 0 }"]),
        ["type error: a contract only looks at values, but that of L calls ok, which prints"]
    );
    assert_eq!(
        eval(&[ok, list, "fn ok(n: Int) -> Bool { n > 5 }; L(3)"]),
        ["ok : fn(Int) -> Bool", "error: L needs ok(self), but self is 3"]
    );
    assert_eq!(eval(&[port, "Port(80)"]), ["80 : Port"]);
    assert_eq!(eval(&[port, "Port.from(0)"]), ["None : Option<Port>"]);
    assert_eq!(eval(&[port, "[Port(80), 443]"]), ["[80, 443] : List<Port>"]);
}

#[test]
fn while_let_loops_while_the_pattern_fits() {
    let next = "fn next(n: Int) -> Option<Int> { if n < 3 { Some(n) } else { None } }";
    let run = |code: &str| eval(&[next, code]);
    assert_eq!(
        run("{ var n = 0; while let Some(x) = next(n) { n = x + 1 }; n }"),
        ["3 : Int"]
    );
    // A pattern that always fits would never end the loop.
    assert_eq!(
        run("while let x = next(0) { print(x) }"),
        [
            "type error: this pattern fits every Option<Int>, so the while let would never end: use while true, with a let in it"
        ]
    );
    assert_eq!(
        run("while let Ok(x) = next(0) { print(x) }"),
        ["type error: Ok is a case of Result<_, _>, but this matches a Option<Int>"]
    );
    // The body's names, value and moves follow the rules of any loop's.
    assert_eq!(
        run("while let Some(x) = next(3) { }"),
        ["type error: x is never used: use it, delete it, or name it _x"]
    );
    assert_eq!(
        run("while let Some(x) = next(3) { x }"),
        ["type error: the Int this gives is not used: use it, or drop it on purpose with let _ = ..."]
    );
    assert_eq!(
        run("{ while let Some(x) = next(3) { print(x) }; x }"),
        ["type error: x is not defined"]
    );
    assert_eq!(
        eval(&[
            FILE,
            "fn next(own f: File) -> Option<Int> { None }",
            "fn f() { let f = File { name: \"x\" }; while let Some(n) = next(f) { print(n) } }"
        ]),
        [
            "type error: f is moved inside a loop, so it would be moved again the next time round: assign it again in the loop, or move it after"
        ]
    );
    assert_eq!(
        eval(&[
            FILE,
            "fn next(own f: File) -> Option<Int> { None }",
            "fn f() { let f = File { name: \"x\" }; while let Some(_) = next(f) { return }; print(f.name) }"
        ]),
        ["type error: f was moved on line 1, so it cannot be used after that"]
    );
    // What it matches in a field is lent to the body.
    assert_eq!(
        eval(&[
            FILE,
            "resource Holder { var file: Option<File> }",
            "fn Holder.f(self) { while let Some(_) = self.file { self.file = None } }"
        ]),
        ["type error: self.file is lent to this while let, so it cannot be changed in it"]
    );
}

const FILE: &str = "resource File { name: Str }";
const CLOSE: &str = "fn File.drop(self) { print(\"closing {self.name}\") }";

/// Evaluate `inputs` after defining File and its drop method.
fn with_file(inputs: &[&str]) -> Vec<String> {
    let mut all = vec![FILE, CLOSE];
    all.extend(inputs);
    eval(&all)
}

#[test]
fn resources_drop_when_their_owner_is_done() {
    assert_eq!(one(FILE), "resource File");
    assert_eq!(eval(&[FILE, CLOSE]), ["File.drop : fn(File)"]);
    // The last defined first.
    assert_eq!(
        with_file(&["{ let a = File { name: \"a\" }; let b = File { name: \"b\" }; print(\"end\") }"]),
        ["end", "closing b", "closing a"]
    );
    // A value nothing keeps ends once it is shown, or once it is used.
    assert_eq!(
        with_file(&["File { name: \"t\" }"]),
        ["File { name: \"t\" } : File", "closing t"]
    );
    let make = "fn make(n: Str) -> File { File { name: n } }";
    assert_eq!(
        with_file(&[make, "make(\"m\").name"]),
        ["closing m", "\"m\" : Str"]
    );
    assert_eq!(
        with_file(&[make, "print(make(\"p\"))"]),
        ["File { name: \"p\" }", "closing p"]
    );
    assert_eq!(
        with_file(&[make, "\"{make(\"i\").name}!\""]),
        ["closing i", "\"i!\" : Str"]
    );
    // drop(x) ends it early; a variable assigned again drops the old one.
    assert_eq!(
        with_file(&["{ let f = File { name: \"x\" }; drop(f); print(\"after\") }"]),
        ["closing x", "after"]
    );
    assert_eq!(
        with_file(&["{ var f = File { name: \"1\" }; f = File { name: \"2\" }; print(\"mid\") }"]),
        ["closing 1", "mid", "closing 2"]
    );
    // A resource's own drop runs first, then its fields', the last first.
    assert_eq!(
        with_file(&[
            "resource Pair { a: File, var b: File }",
            "fn Pair.drop(self) { print(\"pair\") }",
            "{ let p = Pair { a: File { name: \"a\" }, b: File { name: \"b\" } }; p.b = File { name: \"c\" }; 1 }"
        ]),
        ["closing b", "pair", "closing c", "closing a", "1 : Int"]
    );
    // Enums carry them, and return early drops what the function owns.
    assert_eq!(
        with_file(&["{ let o = Some(File { name: \"o\" }); match o { Some(_) => 1, None => 2 } }"]),
        ["closing o", "1 : Int"]
    );
    assert_eq!(
        with_file(&[
            "fn early(own f: File) -> Int { for i in 0..3 { if i == 1 { return i } }; 0 }",
            "early(File { name: \"r\" })"
        ]),
        ["closing r", "1 : Int"]
    );
    // Globals drop when defined again, once the input succeeds, or on :reset.
    let global = "let f = File { name: \"g\" }";
    assert_eq!(
        with_file(&[global, "let f = File { name: \"h\" }"]),
        ["f : File", "closing g"]
    );
    assert_eq!(
        with_file(&[global, "var n = 1; let f = File { name: \"h\" }; 1 / 0", "f.name"]),
        ["\"g\" : Str"]
    );
    // One that a call replaces too: it is put back if the input fails.
    let door = "var door = File { name: \"a\" }\nfn swap(name: Str) { door = File { name: name }; print(\"now {name}\") }";
    let fails = "swap(\"b\"); swap(\"c\"); 1 / 0";
    assert_eq!(
        with_file(&[door, fails]),
        ["now b", "now c", "error: division by zero", "closing c"]
    );
    assert_eq!(
        with_file(&[door, fails, "swap(\"d\"); swap(\"e\")"]),
        ["now d", "now e", "closing a", "closing d"]
    );
    // One that a drop replaces, after an input and on :reset, drops once.
    let gate = "resource Gate { name: Str }\nvar gate = Some(Gate { name: \"a\" })\nvar last = Some(Gate { name: \"z\" })\n\
                fn Gate.drop(self) { print(\"shutting {self.name}\"); last = None; gate = None }";
    assert_eq!(
        eval(&[gate, "gate = Some(Gate { name: \"b\" })"]),
        ["shutting a", "shutting z", "shutting b"]
    );
    assert_eq!(
        eval(&[gate, ":reset"]),
        ["shutting a", "shutting z", "forgot your definitions"]
    );
    assert_eq!(
        with_file(&[global, ":reset"]),
        ["closing g", "forgot your definitions"]
    );
    assert!(eval(&[FILE, ":defs"]).contains(&"resource File".to_string()));
}

#[test]
fn own_parameters_take_resources_and_plain_ones_lend() {
    let take = "fn take(own f: File) { print(\"took {f.name}\") }";
    assert_eq!(
        with_file(&[
            take,
            "{ let f = File { name: \"x\" }; take(f); print(\"after\") }"
        ]),
        ["took x", "closing x", "after"]
    );
    let look = "fn look(f: File) -> Str { f.name }";
    assert_eq!(
        with_file(&[look, "{ let f = File { name: \"x\" }; look(f) + look(f) }"]),
        ["closing x", "\"xx\" : Str"]
    );
    // own self takes the receiver; Counter(...) style constructors work.
    assert_eq!(
        with_file(&[
            "fn File.close(own self) { print(\"close\") }",
            "{ let f = File { name: \"x\" }; f.close(); print(\"after\") }"
        ]),
        ["close", "closing x", "after"]
    );
    assert_eq!(
        with_file(&[
            "fn File.new(n: Str) -> File { File { name: n } }",
            "{ let a = File(\"a\"); let b = File.new(\"b\"); 1 }"
        ]),
        ["closing b", "closing a", "1 : Int"]
    );
    // Matching a lent value only looks.
    assert_eq!(
        with_file(&[
            "fn peek(o: Option<File>) -> Str { match o { Some(f) => f.name, None => \"\" } }",
            "{ let o = Some(File { name: \"p\" }); peek(o) + peek(o) }"
        ]),
        ["closing p", "\"pp\" : Str"]
    );
    let lent =
        "type error: f is lent to this function, which cannot keep it or give it away: take it with own f";
    assert_eq!(eval(&[FILE, "fn keep(f: File) -> File { f }"]), [lent]);
    assert_eq!(eval(&[FILE, "fn keep(f: File) { let g = f }"]), [lent]);
    assert_eq!(eval(&[FILE, "fn keep(f: File) { drop(f) }"]), [lent]);
    assert_eq!(
        eval(&[FILE, "fn h(own a: File) { }", "let k = h"]),
        ["type error: h takes own parameters, so it is only called, never passed as a value"]
    );
    assert_eq!(
        eval(&[FILE, "fn h() { fn inner(own a: File) { } }"]),
        ["type error: only top-level functions take own parameters"]
    );
    assert_eq!(
        eval(&["let k = fn(own a: Int) { }"]),
        ["syntax error: only named functions take own parameters"]
    );
    assert_eq!(
        eval(&[FILE, "fn File.drop(own self) { }"]),
        [
            "type error: File.drop runs by itself when a File is done with, so it is fn File.drop(self), taking nothing else and giving back nothing"
        ]
    );
    assert_eq!(
        eval(&[FILE, "{ let f = File { name: \"x\" }; f.drop() }"]),
        ["type error: drop runs by itself when the owner is done with it: drop(x) ends it early"]
    );
    // Traits work on resources, lending them.
    assert_eq!(
        with_file(&[
            "trait Named { fn label(self) -> Str }",
            "impl Named for File { fn label(self) -> Str { \"file {self.name}\" } }",
            "{ let f = File { name: \"t\" }; f.label() }"
        ]),
        ["closing t", "\"file t\" : Str"]
    );
    assert_eq!(
        eval(&["trait Close { fn close(own self) }"]),
        ["syntax error: a trait's methods lend their parameters: own is not for them yet"]
    );
    assert_eq!(
        eval(&[
            FILE,
            "trait Done { fn drop(self) }",
            "impl Done for File { fn drop(self) { } }"
        ]),
        ["type error: a resource's drop is its own: fn File.drop(self), not one from a trait"]
    );
    let global = "type error: f is a global, which the session keeps: lend it to functions, or define it again to drop it";
    assert_eq!(with_file(&["let f = File { name: \"x\" }", "drop(f)"]), [global]);
}

#[test]
fn a_moved_resource_cannot_be_used() {
    let moved = ["type error: f was moved on line 1, so it cannot be used after that"];
    assert_eq!(
        eval(&[FILE, "{ let f = File { name: \"x\" }; let g = f; f.name }"]),
        moved
    );
    assert_eq!(
        eval(&[
            FILE,
            "fn take(own f: File) { }",
            "{ let f = File { name: \"x\" }; take(f); f.name }"
        ]),
        moved
    );
    // After an if, moved in any branch that goes on counts as moved.
    assert_eq!(
        eval(&[
            FILE,
            "{ let f = File { name: \"x\" }; if true { drop(f) } else { }; f.name }"
        ]),
        moved
    );
    assert_eq!(
        with_file(&[
            "fn g(b: Bool) { let f = File { name: \"x\" }; if b { drop(f) } else { return }; print(\"end\") }",
            "g(false)"
        ]),
        ["closing x"]
    );
    // Assigning a moved variable fills it again, also inside a loop.
    assert_eq!(
        with_file(&[
            "{ var f = File { name: \"1\" }; for i in 0..2 { drop(f); f = File { name: \"{i}\" } }; print(\"end\") }"
        ]),
        ["closing 1", "closing 0", "end", "closing 1"]
    );
    let again = "type error: f is moved inside a loop, so it would be moved again the next time round: assign it again in the loop, or move it after";
    assert_eq!(
        eval(&[
            FILE,
            "{ let f = File { name: \"x\" }; for i in 0..3 { drop(f) } }"
        ]),
        [again]
    );
    assert_eq!(
        eval(&[FILE, "{ let f = File { name: \"x\" }; while true { drop(f) } }"]),
        [again]
    );
    // One resource cannot be given away and lent in the same call.
    let twice = "type error: f is lent to this call, so it cannot be moved in it";
    assert_eq!(
        eval(&[
            FILE,
            "fn h(a: File, own b: File) { }",
            "{ let f = File { name: \"x\" }; h(a: f, b: f) }"
        ]),
        [twice]
    );
    assert_eq!(
        eval(&[
            FILE,
            "{ let f = File { name: \"x\" }; let g = fn() { f.name }; 1 }"
        ]),
        [
            "type error: a function cannot capture the resource f, as it could run later: pass it in as a parameter, or write the function right in the call that runs it, if that is first_of, at_once, finish or a Lock's hold"
        ]
    );
}

#[test]
fn resources_stay_in_one_place() {
    assert_eq!(
        eval(&[FILE, "class Box { f: File }"]),
        ["type error: a class cannot hold a resource (f: File): make Box a resource too"]
    );
    assert_eq!(
        eval(&[FILE, "class Box { f: Option<File> }"]),
        ["type error: a class cannot hold a resource (f: Option<File>): make Box a resource too"]
    );
    assert_eq!(
        eval(&[FILE, "class Box { fs: List<File> }"]),
        ["type error: a class cannot hold a resource (fs: List<File>): make Box a resource too"]
    );
    assert_eq!(
        eval(&[FILE, "fn id<T>(x: T) -> T { x }", "id(File { name: \"x\" })"]),
        [
            "type error: id cannot take a resource (File): on line 1, x is lent to this function, which cannot keep it or give it away: take it with own x"
        ]
    );
    assert_eq!(
        eval(&[FILE, "{ let f = File { name: \"x\" }; f.len() }"]),
        ["type error: len cannot take a resource (File)"]
    );
    assert_eq!(
        eval(&[FILE, "{ let f = File { name: \"x\" }; f == f }"]),
        ["type error: resources cannot be compared (File)"]
    );
    assert_eq!(
        eval(&[FILE, "{ let f = File { name: \"x\" }; let g = File { ..f } }"]),
        [
            "type error: ..x copies the rest of x's fields, and a resource is not copied: give File every field"
        ]
    );
    assert_eq!(
        eval(&[FILE, "resource R { f: File }", "fn R.f2(self) -> File { self.f }"]),
        ["type error: a resource cannot be moved out of its field (.f): lend it, like x.f.f()"]
    );
    assert_eq!(
        eval(&[
            FILE,
            "resource R { f: File }",
            "fn r() -> R { R { f: File { name: \"x\" } } }",
            "r().f.name"
        ]),
        ["type error: the resource in .f would end with the one holding it: put that in a variable first"]
    );
}

#[test]
fn ownership_holes_stay_closed() {
    let moved = "type error: f was moved on line 1, so it cannot be used after that";
    // An own argument moves before the next argument is checked.
    assert_eq!(
        eval(&[
            FILE,
            "fn h(own a: File, _n: Str) { }",
            "{ let f = File { name: \"x\" }; h(f, f.name) }"
        ]),
        [moved]
    );
    assert_eq!(
        with_file(&[
            "fn h(_n: Str, own a: File) { }",
            "{ let f = File { name: \"x\" }; h(f.name, f); 1 }"
        ]),
        ["closing x", "1 : Int"]
    );
    // f = step(f) fills f again.
    assert_eq!(
        with_file(&[
            "fn step(own f: File) -> File { File { name: f.name + \"!\" } }",
            "{ var f = File { name: \"a\" }; f = step(f); f.name }"
        ]),
        ["closing a", "closing a!", "\"a!\" : Str"]
    );
    // A while condition runs each time round.
    assert_eq!(
        eval(&[
            FILE,
            "fn done(own f: File) -> Bool { false }",
            "{ let f = File { name: \"x\" }; while !done(f) { } }"
        ]),
        [
            "type error: f is moved inside a loop, so it would be moved again the next time round: assign it again in the loop, or move it after"
        ]
    );
    // It has moved what it moves, however soon the loop ends.
    assert_eq!(
        eval(&[
            FILE,
            "fn done(own f: File) -> Bool { false }",
            "fn f() { let f = File { name: \"x\" }; while done(f) { return }; print(f.name) }"
        ]),
        ["type error: f was moved on line 1, so it cannot be used after that"]
    );
    // A break in a loop's head leaves the loop around it.
    for head in [
        "let Some(_) = if true { drop(f); break } else { Some(1) }",
        "if true { drop(f); break } else { true }",
    ] {
        assert_eq!(
            eval(&[
                FILE,
                &format!(
                    "fn f() {{ let f = File {{ name: \"x\" }}; while true {{ while {head} {{ print(1) }}; return }}; print(f.name) }}"
                ),
            ]),
            ["type error: f was moved on line 1, so it cannot be used after that"]
        );
    }
    // A lent value of a type found out later still cannot escape.
    assert_eq!(
        eval(&[
            FILE,
            "{ let f = File { name: \"x\" }; let k = fn(x) { x }; let g = k(f); 1 }"
        ]),
        ["type error: x is lent to this function, which cannot keep it or give it away: take it with own x"]
    );
    assert_eq!(
        eval(&[
            FILE,
            "fn id<T>(x: T) -> T { x }",
            "{ let g = id; let f = File { name: \"x\" }; let h = g(f); 1 }"
        ]),
        [
            "type error: id cannot take a resource (File): only a call gives it one, so call it in a function: fn(x) { id(x) }"
        ]
    );
    assert_eq!(
        eval(&[FILE, "fn id<T>(x: T) -> T { x }", "id({ File { name: \"x\" } })"]),
        [
            "type error: id cannot take a resource (File): on line 1, x is lent to this function, which cannot keep it or give it away: take it with own x"
        ]
    );
    assert_eq!(
        eval(&[
            FILE,
            "trait Me { fn me(self) -> Self { self } }",
            "impl Me for File { }"
        ]),
        ["type error: File is a resource, so impl Me for File gives it every method itself: add me"]
    );
    // A call is not lent a resource and a field of it at once.
    assert_eq!(
        with_file(&[
            "resource Pair { var b: File }",
            "fn Pair.reset(self, x: File) { self.b = File { name: \"c\" }; print(x.name) }",
            "{ let p = Pair { b: File { name: \"b\" } }; p.reset(p.b); 1 }"
        ]),
        ["type error: p is passed to Pair.reset twice: a resource is lent to one parameter at a time"]
    );
    // ? in a later argument drops what the call already took.
    assert_eq!(
        with_file(&[
            "fn h(own f: File, _n: Int) { }",
            "fn g(own f: File) -> Option<Int> { h(f, None?); Some(1) }",
            "g(File { name: \"q\" })"
        ]),
        ["closing q", "None : Option<Int>"]
    );
    // A failed input's new globals drop; a failing drop stops nothing else.
    assert_eq!(
        with_file(&[
            "let f = File { name: \"g\" }",
            "let f = File { name: \"h\" }; 1 / 0",
            "f.name"
        ]),
        ["\"g\" : Str"]
    );
    assert_eq!(
        with_file(&["let f = File { name: \"h\" }; 1 / 0"]),
        ["f : File", "error: division by zero", "closing h"]
    );
    let bad = "resource Bad { n: Int }";
    let bad_drop = "fn Bad.drop(self) { print(1 / self.n) }";
    assert_eq!(
        with_file(&[
            bad,
            bad_drop,
            "{ let a = File { name: \"a\" }; let b = Bad { n: 0 }; 1 }"
        ]),
        ["closing a", "error: division by zero (in Bad.drop line 1)"]
    );
    assert_eq!(
        with_file(&[
            bad,
            bad_drop,
            "let a = File { name: \"a\" }",
            "let b = Bad { n: 0 }",
            "let a = File { name: \"x\" }; let b = Bad { n: 1 }",
            "a.name"
        ]),
        ["\"x\" : Str"]
    );
    // A global function in place of a resource drops it.
    assert_eq!(
        with_file(&["let f = File { name: \"g\" }", "fn f() { }"]),
        ["f : fn()", "closing g"]
    );
    // A type that becomes a resource takes the types holding it along.
    assert_eq!(
        eval(&[
            "class File { name: Str }",
            "class Box { f: File }",
            "resource File { name: Str }"
        ]),
        [
            "type error: Box holds f: File, which would be a resource: make Box a resource too, in the same input"
        ]
    );
    // Taking a parameter with own changes the function for its callers.
    assert_eq!(
        eval(&[
            FILE,
            "fn take(f: File) { }",
            "fn user(f: File) { take(f) }",
            "fn take(own f: File) { }"
        ]),
        [
            "type error: take would take its own parameters differently, but user uses it: redefine it too, in the same input"
        ]
    );
    // A type error leaves nothing behind for the next input.
    assert_eq!(
        eval(&["fn id<T>(x: T) -> T { x }", "id(1) + \"a\"", "1"]),
        ["1 : Int"]
    );
}

#[test]
fn take_and_replace_change_a_place() {
    let holder = "resource Holder { var file: Option<File>, var main: File }";
    let make = "{ let h = Holder { file: Some(File { name: \"a\" }), main: File { name: \"m\" } };";
    // take leaves None and gives back the Option, which the caller owns.
    assert_eq!(
        with_file(&[
            holder,
            &format!(
                "{make} let f = take(h.file); print(\"taken\"); match h.file {{ None => 1, Some(_) => 2 }} }}"
            )
        ]),
        ["taken", "closing a", "closing m", "1 : Int"]
    );
    // replace puts a new value there and gives back the old one.
    assert_eq!(
        with_file(&[
            holder,
            &format!("{make} let old = replace(h.main, File {{ name: \"n\" }}); print(old.name); 1 }}")
        ]),
        ["m", "closing m", "closing n", "closing a", "1 : Int"]
    );
    // A method that closes what it holds.
    assert_eq!(
        with_file(&[
            holder,
            "fn Holder.close(self) { match take(self.file) { Some(f) => drop(f), None => {} } }",
            &format!("{make} h.close(); print(\"closed\"); 1 }}")
        ]),
        ["closing a", "closed", "closing m", "1 : Int"]
    );
    // Plain values too, in a var.
    assert_eq!(
        eval(&["{ var n = 1; let old = replace(n, 2); old * 10 + n }"]),
        ["12 : Int"]
    );
    assert_eq!(
        eval(&[FILE, holder, "fn Holder.f(self) { let x = take(self.main) }"]),
        [
            "type error: take leaves None or an empty list, so it works on an Option, a list, Bytes, a Map or a Set, not on a File: replace(x, new) works on anything"
        ]
    );
    assert_eq!(
        eval(&["{ let n = 1; replace(n, 2) }"]),
        ["type error: replace changes n, so define it with var n = ..."]
    );
    assert_eq!(
        eval(&[FILE, "var g = Some(File { name: \"g\" })", "take(g)"]),
        ["type error: g is a global, which the session keeps: define it again to change what it holds"]
    );
    // What a match arm is lent stays put while the arm runs.
    assert_eq!(
        eval(&[
            FILE,
            holder,
            "fn Holder.f(self) -> Int { match self.file { Some(x) => { take(self.file); 1 }, None => 0 } }"
        ]),
        ["type error: self.file is lent to this match's arm, so it cannot be changed in it"]
    );
    assert_eq!(
        eval(&[
            FILE,
            holder,
            "fn Holder.f(self) -> Int { match self.file { Some(x) => { self.file = None; 1 }, None => 0 } }"
        ]),
        ["type error: self.file is lent to this match's arm, so it cannot be changed in it"]
    );
    // The new value cannot move the place it goes into.
    assert_eq!(
        eval(&[
            FILE,
            "fn eat(own f: File) -> File { f }",
            "{ var x = File { name: \"x\" }; let w = replace(x, eat(x)); 1 }"
        ]),
        ["type error: x was moved on line 1, so it cannot be used after that"]
    );
    assert_eq!(
        eval(&[
            FILE,
            holder,
            "fn eat(own h: Holder) -> File { File { name: \"e\" } }",
            "fn t(own h: Holder) { let w = replace(h.main, eat(h)) }"
        ]),
        ["type error: h was moved on line 1, so it cannot be used after that"]
    );
    // A call in an arm cannot reach the place the arm is lent.
    assert_eq!(
        eval(&[
            FILE,
            holder,
            "fn Holder.close(self) { match take(self.file) { Some(f) => drop(f), None => {} } }",
            "fn Holder.bad(self) -> Str { match self.file { Some(x) => { self.close(); x.name }, None => \"\" } }"
        ]),
        ["type error: self.file is lent to this match's arm, so self cannot be passed to Holder.close in it"]
    );
    // Nor a temporary's field, which nothing would drop.
    assert_eq!(
        eval(&[
            FILE,
            holder,
            "fn mk() -> Holder { Holder { file: None, main: File { name: \"m\" } } }",
            "{ let f = take(mk().file); 1 }"
        ]),
        ["type error: the resource whose .file changes is made just for this: put it in a variable first"]
    );
    // A global's resources stay put inside functions.
    assert_eq!(
        eval(&[
            FILE,
            holder,
            "var g = Holder { file: None, main: File { name: \"m\" } }",
            "take(g.file)"
        ]),
        ["type error: g is a global, which the session keeps: define it again to change what it holds"]
    );
    assert_eq!(
        eval(&[
            FILE,
            holder,
            "var g = Holder { file: None, main: File { name: \"m\" } }",
            "fn f() { g.main = File { name: \"n\" } }"
        ]),
        ["type error: g is a global, which the session keeps: a function cannot swap the resources in it"]
    );
    // A call is lent one resource once, not a resource and what is in it.
    assert_eq!(
        eval(&[
            FILE,
            holder,
            "fn Holder.swap(self, f: File) { }",
            "fn t(h: Holder) { h.swap(h.main) }"
        ]),
        ["type error: h is passed to Holder.swap twice: a resource is lent to one parameter at a time"]
    );
}

#[test]
fn take_and_replace_change_an_item() {
    const FILES: &str =
        "fn files() -> List<Option<File>> { [Some(File { name: \"x\" }), Some(File { name: \"y\" })] }";
    let check = |input: &str| {
        with_file(&[
            FILES,
            "fn eat(own xs: List<Option<File>>) -> Int { xs.len() }",
            input,
        ])
    };
    // Who takes one owns it, and the list goes on with a None.
    assert_eq!(
        check(
            "{ var xs = files(); let f = take(xs[0]); print(xs[0] is None, xs.len()); drop(f); print(\"dropped\"); 1 }"
        ),
        ["true 2", "closing x", "dropped", "closing y", "1 : Int"]
    );
    assert_eq!(
        check("{ var xs = files(); let f = replace(xs[1], Some(File { name: \"z\" })); 1 }"),
        ["closing y", "closing x", "closing z", "1 : Int"]
    );
    // A list that ends while the new value is worked out does so once it has that.
    assert_eq!(
        check("{ var xs = files(); let f = replace(xs[0], { drop(take(xs)); None }); 1 }"),
        ["closing y", "closing x", "1 : Int"]
    );
    // An index that is not there takes nothing.
    assert_eq!(
        check("{ var xs = files(); let f = take(xs[2]); 1 }"),
        ["error: index 2 is out of range (the length is 2)"]
    );
    assert_eq!(
        check("{ var xs = [File { name: \"x\" }]; let f = take(xs[0]) }"),
        [
            "type error: take leaves None or an empty list, so it works on an Option, a list, Bytes, a Map or a Set, not on a File: replace(x, new) works on anything"
        ]
    );
    for (input, error) in [
        (
            "{ let xs = files(); let f = take(xs[0]) }",
            "xs is not a var, so the list in it cannot change: ",
        ),
        (
            "fn f(xs: List<Option<File>>) { let f = take(xs[0]) }",
            "xs is not a var, so the list in it cannot change: ",
        ),
        (
            "{ var xs = files(); for x in xs { let f = take(xs[0]) } }",
            "xs[_] is lent to this loop, so it cannot be changed in it",
        ),
        (
            "{ var xs = files(); match xs[0] { Some(f) => { let g = take(xs[1]) }, None => {} } }",
            "xs[_] is lent to this match's arm, so it cannot be changed in it",
        ),
        (
            "{ let f = take(files()[0]) }",
            "the resources in this list would end with it: put the list in a variable first",
        ),
        // Neither the index nor the new value can move the list away.
        (
            "{ var xs = files(); let f = take(xs[eat(xs)]) }",
            "xs was moved on line 1, so it cannot be used after that",
        ),
        (
            "{ var xs = files(); let f = replace(xs[0], { let _ = eat(xs); None }) }",
            "xs was moved on line 1, so it cannot be used after that",
        ),
        (
            "{ var m = Map(); m.insert(1, Some(2)); let x = take(m[1]) }",
            "take changes no value of a Map: m.remove(key) takes one out, and m[key] = new puts one in",
        ),
        (
            "{ let x = take(\"abc\"[0]) }",
            "strings cannot change: build a new one",
        ),
        (
            "{ let x = take(1 + 1) }",
            "take changes a variable, a field or an item of a list, like take(x.file) or take(xs[i])",
        ),
    ] {
        let given = check(input);
        assert!(
            given[0].starts_with(&format!("type error: {error}")),
            "{input}: {given:?}"
        );
    }
    // What a call is lent stays while its other arguments are worked out.
    const LEND: &str = "fn see(a: Option<File>, own b: Option<File>) -> Bool { a is None }";
    const HOLDER: &str = "resource Holder { var file: Option<File>, var n: Int }\nfn Holder.end(self) -> Int { drop(take(self.file)); 1 }\nresource Two { var h: Holder }\nfn Two.end(self) -> Int { drop(replace(self.h, Holder { file: None, n: 0 })); 1 }";
    for (input, error) in [
        (
            "{ var xs = files(); let _ = see(a: xs[0], b: take(xs[0])) }",
            "xs[_] is lent to this call, so it cannot be changed in it",
        ),
        (
            "{ let h = Holder { file: None, n: 1 }; let _ = see(a: h.file, b: { let _ = h.end(); None }) }",
            "h.file is lent to this call, so h cannot be passed to Holder.end in it",
        ),
        (
            "{ var h = Holder { file: None, n: 1 }; let _ = replace(h.n, { drop(replace(h, Holder { file: None, n: 2 })); 3 }) }",
            "a field of h is being given a value, so h cannot be changed in it: name the value first (let x = ...)",
        ),
        (
            "{ let t = Two { h: Holder { file: None, n: 1 } }; t.h.n = t.end() }",
            "a field of t.h is being given a value, so t cannot be passed to Two.end in it: name the value first (let x = ...)",
        ),
    ] {
        assert_eq!(
            with_file(&[FILES, LEND, HOLDER, input]),
            [format!("type error: {error}")]
        );
    }
    // That a call has another item, or the same one before it is taken, is fine.
    assert_eq!(
        with_file(&[
            FILES,
            LEND,
            HOLDER,
            "{ var xs = files(); let h = Holder { file: None, n: 1 }; h.n = h.end() + h.n; let gone = take(xs[0]); see(a: xs[0], b: gone) }"
        ]),
        ["closing x", "closing y", "true : Bool"]
    );
    assert_eq!(
        eval(&[FILE, FILES, "var g = files()", "take(g[0])"]),
        ["type error: g is a global, which the session keeps: define it again to change what it holds"]
    );
}

#[test]
fn lists_and_records_hold_resources() {
    const FILES: &str = "fn files() -> List<File> { [File { name: \"x\" }, File { name: \"y\" }] }";
    let check = |input: &str| with_file(&[FILES, input]);
    // A list is lent to a loop over it, so nothing changes it in the loop.
    assert_eq!(
        check("{ var xs = files(); for f in xs { xs.push(File { name: \"q\" }) } }"),
        ["type error: xs[_] is lent to this loop, so it cannot be changed in it"]
    );
    assert_eq!(
        check("{ var xs = files(); for f in xs { drop(xs) } }"),
        ["type error: xs[_] is lent to this loop, so it cannot be moved in it"]
    );
    assert_eq!(
        check("{ var xs = files(); for f in xs { xs[0] = File { name: \"q\" } } }"),
        ["type error: xs[_] is lent to this loop, so it cannot be changed in it"]
    );
    assert_eq!(
        check("{ var xs = files(); match xs[0] { f => xs.pop() } }"),
        ["type error: xs[_] is lent to this match's arm, so it cannot be changed in it"]
    );
    // Items stay in their list: lend them.
    assert_eq!(
        check("{ let xs = files(); let y = xs[0] }"),
        [
            "type error: a resource cannot be moved out of a list, which would miss one: put another there, with replace(xs[i], new), or None if they are Options, with take(xs[i])"
        ]
    );
    assert_eq!(
        check("files()[0].name"),
        ["type error: the resources in this list would end with it: put the list in a variable first"]
    );
    // A list of resources is moved, never copied.
    assert_eq!(
        check("{ let xs = files(); let ys = xs; xs.len() }"),
        ["type error: xs was moved on line 1, so it cannot be used after that"]
    );
    assert_eq!(
        check("{ let xs = files(); xs + xs }"),
        ["type error: cannot use + on List<File>, which would copy its resources: push them one by one"]
    );
    assert_eq!(
        check("{ let xs = files(); xs.sort() }"),
        ["type error: sort cannot take a resource (List<File>)"]
    );
    assert_eq!(
        check("{ let f = File { name: \"f\" }; let xs = [f]; f.name }"),
        ["type error: f was moved on line 1, so it cannot be used after that"]
    );
    assert_eq!(
        check("{ var xs = files(); let f = File { name: \"f\" }; xs.push(f); f.name }"),
        ["type error: f was moved on line 1, so it cannot be used after that"]
    );
    assert_eq!(
        check("{ var xs = files(); let f = File { name: \"f\" }; xs.insert(0, f); f.name }"),
        ["type error: f was moved on line 1, so it cannot be used after that"]
    );
    // A list literal moves each item as it comes.
    assert_eq!(
        check("{ let f = File { name: \"f\" }; let xs = [f, f] }"),
        ["type error: f was moved on line 1, so it cannot be used after that"]
    );
    // A list made just for it would drop with what was put in it.
    assert_eq!(
        check("files()[0] = File { name: \"q\" }"),
        ["type error: the resources in this list would end with it: put the list in a variable first"]
    );
    // A function cannot change a global list of resources: its caller
    // may be lent an item.
    let global =
        "type error: g is a global, which the session keeps: a function cannot change the resources in it";
    for f in [
        "fn h() { let x = g.pop() }",
        "fn h() { g.push(File { name: \"n\" }) }",
        "fn h() { g.insert(0, File { name: \"n\" }) }",
        "fn h() { g[0] = File { name: \"n\" } }",
    ] {
        assert_eq!(with_file(&[FILES, "var g = files()", f]), [global], "{f}");
    }
    // Nothing holds itself.
    let itself = "type error: n is moved into a place inside itself: a resource cannot hold itself";
    for input in [
        "{ let n = Node { name: \"a\", kids: [], next: None }; n.kids.push(n) }",
        "{ let n = Node { name: \"a\", kids: [], next: None }; n.kids.push(n) }",
        "{ let n = Node { name: \"a\", kids: [Node { name: \"b\", kids: [], next: None }], next: None }; n.kids[0] = n }",
        "{ let n = Node { name: \"a\", kids: [], next: None }; n.next = Some(n) }",
    ] {
        assert_eq!(
            with_file(&[
                "resource Node { name: Str, var kids: List<Node>, var next: Option<Node> }",
                input
            ]),
            [itself],
            "{input}"
        );
    }
    // A record holding one is moved too, and cannot be copied with ..base.
    assert_eq!(
        with_file(&[
            "record Pair { f: File, n: Int }",
            "{ let p = Pair { f: File { name: \"a\" }, n: 1 }; let q = Pair { n: 2, ..p } }"
        ]),
        [
            "type error: ..x copies the rest of x's fields, and a resource is not copied: give Pair every field"
        ]
    );
    // What a global list holds drops when the global is defined again.
    assert_eq!(
        with_file(&[
            FILES,
            "var g = files()",
            "g.push(File { name: \"z\" })",
            "let g = 1"
        ]),
        ["g : Int", "closing x", "closing y", "closing z"]
    );
}

#[test]
fn the_checker_works_out_which_functions_suspend() {
    assert_eq!(one("fn f() { await yield_now() }"), "f : fn(), suspends");
    assert_eq!(
        eval(&["fn f() { await yield_now() }", "fn g() { await f() }"]),
        ["g : fn(), suspends"]
    );
    assert_eq!(one("fn h(x: Int) -> Int { x + 1 }"), "h : fn(Int) -> Int");
    // A function that calls what it is passed suspends if that does.
    let apply = "fn apply(k: fn() -> Int) -> Int { await k() }";
    assert_eq!(one(apply), "apply : fn(fn() -> Int) -> Int");
    assert_eq!(
        eval(&[apply, "fn a() -> Int { apply(fn() { 1 }) }"]),
        ["a : fn() -> Int"]
    );
    assert_eq!(
        eval(&[
            apply,
            "fn b() -> Int { await apply(fn() { await yield_now(); 1 }) }"
        ]),
        ["b : fn() -> Int, suspends"]
    );
    // Also within one input, whatever the order.
    assert_eq!(
        eval(&[
            "fn a() -> Int { apply(fn() { 1 }) }\nfn b() -> Int { await apply(fn() { await yield_now(); 1 }) }\nfn apply(k: fn() -> Int) -> Int { await k() }"
        ]),
        [
            "a : fn() -> Int",
            "b : fn() -> Int, suspends",
            "apply : fn(fn() -> Int) -> Int"
        ]
    );
    // Generic methods too.
    let each = "fn List<T>.each<U>(self, f: fn(T) -> U) -> List<U> {\n  var out = []\n  for x in self { out.push(await f(x)) }\n  out\n}";
    assert_eq!(
        eval(&[
            each,
            "fn m() -> List<Int> { await [1, 2].each(fn(x) { await yield_now(); x }) }"
        ])[0],
        "m : fn() -> List<Int>, suspends"
    );
    assert_eq!(
        eval(&[each, "fn n() -> List<Int> { [1, 2].each(fn(x) { x }) }"])[0],
        "n : fn() -> List<Int>"
    );
    // Through calls that go round.
    assert_eq!(
        eval(&[
            "fn p(n: Int) { if n > 0 { await q(n - 1) } }\nfn q(n: Int) { await yield_now(); await p(n) }"
        ]),
        ["p : fn(Int), suspends", "q : fn(Int), suspends"]
    );
    // at_once suspends if what it runs does.
    assert_eq!(
        one("fn both() -> List<Int> { at_once([fn() { 1 }, fn() { 2 }]) }"),
        "both : fn() -> List<Int>"
    );
    assert_eq!(
        one("fn both() -> List<Int> { await at_once([fn() { 1 }, fn() { await yield_now(); 2 }]) }"),
        "both : fn() -> List<Int>, suspends"
    );
    // A list holding a function that suspends: calling any item may.
    assert_eq!(
        one("fn c() -> Int { let fs = [fn() { 1 }, fn() { await yield_now(); 2 }]; await fs[0]() }"),
        "c : fn() -> Int, suspends"
    );
    // A function that calls two it is passed.
    assert_eq!(
        eval(&[
            "fn two(f: fn(), g: fn()) { await at_once([f, g]) }",
            "fn x() { two(f: fn() {}, g: fn() {}) }"
        ]),
        ["x : fn() -> List<Nil>"]
    );
    assert_eq!(
        eval(&[
            "fn two(f: fn(), g: fn()) { await at_once([f, g]) }",
            "fn y() { await two(f: fn() {}, g: fn() { await yield_now() }) }"
        ]),
        ["y : fn() -> List<Nil>, suspends"]
    );
}

#[test]
fn calls_that_can_suspend_need_await_and_only_they() {
    // A call that can suspend needs it: other tasks may run meanwhile.
    assert_eq!(
        eval(&["fn f() { yield_now() }"]),
        [
            "type error: yield_now can suspend, so its call needs `await` before it: other tasks may run while it waits"
        ]
    );
    assert_eq!(
        eval(&["fn f() { await yield_now() }", "fn g() { f() }"]),
        [
            "type error: f can suspend, so its call needs `await` before it: other tasks may run while it waits"
        ]
    );
    // A call of what a function is passed may suspend: it needs one too,
    // which does nothing when what it is passed does not suspend.
    assert_eq!(
        eval(&["fn apply(k: fn() -> Int) -> Int { k() }"]),
        [
            "type error: k can suspend if this function is passed one that does, so its call needs `await` before it, unless its parameter's type is sync fn(...)"
        ]
    );
    // An `await` with nothing that can suspend after it is an error.
    assert_eq!(
        eval(&["fn h() -> Int { await 1 + 2 }"]),
        ["type error: nothing after this `await` can suspend: remove the `await`"]
    );
    assert_eq!(
        eval(&["fn List<T>.each<U>(self, _f: fn(T) -> U) -> List<U> { [] }\nawait [1, 2].each(fn(x) { x })"]),
        ["type error: line 2: nothing after this `await` can suspend: remove the `await`"]
    );
    // A function of the same input that gives back a function: the one
    // it gives suspends if what it was passed does.
    assert_eq!(
        eval(&[
            "fn compose(f: fn(Int) -> Int, g: fn(Int) -> Int) -> fn(Int) -> Int { fn(x) { await g(f(x)) } }\nfn slow(x: Int) -> Int { await yield_now(); x }\nfn add1(x: Int) -> Int { x + 1 }\nfn a() -> Int { await compose(f: slow, g: add1)(1) }\nfn b() -> Int { compose(f: add1, g: add1)(1) }"
        ]),
        [
            "compose : fn(fn(Int) -> Int, fn(Int) -> Int) -> fn(Int) -> Int",
            "slow : fn(Int) -> Int, suspends",
            "add1 : fn(Int) -> Int",
            "a : fn() -> Int, suspends",
            "b : fn() -> Int"
        ]
    );
    // An `await` around a function does not reach into its body.
    assert_eq!(
        eval(&["fn f() { await yield_now() }", "await at_once([fn() { f() }])"]),
        [
            "type error: f can suspend, so its call needs `await` before it: other tasks may run while it waits"
        ]
    );
    // It covers every call in what follows it.
    assert_eq!(
        eval(&[
            "fn f(n: Int) -> Int { await yield_now(); n }",
            "fn g() -> Int { await f(f(1)) + 1 }\nfn h() -> Option<Int> { Some(await f(2)) }"
        ]),
        ["g : fn() -> Int, suspends", "h : fn() -> Option<Int>, suspends"]
    );
}

#[test]
fn a_sync_function_cannot_suspend() {
    let last = |inputs: &[&str]| eval(inputs).pop().unwrap();
    let goes = |line: usize, why: &str| {
        format!("type error: line {line}: it goes where a function that cannot suspend goes, but {why}")
    };
    let apply = "fn apply(k: sync fn() -> Int) -> Int { k() }";
    let slow = "fn slow() -> Int { await yield_now(); 1 }";
    assert_eq!(one(apply), "apply : fn(sync fn() -> Int) -> Int");
    // It is called without `await`, and can be passed on, by itself or in
    // another. In one input, and in several.
    let on = "fn on(j: sync fn() -> Int) -> Int { apply(j) + apply(fn() { j() + 1 }) }";
    assert_eq!(last(&[apply, on, "on(fn() { 2 })"]), "5 : Int");
    assert_eq!(last(&[&format!("{apply}\n{on}\nprint(on(fn() {{ 2 }}))")]), "5");
    // One that suspends cannot go there.
    assert_eq!(
        last(&[&format!("{apply}\n{slow}\nfn f() -> Int {{ await apply(slow) }}")]),
        goes(3, "it calls slow (line 3), which can suspend")
    );
    assert_eq!(
        last(&[apply, slow, "apply(slow)"]),
        "type error: it goes where a function that cannot suspend goes, but it calls slow (line 1), which can suspend"
    );
    // Nor one that the function itself may be passed one for.
    for passes in ["apply(j)", "apply(fn() { await j() })"] {
        assert_eq!(
            last(&[&format!("{apply}\nfn on(j: fn() -> Int) -> Int {{ {passes} }}")]),
            goes(
                2,
                "on can be passed one that suspends: write sync fn(...) for the type of its parameter"
            )
        );
    }
    // Its function can take one that suspends too.
    let both = "fn both(k: sync fn() -> Int, j: fn() -> Int) -> Int { k() + await j() }";
    assert_eq!(
        last(&[both, slow, "fn f() -> Int { await both(k: fn() { 1 }, j: slow) }"]),
        "f : fn() -> Int, suspends"
    );
    assert_eq!(
        one("fn two(k: sync fn() -> Int) -> Int { k() + await k() }"),
        "type error: nothing after this `await` can suspend: remove the `await`"
    );
    // A trait says it, and its impls as the trait does.
    let each = "trait Each { fn each(self, k: sync fn() -> Int) -> Int }";
    let by = |ty: &str, call: &str| {
        format!("{each}\nimpl Each for Int {{ fn each(self, k: {ty}) -> Int {{ {call} }} }}")
    };
    let go = "fn go<T: Each>(x: T) -> Int { x.each(fn() { 7 }) }";
    assert_eq!(last(&[&by("sync fn() -> Int", "k()"), go, "go(1)"]), "7 : Int");
    assert_eq!(
        last(&[&by("fn() -> Int", "await k()")]),
        "type error: line 2: Int.each should be fn(Int, sync fn() -> Int) -> Int, as trait Each says, not fn(Int, fn() -> Int) -> Int"
    );
    assert_eq!(
        last(&[
            "trait Each { fn each(self, k: fn() -> Int) -> Int }\nimpl Each for Int { fn each(self, k: sync fn() -> Int) -> Int { k() } }"
        ]),
        "type error: line 2: Int.each should be fn(Int, fn() -> Int) -> Int, as trait Each says, not fn(Int, sync fn() -> Int) -> Int"
    );
    // A record holds only functions that cannot suspend, whatever function
    // puts them there.
    let op = "record Op { run: fn() }";
    assert_eq!(
        last(&[op, "fn keep(run: sync fn()) -> Op { Op { run } }"]),
        "keep : fn(sync fn()) -> Op"
    );
    assert_eq!(
        last(&[&format!("{op}\nfn keep(run: fn()) -> Op {{ Op {{ run }} }}")]),
        goes(
            2,
            "keep can be passed one that suspends: write sync fn(...) for the type of its parameter"
        )
    );
    // Code that passes one that suspends keeps the function as it is.
    assert_eq!(
        last(&[
            "fn apply(k: fn() -> Int) -> Int { await k() }",
            slow,
            "fn f() -> Int { await apply(slow) }",
            apply
        ]),
        "type error: apply would change type from fn(fn() -> Int) -> Int to fn(sync fn() -> Int) -> Int, but f uses it: redefine it too, in the same input"
    );
    // It also goes where one that may suspend does.
    assert_eq!(
        last(&[
            slow,
            "fn pick(k: sync fn() -> Int, j: fn() -> Int, c: Bool) -> Int { let f = if c { k } else { j }; await f() + await [k, slow][0]() }"
        ]),
        "pick : fn(sync fn() -> Int, fn() -> Int, Bool) -> Int, suspends"
    );
    // A variable keeps its type, whichever code changes it.
    let cb = "var cb: sync fn() -> Int = fn() { 1 }";
    for change in ["cb = slow", "let _ = replace(cb, slow)", "fn set() { cb = slow }"] {
        for inputs in [&[slow, cb, change][..], &[&[slow, cb, change].join("\n")]] {
            let said = last(inputs);
            assert!(
                said.contains("cannot suspend goes") || said.contains("one that cannot goes"),
                "{change}: {said}"
            );
        }
    }
    assert_eq!(last(&[slow, cb, "cb = fn() { 2 }", "cb()"]), "2 : Int");
    // An Iter cannot be `sync`, so only `await` helps.
    assert_eq!(
        one("fn total(xs: Iter<Int>) -> Int { xs.sum() }"),
        "type error: Iter.sum can suspend, so its call needs `await` before it: other tasks may run while it waits"
    );
    // Two functions side by side can be swapped, `sync` or not.
    let said = last(&[
        "fn run(a: sync fn(Int) -> Int, b: fn(Int) -> Int) -> Int { a(1) + await b(2) }",
        "run(fn(n) { n }, fn(n) { n * 2 })",
    ]);
    assert!(said.contains("name"), "{said}");
    // `sync` is a word only there.
    assert_eq!(last(&["let sync = 1", "sync + 1"]), "2 : Int");
    assert_eq!(
        one("fn f(x: sync Int) { print(x) }"),
        "syntax error: sync goes before a function's type, like sync fn(Int) -> Bool"
    );
}

#[test]
fn some_functions_cannot_suspend() {
    assert_eq!(
        eval(&["resource R { n: Int }\nfn R.drop(self) { await yield_now() }"]),
        [
            "type error: line 2: R.drop runs by itself once its R is done with, so it cannot suspend, but it calls yield_now (line 2), which can suspend"
        ]
    );
    assert_eq!(
        eval(&["trait T { fn t(self) }\nimpl T for Int { fn t(self) { await yield_now() } }"]),
        [
            "type error: line 2: Int.t is a trait's method, and a trait's methods cannot suspend (not yet), but it calls yield_now (line 2), which can suspend"
        ]
    );
}

#[test]
fn tuples_hold_several_values() {
    assert_eq!(one("(1, \"a\")"), "(1, \"a\") : (Int, Str)");
    assert_eq!(eval(&["let (q, r) = (7 / 2, 7 % 2)"]), ["q : Int", "r : Int"]);
    assert_eq!(eval(&["let t = (1, (\"a\", true))", "t.1.0"]), ["\"a\" : Str"]);
    assert_eq!(eval(&["let t = (1, \"a\")", ":type t"]), ["(Int, Str)"]);
    assert_eq!(
        eval(&["fn first<T, U>(t: (T, U)) -> T { t.0 }", "first((1, \"a\"))"]),
        ["1 : Int"]
    );
    // A global taken apart from a call uses what the call does.
    assert_eq!(
        eval(&["let p = (1, 2)", "fn get() -> Int { p.0 }", "let p = (\"a\", 2)"]),
        [
            "type error: p would change type from (Int, Int) to (Str, Int), but get uses it: redefine it too, in the same input, after it"
        ]
    );
    for (input, error) in [
        (
            "(1, \"a\").2",
            "type error: a (Int, Str) has no part 2: its parts are .0 to .1",
        ),
        ("(1, 2) < (1, 3)", "true : Bool"),
        ("(2, \"a\") < (1, \"b\")", "false : Bool"),
        (
            "(1, true) < (1, false)",
            "type error: (Int, Bool) does not implement Ord: it holds a Bool, and neither true nor false comes first by itself: say which with x.sort_true_first() or x.sort_false_first()",
        ),
        (
            "let (a, b) = (1, 2, 3)",
            "type error: a pattern of a tuple of 2 parts cannot match a (Int, Int, Int)",
        ),
        (
            "(1,)",
            "syntax error: a tuple has two or more parts, like (1, \"a\")",
        ),
        (
            "let x: (Int) = 1",
            "syntax error: a tuple type has two or more parts, like (Int, Str)",
        ),
        ("let (a, a) = (1, 2)", "syntax error: a is named twice"),
        (
            "let (_, (_, _)) = (1, (2, 3))",
            "syntax error: this takes a value apart into no names: use it as it is (drop(x) ends a resource)",
        ),
        (
            "let (a, 1) = (1, 2)",
            "syntax error: let and for take a tuple or a record apart into names and _, like (a, _) or Point { x, y }: match on it to look at its parts",
        ),
        (
            "var (a, b) = (1, 2)",
            "syntax error: var takes nothing apart: let (a, b) = ... or let Point { x, y } = ..., then var c = a",
        ),
    ] {
        assert_eq!(one(input), error, "{input}");
    }
}

#[test]
fn cases_can_have_named_fields() {
    let shape = "enum Shape { Empty, Circle(Float), Rect { width: Int, filled: Bool } }";
    assert_eq!(
        eval(&[shape, "Shape.Rect { filled: true, width: 2 }"]),
        ["Rect { width: 2, filled: true } : Shape"]
    );
    for (input, error) in [
        (
            "Rect",
            "Rect is not defined: the case of Shape is .Rect, or Shape.Rect where nothing says its type",
        ),
        (
            "Shape.Rect",
            "Shape.Rect holds a value for each of its fields: make one with Shape.Rect { width: ..., filled: ... }",
        ),
        (
            "Shape.Rect(1)",
            "Shape.Rect holds a value for each of its fields: make one with Shape.Rect { width: ..., filled: ... }",
        ),
        ("Shape.Rect { width: 1 }", "Shape.Rect needs filled too"),
        (
            "Shape.Rect { width: 1, filled: true, x: 1 }",
            "Shape.Rect has no field x (its fields: width, filled)",
        ),
        (
            "Shape.Rect { width: 1, filled: 2 }",
            "the field filled should be Bool, not Int",
        ),
        (
            "let r = Shape.Rect { width: 1, filled: true }; Shape.Rect { width: 2, ..r }",
            "Shape.Rect is a case, not a record: .. cannot copy the rest of it, as the value after .. may be another case",
        ),
        (
            "Shape.Circle { r: 1.0 }",
            "Shape.Circle holds a value with no name: write Shape.Circle(x)",
        ),
        (
            "Shape.Empty { }",
            "Shape.Empty holds no value: write just Shape.Empty",
        ),
        (
            "Shape.Rect { width: 1, filled: true }.width",
            "Shape is an enum: match on it to see what it holds",
        ),
        (
            "enum B { C { x: Iter<Int> } }",
            "B cannot keep an Iter: an Iter is used where it is made, like xs.iter().map(f).sum()",
        ),
        (
            "enum B<T> { C { x: Int } }",
            "B never uses its type parameter T: give a field or case a T, or leave T out",
        ),
    ] {
        assert_eq!(eval(&[shape, input]), [format!("type error: {error}")], "{input}");
    }
    assert_eq!(
        one("enum B { C { x: Int, x: Str } }"),
        "syntax error: B.C has two fields named x"
    );
    assert_eq!(
        one("enum B { C { } }"),
        "syntax error: C has no fields: write just C"
    );
    // A record can have the name of a case.
    assert_eq!(
        eval(&[
            shape,
            "record Rect { side: Int }",
            "match (Rect { side: 2 }, Shape.Rect { width: 3, filled: true }) { (Rect { side }, .Rect { width, .. }) => side + width, _ => 0 }",
        ]),
        ["5 : Int"]
    );
}

#[test]
fn patterns_look_into_records_and_cases() {
    let defs = "record Point { x: Int, y: Int }; class Log { n: Int }; resource File { n: Int }; enum Shape { Empty, Circle(Float), Rect { width: Int, filled: Bool } }; fn p() -> Point { Point { x: 1, y: 2 } }; fn s() -> Shape { .Empty }";
    for (input, error) in [
        (
            "match p() { Point { x } => x }",
            "this pattern leaves out y of Point: match every field, or end it with .. to ignore the rest",
        ),
        (
            "match p() { Point { x, y, .. } => x + y }",
            "this pattern has every field of Point, so its .. ignores nothing: leave out the ..",
        ),
        (
            "match p() { Point { z, .. } => z }",
            "Point has no field z (its fields: x, y)",
        ),
        (
            "match p() { Point { x, _y } => x }",
            "Point has no field _y: to ignore y, write y: _",
        ),
        (
            "match p() { Point { x: true, .. } => 1, _ => 2 }",
            "the pattern true is a Bool, but this matches a Int",
        ),
        (
            "match Map.new() { Map { .. } => 1 }",
            "a pattern looks into records and cases, and Map is a class: name it, and use its methods",
        ),
        (
            "match 1 { Point { .. } => 1, _ => 2 }",
            "a pattern of a Point cannot match a Int",
        ),
        (
            "match true { .Rect { .. } => 1, _ => 2 }",
            ".Rect is an enum's case, but this should be a Bool",
        ),
        ("match p() { Nope { .. } => 1 }", "there is no record named Nope"),
        (
            "match s() { Shape { .. } => 1 }",
            "Shape is an enum, not a record: match its cases",
        ),
        (
            "match (Log { n: 1 }) { Log { n } => n }",
            "a pattern looks into records and cases, and Log is a class: name it, and use its fields, like x.n",
        ),
        (
            "match (File { n: 1 }) { File { n } => n }",
            "a pattern looks into records and cases, and File is a resource: name it, and use its fields, like x.n",
        ),
        (
            "match s() { .Circle { .. } => 1, _ => 2 }",
            ".Circle holds a value with no name: match it with .Circle(x)",
        ),
        (
            "match s() { .Empty { .. } => 1, _ => 2 }",
            ".Empty holds no value: write just .Empty",
        ),
        (
            "match s() { .Rect(_) => 1, _ => 2 }",
            ".Rect holds a value for each of its fields: match it with .Rect { width, filled }, or .Rect { .. } to ignore them",
        ),
        (
            "match s() { .Rect => 1, _ => 2 }",
            ".Rect holds a value for each of its fields: match it with .Rect { width, filled }, or .Rect { .. } to ignore them",
        ),
        // What a match leaves out, as a pattern.
        (
            "match s() { .Circle(_) => 1, .Empty => 2 }",
            "this match does not cover .Rect { .. }: add an arm for it",
        ),
        (
            "match s() { .Circle(_) => 1, .Empty => 2, .Rect { filled: true, .. } => 3 }",
            "this match does not cover .Rect { filled: false, .. }: add an arm for it",
        ),
        (
            "match p() { Point { x: 0, y } => y, Point { x, y: 0 } => x }",
            "this match does not cover Point { .. }: add an arm for it",
        ),
        (
            "match Some(p()) { Some(Point { x, .. }) => x }",
            "this match does not cover None: add an arm for it",
        ),
    ] {
        assert_eq!(eval(&[defs, input]), [format!("type error: {error}")], "{input}");
    }
    for (input, error) in [
        ("match 1 { P { .., x } => 1 }", ".. comes last in a pattern"),
        ("match 1 { P { x, x } => 1 }", "x is matched twice"),
    ] {
        assert_eq!(one(input), format!("syntax error: {error}"), "{input}");
    }
    assert_eq!(
        eval(&[defs, "match p() { Point { y, x: 1 } => y, Point { .. } => 0 }"]),
        ["2 : Int"]
    );
}

#[test]
fn a_long_chain_of_cases_with_fields_drops() {
    let list = "enum Chain { End, Link { n: Int, next: Chain } }";
    let make =
        "fn chain(n: Int) -> Chain { var c = Chain.End; for i in 0..n { c = .Link { n: i, next: c } }; c }";
    assert_eq!(
        eval(&[
            list,
            make,
            "match chain(100000) { .Link { n, .. } => n, .End => 0 }"
        ]),
        ["99999 : Int"]
    );
}

#[test]
fn let_and_for_take_records_apart() {
    const DEFS: &str = "record Point { x: Int, y: Int }\nrecord Line { from: Point, to: Point }\nclass Dial { at: Int }\nenum Shape { Rect { w: Int, h: Int }, Dot }\nlet p = Point { x: 1, y: 2 }";
    let after = |input: &str| {
        let inputs: Vec<&str> = DEFS.lines().chain([input]).collect();
        eval(&inputs)
    };
    assert_eq!(after("let Point { x, y: up } = p"), ["x : Int", "up : Int"]);
    assert_eq!(
        after("let (n, Line { from: Point { y, .. }, to }) = (1, Line { from: p, to: p })"),
        ["n : Int", "y : Int", "to : Point"]
    );
    for (input, error) in [
        (
            "let Point { x } = p",
            "type error: this pattern leaves out y of Point: match every field, or end it with .. to ignore the rest",
        ),
        (
            "let Point { x, z } = p",
            "type error: Point has no field z (its fields: x, y)",
        ),
        (
            "let Point { x, y } = (1, 2)",
            "type error: a pattern of a Point cannot match a (Int, Int)",
        ),
        (
            "let Dial { at } = Dial { at: 1 }",
            "type error: a pattern looks into records and cases, and Dial is a class: name it, and use its fields, like x.at",
        ),
        (
            "let .Rect { w, h } = Shape.Dot",
            "type error: .Rect is a case, and let and for take apart only what always fits, a record or a tuple: match on it",
        ),
        (
            "for (i, .Rect { w, .. }) in [Shape.Dot].iter().enumerate() { print(i, w) }",
            "type error: .Rect is a case, and let and for take apart only what always fits, a record or a tuple: match on it",
        ),
        (
            "let Some(n) = Some(1)",
            "syntax error: let and for take a tuple or a record apart into names and _, like (a, _) or Point { x, y }: match on it to look at its parts",
        ),
        (
            "let Point { x: 1, y } = p",
            "syntax error: let and for take a tuple or a record apart into names and _, like (a, _) or Point { x, y }: match on it to look at its parts",
        ),
        ("let Point { x: a, y: a } = p", "syntax error: a is named twice"),
        (
            "let Point { .. } = p",
            "syntax error: this takes a value apart into no names: use it as it is (drop(x) ends a resource)",
        ),
        (
            "var Point { x, y } = p",
            "syntax error: var takes nothing apart: let (a, b) = ... or let Point { x, y } = ..., then var c = a",
        ),
    ] {
        assert_eq!(after(input), [error], "{input}");
    }
}

#[test]
fn a_match_on_tuples_covers_every_combination() {
    for (input, missing) in [
        (
            "fn f(t: (Int, Bool)) -> Int { match t { (1, true) => 1, (_, false) => 2 } }",
            "(_, true)",
        ),
        (
            "fn f(t: (Bool, Bool)) -> Int { match t { (true, _) => 1, (false, true) => 2 } }",
            "(false, false)",
        ),
        (
            "fn f(t: (Option<Int>, Bool)) -> Int { match t { (Some(_), _) => 1, (None, true) => 2 } }",
            "(None, false)",
        ),
        (
            "fn f(t: Option<(Bool, Int)>) -> Int { match t { Some((true, _)) => 1, None => 2 } }",
            "Some((false, _))",
        ),
        (
            "fn f(t: (Option<Int>, Option<Int>)) -> Int { match t { (Some(a), Some(b)) => a + b, (None, _) => 0 } }",
            "(Some(_), None)",
        ),
    ] {
        assert_eq!(
            one(input),
            format!("type error: this match does not cover {missing}: add an arm for it"),
            "{input}"
        );
    }
    // A match that surely covers everything is not tried case by case.
    let wide = vec!["Bool"; 40].join(", ");
    assert_eq!(
        one(&format!("fn f(t: ({wide})) -> Int {{ match t {{ _ => 1 }} }}")),
        format!("f : fn(({wide})) -> Int")
    );
    let trues = vec!["true"; 40].join(", ");
    assert_eq!(
        one(&format!(
            "fn f(t: ({wide})) -> Int {{ match t {{ ({trues}) => 1, _x => 2 }} }}"
        )),
        format!("f : fn(({wide})) -> Int")
    );
    assert_eq!(
        one(
            "fn f(t: (Bool, Option<Int>)) -> Int { match t { (true, Some(n)) => n, (false, Some(_)) => 0, (_, None) => -1 } }"
        ),
        "f : fn((Bool, Option<Int>)) -> Int"
    );
}

/// What moved before the checker knew it was a resource is checked once it
/// does: its later uses are errors, and those of other values are not.
#[test]
fn moves_of_types_not_known_yet_are_checked() {
    let check = |input: &str| {
        with_file(&[
            "fn look(o: Option<File>) -> Int { match o { Some(_) => 1, None => 0 } }",
            "fn first(t: (Option<File>, Int)) -> Int { look(t.0) }",
            "fn plain(o: Option<Int>) -> Int { match o { Some(n) => n, None => 0 } }",
            "fn count(xs: List<File>) -> Int { var n = 0; for _ in xs { n += 1 }; n }",
            input,
        ])
    };
    let moved = |name: &str| {
        [format!(
            "type error: {name} was moved on line 1, so it cannot be used after that"
        )]
    };
    assert_eq!(
        check("{ let t = (None, 1); let x = t.0; first(t) + look(x) }"),
        moved("t")
    );
    assert_eq!(
        check("{ let o = None; let x = o; look(o) + look(x) }"),
        moved("o")
    );
    assert_eq!(
        check("{ let a = []; let b = a; count(a) + count(b) }"),
        moved("a")
    );
    assert_eq!(
        check("{ let o = None; for _ in 0..2 { let x = o; let _ = look(x) }; 1 }"),
        [
            "type error: o is moved inside a loop, so it would be moved again the next time round: assign it again in the loop, or move it after"
        ]
    );
    assert_eq!(
        check("{ let o = None; let x = o; plain(o) + plain(x) }"),
        ["0 : Int"]
    );
    assert_eq!(check("{ let t = (None, 1); let x = t.0; look(x) }"), ["0 : Int"]);
    assert_eq!(
        check("{ let o = None; let n = if true { let x = o; look(x) } else { look(o) }; n }"),
        ["0 : Int"]
    );
}

#[test]
fn tuples_holding_resources_are_moved() {
    let check = |input: &str| with_file(&["fn file(n: Str) -> File { File { name: n } }", input]);
    assert_eq!(
        check("fn f(t: (File, Int)) -> File { t.0 }"),
        ["type error: a resource cannot be moved out of its field (.0): lend it, like x.0.f()"]
    );
    assert_eq!(
        check("fn f(own t: (File, Int)) -> Int { let u = t.0; t.1 }"),
        ["type error: t was moved on line 1, so it cannot be used after that"]
    );
    assert_eq!(
        check("fn f(own t: (File, Int)) -> Int { let u = t; t.1 }"),
        ["type error: t was moved on line 1, so it cannot be used after that"]
    );
    assert_eq!(
        check("(file(\"a\"), 1) == (file(\"b\"), 1)"),
        ["type error: resources cannot be compared ((File, Int))"]
    );
    // Taking a lent tuple apart lends its parts.
    assert_eq!(
        check("fn f(t: (File, Int)) -> Int { let (g, n) = t; n }"),
        ["f : fn((File, Int)) -> Int"]
    );
    assert_eq!(
        check("fn f(t: (File, Int)) -> File { let (g, n) = t; g }"),
        ["type error: g is lent from t, so it cannot be kept or given away"]
    );
    // A global's resources stay in it.
    assert_eq!(
        with_file(&[
            "let g = (File { name: \"a\" }, 1)",
            "fn f() -> Int { let (h, n) = g; n }"
        ]),
        [
            "type error: this would lend the resources in a global for the rest of the block: match on it to look at its parts"
        ]
    );
    assert_eq!(
        with_file(&["let g = (File { name: \"a\" }, 1)", "let (h, n) = g"]),
        [
            "type error: g is a global, which the session keeps: lend it to functions, or define it again to drop it"
        ]
    );
    // Globals taken apart from a tuple drop what they held once defined
    // again; a part under _ drops at once.
    assert_eq!(
        with_file(&[
            "let (a, b) = (File { name: \"a\" }, File { name: \"b\" })",
            "let (a, _) = (File { name: \"c\" }, File { name: \"d\" })"
        ]),
        ["closing d", "a : File", "closing a"]
    );
}

#[test]
fn rust_s_tests_of_an_option_point_to_is() {
    for (value, name, pattern) in [
        ("Some(1)", "is_some", "Some(_)"),
        ("Some(1)", "is_none", "None"),
        ("\"1\".parse_int()", "is_ok", "Ok(_)"),
        ("\"1\".parse_int()", "is_err", "Err(_)"),
    ] {
        let got = one(&format!("{value}.{name}()"));
        let want = format!(" has no method {name}: write x is {pattern}");
        assert!(got.ends_with(&want), "{got}");
    }
    assert!(one("[1].is_some()").ends_with("fn List.is_some(self) defines one"));
}

#[test]
fn a_list_cannot_change_while_a_loop_walks_it() {
    // What the loop's own code does to the list is a type error.
    assert_eq!(
        eval(&["{ var xs = [1, 2]; for x in xs { xs.push(x) } }"]),
        ["type error: xs cannot change inside a loop that walks it"]
    );
    assert_eq!(
        eval(&["{ var xs = [1, 2]; for x in xs { xs.pop() } }"]),
        ["type error: xs cannot change inside a loop that walks it"]
    );
    assert_eq!(
        eval(&["{ var xs = [1, 2]; for x in xs { xs.pop_first() } }"]),
        ["type error: xs cannot change inside a loop that walks it"]
    );
    assert_eq!(
        eval(&["{ var xs = [1, 2]; for x in xs { xs.insert(0, x) } }"]),
        ["type error: xs cannot change inside a loop that walks it"]
    );
    assert_eq!(
        eval(&["{ var xs = [1, 2]; for x in xs { xs[0] = x } }"]),
        ["type error: xs cannot change inside a loop that walks it"]
    );
    // Giving the variable a new list leaves the one walked alone.
    assert_eq!(
        eval(&["{ var xs = [1, 2]; for x in xs { xs = [x] }; print(xs) }"]),
        ["[2]"]
    );
    // Nor is another variable the list walked, or a closure that changes
    // it later.
    assert_eq!(
        eval(&["{ let xs = [1, 2]; for x in xs { var ys = [x]; ys.push(0); print(ys) } }"]),
        ["[1, 0]", "[2, 0]"]
    );
    assert_eq!(
        eval(&[
            "{ var xs = [1, 2]; var fs: List<fn() -> Nil> = []; for x in xs { fs.push(fn() { xs.push(x) }) }; for f in fs { f() }; print(xs) }"
        ]),
        ["[1, 2, 1, 2]"]
    );
    assert_eq!(
        eval(&[
            "class Bag { var items: List<Int> }",
            "{ let b = Bag { items: [1] }; for x in b.items { b.items.push(x) } }"
        ]),
        ["type error: b.items cannot change inside a loop that walks it"]
    );
    // A resource holding the list walked is lent as usual.
    assert_eq!(
        eval(&[
            "resource Conn { var log: List<Str> }",
            "fn Conn.write(self, s: Str) { print(s) }",
            "{ let c = Conn { log: [\"a\", \"b\"] }; for line in c.log { c.write(line) } }"
        ]),
        ["a", "b"]
    );
    // Other lists can.
    assert_eq!(
        eval(&["{ let xs = [1, 2]; var ys = []; for x in xs { ys.push(x) }; print(ys) }"]),
        ["[1, 2]"]
    );
    // What the functions it calls do fails as it runs, and once the loop
    // has ended (even by failing), the list can change again.
    let inputs = [
        "class Rows { var items: List<Int> }\nfn Rows.add(self, x: Int) { self.items.push(x) }",
        "let rows = Rows { items: [1, 2] }",
        "for x in rows.items { rows.add(x) }",
        "rows.add(3)",
        "print(rows.items)",
    ];
    assert_eq!(
        eval(&inputs[..3]).last().map(String::as_str),
        Some("error: push: the list cannot change while a loop walks it (in Rows.add line 1)")
    );
    assert_eq!(eval(&inputs).last().map(String::as_str), Some("[1, 2, 3]"));
    // A copy of a list of lists has lists of its own.
    assert_eq!(
        eval(&[
            "var xss = [[1, 2]]",
            "var copy = list(xss)",
            "for x in xss[0] { copy[0].push(x) }",
            "print(xss, copy)"
        ]),
        ["[[1, 2]] [[1, 2, 1, 2]]"]
    );
}

#[test]
fn what_a_function_passes_on_or_gives_back_keeps_its_effect() {
    let need = |f: &str| {
        format!(
            "type error: line 3: {f} can suspend, so its call needs `await` before it: other tasks may run while it waits"
        )
    };
    // A function passed one that it makes suspend: by passing it one that
    // does, or another parameter. In one input, and in several.
    let twice = "fn twice(f: fn(fn())) { await f(fn() { await yield_now() }) }";
    let user = "fn user(g: fn()) { await g() }";
    assert_eq!(
        eval(&[&format!("{twice}\n{user}\nfn t() {{ twice(user) }}")]),
        [need("twice")]
    );
    assert_eq!(
        eval(&[twice, user, "fn t() { await twice(user) }"]),
        ["t : fn(), suspends"]
    );
    let feed = "fn feed(a: fn(fn()), b: fn()) { await a(b) }";
    let slow = "fn slow() { await yield_now() }";
    assert_eq!(
        eval(&[&format!(
            "{feed}\n{user}\n{slow}\nfn t() {{ await feed(user, slow) }}\nfn u() {{ feed(user, fn() {{}}) }}"
        )]),
        [
            "feed : fn(fn(fn()), fn())",
            "user : fn(fn())",
            "slow : fn(), suspends",
            "t : fn(), suspends",
            "u : fn()"
        ]
    );
    assert_eq!(
        eval(&[
            feed,
            user,
            slow,
            "fn t() { await feed(user, slow) }\nfn u() { feed(user, fn() {}) }"
        ]),
        ["t : fn(), suspends", "u : fn()"]
    );
    // A function given back, whose result type is not written: known
    // once its body is checked, so a call before that is an error.
    let wrap = "fn wrap(f: fn()) { fn() { await f() } }";
    assert_eq!(
        eval(&[&format!(
            "{wrap}\n{slow}\nfn a() {{ await wrap(slow)() }}\nfn b() {{ await a() }}"
        )]),
        [
            "wrap : fn(fn()) -> fn()",
            "slow : fn(), suspends",
            "a : fn(), suspends",
            "b : fn(), suspends"
        ]
    );
    assert_eq!(
        eval(&[&format!("fn a() {{ await wrap(slow)() }}\n{wrap}\n{slow}")]),
        [
            "type error: line 1: wrap gives back a function, and this call comes before its body: write its result type (-> fn(...)) so the call knows whether that function suspends"
        ]
    );
    // One given back by a function of an earlier input.
    assert_eq!(
        eval(&[
            "fn mk(f: fn()) { fn() { await f() } }\nfn slow() { await yield_now() }\nfn use2() -> fn() { mk(slow) }",
            "fn z() { await use2()() }"
        ]),
        ["z : fn(), suspends"]
    );
    // A trait's method called through a bound, in the input that gives
    // it a default: it suspends as the impl's method does.
    assert_eq!(
        eval(&[
            "trait Each { fn each(self, _f: fn(Int)) -> Nil {} }\nimpl Each for Int { fn each(self, f: fn(Int)) -> Nil { await f(self) } }\nfn go<T: Each>(x: T) -> Nil { x.each(fn(i) { print(i) }) }"
        ]),
        ["trait Each", "impl Each for Int", "go : fn<T: Each>(T)"]
    );
    // A record holds only functions that cannot suspend, so calling one
    // needs no `await`.
    assert_eq!(
        eval(&["record Op { run: fn(Int) -> Int }\nfn f(o: Op) -> Int { let r = o.run\n r(1) }"]),
        ["record Op", "f : fn(Op) -> Int"]
    );
    assert_eq!(
        eval(&[
            "record Op { run: fn(Int) -> Int }",
            "Op { run: fn(x) { await yield_now(); x } }"
        ]),
        [
            "type error: it goes where a function that cannot suspend goes, but it calls yield_now (line 1), which can suspend"
        ]
    );
}

#[test]
fn iterators_run_as_loops_ask() {
    let evens = "fn evens(n: Int) -> Iter<Int> { for i in 0..n { if i % 2 == 0 { yield i } } }";
    let twice = "fn twice(it: Iter<Int>) -> Iter<Int> { it.map(fn(x) { x * 2 }) }";
    assert_eq!(one(evens), "evens : fn(Int) -> Iter<Int>");
    assert_eq!(
        eval(&[evens, "evens(10).to_list()"]),
        ["[0, 2, 4, 6, 8] : List<Int>"]
    );
    assert_eq!(
        eval(&[evens, twice, "twice(evens(7)).to_list()"]),
        ["[0, 4, 8, 12] : List<Int>"]
    );
    assert_eq!(one("[1, 2, 3].iter().map(fn(x) { x * 10 }).sum()"), "60 : Int");
    assert_eq!(one("\"héllo\".chars().count()"), "5 : Int");
    assert_eq!(
        one("[\"a\", \"b\"].iter().enumerate().to_list()"),
        "[(0, \"a\"), (1, \"b\")] : List<(Int, Str)>"
    );
    // Items are made only as they are asked for: an endless one is fine.
    assert_eq!(
        eval(&[
            "fn nat() -> Iter<Int> { var i = 0; while true { yield i; i += 1 } }",
            "nat().map(fn(x) { x * x }).take(4).to_list()"
        ]),
        ["[0, 1, 4, 9] : List<Int>"]
    );
    assert_eq!(
        one("{ var t = 0; for x in (0..100).iter() { if x == 5 { break }; t += x }; t }"),
        "10 : Int"
    );
    assert_eq!(one("(0..1000000).iter().count()"), "1000000 : Int");
    assert_eq!(
        one("{ var xs = [1, 2]; for x in xs.iter() { xs.push(x) } }"),
        "type error: xs cannot change inside a loop that walks it"
    );
}

#[test]
fn iterators_are_used_once_where_they_are_made() {
    let evens = "fn evens(n: Int) -> Iter<Int> { for i in 0..n { if i % 2 == 0 { yield i } } }";
    let check = |input: &str| eval(&[evens, input]).remove(0);
    assert_eq!(
        check("{ let it = evens(4); it.sum() + it.sum() }"),
        "type error: it is an Iter, and line 1 used it: an Iter is used once, so make another"
    );
    assert_eq!(
        check("{ let it = evens(4); for i in 0..2 { print(it.sum()) } }"),
        "type error: it is an Iter, used once, so a loop cannot use it: make it inside the loop"
    );
    assert_eq!(
        check("{ let it = evens(4); [it] }"),
        "type error: an Iter cannot be kept in a List<Iter<Int>>: use it where it is made, like xs.iter().map(f).sum()"
    );
    assert_eq!(
        check("Some(evens(3))"),
        "type error: an Iter cannot be kept in a Option<Iter<Int>>: use it where it is made, like xs.iter().map(f).sum()"
    );
    assert_eq!(
        check("let it = evens(3)"),
        "type error: it would be a global Iter, but an Iter is used where it is made: use it in the same statement"
    );
    assert_eq!(
        check("{ var it = evens(3); it.sum() }"),
        "type error: it is an Iter, used once, so it cannot be a var: let it = ..."
    );
    assert_eq!(
        check("if true { evens(2) } else { evens(4) }"),
        "type error: only a call makes an Iter: if, match and blocks cannot choose one (not yet)"
    );
    assert_eq!(
        check("fn id<T>(x: T) -> T { x }\nid(evens(3))"),
        "type error: line 2: generic functions cannot take an Iter (Iter<Int>): an Iter is used where it is made"
    );
    assert_eq!(
        check("fn g(f: fn() -> Iter<Int>) -> Int { 0 }"),
        "type error: an Iter cannot be kept in a fn() -> Iter<Int>: a function takes or makes an Iter itself"
    );
    assert_eq!(
        check("print(evens(3))"),
        "type error: print cannot take an Iter: use its items, like it.to_list()"
    );
    assert_eq!(
        check("evens(3) == evens(3)"),
        "type error: Iter<Int> does not implement Eq: an Iter cannot be compared: compare its items, like a.to_list() == b.to_list()"
    );
    assert_eq!(
        check("{ let it = evens(3); let f = fn() { it.sum() }; f() }"),
        "type error: a function cannot capture the Iter it: use it where it is made"
    );
    assert_eq!(
        check("fn(x: Int) -> Iter<Int> { evens(x) }"),
        "type error: a closure cannot take or make an Iter yet: use a named function"
    );
}

#[test]
fn functions_making_iterators_have_limits() {
    assert_eq!(
        one("fn bad() -> Iter<Int> { yield 1; return 2 }"),
        "type error: this function yields its items, so return takes no value: return ends the Iter"
    );
    assert_eq!(
        one("fn bad() -> Iter<Int> { yield 1; 2 }"),
        "type error: bad yields its items, so its last line has no value, but it is Int"
    );
    assert_eq!(
        one("fn f() -> Int { yield 1; 2 }"),
        "type error: yield is for a function whose result is an Iter or a Stream, like fn evens() -> Iter<Int>"
    );
    assert_eq!(
        one("fn early(b: Bool) -> Iter<Int> { if b { return [1].iter() }; [2].iter() }"),
        "type error: this function hands on the Iter on its last line, so it cannot return early (not yet)"
    );
    assert_eq!(
        one("fn down(n: Int) -> Iter<Int> { yield n; for x in down(n - 1) { yield x } }"),
        "type error: down takes or makes an Iter and calls itself, which its code cannot do (not yet): have it take a function to call for each item"
    );
    assert_eq!(
        one("fn a(it: Iter<Int>) -> Int { b(it) }\nfn b(it: Iter<Int>) -> Int { a(it) }"),
        "type error: line 1: a takes or makes an Iter and calls itself (through b), which its code cannot do (not yet): have it take a function to call for each item"
    );
    // Resources, and places that would keep an Iter (not yet).
    let file = "resource File { name: Str }\nfn File.drop(self) { print(\"closing {self.name}\") }";
    assert_eq!(
        eval(&[file, "fn File.words(own self) -> Iter<Str> { yield self.name }"]),
        [
            "type error: File.words takes or makes an Iter, so it cannot take a resource for good (File) (not yet): lend it one, without own"
        ]
    );
    assert_eq!(
        eval(&[file, "fn tag(own f: File, it: Iter<Int>) -> Int { it.count() }"]),
        [
            "type error: tag takes or makes an Iter, so it cannot take a resource for good (File) (not yet): lend it one, without own"
        ]
    );
    assert_eq!(
        one("fn outer() -> Int { fn inner(it: Iter<Int>) -> Int { it.sum() }; inner([1, 2].iter()) }"),
        "type error: inner is defined inside a block, so it cannot take or make an Iter (not yet): define it at the top level"
    );
    assert_eq!(
        one("print(\"{[1].iter()}\")"),
        "type error: a string cannot show an Iter: use its items, like it.to_list()"
    );
    assert_eq!(
        one("enum E { A(Iter<Int>), B }"),
        "type error: E cannot keep an Iter: an Iter is used where it is made, like xs.iter().map(f).sum()"
    );
    assert_eq!(
        one("record R { it: Iter<Int> }"),
        "type error: R cannot keep an Iter: an Iter is used where it is made, like xs.iter().map(f).sum()"
    );
    assert_eq!(
        one("trait T { fn t(self) -> Iter<Int> }"),
        "type error: a trait's method cannot take or make an Iter (not yet)"
    );
    // map, filter and the rest moved from List to Iter: the error says how.
    assert_eq!(
        one("[1, 2].map(fn(x) { x })"),
        "type error: List<Int> has no method map: map is a method of Iter, so write xs.iter().map(...).to_list() for a list"
    );
    assert_eq!(
        one("[1, 2].sum()"),
        "type error: List<Int> has no method sum: sum is a method of Iter, so write xs.iter().sum(...)"
    );
    assert_eq!(
        one("\"ab\".count()"),
        "type error: Str has no method count: count is a method of Iter, so write s.chars().count(...)"
    );
}

/// `todo()`: code not written yet (`squire check` and `squire build`
/// report it: see `diag` and `compile`).
#[test]
fn todo_fits_any_type_and_fails_when_it_runs() {
    // The REPL runs code with a todo() in it: only calling it fails.
    assert_eq!(
        eval(&["fn parse(text: Str) -> Int { todo() }"]),
        ["parse : fn(Str) -> Int"]
    );
    assert_eq!(
        eval(&["fn parse(text: Str) -> Int { todo() }", "parse(\"x\") + 1"]),
        ["error: todo: not written yet (in parse line 1)"]
    );
    assert_eq!(
        eval(&["fn f() -> List<Str> { todo(\"split it\") }", "f().len()"]),
        ["error: todo: split it (in f line 1)"]
    );
    // Names around it count as used; one left alone is Nil.
    assert_eq!(
        eval(&["fn f(a: Int, b: Str) { let c = a; todo() }"]),
        ["f : fn(Int, Str)"]
    );
    // An input that fails leaves no todo() behind for the next.
    assert_eq!(
        eval(&[
            "fn f(xs: List<Int>) -> Int { let a = xs.len(); let b = [1, 2]; todo() }\nlet y: Str = 1",
            ":type 1"
        ]),
        ["Int"]
    );
    assert_eq!(
        eval(&["todo(1)"]),
        ["type error: todo: the note should be Str, not Int"]
    );
    assert_eq!(
        eval(&["todo(\"a\", \"b\")"]),
        ["type error: todo: takes a note or nothing, not 2 arguments"]
    );
}

/// The checker's own rules, so that no linter is needed on top: each
/// is an error, never a warning.
#[test]
fn the_checker_is_strict_so_no_linter_is_needed() {
    let cases: &[(&str, &str)] = &[
        // A name nothing uses: the code it was for is missing, or it is
        // left over. A name starting with _ is unused on purpose.
        (
            "fn f() -> Int { let x = 1; 2 }",
            "type error: x is never used: use it, delete it, or name it _x",
        ),
        ("fn f() -> Int { let _x = 1; 2 }", "f : fn() -> Int"),
        (
            "fn f(a: Int) -> Int { 2 }",
            "type error: a is never used: use it, delete it, or name it _a",
        ),
        (
            "fn f() -> Int { fn g() -> Int { 1 }; 2 }",
            "type error: g is never called: call it, or delete it",
        ),
        (
            "{ let x = 1 }",
            "type error: x is never used: use it, delete it, or name it _x",
        ),
        // A global in the REPL is used by later inputs.
        ("let unused = 1", "unused : Int"),
        // A var that never changes is a let.
        (
            "fn f() -> Int { var n = 1; n }",
            "type error: n never changes: define it with let n = ...",
        ),
        ("fn f() -> Int { var n = 1; n += 1; n }", "f : fn() -> Int"),
        // One name means one thing in a function: no hiding another.
        (
            "fn f() -> Int { let x = 1; { let x = 2; x } + x }",
            "type error: x is already defined on line 1: pick another name for this one",
        ),
        (
            "fn f(x: Int) -> Int { for x in 0..3 { print(x) }; x }",
            "type error: x is already defined on line 1: pick another name for this one",
        ),
        (
            "fn f(x: Int) -> fn(Int) -> Int { fn(x) { x } }",
            "type error: x is already defined on line 1: pick another name for this one",
        ),
        ("fn f() -> Int { let _ = 1; let _ = 2; 3 }", "f : fn() -> Int"),
        // A value nothing takes is a mistake (a dropped error, say),
        // unless it is dropped on purpose.
        (
            "fn g() -> Result<Int, Str> { Ok(1) }\nfn f() -> Int { g(); 2 }",
            "type error: line 2: the Result<Int, Str> g(...) gives is not used: use it, or drop it on purpose with let _ = ...",
        ),
        (
            "fn f() -> Int { [1].len(); 2 }",
            "type error: the Int .len(...) gives is not used: use it, or drop it on purpose with let _ = ...",
        ),
        ("fn f() -> Int { let _ = [1].len(); 2 }", "f : fn() -> Int"),
        ("fn f() { print(1); nil }", "f : fn()"),
        (
            "fn f(b: Bool) { if b { 1 } }",
            "type error: the Int this gives is not used: use it, or drop it on purpose with let _ = ...",
        ),
        (
            "fn f() { for i in 0..3 { i } }",
            "type error: the Int this gives is not used: use it, or drop it on purpose with let _ = ...",
        ),
        // Code that never runs.
        (
            "fn f() -> Int {\n  return 1\n  2\n}",
            "type error: line 3: this never runs: the code on line 2 leaves the block first",
        ),
        (
            "fn f() -> Int { while true { break; print(1) }; 2 }",
            "type error: this never runs: the code on line 1 leaves the block first",
        ),
        (
            "fn f() -> Int { while true { print(1) }; 2 }",
            "type error: this never runs: the code on line 1 leaves the block first",
        ),
        (
            "fn f() -> Int { while true { while true { break } } }",
            "f : fn() -> Int",
        ),
        ("fn f() { while true { print(1) } }", "f : fn()"),
        (
            "fn f(b: Bool) -> Int { let _ = b && match b { true => return 1, false => true }; 2 }",
            "f : fn(Bool) -> Int",
        ),
        (
            "fn f(b: Bool) -> Int { let _ = b && match b { true => return 1, false => return 2 }; 2 }",
            "f : fn(Bool) -> Int",
        ),
        (
            "fn f() -> Int { while true { break } }",
            "type error: f should return Int, but its last line is Nil",
        ),
        (
            "fn f() { match 1 { _ => break } }",
            "type error: break outside a loop",
        ),
        // A list changes only through a var, an own parameter or a var
        // field of a class.
        (
            "fn f() -> Int { let xs = [1]; xs.push(2); xs.len() }",
            "type error: xs is not a var, so the list in it cannot change: define it with var xs = ..., take it with own, or change a copy: var copy = list(xs)",
        ),
        (
            "fn f() -> Int { let xs = [1]; xs[0] = 2; xs[0] }",
            "type error: xs is not a var, so the list in it cannot change: define it with var xs = ..., take it with own, or change a copy: var copy = list(xs)",
        ),
        (
            "fn f(xs: List<Int>) -> Int { xs.push(2); xs.len() }",
            "type error: xs is not a var, so the list in it cannot change: define it with var xs = ..., take it with own, or change a copy: var copy = list(xs)",
        ),
        (
            "fn f(b: Bytes) { b[0] = 1 }",
            "type error: b is not a var, so the Bytes in it cannot change: define it with var b = ..., take it with own, or change a copy: var copy = bytes(b)",
        ),
        (
            "fn f(own xs: List<Int>) -> Int { xs.push(2); xs.len() }",
            "f : fn(List<Int>) -> Int",
        ),
        (
            "class K { xs: List<Int> }\nfn K.add(self) { self.xs.push(1) }",
            "type error: line 2: the field xs is not a var, so the list in it cannot change: declare it var xs",
        ),
        (
            "class K { var xs: List<Int> }\nfn K.add(self) { self.xs.push(1) }",
            "K.add : fn(K)",
        ),
        (
            "record Q { xs: List<Int> }\nfn f(q: Q) { q.xs.push(1) }",
            "type error: line 2: a record's fields do not change, so neither does the list in .xs: build a new record with a new list",
        ),
        // Two names for one list would see each other's changes, so a
        // list that can change moves to its new name.
        (
            "fn f() -> Int { var xs = [1]; var ys = xs; ys.push(2); xs.len() }",
            "type error: xs was moved on line 1, so it cannot be used after that: to keep using it, move a copy there: list(xs)",
        ),
        (
            "fn f() -> Int { var xs = [1]; var ys = [2]; ys = xs; ys.push(2); xs.len() }",
            "type error: xs was moved on line 1, so it cannot be used after that: to keep using it, move a copy there: list(xs)",
        ),
        (
            "fn f() -> Int { let xs = [1]; var ys = list(xs); ys.push(2); xs.len() + ys.len() }",
            "f : fn() -> Int",
        ),
        // A let name does not follow what the var does next.
        (
            "fn f() -> Int { var xs = [1]; let ys = xs; xs.push(2); ys.len() }",
            "type error: xs changed on line 1 after ys was named for it on line 1, so ys has the old one: use xs for the new one",
        ),
        (
            "fn f(xs: List<Int>) -> Int { let ys = xs; ys.len() }",
            "f : fn(List<Int>) -> Int",
        ),
        // Whichever branch or line gives the list.
        (
            "fn f(c: Bool) -> Int { let xs = [1]; var ys = if c { xs } else { [] }; ys.push(2); xs.len() }",
            "type error: ys could change the list it is given, but xs never changes: give it a copy: list(xs)",
        ),
        (
            "fn f() -> Int { let xs = [1]; var ys = { xs }; ys.push(2); xs.len() }",
            "type error: ys could change the list it is given, but xs never changes: give it a copy: list(xs)",
        ),
        // A class's var field, and replace, are names that can change it.
        (
            "class K { var xs: List<Int> }\nfn f() -> K { let a = [1]; K { xs: a } }",
            "type error: line 2: xs could change the list it is given, but a never changes: give it a copy: list(a)",
        ),
        (
            "class K { var xs: List<Int> }\nfn f(k: K) { let a = [1]; k.xs = a; print(a) }",
            "type error: line 2: xs could change the list it is given, but a never changes: give it a copy: list(a)",
        ),
        (
            "fn f() { var ys = [0]; let xs = [1]; let _ = replace(ys, xs); ys.push(2); print(xs) }",
            "type error: ys could change the list it is given, but xs never changes: give it a copy: list(xs)",
        ),
        // An own parameter may change the list: the caller's name must
        // be one that may change it too.
        (
            "fn grow(own xs: List<Int>) -> Int { xs.push(2); xs.len() }\nfn m() { let ys = [1]; print(grow(ys)) }",
            "type error: line 2: ys is not a var, so the list in it cannot change: define it with var ys = ..., take it with own, or change a copy: var copy = list(ys)",
        ),
        (
            "fn grow(own xs: List<Int>) -> Int { xs.push(2); xs.len() }\nfn m() { var ys = [1]; print(grow(ys)) }",
            "m : fn()",
        ),
        // A tuple's parts do not change, as a record's fields do not.
        (
            "fn f() -> Int { var t = ([1], 2); t.0.push(3); t.0.len() }",
            "type error: a tuple's parts do not change, so neither does the list in .0: build a new tuple with a new list",
        ),
        // take and replace read the variable they change.
        (
            "fn f() -> Int { var slot = Some(1); match take(slot) { Some(v) => v, None => 0 } }",
            "f : fn() -> Int",
        ),
        (
            "fn f() -> Int { var n = 1; let old = replace(n, 2); old }",
            "f : fn() -> Int",
        ),
    ];
    for (input, out) in cases {
        // The last line: earlier ones show what the input defined first.
        assert_eq!(eval(&[input]).last().map(String::as_str), Some(*out), "{input}");
    }
}

#[test]
fn only_one_name_can_change_a_list() {
    let foo = "record Foo { items: List<Int> }";
    let cases: &[(&str, &str)] = &[
        // A record keeps the list as it is: the var can be read on, but a
        // change would not show in the record.
        (
            "fn f() -> Foo { var out = [1]; out.push(2); let r = Foo { items: out }; out.push(3); r }",
            "type error: the list in out was given away on line 1, and what has it would not change with it: to go on changing out, give a copy there: list(out)",
        ),
        // Handing a built list back is the usual way to use one.
        (
            "fn f() -> Foo { var out = []; out.push(1); Foo { items: out } }",
            "f : fn() -> Foo",
        ),
        // Into a tuple or a case, where it only is read.
        (
            "fn f() -> Int { var b = bytes(2); b[0] = 1; let t = (b, 1); b.len() + t.1 }",
            "f : fn() -> Int",
        ),
        (
            "fn f() -> Int { var xs = [1]; xs.push(2); let o = Some(xs); xs.len() + o.unwrap_or([]).len() }",
            "f : fn() -> Int",
        ),
        // Into a push or an own parameter, which can change it.
        (
            "fn f() -> Int { var xs = [1]; xs.push(2); var all = [[0]]; all.push(xs); xs.len() + all.len() }",
            "type error: xs was moved on line 1, so it cannot be used after that: to keep using it, move a copy there: list(xs)",
        ),
        (
            "fn keep(own xs: List<Int>) -> List<Int> { xs }\nfn m() -> Int { var ys = [1]; ys.push(2); let zs = keep(ys); ys.len() + zs.len() }",
            "type error: line 2: ys was moved on line 2, so it cannot be used after that: to keep using it, move a copy there: list(ys)",
        ),
        // Assigning the var again gives it a new list to use.
        (
            "fn f() -> List<List<Int>> { var rows = []; var row = [1]; row.push(2); rows.push(row); row = [3]; row.push(4); rows.push(row); rows }",
            "f : fn() -> List<List<Int>>",
        ),
        (
            "fn f(xs: List<Int>) -> List<List<Int>> { var rows = []; var row = []; for x in xs { row.push(x); if row.len() == 2 { rows.push(row); row = [] } }; rows.push(row); rows }",
            "f : fn(List<Int>) -> List<List<Int>>",
        ),
        (
            "fn f() -> List<List<Int>> { var rows = []; var row = [1]; for i in 0..2 { row.push(i); rows.push(row) }; rows }",
            "type error: row is moved inside a loop, so it would be moved again the next time round: assign it again in the loop, or move it after",
        ),
        // A list that never changes may have many names.
        (
            "fn f() -> Int { let xs = [1]; let r = Foo { items: xs }; xs.len() + r.items.len() }",
            "f : fn() -> Int",
        ),
        (
            "fn f() -> List<List<Int>> { let xss = [[1], [2]]; var out = []; for row in xss { out.push(row) }; out }",
            "f : fn() -> List<List<Int>>",
        ),
        // A list in any other place that can change stays there, unless the
        // new name only reads it.
        (
            "fn f() -> List<Int> { var xss = [[1]]; xss[0].push(2); xss[0] }",
            "f : fn() -> List<Int>",
        ),
        (
            "fn f() -> List<Int> { var xss = [[1]]; xss[0].push(2); var row = xss[0]; row.push(3); row }",
            "type error: xss[_] is an item of a list that can change, so it stays there: keep a copy: list(...)",
        ),
        (
            "class K { var xs: List<Int> }\nfn f(k: K) -> List<Int> { var xs = k.xs; xs.push(1); xs }",
            "type error: line 2: k.xs is a var field, so what it holds stays in it: keep a copy: list(k.xs), or take it, leaving none there: take(k.xs)",
        ),
        (
            "fn f(c: Bool) -> (List<Int>, List<Int>) { var line = [1]; let first = line; if c { line = [] }; line.push(3); (first, line) }",
            "type error: line changed on line 1 after first was named for it on line 1, so first has the old one: use line for the new one",
        ),
        (
            "class K { var xs: List<Int> }\nfn f(ks: List<K>) -> List<Int> { let a = ks[1].xs; ks[0].xs = []; ks[1].xs.push(9); a }",
            "type error: line 2: ks[_].xs changed on line 2 after a was named for it on line 2, so a has the old one: use ks[_].xs for the new one",
        ),
        (
            "class K { var xs: List<Int> }\nfn at(k: K) -> K { k }\nfn f(k: K) -> List<Int> { var xs = at(k).xs; xs.push(1); xs }",
            "type error: line 3: the list in .xs stays in its object: keep a copy: list(...)",
        ),
        (
            "class K { xs: List<Int> }\nfn at(k: K) -> K { k }\nfn f(k: K) { at(k).xs.push(1) }",
            "type error: line 3: the field xs is not a var, so what it holds cannot change: declare it var xs",
        ),
        (
            "class K { var xs: List<Int> }\nfn f(k: K) -> List<Int> { list(k.xs) }",
            "f : fn(K) -> List<Int>",
        ),
        (
            "class K { var xs: List<Int> }\nfn grow(own xs: List<Int>) -> List<Int> { xs.push(1); xs }\nfn f(k: K) -> List<Int> { grow(k.xs) }",
            "type error: line 3: k.xs is a var field, so what it holds stays in it: keep a copy: list(k.xs), or take it, leaving none there: take(k.xs)",
        ),
        (
            "fn f() -> List<Int> { var out = [1]; let add = fn() { out.push(2) }; add(); var more = out; more.push(3); more }",
            "type error: out is used by the function on line 1, which could still change it, so the list cannot move out of out: keep a copy: list(out)",
        ),
        (
            "fn f() -> List<List<Int>> { var xss = [[1]]; xss[0].push(2); var out = []; for row in xss { out.push(row) }; out }",
            "type error: row is an item of a list, so it cannot go where it could change: give a copy: list(row)",
        ),
        // A function can keep a list it is lent, but only to read it: to
        // change it, it takes it with own, or keeps a copy.
        (
            "fn same(xs: List<Int>) -> List<Int> { xs }",
            "same : fn(List<Int>) -> List<Int>",
        ),
        (
            "fn more(xs: List<Int>) -> List<Int> { var ys = xs; ys.push(1); ys }",
            "type error: xs is lent to this function, so the list cannot go where it could change: take it with own xs, or give a copy: list(xs)",
        ),
        (
            "fn wrap(xs: List<Int>) -> Foo { Foo { items: xs } }",
            "wrap : fn(List<Int>) -> Foo",
        ),
        (
            "fn wrap(own xs: List<Int>) -> Foo { Foo { items: xs } }",
            "wrap : fn(List<Int>) -> Foo",
        ),
        (
            "fn wrap(xs: List<Int>) -> Foo { Foo { items: list(xs) } }",
            "wrap : fn(List<Int>) -> Foo",
        ),
        (
            "fn first(xss: List<List<Int>>) -> List<Int> { var row = xss[0]; row.push(1); row }",
            "type error: xss[_] is lent to this function, so the list cannot go where it could change: take it with own xss, or give a copy: list(...)",
        ),
        (
            "fn List<Int>.in_list(self) -> List<List<Int>> { [self] }",
            "type error: self is lent to this function, so the list cannot go where it could change: take it with own self, or give a copy: list(self)",
        ),
        (
            "fn f(b: Bytes) -> Bytes { var c = b; c[0] = 1; c }",
            "type error: b is lent to this function, so the Bytes cannot go where it could change: take it with own b, or give a copy: bytes(b)",
        ),
        (
            "fn f(xss: List<List<Int>>) -> List<List<Int>> { xss.iter().map(fn(xs) { xs }).to_list() }",
            "f : fn(List<List<Int>>) -> List<List<Int>>",
        ),
        (
            "fn f(xss: List<List<Int>>) -> List<List<Int>> { var out = []; for row in xss { out.push(row) }; out }",
            "type error: row is an item of a list, so it cannot go where it could change: give a copy: list(row)",
        ),
        // Reading a lent list, and lending it on, is fine.
        (
            "fn f(xs: List<Int>) -> Int { xs.len() + list(xs).len() + g(xs) }\nfn g(xs: List<Int>) -> Int { xs[0] }",
            "g : fn(List<Int>) -> Int",
        ),
        // Only a list that gets a name moves: one a branch only gives
        // to be read stays where it is.
        (
            "fn f(c: Bool) -> Int { var xs = [1]; xs.push(2); var ys = [3]; ys.push(4); (if c { xs } else { ys }).len() + xs.len() }",
            "f : fn(Bool) -> Int",
        ),
        (
            "fn f(c: Bool, xs: List<Int>, ys: List<Int>) -> Int { print(if c { xs } else { ys }); xs.len() }",
            "f : fn(Bool, List<Int>, List<Int>) -> Int",
        ),
        (
            "fn f(c: Bool) -> List<Int> { var xs = [1]; xs.push(2); let r = if c { xs } else { [] }; xs.push(3); r }",
            "type error: xs changed on line 1 after r was named for it on line 1, so r has the old one: use xs for the new one",
        ),
        // x op= v only reads v.
        (
            "fn f(c: Bytes) -> Int { var a = bytes(1); a[0] = 1; var d = bytes(2); d[0] = 2; a += d; a += c; d[1] = 3; a.len() + d.len() }",
            "f : fn(Bytes) -> Int",
        ),
        // A move a continue goes round again from is a move in a loop.
        (
            "fn f() -> List<List<Int>> { var rows = []; var row = [1]; for x in 0..3 { if x < 2 { rows.push(row); continue }; row = [x] }; rows }",
            "type error: row is moved inside a loop, so it would be moved again the next time round: assign it again in the loop, or move it after",
        ),
        (
            "fn f() -> List<List<Int>> { var rows = []; var row = [1]; for x in 0..3 { if x < 2 { rows.push(row); row = []; continue }; row = [x] }; rows }",
            "f : fn() -> List<List<Int>>",
        ),
        // A function using a lent list may run during the call, but not be
        // kept.
        (
            "fn f(xs: List<Int>) -> fn() -> Int { fn() -> Int { xs.len() } }",
            "type error: this function uses xs, a list lent to the function around it, so it cannot be kept: copy the list first (let copy = list(xs)) and use the copy in it",
        ),
        (
            "fn f(xs: List<Int>) -> fn() -> Int { let g = fn() -> Int { xs.len() }; g }",
            "type error: this function uses xs, a list lent to the function around it, so it cannot be kept: copy the list first (let copy = list(xs)) and use the copy in it",
        ),
        (
            "fn f(xs: List<Int>) -> fn() -> Int { fn g() -> Int { xs.len() }\ng }",
            "type error: line 2: this function uses xs, a list lent to the function around it, so it cannot be kept: copy the list first (let copy = list(xs)) and use the copy in it",
        ),
        (
            "fn f(xs: List<Int>, ys: List<Int>) -> Int { let g = fn(y: Int) -> Int { y + xs.len() }; ys.iter().map(fn(y) { y * xs.len() }).sum() + g(1) }",
            "f : fn(List<Int>, List<Int>) -> Int",
        ),
        (
            "fn f(xs: List<Int>) -> fn() -> Int { let copy = list(xs); fn() -> Int { copy.len() } }",
            "f : fn(List<Int>) -> fn() -> Int",
        ),
        // The session's globals keep their lists.
        (
            "var out = [1]\nvar more = out",
            "type error: line 2: out is a global var, so what it holds stays in it: keep a copy: list(out)",
        ),
    ];
    for (input, out) in cases {
        // The last line: earlier ones show what the input defined first.
        assert_eq!(
            eval(&[foo, input]).last().map(String::as_str),
            Some(*out),
            "{input}"
        );
    }
    // What moved runs the same: each name sees only its own list.
    assert_eq!(
        eval(&[
            foo,
            "fn chunks(xs: List<Int>) -> List<Foo> { var out = []; var row = []; for x in xs { row.push(x); if row.len() == 2 { out.push(Foo { items: row }); row = [] } }; out }",
            "chunks([1, 2, 3, 4, 5]).iter().map(fn(f) { f.items }).to_list()"
        ]),
        ["[[1, 2], [3, 4]] : List<List<Int>>"]
    );
}

#[test]
fn iterators_can_suspend_as_they_make_items() {
    let rows = "fn slow(n: Int) -> Int { await yield_now(); n }\nfn rows(n: Int) -> Iter<Int> { for i in 0..n { yield await slow(i) } }";
    let run = |input: &str| eval(&[rows, input]);
    // Its type says so; making one runs nothing, so it needs no await.
    assert_eq!(
        eval(&[rows]),
        [
            "slow : fn(Int) -> Int, suspends",
            "rows : fn(Int) -> Iter<Int>, its items suspend"
        ]
    );
    assert_eq!(
        run("fn total() -> Int { var t = 0; for await x in rows(4) { t += x }; t }\nprint(await total())"),
        ["total : fn() -> Int, suspends", "6"]
    );
    assert_eq!(run("print(await rows(4).map(fn(x) { x * 2 }).sum())"), ["12"]);
    assert_eq!(
        run("fn wrap(n: Int) -> Iter<Int> { rows(n).map(fn(x) { x + 1 }) }\nprint(await wrap(3).to_list())"),
        ["wrap : fn(Int) -> Iter<Int>, its items suspend", "[1, 2, 3]"]
    );
    // A function taking an Iter suspends only if the Iter it is given does.
    assert_eq!(
        run(
            "fn first(it: Iter<Int>) -> Int { for await x in it { return x }; -1 }\nprint(first([5].iter()), await first(rows(3)))"
        ),
        ["first : fn(Iter<Int>) -> Int", "5 0"]
    );
    assert_eq!(
        run("print(await at_once([fn() { await rows(3).sum() }, fn() { await rows(4).sum() }]))"),
        ["[3, 6]"]
    );
    // await exactly where it can suspend.
    assert_eq!(
        run("for x in rows(3) { print(x) }"),
        [
            "type error: this loop's Iter can suspend as it makes its items, so the loop needs `await`: for await x in ..."
        ]
    );
    assert_eq!(
        run("for await x in [1, 2] { print(x) }"),
        ["type error: nothing after this `await` can suspend: remove the `await`"]
    );
    assert_eq!(
        run("print(rows(2).sum())"),
        [
            "type error: Iter.sum can suspend, so its call needs `await` before it: other tasks may run while it waits"
        ]
    );
    assert_eq!(
        run("print(await [1, 2].iter().sum())")[0],
        "type error: nothing after this `await` can suspend: remove the `await`"
    );
    // The functions passed to a chain may suspend too: then its Iter does.
    assert_eq!(
        run("print(await [1, 2].iter().map(fn(x) { await slow(x * 10) }).to_list())"),
        ["[10, 20]"]
    );
    assert_eq!(
        run("print([1].iter().map(fn(x) { await slow(x) }).to_list())"),
        [
            "type error: Iter.to_list can suspend, so its call needs `await` before it: other tasks may run while it waits"
        ]
    );
    assert_eq!(
        run(
            "print(await (0..9).iter().filter(fn(x) { await slow(x) % 3 == 0 }).find(fn(x) { await slow(x) > 2 }))"
        ),
        ["Some(3)"]
    );
    assert_eq!(
        run(
            "fn f(it: Iter<Int>, g: fn(Int) -> Int) -> Iter<Int> { it.map(g) }\nprint(f([1].iter(), fn(x) { x }).to_list(), await f([2].iter(), fn(x) { await slow(x) }).to_list())"
        ),
        ["f : fn(Iter<Int>, fn(Int) -> Int) -> Iter<Int>", "[1] [2]"]
    );
}

#[test]
fn generic_types() {
    let pair = "record Pair<A, B> { first: A, second: B }";
    assert_eq!(one(pair), "record Pair<A, B>");
    assert_eq!(
        eval(&[pair, "Pair { first: 1, second: \"one\" }"]),
        ["Pair { first: 1, second: \"one\" } : Pair<Int, Str>"]
    );
    assert_eq!(
        eval(&[pair, "Pair { first: 1, second: 2 }.second + 1"]),
        ["3 : Int"]
    );
    // The type arguments can come from where it goes.
    assert_eq!(
        eval(&[
            "record Stack<T> { items: List<T> }",
            "let s: Stack<Str> = Stack { items: [] }",
            "s"
        ]),
        ["Stack { items: [] } : Stack<Str>"]
    );
    assert_eq!(
        eval(&[
            "enum Maybe<T> { Just(T), Nothing }",
            "let m: Maybe<Bool> = .Nothing",
            "m"
        ]),
        ["Nothing : Maybe<Bool>"]
    );
    assert_eq!(
        eval(&[pair, "let p: Pair<Int, Str> = Pair { first: 1, second: 2 }"]),
        ["type error: p should be Pair<Int, Str>, not Pair<Int, Int>"]
    );
    assert_eq!(
        eval(&[pair, "fn f(p: Pair<Int>) -> Int { p.first }"]),
        ["type error: Pair takes 2 type arguments"]
    );
    assert_eq!(
        eval(&[pair, "fn f(p: Pair) -> Int { p.first }"]),
        ["type error: Pair takes 2 type arguments"]
    );
    assert_eq!(
        eval(&[
            "record Box<T> { value: T }",
            "[Box { value: 1 }, Box { value: \"a\" }]"
        ]),
        ["type error: item 1 of the list should be Box<Int>, not Box<Str>"]
    );
    // Every type parameter is used, and named apart from types.
    assert_eq!(
        one("record Tag<T> { name: Str }"),
        "type error: Tag never uses its type parameter T: give a field or case a T, or leave T out"
    );
    assert_eq!(
        one("record Box<Int> { value: Int }"),
        "type error: Int is a type: name Box's type parameter something else, like Box<T>"
    );
    assert_eq!(
        one("record Box<T, T> { value: T }"),
        "syntax error: two type parameters named T"
    );
    // A type that holds itself passes its parameters on as they are, so
    // it has a end.
    assert_eq!(
        one("enum Tree<T> { Leaf(T), Branch(List<Tree<T>>) }"),
        "enum Tree<T>"
    );
    assert_eq!(
        one("enum Nest<T> { Flat(T), Deep(Nest<List<T>>) }"),
        "type error: Nest holds Nest<List<T>>, which holds Nest again: a type that holds itself passes its type parameters on as they are, like Nest<T>"
    );
    assert_eq!(
        one("enum A<T> { Hold(B<T>), Stop }\nrecord B<T> { a: A<(T, T)> }"),
        "type error: line 2: B holds A<(T, T)>, which holds B again: a type that holds itself passes its type parameters on as they are, like B<T>"
    );
    // A class holds no resource, through a type argument either.
    assert_eq!(
        eval(&[
            "resource File { name: Str }",
            "class Cell<T> { var value: T }",
            "let c = Cell { value: File { name: \"a\" } }"
        ]),
        ["type error: a class cannot hold a resource (Cell<File>): make Cell a resource to hold one"]
    );
    // A record holding a resource through one is moved like one.
    assert_eq!(
        eval(&[
            "resource File { name: Str }",
            "record Box<T> { value: T }",
            "fn f() { let b = Box { value: File { name: \"a\" } }\nlet c = b\nprint(b.value.name) }"
        ]),
        ["type error: line 3: b was moved on line 2, so it cannot be used after that"]
    );
    // ..base copies, so it cannot copy a resource a type argument holds.
    assert_eq!(
        eval(&[
            "resource File { name: Str }",
            "record Pair<A, B> { first: A, second: B }",
            "fn f() { let p = Pair { first: 1, second: File { name: \"a\" } }\nlet q = Pair { first: 2, ..p } }"
        ]),
        [
            "type error: line 2: ..x copies the rest of x's fields, and a resource is not copied: give Pair every field"
        ]
    );
    // Types that hold each other with fixed type arguments end.
    assert_eq!(
        eval(&[
            "record Person { name: Str, groups: List<Group<Person>> }\nrecord Group<T> { members: List<T>, owner: Option<Person> }",
        ]),
        ["record Person", "record Group<T>"]
    );
    assert_eq!(one("enum Tree<T> { Leaf(T), Ints(Tree<Int>) }"), "enum Tree<T>");
    // A change to its type parameters is a change.
    assert_eq!(
        eval(&[
            "record Box<T> { value: T }",
            "fn get(b: Box<Int>) -> Int { b.value }",
            "record Box<T, U> { value: T, other: U }"
        ]),
        ["type error: Box would change, but get uses it: redefine it too, in the same input"]
    );
    assert_eq!(
        eval(&["record Box<T> { value: T }", ":show Box"]),
        ["record Box<T> { value: T }"]
    );
}

#[test]
fn a_generic_type_asks_traits_of_its_arguments() {
    let key = "trait Key { fn key(self) -> Int }\nimpl Key for Int { fn key(self) -> Int { self } }\nimpl Key for Str { fn key(self) -> Int { self.byte_len() } }";
    let map = "record Table<K: Key, V> { keys: List<K>, values: List<V> }";
    // Its methods have the traits without saying so.
    let get = "fn Table<K, V>.get(self, key: K) -> Option<V> {\n  for i in 0..self.keys.len() {\n    if self.keys[i].key() == key.key() { return Some(self.values[i]) }\n  }\n  None\n}";
    assert_eq!(
        eval(&[
            key,
            map,
            get,
            "Table { keys: [\"a\", \"bb\"], values: [1, 2] }.get(\"xy\")"
        ]),
        ["Some(2) : Option<Int>"]
    );
    // A Table whose keys lack them is wrong where it is written or made.
    assert_eq!(
        eval(&[key, map, "Table { keys: [1.5], values: [1] }"]),
        ["type error: Float does not implement Key: impl Key for Float { ... } adds it"]
    );
    assert_eq!(
        eval(&[key, map, "fn f(_m: Table<Bool, Int>) -> Int { 0 }"]),
        ["type error: Bool does not implement Key: impl Key for Bool { ... } adds it"]
    );
    // So do generic functions that take one, and their callers have it.
    assert_eq!(
        eval(&[
            key,
            map,
            "fn size<K, V>(m: Table<K, V>) -> Int { m.keys.iter().map(fn(k) { k.key() }).sum() }",
            "size(Table { keys: [3, 4], values: [\"x\", \"y\"] })"
        ]),
        ["7 : Int"]
    );
    // A type holding one asks the same of its own parameter.
    assert_eq!(
        eval(&[key, map, "record Index<K, V> { map: Table<K, V> }"]),
        ["type error: K does not implement Key: require it, like <K: Key>"]
    );
    assert_eq!(
        eval(&[key, map, "record Index<K: Key, V> { map: Table<K, V> }"]),
        ["record Index<K, V>"]
    );
    // An enum's cases need them too.
    assert_eq!(
        eval(&[key, "enum Keyed<K: Key> { One(K), None2 }", "Keyed.One(2.5)"]),
        ["type error: Float does not implement Key: impl Key for Float { ... } adds it"]
    );
    assert_eq!(
        one("record Box<T: Nope> { value: T }"),
        "type error: unknown trait Nope"
    );
    assert_eq!(
        eval(&["record P { x: Int }", "record Box<T: P> { value: T }"]),
        ["type error: P is a type, not a trait: T must be a trait's, like T: Show"]
    );
    // Asking for other traits is a change.
    assert_eq!(
        eval(&[
            key,
            map,
            "fn f(_m: Table<Int, Int>) -> Int { 0 }",
            "record Table<K, V> { keys: List<K>, values: List<V> }"
        ]),
        ["type error: Table would change, but f uses it: redefine it too, in the same input"]
    );
}

#[test]
fn explain_says_why_an_error_is_one() {
    assert_eq!(
        eval(&[":explain"]),
        ["no error to explain yet: :explain CODE explains one (:explain all lists them)"]
    );
    let lines = eval(&["fn f() -> Int { let x = 1; 2 }", ":explain"]);
    assert_eq!(
        lines[0],
        "unused-name: a local name (or type parameter) nothing uses"
    );
    assert!(lines.iter().any(|l| l.contains("start its name")), "{lines:?}");
    assert_eq!(
        eval(&["fn f( {", ":explain"])[0],
        "syntax: the text is not Squire"
    );
    assert_eq!(
        eval(&[":explain frozen-list"])[0],
        "frozen-list: a list changed through a name that cannot change it"
    );
    assert!(eval(&[":explain all"]).iter().any(|l| l.contains("list-stays")));
    assert_eq!(
        eval(&[":explain nope"]),
        ["no code named nope: :explain all lists them"]
    );
}

#[test]
fn maps_and_sets_are_values_like_lists() {
    // One held by let never changes; one that can change moves.
    assert_eq!(
        one("{ let m = Map.from([(1, 2)].iter()); m.insert(2, 3); m.len() }"),
        "type error: m is not a var, so the Map in it cannot change: define it with var m = ..., take it with own, or change a copy: var copy = m.copy()"
    );
    assert_eq!(
        one("{ let m = Map.from([(1, 2)].iter()); m[1] = 3; m.len() }"),
        "type error: m is not a var, so the Map in it cannot change: define it with var m = ..., take it with own, or change a copy: var copy = m.copy()"
    );
    assert_eq!(
        one("{ var s = Set(); s.insert(1); let t = s; s.insert(2); t.len() }"),
        "type error: s changed on line 1 after t was named for it on line 1, so t has the old one: use s for the new one"
    );
    assert_eq!(
        one("{ var s = Set(); s.insert(1); let t = s.copy(); s.insert(2); (s, t) }"),
        "(Set { 1, 2 }, Set { 1 }) : (Set<Int>, Set<Int>)"
    );
    assert_eq!(
        one("fn f(m: Map<Str, Int>) -> Map<Str, Int> { var n = m; n[\"a\"] = 1; n }"),
        "type error: m is lent to this function, so the Map cannot go where it could change: take it with own m, or give a copy: m.copy()"
    );
    assert_eq!(
        one("fn f(m: Map<Str, Int>) { m.clear() }"),
        "type error: m is not a var, so the Map in it cannot change: define it with var m = ..., take it with own, or change a copy: var copy = m.copy()"
    );
    assert_eq!(
        eval(&[
            "record Index { names: Map<Str, Int> }",
            "{ var i = Index { names: Map() }; i.names[\"a\"] = 1; i = Index { names: Map() }; i }"
        ]),
        [
            "type error: a record's fields do not change, so neither does the Map in .names: build a new record with a new Map"
        ]
    );
    // A loop locks the one it walks.
    assert_eq!(
        one("{ var m = Map(); m[1] = 1; for k in m.keys() { m[k + 1] = 1 } }"),
        "type error: m cannot change inside a loop that walks it"
    );
    assert_eq!(
        one("{ var m = Map(); m[1] = 1; for k in m.keys().filter(fn(k) { k > 0 }) { let _ = m.remove(k) } }"),
        "type error: m cannot change inside a loop that walks it"
    );
    assert_eq!(
        one("{ var m = Map(); m[1] = 1; for x in m { print(x) } }"),
        "type error: cannot loop over a Map<Int, Int>: say what to loop over, like for (key, value) in m.iter(), or for key in m.keys()"
    );
    // How they are kept is their own business.
    assert_eq!(
        one("{ var m = Map(); m[1] = 1; m.values.len() }"),
        "type error: Map's fields are its own: use its methods"
    );
    assert_eq!(
        one("Set { items: [1] }.len()"),
        "type error: Set's fields are its own: make one with Set(...), or call what gives one"
    );
    assert_eq!(
        one("record Map { x: Int }"),
        "type error: Map is built in: pick another name"
    );
    assert_eq!(
        one("{ var m = Map(); m[1] = 1; m[\"a\"] }"),
        "type error: the key should be Int, not Str"
    );
}

#[test]
fn types_have_eq_hash_and_ord_by_what_they_hold() {
    let error = |input: &str| {
        eval(&[
            "record Spot { x: Float }\nrecord Named { name: Str, spot: Option<Spot> }",
            "class Cell { var n: Int }",
            input,
        ])
        .remove(0)
    };
    assert_eq!(
        error("fn f(_m: Map<Float, Int>) {}"),
        "type error: Float does not implement Hash: Floats cannot be keys: NaN is not even equal to itself"
    );
    assert_eq!(
        error("Set.from([Named { name: \"a\", spot: None }].iter())"),
        "type error: Named does not implement Hash: it holds a Float, and Floats cannot be keys: NaN is not even equal to itself"
    );
    assert_eq!(
        error("fn f(_s: Set<Cell>) {}"),
        "type error: Cell does not implement Hash: an object of a class can change, so it cannot be a key: use a field that names it, like an id"
    );
    assert_eq!(
        error("[fn(x: Int) { x }] == []"),
        "type error: List<fn(Int) -> Int> does not implement Eq: it holds a fn(Int) -> Int, and functions cannot be compared"
    );
    assert_eq!(
        error("Named { name: \"a\", spot: None } == Named { name: \"a\", spot: None }"),
        "true : Bool"
    );
    // Generic code asks for what it uses.
    assert_eq!(
        error("fn same<T>(a: T, b: T) -> Bool { a == b }"),
        "type error: T does not implement Eq: require it, like <T: Eq>"
    );
    assert_eq!(
        error("fn less<T: Hash>(a: T, b: T) -> Bool { a < b }"),
        "type error: T does not implement Ord: require it, like <T: Ord>"
    );
    assert_eq!(
        error("fn code_of<T: Eq>(a: T) -> Int { a.hash() }"),
        "type error: hash: T does not implement Hash: require it, like <T: Hash>"
    );
    // Hash and Ord have Eq; what holds a Map<K, V> has K: Hash.
    assert_eq!(
        eval(&[
            "fn same<T: Eq>(a: T, b: T) -> Bool symmetric(a, b) { a == b }",
            "fn both<K: Hash, O: Ord>(a: K, b: O) -> Bool { same(a, a) && same(b, b) }",
            "fn has<K, V>(m: Map<K, V>, k: K) -> Bool { m.contains_key(k) }",
            "(both(1, 'a'), has(Map.from([(1, 2)].iter()), 1))"
        ]),
        ["(true, true) : (Bool, Bool)"]
    );
    assert_eq!(
        eval(&[
            "fn biggest<T: Ord>(xs: List<T>) -> T { xs.sort()[xs.len() - 1] }",
            "biggest([nil, nil])"
        ]),
        [
            "type error: Nil does not implement Ord: only integers, Floats, Chars, Strs, Bytes, enums whose cases hold nothing, and lists, tuples, records and Options of them have an order"
        ]
    );
    // Nobody gives them by hand, or takes their names.
    assert_eq!(
        error("impl Eq for Spot {}"),
        "type error: impl Eq is only for a class: any other type has Eq when everything it holds does"
    );
    assert_eq!(
        error("impl Hash for Cell {}"),
        "type error: Hash is not implemented by hand: a type has it when everything it holds does"
    );
    assert_eq!(
        error("trait Hash {}"),
        "type error: Hash is built in: pick another name"
    );
    assert_eq!(
        error("fn f(_x: Ord) {}"),
        "type error: Ord is a trait, not a type: take a type parameter that has it, like fn f<T: Ord>(x: T)"
    );
}

#[test]
fn a_key_type_stays_one_while_code_needs_it() {
    let id = "record Id { n: Int }";
    let user = "fn count(ids: List<Id>) -> Int { Set.from(ids.iter()).len() }";
    // Code that keys by Id must still check when Id changes.
    assert_eq!(
        eval(&[
            id,
            user,
            "record Id { n: Float }\nfn count(ids: List<Id>) -> Int { Set.from(ids.iter()).len() }"
        ]),
        [
            "type error: line 2: Id does not implement Hash: it holds a Float, and Floats cannot be keys: NaN is not even equal to itself"
        ]
    );
    assert_eq!(
        eval(&[id, user, "record Id { n: Float }"]),
        ["type error: Id would change, but count uses it: redefine it too, in the same input"]
    );
    // Also when what Id holds changes.
    assert_eq!(
        eval(&[
            "record Inner { n: Int }\nrecord Id { inner: Inner }",
            user,
            "record Inner { n: Float }\nrecord Id { inner: Inner }"
        ]),
        ["type error: line 1: Inner would change, but count uses it: redefine it too, in the same input"]
    );
}

#[test]
fn records_tuples_and_enums_have_the_order_of_what_they_hold() {
    let error = |input: &str| {
        let id = "record Id { n: Int, text: Str }\nclass Seat { n: Int }\nenum Kind { B, A, Of(List<Seat>) }";
        eval(&[id, input]).pop().unwrap_or_default()
    };
    let holds = "some of its cases hold values, so it is not clear which comes first: say so with a key, as in xs.sort_by(fn(x) { match x { ... } })";
    let only = "only integers, Floats, Chars, Strs, Bytes, enums whose cases hold nothing, and lists, tuples, records and Options of them have an order";
    for (input, want) in [
        (
            "fn f(a: (Int, Seat)) -> Bool { a < a }",
            format!("type error: (Int, Seat) does not implement Ord: it holds a Seat, and {only}"),
        ),
        (
            "[(1, Kind.A)].sort()",
            format!("type error: sort: (Int, Kind) does not implement Ord: it holds a Kind, and {holds}"),
        ),
        (
            "min(Ok(1), Err(\"a\"))",
            format!("type error: min: Result<Int, Str> does not implement Ord: {holds}"),
        ),
        (
            "min(Some(true), None)",
            "type error: min: Option<Bool> does not implement Ord: it holds a Bool, and neither true nor false comes first by itself: say which with x.sort_true_first() or x.sort_false_first()".into(),
        ),
        (
            "[1, 2].sort_by(fn(_n) { [nil] })",
            format!("type error: List<Nil> does not implement Ord: it holds a Nil, and {only}"),
        ),
        (
            "fn f<T>(a: (T, Int)) -> Bool { a < a }",
            "type error: T does not implement Ord: require it, like <T: Ord>".into(),
        ),
        // What the tuple holds is known only after the comparison.
        (
            "fn f() -> Bool { let g = fn(x, y) { (x, 1) < (y, 1) }; g(0..1, 0..2) }",
            format!(
                "type error: (Range, Int) does not implement Ord: it holds a Range, and {only}"
            ),
        ),
        // As Eq for what a record holds.
        (
            "fn f<T: Ord>(a: (T, Id)) -> Bool { a == a && a <= a }",
            "f : fn<T: Ord>((T, Id)) -> Bool".into(),
        ),
    ] {
        assert_eq!(error(input), want, "{input}");
    }
    // Code that orders Ids must still check when Id changes.
    let user = "fn last(ids: List<Id>) -> Id { ids.sort()[ids.len() - 1] }";
    let changes = "type error: Id would change, but last uses it: redefine it too, in the same input";
    for change in ["record Id { n: Bool }", "class Id { n: Int }", "enum Id { A }"] {
        assert_eq!(eval(&["record Id { n: Int }", user, change]), [changes]);
    }
}

#[test]
fn a_list_moves_out_of_the_block_or_arm_that_names_it() {
    // A name the arm or the block defines ends with it, whatever a global
    // of that name is.
    assert_eq!(
        eval(&[
            "var xs = [9]",
            "fn f(o: Option<List<Int>>) -> List<Int> { let ys = match o { Some(xs) => xs, None => [] }; ys }",
            "fn g(c: Bool) -> List<Int> { if c { let xs = [1]; xs } else { [] } }",
            "record Foo { xs: List<Int> }",
            "fn h(o: Option<Foo>) -> List<Int> { match o { Some(foo) => foo.xs, None => [] } }",
            "(f(Some([1])), g(true), h(Some(Foo { xs: [2] })))"
        ]),
        ["([1], [1], [2]) : (List<Int>, List<Int>, List<Int>)"]
    );
    assert_eq!(
        one(
            "fn f(c: Bool, xs: List<Int>) -> List<Int> { var ys = if c { let n = 1; print(n); xs } else { [] }; ys.push(1); ys }"
        ),
        "type error: xs is lent to this function, so the list cannot go where it could change: take it with own xs, or give a copy: list(xs)"
    );
    assert_eq!(
        one("{ var row = [1]; let out = if true { row } else { [] }; row.push(1); out }"),
        "type error: row changed on line 1 after out was named for it on line 1, so out has the old one: use row for the new one"
    );
}

#[test]
fn a_loop_that_leaves_after_a_move_moves_once() {
    assert_eq!(
        eval(&[
            "fn upto(xs: List<Int>) -> List<List<Int>> { var out = []; var row = []; for x in xs { row.push(x); if x > 2 { out.push(row); break } }; out }",
            "fn first(xs: List<Int>) -> List<Int> { var row = []; while true { row.push(xs.len()); return row } }",
            "(upto([1, 3, 5]), first([1]))"
        ]),
        ["([[1, 3]], [1]) : (List<List<Int>>, List<Int>)"]
    );
    // It is moved after a loop that may have left by the break.
    let moved = "row was moved on line 1, so it cannot be used after that: to keep using it, move a copy there: list(row)";
    assert_eq!(
        one(
            "{ var out = []; var row = [1]; for x in 0..3 { if x == 1 { out.push(row); break } }; row.push(1); out }"
        ),
        format!("type error: {moved}")
    );
    // A loop that may not run gives nothing back.
    assert_eq!(
        one(
            "{ var out = []; var row = [1]; out.push(row); for x in 0..out.len() { row = [x]; row.push(x) }; row.push(1); out }"
        ),
        format!("type error: {moved}")
    );
    assert_eq!(
        one(
            "{ var out = []; var row = [1]; out.push(row); while true { row = [2]; break }; row.push(1); (out, row) }"
        ),
        "([[1]], [2, 1]) : (List<List<Int>>, List<Int>)"
    );
    assert_eq!(
        one(
            "{ var out = []; var row = [1]; for x in 0..3 { if x == 1 { out.push(row); continue }; row.push(x) }; out }"
        ),
        "type error: row is moved inside a loop, so it would be moved again the next time round: assign it again in the loop, or move it after"
    );
}

#[test]
fn a_function_that_escapes_keeps_its_scope() {
    assert_eq!(
        eval(&[
            "fn counter() -> fn() -> Int { var n = 0; fn up() -> Int { n += 1; n }; up }",
            "let c = counter()",
            "c()",
            "c()"
        ]),
        ["2 : Int"]
    );
}

#[test]
fn an_error_does_not_leave_a_map_half_changed() {
    // A debug build's frames are bigger.
    let thread = std::thread::Builder::new()
        .stack_size(8 * crate::STACK_SIZE)
        .spawn(|| {
            let define = [
                "var m: Map<Int, Int> = Map()",
                "fn deep(n: Int) -> Nil { m[n] = n; deep(n + 1) }",
            ];
            for extra in ["deep(0)", "[deep(0)]", "[[deep(0)]]", "{ { [deep(0)] } }"] {
                let lines = eval(&[define[0], define[1], extra]);
                assert!(lines[0].contains("nested too deeply"), "{lines:?}");
                let check = "m.keys().all(fn(k) { m[k] == k }) && m.len() == m.keys().count()";
                assert_eq!(eval(&[define[0], define[1], extra, check]), ["true : Bool"]);
            }
        });
    thread.expect("a thread").join().expect("no panic");
}

#[test]
fn nothing_else_changes_how_a_map_works() {
    assert_eq!(
        one("fn Map<K, V>.at(self, key: K) -> Option<V> { self.get(key) }"),
        "type error: Map.at is built in: pick another name"
    );
    assert_eq!(
        one("{ var m = Set(); m.insert(1); m.place(2, 100) }"),
        "type error: Set's method place is its own: use its others, like x.len()"
    );
    assert_eq!(
        one("(1).__key_order(2)"),
        "type error: __key_order: a Map's method is its own: compare with ==, or < on numbers and strings"
    );
    assert_eq!(
        one("fn Map<K, V>.lose(self) -> Nil { self.count = 0 }"),
        "type error: Map's fields are its own: use its methods"
    );
    // New methods can be added, out of the others.
    assert_eq!(
        eval(&[
            "fn Map<K, V>.has_all(self, keys: List<K>) -> Bool { keys.iter().all(fn(k) { self.contains_key(k) }) }",
            "Map.from([(1, 2)].iter()).has_all([1, 2])"
        ]),
        ["false : Bool"]
    );
    // A Map is no key.
    assert_eq!(
        one("{ var m = Map(); m[Map.from([(1, 2)].iter())] = 1; m.len() }"),
        "type error: Map<Int, Int> does not implement Hash: a Map or a Set cannot be a key (not yet): use a list of what is in it, in an order that is always the same"
    );
    // A frozen list does not change through a map or a list it is put in.
    assert_eq!(
        one("{ let xs = [1]; var m = Map(); m[1] = xs; m[1].push(2); (xs, m[1]) }"),
        "([1], [1, 2]) : (List<Int>, List<Int>)"
    );
    assert_eq!(
        one("{ let xs = [1]; var ys = [[0]]; ys[0] = xs; ys.push(xs); ys[0].push(2); (xs, ys) }"),
        "([1], [[1, 2], [1]]) : (List<Int>, List<List<Int>>)"
    );
    assert_eq!(
        eval(&["resource File { n: Int }", "var m = Map()\nm[1] = File { n: 1 }"]),
        ["type error: line 2: a class cannot hold a resource (File), so a Map cannot either"]
    );
    assert_eq!(
        one("trait Same { fn same(self, o: Self) -> Bool { self == o } }"),
        "type error: Self does not implement Eq, as a trait cannot ask for it (not yet): leave this method without a body, and write it in each impl"
    );
    // A type that holds a Map needs its key type to stay one.
    assert_eq!(
        eval(&[
            "record Id { n: Int }",
            "record Idx { m: Map<Id, Int> }",
            "record Id { n: Float }"
        ]),
        [
            "type error: Id does not implement Hash: it holds a Float, and Floats cannot be keys: NaN is not even equal to itself (Idx needs it)"
        ]
    );
}

#[test]
fn tests_run_as_they_are_entered() {
    let double = "fn double(x: Int) -> Int { x * 2 }";
    let test = |body: &str| eval(&[double, &format!("test \"doubles\" {{ {body} }}")]);
    assert_eq!(test("assert_eq(double(2), 4)"), ["test \"doubles\" passed"]);
    assert_eq!(
        test("print(1); assert_eq(double(2), 5)"),
        ["1", "error: assert: got [4], want [5] (in assert_eq line 4)"]
    );
    assert_eq!(
        test("assert_eq(\"4x\".parse_int()?, 4)"),
        ["error: \"4x\" is not an Int"]
    );
    assert_eq!(
        test("await yield_now(); assert_eq([double(1)], [2])"),
        ["test \"doubles\" passed"]
    );
    // It does not last, so its name can come again, and it uses nothing.
    assert_eq!(
        eval(&[
            double,
            "test \"a\" { assert_eq(double(1), 2) }",
            "fn double(x: Str) -> Str { x + x }",
            "test \"a\" { assert_eq(double(\"b\"), \"bb\") }"
        ]),
        ["test \"a\" passed"]
    );
}

#[test]
fn tests_are_checked_as_code_is() {
    assert_eq!(
        one("test \"a\" { let x = 1 }"),
        "type error: x is never used: use it, delete it, or name it _x"
    );
    assert_eq!(
        one("test \"a\" { 1 == 1 }"),
        "type error: the Bool this gives is not used: use it, or drop it on purpose with let _ = ..."
    );
    assert_eq!(
        one("test \"a\" { assert_eq(1, \"1\") }"),
        "type error: argument 2 of assert_eq should be Int, not Str"
    );
    assert_eq!(
        one("test \"a\" { let _ = Some(1)? }"),
        "type error: ? in a test needs to say why it fails, which a None does not: write .ok_or(\"why\")? on this Option"
    );
    assert_eq!(
        one("test \"a\" { let _ = 1? }"),
        "type error: ? in a test works on a Result whose Err is a Str, which fails the test with its message, not a Int"
    );
    assert_eq!(
        one("test \"a\" { return }"),
        "type error: return outside a function"
    );
}

#[test]
fn test_is_only_a_word_before_a_name_in_quotes() {
    assert_eq!(
        eval(&["fn test(x: Str) -> Str { x }", "test(\"a\")"]),
        ["\"a\" : Str"]
    );
    assert_eq!(eval(&["let test = 1", "test + 1"]), ["2 : Int"]);
    assert_eq!(
        one("fn f() { test \"a\" { } }"),
        "syntax error: tests are defined at the top level, not inside a block"
    );
    assert_eq!(
        one("test \"a {1}\" { }"),
        "syntax error: a test's name is plain text, with no code in it"
    );
    assert_eq!(
        one("test \"a\" { }\ntest \"a\" { }"),
        "syntax error: line 2: the file has two tests named \"a\""
    );
}

#[test]
fn a_streams_writer_goes_on_across_inputs() {
    // It uses what was defined since it started.
    let out = eval(&[
        "fn show(n: Int) -> Str { \"{n}\" }",
        "fn g() -> Stream<Str, Str> { yield show(1); yield show(2) }",
        "let s = g()",
        "await s.next()",
        "record R { n: Int }",
        "fn show(n: Int) -> Str { let r = R { n: n }; \"R {r.n}\" }",
        "await s.next()",
    ]);
    assert_eq!(
        out.last().unwrap(),
        "Some(Ok(\"R 2\")) : Option<Result<Str, Str>>"
    );
}

#[test]
fn what_a_kept_stream_uses_drops_once_it_is_done() {
    let out = transcript(&[
        "resource File { name: Str }",
        "fn File.drop(self) { print(\"closing {self.name}\") }",
        "resource Desk { var file: File }",
        "let desk = Desk { file: File { name: \"a\" } }",
        "fn Desk.set(self) { self.file = File { name: \"b\" } }",
        "fn names() -> Stream<Str, Str> { match desk.file { f => { yield f.name; yield \"{f.name} again\" } } }",
        "let s = names()",
        "await s.next()",
        "desk.set()",
        "1 + 1",
        "await s.next()",
        "await s.next()",
    ]);
    let closed: Vec<usize> = (0..out.len()).filter(|&i| out[i].contains("closing a")).collect();
    assert_eq!(closed.len(), 1, "{out:?}");
    let again = out.iter().position(|line| line.contains("a again")).unwrap();
    assert!(closed[0] > again, "{out:?}");
}

#[test]
fn a_streams_writer_fails_with_the_input_it_waited_in() {
    let out = transcript(&[
        "fn slow() -> Stream<List<Int>, Str> { yield await at_once([fn() { await yield_now(); 1 }, fn() { await yield_now(); 2 }]) }",
        "let s = slow()",
        "fn reads() { print(await s.next()) }",
        "fn bad() { let xs: List<Int> = []; print(xs[3]) }",
        "await at_once([fn() { await reads() }, fn() { bad() }])",
        "await s.next()",
        "1 + 1",
    ]);
    let n = out.len();
    assert!(n > 2, "{out:?}");
    assert!(out[n - 5].contains("index 3 is out of range"), "{out:?}");
    assert!(out[n - 3].contains("this Stream's writer failed"), "{out:?}");
    assert_eq!(out[n - 1], "2 : Int");
}

#[test]
fn what_writes_a_stream_takes_no_iter() {
    let error = one("fn f(own xs: Iter<Int>) -> Stream<Int, Str> { for await x in xs { yield x } }");
    assert!(error.contains("take a List instead of the Iter xs"), "{error}");
}

/// A generic function takes a resource if its code would be right with one.
#[test]
fn generic_functions_take_resources_they_move_once() {
    let file = "resource File { n: Int }\nfn File.drop(self) { print(self.n) }";
    let err = |code: &str| eval(&[&format!("{file}\n{code}")]);
    // Its code copies one: said where.
    assert_eq!(
        err("fn both<T>(own x: T) -> (T, T) { (x, x) }\nlet p = both(File { n: 1 })"),
        [
            "type error: line 4: both cannot take a resource (File): on line 3, x was moved on line 3, so it cannot be used after that"
        ]
    );
    // It hands one to a function that cannot take it, through others too.
    assert_eq!(
        err(
            "fn a<T>(own x: T) -> (T, T) { b(x) }\nfn b<T>(own x: T) -> (T, T) { c(x) }\nfn c<T>(own x: T) -> (T, T) { (x, x) }\nlet p = a(File { n: 1 })"
        ),
        ["type error: line 6: a cannot take a resource (File): on line 3, it passes one to b, which cannot"]
    );
    // Functions that call each other can both take one.
    assert_eq!(
        eval(&[&format!(
            "{file}\nfn odd<T>(own x: T, n: Int) -> T {{ if n == 0 {{ x }} else {{ even(x, n - 1) }} }}\nfn even<T>(own x: T, n: Int) -> T {{ if n == 0 {{ x }} else {{ odd(x, n - 1) }} }}\nprint(odd(File {{ n: 7 }}, 3).n)"
        )])[4..],
        ["7", "7"]
    );
    // Only the type parameter that is copied cannot be one.
    let pair = "fn pair<A, B>(own a: A, b: B) -> (A, B, B) { (a, b, b) }";
    assert_eq!(
        err(&format!("{pair}\nprint(pair(File {{ n: 1 }}, 2).1)"))[3..],
        ["1", "2"]
    );
    assert_eq!(
        err(&format!("{pair}\nlet p = pair(1, File {{ n: 1 }})")),
        [
            "type error: line 4: pair cannot take a resource (File): on line 3, b is lent to this function, which cannot keep it or give it away: take it with own b"
        ]
    );
    // A generic type's drop, and its impls.
    assert_eq!(
        err(
            "resource Guard<T> { held: T }\nfn Guard<T>.drop(self) -> Nil { let _copy = [self.held] }\nlet g = Guard { held: File { n: 1 } }"
        ),
        [
            "type error: line 5: Guard.drop cannot take a resource (File): on line 4, a resource cannot be moved out of its field (.held): lend it, like x.held.f()"
        ]
    );
    let named = "trait Named { fn name(self) -> Str }\nrecord Box<T> { held: T }\nimpl<T> Named for Box<T> { fn name(self) -> Str { \"box\" } }";
    assert_eq!(
        err(&format!(
            "{named}\nlet b = Box {{ held: File {{ n: 1 }} }}\nprint(b.name())"
        )),
        [
            "type error: line 7: Box.name cannot take a resource (File): it is a trait's method, and those cannot (not yet)"
        ]
    );
    assert_eq!(
        err(&format!(
            "{named}\nfn show<T: Named>(x: T) -> Str {{ x.name() }}\nlet b = Box {{ held: File {{ n: 1 }} }}\nprint(show(b))"
        )),
        ["type error: line 8: impl Named for Box cannot take a resource (Box<File>) (not yet)"]
    );
    // A function that stops taking them, with code that gives it one.
    assert_eq!(
        eval(&[
            file,
            "fn same<T>(own x: T) -> T { x }",
            "fn go() { print(same(File { n: 1 }).n) }",
            "fn same<T>(own x: T) -> T { let y = (x, x); y.0 }",
        ]),
        [
            "type error: same would not take a resource, but go gives it one: redefine go too, in the same input"
        ]
    );
}

/// A trait's method has type parameters of its own, and the impls' are not
/// checked with a resource.
#[test]
fn trait_methods_take_no_resource_for_their_own_type_parameters() {
    let code = "resource File { n: Int }\ntrait Dup { fn dup<U>(self, x: U) -> List<U> }\nimpl Dup for Int { fn dup<U>(self, _x: U) -> List<U> { [] } }";
    let err = |more: &str| eval(&[&format!("{code}\n{more}")]);
    assert_eq!(
        err("fn go<T: Dup>(t: T) -> Int { t.dup(2).len() }\nprint(go(1))")[4..],
        ["0"]
    );
    assert_eq!(
        err("fn go<T: Dup>(t: T) -> Nil { let _ = t.dup(File { n: 1 }) }"),
        [
            "type error: line 4: Dup.dup cannot take a resource (File): it is a trait's method, and those cannot (not yet)"
        ]
    );
    assert_eq!(
        err("fn go<T: Dup, U>(t: T, x: U) -> Nil { let _ = t.dup(x) }\ngo(1, 2)\ngo(1, File { n: 1 })"),
        [
            "type error: line 6: go cannot take a resource (File): on line 4, it passes one to Dup.dup, which cannot: it is a trait's method, and those cannot (not yet)"
        ]
    );
    let keep = "trait Keep { fn keep<U>(self, x: U) -> Int }";
    assert_eq!(
        eval(&[&format!(
            "{keep}\nfn go<T: Keep>(t: T) -> Int {{ t.keep([1].iter()) }}"
        )]),
        [
            "type error: line 2: generic functions cannot take an Iter (Iter<Int>): an Iter is used where it is made"
        ]
    );
}

/// What gives a function a resource is checked against the function as it
/// is now, in whichever input either was defined.
#[test]
fn functions_that_were_given_resources_take_them_still() {
    let file = "resource File { n: Int }";
    let same = "fn same<T>(own x: T) -> T { x }";
    let copies = "fn same<T>(own x: T) -> T { let y = (x, x); y.0 }";
    // Only what gives it one minds, and not once it is redefined too.
    assert_eq!(
        eval(&[file, same, "fn go() { print(same(1)) }", copies, "go()"]),
        ["1"]
    );
    assert_eq!(
        eval(&[
            file,
            same,
            "fn go() { print(same(File { n: 1 }).n) }",
            &format!("{copies}\nfn go() {{ print(same(2)) }}"),
            "go()"
        ]),
        ["2"]
    );
    // Through a function that is not redefined.
    assert_eq!(
        eval(&[
            file,
            same,
            "fn pass<T>(own x: T) -> T { same(x) }",
            "fn go() { print(pass(File { n: 1 }).n) }",
            copies
        ]),
        [
            "type error: pass would not take a resource, but go gives it one: redefine go too, in the same input"
        ]
    );
    // Put right, those that pass it one can take one again.
    assert_eq!(
        eval(&[
            file,
            copies,
            "fn pass<T>(own x: T) -> T { same(x) }",
            same,
            "print(pass(File { n: 3 }).n)"
        ]),
        ["3"]
    );
    // A drop defined after what makes its resource, or once one is there.
    let guard = "resource Guard<T> { held: List<T> }";
    let takes = "fn Guard<T>.drop(self) -> Nil { print(self.held.len()) }";
    let drop = "fn Guard<T>.drop(self) -> Nil { let _xs = self.held }";
    let refused =
        ["type error: Guard.drop would not take a resource, but code of an earlier input gives it one"];
    let make = "fn make<T>(own x: T) -> Guard<T> { Guard { held: [x] } }";
    assert_eq!(
        eval(&[
            file,
            guard,
            "fn go() { let _g = Guard { held: [File { n: 1 }] } }",
            drop
        ]),
        refused
    );
    assert_eq!(
        eval(&[file, guard, make, "let g = make(File { n: 1 })", drop]),
        refused
    );
    assert_eq!(
        eval(&[
            file,
            guard,
            takes,
            "let g = Guard { held: [File { n: 1 }] }",
            drop
        ]),
        refused
    );
    assert_eq!(
        eval(&[file, guard, make, "fn go() { let _g = make(1) }", takes, "go()"]),
        ["1"]
    );
}

/// Which type parameters stand for resources is kept in 64 bits.
#[test]
fn only_the_first_64_type_parameters_take_a_resource() {
    let types: Vec<String> = (0..66).map(|i| format!("T{i}")).collect();
    let params: Vec<String> = (0..66).map(|i| format!("own _x{i}: T{i}")).collect();
    let call = |at: usize| {
        let args: Vec<String> = (0..66)
            .map(|i| {
                if i == at {
                    "File { n: 1 }".into()
                } else {
                    i.to_string()
                }
            })
            .collect();
        eval(&[&format!(
            "resource File {{ n: Int }}\nfn many<{}>({}) -> Int {{ 1 }}\nprint(many({}))",
            types.join(", "),
            params.join(", "),
            args.join(", ")
        )])
    };
    assert_eq!(call(63)[2..], ["1"]);
    assert_eq!(
        call(64),
        [
            "type error: line 3: many cannot take a resource (File): only its first 64 type parameters can be one"
        ]
    );
}

/// An Iter of resources gives each item to the loop; a list, and the Iter it
/// makes, lend theirs.
#[test]
fn iters_of_resources_give_their_items() {
    let files = "resource File { n: Int }\nfn File.drop(self) { print(self.n) }\nfn files() -> Iter<File> { for n in 0..3 { yield File { n: n } } }";
    let err = |code: &str| eval(&[&format!("{files}\n{code}")]);
    let xs = "let xs = [File { n: 1 }]";
    assert_eq!(
        err(&format!("{{ {xs}\nfor f in xs.iter() {{ print(f.n + 5) }} }}")),
        [
            "resource File",
            "File.drop : fn(File)",
            "files : fn() -> Iter<File>",
            "6",
            "1"
        ]
    );
    // The functions a chain is given are lent the items.
    assert_eq!(
        err("print(files().map(fn(f) { f }).count())"),
        [
            "type error: line 4: f is lent to this function, which cannot keep it or give it away: take it with own f"
        ]
    );
    // An item moves once.
    assert_eq!(
        err("fn end(own _f: File) {}\nfor f in files() { end(f); print(f.n) }"),
        ["type error: line 5: f was moved on line 5, so it cannot be used after that"]
    );
}

#[test]
fn a_class_says_when_two_are_equal() {
    const NAME: &str = "class Name { text: Str, var uses: Int }\nlet a = Name { text: \"a\", uses: 0 }\nlet b = Name { text: \"a\", uses: 1 }";
    const EQ: &str = "impl Eq for Name { fn eq(self, other: Name) -> Bool { self.text == other.text } }";
    let last = |inputs: &[&str]| eval(inputs).pop().expect("a line");
    // Without an impl neither it nor what holds it can be compared.
    let hint = "a class says when two are equal, with impl Eq for Name { fn eq(self, other: Name) -> Bool { ... } }, and === asks whether they are the same object";
    assert_eq!(
        last(&[NAME, "a == b"]),
        format!("type error: Name does not implement Eq: {hint}")
    );
    assert_eq!(
        last(&[NAME, "record Typed { name: Name }", "[Typed { name: a }] != []"]),
        format!("type error: List<Typed> does not implement Eq: it holds a Name, and {hint}")
    );
    assert_eq!(
        last(&[NAME, "[a].contains(b)"]),
        format!("type error: Name does not implement Eq: {hint}")
    );
    assert_eq!(
        last(&[NAME, EQ, "([a].contains(b), a === b)"]),
        "(true, false) : (Bool, Bool)"
    );
    // What a class asks of its type parameters.
    const CELL: &str = "class Cell<T> { value: T }\nfn cell<T>(value: T) -> Cell<T> { Cell { value } }";
    assert_eq!(
        last(&[CELL, "cell(1) == cell(1)"]),
        "type error: Cell<Int> does not implement Eq: a class says when two are equal, with impl<T: Eq> Eq for Cell<T> { fn eq(self, other: Cell<T>) -> Bool { ... } }, and === asks whether they are the same object"
    );
    const CELL_EQ: &str =
        "impl<T: Eq> Eq for Cell<T> { fn eq(self, other: Cell<T>) -> Bool { self.value == other.value } }";
    assert_eq!(last(&[CELL, CELL_EQ, "cell(1) == cell(1)"]), "true : Bool");
    assert_eq!(
        last(&[CELL, CELL_EQ, "cell(fn() { 1 }) == cell(fn() { 1 })"]),
        "type error: Cell<fn() -> Int> does not implement Eq: it holds a fn() -> Int, and functions cannot be compared"
    );
    assert_eq!(
        last(&[
            CELL,
            "trait Show { fn show(self) -> Str }",
            "impl<T: Show> Eq for Cell<T> { fn eq(self, other: Cell<T>) -> Bool { self.value.show() == other.value.show() } }",
            "cell(1) == cell(1)"
        ]),
        "type error: Cell<Int> does not implement Eq: Int does not implement Show: impl Show for Int { ... } adds it (impl Eq for Cell<T> needs it)"
    );
    // Eq and another trait can need each other, through a type that holds itself.
    assert_eq!(
        last(&[
            CELL,
            "trait Show { fn show(self) -> Str }",
            "impl<T: Eq> Show for List<T> { fn show(self) -> Str { \"{self.len()}\" } }",
            "impl<T: Show> Eq for Cell<T> { fn eq(self, other: Cell<T>) -> Bool { self.value.show() == other.value.show() } }",
            "record R { c: Cell<List<R>> }",
            "R { c: cell([]) } == R { c: cell([]) }"
        ]),
        "true : Bool"
    );
    // A type that needs Eq of what it is made of, in any order.
    assert_eq!(
        last(&[
            "class Pair<T: Eq> { a: T, b: T }\nrecord Two { pair: Pair<Id> }\nclass Id { n: Int }\nimpl Eq for Id { fn eq(self, other: Id) -> Bool { self.n == other.n } }",
            "fn alike(two: Two) -> Bool { two.pair.a == two.pair.b }",
            "alike(Two { pair: Pair { a: Id { n: 1 }, b: Id { n: 1 } } })"
        ]),
        "true : Bool"
    );
    // Not for what has it already, or cannot.
    assert_eq!(
        last(&["resource File { n: Int }\nimpl Eq for File { fn eq(self, _other: File) -> Bool { true } }"]),
        "type error: line 2: File is a resource, and resources cannot be compared"
    );
    for of in ["Int", "Map<K, V>"] {
        let generics = if of == "Int" { "" } else { "<K: Hash, V>" };
        assert_eq!(
            last(&[&format!(
                "impl{generics} Eq for {of} {{ fn eq(self, _other: {of}) -> Bool {{ true }} }}"
            )]),
            "type error: impl Eq is only for a class: any other type has Eq when everything it holds does"
        );
    }
    // It is an operator, not a method any type has.
    assert!(
        last(&["fn f<T: Eq>(a: T, b: T) -> Bool symmetric(a, b) { a.eq(b) }"]).starts_with("type error: ")
    );
    assert_eq!(
        last(&[
            NAME,
            "impl Eq for Name { fn eq(self, _other: Name) -> Int { 1 } }"
        ]),
        "type error: Name.eq should be fn(Name, Name) -> Bool, as trait Eq says, not fn(Name, Name) -> Int"
    );
}

#[test]
fn eq_only_looks_at_its_values() {
    const NAME: &str = "class Name { text: Str, var uses: Int }";
    let last = |inputs: &[&str]| eval(inputs).pop().expect("a line");
    let says = "Name.eq says whether two values are equal, so it can only look at them, but it";
    let eq = |body: &str| format!("impl Eq for Name {{ fn eq(self, other: Name) -> Bool {{ {body} }} }}");
    assert_eq!(
        last(&[NAME, &eq("print(1); self.text == other.text")]),
        format!("type error: {says} prints")
    );
    assert_eq!(
        last(&[NAME, &eq("self.uses += 1; self.text == other.text")]),
        format!("type error: {says} changes self")
    );
    // Nor can what it calls do more later.
    let inputs = [
        NAME,
        "fn key(text: Str) -> Str { text.trim() }",
        &eq("key(self.text) == key(other.text)"),
        "fn key(text: Str) -> Str { print(text); text.trim() }",
        "Name { text: \"a \", uses: 0 } == Name { text: \"a\", uses: 1 }",
    ];
    assert_eq!(
        last(&inputs[..4]),
        format!("type error: {says} calls key, which prints")
    );
    // The key from before is still there.
    assert_eq!(last(&inputs), "true : Bool");
    let waits = last(&[NAME, &eq("await yield_now(); self.text == other.text")]);
    assert!(waits.contains("cannot suspend"), "{waits}");
}

#[test]
fn identity_is_only_for_classes() {
    let asks = |op: &str, left: &str, ty: &str, instead: &str| {
        let shown = eval(&[&format!("{left} {op} {left}")]).pop().expect("a line");
        assert_eq!(
            shown,
            format!(
                "type error: {op} asks whether two values are the same object of a class, and {ty} is not a class: write {instead}"
            )
        );
    };
    asks("===", "1", "Int", "==");
    asks("!==", "\"a\"", "Str", "!=");
    asks("===", "[1]", "List<Int>", "==");
    asks("===", "Set.from([1].iter())", "Set<Int>", "==");
    asks("===", "Some(StrBuilder())", "Option<StrBuilder>", "==");
    assert_eq!(
        eval(&["fn f<T: Eq>(a: T, b: T) -> Bool symmetric(a, b) { a === b }"]),
        [
            "type error: === asks whether two values are the same object of a class, and T is not a class: write =="
        ]
    );
    assert_eq!(
        eval(&[
            "class A { n: Int }\nclass B { n: Int }",
            "A { n: 1 } === B { n: 1 }"
        ])
        .pop(),
        Some("type error: cannot use === on A and B".into())
    );
    assert_eq!(
        eval(&["let b = StrBuilder()", "b === b"]).pop(),
        Some("true : Bool".into())
    );
}

/// Comparing objects that hold objects takes the interpreter's stack too.
#[test]
fn deep_comparisons_fit_the_stack() {
    let stack = crate::STACK_SIZE * if cfg!(debug_assertions) { 8 } else { 1 };
    let compare = || {
        // In records within records, which take the stack between objects.
        let node = "class Node { var next: Option<Holder> }\nrecord Holder { held: (((Option<Node>, Int), Int), Int) }\nimpl Eq for Node { fn eq(self, other: Node) -> Bool { self.next == other.next } }";
        let ring = "fn ring() -> Node { let node = Node { next: None }; node.next = Some(Holder { held: (((Some(node), 1), 1), 1) }); node }";
        let lines = eval(&[node, ring, "ring() == ring()"]);
        let last = lines.last().expect("a line");
        assert!(last.starts_with("error: nested too deeply"), "{last}");
    };
    let thread = std::thread::Builder::new()
        .stack_size(stack)
        .spawn(compare)
        .unwrap();
    thread.join().unwrap();
}

#[test]
fn enums_go_by_the_order_their_cases_have_now() {
    let sorted = "[Kind.A, Kind.C, Kind.B].sort()";
    let first = "enum Kind { C, A, B }";
    assert_eq!(eval(&[first, sorted]), ["[C, A, B] : List<Kind>"]);
    assert_eq!(
        eval(&[first, sorted, "enum Kind { B, C, A }", sorted]),
        ["[B, C, A] : List<Kind>"]
    );
    // Deep values, and those that hold the same one again and again, are
    // refused, not crashed on.
    let chain = |n: u32| {
        format!(
            "fn chain(last: Int) -> Chain {{ var all = Chain {{ last, next: None }}; for _ in 0..{n} {{ all = Chain {{ last: 0, next: Some(all) }} }}; all }}"
        )
    };
    let chains = "record Chain { last: Int, next: Option<Chain> }";
    assert_eq!(
        eval(&[
            chains,
            &chain(40),
            "(chain(1) < chain(2), [chain(2), chain(1)].sort()[0] == chain(1))"
        ]),
        ["(true, true) : (Bool, Bool)"]
    );
    for input in [
        "chain(1) < chain(2)",
        "[chain(2), chain(1)].sort().len()",
        "max(chain(1), chain(2))",
    ] {
        let last = eval(&[chains, &chain(500), input]).pop().unwrap_or_default();
        assert!(
            last.ends_with("values nested too deeply to compare"),
            "{input}: {last}"
        );
    }
    assert_eq!(
        eval(&[
            "record Tree { two: Option<(Tree, Tree)> }",
            "fn tree() -> Tree { var all = Tree { two: None }; for _ in 0..25 { all = Tree { two: Some((all, all)) } }; all }",
            "tree() < tree()"
        ]),
        ["error: these values are too big to compare"]
    );
}

/// A function with a comptime type parameter has its copies made in the input
/// that calls it, which can come after the one that defines it.
#[test]
fn comptime_functions_at_the_prompt() {
    assert_eq!(
        eval(&["fn name_of<comptime T>(_x: T) -> Str { T.name }", "name_of(1)"]),
        ["\"Int\" : Str"]
    );
    assert_eq!(
        eval(&["fn two<comptime T>(_x: T) -> Str { T.name }; two(1.5)"]),
        ["two : fn<T>(T) -> Str", "\"Float\" : Str"]
    );
    assert_eq!(
        eval(&[
            "fn three<comptime T>(_x: T) -> Str { T.name }",
            "fn three(x: Int) -> Int { x }",
            "three(2)"
        ]),
        ["2 : Int"]
    );
    // A failed input leaves what the ones before it defined.
    assert_eq!(
        eval(&[
            "fn four(x: Int) -> Int { x }",
            "fn four<comptime T>(_x: T) -> Int { 1 }; let bad: Int = \"a\"",
            "four(2)"
        ])
        .last()
        .unwrap(),
        "2 : Int"
    );
    assert_eq!(
        eval(&[
            "fn five<comptime T>(_x: T) -> Int { 1 }",
            "fn five(x: Int) -> Int { x }; let bad: Int = \"a\"",
            "five(2)"
        ])
        .last()
        .unwrap(),
        "1 : Int"
    );
    assert_eq!(
        eval(&["fn six<comptime T>(_x: T) -> Int { 1 }", "let six = 3", "six"])
            .last()
            .unwrap(),
        "3 : Int"
    );
    // A copy made in a later input is checked against its function, which then did not suspend.
    assert_eq!(
        eval(&[
            "fn seven<comptime T>(_x: T) -> Int { await yield_now(); 1 }",
            "seven(1)"
        ])
        .last()
        .unwrap(),
        "type error: seven for Int can suspend, and its function is of an earlier input, so its calls here were checked as if it did not (not yet): define it again in this input"
    );
    assert_eq!(
        eval(&["fn eight<comptime T>(_x: T) -> Int { await yield_now(); 1 }; await eight(1)"])
            .last()
            .unwrap(),
        "1 : Int"
    );
}

/// An input that fails gives back the Locks it had, and its place among those
/// that wait for one.
#[test]
fn a_failed_input_has_no_lock() {
    let inputs = [
        "let a = Lock.new(1)",
        "await at_once([fn() { await a.hold(fn(n) { await yield_now(); assert(n == 2, \"no\") }) }, fn() { await a.hold(fn(_n) { nil }) }])",
        "await a.hold(fn(n) { n })",
    ];
    let failed = eval(&inputs[..2]);
    assert!(failed[0].contains("assert: no"), "{failed:?}");
    assert_eq!(eval(&inputs), ["1 : Int"]);
}

/// At the prompt, a comptime parameter takes a const's value as it is now, and a const
/// that a copy was made for keeps its value.
#[test]
fn comptime_values_at_the_prompt() {
    let f = "fn f(comptime n: Int) -> Int { n }";
    assert_eq!(
        eval(&[f, "const N = 3", "var N = 10", "f(n: N)"]).last().unwrap(),
        "type error: n is comptime, so each call of f gives it a value known as the program is built: a literal, a const, or a sum of those"
    );
    assert_eq!(eval(&[f, "const N = 3", "const N = 4", "f(n: N)"]), ["4 : Int"]);
    // A failed input leaves the const as it was.
    assert_eq!(
        eval(&[f, "const N = 3", "var N = 10; let bad: Int = \"a\"", "f(n: N)"]),
        ["3 : Int"]
    );
    assert_eq!(
        eval(&[f, "const N = 3", "fn g() -> Int { f(n: N) }", "const N = 5"])
            .last()
            .unwrap(),
        "type error: N would have another value, but g uses it: redefine it too, in the same input"
    );
    assert_eq!(
        eval(&[
            f,
            "const N = 3",
            "fn g() -> Int { f(n: N) }",
            "const N = 5; fn g() -> Int { f(n: N) }",
            "g() + N"
        ]),
        ["10 : Int"]
    );
}

/// A const that a copy has the value of cannot change without its users, however it is
/// worked out; a const that only a plain parameter is given can.
#[test]
fn consts_in_copies_at_the_prompt() {
    let f = "fn f(comptime n: Int) -> Int { n }";
    assert_eq!(
        eval(&[
            f,
            "const N = 1 << 2",
            "fn g() -> Int { f(n: N) }",
            "const N = 1 << 3"
        ])
        .last()
        .unwrap(),
        "type error: N would have another value, but g uses it: redefine it too, in the same input"
    );
    let h = "fn h(comptime k: Int, m: Int) -> Int { k + m }";
    assert_eq!(
        eval(&[
            h,
            "const N = 3",
            "fn g() -> Int { h(k: 1, m: N) }",
            "const N = 5",
            "g()"
        ]),
        ["6 : Int"]
    );
}

/// A function that calls itself with new types has a limit on its copies too.
#[test]
fn copies_for_new_types_end() {
    let source = "fn f<comptime T>(x: T) -> Int { f(x: (x, 1)) + f(x: (1, x)) + f(x: (x, true)) }\nf(1)";
    let found = eval(&[source]);
    assert!(
        found.last().unwrap().contains("would have more than 512 copies"),
        "{found:?}"
    );
}

/// A function with a comptime type parameter has a copy for each type, however many there are.
#[test]
fn copies_for_many_types() {
    let mut source = String::from("fn name_of<comptime T>(_x: T) -> Str { T.name }\nvar all = \"\"\n");
    for i in 0..70 {
        source.push_str(&format!(
            "record R{i} {{ x: Int }}\nall = all + name_of(R{i} {{ x: 1 }})\n"
        ));
    }
    source.push_str("all.byte_len()");
    assert_eq!(eval(&[&source]).last().unwrap(), "200 : Int");
}

/// Work that an input starts goes on in it until it waits, and in the later
/// ones; an input that fails stops all of it.
#[test]
fn started_work_goes_on_from_input_to_input() {
    let work = "var steps = 0\nfn work() -> Int { while steps < 3 { steps += 1; print(\"step {steps}\"); await until is_on; is_on = false }; steps }";
    let mut session = Session::default();
    let mut said = |input: &str| match session.eval(input) {
        Outcome::Done(lines) => lines,
        Outcome::Incomplete => panic!("{input:?} is incomplete"),
    };
    said("var is_on = false");
    said(work);
    assert_eq!(said("let task = start work()"), ["task : Task<Int>", "step 1"]);
    assert_eq!(said("is_on = true"), ["step 2"]);
    assert_eq!(said("task.is_done()"), ["false : Bool"]);
    assert_eq!(said("is_on = true"), ["step 3"]);
    assert_eq!(said("is_on = true"), [""; 0]);
    assert_eq!(said("task.is_done()"), ["true : Bool"]);
    // A new value for the global ends what the old one did, at once.
    said("resource Noisy { name: Str }\nfn Noisy.drop(self) { print(\"{self.name} is out\") }");
    said("fn hold(own it: Noisy) { while it.name != \"\" { await yield_now(); await until false } }");
    said("let held = start hold(Noisy { name: \"x\" })");
    assert_eq!(
        said("let held = start hold(Noisy { name: \"y\" })"),
        ["held : Task<Nil>", "x is out"]
    );
    // One that fails takes the input that started it along, and all that goes on.
    said("fn fails() -> Int { await yield_now(); [1][2] }");
    said("is_on = false\nsteps = 0\nlet other = start work()");
    let failed = said("let bad = start fails()");
    assert!(
        failed.last().unwrap().contains("index 2 is out of range"),
        "{failed:?}"
    );
    assert_eq!(said("bad"), ["type error: bad is not defined"]);
    assert_eq!(said("is_on = true"), [""; 0]);
    assert_eq!(said("steps"), ["1 : Int"]);
    said("let held = start hold(Noisy { name: \"z\" })");
    assert_eq!(said(":reset"), ["z is out", "forgot your definitions"]);
}
