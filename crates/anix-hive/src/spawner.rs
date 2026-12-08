//! Opt-in Layer 4 Agent Spawner Peer (`anix-hive spawner`).
//!
//! Advertises `cap://spawn.<node_id>` and `cap://spawn.agent` into the local gateway's
//! `--peers-dir`, allowing authorized callers (WebUI, CLI, Feishu, or other agents across
//! Tailscale) to dynamically start and stop resident `anix --inbox` or `anix-acp bridge` agents
//! purely via standard Maildir / Hive routing.
//!
//! Supported JSON request bodies:
//! - `{"op":"catalog"}` — list installed binaries, local `*.agent` scripts, and active agents.
//! - `{"op":"list"}` — list currently managed resident agents.
//! - `{"op":"spawn","id":"mac-review","backend":"anix","agent":"review","capabilities":["code.review"],"model":"...","shell":"msh","cwd":"..."}`
//! - `{"op":"spawn","id":"mac-claude","backend":"acp","profile":"claude","capabilities":["claude.code"],"model":"...","cwd":"..."}`
//! - `{"op":"spawn","id":"demo-echo","backend":"echo","capabilities":["demo.echo"]}`
//! - `{"op":"stop","id":"mac-review"}`

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use hive_router::{Endpoint, MaildirEnvelope, PeerCard};
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::maildir;
use crate::mesh_http::MeshSharedState;

/// Configuration for running an `anix-hive spawner` peer on a host machine.
#[derive(Debug, Clone)]
pub struct SpawnerConfig {
    /// Host gateway node ID (used to advertise `spawn.<node_id>`).
    pub node_id: String,
    /// State root storing spawner inbox and per-agent runtime directories (`inbox/`, `wal.jsonl`, logs).
    pub state_dir: PathBuf,
    /// `anix-hive` `--peers-dir` where both `spawner-<node_id>.toml` and spawned `<id>.toml` are written.
    pub peers_dir: PathBuf,
    /// Directory containing starter `*.agent` files (defaults to `~/.config/anix/agents`).
    pub agents_dir: Option<PathBuf>,
    /// Path to `anix` binary (defaults to `anix` on PATH or `~/.local/bin/anix`).
    pub anix_bin: Option<PathBuf>,
    /// Path to `anix-acp` binary (defaults to `anix-acp` on PATH or `~/.local/bin/anix-acp`).
    pub acp_bin: Option<PathBuf>,
    /// Maximum concurrent resident agents allowed on this host.
    pub max_agents: usize,
    /// Maildir poll interval in milliseconds.
    pub poll_interval_ms: u64,
    pub verbose: bool,
}

impl Default for SpawnerConfig {
    fn default() -> Self {
        let base = crate::stack::default_hive_state_dir();
        Self {
            node_id: "local-hive".into(),
            state_dir: base.join("spawner"),
            peers_dir: base.join("peers"),
            agents_dir: default_agents_dir(),
            anix_bin: resolve_bin("anix"),
            acp_bin: std::env::current_exe().ok(),
            max_agents: 8,
            poll_interval_ms: 50,
            verbose: false,
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
#[allow(clippy::large_enum_variant)]
enum SpawnerRequest {
    Catalog,
    List,
    Spawn {
        id: String,
        #[serde(default = "default_backend")]
        backend: String,
        #[serde(default)]
        agent: Option<String>,
        #[serde(default)]
        profile: Option<String>,
        #[serde(default)]
        capabilities: Vec<String>,
        #[serde(default)]
        model: Option<String>,
        #[serde(default)]
        shell: Option<String>,
        #[serde(default)]
        cwd: Option<String>,
        #[serde(default)]
        resume_session: Option<String>,
        #[serde(default = "default_cost_tier")]
        cost_tier: u8,
        #[serde(default = "default_timeout_ms")]
        timeout_ms: u64,
    },
    Stop {
        id: String,
    },
}

fn default_backend() -> String {
    "anix".into()
}
const fn default_cost_tier() -> u8 {
    1
}
const fn default_timeout_ms() -> u64 {
    120_000
}

#[derive(Debug, Clone, Serialize)]
pub struct ManagedAgentInfo {
    pub id: String,
    pub backend: String,
    pub pid: Option<u32>,
    pub capabilities: Vec<String>,
    pub inbox_dir: String,
    pub cwd: String,
    pub started_at_sec: u64,
}

#[derive(Debug)]
enum ManagedRuntime {
    Process(Child),
    /// Lightweight in-process echo agent (great for zero-LLM-cost mesh testing).
    InProcessEcho {
        inbox_dir: PathBuf,
    },
}

#[derive(Debug)]
struct ManagedAgent {
    info: ManagedAgentInfo,
    peer_card_path: Option<PathBuf>,
    runtime: ManagedRuntime,
}

/// Stateful resident-agent spawner (either embedded as a builtin `HiveGateway` capability
/// or run standalone via legacy `anix-agent hive spawner`).
#[derive(Debug)]
pub struct AgentSpawner {
    cfg: SpawnerConfig,
    peer_id: String,
    inbox_dir: PathBuf,
    peer_card_path: Option<PathBuf>,
    mesh_shared: Option<Arc<MeshSharedState>>,
    managed: BTreeMap<String, ManagedAgent>,
}

impl AgentSpawner {
    /// Open an in-process embedded spawner attached to a [`HiveGateway`].
    ///
    /// Does NOT write a fake `spawner-<node>.toml` peer card or poll a separate spawner inbox:
    /// control requests (`cap://spawn.<node>` / `cap://spawn.agent`) are dispatched directly in
    /// memory by [`crate::HiveGateway`], and spawned agents are registered in-memory via
    /// [`MeshSharedState::register_local_peer`].
    pub fn open_embedded(
        cfg: SpawnerConfig,
        mesh_shared: Arc<MeshSharedState>,
    ) -> Result<Self, String> {
        fs::create_dir_all(&cfg.state_dir).map_err(|e| {
            format!(
                "failed creating spawner state_dir `{}`: {e}",
                cfg.state_dir.display()
            )
        })?;
        let peer_id = format!("spawner-{}", cfg.node_id);
        // Clean up any leftover legacy `spawner-<node>.toml` from pre-builtin daemon versions.
        let legacy_card = cfg.peers_dir.join(format!("{peer_id}.toml"));
        if legacy_card.is_file() {
            let _ = fs::remove_file(&legacy_card);
        }
        let inbox_dir = cfg.state_dir.join("inbox");
        Ok(Self {
            cfg,
            peer_id,
            inbox_dir,
            peer_card_path: None,
            mesh_shared: Some(mesh_shared),
            managed: BTreeMap::new(),
        })
    }

    pub fn open(cfg: SpawnerConfig) -> Result<Self, String> {
        let inbox_dir = cfg.state_dir.join("inbox");
        maildir::ensure_maildir(&inbox_dir)
            .map_err(|e| format!("failed creating spawner inbox: {e}"))?;
        fs::create_dir_all(&cfg.peers_dir).map_err(|e| {
            format!(
                "failed creating peers_dir `{}`: {e}",
                cfg.peers_dir.display()
            )
        })?;

        let peer_id = format!("spawner-{}", cfg.node_id);
        let capabilities = vec![
            "spawn.agent".to_string(),
            format!("spawn.{}", cfg.node_id.to_ascii_lowercase()),
        ];
        let card = PeerCard {
            id: peer_id.clone(),
            endpoint: Endpoint::from(format!("maildir://{}", inbox_dir.display())),
            capabilities,
            labels: BTreeMap::new(),
            taints: Vec::new(),
            is_relay: false,
            cost_tier: 0,
            max_concurrency: 8,
            timeout_ms: 30_000,
            enabled: true,
        };
        let peer_card_path = cfg.peers_dir.join(format!("{peer_id}.toml"));
        write_peer_card_file(&peer_card_path, &card)?;

        Ok(Self {
            cfg,
            peer_id,
            inbox_dir,
            peer_card_path: Some(peer_card_path),
            mesh_shared: None,
            managed: BTreeMap::new(),
        })
    }

    pub fn inbox_dir(&self) -> &Path {
        &self.inbox_dir
    }

    pub fn peer_card_path(&self) -> Option<&Path> {
        self.peer_card_path.as_deref()
    }

    /// Reap exited child processes and drive any in-process echo agents (used by embedded
    /// [`crate::HiveGateway`] ticks without polling a spawner Maildir).
    pub fn step_embedded(&mut self) -> usize {
        let mut processed = 0usize;

        // 1. Reap exited child processes and remove stale peer registrations automatically.
        let mut dead_ids = Vec::new();
        for (id, agent) in &mut self.managed {
            if let ManagedRuntime::Process(ref mut child) = agent.runtime
                && let Ok(Some(status)) = child.try_wait()
            {
                if self.cfg.verbose {
                    eprintln!(
                        "[anix-spawner:{}] agent `{id}` exited ({status})",
                        self.cfg.node_id
                    );
                }
                dead_ids.push(id.clone());
            }
        }
        for id in dead_ids {
            if let Some(agent) = self.managed.remove(&id) {
                if let Some(ref shared) = self.mesh_shared {
                    shared.unregister_local_peer(id);
                }
                if let Some(ref p) = agent.peer_card_path {
                    let _ = fs::remove_file(p);
                }
                processed += 1;
            }
        }

        // 2. Drive any lightweight in-process echo agents.
        let echo_targets: Vec<(String, PathBuf)> = self
            .managed
            .iter()
            .filter_map(|(id, a)| match a.runtime {
                ManagedRuntime::InProcessEcho { ref inbox_dir } => {
                    Some((id.clone(), inbox_dir.clone()))
                }
                ManagedRuntime::Process(_) => None,
            })
            .collect();
        for (agent_id, dir) in echo_targets {
            if let Ok(msgs) = maildir::claim_new(&dir) {
                for claimed in msgs {
                    processed += 1;
                    let reply_body = format!(
                        "[{agent_id} on {}] echo: {}",
                        self.cfg.node_id, claimed.envelope.body
                    );
                    if let Some(ref rt) = claimed.envelope.headers.reply_to {
                        let _ = maildir::deliver_reply(
                            Path::new(rt),
                            claimed.envelope.message_id(),
                            &agent_id,
                            0,
                            &reply_body,
                        );
                    }
                    maildir::archive_done(&dir, &claimed.filename);
                }
            }
        }

        processed
    }

    /// Execute one poll/reap/echo tick (standalone Maildir mode). Returns number of events processed.
    pub fn step_once(&mut self) -> usize {
        let mut processed = self.step_embedded();

        // 3. Process inbound control requests (`spawn` / `stop` / `list` / `catalog`).
        if let Ok(reqs) = maildir::claim_new(&self.inbox_dir) {
            for claimed in reqs {
                processed += 1;
                self.handle_envelope(claimed.envelope);
                maildir::archive_done(&self.inbox_dir, &claimed.filename);
            }
        }

        processed
    }

    pub fn run_until(&mut self, shutdown: Arc<AtomicBool>) {
        let sleep_dur = Duration::from_millis(self.cfg.poll_interval_ms.max(10));
        while !shutdown.load(Ordering::Relaxed) {
            let n = self.step_once();
            if n == 0 {
                thread::sleep(sleep_dur);
            }
        }
        self.stop_all();
    }

    pub fn stop_all(&mut self) {
        let ids: Vec<String> = self.managed.keys().cloned().collect();
        for id in ids {
            let _ = self.stop_agent(&id);
        }
        if let Some(ref p) = self.peer_card_path {
            let _ = fs::remove_file(p);
        }
    }

    /// Execute a JSON spawner control payload in-memory and return `(exit_code, pretty_json)`.
    pub fn handle_control_json(&mut self, body: &str) -> (i32, String) {
        // Normalize optional `"action"` alias to `"op"` for ergonomic callers.
        let parsed: Result<SpawnerRequest, serde_json::Error> =
            match serde_json::from_str::<serde_json::Value>(body.trim()) {
                Ok(mut val) => {
                    if let Some(obj) = val.as_object_mut()
                        && !obj.contains_key("op")
                        && let Some(act) = obj.remove("action")
                    {
                        obj.insert("op".into(), act);
                    }
                    serde_json::from_value(val)
                }
                Err(err) => Err(err),
            };

        let (exit_code, payload) = match parsed {
            Ok(SpawnerRequest::Catalog) => (0, self.build_catalog()),
            Ok(SpawnerRequest::List) => {
                let items: Vec<&ManagedAgentInfo> =
                    self.managed.values().map(|a| &a.info).collect();
                (
                    0,
                    json!({ "ok": true, "node_id": self.cfg.node_id, "agents": items }),
                )
            }
            Ok(SpawnerRequest::Spawn {
                id,
                backend,
                agent,
                profile,
                capabilities,
                model,
                shell,
                cwd,
                resume_session,
                cost_tier,
                timeout_ms,
            }) => match self.spawn_agent(
                id,
                backend,
                agent,
                profile,
                capabilities,
                model,
                shell,
                cwd,
                resume_session,
                cost_tier,
                timeout_ms,
            ) {
                Ok(info) => (
                    0,
                    json!({ "ok": true, "node_id": self.cfg.node_id, "agent": info }),
                ),
                Err(err) => (1, json!({ "ok": false, "error": err })),
            },
            Ok(SpawnerRequest::Stop { id }) => match self.stop_agent(&id) {
                Ok(()) => (
                    0,
                    json!({ "ok": true, "node_id": self.cfg.node_id, "stopped": id }),
                ),
                Err(err) => (1, json!({ "ok": false, "error": err })),
            },
            Err(err) => (
                2,
                json!({
                    "ok": false,
                    "error": format!("invalid spawner JSON request: {err} (expected op: catalog|list|spawn|stop)")
                }),
            ),
        };
        let rendered = serde_json::to_string_pretty(&payload).unwrap_or_else(|_| "{}".into());
        (exit_code, rendered)
    }

    fn handle_envelope(&mut self, env: MaildirEnvelope) {
        let msg_id = env.message_id().to_string();
        let reply_to = env.headers.reply_to.clone();
        let (exit_code, body) = self.handle_control_json(&env.body);
        if let Some(ref rt) = reply_to {
            let _ = maildir::deliver_reply(Path::new(rt), &msg_id, &self.peer_id, exit_code, &body);
        }
    }

    fn build_catalog(&self) -> serde_json::Value {
        let mut agent_scripts = Vec::new();
        if let Some(ref dir) = self.cfg.agents_dir
            && let Ok(entries) = fs::read_dir(dir)
        {
            for entry in entries.flatten() {
                let p = entry.path();
                if p.is_file()
                    && p.extension().and_then(|s| s.to_str()) == Some("agent")
                    && let Some(stem) = p.file_stem().and_then(|s| s.to_str())
                {
                    agent_scripts.push(stem.to_string());
                }
            }
            agent_scripts.sort();
        }
        let managed: Vec<&ManagedAgentInfo> = self.managed.values().map(|a| &a.info).collect();
        json!({
            "ok": true,
            "node_id": self.cfg.node_id,
            "os": std::env::consts::OS,
            "arch": std::env::consts::ARCH,
            "max_agents": self.cfg.max_agents,
            "active_count": self.managed.len(),
            "anix_available": self.cfg.anix_bin.is_some(),
            "acp_available": self.cfg.acp_bin.is_some(),
            "agent_scripts": agent_scripts,
            "acp_profiles": ["agy", "claude", "codex", "gemini"],
            "managed": managed,
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn spawn_agent(
        &mut self,
        id: String,
        backend: String,
        agent: Option<String>,
        profile: Option<String>,
        capabilities: Vec<String>,
        model: Option<String>,
        shell: Option<String>,
        cwd: Option<String>,
        resume_session: Option<String>,
        cost_tier: u8,
        timeout_ms: u64,
    ) -> Result<ManagedAgentInfo, String> {
        validate_agent_id(&id)?;
        if self.managed.contains_key(&id) {
            return Err(format!(
                "agent `{id}` is already running on `{}`",
                self.cfg.node_id
            ));
        }
        if self.managed.len() >= self.cfg.max_agents {
            return Err(format!(
                "max resident agents limit ({}) reached on `{}`",
                self.cfg.max_agents, self.cfg.node_id
            ));
        }

        let agent_root = self.cfg.state_dir.join("agents").join(&id);
        let inbox_dir = agent_root.join("inbox");
        maildir::ensure_maildir(&inbox_dir)
            .map_err(|e| format!("failed creating inbox for `{id}`: {e}"))?;

        let work_dir = match cwd.filter(|s| !s.trim().is_empty()) {
            Some(p) => {
                let pb = PathBuf::from(p);
                if !pb.is_dir() {
                    return Err(format!("cwd `{}` does not exist", pb.display()));
                }
                pb
            }
            None => std::env::current_dir().unwrap_or_else(|_| self.cfg.state_dir.clone()),
        };

        let mut caps: Vec<String> = capabilities
            .into_iter()
            .map(|c| c.trim().to_ascii_lowercase())
            .filter(|c| !c.is_empty())
            .collect();
        if caps.is_empty() {
            caps.push(format!("agent.{id}"));
        }

        let backend_norm = backend.trim().to_ascii_lowercase();
        let (runtime, pid) = match backend_norm.as_str() {
            "anix" => {
                let anix_bin = self.cfg.anix_bin.as_ref().ok_or_else(|| {
                    "native `anix` binary not found in PATH or ~/.local/bin".to_string()
                })?;
                let script_path = resolve_agent_script(
                    agent.as_deref().unwrap_or("bash"),
                    self.cfg.agents_dir.as_deref(),
                )?;
                let wal_path = agent_root.join("session.wal.jsonl");
                let log_file = fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(agent_root.join("stderr.log"))
                    .map_err(|e| format!("failed opening stderr log: {e}"))?;

                let mut cmd = Command::new(anix_bin);
                cmd.current_dir(&work_dir)
                    .args(["-c", &wal_path.display().to_string()])
                    .args(["--inbox", &inbox_dir.display().to_string()])
                    .args(["--idle-timeout", "0"]);
                if let Some(ref m) = model.filter(|s| !s.trim().is_empty()) {
                    cmd.args(["--model", m]);
                }
                if let Some(ref sh) = shell.filter(|s| !s.trim().is_empty()) {
                    cmd.args(["--shell", sh]);
                }
                cmd.arg(&script_path)
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::from(log_file));

                let child = cmd
                    .spawn()
                    .map_err(|e| format!("failed spawning `anix`: {e}"))?;
                let pid = child.id();
                (ManagedRuntime::Process(child), Some(pid))
            }
            "acp" => {
                let acp_bin = self
                    .cfg
                    .acp_bin
                    .clone()
                    .or_else(|| std::env::current_exe().ok())
                    .ok_or_else(|| "cannot resolve current `anix-agent` executable".to_string())?;
                let prof = profile
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("agy");
                let obs_log = agent_root.join("acp.jsonl");
                let log_file = fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(agent_root.join("stderr.log"))
                    .map_err(|e| format!("failed opening stderr log: {e}"))?;

                let is_standalone_anix_acp = acp_bin
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .is_some_and(|stem| stem.eq_ignore_ascii_case("anix-acp"));
                let mut cmd = Command::new(&acp_bin);
                cmd.current_dir(&work_dir);
                if !is_standalone_anix_acp {
                    cmd.arg("acp");
                }
                cmd.args(["bridge", "--profile", prof])
                    .args(["--inbox", &inbox_dir.display().to_string()])
                    .args(["--log", &obs_log.display().to_string()]);
                if let Some(ref m) = model.filter(|s| !s.trim().is_empty()) {
                    cmd.args(["--model", m]);
                }
                if let Some(ref sid) = resume_session.filter(|s| !s.trim().is_empty()) {
                    cmd.args(["--resume-session", sid]);
                }
                cmd.stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::from(log_file));

                let child = cmd
                    .spawn()
                    .map_err(|e| format!("failed spawning `anix-acp bridge`: {e}"))?;
                let pid = child.id();
                (ManagedRuntime::Process(child), Some(pid))
            }
            "echo" => (
                ManagedRuntime::InProcessEcho {
                    inbox_dir: inbox_dir.clone(),
                },
                None,
            ),
            other => {
                return Err(format!(
                    "unsupported backend `{other}` (expected `anix`, `acp`, or `echo`)"
                ));
            }
        };

        let card = PeerCard {
            id: id.clone(),
            endpoint: Endpoint::from(format!("maildir://{}", inbox_dir.display())),
            capabilities: caps.clone(),
            labels: BTreeMap::new(),
            taints: Vec::new(),
            is_relay: false,
            cost_tier,
            max_concurrency: 2,
            timeout_ms: timeout_ms.max(5_000),
            enabled: true,
        };
        let card_path = if let Some(ref shared) = self.mesh_shared {
            shared.register_local_peer(card);
            None
        } else {
            let p = self.cfg.peers_dir.join(format!("{id}.toml"));
            write_peer_card_file(&p, &card)?;
            Some(p)
        };

        let started_at_sec = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let info = ManagedAgentInfo {
            id: id.clone(),
            backend: backend_norm,
            pid,
            capabilities: caps,
            inbox_dir: inbox_dir.display().to_string(),
            cwd: work_dir.display().to_string(),
            started_at_sec,
        };

        if self.cfg.verbose {
            eprintln!(
                "[anix-spawner:{}] spawned resident agent `{id}` backend={} pid={:?} caps={:?}",
                self.cfg.node_id, info.backend, info.pid, info.capabilities
            );
        }

        self.managed.insert(
            id,
            ManagedAgent {
                info: info.clone(),
                peer_card_path: card_path,
                runtime,
            },
        );
        Ok(info)
    }

    fn stop_agent(&mut self, id: &str) -> Result<(), String> {
        let Some(mut agent) = self.managed.remove(id) else {
            return Err(format!(
                "agent `{id}` is not managed by spawner on `{}`",
                self.cfg.node_id
            ));
        };
        if let Some(ref shared) = self.mesh_shared {
            shared.unregister_local_peer(id.to_owned());
        }
        if let Some(ref p) = agent.peer_card_path {
            let _ = fs::remove_file(p);
        }
        if let ManagedRuntime::Process(ref mut child) = agent.runtime {
            let _ = child.kill();
            let _ = child.wait();
        }
        if self.cfg.verbose {
            eprintln!("[anix-spawner:{}] stopped agent `{id}`", self.cfg.node_id);
        }
        Ok(())
    }
}

impl Drop for AgentSpawner {
    fn drop(&mut self) {
        self.stop_all();
    }
}

fn validate_agent_id(id: &str) -> Result<(), String> {
    if id.is_empty() || id.len() > 48 {
        return Err("agent id must be 1..=48 characters".into());
    }
    if !id
        .bytes()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_')
    {
        return Err("agent id must contain only lowercase [a-z0-9_-]".into());
    }
    if id.starts_with("spawner-") || id.starts_with("channel-") {
        return Err("agent id cannot use reserved `spawner-` or `channel-` prefix".into());
    }
    Ok(())
}

fn resolve_agent_script(raw: &str, agents_dir: Option<&Path>) -> Result<PathBuf, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("agent script name/path cannot be empty".into());
    }
    let direct = PathBuf::from(trimmed);
    if direct.is_file() {
        return Ok(direct);
    }
    if let Some(dir) = agents_dir {
        let with_ext = if trimmed.ends_with(".agent") {
            dir.join(trimmed)
        } else {
            dir.join(format!("{trimmed}.agent"))
        };
        if with_ext.is_file() {
            return Ok(with_ext);
        }
    }
    Err(format!(
        "agent script `{trimmed}` not found (checked direct path and agents-dir)"
    ))
}

fn write_peer_card_file(path: &Path, card: &PeerCard) -> Result<(), String> {
    let encoded =
        toml::to_string_pretty(card).map_err(|e| format!("failed encoding peer card: {e}"))?;
    let tmp = path.with_extension("toml.tmp");
    fs::write(&tmp, encoded)
        .map_err(|e| format!("failed writing temp peer card `{}`: {e}", tmp.display()))?;
    fs::rename(&tmp, path)
        .map_err(|e| format!("failed committing peer card `{}`: {e}", path.display()))
}

fn default_agents_dir() -> Option<PathBuf> {
    let home = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE"))?;
    let p = PathBuf::from(home)
        .join(".config")
        .join("anix")
        .join("agents");
    p.is_dir().then_some(p)
}

pub fn resolve_bin(name: &str) -> Option<PathBuf> {
    let candidates: Vec<String> = if cfg!(windows) {
        vec![format!("{name}.exe"), name.to_string()]
    } else {
        vec![name.to_string()]
    };
    if let Some(home) = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE")) {
        let local_bin = PathBuf::from(home).join(".local").join("bin");
        for c in &candidates {
            let p = local_bin.join(c);
            if p.is_file() {
                return Some(p);
            }
        }
    }
    if let Some(path_var) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path_var) {
            for c in &candidates {
                let p = dir.join(c);
                if p.is_file() {
                    return Some(p);
                }
            }
        }
    }
    None
}
