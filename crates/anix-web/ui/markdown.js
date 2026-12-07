// Lightweight, safe Markdown + fenced code + unified diff renderer (zero external deps).

export function escapeHtml(str) {
  return String(str ?? "")
    .replace(/&/g, "&amp;")
    .replace(/</g, "&lt;")
    .replace(/>/g, "&gt;")
    .replace(/"/g, "&quot;");
}

function renderInline(raw) {
  let s = escapeHtml(raw);
  // Inline code first (protect its contents from bold/italic transforms)
  const codeSlots = [];
  s = s.replace(/`([^`]+)`/g, (_, inner) => {
    const idx = codeSlots.length;
    codeSlots.push(`<code>${inner}</code>`);
    return `\u0000CODE${idx}\u0000`;
  });
  // Links [label](https://...)
  s = s.replace(/\[([^\]]+)\]\((https?:\/\/[^\s)]+)\)/g, '<a href="$2" target="_blank" rel="noreferrer">$1</a>');
  // Bold & italic
  s = s.replace(/\*\*([^*]+)\*\*/g, "<strong>$1</strong>");
  s = s.replace(/(^|[^*])\*([^*]+)\*(?!\*)/g, "$1<em>$2</em>");
  // Restore code slots
  s = s.replace(/\u0000CODE(\d+)\u0000/g, (_, i) => codeSlots[Number(i)]);
  return s;
}

function renderCodeBlock(lang, lines) {
  const safeLang = escapeHtml(lang || "text");
  const isDiff = lang === "diff" || lang === "patch";
  const bodyHtml = isDiff
    ? lines
        .map((line) => {
          const esc = escapeHtml(line);
          if (line.startsWith("+") && !line.startsWith("+++")) {
            return `<span class="diff-add">${esc}</span>`;
          }
          if (line.startsWith("-") && !line.startsWith("---")) {
            return `<span class="diff-del">${esc}</span>`;
          }
          if (line.startsWith("@@")) {
            return `<span class="diff-hunk">${esc}</span>`;
          }
          return `${esc}\n`;
        })
        .join("")
    : escapeHtml(lines.join("\n"));

  const encoded = encodeURIComponent(lines.join("\n"));
  return (
    `<div class="code-block">` +
    `<div class="code-block-head"><span>${safeLang}</span>` +
    `<button class="btn btn-ghost btn-xs" data-copy="${encoded}">Copy</button></div>` +
    `<pre><code>${bodyHtml}</code></pre></div>`
  );
}

export function renderMarkdown(source) {
  if (!source) return "";
  const lines = String(source).replace(/\r\n/g, "\n").split("\n");
  const out = [];
  let i = 0;

  while (i < lines.length) {
    const line = lines[i];

    // Fenced code block
    const fence = line.match(/^```([\w.+-]*)/);
    if (fence) {
      const lang = fence[1] || "";
      const codeLines = [];
      i++;
      while (i < lines.length && !lines[i].startsWith("```")) {
        codeLines.push(lines[i]);
        i++;
      }
      if (i < lines.length) i++;
      out.push(renderCodeBlock(lang, codeLines));
      continue;
    }

    // Blank line
    if (!line.trim()) {
      i++;
      continue;
    }

    // Headings
    const h = line.match(/^(#{1,4})\s+(.+)$/);
    if (h) {
      const lvl = h[1].length;
      out.push(`<h${lvl}>${renderInline(h[2])}</h${lvl}>`);
      i++;
      continue;
    }

    // Pipe table
    if (
      line.includes("|") &&
      i + 1 < lines.length &&
      /^\s*\|?[\s:-]+\|[\s|:-]*$/.test(lines[i + 1])
    ) {
      const splitRow = (r) =>
        r
          .trim()
          .replace(/^\|/, "")
          .replace(/\|$/, "")
          .split("|")
          .map((c) => c.trim());
      const headers = splitRow(line);
      i += 2;
      const rows = [];
      while (i < lines.length && lines[i].includes("|") && lines[i].trim()) {
        rows.push(splitRow(lines[i]));
        i++;
      }
      let tbl = "<table><thead><tr>";
      for (const th of headers) tbl += `<th>${renderInline(th)}</th>`;
      tbl += "</tr></thead><tbody>";
      for (const row of rows) {
        tbl += "<tr>";
        for (const td of row) tbl += `<td>${renderInline(td)}</td>`;
        tbl += "</tr>";
      }
      tbl += "</tbody></table>";
      out.push(tbl);
      continue;
    }

    // Blockquote
    if (line.startsWith(">")) {
      const qLines = [];
      while (i < lines.length && lines[i].startsWith(">")) {
        qLines.push(lines[i].replace(/^>\s?/, ""));
        i++;
      }
      out.push(`<blockquote>${qLines.map(renderInline).join("<br/>")}</blockquote>`);
      continue;
    }

    // Unordered list
    if (/^\s*[-*+]\s+/.test(line)) {
      const items = [];
      while (i < lines.length && /^\s*[-*+]\s+/.test(lines[i])) {
        items.push(lines[i].replace(/^\s*[-*+]\s+/, ""));
        i++;
      }
      out.push(`<ul>${items.map((it) => `<li>${renderInline(it)}</li>`).join("")}</ul>`);
      continue;
    }

    // Ordered list
    if (/^\s*\d+\.\s+/.test(line)) {
      const items = [];
      while (i < lines.length && /^\s*\d+\.\s+/.test(lines[i])) {
        items.push(lines[i].replace(/^\s*\d+\.\s+/, ""));
        i++;
      }
      out.push(`<ol>${items.map((it) => `<li>${renderInline(it)}</li>`).join("")}</ol>`);
      continue;
    }

    // Paragraph
    const para = [];
    while (
      i < lines.length &&
      lines[i].trim() &&
      !lines[i].startsWith("```") &&
      !/^#{1,4}\s+/.test(lines[i]) &&
      !lines[i].startsWith(">") &&
      !/^\s*[-*+]\s+/.test(lines[i]) &&
      !/^\s*\d+\.\s+/.test(lines[i])
    ) {
      para.push(lines[i]);
      i++;
    }
    out.push(`<p>${para.map(renderInline).join("<br/>")}</p>`);
  }

  return out.join("\n");
}
