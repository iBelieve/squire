// The Compile tab's pieces against the real components (public/lang/ and
// public/printer/, from tools/build-web.sh), in Node: compiling, printing,
// folding the runtime away, and highlighting.

import { test } from "node:test";
import assert from "node:assert/strict";
import { compiler } from "../public/lang/lang.js";
import { printer } from "../public/printer/printer.js";
import { PROGRAMS } from "../public/examples.js";
import { fold, items, programStats } from "../public/wat.js";
import { squire, wat } from "../public/highlight.js";

function text(source) {
  return printer.print(compiler.build(source));
}

test("every example program compiles, and its text names its functions", () => {
  for (const [name, source] of Object.entries(PROGRAMS)) {
    const module = text(source);
    const shown = fold(module).map((p) => p.text).join("");
    assert.match(shown, /\(func \$main /, name);
    assert.match(shown, /\(func \$run /, name);
    if (name === "closures") {
      assert.match(shown, /\(elem \(;\d+;\) \(i32\.const 0\) func \$counter\.fn#1 \$adder\.fn#2\)/);
    }
    const stats = programStats(module);
    assert.ok(stats.functions >= 3, `${name}: ${JSON.stringify(stats)}`);
    assert.ok(stats.lines < stats.runtimeLines, `${name}: ${JSON.stringify(stats)}`);
  }
});

test("the runtime folds away, and shows when asked", () => {
  const module = text(PROGRAMS.fib);
  const folded = fold(module);
  const shown = folded.map((p) => p.text).join("");
  assert.match(shown, /^\(module\n/);
  assert.match(shown, /\)\n$/);
  assert.match(shown, /\(func \$fib \(;\d+;\) \(type \d+\) \(param \$n i64\) \(result i64\)/);
  assert.match(shown, /\(local \$xs /);
  assert.match(shown, /call \$rt\.concat/);
  assert.match(shown, / {2};; runtime, hidden: \d+ types\n/);
  assert.doesNotMatch(shown, /\(func \$rt\./);
  assert.doesNotMatch(shown, /\(import /);
  assert.ok(shown.split("\n").length < 700);

  const all = fold(module, true).map((p) => p.text).join("");
  assert.equal(all, module.endsWith("\n") ? module : `${module}\n`);
  assert.ok(fold(module, true).every((p) => !p.folded));
});

test("items sort into the program's and the runtime's", () => {
  const module = `(module
  (type $rt.bytes (;0;) (array (mut i8)))
  (type (;1;) (func))
  (rec
    (type (;2;) (func))
  )
  (import "squire:console/console@0.1.0" "print" (func $rt.console_print (;0;) (type 1)))
  (global (;0;) (mut i32) i32.const 65536)
  (global $out.0 (;1;) (mut i32) i32.const 0)
  (export "memory" (memory 0))
  (export "run" (func $run))
  (table (;0;) 1 1 funcref)
  (elem (;0;) (i32.const 0) func $main.fn#1)
  (func (;1;) (type 1))
  (func $rt.concat (;2;) (type 1))
  (func $main (;3;) (type 2)
    nop
  )
  (data $rt.d_in (;0;) " in ")
  (data (;1;) (i32.const 65536) "")
  (data $texts (;2;) "hi")
)
`;
  const sorted = items(module).items.map((item) => [item.text.split("\n")[0].trim().split(" ").slice(0, 2).join(" "), item.runtime]);
  assert.deepEqual(sorted, [
    ["(type $rt.bytes", true],
    ["(type (;1;)", true],
    ["(rec", false],
    ["(import \"squire:console/console@0.1.0\"", true],
    ["(global (;0;)", true],
    ["(global $out.0", false],
    ["(export \"memory\"", true],
    ["(export \"run\"", false],
    ["(table (;0;)", false],
    ["(elem (;0;)", false],
    ["(func (;1;)", true],
    ["(func $rt.concat", true],
    ["(func $main", false],
    ["(data $rt.d_in", true],
    ["(data (;1;)", true],
    ["(data $texts", false],
  ]);
});

test("a program that does not compile says why", () => {
  assert.throws(() => compiler.build("let x: Int = \"a\""), (e) => /^type error/.test(e.payload));
  assert.throws(() => compiler.build("fn f( {"), (e) => /^syntax error/.test(e.payload));
});

test("highlighting keeps every character, and finds the parts", () => {
  for (const source of [...Object.values(PROGRAMS), 'let s = "a {x + "q{y}"} {{b}} \\" c"', '"unterminated {x', 'r"unterminated {x\n1', 'r#"a"', "fn f() {"]) {
    assert.equal(squire(source).map((t) => t.text).join(""), source);
  }
  const tokens = squire('fn fib(n: Int) -> Int { print("n = {n + 1}") } // done');
  const of = (type) => tokens.filter((t) => t.type === type).map((t) => t.text);
  assert.deepEqual(of("keyword"), ["fn"]);
  assert.deepEqual(of("function"), ["fib", "print"]);
  assert.deepEqual(of("type"), ["Int", "Int"]);
  assert.deepEqual(of("string"), ['"n = ', '"']);
  assert.deepEqual(of("interpolation"), ["{", "}"]);
  assert.deepEqual(of("number"), ["1"]);
  assert.deepEqual(of("comment"), ["// done"]);
  const raw = squire(String.raw`f(r"\d{4}\", r#"a"b"#, "{r"}"}", for"a")`).filter((t) => t.type === "string");
  assert.deepEqual(raw.map((t) => t.text), [String.raw`r"\d{4}\"`, 'r#"a"b"#', '"', 'r"}"', '"', '"a"']);
  const operators = squire("a === b !== c == d != e").filter((t) => t.type === "operator");
  assert.deepEqual(operators.map((t) => t.text), ["===", "!==", "==", "!="]);
  const words = squire('test "a" { let test = 1 }').filter((t) => t.type === "keyword");
  assert.deepEqual(words.map((t) => t.text), ["test", "let"]);
  const faked = squire('fake Clock { let fake = 1 }').filter((t) => t.type === "keyword");
  assert.deepEqual(faked.map((t) => t.text), ["fake", "let"]);
  const asked = squire('let is = x is .Red | .Blue').filter((t) => t.type === "keyword");
  assert.deepEqual(asked.map((t) => t.text), ["let", "is"]);

  const module = text(PROGRAMS.closures);
  assert.equal(wat(module).map((t) => t.text).join(""), module);
  const w = wat('  (func $"List.map<Int, Int>" (;3;) (param $x i64)\n    local.get $x ;; x\n    f64.const -0x1p+0)');
  const kinds = (type) => w.filter((t) => t.type === type).map((t) => t.text);
  assert.deepEqual(kinds("keyword"), ["func", "param"]);
  assert.deepEqual(kinds("name"), ['$"List.map<Int, Int>"', "$x", "$x"]);
  assert.deepEqual(kinds("instruction"), ["local.get", "f64.const"]);
  assert.deepEqual(kinds("type"), ["i64"]);
  assert.deepEqual(kinds("number"), ["-0x1p+0"]);
  assert.deepEqual(kinds("comment"), ["(;3;)", ";; x"]);
});
