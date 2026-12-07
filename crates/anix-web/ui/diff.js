// Minimalist DSH-styled Git diff renderer.

import { escapeHtml } from "./markdown.js";

export function renderDiffPanel(summaryEl, filesEl, viewerEl, diffData, selectedPath, onSelect) {
  if (!diffData || !diffData.is_git_repo) {
    summaryEl.textContent = "Not a git repository";
    filesEl.innerHTML = "";
    viewerEl.innerHTML = `<span class="text-3">No git repository detected.</span>`;
    return;
  }

  const files = diffData.files || [];
  const totalAdd = files.reduce((s, f) => s + (f.additions || 0), 0);
  const totalDel = files.reduce((s, f) => s + (f.deletions || 0), 0);
  summaryEl.innerHTML =
    `<span>${escapeHtml(diffData.branch || "HEAD")} · ${files.length} file(s)</span>` +
    `<span><span style="color:var(--dsw-ok)">+${totalAdd}</span> <span style="color:var(--dsw-err)">-${totalDel}</span></span>`;

  if (files.length === 0) {
    filesEl.innerHTML = "";
    viewerEl.innerHTML = `<span class="text-3">Working tree clean.</span>`;
    return;
  }

  const activeFile = files.find((f) => f.path === selectedPath) || files[0];
  filesEl.innerHTML = files
    .map((f) => {
      const cls = f.path === activeFile.path ? " active" : "";
      return (
        `<div class="diff-file-row${cls}" data-path="${escapeHtml(f.path)}">` +
        `<span class="subtle-tag">${escapeHtml(f.status)}</span>` +
        `<span class="truncate" style="flex:1">${escapeHtml(f.path)}</span>` +
        `<span style="color:var(--dsw-ok)">+${f.additions}</span>` +
        `<span style="color:var(--dsw-err)">-${f.deletions}</span>` +
        `</div>`
      );
    })
    .join("");

  filesEl.querySelectorAll(".diff-file-row").forEach((el) => {
    el.addEventListener("click", () => onSelect(el.dataset.path));
  });

  const lines = (activeFile.diff || "").split("\n");
  viewerEl.innerHTML = lines
    .map((line) => {
      const esc = escapeHtml(line);
      if (line.startsWith("+") && !line.startsWith("+++")) {
        return `<span class="diff-add">${esc}</span>`;
      }
      if (line.startsWith("-") && !line.startsWith("---")) {
        return `<span class="diff-del">${esc}</span>`;
      }
      if (line.startsWith("@@") || line.startsWith("diff --git")) {
        return `<span class="diff-hunk">${esc}</span>`;
      }
      return `${esc}\n`;
    })
    .join("");
}
