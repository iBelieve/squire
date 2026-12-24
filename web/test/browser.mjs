// End to end: the page served by `wrangler dev`, in headless Chromium.
// Types at the REPL, runs an example, follows a shared link, compiles in
// the Compile tab and checks the browser reported no errors (a
// Content-Security-Policy violation, say).
//
//   npm run build && npm run test:browser
//
// CHROMIUM_PATH picks a Chromium other than Playwright's own.

import { spawn } from "node:child_process";
import assert from "node:assert/strict";
import { chromium } from "playwright";

const port = 8790 + Math.floor(Math.random() * 100);
const base = `http://localhost:${port}/`;

const server = spawn("npx", ["wrangler", "dev", "--port", String(port), "--log-level", "warn"], {
  cwd: new URL("..", import.meta.url),
  stdio: ["ignore", "inherit", "inherit"],
  detached: true,
});

async function waitForServer() {
  for (let i = 0; i < 120; i++) {
    try {
      if ((await fetch(base)).ok) {
        return;
      }
    } catch {
      // Not up yet.
    }
    await new Promise((resolve) => setTimeout(resolve, 500));
  }
  throw new Error("wrangler dev did not start");
}

const browser = await chromium.launch(process.env.CHROMIUM_PATH ? { executablePath: process.env.CHROMIUM_PATH } : {});
try {
  await waitForServer();
  const page = await browser.newPage();
  const problems = [];
  page.on("console", (message) => {
    if (message.type() === "error" || message.type() === "warning") {
      problems.push(message.text());
    }
  });
  page.on("pageerror", (error) => problems.push(error.message));
  await page.goto(base);

  const input = page.locator("#input");
  const idle = () => page.waitForFunction(() => !document.getElementById("line").hidden);
  const lines = () => page.locator("#output div").allInnerTexts();
  async function type(text) {
    await input.fill(text);
    await input.press("Enter");
    await idle();
  }

  await type("1 + 2");
  assert.equal((await lines()).at(-1), "3 : Int");

  await type("fn double(x: Int) -> Int {");
  assert.equal(await page.textContent("#prompt"), "..> ");
  await type("  x * 2");
  await type("}");
  await type("double(21)");
  assert.deepEqual((await lines()).slice(-2), ["sq> double(21)", "42 : Int"]);

  await type('let s: Int = "a"');
  assert.equal(await page.locator("#output div.error").last().innerText(), "type error: s should be Int, not Str");

  // The longest expression the parser takes, in brackets, fits the stack of
  // the worker, which is the smallest that the compiler runs on. (The call of
  // len counts too.)
  const long = (first, next, n) => `${"[".repeat(58)}${first}${next.repeat(n - 1)}${"]".repeat(58)}.len()`;
  for (const [first, next] of [["true", " && true"], ["1", ".abs()"]]) {
    await type(long(first, next, 64));
    assert.equal((await lines()).at(-1), "1 : Int", next);
    await type(long(first, next, 65));
    assert.match((await lines()).at(-1), /^syntax error: .*more than 64 operators and calls in a row/, next);
  }

  // Stop throws the session away and starts a new one. The button shows
  // once a run takes 300 ms; this loop takes longer before its 10 million
  // steps are up, but the test clicks at once rather than race it.
  await type("let kept = 1");
  await input.fill("var n = 0\nwhile true { n += 1 }");
  await input.press("Enter");
  await page.evaluate(() => document.getElementById("stop").click());
  await idle();
  assert.deepEqual((await lines()).slice(-2), [
    "the language component failed (stopped); your definitions are gone",
    "started a new session",
  ]);
  await type("kept");
  assert.equal((await lines()).at(-1), "type error: kept is not defined");

  // An example runs input by input, as typed.
  await page.click("[data-example=live]");
  await page.waitForFunction(() => document.getElementById("output").innerText.includes("Hi there, Ada."));
  await idle();

  // A shared link runs the same inputs again, in a new page.
  await page.context().grantPermissions(["clipboard-read", "clipboard-write"]);
  await page.click("#share");
  const shared = page.url();
  assert.match(shared, /#code=[A-Za-z0-9_-]+$/);
  const again = await browser.newPage();
  again.on("pageerror", (error) => problems.push(error.message));
  await again.goto(shared);
  await again.waitForFunction(() => document.getElementById("output").innerText.includes("Hi there, Ada."));
  // Only what ran since the stop: its session started then.
  const replayed = await again.locator("#output").innerText();
  assert.ok(replayed.includes('["Hello, Ada!", "Hello, Alan!"]'));
  assert.ok(!replayed.includes("double"));

  // Code is highlighted as it is typed, and as it is shown.
  await input.fill("let n = 1");
  assert.equal(await page.locator("#line .code-view .t-keyword").first().innerText(), "let");
  await input.fill("");
  assert.ok((await page.locator("#output .echo .t-function").count()) > 0);

  // The Compile tab compiles its first example and shows the program's
  // part of the module.
  // Switching programs while the first one compiles compiles the new one.
  await page.click("#tab-compile");
  await page.selectOption("#program-example", "shapes");
  await page.waitForFunction(() => document.getElementById("wat").innerText.includes("(type $Shape.Circle"));
  await page.selectOption("#program-example", "fib");
  assert.ok(page.url().endsWith("#compile"));
  const wat = page.locator("#wat");
  await page.waitForFunction(() => document.getElementById("wat").innerText.includes("(func $fib"));
  assert.match(await page.textContent("#compile-stats"), /KB component, \d+ functions and \d+ types/);
  assert.ok(!(await wat.innerText()).includes("(func $rt."));
  assert.ok((await page.locator("#wat .t-instruction").count()) > 50);
  assert.equal(await page.isDisabled("#download"), false);

  await page.check("#show-runtime");
  assert.ok((await wat.innerText()).includes("(func $rt.concat"));
  await page.uncheck("#show-runtime");

  await page.selectOption("#program-example", "closures");
  await page.waitForFunction(() => document.getElementById("wat").innerText.includes("$counter.fn#"));

  // A type error shows instead, and Ctrl+Enter compiles.
  const editor = page.locator("#program");
  await editor.fill('let x: Int = "a"');
  await editor.press("Control+Enter");
  await page.waitForFunction(() => document.querySelector("#wat .error")?.innerText.startsWith("type error"));
  assert.equal(await page.isDisabled("#download"), true);

  // A program link opens the tab with the program.
  // (Its function calls itself, so it is not compiled into its caller.)
  await editor.fill("fn down(n: Int) -> Int { if n < 1 { n } else { down(n - 1) } }\nprint(down(3))");
  await page.click("#share-program");
  const linked = await browser.newPage();
  linked.on("pageerror", (error) => problems.push(error.message));
  await linked.goto(page.url());
  await linked.waitForFunction(() => document.getElementById("wat").innerText.includes("(func $down"));
  assert.equal(await linked.getAttribute("#tab-compile", "aria-selected"), "true");

  // Stop while the component is still loading: the input comes back, and
  // the next session works. The first load waits until Stop is clicked.
  const loading = await browser.newPage();
  loading.on("pageerror", (error) => problems.push(error.message));
  let release;
  const released = new Promise((resolve) => (release = resolve));
  let held = false;
  await loading.route("**/lang/lang.core.wasm", async (route) => {
    if (!held) {
      held = true;
      await released;
    }
    await route.continue();
  });
  await loading.goto(base);
  await loading.locator("#input").fill("1 + 2");
  await loading.locator("#input").press("Enter");
  await loading.evaluate(() => document.getElementById("stop").click());
  release();
  await loading.waitForFunction(() => !document.getElementById("line").hidden);
  await loading.locator("#input").fill("2 + 3");
  await loading.locator("#input").press("Enter");
  await loading.waitForFunction(() => document.getElementById("output").innerText.includes("5 : Int"));

  assert.deepEqual(problems, []);
  console.log("browser test passed");
} finally {
  await browser.close();
  process.kill(-server.pid);
}
