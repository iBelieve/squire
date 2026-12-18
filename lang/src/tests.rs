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
        "type error: len: takes a list, string, Bytes or range, not Int"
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
        eval(&["var s = \"x\"; while true { s = s + s }"]),
        ["s : Str", "error: strings can be at most 1 MiB"]
    );
    assert_eq!(
        eval(&["var xs = [0]; while true { xs = xs + xs }"]),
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
    assert!(lines(&mut session, ":show List.map")[0].starts_with("fn List<T>.map<U>"));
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
            "fn counter() -> fn() -> Int { var n = 0; fn up() -> Int { n += 1; n }; up }",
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
    // A list named by let can still change inside.
    assert_eq!(eval(&["let xs = [1]", "xs.push(2); xs"]), ["[1, 2] : List<Int>"]);
    assert_eq!(eval(&["var n = 1", ":show n"]), ["var n: Int = 1"]);
}

#[test]
fn strings_can_hold_code() {
    assert_eq!(
        eval(&["let name = \"Ada\"", "\"Hi, {name}! {1 + 1} {[1, 2]} {{ok}}\""]),
        ["\"Hi, Ada! 2 [1, 2] {ok}\" : Str"]
    );
    assert_eq!(one(r#""{join(["a", "b"], ", ")}""#), r#""a, b" : Str"#);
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
        ["syntax error: a record's fields do not change: make a new one, like Point { x: ..., ..p }"]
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
        "type error: records and enums are defined at the top level, not inside a block"
    );
}

#[test]
fn enums_and_match() {
    let shape = "enum Shape { Circle(Float), Square(Float), Empty }";
    let area = "fn area(s: Shape) -> Float {\n  match s {\n    Circle(r) => 3.0 * r * r\n    Square(w) => w * w\n    Empty => 0.0\n  }\n}";
    assert_eq!(one(shape), "enum Shape");
    assert_eq!(
        eval(&[shape, area, "[Circle(1.0), Square(2.0), Empty].map(area)"]),
        ["[3.0, 4.0, 0.0] : List<Float>"]
    );
    assert_eq!(
        eval(&[
            shape,
            "fn f(s: Shape) -> Int { match s { Circle(_) => 1, Empty => 0 } }"
        ]),
        ["type error: this match does not cover Square(_): add an arm for it"]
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
        eval(&[shape, "match Circle(1.0) { Circle => 1, _ => 0 }"]),
        ["type error: Circle holds a value: match it with Circle(x), or Circle(_) to ignore it"]
    );
    assert_eq!(
        eval(&[shape, "match Some(1) { Circle(_) => 1, _ => 0 }"]),
        ["type error: Circle is a case of Shape, but this matches a Option<Int>"]
    );
    assert_eq!(
        one("match 1 { One => 1 }"),
        "type error: there is no case named One (in a pattern, a name with a capital letter is a case)"
    );
    assert_eq!(
        eval(&[shape, "enum Other { Circle }"]),
        ["type error: Circle is already a case of Shape: pick another name"]
    );
    assert_eq!(
        eval(&[shape, "let Empty = 1"]),
        ["type error: Empty is a case of Shape: pick another name"]
    );
    assert_eq!(
        one("enum V { a }"),
        "type error: case names start with a capital letter, like A"
    );
    assert_eq!(
        one("enum V { A(Int, Int) }"),
        "syntax error: a case holds one value: give A a record, like A(AInfo)"
    );
    assert_eq!(
        eval(&[shape, "Circle"]),
        ["type error: Circle holds a value: write Circle(x), or pass fn(x) { Circle(x) }"]
    );
    assert_eq!(
        eval(&[shape, "Empty(1)"]),
        ["type error: Empty holds no value: write just Empty"]
    );
}

#[test]
fn option_result_and_the_question_mark() {
    assert_eq!(one("[1, 2, 3].find(fn(x) { x > 1 })"), "Some(2) : Option<Int>");
    assert_eq!(one("[1, 2, 3].get(5).unwrap_or(0)"), "0 : Int");
    let parse = "fn digit(s: Str) -> Result<Int, Str> {\n  match s { \"0\" => Ok(0), \"1\" => Ok(1), _ => Err(\"not a digit: {s}\") }\n}";
    let sum = "fn add(a: Str, b: Str) -> Result<Int, Str> { Ok(digit(a)? + digit(b)?) }";
    assert_eq!(
        eval(&[parse, sum, "add(\"1\", \"1\")"]),
        ["Ok(2) : Result<Int, Str>"]
    );
    assert_eq!(
        eval(&[parse, sum, "add(\"1\", \"x\")"]),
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
        "let book = [Contact { name: \"Ada\", email: Some(\"ada@example.com\") }]",
        "book.push(Contact { name: \"Alan\", email: None })",
        "fn lookup(name: Str) -> Result<Contact, Str> {\n  match book.find(fn(c) { c.name == name }) {\n    Some(c) => Ok(c)\n    None => Err(\"no one named {name}\")\n  }\n}",
        "fn email(name: Str) -> Result<Str, Str> {\n  let c = lookup(name)?\n  match c.email {\n    Some(e) => Ok(e)\n    None => Err(\"{name} has no email\")\n  }\n}",
        "[\"Ada\", \"Alan\", \"Bob\"].map(email)",
    ]);
    assert_eq!(
        lines,
        [
            r#"[Ok("ada@example.com"), Err("Alan has no email"), Err("no one named Bob")] : List<Result<Str, Str>>"#
        ]
    );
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
    let lines = eval(&[node, &chain(200), "a"]);
    assert!(lines[0].contains("Node { ... }"), "{lines:?}");
    // A long chain goes without running out of stack, of records or of
    // cases.
    let mut session = Session::default();
    session.eval(node);
    session.eval(&chain(200_000));
    session.eval("enum Nat { S(Nat), Z }");
    session.eval("fn nat(n: Int) -> Nat { var x = Z; for i in 0..n { x = S(x) }; x }\nlet b = nat(200000)");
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
        one("[\"a\"].sum()"),
        "type error: List.sum works on List<Int>, not List<Str>"
    );
    assert_eq!(
        eval(&[types, "Cat { name: \"Tom\" }.year()"]),
        ["type error: Cat has no method year: fn Cat.year(self) defines one"]
    );
    assert_eq!(
        eval(&[types, "fn f(c: Cat) -> Int { 1 }", "Cat { name: \"Tom\" }.f()"]),
        ["type error: Cat has no method f: f(x) calls the function f"]
    );
    // Code calls what it was checked against: a later method does not
    // take a built-in's place under it.
    assert_eq!(
        eval(&[
            "fn f(xs: List<Int>) -> Int { xs.len() }",
            "fn List<T>.len(self) -> Str { \"x\" }",
            "[f([1]) + 1, [1].len().len()]"
        ]),
        ["[2, 1] : List<Int>"]
    );
    assert_eq!(
        eval(&[
            "fn show<T>(x: T) -> Str { x.str() }",
            "fn Int.str(self) -> Int { 5 }",
            "[show(1), str(1.str())]"
        ]),
        [r#"["1", "5"] : List<Str>"#]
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
        "syntax error: a method's first parameter is self: fn Point.norm(self) -> Int"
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
        "type error: unknown type Nope (the types: Nil, Bool, Int, U8, U16, U32, U64, S8, S16, S32, Float, Str, Bytes, Range, List<T>, Option<T>, Result<T, E>, fn(T) -> U, and records and enums)"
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
        eval(&["fn g() -> Int { var n = 7; let b = u8(n); n + int(b) }", "g()"]),
        ["14 : Int"]
    );
    // Negating an integer whose type is inferred later still needs a sign.
    assert_eq!(
        one("fn h() -> U8 { var a = 1; -a }"),
        "type error: cannot negate a U8: it has no sign"
    );
    assert_eq!(one("fn k() -> S8 { var a = 1; -a }"), "k : fn() -> S8");
    assert_eq!(
        one("int(u64(0xFFFF_FFFF_FFFF_FFFF))"),
        "error: int: 18446744073709551615 does not fit in an Int (-9223372036854775808 to 9223372036854775807)"
    );
    assert_eq!(one("float(s16(-3))"), "-3.0 : Float");
    assert_eq!(one("abs(s8(-5))"), "5 : S8");
    assert_eq!(one("signed(u8(255))"), "-1 : S8");
    assert_eq!(one("unsigned(-1)"), "18446744073709551615 : U64");
    assert_eq!(
        one("signed(-1)"),
        "type error: signed: takes an unsigned integer, not Int"
    );
    assert_eq!(one("wrapping_add(u8(250), 10)"), "4 : U8");
    assert_eq!(one("u8(3).wrapping_sub(4)"), "255 : U8");
    assert_eq!(
        one("u64(0xFFFF_FFFF_FFFF_FFFF).wrapping_mul(0xFFFF_FFFF_FFFF_FFFF)"),
        "1 : U64"
    );
    assert_eq!(one("s8(127).wrapping_add(1)"), "-128 : S8");
    assert_eq!(one("hex(u16(0xab))"), "\"00ab\" : Str");
    assert_eq!(one("hex(255)"), "\"ff\" : Str");
    assert_eq!(one("hex(s8(-1))"), "\"ff\" : Str");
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
    assert_eq!(one("utf8(bytes(\"hé\"))"), "Some(\"hé\") : Option<Str>");
    assert_eq!(one("utf8(bytes([0xff]))"), "None : Option<Str>");
    assert_eq!(
        eval(&["var b = bytes(2)", "b[0] = 0xab", "b[1] += 1", "b"]),
        ["bytes([0xab, 0x01]) : Bytes"]
    );
    assert_eq!(
        eval(&["let b = bytes(2)", "b[1] = 256"]),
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
    assert_eq!(one("bytes([1, 2, 3]).slice(1, 3)"), "bytes([0x02, 0x03]) : Bytes");
    assert_eq!(one("list(bytes([1, 2]))"), "[1, 2] : List<U8>");
    assert_eq!(one("bytes([1, 2]) == bytes([1, 2])"), "true : Bool");
    assert_eq!(one("hex(bytes([0xde, 0xad, 1]))"), "\"dead01\" : Str");
    assert_eq!(
        eval(&[
            "let b = bytes(0)",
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
    // Bytes are shared and can change, like lists.
    assert_eq!(
        eval(&["let a = bytes(1)", "let b = a", "b[0] = 1", "a"]),
        ["bytes([0x01]) : Bytes"]
    );
    assert_eq!(
        eval(&["let a = bytes(1)", "let b = bytes(a)", "b[0] = 1", "a"]),
        ["bytes([0x00]) : Bytes"]
    );
    assert_eq!(one("bytes(-1)"), "error: bytes: cannot make -1 bytes");
}

#[test]
fn numbers_in_bytes() {
    let b = "let b = bytes([0x12, 0x34, 0x56, 0x78, 0x9a, 0xbc, 0xde, 0xf0])";
    assert_eq!(eval(&[b, "b.u16_be(0)"]), ["4660 : U16"]);
    assert_eq!(eval(&[b, "hex(b.u16_le(0))"]), ["\"3412\" : Str"]);
    assert_eq!(eval(&[b, "hex(b.u32_be(4))"]), ["\"9abcdef0\" : Str"]);
    assert_eq!(eval(&[b, "hex(b.u32_le(4))"]), ["\"f0debc9a\" : Str"]);
    assert_eq!(eval(&[b, "hex(b.u64_be(0))"]), ["\"123456789abcdef0\" : Str"]);
    assert_eq!(eval(&[b, "hex(b.u64_le(0))"]), ["\"f0debc9a78563412\" : Str"]);
    assert_eq!(eval(&[b, "signed(b.u16_be(6))"]), ["-8464 : S16"]);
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
            "let b = bytes(17)",
            "b.set_be(0, u16(0x1234))",
            "b.set_le(2, u16(0x1234))",
            "b.set_be(4, u32(0xdeadbeef))",
            "let n = -2",
            "b.set_le(8, n)",
            "b.set_be(16, s8(-1))",
            "hex(b)"
        ]),
        ["\"12343412deadbeeffeffffffffffffffff\" : Str"]
    );
    assert_eq!(
        eval(&["let b = bytes(4)", "b.set_be(0, 1)"]),
        ["type error: set_be: cannot tell how many bytes to write: give the value a type, like u16(x)"]
    );
    assert_eq!(
        eval(&["let b = bytes(4)", "b.set_be(2, u32(1))"]),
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

/// Every line of every input, for exploring.
#[allow(dead_code)]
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
