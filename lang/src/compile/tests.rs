//! The compiler against the interpreter: each test program runs both ways,
//! and must print the same lines and stop with the same error.

use crate::check::Checker;
use crate::interp::Interp;
use crate::parser::parse;
use crate::session::PRELUDE;
use std::sync::{Arc, Mutex};
use wasmtime::{Config, Engine, Linker, Module, Store};

/// What a program printed, a line each, and the error it stopped with.
type Run = (Vec<String>, Option<String>);

fn interpret(source: &str) -> Run {
    let prelude = parse(PRELUDE).expect("the prelude parses");
    let program = parse(source).expect("the program parses");
    let mut checker = Checker::default();
    checker.check_program(&prelude).expect("the prelude checks");
    checker.check_program(&program).expect("the program checks");
    let mut interp = Interp::default();
    interp.hoist_globals(&prelude);
    interp.start();
    interp.hoist_globals(&program);
    let mut error = None;
    for stmt in &program.stmts {
        if let Err(e) = interp.run_top(stmt) {
            error = Some(e.message);
            break;
        }
    }
    (std::mem::take(&mut interp.output), error)
}

fn engine() -> Engine {
    let mut config = Config::new();
    config.wasm_gc(true);
    config.wasm_function_references(true);
    config.wasm_exceptions(true);
    Engine::new(&config).expect("an engine")
}

fn compiled(source: &str) -> Run {
    let wasm = match super::module(source) {
        Ok(wasm) => wasm,
        Err(e) => panic!("compiling failed: {e}\n{source}"),
    };
    if let Err(e) =
        wasmparser::Validator::new_with_features(wasmparser::WasmFeatures::all()).validate_all(&wasm)
    {
        std::fs::write("/tmp/squire-invalid.wasm", &wasm).ok();
        panic!("the compiled module does not validate: {e} (saved as /tmp/squire-invalid.wasm)\n{source}");
    }
    let engine = engine();
    let module = Module::new(&engine, &wasm).expect("the module compiles");
    let lines = Arc::new(Mutex::new(Vec::new()));
    let mut linker = Linker::new(&engine);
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
    let mut store = Store::new(&engine, ());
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

/// Run `source` both ways: they must agree.
#[track_caller]
fn agree(source: &str) -> Run {
    // The interpreter recurses deeply in debug builds.
    let owned = source.to_string();
    let expected = std::thread::Builder::new()
        .stack_size(256 << 20)
        .spawn(move || interpret(&owned))
        .unwrap()
        .join()
        .unwrap();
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
print(abs(-4), abs(-2.5), min(3, 4), max(3, 4), min(2.5, 1.5), max("a", "b"), sqrt(2.0))
print(int(3.9), int(-3.9), int(" 42 "), float(3), float("2.5"), 1 < 2, 2.0 >= 3.0, "a" < "b")
print(9223372036854775807, -9223372036854775807 - 1)
"#,
    );
}

#[test]
fn overflow_and_division_fail() {
    for program in [
        "print(9223372036854775807 + 1)",
        "print(-9223372036854775807 - 2)",
        "print(4611686018427387904 * 2)",
        "print(1 / 0)",
        "print(5 % 0)",
        "let m = -9223372036854775807 - 1\nprint(m / -1)",
        "let m = -9223372036854775807 - 1\nprint(-m)",
        "let m = -9223372036854775807 - 1\nprint(-1 * m)",
        "let m = -9223372036854775807 - 1\nprint(m * -1)",
        "let m = -9223372036854775807 - 1\nprint(abs(m))",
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
let s = "héllo, wörld"
print(s, len(s), s[1], slice(s, 1, 4), s + "!", "{s} has {len(s)} letters")
print(split("a,b,,c", ","), join(["x", "y", "z"], "-"), list("añb"), str(42) + str(1.5))
print(["quote\"d", "new\nline", "tab\t"], "a" == "a", "a" != "b", "b" > "a")
for c in "hé!" { print(c) }
print("{{braces}}", str(true), str(nil), str([1, 2]))
print(sort(["b", "a", "c"]), min("x", "y"))
"#,
    );
}

#[test]
fn string_errors() {
    for program in [
        "print(\"abc\"[3])",
        "print(\"abc\"[-1])",
        "print(slice(\"abc\", 2, 1))",
        "print(split(\"abc\", \"\"))",
    ] {
        let (_, error) = agree(program);
        assert!(error.is_some(), "{program} should fail");
    }
}

#[test]
fn lists() {
    agree(
        r#"
let xs = [3, 1, 2]
xs.push(5)
print(xs, len(xs), xs[0], xs.pop(), xs)
xs[1] = 10
xs[2] += 5
print(xs, xs + [7], sort(xs), slice(xs, 1, 3), list(0..4), list(xs) == xs)
let ys: List<Float> = []
ys.push(2.5)
ys.push(-1.0)
print(sort(ys), ys.map(fn(y) { y * 2.0 }), [[1], [2, 3]], [true, false], [nil])
var total = 0
for x in xs { total += x }
print(total, xs.sum(), xs.filter(fn(x) { x > 2 }), xs.contains(10), xs.reverse())
print(xs.reduce(0, fn(a, b) { a * 10 + b }), xs.find(fn(x) { x > 100 }), xs.get(1), xs.get(9))
let words = ["pear", "fig", "apple"]
print(words.map(fn(w) { len(w) }), sort(words), [1, 2] == [1, 2], [1] != [1, 2])
print(len(0..10), (2..5)[1], list(5..2))
"#,
    );
}

#[test]
fn list_errors() {
    for program in [
        "print([1, 2][2])",
        "let xs = [1]\nxs[-1] = 3",
        "let xs: List<Int> = []\nprint(xs.pop())",
        "print(slice([1, 2], 0, 3))",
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
print(add5(1), [1, 2, 3].map(adder(10)))
fn apply(f: fn(Int) -> Int, x: Int) -> Int { f(x) }
fn square(x: Int) -> Int { x * x }
print(apply(square, 7), apply(fn(x) { x - 1 }, 7))
let fs = []
for i in 0..3 { fs.push(fn() { i * 100 }) }
print(fs.map(fn(f) { f() }))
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
fn twice<T>(f: fn(T) -> T, x: T) -> T { f(f(x)) }
print(twice(fn(n) { n * 3 }, 2), twice(fn(s) { s + "!" }, "hi"))
fn List<T>.last(self) -> Option<T> { if len(self) > 0 { Some(self[len(self) - 1]) } else { None } }
print([1, 2, 3].last(), ["a"].last(), [0.5].last().unwrap_or(1.0))
let empty: List<Int> = []
print(empty.last(), empty.last().unwrap_or(-1))
"#,
    );
}

#[test]
fn records_and_enums() {
    agree(
        r#"
record Point { x: Int, y: Int }
fn Point.norm(self) -> Int { abs(self.x) + abs(self.y) }
let p = Point { x: 3, y: -4 }
let q = Point { y: 9, ..p }
print(p, q, p.norm(), q.x, p == Point { x: 3, y: -4 }, p == q)
enum Shape { Circle(Float), Square(Float), Empty }
fn area(s: Shape) -> Float {
    match s {
        Circle(r) => 3.0 * r * r
        Square(side) => side * side
        Empty => 0.0
    }
}
let shapes = [Circle(1.0), Square(2.0), Empty]
print(shapes, shapes.map(area), Circle(1.0) == Circle(1.0), Empty == Square(1.0))
record Node { value: Int, next: Option<Node> }
let chain = Node { value: 1, next: Some(Node { value: 2, next: None }) }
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
print([Red, Green], Red == Red, Red != Green)
"#,
    );
}

#[test]
fn errors_as_values() {
    agree(
        r#"
fn parse(s: Str) -> Result<Int, Str> {
    if s == "" { return Err("empty") }
    Ok(len(s))
}
fn both(a: Str, b: Str) -> Result<Int, Str> {
    let x = parse(a)?
    let y = parse(b)?
    Ok(x + y)
}
print(both("ab", "c"), both("", "c"), both("a", ""))
fn head(xs: List<Int>) -> Option<Int> { if len(xs) > 0 { Some(xs[0]) } else { None } }
fn heads(a: List<Int>, b: List<Int>) -> Option<Int> { Some(head(a)? + head(b)?) }
print(heads([1], [2]), heads([], [2]))
"#,
    );
}

#[test]
fn globals_and_printing() {
    agree(
        r#"
let name = "Squire"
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
print(log.map(fn(f) { f() }), log.map(fn(f) { f() }))
record Op { name: Str, run: fn(Int) -> Int }
let ops = [Op { name: "double", run: fn(x) { x * 2 } }, Op { name: "neg", run: fn(x) { -x } }]
for op in ops {
    let run = op.run
    print(op.name, run(21))
}
fn fact(n: Int) -> Int {
    fn go(k: Int, acc: Int) -> Int { if k <= 1 { acc } else { go(k - 1, acc * k) } }
    go(n, 1)
}
print(fact(20))
fn shadow() -> Int {
    let x = 1
    let f = fn() { x }
    let g = { let x = 2; fn() { x } }
    f() * 10 + g()
}
print(shadow())
"#,
    );
}

#[test]
fn bit_operators_on_int() {
    agree("let x = 0xf0\nprint(x & 0x3c, x | 1, x ^ 0xff, 1 << 62, -16 >> 2, x >> 4, 7 & 3 == 3)");
    for program in ["print(1 << 64)", "print(1 >> -1)"] {
        let (_, error) = agree(program);
        assert!(error.is_some(), "{program} should fail");
    }
}

#[test]
fn resources_are_not_compiled_yet() {
    let error = super::module("resource Log { var n: Int }\nlet l = Log { n: 1 }\nprint(l.n)").unwrap_err();
    assert!(error.contains("resources are not compiled yet"), "{error}");
}

#[test]
fn loops_walk_a_copy() {
    agree("let xs = [1, 2, 3]\nfor x in xs { xs[2] = 99\nprint(x) }\nprint(xs)");
    agree("let xs = [1, 2, 3]\nfor x in xs { if x == 1 { xs.pop()\nxs.push(7) }\nprint(x) }\nprint(xs)");
}

#[test]
fn globals_before_their_definition_fail() {
    let (lines, error) = agree("print(1)\nprint(f())\nlet y = 5\nfn f() -> Int { y }");
    assert_eq!(lines, ["1"]);
    assert!(error.is_some());
    let (_, error) = agree("print(f())\nlet ys = [1]\nfn f() -> Int { len(ys) }");
    assert!(error.is_some());
    agree("var n = 1\nfn bump() { n += 1 }\nbump()\nprint(n)");
}

#[test]
fn printing_has_the_interpreters_limits() {
    // Long text is cut at 64 KiB, quickly.
    agree("let s = str(list(0..200000))\nprint(len(s), slice(s, len(s) - 10, len(s)))");
    agree("let s = str(list(0..30000).map(fn(i) { \"ü\" }))\nprint(len(s), slice(s, len(s) - 5, len(s)))");
    // Deep records and cases are cut at depth 100.
    agree(
        "record N { v: Int, next: Option<N> }\nvar n = N { v: 0, next: None }\nfor i in 1..150 { n = N { v: i, next: Some(n) } }\nlet s = str(n)\nprint(len(s), slice(s, len(s) - 40, len(s)))",
    );
}

#[test]
fn a_function_is_equal_to_itself() {
    agree(
        "fn square(x: Int) -> Int { x * x }\nprint([square] == [square])\nlet f = square\nprint([f] == [square], [fn(x: Int) { x }] == [square])",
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
print(c, c.count, d == c, c == Counter.new("clicks"))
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
  fn show(self) -> Str { "[" + self.map(fn(x) { x.show() }).join(", ") + "]" }
}
print(Point { x: 1, y: 2 }.show(), Point { x: 1, y: 2 }.loud(), 3.loud())
print([[1, 2], [3]].loud())
class Counter { var n: Int }
impl Show for Counter { fn show(self) -> Str { "#{self.n}" } }
fn all<T: Show>(xs: List<T>) -> Str { xs.map(fn(x) { x.loud() }).join(" ") }
let c = Counter { n: 1 }
c.n += 1
print(all([c, Counter { n: 5 }]), all([1, 2]), all([[Point { x: 0, y: 0 }]]))
trait Eq {
  fn eq(self, other: Self) -> Bool
  fn ne(self, other: Self) -> Bool { !self.eq(other) }
}
enum Color { Red, Green }
impl Eq for Color { fn eq(self, other: Self) -> Bool { str(self) == str(other) } }
print([Red.eq(Red), Red.ne(Red), Red.ne(Green)])
trait Each { fn each<U>(self, f: fn(Int) -> U) -> List<U> }
impl Each for Range {
  fn each<U>(self, f: fn(Int) -> U) -> List<U> {
    let out = []
    for i in self { out.push(f(i)) }
    out
  }
}
fn strs<T: Each>(x: T) -> List<Str> { x.each(fn(i) { str(i) }) }
print((0..3).each(fn(i) { i * 2 }), strs(1..3))
enum Shape { Dot, Line(Int) }
impl Show for Shape { fn show(self) -> Str { match self { Dot => ".", Line(n) => str(n) } } }
impl<T: Show> Show for Option<T> { fn show(self) -> Str { match self { Some(x) => x.show(), None => "none" } } }
print(all([Some(Line(3)), Some(Dot), None]))
"##,
    );
}

#[test]
fn bigger_programs() {
    agree(
        r#"
// Primes by sieve.
fn primes(n: Int) -> List<Int> {
    let sieve = []
    for i in 0..n { sieve.push(true) }
    let out = []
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
print(len(ps), ps[len(ps) - 1], slice(ps, 0, 10))

// Words.
let text = "the quick brown fox jumps over the lazy dog the end"
let counts: List<Str> = []
for w in sort(split(text, " ")) {
    if !counts.contains(w) { counts.push(w) }
}
print(counts, len(counts))

// A binary tree.
enum Tree { Leaf, Node(Branch) }
record Branch { left: Tree, value: Int, right: Tree }
fn insert(t: Tree, v: Int) -> Tree {
    match t {
        Leaf => Node(Branch { left: Leaf, value: v, right: Leaf })
        Node(b) => if v < b.value {
            Node(Branch { left: insert(b.left, v), ..b })
        } else {
            Node(Branch { right: insert(b.right, v), ..b })
        }
    }
}
fn walk(t: Tree, out: List<Int>) {
    match t {
        Leaf => nil
        Node(b) => {
            walk(b.left, out)
            out.push(b.value)
            walk(b.right, out)
        }
    }
}
var tree = Leaf
for v in [50, 30, 70, 20, 40, 60, 80, 35] { tree = insert(tree, v) }
let sorted = []
walk(tree, sorted)
print(sorted)
print(insert(Leaf, 1))

// Floats.
var x = 1.0
for i in 0..20 { x = x * 1.5 + 0.25 }
print(x, sqrt(x), float(int(x)), x / 3.0, sort([2.5, -0.0, 0.0, -1.5]))
"#,
    );
}

#[test]
fn deep_recursion_and_big_lists() {
    agree(
        r#"
fn depth(n: Int) -> Int { if n == 0 { 0 } else { 1 + depth(n - 1) } }
print(depth(150))
let xs = []
for i in 0..100000 { xs.push(i * 7 % 1000) }
let sorted = sort(xs)
print(len(xs), sorted[0], sorted[99999], xs.sum())
var s = ""
for i in 0..300 { s = s + str(i % 10) }
print(len(s), slice(s, 290, 300))
"#,
    );
}

#[test]
fn programs_are_components_in_the_app_world() {
    use wasmtime::component::{Component, Linker as ComponentLinker};
    let wasm = super::component("print(\"hi\", 6 * 7)\nassert(false, \"stop\")").expect("it compiles");
    let mut config = Config::new();
    config.wasm_gc(true);
    config.wasm_function_references(true);
    config.wasm_exceptions(true);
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
    // Its WIT says async: called like the kernel calls it. Nothing in it
    // waits, so one poll finishes it.
    let (result,) = {
        let mut call = std::pin::pin!(run.call_async(&mut store, (vec!["prog".into()],)));
        let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
        let std::task::Poll::Ready(done) = call.as_mut().poll(&mut cx) else {
            panic!("run waited");
        };
        done.expect("run returns")
    };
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

/// What the language has that coverage counts, but the compiler does not
/// compile yet, so the test programs cannot cover it.
const NOT_YET: &[&str] = &["resource"];

/// The test programs together use every form of syntax, and every
/// operator and built-in on every kind of type the checker lets it take
/// (see `coverage`).
#[test]
fn programs_cover_the_language() {
    use super::coverage;
    use crate::types::{Ty, Width};
    coverage::watch();
    for (path, cases) in programs() {
        for (i, case) in cases.iter().enumerate() {
            if let Err(e) = super::module(case) {
                panic!("{}, case {}: {e}\n{case}", path.display(), i + 1);
            }
        }
    }
    let seen = coverage::seen();

    // What there is to cover: syntax and literals...
    let mut wanted: std::collections::BTreeSet<String> =
        coverage::FORMS.iter().map(|f| f.to_string()).collect();
    for width in Width::ALL {
        wanted.insert(format!("integer {}", width.name()));
    }
    // ...and each operator, indexing, loop and integer pattern on each
    // kind of type the checker takes, trying one of each.
    let mut checker = Checker::default();
    checker.check_program(&parse(PRELUDE).unwrap()).unwrap();
    let defs = "record Rec { a: Int }\nenum Shape { Dot, Box(Int) }\nclass Counter { var n: Int }\nresource Res { n: Int }";
    checker.check_program(&parse(defs).unwrap()).unwrap();
    let mut samples = vec![
        Ty::Nil,
        Ty::Bool,
        Ty::Int,
        Ty::Float,
        Ty::Str,
        Ty::Bytes,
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
    let kind = |c: &Checker, ty: &Ty| coverage::kind(c, ty);
    let probe = |checker: &mut Checker, source: String| match parse(&source) {
        Ok(program) => checker.check_program(&program).is_ok(),
        Err(e) => panic!("{source}: {e}"),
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
    // ...and each built-in, by the kinds each argument can be (a built-in
    // taking any number of anything, like print, for one argument).
    for builtin in crate::builtins::BUILTINS {
        let takes = |checker: &mut Checker, args: &[Ty]| (builtin.check)(checker, args).is_ok();
        let variadic = takes(&mut checker, &[]) && takes(&mut checker, &[Ty::Int, Ty::Int, Ty::Int]);
        let most = if variadic { 1 } else { 3 };
        for n in 0..=most {
            let mut args = vec![0; n];
            loop {
                let tys: Vec<Ty> = args.iter().map(|&i| samples[i].clone()).collect();
                if takes(&mut checker, &tys) {
                    wanted.insert(format!("call {}/{n}", builtin.name));
                    for (i, ty) in tys.iter().enumerate() {
                        wanted.insert(format!("call {}/{n} {i} {}", builtin.name, kind(&checker, ty)));
                    }
                }
                // The next combination.
                let mut i = 0;
                while i < n {
                    args[i] += 1;
                    if args[i] < samples.len() {
                        break;
                    }
                    args[i] = 0;
                    i += 1;
                }
                if i == n {
                    break;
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
    let err = super::module("// The to-do list.\nworld squire:todo/service\n\nfn all() -> Int { 1 }")
        .err()
        .unwrap();
    assert!(
        err.starts_with("this file is a component of the world squire:todo/service:"),
        "{err}"
    );
}
