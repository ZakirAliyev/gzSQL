// Builds the website into target/site: node site/build.mjs
// The documents in docs/ become pages; the engine is compiled for the browser.

import { execFileSync } from "node:child_process";
import { cpSync, mkdirSync, readFileSync, writeFileSync } from "node:fs";
import { fileURLToPath } from "node:url";
import { toHtml } from "./markdown.mjs";

const root = fileURLToPath(new URL("..", import.meta.url));
const out = `${root}target/site/`;
const CODE = "https://github.com/ZakirAliyev/gzSQL";

const DOCUMENTS = [
  ["SQL", "SQL"],
  ["SERVER", "Server"],
  ["LIMITS", "Limits"],
  ["INTERNALS", "How it works"],
  ["FORMAT", "File format"],
  ["PROTOCOL", "Protocol"],
];
const pageOf = (name) => `${name.toLowerCase()}.html`;

/** A link in docs/ leads to a page here, or to the code on GitHub. */
function link(target) {
  if (/^(https?:|#)/.test(target)) return target;
  const [, name, anchor = ""] = /^([A-Z]+)\.md(#.*)?$/.exec(target) ?? [];
  if (DOCUMENTS.some(([known]) => known === name)) return pageOf(name) + anchor;
  if (target.startsWith("../")) return `${CODE}/blob/main/${target.slice(3)}`;
  throw new Error(`a link to nowhere: ${target}`);
}

function page(file, title, description, content) {
  const links = DOCUMENTS.map(([name, label]) => {
    const current = file === pageOf(name) ? ' aria-current="page"' : "";
    return `<a href="${pageOf(name)}"${current}>${label}</a>`;
  });
  const html = `<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>${title}</title>
<meta name="description" content="${description}">
<meta property="og:title" content="${title}">
<meta property="og:description" content="${description}">
<meta property="og:image" content="https://zakiraliyev.github.io/gzSQL/social-preview.png">
<link rel="icon" href="favicon.ico">
<link rel="apple-touch-icon" href="apple-touch-icon.png">
<link rel="stylesheet" href="style.css">
</head>
<body>
<header class="top">
<a href="./"><picture>
<source media="(prefers-color-scheme: dark)" srcset="logo-dark.png">
<img src="logo-light.png" alt="gzSQL" height="42">
</picture></a>
<nav aria-label="Pages">
${links.join("\n")}
<a href="${CODE}">GitHub</a>
</nav>
</header>
<main>
${content}
</main>
<footer>gzSQL ${version}, MIT license</footer>
</body>
</html>
`;
  writeFileSync(out + file, html);
}

const version = /^version = "(.*)"$/m.exec(readFileSync(`${root}Cargo.toml`, "utf8"))[1];

mkdirSync(out, { recursive: true });
execFileSync("cargo", ["build", "--release", "--locked"], { cwd: `${root}demo`, stdio: "inherit" });
cpSync(`${root}demo/target/wasm32-wasip1/release/gzsql_demo.wasm`, `${out}gzsql.wasm`);
for (const file of ["gzsql.js", "worker.js", "examples.js", "demo.js", "style.css"]) {
  cpSync(`${root}site/${file}`, out + file);
}
for (const file of ["logo-light.png", "logo-dark.png", "favicon.ico", "apple-touch-icon.png", "social-preview.png"]) {
  cpSync(`${root}assets/${file}`, out + file);
}

page(
  "index.html",
  "gzSQL, a SQL database written from zero",
  "A small SQL database in Rust without dependencies. Try it in your browser.",
  readFileSync(`${root}site/index.html`, "utf8"),
);
const anchors = new Map();
for (const [name] of DOCUMENTS) {
  const { html, headings } = toHtml(readFileSync(`${root}docs/${name}.md`, "utf8"), link);
  const [{ text: title }, ...parts] = headings;
  anchors.set(pageOf(name), headings.map((h) => h.id));
  const contents = parts
    .filter((h) => h.level === 2)
    .map((h) => `<li><a href="#${h.id}">${h.html}</a></li>`);
  const nav = `<nav class="contents" aria-label="On this page"><ul>${contents.join("\n")}</ul></nav>`;
  const label = title.includes("gzSQL") ? title : `${title} - gzSQL`;
  page(pageOf(name), label, `${title}: documentation of gzSQL`,
    `<div class="document">${nav}<article>\n${html}</article></div>`);
}

// No link may lead to a page or a heading that is not there.
for (const file of ["index.html", ...anchors.keys()]) {
  for (const [, target] of readFileSync(out + file, "utf8").matchAll(/href="([^"]+)"/g)) {
    const [to, anchor] = target.split("#");
    if (/^https?:/.test(target) || /\.(css|ico|png)$/.test(to) || to === "./") continue;
    const known = anchors.get(to || file);
    if (!known || (anchor && !known.includes(anchor))) throw new Error(`${file}: bad link ${target}`);
  }
}
console.log(`built ${out}`);
