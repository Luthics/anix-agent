// High-performance DSH-inspired Anix Workbench client:
// - rAF-coalesced incremental streaming (zero per-token full-DOM reflows)
// - Windowed timeline rendering + content-visibility: auto
// - Lazy right-edge inspector with drag-to-resize + debounced refreshes
// - Light / Dark theme tokens (--dsw-*) + collapsible sidebar (Mod+B)

import { escapeHtml, renderMarkdown } from "./markdown.js";
import { renderWalDag } from "./dag.js";
import { renderDiffPanel } from "./diff.js";

const urlParams = new URLSearchParams(window.location.search);
const AUTH_TOKEN = urlParams.get("token") || localStorage.getItem("anix_web_token") || "";
if (urlParams.get("token")) {
  localStorage.setItem("anix_web_token", AUTH_TOKEN);
}

const INITIAL_RENDER_WINDOW = 40;
const POLICY_CYCLE = ["ask", "auto", "plan"];

const state = {
  host: null,
  sessions: [],
  scope: "project",
  search: "",
  snapshot: null,
  renderStartIdx: 0,
  ws: null,
  inspectorOpen: false,
  inspectorTab: "tree",
  treeLimit: 120,
  treeData: null,
  selectedNode: null,
  diffData: null,
  selectedDiffPath: null,
  contextData: null,
  pendingMedia: [],
  approvalExtraMode: null,
  // rAF streaming coalescing
  dirtyItemIds: new Set(),
  rafScheduled: false,
  lastFlushTs: 0,
  stickBottomPending: false,
  sessionsRefreshTimer: null,
};

const $ = (id) => document.getElementById(id);

// ---------------------------------------------------------------------------
// Theme & Layout Persistence (DSH Light / Dark + Collapsible Sidebar + Sash)
// ---------------------------------------------------------------------------

function applyTheme(theme) {
  const mode = theme === "light" ? "light" : "dark";
  document.documentElement.dataset.theme = mode;
  if (mode === "dark") {
    document.body.setAttribute("data-ds-dark-theme", "");
  } else {
    document.body.removeAttribute("data-ds-dark-theme");
  }
  $("icon-sun").classList.toggle("hidden", mode === "light");
  $("icon-moon").classList.toggle("hidden", mode === "dark");
  localStorage.setItem("anix_web_theme", mode);
}

function initThemeAndLayout() {
  const saved = localStorage.getItem("anix_web_theme");
  if (saved) {
    applyTheme(saved);
  } else {
    const prefersDark = window.matchMedia?.("(prefers-color-scheme: dark)").matches ?? true;
    applyTheme(prefersDark ? "dark" : "light");
  }

  if (localStorage.getItem("anix_web_sidebar_collapsed") === "1") {
    $("app").classList.add("sidebar-collapsed");
  }

  // Draggable right edge panel sash
  const sash = $("inspector-sash");
  let dragging = false;
  sash.addEventListener("mousedown", (e) => {
    e.preventDefault();
    dragging = true;
    sash.classList.add("dragging");
  });
  window.addEventListener("mousemove", (e) => {
    if (!dragging) return;
    const maxW = Math.floor(window.innerWidth * 0.65);
    const nextW = Math.max(320, Math.min(maxW, window.innerWidth - e.clientX));
    document.documentElement.style.setProperty("--edge-w", `${nextW}px`);
  });
  window.addEventListener("mouseup", () => {
    if (!dragging) return;
    dragging = false;
    sash.classList.remove("dragging");
  });
}

// ---------------------------------------------------------------------------
// Network Helpers
// ---------------------------------------------------------------------------

function authHeaders(extra = {}) {
  const h = { ...extra };
  if (AUTH_TOKEN) h["Authorization"] = `Bearer ${AUTH_TOKEN}`;
  return h;
}

function apiUrl(path) {
  if (!AUTH_TOKEN) return path;
  const sep = path.includes("?") ? "&" : "?";
  return `${path}${sep}token=${encodeURIComponent(AUTH_TOKEN)}`;
}

async function apiJson(path, opts = {}) {
  const res = await fetch(path, {
    ...opts,
    headers: authHeaders({ "Content-Type": "application/json", ...(opts.headers || {}) }),
  });
  if (!res.ok) {
    let msg = `${res.status} ${res.statusText}`;
    try {
      const body = await res.json();
      if (body && body.error) msg = body.error;
    } catch {}
    throw new Error(msg);
  }
  if (res.status === 204) return null;
  return res.json();
}

function showToast(message, kind = "") {
  const root = $("toast-root");
  const el = document.createElement("div");
  el.className = `toast ${kind}`;
  el.textContent = message;
  root.appendChild(el);
  setTimeout(() => el.remove(), 3400);
}

function fmtK(n) {
  if (!n) return "0";
  if (n >= 1_000_000) return `${(n / 1_000_000).toFixed(1)}M`;
  if (n >= 1_000) return `${(n / 1_000).toFixed(1)}k`;
  return String(n);
}

function scheduleSessionsRefresh() {
  if (state.sessionsRefreshTimer) return;
  state.sessionsRefreshTimer = setTimeout(async () => {
    state.sessionsRefreshTimer = null;
    try {
      await refreshSessionsList();
    } catch {}
  }, 350);
}

// ---------------------------------------------------------------------------
// WebSocket
// ---------------------------------------------------------------------------

function sendWs(cmd) {
  if (!state.ws || state.ws.readyState !== WebSocket.OPEN) {
    showToast("Reconnecting…", "error");
    return false;
  }
  state.ws.send(JSON.stringify(cmd));
  return true;
}

function connectWs() {
  const proto = window.location.protocol === "https:" ? "wss:" : "ws:";
  const qs = new URLSearchParams();
  if (AUTH_TOKEN) qs.set("token", AUTH_TOKEN);
  if (state.snapshot?.session_id) qs.set("session_id", state.snapshot.session_id);
  const url = `${proto}//${window.location.host}/ws${qs.toString() ? "?" + qs.toString() : ""}`;

  const ws = new WebSocket(url);
  state.ws = ws;

  ws.addEventListener("open", () => {
    $("ws-dot").className = "ws-dot online";
    $("ws-dot").title = "Connected";
  });

  ws.addEventListener("close", () => {
    $("ws-dot").className = "ws-dot offline";
    $("ws-dot").title = "Reconnecting…";
    setTimeout(connectWs, 1500);
  });

  ws.addEventListener("message", (ev) => {
    try {
      handleServerEvent(JSON.parse(ev.data));
    } catch (err) {
      console.error("WS parse error:", err);
    }
  });
}

function handleServerEvent(ev) {
  switch (ev.type) {
    case "snapshot": {
      state.snapshot = ev.snapshot;
      state.approvalExtraMode = null;
      state.dirtyItemIds.clear();
      const total = state.snapshot.timeline?.items?.length || 0;
      state.renderStartIdx = Math.max(0, total - INITIAL_RENDER_WINDOW);
      renderAllSessionUi(true);
      if (state.inspectorOpen) refreshInspector();
      break;
    }
    case "timeline_patches": {
      if (!state.snapshot || state.snapshot.session_id !== ev.session_id) return;
      applyTimelinePatches(ev.patches || []);
      break;
    }
    case "workers_updated": {
      if (!state.snapshot || state.snapshot.session_id !== ev.session_id) return;
      state.snapshot.focused_worker = ev.focused_worker;
      state.snapshot.policy = ev.policy;
      state.snapshot.capabilities = ev.capabilities;
      state.snapshot.acp_replay_pending = ev.acp_replay_pending;
      state.snapshot.workers = ev.workers;
      renderHeaderAndComposer();
      renderPlanDock();
      if (state.inspectorOpen && state.inspectorTab === "telemetry") {
        renderTelemetryTab();
      }
      break;
    }
    case "approval_requested": {
      if (state.snapshot && state.snapshot.session_id === ev.session_id) {
        const list = state.snapshot.pending_approvals || [];
        if (!list.some((a) => a.approval_id === ev.approval.approval_id)) {
          list.push(ev.approval);
        }
        state.snapshot.pending_approvals = list;
        renderApprovalBanner();
      } else {
        showToast(`Approval needed in ${ev.session_id}: ${ev.approval.cmd}`, "error");
      }
      scheduleSessionsRefresh();
      break;
    }
    case "approval_resolved": {
      if (state.snapshot && state.snapshot.session_id === ev.session_id) {
        state.snapshot.pending_approvals = (state.snapshot.pending_approvals || []).filter(
          (a) => a.approval_id !== ev.approval_id
        );
        state.approvalExtraMode = null;
        renderApprovalBanner();
      }
      scheduleSessionsRefresh();
      break;
    }
    case "sessions_changed": {
      scheduleSessionsRefresh();
      break;
    }
    case "error": {
      showToast(ev.message || "Error", "error");
      break;
    }
  }
}

// ---------------------------------------------------------------------------
// High-Performance rAF-Coalesced Timeline Engine
// ---------------------------------------------------------------------------

function isNearBottom(el) {
  return el.scrollHeight - el.scrollTop - el.clientHeight < 96;
}

function scheduleDirtyFlush(stickBottom) {
  if (stickBottom) state.stickBottomPending = true;
  if (state.rafScheduled) return;
  state.rafScheduled = true;

  const run = (ts) => {
    const elapsed = ts - state.lastFlushTs;
    if (elapsed < 32 && state.dirtyItemIds.size > 0) {
      // Cap streaming Markdown reparses to ~30fps max
      setTimeout(() => requestAnimationFrame(flushDirtyItems), 32 - elapsed);
      return;
    }
    flushDirtyItems(ts);
  };
  requestAnimationFrame(run);
}

function flushDirtyItems(ts = performance.now()) {
  state.rafScheduled = false;
  state.lastFlushTs = ts;
  if (!state.snapshot) return;

  const items = state.snapshot.timeline.items;
  for (const id of state.dirtyItemIds) {
    const item = items.find((x) => x.id === id);
    if (item) patchExistingTimelineDom(item);
  }
  state.dirtyItemIds.clear();

  if (state.stickBottomPending) {
    state.stickBottomPending = false;
    const scroller = $("timeline-scroll");
    scroller.scrollTop = scroller.scrollHeight;
  }
}

function applyTimelinePatches(patches) {
  const tl = state.snapshot.timeline;
  const container = $("timeline");
  const scroller = $("timeline-scroll");
  const stickBottom = isNearBottom(scroller);

  for (const p of patches) {
    switch (p.op) {
      case "reset": {
        tl.seq = p.seq;
        tl.items = p.items || [];
        state.renderStartIdx = Math.max(0, tl.items.length - INITIAL_RENDER_WINDOW);
        state.dirtyItemIds.clear();
        renderTimelineFull();
        return;
      }
      case "append": {
        tl.seq = p.item.seq;
        tl.items.push(p.item);
        $("timeline-empty").classList.add("hidden");
        container.appendChild(createTimelineItemEl(p.item));
        if (stickBottom) scroller.scrollTop = scroller.scrollHeight;
        break;
      }
      case "append_delta": {
        tl.seq = p.seq;
        const item = tl.items.find((x) => x.id === p.id);
        if (item) {
          item.text = (item.text || "") + p.delta;
          state.dirtyItemIds.add(p.id);
          scheduleDirtyFlush(stickBottom);
        }
        break;
      }
      case "finalize": {
        tl.seq = p.seq;
        const item = tl.items.find((x) => x.id === p.id);
        if (item) {
          item.streaming = false;
          state.dirtyItemIds.add(p.id);
          scheduleDirtyFlush(stickBottom);
        }
        break;
      }
      case "update_tool_output": {
        tl.seq = p.seq;
        const item = tl.items.find((x) => x.id === p.id);
        if (item) {
          item.output = p.raw_output;
          state.dirtyItemIds.add(p.id);
          scheduleDirtyFlush(stickBottom);
        }
        break;
      }
      case "finish_tool": {
        tl.seq = p.seq;
        const item = tl.items.find((x) => x.id === p.id);
        if (item) {
          item.exit_code = p.exit_code;
          item.turn_id = p.turn_id;
          item.duration_ms = p.duration_ms;
          item.running = false;
          state.dirtyItemIds.add(p.id);
          scheduleDirtyFlush(stickBottom);
        }
        break;
      }
    }
  }
}

function createTimelineItemEl(item) {
  const wrap = document.createElement("div");
  wrap.className = "tl-item";
  wrap.dataset.itemId = item.id;
  populateTimelineEl(wrap, item);
  return wrap;
}

// Fast surgical DOM update that never tears down `<details>` open state during streaming
function patchExistingTimelineDom(item) {
  const wrap = document.querySelector(`.tl-item[data-item-id="${CSS.escape(item.id)}"]`);
  if (!wrap) return;

  if (item.kind === "assistant_message") {
    const md = wrap.querySelector(".tl-md");
    if (md) {
      md.innerHTML = renderMarkdown(item.text);
      return;
    }
  } else if (item.kind === "reasoning") {
    const summary = wrap.querySelector("summary");
    const body = wrap.querySelector(".tl-thought-body");
    if (summary && body) {
      summary.textContent = item.streaming
        ? `Thinking… (${(item.text || "").length} chars)`
        : `Thought · ${(item.text || "").length} chars`;
      body.textContent = item.text || "";
      return;
    }
  } else if (item.kind === "tool_call") {
    const details = wrap.querySelector("details");
    const wasOpen = details ? details.open : false;
    populateTimelineEl(wrap, item, wasOpen);
    return;
  }

  populateTimelineEl(wrap, item);
}

function populateTimelineEl(wrap, item, preserveOpen = false) {
  switch (item.kind) {
    case "user_message": {
      const metaParts = [];
      if (item.worker_id && item.worker_id !== "main") metaParts.push(item.worker_id);
      if (item.steering) metaParts.push("steered");
      const metaHtml = metaParts.length
        ? `<div class="tl-user-meta mono">${escapeHtml(metaParts.join(" · "))}</div>`
        : "";
      wrap.innerHTML =
        `<div class="tl-user-row"><div class="tl-user-bubble">${metaHtml}${escapeHtml(item.text)}</div></div>`;
      break;
    }
    case "reasoning": {
      const len = (item.text || "").length;
      const label = item.streaming ? `Thinking… (${len} chars)` : `Thought · ${len} chars`;
      const openAttr = preserveOpen ? " open" : "";
      wrap.innerHTML =
        `<details class="tl-thought"${openAttr}>` +
        `<summary>${escapeHtml(label)}</summary>` +
        `<div class="tl-thought-body">${escapeHtml(item.text)}</div>` +
        `</details>`;
      break;
    }
    case "assistant_message": {
      wrap.innerHTML = `<div class="tl-md">${renderMarkdown(item.text)}</div>`;
      break;
    }
    case "tool_call": {
      const dotCls = item.running ? "running" : item.exit_code === 0 ? "ok" : "err";
      let meta;
      if (item.running) {
        meta = "running…";
      } else if (item.exit_code === 0) {
        meta = item.duration_ms != null ? `${item.duration_ms}ms` : "ok";
      } else {
        meta = `exit ${item.exit_code ?? "?"}`;
      }
      const openAttr = preserveOpen || (item.exit_code && item.exit_code !== 0) ? " open" : "";
      const outHtml = item.output
        ? `<pre class="tl-tool-output">${escapeHtml(item.output)}</pre>`
        : `<pre class="tl-tool-output text-3">(no output)</pre>`;
      wrap.innerHTML =
        `<details class="tl-tool"${openAttr}>` +
        `<summary>` +
        `<span class="tool-dot ${dotCls}"></span>` +
        `<span class="tl-tool-cmd">${escapeHtml(item.cmd)}</span>` +
        `<span class="tl-tool-meta">${escapeHtml(meta)}</span>` +
        `</summary>${outHtml}</details>`;
      break;
    }
    case "compact": {
      const ctx = item.ctx_pct != null ? ` · ctx ${item.ctx_pct}%` : "";
      wrap.innerHTML =
        `<div class="tl-notice mono">Compacted context (${escapeHtml(item.reason)}, #${item.checkpoint_turn}${ctx})</div>`;
      break;
    }
    case "fold": {
      wrap.innerHTML =
        `<div class="tl-notice mono">Folded turns ${item.from_turn}..${item.to_turn}: ${escapeHtml(item.summary)}</div>`;
      break;
    }
    case "notice": {
      wrap.innerHTML = `<div class="tl-notice sev-${escapeHtml(item.severity || "muted")}">${escapeHtml(item.text)}</div>`;
      break;
    }
  }
}

function renderTimelineFull() {
  const container = $("timeline");
  const empty = $("timeline-empty");
  const items = state.snapshot?.timeline?.items || [];

  const frag = document.createDocumentFragment();
  if (items.length === 0) {
    empty.classList.remove("hidden");
    container.innerHTML = "";
    container.appendChild(empty);
    return;
  }

  empty.classList.add("hidden");
  frag.appendChild(empty);

  if (state.renderStartIdx > 0) {
    const btn = document.createElement("button");
    btn.className = "load-more-btn";
    btn.textContent = `Show earlier messages (${state.renderStartIdx} hidden)`;
    btn.addEventListener("click", () => {
      const scroller = $("timeline-scroll");
      const prevHeight = scroller.scrollHeight;
      state.renderStartIdx = Math.max(0, state.renderStartIdx - 60);
      renderTimelineFull();
      scroller.scrollTop = scroller.scrollHeight - prevHeight;
    });
    frag.appendChild(btn);
  }

  for (let i = state.renderStartIdx; i < items.length; i++) {
    frag.appendChild(createTimelineItemEl(items[i]));
  }

  container.innerHTML = "";
  container.appendChild(frag);
  const scroller = $("timeline-scroll");
  scroller.scrollTop = scroller.scrollHeight;
}

// ---------------------------------------------------------------------------
// Header, Composer, Approval & Sidebar UI
// ---------------------------------------------------------------------------

function focusedWorker() {
  if (!state.snapshot) return null;
  return (
    state.snapshot.workers.find((w) => w.worker_id === state.snapshot.focused_worker) ||
    state.snapshot.workers[0] ||
    null
  );
}

function renderAllSessionUi(fullTimeline = false) {
  if (!state.snapshot) return;
  renderHeaderAndComposer();
  renderApprovalBanner();
  renderPlanDock();
  renderSessionsSidebar();
  if (fullTimeline) renderTimelineFull();
}

function renderHeaderAndComposer() {
  const snap = state.snapshot;
  if (!snap) return;

  const titleEl = $("session-title");
  if (document.activeElement !== titleEl) {
    titleEl.value = snap.title || snap.session_id;
  }

  const cap = snap.capabilities;
  $("backend-tag").textContent =
    cap?.kind?.type === "acp" ? `acp:${cap.kind.profile}` : "anix";

  $("btn-compact").classList.toggle("hidden", !cap?.supports_compact);
  $("btn-fork").classList.toggle("hidden", !cap?.supports_fork);
  $("spawn-worker-box").classList.toggle("hidden", !cap?.supports_worktree_isolation);
  $("btn-policy").textContent = snap.policy || "ask";

  // Worker pills (only when multiple workers exist)
  const pillsEl = $("worker-pills");
  const workers = snap.workers || [];
  if (workers.length > 1) {
    pillsEl.innerHTML = workers
      .map((w) => {
        const active = w.worker_id === snap.focused_worker ? " active" : "";
        return `<button class="worker-pill${active}" data-wid="${escapeHtml(w.worker_id)}">${w.busy ? "● " : ""}${escapeHtml(w.worker_id)}</button>`;
      })
      .join("");
    pillsEl.querySelectorAll(".worker-pill").forEach((btn) => {
      btn.addEventListener("click", () => {
        sendWs({
          type: "focus_worker",
          session_id: snap.session_id,
          worker_id: btn.dataset.wid,
        });
      });
    });
  } else {
    pillsEl.innerHTML = "";
  }

  // Model selector
  const w = focusedWorker();
  const activeModel = w?.model ? (w.provider ? `${w.provider}/${w.model}` : w.model) : "";
  const modelOptions =
    cap?.kind?.type === "acp" && cap.available_models?.length
      ? cap.available_models.map((m) => `acp:${cap.kind.profile}/${m}`)
      : state.host?.known_models || [];
  const opts =
    activeModel && !modelOptions.includes(activeModel)
      ? [activeModel, ...modelOptions]
      : modelOptions;
  const select = $("model-select");
  const nextHtml =
    opts.length > 0
      ? opts
          .map(
            (m) =>
              `<option value="${escapeHtml(m)}"${m === activeModel ? " selected" : ""}>${escapeHtml(m)}</option>`
          )
          .join("")
      : `<option value="">default</option>`;
  if (select.dataset.sig !== nextHtml) {
    select.innerHTML = nextHtml;
    select.dataset.sig = nextHtml;
  }

  // Effort selector
  const effortSel = $("effort-select");
  const effort = cap?.effort;
  if (effort && effort.available && effort.available.length > 0) {
    effortSel.classList.remove("hidden");
    const eHtml = effort.available
      .map(
        (lvl) =>
          `<option value="${escapeHtml(lvl)}"${lvl === effort.current ? " selected" : ""}>${escapeHtml(lvl)}</option>`
      )
      .join("");
    if (effortSel.dataset.sig !== eHtml) {
      effortSel.innerHTML = eHtml;
      effortSel.dataset.sig = eHtml;
    }
  } else {
    effortSel.classList.add("hidden");
  }

  // Quiet inline telemetry inside composer footer
  const parts = [];
  const ctx = w?.context;
  if (ctx && ctx.max_tokens > 0) {
    const pct = Math.min(100, Math.round((ctx.tokens * 100) / ctx.max_tokens));
    parts.push(`${pct}% ctx`);
  }
  const u = w?.session_usage;
  if (u && u.input_tokens > 0 && u.cached_tokens > 0) {
    const hit = Math.min(100, Math.round((u.cached_tokens * 100) / u.input_tokens));
    parts.push(`${hit}% cache`);
  }
  if (w?.live_tps) {
    parts.push(`${w.live_tps.toFixed(0)} t/s`);
  }
  if (w?.session_cost_usd != null && w.session_cost_usd > 0) {
    parts.push(`$${w.session_cost_usd.toFixed(3)}`);
  }
  $("quiet-telemetry").textContent = parts.join(" · ");

  const busy = Boolean(w?.busy);
  const stateEl = $("metric-state");
  if (snap.acp_replay_pending) {
    stateEl.textContent = "loading…";
    stateEl.classList.remove("hidden");
  } else if (busy) {
    stateEl.textContent = w?.compacting
      ? "compacting…"
      : w?.active_tools?.length
        ? "running tool…"
        : w?.receiving_reasoning
          ? "thinking…"
          : "streaming…";
    stateEl.classList.remove("hidden");
  } else {
    stateEl.classList.add("hidden");
  }

  $("btn-interrupt").classList.toggle("hidden", !busy);
  $("btn-send").classList.toggle("hidden", busy);
}

function renderApprovalBanner() {
  const list = state.snapshot?.pending_approvals || [];
  const wrap = $("approval-wrap");
  if (list.length === 0) {
    wrap.classList.add("hidden");
    return;
  }
  const front = list[0];
  wrap.classList.remove("hidden");
  $("approval-worker").textContent = front.worker_id;
  $("approval-cwd").textContent = front.cwd;
  $("approval-cmd").textContent = `$ ${front.cmd}`;
  if (list.length > 1) {
    $("approval-queued").classList.remove("hidden");
    $("approval-queued").textContent = `+${list.length - 1} queued`;
  } else {
    $("approval-queued").classList.add("hidden");
  }

  const inputRow = $("approval-input-row");
  const actionsRow = $("approval-actions");
  if (state.approvalExtraMode) {
    inputRow.classList.remove("hidden");
    actionsRow.classList.add("hidden");
    const inp = $("approval-extra-input");
    inp.placeholder =
      state.approvalExtraMode === "edit" ? "Edit shell command…" : "Optional deny reason…";
    inp.focus();
  } else {
    inputRow.classList.add("hidden");
    actionsRow.classList.remove("hidden");
  }
}

function renderPlanDock() {
  const w = focusedWorker();
  const steps = w?.plan_steps || [];
  const dock = $("plan-dock");
  if (steps.length === 0) {
    dock.classList.add("hidden");
    return;
  }
  dock.classList.remove("hidden");
  const done = steps.filter((s) => s.status === "done").length;
  $("plan-count").textContent = `${done}/${steps.length}`;
  const icon = { pending: "○", in_progress: "◐", done: "●", skipped: "⊘", failed: "✗" };
  $("plan-list").innerHTML = steps
    .map(
      (s) =>
        `<li><span class="mono text-3">${icon[s.status] || "○"}</span> ${escapeHtml(s.title)}</li>`
    )
    .join("");
}

function groupByDate(sessions) {
  const now = Date.now();
  const dayMs = 86_400_000;
  const groups = [
    { label: "Today", items: [] },
    { label: "Previous 7 days", items: [] },
    { label: "Earlier", items: [] },
  ];
  for (const s of sessions) {
    const ts = Date.parse(s.updated_at || "");
    const age = Number.isFinite(ts) ? now - ts : 0;
    if (age < dayMs) groups[0].items.push(s);
    else if (age < 7 * dayMs) groups[1].items.push(s);
    else groups[2].items.push(s);
  }
  return groups.filter((g) => g.items.length > 0);
}

function renderSessionsSidebar() {
  const listEl = $("session-list");
  const q = state.search.trim().toLowerCase();
  const activeId = state.snapshot?.session_id;

  const filtered = state.sessions.filter((s) => {
    if (state.scope === "project" && !s.is_current_project) return false;
    if (q && !`${s.title} ${s.id} ${s.acp_profile || ""}`.toLowerCase().includes(q)) return false;
    return true;
  });

  if (filtered.length === 0) {
    listEl.innerHTML = `<div class="text-3" style="padding:18px 10px;font-size:12.5px;">No sessions</div>`;
    return;
  }

  const groups = groupByDate(filtered);
  let html = "";
  for (const g of groups) {
    html += `<div class="session-group-label">${g.label}</div>`;
    for (const s of g.items) {
      const active = s.id === activeId ? " active" : "";
      const dotCls = s.has_pending_approval ? " approval" : s.is_busy ? " busy" : "";
      const tag = s.acp_profile ? `acp:${s.acp_profile}` : s.turn_count > 0 ? `${s.turn_count}t` : "";
      const del =
        s.id !== activeId
          ? `<button class="session-row-del" data-del="${escapeHtml(s.id)}" title="Delete">✕</button>`
          : "";
      html +=
        `<div class="session-row${active}" data-sid="${escapeHtml(s.id)}">` +
        `<span class="session-dot${dotCls}"></span>` +
        `<span class="session-row-title">${escapeHtml(s.title || s.id)}</span>` +
        (tag ? `<span class="session-row-tag mono">${escapeHtml(tag)}</span>` : "") +
        del +
        `</div>`;
    }
  }
  listEl.innerHTML = html;

  listEl.querySelectorAll(".session-row").forEach((row) => {
    row.addEventListener("click", (e) => {
      if (e.target.closest(".session-row-del")) return;
      const sid = row.dataset.sid;
      if (sid && sid !== state.snapshot?.session_id) {
        sendWs({ type: "subscribe", session_id: sid });
      }
    });
  });

  listEl.querySelectorAll(".session-row-del").forEach((btn) => {
    btn.addEventListener("click", async (e) => {
      e.stopPropagation();
      const sid = btn.dataset.del;
      if (!confirm(`Delete session ${sid}?`)) return;
      try {
        await apiJson(`/api/sessions/${encodeURIComponent(sid)}`, { method: "DELETE" });
        showToast(`Deleted ${sid}`, "success");
      } catch (err) {
        showToast(err.message, "error");
      }
    });
  });
}

// ---------------------------------------------------------------------------
// Lazy Right Edge Panel (WAL Tree, Diff, Stats)
// ---------------------------------------------------------------------------

function setInspector(open, tab = null) {
  if (tab) state.inspectorTab = tab;
  state.inspectorOpen = open;
  $("app").classList.toggle("inspector-closed", !open);

  document.querySelectorAll("[data-open-tab]").forEach((btn) => {
    btn.classList.toggle("active", open && btn.dataset.openTab === state.inspectorTab);
  });
  document.querySelectorAll(".edge-tab").forEach((btn) => {
    btn.classList.toggle("active", btn.dataset.tab === state.inspectorTab);
  });
  document.querySelectorAll(".edge-body").forEach((p) => {
    p.classList.toggle("active", p.id === `panel-${state.inspectorTab}`);
  });

  if (open) refreshInspector();
}

async function refreshInspector() {
  if (!state.inspectorOpen) return;
  const sid = state.snapshot?.session_id;
  if (!sid) return;

  if (state.inspectorTab === "tree") {
    try {
      state.treeData = await apiJson(
        `/api/sessions/${encodeURIComponent(sid)}/tree?limit=${state.treeLimit}`
      );
      renderTreeTab();
    } catch {}
  } else if (state.inspectorTab === "diff") {
    try {
      state.diffData = await apiJson(`/api/diff?session_id=${encodeURIComponent(sid)}`);
      renderDiffTab();
    } catch {}
  } else if (state.inspectorTab === "telemetry") {
    try {
      state.contextData = await apiJson(`/api/sessions/${encodeURIComponent(sid)}/context`);
      renderTelemetryTab();
    } catch {}
  }
}

function renderTreeTab() {
  const data = state.treeData;
  const sum = $("tree-summary");
  if (!data) {
    sum.textContent = "Loading…";
    return;
  }
  if (!data.supported) {
    sum.textContent = "ACP backend · external history";
  } else {
    const showing = data.nodes?.length || 0;
    const moreBtn =
      data.total_nodes > showing
        ? `<button id="btn-tree-more" class="quiet-pill">Show all ${data.total_nodes}</button>`
        : "";
    sum.innerHTML =
      `<span>${showing}/${data.total_nodes} nodes · ${data.branch_count} branch · #${data.active_leaf ?? "-"}</span>` +
      moreBtn;
    const more = $("btn-tree-more");
    if (more) {
      more.addEventListener("click", () => {
        state.treeLimit = 0;
        refreshInspector();
      });
    }
  }

  renderWalDag($("tree-canvas"), data, state.selectedNode?.id ?? null, (node) => {
    state.selectedNode = node;
    renderTreeTab();
    const detail = $("node-detail");
    detail.classList.remove("hidden");
    $("node-detail-title").textContent = `#${node.id} · ${node.kind}`;
    $("node-detail-body").textContent = node.full_text || node.preview || "(empty)";
  });
}

function renderDiffTab() {
  renderDiffPanel(
    $("diff-summary"),
    $("diff-files"),
    $("diff-viewer"),
    state.diffData,
    state.selectedDiffPath,
    (path) => {
      state.selectedDiffPath = path;
      renderDiffTab();
    }
  );
}

function renderTelemetryTab() {
  const ctx = state.contextData;
  const stacked = $("ctx-stacked");
  const legend = $("ctx-legend");
  if (ctx && ctx.max_tokens > 0) {
    const tot = Math.max(ctx.max_tokens, ctx.active_tokens, 1);
    const pct = (v) => `${Math.min(100, (v * 100) / tot).toFixed(2)}%`;
    stacked.innerHTML =
      `<div class="ctx-seg ctx-seg-sys" style="width:${pct(ctx.system_tokens)}"></div>` +
      `<div class="ctx-seg ctx-seg-user" style="width:${pct(ctx.user_tokens)}"></div>` +
      `<div class="ctx-seg ctx-seg-asst" style="width:${pct(ctx.assistant_tokens)}"></div>` +
      `<div class="ctx-seg ctx-seg-tool" style="width:${pct(ctx.tool_call_tokens)}"></div>` +
      `<div class="ctx-seg ctx-seg-fold" style="width:${pct(ctx.tool_output_tokens)}"></div>`;
    legend.innerHTML =
      `<span>sys ${fmtK(ctx.system_tokens)}</span>` +
      `<span>user ${fmtK(ctx.user_tokens)}</span>` +
      `<span>asst ${fmtK(ctx.assistant_tokens)}</span>` +
      `<span>tools ${fmtK(ctx.tool_call_tokens)}</span>`;
  } else {
    stacked.innerHTML = "";
    legend.innerHTML = `<span class="text-3">No telemetry yet</span>`;
  }

  const w = focusedWorker();
  const u = w?.session_usage;
  const hit =
    u && u.input_tokens > 0
      ? `${Math.round(((u.cached_tokens || 0) * 100) / u.input_tokens)}%`
      : "—";
  $("tele-stats").innerHTML = [
    ["Input / Output", `${fmtK(u?.input_tokens || 0)} / ${fmtK(u?.output_tokens || 0)}`],
    ["Cache hit", hit],
    ["Est. cost", ctx?.cost_display || (w?.session_cost_usd ? `$${w.session_cost_usd.toFixed(4)}` : "—")],
    ["Throughput", w?.live_tps ? `${w.live_tps.toFixed(1)} t/s` : "—"],
  ]
    .map(([k, v]) => `<div class="tele-kv"><span>${k}</span><span>${escapeHtml(v)}</span></div>`)
    .join("");

  const workers = state.snapshot?.workers || [];
  $("tele-workers").innerHTML =
    workers.length > 0
      ? workers
          .map(
            (wk) =>
              `<div class="worker-card">` +
              `<span class="mono">${escapeHtml(wk.worker_id)} · ${wk.busy ? "busy" : wk.alive ? "idle" : "stopped"}</span>` +
              `<span class="mono text-3">${escapeHtml(wk.model || "default")}</span>` +
              `</div>`
          )
          .join("")
      : `<div class="text-3" style="font-size:12px;">Worker spawns on first message.</div>`;
}

// ---------------------------------------------------------------------------
// Media Upload & Prompt Submit
// ---------------------------------------------------------------------------

async function uploadFiles(fileList) {
  for (const file of fileList) {
    const form = new FormData();
    form.append("file", file, file.name || "paste.png");
    try {
      const res = await fetch(apiUrl("/api/media"), {
        method: "POST",
        headers: authHeaders(),
        body: form,
      });
      if (!res.ok) throw new Error(`upload failed (${res.status})`);
      state.pendingMedia.push(await res.json());
      renderMediaChips();
    } catch (err) {
      showToast(err.message, "error");
    }
  }
}

function renderMediaChips() {
  const el = $("media-chips");
  if (state.pendingMedia.length === 0) {
    el.classList.add("hidden");
    el.innerHTML = "";
    return;
  }
  el.classList.remove("hidden");
  el.innerHTML = state.pendingMedia
    .map(
      (m) =>
        `<span class="media-chip">` +
        `<img src="${apiUrl(m.url)}" alt="" />` +
        `<span class="mono">${escapeHtml(m.filename)}</span>` +
        `<button class="icon-btn icon-btn-sm" data-rm-media="${escapeHtml(m.id)}">✕</button>` +
        `</span>`
    )
    .join("");
  el.querySelectorAll("[data-rm-media]").forEach((btn) => {
    btn.addEventListener("click", () => {
      state.pendingMedia = state.pendingMedia.filter((m) => m.id !== btn.dataset.rmMedia);
      renderMediaChips();
    });
  });
}

function submitPrompt() {
  if (!state.snapshot) return;
  const inp = $("prompt-input");
  const text = inp.value.trim();
  const mediaIds = state.pendingMedia.map((m) => m.id);
  if (!text && mediaIds.length === 0) return;

  if (
    sendWs({
      type: "send_prompt",
      session_id: state.snapshot.session_id,
      worker_id: state.snapshot.focused_worker,
      text,
      media_ids: mediaIds,
    })
  ) {
    inp.value = "";
    inp.style.height = "auto";
    state.pendingMedia = [];
    renderMediaChips();
  }
}

// ---------------------------------------------------------------------------
// Bootstrap & Events
// ---------------------------------------------------------------------------

async function refreshHost() {
  state.host = await apiJson("/api/host");
  const parts = state.host.cwd.split(/[\\/]/).filter(Boolean);
  $("host-cwd").textContent = parts[parts.length - 1] || state.host.cwd;
  $("host-cwd-wrap").title = state.host.cwd;
  if (state.host.git_branch) {
    const g = $("host-git");
    g.classList.remove("hidden");
    g.textContent = `${state.host.git_branch}${state.host.git_dirty ? "*" : ""}`;
  }
  const nm = $("new-model");
  nm.innerHTML =
    `<option value="">(default)</option>` +
    (state.host.known_models || [])
      .map((m) => `<option value="${escapeHtml(m)}">${escapeHtml(m)}</option>`)
      .join("");
}

async function refreshSessionsList() {
  state.sessions = await apiJson("/api/sessions");
  renderSessionsSidebar();
}

function toggleSidebar() {
  const collapsed = $("app").classList.toggle("sidebar-collapsed");
  localStorage.setItem("anix_web_sidebar_collapsed", collapsed ? "1" : "0");
}

function bindEvents() {
  $("btn-collapse-sidebar").addEventListener("click", toggleSidebar);
  window.addEventListener("keydown", (e) => {
    if ((e.metaKey || e.ctrlKey) && e.key.toLowerCase() === "b") {
      e.preventDefault();
      toggleSidebar();
    }
  });

  $("btn-theme-toggle").addEventListener("click", () => {
    const cur = document.documentElement.dataset.theme;
    applyTheme(cur === "dark" ? "light" : "dark");
  });

  document.querySelectorAll("#scope-tabs .pill-tab").forEach((btn) => {
    btn.addEventListener("click", () => {
      state.scope = btn.dataset.scope;
      document
        .querySelectorAll("#scope-tabs .pill-tab")
        .forEach((b) => b.classList.toggle("active", b === btn));
      renderSessionsSidebar();
    });
  });

  $("session-search").addEventListener("input", (e) => {
    state.search = e.target.value;
    renderSessionsSidebar();
  });

  // Cycle approval policy pill
  $("btn-policy").addEventListener("click", () => {
    if (!state.snapshot) return;
    const cur = state.snapshot.policy || "ask";
    const next = POLICY_CYCLE[(POLICY_CYCLE.indexOf(cur) + 1) % POLICY_CYCLE.length];
    sendWs({ type: "set_policy", session_id: state.snapshot.session_id, policy: next });
  });

  // Rename title
  const commitTitle = () => {
    if (!state.snapshot) return;
    const next = $("session-title").value.trim();
    if (next && next !== state.snapshot.title) {
      sendWs({ type: "rename_session", session_id: state.snapshot.session_id, title: next });
    }
  };
  $("session-title").addEventListener("blur", commitTitle);
  $("session-title").addEventListener("keydown", (e) => {
    if (e.key === "Enter") {
      e.preventDefault();
      e.target.blur();
    }
  });

  // Model / Effort
  $("model-select").addEventListener("change", (e) => {
    if (!state.snapshot || !e.target.value) return;
    sendWs({
      type: "set_model",
      session_id: state.snapshot.session_id,
      model: e.target.value,
      effort: $("effort-select").classList.contains("hidden") ? null : $("effort-select").value,
    });
  });
  $("effort-select").addEventListener("change", (e) => {
    if (!state.snapshot) return;
    sendWs({
      type: "set_model",
      session_id: state.snapshot.session_id,
      model: $("model-select").value,
      effort: e.target.value,
    });
  });

  // Header buttons open/toggle Right Edge Panel directly to target tab
  document.querySelectorAll("[data-open-tab]").forEach((btn) => {
    btn.addEventListener("click", () => {
      const target = btn.dataset.openTab;
      if (state.inspectorOpen && state.inspectorTab === target) {
        setInspector(false);
      } else {
        setInspector(true, target);
      }
    });
  });

  document.querySelectorAll(".edge-tab").forEach((btn) => {
    btn.addEventListener("click", () => setInspector(true, btn.dataset.tab));
  });
  $("btn-close-inspector").addEventListener("click", () => setInspector(false));
  $("btn-refresh-inspector").addEventListener("click", refreshInspector);

  // WAL node actions
  $("btn-close-node").addEventListener("click", () => {
    state.selectedNode = null;
    $("node-detail").classList.add("hidden");
    renderTreeTab();
  });
  $("btn-node-rewind").addEventListener("click", () => {
    if (!state.snapshot || !state.selectedNode) return;
    sendWs({
      type: "rewind_leaf",
      session_id: state.snapshot.session_id,
      leaf_id: state.selectedNode.id,
    });
    showToast(`Rewound to #${state.selectedNode.id}`, "success");
  });
  $("btn-node-fork").addEventListener("click", () => {
    if (!state.snapshot || !state.selectedNode) return;
    sendWs({
      type: "fork_leaf",
      session_id: state.snapshot.session_id,
      leaf_id: state.selectedNode.id,
    });
    showToast(`Forked from #${state.selectedNode.id}`, "success");
  });

  $("btn-spawn-worker").addEventListener("click", () => {
    if (!state.snapshot) return;
    sendWs({
      type: "spawn_worker",
      session_id: state.snapshot.session_id,
      prompt: $("spawn-prompt").value.trim() || null,
      worktree: $("spawn-worktree").checked,
      fork: $("spawn-fork").checked,
    });
    $("spawn-prompt").value = "";
  });

  // Approval card
  $("approval-actions").addEventListener("click", (e) => {
    const btn = e.target.closest("[data-approval]");
    if (!btn || !state.snapshot) return;
    const front = state.snapshot.pending_approvals?.[0];
    if (!front) return;
    const action = btn.dataset.approval;
    if (action === "allow_once" || action === "allow_session" || action === "allow_persist") {
      const map = {
        allow_once: "allow_once",
        allow_session: "allow_always_session",
        allow_persist: "allow_always_persistent",
      };
      sendWs({
        type: "resolve_approval",
        session_id: state.snapshot.session_id,
        approval_id: front.approval_id,
        decision: { action: map[action] },
      });
    } else if (action === "edit") {
      state.approvalExtraMode = "edit";
      $("approval-extra-input").value = front.cmd;
      renderApprovalBanner();
    } else if (action === "deny") {
      state.approvalExtraMode = "deny";
      $("approval-extra-input").value = "";
      renderApprovalBanner();
    }
  });

  $("btn-approval-cancel-extra").addEventListener("click", () => {
    state.approvalExtraMode = null;
    renderApprovalBanner();
  });
  const confirmExtra = () => {
    const front = state.snapshot?.pending_approvals?.[0];
    if (!front || !state.approvalExtraMode) return;
    const val = $("approval-extra-input").value;
    const decision =
      state.approvalExtraMode === "edit"
        ? { action: "edit", cmd: val }
        : { action: "deny", reason: val.trim() || null };
    sendWs({
      type: "resolve_approval",
      session_id: state.snapshot.session_id,
      approval_id: front.approval_id,
      decision,
    });
    state.approvalExtraMode = null;
  };
  $("btn-approval-confirm-extra").addEventListener("click", confirmExtra);
  $("approval-extra-input").addEventListener("keydown", (e) => {
    if (e.key === "Enter") confirmExtra();
    if (e.key === "Escape") {
      state.approvalExtraMode = null;
      renderApprovalBanner();
    }
  });

  // Composer
  const inp = $("prompt-input");
  inp.addEventListener("input", () => {
    inp.style.height = "auto";
    inp.style.height = `${Math.min(180, inp.scrollHeight)}px`;
  });
  inp.addEventListener("keydown", (e) => {
    if (e.key === "Enter" && !e.shiftKey && !e.isComposing) {
      e.preventDefault();
      submitPrompt();
    } else if (e.key === "Escape" && focusedWorker()?.busy) {
      sendWs({
        type: "interrupt",
        session_id: state.snapshot.session_id,
        worker_id: state.snapshot.focused_worker,
      });
    }
  });
  inp.addEventListener("paste", (e) => {
    const files = Array.from(e.clipboardData?.files || []).filter((f) =>
      f.type.startsWith("image/")
    );
    if (files.length > 0) {
      e.preventDefault();
      uploadFiles(files);
    }
  });

  $("btn-send").addEventListener("click", submitPrompt);
  $("btn-interrupt").addEventListener("click", () => {
    if (!state.snapshot) return;
    sendWs({
      type: "interrupt",
      session_id: state.snapshot.session_id,
      worker_id: state.snapshot.focused_worker,
    });
  });
  $("btn-attach").addEventListener("click", () => $("media-file-input").click());
  $("media-file-input").addEventListener("change", (e) => {
    if (e.target.files?.length) uploadFiles(e.target.files);
    e.target.value = "";
  });
  $("btn-compact").addEventListener("click", () => {
    if (!state.snapshot) return;
    sendWs({
      type: "compact",
      session_id: state.snapshot.session_id,
      worker_id: state.snapshot.focused_worker,
    });
  });
  $("btn-fork").addEventListener("click", () => {
    if (!state.snapshot) return;
    sendWs({ type: "fork_leaf", session_id: state.snapshot.session_id });
  });

  $("timeline").addEventListener("click", async (e) => {
    const btn = e.target.closest("[data-copy]");
    if (!btn) return;
    try {
      await navigator.clipboard.writeText(decodeURIComponent(btn.dataset.copy));
      const orig = btn.textContent;
      btn.textContent = "Copied";
      setTimeout(() => (btn.textContent = orig), 1100);
    } catch {
      showToast("Copy failed", "error");
    }
  });

  // New session modal
  const openModal = () => $("modal-new-session").classList.remove("hidden");
  const closeModal = () => $("modal-new-session").classList.add("hidden");
  $("btn-new-session").addEventListener("click", openModal);
  $("btn-close-new-modal").addEventListener("click", closeModal);
  $("btn-cancel-new-modal").addEventListener("click", closeModal);
  $("new-backend").addEventListener("change", (e) => {
    const isAcp = e.target.value.startsWith("acp:");
    $("new-model-wrap").classList.toggle("hidden", isAcp);
    $("new-acp-resume-wrap").classList.toggle("hidden", !isAcp);
  });
  $("btn-confirm-new-session").addEventListener("click", async () => {
    const backend = $("new-backend").value;
    const isAcp = backend.startsWith("acp:");
    const req = {
      title: $("new-title").value.trim() || null,
      acp_profile: isAcp ? backend.slice(4) : null,
      acp_resume_session: isAcp ? $("new-acp-resume").value.trim() || null : null,
      model: !isAcp ? $("new-model").value || null : null,
    };
    try {
      const snap = await apiJson("/api/sessions", {
        method: "POST",
        body: JSON.stringify(req),
      });
      closeModal();
      $("new-title").value = "";
      $("new-acp-resume").value = "";
      sendWs({ type: "subscribe", session_id: snap.session_id });
      await refreshSessionsList();
    } catch (err) {
      showToast(err.message, "error");
    }
  });
}

async function boot() {
  initThemeAndLayout();
  bindEvents();
  connectWs();
  try {
    await Promise.all([refreshHost(), refreshSessionsList()]);
  } catch (err) {
    showToast(`Connection error: ${err.message}`, "error");
  }
}

boot();
