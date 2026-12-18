// The page: a terminal for the REPL (console.js) over the language
// component in a worker (engine.js).

import { Repl, PROMPT, MORE, classify, encodeInputs, decodeInputs } from "./console.js";
import { WorkerEngine } from "./engine.js";
import { EXAMPLES } from "./examples.js";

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

function showOutput(lines) {
  for (const raw of lines) {
    const line = classify(raw);
    const div = show(line.text, line.kind);
    if (line.kind === "value") {
      const type = document.createElement("span");
      type.className = "type";
      type.textContent = ` : ${line.type}`;
      div.append(type);
    }
  }
}

function scrollDown() {
  terminal.scrollTop = terminal.scrollHeight;
  // On a small screen the page scrolls too.
  form.scrollIntoView({ block: "nearest" });
}

function fit() {
  input.style.height = "auto";
  input.style.height = `${input.scrollHeight}px`;
}

function setInput(text) {
  input.value = text;
  fit();
  input.focus();
  input.setSelectionRange(text.length, text.length);
}

/** Run what was typed, showing it as typed. */
async function run(text) {
  const lines = text.split("\n");
  lines.forEach((line, i) => show(`${i === 0 ? repl.prompt : MORE}${line}`, "echo"));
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
      show(`${repl.prompt}${input.value}^C`, "echo");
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

show("Squire language. :help for help.", "note");

// A shared link's inputs run first.
const shared = new URLSearchParams(location.hash.slice(1)).get("code");
if (shared !== null) {
  for (const text of decodeInputs(shared)) {
    await run(text);
  }
}
input.focus();
