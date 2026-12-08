//! Single-config stack supervisor (`anix-hive up`) managing the local Hive `daemon`,
//! optional in-process `spawner`, optional external `anix-hive-webui`, and optional generic
//! Layer 4 sidecar `[[service]]` processes under one `SIGINT`/`SIGTERM` lifecycle.

use std::collections::BTreeMap;
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::daemon::{DaemonConfig, HiveGateway};
use crate::reconciler::DeploymentSpec;
use crate::spawner::{AgentSpawner, SpawnerConfig};

#[cfg(unix)]
static GLOBAL_SHUTDOWN: AtomicBool = AtomicBool::new(false);

#[cfg(unix)]
extern "C" fn handle_termination_signal(_sig: libc::c_int) {
    GLOBAL_SHUTDOWN.store(true, Ordering::SeqCst);
}

/// Install a `SIGINT`/`SIGTERM` signal handler and return a shared shutdown flag.
///
/// The returned `Arc<AtomicBool>` is polled alongside the process-wide signal atomic so both
/// real OS signals and programmatic test shutdowns work cleanly.
pub fn install_shutdown_handler() -> Arc<AtomicBool> {
    let flag = Arc::new(AtomicBool::new(false));
    #[cfg(unix)]
    {
        GLOBAL_SHUTDOWN.store(false, Ordering::SeqCst);
        // SAFETY: `handle_termination_signal` only performs an async-signal-safe atomic store.
        unsafe {
            libc::signal(
                libc::SIGINT,
                handle_termination_signal as *const () as libc::sighandler_t,
            );
            libc::signal(
                libc::SIGTERM,
                handle_termination_signal as *const () as libc::sighandler_t,
            );
        }
        let flag_bg = Arc::clone(&flag);
        thread::spawn(move || {
            while !flag_bg.load(Ordering::Acquire) {
                if GLOBAL_SHUTDOWN.load(Ordering::Acquire) {
                    flag_bg.store(true, Ordering::Release);
                    break;
                }
                thread::sleep(Duration::from_millis(25));
            }
        });
    }
    flag
}

/// Top-level `hive.toml` configuration for `anix-hive up` and `anix-agent daemon`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HiveStackConfig {
    #[serde(default = "default_node_id")]
    pub node_id: String,
    #[serde(default = "default_state_dir")]
    pub state_dir: PathBuf,
    #[serde(default)]
    pub inbox: Option<PathBuf>,
    #[serde(default)]
    pub peers: Option<PathBuf>,
    #[serde(default)]
    pub peers_dir: Option<PathBuf>,
    #[serde(default)]
    pub plugins_dir: Option<PathBuf>,
    #[serde(default)]
    pub listen: Option<String>,
    #[serde(default)]
    pub advertise: Option<String>,
    #[serde(default)]
    pub lan_hint: Option<String>,
    #[serde(default, skip_serializing)]
    pub token: Option<String>,
    /// Optional custom directory for Post-Quantum node identity & Cluster CA files
    /// (defaults to `~/.config/anix-agent/identity`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub identity_dir: Option<PathBuf>,
    /// Declarative P1 #4b capability ACL rules (`[[acl]]`), evaluated Default-Deny on top of node roles.
    #[serde(default, skip_serializing_if = "Vec::is_empty", rename = "acl")]
    pub acl: Vec<hive_auth::AclRule>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub seeds: Vec<String>,
    /// Public Relay/DERP hub URL (e.g. `https://vps:3777`) for outbound WS directory & NAT traversal.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub relay: Option<String>,
    /// Whether `advertise` is directly reachable by peers over Tailscale/LAN (defaults to `advertise.is_some()`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub direct_reachable: Option<bool>,
    /// K8s-style node scheduling labels (`os`, `arch` are populated automatically if omitted).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub labels: BTreeMap<String, String>,
    /// K8s-style node taints (e.g. `["prod:NoSchedule"]`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub taints: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub join_md: Option<PathBuf>,
    #[serde(default = "default_poll_ms")]
    pub poll_ms: u64,
    #[serde(default = "default_max_attempts")]
    pub max_attempts: u8,
    #[serde(default = "default_timeout_ms")]
    pub default_timeout_ms: u64,
    #[serde(default)]
    pub verbose: bool,
    #[serde(default)]
    pub spawner: SpawnerSection,
    #[serde(default)]
    pub webui: WebUiSection,
    /// Declarative local agent deployments reconciled by `anix-agent daemon` (supports Scale-to-Zero).
    #[serde(default, skip_serializing_if = "Vec::is_empty", rename = "deployment")]
    pub deployments: Vec<DeploymentSpec>,
    #[serde(default, skip_serializing_if = "Vec::is_empty", rename = "service")]
    pub services: Vec<ServiceSection>,
}

/// Optional in-process Agent Spawner Peer section (`[spawner]`).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SpawnerSection {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub state_dir: Option<PathBuf>,
    #[serde(default)]
    pub agents_dir: Option<PathBuf>,
    #[serde(default)]
    pub anix_bin: Option<PathBuf>,
    #[serde(default)]
    pub acp_bin: Option<PathBuf>,
    #[serde(default = "default_max_agents")]
    pub max_agents: usize,
    #[serde(default)]
    pub poll_ms: Option<u64>,
}

impl Default for SpawnerSection {
    fn default() -> Self {
        Self {
            enabled: false,
            state_dir: None,
            agents_dir: None,
            anix_bin: None,
            acp_bin: None,
            max_agents: default_max_agents(),
            poll_ms: None,
        }
    }
}

/// Optional external `anix-hive-webui` process section (`[webui]`).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WebUiSection {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default = "default_webui_listen")]
    pub listen: String,
    #[serde(default)]
    pub entry: Option<String>,
    #[serde(default = "default_webui_bin")]
    pub bin: PathBuf,
}

impl Default for WebUiSection {
    fn default() -> Self {
        Self {
            enabled: false,
            listen: default_webui_listen(),
            entry: None,
            bin: default_webui_bin(),
        }
    }
}

/// Optional generic Layer 4 sidecar process (`[[service]]`), e.g. `anix-channel-feishu`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ServiceSection {
    pub name: String,
    pub command: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    #[serde(default)]
    pub cwd: Option<PathBuf>,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default)]
    pub restart: bool,
}

fn default_node_id() -> String {
    "local-hive".into()
}

/// Default Hive runtime state directory (`${XDG_STATE_HOME:-~/.local/state}/anix-agent/hive`).
pub fn default_hive_state_dir() -> PathBuf {
    if let Ok(xdg) = env::var("XDG_STATE_HOME")
        && !xdg.trim().is_empty()
    {
        return PathBuf::from(xdg).join("anix-agent/hive");
    }
    if let Some(home) = home_dir() {
        return home
            .join(".local")
            .join("state")
            .join("anix-agent")
            .join("hive");
    }
    PathBuf::from("/tmp/anix-hive")
}

fn default_state_dir() -> PathBuf {
    default_hive_state_dir()
}
const fn default_poll_ms() -> u64 {
    50
}
const fn default_max_attempts() -> u8 {
    3
}
const fn default_timeout_ms() -> u64 {
    60_000
}
const fn default_max_agents() -> usize {
    8
}
fn default_webui_listen() -> String {
    "0.0.0.0:19080".into()
}
fn default_webui_bin() -> PathBuf {
    PathBuf::from("anix-hive-webui")
}
const fn default_true() -> bool {
    true
}

impl HiveStackConfig {
    /// Load and parse a `hive.toml` configuration file.
    pub fn load(path: &Path) -> Result<Self, String> {
        let raw = fs::read_to_string(path)
            .map_err(|e| format!("failed reading config `{}`: {e}", path.display()))?;
        let mut cfg: Self = toml::from_str(&raw)
            .map_err(|e| format!("failed parsing config `{}`: {e}", path.display()))?;
        if cfg.token.is_none() {
            cfg.token = env::var("ANIX_HIVE_TOKEN")
                .ok()
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty());
        }
        Ok(cfg)
    }

    /// Serialize and persist this `hive.toml` configuration file.
    pub fn save(&self, path: &Path) -> Result<(), String> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)
                .map_err(|e| format!("failed creating `{}`: {e}", parent.display()))?;
        }
        let rendered = toml::to_string_pretty(self)
            .map_err(|e| format!("failed serializing `{}`: {e}", path.display()))?;
        fs::write(path, rendered).map_err(|e| format!("failed writing `{}`: {e}", path.display()))
    }

    pub fn resolved_state_dir(&self) -> PathBuf {
        expand_tilde(&self.state_dir)
    }

    pub fn resolved_inbox(&self) -> PathBuf {
        self.inbox
            .as_ref()
            .map(|p| expand_tilde(p))
            .unwrap_or_else(|| self.resolved_state_dir().join("gateway"))
    }

    pub fn resolved_peers_dir(&self) -> PathBuf {
        self.peers_dir
            .as_ref()
            .map(|p| expand_tilde(p))
            .unwrap_or_else(|| self.resolved_state_dir().join("peers"))
    }

    pub fn resolved_spawner_state_dir(&self) -> PathBuf {
        self.spawner
            .state_dir
            .as_ref()
            .map(|p| expand_tilde(p))
            .unwrap_or_else(|| self.resolved_state_dir().join("spawner"))
    }

    pub fn to_daemon_config(&self) -> DaemonConfig {
        DaemonConfig {
            node_id: self.node_id.clone(),
            inbox_dir: self.resolved_inbox(),
            peers_file: self.peers.as_ref().map(|p| expand_tilde(p)),
            peers_dir: Some(self.resolved_peers_dir()),
            plugins_dir: self.plugins_dir.as_ref().map(|p| expand_tilde(p)),
            listen_addr: self.listen.clone(),
            advertise_addr: self.advertise.clone(),
            lan_hint: self.lan_hint.clone(),
            token: self.token.clone(),
            identity_dir: self.identity_dir.as_ref().map(|p| expand_tilde(p)),
            acl_rules: self.acl.clone(),
            seeds: self.seeds.clone(),
            relay_url: self.relay.clone(),
            direct_reachable: self.direct_reachable.unwrap_or(self.advertise.is_some()),
            labels: self.labels.clone(),
            taints: self.taints.clone(),
            join_md_path: self.join_md.as_ref().map(|p| expand_tilde(p)),
            poll_interval_ms: self.poll_ms,
            reload_interval_ms: 2_000,
            gossip_interval_ms: 30_000,
            peer_lease_timeout_ms: 90_000,
            max_attempts: self.max_attempts,
            default_timeout_ms: self.default_timeout_ms,
            verbose: self.verbose,
        }
    }

    pub fn to_spawner_config(&self) -> SpawnerConfig {
        let mut cfg = SpawnerConfig {
            node_id: self.node_id.clone(),
            state_dir: self.resolved_spawner_state_dir(),
            peers_dir: self.resolved_peers_dir(),
            max_agents: self.spawner.max_agents,
            poll_interval_ms: self.spawner.poll_ms.unwrap_or(self.poll_ms),
            verbose: self.verbose,
            ..Default::default()
        };
        if let Some(ref d) = self.spawner.agents_dir {
            cfg.agents_dir = Some(expand_tilde(d));
        }
        if let Some(ref b) = self.spawner.anix_bin {
            cfg.anix_bin = Some(expand_tilde(b));
        }
        if let Some(ref b) = self.spawner.acp_bin {
            cfg.acp_bin = Some(expand_tilde(b));
        }
        cfg
    }

    /// Derive the default HTTP entry URL for `anix-hive-webui` from `webui.entry`, `advertise`, or `listen`.
    pub fn resolved_webui_entry(&self, bound_addr: Option<&str>) -> Option<String> {
        if let Some(ref e) = self.webui.entry {
            let t = e.trim();
            if !t.is_empty() {
                return Some(t.to_owned());
            }
        }
        let raw = self
            .advertise
            .as_deref()
            .or(bound_addr)
            .or(self.listen.as_deref())?;
        Some(normalize_http_entry(raw))
    }

    fn template_vars(&self, bound_addr: Option<&str>) -> BTreeMap<&'static str, String> {
        let mut vars = BTreeMap::new();
        vars.insert("node_id", self.node_id.clone());
        vars.insert("state_dir", self.resolved_state_dir().display().to_string());
        vars.insert("inbox", self.resolved_inbox().display().to_string());
        vars.insert("peers_dir", self.resolved_peers_dir().display().to_string());
        vars.insert(
            "listen",
            bound_addr
                .map(ToOwned::to_owned)
                .or_else(|| self.listen.clone())
                .unwrap_or_default(),
        );
        vars.insert("advertise", self.advertise.clone().unwrap_or_default());
        vars
    }
}

/// Locate the default `hive.toml` path (`$ANIX_HIVE_CONFIG`, `./hive.toml`,
/// `~/.config/anix-agent/hive.toml`, or legacy `~/.config/anix-hive/hive.toml` if present).
pub fn resolve_default_config_path() -> PathBuf {
    if let Ok(p) = env::var("ANIX_HIVE_CONFIG")
        && !p.trim().is_empty()
    {
        return expand_tilde(Path::new(p.trim()));
    }
    let local = PathBuf::from("hive.toml");
    if local.is_file() {
        return local;
    }
    user_config_path()
}

/// Default user-level config location (`${XDG_CONFIG_HOME:-~/.config}/anix-agent/hive.toml`),
/// transparently preserving an existing legacy `~/.config/anix-hive/hive.toml` if the new path
/// has not been created yet.
pub fn user_config_path() -> PathBuf {
    let config_root = if let Ok(xdg) = env::var("XDG_CONFIG_HOME")
        && !xdg.trim().is_empty()
    {
        Some(PathBuf::from(xdg))
    } else {
        home_dir().map(|h| h.join(".config"))
    };
    if let Some(root) = config_root {
        let primary = root.join("anix-agent/hive.toml");
        if primary.is_file() {
            return primary;
        }
        let legacy = root.join("anix-hive/hive.toml");
        if legacy.is_file() {
            return legacy;
        }
        return primary;
    }
    PathBuf::from("hive.toml")
}

/// Generate a minimal, commented starter `hive.toml` for `anix-agent hive init`.
pub fn starter_config_toml(node_id: &str) -> String {
    format!(
        r#"# anix-agent Hive configuration (loaded automatically by `anix-agent daemon`)
node_id = "{node_id}"
# state_dir = "~/.local/state/anix-agent/hive"
listen = "0.0.0.0:19001"
# advertise = "100.64.0.1:19001"
# lan_hint = "192.168.1.10:19001"
# token = "replace-with-shared-secret" # or set ANIX_HIVE_TOKEN
# seeds = ["anixh://100.64.0.5:19001"]
verbose = false

[spawner]
enabled = true
max_agents = 8

# Optional declarative deployments (`anix-agent hive plan` / `anix-agent hive apply`).
# [[deployment]]
# name = "reviewer"
# backend = "anix" # or "acp:claude" / "acp:codex" / "exec"
# agent = "review"
# capabilities = ["code.review"]
# min_replicas = 0 # 0 = Scale-to-Zero, >= 1 = resident
"#
    )
}

#[derive(Debug)]
struct ManagedExternal {
    name: String,
    program: PathBuf,
    args: Vec<String>,
    env: BTreeMap<String, String>,
    cwd: Option<PathBuf>,
    restart: bool,
    child: Option<Child>,
    next_restart_at: Option<Instant>,
}

impl ManagedExternal {
    fn spawn(&mut self) -> Result<u32, String> {
        let mut cmd = Command::new(&self.program);
        cmd.args(&self.args)
            .stdin(Stdio::null())
            .stdout(Stdio::inherit())
            .stderr(Stdio::inherit());
        if let Some(ref dir) = self.cwd {
            cmd.current_dir(dir);
        }
        for (k, v) in &self.env {
            cmd.env(k, v);
        }
        let child = cmd.spawn().map_err(|e| {
            format!(
                "failed starting service `{}` (`{}`): {e}",
                self.name,
                self.program.display()
            )
        })?;
        let pid = child.id();
        self.child = Some(child);
        self.next_restart_at = None;
        Ok(pid)
    }

    fn stop(&mut self) {
        let Some(mut child) = self.child.take() else {
            return;
        };
        #[cfg(unix)]
        {
            let pid = child.id() as libc::pid_t;
            // SAFETY: Standard POSIX SIGTERM sent to a direct child PID owned by this supervisor.
            unsafe {
                libc::kill(pid, libc::SIGTERM);
            }
        }
        #[cfg(not(unix))]
        {
            let _ = child.kill();
        }
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            match child.try_wait() {
                Ok(Some(_)) => break,
                Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(25)),
                _ => {
                    let _ = child.kill();
                    let _ = child.wait();
                    break;
                }
            }
        }
    }
}

/// Run the unified `anix-hive up` stack until `shutdown` becomes `true`.
pub fn run_stack(cfg: HiveStackConfig, shutdown: Arc<AtomicBool>) -> Result<(), String> {
    let peers_dir = cfg.resolved_peers_dir();
    fs::create_dir_all(&peers_dir)
        .map_err(|e| format!("failed creating peers_dir `{}`: {e}", peers_dir.display()))?;

    // 1. Initialize optional in-process spawner BEFORE opening the gateway so the initial peer
    //    registry immediately discovers `spawner-<node_id>.toml`.
    let spawner = if cfg.spawner.enabled {
        Some(AgentSpawner::open(cfg.to_spawner_config())?)
    } else {
        None
    };

    // 2. Open the local Hive gateway (and bind its optional Mesh HTTP server).
    let gw = match HiveGateway::open(cfg.to_daemon_config()) {
        Ok(g) => g,
        Err(err) => {
            if let Some(mut sp) = spawner {
                sp.stop_all();
            }
            return Err(err);
        }
    };

    let bound_addr_str = gw.mesh_local_addr().map(|a| a.to_string());
    let advertise_str = gw.mesh_advertise();

    // 3. Prepare external child specs (`[webui]` + enabled `[[service]]`).
    let mut externals: Vec<ManagedExternal> = Vec::new();
    let shared_env = build_shared_child_env(&cfg);

    if cfg.webui.enabled {
        let Some(entry_url) = cfg.resolved_webui_entry(bound_addr_str.as_deref()) else {
            if let Some(mut sp) = spawner {
                sp.stop_all();
            }
            return Err(
                "[webui] is enabled but neither `webui.entry`, `advertise`, nor `listen` is configured"
                    .into(),
            );
        };
        let webui_bin = resolve_external_bin(&cfg.webui.bin).ok_or_else(|| {
            format!(
                "[webui] binary `{}` not found on PATH, ~/.local/bin, or beside anix-hive",
                cfg.webui.bin.display()
            )
        })?;
        externals.push(ManagedExternal {
            name: "webui".into(),
            program: webui_bin,
            args: vec![
                "--listen".into(),
                cfg.webui.listen.clone(),
                "--entry".into(),
                entry_url,
                "--gateway".into(),
                cfg.resolved_inbox().display().to_string(),
            ],
            env: shared_env.clone(),
            cwd: None,
            restart: false,
            child: None,
            next_restart_at: None,
        });
    }

    let tpl_vars = cfg.template_vars(bound_addr_str.as_deref());
    for svc in &cfg.services {
        if !svc.enabled {
            continue;
        }
        let cmd_expanded = expand_tilde(Path::new(&render_template(&svc.command, &tpl_vars)));
        let resolved_bin = resolve_external_bin(&cmd_expanded).ok_or_else(|| {
            format!(
                "service `{}` binary `{}` not found on PATH, ~/.local/bin, or beside anix-hive",
                svc.name,
                cmd_expanded.display()
            )
        })?;
        let args = svc
            .args
            .iter()
            .map(|a| render_template(a, &tpl_vars))
            .collect();
        let mut env_map = shared_env.clone();
        for (k, v) in &svc.env {
            env_map.insert(k.clone(), render_template(v, &tpl_vars));
        }
        let cwd = svc.cwd.as_ref().map(|p| {
            expand_tilde(Path::new(&render_template(
                &p.display().to_string(),
                &tpl_vars,
            )))
        });
        externals.push(ManagedExternal {
            name: svc.name.clone(),
            program: resolved_bin,
            args,
            env: env_map,
            cwd,
            restart: svc.restart,
            child: None,
            next_restart_at: None,
        });
    }

    // 4. Launch in-process daemon & spawner threads.
    let spawner_handle: Option<JoinHandle<()>> = spawner.map(|mut sp| {
        let stop = Arc::clone(&shutdown);
        thread::spawn(move || sp.run_until(stop))
    });

    let daemon_handle: JoinHandle<()> = {
        let mut gw = gw;
        let stop = Arc::clone(&shutdown);
        thread::spawn(move || gw.run_until(stop))
    };

    // 5. Spawn external children; on any spawn error, tear everything down cleanly.
    let mut started_labels: Vec<String> = vec![format!(
        "daemon(node={}, inbox={}{})",
        cfg.node_id,
        cfg.resolved_inbox().display(),
        bound_addr_str
            .as_deref()
            .map(|a| format!(", listen={a}"))
            .unwrap_or_default()
    )];
    if cfg.spawner.enabled {
        started_labels.push(format!("spawner(max_agents={})", cfg.spawner.max_agents));
    }

    let mut spawn_err: Option<String> = None;
    for ext in &mut externals {
        match ext.spawn() {
            Ok(pid) => {
                if ext.name == "webui" {
                    started_labels.push(format!("webui(listen={}, pid={pid})", cfg.webui.listen));
                } else {
                    started_labels.push(format!("service:{}(pid={pid})", ext.name));
                }
            }
            Err(err) => {
                spawn_err = Some(err);
                break;
            }
        }
    }

    if let Some(err) = spawn_err {
        shutdown.store(true, Ordering::Release);
        for ext in &mut externals {
            ext.stop();
        }
        if let Some(h) = spawner_handle {
            let _ = h.join();
        }
        let _ = daemon_handle.join();
        return Err(err);
    }

    eprintln!(
        "anix-hive up ready: {}{}",
        started_labels.join(" · "),
        advertise_str
            .as_deref()
            .map(|a| format!(" [advertise={a}]"))
            .unwrap_or_default()
    );

    // 6. Supervise external children until SIGINT/SIGTERM or shutdown flag flips.
    while !shutdown.load(Ordering::Acquire) {
        let now = Instant::now();
        for ext in &mut externals {
            if let Some(ref mut child) = ext.child {
                if let Ok(Some(status)) = child.try_wait() {
                    eprintln!("anix-hive up: `{}` exited ({status})", ext.name);
                    ext.child = None;
                    if ext.restart {
                        ext.next_restart_at = Some(now + Duration::from_secs(2));
                    }
                }
            } else if ext.restart
                && ext.next_restart_at.is_some_and(|t| now >= t)
                && !shutdown.load(Ordering::Acquire)
            {
                match ext.spawn() {
                    Ok(pid) => eprintln!("anix-hive up: restarted `{}` (pid={pid})", ext.name),
                    Err(err) => {
                        eprintln!("anix-hive up: restart failed for `{}`: {err}", ext.name);
                        ext.next_restart_at = Some(now + Duration::from_secs(5));
                    }
                }
            }
        }
        thread::sleep(Duration::from_millis(100));
    }

    // 7. Unified graceful shutdown: stop external sidecars, then spawner (stops resident agents),
    //    then gateway daemon.
    eprintln!("anix-hive up: shutting down...");
    for ext in externals.iter_mut().rev() {
        ext.stop();
    }
    if let Some(h) = spawner_handle {
        let _ = h.join();
    }
    let _ = daemon_handle.join();
    eprintln!("anix-hive up: stopped cleanly");
    Ok(())
}

fn build_shared_child_env(cfg: &HiveStackConfig) -> BTreeMap<String, String> {
    let mut env_map = BTreeMap::new();
    env_map.insert(
        "ANIX_HIVE".into(),
        cfg.resolved_inbox().display().to_string(),
    );
    env_map.insert(
        "ANIX_HIVE_PEERS_DIR".into(),
        cfg.resolved_peers_dir().display().to_string(),
    );
    env_map.insert("ANIX_HIVE_NODE_ID".into(), cfg.node_id.clone());
    if let Some(ref tok) = cfg.token
        && !tok.trim().is_empty()
    {
        env_map.insert("ANIX_HIVE_TOKEN".into(), tok.clone());
    }
    env_map
}

fn normalize_http_entry(raw: &str) -> String {
    let trimmed = raw.trim();
    let stripped = trimmed
        .strip_prefix("http://")
        .or_else(|| trimmed.strip_prefix("https://"))
        .or_else(|| trimmed.strip_prefix("anixh://"))
        .or_else(|| trimmed.strip_prefix("hive://"))
        .unwrap_or(trimmed);
    let host_port = if let Some(port) = stripped.strip_prefix("0.0.0.0:") {
        format!("127.0.0.1:{port}")
    } else if let Some(port) = stripped.strip_prefix("[::]:") {
        format!("127.0.0.1:{port}")
    } else {
        stripped.to_owned()
    };
    if trimmed.starts_with("https://") {
        format!("https://{host_port}")
    } else {
        format!("http://{host_port}")
    }
}

fn render_template(raw: &str, vars: &BTreeMap<&'static str, String>) -> String {
    let mut out = raw.to_owned();
    for (k, v) in vars {
        let needle = format!("{{{k}}}");
        if out.contains(&needle) {
            out = out.replace(&needle, v);
        }
    }
    out
}

fn expand_tilde(path: &Path) -> PathBuf {
    let s = path.to_string_lossy();
    if s == "~"
        && let Some(home) = home_dir()
    {
        return home;
    }
    if let Some(rest) = s.strip_prefix("~/")
        && let Some(home) = home_dir()
    {
        return home.join(rest);
    }
    path.to_path_buf()
}

fn home_dir() -> Option<PathBuf> {
    env::var_os("HOME")
        .or_else(|| env::var_os("USERPROFILE"))
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

fn resolve_external_bin(spec: &Path) -> Option<PathBuf> {
    let expanded = expand_tilde(spec);
    if expanded.components().count() > 1 {
        return expanded.is_file().then_some(expanded);
    }
    let name = expanded.file_name()?.to_string_lossy().into_owned();
    #[cfg_attr(not(windows), allow(unused_mut))]
    let mut names = vec![name.clone()];
    #[cfg(windows)]
    if !name.to_ascii_lowercase().ends_with(".exe") {
        names.push(format!("{name}.exe"));
    }

    if let Some(path_var) = env::var_os("PATH") {
        for dir in env::split_paths(&path_var) {
            for candidate_name in &names {
                let cand = dir.join(candidate_name);
                if cand.is_file() {
                    return Some(cand);
                }
            }
        }
    }
    if let Some(home) = home_dir() {
        for candidate_name in &names {
            let cand = home.join(".local/bin").join(candidate_name);
            if cand.is_file() {
                return Some(cand);
            }
        }
    }
    if let Ok(exe) = env::current_exe()
        && let Some(dir) = exe.parent()
    {
        for candidate_name in &names {
            let cand = dir.join(candidate_name);
            if cand.is_file() {
                return Some(cand);
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_hive_toml_and_derives_defaults_and_templates() {
        let raw = r#"
node_id = "mac-host"
state_dir = "/tmp/hive-unit"
listen = "0.0.0.0:19001"
seeds = ["hive://100.64.0.5:19001"]

[spawner]
enabled = true
max_agents = 4

[webui]
enabled = true
listen = "127.0.0.1:19080"

[[service]]
name = "feishu"
command = "anix-channel-feishu"
args = ["run", "--gateway", "{inbox}", "--peers-dir", "{peers_dir}", "--default-target", "peer://{node_id}"]
"#;
        let cfg: HiveStackConfig = toml::from_str(raw).expect("parse hive.toml");
        assert_eq!(cfg.node_id, "mac-host");
        assert_eq!(
            cfg.resolved_inbox(),
            PathBuf::from("/tmp/hive-unit/gateway")
        );
        assert_eq!(
            cfg.resolved_peers_dir(),
            PathBuf::from("/tmp/hive-unit/peers")
        );
        assert_eq!(
            cfg.resolved_spawner_state_dir(),
            PathBuf::from("/tmp/hive-unit/spawner")
        );
        assert_eq!(
            cfg.resolved_webui_entry(None).as_deref(),
            Some("http://127.0.0.1:19001")
        );
        assert_eq!(cfg.services.len(), 1);
        let vars = cfg.template_vars(Some("0.0.0.0:19001"));
        let rendered: Vec<String> = cfg.services[0]
            .args
            .iter()
            .map(|a| render_template(a, &vars))
            .collect();
        let expected_inbox = PathBuf::from("/tmp/hive-unit")
            .join("gateway")
            .display()
            .to_string();
        let expected_peers = PathBuf::from("/tmp/hive-unit")
            .join("peers")
            .display()
            .to_string();
        assert_eq!(
            rendered,
            vec![
                "run",
                "--gateway",
                expected_inbox.as_str(),
                "--peers-dir",
                expected_peers.as_str(),
                "--default-target",
                "peer://mac-host",
            ]
        );
    }

    #[test]
    fn starter_config_round_trips_cleanly() {
        let toml_text = starter_config_toml("mac-host");
        let cfg: HiveStackConfig = toml::from_str(&toml_text).expect("starter config must parse");
        assert_eq!(cfg.node_id, "mac-host");
        assert!(cfg.spawner.enabled);
        assert!(!cfg.webui.enabled);
    }

    #[test]
    fn rejects_unknown_hive_toml_fields() {
        let bad = "node_id = \"mac\"\nunknown_typo = true\n";
        assert!(toml::from_str::<HiveStackConfig>(bad).is_err());
    }
}
