//! Whole programs through a session: parse, check, run, show.

use crate::session::{Outcome, Session};

/// Evaluate each input in one session, for the lines of the last.
fn eval(inputs: &[&str]) -> Vec<String> {
    let mut session = Session::default();
    let mut last = Vec::new();
    for input in inputs {
        match session.eval(input) {
            Outcome::Done(lines) => last = lines,
            Outcome::Incomplete => panic!("{input:?} is incomplete"),
        }
    }
    last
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
    assert_eq!(eval(&["let x = 41", "x += 1", "x"]), ["42 : Int"]);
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
    assert_eq!(one("[1, 2, 3].map(fn(x) { x * 10 })"), "[10, 20, 30] : List<Int>");
    assert_eq!(one("list(0..10).filter(fn(x) { x % 2 == 0 }).sum()"), "20 : Int");
    assert_eq!(
        one("[\"a\", \"b\"].map(fn(s) { s + \"!\" }).reverse()"),
        "[\"b!\", \"a!\"] : List<Str>"
    );
    assert_eq!(one("[1, 2].contains(2)"), "true : Bool");
    assert!(one("[3, 1, 2].sort().map(str).join(\",\")").starts_with("type error: str is built in"));
    assert_eq!(
        one("[3, 1, 2].sort().map(fn(x) { str(x) }).join(\",\")"),
        "\"1,2,3\" : Str"
    );
}

#[test]
fn loops_and_closures() {
    let program = "
        let total = 0
        for i in 0..5 {
            if i == 3 { continue }
            total += i
        }
        let n = 0
        while true {
            n += 1
            if n > 10 { break }
        }
        let adders = []
        for i in 0..3 { adders.push(fn(x: Int) { x + i }) }
        print(total, n, adders.map(fn(f) { f(10) }))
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
            let n = 0
            fn() { n += 1; n }
        }
        let c = counter()
        c(); c()
        c()
    ";
    assert_eq!(eval(&[program]).last().unwrap(), "3 : Int");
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
        one("len(1)"),
        "type error: len: takes a list, string or range, not Int"
    );
    assert_eq!(
        one("let print = 1"),
        "type error: print is built in: pick another name"
    );
    assert_eq!(
        one("let f = print"),
        "type error: print is built in: call it, or pass fn(x) { print(x) } instead"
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
    assert_eq!(one("1.x()"), "type error: no function named x");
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
fn run_time_errors_say_where() {
    assert_eq!(
        one("[1, 2][5]"),
        "error: index 5 is out of range (the length is 2)"
    );
    assert_eq!(one("1 / 0"), "error: division by zero");
    assert_eq!(one("9223372036854775807 + 1"), "error: Int overflow in +");
    assert_eq!(
        one("pop([0].filter(fn(x) { x > 0 }))"),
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
        "error: stopped after 10000000 steps: is there an endless loop?"
    );
    assert_eq!(
        eval(&["let s = \"x\"; while true { s = s + s }"]),
        ["s : Str", "error: strings can be at most 1 MiB"]
    );
    assert_eq!(
        eval(&["let xs = [0]; while true { xs = xs + xs }"]),
        ["xs : List<Int>", "error: lists can hold at most 1048576 items"]
    );
    let lines = eval(&["for i in 0..100000 { print(\"spam\") }"]);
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
        Outcome::Done(vec!["f : fn(Int) -> Int".into()])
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
            .any(|l| l.contains("push(xs, x)"))
    );
    assert_eq!(lines(&mut session, ":defs")[0], "nothing defined yet");
    lines(&mut session, "fn sq(x: Int) -> Int {\n  x * x\n}\nlet n = 3");
    assert_eq!(
        lines(&mut session, ":defs")[..2],
        ["n : Int", "sq : fn(Int) -> Int"]
    );
    assert_eq!(
        lines(&mut session, ":show sq"),
        ["fn sq(x: Int) -> Int {", "  x * x", "}"]
    );
    assert_eq!(lines(&mut session, ":show n"), ["let n: Int = 3"]);
    assert!(lines(&mut session, ":show map")[0].starts_with("fn map<T, U>"));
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
    // An inner block may shadow.
    assert_eq!(
        one("{ let x = 1; let f = fn() { x }; { let x = \"s\" }; f() }"),
        "1 : Int"
    );
}

#[test]
fn types_cannot_grow_without_bound() {
    let mut inputs = vec!["fn d<T>(x: T) -> fn(T, T) -> T { fn(a, b) { x } }", "let v0 = 1"];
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
            "let fs: List<fn() -> Int> = []",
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
            "fn outer<T>(x: T) -> T {\n  fn inner(y: Int) -> Int { y }\n  let z: T = x\n  z\n}",
            "outer(\"a\")"
        ]),
        ["\"a\" : Str"]
    );
}

#[test]
fn big_copies_count_as_many_steps() {
    let lines = eval(&["let xs = list(0..1000000)", "while true { xs + [] }"]);
    assert_eq!(
        lines,
        ["error: stopped after 10000000 steps: is there an endless loop?"]
    );
    // Constant-time built-ins stay cheap on long lists: map pushes 100000
    // times without paying for the list's length each time.
    let lines = eval(&["let s = join(list(0..100000).map(fn(i) { \"x\" }), \"\")"]);
    assert_eq!(lines, ["s : Str"]);
    let lines = eval(&[
        "let s = join(list(0..100000).map(fn(i) { \"x\" }), \"\")",
        "while true { len(s) }",
    ]);
    assert_eq!(
        lines,
        ["error: len: stopped after 10000000 steps: is there an endless loop?"]
    );
}

#[test]
fn shown_values_count_as_output() {
    let lines = eval(&["let xs = list(0..100000)", "xs; xs; xs; xs; xs"]);
    assert_eq!(lines.last().unwrap(), "error: printed more than 64 KiB");
    assert!(lines.iter().map(String::len).sum::<usize>() < 4 * 64 * 1024);
}

#[test]
fn functions_defined_inside_calls_do_not_leak() {
    let mut session = Session::default();
    for input in [
        "let xs = [1]",
        "fn f(v: List<Int>) -> Int { fn g() -> Int { 1 }; let h = fn() { 2 }; g() + h() }",
        "f(xs)",
    ] {
        session.eval(input);
    }
    let Some(crate::value::Value::List(xs)) = session.global("xs") else {
        panic!()
    };
    // The global and this test hold it; the call's scope let go.
    assert_eq!(std::rc::Rc::strong_count(&xs), 2);
    // A function that escapes keeps its scope.
    assert_eq!(
        eval(&[
            "fn counter() -> fn() -> Int { let n = 0; fn up() -> Int { n += 1; n }; up }",
            "let c = counter()",
            "c()",
            "c()"
        ]),
        ["2 : Int"]
    );
}

#[test]
fn ranges_are_not_limited_to_usize() {
    assert_eq!(one("len(0..10000000000)"), "10000000000 : Int");
    assert_eq!(one("(0..10000000000)[5000000000]"), "5000000000 : Int");
    assert_eq!(
        one("len(-9223372036854775807..9223372036854775807)"),
        "9223372036854775807 : Int"
    );
}
