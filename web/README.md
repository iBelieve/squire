# The web REPL

The Squire language in a browser: the same REPL component the OS runs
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

From CI: add `CLOUDFLARE_API_TOKEN` (a token from the "Edit Cloudflare
Workers" template) and `CLOUDFLARE_ACCOUNT_ID` as repository secrets, and
every push to master deploys what the `web REPL` job built and tested.

## Files

- `public/index.html`, `style.css`, `app.js`: the page, a terminal.
- `public/console.js`: what a typed line does: gathering unfinished code
  (`..>`), starting over when the component fails. The same rules as the
  shell's `squire` command (`system/shell/src/repl.rs`).
- `public/engine.js`, `repl-worker.js`: the component in a Web Worker. Stop
  (it shows once a run takes 300 ms) throws the worker and its session away.
- `public/examples.js`: the example buttons' inputs (the tests run them all).
- `public/_headers`: a Content-Security-Policy that allows only this site's
  own scripts, plus compiling WebAssembly.
