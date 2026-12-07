// Interactive SVG Tree WAL DAG renderer for the right-hand Inspector drawer.

import { escapeHtml } from "./markdown.js";

const LANE_COLORS = [
  "#38bdf8",
  "#34d399",
  "#a78bfa",
  "#fbbf24",
  "#fb7185",
  "#60a5fa",
];

function kindBadgeClass(kind) {
  const k = (kind || "").toLowerCase();
  if (k.includes("user")) return "badge-accent";
  if (k.includes("assistant")) return "badge-emerald";
  if (k.includes("tool")) return "badge-amber";
  if (k.includes("compact") || k.includes("fold")) return "badge-violet";
  return "badge-muted";
}

export function renderWalDag(container, treeData, selectedNodeId, onSelect) {
  if (!treeData || !treeData.supported) {
    container.innerHTML =
      `<div class="empty-state" style="padding:28px 14px;">` +
      `<div class="empty-sub">WAL DAG Tree is only available on native <code>anix</code> sessions. ` +
      `ACP sessions manage conversation history externally.</div></div>`;
    return;
  }

  const nodes = treeData.nodes || [];
  if (nodes.length === 0) {
    container.innerHTML =
      `<div class="empty-state" style="padding:28px 14px;">` +
      `<div class="empty-sub">No WAL nodes yet. Send a message to begin recording the DAG.</div></div>`;
    return;
  }

  const rowH = 30;
  const laneW = 16;
  const maxLane = nodes.reduce((m, n) => Math.max(m, n.lane || 0), 0);
  const svgW = Math.max(36, (maxLane + 1) * laneW + 18);
  const svgH = nodes.length * rowH;

  const indexById = new Map();
  nodes.forEach((n, idx) => indexById.set(n.id, idx));

  // Build SVG rails & edges
  let paths = "";
  let circles = "";
  nodes.forEach((n, idx) => {
    const cx = 12 + (n.lane || 0) * laneW;
    const cy = idx * rowH + rowH / 2;
    const color = n.on_active_lineage
      ? "#38bdf8"
      : LANE_COLORS[(n.lane || 0) % LANE_COLORS.length];

    if (n.parent_id != null && indexById.has(n.parent_id)) {
      const pIdx = indexById.get(n.parent_id);
      const pNode = nodes[pIdx];
      const px = 12 + (pNode.lane || 0) * laneW;
      const py = pIdx * rowH + rowH / 2;
      const strokeOpacity = n.on_active_lineage ? "0.95" : "0.42";
      const strokeWidth = n.on_active_lineage ? "2.1" : "1.4";
      if (px === cx) {
        paths += `<line x1="${px}" y1="${py}" x2="${cx}" y2="${cy}" stroke="${color}" stroke-width="${strokeWidth}" stroke-opacity="${strokeOpacity}"/>`;
      } else {
        const midY = py + Math.min(18, (cy - py) / 2);
        paths += `<path d="M ${px} ${py} C ${px} ${midY}, ${cx} ${midY}, ${cx} ${cy}" fill="none" stroke="${color}" stroke-width="${strokeWidth}" stroke-opacity="${strokeOpacity}"/>`;
      }
    }

    const r = n.is_head ? 5 : n.is_branch_point ? 4.3 : 3.5;
    const fill = n.is_head ? "#38bdf8" : n.on_active_lineage ? "#0f131a" : "#0a0c10";
    if (n.is_head) {
      circles += `<circle cx="${cx}" cy="${cy}" r="8.5" fill="rgba(56,189,248,0.22)"/>`;
    }
    circles += `<circle cx="${cx}" cy="${cy}" r="${r}" fill="${fill}" stroke="${color}" stroke-width="2"/>`;
  });

  const rowsHtml = nodes
    .map((n) => {
      const sel = n.id === selectedNodeId ? " selected" : "";
      const head = n.is_head ? " head" : "";
      const headTag = n.is_head ? `<span class="badge badge-accent">HEAD</span>` : "";
      const preview = escapeHtml((n.preview || "").replace(/\s+/g, " ").slice(0, 72));
      return (
        `<div class="dag-row${sel}${head}" data-node-id="${n.id}" style="height:${rowH}px">` +
        `<span class="mono text-muted" style="min-width:28px">#${n.id}</span>` +
        `<span class="badge ${kindBadgeClass(n.kind)}">${escapeHtml(n.kind)}</span>` +
        headTag +
        `<span class="truncate" style="flex:1;color:var(--text-1)">${preview}</span>` +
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
