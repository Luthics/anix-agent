//! Root Subagent Supervisor embedded in `anix-acp bridge` (and shared with `anix-acp run`).
//!
//! Architecture:
//! - The parent `anix-acp bridge` owns the single root `Supervisor`, a private `0600` Unix
//!   domain control socket (`ANIX_ACP_CTL`), all child processes (both ACP servers and native
//!   Layer 1 `anix`), `git worktree` isolation, budgets, cancellation cascading, and
//!   `subagent_update` trace forwarding.
//! - The injected `anix-acp mcp` child spawned by an ACP server (`agy`, `codex`, `claude`) is a
//!   stateless stdio-MCP <-> UDS thin proxy that forwards `list_agents` / `delegate` / `wait` /
//!   `cancel` to this Supervisor.
//! - Children spawned at `depth + 1 >= max_depth` (MVP `max_depth = 1`) do NOT receive injected
//!   `mcpServers`, preventing recursive loops without wasting tokens.

use std::collections::BTreeMap;
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use acp_codec::{ClientCapabilities, ContentBlock, FsCapabilities};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::bridge::extract_session_options;
use crate::client::{AcpProcess, ApprovalBroker, PermissionPolicy, ensure_parent};
use crate::profiles::{load_profile, resolve_command_on_path};

const DEFAULT_WAIT_S: u64 = 45;
const MAX_WAIT_S: u64 = 120;
const DEFAULT_CHILD_TIMEOUT_S: u64 = 300;
const SUMMARY_MAX_CHARS: usize = 6000;

/// Workspace isolation mode for delegated subagents.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum WorkspaceMode {
    /// Read-only inspection in parent workspace (writes denied by ACP policy + post-run audit).
    #[default]
    ReadOnly,
    /// Dedicated `git worktree` branch (never auto-merged; parent/user decides).
    Worktree,
}

impl WorkspaceMode {
    pub fn parse_str(raw: &str) -> Result<Self, String> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "" | "readonly" | "read-only" | "read_only" => Ok(Self::ReadOnly),
            "worktree" | "wt" => Ok(Self::Worktree),
            other => Err(format!(
                "invalid workspace `{other}` (expected `readonly` or `worktree`)"
            )),
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ReadOnly => "readonly",
            Self::Worktree => "worktree",
        }
    }
}

/// Request payload for `delegate` (used by both MCP thin proxy and `anix-acp run`).
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct DelegateRequest {
    pub profile: String,
    pub task: String,
    #[serde(default)]
    pub workspace: Option<String>,
    #[serde(default)]
    pub policy: Option<String>,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub effort: Option<String>,
    #[serde(default)]
    pub context_files: Vec<String>,
    #[serde(default)]
    pub wait_s: Option<u64>,
    #[serde(default)]
    pub timeout_s: Option<u64>,
}

/// Discovery entry returned by `list_agents`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentEntry {
    pub profile: String,
    pub kind: String,
    pub command: String,
    pub installed: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resolved_path: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    pub models: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub install_hint: Option<String>,
}

/// Request payload for `send` (multi-turn follow-up on an existing delegated subagent).
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct SendRequest {
    pub id: String,
    pub message: String,
    #[serde(default)]
    pub wait_s: Option<u64>,
    #[serde(default)]
    pub timeout_s: Option<u64>,
}

/// Public snapshot of a delegated child returned by `delegate` / `send` / `wait` / `cancel`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChildSnapshot {
    pub id: String,
    pub profile: String,
    pub workspace: String,
    pub status: String,
    pub turns: usize,
    pub resumable: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub diffstat: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub worktree_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    pub log_path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub usage: Option<Value>,
}

/// Discover all built-in ACP profiles + native Layer 1 `anix` on this machine.
pub fn discover_agents() -> Vec<AgentEntry> {
    let mut entries = Vec::new();

    for name in ["agy", "codex", "claude", "gemini", "dsh"] {
        if let Ok(p) = load_profile(name) {
            let resolved = resolve_command_on_path(&p.command);
            entries.push(AgentEntry {
                profile: p.name,
                kind: "acp".to_owned(),
                command: p.command,
                installed: resolved.is_some(),
                resolved_path: resolved.map(|r| r.display().to_string()),
                models: Vec::new(),
                install_hint: p.install_hint,
            });
        }
    }

    let anix_resolved = resolve_anix_binary();
    let anix_models = anix_resolved
        .as_deref()
        .map(query_anix_offline_models)
        .unwrap_or_default();
    entries.push(AgentEntry {
        profile: "anix".to_owned(),
        kind: "anix-native".to_owned(),
        command: "anix".to_owned(),
        installed: anix_resolved.is_some(),
        resolved_path: anix_resolved.map(|r| r.display().to_string()),
        models: anix_models,
        install_hint: Some("Install Layer 1 `anix` into ~/.local/bin/anix or $PATH".to_owned()),
    });

    entries
}

fn resolve_anix_binary() -> Option<PathBuf> {
    workbench_proto::resolve_anix_bin(None).ok()
}

fn resolve_anix_agent_binary() -> Option<PathBuf> {
    workbench_proto::resolve_anix_agent_bin()
}

fn query_anix_offline_models(anix_bin: &Path) -> Vec<String> {
    let Ok(out) = Command::new(anix_bin)
        .args(["models", "--json", "--offline"])
        .stdin(Stdio::null())
        .output()
    else {
        return Vec::new();
    };
    if !out.status.success() {
        return Vec::new();
    }
    let Ok(v) = serde_json::from_slice::<Value>(&out.stdout) else {
        return Vec::new();
    };
    let mut models = Vec::new();
    if let Some(providers) = v.get("providers").and_then(Value::as_array) {
        for p in providers {
            let pname = p.get("name").and_then(Value::as_str).unwrap_or("");
            if let Some(ms) = p.get("models").and_then(Value::as_array) {
                for m in ms {
                    if let Some(mid) = m.as_str() {
                        if pname.is_empty() {
                            models.push(mid.to_owned());
                        } else {
                            models.push(format!("{pname}/{mid}"));
                        }
                    }
                }
            }
        }
    }
    models
}

/// Callback invoked by the Supervisor to emit `subagent_update` trace payloads to the parent bridge.
pub type SubagentTraceHook = Arc<dyn Fn(Value) + Send + Sync>;

/// Configuration for the root `Supervisor` hosted inside `anix-acp bridge`.
pub struct SupervisorConfig {
    pub root_worker_id: String,
    pub cwd: PathBuf,
    pub approve_ipc: Option<PathBuf>,
    pub depth: usize,
    pub max_depth: usize,
    pub max_concurrency: usize,
    pub max_spawns: usize,
    pub on_trace: Option<SubagentTraceHook>,
}

impl std::fmt::Debug for SupervisorConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SupervisorConfig")
            .field("root_worker_id", &self.root_worker_id)
            .field("cwd", &self.cwd)
            .field("depth", &self.depth)
            .field("max_depth", &self.max_depth)
            .finish()
    }
}

struct ManagedChild {
    snapshot: ChildSnapshot,
    profile: String,
    workspace: WorkspaceMode,
    policy: Option<String>,
    exec_cwd: PathBuf,
    run_dir: PathBuf,
    log_path: PathBuf,
    requested_model: Option<String>,
    requested_effort: Option<String>,
    acp_session_id: Option<String>,
    wal_path: Option<PathBuf>,
    cancel_flag: Arc<AtomicBool>,
    child_pid: Arc<Mutex<Option<u32>>>,
    finished: bool,
}

struct SupervisorState {
    children: BTreeMap<String, ManagedChild>,
    next_seq: usize,
    turn_spawned: usize,
}

/// Live Supervisor + private Unix domain control socket owned by `anix-acp bridge`.
pub struct Supervisor {
    cfg: SupervisorConfig,
    state: Arc<(Mutex<SupervisorState>, Condvar)>,
    ctl_sock_path: PathBuf,
    shutdown: Arc<AtomicBool>,
    runs_dir: PathBuf,
}

impl std::fmt::Debug for Supervisor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Supervisor")
            .field("ctl_sock_path", &self.ctl_sock_path)
            .field("depth", &self.cfg.depth)
            .finish()
    }
}

impl Supervisor {
    /// Start the Supervisor and bind its private `0600` UDS control socket.
    #[cfg(unix)]
    pub fn start(cfg: SupervisorConfig) -> Result<Arc<Self>, String> {
        use std::os::unix::fs::PermissionsExt;
        use std::os::unix::net::UnixListener;

        let short = &Uuid::new_v4().simple().to_string()[..8];
        let ctl_sock_path =
            PathBuf::from(format!("/tmp/anix-ctl-{}-{short}.sock", std::process::id()));
        let _ = fs::remove_file(&ctl_sock_path);

        let listener = UnixListener::bind(&ctl_sock_path).map_err(|e| {
            format!(
                "failed binding supervisor UDS `{}`: {e}",
                ctl_sock_path.display()
            )
        })?;
        let _ = fs::set_permissions(&ctl_sock_path, fs::Permissions::from_mode(0o600));
        listener
            .set_nonblocking(true)
            .map_err(|e| format!("failed configuring supervisor UDS nonblocking: {e}"))?;

        let runs_dir =
            std::env::temp_dir().join(format!("anix-acp-runs-{}-{short}", std::process::id()));
        let _ = fs::create_dir_all(&runs_dir);

        let sup = Arc::new(Self {
            cfg,
            state: Arc::new((
                Mutex::new(SupervisorState {
                    children: BTreeMap::new(),
                    next_seq: 1,
                    turn_spawned: 0,
                }),
                Condvar::new(),
            )),
            ctl_sock_path,
            shutdown: Arc::new(AtomicBool::new(false)),
            runs_dir,
        });

        let sup_srv = Arc::clone(&sup);
        thread::spawn(move || {
            while !sup_srv.shutdown.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let sup_conn = Arc::clone(&sup_srv);
                        thread::spawn(move || sup_conn.handle_uds_client(stream));
                    }
                    Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(20));
                    }
                    Err(_) => break,
                }
            }
        });

        Ok(sup)
    }

    #[cfg(not(unix))]
    pub fn start(cfg: SupervisorConfig) -> Result<Arc<Self>, String> {
        use std::net::TcpListener;

        let short = &Uuid::new_v4().simple().to_string()[..8];
        let ctl_sock_path =
            std::env::temp_dir().join(format!("anix-ctl-{}-{short}.sock", std::process::id()));
        let _ = fs::remove_file(&ctl_sock_path);

        let listener = TcpListener::bind(("127.0.0.1", 0))
            .map_err(|e| format!("failed binding supervisor loopback socket: {e}"))?;
        let addr = listener
            .local_addr()
            .map_err(|e| format!("failed querying supervisor loopback addr: {e}"))?;
        listener
            .set_nonblocking(true)
            .map_err(|e| format!("failed configuring supervisor socket nonblocking: {e}"))?;

        let token = Uuid::new_v4().simple().to_string();
        fs::write(&ctl_sock_path, format!("{addr} {token}\n")).map_err(|e| {
            format!(
                "failed writing supervisor descriptor `{}`: {e}",
                ctl_sock_path.display()
            )
        })?;

        let runs_dir =
            std::env::temp_dir().join(format!("anix-acp-runs-{}-{short}", std::process::id()));
        let _ = fs::create_dir_all(&runs_dir);

        let sup = Arc::new(Self {
            cfg,
            state: Arc::new((
                Mutex::new(SupervisorState {
                    children: BTreeMap::new(),
                    next_seq: 1,
                    turn_spawned: 0,
                }),
                Condvar::new(),
            )),
            ctl_sock_path,
            shutdown: Arc::new(AtomicBool::new(false)),
            runs_dir,
        });

        let sup_srv = Arc::clone(&sup);
        let expected_tok = Arc::new(token);
        thread::spawn(move || {
            while !sup_srv.shutdown.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_nodelay(true);
                        let sup_conn = Arc::clone(&sup_srv);
                        let tok = Arc::clone(&expected_tok);
                        thread::spawn(move || {
                            if verify_loopback_ctl_auth(&mut stream, &tok) {
                                sup_conn.handle_ctl_client(stream);
                            }
                        });
                    }
                    Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(20));
                    }
                    Err(_) => break,
                }
            }
        });

        Ok(sup)
    }

    pub fn ctl_socket_path(&self) -> &Path {
        &self.ctl_sock_path
    }

    /// Reset per-turn delegation spawn budget at the start of a new user turn.
    pub fn reset_turn_budget(&self) {
        let mut guard = self.state.0.lock().unwrap_or_else(|e| e.into_inner());
        guard.turn_spawned = 0;
    }

    #[cfg(unix)]
    fn handle_uds_client(self: &Arc<Self>, stream: std::os::unix::net::UnixStream) {
        self.handle_ctl_client(stream);
    }

    fn handle_ctl_client<S>(self: &Arc<Self>, stream: S)
    where
        S: std::io::Read + std::io::Write + CloneStream,
    {
        let Ok(cloned) = stream.try_clone_stream() else {
            return;
        };
        let mut reader = BufReader::new(cloned);
        let mut writer = stream;
        let mut line = String::new();
        loop {
            line.clear();
            match reader.read_line(&mut line) {
                Ok(0) | Err(_) => break,
                Ok(_) => {
                    let trimmed = line.trim();
                    if trimmed.is_empty() {
                        continue;
                    }
                    let resp = match serde_json::from_str::<Value>(trimmed) {
                        Ok(req) => self.dispatch_ctl_request(&req),
                        Err(e) => {
                            json!({ "ok": false, "error": format!("invalid request JSON: {e}") })
                        }
                    };
                    if let Ok(encoded) = serde_json::to_string(&resp)
                        && writer
                            .write_all(format!("{encoded}\n").as_bytes())
                            .and_then(|_| writer.flush())
                            .is_err()
                    {
                        break;
                    }
                }
            }
        }
    }

    fn dispatch_ctl_request(self: &Arc<Self>, req: &Value) -> Value {
        let op = req.get("op").and_then(Value::as_str).unwrap_or("");
        let params = req.get("params").cloned().unwrap_or_else(|| json!({}));
        match op {
            "list_agents" => {
                let (active, spawned, existing_children) = {
                    let guard = self.state.0.lock().unwrap_or_else(|e| e.into_inner());
                    let active = guard.children.values().filter(|c| !c.finished).count();
                    let list: Vec<Value> = guard
                        .children
                        .values()
                        .map(|c| {
                            json!({
                                "id": c.snapshot.id,
                                "profile": c.snapshot.profile,
                                "workspace": c.snapshot.workspace,
                                "status": c.snapshot.status,
                                "turns": c.snapshot.turns,
                                "resumable": c.snapshot.resumable,
                                "model": c.snapshot.model,
                            })
                        })
                        .collect();
                    (active, guard.turn_spawned, list)
                };
                let remaining = if self.cfg.max_spawns == 0 {
                    Value::Null
                } else {
                    json!(self.cfg.max_spawns.saturating_sub(spawned))
                };
                json!({
                    "ok": true,
                    "result": {
                        "agents": discover_agents(),
                        "depth": self.cfg.depth,
                        "max_depth": self.cfg.max_depth,
                        "active_children": active,
                        "max_concurrency": self.cfg.max_concurrency,
                        "remaining_spawns_this_turn": remaining,
                        "workspace_modes": ["readonly", "worktree"],
                        "sessions": existing_children,
                    }
                })
            }
            "delegate" => match serde_json::from_value::<DelegateRequest>(params) {
                Ok(dreq) => match self.delegate(dreq) {
                    Ok(snap) => json!({ "ok": true, "result": snap }),
                    Err(err) => json!({ "ok": false, "error": err }),
                },
                Err(err) => {
                    json!({ "ok": false, "error": format!("invalid delegate params: {err}") })
                }
            },
            "send" => match serde_json::from_value::<SendRequest>(params) {
                Ok(sreq) => match self.send_follow_up(sreq) {
                    Ok(snap) => json!({ "ok": true, "result": snap }),
                    Err(err) => json!({ "ok": false, "error": err }),
                },
                Err(err) => {
                    json!({ "ok": false, "error": format!("invalid send params: {err}") })
                }
            },
            "wait" => {
                let ids: Vec<String> = params
                    .get("ids")
                    .and_then(Value::as_array)
                    .map(|arr| {
                        arr.iter()
                            .filter_map(|v| v.as_str().map(ToOwned::to_owned))
                            .collect()
                    })
                    .unwrap_or_default();
                let timeout_s = params
                    .get("timeout_s")
                    .and_then(Value::as_u64)
                    .unwrap_or(DEFAULT_WAIT_S)
                    .clamp(1, MAX_WAIT_S);
                let snaps = self.wait_for(&ids, Duration::from_secs(timeout_s));
                json!({ "ok": true, "result": { "children": snaps } })
            }
            "cancel" => {
                let id = params.get("id").and_then(Value::as_str).unwrap_or("");
                match self.cancel_child(id) {
                    Ok(snap) => json!({ "ok": true, "result": snap }),
                    Err(err) => json!({ "ok": false, "error": err }),
                }
            }
            other => json!({ "ok": false, "error": format!("unknown supervisor op `{other}`") }),
        }
    }

    /// Spawn a delegated heterogeneous child (ACP or native `anix`) and wait up to `wait_s`.
    pub fn delegate(self: &Arc<Self>, req: DelegateRequest) -> Result<ChildSnapshot, String> {
        if self.cfg.depth >= self.cfg.max_depth {
            return Err(format!(
                "delegation depth limit reached (depth={}, max_depth={})",
                self.cfg.depth, self.cfg.max_depth
            ));
        }
        let profile = req.profile.trim().to_owned();
        if profile.is_empty() {
            return Err("`profile` is required (e.g. `codex`, `agy`, `claude`, `anix`)".to_owned());
        }
        if req.task.trim().is_empty() {
            return Err("`task` must not be empty".to_owned());
        }
        let workspace = WorkspaceMode::parse_str(req.workspace.as_deref().unwrap_or("readonly"))?;
        let wait_s = req.wait_s.unwrap_or(DEFAULT_WAIT_S).clamp(1, MAX_WAIT_S);
        let timeout_s = req
            .timeout_s
            .unwrap_or(DEFAULT_CHILD_TIMEOUT_S)
            .clamp(15, 900);

        // Pre-flight check that the requested backend binary exists on $PATH.
        if profile.eq_ignore_ascii_case("anix") {
            if resolve_anix_binary().is_none() {
                return Err(
                    "Layer 1 `anix` binary not found on $PATH or ~/.local/bin/anix".to_owned(),
                );
            }
        } else {
            let p = load_profile(&profile)?;
            if resolve_command_on_path(&p.command).is_none() {
                let hint = p
                    .install_hint
                    .map(|h| format!(" Install: {h}"))
                    .unwrap_or_default();
                return Err(format!(
                    "ACP server `{}` for profile `{}` is not installed on $PATH.{hint}",
                    p.command, p.name
                ));
            }
        }

        // Enforce concurrency & spawn limits and allocate child ID (`w0.1`, `w0.2`, ...).
        let (child_id, run_dir, log_path) = {
            let mut guard = self.state.0.lock().unwrap_or_else(|e| e.into_inner());
            let active = guard.children.values().filter(|c| !c.finished).count();
            if active >= self.cfg.max_concurrency {
                return Err(format!(
                    "max concurrent subagents reached ({active}/{}); wait for or cancel an active subagent first",
                    self.cfg.max_concurrency
                ));
            }
            if self.cfg.max_spawns > 0 && guard.turn_spawned >= self.cfg.max_spawns {
                return Err(format!(
                    "max subagent spawns for this turn reached ({}/{})",
                    guard.turn_spawned, self.cfg.max_spawns
                ));
            }
            let seq = guard.next_seq;
            guard.next_seq += 1;
            guard.turn_spawned += 1;
            let cid = format!("{}.{seq}", self.cfg.root_worker_id);
            let run_dir = self.runs_dir.join(&cid);
            let _ = fs::create_dir_all(&run_dir);
            let log_path = run_dir.join("output.md");
            (cid, run_dir, log_path)
        };

        // Prepare workspace (`readonly` uses parent cwd; `worktree` creates an isolated git worktree).
        let (exec_cwd, worktree_path, branch) = match workspace {
            WorkspaceMode::ReadOnly => (self.cfg.cwd.clone(), None, None),
            WorkspaceMode::Worktree => {
                let wt_dir = run_dir.join("worktree");
                let branch_name = format!(
                    "anix/{}-{}",
                    child_id.replace('.', "-"),
                    &Uuid::new_v4().simple().to_string()[..6]
                );
                create_git_worktree(&self.cfg.cwd, &wt_dir, &branch_name)?;
                (
                    wt_dir.clone(),
                    Some(wt_dir.display().to_string()),
                    Some(branch_name),
                )
            }
        };

        let wal_path = profile
            .eq_ignore_ascii_case("anix")
            .then(|| run_dir.join("child.wal.jsonl"));
        let cancel_flag = Arc::new(AtomicBool::new(false));
        let child_pid = Arc::new(Mutex::new(None));
        let initial_snap = ChildSnapshot {
            id: child_id.clone(),
            profile: profile.clone(),
            workspace: workspace.as_str().to_owned(),
            status: "running".to_owned(),
            turns: 1,
            resumable: wal_path.is_some(),
            session_id: None,
            model: req.model.clone(),
            summary: None,
            error: None,
            diffstat: None,
            worktree_path: worktree_path.clone(),
            branch: branch.clone(),
            log_path: log_path.display().to_string(),
            usage: None,
        };

        {
            let mut guard = self.state.0.lock().unwrap_or_else(|e| e.into_inner());
            guard.children.insert(
                child_id.clone(),
                ManagedChild {
                    snapshot: initial_snap,
                    profile: profile.clone(),
                    workspace,
                    policy: req.policy.clone(),
                    exec_cwd: exec_cwd.clone(),
                    run_dir: run_dir.clone(),
                    log_path: log_path.clone(),
                    requested_model: req.model.clone(),
                    requested_effort: req.effort.clone(),
                    acp_session_id: None,
                    wal_path: wal_path.clone(),
                    cancel_flag: Arc::clone(&cancel_flag),
                    child_pid: Arc::clone(&child_pid),
                    finished: false,
                },
            );
        }

        self.spawn_child_turn(
            child_id.clone(),
            profile,
            req.task,
            req.context_files,
            workspace,
            req.policy,
            exec_cwd,
            run_dir,
            log_path,
            req.model,
            req.effort,
            None,
            wal_path,
            false,
            1,
            Duration::from_secs(timeout_s),
            cancel_flag,
            child_pid,
        );

        // Hybrid wait: block up to `wait_s`; return immediately once done, or return running handle.
        let snaps = self.wait_for(std::slice::from_ref(&child_id), Duration::from_secs(wait_s));
        snaps
            .into_iter()
            .next()
            .ok_or_else(|| format!("internal error: child `{child_id}` missing from supervisor"))
    }

    /// Continue an existing delegated subagent's conversation (`session/load` for ACP or persistent
    /// Tree WAL for native `anix`), reusing its workspace/worktree.
    pub fn send_follow_up(self: &Arc<Self>, req: SendRequest) -> Result<ChildSnapshot, String> {
        let id = req.id.trim().to_owned();
        if id.is_empty() {
            return Err("`id` is required (e.g. `main.1`)".to_owned());
        }
        if req.message.trim().is_empty() {
            return Err("`message` must not be empty".to_owned());
        }
        let wait_s = req.wait_s.unwrap_or(DEFAULT_WAIT_S).clamp(1, MAX_WAIT_S);
        let timeout_s = req
            .timeout_s
            .unwrap_or(DEFAULT_CHILD_TIMEOUT_S)
            .clamp(15, 900);

        let (
            profile,
            workspace,
            policy,
            exec_cwd,
            run_dir,
            log_path,
            model,
            effort,
            resume_sid,
            wal_path,
            next_turn,
            cancel_flag,
            child_pid,
        ) = {
            let mut guard = self.state.0.lock().unwrap_or_else(|e| e.into_inner());
            let active = guard.children.values().filter(|c| !c.finished).count();
            if active >= self.cfg.max_concurrency {
                return Err(format!(
                    "max concurrent subagents reached ({active}/{}); wait for an active subagent first",
                    self.cfg.max_concurrency
                ));
            }
            let entry = guard
                .children
                .get_mut(&id)
                .ok_or_else(|| format!("unknown subagent id `{id}`"))?;
            if !entry.finished {
                return Err(format!(
                    "subagent `{id}` is still running; call `wait` before sending a follow-up"
                ));
            }
            let is_native = entry.profile.eq_ignore_ascii_case("anix");
            if !is_native && entry.acp_session_id.is_none() {
                return Err(format!(
                    "subagent `{id}` (`{}`) does not have a resumable ACP session_id",
                    entry.profile
                ));
            }
            entry.cancel_flag.store(false, Ordering::SeqCst);
            entry.finished = false;
            entry.snapshot.status = "running".to_owned();
            entry.snapshot.error = None;
            entry.snapshot.turns = entry.snapshot.turns.saturating_add(1);
            let next_turn = entry.snapshot.turns;
            (
                entry.profile.clone(),
                entry.workspace,
                entry.policy.clone(),
                entry.exec_cwd.clone(),
                entry.run_dir.clone(),
                entry.log_path.clone(),
                entry.requested_model.clone(),
                entry.requested_effort.clone(),
                entry.acp_session_id.clone(),
                entry.wal_path.clone(),
                next_turn,
                Arc::clone(&entry.cancel_flag),
                Arc::clone(&entry.child_pid),
            )
        };

        self.spawn_child_turn(
            id.clone(),
            profile,
            req.message,
            Vec::new(),
            workspace,
            policy,
            exec_cwd,
            run_dir,
            log_path,
            model,
            effort,
            resume_sid,
            wal_path,
            true,
            next_turn,
            Duration::from_secs(timeout_s),
            cancel_flag,
            child_pid,
        );

        let snaps = self.wait_for(std::slice::from_ref(&id), Duration::from_secs(wait_s));
        snaps
            .into_iter()
            .next()
            .ok_or_else(|| format!("internal error: child `{id}` missing from supervisor"))
    }

    #[allow(clippy::too_many_arguments)]
    fn spawn_child_turn(
        self: &Arc<Self>,
        child_id: String,
        profile: String,
        task: String,
        context_files: Vec<String>,
        workspace: WorkspaceMode,
        policy: Option<String>,
        exec_cwd: PathBuf,
        run_dir: PathBuf,
        log_path: PathBuf,
        model: Option<String>,
        effort: Option<String>,
        resume_session_id: Option<String>,
        wal_path: Option<PathBuf>,
        is_follow_up: bool,
        turn_no: usize,
        timeout: Duration,
        cancel_flag: Arc<AtomicBool>,
        child_pid: Arc<Mutex<Option<u32>>>,
    ) {
        self.emit_subagent_trace(json!({
            "id": child_id,
            "status": "started",
            "child_agent": format!("{profile} ({}, t{turn_no})", workspace.as_str()),
            "model": model.as_deref().unwrap_or(&profile),
            "task": truncate_one_line(&task, 120),
            "is_async": true,
        }));

        let sup_bg = Arc::clone(self);
        let approve_ipc_bg = self.cfg.approve_ipc.clone();
        let depth_bg = self.cfg.depth + 1;

        thread::spawn(move || {
            let outcome = execute_child_task(ChildExecParams {
                child_id: &child_id,
                profile: &profile,
                task: &task,
                context_files: &context_files,
                workspace,
                policy: policy.as_deref(),
                cwd: &exec_cwd,
                run_dir: &run_dir,
                model: model.as_deref(),
                effort: effort.as_deref(),
                resume_session_id: resume_session_id.as_deref(),
                wal_path: wal_path.as_deref(),
                is_follow_up,
                approve_ipc: approve_ipc_bg.as_deref(),
                timeout,
                depth: depth_bg,
                cancel_flag: &cancel_flag,
                child_pid: &child_pid,
            });

            let diffstat = if workspace == WorkspaceMode::Worktree {
                git_diffstat(&exec_cwd)
            } else {
                None
            };

            let (status, out_model, out_sid, resumable, summary, error, usage, exit_code) =
                match outcome {
                    Ok(res) => {
                        let _ = ensure_parent(&log_path);
                        let _ = append_turn_log(&log_path, turn_no, &task, &res.full_text);
                        let truncated = truncate_chars(&res.full_text, SUMMARY_MAX_CHARS);
                        let st = if cancel_flag.load(Ordering::Acquire) {
                            "cancelled"
                        } else {
                            "done"
                        };
                        (
                            st.to_owned(),
                            Some(res.model),
                            res.session_id,
                            res.resumable,
                            Some(truncated),
                            None,
                            res.usage,
                            0,
                        )
                    }
                    Err(err) => {
                        let _ = ensure_parent(&log_path);
                        let _ =
                            append_turn_log(&log_path, turn_no, &task, &format!("ERROR: {err}"));
                        let st = if cancel_flag.load(Ordering::Acquire) {
                            "cancelled"
                        } else {
                            "failed"
                        };
                        (
                            st.to_owned(),
                            model.clone(),
                            resume_session_id.clone(),
                            resume_session_id.is_some() || wal_path.is_some(),
                            None,
                            Some(err),
                            None,
                            1,
                        )
                    }
                };

            let final_model = out_model.clone().unwrap_or_else(|| profile.clone());
            {
                let mut guard = sup_bg.state.0.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(entry) = guard.children.get_mut(&child_id) {
                    entry.snapshot.status = status;
                    entry.snapshot.model = out_model;
                    if out_sid.is_some() {
                        entry.acp_session_id = out_sid.clone();
                        entry.snapshot.session_id = out_sid;
                    }
                    entry.snapshot.resumable = resumable;
                    entry.snapshot.summary = summary;
                    entry.snapshot.error = error;
                    entry.snapshot.diffstat = diffstat;
                    entry.snapshot.usage = usage;
                    entry.finished = true;
                }
                sup_bg.state.1.notify_all();
            }

            sup_bg.emit_subagent_trace(json!({
                "id": child_id,
                "status": "finished",
                "child_agent": format!("{profile} ({}, t{turn_no})", workspace.as_str()),
                "model": final_model,
                "task": truncate_one_line(&task, 120),
                "is_async": true,
                "exit_code": exit_code,
            }));
        });
    }

    /// Wait until any child in `ids` finishes (or `ids` is empty -> any active child), up to `timeout`.
    pub fn wait_for(&self, ids: &[String], timeout: Duration) -> Vec<ChildSnapshot> {
        let deadline = Instant::now() + timeout;
        let mut guard = self.state.0.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            let target_ids: Vec<String> = if ids.is_empty() {
                guard.children.keys().cloned().collect()
            } else {
                ids.to_vec()
            };

            let any_done = target_ids
                .iter()
                .any(|id| guard.children.get(id).is_some_and(|c| c.finished));
            let any_known_running = target_ids
                .iter()
                .any(|id| guard.children.get(id).is_some_and(|c| !c.finished));

            if any_done || !any_known_running {
                return target_ids
                    .iter()
                    .filter_map(|id| guard.children.get(id).map(|c| c.snapshot.clone()))
                    .collect();
            }

            let now = Instant::now();
            if now >= deadline {
                return target_ids
                    .iter()
                    .filter_map(|id| guard.children.get(id).map(|c| c.snapshot.clone()))
                    .collect();
            }
            let wait = deadline.saturating_duration_since(now);
            let (g, _) = self
                .state
                .1
                .wait_timeout(guard, wait)
                .unwrap_or_else(|e| e.into_inner());
            guard = g;
        }
    }

    /// Cancel a single delegated child cleanly.
    pub fn cancel_child(&self, id: &str) -> Result<ChildSnapshot, String> {
        let guard = self.state.0.lock().unwrap_or_else(|e| e.into_inner());
        let child = guard
            .children
            .get(id)
            .ok_or_else(|| format!("unknown subagent id `{id}`"))?;
        child.cancel_flag.store(true, Ordering::SeqCst);
        if let Some(pid) = *child.child_pid.lock().unwrap_or_else(|e| e.into_inner()) {
            signal_process_term(pid);
        }
        let mut snap = child.snapshot.clone();
        if !child.finished {
            snap.status = "cancelling".to_owned();
        }
        Ok(snap)
    }

    /// Cancel all running delegated children (called on parent `SIGINT` or bridge shutdown).
    pub fn cancel_all(&self) {
        let guard = self.state.0.lock().unwrap_or_else(|e| e.into_inner());
        for child in guard.children.values() {
            if !child.finished {
                child.cancel_flag.store(true, Ordering::SeqCst);
                if let Some(pid) = *child.child_pid.lock().unwrap_or_else(|e| e.into_inner()) {
                    signal_process_term(pid);
                }
            }
        }
    }

    pub fn shutdown(&self) {
        self.shutdown.store(true, Ordering::SeqCst);
        self.cancel_all();
        let _ = fs::remove_file(&self.ctl_sock_path);
        let has_worktree = self
            .state
            .0
            .lock()
            .map(|g| {
                g.children
                    .values()
                    .any(|c| c.workspace == WorkspaceMode::Worktree)
            })
            .unwrap_or(false);
        if !has_worktree {
            let _ = fs::remove_dir_all(&self.runs_dir);
        }
    }

    fn emit_subagent_trace(&self, payload: Value) {
        if let Some(ref hook) = self.cfg.on_trace {
            hook(payload);
        }
    }
}

impl Drop for Supervisor {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// Standalone synchronous execution entry point backing `anix-acp run` (reuses the exact same
/// child execution & workspace isolation logic as the bridge Supervisor).
pub fn run_once(
    req: DelegateRequest,
    cwd: &Path,
    approve_ipc: Option<&Path>,
) -> Result<ChildSnapshot, String> {
    static NEXT_RUN: AtomicUsize = AtomicUsize::new(1);
    let seq = NEXT_RUN.fetch_add(1, Ordering::Relaxed);
    let child_id = format!("run-{}-{seq}", &Uuid::new_v4().simple().to_string()[..6]);
    let workspace = WorkspaceMode::parse_str(req.workspace.as_deref().unwrap_or("readonly"))?;
    let timeout_s = req
        .timeout_s
        .unwrap_or(DEFAULT_CHILD_TIMEOUT_S)
        .clamp(15, 900);

    let run_dir = std::env::temp_dir().join("anix-acp-run").join(&child_id);
    fs::create_dir_all(&run_dir)
        .map_err(|e| format!("failed creating run dir `{}`: {e}", run_dir.display()))?;
    let log_path = run_dir.join("output.md");

    let (exec_cwd, worktree_path, branch) = match workspace {
        WorkspaceMode::ReadOnly => (cwd.to_path_buf(), None, None),
        WorkspaceMode::Worktree => {
            let wt_dir = run_dir.join("worktree");
            let branch_name = format!("anix/{child_id}");
            create_git_worktree(cwd, &wt_dir, &branch_name)?;
            (
                wt_dir.clone(),
                Some(wt_dir.display().to_string()),
                Some(branch_name),
            )
        }
    };

    let cancel_flag = AtomicBool::new(false);
    let child_pid = Mutex::new(None);
    let depth = std::env::var("ANIX_ACP_DEPTH")
        .ok()
        .and_then(|s| s.parse::<usize>().ok())
        .unwrap_or(0)
        + 1;

    let wal_path = req
        .profile
        .eq_ignore_ascii_case("anix")
        .then(|| run_dir.join("child.wal.jsonl"));
    let res = execute_child_task(ChildExecParams {
        child_id: &child_id,
        profile: &req.profile,
        task: &req.task,
        context_files: &req.context_files,
        workspace,
        policy: req.policy.as_deref(),
        cwd: &exec_cwd,
        run_dir: &run_dir,
        model: req.model.as_deref(),
        effort: req.effort.as_deref(),
        resume_session_id: None,
        wal_path: wal_path.as_deref(),
        is_follow_up: false,
        approve_ipc,
        timeout: Duration::from_secs(timeout_s),
        depth,
        cancel_flag: &cancel_flag,
        child_pid: &child_pid,
    })?;

    let _ = fs::write(&log_path, &res.full_text);
    let diffstat = if workspace == WorkspaceMode::Worktree {
        git_diffstat(&exec_cwd)
    } else {
        None
    };

    Ok(ChildSnapshot {
        id: child_id,
        profile: req.profile,
        workspace: workspace.as_str().to_owned(),
        status: "done".to_owned(),
        turns: 1,
        resumable: res.resumable,
        session_id: res.session_id,
        model: Some(res.model),
        summary: Some(res.full_text),
        error: None,
        diffstat,
        worktree_path,
        branch,
        log_path: log_path.display().to_string(),
        usage: res.usage,
    })
}

struct ChildExecParams<'a> {
    child_id: &'a str,
    profile: &'a str,
    task: &'a str,
    context_files: &'a [String],
    workspace: WorkspaceMode,
    policy: Option<&'a str>,
    cwd: &'a Path,
    run_dir: &'a Path,
    model: Option<&'a str>,
    effort: Option<&'a str>,
    resume_session_id: Option<&'a str>,
    wal_path: Option<&'a Path>,
    is_follow_up: bool,
    approve_ipc: Option<&'a Path>,
    timeout: Duration,
    depth: usize,
    cancel_flag: &'a AtomicBool,
    child_pid: &'a Mutex<Option<u32>>,
}

struct ChildExecOutput {
    model: String,
    session_id: Option<String>,
    resumable: bool,
    full_text: String,
    usage: Option<Value>,
}

fn build_structured_prompt(params: &ChildExecParams<'_>) -> String {
    if params.is_follow_up {
        return params.task.trim().to_owned();
    }
    let mut prompt = String::new();
    prompt.push_str(&format!(
        "[Anix Delegated Subagent]\n- worker_id: {}\n- workspace_mode: {}\n- cwd: {}\n",
        params.child_id,
        params.workspace.as_str(),
        params.cwd.display()
    ));
    match params.workspace {
        WorkspaceMode::ReadOnly => {
            prompt.push_str(
                "- constraint: READ-ONLY mode. Do NOT modify files or run mutating commands.\n",
            );
        }
        WorkspaceMode::Worktree => {
            prompt.push_str("- constraint: Isolated git worktree. Leave changes clean and summarize modified files.\n");
        }
    }
    if !params.context_files.is_empty() {
        prompt.push_str("- context_files:\n");
        for f in params.context_files {
            prompt.push_str(&format!("  - {f}\n"));
        }
    }
    prompt.push_str("\nTask:\n");
    prompt.push_str(params.task.trim());
    prompt
}

fn execute_child_task(params: ChildExecParams<'_>) -> Result<ChildExecOutput, String> {
    if params.profile.eq_ignore_ascii_case("anix") {
        execute_native_anix_child(&params)
    } else {
        execute_acp_child(&params)
    }
}

fn execute_acp_child(params: &ChildExecParams<'_>) -> Result<ChildExecOutput, String> {
    let prof = load_profile(params.profile)?;
    let explicit_auto = params
        .policy
        .map(str::trim)
        .is_some_and(|p| p.eq_ignore_ascii_case("auto") || p.eq_ignore_ascii_case("allow"));
    let explicit_plan = params
        .policy
        .map(str::trim)
        .is_some_and(|p| p.eq_ignore_ascii_case("plan") || p.eq_ignore_ascii_case("readonly"));
    let perm = if explicit_auto {
        PermissionPolicy::AllowAll
    } else {
        PermissionPolicy::ReadOnly
    };

    let mut proc = AcpProcess::spawn(
        &prof.command,
        &prof.args,
        params.cwd,
        perm,
        false,
        false,
        false,
    )?;
    *params.child_pid.lock().unwrap_or_else(|e| e.into_inner()) = proc.pid();

    // When `policy=auto`, auto-allow directly without blocking on `approve.sock`.
    // When `policy=plan` or `readonly` (default), enforce ReadOnly directly without nagging the user.
    // Otherwise in `worktree` (or explicit `ask`), forward permissions to the human via `approve.sock`.
    let explicit_ask = params
        .policy
        .map(str::trim)
        .is_some_and(|p| p.eq_ignore_ascii_case("ask"));
    if !explicit_auto
        && !explicit_plan
        && (params.workspace == WorkspaceMode::Worktree || explicit_ask)
        && let Some(ipc) = params.approve_ipc
    {
        proc.set_approval_broker(Some(ApprovalBroker {
            ipc_path: ipc.to_path_buf(),
            worker_id: params.child_id.to_owned(),
        }));
    }

    let boot_timeout = Duration::from_secs(45);
    let caps = ClientCapabilities {
        fs: FsCapabilities {
            read_text_file: false,
            write_text_file: false,
        },
        terminal: false,
        elicitation: None,
    };
    let init = proc.initialize(caps, boot_timeout)?;
    let supports_load = init
        .agent_capabilities
        .get("loadSession")
        .or_else(|| init.agent_capabilities.get("load_session"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let supports_resume = init
        .agent_capabilities
        .get("sessionCapabilities")
        .or_else(|| init.agent_capabilities.get("session_capabilities"))
        .and_then(|sc| sc.get("resume"))
        .is_some_and(|v| !v.is_null() && v.as_bool() != Some(false));

    // Explicitly pass empty `mcpServers` (depth >= max_depth) to prevent recursive delegation.
    let session = if let Some(resume_sid) = params.resume_session_id {
        if supports_load {
            proc.load_session(resume_sid, &[], boot_timeout)?
        } else if supports_resume {
            proc.resume_session(resume_sid, &[], boot_timeout)?
        } else {
            proc.shutdown();
            return Err(format!(
                "ACP server `{}` advertises neither `loadSession` nor `sessionCapabilities.resume`; cannot resume `{resume_sid}`",
                prof.name
            ));
        }
    } else {
        proc.new_session(&[], boot_timeout)?
    };

    let mut opts = extract_session_options(&session.raw, &prof.name);
    if let Some(m) = params
        .model
        .map(str::trim)
        .filter(|s| !s.is_empty() && *s != "default")
    {
        let bare = m
            .split_once('/')
            .filter(|(p, _)| p.starts_with("acp:"))
            .map(|(_, rest)| rest)
            .unwrap_or(m);
        if bare != opts.active_model {
            let res = if let Some(ref cid) = opts.model_config_id {
                proc.set_config_option(&session.session_id, cid, bare, boot_timeout)
                    .or_else(|_| proc.set_model(&session.session_id, bare, boot_timeout))
            } else {
                proc.set_model(&session.session_id, bare, boot_timeout)
            };
            if let Ok(v) = res {
                opts.active_model = bare.to_owned();
                if v.get("configOptions").is_some() {
                    let updated = extract_session_options(&v, &prof.name);
                    if !updated.available_thought_levels.is_empty() {
                        opts.thought_config_id = updated.thought_config_id;
                    }
                }
            }
        }
    }

    if let Some(e) = params
        .effort
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("default"))
        && let Some(ref tid) = opts.thought_config_id
    {
        let _ = proc.set_config_option(&session.session_id, tid, e, boot_timeout);
    }

    if params.workspace == WorkspaceMode::ReadOnly
        && let Some((mode_cfg_id, mode_val)) = find_readonly_mode_option(&session.raw)
    {
        let _ = proc.set_config_option(
            &session.session_id,
            &mode_cfg_id,
            &mode_val,
            Duration::from_secs(10),
        );
    }

    let prompt = build_structured_prompt(params);
    let turn = proc.run_prompt_cancellable(
        &session.session_id,
        &[ContentBlock::Text { text: prompt }],
        params.timeout,
        Some(params.cancel_flag),
        |_| {},
    )?;
    proc.shutdown();

    Ok(ChildExecOutput {
        model: opts.active_model,
        session_id: Some(session.session_id),
        resumable: supports_load || supports_resume,
        full_text: turn.text,
        usage: turn.usage,
    })
}

fn find_readonly_mode_option(raw: &Value) -> Option<(String, String)> {
    let opts = raw.get("configOptions").and_then(Value::as_array)?;
    for opt in opts {
        let cat = opt.get("category").and_then(Value::as_str).unwrap_or("");
        let id = opt.get("id").and_then(Value::as_str).unwrap_or("");
        if !cat.eq_ignore_ascii_case("mode") && !id.eq_ignore_ascii_case("mode") {
            continue;
        }
        let choices = opt.get("options").and_then(Value::as_array)?;
        for preferred in ["read-only", "readonly", "plan"] {
            if choices.iter().any(|c| {
                c.get("value")
                    .and_then(Value::as_str)
                    .is_some_and(|v| v.eq_ignore_ascii_case(preferred))
            }) {
                return Some((id.to_owned(), preferred.to_owned()));
            }
        }
    }
    None
}

fn execute_native_anix_child(params: &ChildExecParams<'_>) -> Result<ChildExecOutput, String> {
    let anix_bin = resolve_anix_binary().ok_or_else(|| {
        "Layer 1 `anix` binary not found on $PATH or ~/.local/bin/anix".to_owned()
    })?;

    let agent_file = params.run_dir.join("subagent.agent");
    let constraint = match params.workspace {
        WorkspaceMode::ReadOnly => {
            "You are in READ-ONLY mode. Only inspect files and run read-only commands; never edit or create workspace files."
        }
        WorkspaceMode::Worktree => {
            "You are in an isolated git worktree. Complete the requested edits cleanly and verify them."
        }
    };
    let agent_src = format!(
        "#!/usr/bin/env anix\n---\nname: anix-subagent\nshell: msh\noutput: reply\nstderr: auto\nmax_turns: 30\n---\nYou are a focused Anix subagent (`{}`). {constraint}\nReturn a clear, concise result.\n",
        params.child_id
    );
    fs::write(&agent_file, agent_src)
        .map_err(|e| format!("failed writing subagent script: {e}"))?;

    let mut cmd = Command::new(&anix_bin);
    cmd.current_dir(params.cwd)
        .env("ANIX_ACP_DEPTH", params.depth.to_string())
        .args(["-o", "reply"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(wal) = params.wal_path {
        cmd.args(["-c", &wal.display().to_string()]);
    } else {
        cmd.args(["-c", ""]);
    }

    if let Some(raw_m) = params
        .model
        .map(str::trim)
        .filter(|s| !s.is_empty() && *s != "default")
    {
        if let Some((prov, m)) = raw_m.split_once('/') {
            cmd.args(["--provider", prov, "--model", m]);
        } else {
            cmd.args(["--model", raw_m]);
        }
    }
    if let Some(eff) = params
        .effort
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("default"))
    {
        cmd.args(["--param", &format!("reasoning_effort={eff}")]);
    }

    if params.workspace == WorkspaceMode::Worktree
        && let (Some(ipc), Some(agent_bin)) = (params.approve_ipc, resolve_anix_agent_binary())
    {
        let shell_chain = format!(
            "{} approve-wrap --ipc {} --worker-id {} -- msh",
            shell_quote(&agent_bin.display().to_string()),
            shell_quote(&ipc.display().to_string()),
            shell_quote(params.child_id)
        );
        cmd.args(["--shell", &shell_chain]);
    } else {
        cmd.args(["--shell", "msh"]);
    }

    cmd.arg(&agent_file);

    let mut child = cmd
        .spawn()
        .map_err(|e| format!("failed spawning native `anix`: {e}"))?;
    *params.child_pid.lock().unwrap_or_else(|e| e.into_inner()) = Some(child.id());

    if let Some(mut stdin) = child.stdin.take() {
        let prompt = build_structured_prompt(params);
        let _ = stdin.write_all(prompt.as_bytes());
    }

    let deadline = Instant::now() + params.timeout;
    loop {
        if params.cancel_flag.load(Ordering::Acquire) {
            let _ = child.kill();
            let _ = child.wait();
            *params.child_pid.lock().unwrap_or_else(|e| e.into_inner()) = None;
            return Err("native anix subagent cancelled".to_owned());
        }
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if Instant::now() < deadline => {
                thread::sleep(Duration::from_millis(50));
            }
            Ok(None) => {
                let _ = child.kill();
                let _ = child.wait();
                *params.child_pid.lock().unwrap_or_else(|e| e.into_inner()) = None;
                return Err("native anix subagent timed out".to_owned());
            }
            Err(e) => {
                *params.child_pid.lock().unwrap_or_else(|e| e.into_inner()) = None;
                return Err(format!("error waiting for native anix: {e}"));
            }
        }
    }

    let out = child
        .wait_with_output()
        .map_err(|e| format!("failed collecting native anix output: {e}"))?;
    *params.child_pid.lock().unwrap_or_else(|e| e.into_inner()) = None;

    if !out.status.success() {
        let err_text = String::from_utf8_lossy(&out.stderr).trim().to_owned();
        return Err(if err_text.is_empty() {
            format!("native anix exited with {}", out.status)
        } else {
            err_text
        });
    }

    Ok(ChildExecOutput {
        model: params.model.unwrap_or("anix-default").to_owned(),
        session_id: params.wal_path.map(|p| p.display().to_string()),
        resumable: params.wal_path.is_some(),
        full_text: String::from_utf8_lossy(&out.stdout).trim().to_owned(),
        usage: None,
    })
}

fn append_turn_log(path: &Path, turn_no: usize, prompt: &str, reply: &str) -> std::io::Result<()> {
    let mut f = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)?;
    writeln!(
        f,
        "## Turn {turn_no}\n\n### Prompt\n{prompt}\n\n### Reply\n{reply}\n"
    )
}

fn create_git_worktree(repo_cwd: &Path, wt_dir: &Path, branch: &str) -> Result<(), String> {
    let check = Command::new("git")
        .current_dir(repo_cwd)
        .args(["rev-parse", "--is-inside-work-tree"])
        .output()
        .map_err(|e| format!("failed invoking git for worktree: {e}"))?;
    if !check.status.success() {
        return Err("`workspace: worktree` requires a git repository (use `readonly` for non-git directories)".to_owned());
    }
    let out = Command::new("git")
        .current_dir(repo_cwd)
        .args([
            "worktree",
            "add",
            "-b",
            branch,
            &wt_dir.display().to_string(),
            "HEAD",
        ])
        .output()
        .map_err(|e| format!("git worktree add failed: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "git worktree add failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(())
}

fn git_diffstat(wt_dir: &Path) -> Option<String> {
    let out = Command::new("git")
        .current_dir(wt_dir)
        .args(["status", "--short"])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let s = String::from_utf8_lossy(&out.stdout).trim().to_owned();
    if s.is_empty() { None } else { Some(s) }
}

#[cfg(unix)]
fn signal_process_term(pid: u32) {
    // SAFETY: Standard POSIX signal delivery to a known child PID.
    unsafe {
        libc::kill(pid as libc::pid_t, libc::SIGTERM);
    }
}

#[cfg(not(unix))]
fn signal_process_term(pid: u32) {
    let _ = Command::new("taskkill")
        .args(["/PID", &pid.to_string(), "/T", "/F"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

trait CloneStream: Sized {
    fn try_clone_stream(&self) -> std::io::Result<Self>;
}

#[cfg(unix)]
impl CloneStream for std::os::unix::net::UnixStream {
    fn try_clone_stream(&self) -> std::io::Result<Self> {
        self.try_clone()
    }
}

#[cfg(not(unix))]
impl CloneStream for std::net::TcpStream {
    fn try_clone_stream(&self) -> std::io::Result<Self> {
        self.try_clone()
    }
}

#[cfg(not(unix))]
fn verify_loopback_ctl_auth(stream: &mut std::net::TcpStream, expected_token: &str) -> bool {
    use std::io::Read;

    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
    let mut line = Vec::with_capacity(64);
    let mut byte = [0u8; 1];
    while line.len() < 128 {
        match stream.read(&mut byte) {
            Ok(0) | Err(_) => return false,
            Ok(_) => {
                if byte[0] == b'\n' {
                    break;
                }
                line.push(byte[0]);
            }
        }
    }
    let _ = stream.set_read_timeout(None);
    let Ok(text) = std::str::from_utf8(&line) else {
        return false;
    };
    text.trim().strip_prefix("AUTH ") == Some(expected_token)
}

fn shell_quote(s: &str) -> String {
    if !s.is_empty()
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'/' | b'.' | b'_' | b'-' | b':'))
    {
        return s.to_owned();
    }
    format!("'{}'", s.replace('\'', "'\\''"))
}

fn truncate_one_line(s: &str, max_chars: usize) -> String {
    let one: String = s
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    truncate_chars(&one, max_chars)
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        s.to_owned()
    } else {
        let mut out: String = s.chars().take(max_chars).collect();
        out.push_str("\n...[truncated; see log_path for full output]");
        out
    }
}
