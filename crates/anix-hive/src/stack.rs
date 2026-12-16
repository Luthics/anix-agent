//! Hive configuration schema (`hive.toml`) and shutdown signal helper.

use std::collections::BTreeMap;
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::daemon::DaemonConfig;
use crate::reconciler::DeploymentSpec;
use crate::spawner::SpawnerConfig;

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
    /// Optional additional cluster Relay/DERP hub URLs for multi-Relay redundancy & auto-failover.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub relays: Vec<String>,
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
    /// Declarative local agent deployments reconciled by `anix-agent daemon` (supports Scale-to-Zero).
    #[serde(default, skip_serializing_if = "Vec::is_empty", rename = "deployment")]
    pub deployments: Vec<DeploymentSpec>,
    /// Retired legacy `[webui]` section retained for backward-compatible parsing of older `hive.toml` files.
    #[serde(default, skip_serializing, rename = "webui")]
    _legacy_webui: Option<toml::Value>,
    /// Retired legacy `[[service]]` section retained for backward-compatible parsing of older `hive.toml` files.
    #[serde(default, skip_serializing, rename = "service")]
    _legacy_service: Option<toml::Value>,
    /// Retired legacy `[llm]` egress section retained for backward-compatible parsing of older `hive.toml` files.
    #[serde(default, skip_serializing, rename = "llm")]
    _legacy_llm: Option<toml::Value>,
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
    if let Some(home) = workbench_proto::discover_home_dir() {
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
            extra_relays: self.relays.clone(),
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
}

/// Locate the default `hive.toml` path (`$ANIX_HIVE_CONFIG`, `./hive.toml`, or
/// `${XDG_CONFIG_HOME:-~/.config}/anix-agent/hive.toml`).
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

/// Default user-level config location (`${XDG_CONFIG_HOME:-~/.config}/anix-agent/hive.toml`).
pub fn user_config_path() -> PathBuf {
    let config_root = if let Ok(xdg) = env::var("XDG_CONFIG_HOME")
        && !xdg.trim().is_empty()
    {
        Some(PathBuf::from(xdg))
    } else {
        workbench_proto::discover_home_dir().map(|h| h.join(".config"))
    };
    if let Some(root) = config_root {
        return root.join("anix-agent/hive.toml");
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

fn expand_tilde(path: &Path) -> PathBuf {
    let Some(home) = workbench_proto::discover_home_dir() else {
        return path.to_path_buf();
    };
    workbench_proto::expand_tilde(&path.to_string_lossy(), &home)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_hive_toml_and_derives_defaults() {
        let raw = r#"
node_id = "mac-host"
state_dir = "/tmp/hive-unit"
listen = "0.0.0.0:19001"
seeds = ["anixh://100.64.0.5:19001"]

[spawner]
enabled = true
max_agents = 4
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
    }

    #[test]
    fn starter_config_round_trips_cleanly() {
        let toml_text = starter_config_toml("mac-host");
        let cfg: HiveStackConfig = toml::from_str(&toml_text).expect("starter config must parse");
        assert_eq!(cfg.node_id, "mac-host");
        assert!(cfg.spawner.enabled);
    }

    #[test]
    fn rejects_unknown_hive_toml_fields() {
        let bad = "node_id = \"mac\"\nunknown_typo = true\n";
        assert!(toml::from_str::<HiveStackConfig>(bad).is_err());
    }

    #[test]
    fn ignores_retired_legacy_sections_webui_service_and_llm() {
        let legacy = r#"
node_id = "luthicszhao-mb3"
listen = "0.0.0.0:19001"
relay = "http://49.234.221.216:39777"

[spawner]
enabled = true
max_agents = 8

[webui]
enabled = false
listen = "0.0.0.0:19080"
bin = "anix-hive-webui"

[[service]]
name = "feishu"
command = "anix-channel-feishu"

[llm]
enabled = false
"#;
        let cfg: HiveStackConfig = toml::from_str(legacy)
            .expect("legacy hive.toml with [webui]/[service]/[llm] must parse");
        assert_eq!(cfg.node_id, "luthicszhao-mb3");
        assert_eq!(cfg.relay.as_deref(), Some("http://49.234.221.216:39777"));
        assert!(cfg.spawner.enabled);
    }
}
