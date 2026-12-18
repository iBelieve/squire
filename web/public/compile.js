// The Compile tab: a Squire program in an editor, compiled by the language
// component's compiler (in the worker, engine.js) to a WebAssembly
// component, and its core module shown as text (wat.js), highlighted.

import { Failed, encodeInputs, decodeInputs } from "./console.js";
import { PROGRAMS } from "./examples.js";
import { squire, wat as lexWat, render } from "./highlight.js";
import { highlighted } from "./code-input.js";
import { fold, programStats } from "./wat.js";

export class CompileTab {
  constructor(engine) {
    this.engine = engine;
    this.editor = document.getElementById("program");
    this.example = document.getElementById("program-example");
    this.button = document.getElementById("compile");
    this.runtime = document.getElementById("show-runtime");
    this.download = document.getElementById("download");
    this.view = document.getElementById("wat");
    this.stats = document.getElementById("compile-stats");
    /** The last compile: `{ bytes, wat }`, or null. */
    this.result = null;
    this.compiling = false;
    /** Whether to compile again when the compile running now is done. */
    this.again = false;

    const shared = new URLSearchParams(location.hash.slice(1)).get("program");
    const [source] = shared === null ? [] : decodeInputs(shared);
    this.editor.value = source ?? PROGRAMS[this.example.value];
    this.refresh = highlighted(this.editor, squire);

    this.button.addEventListener("click", () => this.compile());
    this.runtime.addEventListener("change", () => this.show());
    this.example.addEventListener("change", () => {
      this.editor.value = PROGRAMS[this.example.value];
      this.refresh();
      this.compile();
    });
    this.editor.addEventListener("keydown", (event) => this.key(event));
    this.download.addEventListener("click", () => this.save());
    document.getElementById("share-program").addEventListener("click", (event) => this.share(event.currentTarget));
    this.compile();
  }

  /** The tab was selected. */
  shown(focus) {
    if (focus) {
      this.editor.focus();
    }
  }

  key(event) {
    if (event.key === "Enter" && (event.ctrlKey || event.metaKey)) {
      event.preventDefault();
      this.compile();
    } else if (event.key === "Tab" && !event.shiftKey && !event.altKey) {
      // Indent rather than leave the editor; Esc, then Tab, leaves it.
      if (this.escaped) {
        return;
      }
      event.preventDefault();
      document.execCommand("insertText", false, "    ");
    }
    this.escaped = event.key === "Escape";
  }

  async compile() {
    if (this.compiling) {
      // Compile again once this one is done, with what the editor has then.
      this.again = true;
      return;
    }
    this.compiling = true;
    this.button.disabled = true;
    this.button.textContent = "Compiling…";
    const started = performance.now();
    try {
      const result = await this.engine.compile(this.editor.value);
      this.result = result.error === undefined ? result : null;
      this.error = result.error ?? null;
      this.time = performance.now() - started;
    } catch (e) {
      if (!(e instanceof Failed)) {
        throw e;
      }
      this.result = null;
      this.error = `the compiler failed (${e.message}); try again`;
    } finally {
      this.compiling = false;
      this.button.disabled = false;
      this.button.textContent = "Compile";
    }
    if (this.again) {
      this.again = false;
      this.compile();
      return;
    }
    this.show();
  }

  /** Show the last compile's text, or its error. */
  show() {
    this.view.replaceChildren();
    this.download.disabled = this.result === null;
    if (this.result === null) {
      this.stats.textContent = "";
      const error = document.createElement("span");
      error.className = "error";
      error.textContent = this.error ?? "";
      this.view.append(error);
      return;
    }
    const { bytes, wat } = this.result;
    const stats = programStats(wat);
    this.stats.textContent =
      `${kb(bytes.length)} component, ${stats.functions} functions and ${stats.types} types of the program's own` +
      ` (${Math.round(this.time)} ms)`;
    for (const piece of fold(wat, this.runtime.checked)) {
      if (piece.runtime && !piece.folded) {
        // The runtime is long: plain text, dimmed, is quicker.
        const span = document.createElement("span");
        span.className = "runtime";
        span.textContent = piece.text;
        this.view.append(span);
      } else if (piece.folded) {
        const span = document.createElement("span");
        span.className = "t-comment folded";
        span.textContent = piece.text;
        this.view.append(span);
      } else {
        render(lexWat(piece.text), this.view);
      }
    }
  }

  save() {
    if (this.result === null) {
      return;
    }
    const url = URL.createObjectURL(new Blob([this.result.bytes], { type: "application/wasm" }));
    const link = document.createElement("a");
    link.href = url;
    link.download = "program.wasm";
    link.click();
    setTimeout(() => URL.revokeObjectURL(url), 1000);
  }

  async share(button) {
    const url = new URL(location.href);
    url.hash = `program=${encodeInputs([this.editor.value])}`;
    history.replaceState(null, "", url);
    try {
      await navigator.clipboard.writeText(url.href);
      button.textContent = "Copied";
    } catch {
      button.textContent = "Link in the address bar";
    }
    setTimeout(() => {
      button.textContent = "Copy link";
    }, 2000);
  }
}

function kb(bytes) {
  return `${(bytes / 1024).toFixed(1)} KB`;
}
