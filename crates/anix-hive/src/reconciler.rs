//! K8s/Terraform-inspired declarative `[[deployment]]` reconciler & `plan` engine for Hive.
//!
//! - Registers desired local agents dynamically via [`MeshSharedState::register_local_peer`]
//!   (never mutates user config files on disk).
//! - Supports `min_replicas = 0` (**Scale-to-Zero**): keeps the capability advertised on the
//!   cluster while consuming zero worker RAM, wakes on the first Maildir message, and idles out.
//! - Supports `min_replicas >= 1`: keeps resident workers alive and self-heals unexpected exits.
//! - Provides deterministic Terraform-style `plan` diffing against live [`TopologyPeerView`]s.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use hive_router::{Endpoint, PeerCard};
use serde::{Deserialize, Serialize};

use crate::maildir;
use crate::mesh_http::{MeshSharedState, TopologyPeerView};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RestartPolicy {
    Always,
    #[default]
    OnFailure,
    Never,
}

/// Declarative `[[deployment]]` specification in `hive.toml`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DeploymentSpec {
    pub name: String,
    /// Backend runtime: `"anix"`, `"acp:<profile>"` (e.g. `acp:claude`, `acp:codex`, `acp:agy`),
    /// `"exec"` (any external plugin/service via `command` + `args`), or `"echo"`.
    #[serde(default = "default_backend")]
    pub backend: String,
    /// Executable program for `backend = "exec"` (if set, automatically implies `exec` backend).
    #[serde(default)]
    pub command: Option<String>,
    /// Arguments passed to `command` (supports `{gateway}`, `{inbox}`, `{workdir}`, `{name}` templates).
    #[serde(default)]
    pub args: Vec<String>,
    /// Extra environment variables injected into the spawned deployment process.
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    /// Optional custom endpoint URI override (defaults to `maildir://<deployment_inbox>`).
    #[serde(default)]
    pub endpoint: Option<String>,
    #[serde(default)]
    pub agent: Option<String>,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub cwd: Option<PathBuf>,
    #[serde(default)]
    pub shell: Option<String>,
    #[serde(default)]
    pub capabilities: Vec<String>,
    #[serde(default)]
    pub labels: BTreeMap<String, String>,
    #[serde(default)]
    pub taints: Vec<String>,
    /// `0` enables Scale-to-Zero (wake on first Maildir message); `>= 1` keeps resident.
    #[serde(default)]
    pub min_replicas: u32,
    /// Idle shutdown timeout in seconds for Scale-to-Zero workers (default 300s).
    #[serde(default = "default_idle_timeout_secs")]
    pub idle_timeout_secs: u64,
    #[serde(default)]
    pub cost_tier: u8,
    #[serde(default)]
    pub restart: RestartPolicy,
    #[serde(default = "default_true")]
    pub enabled: bool,
}

fn default_backend() -> String {
    "anix".to_owned()
}

const fn default_idle_timeout_secs() -> u64 {
    300
}

const fn default_true() -> bool {
    true
}

impl DeploymentSpec {
    /// Build the normalized `PeerCard` registered into the local Hive router.
    pub fn to_peer_card(
        &self,
        inbox_dir: &Path,
        node_labels: &BTreeMap<String, String>,
    ) -> PeerCard {
        let mut labels = node_labels.clone();
        for (k, v) in &self.labels {
            labels.insert(k.clone(), v.clone());
        }
        labels.insert("deployment".into(), self.name.clone());
        let caps = if self.capabilities.is_empty() {
            vec![self.name.to_ascii_lowercase()]
        } else {
            self.capabilities.clone()
        };
        let endpoint_uri = self
            .endpoint
            .clone()
            .unwrap_or_else(|| format!("maildir://{}", inbox_dir.display()));
        PeerCard {
            id: self.name.clone(),
            endpoint: Endpoint::from(endpoint_uri),
            capabilities: caps,
            labels,
            taints: self.taints.clone(),
            is_relay: false,
            cost_tier: self.cost_tier,
            max_concurrency: 2,
            timeout_ms: 120_000,
            enabled: self.enabled,
        }
    }
}

/// Change action produced by `anix-agent hive plan`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PlanChangeKind {
    Create,
    Update,
    Destroy,
    Noop,
}

impl PlanChangeKind {
    pub const fn symbol(self) -> &'static str {
        match self {
            Self::Create => "+",
            Self::Update => "~",
            Self::Destroy => "-",
            Self::Noop => "=",
        }
    }
}

/// One diff row in a Terraform-style `hive plan`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeploymentPlanAction {
    pub name: String,
    pub kind: PlanChangeKind,
    pub detail: String,
}

/// Compute a deterministic `plan` comparing desired `[[deployment]]` entries against live peers.
pub fn compute_deployment_plan(
    desired: &[DeploymentSpec],
    live_peers: &[TopologyPeerView],
) -> Vec<DeploymentPlanAction> {
    let mut actions = Vec::new();
    let live_map: BTreeMap<&str, &TopologyPeerView> =
        live_peers.iter().map(|p| (p.id.as_str(), p)).collect();
    let mut desired_names = BTreeSet::new();

    for spec in desired {
        if !spec.enabled {
            if live_map.contains_key(spec.name.as_str()) {
                actions.push(DeploymentPlanAction {
                    name: spec.name.clone(),
                    kind: PlanChangeKind::Destroy,
                    detail: "disabled in hive.toml".into(),
                });
            }
            continue;
        }
        desired_names.insert(spec.name.as_str());
        let expected_caps: BTreeSet<String> = if spec.capabilities.is_empty() {
            [spec.name.to_ascii_lowercase()].into_iter().collect()
        } else {
            spec.capabilities
                .iter()
                .map(|c| c.to_ascii_lowercase())
                .collect()
        };
        match live_map.get(spec.name.as_str()) {
            None => {
                let scale_note = if spec.min_replicas == 0 {
                    format!("scale-to-zero, idle={}s", spec.idle_timeout_secs)
                } else {
                    format!("resident x{}", spec.min_replicas)
                };
                actions.push(DeploymentPlanAction {
                    name: spec.name.clone(),
                    kind: PlanChangeKind::Create,
                    detail: format!(
                        "backend={} caps={:?} ({scale_note})",
                        spec.backend, spec.capabilities
                    ),
                });
            }
            Some(live) => {
                let live_caps: BTreeSet<String> = live
                    .capabilities
                    .iter()
                    .map(|c| c.to_ascii_lowercase())
                    .collect();
                let mut diffs = Vec::new();
                if live_caps != expected_caps {
                    diffs.push(format!(
                        "caps {:?} -> {:?}",
                        live.capabilities, spec.capabilities
                    ));
                }
                for (k, v) in &spec.labels {
                    if live.labels.get(k) != Some(v) {
                        diffs.push(format!("label {k}={v}"));
                    }
                }
                if live.taints != spec.taints {
                    diffs.push(format!("taints {:?} -> {:?}", live.taints, spec.taints));
                }
                if diffs.is_empty() {
                    actions.push(DeploymentPlanAction {
                        name: spec.name.clone(),
                        kind: PlanChangeKind::Noop,
                        detail: format!("in sync (backend={})", spec.backend),
                    });
                } else {
                    actions.push(DeploymentPlanAction {
                        name: spec.name.clone(),
                        kind: PlanChangeKind::Update,
                        detail: diffs.join(", "),
                    });
                }
            }
        }
    }

    // Any live deployment-labeled peer missing from desired list will be destroyed.
    for peer in live_peers {
        if peer.labels.contains_key("deployment") && !desired_names.contains(peer.id.as_str()) {
            actions.push(DeploymentPlanAction {
                name: peer.id.clone(),
                kind: PlanChangeKind::Destroy,
                detail: "removed from hive.toml".into(),
            });
        }
    }

    actions.sort_by(|a, b| a.name.cmp(&b.name));
    actions
}

#[derive(Debug)]
struct ManagedDeployment {
    spec: DeploymentSpec,
    inbox_dir: PathBuf,
    work_dir: PathBuf,
    child: Option<Child>,
    last_activity: Instant,
    last_spawn_attempt: Option<Instant>,
}

/// Live reconciler controller embedded in `anix-agent daemon`.
#[derive(Debug)]
pub struct HiveReconciler {
    mesh_shared: Arc<MeshSharedState>,
    state_dir: PathBuf,
    gateway_inbox: PathBuf,
    node_labels: BTreeMap<String, String>,
    anix_bin: Option<PathBuf>,
    self_exe: Option<PathBuf>,
    managed: BTreeMap<String, ManagedDeployment>,
}

impl HiveReconciler {
    pub fn new(
        mesh_shared: Arc<MeshSharedState>,
        state_dir: PathBuf,
        gateway_inbox: PathBuf,
        node_labels: BTreeMap<String, String>,
        anix_bin: Option<PathBuf>,
    ) -> Self {
        Self {
            mesh_shared,
            state_dir,
            gateway_inbox,
            node_labels,
            anix_bin,
            self_exe: std::env::current_exe().ok(),
            managed: BTreeMap::new(),
        }
    }

    /// Reconcile running deployments against `desired` specs (idempotent; safe to call every second).
    pub fn reconcile(&mut self, desired: &[DeploymentSpec]) {
        let mut wanted_enabled: BTreeMap<String, DeploymentSpec> = BTreeMap::new();
        for spec in desired {
            if spec.enabled {
                wanted_enabled.insert(spec.name.clone(), spec.clone());
            }
        }

        // 1. Destroy removed or disabled deployments.
        let to_remove: Vec<String> = self
            .managed
            .keys()
            .filter(|name| !wanted_enabled.contains_key(*name))
            .cloned()
            .collect();
        for name in to_remove {
            if let Some(mut m) = self.managed.remove(&name) {
                stop_child(&mut m.child);
                self.mesh_shared.unregister_local_peer(&name);
            }
        }

        // 2. Create or update desired deployments.
        for (name, spec) in wanted_enabled {
            let needs_replace = self.managed.get(&name).is_some_and(|m| m.spec != spec);
            if needs_replace && let Some(mut old) = self.managed.remove(&name) {
                stop_child(&mut old.child);
            }

            if !self.managed.contains_key(&name) {
                let work_dir = self.state_dir.join("deployments").join(&name);
                let inbox_dir = work_dir.join("inbox");
                if maildir::ensure_maildir(&inbox_dir).is_err() {
                    continue;
                }
                let card = spec.to_peer_card(&inbox_dir, &self.node_labels);
                self.mesh_shared.register_local_peer(card);
                self.managed.insert(
                    name.clone(),
                    ManagedDeployment {
                        spec,
                        inbox_dir,
                        work_dir,
                        child: None,
                        last_activity: Instant::now(),
                        last_spawn_attempt: None,
                    },
                );
            }
        }

        // 3. Drive health checks, Scale-to-Zero wakeups, idle reaping, and inline `echo` backend.
        let names: Vec<String> = self.managed.keys().cloned().collect();
        for name in names {
            let Some(m) = self.managed.get_mut(&name) else {
                continue;
            };
            if m.spec.backend.eq_ignore_ascii_case("echo") {
                if let Ok(claimed) = maildir::claim_new(&m.inbox_dir) {
                    for msg in claimed {
                        let body = format!("[deployment:{name}] {}", msg.envelope.body);
                        if let Some(ref rt) = msg.envelope.headers.reply_to {
                            let _ = maildir::deliver_reply(
                                Path::new(rt),
                                msg.envelope.message_id(),
                                &name,
                                0,
                                &body,
                            );
                        }
                        maildir::archive_done(&m.inbox_dir, &msg.filename);
                        m.last_activity = Instant::now();
                    }
                }
                continue;
            }

            // Reap exited child if any.
            let mut exited_cleanly = false;
            if let Some(ref mut ch) = m.child
                && let Ok(Some(status)) = ch.try_wait()
            {
                exited_cleanly = status.success();
                m.child = None;
            }

            let has_pending_mail = maildir_has_new(&m.inbox_dir);
            if has_pending_mail {
                m.last_activity = Instant::now();
            }

            // Idle shutdown for scale-to-zero deployments (for backends without native --idle-timeout).
            if m.spec.min_replicas == 0
                && m.spec.idle_timeout_secs > 0
                && m.child.is_some()
                && !has_pending_mail
                && m.last_activity.elapsed() >= Duration::from_secs(m.spec.idle_timeout_secs)
            {
                stop_child(&mut m.child);
                continue;
            }

            let should_spawn = if m.child.is_some() {
                false
            } else if m.spec.min_replicas >= 1 {
                match m.spec.restart {
                    RestartPolicy::Always => true,
                    RestartPolicy::OnFailure => !exited_cleanly || m.last_spawn_attempt.is_none(),
                    RestartPolicy::Never => m.last_spawn_attempt.is_none(),
                }
            } else {
                // Scale-to-Zero: wake immediately when Maildir has pending messages.
                has_pending_mail
            };

            if should_spawn {
                let cooled_down = m
                    .last_spawn_attempt
                    .is_none_or(|t| t.elapsed() >= Duration::from_secs(2));
                if cooled_down {
                    m.last_spawn_attempt = Some(Instant::now());
                    if let Ok(child) = spawn_deployment_worker(
                        &m.spec,
                        &m.work_dir,
                        &m.inbox_dir,
                        &self.gateway_inbox,
                        self.anix_bin.as_deref(),
                        self.self_exe.as_deref(),
                    ) {
                        m.child = Some(child);
                        m.last_activity = Instant::now();
                    }
                }
            }
        }
    }

    pub fn shutdown(&mut self) {
        let names: Vec<String> = self.managed.keys().cloned().collect();
        for name in names {
            if let Some(mut m) = self.managed.remove(&name) {
                stop_child(&mut m.child);
                self.mesh_shared.unregister_local_peer(&name);
            }
        }
    }
}

fn maildir_has_new(inbox_dir: &Path) -> bool {
    let new_dir = inbox_dir.join("new");
    fs::read_dir(new_dir)
        .ok()
        .is_some_and(|mut it| it.any(|entry| entry.is_ok()))
}

fn stop_child(child: &mut Option<Child>) {
    if let Some(mut ch) = child.take() {
        #[cfg(unix)]
        unsafe {
            libc::kill(ch.id() as libc::pid_t, libc::SIGTERM);
        }
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline {
            if matches!(ch.try_wait(), Ok(Some(_))) {
                return;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        let _ = ch.kill();
        let _ = ch.wait();
    }
}

fn spawn_deployment_worker(
    spec: &DeploymentSpec,
    work_dir: &Path,
    inbox_dir: &Path,
    gateway_inbox: &Path,
    anix_bin: Option<&Path>,
    self_exe: Option<&Path>,
) -> std::io::Result<Child> {
    let cwd = spec
        .cwd
        .clone()
        .filter(|p| p.is_dir())
        .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| work_dir.to_path_buf()));
    let log_file = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(work_dir.join("worker.log"))?;

    if spec.backend.eq_ignore_ascii_case("exec") || spec.command.is_some() {
        let raw_cmd = spec.command.as_deref().ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!(
                    "deployment `{}` uses `exec` backend without `command`",
                    spec.name
                ),
            )
        })?;
        let program = resolve_exec_bin(raw_cmd, self_exe);
        let gw_str = gateway_inbox.display().to_string();
        let inbox_str = inbox_dir.display().to_string();
        let work_str = work_dir.display().to_string();
        let expanded_args: Vec<String> = spec
            .args
            .iter()
            .map(|a| {
                a.replace("{gateway}", &gw_str)
                    .replace("{inbox}", &inbox_str)
                    .replace("{workdir}", &work_str)
                    .replace("{name}", &spec.name)
            })
            .collect();
        let stdout_log = log_file
            .try_clone()
            .map(Stdio::from)
            .unwrap_or_else(|_| Stdio::null());
        let mut cmd = Command::new(program);
        cmd.current_dir(&cwd)
            .args(&expanded_args)
            .env("ANIX_HIVE", gateway_inbox)
            .env("ANIX_HIVE_INBOX", inbox_dir)
            .env("ANIX_HIVE_PEER_ID", &spec.name)
            .env("ANIX_HIVE_MANAGED", "1")
            .envs(&spec.env)
            .stdin(Stdio::null())
            .stdout(stdout_log)
            .stderr(Stdio::from(log_file));
        return cmd.spawn();
    }

    if let Some(profile) = spec.backend.strip_prefix("acp:") {
        let exe = self_exe
            .map(Path::to_path_buf)
            .or_else(|| std::env::current_exe().ok())
            .ok_or_else(|| std::io::Error::other("cannot resolve anix-agent executable"))?;
        let mut cmd = Command::new(exe);
        cmd.current_dir(&cwd)
            .args([
                "acp",
                "bridge",
                "--profile",
                profile,
                "--inbox",
                &inbox_dir.display().to_string(),
                "--cwd",
                &cwd.display().to_string(),
                "--worker-id",
                &spec.name,
                "--permission",
                "readonly",
                "--poll-ms",
                "50",
            ])
            .env("ANIX_HIVE", gateway_inbox)
            .env("ANIX_HIVE_MANAGED", "1")
            .envs(&spec.env)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::from(log_file));
        if let Some(ref model) = spec.model {
            cmd.args(["--model", model]);
        }
        return cmd.spawn();
    }

    let anix = anix_bin
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("anix"));
    let wal_path = work_dir.join("deployment.wal.jsonl");
    let idle = if spec.min_replicas == 0 {
        spec.idle_timeout_secs
    } else {
        0
    };
    let mut cmd = Command::new(anix);
    cmd.current_dir(&cwd)
        .args([
            "--inbox",
            &inbox_dir.display().to_string(),
            "--idle-timeout",
            &idle.to_string(),
            "--inbox-debounce-ms",
            "50",
            "-c",
            &wal_path.display().to_string(),
            "--shell",
            spec.shell.as_deref().unwrap_or("msh"),
        ])
        .env("ANIX_HIVE", gateway_inbox)
        .env("ANIX_HIVE_MANAGED", "1")
        .envs(&spec.env)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::from(log_file));
    if let Some(ref model) = spec.model {
        cmd.args(["--model", model]);
    }
    if let Some(ref agent) = spec.agent {
        cmd.arg(agent);
    }
    cmd.spawn()
}

fn resolve_exec_bin(raw: &str, self_exe: Option<&Path>) -> PathBuf {
    let home_dir = || {
        std::env::var_os("HOME")
            .filter(|v| !v.is_empty())
            .or_else(|| std::env::var_os("USERPROFILE").filter(|v| !v.is_empty()))
    };
    let p = Path::new(raw);
    if p.is_absolute() || raw.contains('/') || raw.contains('\\') {
        if let Some(rest) = raw.strip_prefix("~/")
            && let Some(home) = home_dir()
        {
            return PathBuf::from(home).join(rest);
        }
        return p.to_path_buf();
    }
    if let Some(sibling_dir) = self_exe.and_then(Path::parent) {
        let candidate = sibling_dir.join(raw);
        if candidate.is_file() {
            return candidate;
        }
    }
    if let Some(home) = home_dir() {
        let local_bin = PathBuf::from(home).join(".local").join("bin").join(raw);
        if local_bin.is_file() {
            return local_bin;
        }
    }
    PathBuf::from(raw)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn terraform_style_plan_detects_create_update_noop_and_destroy() {
        let desired = vec![
            DeploymentSpec {
                name: "rust-audit".into(),
                backend: "anix".into(),
                command: None,
                args: Vec::new(),
                env: BTreeMap::new(),
                endpoint: None,
                agent: None,
                model: None,
                cwd: None,
                shell: None,
                capabilities: vec!["rust.audit".into()],
                labels: BTreeMap::new(),
                taints: Vec::new(),
                min_replicas: 0,
                idle_timeout_secs: 300,
                cost_tier: 0,
                restart: RestartPolicy::OnFailure,
                enabled: true,
            },
            DeploymentSpec {
                name: "feishu-bot".into(),
                backend: "echo".into(),
                command: None,
                args: Vec::new(),
                env: BTreeMap::new(),
                endpoint: None,
                agent: None,
                model: None,
                cwd: None,
                shell: None,
                capabilities: vec!["notify.feishu".into(), "chat.feishu".into()],
                labels: BTreeMap::new(),
                taints: Vec::new(),
                min_replicas: 1,
                idle_timeout_secs: 0,
                cost_tier: 0,
                restart: RestartPolicy::Always,
                enabled: true,
            },
        ];

        let mut old_labels = BTreeMap::new();
        old_labels.insert("deployment".into(), "old-worker".into());
        let mut feishu_labels = BTreeMap::new();
        feishu_labels.insert("deployment".into(), "feishu-bot".into());

        let live = vec![
            TopologyPeerView {
                id: "feishu-bot".into(),
                endpoint: "maildir:///tmp/f".into(),
                scheme: "maildir".into(),
                capabilities: vec!["notify.feishu".into()], // missing chat.feishu -> Update
                labels: feishu_labels,
                taints: Vec::new(),
                is_relay: false,
                dynamic: true,
                enabled: true,
                cost_tier: 0,
                max_concurrency: 2,
                inflight: 0,
                ewma_latency_ms: 0.0,
                successes: 0,
                failures: 0,
                pheromones: BTreeMap::new(),
            },
            TopologyPeerView {
                id: "old-worker".into(),
                endpoint: "maildir:///tmp/old".into(),
                scheme: "maildir".into(),
                capabilities: vec!["legacy".into()],
                labels: old_labels,
                taints: Vec::new(),
                is_relay: false,
                dynamic: true,
                enabled: true,
                cost_tier: 0,
                max_concurrency: 2,
                inflight: 0,
                ewma_latency_ms: 0.0,
                successes: 0,
                failures: 0,
                pheromones: BTreeMap::new(),
            },
        ];

        let plan = compute_deployment_plan(&desired, &live);
        assert_eq!(plan.len(), 3);
        assert_eq!(plan[0].name, "feishu-bot");
        assert_eq!(plan[0].kind, PlanChangeKind::Update);
        assert_eq!(plan[1].name, "old-worker");
        assert_eq!(plan[1].kind, PlanChangeKind::Destroy);
        assert_eq!(plan[2].name, "rust-audit");
        assert_eq!(plan[2].kind, PlanChangeKind::Create);
    }

    #[test]
    fn parses_exec_plugin_deployment_spec() {
        let raw = r#"
name = "channel-feishu"
command = "anix-channel-feishu"
args = ["run", "--gateway", "{gateway}", "--egress", "{inbox}"]
capabilities = ["notify.feishu", "im.feishu"]
min_replicas = 1
[env]
RUST_LOG = "info"
"#;
        let spec: DeploymentSpec = toml::from_str(raw).expect("exec deployment must parse");
        assert_eq!(spec.command.as_deref(), Some("anix-channel-feishu"));
        assert_eq!(spec.args.len(), 5);
        assert_eq!(spec.env.get("RUST_LOG").map(String::as_str), Some("info"));
        assert_eq!(spec.min_replicas, 1);
    }
}
