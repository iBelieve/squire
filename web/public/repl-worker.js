// The language component, in a worker of its own so a long computation
// never freezes the page. It holds one REPL session and compiles programs:
// the page sends `{ id, source }` to evaluate at the REPL, or
// `{ id, compile }` to compile a program, and gets back `{ id, outcome }`
// or `{ id, compiled }`, or `{ id, failed }` once the component has failed
// (trapped), after which the page starts a new worker.

import { repl, compiler } from "./lang/lang.js";

let session = null;
let failed = null;
try {
  session = repl.open();
} catch (e) {
  failed = describe(e);
}

/** The printer (web/printer), loaded the first time a program compiles. */
let printer = null;

self.addEventListener("message", async (event) => {
  const { id, source, compile } = event.data;
  if (failed !== null) {
    self.postMessage({ id, failed });
    return;
  }
  if (compile !== undefined) {
    const compiled = await build(compile);
    self.postMessage(failed === null ? { id, compiled } : { id, failed });
    return;
  }
  try {
    self.postMessage({ id, outcome: session.eval(source) });
  } catch (e) {
    failed = describe(e);
    self.postMessage({ id, failed });
  }
});

/**
 * Compile `source`: `{ bytes, wat }`, the component and its core module as
 * text, or `{ error }`, why it did not compile.
 */
async function build(source) {
  let bytes;
  try {
    bytes = compiler.build(source);
  } catch (e) {
    // An error result is the program's fault; anything else, the
    // component's.
    if (e !== null && typeof e === "object" && typeof e.payload === "string") {
      return { error: e.payload };
    }
    failed = describe(e);
    return null;
  }
  try {
    printer ??= (await import("./printer/printer.js")).printer;
    return { bytes, wat: printer.print(bytes) };
  } catch (e) {
    return { bytes, error: `printing the module failed: ${describe(e)}` };
  }
}

self.postMessage({ ready: true });

/** An error from a component: a result's error payload, or a trap. */
function describe(e) {
  if (e !== null && typeof e === "object" && typeof e.payload === "string") {
    return e.payload;
  }
  return e instanceof Error ? e.message : String(e);
}
