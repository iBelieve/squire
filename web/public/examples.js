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
    "let squares = list(1..11).map(fn(x) { x * x })",
    "squares.filter(fn(x) { x % 2 == 0 }).sum()",
    `join(sort(split("pear apple fig", " ")), ", ")`,
  ],

  records: [
    "record Contact { name: Str, email: Option<Str> }",
    `let book = [Contact { name: "Ada", email: Some("ada@example.com") }, Contact { name: "Alan", email: None }]`,
    `book.map(fn(c) { match c.email { Some(e) => e, None => "{c.name} has none" } })`,
    "enum Shape { Circle(Float), Square(Float), Empty }",
    `fn Shape.area(self) -> Float {
  match self {
    Circle(r) => 3.14159 * r * r,
    Square(s) => s * s,
    Empty => 0.0,
  }
}`,
    "[Circle(1.0), Square(2.0), Empty].map(fn(s) { s.area() })",
  ],

  errors: [
    `fn divide(a: Int, b: Int) -> Result<Int, Str> {
  if b == 0 { Err("cannot divide {a} by zero") } else { Ok(a / b) }
}`,
    `fn average(xs: List<Int>) -> Result<Int, Str> {
  let total = xs.sum()
  divide(total, len(xs))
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
    "fn greet_all(names: List<Str>) -> List<Str> { names.map(greet) }",
    `greet_all(["Ada", "Alan"])`,
    `fn greet(name: Str) -> Str { "Hi there, {name}." }`,
    `greet_all(["Ada", "Alan"])`,
  ],
};
