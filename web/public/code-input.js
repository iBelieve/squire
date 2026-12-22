// A textarea with syntax highlighting: the textarea's text is transparent
// over a <pre> (its sibling `.code-view`) that shows the same text in
// colour, kept in step on every change and scroll.

import { render } from "./highlight.js";

/** Highlight `textarea` with `lex` (source to tokens). */
export function highlighted(textarea, lex) {
  const view = textarea.parentElement.querySelector(".code-view");
  const refresh = () => {
    view.replaceChildren();
    // A trailing newline needs a character after it to take up a line.
    render(lex(`${textarea.value}\n`), view);
    view.scrollTop = textarea.scrollTop;
    view.scrollLeft = textarea.scrollLeft;
  };
  textarea.addEventListener("input", refresh);
  textarea.addEventListener("scroll", () => {
    view.scrollTop = textarea.scrollTop;
    view.scrollLeft = textarea.scrollLeft;
  });
  refresh();
  return refresh;
}
