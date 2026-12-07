// Anix WebUI Workbench client: WebSocket live sync + REST API + incremental TimelinePatch reducer.

import { escapeHtml, renderMarkdown } from "./markdown.js";
import { renderWalDag } from "./dag.js";
import { renderDiffPanel } from "./diff.js";

const urlParams = new URLSearchParams(window.location.search);
const AUTH_TOKEN = urlParams.get("token") || localStorage.getItem("anix_web_token") || "";
if (urlParams.get("token")) {
  localStorage.setItem("anix_web_token", AUTH_TOKEN);
}

const state = {
  host: null,
  sessions: [],
  scope: "project",
  search: "",
  snapshot: null,
  ws: null,
  wsConnected: false,
  inspectorTab: "tree",
  inspectorOpen: true,
  treeData: null,
  selectedNode: null,
  diffData: null,
  selectedDiffPath: null,
  contextData: null,
  pendingMedia: [], // [{ id, filename, mime, url }]
  approvalExtraMode: null, // null | "edit" | "deny"
};

// DOM references
const $ = (id) => document.getElementById(id);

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
  setTimeout(() => el.remove(), 3600);
}

function fmtK(n) {
  if (!n) return "0";
  if (n >= 1_000_000) return `${(n / 1_000_000).toFixed(1)}M`;
  if (n >= 1_000) return `${(n / 1_000).toFixed(1)}k`;
  return String(n);
}

function fmtRelative(iso) {
  if (!iso) return "";
  const ms = Date.now() - Date.parse(iso);
  if (!Number.isFinite(ms) || ms < 0) return "now";
  const s = Math.floor(ms / 1000);
  if (s < 60) return `${s}s`;
  const m = Math.floor(s / 60);
  if (m < 60) return `${m}m`;
  const h = Math.floor(m / 60);
  if (h < 24) return `${h}h`;
  return `${Math.floor(h / 24)}d`;
}

// ---------------------------------------------------------------------------
// WebSocket Lifecycle
// ---------------------------------------------------------------------------

function sendWs(cmd) {
  if (!state.ws || state.ws.readyState !== WebSocket.OPEN) {
    showToast("WebSocket disconnected — reconnecting…", "error");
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
    state.wsConnected = true;
    $("ws-dot").className = "ws-dot online";
    $("ws-dot").title = "Connected";
  });

  ws.addEventListener("close", () => {
    state.wsConnected = false;
    $("ws-dot").className = "ws-dot offline";
    $("ws-dot").title = "Reconnecting…";
    setTimeout(connectWs, 1500);
  });

  ws.addEventListener("message", (ev) => {
    try {
      const msg = JSON.parse(ev.data);
      handleServerEvent(msg);
    } catch (err) {
      console.error("Failed to parse WS event:", err);
    }
  });
}

function handleServerEvent(ev) {
  switch (ev.type) {
    case "snapshot": {
      state.snapshot = ev.snapshot;
      state.approvalExtraMode = null;
      renderAllSessionUi(true);
      refreshInspector();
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
      renderHeaderAndTelemetry();
      renderPlanDock();
      renderTelemetryTab();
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
        showToast(`Approval needed in session ${ev.session_id}: ${ev.approval.cmd}`, "error");
      }
      refreshSessionsList();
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
      refreshSessionsList();
      break;
    }
    case "sessions_changed": {
      refreshSessionsList();
      refreshInspector();
      break;
    }
    case "error": {
      showToast(ev.message || "Unknown workbench error", "error");
      break;
    }
  }
}

// ---------------------------------------------------------------------------
// Incremental Timeline Reducer & DOM Patching
// ---------------------------------------------------------------------------

function isNearBottom(el) {
  return el.scrollHeight - el.scrollTop - el.clientHeight < 96;
}

function applyTimelinePatches(patches) {
  const tl = state.snapshot.timeline;
  const container = $("timeline");
  const stickBottom = isNearBottom(container);

  for (const p of patches) {
    switch (p.op) {
      case "reset": {
        tl.seq = p.seq;
        tl.items = p.items || [];
        renderTimelineFull();
        break;
      }
      case "append": {
        tl.seq = p.item.seq;
        tl.items.push(p.item);
        $("timeline-empty").classList.add("hidden");
        container.appendChild(createTimelineItemEl(p.item));
        break;
      }
      case "append_delta": {
        tl.seq = p.seq;
        const item = tl.items.find((x) => x.id === p.id);
        if (item) {
          item.text = (item.text || "") + p.delta;
          updateTimelineItemDom(item);
        }
        break;
      }
      case "finalize": {
        tl.seq = p.seq;
        const item = tl.items.find((x) => x.id === p.id);
        if (item) {
          item.streaming = false;
          updateTimelineItemDom(item);
        }
        break;
      }
      case "update_tool_output": {
        tl.seq = p.seq;
        const item = tl.items.find((x) => x.id === p.id);
        if (item) {
          item.output = p.raw_output;
          updateTimelineItemDom(item);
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
          updateTimelineItemDom(item);
        }
        break;
      }
    }
  }

  if (stickBottom) {
    container.scrollTop = container.scrollHeight;
  }
}

function createTimelineItemEl(item) {
  const wrap = document.createElement("div");
  wrap.className = "tl-item";
  wrap.dataset.itemId = item.id;
  populateTimelineEl(wrap, item);
  return wrap;
}

function updateTimelineItemDom(item) {
  const el = document.querySelector(`.tl-item[data-item-id="${CSS.escape(item.id)}"]`);
  if (el) {
    const details = el.querySelector("details");
    const wasOpen = details ? details.open : false;
    populateTimelineEl(el, item, wasOpen);
  }
}

function populateTimelineEl(wrap, item, preserveOpen = false) {
  switch (item.kind) {
    case "user_message": {
      const steerTag = item.steering ? `<span class="badge badge-amber">steered</span>` : "";
      const wTag =
        item.worker_id && item.worker_id !== "main"
          ? `<span class="badge badge-muted mono">${escapeHtml(item.worker_id)}</span>`
          : "";
      wrap.innerHTML =
        `<div class="tl-user">` +
        `<div class="tl-user-head"><span class="text-cyan">❯</span><span>You</span>${wTag}${steerTag}</div>` +
        `<div>${escapeHtml(item.text)}</div>` +
        `</div>`;
      break;
    }
    case "reasoning": {
      const chars = (item.text || "").length;
      const status = item.streaming
        ? `<span class="badge badge-accent">thinking…</span>`
        : `<span class="text-muted">${chars} chars</span>`;
      const openAttr = preserveOpen ? " open" : "";
      wrap.innerHTML =
        `<details class="tl-reasoning"${openAttr}>` +
        `<summary><span>○ Thought</span>${status}</summary>` +
        `<div class="tl-reasoning-body">${escapeHtml(item.text)}</div>` +
        `</details>`;
      break;
    }
    case "assistant_message": {
      wrap.innerHTML = `<div class="tl-assistant md">${renderMarkdown(item.text)}</div>`;
      break;
    }
    case "tool_call": {
      let badge;
      if (item.running) {
        badge = `<span class="badge badge-amber">running…</span>`;
      } else if (item.exit_code === 0) {
        const dur = item.duration_ms != null ? ` · ${item.duration_ms}ms` : "";
        badge = `<span class="badge badge-emerald">exit 0${dur}</span>`;
      } else {
        badge = `<span class="badge badge-rose">exit ${item.exit_code ?? "?"}</span>`;
      }
      const openAttr = preserveOpen || (item.exit_code && item.exit_code !== 0) ? " open" : "";
      const outHtml = item.output
        ? `<pre class="tl-tool-output">${escapeHtml(item.output)}</pre>`
        : `<pre class="tl-tool-output text-muted">(no output)</pre>`;
      wrap.innerHTML =
        `<details class="tl-tool"${openAttr}>` +
        `<summary>` +
        `<span class="badge badge-muted">${escapeHtml(item.name || "shell")}</span>` +
        `<span class="tl-tool-cmd">$ ${escapeHtml(item.cmd)}</span>` +
        badge +
        `</summary>${outHtml}</details>`;
      break;
    }
    case "compact": {
      const ctx = item.ctx_pct != null ? ` · ctx ${item.ctx_pct}%` : "";
      wrap.innerHTML =
        `<div class="tl-notice sev-info">🗜 [${escapeHtml(item.worker_id)}] compacted context ` +
        `(${escapeHtml(item.reason)}, checkpoint #${item.checkpoint_turn}${ctx})</div>`;
      break;
    }
    case "fold": {
      wrap.innerHTML =
        `<div class="tl-notice">⊟ [${escapeHtml(item.worker_id)}] folded turns ` +
        `${item.from_turn}..${item.to_turn}: ${escapeHtml(item.summary)}</div>`;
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
  container.innerHTML = "";
  container.appendChild(empty);

  const items = state.snapshot?.timeline?.items || [];
  if (items.length === 0) {
    empty.classList.remove("hidden");
    return;
  }
  empty.classList.add("hidden");
  for (const item of items) {
    container.appendChild(createTimelineItemEl(item));
  }
  container.scrollTop = container.scrollHeight;
}

// ---------------------------------------------------------------------------
// Header, Telemetry, Approval, Plan & Sidebar Rendering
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
  renderHeaderAndTelemetry();
  renderApprovalBanner();
  renderPlanDock();
  renderSessionsSidebar();
  if (fullTimeline) renderTimelineFull();
}

function renderHeaderAndTelemetry() {
  const snap = state.snapshot;
  if (!snap) return;

  const titleEl = $("session-title");
  if (document.activeElement !== titleEl) {
    titleEl.value = snap.title || snap.session_id;
  }

  // Backend badge
  const cap = snap.capabilities;
  const badge = $("backend-badge");
  if (cap?.kind?.type === "acp") {
    badge.textContent = `acp:${cap.kind.profile}`;
    badge.className = "badge badge-violet mono";
  } else {
    badge.textContent = "anix";
    badge.className = "badge badge-accent mono";
  }

  // Capability-driven composer controls
  $("btn-compact").disabled = !cap?.supports_compact;
  $("btn-fork").disabled = !cap?.supports_fork;
  $("spawn-worker-box").classList.toggle("hidden", !cap?.supports_worktree_isolation);

  // Policy segmented switcher
  document.querySelectorAll("#policy-switcher .seg-btn").forEach((btn) => {
    btn.classList.toggle("active", btn.dataset.policy === snap.policy);
  });

  // Worker pills
  const pillsEl = $("worker-pills");
  const workers = snap.workers || [];
  if (workers.length > 1) {
    pillsEl.innerHTML = workers
      .map((w) => {
        const active = w.worker_id === snap.focused_worker ? " active" : "";
        const busyDot = w.busy ? "● " : "";
        return `<button class="worker-pill${active}" data-wid="${escapeHtml(w.worker_id)}">${busyDot}${escapeHtml(w.worker_id)}</button>`;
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

  // Model selector (capabilities.available_models for ACP, host.known_models for native)
  const w = focusedWorker();
  const activeModel = w?.model
    ? w.provider
      ? `${w.provider}/${w.model}`
      : w.model
    : "";
  const modelOptions =
    cap?.kind?.type === "acp" && cap.available_models?.length
      ? cap.available_models.map((m) => `acp:${cap.kind.profile}/${m}`)
      : state.host?.known_models || [];
  const select = $("model-select");
  const opts = activeModel && !modelOptions.includes(activeModel) ? [activeModel, ...modelOptions] : modelOptions;
  select.innerHTML =
    opts.length > 0
      ? opts
          .map(
            (m) =>
              `<option value="${escapeHtml(m)}"${m === activeModel ? " selected" : ""}>${escapeHtml(m)}</option>`
          )
          .join("")
      : `<option value="">default</option>`;

  // Effort selector
  const effortSel = $("effort-select");
  const effort = cap?.effort;
  if (effort && effort.available && effort.available.length > 0) {
    effortSel.classList.remove("hidden");
    effortSel.innerHTML = effort.available
      .map(
        (lvl) =>
          `<option value="${escapeHtml(lvl)}"${lvl === effort.current ? " selected" : ""}>effort: ${escapeHtml(lvl)}</option>`
      )
      .join("");
  } else {
    effortSel.classList.add("hidden");
  }

  // Telemetry strip
  const ctx = w?.context;
  const ctxPct =
    ctx && ctx.max_tokens > 0 ? Math.min(100, Math.round((ctx.tokens * 100) / ctx.max_tokens)) : 0;
  $("metric-ctx").textContent = ctx
    ? `${ctxPct}% (${fmtK(ctx.tokens)}/${fmtK(ctx.max_tokens)})`
    : "0%";
  const fill = $("ctx-bar-fill");
  fill.style.width = `${ctxPct}%`;
  fill.className = `ctx-meter-fill${ctxPct >= 85 ? " danger" : ctxPct >= 65 ? " warn" : ""}`;

  const u = w?.session_usage;
  $("metric-tokens").textContent = u
    ? `${fmtK(u.input_tokens)} / ${fmtK(u.output_tokens)}`
    : "0 / 0";

  if (u && u.input_tokens > 0 && u.cached_tokens > 0) {
    const hit = Math.min(100, Math.round((u.cached_tokens * 100) / u.input_tokens));
    $("metric-cache-wrap").classList.remove("hidden");
    $("metric-cache").textContent = `${hit}%`;
  } else {
    $("metric-cache-wrap").classList.add("hidden");
  }

  if (w?.session_cost_usd != null && w.session_cost_usd > 0) {
    $("metric-cost-wrap").classList.remove("hidden");
    $("metric-cost").textContent = `$${w.session_cost_usd.toFixed(4)}`;
  } else if (state.contextData?.cost_display) {
    $("metric-cost-wrap").classList.remove("hidden");
    $("metric-cost").textContent = state.contextData.cost_display;
  } else {
    $("metric-cost-wrap").classList.add("hidden");
  }

  const perfParts = [];
  if (w?.live_tps) perfParts.push(`${w.live_tps.toFixed(1)} t/s`);
  if (w?.last_ttft_ms) perfParts.push(`TTFT ${w.last_ttft_ms}ms`);
  if (perfParts.length) {
    $("metric-perf-wrap").classList.remove("hidden");
    $("metric-perf").textContent = perfParts.join(" · ");
  } else {
    $("metric-perf-wrap").classList.add("hidden");
  }

  if (w?.current_leaf != null) {
    $("metric-leaf").classList.remove("hidden");
    $("metric-leaf").textContent = `leaf #${w.current_leaf}`;
  } else {
    $("metric-leaf").classList.add("hidden");
  }

  const busy = Boolean(w?.busy);
  const stateLabel = snap.pending_approvals?.length
    ? "approve"
    : snap.acp_replay_pending
      ? "loading"
      : w?.compacting
        ? "compact"
        : w?.active_tools?.length
          ? "tool"
          : w?.receiving_reasoning
            ? "thinking"
            : busy
              ? "streaming"
              : "idle";
  const stBadge = $("metric-state");
  stBadge.textContent = stateLabel;
  stBadge.className = `badge ${
    stateLabel === "approve"
      ? "badge-amber"
      : stateLabel === "idle"
        ? "badge-muted"
        : "badge-accent"
  }`;

  $("btn-interrupt").classList.toggle("hidden", !busy);
  $("btn-send").textContent = busy ? "Steer ↵" : "Send ↵";
}

function renderApprovalBanner() {
  const list = state.snapshot?.pending_approvals || [];
  const banner = $("approval-banner");
  if (list.length === 0) {
    banner.classList.add("hidden");
    return;
  }
  const front = list[0];
  banner.classList.remove("hidden");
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
  const icon = {
    pending: "○",
    in_progress: "◐",
    done: "●",
    skipped: "⊘",
    failed: "✗",
  };
  $("plan-list").innerHTML = steps
    .map(
      (s) =>
        `<li><span class="mono ${
          s.status === "done"
            ? "text-emerald"
            : s.status === "in_progress"
              ? "text-cyan"
              : s.status === "failed"
                ? "text-rose"
                : "text-muted"
        }">${icon[s.status] || "○"}</span> ${escapeHtml(s.title)}</li>`
    )
    .join("");
}

function renderSessionsSidebar() {
  const listEl = $("session-list");
  const q = state.search.trim().toLowerCase();
  const activeId = state.snapshot?.session_id;

  const filtered = state.sessions.filter((s) => {
    if (state.scope === "project" && !s.is_current_project) return false;
    if (q && !`${s.title} ${s.id} ${s.model || ""} ${s.acp_profile || ""}`.toLowerCase().includes(q)) {
      return false;
    }
    return true;
  });

  if (filtered.length === 0) {
    listEl.innerHTML = `<div class="text-muted" style="padding:16px 10px;font-size:12px;">No matching sessions</div>`;
    return;
  }

  listEl.innerHTML = filtered
    .map((s) => {
      const active = s.id === activeId ? " active" : "";
      const dotCls = s.has_pending_approval ? " approval" : s.is_busy ? " busy" : "";
      const backend = s.acp_profile
        ? `<span class="badge badge-violet mono">acp:${escapeHtml(s.acp_profile)}</span>`
        : `<span class="badge badge-muted mono">anix</span>`;
      const turns = s.turn_count > 0 ? `<span>${s.turn_count}t</span>` : "";
      const delBtn =
        s.id !== activeId
          ? `<button class="session-card-del" data-del="${escapeHtml(s.id)}" title="Delete session">✕</button>`
          : "";
      return (
        `<div class="session-card${active}" data-sid="${escapeHtml(s.id)}">` +
        `<div class="session-card-top">` +
        `<span class="session-status-dot${dotCls}"></span>` +
        `<span class="session-card-title">${escapeHtml(s.title || s.id)}</span>` +
        delBtn +
        `</div>` +
        `<div class="session-card-meta">` +
        backend +
        turns +
        `<span class="ml-auto mono">${fmtRelative(s.updated_at)}</span>` +
        `</div></div>`
      );
    })
    .join("");

  listEl.querySelectorAll(".session-card").forEach((card) => {
    card.addEventListener("click", (e) => {
      if (e.target.closest(".session-card-del")) return;
      const sid = card.dataset.sid;
      if (sid && sid !== state.snapshot?.session_id) {
        sendWs({ type: "subscribe", session_id: sid });
      }
    });
  });

  listEl.querySelectorAll(".session-card-del").forEach((btn) => {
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
// Right Inspector (WAL DAG Tree, Git Diff, Telemetry)
// ---------------------------------------------------------------------------

async function refreshInspector() {
  if (!state.inspectorOpen) return;
  const sid = state.snapshot?.session_id;
  if (!sid) return;

  if (state.inspectorTab === "tree") {
    try {
      state.treeData = await apiJson(`/api/sessions/${encodeURIComponent(sid)}/tree`);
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
      renderHeaderAndTelemetry();
    } catch {}
  }
}

function renderTreeTab() {
  const data = state.treeData;
  const sum = $("tree-summary");
  if (!data) {
    sum.textContent = "Loading WAL graph…";
    return;
  }
  if (!data.supported) {
    sum.textContent = "ACP backend · external history";
  } else {
    sum.textContent = `${data.total_nodes} nodes · ${data.branch_count} branch(es) · leaf #${data.active_leaf ?? "-"}`;
  }
  renderWalDag($("tree-canvas"), data, state.selectedNode?.id ?? null, (node) => {
    state.selectedNode = node;
    renderTreeTab();
    const detail = $("node-detail");
    detail.classList.remove("hidden");
    $("node-detail-title").textContent = `#${node.id} · ${node.kind} · ${node.ts || ""}`;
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
      `<div class="ctx-seg ctx-seg-sys" style="width:${pct(ctx.system_tokens)}" title="System"></div>` +
      `<div class="ctx-seg ctx-seg-user" style="width:${pct(ctx.user_tokens)}" title="User"></div>` +
      `<div class="ctx-seg ctx-seg-asst" style="width:${pct(ctx.assistant_tokens)}" title="Assistant"></div>` +
      `<div class="ctx-seg ctx-seg-tool" style="width:${pct(ctx.tool_call_tokens)}" title="Tools"></div>` +
      `<div class="ctx-seg ctx-seg-fold" style="width:${pct(ctx.tool_output_tokens)}" title="Folds"></div>`;
    legend.innerHTML =
      `<span style="color:var(--violet)">■ sys ${fmtK(ctx.system_tokens)}</span>` +
      `<span style="color:var(--cyan)">■ user ${fmtK(ctx.user_tokens)}</span>` +
      `<span style="color:var(--emerald)">■ asst ${fmtK(ctx.assistant_tokens)}</span>` +
      `<span style="color:var(--amber)">■ tools ${fmtK(ctx.tool_call_tokens)}</span>`;
  } else {
    stacked.innerHTML = "";
    legend.innerHTML = `<span class="text-muted">No context telemetry yet</span>`;
  }

  const w = focusedWorker();
  const u = w?.session_usage;
  const hit =
    u && u.input_tokens > 0 ? `${Math.round(((u.cached_tokens || 0) * 100) / u.input_tokens)}%` : "—";
  $("tele-stats").innerHTML = [
    ["Input tokens", fmtK(u?.input_tokens || 0)],
    ["Output tokens", fmtK(u?.output_tokens || 0)],
    ["Cache hit", hit],
    ["Est. cost", ctx?.cost_display || (w?.session_cost_usd ? `$${w.session_cost_usd.toFixed(4)}` : "—")],
    ["Turns / Tools", `${w?.total_turns || 0} / ${w?.total_tools || 0}`],
    ["Live TPS", w?.live_tps ? `${w.live_tps.toFixed(1)} t/s` : "—"],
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
              `<div><span class="mono">${escapeHtml(wk.worker_id)}</span> ` +
              `<span class="badge ${wk.busy ? "badge-accent" : "badge-muted"}">${wk.busy ? "busy" : wk.alive ? "idle" : "stopped"}</span></div>` +
              `<span class="mono text-muted">${escapeHtml(wk.model || "default")}</span>` +
              `</div>`
          )
          .join("")
      : `<div class="text-muted" style="font-size:12px;">Main worker spawns lazily on first prompt.</div>`;
}

// ---------------------------------------------------------------------------
// Media Uploads & Composer Actions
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
      const dto = await res.json();
      state.pendingMedia.push(dto);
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
        `<button class="btn btn-ghost btn-xs" data-rm-media="${escapeHtml(m.id)}">✕</button>` +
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

  const ok = sendWs({
    type: "send_prompt",
    session_id: state.snapshot.session_id,
    worker_id: state.snapshot.focused_worker,
    text,
    media_ids: mediaIds,
  });
  if (ok) {
    inp.value = "";
    inp.style.height = "auto";
    state.pendingMedia = [];
    renderMediaChips();
  }
}

// ---------------------------------------------------------------------------
// Data Bootstrap & Event Wiring
// ---------------------------------------------------------------------------

async function refreshHost() {
  state.host = await apiJson("/api/host");
  $("host-version").textContent = `v${state.host.version}`;
  const parts = state.host.cwd.split(/[\\/]/).filter(Boolean);
  $("host-cwd").textContent = parts[parts.length - 1] || state.host.cwd;
  $("host-cwd").title = state.host.cwd;
  if (state.host.git_branch) {
    const g = $("host-git");
    g.classList.remove("hidden");
    g.textContent = `⎇ ${state.host.git_branch}${state.host.git_dirty ? "*" : ""}`;
  }
  // Populate new session modal model dropdown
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

function bindEvents() {
  // Scope tabs
  document.querySelectorAll("#scope-tabs .seg-btn").forEach((btn) => {
    btn.addEventListener("click", () => {
      state.scope = btn.dataset.scope;
      document
        .querySelectorAll("#scope-tabs .seg-btn")
        .forEach((b) => b.classList.toggle("active", b === btn));
      renderSessionsSidebar();
    });
  });

  $("session-search").addEventListener("input", (e) => {
    state.search = e.target.value;
    renderSessionsSidebar();
  });

  // Policy switcher
  document.querySelectorAll("#policy-switcher .seg-btn").forEach((btn) => {
    btn.addEventListener("click", () => {
      if (!state.snapshot) return;
      sendWs({
        type: "set_policy",
        session_id: state.snapshot.session_id,
        policy: btn.dataset.policy,
      });
    });
  });

  // Rename session on Enter / blur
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

  // Model & effort selectors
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

  // Toggle right inspector
  $("btn-toggle-inspector").addEventListener("click", () => {
    state.inspectorOpen = !state.inspectorOpen;
    $("app").classList.toggle("inspector-collapsed", !state.inspectorOpen);
    $("btn-toggle-inspector").classList.toggle("active", state.inspectorOpen);
    if (state.inspectorOpen) refreshInspector();
  });

  // Inspector tabs
  document.querySelectorAll(".inspector-tabs .tab-btn").forEach((btn) => {
    btn.addEventListener("click", () => {
      state.inspectorTab = btn.dataset.tab;
      document
        .querySelectorAll(".inspector-tabs .tab-btn")
        .forEach((b) => b.classList.toggle("active", b === btn));
      document
        .querySelectorAll(".inspector-panel")
        .forEach((p) => p.classList.toggle("active", p.id === `panel-${state.inspectorTab}`));
      refreshInspector();
    });
  });

  $("btn-refresh-inspector").addEventListener("click", refreshInspector);

  // WAL node detail actions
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
    showToast(`Rewound to leaf #${state.selectedNode.id}`, "success");
  });
  $("btn-node-fork").addEventListener("click", () => {
    if (!state.snapshot || !state.selectedNode) return;
    sendWs({
      type: "fork_leaf",
      session_id: state.snapshot.session_id,
      leaf_id: state.selectedNode.id,
    });
    showToast(`Forked branch from leaf #${state.selectedNode.id}`, "success");
  });

  // Spawn background worker
  $("btn-spawn-worker").addEventListener("click", () => {
    if (!state.snapshot) return;
    const prompt = $("spawn-prompt").value.trim() || null;
    sendWs({
      type: "spawn_worker",
      session_id: state.snapshot.session_id,
      prompt,
      worktree: $("spawn-worktree").checked,
      fork: $("spawn-fork").checked,
    });
    $("spawn-prompt").value = "";
  });

  // Approval actions
  $("approval-actions").addEventListener("click", (e) => {
    const btn = e.target.closest("[data-approval]");
    if (!btn || !state.snapshot) return;
    const front = state.snapshot.pending_approvals?.[0];
    if (!front) return;
    const action = btn.dataset.approval;
    if (action === "allow_once") {
      sendWs({
        type: "resolve_approval",
        session_id: state.snapshot.session_id,
        approval_id: front.approval_id,
        decision: { action: "allow_once" },
      });
    } else if (action === "allow_session") {
      sendWs({
        type: "resolve_approval",
        session_id: state.snapshot.session_id,
        approval_id: front.approval_id,
        decision: { action: "allow_always_session" },
      });
    } else if (action === "allow_persist") {
      sendWs({
        type: "resolve_approval",
        session_id: state.snapshot.session_id,
        approval_id: front.approval_id,
        decision: { action: "allow_always_persistent" },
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

  const confirmExtraApproval = () => {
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
  $("btn-approval-confirm-extra").addEventListener("click", confirmExtraApproval);
  $("approval-extra-input").addEventListener("keydown", (e) => {
    if (e.key === "Enter") confirmExtraApproval();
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

  // Copy button delegation in Markdown code blocks
  $("timeline").addEventListener("click", async (e) => {
    const btn = e.target.closest("[data-copy]");
    if (!btn) return;
    try {
      await navigator.clipboard.writeText(decodeURIComponent(btn.dataset.copy));
      const orig = btn.textContent;
      btn.textContent = "Copied!";
      setTimeout(() => (btn.textContent = orig), 1200);
    } catch {
      showToast("Clipboard copy failed", "error");
    }
  });

  // New Session Modal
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
  bindEvents();
  try {
    await Promise.all([refreshHost(), refreshSessionsList()]);
  } catch (err) {
    showToast(`Failed to connect to anix-web: ${err.message}`, "error");
  }
  connectWs();
}

boot();
