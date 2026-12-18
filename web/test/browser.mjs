// End to end: the page served by `wrangler dev`, in headless Chromium.
// Types at the REPL, runs an example, follows a shared link and checks the
// browser reported no errors (a Content-Security-Policy violation, say).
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

  assert.deepEqual(problems, []);
  console.log("browser test passed");
} finally {
  await browser.close();
  process.kill(-server.pid);
}
