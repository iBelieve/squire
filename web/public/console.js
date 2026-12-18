// What the REPL does with a typed line, apart from the page: gathers lines
// of unfinished code, and starts over when the language component fails.
// The same rules as the shell's `squire` command (system/shell/src/repl.rs).

/** The prompt. */
export const PROMPT = "sq> ";
/** The prompt for more lines of unfinished code. */
export const MORE = "..> ";

/** The language component failed (it trapped, or was stopped). */
export class Failed extends Error {}

/**
 * A REPL over an engine: something with `evaluate(source)`, which resolves
 * to the component's outcome (`{ tag: "incomplete" }` or
 * `{ tag: "done", val: lines }`) or rejects with `Failed`, after which it
 * has a fresh session.
 */
export class Repl {
  constructor(engine) {
    this.engine = engine;
    this.pending = "";
    /** The inputs that ran, for sharing. */
    this.inputs = [];
  }

  get prompt() {
    return this.pending === "" ? PROMPT : MORE;
  }

  /** Forget unfinished code (Escape or Ctrl-C). */
  cancel() {
    this.pending = "";
  }

  /**
   * Take what was typed (one line, or several pasted): resolves to the
   * lines to show.
   */
  async enter(text) {
    if (this.pending === "") {
      const command = text.trim();
      if (command === "") {
        return [];
      }
      if (command === ":quit" || command === ":q") {
        return ["There is no shell to go back to here. :reset forgets your definitions."];
      }
    }
    const source = this.pending === "" ? text : `${this.pending}\n${text}`;
    this.pending = "";
    let outcome;
    try {
      outcome = await this.engine.evaluate(source);
    } catch (e) {
      if (!(e instanceof Failed)) {
        throw e;
      }
      this.inputs = [];
      return [`the language component failed (${e.message}); your definitions are gone`, "started a new session"];
    }
    if (outcome.tag === "incomplete") {
      this.pending = source;
      return [];
    }
    if (source.trim() === ":reset") {
      this.inputs = [];
    } else if (!source.trimStart().startsWith(":")) {
      this.inputs.push(source);
    }
    return outcome.val;
  }
}

/** How to show an output line: "error", or "value" with its type apart. */
export function classify(line) {
  if (/^(syntax error|type error|error)\b/.test(line)) {
    return { kind: "error", text: line };
  }
  const typed = /^(.*) : ([^"]+)$/s.exec(line);
  if (typed !== null) {
    return { kind: "value", text: typed[1], type: typed[2] };
  }
  return { kind: "text", text: line };
}

/** Inputs as a URL fragment, and back. */
export function encodeInputs(inputs) {
  const bytes = new TextEncoder().encode(JSON.stringify(inputs));
  let binary = "";
  for (const byte of bytes) {
    binary += String.fromCharCode(byte);
  }
  return btoa(binary).replaceAll("+", "-").replaceAll("/", "_").replace(/=+$/, "");
}

export function decodeInputs(text) {
  try {
    const binary = atob(text.replaceAll("-", "+").replaceAll("_", "/"));
    const bytes = Uint8Array.from(binary, (c) => c.charCodeAt(0));
    const inputs = JSON.parse(new TextDecoder().decode(bytes));
    if (Array.isArray(inputs) && inputs.every((input) => typeof input === "string")) {
      return inputs;
    }
  } catch {
    // Not inputs: ignore it.
  }
  return [];
}
