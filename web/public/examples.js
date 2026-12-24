// What the example buttons run, one input after another. test/repl.test.js
// runs each one, so an example that stops working fails the tests.

export const EXAMPLES = {
  functions: [
    `fn fib(n: Int) -> Int {
  if n < 2 { n } else { fib(n - 1) + fib(n - 2) }
}`,
    "fib(20)",
    "let twice = fn(f: fn(Int) -> Int, x: Int) { f(f(x)) }",
    "twice(fn(x) { x * 3 }, 7)",
  ],

  lists: [
    "let squares = (1..11).iter().map(fn(x) { x * x }).to_list()",
    "squares.iter().filter(fn(x) { x % 2 == 0 }).sum()",
    `"pear apple fig".split(" ").sort().join(", ")`,
  ],

  records: [
    "record Contact { name: Str, email: Option<Str> }",
    `let book = [Contact { name: "Ada", email: Some("ada@example.com") }, Contact { name: "Alan", email: None }]`,
    `book.iter().map(fn(c) { match c.email { Some(e) => e, None => "{c.name} has none" } }).to_list()`,
    "enum Shape { Circle(Float), Square(Float), Empty }",
    `fn Shape.area(self) -> Float {
  match self {
    .Circle(r) => 3.14159 * r * r,
    .Square(s) => s * s,
    .Empty => 0.0,
  }
}`,
    "[Shape.Circle(1.0), .Square(2.0), .Empty].iter().map(fn(s) { s.area() }).to_list()",
  ],

  errors: [
    `fn divide(total: Int, by: Int) -> Result<Int, Str> {
  if by == 0 { Err("cannot divide {total} by zero") } else { Ok(total / by) }
}`,
    `fn average(xs: List<Int>) -> Result<Int, Str> {
  let total = xs.iter().sum()
  divide(total, by: xs.len())
}`,
    `fn report(xs: List<Int>) -> Result<Str, Str> {
  let avg = average(xs)?
  Ok("the average is {avg}")
}`,
    "report([3, 4, 8])",
    "report([])",
  ],

  live: [
    `fn greet(name: Str) -> Str { "Hello, {name}!" }`,
    "fn greet_all(names: List<Str>) -> List<Str> { names.iter().map(greet).to_list() }",
    `greet_all(["Ada", "Alan"])`,
    `fn greet(name: Str) -> Str { "Hi there, {name}." }`,
    `greet_all(["Ada", "Alan"])`,
  ],
};

// The programs the Compile tab offers. The tests compile each one.
export const PROGRAMS = {
  fib: `// Fibonacci numbers, the slow way and the fast way.

fn fib(n: Int) -> Int {
    if n < 2 { n } else { fib(n - 1) + fib(n - 2) }
}

fn fibs(count: Int) -> List<Int> {
    var xs = [0, 1]
    while xs.len() < count {
        xs.push(xs[xs.len() - 1] + xs[xs.len() - 2])
    }
    xs
}

print("fib(25) = {fib(25)}")
print("the first 12: {fibs(12)}")
`,

  shapes: `// Records become GC structs; an enum becomes a struct with a tag,
// and a subtype for each case that holds something: one value, or fields.

record Point { x: Float, y: Float }

enum Shape {
    Circle(Float),
    Rect { corner: Point, width: Float, height: Float },
    Empty,
}

fn Shape.area(self) -> Float {
    match self {
        .Circle(r) => 3.14159 * r * r,
        .Rect { width, height, .. } => width * height,
        .Empty => 0.0,
    }
}

const shapes = [Shape.Circle(1.0), .Rect { corner: Point { x: 0.0, y: 1.0 }, width: 2.0, height: 3.0 }, .Empty]
for s in shapes {
    print(s.area())
}
`,

  closures: `// A closure is a GC struct holding a typed function reference;
// what it captures goes in a subtype of it.

fn adder(n: Int) -> fn(Int) -> Int {
    fn(x) { x + n }
}

fn counter() -> fn() -> Int {
    var count = 0
    fn() {
        count += 1
        count
    }
}

let add5 = adder(5)
print(add5(10))

let next = counter()
next()
next()
print("counted to {next()}")
`,

  generics: `// Generic functions are compiled once for each set of type
// arguments they are used with: find both copies of twice.

fn twice<T>(x: T, f: fn(T) -> T) -> T {
    await f(f(x))
}

fn first_or<T>(xs: List<T>, default: T) -> T {
    match xs.get(0) {
        Some(x) => x,
        None => default,
    }
}

print(twice(3, fn(x) { x * x }))
print(twice("ab", fn(s) { s + s }))
print(first_or([], 42))
print([1, 2, 3].iter().map(fn(x) { x * 10 }).to_list())
`,
};
