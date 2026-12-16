import { EXAMPLES, sampleData } from "./examples.js";

const $ = (id) => document.getElementById(id);
const [editor, results, run, stop, reset, status] =
  ["sql", "results", "run", "stop", "reset", "status"].map($);

let worker;
let next = 0;
const waiting = new Map();

function send(sql) {
  return new Promise((resolve) => {
    waiting.set(next, resolve);
    worker.postMessage({ id: next++, sql });
  });
}

/** Begins with a new database. */
async function start() {
  worker?.terminate();
  for (const resolve of waiting.values()) resolve({ stopped: true });
  waiting.clear();
  worker = new Worker("worker.js", { type: "module" });
  worker.onmessage = ({ data }) => {
    waiting.get(data.id)?.(data);
    waiting.delete(data.id);
  };
  worker.onerror = () => {
    for (const resolve of waiting.values()) resolve({ broken: "this browser could not start it" });
    waiting.clear();
  };
  setBusy(true, "Loading the database…");
  const answer = await send(sampleData());
  if (answer.stopped) return false;
  setBusy(false, "");
  const failed = answer.broken ?? answer.answers.find((a) => a.error)?.error;
  if (failed) {
    showMessage(`The demo does not work here: ${failed}`, "error");
    run.disabled = true;
  }
  return !failed;
}

function setBusy(isBusy, text) {
  run.disabled = isBusy;
  stop.hidden = !isBusy;
  status.textContent = text;
}

async function runEditor() {
  if (run.disabled) return;
  const { selectionStart: from, selectionEnd: to, value } = editor;
  const sql = from === to ? value : value.slice(from, to);
  setBusy(true, "Running…");
  const answer = await send(sql);
  if (answer.stopped) return;
  if (answer.broken) {
    if (await start()) {
      showMessage(`The engine gave up (${answer.broken}) and began anew with the sample data.`, "error");
    }
    return;
  }
  setBusy(false, `${answer.ms < 10 ? answer.ms.toFixed(1) : Math.round(answer.ms)} ms`);
  results.replaceChildren(...answer.answers.map(show));
  if (answer.answers.length === 0) showMessage("There is no statement to run.");
}

function element(name, text, className) {
  const made = document.createElement(name);
  if (text !== undefined) made.textContent = text;
  if (className) made.className = className;
  return made;
}

function showMessage(text, className = "done") {
  results.replaceChildren(element("p", text, className));
}

const rows = (n) => (n === 1 ? "1 row" : `${n.toLocaleString("en")} rows`);

function show(answer) {
  if (answer.error) return element("p", answer.error, "error");
  if (answer.done) {
    const count = answer.changed === null ? "" : `, ${rows(answer.changed)}`;
    return element("p", answer.done + count, "done");
  }
  const table = element("table");
  const head = table.createTHead().insertRow();
  for (const { name, number } of answer.columns) {
    const cell = element("th", name, number ? "number" : "");
    cell.scope = "col";
    head.append(cell);
  }
  const body = table.createTBody();
  for (const row of answer.rows) {
    const line = body.insertRow();
    row.forEach((value, i) => {
      const kind = value === null ? "null" : answer.columns[i].number ? "number" : "";
      line.append(element("td", value ?? "NULL", kind));
    });
  }
  const box = element("div", undefined, "table");
  box.tabIndex = 0; // so that the keyboard can scroll it
  box.append(table);
  const shown = answer.rows.length < answer.count ? `, the first ${answer.rows.length} are shown` : "";
  const figure = element("figure");
  figure.append(box, element("figcaption", rows(answer.count) + shown));
  return figure;
}

const buttons = EXAMPLES.map((example) => {
  const button = element("button", example.name);
  button.type = "button";
  button.onclick = () => {
    choose(button, example);
    runEditor();
  };
  return button;
});
$("examples").append(...buttons);

function choose(button, example) {
  for (const other of buttons) other.setAttribute("aria-pressed", String(other === button));
  editor.value = example.sql();
}

run.onclick = runEditor;
editor.onkeydown = (event) => {
  if (event.key === "Enter" && (event.ctrlKey || event.metaKey)) {
    event.preventDefault();
    runEditor();
  }
};
const startOver = async (text) => {
  if (await start()) showMessage(text);
};
stop.onclick = () => startOver("Stopped. The database began anew with the sample data.");
reset.onclick = () => startOver("The database began anew with the sample data.");

choose(buttons[0], EXAMPLES[0]);
if (await start()) runEditor();
