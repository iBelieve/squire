// Syntax highlighting for Squire and for WebAssembly text: source in,
// tokens out (`{ type, text }`, whose texts join back into the source),
// and tokens into DOM spans. Kept small and forgiving: it colours what it
// recognises and leaves the rest plain, so unfinished code is fine.

const SQUIRE_KEYWORDS = new Set([
  "let", "var", "const", "comptime", "fn", "if", "else", "while", "for", "in", "return", "break", "continue", "match", "await",
  "record", "class", "resource", "own", "enum", "trait", "impl", "self", "use", "pub", "provide", "interface", "yield",
]);
const SQUIRE_CONSTANTS = new Set(["true", "false", "nil"]);

/** Squire source as tokens. */
export function squire(source) {
  const tokens = [];
  lexSquire(source, 0, tokens, false);
  return tokens;
}

/**
 * Lex Squire from `at`, into `tokens`. Inside a string's `{...}`
 * (`nested`), stop at the `}` that closes it and return where.
 */
function lexSquire(source, at, tokens, nested) {
  let depth = 0;
  let i = at;
  const push = (type, text) => {
    if (text === "") {
      return;
    }
    const last = tokens.at(-1);
    if (last !== undefined && last.type === type && type === "plain") {
      last.text += text;
    } else {
      tokens.push({ type, text });
    }
  };
  while (i < source.length) {
    const rest = source.slice(i);
    let m;
    if (nested && source[i] === "}" && depth === 0) {
      return i;
    }
    if ((m = /^\/\/[^\n]*/.exec(rest))) {
      push("comment", m[0]);
    } else if (source[i] === '"') {
      i = lexString(source, i, tokens);
      continue;
    } else if ((m = /^r(#*)"(?:[^\n]*?"\1|[^\n]*)/.exec(rest))) {
      push("string", m[0]);
    } else if ((m = /^\d[\d_]*(\.\d[\d_]*)?/.exec(rest))) {
      push("number", m[0]);
    } else if ((m = /^[A-Za-z_][A-Za-z0-9_]*/.exec(rest))) {
      const word = m[0];
      const after = source.slice(i + word.length);
      // `test` is a word of the language only before a name in quotes, and
      // `fake` before a type's name and a block, and `is` between a value and
      // a pattern.
      if (
        SQUIRE_KEYWORDS.has(word) ||
        (word === "test" && /^\s*"/.test(after)) ||
        (word === "fake" && /^\s+[A-Za-z_]\w*\s*\{/.test(after)) ||
        (word === "is" && /[\w)\]"'?] +$/.test(source.slice(0, i)) && /^\s+[-.\w"'(]/.test(after))
      ) {
        push("keyword", word);
      } else if (SQUIRE_CONSTANTS.has(word)) {
        push("constant", word);
      } else if (/^[A-Z]/.test(word)) {
        push("type", word);
      } else if (/^\s*\(/.test(after) || /^\s*<[^>]*>\s*\(/.test(after)) {
        push("function", word);
      } else {
        push("plain", word);
      }
    } else {
      const c = source[i];
      if (nested && c === "{") {
        depth += 1;
      } else if (nested && c === "}") {
        depth -= 1;
      }
      m = /^(->|=>|\.\.|===?|!==?|<=|>=|&&|\|\||[-+*\/%=<>!?])/.exec(rest);
      if (m) {
        push("operator", m[0]);
      } else {
        push("plain", c);
      }
      i += m ? m[0].length : 1;
      continue;
    }
    i += m[0].length;
  }
  return i;
}

/** A string from its opening quote: its text, and the code inside `{...}`. */
function lexString(source, start, tokens) {
  let i = start + 1;
  let text = '"';
  const flush = () => {
    if (text !== "") {
      tokens.push({ type: "string", text });
      text = "";
    }
  };
  while (i < source.length) {
    const c = source[i];
    if (c === "\\" && i + 1 < source.length) {
      const escape = /^\\u\{[0-9a-fA-F]*\}/.exec(source.slice(i))?.[0] ?? source.slice(i, i + 2);
      text += escape;
      i += escape.length;
    } else if ((c === "{" && source[i + 1] === "{") || (c === "}" && source[i + 1] === "}")) {
      text += c + c;
      i += 2;
    } else if (c === "{") {
      flush();
      tokens.push({ type: "interpolation", text: "{" });
      i = lexSquire(source, i + 1, tokens, true);
      if (source[i] === "}") {
        tokens.push({ type: "interpolation", text: "}" });
        i += 1;
      }
    } else if (c === '"' || c === "\n") {
      text += c;
      i += 1;
      break;
    } else {
      text += c;
      i += 1;
    }
  }
  flush();
  return i;
}

const WAT_TYPES = new Set([
  "i32", "i64", "f32", "f64", "v128", "i8", "i16", "mut", "ref", "null", "funcref", "externref", "anyref",
  "eqref", "i31ref", "structref", "arrayref", "nullref", "exnref", "any", "eq", "struct", "array", "func",
  "extern", "none", "noextern", "nofunc", "i31", "exn",
]);

/** WebAssembly text as tokens. */
export function wat(source) {
  const tokens = [];
  let i = 0;
  let afterParen = false;
  const push = (type, text) => {
    const last = tokens.at(-1);
    if (last !== undefined && last.type === type && type === "plain") {
      last.text += text;
    } else {
      tokens.push({ type, text });
    }
  };
  while (i < source.length) {
    const rest = source.slice(i);
    let m;
    if ((m = /^;;[^\n]*/.exec(rest)) || (m = /^\(;[\s\S]*?;\)/.exec(rest))) {
      push("comment", m[0]);
    } else if ((m = /^"(?:[^"\\]|\\.)*"?/.exec(rest))) {
      push("string", m[0]);
    } else if ((m = /^\$(?:"(?:[^"\\]|\\.)*"|[0-9A-Za-z!#$%&'*+\-./:<=>?@\\^_`|~]+)/.exec(rest))) {
      push("name", m[0]);
    } else if ((m = /^[+-]?(?:0x[0-9a-fA-F_.]+(?:p[+-]?\d+)?|\d[\d_]*(?:\.[\d_]*)?(?:e[+-]?\d+)?|inf|nan(?::0x[0-9a-f]+)?)(?![\w.$])/.exec(rest))) {
      push("number", m[0]);
    } else if ((m = /^[a-z][0-9A-Za-z_.\/:=@-]*/.exec(rest))) {
      const word = m[0];
      if (afterParen && word !== "ref" && word !== "mut") {
        push("keyword", word);
      } else if (WAT_TYPES.has(word)) {
        push("type", word);
      } else {
        push("instruction", word);
      }
    } else {
      push(rest[0] === "(" || rest[0] === ")" ? "paren" : "plain", rest[0]);
      afterParen = rest[0] === "(";
      i += 1;
      continue;
    }
    afterParen = false;
    i += m[0].length;
  }
  return tokens;
}

/** Tokens as spans (plain text as text), appended to `parent`. */
export function render(tokens, parent) {
  const doc = parent.ownerDocument;
  const fragment = doc.createDocumentFragment();
  for (const { type, text } of tokens) {
    if (type === "plain") {
      fragment.append(text);
    } else {
      const span = doc.createElement("span");
      span.className = `t-${type}`;
      span.textContent = text;
      fragment.append(span);
    }
  }
  parent.append(fragment);
}
