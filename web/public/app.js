// The page: a terminal for the REPL (console.js) and the Compile tab
// (compile.js), over the language component in a worker (engine.js).

import { Repl, PROMPT, MORE, classify, encodeInputs, decodeInputs } from "./console.js";
import { WorkerEngine } from "./engine.js";
import { EXAMPLES } from "./examples.js";
import { squire, render } from "./highlight.js";
import { highlighted } from "./code-input.js";
import { CompileTab } from "./compile.js";

const terminal = document.getElementById("terminal");
const output = document.getElementById("output");
const form = document.getElementById("line");
const prompt = document.getElementById("prompt");
const input = document.getElementById("input");
const busy = document.getElementById("busy");

const engine = new WorkerEngine();
const repl = new Repl(engine);
const inputHistory = [];
let historyAt = 0;
let running = false;

function show(text, kind) {
  const line = document.createElement("div");
  line.className = kind;
  line.textContent = text;
  output.append(line);
  return line;
}

/** A line as typed: its prompt, and its code highlighted. */
function showEcho(promptText, code) {
  const line = document.createElement("div");
  line.className = "echo";
  const promptSpan = document.createElement("span");
  promptSpan.className = "echo-prompt";
  promptSpan.textContent = promptText;
  line.append(promptSpan);
  render(squire(code), line);
  output.append(line);
  return line;
}

function showOutput(lines) {
  for (const raw of lines) {
    const line = classify(raw);
    if (line.kind !== "value") {
      show(line.text, line.kind);
      continue;
    }
    // A value is Squire code too: highlight it, then its type.
    const div = document.createElement("div");
    div.className = "value";
    render(squire(line.text), div);
    const type = document.createElement("span");
    type.className = "type";
    type.textContent = ` : ${line.type}`;
    div.append(type);
    output.append(div);
  }
}

function scrollDown() {
  terminal.scrollTop = terminal.scrollHeight;
  // On a small screen the page scrolls too.
  form.scrollIntoView({ block: "nearest" });
}

const refreshInput = highlighted(input, squire);

function fit() {
  input.style.height = "auto";
  input.style.height = `${input.scrollHeight}px`;
}

function setInput(text) {
  input.value = text;
  refreshInput();
  fit();
  input.focus();
  input.setSelectionRange(text.length, text.length);
}

/** Run what was typed, showing it as typed. */
async function run(text) {
  const lines = text.split("\n");
  lines.forEach((line, i) => showEcho(i === 0 ? repl.prompt : MORE, line));
  running = true;
  form.hidden = true;
  const slow = setTimeout(() => {
    busy.hidden = false;
  }, 300);
  try {
    showOutput(await repl.enter(text));
  } finally {
    clearTimeout(slow);
    busy.hidden = true;
    form.hidden = false;
    running = false;
    prompt.textContent = repl.prompt;
    scrollDown();
  }
}

form.addEventListener("submit", (event) => event.preventDefault());

input.addEventListener("input", fit);

input.addEventListener("keydown", async (event) => {
  if (running) {
    return;
  }
  if (event.key === "Enter" && !event.shiftKey) {
    event.preventDefault();
    const text = input.value;
    if (text.trim() !== "") {
      inputHistory.push(text);
    }
    historyAt = inputHistory.length;
    setInput("");
    await run(text);
    input.focus();
  } else if (event.key === "Escape" || (event.key === "c" && event.ctrlKey && input.selectionStart === input.selectionEnd)) {
    event.preventDefault();
    if (repl.pending !== "" || input.value !== "") {
      showEcho(repl.prompt, input.value).append("^C");
      repl.cancel();
      prompt.textContent = PROMPT;
      setInput("");
      scrollDown();
    }
  } else if (event.key === "l" && event.ctrlKey) {
    event.preventDefault();
    output.replaceChildren();
  } else if (event.key === "ArrowUp" && !input.value.slice(0, input.selectionStart).includes("\n")) {
    if (historyAt > 0) {
      event.preventDefault();
      historyAt -= 1;
      setInput(inputHistory[historyAt]);
    }
  } else if (event.key === "ArrowDown" && !input.value.slice(input.selectionEnd).includes("\n")) {
    if (historyAt < inputHistory.length) {
      event.preventDefault();
      historyAt += 1;
      setInput(inputHistory[historyAt] ?? "");
    }
  }
});

document.getElementById("stop").addEventListener("click", () => engine.restart());

document.getElementById("clear").addEventListener("click", () => {
  output.replaceChildren();
  input.focus();
});

document.getElementById("share").addEventListener("click", async (event) => {
  const url = new URL(location.href);
  url.hash = repl.inputs.length === 0 ? "" : `code=${encodeInputs(repl.inputs)}`;
  history.replaceState(null, "", url);
  const button = event.currentTarget;
  try {
    await navigator.clipboard.writeText(url.href);
    button.textContent = "Copied";
  } catch {
    button.textContent = "Link in the address bar";
  }
  setTimeout(() => {
    button.textContent = "Copy link";
  }, 2000);
  input.focus();
});

for (const button of document.querySelectorAll("[data-example]")) {
  button.addEventListener("click", async () => {
    if (running) {
      return;
    }
    // Run it as if typed, after anything unfinished.
    repl.cancel();
    prompt.textContent = PROMPT;
    setInput("");
    for (const text of EXAMPLES[button.dataset.example]) {
      inputHistory.push(text);
      await run(text);
    }
    historyAt = inputHistory.length;
    input.focus();
  });
}

// A click on the terminal that selects nothing goes to the input.
terminal.addEventListener("click", () => {
  if (getSelection().isCollapsed && !running) {
    input.focus();
  }
});

// Tabs: the REPL and Compile. The URL's fragment remembers the second.
const tabs = [...document.querySelectorAll('[role="tab"]')];
let compileTab = null;

function selectTab(tab, focus = true) {
  for (const t of tabs) {
    const selected = t === tab;
    t.setAttribute("aria-selected", String(selected));
    t.tabIndex = selected ? 0 : -1;
    document.getElementById(t.getAttribute("aria-controls")).hidden = !selected;
  }
  if (tab.id === "tab-compile") {
    // A worker of its own, so a compiler failure, which restarts it,
    // leaves the REPL session alone.
    compileTab ??= new CompileTab(new WorkerEngine());
    compileTab.shown(focus);
  } else if (focus) {
    input.focus();
  }
}

for (const tab of tabs) {
  tab.addEventListener("click", () => {
    selectTab(tab);
    const url = new URL(location.href);
    url.hash = tab.id === "tab-compile" ? "compile" : "";
    history.replaceState(null, "", url);
  });
  tab.addEventListener("keydown", (event) => {
    const step = { ArrowRight: 1, ArrowLeft: -1 }[event.key];
    if (step !== undefined) {
      const next = tabs[(tabs.indexOf(tab) + step + tabs.length) % tabs.length];
      next.focus();
      next.click();
    }
  });
}

show("Squire language. :help for help.", "note");

const fragment = new URLSearchParams(location.hash.slice(1));
if (location.hash === "#compile" || fragment.has("program")) {
  selectTab(document.getElementById("tab-compile"));
}

// A shared link's inputs run first.
const shared = fragment.get("code");
if (shared !== null) {
  for (const text of decodeInputs(shared)) {
    await run(text);
  }
}
if (compileTab === null) {
  input.focus();
}
