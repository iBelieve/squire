// The language component, in a worker of its own so a long computation
// never freezes the page. It holds one session: the page sends
// `{ id, source }` and gets back `{ id, outcome }`, or `{ id, failed }`
// once the component has failed (trapped), after which the page starts a
// new worker.

import { repl } from "./lang/lang.js";

let session = null;
let failed = null;
try {
  session = repl.open();
} catch (e) {
  failed = describe(e);
}

self.addEventListener("message", (event) => {
  const { id, source } = event.data;
  if (failed !== null) {
    self.postMessage({ id, failed });
    return;
  }
  try {
    self.postMessage({ id, outcome: session.eval(source) });
  } catch (e) {
    failed = describe(e);
    self.postMessage({ id, failed });
  }
});

self.postMessage({ ready: true });

/** An error from the component: a result's error payload, or a trap. */
function describe(e) {
  if (e !== null && typeof e === "object" && typeof e.payload === "string") {
    return e.payload;
  }
  return e instanceof Error ? e.message : String(e);
}
