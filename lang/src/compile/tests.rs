//! The compiler against the interpreter: each test program runs both ways,
//! and must print the same lines and stop with the same error.

use crate::check::Checker;
use crate::interp::Interp;
use crate::package::Source;
use std::sync::{Arc, Mutex};
use wasmtime::{Config, Engine, Linker, Module, Store, Val};

/// What a program printed, a line each, and the error it stopped with.
type Run = (Vec<String>, Option<String>);

fn interpret(source: &str) -> Run {
    let (mut checker, prelude) = Checker::new();
    let program = checker.code(source, 1, None).expect("the program checks");
    let embed = crate::package::Source::from(source).embed();
    let built = crate::comptime::build(&mut checker, &[&prelude.block, &program.block], Some(embed));
    let mut interp = Interp::default();
    if let Err(e) = built {
        return (Vec::new(), Some(format!("type error: {e}")));
    }
    interp.set_constants(checker.built.clone());
    // Strings as long as they can be take more than a REPL's input may.
    interp.max_steps = 1_000_000_000;
    interp.hoist_globals(&prelude.block);
    let error = interp.run_program(&program.block).err();
    (interp.output.take(), error)
}

pub(super) fn engine() -> Engine {
    Engine::new(&config()).expect("an engine")
}

fn config() -> Config {
    let mut config = Config::new();
    config.wasm_gc(true);
    config.wasm_function_references(true);
    config.wasm_exceptions(true);
    config.wasm_multibyte_array_access(true);
    // `use` lines with `for`, or with an interface used twice.
    config.wasm_component_model_implements(true);
    config
}

fn compiled(source: &str) -> Run {
    // A todo() runs (and fails) both ways: only a build in CI refuses it.
    let wasm = match super::build(source, false, false) {
        Ok(wasm) => wasm,
        Err(e) => panic!("compiling failed: {e}\n{source}"),
    };
    if let Err(e) =
        wasmparser::Validator::new_with_features(wasmparser::WasmFeatures::all()).validate_all(&wasm)
    {
        std::fs::write("/tmp/squire-invalid.wasm", &wasm).ok();
        panic!("the compiled module does not validate: {e} (saved as /tmp/squire-invalid.wasm)\n{source}");
    }
    run(&engine(), &wasm)
}

/// Run a compiled program.
fn run(engine: &Engine, wasm: &[u8]) -> Run {
    let module = Module::new(engine, wasm).expect("the module compiles");
    let lines = Arc::new(Mutex::new(Vec::new()));
    let mut linker = Linker::new(engine);
    let out = lines.clone();
    linker
        .func_wrap(
            "squire:console/console@0.1.0",
            "print",
            move |mut caller: wasmtime::Caller<'_, ()>, ptr: i32, len: i32| {
                let memory = caller.get_export("memory").unwrap().into_memory().unwrap();
                let bytes = memory.data(&caller)[ptr as usize..][..len as usize].to_vec();
                let text = String::from_utf8(bytes).expect("UTF-8");
                out.lock().unwrap().extend(text.split('\n').map(String::from));
            },
        )
        .unwrap();
    let mut store = Store::new(engine, ());
    let instance = linker.instantiate(&mut store, &module).expect("it instantiates");
    let run = instance
        .get_typed_func::<(i32, i32), i32>(&mut store, "run")
        .unwrap();
    let error = match run.call(&mut store, (0, 0)) {
        Ok(ptr) => {
            let memory = instance.get_memory(&mut store, "memory").unwrap();
            let data = memory.data(&store);
            let ptr = ptr as usize;
            if data[ptr] == 0 {
                None
            } else {
                let at = u32::from_le_bytes(data[ptr + 4..ptr + 8].try_into().unwrap()) as usize;
                let len = u32::from_le_bytes(data[ptr + 8..ptr + 12].try_into().unwrap()) as usize;
                Some(String::from_utf8(data[at..at + len].to_vec()).unwrap())
            }
        }
        Err(e) => Some(format!("trap: {e:?}")),
    };
    let lines = lines.lock().unwrap().clone();
    (lines, error)
}

/// [`interpret`], with a large stack: the interpreter recurses deeply in debug
/// builds.
pub(crate) fn interpret_deep(source: &str) -> Run {
    let owned = source.to_string();
    let run = std::thread::Builder::new()
        .stack_size(256 << 20)
        .spawn(move || interpret(&owned));
    run.unwrap().join().unwrap()
}

/// Run `source` both ways: they must agree.
#[track_caller]
pub(crate) fn agree(source: &str) -> Run {
    let expected = interpret_deep(source);
    let got = compiled(source);
    assert_eq!(
        got, expected,
        "the compiled program differs from the interpreter:\n{source}"
    );
    got
}

#[test]
fn fib() {
    let (lines, error) = agree(
        "fn fib(n: Int) -> Int { if n < 2 { n } else { fib(n - 1) + fib(n - 2) } }\n\
         print(fib(20))",
    );
    assert_eq!(lines, ["6765"]);
    assert_eq!(error, None);
}

#[test]
fn the_example_on_the_disk() {
    let (lines, error) = agree(include_str!("../../examples/fib.sq"));
    assert_eq!(
        lines,
        [
            "fib(25) = 75025",
            "the first 12: [0, 1, 1, 2, 3, 5, 8, 13, 21, 34, 55, 89]"
        ]
    );
    assert_eq!(error, None);
}

#[test]
fn numbers() {
    agree(
        r#"
print(1 + 2 * 3, 7 / 2, -7 % 3, 7 % -3, -(5))
print(1.5 * 2.0, 0.1 + 0.2, 1.0 / 3.0, 100000000000000000000.0, 0.0000000025, -0.0, 7.5 % 2.0, 1.0 / 0.0, 0.0 / 0.0)
print((-4).abs(), (-2.5).abs(), min(3, 4), max(3, 4), min(2.5, 1.5), max("a", "b"), (2.0).sqrt())
print(int(3.9), int(-3.9), int(" 42 "), float(3), float("2.5"), 1 < 2, 2.0 >= 3.0, "a" < "b")
print(9223372036854775807, -9223372036854775807 - 1)
"#,
    );
}

/// The most operators and calls that the parser lets go on from one value
/// (`MAX_CHAIN` in lang/parser/parser.sq) run both ways, in as many brackets as
/// it lets around them, and one more is an error.
#[test]
fn the_longest_expressions_run() {
    let functions = "fn same(n: Int) -> Int { n }\nfn Int.same(self) -> Int { self }\nfn ok(n: Int) -> Result<Int, Str> { Ok(n) }";
    let program = |first: &str, next: &str, n: usize| {
        let chain = format!("{first}{}", next.repeat(n));
        let nested = format!("{}{chain}{}", "[".repeat(50), "]".repeat(50));
        format!(
            "{functions}\nlet one = 1\nlet yes = true\nlet word = \"a\"\nlet long = {chain}\nlet deep = {nested}\nprint(long)\nprint(deep.len())"
        )
    };
    for (first, next, last, want) in [
        ("one", " + one", 64, "65"),
        ("one", " + (one * one)", 63, "64"),
        ("one", " + same(one)", 63, "64"),
        ("yes", " && yes", 64, "true"),
        ("one == 2", " || one == 2", 63, "false"),
        ("word", " + \"\"", 64, "a"),
        ("one", ".same()", 64, "1"),
        ("{ if yes { one } else { 2 } }", " - one", 64, "-63"),
    ] {
        let (lines, error) = agree(&program(first, next, last));
        assert_eq!(
            (next, &lines[..], error),
            (next, &[want.to_string(), "1".into()][..], None)
        );
        let e = super::build(&program(first, next, last + 1), false, false).expect_err(next);
        assert!(
            e.to_string()
                .contains("more than 64 operators and calls in a row"),
            "{next}: {e}"
        );
    }
}

#[test]
fn overflow_and_division_fail() {
    for program in [
        "print(9223372036854775807 + 1)",
        "print(-9223372036854775807 - 2)",
        "print(4611686018427387904 * 2)",
        "print(1 / 0)",
        "print(5 % 0)",
        "const m = -9223372036854775807 - 1\nprint(m / -1)",
        "const m = -9223372036854775807 - 1\nprint(-m)",
        "const m = -9223372036854775807 - 1\nprint(-1 * m)",
        "const m = -9223372036854775807 - 1\nprint(m * -1)",
        "const m = -9223372036854775807 - 1\nprint(m.abs())",
        "print(int(100000000000000000000.0))",
        "print(int(\"x1\"))",
        "print(float(\"pi\"))",
    ] {
        let (_, error) = agree(program);
        assert!(error.is_some(), "{program} should fail");
    }
}

#[test]
fn strings() {
    agree(
        r#"
const s = "héllo, wörld"
print(s, s.byte_len(), s.char_at(1), s.byte_slice(start: 1, end: 4), s + "!", "{s} has {s.char_len()} characters")
print("a,b,,c".split(","), ["x", "y", "z"].join("-"), list("añb"), str(42) + str(1.5))
print(["quote\"d", "new\nline", "tab\t"], "a" == "a", "a" != "b", "b" > "a")
for c in "hé!" { print(c) }
print("{{braces}}", str(true), str(nil), str([1, 2]))
print(["b", "a", "c"].sort(), min("x", "y"))
"#,
    );
}

#[test]
fn string_errors() {
    for program in [
        "print(\"abc\".byte_at(3))",
        "print(\"abc\".char_at(-1))",
        "print(\"é\".char_at(1))",
        "print(\"é\".byte_slice(start: 0, end: 1))",
        "print(\"é\".char_at_byte(1))",
        "print(\"abc\".substring(start: 2, end: 1))",
        "print(\"abc\".split(\"\"))",
    ] {
        let (_, error) = agree(program);
        assert!(error.is_some(), "{program} should fail");
    }
}

#[test]
fn lists() {
    agree(
        r#"
var xs = [3, 1, 2]
xs.push(5)
print(xs, xs.len(), xs[0], xs.pop(), xs)
xs[1] = 10
xs[2] += 5
print(xs, xs + [7], xs.sort(), xs.slice(start: 1, end: 3), list(0..4), list(xs) == xs)
var ys: List<Float> = []
ys.push(2.5)
ys.push(-1.0)
print(ys.sort(), ys.iter().map(fn(y) { y * 2.0 }).to_list(), [[1], [2, 3]], [true, false], [nil])
var total = 0
for x in xs { total += x }
print(total, xs.iter().sum(), xs.iter().filter(fn(x) { x > 2 }).to_list(), xs.contains(10), xs.reverse())
print(xs.iter().reduce(0, fn(a, b) { a * 10 + b }), xs.iter().find(fn(x) { x > 100 }), xs.get(1), xs.get(9))
const words = ["pear", "fig", "apple"]
print(words.iter().map(fn(w) { w.byte_len() }).to_list(), words.sort(), [1, 2] == [1, 2], [1] != [1, 2])
print((0..10).len(), (2..5)[1], list(5..2))
"#,
    );
}

#[test]
fn list_errors() {
    for program in [
        "print([1, 2][2])",
        "var xs = [1]\nxs[-1] = 3",
        "var xs: List<Int> = []\nprint(xs.pop())",
        "print([1, 2].slice(start: 0, end: 3))",
        "print((0..3)[3])",
        "assert(1 > 2, \"one is not more than two\")",
    ] {
        let (_, error) = agree(program);
        assert!(error.is_some(), "{program} should fail");
    }
}

#[test]
fn control_flow() {
    agree(
        r#"
var i = 0
while true {
    i += 1
    if i % 2 == 0 { continue }
    if i > 7 { break }
    print(i)
}
for n in 0..10 {
    if n == 3 { continue }
    if n == 6 { break }
    print("n", n)
}
fn classify(n: Int) -> Str {
    if n < 0 { return "negative" }
    if n == 0 { "zero" } else if n < 10 { "small" } else { "big" }
}
print(classify(-5), classify(0), classify(5), classify(50))
let x = { let a = 2; let b = 3; a * b }
print(x, if x > 5 && x < 7 { "six" } else { "not six" }, x == 6 || 1 / 0 == 1)
fn find(xs: List<Int>, target: Int) -> Int {
    var i = 0
    for x in xs {
        if x == target { return i }
        i += 1
    }
    -1
}
print(find([5, 6, 7], 7), find([5, 6, 7], 8))
"#,
    );
}

#[test]
fn closures() {
    agree(
        r#"
fn make_counter() -> fn() -> Int {
    var count = 0
    fn() { count += 1; count }
}
let c = make_counter()
c()
c()
print(c(), make_counter()())
fn adder(n: Int) -> fn(Int) -> Int { fn(x) { x + n } }
let add5 = adder(5)
print(add5(1), [1, 2, 3].iter().map(adder(10)).to_list())
fn apply(f: fn(Int) -> Int, x: Int) -> Int { await f(x) }
fn square(x: Int) -> Int { x * x }
print(apply(square, 7), apply(fn(x) { x - 1 }, 7))
var fs = []
for i in 0..3 { fs.push(fn() { i * 100 }) }
print(fs.iter().map(fn(f) { f() }).to_list())
fn outer() -> Int {
    fn even(n: Int) -> Bool { if n == 0 { true } else { odd(n - 1) } }
    fn odd(n: Int) -> Bool { if n == 0 { false } else { even(n - 1) } }
    let base = 7
    fn helper() -> Int { base * 2 }
    if even(10) && odd(7) { helper() } else { 0 }
}
print(outer())
var shared = 1
fn bump() { shared += 1 }
bump()
bump()
print(shared)
"#,
    );
}

#[test]
fn generics() {
    agree(
        r#"
fn first<T>(xs: List<T>) -> T { xs[0] }
fn pair<A, B>(a: A, b: B) -> List<Str> { [str(a), str(b)] }
print(first([1, 2]), first(["a"]), first([[true]]), pair(1, "x"), pair([1.5], nil))
fn twice<T>(f: fn(T) -> T, x: T) -> T { await f(f(x)) }
print(twice(fn(n) { n * 3 }, 2), twice(fn(s) { s + "!" }, "hi"))
fn List<T>.last(self) -> Option<T> { if self.len() > 0 { Some(self[self.len() - 1]) } else { None } }
print([1, 2, 3].last(), ["a"].last(), [0.5].last().unwrap_or(1.0))
const empty: List<Int> = []
print(empty.last(), empty.last().unwrap_or(-1))
"#,
    );
}

#[test]
fn records_and_enums() {
    agree(
        r#"
record Point { x: Int, y: Int }
fn Point.norm(self) -> Int { self.x.abs() + self.y.abs() }
const p = Point { x: 3, y: -4 }
let q = Point { y: 9, ..p }
print(p, q, p.norm(), q.x, p == Point { x: 3, y: -4 }, p == q)
enum Shape { Circle(Float), Square(Float), Empty }
fn area(s: Shape) -> Float {
    match s {
        .Circle(r) => 3.0 * r * r
        .Square(side) => side * side
        .Empty => 0.0
    }
}
const shapes = [Shape.Circle(1.0), .Square(2.0), .Empty]
print(shapes, shapes.iter().map(area).to_list(), Shape.Circle(1.0) == .Circle(1.0), Shape.Empty == .Square(1.0))
record Node { value: Int, next: Option<Node> }
const chain = Node { value: 1, next: Some(Node { value: 2, next: None }) }
print(chain)
fn sum(n: Option<Node>) -> Int {
    match n {
        Some(node) => node.value + sum(node.next)
        None => 0
    }
}
print(sum(Some(chain)))
fn describe(n: Int) -> Str {
    match n {
        0 => "zero"
        1 => "one"
        _ => "many"
    }
}
print(describe(0), describe(1), describe(7))
fn greet(s: Str) -> Str {
    match s {
        "hi" => "hello"
        other => other + "?"
    }
}
print(greet("hi"), greet("yo"))
fn opt(b: Bool) -> Str {
    match Some(b) {
        Some(true) => "yes"
        Some(false) => "no"
        None => "?"
    }
}
print(opt(true), opt(false))
enum Color { Red, Green }
print([Color.Red, Color.Green], Color.Red == .Red, Color.Red != .Green)
"#,
    );
}

#[test]
fn errors_as_values() {
    agree(
        r#"
fn parse(s: Str) -> Result<Int, Str> {
    if s == "" { return Err("empty") }
    Ok(s.byte_len())
}
fn both(a: Str, b: Str) -> Result<Int, Str> {
    let x = parse(a)?
    let y = parse(b)?
    Ok(x + y)
}
print(both(a: "ab", b: "c"), both(a: "", b: "c"), both(a: "a", b: ""))
fn head(xs: List<Int>) -> Option<Int> { if xs.len() > 0 { Some(xs[0]) } else { None } }
fn heads(a: List<Int>, b: List<Int>) -> Option<Int> { Some(head(a)? + head(b)?) }
print(heads(a: [1], b: [2]), heads(a: [], b: [2]))
"#,
    );
}

/// A `let` name that only reads a list is done with after its last use, or as
/// the code leaves its block: the list then changes without a copy. With one
/// each time, this takes hundreds of times as long as without the names.
#[test]
fn a_name_that_only_reads_costs_no_copy() {
    let time = |lets: &str, [xs, b, m]: [&str; 3]| {
        let source = format!(
            "class K {{ var xs: List<Int>, var b: Bytes, var m: Map<Int, Int> }}
fn K.at(self, i: Int) -> Int {{
    {lets}
    for at in 0..3 {{ if {xs}[at] < 0 {{ return at }} }}
    if {b}[i] == 1 {{ return {m}[i] }}
    let (x, y) = ({xs}[i], {m}[i])
    self.xs[i] = x + y
    x
}}
{{
    let k = K {{ xs: (0..100_000).iter().to_list(), b: bytes(100_000), m: Map() }}
    for i in 0..100_000 {{ k.m[i] = 1 }}
    var n = 0
    for i in 0..10_000 {{
        n += k.at(i)
        k.xs[i] += 1
        k.b[i] = 1
        k.m[i] = 2
        n += k.at(i)
    }}
    print(n, k.xs[2_999])
}}"
        );
        let wasm = super::build(&source, false, false).unwrap();
        let engine = engine();
        let start = std::time::Instant::now();
        let ran = run(&engine, &wasm);
        (start.elapsed(), ran)
    };
    let (without, plain) = time("", ["self.xs", "self.b", "self.m"]);
    let (with, named) = time(
        "let xs = self.xs; let b = self.b; let m = self.m",
        ["xs", "b", "m"],
    );
    assert_eq!((&named, &plain.1), (&plain, &None));
    assert!(with < without * 10, "{with:?}, and {without:?} without the names");
}

#[test]
fn globals_and_printing() {
    agree(
        r#"
const name = "Squire"
var count = 0
fn hello() -> Str { count += 1; "Hello, {name}! ({count})" }
print(hello())
print(hello())
print(1..4, [1..2], nil, true, print("inner"))
print()
print("two\nlines")
"#,
    );
}

#[test]
fn closures_capture_what_they_should() {
    agree(
        r#"
fn counters() -> List<fn() -> Int> {
    var n = 0
    let inc = fn() { n += 1; n }
    let get = fn() { n }
    [inc, get]
}
let cs = counters()
cs[0]()
cs[0]()
print(cs[1]())
fn nest(a: Int) -> fn(Int) -> fn(Int) -> Int {
    fn(b) { fn(c) { a * 100 + b * 10 + c } }
}
print(nest(1)(2)(3))
fn param_changes(x: Int) -> Int {
    var y = x
    let f = fn() { y * 2 }
    y = 21
    f()
}
print(param_changes(1))
var log = []
for i in 0..3 {
    var j = i
    log.push(fn() { j += 10; j })
}
print(log.iter().map(fn(f) { f() }).to_list(), log.iter().map(fn(f) { f() }).to_list())
record Op { name: Str, run: fn(Int) -> Int }
let ops = [Op { name: "double", run: fn(x) { x * 2 } }, Op { name: "neg", run: fn(x) { -x } }]
for op in ops {
    let run = op.run
    print(op.name, run(21))
}
fn fact(n: Int) -> Int {
    fn go(k: Int, acc: Int) -> Int { if k <= 1 { acc } else { go(k: k - 1, acc: acc * k) } }
    go(k: n, acc: 1)
}
print(fact(20))
fn shadow() -> Int {
    let x = 1
    let f = fn() { x }
    let g = { let y = 2; fn() { y } }
    f() * 10 + g()
}
print(shadow())
"#,
    );
}

#[test]
fn bit_operators_on_int() {
    agree("const x = 0xf0\nprint(x & 0x3c, x | 1, x ^ 0xff, 1 << 62, -16 >> 2, x >> 4, 7 & 3 == 3)");
    for program in ["print(1 << 64)", "print(1 >> -1)"] {
        let (_, error) = agree(program);
        assert!(error.is_some(), "{program} should fail");
    }
}

#[test]
fn loops_walk_lists_in_place() {
    // Changing the list out of the loop's sight fails as it runs.
    let rows = "class Rows { var items: List<Int> }
fn Rows.set(self, at: Int, x: Int) { self.items[at] = x }
fn Rows.add(self, x: Int) { self.items.push(x) }
fn Rows.drop_last(self) { let _ = self.items.pop() }
let rows = Rows { items: [1, 2, 3] }";
    let (lines, error) = agree(&format!(
        "{rows}\nfor x in rows.items {{ print(x)\nrows.set(at: 2, x: 99) }}"
    ));
    assert_eq!(lines, ["1"]);
    assert!(error.is_some());
    let (_, error) = agree(&format!(
        "{rows}\nfor x in rows.items {{ if x == 2 {{ rows.drop_last() }} }}"
    ));
    assert!(error.is_some());
    // Once the loop ends, it can change again.
    agree(&format!(
        "{rows}\nfor x in rows.items {{ if x == 2 {{ break }} }}\nrows.add(4)\nprint(rows.items)"
    ));
}

#[test]
fn globals_before_their_definition_fail() {
    let (lines, error) =
        agree("print(1)\nprint(f())\nlet y = id(5)\nfn f() -> Int { y }\nfn id(n: Int) -> Int { n }");
    assert_eq!(lines, ["1"]);
    assert!(error.is_some());
    let (_, error) =
        agree("print(f())\nlet ys = [id(1)]\nfn f() -> Int { ys.len() }\nfn id(n: Int) -> Int { n }");
    assert!(error.is_some());
    agree("var n = 1\nfn bump() { n += 1 }\nbump()\nprint(n)");
}

#[test]
fn printing_has_the_interpreters_limits() {
    // Long text is cut at 64 KiB, quickly.
    agree(
        "let s = str(list(0..200000))\nprint(s.byte_len(), s.byte_slice(start: s.byte_len() - 10, end: s.byte_len()))",
    );
    agree(
        "let s = str((0..30000).iter().map(fn(_) { \"ü\" }).to_list())\nprint(s.char_len(), s.substring(start: s.char_len() - 5, end: s.char_len()))",
    );
    // Deep records and cases are cut at depth 100.
    agree(
        "record N { v: Int, next: Option<N> }\nvar n = N { v: 0, next: None }\nfor i in 1..150 { n = N { v: i, next: Some(n) } }\nlet s = str(n)\nprint(s.byte_len(), s.byte_slice(start: s.byte_len() - 40, end: s.byte_len()))",
    );
}

#[test]
fn long_programs_split_main() {
    let program: String = (0..3000)
        .map(|i| format!("print({i}, {i} + 1, \"x\")\n"))
        .collect();
    let (lines, error) = agree(&program);
    assert_eq!(lines.len(), 3000);
    assert_eq!(error, None);
}

#[test]
fn classes_and_static_functions() {
    agree(
        r#"
class Counter {
    let name: Str
    var count: Int
}
fn Counter.new(name: Str) -> Counter { Counter { name, count: 0 } }
fn Counter.bump(self) { self.count += 1 }
let c = Counter.new("clicks")
let d = c
d.bump()
d.count += 10
print(c, c.count, d === c, c === Counter.new("clicks"))
let e = Counter("b")
e.bump()
print(e)
let inc = fn() { c.count *= 2 }
inc()
let cs = [c, Counter { count: 5, ..c }]
cs[1].count -= 1
print(c.count, cs[0].count, cs[1].count, cs)
class Node { value: Int, var next: Option<Node> }
let n = Node { value: 1, next: None }
n.next = Some(n)
print(n.next.unwrap_or(n).value)
print(n)
print([n])
record Pair { a: Int, b: Int }
fn Pair.swap(self) -> Pair { Pair { a: self.b, b: self.a } }
fn Pair.origin() -> Pair { Pair { a: 0, b: 0 } }
print(Pair.origin(), Pair { a: 1, b: 2 }.swap())
"#,
    );
}

#[test]
fn traits() {
    agree(
        r##"
trait Show {
  fn show(self) -> Str
  fn loud(self) -> Str { self.show() + "!" }
}
record Point { x: Int, y: Int }
impl Show for Point {
  fn show(self) -> Str { "({self.x}, {self.y})" }
}
impl Show for Int { fn show(self) -> Str { str(self) } }
impl<T: Show> Show for List<T> {
  fn show(self) -> Str { "[" + self.iter().map(fn(x) { x.show() }).to_list().join(", ") + "]" }
}
print(Point { x: 1, y: 2 }.show(), Point { x: 1, y: 2 }.loud(), 3.loud())
print([[1, 2], [3]].loud())
class Counter { var n: Int }
impl Show for Counter { fn show(self) -> Str { "#{self.n}" } }
fn all<T: Show>(xs: List<T>) -> Str { xs.iter().map(fn(x) { x.loud() }).to_list().join(" ") }
let c = Counter { n: 1 }
c.n += 1
print(all([c, Counter { n: 5 }]), all([1, 2]), all([[Point { x: 0, y: 0 }]]))
trait Same {
  fn eq(self, other: Self) -> Bool
  fn ne(self, other: Self) -> Bool { !self.eq(other) }
}
enum Color { Red, Green }
impl Same for Color { fn eq(self, other: Self) -> Bool { str(self) == str(other) } }
print([Color.Red.eq(.Red), Color.Red.ne(.Red), Color.Red.ne(.Green)])
trait Each { fn each<U>(self, f: fn(Int) -> U) -> List<U> }
impl Each for Range {
  fn each<U>(self, f: fn(Int) -> U) -> List<U> {
    var out = []
    for i in self { out.push(await f(i)) }
    out
  }
}
fn strs<T: Each>(x: T) -> List<Str> { x.each(fn(i) { str(i) }) }
print((0..3).each(fn(i) { i * 2 }), strs(1..3))
enum Shape { Dot, Line(Int) }
impl Show for Shape { fn show(self) -> Str { match self { .Dot => ".", .Line(n) => str(n) } } }
impl<T: Show> Show for Option<T> { fn show(self) -> Str { match self { Some(x) => x.show(), None => "none" } } }
print(all([Some(Shape.Line(3)), Some(.Dot), None]))
"##,
    );
}

#[test]
fn bigger_programs() {
    agree(
        r#"
// Primes by sieve.
fn primes(n: Int) -> List<Int> {
    var sieve = []
    for _ in 0..n { sieve.push(true) }
    var out = []
    for i in 2..n {
        if sieve[i] {
            out.push(i)
            var j = i * i
            while j < n {
                sieve[j] = false
                j += i
            }
        }
    }
    out
}
let ps = primes(2000)
print(ps.len(), ps[ps.len() - 1], ps.slice(start: 0, end: 10))

// Words.
const text = "the quick brown fox jumps over the lazy dog the end"
var counts: List<Str> = []
for w in text.split(" ").sort() {
    if !counts.contains(w) { counts.push(w) }
}
print(counts, counts.len())

// A binary tree.
enum Tree { Leaf, Node(Branch) }
record Branch { left: Tree, value: Int, right: Tree }
fn with(t: Tree, v: Int) -> Tree {
    match t {
        .Leaf => .Node(Branch { left: .Leaf, value: v, right: .Leaf })
        .Node(b) => if v < b.value {
            .Node(Branch { left: with(b.left, v), ..b })
        } else {
            .Node(Branch { right: with(b.right, v), ..b })
        }
    }
}
fn walk(t: Tree) -> List<Int> {
    match t {
        .Leaf => []
        .Node(b) => walk(b.left) + [b.value] + walk(b.right)
    }
}
var tree = Tree.Leaf
for v in [50, 30, 70, 20, 40, 60, 80, 35] { tree = with(tree, v) }
print(walk(tree))
print(with(.Leaf, 1))

// Floats.
var x = 1.0
for _ in 0..20 { x = x * 1.5 + 0.25 }
print(x, x.sqrt(), float(int(x)), x / 3.0, [2.5, -0.0, 0.0, -1.5].sort())
"#,
    );
}

#[test]
fn deep_recursion_and_big_lists() {
    agree(
        r#"
fn depth(n: Int) -> Int { if n == 0 { 0 } else { 1 + depth(n - 1) } }
print(depth(150))
var xs = []
for i in 0..100000 { xs.push(i * 7 % 1000) }
let sorted = xs.sort()
print(xs.len(), sorted[0], sorted[99999], xs.iter().sum())
var s = ""
for i in 0..300 { s = s + str(i % 10) }
print(s.byte_len(), s.byte_slice(start: 290, end: 300))
"#,
    );
}

/// Every text in a program is made by one function, from one data segment
/// that holds each distinct text once.
#[test]
fn texts_share_one_function_and_one_segment() {
    use wasmparser::{Operator, Parser, Payload};
    let program = "print(\"first text\", \"second text\")\nprint(\"first text\", \"\", \"ü\")";
    agree(program);
    let wasm = super::module(program).expect("it compiles");
    let mut segments = Vec::new();
    let mut made_from = Vec::new();
    for payload in Parser::new(0).parse_all(&wasm) {
        match payload.expect("the module parses") {
            Payload::DataSection(datas) => segments.extend(
                datas
                    .into_iter()
                    .map(|d| d.expect("a data segment").data.to_vec()),
            ),
            Payload::CodeSectionEntry(body) => {
                for op in body.get_operators_reader().expect("a body") {
                    if let Operator::ArrayNewData { array_data_index, .. } = op.expect("an instruction") {
                        made_from.push(array_data_index);
                    }
                }
            }
            _ => {}
        }
    }
    // `print` puts a space between its arguments: a text of its own.
    let mine = super::rt::count::datas;
    assert_eq!(segments.len() as u32, mine + 1);
    assert_eq!(
        String::from_utf8_lossy(&segments[mine as usize]),
        "first textsecond text ü"
    );
    assert_eq!(made_from.iter().filter(|&&data| data >= mine).count(), 1);
}

/// The functions `wasm` defines that nothing it exports can reach.
fn unreached(wasm: &[u8]) -> Vec<u32> {
    use wasmparser::{ExternalKind, Operator, Parser, Payload, TypeRef};
    let mut imported = 0;
    let mut work = Vec::new();
    let mut uses = Vec::new();
    let named = |op: Operator| match op {
        Operator::Call { function_index }
        | Operator::ReturnCall { function_index }
        | Operator::RefFunc { function_index } => Some(function_index),
        _ => None,
    };
    for payload in Parser::new(0).parse_all(wasm) {
        match payload.expect("the module parses") {
            Payload::ImportSection(imports) => {
                let is_func = |i: wasmparser::Import| matches!(i.ty, TypeRef::Func(_));
                imported = imports
                    .into_imports()
                    .filter(|i| is_func(i.clone().unwrap()))
                    .count();
            }
            Payload::GlobalSection(globals) => {
                for global in globals {
                    let init = global.unwrap().init_expr.get_operators_reader();
                    work.extend(init.into_iter().filter_map(|op| named(op.unwrap())));
                }
            }
            Payload::ExportSection(exports) => {
                let exports = exports.into_iter().map(|e| e.unwrap());
                work.extend(exports.filter(|e| e.kind == ExternalKind::Func).map(|e| e.index));
            }
            Payload::CodeSectionEntry(body) => {
                let ops = body.get_operators_reader().unwrap().into_iter();
                uses.push(ops.filter_map(|op| named(op.unwrap())).collect::<Vec<_>>());
            }
            _ => {}
        }
    }
    let mut reached = std::collections::HashSet::new();
    while let Some(func) = work.pop() {
        if reached.insert(func) && func as usize >= imported {
            work.extend(&uses[func as usize - imported]);
        }
    }
    let defined = imported as u32..(imported + uses.len()) as u32;
    defined.filter(|func| !reached.contains(func)).collect()
}

/// A program carries only the runtime it uses: printing a string needs no
/// float printer or parser, and leaves nothing in their place. (What every
/// program has is mostly the allocator the host hands its arguments over
/// with, the runtime's types, and names.)
#[test]
fn programs_carry_only_the_runtime_they_use() {
    let hello = super::component("print(\"hello\")").expect("it compiles");
    assert!(hello.len() < 5760, "hello is {} bytes", hello.len());
    let floats = super::component("print(float(\"1.5\") * 2.0)").expect("it compiles");
    assert!(
        floats.len() > hello.len() + 4096,
        "hello is {} bytes, printing a float {}",
        hello.len(),
        floats.len()
    );
    // The first case of each test program.
    for (path, cases) in programs() {
        let wasm = super::build(&cases[0], false, false).expect("it compiles");
        assert!(unreached(&wasm).is_empty(), "{path:?}");
    }
}

#[test]
fn programs_are_components_in_the_app_world() {
    use wasmtime::component::{Component, Linker as ComponentLinker};
    let wasm = super::component("print(\"hi\", 6 * 7)\nassert(false, \"stop\")").expect("it compiles");
    let mut config = Config::new();
    config.wasm_gc(true);
    config.wasm_function_references(true);
    config.wasm_exceptions(true);
    config.wasm_multibyte_array_access(true);
    config.wasm_component_model_async(true);
    let engine = Engine::new(&config).unwrap();
    let component = Component::new(&engine, &wasm).expect("the component compiles");
    let mut linker = ComponentLinker::<Vec<String>>::new(&engine);
    linker
        .instance("squire:console/console@0.1.0")
        .unwrap()
        .func_wrap("print", |mut store, (line,): (String,)| {
            store.data_mut().push(line);
            Ok(())
        })
        .unwrap();
    let mut store = Store::new(&engine, Vec::new());
    let instance = linker
        .instantiate(&mut store, &component)
        .expect("it instantiates");
    let run = instance
        .get_typed_func::<(Vec<String>,), (Result<(), String>,)>(&mut store, "run")
        .unwrap();
    // Its WIT says async: called like the kernel calls it.
    let (result,) = ready_with(
        &Wakers::default(),
        run.call_async(&mut store, (vec!["prog".into()],)),
    )
    .expect("run returns");
    assert_eq!(result, Err("assert: stop".to_string()));
    assert_eq!(store.data(), &["hi 42"]);
}

// The shared test programs, `lang/programs`: each runs through the
// interpreter and the compiler, which must agree with each other and with
// the expected output, and together they must cover the language.

/// The cases of each test program: a file holds several, between lines
/// of `---`, each run on its own.
fn programs() -> Vec<(std::path::PathBuf, Vec<String>)> {
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("programs");
    let mut files: Vec<_> = std::fs::read_dir(&dir)
        .expect("lang/programs")
        .map(|entry| entry.expect("a directory entry").path())
        .filter(|path| path.extension().is_some_and(|e| e == "sq"))
        // SQUIRE_PROGRAMS=name runs only name.sq (while working on it).
        .filter(|path| match std::env::var("SQUIRE_PROGRAMS") {
            Ok(only) => path.file_stem().is_some_and(|stem| stem == &*only),
            Err(_) => true,
        })
        .collect();
    files.sort();
    files
        .into_iter()
        .map(|path| {
            let text = std::fs::read_to_string(&path).expect("a test program");
            (path, split_cases(&text))
        })
        .collect()
}

fn split_cases(text: &str) -> Vec<String> {
    let mut cases = vec![String::new()];
    for line in text.lines() {
        if line == "---" {
            cases.push(String::new());
        } else {
            let case = cases.last_mut().expect("a case");
            case.push_str(line);
            case.push('\n');
        }
    }
    cases
}

/// A run as its `.out` file shows it: the lines printed, then the error
/// it stopped with, if any.
fn out_text(run: &Run) -> String {
    let mut text = String::new();
    for line in &run.0 {
        text.push_str(line);
        text.push('\n');
    }
    if let Some(error) = &run.1 {
        text.push_str(&format!("error: {error}\n"));
    }
    text
}

/// Programs made for browsers do the same, but that an error is a trap.
#[test]
fn plain_programs_run_the_same() {
    let mut config = config();
    config.wasm_multibyte_array_access(false);
    config.wasm_exceptions(false);
    let engine = Engine::new(&config).expect("an engine");
    let wide = ["building.sq", "bytes.sq", "integers.sq", "strings.sq"];
    for (path, cases) in programs()
        .iter()
        .filter(|(path, _)| wide.iter().any(|w| path.ends_with(w)))
    {
        for case in cases {
            let wasm = super::build(case, false, false).expect("it compiles");
            let plain = super::plain::plain(&wasm).expect("it has a plain version");
            let ((lines, error), (expected, stops)) = (run(&engine, &plain), compiled(case));
            assert_eq!(lines, expected, "{path:?}\n{case}");
            assert_eq!(error.is_some(), stops.is_some(), "{path:?}\n{case}");
        }
    }
}

/// Each test program's cases, run both ways, against its `.out` file
/// (`SQUIRE_BLESS=1` writes the interpreter's output there instead).
#[test]
fn programs_run_the_same_both_ways() {
    let bless = std::env::var_os("SQUIRE_BLESS").is_some();
    let jobs: Vec<(usize, usize, String)> = programs()
        .iter()
        .enumerate()
        .flat_map(|(f, (_, cases))| {
            cases
                .iter()
                .enumerate()
                .map(move |(i, case)| (f, i, case.clone()))
        })
        .collect();
    let files = programs();
    // The cases in parallel: compiling each is slow in debug builds.
    let next = std::sync::atomic::AtomicUsize::new(0);
    let results = Mutex::new(vec![None; jobs.len()]);
    let threads = std::thread::available_parallelism().map_or(4, |n| n.get()).min(8);
    std::thread::scope(|scope| {
        for _ in 0..threads {
            scope.spawn(|| {
                loop {
                    let n = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    let Some((_, _, case)) = jobs.get(n) else { break };
                    let owned = case.clone();
                    let interpreted = std::thread::Builder::new()
                        .stack_size(256 << 20)
                        .spawn(move || interpret(&owned))
                        .unwrap()
                        .join()
                        .unwrap();
                    let got = compiled(case);
                    results.lock().unwrap()[n] = Some((interpreted, got));
                }
            });
        }
    });
    let results = results.into_inner().unwrap();
    let mut failures = Vec::new();
    for (f, (path, cases)) in files.iter().enumerate() {
        let name = path.file_name().unwrap().to_string_lossy();
        let mut outs = Vec::new();
        for (i, case) in cases.iter().enumerate() {
            let n = jobs.iter().position(|(jf, ji, _)| *jf == f && *ji == i).unwrap();
            let (interpreted, got) = results[n].clone().expect("every case ran");
            if got != interpreted {
                failures.push(format!(
                    "{name}, case {}: the compiler printed\n{}the interpreter\n{}\n{case}",
                    i + 1,
                    out_text(&got),
                    out_text(&interpreted)
                ));
            }
            outs.push(out_text(&interpreted));
        }
        let out_path = path.with_extension("out");
        let text = outs.join("---\n");
        if bless {
            std::fs::write(&out_path, &text).unwrap();
            continue;
        }
        let expected = std::fs::read_to_string(&out_path).unwrap_or_default();
        if expected != text {
            let expected = split_cases(&expected);
            for (i, (got, case)) in outs.iter().zip(cases).enumerate() {
                if expected.get(i) != Some(got) {
                    failures.push(format!(
                        "{name}, case {}: expected\n{}got\n{got}\n{case}",
                        i + 1,
                        expected.get(i).map_or("(nothing)\n", |s| s)
                    ));
                }
            }
        }
    }
    assert!(
        failures.is_empty(),
        "{} failures (SQUIRE_BLESS=1 updates the .out files):\n\n{}",
        failures.len(),
        failures.join("\n\n")
    );
}

/// What the interpreter has no memory for: its lists take 16 bytes an item.
#[test]
fn lists_hold_so_much_and_no_more() {
    let full = "var xs = [false].repeat(268435456)\nprint(xs.len())\n";
    for (code, error) in [
        (
            "xs.push(true)",
            "push: lists and strings can hold at most 268435456 items",
        ),
        (
            "xs.insert(5, true)",
            "insert: lists and strings can hold at most 268435456 items",
        ),
        (
            "print((xs + [true]).len())",
            "lists can hold at most 268435456 items",
        ),
    ] {
        let run = compiled(&format!("{full}{code}"));
        assert_eq!(run, (vec!["268435456".into()], Some(error.into())), "{code}");
    }
}

/// Keys picked to have one hash, so many that a Map would take minutes if
/// each search went through them all.
#[test]
fn colliding_keys_do_not_make_a_map_slow() {
    let (lines, error) = compiled(
        "fn key(i: Int) -> (Int, Int) { (i, i.hash() ^ 5) }
        var m = Map()
        for i in 0..100000 { m[key(i)] = i }
        var total = 0
        for i in 0..100000 { total += m[key(i)] }
        print(m.len(), total, m.contains_key((1, 1)))",
    );
    assert_eq!((lines, error), (vec!["100000 4999950000 false".into()], None));
}

/// What the language has that coverage counts, but the compiler does not
/// compile yet, so the test programs cannot cover it.
const NOT_YET: &[&str] = &[];

/// The test programs together use every form of syntax, and every
/// operator and built-in on every kind of type the checker lets it take
/// (see `coverage`).
#[test]
fn programs_cover_the_language() {
    use super::coverage;
    use crate::types::{Ty, Width};
    let mut uses = coverage::Uses::default();
    for (path, cases) in programs() {
        for (i, case) in cases.iter().enumerate() {
            let (mut checker, prelude) = Checker::new();
            match checker.code(case, 1, None) {
                Ok(checked) => uses.program(&checker, &[&prelude.block, &checked.block]),
                Err(e) => panic!("{}, case {}: {}\n{case}", path.display(), i + 1, e.message()),
            }
        }
    }
    let seen = uses.seen;

    // What there is to cover: syntax and literals...
    let mut wanted: std::collections::BTreeSet<String> =
        coverage::FORMS.iter().map(|f| f.to_string()).collect();
    for width in Width::ALL {
        wanted.insert(format!("integer {}", width.name()));
    }
    for (name, _) in crate::builtins::PLACE_FORMS {
        wanted.insert(format!("call {name} var"));
        wanted.insert(format!("call {name} field"));
        wanted.insert(format!("call {name} item"));
    }
    // ...and each operator, indexing, loop and integer pattern on each
    // kind of type the checker takes, trying one of each.
    let (mut checker, _) = Checker::new();
    let defs = "record Rec { a: Int }\nenum Shape { Dot, Box(Int) }\nclass Counter { var n: Int }\nresource Res { n: Int }";
    checker.code(defs, 1, None).unwrap();
    let mut samples = vec![
        Ty::Nil,
        Ty::Bool,
        Ty::Int,
        Ty::Float,
        Ty::Char,
        Ty::Str,
        Ty::Bytes,
        Ty::U8x16,
        Ty::Mask16,
        Ty::Range,
    ];
    samples.extend(
        Width::ALL
            .iter()
            .filter(|w| **w != Width::S64)
            .map(|w| Ty::Sized(*w)),
    );
    for item in [
        Ty::Int,
        Ty::Sized(Width::U8),
        Ty::Sized(Width::U64),
        Ty::Float,
        Ty::Char,
        Ty::Str,
        Ty::named("Rec", vec![]),
    ] {
        samples.push(Ty::list(item));
    }
    for name in ["Rec", "Shape", "Counter", "Res"] {
        samples.push(Ty::named(name, vec![]));
    }
    samples.push(Ty::option(Ty::Int));
    samples.push(Ty::result(Ty::Int, Ty::Str));
    samples.push(Ty::func(vec![Ty::Int], Ty::Int));
    samples.push(Ty::tuple(vec![Ty::Int, Ty::Str]));
    for of in [
        Ty::Bool,
        Ty::Bytes,
        Ty::Int,
        Ty::Sized(Width::U8),
        Ty::Sized(Width::U32),
        Ty::Sized(Width::U64),
    ] {
        samples.push(Ty::Secret(of.into()));
    }
    let kind = |c: &Checker, ty: &Ty| coverage::kind(c, ty);
    let probe = |checker: &mut Checker, source: String| match checker.code(&source, 1, None) {
        Ok(_) => true,
        Err(e) if e.problems[0].is_syntax => panic!("{source}: {}", e.message()),
        Err(_) => false,
    };
    use crate::ast::BinOp::*;
    for l in &samples {
        for op in [
            Add, Sub, Mul, Div, Rem, Eq, Ne, Lt, Le, Gt, Ge, BitAnd, BitOr, BitXor, Shl, Shr,
        ] {
            for r in &samples {
                if (r != l && !matches!(op, Shl | Shr)) || (r.width().is_none() && matches!(op, Shl | Shr)) {
                    continue;
                }
                if probe(
                    &mut checker,
                    format!("fn probe(a: {l}, b: {r}) {{ let x = a {op} b }}"),
                ) {
                    wanted.insert(format!("binary {op} {} {}", kind(&checker, l), kind(&checker, r)));
                }
            }
        }
        for op in ["-", "!"] {
            if probe(&mut checker, format!("fn probe(a: {l}) {{ let x = {op}a }}")) {
                wanted.insert(format!("unary {op} {}", kind(&checker, l)));
            }
        }
        let k = kind(&checker, l);
        for (key, source) in [
            ("index", format!("fn probe(a: {l}) {{ let x = a[0] }}")),
            ("index=", format!("fn probe(a: {l}) {{ a[0] = a[0] }}")),
            (
                "for",
                format!("fn probe(a: {l}) {{ for x in a {{ let y = 1 }} }}"),
            ),
            (
                "pattern integer",
                format!("fn probe(a: {l}) {{ let x = match a {{ 1 => 0, _ => 1 }} }}"),
            ),
        ] {
            if probe(&mut checker, source) {
                wanted.insert(format!("{key} {k}"));
            }
        }
    }
    // A Map orders keys (`__key_order`), of any type that has a hash.
    for ty in &samples {
        if probe(&mut checker, format!("fn probe(a: {ty}) {{ let x = a.hash() }}")) {
            wanted.insert(format!("compare {}", kind(&checker, ty)));
        }
    }
    // ...and each built-in, by the kinds each argument can be when a todo() is the
    // others (a built-in taking any number of anything, like print, for one argument).
    for builtin in crate::builtins::BUILTINS {
        let name = builtin.name;
        // Those of its arguments that a call has to name, as its doc does.
        let form = builtin.doc.split(')').next().unwrap_or_default();
        let named = form.split_once('(').map_or("", |(_, args)| args);
        let labels: Vec<Option<&str>> = (named.split(", ").map(|arg| arg.split_once(": ")))
            .map(|named| named.map(|(label, _)| label).filter(|_| builtin.method))
            .collect();
        // `args` as the built-in's: a type's value, or a todo().
        let takes = |checker: &mut Checker, args: &[Option<&Ty>]| {
            let mut params = Vec::new();
            let mut values = Vec::new();
            for (i, arg) in args.iter().enumerate() {
                let value = match arg {
                    Some(ty) => {
                        params.push(format!("own a{i}: {ty}"));
                        format!("a{i}")
                    }
                    None => "todo()".to_string(),
                };
                let on = usize::from(builtin.method);
                match i.checked_sub(on).and_then(|i| *labels.get(i)?) {
                    Some(label) => values.push(format!("{label}: {value}")),
                    None => values.push(value),
                }
            }
            let call = match values.split_first() {
                Some((_, rest)) if builtin.method => format!("on.{name}({})", rest.join(", ")),
                _ => format!("{name}({})", values.join(", ")),
            };
            let mut fits = |body: String| {
                let probe_of = |body: &str| format!("fn probe({}) {{ {body} }}", params.join(", "));
                probe(checker, probe_of(&body))
                    || probe(checker, probe_of(&body.replace("_x = ", "_x = await ")))
            };
            // The built-in may change what it is called on.
            match builtin.method {
                true => {
                    fits(format!("let on = a0; let _x = {call}"))
                        || fits(format!("var on = a0; let _x = {call}; let _on = on"))
                }
                false => fits(format!("let _x = {call}")),
            }
        };
        let any = [Some(&Ty::Int); 3];
        let variadic = !builtin.method && takes(&mut checker, &[]) && takes(&mut checker, &any);
        let most = if variadic { 1 } else { 3 };
        if !builtin.method && takes(&mut checker, &[]) {
            wanted.insert(format!("call {name}/0"));
        }
        for n in 1..=most {
            for on in &samples {
                let mut args = vec![None; n];
                args[0] = Some(on);
                if !takes(&mut checker, &args) {
                    continue;
                }
                wanted.insert(format!("call {name}/{n}"));
                wanted.insert(format!("call {name}/{n} 0 {}", kind(&checker, on)));
                for i in 1..n {
                    for ty in &samples {
                        args[i] = Some(ty);
                        if takes(&mut checker, &args) {
                            wanted.insert(format!("call {name}/{n} {i} {}", kind(&checker, ty)));
                        }
                    }
                    args[i] = None;
                }
            }
        }
    }
    let missing: Vec<&String> = wanted
        .iter()
        .filter(|w| !seen.contains(*w) && !NOT_YET.iter().any(|n| w.contains(n)))
        .collect();
    assert!(
        missing.is_empty(),
        "the test programs in lang/programs do not cover {} things the language has:\n{}",
        missing.len(),
        missing
            .iter()
            .map(|m| format!("  {m}"))
            .collect::<Vec<_>>()
            .join("\n")
    );
}

#[test]
fn a_file_that_names_a_world_is_not_a_program() {
    let err = super::module("// A spinner.\nworld squire:console/app\n\nfn run() -> Int { 1 }")
        .err()
        .unwrap();
    assert!(
        err.starts_with("this file is a component of the world squire:console/app:"),
        "{err}"
    );
    let err = super::module("use squire:todo/Todos\n\nTodos.all()")
        .err()
        .unwrap();
    assert!(err.starts_with("this file uses interfaces"), "{err}");
}

// Files of a world (`crate::module`): interpreted, by `Module` with the
// canonical ABI of `crate::abi`, and compiled to a component (`super::world_module`), they must
// print the same and give the same results. `lang/worlds/abi.sq` passes
// every WIT type both ways.

/// An argument for an export: the same value for both.
#[derive(Clone, Debug)]
enum Arg {
    Bool(bool),
    S8(i8),
    S32(i32),
    U8(u8),
    U32(u32),
    F32(f32),
    F64(f64),
    Char(char),
    Str(&'static str),
    /// A `list<string>`.
    Strs(Vec<&'static str>),
    /// `option`: none or some.
    Opt(Option<Box<Arg>>),
    /// A WIT `enum`'s case.
    Enum(&'static str),
    /// A WIT `variant`'s case.
    Case(&'static str, Option<Box<Arg>>),
    Tuple(Vec<Arg>),
    /// What an earlier call returned.
    Prev(usize),
    /// One of the calls of a [`TOGETHER`] step.
    Call(&'static str, Vec<Arg>),
}

/// The step that makes calls that overlap: each starts, in order, before
/// any that waits goes on.
const TOGETHER: &str = "together";

/// The calls a step makes.
fn calls<'a>(name: &'static str, args: &'a [Arg]) -> Vec<(&'static str, &'a [Arg])> {
    match name {
        TOGETHER => {
            let mut calls = Vec::new();
            for arg in args {
                let Arg::Call(name, args) = arg else {
                    panic!("{arg:?} is no call");
                };
                calls.push((*name, &args[..]));
            }
            calls
        }
        name => vec![(name, args)],
    }
}

impl Arg {
    fn value(&self, results: &[crate::value::Value]) -> crate::value::Value {
        use crate::types::Width;
        use crate::value::{Held, Value};
        match self {
            Arg::Bool(b) => Value::Bool(*b),
            Arg::S8(n) => Value::of_bits(Width::S8, *n as u8 as u64),
            Arg::S32(n) => Value::of_bits(Width::S32, *n as u32 as u64),
            Arg::U8(n) => Value::of_bits(Width::U8, (*n).into()),
            Arg::U32(n) => Value::of_bits(Width::U32, (*n).into()),
            Arg::F32(x) => Value::Float((*x).into()),
            Arg::F64(x) => Value::Float(*x),
            Arg::Char(c) => Value::Char(*c),
            Arg::Str(s) => Value::str(s),
            Arg::Strs(xs) => Value::list(xs.iter().map(|s| Value::str(s)).collect()),
            Arg::Tuple(parts) => Value::tuple(parts.iter().map(|a| a.value(results)).collect()),
            Arg::Opt(None) => Value::Case("Option.None".into(), None),
            Arg::Opt(Some(a)) => Value::Case("Option.Some".into(), Some(Held::new(a.value(results)))),
            // (The world gives the calls one of each.)
            Arg::Enum(name) => Value::Case(format!("Color.{}", crate::module::type_name(name)).into(), None),
            Arg::Case(name, held) => Value::Case(
                format!("Shape.{}", crate::module::type_name(name)).into(),
                held.as_ref().map(|a| Held::new(a.value(results))),
            ),
            Arg::Prev(i) => results[*i].clone(),
            Arg::Call(..) => panic!("a call is no argument"),
        }
    }

    fn val(&self, results: &[wasmtime::component::Val]) -> wasmtime::component::Val {
        use wasmtime::component::Val;
        match self {
            Arg::Bool(b) => Val::Bool(*b),
            Arg::S8(n) => Val::S8(*n),
            Arg::S32(n) => Val::S32(*n),
            Arg::U8(n) => Val::U8(*n),
            Arg::U32(n) => Val::U32(*n),
            Arg::F32(x) => Val::Float32(*x),
            Arg::F64(x) => Val::Float64(*x),
            Arg::Char(c) => Val::Char(*c),
            Arg::Str(s) => Val::String(s.to_string()),
            Arg::Strs(xs) => Val::List(xs.iter().map(|s| Val::String(s.to_string())).collect()),
            Arg::Tuple(parts) => Val::Tuple(parts.iter().map(|a| a.val(results)).collect()),
            Arg::Opt(a) => Val::Option(a.as_ref().map(|a| Box::new(a.val(results)))),
            Arg::Enum(name) => Val::Enum(name.to_string()),
            Arg::Case(name, held) => {
                Val::Variant(name.to_string(), held.as_ref().map(|a| Box::new(a.val(results))))
            }
            Arg::Prev(i) => results[*i].clone(),
            Arg::Call(..) => panic!("a call is no argument"),
        }
    }
}

/// A call of the export of this (WIT) name with these arguments.
type Step = (&'static str, Vec<Arg>);

/// Memory for lowering values in the interpreter's harness: it checks,
/// as a component boundary would, that a value fits its WIT type.
#[derive(Default)]
struct Scratch(Vec<u8>);

impl crate::abi::Memory for Scratch {
    fn read(&self, ptr: u32, out: &mut [u8]) -> Result<(), String> {
        out.copy_from_slice(&self.0[ptr as usize..ptr as usize + out.len()]);
        Ok(())
    }
    fn write(&mut self, ptr: u32, data: &[u8]) -> Result<(), String> {
        self.0[ptr as usize..ptr as usize + data.len()].copy_from_slice(data);
        Ok(())
    }
    fn alloc(&mut self, size: u32, align: u32) -> Result<u32, String> {
        let ptr = self.0.len().next_multiple_of(align.max(1) as usize);
        self.0.resize(ptr + size as usize, 0);
        Ok(ptr as u32)
    }
    fn free(&mut self, _: u32, _: u32, _: u32) {}
}

/// `value` across the component boundary as `ty`, as `crate::abi`
/// lowers and lifts it (an `f32` is rounded): or the error lowering it.
fn through(
    desc: &crate::module::Descriptor,
    ty: &crate::abi::AbiType,
    value: &crate::value::Value,
) -> Result<crate::value::Value, String> {
    let abi = crate::abi::Abi { defs: &desc.types };
    let mut mem = Scratch::default();
    let (size, align) = abi.layout(ty);
    let ptr = crate::abi::Memory::alloc(&mut mem, size, align)?;
    abi.store(&mut mem, ty, value, ptr, &mut Vec::new())?;
    abi.load(&mut mem, ty, ptr, false)
}

/// The optional import that is there.
const HERE: &str = "test:abi/spare@0.1.0";

/// What a host import does with its arguments: the same for both.
fn host_result(name: &str, args: &[i128], first_is_true: bool) -> Option<i128> {
    match name {
        "ask" => Some(7),
        "many" => Some(args[0] + if first_is_true { 1000 } else { 0 }),
        _ => None,
    }
}

/// An interpreter's error report without where it happened, which a
/// compiled file does not know.
fn without_place(line: &str) -> String {
    match line.rfind(" (line ").or_else(|| line.rfind(" (in ")) {
        Some(at) if line.ends_with(')') => line[..at].to_string(),
        _ => line.to_string(),
    }
}

pub(super) fn world_dir() -> std::path::PathBuf {
    std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("worlds")
}

/// The WIT the worlds' files use: the test worlds, the console's, which
/// a file with `use` lines builds on, and the lifecycle every file's
/// component exports.
pub(super) fn world_wit() -> (wit_parser::Resolve, Vec<wit_parser::PackageId>) {
    let wit = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../wit");
    let [console, lifecycle, clock] = ["console.wit", "lifecycle.wit", "clock.wit"].map(|f| wit.join(f));
    crate::wit::load_wits(&[&world_dir(), &console, &lifecycle, &clock]).expect("the WIT")
}

/// The clock of the tests' `waiter`, and the calls waiting for it: when
/// each is due, in the order they were made, and the task to wake then (a
/// component's: the interpreter's host has their results instead).
pub(super) struct Waits<T> {
    now: u32,
    calls: Vec<(u32, u32, T)>,
    made: u32,
}

impl<T> Default for Waits<T> {
    fn default() -> Self {
        Self {
            now: 0,
            calls: Vec::new(),
            made: 0,
        }
    }
}

impl<T> Waits<T> {
    /// The place in `calls` of the first one due.
    fn first(&self) -> Option<usize> {
        (0..self.calls.len()).min_by_key(|&i| (self.calls[i].0, self.calls[i].1))
    }

    fn add(&mut self, due: u32, what: T) -> u32 {
        self.made += 1;
        self.calls.push((due, self.made, what));
        self.made
    }
}

/// The interpreter's side of the `waiter`; `call` does what the other
/// imports do.
struct WaitingHost<F> {
    call: F,
    desc: std::rc::Rc<crate::module::Descriptor>,
    waits: std::cell::RefCell<Waits<crate::value::Value>>,
    /// How many calls were cancelled.
    cancelled: std::cell::Cell<u32>,
}

/// How often the host looks before `soon` is done.
const SOON: u32 = 3;

impl<F> crate::interp::Host for WaitingHost<F>
where
    F: Fn(u32, Vec<crate::value::Value>) -> Result<crate::value::Value, String>,
{
    fn call(&self, import: u32, args: Vec<crate::value::Value>) -> Result<crate::interp::Called, String> {
        use crate::interp::Called;
        let func = &self.desc.imports[import as usize];
        // What it gives back, and the parameter saying when.
        let (back, after) = match func.name.as_str() {
            "number" => {
                let ticket = crate::abi::imported_handle("Ticket", &args[0])?;
                let due = self.waits.borrow().now + args[1].int().expect("ticks").1 as u32;
                let value = crate::value::Value::of_int(crate::types::Width::U32, ticket.into()).unwrap();
                return Ok(Called::UnderWay(self.waits.borrow_mut().add(due, value)));
            }
            _ if !func.is_async => return (self.call)(import, args).map(Called::Done),
            "wait" => (Some(0), Some(0)),
            "fetch" => (Some(0), Some(1)),
            "reshape" => (Some(1), Some(0)),
            "rest" | "wait_for" => (None, Some(0)),
            "soon" | "next" => (None, None),
            other => panic!("no async import {other}"),
        };
        let args: Vec<_> = func
            .params
            .iter()
            .zip(&args)
            .map(|(ty, arg)| through(&self.desc, ty, arg))
            .collect::<Result<_, _>>()
            .map_err(|e| format!("{}: {e}", func.name))?;
        let value = back.map_or(crate::value::Value::Nil, |i: usize| args[i].clone());
        let mut waits = self.waits.borrow_mut();
        let due = match after {
            Some(i) => match args[i].int().expect("ticks").1 as u32 {
                0 => return Ok(Called::Done(value)),
                ticks => waits.now + ticks,
            },
            None if func.name == "next" => u32::MAX - 1,
            None => u32::MAX - SOON,
        };
        Ok(Called::UnderWay(waits.add(due, value)))
    }

    fn can_cancel(&self, import: u32) -> bool {
        self.desc.can_cancel(&self.desc.imports[import as usize])
    }

    fn cancel(&self, call: u32) {
        let mut waits = self.waits.borrow_mut();
        let now = waits.now;
        // One that is due now is done.
        let is_due = |c: &(u32, u32, _)| c.1 == call && c.0 <= now;
        if !waits.calls.iter().any(is_due) {
            self.cancelled.set(self.cancelled.get() + 1);
        }
        waits.calls.retain(|c| c.1 != call);
    }

    fn done(&self, wait: bool) -> Option<(u32, Result<crate::value::Value, String>)> {
        let mut waits = self.waits.borrow_mut();
        for call in waits.calls.iter_mut().filter(|c| c.0 >= u32::MAX - SOON) {
            call.0 = call.0.saturating_add(1);
        }
        if let Some(i) = waits.calls.iter().position(|c| c.0 == u32::MAX) {
            let (_, call, value) = waits.calls.remove(i);
            return Some((call, Ok(value)));
        }
        let i = waits.first()?;
        if waits.calls[i].0 > waits.now {
            if !wait {
                return None;
            }
            waits.now = waits.calls[i].0;
        }
        let (_, call, value) = waits.calls.remove(i);
        Some((call, Ok(value)))
    }
}

/// The resource of the tests' `tickets`.
struct Ticket;

/// What both harnesses print as it drops.
fn dropped(ticket: u32) -> String {
    format!("ticket {ticket} is out of use")
}

const WAITER: &str = "test:abi/waiter@0.1.0";

/// The component's side of the `waiter`.
pub(super) type Wakers = std::sync::Arc<std::sync::Mutex<Waits<std::task::Waker>>>;

/// Wait until `ticks` from now on the clock of `wakers`.
async fn tick(wakers: Wakers, ticks: u32) {
    let due = wakers.lock().unwrap().now + ticks;
    std::future::poll_fn(|cx| {
        let mut waits = wakers.lock().unwrap();
        if waits.now >= due {
            return std::task::Poll::Ready(());
        }
        waits.add(due, cx.waker().clone());
        std::task::Poll::Pending
    })
    .await;
}

/// Run a world's file in the interpreter, as a component would: what it
/// prints, and "trap" where the component would trap.
fn world_interpreted(source: &Source, steps: &[Step]) -> Vec<String> {
    use crate::value::Value;
    use std::cell::RefCell;
    use std::rc::Rc;
    let (resolve, packages) = world_wit();
    let (_, _, desc, _) = crate::wit::world_in(source, resolve, &packages).expect("the world");
    let desc = Rc::new(desc);
    let console = crate::module::console(&desc);
    let lines = Rc::new(RefCell::new(Vec::<String>::new()));
    let say = {
        let lines = lines.clone();
        move |text: &str| {
            if console.is_some() {
                lines.borrow_mut().extend(text.lines().map(without_place));
            }
        }
    };
    let mut module = crate::module::Module::check(&desc).expect("it checks");
    let call = {
        let desc = desc.clone();
        let say = say.clone();
        move |import: u32, args: Vec<Value>| {
            let func = &desc.imports[import as usize];
            // The tickets: the handle of one is its number.
            match func.kind {
                crate::module::FuncKind::Constructor(_) => {
                    let n = args[0].int().expect("a number").1 as u32;
                    return Ok(crate::abi::imported_resource("Ticket", n));
                }
                crate::module::FuncKind::Drop(_) => {
                    say(&dropped(crate::abi::imported_handle("Ticket", &args[0])?));
                    return Ok(Value::Nil);
                }
                _ => {}
            }
            let args: Vec<Value> = func
                .params
                .iter()
                .zip(&args)
                .map(|(ty, arg)| through(&desc, ty, arg))
                .collect::<Result<_, _>>()
                .map_err(|e| format!("{}: {e}", func.name))?;
            if Some(import as usize) == console {
                say(&args[0].display());
                return Ok(Value::Nil);
            }
            let ints: Vec<i128> = args.iter().filter_map(|a| a.int().map(|(_, n)| n)).collect();
            let yes = matches!(args.last(), Some(Value::Bool(true)));
            if func.kind == crate::module::FuncKind::Link {
                return Ok(match func.result {
                    Some(crate::abi::AbiType::Bool) => Value::Bool(args[0].display() == HERE),
                    _ => Value::Case(
                        "Missing.Failed".into(),
                        Some(crate::value::Held::new(Value::Str("no go".into()))),
                    ),
                });
            }
            Ok(match host_result(&func.name, &ints, yes) {
                Some(n) => Value::of_int(crate::types::Width::U32, n).expect("a u32"),
                None => args.into_iter().next().unwrap_or(Value::Nil),
            })
        }
    };
    let host = Rc::new(WaitingHost {
        call,
        desc: desc.clone(),
        waits: RefCell::default(),
        cancelled: Default::default(),
    });
    let print: Rc<dyn Fn(&str)> = {
        let say = say.clone();
        Rc::new(move |line: &str| say(line))
    };
    let mut results = Vec::new();
    // The file loads on the first call.
    let mut started = None;
    for (name, args) in steps {
        let started = started.get_or_insert_with(|| module.start(host.clone(), print.clone()));
        // The step "start" is the kernel's call of the lifecycle's start,
        // which gives the error back.
        if *name == "start" {
            match started {
                Ok(()) => continue,
                Err(e) => {
                    let e = without_place(e);
                    lines
                        .borrow_mut()
                        .push(format!("start failed: {}", e.trim_start_matches("error: ")));
                    break;
                }
            }
        }
        if let Err(e) = started {
            say(e);
            lines.borrow_mut().push("trap".into());
            break;
        }
        let calls = calls(name, args)
            .into_iter()
            .map(|(name, args)| {
                let index = desc
                    .exports
                    .iter()
                    .position(|f| f.name == name.replace('-', "_"))
                    .expect("an export");
                let args = desc.exports[index]
                    .params
                    .iter()
                    .zip(args)
                    .map(|(ty, a)| through(&desc, ty, &a.value(&results)).expect("an argument of its type"))
                    .collect();
                (index, args)
            })
            .collect::<Vec<_>>();
        let funcs: Vec<_> = calls.iter().map(|(index, _)| &desc.exports[*index]).collect();
        let outcome = module.call_all(calls).and_then(|values| {
            let lowered = values
                .into_iter()
                .zip(funcs)
                .map(|(value, func)| match &func.result {
                    Some(ty) => {
                        through(&desc, ty, &value).map_err(|e| format!("{}: its result: {e}", func.name))
                    }
                    None => Ok(value),
                });
            lowered.collect::<Result<Vec<_>, _>>()
        });
        match outcome {
            Ok(values) => results.extend(values),
            Err(e) => {
                say(&e);
                lines.borrow_mut().push("trap".into());
                break;
            }
        }
    }
    let mut lines = lines.take();
    lines.extend(cancelled(host.cancelled.get()));
    lines
}

/// What both harnesses say of the calls that were cancelled, if any.
fn cancelled(calls: u32) -> Option<String> {
    (calls > 0).then(|| format!("{calls} calls cancelled"))
}

/// A call of the `waiter` or the timer that is under way: dropped before it
/// is done, it is cancelled.
struct UnderWay {
    done: bool,
    cancelled: std::sync::Arc<std::sync::atomic::AtomicU32>,
}

impl UnderWay {
    fn end(mut self) {
        self.done = true;
    }
}

impl Drop for UnderWay {
    fn drop(&mut self) {
        if !self.done {
            self.cancelled.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
    }
}

/// What a compiled file printed; and its memory's limit, which one that
/// frees what its calls take stays under.
#[derive(Default)]
struct Printed(Vec<String>);

impl wasmtime::ResourceLimiter for Printed {
    fn memory_growing(&mut self, _: usize, desired: usize, _: Option<usize>) -> wasmtime::Result<bool> {
        Ok(desired <= 16 << 20)
    }
    fn table_growing(&mut self, _: usize, _: usize, _: Option<usize>) -> wasmtime::Result<bool> {
        Ok(true)
    }
}

/// Run a world's file compiled, as a component in Wasmtime.
fn world_compiled(source: &Source, steps: &[Step]) -> Vec<String> {
    use wasmtime::component::{Component, Linker as ComponentLinker, Val};
    let (resolve, packages) = world_wit();
    let wasm =
        crate::wit::component_in(source, resolve, &packages).unwrap_or_else(|e| panic!("it compiles: {e}"));
    let engine = engine();
    let component = Component::new(&engine, &wasm).expect("the component compiles");
    let mut linker = ComponentLinker::<Printed>::new(&engine);
    for console in ["test:abi/console@0.1.0", "squire:console/console@0.1.0"] {
        linker
            .instance(console)
            .unwrap()
            .func_new("print", |mut store, _, params, _| {
                let Val::String(line) = &params[0] else {
                    panic!("a string")
                };
                store.data_mut().0.push(line.clone());
                Ok(())
            })
            .unwrap();
    }
    // The names twice.sq imports it by too, and an interface with one of its
    // functions.
    for import in [
        "test:abi/host@0.1.0",
        "test:abi/relay@0.1.0",
        "left-side",
        "right",
    ] {
        let mut host = linker.instance(import).unwrap();
        for name in [
            "echo-all",
            "echo-shape",
            "many",
            "echo-color",
            "echo-char",
            "echo-f32",
            "echo-s8",
            "echo-names",
            "echo-numbers",
            "echo-pair",
            "echo-pairs",
            "maybe",
            "nothing",
        ] {
            host.func_new(name, move |_, _, params, results| {
                let ints: Vec<i128> = params
                    .iter()
                    .filter_map(|p| match p {
                        Val::U8(n) => Some((*n).into()),
                        _ => None,
                    })
                    .collect();
                let yes = matches!(params.last(), Some(Val::Bool(true)));
                if let Some(out) = results.first_mut() {
                    *out = match host_result(name, &ints, yes) {
                        Some(n) => Val::U32(n as u32),
                        None => params[0].clone(),
                    };
                }
                Ok(())
            })
            .unwrap();
        }
    }
    // Optional ones, the second as if nothing provides it.
    for (import, names) in [
        (HERE, &["ask"][..]),
        ("test:abi/absent@0.1.0", &["paint", "clear"]),
    ] {
        let mut optional = linker.instance(import).unwrap();
        for name in names {
            let call = move |_: wasmtime::StoreContextMut<'_, Printed>, _, _: &[Val], results: &mut [Val]| {
                let n = host_result(name, &[], false).ok_or(wasmtime::Error::msg("not there"))?;
                results[0] = Val::U32(n as u32);
                Ok(())
            };
            optional.func_new(name, call).unwrap();
        }
    }
    linker
        .instance("squire:link/optional@0.1.0")
        .unwrap()
        .func_wrap("is-available", |_, (name,): (String,)| Ok((name == HERE,)))
        .unwrap();
    linker
        .instance("squire:link/optional@0.1.0")
        .unwrap()
        .func_new("why-missing", |_, _, _, results| {
            let why = Val::String("no go".into());
            results[0] = Val::Variant("failed".into(), Some(Box::new(why)));
            Ok(())
        })
        .unwrap();
    let wakers = Wakers::default();
    let stopped = std::sync::Arc::<std::sync::atomic::AtomicU32>::default();
    // What each gives back, and the parameter saying when.
    for (interface, name, back, after) in [
        (WAITER, "wait", Some(0), 0),
        (WAITER, "fetch", Some(0), 1),
        (WAITER, "reshape", Some(1), 0),
        (WAITER, "rest", None, 0),
        ("squire:clock/timer@0.1.0", "wait-for", None, 0),
    ] {
        let (wakers, stopped) = (wakers.clone(), stopped.clone());
        linker
            .instance(interface)
            .unwrap()
            .func_new_concurrent(name, move |_, _, params, results| {
                let wakers = wakers.clone();
                let call = UnderWay {
                    done: false,
                    cancelled: stopped.clone(),
                };
                Box::pin(async move {
                    let ticks = match params[after] {
                        Val::U32(ticks) => ticks,
                        Val::U64(ns) => ns as u32,
                        _ => panic!("ticks"),
                    };
                    tick(wakers, ticks).await;
                    call.end();
                    if let Some(i) = back {
                        let i: usize = i;
                        results[0] = params[i].clone();
                    }
                    Ok(())
                })
            })
            .unwrap();
    }
    let mut tickets = linker.instance("test:abi/tickets@0.1.0").unwrap();
    let ticket = wasmtime::component::ResourceType::host::<Ticket>();
    tickets
        .resource("ticket", ticket, |mut store, n| {
            store.data_mut().0.push(dropped(n));
            Ok(())
        })
        .unwrap();
    tickets
        .func_wrap("[constructor]ticket", |_, (n,): (u32,)| {
            Ok((wasmtime::component::Resource::<Ticket>::new_own(n),))
        })
        .unwrap();
    let clock = wakers.clone();
    tickets
        .func_wrap_concurrent(
            "[method]ticket.number",
            move |_, (ticket, after): (wasmtime::component::Resource<Ticket>, u32)| {
                let wakers = clock.clone();
                Box::pin(async move {
                    tick(wakers, after).await;
                    Ok((ticket.rep(),))
                })
            },
        )
        .unwrap();
    let mut waiter = linker.instance(WAITER).unwrap();
    for (name, looks) in [("soon", SOON), ("next", 1)] {
        waiter
            .func_new_concurrent(name, move |_, _, _, _| {
                Box::pin(async move {
                    let mut polls = 0;
                    std::future::poll_fn(|cx| {
                        polls += 1;
                        cx.waker().wake_by_ref();
                        match polls > looks {
                            true => std::task::Poll::Ready(()),
                            false => std::task::Poll::Pending,
                        }
                    })
                    .await;
                    Ok(())
                })
            })
            .unwrap();
    }
    let mut store = wasmtime::Store::new(&engine, Printed::default());
    store.limiter(|printed| printed);
    // With an async import, the store runs async, as the kernel's do.
    let instance =
        ready_with(&wakers, linker.instantiate_async(&mut store, &component)).expect("it instantiates");
    // A file with `use` lines is an app: its `run` is the world's own.
    // A package file's harness calls its first interface.
    let api = match source.header().unwrap() {
        crate::module::Header::World(world) => Some(match world.as_str() {
            "test:abi/quiet" | "test:abi/tester" => "test:abi/api@0.1.0",
            "test:abi/drops" => "test:abi/swapper@0.1.0",
            "test:abi/tasks" => "test:abi/tasker@0.1.0",
            "test:abi/limits" => "test:abi/limiter@0.1.0",
            other => panic!("no harness for {other}"),
        }),
        crate::module::Header::Package(package, _) => Some(match package.name.as_str() {
            "test:between" => "test:abi/relay@0.1.0",
            "test:both" => "test:abi/swapper@0.1.0",
            _ => "test:pkg/points@0.1.0",
        }),
        _ => None,
    };
    let api = api.map(|api| instance.get_export_index(&mut store, None, api).expect("the api"));
    let mut results: Vec<Val> = Vec::new();
    for (name, args) in steps {
        if *name == "start" {
            let lifecycle = format!("{}@0.1.0", crate::module::LIFECYCLE);
            let iface = instance
                .get_export_index(&mut store, None, &lifecycle)
                .expect("the lifecycle");
            let index = instance
                .get_export_index(&mut store, Some(&iface), "start")
                .expect("its start");
            let func = instance.get_func(&mut store, index).expect("a function");
            let mut out = [Val::Bool(false)];
            match ready_with(&wakers, func.call_async(&mut store, &[], &mut out)) {
                Ok(()) => match &out[0] {
                    Val::Result(Ok(None)) => continue,
                    Val::Result(Err(Some(e))) => match &**e {
                        Val::String(e) => store.data_mut().0.push(format!("start failed: {e}")),
                        other => panic!("{other:?}"),
                    },
                    other => panic!("{other:?}"),
                },
                Err(_) => store.data_mut().0.push("trap".into()),
            }
            break;
        }
        let calls: Vec<_> = calls(name, args)
            .into_iter()
            .map(|(name, args)| {
                // The `run` of a file that is an app is not in its interface.
                let index = instance
                    .get_export_index(&mut store, api.as_ref(), name)
                    .or_else(|| instance.get_export_index(&mut store, None, name))
                    .expect("an export");
                let func = instance.get_func(&mut store, index).expect("a function");
                let args: Vec<Val> = args.iter().map(|a| a.val(&results)).collect();
                let out = vec![Val::Bool(false); func.ty(&store).results().len()];
                (func, args, out)
            })
            .collect();
        let outcome = ready_with(&wakers, async {
            let run = store
                .run_concurrent(async |accessor| together(accessor, calls).await)
                .await;
            run.flatten()
        });
        match outcome {
            Ok(outs) => results.extend(
                outs.into_iter()
                    .map(|mut out| out.pop().unwrap_or(Val::Bool(false))),
            ),
            Err(_) => {
                store.data_mut().0.push("trap".into());
                break;
            }
        }
    }
    let mut lines = store.data().0.clone();
    lines.extend(cancelled(stopped.load(std::sync::atomic::Ordering::Relaxed)));
    lines
}

/// Make `calls`, each a function, its arguments and room for its results,
/// so that they overlap: the results.
async fn together<T: Send>(
    accessor: &wasmtime::component::Accessor<T>,
    calls: Vec<(
        wasmtime::component::Func,
        Vec<wasmtime::component::Val>,
        Vec<wasmtime::component::Val>,
    )>,
) -> wasmtime::Result<Vec<Vec<wasmtime::component::Val>>> {
    let mut open: Vec<_> = calls
        .into_iter()
        .map(|(func, args, mut out)| {
            let call = async move { func.call_concurrent(accessor, &args, &mut out).await.map(|_| out) };
            (Some(Box::pin(call)), Vec::new())
        })
        .collect();
    std::future::poll_fn(|cx| {
        for (call, out) in &mut open {
            if let Some(running) = call
                && let std::task::Poll::Ready(result) = running.as_mut().poll(cx)
            {
                *call = None;
                match result {
                    Ok(result) => *out = result,
                    Err(e) => return std::task::Poll::Ready(Err(e)),
                }
            }
        }
        match open.iter().all(|(call, _)| call.is_none()) {
            true => std::task::Poll::Ready(Ok(())),
            false => std::task::Poll::Pending,
        }
    })
    .await?;
    Ok(open.into_iter().map(|(_, out)| out).collect())
}

/// What `future` gives, which waits for nothing outside but the clock of
/// `wakers`: that moves to when the next call is due, each time nothing
/// else can happen.
pub(super) fn ready_with<T>(wakers: &Wakers, future: impl std::future::Future<Output = T>) -> T {
    use std::sync::atomic::{AtomicBool, Ordering};
    #[derive(Default)]
    struct Woken(AtomicBool);
    impl std::task::Wake for Woken {
        fn wake(self: std::sync::Arc<Self>) {
            self.0.store(true, Ordering::Relaxed);
        }
    }
    let woken = std::sync::Arc::new(Woken::default());
    let waker = std::task::Waker::from(woken.clone());
    let mut future = std::pin::pin!(future);
    let mut cx = std::task::Context::from_waker(&waker);
    loop {
        if let std::task::Poll::Ready(value) = future.as_mut().poll(&mut cx) {
            return value;
        }
        if woken.0.swap(false, Ordering::Relaxed) {
            continue;
        }
        let mut waits = wakers.lock().unwrap();
        waits.now = waits.calls[waits.first().expect("it waits forever")].0;
        while let Some(i) = waits.first()
            && waits.calls[i].0 <= waits.now
        {
            waits.calls.remove(i).2.wake();
        }
    }
}

/// Run a world's file both ways, on a thread with room for the
/// interpreter: what it printed.
fn worlds_agree(source: impl Into<Source>, steps: &[Step]) -> Vec<String> {
    let source = &source.into();
    let interpreted = {
        let source = source.clone();
        let steps = steps.to_vec();
        std::thread::Builder::new()
            .stack_size(256 << 20)
            .spawn(move || world_interpreted(&source, &steps))
            .unwrap()
            .join()
            .unwrap()
    };
    let compiled = world_compiled(source, steps);
    assert_eq!(
        interpreted, compiled,
        "interpreted (left) and compiled (right) differ"
    );
    compiled
}

fn abi_source() -> String {
    std::fs::read_to_string(world_dir().join("abi.sq")).unwrap()
}

/// Strings and `Bytes` are copied to and from linear memory in steps of 16
/// and 8 bytes, with a last step that may overlap (`rt.wat`, `$from_mem`
/// and `$start_to_mem`).
#[test]
fn strings_of_every_length_cross_a_world() {
    const TEXT: &str = "0123456789abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ";
    let named = |text| Arg::Case("named", Some(Box::new(Arg::Str(text))));
    let steps: Vec<Step> = (0..=TEXT.len())
        .map(|len| ("take-shape", vec![named(&TEXT[..len])]))
        .collect();
    let printed = worlds_agree(abi_source(), &steps);
    for len in 0..=TEXT.len() {
        let quoted = format!("\"{}\"", &TEXT[..len]);
        assert!(
            printed.iter().any(|line| line.contains(&quoted)),
            "{quoted} in {printed:?}"
        );
    }
}

#[test]
fn a_world_passes_every_wit_type_both_ways() {
    use Arg::*;
    let steps: Vec<Step> = vec![
        ("make-all", vec![]),
        ("take-all", vec![Prev(0)]),
        ("make-shape", vec![U8(0)]),
        ("make-shape", vec![U8(1)]),
        ("make-shape", vec![U8(2)]),
        ("make-shape", vec![U8(3)]),
        ("take-shape", vec![Prev(2)]),
        ("take-shape", vec![Prev(3)]),
        ("take-shape", vec![Prev(4)]),
        ("take-shape", vec![Prev(5)]),
        ("take-shape", vec![Case("circle", Some(Box::new(F32(0.1))))]),
        (
            "take-many",
            vec![
                U8(255),
                F32(-0.0),
                Opt(Some(Box::new(F64(2.25)))),
                Case("named", Some(Box::new(Str("ünï")))),
                Char('ß'),
                Bool(true),
            ],
        ),
        (
            "take-many",
            vec![
                U8(7),
                F32(1e30),
                Opt(None),
                Case("dot", None),
                Char('𝄞'),
                Bool(false),
            ],
        ),
        ("take-color", vec![Enum("blue")]),
        ("take-color", vec![Prev(13)]),
        ("take-char", vec![Char('\u{10ffff}')]),
        ("take-char", vec![Prev(15)]),
        ("take-f32", vec![F32(f32::MAX)]),
        ("take-f32", vec![Prev(17)]),
        ("take-s8", vec![S8(-128)]),
        ("take-s8", vec![Prev(19)]),
        ("take-all", vec![Prev(1)]),
        ("calls", vec![]),
        (
            "take-many",
            vec![U8(1), F32(0.0), Opt(None), Prev(7), Char('x'), Bool(true)],
        ),
        ("make-shape", vec![U8(4)]),
        ("make-shape", vec![U8(5)]),
        ("make-shape", vec![U8(6)]),
        ("take-shape", vec![Prev(24)]),
        (
            "take-many",
            vec![U8(1), F32(0.0), Opt(None), Prev(25), Char('x'), Bool(true)],
        ),
        ("take-pair", vec![Tuple(vec![U8(9), Str("nine")])]),
    ];
    let printed = worlds_agree(abi_source(), &steps);
    assert_eq!(printed[0], "started");
    assert!(printed.iter().all(|l| l != "trap"), "{printed:#?}");
}

/// A file with `use` lines is an app: its world is the console app's and
/// the interfaces it names, and both engines run it alike.
#[test]
fn a_file_s_use_lines_make_its_world() {
    use Arg::*;
    let source = std::fs::read_to_string(world_dir().join("uses.sq")).unwrap();
    let printed = worlds_agree(
        &source,
        &[
            ("run", vec![Strs(vec!["uses", "ada", "grace"])]),
            ("run", vec![Strs(vec!["uses"])]),
        ],
    );
    assert_eq!(
        printed,
        [
            "names: ada, grace",
            "char: q",
            "waited for 2",
            "names: ",
            "char: q",
            "waited for 0"
        ]
    );
    let (resolve, packages) = world_wit();
    let (_, _, desc, names) = crate::wit::world_in(&source, resolve, &packages).unwrap();
    assert_eq!(names.exports, ["run"]);
    let imports: Vec<&str> = names.imports.iter().map(|(module, _)| module.as_str()).collect();
    assert!(imports.contains(&"squire:console/console@0.1.0"), "{imports:?}");
    assert!(imports.contains(&"test:abi/host@0.1.0"), "{imports:?}");
    assert!(imports.contains(&"test:abi/waiter@0.1.0"), "{imports:?}");
    assert!(
        desc.imports
            .iter()
            .any(|f| f.interface.as_deref() == Some("Later"))
    );
}

/// A file can do without what it uses with `use optional`: it asks whether
/// it is there, and its component says so of the import, and of one that
/// only the import's types come from.
#[test]
fn a_file_can_do_without_an_optional_interface() {
    use Arg::*;
    let source = "\
use optional test:abi/Spare
use optional test:abi/Absent as Other

fn asked(n: Int) -> U32
    requires available Spare { if n == 0 { Spare.ask() } else { asked(n - 1) } }

fn both() -> U32 requires available Spare && available Other {
    Other.clear()
    Spare.ask()
}

fn early() -> Str {
    if !available Other {
        return match Other.why_missing() {
            .Failed(why) => \"no other: {why}, {Other.why_missing().message()}\",
            .NoProvider | .Unsupported(_) => \"?\",
        }
    }
    Other.clear()
    \"cleared\"
}

fn run(_args: List<Str>) -> Result<Nil, Str> {
    print(\"{available Spare} {available Other}\")
    if available Spare { print(\"{asked(2)}\") } else { print(\"no spare\") }
    if available Spare && available Other { print(\"{both()}\") }
    if !(available Other && available Spare) || both() == u32(0) { print(early()) }
    Ok(nil)
}
";
    let printed = worlds_agree(source, &[("run", vec![Strs(vec!["optional"])])]);
    assert_eq!(printed, ["true false", "7", "no other: no go, no go"]);

    let (resolve, packages) = world_wit();
    let optional = |source: &str| {
        let wasm = crate::wit::component_in(source, resolve.clone(), &packages).unwrap();
        let mut names = squire_optional::read(&wasm).unwrap();
        names.sort();
        names
    };
    let (absent, spare, types) = (
        "test:abi/absent@0.1.0",
        "test:abi/spare@0.1.0",
        "test:abi/types@0.1.0",
    );
    assert_eq!(optional(source), [absent, spare, types]);
    // The file needs what another interface has its types from.
    let source = source.replace(
        "use optional test:abi/Spare\n",
        "use optional test:abi/Spare\nuse test:abi/Host\n",
    );
    let source = source.replace("    Ok(nil)", "    let _ = Host.echo_color(.Red)\n    Ok(nil)");
    assert_eq!(optional(&source), [absent, spare]);
    // One import can be optional, and for something, beside another that is
    // not optional.
    let source = "use optional test:abi/Spare as Cloud for \"test:cloud\"\nuse test:abi/Spare\nfn run(_args: List<Str>) -> Result<Nil, Str> {\n    if available Cloud { print(\"{Cloud.ask()}\") }\n    print(\"{Spare.ask()}\")\n    Ok(nil)\n}\n";
    assert_eq!(optional(source), ["cloud"]);
    let wasm = crate::wit::component_in(source, resolve.clone(), &packages).unwrap();
    let engine = engine();
    let component = wasmtime::component::Component::new(&engine, wasm).unwrap();
    let ty = component.component_type();
    let cloud = ty.get_import(&engine, "cloud").unwrap();
    assert_eq!(cloud.external_id, Some("test:cloud"));
    // A world says it in WIT.
    let source = "world test:abi/can-do-without\nfn ask() -> Result<U32, Str> { if available Spare { Ok(Spare.ask()) } else { Err(\"none\") } }\n";
    assert_eq!(optional(source), [spare]);
}

/// The checker sees that a file asks whether an optional interface is there
/// before it calls it.
#[test]
fn uses_of_an_optional_interface_are_checked() {
    let (resolve, packages) = world_wit();
    let check = |code: &str| {
        let run = match code.contains("fn run") {
            true => "",
            false => "fn run(_args: List<Str>) -> Result<Nil, Str> { Ok(nil) }\n",
        };
        let source = format!(
            "use optional test:abi/Spare\nuse optional test:abi/Absent\nuse test:abi/Host\nfn all() {{ Host.nothing(); if available Spare && available Absent {{ let _ = Spare.ask(); Absent.clear() }} }}\n{code}{run}"
        );
        let (_, _, desc, _) = crate::wit::world_in(source, resolve.clone(), &packages)?;
        crate::module::Module::check(&desc).map(drop)
    };
    let needs = "fn needs() -> U32 requires available Spare { Spare.ask() }\n";
    let fine = [
        // After a branch that leaves, whichever it is.
        "fn f() -> U32 { if !available Spare { return u32(0) }; Spare.ask() }",
        "fn f() -> U32 { if available Spare { all() } else { return u32(0) }; needs() }",
        "fn f() { for _ in 0..3 { if !available Spare { continue }; let _ = needs() } }",
        "fn f() -> U32 { if !available Spare || !available Absent { return u32(0) }; Absent.clear(); needs() }",
        // It stays there: also for code that runs later.
        "fn f() -> U32 { if !available Spare { return u32(0) }; let g = fn() { needs() }; g() }",
        "fn f() -> U32 { if available Spare { let g = needs; g() } else { u32(0) } }",
        "fn f() -> Bool { available Spare && needs() == u32(1) }",
        "fn f() -> Bool { !available Spare || needs() == u32(1) }",
        "fn f() { var n = 0; while available Spare && n < 3 { n += int(needs()) } }",
        "fn f() -> U32 { if available Spare { fn g() -> U32 { needs() }; g() } else { u32(0) } }",
        "class Ticker { var n: U32 }\nfn Ticker.tick(self) requires available Spare { self.n = Spare.ask() }\nfn f(t: Ticker) { if available Spare { t.tick() } }",
        "let first = if available Spare { needs() } else { u32(0) }\nfn f() -> U32 { first }",
        "fn f(n: Int) -> U32 { match n { 0 if available Spare => needs(), _ => u32(0) } }",
        // Why it is missing, where it is.
        "fn f() -> Str { if available Spare { all(); \"\" } else { Spare.why_missing().message() } }",
        "fn f() -> Str { if available Spare && available Absent { return \"\" }; if !available Spare { return Spare.why_missing().message() }; \"\" }",
        "fn f() -> Bool { available Spare || Spare.why_missing() == .NoProvider }",
        // They are names of their own elsewhere.
        "fn f(available: Bool, requires: Int) -> Int { if available { requires } else { 0 } }",
    ];
    let mut misses = Vec::new();
    for code in fine {
        if let Err(e) = check(&format!("{needs}{code}\n")) {
            misses.push(format!("{code}\n  {e}"));
        }
    }
    let direct = "Spare.ask needs Spare, which may be missing (its use line says optional): put this in if available Spare { ... }, or in a function with requires available Spare";
    let through =
        "needs needs Spare, which it requires and which may be missing: put this in if available Spare";
    let why = "Spare.why_missing says why Spare is missing, so it is for where that is known: put this in if !available Spare";
    let wrong = [
        ("fn f() -> U32 { Spare.ask() }", direct),
        ("fn f() -> U32 { needs() }", through),
        // A function of the file's own on the interface's name is as any other.
        ("fn Spare.twice() -> U32 { Spare.ask() + Spare.ask() }", direct),
        ("fn f() -> U32 { let g = needs; g() }", through),
        ("let first = needs()\nfn f() -> U32 { first }", through),
        (
            "fn f() -> U32 { if available Spare { u32(0) } else { Spare.ask() } }",
            direct,
        ),
        (
            "fn f() -> U32 { if available Absent { Spare.ask() } else { u32(0) } }",
            direct,
        ),
        (
            "fn f() -> U32 { if available Spare { all() }; Spare.ask() }",
            direct,
        ),
        (
            "fn f() -> U32 { if available Spare || available Absent { Spare.ask() } else { u32(0) } }",
            direct,
        ),
        (
            "fn f() -> U32 { if !available Spare && !available Absent { return u32(0) }; Spare.ask() }",
            direct,
        ),
        (
            "fn f() -> Bool { available Spare || Spare.ask() == u32(1) }",
            direct,
        ),
        ("fn f() -> Missing { Spare.why_missing() }", why),
        (
            "fn f() -> Bool { available Spare && Spare.why_missing() == .NoProvider }",
            why,
        ),
        (
            "fn f() -> Bool { !available Absent && Spare.why_missing() == .NoProvider }",
            why,
        ),
        (
            "fn f() -> Bool { if !available Spare || !available Absent { Spare.why_missing() == .NoProvider } else { true } }",
            why,
        ),
        (
            "fn f() -> U32 { if !available Spare { Spare.ask() } else { u32(0) } }",
            direct,
        ),
        (
            "fn f(n: Int) -> U32 { match n { 0 if available Spare => u32(0), _ => needs() } }",
            through,
        ),
        // The right of && may not have run.
        (
            "fn f(b: Bool) -> U32 { if b && { if !available Spare { return u32(0) }; true } { all() }; Spare.ask() }",
            direct,
        ),
        (
            "fn f(n: Int) -> U32 { match n { 0 => { if !available Spare { return u32(0) } }, _ => all() }; Spare.ask() }",
            direct,
        ),
        // A block's functions can run before the line they are on.
        (
            "fn f() -> U32 { let n = g(); if !available Spare { return n }; fn g() -> U32 { Spare.ask() }; g() }",
            direct,
        ),
        (
            "fn f() -> U32 { let here = available Spare; if here { Spare.ask() } else { u32(0) } }",
            direct,
        ),
        ("fn f() -> U32 requires available Absent { needs() }", through),
        (
            "fn f() -> Int requires available Spare { 1 }",
            "f requires available Spare, but nothing in it needs that: leave requires available Spare out",
        ),
        (
            "fn f() requires available Host { Host.nothing() }",
            "requires available is for an interface that a use optional line names, and Host is not one",
        ),
        (
            "fn f() -> Bool { available Host }",
            "available asks about an interface that a use optional line names, and Host is not one",
        ),
        ("fn f() -> Bool { available Nope }", "and Nope is not one"),
        (
            "fn f() -> U32 requires available Spare && available Spare { needs() }",
            "requires names Spare twice",
        ),
        (
            "fn f(n: Int) -> U32 requires n > 0 && available Spare { needs() }",
            "give this a requires of its own: requires available Spare",
        ),
        (
            "fn f() -> U32 requires Spare { needs() }",
            "requires takes a condition: write requires available Spare",
        ),
        (
            "fn run(args: List<Str>) -> Result<Nil, Str> requires args.len() > 0 { Ok(nil) }",
            "the world exports run, which any component can call, so it cannot have requires: check inside it",
        ),
        (
            "fn f() -> U32 { fn g() -> U32 requires available Spare { needs() }; g() }",
            "only top-level functions have requires",
        ),
        (
            "trait T { fn t(self) -> U32 requires available Spare }",
            "T.t is a trait's method, which any code can call",
        ),
        (
            "resource R { n: Int }\nfn R.drop(self) requires available Spare { let _ = needs() }",
            "R.drop runs by itself",
        ),
        (
            "fn run(_args: List<Str>) -> Result<Nil, Str> requires available Spare { let _ = needs(); Ok(nil) }",
            "the world exports run, which any component can call, so it cannot have requires",
        ),
    ];
    for (code, want) in wrong {
        match check(&format!("{needs}{code}\n")) {
            Err(e) if e.contains(want) => {}
            other => misses.push(format!("{code}\n  {other:?}")),
        }
    }
    assert!(misses.is_empty(), "{}", misses.join("\n"));
}

/// A file can stand between who serves an interface and who uses it: it uses
/// it under another name, and serves it itself.
#[test]
fn an_interface_can_be_used_and_served() {
    let source = r#"package test:between@0.1.0
use test:abi/Relay as LeftSide
provide test:abi/Relay {
    fn echo_char(c: Char) -> Char {
        print("asked for {c}, got {LeftSide.echo_char(c)}")
        c
    }
}
"#;
    let steps = ['q', 'z'].map(|c| ("echo-char", vec![Arg::Char(c)]));
    assert_eq!(
        worlds_agree(source, &steps),
        ["asked for q, got q", "asked for z, got z"]
    );

    // Under its own name, it would be both.
    for own in ["", " as Relay"] {
        let source = source.replace(" as LeftSide", own).replace("LeftSide", "Relay");
        let (resolve, packages) = world_wit();
        let error = crate::wit::component_in(&source, resolve, &packages).unwrap_err();
        assert!(
            error.contains("the world imports and exports Relay: give the one it uses another name"),
            "{error}"
        );
    }
}

/// An interface used under two names is two imports, each with what its
/// line says it is for, and the file's calls reach the one they name.
#[test]
fn an_interface_can_be_imported_twice() {
    use Arg::*;
    let source = std::fs::read_to_string(world_dir().join("twice.sq")).unwrap();
    let printed = worlds_agree(&source, &[("run", vec![Strs(vec!["twice", "ada"])])]);
    assert_eq!(printed, ["left: ada", "right: ada", "char: q", "left again: ada"]);

    let (resolve, packages) = world_wit();
    let (_, _, desc, names) = crate::wit::world_in(&source, resolve.clone(), &packages).unwrap();
    for (func, (module, _)) in desc.imports.iter().zip(&names.imports) {
        let want = match func.interface.as_deref() {
            Some("left_side") => "left-side",
            Some("right") => "right",
            Some("host") => "test:abi/host@0.1.0",
            _ => continue,
        };
        assert_eq!(module, want);
    }
    let wasm = crate::wit::component_in(&source, resolve, &packages).unwrap();
    let engine = engine();
    let component = wasmtime::component::Component::new(&engine, wasm).unwrap();
    let ty = component.component_type();
    let import = |name: &str| {
        let import = ty
            .get_import(&engine, name)
            .unwrap_or_else(|| panic!("no {name}"));
        (
            import.implements.map(str::to_string),
            import.external_id.map(str::to_string),
        )
    };
    let s = |x: &str| Some(x.to_string());
    let host = "test:abi/host@0.1.0";
    assert_eq!(import("left-side"), (s(host), s("test:left")));
    // No `for`, but the interface is imported more than once.
    assert_eq!(import("right"), (s(host), None));
    assert_eq!(import(host), (None, s("test:plain one")));
}

/// The device interfaces say that an import needs an ID, and with one it is
/// fine.
#[test]
fn a_device_import_needs_an_id() {
    let wit = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../wit");
    let (resolve, packages) = crate::wit::load_wits(&[&wit]).unwrap();
    for (path, call) in [
        ("squire:virtio/Device", "Device.features()"),
        ("squire:hw/Device", "Device.mmio()"),
    ] {
        let world = |id: &str| {
            let source = format!(
                "use {path}{id}\nfn run(_args: List<Str>) -> Result<Nil, Str> {{\n    let _ = {call}\n    Ok(nil)\n}}\n"
            );
            crate::wit::world_in(&source, resolve.clone(), &packages).map(drop)
        };
        let err = world("").unwrap_err();
        assert!(
            err.starts_with(&format!("line 1: {path} has to say what it is for")),
            "{err}"
        );
        world(" for \"test:any\"").unwrap();
    }
    // `Device` takes types from `Dma`, so its line brings that in as well;
    // it is still for what its own line says.
    let source = "use squire:virtio/Device for \"virtio:rng\"\nuse squire:virtio/Dma for \"mem\"\nlet _ = Device.features()\nlet _ = Dma.allocate(1)\n";
    let (resolve, world, ..) = crate::wit::world_in(source, resolve, &packages).unwrap();
    let ids: Vec<String> = resolve.worlds[world]
        .imports
        .iter()
        .filter_map(|(key, item)| resolve.external_id_value(key, item))
        .collect();
    assert_eq!(ids.len(), 2, "{ids:?}");
    assert!(ids.contains(&"mem".into()), "{ids:?}");
    let (resolve, packages) = world_wit();
    crate::wit::world_in("world test:abi/with-id\n", resolve, &packages).unwrap();
}

/// A package file defines its exports in Squire: the WIT is generated from
/// them, and both engines run the file alike.
#[test]
fn a_package_file_makes_its_wit() {
    use Arg::*;
    let source = std::fs::read_to_string(world_dir().join("package.sq")).unwrap();
    let (resolve, _) = world_wit();
    let file = crate::wit::package_file(&source, "package.sq", resolve).unwrap();
    let want = "\
// Generated from package.sq by squire-mkimage (squire-mkimage wit). Do not edit:
// change package.sq and run it again.
package test:pkg@0.1.0;

/// The forms of a shape: types only.
interface forms {
  /// A shape to draw.
  variant form {
    blank,
    /// Its side.
    tile(u32),
    text(string),
    /// A tile with a border.
    framed(form-framed),
  }

  /// The fields of `form`'s `framed`.
  record form-framed {
    /// The tile's side.
    side: u32,
    title: option<string>,
  }
}

/// Points, and what the host gives back.
interface points {
  use forms.{form};

  enum hue {
    warm,
    cool,
  }

  /// A point with a color.
  record point {
    x: s32,
    y: s32,
    label: option<string>,
    /// What it is for: a field can be named like a keyword.
    %use: hue,
  }

  /// A new point.
  make: func(x: s32, y: s32) -> point;

  /// Move `p` right.
  ///
  /// @default by = 1
  /// @default label = Some(\"moved\")
  shift: func(p: point, by: s32, label: option<string>) -> point;

  /// How far apart.
  ///
  /// @symmetric p, q
  apart: func(p: point, q: point) -> s32;

  names: func(xs: list<string>) -> list<string>;

  /// The sum of what `xs` have, and `hue`.
  ///
  /// @default xs = [(\"a\", 2)]
  /// @default hue = (.Cool, true)
  counted: func(xs: list<tuple<string, u32>>, hue: tuple<hue, bool>) -> tuple<u32, tuple<hue, bool>>;

  later: async func(n: u32) -> u32;

  form-of: func(i: u8) -> form;

  area: func(f: form) -> u32;
}

/// Shapes.
interface shapes {
  use forms.{form};

  area: func(f: form) -> u32;
}

/// Somewhere to keep points, for another component to serve.
interface archive {
  use points.{point};

  /// A shelf of points: whoever serves it says what it holds.
  resource shelf {
    constructor(name: string);
    /// Put `p` on it.
    ///
    /// @default at = 0
    /// @default why = \"{{new}}\"
    put: func(p: point, at: u32, why: string) -> result<_, string>;
    /// Move what is on `other` here, and give both back as one.
    merge: func(other: borrow<shelf>, last: shelf) -> shelf;
    clear: func();
    all: static func() -> list<shelf>;
  }

  /// Keep `p`; whether there was room.
  ///
  /// @default why = None
  keep: func(p: point, why: option<string>) -> bool;

  /// @symmetric name, or-name
  find: func(name: string, or-name: string) -> result<shelf, string>;

  burn: func(shelves: list<shelf>);
}
";
    let wit = file.wit.unwrap();
    assert_eq!(wit, want, "{wit}");
    // It exports what it provides, its own and test:abi's, not its contracts.
    let mut exported: Vec<&str> = file
        .desc
        .exports
        .iter()
        .filter_map(|f| f.interface.as_deref())
        .collect();
    exported.dedup();
    assert_eq!(exported, ["points", "shapes", "swapper"]);
    let printed = worlds_agree(
        &source,
        &[
            ("make", vec![S32(1), S32(2)]),
            ("shift", vec![Prev(0), S32(5), Opt(None)]),
            ("names", vec![Strs(vec!["a", "b"])]),
            ("later", vec![U32(41)]),
            ("form-of", vec![U8(1)]),
            ("area", vec![Prev(4)]),
            ("make", vec![S32(0), S32(0)]),
            ("form-of", vec![U8(2)]),
            ("area", vec![Prev(7)]),
            ("apart", vec![Prev(1), Prev(6)]),
        ],
    );
    assert_eq!(
        printed,
        [
            "made 1",
            "made 2",
            "Point { x: 1, y: 0, label: Some(\"moved\"), use: Warm } Point { x: 1, y: 0, label: None, use: Warm } 1",
            "(2, (Cool, true)) (0, (Cool, true))",
        ]
    );
}

/// A contract's importers know its defaults by the names WIT gives back,
/// with every field of its records, and what its WIT says is right.
#[test]
fn defaults_cross_into_other_files() {
    let (resolve, _) = world_wit();
    let source = "package test:opts@0.1.0
provide Opts {
    record Deep { maxDepth: Int = 3, in: Str }
    enum Mode { Fast, VerySlow(Deep) }
    fn f(n: Int, maxSize: Int = 3, deep: Deep = Deep { in: \"a{{\\u{200d}\\u{202e}\" }, mode: Mode = .VerySlow(Deep { in: \"b\" })) -> Str {
        \"{n} {maxSize} {deep} {mode}\"
    }
    fn sub(x: U32, y: U32) -> U32 { x - y }
}
";
    let file = crate::wit::package_file(source, "p.sq", resolve.clone()).unwrap();
    crate::module::Module::check(&file.desc).unwrap();
    let wit = file.wit.unwrap();
    for line in [
        "  /// @default max-size = 3\n",
        "  /// @default deep = Deep { in: \"a{{\\u{200d}\\u{202e}\", max_depth: 3 }\n",
        "  /// @default mode = .VerySlow(Deep { in: \"b\", max_depth: 3 })\n",
    ] {
        assert!(wit.contains(line), "{wit}");
    }
    let mut resolve = resolve;
    let package = resolve.push_str("opts.wit", &wit).unwrap();
    let user = "use test:opts/Opts
fn run(_args: List<Str>) -> Result<Nil, Str> {
    print(Opts.f(1), Opts.f(2, max_size: 4), Opts.sub(x: 2, y: 1))
    Ok(nil)
}
";
    let (_, _, desc, _) = crate::wit::world_in(user, resolve.clone(), &[package]).unwrap();
    crate::module::Module::check(&desc).unwrap();
}

/// What the documentation of a function in WIT says of its parameters, for
/// those who call it and those who serve it.
#[test]
fn notes_in_wit_are_read() {
    let check = |docs: &str, params: &str, serve: &str| {
        let (mut resolve, _) = world_wit();
        let wit =
            format!("package test:far@0.1.0;\ninterface far {{\n{docs}\n  f: func({params}) -> u32;\n}}\n");
        let package = resolve.push_str("far.wit", &wit).unwrap();
        let source = format!("package test:pkg@0.1.0\nprovide test:far/Far {{\n    {serve}\n}}\n");
        crate::wit::world_in(&source, resolve, &[package])
            .and_then(|(_, _, desc, _)| crate::module::Module::check(&desc).map(|_| ()))
            .err()
            .unwrap_or_default()
    };
    let xs = "xs: list<s64>";
    // Lines of another form are documentation, and a constant can be
    // written in any way.
    for (docs, params, serve) in [
        (
            "/// @default is described elsewhere",
            xs,
            "fn f(xs: List<Int>) -> U32 { u32(xs.len()) }",
        ),
        (
            "/// @default the size = big",
            xs,
            "fn f(xs: List<Int>) -> U32 { u32(xs.len()) }",
        ),
        (
            "/// @symmetric key",
            xs,
            "fn f(xs: List<Int>) -> U32 { u32(xs.len()) }",
        ),
        (
            "/// @default xs=[1,2]",
            xs,
            "fn f(xs: List<Int> = [1,  2]) -> U32 { u32(xs.len()) }",
        ),
        ("", "x: u32, y: u32", "fn f(x: U32, _y: U32) -> U32 { x }"),
        ("", "x: u32, y: string", "fn f(a: U32, _b: Str) -> U32 { a }"),
        (
            "/// @symmetric x, y",
            "x: u32, y: u32",
            "fn f(a: U32, b: U32) -> U32 { a + b }",
        ),
    ] {
        assert_eq!(check(docs, params, serve), "", "{docs} {serve}");
    }
    let two = "fn f(x: U32, y: U32) -> U32 { x + y }";
    for (docs, params, serve, error) in [
        (
            "",
            "x: u32, y: u32",
            "fn f(y: U32, x: U32) -> U32 { x - y }",
            "the world exports Far.f with x where the file has y: calls go by the world's names",
        ),
        (
            "/// @default x = 1",
            "x: u32, y: u32",
            two,
            "f: y is required, so it goes before x, which has a default",
        ),
        (
            "/// @default y = g()",
            "x: u32, y: u32",
            two,
            "f: the default its documentation gives y is no constant",
        ),
        (
            "/// @default z = 1",
            "x: u32, y: u32",
            two,
            "f: its documentation names a parameter z, which it does not have",
        ),
        (
            "/// One part.",
            "x: tuple<u32>",
            two,
            "a Squire tuple has two parts or more",
        ),
        (
            "/// @symmetric x, y",
            "x: u32, y: string",
            two,
            "f: @symmetric is for parameters of one type side by side, in order: x, y are not",
        ),
    ] {
        let found = check(docs, params, serve);
        assert!(found.contains(error), "{docs} {serve}: {found}");
    }
}

/// Contracts written in ways that are unusual, but right.
#[test]
fn contracts_can_be_written_these_ways() {
    let (resolve, _) = world_wit();
    let source = "package test:pkg@0.1.0
interface P {
    resource Conn // a connection
    record Pair { conn: Conn, n: U32 }
    fn Conn.send(self: Conn, n: U32) -> U32 // how many went
    fn Conn.close(self) // for good
    fn open() -> Conn // a new one
    fn give(own p: Pair)
    async fn Conn.wait(self) -> Bool
    async fn later(n: U32)
}
provide Q {
    enum Event { Conn, Other(U32) }
    fn next() -> Event { .Conn }
    fn begin() -> Bool { let task = start work(); task.is_done() }
}
fn work() { await yield_now() }
";
    let file = crate::wit::package_file(source, "p.sq", resolve).unwrap();
    let wit = file.wit.unwrap();
    for line in [
        "    send: func(n: u32) -> u32;\n    close: func();\n",
        "  open: func() -> conn;\n",
        "  give: func(p: pair);\n",
        "    wait: async func() -> bool;\n",
        "  later: async func(n: u32);\n",
        // Tasks run only while an async func does.
        "  begin: async func() -> bool;\n",
    ] {
        assert!(wit.contains(line), "{wit}");
    }
    crate::module::Module::check(&file.desc).unwrap();
}

/// What a package file's exports can get wrong.
#[test]
fn a_package_file_is_checked() {
    let (resolve, packages) = world_wit();
    let head = "package test:pkg@0.1.0\n";
    let cases = [
        (
            "provide Points {\n    let x = 1\n}\n",
            "line 3: provide Points holds only its types and functions",
        ),
        (
            "record P { x: Int }\nprovide Points {\n    fn f() -> P { P { x: 1 } }\n}\n",
            "P is the file's own type, outside every block",
        ),
        (
            "provide Points {\n    record FormTile { side: U32 }\n    enum Form { Tile(FormTile) }\n    fn f() -> Form { .Tile(FormTile { side: u32(1) }) }\n}\n",
            "Form's case Tile holds a FormTile, which in WIT is how a case with named fields looks: write Tile { ... }",
        ),
        (
            "provide Points {\n    record FormTile { side: U32 }\n    enum Form { Tile { side: U32 } }\n    fn f(t: FormTile) -> Form { .Tile { side: t.side } }\n}\n",
            "line 3: FormTile is the name in WIT of the fields of Form's case Tile",
        ),
        (
            "provide Points {\n    type Port = U16 where self != 0\n    fn f(p: Port) -> U16 { p }\n}\n",
            "line 3: Port has a where, and what another component gives may break it",
        ),
        (
            "provide Points {\n    record Span { lo: Int, hi: Int } where lo <= hi\n    fn f(s: Span) -> Int { s.lo }\n}\n",
            "line 3: Span has a where, and what another component gives may break it",
        ),
        (
            "interface Points {\n    type Port = U16 where self != 0\n    fn f(p: Port) -> U16\n}\n",
            "line 3: Port has a where, and what another component gives may break it",
        ),
        (
            "type Port = U16 where self != 0\nprovide Points {\n    fn f(p: Port) -> U16 { p }\n}\n",
            "Port is the file's own type, outside every block",
        ),
        (
            "provide Points {\n    fn f<T>(x: T) -> Int { 1 }\n}\n",
            "an exported function cannot be generic",
        ),
        (
            "provide Points {\n    record Box<T> { value: T }\n    fn f() -> Box<Int> { Box { value: 1 } }\n}\n",
            "Box<T>: a generic type cannot cross a component boundary",
        ),
        (
            "provide Points {\n    fn f(g: fn(Int) -> Int) -> Int { 1 }\n}\n",
            "a function value cannot cross a component boundary",
        ),
        (
            "provide Points {\n    fn f(key: Secret<Bytes>) -> Int { key.len() }\n}\n",
            "a Secret cannot cross a component boundary",
        ),
        (
            "provide Points {\n    resource Row { n: Int }\n    fn same(r: Row) -> lent Row { r }\n}\n",
            "only this component can be lent what a function gives",
        ),
        (
            "provide Points {\n    fn f() -> Int { \"no\" }\n}\n",
            "type error",
        ),
        (
            "provide points {\n    fn f() -> Int { 1 }\n}\n",
            "provide and interface blocks are named as types, so Capitalized",
        ),
        (
            "fn f() {\n    provide P {}\n}\n",
            "provide and interface blocks go at the top level",
        ),
        (
            "interface P {\n    class C { var x: Int }\n}\n",
            "line 3: an interface hands out a C as a handle, so write resource C",
        ),
        (
            "interface P {\n    resource R { x: Int }\n}\n",
            "line 3: an interface is a contract, so its resource is only a name, resource R,",
        ),
        (
            "interface P {\n    resource R\n    fn R.f(self) -> Int { 1 }\n}\n",
            "line 4: an interface is a contract, so R.f has no body here",
        ),
        (
            "interface Points {\n    fn f(n: Int) -> Int ensures result > n\n}\n",
            "line 3: Points.f has no code here, so it has nothing to require or ensure: put that in the provide block that serves it",
        ),
        (
            "interface Points {\n    fn f(n: Int) -> Int\n        requires n > 0\n}\n",
            "line 3: Points.f has no code here, so it has nothing to require or ensure: put that in the provide block that serves it",
        ),
        (
            "interface P {\n    resource R\n    fn R.drop(self)\n}\n",
            "line 4: R.drop is not the contract's",
        ),
        (
            "interface P {\n    resource R\n    fn R.f(own self)\n}\n",
            "line 4: R.f: self is own, but a WIT method only borrows it",
        ),
        (
            "interface P {\n    resource R\n    fn R.new() -> Result<R, Str>\n}\n",
            "R(...) makes a R, so R.new returns one",
        ),
        (
            "interface P {\n    record R { x: Int }\n    fn R.f(self) -> Int\n}\n",
            "line 4: R.f: a function of a type in interface P is one of its own resources (a WIT resource)",
        ),
        (
            "interface P {\n    resource R\n}\nprovide Q {\n    fn f(r: R) {}\n}\n",
            "line 6: R is a resource of a contract only (interface P): nothing here serves it",
        ),
        (
            "interface P {\n    resource R\n    record Pair { r: R, n: U32 }\n    fn g(p: Pair)\n}\n",
            "line 5: P.g: p holds resources, which a call cannot lend inside another value: mark it own",
        ),
        (
            "interface P {\n    resource R\n    record Pair { r: R, n: U32 }\n}\nprovide Q {\n    fn f(own p: Pair) -> U32 { p.n }\n}\n",
            "line 6: Q: Pair holds R, and R is a resource of a contract only (interface P)",
        ),
        (
            "interface P {\n    resource R\n}\nprovide Q {\n    enum E { R, S }\n    fn f(r: R) -> E { .S }\n}\n",
            "line 5: Q: R is a resource of a contract only (interface P)",
        ),
        (
            "provide test:abi/Swapper {\n    resource R { x: Int }\n    fn swap() {}\n}\n",
            "line 3: Swapper has no resource R",
        ),
        (
            "provide P {\n    record R { x: Int }\n    fn R.f(self) -> Int { 1 }\n    fn g() {}\n}\n",
            "line 4: R.f: a function of a type in provide P is one of its own classes or resources",
        ),
        (
            "provide P {\n    class C { var x: Int }\n    fn C.new() -> Option<C> { None }\n}\n",
            "C(...) makes a C, so C.new returns one",
        ),
        (
            "provide P {\n    fn f(own n: Int) {}\n}\n",
            "n is own, so it holds resources of this package's contracts",
        ),
        (
            "provide P {\n    class C { var x: Int }\n    fn take(own c: C) {}\n}\n",
            "line 4: P.take: c is a class, which is shared, not given: leave out own",
        ),
        (
            "provide P {\n    resource R { x: Int }\n    fn R.new() -> R { R { x: 1 } }\n    fn close_all(rs: List<R>) {}\n}\n",
            "line 5: P.close_all: rs holds resources, which a call cannot lend inside another value: mark it own",
        ),
        (
            "provide Points {\n    enum Shape { Dot }\n    fn shape() -> Shape { .Dot }\n}\n",
            "Points.shape and the type Shape would have the same WIT name, shape",
        ),
        ("let x = 1\n", "defines and serves nothing"),
        (
            "interface Rng {\n    fn read(n: U32) -> Bytes { Bytes() }\n}\n",
            "an interface is a contract, so read has no body here",
        ),
        (
            "provide Rng {\n    fn read(n: U32) -> Bytes\n}\n",
            "Rng.read has no body",
        ),
        ("provide Rng {\n}\n", "provide Rng has no functions to serve"),
        ("interface Rng {\n}\n", "interface Rng is empty"),
        (
            "interface test:abi/Swapper {\n    fn swap()\n}\n",
            "an interface block defines a contract, so it has a name",
        ),
        (
            "provide test:abi/Swapper {\n    fn swap() {}\n    fn twice() {}\n}\n",
            "line 4: Swapper has no function twice",
        ),
        (
            "provide test:abi/Swapper {\n    record R { x: Int }\n    fn swap() {}\n}\n",
            "Swapper's types come with its contract",
        ),
        (
            "provide test:abi/Swapper {\n    fn swap(_n: Int) {}\n}\n",
            "the world exports Swapper.swap, so the file needs a static function fn Swapper.swap(...)",
        ),
        (
            "provide test:abi/Swapping {\n    fn swap() {}\n}\n",
            "line 2: test:abi@0.1.0 has no interface Swapping",
        ),
        (
            "provide test:abi/swapper {\n    fn swap() {}\n}\n",
            "`swapper` is how WIT writes it",
        ),
        (
            "provide test:pkg/Points {\n    fn swap() {}\n}\n",
            "test:pkg/Points is this package's own: serve it with provide Points",
        ),
        (
            "provide Points {\n    fn f() -> Int { 1 }\n}\nprovide Points {\n    fn g() -> Int { 1 }\n}\n",
            "the file has two blocks named Points",
        ),
        (
            "interface Archive {\n    fn keep(n: U32) -> Bool\n}\nprovide P {\n    fn f(n: U32) -> Str { \"{Archive.keep(n)}\" }\n}\n",
            "line 6: Archive.keep is a contract only (interface Archive): nothing here serves it",
        ),
        (
            "provide P {\n    async fn f() -> Int { 1 }\n}\n",
            "line 3: whether a function here can wait follows from its code: write fn, without async",
        ),
        (
            "provide test:abi/Waiter {\n    fn wait(n: U32 = 1) -> U32 { n }\n}\n",
            "the world exports Waiter.wait, and its callers go by the world: n has no default 1 there, so leave it out",
        ),
        (
            "provide P {\n    fn f(from: Str, to: Str) -> Str { from + to }\n    fn g() -> Str { P.f(\"a\", \"b\") }\n}\n",
            "line 4: name this argument of P.f, as from: ...",
        ),
    ];
    for (body, want) in cases {
        let source = format!("{head}{body}");
        let err = crate::wit::world_in(&source, resolve.clone(), &packages)
            .and_then(|(_, _, desc, _)| crate::module::Module::check(&desc).map(|_| ()))
            .err()
            .unwrap_or_else(|| panic!("{body:?} is refused"));
        assert!(err.contains(want), "{body:?}: {err}");
    }
    // A package file may name a used interface its own way, call it only in a
    // string, and have a contract function with no result; a comment
    // above a one-line type documents the type alone.
    let source = format!(
        "{head}use test:abi/Host as H\n/// One.\ninterface Archive {{ fn clear() }}\nprovide P {{\n    /// A point.\n    record Pt {{ x: U32, y: U32 }}\n    fn f(p: Pt) -> Str {{ \"{{p.x}}{{H.echo_char('q')}}\" }}\n}}\n"
    );
    let file = crate::wit::package_file(&source, "p.sq", resolve.clone()).unwrap();
    crate::module::Module::check(&file.desc).unwrap();
    let wit = file.wit.unwrap();
    assert!(
        wit.contains("/// One.\ninterface archive {\n  clear: func();"),
        "{wit}"
    );
    assert!(
        wit.contains("  /// A point.\n  record pt {\n    x: u32,\n    y: u32,\n  }"),
        "{wit}"
    );
    let err = super::module("package test:pkg@0.1.0\nprovide P {\n    fn f() -> Int { 1 }\n}\n")
        .err()
        .unwrap();
    assert!(err.contains("squire-mkimage"), "{err}");
}

/// What a file's `use` lines can get wrong, each with a message that
/// says what to do.
#[test]
fn every_provider_can_have_any_result() {
    let (resolve, packages) = world_wit();
    let source = r#"use every test:abi/Shelf
use every test:abi/Books

fn run(_args: List<Str>) -> Result<Nil, Str> {
    for shelf in Shelf.providers() {
        let is_ok = shelf.check() is Ok(_) && shelf.size() is Ok(_)
        shelf.clear()?
        print("{is_ok} {shelf.first().pages} {Books.providers().len()}")
    }
    Ok(nil)
}
"#;
    let (_, _, desc, _) = crate::wit::world_in(source, resolve, &packages).unwrap();
    crate::module::Module::check(&desc).unwrap();
}

#[test]
fn use_lines_are_checked() {
    let (resolve, packages) = world_wit();
    let run = "fn run(_args: List<Str>) -> Result<Nil, Str> {\n    Host.nothing()\n    Ok(nil)\n}\n";
    let cases = [
        (
            "use test:abi/Host\nuse test:abi/Waiter\n",
            "line 2: the file uses test:abi/Waiter but never calls it",
        ),
        (
            "use test:nope/Host\n",
            "line 1: there is no WIT package test:nope; test has test:abi",
        ),
        (
            "use test:abi/Hostess\n",
            "line 1: test:abi@0.1.0 has no interface Hostess; it has",
        ),
        (
            "use test:abi/Host@0.2\n",
            "line 1: no version of WIT package test:abi fits @0.2",
        ),
        (
            "use test:abi/Host\nuse test:abi/Host\n",
            "line 2: test:abi/Host is used on line 1 already: to import it twice, give each a name with `as`",
        ),
        (
            "use test:abi/Host as A\nuse test:abi/Host as A\n",
            "line 2: line 1 names an interface A already: give this one another name with `as`",
        ),
        (
            "use test:abi/Host as Waiter for \"a\"\nuse test:abi/Waiter\n",
            "line 2: line 1 names an interface Waiter already: give this one another name with `as`",
        ),
        (
            "use test:abi/Host as Console\n",
            "line 1: the file has an interface Console already, squire:console/console@0.1.0: give this one another name with `as`",
        ),
        (
            "use test:res/Host as A\nuse test:res/Host as B\n",
            "line 1: test:res/Host is imported twice, and it defines resources",
        ),
        (
            "use test:abi/Host\nuse every test:abi/Host as Hosts\n",
            "line 2: test:abi/Host is used on line 1 too: a file uses one provider, or each there is",
        ),
        (
            "use every test:res/Host as Hosts\n",
            "line 1: use every test:res/Host: nothing says which provider its [constructor]tally would go to",
        ),
        (
            "use every test:abi/Named\n",
            "line 1: use every test:abi/Named: its function provider-name would hide the one that each provider has",
        ),
        (
            "use every test:abi/Typed\n",
            "line 1: use every test:abi/Typed: it has a type Typed of its own",
        ),
        (
            "use every test:abi/Shelf\nuse test:abi/Books\n",
            "line 2: test:abi/Books comes from each provider of test:abi/Shelf (line 1), which has types from it, so nothing says whose count to call: `use every test:abi/Books` too",
        ),
        (
            "use test:abi/{Host, Waiter} for \"x\"\n",
            "`for` says what one interface is for, not a list",
        ),
        (
            "use test:abi/Host\nuse test:abi/Gadget\n",
            "line 2: test:abi/Gadget has to say what it is for: add `for` and an ID to a use line of its own, such as `use test:abi/Gadget for \"test:gadget\"`",
        ),
        (
            "use test:abi/{Host, Gadget}\n",
            "line 1: test:abi/Gadget has to say what it is for",
        ),
        (
            "use test:abi/Gadget as Toy\n",
            "line 1: test:abi/Gadget has to say what it is for",
        ),
        (
            "world test:abi/no-id\n",
            "world test:abi/no-id: its import test:abi/gadget@0.1.0 has to say what it is for, such as `@external-id(\"test:gadget\")`",
        ),
        (
            "use test:abi/Waiter\nfn f() -> U32 { await Waiter.wait(u32(1)) }\n",
            "line 4: Host is an interface the file does not use: add `use test:abi/Host` or `use test:res/Host` at the top of the file",
        ),
        (
            "use optional http/get\n",
            "only an interface of another component can be optional",
        ),
        (
            "use test:abi/Host as host\n",
            "cannot name the interface: it is a type, so Capitalized",
        ),
        (
            "use test:abi/host\n",
            "`host` is how WIT writes it: name the interface as Squire code calls it, Host",
        ),
        (
            "world test:abi/tester\nuse test:abi/Host\n",
            "a file names a world or uses interfaces, not both",
        ),
        (
            "use test:abi/Host\nfn x() -> Int { 1 }\nuse test:abi/Waiter\n",
            "a use line goes at the top of a file",
        ),
        ("", "this file is a program"),
    ];
    for (head, want) in cases {
        let source = format!("{head}{run}");
        let err = crate::wit::world_in(&source, resolve.clone(), &packages)
            .and_then(|(_, _, desc, _)| crate::module::Module::check(&desc).map(|_| ()))
            .err()
            .unwrap_or_else(|| panic!("{head:?} is refused"));
        assert!(err.contains(want), "{head:?}: {err}");
    }
    // `@0` is any 0.x version, as in Cargo.
    let source = format!("use test:abi/Host@0\n{run}");
    crate::wit::world_in(&source, resolve.clone(), &packages).unwrap();
    // Several interfaces of a package on one line, with a version.
    let source = format!(
        "use test:abi/{{Host, Waiter}}@0.1.0\n{}",
        run.replace(
            "Host.nothing()",
            "Host.nothing()\n    let _ = await Waiter.wait(u32(1))"
        )
    );
    let (_, _, desc, _) = crate::wit::world_in(&source, resolve.clone(), &packages).unwrap();
    crate::module::Module::check(&desc).unwrap();
}

#[test]
fn a_world_s_errors_print_and_trap() {
    use Arg::*;
    let source = abi_source();
    let load_fails = source.replace("Host.nothing()", "Host.nothing()\nlet boom = [1][3]");
    let cases: [(&str, Vec<Step>, &str); 3] = [
        (
            &source,
            vec![("calls", vec![]), ("fail", vec![S32(5)]), ("calls", vec![])],
            "fail: error: index 5 is out of range (the length is 2)",
        ),
        (
            &source,
            vec![("bad-char", vec![])],
            "bad_char: error: char: 55296 is not a character's code point",
        ),
        (
            &load_fails,
            vec![("calls", vec![])],
            "error: index 3 is out of range (the length is 1)",
        ),
    ];
    for (source, steps, error) in cases {
        let printed = worlds_agree(source, &steps);
        let n = printed.len();
        assert_eq!(printed[n - 2..], [error, "trap"], "{printed:#?}");
    }
}

#[test]
fn a_world_s_top_level_code_runs_as_it_starts() {
    let source = abi_source();
    // The kernel's call of the lifecycle's start runs the top-level code,
    // once: the calls after it find it run.
    let started = worlds_agree(
        &source,
        &[("start", vec![]), ("calls", vec![]), ("calls", vec![])],
    );
    let lazily = worlds_agree(&source, &[("calls", vec![]), ("calls", vec![])]);
    assert_eq!(started, lazily);
    // Its error is the start's, not a trap: the kernel fails the instance.
    let load_fails = source.replace("Host.nothing()", "Host.nothing()\nlet boom = [1][3]");
    let printed = worlds_agree(&load_fails, &[("start", vec![]), ("calls", vec![])]);
    assert_eq!(
        printed.last().map(String::as_str),
        Some("start failed: index 3 is out of range (the length is 1)"),
        "{printed:#?}"
    );
    // `?` in the top-level code: an Ok gives its value, an Err fails the
    // start with its message.
    let tries = source.replace(
        "Host.nothing()",
        "Host.nothing()\nlet _got = sure()?\nlet _never = unsure()?\n\nfn sure() -> Result<Int, Str> {\n    Ok(1)\n}\n\nfn unsure() -> Result<Int, Str> {\n    Err(\"no device\")\n}\n",
    );
    let printed = worlds_agree(&tries, &[("start", vec![]), ("calls", vec![])]);
    assert_eq!(
        printed.last().map(String::as_str),
        Some("start failed: no device"),
        "{printed:#?}"
    );
    // Only on a Result whose Err is a Str, and only in a module.
    for (from, to, error) in [
        (
            "Result<Int, Str> {\n    Err(\"no device\")",
            "Result<Int, Int> {\n    Err(1)",
            "whose Err is a Str",
        ),
        (
            "let _never = unsure()?",
            "let _never = Some(1)?",
            "on a Result whose Err is a Str",
        ),
    ] {
        let source = tries.replace(from, to);
        let (resolve, packages) = world_wit();
        let (_, _, desc, _) = crate::wit::world_in(&source, resolve, &packages).unwrap();
        let err = crate::module::Module::check(&desc).err().expect("an error");
        assert!(err.contains(error), "{err}");
    }
    let (mut checker, _) = Checker::new();
    let err = checker
        .code("let _x = Ok(1)?", 1, None)
        .err()
        .expect("an error")
        .message();
    assert!(err.contains("works only inside a function"), "{err}");
    // Without the WIT of the lifecycle it gets Squire's own.
    let clock = world_dir().join("../../wit/clock.wit");
    let (wit, packages) = crate::wit::load_wits(&[&world_dir(), &clock]).unwrap();
    let (_, _, _, names) = crate::wit::world_in(&source, wit.clone(), &packages).unwrap();
    assert_eq!(
        names.lifecycle.as_deref(),
        Some("squire:lifecycle/lifecycle@0.1.0#start")
    );
    crate::wit::component_in(&source, wit, &packages).unwrap();
    // Every file's component exports it: a named world's, an app's and
    // a package file's.
    for file in ["uses.sq", "twice.sq", "package.sq", "respkg.sq"] {
        let other = std::fs::read_to_string(world_dir().join(file)).unwrap();
        for source in [&source, &other] {
            let (resolve, packages) = world_wit();
            let (_, _, _, names) = crate::wit::world_in(source, resolve, &packages).unwrap();
            assert_eq!(
                names.lifecycle.as_deref(),
                Some("squire:lifecycle/lifecycle@0.1.0#start")
            );
        }
    }
}

/// A service whose graph configures it: it serves an interface, and init runs
/// it with its words.
#[test]
fn a_package_file_can_be_an_app_too() {
    let source = r#"package test:both@0.1.0
var greeting = "none"
provide test:abi/Swapper {
    fn swap() { print(greeting) }
}
fn run(args: List<Str>) -> Result<Nil, Str> {
    greeting = args[1]
    Ok(nil)
}
"#;
    let steps = [
        ("swap", vec![]),
        ("run", vec![Arg::Strs(vec!["both", "hello"])]),
        ("swap", vec![]),
    ];
    let printed = worlds_agree(source, &steps);
    assert_eq!(printed.first().unwrap(), "none");
    assert_eq!(printed.last().unwrap(), "hello");
    let exports = |source: &str| {
        let (resolve, packages) = world_wit();
        crate::wit::world_in(source, resolve, &packages).map(|(_, _, _, names)| names.exports)
    };
    assert_eq!(exports(source).unwrap(), ["run", "test:abi/swapper@0.1.0#swap"]);
    // Another function of that name is the file's own.
    let own = source.replace("args: List<Str>", "args: List<Str>, _n: Int");
    assert_eq!(exports(&own).unwrap(), ["test:abi/swapper@0.1.0#swap"]);
}

#[test]
fn without_a_console_print_prints_nowhere() {
    let source = "world test:abi/quiet

print(\"nowhere\")

fn calls() -> U32 {
    print(\"still nowhere\")
    u32(Host.many(u8(1), 0.0, None, .Dot, f: true))
}
";
    // The world exports more: the file needs them all.
    let rest = abi_source();
    let rest = &rest[rest.find("fn make_all").unwrap()..];
    let rest = rest.replace("fn calls() -> U32 {\n    count\n}", "");
    let source = format!(
        "{source}\nvar count: U32 = u32(0)\n{}",
        rest.replace("Console.print", "print")
    );
    let printed = worlds_agree(&source, &[("calls", vec![]), ("fail", vec![Arg::S32(9)])]);
    assert_eq!(printed, ["trap"]);
}

#[test]
fn a_world_s_resources_drop_as_in_the_repl() {
    let source = std::fs::read_to_string(world_dir().join("drops.sq")).unwrap();
    let printed = worlds_agree(&source, &[("swap", vec![]), ("swap", vec![])]);
    assert_eq!(
        printed,
        [
            "closing made",
            "started",
            "closing first",
            "swapped",
            "closing second",
            "closing third",
            "swapped",
            "closing fourth",
            "closing third",
        ]
    );
}

/// Every name in the module's name section, as "kind index name", with
/// locals and fields as "kind owner.index name".
fn names(wasm: &[u8]) -> Vec<String> {
    use wasmparser::{KnownCustom, Name, Parser, Payload};
    let mut out = Vec::new();
    for payload in Parser::new(0).parse_all(wasm) {
        let Payload::CustomSection(c) = payload.expect("the module parses") else {
            continue;
        };
        let KnownCustom::Name(reader) = c.as_known() else {
            continue;
        };
        for name in reader {
            let direct = |kind: &str, map: wasmparser::NameMap<'_>, out: &mut Vec<String>| {
                for naming in map {
                    let naming = naming.expect("a name");
                    out.push(format!("{kind} {} {}", naming.index, naming.name));
                }
            };
            let indirect = |kind: &str, map: wasmparser::IndirectNameMap<'_>, out: &mut Vec<String>| {
                for owner in map {
                    let owner = owner.expect("names");
                    for naming in owner.names {
                        let naming = naming.expect("a name");
                        out.push(format!("{kind} {}.{} {}", owner.index, naming.index, naming.name));
                    }
                }
            };
            match name.expect("a name subsection") {
                Name::Function(map) => direct("func", map, &mut out),
                Name::Type(map) => direct("type", map, &mut out),
                Name::Global(map) => direct("global", map, &mut out),
                Name::Data(map) => direct("data", map, &mut out),
                Name::Tag(map) => direct("tag", map, &mut out),
                Name::Local(map) => indirect("local", map, &mut out),
                Name::Field(map) => indirect("field", map, &mut out),
                _ => {}
            }
        }
    }
    out
}

#[test]
fn small_functions_are_compiled_in_place() {
    let source = "class Reader { text: Str, var at: Int }\n\
        fn Reader.peek(self, n: Int) -> U8 {\n\
            let at = self.at + n\n\
            if at < self.text.byte_len() { self.text.byte_at(at) } else { 0 }\n\
        }\n\
        fn Reader.word(self) -> Int {\n\
            while self.peek(0).is_ascii_alphanumeric() { self.at += 1 }\n\
            self.at\n\
        }\n\
        fn down(n: Int) -> Int { if n <= 0 { n } else { down(n - 1) } }\n\
        fn value(n: Int) -> Int { n + 1 }\n\
        print(Reader { text: \"ab1 c\", at: 0 }.word(), down(3), value(1), [1].iter().map(value).to_list())\n";
    let wasm = super::module(source).unwrap();
    let names = names(&wasm);
    let has = |name: &str| {
        names
            .iter()
            .any(|n| n.starts_with("func ") && n.ends_with(&format!(" {name}")))
    };
    // Only what has a loop, calls itself or is a value is a function.
    assert!(has("Reader.word") && has("down") && has("value"), "{names:?}");
    for name in ["Reader.peek", "U8.is_ascii_alphanumeric", "U8.is_ascii_digit"] {
        assert!(!has(name), "{name} is a function: {names:?}");
    }
}

#[test]
fn lists_of_equal_items_are_filled_at_once() {
    let has = |source: &str, name: &str| {
        let names = names(&super::module(source).unwrap());
        names
            .iter()
            .any(|n| n.starts_with("func ") && n.contains(&format!(" {name}<")))
    };
    // With a number that the compiler knows, there is no function at all.
    for code in ["[0].repeat(9)", "[\"a\"].repeat(N)", "[N + 1].repeat(N)"] {
        let source = format!("let N = 40\nprint({code}.len())\n");
        assert!(!has(&source, "List.repeat"), "{code}");
        assert!(!has(&source, "filled"), "{code}");
    }
    // It knows how many cases an enum has, too, and never makes the list of them.
    for code in [
        "print([0].repeat(Side.cases().len()))",
        "let N = Side.cases().len()\nprint([0].repeat(N))",
        "print([0].repeat(Side.Right.index()))",
    ] {
        let source = format!("enum Side {{ Left, Right }}\n{code}\n");
        for name in ["List.repeat", "filled"] {
            assert!(!has(&source, name), "{code}");
        }
        let names = names(&super::module(&source).unwrap());
        assert!(!names.iter().any(|n| n.contains(" case.")), "{code}: {names:?}");
    }
    assert!(has("for n in 0..3 { print([0].repeat(n).len()) }", "filled"));
    // A program's own is a function like any other.
    let own = "fn List<T>.repeat(self, n: Int) -> List<T> { var out = []\nfor _ in 0..n { out.push(self[0]) }\nout }\n\
        print([5].repeat(2))";
    assert!(has(own, "List.repeat"));
}

/// How many calls of function values the module's code holds.
fn calls_of_values(wasm: &[u8]) -> usize {
    use wasmparser::{Operator, Parser, Payload};
    let payloads = Parser::new(0).parse_all(wasm);
    let bodies = payloads.filter_map(|payload| match payload.expect("the module parses") {
        Payload::CodeSectionEntry(body) => Some(body),
        _ => None,
    });
    bodies
        .flat_map(|body| body.get_operators_reader().expect("code").into_iter())
        .filter(|op| matches!(op, Ok(Operator::CallRef { .. })))
        .count()
}

#[test]
fn a_named_function_is_called_as_itself_in_a_loop() {
    let calls = |f: &str| {
        let source = format!(
            "record P {{ x: Int }}\nfn P.size(self) -> Int {{ self.x }}\nfn size(p: P) -> Int {{ p.x }}\n\
             print([P {{ x: 1 }}].iter().map({f}).filter(fn(n) {{ n > 0 }}).sum())"
        );
        calls_of_values(&super::module(&source).unwrap())
    };
    let written_out = calls("fn(p) { p.size() }");
    assert_eq!((calls("P.size"), calls("size")), (written_out, written_out));
}

#[test]
fn a_message_is_made_only_where_it_is_used() {
    // Making this one fails, so that it was made shows.
    let start = "fn long() -> Str { bytes(200_000_000).utf8().ok_or(\"\").expect(\"\") }\n\
        fn found(n: Int) -> Option<Int> { if n > 0 { Some(n) } else { None } }\n";
    let program = |code: &str| {
        format!(
            "{start}fn go() -> Result<Nil, Str> {{ let a = long()\nprint(a.byte_len())\n{code}\nOk(nil) }}\nprint(go())"
        )
    };
    for code in [
        "print(found(1).ok_or(\"{a}{a}\")?)",
        "print(found(1).expect(\"{a}{a}\"))",
        "let r: Result<Int, Str> = Ok(1)\nprint(r.expect(\"{a}{a}\"))",
        "assert(a != \"\", \"{a}{a}\")",
    ] {
        let run = compiled(&program(code));
        assert!(run.1.is_none(), "{code}: {:?}", run.1);
        let used = code
            .replace("found(1)", "found(0)")
            .replace("Ok(1)", "Err(\"no\")")
            .replace("!=", "==");
        assert!(compiled(&program(&used)).1.is_some(), "{used}");
    }
    // What can fail, or that the code changes before it is used, is made first.
    for code in [
        "let xs = [1]\nprint(found(1).ok_or(\"{xs[1]}\")?)",
        "print(found(1).ok_or(str(1 / 0))?)",
    ] {
        assert!(compiled(&program(code)).1.is_some(), "{code}");
    }
}

#[test]
fn a_function_with_big_defaults_is_not_small() {
    let numbers = vec!["1"; 100].join(", ");
    let source = format!(
        "record Big {{ a: Int, xs: List<Int> = [{numbers}] }}\n\
         record Little {{ a: Int, b: Int = 2 }}\n\
         fn big(a: Int) -> Big {{ Big {{ a }} }}\n\
         fn little(a: Int) -> Little {{ Little {{ a }} }}\n\
         print(big(1).a, little(1).b)\n"
    );
    let names = names(&super::module(&source).unwrap());
    let has = |name: &str| {
        names
            .iter()
            .any(|n| n.starts_with("func ") && n.ends_with(&format!(" {name}")))
    };
    assert!(has("big") && !has("little"), "{names:?}");
}

#[test]
fn the_module_names_what_it_defines() {
    let source = "record Point { x: Int, y: Int }
fn norm<T>(p: Point, f: fn(Int) -> T) -> T {
    var sum = p.x + p.y
    while sum < 0 { sum += 1 }
    await f(sum)
}
const origin = Point { x: 0, y: 0 }
print(norm(origin, fn(n) { \"{n}\" }))";
    let wasm = super::module(source).expect("it compiles");
    let names = names(&wasm);
    let func = |name: &str| {
        names
            .iter()
            .find_map(|n| n.strip_prefix("func ")?.strip_suffix(&format!(" {name}")))
            .unwrap_or_else(|| panic!("no function named {name} in {names:#?}"))
            .to_string()
    };
    let has = |line: String| assert!(names.contains(&line), "no {line} in {names:#?}");
    // The program's own: a generic function's copy, its parameters and
    // locals, the closure, main, run, globals, types and their fields.
    let norm = func("norm<Str>");
    has(format!("local {norm}.0 p"));
    has(format!("local {norm}.1 f"));
    assert!(
        names
            .iter()
            .any(|n| n.starts_with(&format!("local {norm}.")) && n.ends_with(" sum")),
        "no local sum in norm: {names:#?}"
    );
    func("main.1.fn#1");
    func("main");
    func("run");
    assert!(
        names
            .iter()
            .any(|n| n.starts_with("global ") && n.ends_with(" origin"))
    );
    assert!(
        names
            .iter()
            .any(|n| n.starts_with("global ") && n.ends_with(" origin.set"))
    );
    let point = names
        .iter()
        .find_map(|n| n.strip_prefix("type ")?.strip_suffix(" Point"))
        .expect("the type Point is named");
    has(format!("field {point}.0 x"));
    has(format!("field {point}.1 y"));
    assert!(
        names
            .iter()
            .any(|n| n.starts_with("type ") && n.ends_with(" fn(Int) -> Str"))
    );
    assert!(
        names
            .iter()
            .any(|n| n.starts_with("data ") && n.ends_with(" texts"))
    );
    // The runtime's, from rt.wat, start with `rt.`.
    func("rt.concat");
    has("tag 0 rt.fail".into());
    assert!(
        names
            .iter()
            .any(|n| n.starts_with("field ") && n.ends_with(" len"))
    );
    // Every function the program adds has a name of its own, not the
    // `func.N` stand-in.
    assert!(
        !names
            .iter()
            .any(|n| n.starts_with("func ") && n.contains(" func.")),
        "a function went unnamed: {names:#?}"
    );
    // No index is named twice.
    let mut seen = std::collections::HashSet::new();
    for name in &names {
        let (kind_index, _) = name.rsplit_once(' ').expect("kind index name");
        let key = name.splitn(3, ' ').take(2).collect::<Vec<_>>().join(" ");
        assert!(seen.insert(key), "{kind_index} is named twice in {names:#?}");
    }
}

// Resources across the boundary (`lang/worlds/res.sq`): the host's
// tallies, which the file imports, and the file's counters and files,
// which it exports. Both ways, what the host and the file print shows
// when each resource drops, and must be the same.

/// An argument for a step of the resource test.
#[derive(Clone, Copy)]
enum RArg {
    U32(u32),
    U64(u64),
    Str(&'static str),
    /// What step `i` gave: a resource, moved or lent as the export's
    /// parameter says.
    Res(usize),
}

/// A call of an export (by its WIT name), or of the host's own:
/// "new-tally" (a tally of the host's), "drop" (drop a resource a step
/// gave the host).
type RStep = (&'static str, Vec<RArg>);

/// A borrow handle of the host's tally, in the interpreter's harness.
const BORROWED: u32 = 0x8000_0000;

/// The host's tallies.
#[derive(Default)]
struct Tallies {
    totals: std::collections::BTreeMap<u32, u32>,
    next: u32,
}

impl Tallies {
    fn make(&mut self, start: u32, lines: &mut Vec<String>) -> u32 {
        self.next += 1;
        self.totals.insert(self.next, start);
        lines.push(format!("host: tally {} at {start}", self.next));
        self.next
    }

    fn add(&mut self, rep: u32, n: u32, lines: &mut Vec<String>) -> u32 {
        let total = self.totals.get_mut(&rep).expect("a live tally");
        *total += n;
        lines.push(format!("host: tally {rep} + {n} = {total}"));
        *total
    }

    fn drop(&mut self, rep: u32, lines: &mut Vec<String>) {
        self.totals.remove(&rep).expect("a live tally");
        lines.push(format!("host: tally {rep} dropped"));
    }
}

fn res_source() -> String {
    std::fs::read_to_string(world_dir().join("res.sq")).unwrap()
}

/// The resource test interpreted: the host's handles are the tallies'
/// numbers (with [`BORROWED`] set when lent), and the file's are its
/// representations plus 1000.
fn res_interpreted(source: &str, steps: &[RStep]) -> Vec<String> {
    use crate::abi::{Abi, AbiType, imported_handle, imported_resource};
    use crate::module::{Boundary, Intrinsics};
    use crate::value::Value;
    use std::cell::RefCell;
    use std::rc::Rc;

    struct Handles;
    impl Intrinsics for Handles {
        fn resource_new(&mut self, _: u32, rep: u32) -> Result<u32, String> {
            Ok(rep + 1000)
        }
        fn resource_rep(&mut self, _: u32, handle: u32) -> Result<u32, String> {
            Ok(handle - 1000)
        }
        fn resource_drop(&mut self, _: u32, _: u32) -> Result<(), String> {
            Ok(())
        }
    }

    let (resolve, packages) = world_wit();
    let (_, _, desc, _) = crate::wit::world_in(source, resolve, &packages).expect("the world");
    let desc = Rc::new(desc);
    let lines = Rc::new(RefCell::new(Vec::<String>::new()));
    let tallies = Rc::new(RefCell::new(Tallies::default()));
    let mut module = crate::module::Module::check(&desc).unwrap_or_else(|e| panic!("it checks: {e}"));
    let host: Rc<dyn crate::interp::Host> = {
        let (desc, lines, tallies) = (desc.clone(), lines.clone(), tallies.clone());
        Rc::new(move |import: u32, args: Vec<Value>| {
            let func = &desc.imports[import as usize];
            let mut lines = lines.borrow_mut();
            let mut tallies = tallies.borrow_mut();
            let handle = |v: &Value| imported_handle("Tally", v).expect("a tally");
            let int = |v: &Value| v.int().expect("an int").1 as u32;
            let u32_value = |n: u32| Value::of_int(crate::types::Width::U32, n.into()).unwrap();
            let result = match (func.interface.as_deref(), func.name.as_str()) {
                (Some("console"), "print") => {
                    lines.push(args[0].display());
                    Value::Nil
                }
                (_, "new") => imported_resource("Tally", tallies.make(int(&args[0]), &mut lines)),
                (_, "add") => u32_value(tallies.add(handle(&args[0]) & !BORROWED, int(&args[1]), &mut lines)),
                (_, "absorb") => {
                    let other = handle(&args[1]);
                    let n = tallies.totals[&other];
                    tallies.drop(other, &mut lines);
                    u32_value(tallies.add(handle(&args[0]) & !BORROWED, n, &mut lines))
                }
                (_, "peek") => u32_value(tallies.totals[&(handle(&args[0]) & !BORROWED)]),
                (_, "drop") => {
                    let h = handle(&args[0]);
                    if h & BORROWED == 0 {
                        tallies.drop(h, &mut lines);
                    }
                    Value::Nil
                }
                (_, "tallies") => Value::list(
                    (0..int(&args[0]))
                        .map(|_| imported_resource("Tally", tallies.make(0, &mut lines)))
                        .collect(),
                ),
                (_, "named") => {
                    let tally = imported_resource("Tally", tallies.make(7, &mut lines));
                    let fields: Vec<(Rc<str>, Value)> =
                        vec![("name".into(), args[0].clone()), ("tally".into(), tally)];
                    Value::Record(Rc::new(crate::value::Record {
                        name: "Pair".into(),
                        fields: fields.into(),
                        owns: true,
                    }))
                }
                (_, "maybe") => match args[0] {
                    Value::Bool(true) => Value::Case(
                        "Option.Some".into(),
                        Some(crate::value::Held::new(imported_resource(
                            "Tally",
                            tallies.make(3, &mut lines),
                        ))),
                    ),
                    _ => Value::Case("Option.None".into(), None),
                },
                (_, "sum") => {
                    let Value::List(ts) = &args[0] else {
                        panic!("a list")
                    };
                    let mut sum = 0;
                    for t in ts.borrow().iter() {
                        let h = handle(t);
                        sum += tallies.totals[&h];
                        tallies.drop(h, &mut lines);
                    }
                    u32_value(sum)
                }
                (_, "flip") => {
                    let Value::Tuple(t) = &args[0] else {
                        panic!("a tuple")
                    };
                    Value::tuple(vec![t.parts[1].clone(), t.parts[0].clone()])
                }
                (_, name) => panic!("no import {name}"),
            };
            // Through the boundary, as the import's result.
            Ok(match &func.result {
                Some(ty) => through(&desc, ty, &result).expect("a result of its type"),
                None => result,
            })
        })
    };
    let print: Rc<dyn Fn(&str)> = {
        let lines = lines.clone();
        Rc::new(move |line: &str| lines.borrow_mut().extend(line.lines().map(without_place)))
    };
    let abi = Abi { defs: &desc.types };
    let mut mem = Scratch::default();
    // What each step gave the host: a handle, or a value.
    let mut results: Vec<Result<u32, Value>> = Vec::new();
    let mut started = false;
    let fail = |e: String, lines: &RefCell<Vec<String>>| {
        lines.borrow_mut().push(without_place(&e));
        lines.borrow_mut().push("trap".into());
    };
    for (name, args) in steps {
        match *name {
            "new-tally" => {
                let RArg::U32(start) = args[0] else {
                    panic!("a start")
                };
                results.push(Ok(tallies.borrow_mut().make(start, &mut lines.borrow_mut())));
                continue;
            }
            "drop" => {
                let RArg::Res(i) = args[0] else {
                    panic!("a resource")
                };
                let Ok(handle) = results[i] else {
                    panic!("a handle")
                };
                if handle >= 1000 {
                    let t = desc.exported_resources().next().expect("one").0;
                    let (t, name) = desc
                        .exported_resources()
                        .find(|(t, _)| module.tables.get(*t, handle - 1000).is_ok())
                        .unwrap_or((t, ""));
                    if let Err(e) = module.dtor(t, name, handle - 1000) {
                        fail(e, &lines);
                        break;
                    }
                } else {
                    tallies.borrow_mut().drop(handle, &mut lines.borrow_mut());
                }
                results.push(Err(Value::Nil));
                continue;
            }
            _ => {}
        }
        if !started {
            started = true;
            if let Err(e) = module.start(host.clone(), print.clone()) {
                fail(e, &lines);
                break;
            }
        }
        let index = desc
            .exports
            .iter()
            .position(|f| f.squire_name(&desc) == res_export(name))
            .unwrap_or_else(|| panic!("no export {name}"));
        let func = desc.exports[index].clone();
        let mut values = Vec::new();
        for (ty, arg) in func.params.iter().zip(args) {
            values.push(match (*arg, ty) {
                (RArg::U32(n), _) => Value::of_int(crate::types::Width::U32, n.into()).unwrap(),
                (RArg::U64(n), _) => Value::of_bits(crate::types::Width::U64, n),
                (RArg::Str(s), _) => Value::str(s),
                (RArg::Res(i), ty) => {
                    let Ok(handle) = results[i] else {
                        panic!("a handle")
                    };
                    let bits = match ty {
                        AbiType::Borrow(t) if handle >= 1000 => {
                            let _ = t;
                            handle - 1000
                        }
                        AbiType::Borrow(_) => handle | BORROWED,
                        _ => handle,
                    };
                    let mut boundary = Boundary {
                        mem: &mut mem,
                        tables: &mut module.tables,
                        intrinsics: &mut Handles,
                    };
                    abi.lift_flat(&mut boundary, ty, &mut &[u64::from(bits)][..], false)
                        .expect("a resource")
                }
            });
        }
        let outcome = module.call(index, values).and_then(|value| match &func.result {
            Some(ty @ (AbiType::Own(_) | AbiType::Borrow(_))) => {
                let mut boundary = Boundary {
                    mem: &mut mem,
                    tables: &mut module.tables,
                    intrinsics: &mut Handles,
                };
                let mut flat = Vec::new();
                abi.lower_flat(&mut boundary, ty, &value, &mut flat, &mut Vec::new())
                    .map_err(|e| format!("{}: its result: {e}", func.name))?;
                Ok(Ok(flat[0] as u32))
            }
            Some(ty) => {
                let value =
                    through(&desc, ty, &value).map_err(|e| format!("{}: its result: {e}", func.name))?;
                lines.borrow_mut().push(format!("{name} gave {}", value.repr()));
                Ok(Err(value))
            }
            None => Ok(Err(value)),
        });
        match outcome {
            Ok(result) => results.push(result),
            Err(e) => {
                fail(e, &lines);
                break;
            }
        }
    }
    lines.borrow().clone()
}

/// An export's Squire name, from the name a step calls it by.
fn res_export(name: &str) -> String {
    let squire = |s: &str| s.replace('-', "_");
    if let Some(ty) = name.strip_prefix("[constructor]") {
        return format!("{}.new", crate::module::type_name(ty));
    }
    if let Some(rest) = name
        .strip_prefix("[method]")
        .or_else(|| name.strip_prefix("[static]"))
    {
        let (ty, f) = rest.split_once('.').expect("type.name");
        return format!("{}.{}", crate::module::type_name(ty), squire(f));
    }
    squire(name)
}

/// The resource test compiled, as a component in Wasmtime.
fn res_compiled(source: &str, steps: &[RStep]) -> Vec<String> {
    use wasmtime::component::{
        Component, Linker as ComponentLinker, Resource, ResourceAny, ResourceType, Val,
    };

    struct Tally;

    #[derive(Default)]
    struct Host {
        lines: Vec<String>,
        tallies: Tallies,
    }

    fn own(store: &mut wasmtime::StoreContextMut<'_, Host>, rep: u32) -> Val {
        let any =
            ResourceAny::try_from_resource(Resource::<Tally>::new_own(rep), &mut *store).expect("a resource");
        Val::Resource(any)
    }

    fn rep(store: &mut wasmtime::StoreContextMut<'_, Host>, val: &Val) -> (u32, bool) {
        let Val::Resource(any) = val else {
            panic!("a resource")
        };
        let owned = any.owned();
        let r: Resource<Tally> = any.try_into_resource(&mut *store).expect("a tally");
        (r.rep(), owned)
    }

    /// Drop the host's tally `val`, given to it.
    fn drop_given(store: &mut wasmtime::StoreContextMut<'_, Host>, val: &Val) -> u32 {
        let (rep, owned) = rep(store, val);
        assert!(owned, "given for good");
        let data = store.data_mut();
        let total = data.tallies.totals[&rep];
        data.tallies.drop(rep, &mut data.lines);
        total
    }

    let (resolve, packages) = world_wit();
    let wasm =
        crate::wit::component_in(source, resolve, &packages).unwrap_or_else(|e| panic!("it compiles: {e}"));
    let engine = engine();
    let component = Component::new(&engine, &wasm).expect("the component compiles");
    let mut linker = ComponentLinker::<Host>::new(&engine);
    // A world file prints through its world's console, a package file
    // through the system's.
    for console in ["test:res/console@0.1.0", "squire:console/console@0.1.0"] {
        linker
            .instance(console)
            .unwrap()
            .func_new("print", |mut store, _, params, _| {
                let Val::String(line) = &params[0] else {
                    panic!("a string")
                };
                store.data_mut().lines.push(line.clone());
                Ok(())
            })
            .unwrap();
    }
    let mut host = linker.instance("test:res/host@0.1.0").unwrap();
    host.resource("tally", ResourceType::host::<Tally>(), |mut store, rep| {
        let data = store.data_mut();
        data.tallies.drop(rep, &mut data.lines);
        Ok(())
    })
    .unwrap();
    host.func_new("[constructor]tally", |mut store, _, params, results| {
        let Val::U32(start) = params[0] else {
            panic!("a u32")
        };
        let data = store.data_mut();
        let rep = data.tallies.make(start, &mut data.lines);
        results[0] = own(&mut store, rep);
        Ok(())
    })
    .unwrap();
    host.func_new("[method]tally.add", |mut store, _, params, results| {
        let (rep, _) = rep(&mut store, &params[0]);
        let Val::U32(n) = params[1] else { panic!("a u32") };
        let data = store.data_mut();
        results[0] = Val::U32(data.tallies.add(rep, n, &mut data.lines));
        Ok(())
    })
    .unwrap();
    host.func_new("[method]tally.absorb", |mut store, _, params, results| {
        let (to, _) = rep(&mut store, &params[0]);
        let n = drop_given(&mut store, &params[1]);
        let data = store.data_mut();
        results[0] = Val::U32(data.tallies.add(to, n, &mut data.lines));
        Ok(())
    })
    .unwrap();
    host.func_new("[static]tally.peek", |mut store, _, params, results| {
        let (rep, _) = rep(&mut store, &params[0]);
        results[0] = Val::U32(store.data().tallies.totals[&rep]);
        Ok(())
    })
    .unwrap();
    host.func_new("tallies", |mut store, _, params, results| {
        let Val::U32(n) = params[0] else { panic!("a u32") };
        let mut items = Vec::new();
        for _ in 0..n {
            let data = store.data_mut();
            let rep = data.tallies.make(0, &mut data.lines);
            items.push(own(&mut store, rep));
        }
        results[0] = Val::List(items);
        Ok(())
    })
    .unwrap();
    host.func_new("named", |mut store, _, params, results| {
        let data = store.data_mut();
        let rep = data.tallies.make(7, &mut data.lines);
        let tally = own(&mut store, rep);
        results[0] = Val::Record(vec![("name".into(), params[0].clone()), ("tally".into(), tally)]);
        Ok(())
    })
    .unwrap();
    host.func_new("maybe", |mut store, _, params, results| {
        results[0] = Val::Option(match params[0] {
            Val::Bool(true) => {
                let data = store.data_mut();
                let rep = data.tallies.make(3, &mut data.lines);
                Some(Box::new(own(&mut store, rep)))
            }
            _ => None,
        });
        Ok(())
    })
    .unwrap();
    host.func_new("sum", |mut store, _, params, results| {
        let Val::List(ts) = &params[0] else {
            panic!("a list")
        };
        let mut sum = 0;
        for t in ts {
            sum += drop_given(&mut store, t);
        }
        results[0] = Val::U32(sum);
        Ok(())
    })
    .unwrap();
    host.func_new("flip", |_, _, params, results| {
        let Val::Tuple(t) = &params[0] else {
            panic!("a tuple")
        };
        results[0] = Val::Tuple(vec![t[1].clone(), t[0].clone()]);
        Ok(())
    })
    .unwrap();
    let mut store = wasmtime::Store::new(&engine, Host::default());
    let instance = linker
        .instantiate(&mut store, &component)
        .expect("it instantiates");
    // The world file's interface, or the package file's.
    let api = ["test:res/api@0.1.0", "test:respkg/store@0.1.0"]
        .into_iter()
        .find_map(|name| instance.get_export_index(&mut store, None, name))
        .expect("the api");
    let mut results: Vec<Val> = Vec::new();
    for (name, args) in steps {
        match *name {
            "new-tally" => {
                let RArg::U32(start) = args[0] else {
                    panic!("a start")
                };
                let mut cx = wasmtime::AsContextMut::as_context_mut(&mut store);
                let data = cx.data_mut();
                let rep = data.tallies.make(start, &mut data.lines);
                results.push(own(&mut cx, rep));
                continue;
            }
            "drop" => {
                let RArg::Res(i) = args[0] else {
                    panic!("a resource")
                };
                let Val::Resource(any) = &results[i] else {
                    panic!("a resource")
                };
                if any.resource_drop(&mut store).is_err() {
                    store.data_mut().lines.push("trap".into());
                    break;
                }
                results.push(Val::Bool(false));
                continue;
            }
            _ => {}
        }
        let index = instance
            .get_export_index(&mut store, Some(&api), name)
            .unwrap_or_else(|| panic!("no export {name}"));
        let func = instance.get_func(&mut store, index).expect("a function");
        let args: Vec<Val> = args
            .iter()
            .map(|a| match *a {
                RArg::U32(n) => Val::U32(n),
                RArg::U64(n) => Val::U64(n),
                RArg::Str(s) => Val::String(s.into()),
                RArg::Res(i) => results[i].clone(),
            })
            .collect();
        let mut out = vec![Val::Bool(false); func.ty(&store).results().len()];
        match ready_with(&Wakers::default(), func.call_async(&mut store, &args, &mut out)) {
            Ok(()) => {
                let result = out.pop().unwrap_or(Val::Bool(false));
                if !out.is_empty() || !matches!(result, Val::Resource(_) | Val::Bool(false)) {
                    let shown = match &result {
                        Val::U32(n) => n.to_string(),
                        Val::U64(n) => n.to_string(),
                        Val::String(s) => format!("{s:?}"),
                        other => format!("{other:?}"),
                    };
                    store.data_mut().lines.push(format!("{name} gave {shown}"));
                }
                results.push(result);
            }
            Err(_) => {
                store.data_mut().lines.push("trap".into());
                break;
            }
        }
    }
    store.into_data().lines
}

/// The resource test both ways: what it printed.
fn res_agree(source: &str, steps: &[RStep]) -> Vec<String> {
    let interpreted = {
        let source = source.to_string();
        let steps = steps.to_vec();
        std::thread::Builder::new()
            .stack_size(256 << 20)
            .spawn(move || res_interpreted(&source, &steps))
            .unwrap()
            .join()
            .unwrap()
    };
    let compiled = res_compiled(source, steps);
    assert_eq!(
        interpreted, compiled,
        "interpreted (left) and compiled (right) differ"
    );
    compiled
}

/// What the tests of `res.sq` call.
fn res_steps() -> Vec<RStep> {
    use RArg::*;
    vec![
        ("run", vec![]),
        ("new-tally", vec![U32(40)]),
        ("peek", vec![Res(1)]),
        ("keep", vec![Res(1)]),
        ("make-tally", vec![U32(9)]),
        ("keep", vec![Res(4)]),
        ("forget", vec![]),
        ("[constructor]counter", vec![U64(5)]),
        ("[method]counter.add", vec![Res(7), U64(3)]),
        ("total", vec![Res(7)]),
        ("[static]counter.zero", vec![]),
        ("give-back", vec![Res(7)]),
        ("total", vec![Res(10)]),
        ("drop", vec![Res(10)]),
        ("[constructor]file", vec![Str("a.txt")]),
        ("[constructor]file", vec![Str("b.txt")]),
        ("[method]file.name", vec![Res(14)]),
        ("drop", vec![Res(14)]),
        ("close", vec![Res(15)]),
        ("make-tally", vec![U32(1)]),
        ("peek-later", vec![Res(19)]),
        ("drop", vec![Res(19)]),
    ]
}

/// `res.sq` as a package file that serves the same interface, another
/// package's: what it exports goes in a `provide` block.
fn res_served() -> String {
    let source = res_source();
    let (_, code) = source.split_once("world test:res/tester\n").unwrap();
    let kept = "var kept: Option<Tally> = None\n";
    assert!(code.contains(kept));
    let code = code.replace(kept, "");
    format!("package test:served@0.1.0\nuse test:res/Host\n\n{kept}\nprovide test:res/Api {{\n{code}}}\n")
}

/// A provide block serves another package's resources, as the file of a
/// world does.
#[test]
fn a_provide_block_serves_another_package_s_resources() {
    let source = res_served();
    let (resolve, _) = world_wit();
    let file = crate::wit::package_file(&source, "served.sq", resolve).unwrap();
    assert_eq!(file.wit, None);
    let steps = res_steps();
    assert_eq!(res_agree(&source, &steps), res_agree(&res_source(), &steps));
}

/// So does one of an interface whose resource has the interface's name, or
/// no functions, as WASI's terminals.
#[test]
fn a_provide_block_serves_a_resource_named_as_its_interface() {
    let (mut resolve, _) = world_wit();
    let wit = "package test:named@0.1.0;
interface error {
  resource error { text: func() -> string; }
  make: func() -> error;
}
interface terminal { resource terminal; }
";
    resolve.push_str("named.wit", wit).unwrap();
    let source = "package test:served@0.1.0
provide test:named/Error {
    class Error { text: Str }
    fn Error.text(self) -> Str { self.text }
    fn make() -> Error { Error { text: \"no\" } }
}
provide test:named/Terminal {
    class Terminal { number: Int }
}
";
    let file = crate::wit::package_file(source, "served.sq", resolve).unwrap();
    let core = crate::compile::world_module(&file.desc, &file.names, super::Profile::Release).unwrap();
    assert!(unreached(&core).is_empty());
    crate::wit::componentize(core, &file.resolve, file.world).unwrap();
}

/// A package exports the types that the interfaces it provides are made of,
/// so that nothing need provide them, unless it imports them anyway with one
/// that it uses.
#[test]
fn a_provide_block_exports_its_interface_s_types() {
    let (mut resolve, _) = world_wit();
    let wit = "package test:typed@0.1.0;
interface units { type mark = u64; }
interface clock { use units.{mark}; now: func() -> mark; }
interface source { use units.{mark}; read: func() -> mark; }
interface tapes { use units.{mark}; resource tape { at: func() -> mark; } }
interface player { use tapes.{tape}; use units.{mark}; play: func(what: borrow<tape>) -> mark; }
";
    resolve.push_str("typed.wit", wit).unwrap();
    let worlds = |uses: &str, provided: &str| {
        let source = format!("package test:served@0.1.0\n{uses}\nprovide test:typed/{provided} }}\n");
        let file = crate::wit::package_file(source, "served.sq", resolve.clone()).unwrap();
        let world = &file.resolve.worlds[file.world];
        let units = |items: &wit_parser::IndexMap<wit_parser::WorldKey, wit_parser::WorldItem>| {
            let mut names = items.keys().map(|key| file.resolve.name_world_key(key));
            names.any(|name| name == "test:typed/units@0.1.0")
        };
        let found = (units(&world.imports), units(&world.exports));
        let core = crate::compile::world_module(&file.desc, &file.names, super::Profile::Release).unwrap();
        crate::wit::componentize(core, &file.resolve, file.world).unwrap();
        found
    };
    assert_eq!(worlds("", "Clock { fn now() -> U64 { u64(1) }"), (false, true));
    assert_eq!(
        worlds(
            "use test:typed/Source\n",
            "Clock { fn now() -> U64 { Source.read() }"
        ),
        (true, false)
    );
    // The tapes that the player is given are another component's.
    assert_eq!(
        worlds("", "Player { fn play(what: Tape) -> U64 { what.at() }"),
        (true, false)
    );
}

/// What such a block can get wrong.
#[test]
fn a_provide_block_defines_the_contract_s_resources() {
    let (resolve, _) = world_wit();
    let source = res_served();
    let cases = [
        // Its resource is outside the block, or nowhere.
        (
            source.replace("resource File { name: Str }", ""),
            "line 6: Api hands out a File, so its provide block has to say what one is: class File",
        ),
        (
            source.replace("resource File { name: Str }", "").replace(
                "provide test:res",
                "resource File { name: Str }\nprovide test:res",
            ),
            "line 7: Api hands out a File, so its provide block has to say what one is",
        ),
        (
            source.replace("resource File {", "class Folder { name: Str }\nresource File {"),
            "Api has no resource Folder: a provide block for it defines what its contract has",
        ),
        (
            source.replace(
                "fn File.drop(",
                "fn File.size(self) -> U32 { u32(1) }\nfn File.drop(",
            ),
            "Api has no function File.size: a provide block for it defines what its contract has",
        ),
        (
            source.replace("fn Counter.zero() -> Counter {", "fn Counter.none() -> Counter {"),
            "Api has no function Counter.none",
        ),
        (
            source.replace(
                "fn Counter.zero() -> Counter {",
                "fn Counter.drop(self) {}\nfn Counter.zero() -> Counter {",
            ),
            "Api has no function Counter.drop",
        ),
        (
            source.replace(
                "fn File.name(self) -> Str {",
                "fn File.name(self) -> U32 { u32(1) }\nfn x() -> Str {",
            ),
            "Api has no function x",
        ),
    ];
    for (source, want) in cases {
        let err = crate::wit::package_file(&source, "served.sq", resolve.clone())
            .and_then(|file| crate::module::Module::check(&file.desc).map(|_| ()))
            .expect_err(want);
        println!("{err}");
        assert!(err.contains(want), "{err}\nis not: {want}");
    }
}

#[test]
fn a_world_passes_resources_both_ways() {
    let printed = res_agree(&res_source(), &res_steps());
    let expected = [
        // run: tally 2 goes to tally 1; the list of three to sum; the
        // Some's tally at its arm's end; t and n at run's end, the last
        // first.
        "host: tally 1 at 5",
        "host: tally 1 + 2 = 7",
        "added: 7",
        "host: tally 2 at 10",
        "host: tally 2 dropped",
        "host: tally 1 + 10 = 17",
        "absorbed: 17",
        "peeked: 17",
        "host: tally 3 at 0",
        "host: tally 4 at 0",
        "host: tally 5 at 0",
        "host: tally 3 + 1 = 1",
        "host: tally 4 + 1 = 1",
        "host: tally 5 + 1 = 1",
        "host: tally 3 dropped",
        "host: tally 4 dropped",
        "host: tally 5 dropped",
        "sum: 3",
        "host: tally 6 at 7",
        "host: tally 6 + 1 = 8",
        "n: 8",
        "host: tally 7 at 3",
        "host: tally 7 + 0 = 3",
        "maybe: 3",
        "host: tally 7 dropped",
        "none",
        // In a tuple, there and back.
        "host: tally 8 at 20",
        "host: tally 8 + 1 = 21",
        "t: 21",
        "run ends",
        "host: tally 8 dropped",
        "host: tally 6 dropped",
        "host: tally 1 dropped",
        // A tally lent stays the host's; one given is kept, until kept
        // again or forgotten.
        "host: tally 9 at 40",
        "host: tally 9 + 0 = 40",
        "peek gave 40",
        "host: tally 9 + 100 = 140",
        "keep gave 140",
        "host: tally 10 at 9",
        "host: tally 10 + 100 = 109",
        "host: tally 9 dropped",
        "keep gave 109",
        "host: tally 10 dropped",
        // The file's counters: a class, shared with the host.
        "[method]counter.add gave 8",
        "total gave 8",
        "give-back gave 9",
        "total gave 0",
        // The file's files: a resource, which drops when the host drops
        // it, or once the file took it back.
        "opening a.txt",
        "opening b.txt",
        "[method]file.name gave \"a.txt\"",
        "closing a.txt",
        "closing it now",
        "closing b.txt",
        "close gave \"b.txt\"",
        // A tally the file made, given to the host.
        "host: tally 11 at 1",
        // Lent for as long as the call takes.
        "host: tally 11 + 0 = 1",
        "peek-later gave 1",
        "host: tally 11 dropped",
    ];
    assert_eq!(printed, expected);
}

/// A package file's classes and resources are WIT resources: the WIT made
/// from its block, and both engines handing them out alike.
#[test]
fn a_package_file_serves_resources() {
    use RArg::*;
    let source = std::fs::read_to_string(world_dir().join("respkg.sq")).unwrap();
    let (resolve, _) = world_wit();
    let file = crate::wit::package_file(&source, "respkg.sq", resolve).unwrap();
    let want = "\
// Generated from respkg.sq by squire-mkimage (squire-mkimage wit). Do not edit:
// change respkg.sq and run it again.
package test:respkg@0.1.0;

/// Counters and files, handed out as WIT resources.
interface store {
  /// A running total: a class, so the handle and the service share it.
  resource counter {
    constructor(start: u64);
    /// Add `n`: the new total.
    add: func(n: u64) -> u64;
    zero: static func() -> counter;
  }

  /// A file: a resource, closed when its handle goes.
  resource file {
    constructor(name: string);
    name: func() -> string;
  }

  /// A counter's total: the counter is lent for the call.
  peek: func(c: borrow<counter>) -> u64;

  /// Close a file, given for good.
  close: func(f: file) -> string;

  /// Close files, given for good: how many.
  close-all: func(fs: list<file>) -> u32;
}
";
    let wit = file.wit.unwrap();
    assert_eq!(wit, want, "{wit}");
    let steps: Vec<RStep> = vec![
        ("[constructor]counter", vec![U64(5)]),
        ("[method]counter.add", vec![Res(0), U64(2)]),
        ("[static]counter.zero", vec![]),
        ("peek", vec![Res(0)]),
        ("[constructor]file", vec![Str("a")]),
        ("[method]file.name", vec![Res(4)]),
        ("close", vec![Res(4)]),
        ("drop", vec![Res(0)]),
        ("drop", vec![Res(2)]),
        ("[constructor]file", vec![Str("b")]),
        ("drop", vec![Res(9)]),
    ];
    let printed = res_agree(&source, &steps);
    assert_eq!(
        printed,
        [
            "[method]counter.add gave 7",
            "peek gave 7",
            "opening a",
            "[method]file.name gave \"a\"",
            "closing a",
            "close gave \"closed a\"",
            "opening b",
            "closing b",
        ]
    );
}

/// A method that the world exports can be a trait's own, which the class
/// does not define.
#[test]
fn a_trait_s_default_method_is_exported() {
    use RArg::*;
    let source = res_source();
    let added = source.replace(
        "fn Counter.add(self, n: U64) -> U64 {\n    self.total += n\n    self.total\n}",
        "trait Add { fn add(self, n: U64) -> U64 { n + n } }\nimpl Add for Counter {}",
    );
    assert_ne!(source, added);
    let steps: Vec<RStep> = vec![
        ("[constructor]counter", vec![U64(5)]),
        ("[method]counter.add", vec![Res(0), U64(2)]),
    ];
    assert_eq!(res_agree(&added, &steps), ["[method]counter.add gave 4"]);
}

#[test]
fn a_resource_s_failing_drop_prints_and_traps() {
    use RArg::*;
    let source = res_source().replace(
        "fn File.drop(self) {",
        "fn File.drop(self) {\n    if self.name == \"bad\" { let _boom = [1][2] }",
    );
    let steps: Vec<RStep> = vec![
        ("[constructor]file", vec![Str("bad")]),
        ("drop", vec![Res(0)]),
        ("run", vec![]),
    ];
    let printed = res_agree(&source, &steps);
    assert_eq!(
        printed,
        [
            "opening bad",
            "File.drop: error: index 2 is out of range (the length is 1)",
            "trap"
        ]
    );
}

#[test]
fn an_async_export_runs_its_tasks_to_the_end() {
    let source = std::fs::read_to_string(world_dir().join("tasks.sq")).unwrap();
    let printed = worlds_agree(
        &source,
        &[
            ("both", vec![Arg::U32(5)]),
            ("both", vec![Arg::U32(7)]),
            ("overlaps", vec![]),
            ("spins", vec![]),
            ("hears", vec![]),
            ("churns", vec![Arg::U32(200)]),
            ("fails", vec![]),
        ],
    );
    assert_eq!(
        printed,
        [
            "a starts",
            "b starts",
            "a got 5",
            // Its wait is a tick longer than a's.
            "a ends",
            "b got 6",
            "b ends",
            "call 1: 5 and 6",
            "a starts",
            "b starts",
            "a got 7",
            "a ends",
            "b got 8",
            "b ends",
            "call 2: 7 and 8",
            // As they come due, not in the order they were made.
            "at once: 0",
            "first of two: 5",
            "shape: Named(\"a rather long name for a shape\")",
            "inner: [12, 8]",
            "names: ada++grace",
            "rest: done",
            "second of two: 20",
            "slow: 30",
            "soon came while the other ran",
            "heard in time: true",
            "churned [13107400, 13107400]",
            "ok starts",
            "fails: error: index 0 is out of range (the length is 0)",
            "trap",
        ]
    );
}

/// Calls of a component's exports run together: another goes on whenever
/// one waits, or lets others run.
#[test]
fn a_loop_in_a_kept_stream_is_no_loop_of_a_later_call() {
    let source = std::fs::read_to_string(world_dir().join("tasks.sq")).unwrap();
    let printed = worlds_agree(
        &source,
        &[
            ("next-kept", vec![]),
            ("add-kept", vec![Arg::U32(3)]),
            ("next-kept", vec![]),
            ("add-kept", vec![Arg::U32(4)]),
            ("next-kept", vec![]),
        ],
    );
    assert_eq!(printed, ["kept [1, 2, 3]", "kept [1, 2, 3, 4]"]);
}

#[test]
fn calls_of_async_exports_overlap() {
    use Arg::{Call, Prev, Strs, U32};
    let source = std::fs::read_to_string(world_dir().join("tasks.sq")).unwrap();
    let many: Vec<Arg> = [5, 2, 4, 1, 3]
        .into_iter()
        .map(|n| {
            Call(
                "later",
                vec![Strs(["a", "b", "c", "d", "e"][..n as usize].to_vec()), U32(n)],
            )
        })
        .collect();
    let printed = worlds_agree(
        &source,
        &[
            (
                TOGETHER,
                vec![
                    Call("both", vec![U32(5)]),
                    Call("both", vec![U32(10)]),
                    // It waits for nothing, and is not held up.
                    Call("both", vec![U32(0)]),
                ],
            ),
            (
                TOGETHER,
                vec![
                    Call("until-raised", vec![]),
                    Call("until-raised", vec![]),
                    Call("raise", vec![]),
                ],
            ),
            (
                TOGETHER,
                vec![
                    Call("at-desk", vec![Arg::Str("ada"), U32(20)]),
                    Call("at-desk", vec![Arg::Str("bob"), U32(5)]),
                    // Something else happens while they wait for the desk.
                    Call("both", vec![U32(3)]),
                    Call("at-desk", vec![Arg::Str("cy"), U32(0)]),
                ],
            ),
            (
                TOGETHER,
                vec![
                    Call("glow", vec![U32(10)]),
                    Call("swap", vec![Arg::Str("blue")]),
                    Call("glow", vec![U32(5)]),
                ],
            ),
            ("swap", vec![Arg::Str("green")]),
            (
                TOGETHER,
                vec![
                    Call("glow", vec![U32(5)]),
                    Call("swap", vec![Arg::Str("white")]),
                    Call("glow", vec![U32(10)]),
                ],
            ),
            (
                TOGETHER,
                vec![
                    Call("glow-held", vec![U32(10)]),
                    Call("swap-held", vec![Arg::Str("new")]),
                    Call("swap-held", vec![Arg::Str("newer")]),
                ],
            ),
            ("swap-held", vec![Arg::Str("newest")]),
            (TOGETHER, many),
            // Each call got its own result.
            ("later", vec![Prev(21), U32(1)]),
            ("later", vec![Prev(22), U32(1)]),
            (
                TOGETHER,
                vec![
                    Call("both", vec![U32(20)]),
                    Call("fails", vec![]),
                    Call("both", vec![U32(30)]),
                ],
            ),
        ],
    );
    assert_eq!(
        printed,
        [
            "a starts",
            "b starts",
            "a starts",
            "b starts",
            "a starts",
            "b starts",
            "a got 0",
            "a ends",
            "b got 1",
            "b ends",
            "call 3: 0 and 1",
            "a got 5",
            "a ends",
            "b got 6",
            "b ends",
            "call 3: 5 and 6",
            "a got 10",
            "a ends",
            "b got 11",
            "b ends",
            "call 3: 10 and 11",
            "raising",
            // Both hear of it from a call that does not wait.
            "it is raised",
            "it is raised",
            "ada has the desk",
            "a starts",
            "b starts",
            "a got 3",
            "a ends",
            "b got 4",
            "b ends",
            "call 4: 3 and 4",
            "ada leaves the desk",
            "bob has the desk",
            "bob leaves the desk",
            "cy has the desk",
            "cy leaves the desk",
            "red glows",
            "blue glows",
            "blue glowed",
            "red glowed",
            // Not before: until then a task used it.
            "red is out",
            "blue is out",
            "green glows",
            "white glows",
            "green glowed",
            // Nothing uses it now, though another call still waits.
            "green is out",
            "white glowed",
            "old glows",
            // No call uses this one.
            "new is out",
            "old glowed",
            "old is out",
            "newer is out",
            "later: [\"a\"]",
            "later: [\"a\", \"b\"]",
            "later: [\"a\", \"b\", \"c\"]",
            "later: [\"a\", \"b\", \"c\", \"d\"]",
            "later: [\"a\", \"b\", \"c\", \"d\", \"e\"]",
            "later: [\"a\", \"b\", \"c\", \"d\", \"e\"]",
            "later: [\"a\", \"b\"]",
            "a starts",
            "b starts",
            "ok starts",
            // It ends the calls that are not done too.
            "fails: error: index 0 is out of range (the length is 0)",
            "trap",
        ]
    );
}

/// Work that a call starts goes on after it: later calls can wait for it, and
/// stop it.
#[test]
fn what_a_call_starts_outlives_it() {
    use Arg::{Call, Str, U32};
    let source = std::fs::read_to_string(world_dir().join("tasks.sq")).unwrap();
    let begin = |name, ticks| Call("begin", vec![Str(name), U32(ticks)]);
    let printed = worlds_agree(
        &source,
        &[
            ("begin", vec![Str("a"), U32(5)]),
            ("begin", vec![Str("b"), U32(2)]),
            ("first-result", vec![]),
            ("first-result", vec![]),
            // Stopped as it waits for the host, whose answer is for nobody.
            (
                TOGETHER,
                vec![
                    begin("c", 5),
                    Call("both", vec![U32(1)]),
                    Call("stop-jobs", vec![]),
                ],
            ),
            ("begin", vec![Str("d"), U32(1)]),
            ("stop-jobs", vec![]),
            // One has the desk, and is done with it first; one waits for it.
            (
                TOGETHER,
                vec![
                    Call("begin-at-desk", vec![Str("e"), U32(6)]),
                    Call("begin-at-desk", vec![Str("f"), U32(1)]),
                    Call("until-raised", vec![]),
                    Call("raise", vec![]),
                    Call("stop-jobs", vec![]),
                    Call("at-desk", vec![Str("g"), U32(1)]),
                ],
            ),
            ("stops-own", vec![]),
            ("begin-to-fail", vec![]),
        ],
    );
    assert_eq!(
        printed,
        [
            "began a",
            "a starts",
            "began b",
            "b starts",
            "b is done",
            "b is out",
            "a is done",
            "a is out",
            "began c",
            "c starts",
            "a starts",
            "b starts",
            "stopping",
            "c is out",
            "a got 1",
            "a ends",
            "b got 2",
            "b ends",
            "call 1: 1 and 2",
            "began d",
            "d starts",
            "stopping",
            "d is out",
            "e has the desk",
            "raising",
            "stopping",
            "it is raised",
            "e leaves the desk",
            "g has the desk",
            "g leaves the desk",
            "a starts",
            "b starts",
            "dropped",
            "it will fail",
            "begin_to_fail: error: index 0 is out of range (the length is 0)",
            "trap",
        ]
    );
}

/// Work that takes longer than its limit stops, with the calls it waits for,
/// and its cleanup has a limit too.
#[test]
fn time_limits_stop_work() {
    use Arg::{Call, Str, U32};
    let source = std::fs::read_to_string(world_dir().join("limits.sq")).unwrap();
    let one = |name| (name, vec![(name, vec![])]);
    let mut cases: Vec<(&str, Vec<Step>)> = [
        "in-time",
        "cleanup",
        "cleanup-in-cleanup",
        "after-the-others",
        "rounds",
        "locks",
        "nested",
        "finished",
        "first",
        "left",
        "stop-and-wait",
        "fails",
    ]
    .map(one)
    .into();
    // Work that other calls started, and stop.
    let calls = vec![
        (
            TOGETHER,
            vec![
                Call("begin", vec![Str("a"), U32(3)]),
                Call("first", vec![]),
                Call("begin", vec![Str("b"), U32(600_000_000)]),
                Call("stop-all", vec![]),
            ],
        ),
        ("in-time", vec![]),
        ("begin", vec![Str("c"), U32(1)]),
        ("stop-all", vec![]),
        ("in-time", vec![]),
    ];
    cases.push(("calls", calls));
    let mut shown = String::new();
    for (name, steps) in cases {
        shown += &format!("{name}:\n    {}\n", worlds_agree(&source, &steps).join("\n    "));
    }
    let out = world_dir().join("limits.out");
    if std::env::var_os("SQUIRE_BLESS").is_some() {
        std::fs::write(&out, &shown).unwrap();
    }
    assert_eq!(shown, std::fs::read_to_string(out).unwrap());
}

/// The same, of work that stops as something else happens.
#[test]
fn started_work_stops_at_any_time() {
    use Arg::{Str, U32};
    let source = std::fs::read_to_string(world_dir().join("tasks.sq")).unwrap();
    let agree = |steps: &[Step]| worlds_agree(&source, steps);
    let printed = agree(&[
        ("replace", vec![Str("a"), U32(20)]),
        ("replace", vec![Str("b"), U32(20)]),
        ("begin", vec![Str("c"), U32(1)]),
        ("first-result", vec![]),
    ]);
    assert_eq!(
        printed,
        [
            "a starts",
            "b starts",
            "a is out",
            "began c",
            "c starts",
            "c is done",
            "c is out"
        ]
    );
    let printed = agree(&[("stops-after", vec![U32(0)]), ("stops-after", vec![U32(1)])]);
    assert_eq!(printed, ["t0 is out", "t1 starts", "t1 is done", "t1 is out"]);
    // The answer may come at any of these.
    for turns in 2..8 {
        agree(&[("stops-after", vec![U32(turns)])]);
    }
    let printed = agree(&[("fails-as-it-stops", vec![])]);
    assert_eq!(
        printed,
        [
            "fails_as_it_stops: error: index 0 is out of range (the length is 0)",
            "trap"
        ]
    );
    let printed = agree(&[("add-hook", vec![]), ("run-hooks", vec![])]);
    assert_eq!(
        printed,
        [
            "run_hooks: error: a task cannot start here: tasks run only while a call of an async export does",
            "trap"
        ]
    );
}

#[test]
fn a_world_s_resources_are_checked() {
    let source = res_source();
    let cases = [
        (
            "fn keep(own t: Tally) -> U32 {\n    let total = t.add(u32(100))\n    kept = Some(t)\n    total",
            "fn keep(t: Tally) -> U32 {\n    t.add(u32(100))",
            "the world gives keep its parameter 1 for good: mark it own",
        ),
        (
            "fn peek(t: Tally)",
            "fn peek(own t: Tally)",
            "the world lends peek its parameter 1: it cannot be own",
        ),
        (
            "fn peek(t: Tally) -> U32 {",
            "fn work() -> Int { await yield_now(); 1 }\nfn peek(t: Tally) -> U32 {\n    let _work = start work()",
            "peek starts tasks, but the world exports it as a func, not an async func: tasks run only while an async func does",
        ),
        (
            "class Counter { var total: U64 }",
            "record Counter { total: U64 }\nfn Counter.add2(self, n: U64) -> U64 { self.total + n }",
            "the world exports the resource Counter, so the file needs a class or resource Counter",
        ),
        (
            "fn Counter.zero() -> Counter {",
            "fn Counter.zero(self) -> Counter {",
            "the world exports Counter.zero, so the file needs a static function fn Counter.zero(...)",
        ),
        (
            "fn make_tally(start: U32) -> Tally {\n    Tally(start)",
            "fn make_tally(start: U32) -> Tally {\n    Tally { __handle: start }",
            "Tally is a resource the world imports: make one with Tally(...), if it has a constructor",
        ),
        (
            "fn peek(t: Tally) -> U32 {\n    t.add(u32(0))",
            "fn peek(t: Tally) -> U32 {\n    t.__handle",
            "__handle is the world's",
        ),
    ];
    for (from, to, error) in cases {
        assert!(source.contains(from), "{from}");
        let source = source.replace(from, to);
        // The record's add, so the file checks but for its kind.
        let source = match to.contains("add2") {
            true => source
                .replace("fn Counter.add(self", "fn Counter.add0(self")
                .replace("    self.total += n\n", "    let _ = n\n")
                .replace("Counter.add2", "Counter.add"),
            false => source,
        };
        let (resolve, packages) = world_wit();
        let (_, _, desc, _) = crate::wit::world_in(&source, resolve, &packages).expect("the world");
        let err = crate::module::Module::check(&desc).err().expect("an error");
        assert!(err.contains(error), "{err}");
        let (resolve, packages) = world_wit();
        let err = crate::wit::component_in(&source, resolve, &packages).expect_err("an error");
        assert!(err.contains(error), "{err}");
    }
}

#[test]
fn many_sums_share_their_locals() {
    // Each `+`, `-` and `xs[i]` needs locals: shared, they add a few to
    // the one each assignment keeps (a function that can suspend saves
    // them all at each pause).
    let adds: String = (0..200).map(|_| "    a = a + xs[1] - 1\n").collect();
    let source = format!(
        "fn big(xs: List<Int>) -> Int {{\n    var a = 0\n    await yield_now()\n{adds}    a\n}}\nprint(await big([0, 2]))\n"
    );
    let wasm = super::module(&source).expect("it compiles");
    let most = wasmparser::Parser::new(0)
        .parse_all(&wasm)
        .filter_map(|payload| match payload.unwrap() {
            wasmparser::Payload::CodeSectionEntry(body) => Some(
                body.get_locals_reader()
                    .unwrap()
                    .into_iter()
                    .map(|l| l.unwrap().0)
                    .sum::<u32>(),
            ),
            _ => None,
        })
        .max()
        .unwrap();
    assert!(most < 300, "a function keeps {most} locals");
    assert_eq!(compiled(&source), interpret(&source));
}

#[test]
fn a_function_that_suspends_saves_at_most_so_many_locals() {
    // Each but a0 is named _a{i}, so it need not be used.
    let lets: String = (0..10_001)
        .map(|i| match i {
            0 => "    let a0 = 0\n".to_string(),
            i => format!("    let _a{i} = {i}\n"),
        })
        .collect();
    let source = format!("fn big() -> Int {{\n    await yield_now()\n{lets}    a0\n}}\nprint(await big())\n");
    let Err(e) = super::module(&source) else {
        panic!("it compiled")
    };
    assert!(
        e.contains("its saved frame can hold: split it into smaller functions"),
        "{e}"
    );
}

/// The allocator of a compiled file's linear memory (`rt/fmt.rs`), given
/// buffers and regions in any order: none overlap, and once all are free,
/// so is the whole heap.
#[test]
fn linear_memory_is_handed_out_once_and_taken_back() {
    let engine = engine();
    let module =
        wasmtime::Module::new(&engine, include_bytes!(concat!(env!("OUT_DIR"), "/fmt.wasm"))).unwrap();
    let mut store = Store::new(&engine, ());
    let instance = wasmtime::Instance::new(&mut store, &module, &[]).unwrap();
    let memory = instance.get_memory(&mut store, "memory").unwrap();
    let func = |store: &mut Store<()>, name: &str, args: &[u32]| -> u32 {
        let args: Vec<Val> = args.iter().map(|n| Val::I32(*n as i32)).collect();
        let func = instance.get_func(&mut *store, name).unwrap();
        let mut out = vec![Val::I32(0); func.ty(&*store).results().len()];
        func.call(&mut *store, &args, &mut out).unwrap();
        out.first().map_or(0, |v| v.unwrap_i32() as u32)
    };
    // A small generator of numbers, the same each time.
    let mut state = 1u32;
    let mut random = |below: u32| {
        state = state.wrapping_mul(1664525).wrapping_add(1013904223);
        (state >> 8) % below
    };
    let empty = func(&mut store, "sq_scratch", &[0]);
    // What is handed out: each buffer's address and length, filled with a
    // byte of its own; for a region, its name and its buffers.
    let mut buffers: Vec<(u32, u32, u8)> = Vec::new();
    let mut regions = Vec::new();
    let check = |store: &Store<()>, (ptr, len, byte): (u32, u32, u8)| {
        assert_eq!(ptr % 8, 0);
        let bytes = &memory.data(store)[ptr as usize..][..len as usize];
        assert!(bytes.iter().all(|b| *b == byte), "{len} bytes at {ptr} changed");
    };
    let mut byte = 0u8;
    let mut fill = |store: &mut Store<()>, ptr: u32, len: u32| {
        byte = byte.wrapping_add(1);
        memory.data_mut(store)[ptr as usize..][..len as usize].fill(byte);
        (ptr, len, byte)
    };
    for round in 0..4000 {
        // Fewer are taken than freed towards the end.
        let taking = if round < 2000 { 6 } else { 4 };
        match random(10) {
            n if n < taking && n % 2 == 0 => {
                let len = 1 + random(200);
                let ptr = func(&mut store, "cabi_realloc", &[0, 0, 8, len]);
                buffers.push(fill(&mut store, ptr, len));
            }
            n if n < taking => {
                let before = func(&mut store, "sq_region", &[]);
                let mut held = Vec::new();
                for _ in 0..random(4) {
                    let len = random(100);
                    let ptr = func(&mut store, "sq_alloc", &[len]);
                    held.push(fill(&mut store, ptr, len));
                }
                let region = func(&mut store, "sq_region_end", &[before]);
                assert_eq!(region, held.last().map_or(0, |b| b.0));
                regions.push((region, held));
            }
            n if n % 2 == 0 && !buffers.is_empty() => {
                let buffer = buffers.swap_remove(random(buffers.len() as u32) as usize);
                check(&store, buffer);
                func(&mut store, "sq_free", &[buffer.0, buffer.1]);
            }
            _ if !regions.is_empty() => {
                let (region, held) = regions.swap_remove(random(regions.len() as u32) as usize);
                held.into_iter().for_each(|b| check(&store, b));
                func(&mut store, "sq_region_free", &[region]);
            }
            _ => {}
        }
    }
    assert!(!buffers.is_empty() && !regions.is_empty());
    for buffer in buffers {
        check(&store, buffer);
        func(&mut store, "sq_free", &[buffer.0, buffer.1]);
    }
    for (region, held) in regions {
        held.into_iter().for_each(|b| check(&store, b));
        func(&mut store, "sq_region_free", &[region]);
    }
    assert_eq!(func(&mut store, "sq_scratch", &[0]), empty);
}

// Packages (`crate::package`): folders of files in `lang/packages`, run
// both ways as a file is.

fn package(name: &str) -> Source {
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("packages");
    Source::load(&dir.join(name)).unwrap_or_else(|e| panic!("{e}"))
}

#[test]
fn a_package_s_modules_and_libraries_are_one_component() {
    use Arg::*;
    let printed = worlds_agree(
        package("app"),
        &[
            ("run", vec![Strs(vec!["app"])]),
            ("run", vec![Strs(vec!["app", "no"])]),
        ],
    );
    let same = |count: &'static str| {
        [
            "root's: Point { x: 0, y: 0 } Unit { n: 2 }",
            "square! 9: Square(3) circle 2! 16: Round(Circle { r: 2 }) 16",
            count,
            "Tally { all: [2, 3] } 5 (10, 5)",
            "Point { x: 1, y: 2 } 3 Point { x: 11, y: 4 } false Point { x: 4, y: 5 }",
            "Point { x: 3, y: 4 } Left(Point { x: 1, y: 2 }) left at 1 right",
            "hi! x  | q",
            "true true false",
            r#"[Point { x: 4, y: 5 }] ["circle 2", "circle 3"]"#,
            "circle 5 square+circle 1",
            "fn shapes_of(all) square",
            "Oblong { width: 4, height: 2 } oblong! 8: Oblong { width: 4, height: 2 } false 4 3",
            "0 3",
            "1 3",
            "Square(2)",
            "[First, Middle, Last] 3 2",
            "Map { Point { x: 1, y: 2 }: 2, Point { x: 0, y: 0 }: 1 } 1",
            r#"bytes([0x00, 0x00, 0x00, 0x03, 0x00, 0x00, 0x00, 0x04]) Stored { x: 3, y: 4 } Err("Stored takes 8 bytes, which do not fit at byte 1 of 8") 8"#,
        ]
    };
    // A module's var lasts from one call to the next, as the root's do.
    assert_eq!(printed, [same("11 12 13"), same("14 15 16")].concat());
}

#[test]
fn a_package_can_be_a_service() {
    use Arg::*;
    let printed = worlds_agree(
        package("service"),
        &[
            ("make", vec![S32(1), S32(2)]),
            ("make", vec![S32(3), S32(4)]),
            ("later", vec![U32(5)]),
            ("plan", vec![Str("home"), U32(0)]),
            ("plan", vec![Str("away"), U32(3)]),
            ("extend", vec![Prev(3)]),
            ("extend", vec![Prev(4)]),
        ],
    );
    assert_eq!(
        printed,
        [
            "made [Point { x: 1, y: 2 }]",
            "made [Point { x: 1, y: 2 }, Point { x: 3, y: 4 }]",
            r#"later 7 Counted { what: Point { x: 1, y: 2 }, n: 2 } Counted { what: "a", n: 0 }"#,
            r#"home, open: Trip { name: "home", from: Stored { x: 1, y: 2 }, end: Open }"#,
            r#"away, 3 days: Trip { name: "away", from: Stored { x: 1, y: 2 }, end: Closed { days: 3 } }"#,
            "extend home, open from bytes([0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x02])",
            "extend away, 3 days from bytes([0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x02])",
        ]
    );
    // Its contract's name is the manifest's.
    let (resolve, _) = world_wit();
    let wit = crate::wit::package_file(package("service"), "service", resolve)
        .unwrap()
        .wit
        .unwrap();
    assert!(wit.contains("package test:pkg@0.1.0;"), "{wit}");
    assert!(wit.contains("  make: func(x: s32, y: s32) -> point;"), "{wit}");
    assert!(!wit.contains("geometry"), "{wit}");
    // A type of a module or a library is in the block that takes it, with its
    // comments.
    let points = wit.split_once("interface points {").unwrap().1;
    let trip = "  /// A trip that someone planned.\n  record trip {\n    name: string,\n    /// Where it starts.\n    %from: stored,\n    end: end,\n  }\n";
    for part in [
        trip,
        "  record stored {\n",
        "    /// Nobody knows yet.\n    open,\n",
    ] {
        assert!(points.contains(part), "{wit}");
    }
    assert!(wit.contains("  use points.{trip};\n"), "{wit}");
}

#[test]
fn tests_are_left_out_of_builds() {
    let program = "fn double(x: Int) -> Int { x * 2 }\nprint(double(2))\n";
    let tests = "test \"a\" { assert_eq(double(1), 2) }\n";
    let built = |source: &str| super::build(source, false, false).unwrap();
    assert_eq!(built(program), built(&format!("{program}{tests}")));
    let world = "world squire:console/app\nfn run(_args: List<Str>) -> Result<Nil, Str> { Ok(nil) }\n";
    // Printing in one asks for no console, either.
    let tests = "test \"a\" { print(1); assert_eq(run([]), Ok(nil)) }\n";
    let built = |source: &str| {
        let (resolve, packages) = world_wit();
        crate::wit::component_in(Source::from(source), resolve, &packages).unwrap()
    };
    assert_eq!(built(world), built(&format!("{world}{tests}")));
    // A fake says whether its interface is there.
    let optional = "use optional test:abi/Spare\nfn run(_args: List<Str>) -> Result<Nil, Str> { if available Spare { print(\"{Spare.ask()}\") }; Ok(nil) }\n";
    let fakes = "fake Spare {\n    var here = true\n    fn ask() -> U32 { u32(1) }\n    fn available() -> Bool { here }\n}\ntest \"c\" { assert(available Spare, \"there\"); assert_eq(Spare.ask(), 1); here = false; assert(!available Spare, \"gone\") }\n";
    assert_eq!(built(optional), built(&format!("{optional}{fakes}")));
    let (resolve, packages) = world_wit();
    let (_, _, desc, _) = crate::wit::world_in(format!("{optional}{fakes}"), resolve, &packages).unwrap();
    let suite = crate::testing::Suite::of_world(desc).unwrap();
    suite.compile().unwrap();
    let ran = suite.interpret(0);
    assert!(ran.failure.is_none(), "{:?}", ran.failure.map(|f| f.message));
    // Nor is a fake in a build.
    let uses = "use squire:console/Console\nfn run(_args: List<Str>) -> Result<Nil, Str> { Console.print(\"a\"); Ok(nil) }\n";
    let fakes = "fake Console {\n    var lines: List<Str> = []\n    fn print(line: Str) { lines.push(line) }\n}\ntest \"b\" { run([])?; assert_eq(lines, [\"a\"]) }\n";
    assert_eq!(built(uses), built(&format!("{uses}{fakes}")));
}
