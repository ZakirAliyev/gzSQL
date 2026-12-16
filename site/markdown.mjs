// The part of Markdown that docs/ uses: headings, paragraphs, lists, tables, code,
// bold text and links. Anything else fails the build instead of looking wrong.

const escape = (text) =>
  text.replace(/&/g, "&amp;").replace(/</g, "&lt;").replace(/>/g, "&gt;").replace(/"/g, "&quot;");

function inline(text, link) {
  // Code first, as nothing in it has a meaning.
  return text
    .split(/(`[^`]+`)/)
    .map((part, i) => {
      if (i % 2 === 1) return `\0${escape(part.slice(1, -1))}\x01`;
      return escape(part);
    })
    .join("")
    .replace(/\[([^\]]+)\]\(([^)\s]+)\)/g, (_, label, to) => `<a href="${link(to)}">${label}</a>`)
    .replace(/\*\*(.+?)\*\*/gs, "<strong>$1</strong>")
    .replaceAll("\0", "<code>")
    .replaceAll("\x01", "</code>");
}

/** As on GitHub. */
const slug = (text) =>
  text.toLowerCase().replace(/[^\p{L}\p{N}\s-]/gu, "").trim().replace(/\s/g, "-");

const plain = (text) => text.replace(/`|\*\*/g, "").replace(/\[([^\]]+)\]\([^)]*\)/g, "$1");

export function toHtml(markdown, link) {
  const headings = [];
  const isItem = (line) => /^(- |\d+\. )/.test(line);

  function blocks(lines) {
    let html = "";
    let i = 0;
    while (i < lines.length) {
      const line = lines[i];
      const heading = /^(#{1,3}) (.+)$/.exec(line);
      if (line.trim() === "") {
        i++;
      } else if (line.startsWith("```")) {
        const end = lines.indexOf("```", i + 1);
        if (end < 0) throw new Error(`code without an end: ${lines[i + 1]}`);
        html += `<pre><code>${escape(lines.slice(i + 1, end).join("\n"))}</code></pre>\n`;
        i = end + 1;
      } else if (heading) {
        const [, { length: level }, text] = heading;
        const made = { level, id: slug(plain(text)), text: plain(text), html: inline(text, link) };
        if (headings.some((h) => h.id === made.id)) throw new Error(`twice: ${text}`);
        headings.push(made);
        html += `<h${level} id="${made.id}">${made.html}</h${level}>\n`;
        i++;
      } else if (line.startsWith("|")) {
        const rows = [];
        for (; lines[i]?.startsWith("|"); i++) rows.push(cells(lines[i]));
        const row = (tag, cells) => `<tr>${cells.map((c) => `<${tag}>${inline(c, link)}</${tag}>`).join("")}</tr>`;
        const [head, , ...body] = rows;
        html += `<div class="table"><table><thead>${row("th", head)}</thead>\n<tbody>`;
        html += `${body.map((r) => row("td", r)).join("\n")}</tbody></table></div>\n`;
      } else if (isItem(line)) {
        const tag = line.startsWith("-") ? "ul" : "ol";
        html += `<${tag}>\n`;
        while (i < lines.length && isItem(lines[i])) {
          const indent = lines[i].indexOf(" ") + 1;
          const item = [lines[i].slice(indent)];
          for (i++; i < lines.length && (lines[i].trim() === "" || lines[i].startsWith(" ")); i++) {
            item.push(lines[i].slice(indent));
          }
          const inside = blocks(item);
          // A single paragraph needs no tag of its own.
          const single = /^<p>((?:(?!<p>)[\s\S])*)<\/p>\n$/.exec(inside);
          html += `<li>${single ? single[1] : inside}</li>\n`;
        }
        html += `</${tag}>\n`;
      } else if (/^(>|\* |_|!|<|---)/.test(line)) {
        throw new Error(`not known here: ${line}`);
      } else {
        const start = i;
        while (i < lines.length && lines[i].trim() !== "" && !/^(```|\||#|- )/.test(lines[i])) i++;
        html += `<p>${inline(lines.slice(start, i).join("\n"), link)}</p>\n`;
      }
    }
    return html;
  }

  return { html: blocks(markdown.trimEnd().split("\n")), headings };
}

/** The cells of a table row. `\|` is a bar inside a cell. */
function cells(line) {
  const parts = line.trim().slice(1, -1).split(/(?<!\\)\|/);
  return parts.map((cell) => cell.trim().replaceAll("\\|", "|"));
}
