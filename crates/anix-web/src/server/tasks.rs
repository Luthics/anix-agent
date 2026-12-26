//! On-demand Unified Background Tasks, OS Process Tree Inspection, Safe Scoped Termination,
//! and Cross-Node Cluster Tasks Aggregation APIs.
//!
//! Zero idle overhead invariant:
//! - Never runs background polling timers.
//! - OS process tables (`snapshot_os_processes`) are inspected strictly on-demand inside
//!   `spawn_blocking` when an operator calls `/api/sessions/{id}/tasks`, `/api/runtime/tasks`,
//!   `/api/cluster/tasks`, or a kill endpoint.
//!
//! Security invariant:
//! - Every OS PID kill re-walks the live OS process tree and verifies strict ancestry under
//!   Anix-owned worker/ACP/mux root PIDs, excluding `daemon_pid`, workers, mux upstreams,
//!   plugin services, and internal `anix-agent acp mcp` helpers.

use anix_workflow::proc_tree::is_pid_alive;
use anix_workflow::store::{RunStatus, RunStore};
use workbench_core::platform::process_tree::{
    DescendantProcessTree, OsProcessEntry, collect_descendant_trees, kill_scoped_descendant,
    score_cmd_match, snapshot_os_processes,
};
use workbench_host::{EngineRuntimeInventory, EngineSessionRuntimeInfo, MuxServerProcessInfo};

use super::*;

const STALLED_TASK_MS: u64 = 300_000;
const STALLED_PROC_SECS: u64 = 300;
const CLUSTER_TASKS_PEER_TIMEOUT: Duration = Duration::from_secs(4);

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OsProcessTaskView {
    pub pid: u32,
    pub ppid: u32,
    pub root_pid: u32,
    /// `"worker" | "acp" | "mux"`
    pub root_kind: String,
    pub name: String,
    pub cmdline: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_child_cmdline: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    pub elapsed_secs: u64,
    pub total_rss_kb: u64,
    pub total_cpu_pct: f32,
    pub state: String,
    pub child_count: usize,
    pub stalled: bool,
    /// `"exact" | "cwd" | "shared"`
    pub attribution: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub matched_tool_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pool_key: Option<String>,
    pub killable: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionTaskItem {
    pub id: String,
    pub worker_id: String,
    /// `"tool_call" | "terminal" | "subagent" | "background"`
    pub kind: String,
    pub name: String,
    pub cmd: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    pub status: String,
    pub elapsed_ms: u64,
    pub stalled: bool,
    pub backgrounded: bool,
    pub cancellable: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub terminal_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub matched_pid: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub matched_process: Option<OsProcessTaskView>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionSubagentTaskView {
    pub id: String,
    pub worker_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pid: Option<u32>,
    pub agent: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    pub task: String,
    pub is_async: bool,
    pub elapsed_ms: u64,
    pub stalled: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionRuntimeTasksView {
    pub session_id: String,
    pub title: String,
    pub cwd: String,
    pub backend: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub acp_profile: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_session_id: Option<String>,
    pub busy: bool,
    pub tasks: Vec<SessionTaskItem>,
    pub subagents: Vec<SessionSubagentTaskView>,
    pub processes: Vec<OsProcessTaskView>,
    pub stalled_count: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkflowTaskView {
    pub run_id: String,
    pub workflow_name: String,
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runner_pid: Option<u32>,
    pub runner_alive: bool,
    pub created_at: String,
    pub updated_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub waiting_prompt: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub waiting_until_unix: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub waiting_session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub linked_sessions: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PluginServiceTaskView {
    pub plugin_id: String,
    pub pid: u32,
    pub port: u16,
    pub manifest_version: String,
    pub uptime_secs: u64,
    pub idle_secs: u64,
    pub active_ws: usize,
    pub rss_kb: u64,
    pub cpu_pct: f32,
    pub child_count: usize,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RuntimeTasksTotals {
    pub active_sessions: usize,
    pub agent_tasks: usize,
    pub processes: usize,
    pub subagents: usize,
    pub workflows: usize,
    pub plugin_services: usize,
    pub stalled: usize,
}

impl RuntimeTasksTotals {
    fn add_assign(&mut self, other: &Self) {
        self.active_sessions += other.active_sessions;
        self.agent_tasks += other.agent_tasks;
        self.processes += other.processes;
        self.subagents += other.subagents;
        self.workflows += other.workflows;
        self.plugin_services += other.plugin_services;
        self.stalled += other.stalled;
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RuntimeTasksSnapshot {
    pub ok: bool,
    pub node_id: String,
    pub os: String,
    pub arch: String,
    pub daemon_pid: u32,
    pub sampled_at_ms: i64,
    pub sessions: Vec<SessionRuntimeTasksView>,
    pub shared_processes: Vec<OsProcessTaskView>,
    pub workflows: Vec<WorkflowTaskView>,
    pub plugin_services: Vec<PluginServiceTaskView>,
    pub totals: RuntimeTasksTotals,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionTasksResponse {
    pub ok: bool,
    pub node_id: String,
    pub session_id: String,
    pub active: bool,
    pub busy: bool,
    pub sampled_at_ms: i64,
    pub tasks: Vec<SessionTaskItem>,
    pub subagents: Vec<SessionSubagentTaskView>,
    pub processes: Vec<OsProcessTaskView>,
    pub shared_processes: Vec<OsProcessTaskView>,
    pub stalled_count: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ClusterNodeTasksEntry {
    pub node_id: String,
    pub is_local: bool,
    pub online: bool,
    pub supported: bool,
    pub os: String,
    pub arch: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub snapshot: Option<RuntimeTasksSnapshot>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ClusterTasksResponse {
    pub ok: bool,
    pub local_node_id: String,
    pub sampled_at_ms: i64,
    pub nodes: Vec<ClusterNodeTasksEntry>,
    pub totals: RuntimeTasksTotals,
}

#[derive(Debug, Deserialize)]
pub(super) struct CancelSessionTaskRequest {
    /// `"tool_call" | "terminal" | "process" | "subagent"`
    kind: String,
    #[serde(default)]
    worker_id: Option<String>,
    #[serde(default)]
    task_id: Option<String>,
    #[serde(default)]
    pid: Option<u32>,
    #[serde(default)]
    force: bool,
}

#[derive(Debug, Deserialize)]
pub(super) struct KillRuntimeTaskRequest {
    /// `"process" | "session_task" | "session" | "plugin_service" | "workflow"`
    target_type: String,
    #[serde(default)]
    pid: Option<u32>,
    #[serde(default)]
    force: bool,
    #[serde(default)]
    session_id: Option<String>,
    #[serde(default)]
    worker_id: Option<String>,
    #[serde(default)]
    task_kind: Option<String>,
    #[serde(default)]
    task_id: Option<String>,
    #[serde(default)]
    plugin_id: Option<String>,
    #[serde(default)]
    run_id: Option<String>,
}

fn now_unix_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn local_node_id(state: &AppState) -> String {
    if let Some(ref hive) = state.hive {
        hive.mesh_shared.topology_snapshot().node_id
    } else {
        "local".to_owned()
    }
}

fn canonical_path_key(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    std::fs::canonicalize(trimmed)
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|_| trimmed.trim_end_matches(['/', '\\']).to_owned())
}

fn session_matches_mux(sess: &EngineSessionRuntimeInfo, mux: &MuxServerProcessInfo) -> bool {
    if let Some(ref acp_sid) = sess.acp_session_id
        && mux.session_ids.iter().any(|id| id == acp_sid)
    {
        return true;
    }
    if sess.acp_profile.as_deref() == Some(mux.profile.as_str()) {
        let mux_cwd = canonical_path_key(&mux.cwd.to_string_lossy());
        let sess_cwd = canonical_path_key(&sess.cwd.to_string_lossy());
        if !mux_cwd.is_empty() && mux_cwd == sess_cwd {
            return true;
        }
    }
    false
}

fn best_cmd_match_in_tasks(
    tree: &DescendantProcessTree,
    tasks: &[SessionTaskItem],
) -> Option<(usize, u32)> {
    let mut best: Option<(usize, u32)> = None;
    for (idx, task) in tasks.iter().enumerate() {
        let mut s = score_cmd_match(&tree.cmdline, &task.cmd);
        if let Some(ref child_cmd) = tree.active_child_cmdline {
            s = s.max(score_cmd_match(child_cmd, &task.cmd));
        }
        if !task.name.is_empty() && task.cmd.trim().is_empty() {
            s = s.max(score_cmd_match(&tree.cmdline, &task.name));
        }
        if s >= 50 && best.is_none_or(|(_, prev)| s > prev) {
            best = Some((idx, s));
        }
    }
    best
}

fn tree_to_proc_view(
    tree: &DescendantProcessTree,
    root_kind: &str,
    attribution: &str,
    matched_tool_id: Option<String>,
    pool_key: Option<String>,
) -> OsProcessTaskView {
    OsProcessTaskView {
        pid: tree.pid,
        ppid: tree.ppid,
        root_pid: tree.root_pid,
        root_kind: root_kind.to_owned(),
        name: tree.name.clone(),
        cmdline: tree.cmdline.clone(),
        active_child_cmdline: tree.active_child_cmdline.clone(),
        cwd: tree.cwd.clone(),
        elapsed_secs: tree.elapsed_secs,
        total_rss_kb: tree.total_rss_kb,
        total_cpu_pct: (tree.total_cpu_pct * 10.0).round() / 10.0,
        state: tree.state.clone(),
        child_count: tree.children.len(),
        stalled: tree.elapsed_secs >= STALLED_PROC_SECS,
        attribution: attribution.to_owned(),
        matched_tool_id,
        pool_key,
        killable: !tree.is_helper,
    }
}

fn collect_protected_and_roots(
    inventory: &EngineRuntimeInventory,
    plugins: &[RunningPluginServiceSnapshot],
) -> (Vec<u32>, HashSet<u32>) {
    let mut protected = HashSet::new();
    protected.insert(inventory.daemon_pid);

    let mut roots = Vec::new();
    let mut root_seen = HashSet::new();
    let mut add_root = |pid: u32| {
        if pid > 1 {
            protected.insert(pid);
            if root_seen.insert(pid) {
                roots.push(pid);
            }
        }
    };

    for mux in &inventory.mux_servers {
        add_root(mux.pid);
    }
    for sess in &inventory.sessions {
        for w in &sess.workers {
            add_root(w.pid);
            if let Some(pid) = w.acp_child_pid {
                add_root(pid);
            }
        }
    }
    for p in plugins {
        if p.pid > 1 {
            protected.insert(p.pid);
        }
    }
    (roots, protected)
}

fn compute_plugin_resource_stats(
    all_procs: &[OsProcessEntry],
    plugin_pid: u32,
    stop_at: &HashSet<u32>,
) -> (u64, f32, usize) {
    let self_entry = all_procs.iter().find(|p| p.pid == plugin_pid);
    let mut rss_kb = self_entry.map(|p| p.rss_kb).unwrap_or(0);
    let mut cpu_pct = self_entry.map(|p| p.cpu_pct).unwrap_or(0.0);
    let child_trees = collect_descendant_trees(all_procs, &[plugin_pid], stop_at);
    let mut child_count = 0usize;
    for tree in child_trees {
        rss_kb = rss_kb.saturating_add(tree.total_rss_kb);
        cpu_pct += tree.total_cpu_pct;
        child_count += 1 + tree.children.len();
    }
    (rss_kb, (cpu_pct * 10.0).round() / 10.0, child_count)
}

fn build_local_runtime_tasks_snapshot(state: &AppState) -> RuntimeTasksSnapshot {
    let sampled_at_ms = now_unix_ms();
    let node_id = local_node_id(state);
    let inventory = state.engine.runtime_inventory();
    let running_plugins = state.plugin_services.list_running();

    let (roots, protected) = collect_protected_and_roots(&inventory, &running_plugins);
    let all_procs = if roots.is_empty() && running_plugins.is_empty() {
        Vec::new()
    } else {
        snapshot_os_processes()
    };

    // Map root PIDs -> ownership metadata.
    let mux_by_pid: HashMap<u32, &MuxServerProcessInfo> =
        inventory.mux_servers.iter().map(|m| (m.pid, m)).collect();
    let mut dedicated_root_owner: HashMap<u32, (usize, &'static str)> = HashMap::new();
    for (s_idx, sess) in inventory.sessions.iter().enumerate() {
        for w in &sess.workers {
            if w.pid > 1 && !mux_by_pid.contains_key(&w.pid) {
                dedicated_root_owner.insert(w.pid, (s_idx, "worker"));
            }
            if let Some(pid) = w.acp_child_pid
                && !mux_by_pid.contains_key(&pid)
            {
                dedicated_root_owner.insert(pid, (s_idx, "acp"));
            }
        }
    }

    // Build initial session task views from engine worker snapshots.
    let mut session_views: Vec<SessionRuntimeTasksView> = inventory
        .sessions
        .iter()
        .map(|sess| {
            let sess_cwd_str = sess.cwd.to_string_lossy().into_owned();
            let mut tasks: Vec<SessionTaskItem> = Vec::new();
            let mut subagents: Vec<SessionSubagentTaskView> = Vec::new();
            let mut seen_task_ids: HashSet<String> = HashSet::new();

            for w in &sess.workers {
                for tool in &w.active_tools {
                    seen_task_ids.insert(tool.id.clone());
                    let kind = if tool.terminal_id.is_some() {
                        "terminal"
                    } else {
                        "tool_call"
                    };
                    tasks.push(SessionTaskItem {
                        id: tool.id.clone(),
                        worker_id: w.worker_id.clone(),
                        kind: kind.to_owned(),
                        name: tool.name.clone(),
                        cmd: tool.cmd.clone(),
                        cwd: Some(sess_cwd_str.clone()),
                        status: if tool.backgrounded {
                            "background".to_owned()
                        } else {
                            "running".to_owned()
                        },
                        elapsed_ms: tool.elapsed_ms,
                        stalled: tool.elapsed_ms >= STALLED_TASK_MS,
                        backgrounded: tool.backgrounded,
                        cancellable: tool.cancellable,
                        terminal_id: tool.terminal_id.clone(),
                        matched_pid: None,
                        matched_process: None,
                    });
                }
                for bg in &w.background_tasks {
                    if let Some(existing) = tasks
                        .iter_mut()
                        .find(|t| t.id == bg.id || t.terminal_id.as_deref() == Some(bg.id.as_str()))
                    {
                        existing.backgrounded = true;
                        existing.cancellable = existing.cancellable || bg.cancellable;
                        if !bg.status.is_empty() {
                            existing.status = bg.status.clone();
                        }
                        if existing.cmd.is_empty() && !bg.cmd.is_empty() {
                            existing.cmd = bg.cmd.clone();
                        }
                        if existing.cwd.is_none() && bg.cwd.is_some() {
                            existing.cwd = bg.cwd.clone();
                        }
                        continue;
                    }
                    if !seen_task_ids.insert(format!("{}:{}", bg.kind, bg.id)) {
                        continue;
                    }
                    tasks.push(SessionTaskItem {
                        id: bg.id.clone(),
                        worker_id: w.worker_id.clone(),
                        kind: bg.kind.clone(),
                        name: if bg.title.is_empty() {
                            bg.kind.clone()
                        } else {
                            bg.title.clone()
                        },
                        cmd: bg.cmd.clone(),
                        cwd: bg.cwd.clone().or_else(|| Some(sess_cwd_str.clone())),
                        status: bg.status.clone(),
                        elapsed_ms: bg.elapsed_ms,
                        stalled: bg.elapsed_ms >= STALLED_TASK_MS,
                        backgrounded: true,
                        cancellable: bg.cancellable,
                        terminal_id: (bg.kind == "terminal").then(|| bg.id.clone()),
                        matched_pid: None,
                        matched_process: None,
                    });
                }
                for sub in &w.active_subagents {
                    subagents.push(SessionSubagentTaskView {
                        id: sub.id.clone(),
                        worker_id: w.worker_id.clone(),
                        pid: sub.pid,
                        agent: sub.agent.clone(),
                        model: (!sub.model.is_empty()).then(|| sub.model.clone()),
                        task: sub.task.clone(),
                        is_async: sub.is_async,
                        elapsed_ms: sub.elapsed_ms,
                        stalled: sub.elapsed_ms >= STALLED_TASK_MS,
                    });
                }
            }

            tasks.sort_by(|a, b| b.elapsed_ms.cmp(&a.elapsed_ms).then(a.id.cmp(&b.id)));
            SessionRuntimeTasksView {
                session_id: sess.session_id.clone(),
                title: sess.title.clone(),
                cwd: sess_cwd_str,
                backend: sess.backend.clone(),
                acp_profile: sess.acp_profile.clone(),
                parent_session_id: sess.parent_session_id.clone(),
                busy: sess.busy,
                tasks,
                subagents,
                processes: Vec::new(),
                stalled_count: 0,
            }
        })
        .collect();

    // Collect and attribute live OS descendant process trees under Anix roots.
    let descendant_trees = if roots.is_empty() {
        Vec::new()
    } else {
        collect_descendant_trees(&all_procs, &roots, &protected)
    };

    let mut shared_processes: Vec<OsProcessTaskView> = Vec::new();
    for tree in &descendant_trees {
        if tree.is_helper {
            continue;
        }
        if let Some(&(s_idx, root_kind)) = dedicated_root_owner.get(&tree.root_pid) {
            let sv = &mut session_views[s_idx];
            let matched = best_cmd_match_in_tasks(tree, &sv.tasks);
            let matched_tool_id = matched.map(|(t_idx, _)| sv.tasks[t_idx].id.clone());
            let proc_view = tree_to_proc_view(tree, root_kind, "exact", matched_tool_id, None);
            if let Some((t_idx, _)) = matched
                && sv.tasks[t_idx].matched_pid.is_none()
            {
                sv.tasks[t_idx].matched_pid = Some(proc_view.pid);
                sv.tasks[t_idx].matched_process = Some(proc_view.clone());
                if proc_view.stalled {
                    sv.tasks[t_idx].stalled = true;
                }
            }
            sv.processes.push(proc_view);
            continue;
        }

        if let Some(mux) = mux_by_pid.get(&tree.root_pid) {
            let candidates: Vec<usize> = inventory
                .sessions
                .iter()
                .enumerate()
                .filter_map(|(i, s)| session_matches_mux(s, mux).then_some(i))
                .collect();

            // 1. Try exact command match across candidate sessions' tracked tasks.
            let mut best_global: Option<(usize, usize, u32)> = None;
            for &s_idx in &candidates {
                if let Some((t_idx, score)) =
                    best_cmd_match_in_tasks(tree, &session_views[s_idx].tasks)
                    && best_global.is_none_or(|(_, _, prev)| score > prev)
                {
                    best_global = Some((s_idx, t_idx, score));
                }
            }
            if let Some((s_idx, t_idx, _)) = best_global {
                let sv = &mut session_views[s_idx];
                let tid = sv.tasks[t_idx].id.clone();
                let proc_view =
                    tree_to_proc_view(tree, "mux", "exact", Some(tid), Some(mux.pool_key.clone()));
                if sv.tasks[t_idx].matched_pid.is_none() {
                    sv.tasks[t_idx].matched_pid = Some(proc_view.pid);
                    sv.tasks[t_idx].matched_process = Some(proc_view.clone());
                    if proc_view.stalled {
                        sv.tasks[t_idx].stalled = true;
                    }
                }
                sv.processes.push(proc_view);
                continue;
            }

            // 2. Unique candidate session on this per-cwd mux pool, or unique busy candidate.
            let owner_idx = if candidates.len() == 1
                && (session_views[candidates[0]].busy
                    || !session_views[candidates[0]].tasks.is_empty())
            {
                Some(candidates[0])
            } else {
                let busy_cands: Vec<usize> = candidates
                    .iter()
                    .copied()
                    .filter(|&i| session_views[i].busy)
                    .collect();
                if busy_cands.len() == 1 {
                    Some(busy_cands[0])
                } else {
                    None
                }
            };

            if let Some(s_idx) = owner_idx {
                let proc_view =
                    tree_to_proc_view(tree, "mux", "cwd", None, Some(mux.pool_key.clone()));
                session_views[s_idx].processes.push(proc_view);
            } else {
                shared_processes.push(tree_to_proc_view(
                    tree,
                    "mux",
                    "shared",
                    None,
                    Some(mux.pool_key.clone()),
                ));
            }
        }
    }

    // Finalize stalled counts and retain only sessions with active work, busy flag, or live children.
    session_views.retain(|sv| {
        sv.busy || !sv.tasks.is_empty() || !sv.subagents.is_empty() || !sv.processes.is_empty()
    });
    for sv in &mut session_views {
        let matched_pids: HashSet<u32> = sv.tasks.iter().filter_map(|t| t.matched_pid).collect();
        let stalled_tasks = sv.tasks.iter().filter(|t| t.stalled).count();
        let stalled_unmatched_procs = sv
            .processes
            .iter()
            .filter(|p| p.stalled && !matched_pids.contains(&p.pid))
            .count();
        let stalled_subs = sv.subagents.iter().filter(|s| s.stalled).count();
        sv.stalled_count = stalled_tasks + stalled_unmatched_procs + stalled_subs;
    }
    session_views.sort_by(|a, b| {
        b.stalled_count
            .cmp(&a.stalled_count)
            .then(b.busy.cmp(&a.busy))
            .then(b.tasks.len().cmp(&a.tasks.len()))
            .then(a.session_id.cmp(&b.session_id))
    });

    // Active workflow runs (Running or Waiting).
    let wf_store = RunStore::open_default();
    let workflows: Vec<WorkflowTaskView> = wf_store
        .list_runs()
        .into_iter()
        .filter(|m| matches!(m.status, RunStatus::Running | RunStatus::Waiting))
        .map(|m| {
            let runner_alive = m.runner_pid.is_some_and(is_pid_alive);
            WorkflowTaskView {
                run_id: m.run_id,
                workflow_name: m.name,
                status: m.status.as_str().to_owned(),
                runner_pid: m.runner_pid,
                runner_alive,
                created_at: m.created_at,
                updated_at: m.updated_at,
                waiting_prompt: m.waiting_ask.map(|a| a.prompt),
                waiting_until_unix: m.waiting_until_unix,
                waiting_session_id: m.waiting_session.map(|ws| ws.session_id),
                linked_sessions: m.linked_sessions,
            }
        })
        .collect();

    // Live managed plugin services with on-demand RSS/CPU from `all_procs`.
    let plugin_services: Vec<PluginServiceTaskView> = running_plugins
        .into_iter()
        .map(|p| {
            let (rss_kb, cpu_pct, child_count) =
                compute_plugin_resource_stats(&all_procs, p.pid, &protected);
            PluginServiceTaskView {
                plugin_id: p.plugin_id,
                pid: p.pid,
                port: p.port,
                manifest_version: p.manifest_version,
                uptime_secs: p.uptime_secs,
                idle_secs: p.idle_secs,
                active_ws: p.active_ws,
                rss_kb,
                cpu_pct,
                child_count,
            }
        })
        .collect();

    let totals = RuntimeTasksTotals {
        active_sessions: session_views.len(),
        agent_tasks: session_views.iter().map(|s| s.tasks.len()).sum(),
        processes: session_views
            .iter()
            .map(|s| s.processes.len())
            .sum::<usize>()
            + shared_processes.len(),
        subagents: session_views.iter().map(|s| s.subagents.len()).sum(),
        workflows: workflows.len(),
        plugin_services: plugin_services.len(),
        stalled: session_views.iter().map(|s| s.stalled_count).sum::<usize>()
            + shared_processes.iter().filter(|p| p.stalled).count(),
    };

    RuntimeTasksSnapshot {
        ok: true,
        node_id,
        os: std::env::consts::OS.to_owned(),
        arch: std::env::consts::ARCH.to_owned(),
        daemon_pid: inventory.daemon_pid,
        sampled_at_ms,
        sessions: session_views,
        shared_processes,
        workflows,
        plugin_services,
        totals,
    }
}

pub(super) async fn api_session_tasks(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(session_id): Path<String>,
    Query(q): Query<TokenQuery>,
) -> Response {
    let principal = match resolve_principal(&state, &headers, q.token.as_deref()) {
        Ok(p) => p,
        Err(resp) => return resp,
    };
    if let Err(resp) = ensure_session_view(&state.engine, &principal, &session_id) {
        return resp;
    }
    let st = state.clone();
    let sid = session_id.clone();
    match tokio::task::spawn_blocking(move || {
        let inventory = st.engine.runtime_inventory();
        let snap = build_local_runtime_tasks_snapshot(&st);
        let session_mux_keys: HashSet<String> = inventory
            .sessions
            .iter()
            .find(|s| s.session_id == sid)
            .map(|sess| {
                inventory
                    .mux_servers
                    .iter()
                    .filter(|m| session_matches_mux(sess, m))
                    .map(|m| m.pool_key.clone())
                    .collect()
            })
            .unwrap_or_default();
        let shared_for_session: Vec<OsProcessTaskView> = snap
            .shared_processes
            .into_iter()
            .filter(|p| {
                p.pool_key
                    .as_ref()
                    .is_some_and(|k| session_mux_keys.contains(k))
            })
            .collect();

        if let Some(sv) = snap.sessions.into_iter().find(|s| s.session_id == sid) {
            let extra_stalled = shared_for_session.iter().filter(|p| p.stalled).count();
            SessionTasksResponse {
                ok: true,
                node_id: snap.node_id,
                session_id: sid,
                active: true,
                busy: sv.busy,
                sampled_at_ms: snap.sampled_at_ms,
                tasks: sv.tasks,
                subagents: sv.subagents,
                processes: sv.processes,
                shared_processes: shared_for_session,
                stalled_count: sv.stalled_count + extra_stalled,
            }
        } else {
            let extra_stalled = shared_for_session.iter().filter(|p| p.stalled).count();
            SessionTasksResponse {
                ok: true,
                node_id: snap.node_id,
                session_id: sid,
                active: !shared_for_session.is_empty(),
                busy: false,
                sampled_at_ms: snap.sampled_at_ms,
                tasks: Vec::new(),
                subagents: Vec::new(),
                processes: Vec::new(),
                shared_processes: shared_for_session,
                stalled_count: extra_stalled,
            }
        }
    })
    .await
    {
        Ok(resp) => Json(resp).into_response(),
        Err(err) => json_err(StatusCode::INTERNAL_SERVER_ERROR, err.to_string()),
    }
}

pub(super) async fn api_session_task_cancel(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(session_id): Path<String>,
    Query(q): Query<TokenQuery>,
    Json(req): Json<CancelSessionTaskRequest>,
) -> Response {
    let principal = match resolve_principal(&state, &headers, q.token.as_deref()) {
        Ok(p) => p,
        Err(resp) => return resp,
    };
    if let Err(resp) = ensure_session_view(&state.engine, &principal, &session_id) {
        return resp;
    }
    if req.kind.trim().eq_ignore_ascii_case("subagent")
        && req.pid.is_some()
        && let Err(resp) = require_admin(&principal, "terminate host OS subagent processes")
    {
        return resp;
    }
    if req.kind.trim().eq_ignore_ascii_case("subagent")
        && let Some(child_sid) = req.task_id.as_deref().map(str::trim).filter(|s| !s.is_empty())
        && let Err(resp) = ensure_session_view(&state.engine, &principal, child_sid)
    {
        return resp;
    }
    let kind = req.kind.trim().to_ascii_lowercase();
    let st = state.clone();
    let sid = session_id.clone();

    let res = tokio::task::spawn_blocking(move || -> Result<serde_json::Value, (StatusCode, String)> {
        match kind.as_str() {
            "tool_call" | "terminal" => {
                let tid = req.task_id.as_deref().map(str::trim).unwrap_or("");
                if tid.is_empty() {
                    return Err((StatusCode::BAD_REQUEST, "missing `task_id`".to_owned()));
                }
                st.engine
                    .cancel_session_acp_task(&sid, req.worker_id.as_deref(), &kind, tid)
                    .map_err(|e| (StatusCode::BAD_REQUEST, e))?;
                Ok(serde_json::json!({
                    "ok": true,
                    "session_id": sid,
                    "kind": kind,
                    "task_id": tid,
                    "dispatched": true,
                }))
            }
            "process" => {
                let pid = req
                    .pid
                    .ok_or_else(|| (StatusCode::BAD_REQUEST, "missing `pid`".to_owned()))?;
                let inventory = st.engine.runtime_inventory();
                let running_plugins = st.plugin_services.list_running();
                let (_, protected) = collect_protected_and_roots(&inventory, &running_plugins);

                let sess = inventory.sessions.iter().find(|s| s.session_id == sid).ok_or_else(
                    || {
                        (
                            StatusCode::NOT_FOUND,
                            format!("session `{sid}` has no live workers"),
                        )
                    },
                )?;
                let mut session_roots: Vec<u32> = Vec::new();
                for w in &sess.workers {
                    if w.pid > 1 {
                        session_roots.push(w.pid);
                    }
                    if let Some(p) = w.acp_child_pid {
                        session_roots.push(p);
                    }
                }
                for mux in &inventory.mux_servers {
                    if session_matches_mux(sess, mux) {
                        session_roots.push(mux.pid);
                    }
                }
                let killed = kill_scoped_descendant(&session_roots, &protected, pid, req.force)
                    .map_err(|e| {
                        let status = if e.contains("refusing") || e.contains("not a managed") {
                            StatusCode::FORBIDDEN
                        } else {
                            StatusCode::BAD_REQUEST
                        };
                        (status, e)
                    })?;
                Ok(serde_json::json!({
                    "ok": true,
                    "session_id": sid,
                    "kind": "process",
                    "result": killed,
                }))
            }
            "subagent" => {
                if let Some(pid) = req.pid {
                    let inventory = st.engine.runtime_inventory();
                    let running_plugins = st.plugin_services.list_running();
                    let (roots, protected) =
                        collect_protected_and_roots(&inventory, &running_plugins);
                    let killed = kill_scoped_descendant(&roots, &protected, pid, req.force)
                        .map_err(|e| (StatusCode::FORBIDDEN, e))?;
                    return Ok(serde_json::json!({
                        "ok": true,
                        "session_id": sid,
                        "kind": "subagent",
                        "result": killed,
                    }));
                }
                let child_sid = req
                    .task_id
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| {
                        (
                            StatusCode::BAD_REQUEST,
                            "missing `task_id` or `pid` for subagent cancel".to_owned(),
                        )
                    })?;
                let _ = st.engine.execute_command(ClientCommand::Interrupt {
                    session_id: child_sid.to_owned(),
                    worker_id: None,
                });
                Ok(serde_json::json!({
                    "ok": true,
                    "session_id": sid,
                    "kind": "subagent",
                    "task_id": child_sid,
                    "cancelled": true,
                }))
            }
            other => Err((
                StatusCode::BAD_REQUEST,
                format!("unsupported cancel kind `{other}` (expected tool_call, terminal, process, subagent)"),
            )),
        }
    })
    .await;

    match res {
        Ok(Ok(val)) => Json(val).into_response(),
        Ok(Err((status, msg))) => json_err(status, msg),
        Err(err) => json_err(StatusCode::INTERNAL_SERVER_ERROR, err.to_string()),
    }
}

pub(super) async fn api_runtime_tasks(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<TokenQuery>,
) -> Response {
    let principal = match resolve_principal(&state, &headers, q.token.as_deref()) {
        Ok(p) => p,
        Err(resp) => return resp,
    };
    if let Err(resp) = require_admin(&principal, "inspect host runtime tasks") {
        return resp;
    }
    let st = state.clone();
    match tokio::task::spawn_blocking(move || build_local_runtime_tasks_snapshot(&st)).await {
        Ok(snap) => Json(snap).into_response(),
        Err(err) => json_err(StatusCode::INTERNAL_SERVER_ERROR, err.to_string()),
    }
}

pub(super) async fn api_runtime_task_kill(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<TokenQuery>,
    Json(req): Json<KillRuntimeTaskRequest>,
) -> Response {
    let principal = match resolve_principal(&state, &headers, q.token.as_deref()) {
        Ok(p) => p,
        Err(resp) => return resp,
    };
    if let Err(resp) = require_admin(&principal, "terminate host runtime tasks") {
        return resp;
    }
    let target_type = req.target_type.trim().to_ascii_lowercase();
    let st = state.clone();

    let res =
        tokio::task::spawn_blocking(move || -> Result<serde_json::Value, (StatusCode, String)> {
            match target_type.as_str() {
                "process" => {
                    let pid = req
                        .pid
                        .ok_or_else(|| (StatusCode::BAD_REQUEST, "missing `pid`".to_owned()))?;
                    let inventory = st.engine.runtime_inventory();
                    let running_plugins = st.plugin_services.list_running();
                    let (roots, protected) =
                        collect_protected_and_roots(&inventory, &running_plugins);
                    let killed = kill_scoped_descendant(&roots, &protected, pid, req.force)
                        .map_err(|e| {
                            let status = if e.contains("refusing") || e.contains("not a managed") {
                                StatusCode::FORBIDDEN
                            } else {
                                StatusCode::BAD_REQUEST
                            };
                            (status, e)
                        })?;
                    Ok(serde_json::json!({
                        "ok": true,
                        "target_type": "process",
                        "result": killed,
                    }))
                }
                "session_task" => {
                    let sid = req
                        .session_id
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .ok_or_else(|| {
                            (StatusCode::BAD_REQUEST, "missing `session_id`".to_owned())
                        })?;
                    let tid = req
                        .task_id
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .ok_or_else(|| (StatusCode::BAD_REQUEST, "missing `task_id`".to_owned()))?;
                    let kind = req.task_kind.as_deref().unwrap_or("tool_call");
                    st.engine
                        .cancel_session_acp_task(sid, req.worker_id.as_deref(), kind, tid)
                        .map_err(|e| (StatusCode::BAD_REQUEST, e))?;
                    Ok(serde_json::json!({
                        "ok": true,
                        "target_type": "session_task",
                        "session_id": sid,
                        "task_id": tid,
                        "dispatched": true,
                    }))
                }
                "session" => {
                    let sid = req
                        .session_id
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .ok_or_else(|| {
                            (StatusCode::BAD_REQUEST, "missing `session_id`".to_owned())
                        })?;
                    let _ = st.engine.execute_command(ClientCommand::Interrupt {
                        session_id: sid.to_owned(),
                        worker_id: req.worker_id.clone(),
                    });
                    Ok(serde_json::json!({
                        "ok": true,
                        "target_type": "session",
                        "session_id": sid,
                        "cancelled": true,
                    }))
                }
                "plugin_service" => {
                    let pid_str = req
                        .plugin_id
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .ok_or_else(|| {
                            (StatusCode::BAD_REQUEST, "missing `plugin_id`".to_owned())
                        })?;
                    st.plugin_services.stop_plugin(pid_str);
                    Ok(serde_json::json!({
                        "ok": true,
                        "target_type": "plugin_service",
                        "plugin_id": pid_str,
                        "stopped": true,
                    }))
                }
                "workflow" => {
                    let raw_id = req
                        .run_id
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .ok_or_else(|| (StatusCode::BAD_REQUEST, "missing `run_id`".to_owned()))?;
                    let store = RunStore::open_default();
                    let meta = store
                        .cancel_run(raw_id, None)
                        .map_err(|e| (StatusCode::NOT_FOUND, e))?;
                    Ok(serde_json::json!({
                        "ok": true,
                        "target_type": "workflow",
                        "run_id": meta.run_id,
                        "status": "cancelled",
                    }))
                }
                other => Err((
                    StatusCode::BAD_REQUEST,
                    format!("unsupported target_type `{other}`"),
                )),
            }
        })
        .await;

    match res {
        Ok(Ok(val)) => Json(val).into_response(),
        Ok(Err((status, msg))) => json_err(status, msg),
        Err(err) => json_err(StatusCode::INTERNAL_SERVER_ERROR, err.to_string()),
    }
}

pub(super) async fn api_cluster_tasks(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<TokenQuery>,
) -> Response {
    let principal = match resolve_principal(&state, &headers, q.token.as_deref()) {
        Ok(p) => p,
        Err(resp) => return resp,
    };
    if let Err(resp) = require_admin(&principal, "inspect cluster runtime tasks") {
        return resp;
    }

    let sampled_at_ms = now_unix_ms();
    let st_local = state.clone();
    let local_snap =
        match tokio::task::spawn_blocking(move || build_local_runtime_tasks_snapshot(&st_local))
            .await
        {
            Ok(s) => s,
            Err(err) => return json_err(StatusCode::INTERNAL_SERVER_ERROR, err.to_string()),
        };

    let local_node_id = local_snap.node_id.clone();
    let mut totals = local_snap.totals.clone();
    let mut nodes: Vec<ClusterNodeTasksEntry> = vec![ClusterNodeTasksEntry {
        node_id: local_snap.node_id.clone(),
        is_local: true,
        online: true,
        supported: true,
        os: local_snap.os.clone(),
        arch: local_snap.arch.clone(),
        error: None,
        snapshot: Some(local_snap),
    }];

    if let Some(ref hive) = state.hive {
        let peers: Vec<_> = online_desktop_peers(hive)
            .into_iter()
            .filter(|p| p.id != local_node_id)
            .collect();

        let hive_cloned = hive.clone();
        let peer_entries: Vec<ClusterNodeTasksEntry> = stream::iter(peers)
            .map(move |peer| {
                let hive_ref = hive_cloned.clone();
                async move {
                    let fallback_os = peer.labels.get("os").cloned().unwrap_or_default();
                    let fallback_arch = peer.labels.get("arch").cloned().unwrap_or_default();
                    match tokio::time::timeout(
                        CLUSTER_TASKS_PEER_TIMEOUT,
                        call_internal_json_on_remote_node(
                            &hive_ref,
                            &peer.id,
                            "GET",
                            "api/runtime/tasks",
                            b"",
                        ),
                    )
                    .await
                    {
                        Ok(Ok(bytes)) => {
                            match serde_json::from_slice::<RuntimeTasksSnapshot>(&bytes) {
                                Ok(mut snap) => {
                                    snap.node_id = peer.id.clone();
                                    ClusterNodeTasksEntry {
                                        node_id: peer.id,
                                        is_local: false,
                                        online: true,
                                        supported: true,
                                        os: if snap.os.is_empty() {
                                            fallback_os
                                        } else {
                                            snap.os.clone()
                                        },
                                        arch: if snap.arch.is_empty() {
                                            fallback_arch
                                        } else {
                                            snap.arch.clone()
                                        },
                                        error: None,
                                        snapshot: Some(snap),
                                    }
                                }
                                Err(err) => ClusterNodeTasksEntry {
                                    node_id: peer.id,
                                    is_local: false,
                                    online: true,
                                    supported: false,
                                    os: fallback_os,
                                    arch: fallback_arch,
                                    error: Some(format!("incompatible response: {err}")),
                                    snapshot: None,
                                },
                            }
                        }
                        Ok(Err(err)) => {
                            let not_supported =
                                err.contains("HTTP 404") || err.contains("HTTP 405");
                            ClusterNodeTasksEntry {
                                node_id: peer.id,
                                is_local: false,
                                online: not_supported,
                                supported: !not_supported,
                                os: fallback_os,
                                arch: fallback_arch,
                                error: Some(if not_supported {
                                    "node runs an older anix-agent without /api/runtime/tasks"
                                        .to_owned()
                                } else {
                                    err
                                }),
                                snapshot: None,
                            }
                        }
                        Err(_) => ClusterNodeTasksEntry {
                            node_id: peer.id,
                            is_local: false,
                            online: false,
                            supported: true,
                            os: fallback_os,
                            arch: fallback_arch,
                            error: Some("timed out querying peer runtime tasks".to_owned()),
                            snapshot: None,
                        },
                    }
                }
            })
            .buffer_unordered(8)
            .collect()
            .await;

        let mut sorted_peers = peer_entries;
        sorted_peers.sort_by(|a, b| b.online.cmp(&a.online).then(a.node_id.cmp(&b.node_id)));
        for entry in sorted_peers {
            if let Some(ref snap) = entry.snapshot {
                totals.add_assign(&snap.totals);
            }
            nodes.push(entry);
        }
    }

    Json(ClusterTasksResponse {
        ok: true,
        local_node_id,
        sampled_at_ms,
        nodes,
        totals,
    })
    .into_response()
}
