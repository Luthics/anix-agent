// Minimalist DSH-styled SVG Tree WAL DAG renderer (monochrome + single #4176E6 active rail).

import { escapeHtml } from "./markdown.js";

export function renderWalDag(container, treeData, selectedNodeId, onSelect) {
  if (!treeData || !treeData.supported) {
    container.innerHTML =
      `<div style="padding:28px 14px;text-align:center;color:var(--dsw-text-3);font-size:12.5px;">` +
      `WAL DAG Tree is only available on native <code>anix</code> sessions.</div>`;
    return;
  }

  const nodes = treeData.nodes || [];
  if (nodes.length === 0) {
    container.innerHTML =
      `<div style="padding:28px 14px;text-align:center;color:var(--dsw-text-3);font-size:12.5px;">` +
      `No WAL nodes yet.</div>`;
    return;
  }

  const rowH = 28;
  const laneW = 14;
  const maxLane = nodes.reduce((m, n) => Math.max(m, n.lane || 0), 0);
  const svgW = Math.max(30, (maxLane + 1) * laneW + 14);
  const svgH = nodes.length * rowH;

  const indexById = new Map();
  nodes.forEach((n, idx) => indexById.set(n.id, idx));

  let paths = "";
  let circles = "";
  nodes.forEach((n, idx) => {
    const cx = 10 + (n.lane || 0) * laneW;
    const cy = idx * rowH + rowH / 2;
    const color = n.on_active_lineage ? "var(--dsw-accent)" : "var(--dsw-text-3)";

    if (n.parent_id != null && indexById.has(n.parent_id)) {
      const pIdx = indexById.get(n.parent_id);
      const pNode = nodes[pIdx];
      const px = 10 + (pNode.lane || 0) * laneW;
      const py = pIdx * rowH + rowH / 2;
      const opacity = n.on_active_lineage ? "0.9" : "0.35";
      const sw = n.on_active_lineage ? "1.8" : "1.2";
      if (px === cx) {
        paths += `<line x1="${px}" y1="${py}" x2="${cx}" y2="${cy}" stroke="${color}" stroke-width="${sw}" stroke-opacity="${opacity}"/>`;
      } else {
        const midY = py + Math.min(16, (cy - py) / 2);
        paths += `<path d="M ${px} ${py} C ${px} ${midY}, ${cx} ${midY}, ${cx} ${cy}" fill="none" stroke="${color}" stroke-width="${sw}" stroke-opacity="${opacity}"/>`;
      }
    }

    const r = n.is_head ? 4.5 : n.is_branch_point ? 3.8 : 3;
    const fill = n.is_head ? "var(--dsw-accent)" : "var(--dsw-bg-sidebar)";
    circles += `<circle cx="${cx}" cy="${cy}" r="${r}" fill="${fill}" stroke="${color}" stroke-width="1.6"/>`;
  });

  const rowsHtml = nodes
    .map((n) => {
      const sel = n.id === selectedNodeId ? " selected" : "";
      const head = n.is_head ? " head" : "";
      const preview = escapeHtml((n.preview || "").replace(/\s+/g, " ").slice(0, 64));
      return (
        `<div class="dag-row${sel}${head}" data-node-id="${n.id}" style="height:${rowH}px">` +
        `<span class="mono text-3" style="min-width:30px;font-size:11px">#${n.id}</span>` +
        `<span class="subtle-tag mono">${escapeHtml(n.kind)}</span>` +
        `<span class="truncate" style="flex:1">${preview}</span>` +
        `</div>`
      );
    })
    .join("");

  container.innerHTML =
    `<div style="display:flex;align-items:flex-start;min-width:0;">` +
    `<svg width="${svgW}" height="${svgH}" style="flex-shrink:0;display:block">${paths}${circles}</svg>` +
    `<div style="flex:1;min-width:0;">${rowsHtml}</div>` +
    `</div>`;

  container.querySelectorAll(".dag-row").forEach((el) => {
    el.addEventListener("click", () => {
      const id = Number(el.dataset.nodeId);
      const node = nodes.find((x) => x.id === id);
      if (node) onSelect(node);
    });
  });
}
