// The Compile tab's text: a compiled program's module, as the printer
// (web/printer) prints it, split into its top-level items and sorted into
// the program's and the runtime's.
//
// Every compiled program starts with the same runtime (lang/rt: rt.wat and
// fmt.rs), about 24,000 lines of text, and the program's own items come
// after it. The compiler names things (lang/src/compile/module.rs): the
// runtime's names start with `rt.`, fmt.rs's go unnamed, and everything the
// program adds is named. Its types are one recursion group, the last type
// item, with any plain function types after it.

/**
 * The module's top-level items, in order: `{ text, runtime }` with `text`
 * their lines (each ending in a newline), and the module's first and last
 * lines apart.
 */
export function items(wat) {
  const lines = wat.split("\n");
  if (lines.at(-1) === "") {
    lines.pop();
  }
  const head = `${lines[0]}\n`;
  const tail = `${lines.at(-1)}\n`;
  const found = [];
  for (const line of lines.slice(1, -1)) {
    if (line.startsWith("  (") || found.length === 0) {
      found.push({ text: "" });
    }
    found.at(-1).text += `${line}\n`;
  }
  // The program's types: its recursion group, the last, and any plain
  // function types after it (those the component model lifts and lowers).
  let group = -1;
  found.forEach((item, i) => {
    if (/^ {2}\(rec\b/.test(item.text)) {
      group = i;
    }
  });
  found.forEach((item, i) => {
    item.runtime = isRuntime(item.text, group !== -1 && i >= group);
  });
  return { head, items: found, tail };
}

function isRuntime(text, programTypes) {
  const [, kind, name] = /^ {2}\((\w+)(?: (\$\S+))?/.exec(text) ?? [];
  switch (kind) {
    case "type":
    case "rec":
      return !programTypes;
    case "export":
      return !text.startsWith('  (export "run"');
    case "elem":
      // The program's: the functions its closures name (`ref.func`).
      return !/^ {2}\(elem (?:\(;\d+;\) )?declare /.test(text);
    case "func":
    case "global":
    case "data":
      return name === undefined || name.startsWith("$rt.");
    default:
      return true;
  }
}

/**
 * The text to show: the module with runs of the runtime's items folded
 * into a comment, unless `runtime` (then all of it). Pieces are
 * `{ text, runtime }`, so the runtime can look different.
 */
export function fold(wat, runtime = false) {
  const { head, items: all, tail } = items(wat);
  const pieces = [{ text: head, runtime: false }];
  let hidden = [];
  const flush = () => {
    if (hidden.length > 0) {
      pieces.push({ text: `  ;; ${summary(hidden)}\n`, runtime: true, folded: true });
      hidden = [];
    }
  };
  for (const item of all) {
    if (item.runtime && !runtime) {
      hidden.push(item);
      continue;
    }
    flush();
    pieces.push({ text: item.text, runtime: item.runtime });
  }
  flush();
  pieces.push({ text: tail, runtime: false });
  return pieces;
}

/** "runtime, hidden: 77 types, 1 import and 120 functions". */
function summary(hidden) {
  const counts = new Map();
  for (const item of hidden) {
    const kind = /^ {2}\((\w+)/.exec(item.text)?.[1] ?? "item";
    counts.set(kind, (counts.get(kind) ?? 0) + 1);
  }
  const words = {
    func: ["function", "functions"],
    rec: ["type group", "type groups"],
    data: ["data segment", "data segments"],
    memory: ["memory", "memories"],
    elem: ["element segment", "element segments"],
  };
  const parts = [...counts].map(([kind, n]) => {
    const [one, many] = words[kind] ?? [kind, `${kind}s`];
    return `${n} ${n === 1 ? one : many}`;
  });
  const list = parts.length === 1 ? parts[0] : `${parts.slice(0, -1).join(", ")} and ${parts.at(-1)}`;
  return `runtime, hidden: ${list}`;
}

/** How much of the module is the program's: counts of its items. */
export function programStats(wat) {
  const stats = { functions: 0, types: 0, lines: 0, runtimeLines: 0 };
  for (const item of items(wat).items) {
    const lines = item.text.split("\n").length - 1;
    if (item.runtime) {
      stats.runtimeLines += lines;
      continue;
    }
    stats.lines += lines;
    if (item.text.startsWith("  (func")) {
      stats.functions += 1;
    } else if (/^ {2}\(rec\b/.test(item.text)) {
      stats.types += (item.text.match(/^ {4}\(type /gm) ?? []).length;
    } else if (item.text.startsWith("  (type")) {
      stats.types += 1;
    }
  }
  return stats;
}
