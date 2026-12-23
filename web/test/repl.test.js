// The web REPL against the real language component (public/lang/, from
// tools/build-web.sh), in Node.

import { test } from "node:test";
import assert from "node:assert/strict";
import { repl } from "../public/lang/lang.js";
import { Repl, Failed, MORE, PROMPT, classify, encodeInputs, decodeInputs } from "../public/console.js";
import { EXAMPLES } from "../public/examples.js";

/** The engine interface, on the component in this thread. */
class DirectEngine {
  constructor() {
    this.session = repl.open();
  }

  async evaluate(source) {
    try {
      return this.session.eval(source);
    } catch (e) {
      this.session = repl.open();
      throw new Failed(e.message);
    }
  }
}

test("evaluates and keeps definitions", async () => {
  const r = new Repl(new DirectEngine());
  assert.deepEqual(await r.enter("fn sq(x: Int) -> Int { x * x }"), ["sq : fn(Int) -> Int, pure"]);
  assert.deepEqual(await r.enter("sq(12)"), ["144 : Int"]);
  assert.deepEqual(await r.enter("1.5 + 2.25"), ["3.75 : Float"]);
  assert.deepEqual(await r.enter('let x: Int = "a"'), ["type error: x should be Int, not Str"]);
});

test("gathers unfinished code until it is finished", async () => {
  const r = new Repl(new DirectEngine());
  assert.equal(r.prompt, PROMPT);
  assert.deepEqual(await r.enter("fn add(a: Int, b: Int) -> Int {"), []);
  assert.equal(r.prompt, MORE);
  assert.deepEqual(await r.enter("  a + b"), []);
  assert.deepEqual(await r.enter("}"), ["add : fn(Int, Int) -> Int, pure"]);
  assert.equal(r.prompt, PROMPT);
  assert.deepEqual(r.inputs, ["fn add(a: Int, b: Int) -> Int {\n  a + b\n}"]);
});

test("an empty line runs unfinished code, for its error", async () => {
  const r = new Repl(new DirectEngine());
  assert.deepEqual(await r.enter("fn f() {"), []);
  const lines = await r.enter("");
  assert.equal(lines.length, 1);
  assert.match(lines[0], /^syntax error/);
  assert.equal(r.prompt, PROMPT);
});

test("cancel drops unfinished code", async () => {
  const r = new Repl(new DirectEngine());
  await r.enter("[1,");
  r.cancel();
  assert.deepEqual(await r.enter("1 + 1"), ["2 : Int"]);
});

test("commands are not shared, and :reset forgets the inputs", async () => {
  const r = new Repl(new DirectEngine());
  await r.enter("let a = 1");
  await r.enter(":defs");
  assert.deepEqual(r.inputs, ["let a = 1"]);
  await r.enter(":reset");
  assert.deepEqual(r.inputs, []);
  assert.match((await r.enter(":quit"))[0], /no shell/);
});

test("a failed component starts a new session", async () => {
  const engine = {
    async evaluate() {
      throw new Failed("wasm trap: unreachable");
    },
  };
  const r = new Repl(engine);
  r.inputs = ["let a = 1"];
  const lines = await r.enter("a");
  assert.match(lines[0], /failed \(wasm trap: unreachable\); your definitions are gone/);
  assert.deepEqual(r.inputs, []);
});

test("an endless loop stops with an error", async () => {
  const r = new Repl(new DirectEngine());
  const [line] = await r.enter("while true { }");
  assert.match(line, /^error: stopped after/);
});

test("every example runs without errors", async () => {
  for (const [name, inputs] of Object.entries(EXAMPLES)) {
    const r = new Repl(new DirectEngine());
    for (const input of inputs) {
      const lines = await r.enter(input);
      assert.ok(lines.length > 0, `${name}: ${input} gave nothing`);
      for (const line of lines) {
        assert.notEqual(classify(line).kind, "error", `${name}: ${input} gave ${line}`);
      }
    }
  }
});

test("classify", () => {
  assert.deepEqual(classify("3 : Int"), { kind: "value", text: "3", type: "Int" });
  assert.deepEqual(classify('"a : b" : Str'), { kind: "value", text: '"a : b"', type: "Str" });
  assert.deepEqual(classify("f : fn(Int) -> Int, pure"), { kind: "value", text: "f", type: "fn(Int) -> Int, pure" });
  assert.equal(classify("type error: x should be Int, not Str").kind, "error");
  assert.equal(classify("syntax error: line 1: expected }").kind, "error");
  assert.equal(classify("error: division by zero").kind, "error");
  assert.equal(classify("record Contact").kind, "text");
});

test("inputs survive a link", () => {
  const inputs = ['fn greet(name: Str) -> Str { "Héllo, {name}! ✨" }', "greet(\"x\")\n+/=?&#"];
  const encoded = encodeInputs(inputs);
  assert.match(encoded, /^[A-Za-z0-9_-]+$/);
  assert.deepEqual(decodeInputs(encoded), inputs);
  assert.deepEqual(decodeInputs("not base64!"), []);
  assert.deepEqual(decodeInputs(btoa('{"a":1}')), []);
});
