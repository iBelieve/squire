# The web REPL

The Squire language in a browser, in two tabs. **REPL** evaluates as you
type, with the same REPL the OS runs. **Compile to WebAssembly** compiles a
program with the language's compiler (`lang/src/compile`, the one behind
`squire build`) to a WebAssembly component with GC, and shows its core
module as text: the program's functions, types and globals by name, with
the runtime every program carries (`lang/rt`, about 24,000 lines of text)
folded away unless you ask for it. Both tabs highlight Squire, and the
Compile tab highlights WebAssembly text.

It is the same language component the OS runs
([`lang/`](../lang), [`wit/lang.wit`](../wit/lang.wit)), built for
`wasm32-unknown-unknown`, turned into a component and transpiled by
[jco](https://github.com/bytecodealliance/jco) into JavaScript and a core
WebAssembly module. It runs in a Web Worker in the browser, so a long
computation never freezes the page, and the Cloudflare Worker only serves
the files: there is no server code and nothing typed leaves the browser
(unless you share a link, which carries your inputs in its `#` fragment).

```sh
cd web
npm ci
npm run build          # tools/build-web.sh: lang -> component -> public/lang/
npm run dev            # wrangler dev on http://localhost:8787
npm test               # the REPL against the real component, in Node
npm run test:browser   # the page in headless Chromium (npx playwright install chromium first)
```

## Deploying

By hand: `npx wrangler login`, then `npm run build && npm run deploy`. It
deploys a Worker named `squire-repl` (see `wrangler.jsonc`) to
`squire-repl.<your-subdomain>.workers.dev`.

From CI: once CI passes on a push to master,
`.github/workflows/deploy-web.yml` deploys what the `web REPL` job built and
tested. It uses the `CLOUDFLARE_API_TOKEN` (Workers Scripts: Edit, Account
Settings: Read, User Details: Read, Memberships: Read) and
`CLOUDFLARE_ACCOUNT_ID` repository secrets.

## Files

- `public/index.html`, `style.css`, `app.js`: the page, a terminal.
- `public/console.js`: what a typed line does: gathering unfinished code
  (`..>`), starting over when the component fails. The same rules as the
  shell's `squire` command (`system/shell/src/repl.rs`).
- `public/engine.js`, `repl-worker.js`: the component in a Web Worker. Stop
  (it shows once a run takes 300 ms) throws the worker and its session away.
- `public/examples.js`: the example buttons' inputs and the Compile tab's
  programs (the tests run and compile them all).
- `public/compile.js`: the Compile tab. The worker compiles with the
  language component and prints the module with `printer/` (a small Rust
  component around `wasmprinter`, loaded the first time it is needed);
  `public/wat.js` sorts the printed items into the program's and the
  runtime's, by the names the compiler gives them (the runtime's start
  with `rt.`).
- `public/highlight.js`, `code-input.js`: syntax highlighting for Squire and
  WebAssembly text, and textareas that highlight what is typed.
- `public/_headers`: a Content-Security-Policy that allows only this site's
  own scripts, plus compiling WebAssembly.
