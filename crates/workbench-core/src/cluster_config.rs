//! Leaderless Cluster Config Baseline, Per-Node Override/Pin Policy, and Bounded Rollback Snapshots.
//!
//! Manages three clear configuration layers across both local and remote Hive nodes:
//! - **Anix Kernel (`anix`)**: `~/.config/anix/config.toml` (`[defaults]`, `[compact]`) +
//!   `~/.config/anix-agent/models.toml`
//! - **Providers (`providers`)**: `~/.config/anix/config.toml` (`[providers.*]`) with write-only
//!   secrets (API keys never enter browser responses; daemon-to-daemon only over APQT/1 or Blind-E2E
//!   `anixr://` Relay)
//! - **Agent (`agent`)**: `~/.config/anix-agent/config.json` + `~/.config/anix-agent/agents/*.agent`
//!
//! Storage bounds:
//! - Rollback snapshots are strictly capped at [`MAX_CONFIG_SNAPSHOTS`] (5) per node.
//! - Custom `.agent` files are capped at [`MAX_AGENT_FILES`] (32) and [`MAX_AGENT_FILE_BYTES`] (64 KiB).

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use toml_edit::{DocumentMut, Item, Table, value};
use uuid::Uuid;

use crate::config::AgentConfig;
use crate::models::ModelsFile;
use crate::node_config::{
    AgentPrefsView, AnixDefaultsView, ProviderConfigView, ProviderUpsertRequest,
    ProvidersUpdateRequest, mask_secret_hint, read_anix_config_view, read_provider_for_daemon_sync,
    update_anix_config, write_file_atomic_0600,
};
use crate::session::now_rfc3339;

/// Maximum number of local rollback snapshots retained per node (strictly bounded).
pub const MAX_CONFIG_SNAPSHOTS: usize = 5;
/// Maximum number of custom `.agent` files managed/synced per node.
pub const MAX_AGENT_FILES: usize = 32;
/// Maximum size in bytes of a single custom `.agent` file (64 KiB).
pub const MAX_AGENT_FILE_BYTES: usize = 64 * 1024;
/// Maximum size in bytes of `models.toml` (256 KiB).
pub const MAX_MODELS_TOML_BYTES: usize = 256 * 1024;

fn default_true() -> bool {
    true
}

// ─────────────────────────────── Paths ───────────────────────────────

fn xdg_config_root() -> PathBuf {
    workbench_proto::xdg_config_root().unwrap_or_else(|| PathBuf::from(".config"))
}

fn xdg_state_root() -> PathBuf {
    workbench_proto::xdg_state_root().unwrap_or_else(|| PathBuf::from(".local").join("state"))
}

/// All filesystem paths owned by a node's config manager (injectable in tests).
#[derive(Debug, Clone)]
pub struct NodeConfigPaths {
    pub anix_config: PathBuf,
    pub models_toml: PathBuf,
    pub agent_config: PathBuf,
    pub agents_dir: PathBuf,
    pub sync_state: PathBuf,
    pub snapshots: PathBuf,
    pub cluster_baseline: PathBuf,
}

impl NodeConfigPaths {
    pub fn default_with_anix_path(anix_config: PathBuf) -> Self {
        let agent_cfg_dir = xdg_config_root().join("anix-agent");
        let agent_state_dir = xdg_state_root().join("anix-agent");
        Self {
            anix_config,
            models_toml: agent_cfg_dir.join("models.toml"),
            agent_config: agent_cfg_dir.join("config.json"),
            agents_dir: agent_cfg_dir.join("agents"),
            sync_state: agent_cfg_dir.join("config-sync.json"),
            snapshots: agent_state_dir.join("config-snapshots.json"),
            cluster_baseline: agent_state_dir.join("cluster-config-baseline.json"),
        }
    }
}

// ─────────────────────────────── Anix Compact & Custom Agents ───────────────────────────────

/// Layer 1 `[compact]` section of `~/.config/anix/config.toml`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AnixCompactView {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt_file: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bin: Option<String>,
}

/// Custom `.agent` file metadata + content (`~/.config/anix-agent/agents/<name>`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentFileView {
    pub name: String,
    pub content: String,
    pub bytes: usize,
}

/// Request for `PUT /api/config/anix` (defaults + compact + optional `models.toml`).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AnixConfigUpdateRequest {
    #[serde(default)]
    pub defaults: Option<AnixDefaultsView>,
    #[serde(default)]
    pub compact: Option<AnixCompactView>,
    #[serde(default)]
    pub models_toml: Option<String>,
}

/// Request for `PUT /api/config/agents/{name}`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentFileUpdateRequest {
    pub content: String,
}

pub fn validate_agent_filename(name: &str) -> Result<String, String> {
    let t = name.trim();
    if t.is_empty() || t.len() > 64 {
        return Err("agent filename must be 1..=64 characters".into());
    }
    if !t.ends_with(".agent") {
        return Err(format!("agent filename `{t}` must end with `.agent`"));
    }
    if t.contains('/') || t.contains('\\') || t.contains("..") {
        return Err(format!("invalid path separator in agent filename `{t}`"));
    }
    if !t
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'))
    {
        return Err(format!(
            "invalid agent filename `{t}` (allowed: A-Z, a-z, 0-9, ., -, _)"
        ));
    }
    Ok(t.to_owned())
}

pub fn read_anix_compact_view(path: &Path) -> Result<AnixCompactView, String> {
    let raw = match fs::read_to_string(path) {
        Ok(s) => s,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(AnixCompactView::default()),
        Err(e) => return Err(format!("failed reading `{}`: {e}", path.display())),
    };
    let doc: toml::Value =
        toml::from_str(&raw).map_err(|e| format!("invalid TOML in `{}`: {e}", path.display()))?;
    let Some(c) = doc.get("compact").and_then(|v| v.as_table()) else {
        return Ok(AnixCompactView::default());
    };
    let str_opt = |k: &str| {
        c.get(k)
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
    };
    Ok(AnixCompactView {
        model: str_opt("model"),
        prompt: str_opt("prompt"),
        prompt_file: str_opt("prompt_file"),
        bin: str_opt("bin"),
    })
}

pub fn update_anix_compact_config(
    path: &Path,
    compact: &AnixCompactView,
) -> Result<String, String> {
    if let Some(ref b) = compact.bin {
        let t = b.trim();
        if !t.is_empty() && (t.contains('\n') || t.contains('\r')) {
            return Err("invalid newline in compact.bin".into());
        }
    }
    let existing = match fs::read_to_string(path) {
        Ok(s) => s,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(format!("failed reading `{}`: {e}", path.display())),
    };
    let mut doc = existing
        .parse::<DocumentMut>()
        .map_err(|e| format!("failed parsing `{}`: {e}", path.display()))?;

    let all_empty = compact.model.as_deref().is_none_or(|s| s.trim().is_empty())
        && compact
            .prompt
            .as_deref()
            .is_none_or(|s| s.trim().is_empty())
        && compact
            .prompt_file
            .as_deref()
            .is_none_or(|s| s.trim().is_empty())
        && compact.bin.as_deref().is_none_or(|s| s.trim().is_empty());

    if all_empty {
        if doc.contains_key("compact")
            && let Some(tbl) = doc["compact"].as_table_mut()
        {
            for k in ["model", "prompt", "prompt_file", "bin"] {
                tbl.remove(k);
            }
        }
    } else {
        if !doc.contains_key("compact") {
            doc["compact"] = Item::Table(Table::new());
        }
        let tbl = doc["compact"]
            .as_table_mut()
            .ok_or_else(|| "`compact` in config.toml is not a table".to_owned())?;
        let mut set_or_rm = |k: &str, v: &Option<String>| match v.as_deref().map(str::trim) {
            Some(s) if !s.is_empty() => tbl[k] = value(s),
            _ => {
                tbl.remove(k);
            }
        };
        set_or_rm("model", &compact.model);
        set_or_rm("prompt", &compact.prompt);
        set_or_rm("prompt_file", &compact.prompt_file);
        set_or_rm("bin", &compact.bin);
    }

    let rendered = doc.to_string();
    let _: toml::Value =
        toml::from_str(&rendered).map_err(|e| format!("generated invalid TOML: {e}"))?;
    write_file_atomic_0600(path, rendered.as_bytes())?;
    Ok("compact".to_owned())
}

pub fn read_models_toml_raw(path: &Path) -> String {
    fs::read_to_string(path).unwrap_or_default()
}

pub fn write_models_toml_validated(path: &Path, raw: &str) -> Result<(), String> {
    if raw.len() > MAX_MODELS_TOML_BYTES {
        return Err(format!(
            "models.toml exceeds max size ({} bytes > {MAX_MODELS_TOML_BYTES})",
            raw.len()
        ));
    }
    if !raw.trim().is_empty() {
        let (_, warning) = ModelsFile::parse_toml(raw, Some(path));
        if let Some(err) = warning {
            return Err(err);
        }
    }
    write_file_atomic_0600(path, raw.as_bytes())
}

pub fn list_agent_files(dir: &Path) -> Vec<AgentFileView> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in entries.flatten() {
        let p = entry.path();
        if !p.is_file() {
            continue;
        }
        let Some(name) = p.file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        if validate_agent_filename(name).is_err() {
            continue;
        }
        let Ok(content) = fs::read_to_string(&p) else {
            continue;
        };
        if content.len() > MAX_AGENT_FILE_BYTES {
            continue;
        }
        let bytes = content.len();
        out.push(AgentFileView {
            name: name.to_owned(),
            content,
            bytes,
        });
        if out.len() >= MAX_AGENT_FILES {
            break;
        }
    }
    out.sort_by(|a, b| a.name.cmp(&b.name));
    out
}

pub fn save_agent_file(dir: &Path, name: &str, content: &str) -> Result<String, String> {
    let valid_name = validate_agent_filename(name)?;
    if content.len() > MAX_AGENT_FILE_BYTES {
        return Err(format!(
            "agent file `{valid_name}` exceeds max size ({} > {MAX_AGENT_FILE_BYTES} bytes)",
            content.len()
        ));
    }
    let target = dir.join(&valid_name);
    if !target.is_file() && list_agent_files(dir).len() >= MAX_AGENT_FILES {
        return Err(format!(
            "cannot exceed {MAX_AGENT_FILES} custom .agent files per node"
        ));
    }
    write_file_atomic_0600(&target, content.as_bytes())?;
    Ok(valid_name)
}

pub fn delete_agent_file(dir: &Path, name: &str) -> Result<bool, String> {
    let valid_name = validate_agent_filename(name)?;
    let target = dir.join(&valid_name);
    if !target.is_file() {
        return Ok(false);
    }
    fs::remove_file(&target)
        .map_err(|e| format!("failed deleting agent file `{valid_name}`: {e}"))?;
    Ok(true)
}

// ─────────────────────────────── Per-Node Sync Policy & Overrides ───────────────────────────────

/// Per-node auto-sync toggles and override pins (`~/.config/anix-agent/config-sync.json`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct NodeSyncPolicy {
    pub auto_sync_anix: bool,
    pub auto_sync_providers: bool,
    pub auto_sync_agent: bool,
    /// Preserve local `[defaults].shell` when syncing `anix` (true by default for cross-OS safety).
    #[serde(default = "default_true")]
    pub pin_local_shell: bool,
    /// Provider names pinned to local overrides (never overwritten by Cluster Baseline).
    pub pinned_providers: Vec<String>,
    /// Custom `.agent` filenames pinned to local overrides (e.g. `default.agent`).
    pub pinned_agents: Vec<String>,
}

impl Default for NodeSyncPolicy {
    fn default() -> Self {
        Self {
            auto_sync_anix: false,
            auto_sync_providers: false,
            auto_sync_agent: false,
            pin_local_shell: true,
            pinned_providers: Vec::new(),
            pinned_agents: Vec::new(),
        }
    }
}

impl NodeSyncPolicy {
    pub fn any_auto_sync(&self) -> bool {
        self.auto_sync_anix || self.auto_sync_providers || self.auto_sync_agent
    }

    pub fn normalize(&mut self) {
        let mut pp: BTreeSet<String> = self
            .pinned_providers
            .iter()
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
            .collect();
        self.pinned_providers = pp.iter().cloned().collect();
        pp.clear();

        let pa: BTreeSet<String> = self
            .pinned_agents
            .iter()
            .filter_map(|s| validate_agent_filename(s).ok())
            .collect();
        self.pinned_agents = pa.into_iter().collect();
    }
}

/// Full per-node sync status + policy persisted in `config-sync.json`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct NodeSyncState {
    pub policy: NodeSyncPolicy,
    pub applied_cluster_rev: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub applied_from_node: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_sync_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_sync_summary: Option<String>,
}

pub fn load_node_sync_state(path: &Path) -> NodeSyncState {
    let Ok(raw) = fs::read_to_string(path) else {
        return NodeSyncState::default();
    };
    let mut st: NodeSyncState = serde_json::from_str(&raw).unwrap_or_default();
    st.policy.normalize();
    st
}

pub fn save_node_sync_state(path: &Path, state: &NodeSyncState) -> Result<(), String> {
    let mut normalized = state.clone();
    normalized.policy.normalize();
    let bytes = serde_json::to_vec_pretty(&normalized)
        .map_err(|e| format!("encode config-sync.json: {e}"))?;
    write_file_atomic_0600(path, &bytes)
}

// ─────────────────────────────── Bounded Rollback Snapshots ───────────────────────────────

/// Redacted metadata for a rollback snapshot returned to browsers (zero secrets).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConfigSnapshotSummary {
    pub id: String,
    pub ts: String,
    pub reason: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_rev: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ConfigSnapshotRecord {
    id: String,
    ts: String,
    reason: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    source_rev: Option<u64>,
    #[serde(default)]
    anix_config_toml: Option<String>,
    #[serde(default)]
    models_toml: Option<String>,
    #[serde(default)]
    agent_config_json: Option<String>,
    #[serde(default)]
    agents: BTreeMap<String, String>,
}

fn load_snapshot_records(path: &Path) -> Vec<ConfigSnapshotRecord> {
    let Ok(raw) = fs::read_to_string(path) else {
        return Vec::new();
    };
    serde_json::from_str(&raw).unwrap_or_default()
}

fn save_snapshot_records(path: &Path, records: &[ConfigSnapshotRecord]) -> Result<(), String> {
    let bytes = serde_json::to_vec(records).map_err(|e| format!("encode config snapshots: {e}"))?;
    write_file_atomic_0600(path, &bytes)
}

/// List available bounded rollback snapshots (newest first, redacted — zero secrets).
pub fn list_config_snapshots(paths: &NodeConfigPaths) -> Vec<ConfigSnapshotSummary> {
    load_snapshot_records(&paths.snapshots)
        .into_iter()
        .rev()
        .map(|r| ConfigSnapshotSummary {
            id: r.id,
            ts: r.ts,
            reason: r.reason,
            source_rev: r.source_rev,
        })
        .collect()
}

/// Capture current local config files into the bounded ring buffer (max [`MAX_CONFIG_SNAPSHOTS`]).
pub fn capture_config_snapshot(
    paths: &NodeConfigPaths,
    reason: &str,
    source_rev: Option<u64>,
) -> Result<ConfigSnapshotSummary, String> {
    let mut records = load_snapshot_records(&paths.snapshots);
    let mut agents = BTreeMap::new();
    for f in list_agent_files(&paths.agents_dir) {
        agents.insert(f.name, f.content);
    }
    let rec = ConfigSnapshotRecord {
        id: format!("snap-{}", &Uuid::new_v4().simple().to_string()[..10]),
        ts: now_rfc3339(),
        reason: reason.to_owned(),
        source_rev,
        anix_config_toml: fs::read_to_string(&paths.anix_config).ok(),
        models_toml: fs::read_to_string(&paths.models_toml).ok(),
        agent_config_json: fs::read_to_string(&paths.agent_config).ok(),
        agents,
    };
    let summary = ConfigSnapshotSummary {
        id: rec.id.clone(),
        ts: rec.ts.clone(),
        reason: rec.reason.clone(),
        source_rev: rec.source_rev,
    };
    records.push(rec);
    if records.len() > MAX_CONFIG_SNAPSHOTS {
        let drop_n = records.len() - MAX_CONFIG_SNAPSHOTS;
        records.drain(..drop_n);
    }
    save_snapshot_records(&paths.snapshots, &records)?;
    Ok(summary)
}

/// Restore a previously captured rollback snapshot atomically (`0600`).
pub fn restore_config_snapshot(
    paths: &NodeConfigPaths,
    snapshot_id: &str,
) -> Result<String, String> {
    let records = load_snapshot_records(&paths.snapshots);
    let target = records
        .into_iter()
        .find(|r| r.id == snapshot_id)
        .ok_or_else(|| format!("rollback snapshot `{snapshot_id}` not found"))?;

    // Validate before touching disk so a corrupted snapshot can never brick local config.
    if let Some(ref raw) = target.anix_config_toml {
        let _: toml::Value =
            toml::from_str(raw).map_err(|e| format!("snapshot anix config invalid TOML: {e}"))?;
    }
    if let Some(ref raw) = target.models_toml
        && !raw.trim().is_empty()
    {
        let (_, w) = ModelsFile::parse_toml(raw, Some(&paths.models_toml));
        if let Some(err) = w {
            return Err(format!("snapshot models.toml invalid: {err}"));
        }
    }
    if let Some(ref raw) = target.agent_config_json {
        let _: AgentConfig =
            serde_json::from_str(raw).map_err(|e| format!("snapshot config.json invalid: {e}"))?;
    }

    // Save pre-rollback safety point so the user can even undo a rollback.
    let _ = capture_config_snapshot(paths, &format!("pre-rollback:{snapshot_id}"), None);

    match target.anix_config_toml {
        Some(ref raw) => write_file_atomic_0600(&paths.anix_config, raw.as_bytes())?,
        None => {
            let _ = fs::remove_file(&paths.anix_config);
        }
    }
    match target.models_toml {
        Some(ref raw) => write_file_atomic_0600(&paths.models_toml, raw.as_bytes())?,
        None => {
            let _ = fs::remove_file(&paths.models_toml);
        }
    }
    if let Some(ref raw) = target.agent_config_json {
        write_file_atomic_0600(&paths.agent_config, raw.as_bytes())?;
    }
    // Reconcile `.agent` files to match snapshot exactly (remove files added after snapshot).
    for existing in list_agent_files(&paths.agents_dir) {
        if !target.agents.contains_key(&existing.name) {
            let _ = delete_agent_file(&paths.agents_dir, &existing.name);
        }
    }
    for (name, content) in &target.agents {
        let _ = save_agent_file(&paths.agents_dir, name, content);
    }
    Ok(format!("restored {snapshot_id} ({})", target.reason))
}

// ─────────────────────────────── Decentralized Cluster Baseline ───────────────────────────────

/// Lightweight ~120-byte version metadata exchanged during periodic peer convergence polls.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClusterConfigMeta {
    pub rev: u64,
    #[serde(default)]
    pub updated_at: String,
    #[serde(default)]
    pub source_node: String,
    #[serde(default)]
    pub has_anix: bool,
    #[serde(default)]
    pub has_providers: bool,
    #[serde(default)]
    pub has_agent: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ClusterAnixBundle {
    pub defaults: AnixDefaultsView,
    #[serde(default)]
    pub compact: AnixCompactView,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub models_toml: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ClusterAgentBundle {
    pub prefs: AgentPrefsView,
    #[serde(default)]
    pub agents: BTreeMap<String, String>,
}

/// Full daemon-to-daemon Cluster Baseline bundle persisted with `0600`.
/// **NEVER serialize this directly to browser HTTP GET responses** — use [`ClusterBaselineView`].
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ClusterConfigBundle {
    pub rev: u64,
    pub updated_at: String,
    pub source_node: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub anix: Option<ClusterAnixBundle>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub providers: Option<Vec<ProviderUpsertRequest>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<ClusterAgentBundle>,
}

/// Secret-free Cluster Baseline view safe for browser/WebUI responses.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ClusterBaselineView {
    pub rev: u64,
    pub updated_at: String,
    pub source_node: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub anix: Option<ClusterAnixBundle>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub providers: Option<Vec<ProviderConfigView>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<ClusterAgentBundle>,
}

impl ClusterConfigBundle {
    pub fn meta(&self) -> ClusterConfigMeta {
        ClusterConfigMeta {
            rev: self.rev,
            updated_at: self.updated_at.clone(),
            source_node: self.source_node.clone(),
            has_anix: self.anix.is_some(),
            has_providers: self.providers.is_some(),
            has_agent: self.agent.is_some(),
        }
    }

    /// Convert to a strictly redacted view suitable for browser display (zero plaintext keys).
    pub fn to_redacted_view(&self) -> ClusterBaselineView {
        let providers = self.providers.as_ref().map(|list| {
            let mut out: Vec<ProviderConfigView> = list
                .iter()
                .map(|p| {
                    let raw_key = p
                        .api_key
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty());
                    ProviderConfigView {
                        name: p.name.clone(),
                        bin: p.bin.clone(),
                        base_url: p.base_url.clone(),
                        api_key_env: p.api_key_env.clone(),
                        has_api_key: raw_key.is_some(),
                        api_key_hint: raw_key.and_then(mask_secret_hint),
                        timeout_sec: p.timeout_sec,
                    }
                })
                .collect();
            out.sort_by(|a, b| a.name.cmp(&b.name));
            out
        });
        ClusterBaselineView {
            rev: self.rev,
            updated_at: self.updated_at.clone(),
            source_node: self.source_node.clone(),
            anix: self.anix.clone(),
            providers,
            agent: self.agent.clone(),
        }
    }
}

/// Section selector for promote / manual apply requests.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConfigSectionSelection {
    #[serde(default)]
    pub anix: bool,
    #[serde(default)]
    pub providers: bool,
    #[serde(default)]
    pub agent: bool,
}

impl ConfigSectionSelection {
    pub fn any(self) -> bool {
        self.anix || self.providers || self.agent
    }
}

pub fn load_cluster_baseline(path: &Path) -> Option<ClusterConfigBundle> {
    let raw = fs::read_to_string(path).ok()?;
    let bundle: ClusterConfigBundle = serde_json::from_str(&raw).ok()?;
    (bundle.rev > 0).then_some(bundle)
}

pub fn save_cluster_baseline(path: &Path, bundle: &ClusterConfigBundle) -> Result<(), String> {
    let bytes = serde_json::to_vec_pretty(bundle)
        .map_err(|e| format!("encode cluster-config-baseline.json: {e}"))?;
    write_file_atomic_0600(path, &bytes)
}

/// Export selected local config sections from a node as a fresh daemon-to-daemon bundle.
pub fn export_node_config_bundle(
    paths: &NodeConfigPaths,
    source_node: &str,
    next_rev: u64,
    sections: ConfigSectionSelection,
    provider_filter: Option<&[String]>,
    existing_baseline: Option<&ClusterConfigBundle>,
) -> Result<ClusterConfigBundle, String> {
    if !sections.any() {
        return Err("select at least one section (`anix`, `providers`, or `agent`)".into());
    }

    let anix = if sections.anix {
        let (defaults, _) = read_anix_config_view(&paths.anix_config)?;
        let compact = read_anix_compact_view(&paths.anix_config)?;
        let models_raw = read_models_toml_raw(&paths.models_toml);
        let models_toml = if models_raw.trim().is_empty() {
            None
        } else {
            let (_, warn) = ModelsFile::parse_toml(&models_raw, Some(&paths.models_toml));
            if let Some(err) = warn {
                return Err(format!("cannot export invalid models.toml: {err}"));
            }
            Some(models_raw)
        };
        Some(ClusterAnixBundle {
            defaults,
            compact,
            models_toml,
        })
    } else {
        existing_baseline.and_then(|b| b.anix.clone())
    };

    let providers = if sections.providers {
        let (_, prov_views) = read_anix_config_view(&paths.anix_config)?;
        let filter_set: Option<BTreeSet<String>> = provider_filter.map(|list| {
            list.iter()
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty())
                .collect()
        });
        let mut exported = Vec::new();
        for pv in prov_views {
            if let Some(ref allowed) = filter_set
                && !allowed.contains(&pv.name)
            {
                continue;
            }
            exported.push(read_provider_for_daemon_sync(&paths.anix_config, &pv.name)?);
        }
        Some(exported)
    } else {
        existing_baseline.and_then(|b| b.providers.clone())
    };

    let agent = if sections.agent {
        let cfg = AgentConfig::load_or_init_at(&paths.agent_config)
            .map_err(|e| format!("failed reading config.json: {e}"))?;
        let mut agents = BTreeMap::new();
        for f in list_agent_files(&paths.agents_dir) {
            agents.insert(f.name, f.content);
        }
        Some(ClusterAgentBundle {
            prefs: AgentPrefsView::from(&cfg),
            agents,
        })
    } else {
        existing_baseline.and_then(|b| b.agent.clone())
    };

    Ok(ClusterConfigBundle {
        rev: next_rev,
        updated_at: now_rfc3339(),
        source_node: source_node.to_owned(),
        anix,
        providers,
        agent,
    })
}

/// Apply a [`ClusterConfigBundle`] to this node while strictly honoring per-node pins & overrides.
///
/// - When `manual_sections` is `None`, applies only domains enabled in `sync_state.policy.auto_sync_*`.
/// - When `manual_sections` is `Some(sel)`, applies the explicitly requested sections (still respecting
///   `pinned_providers`, `pinned_agents`, and `pin_local_shell` unless the user unpins them).
/// - Captures a bounded rollback snapshot before writing any files.
pub fn apply_cluster_bundle_to_node(
    paths: &NodeConfigPaths,
    bundle: &ClusterConfigBundle,
    sync_state: &mut NodeSyncState,
    manual_sections: Option<ConfigSectionSelection>,
) -> Result<(bool, String), String> {
    sync_state.policy.normalize();

    let want = manual_sections.unwrap_or(ConfigSectionSelection {
        anix: sync_state.policy.auto_sync_anix,
        providers: sync_state.policy.auto_sync_providers,
        agent: sync_state.policy.auto_sync_agent,
    });

    let apply_anix = want.anix && bundle.anix.is_some();
    let apply_providers = want.providers && bundle.providers.is_some();
    let apply_agent = want.agent && bundle.agent.is_some();

    if !apply_anix && !apply_providers && !apply_agent {
        return Ok((false, "skipped (no matching enabled sections)".into()));
    }

    let mode_tag = if manual_sections.is_some() {
        "cluster-apply"
    } else {
        "cluster-autosync"
    };
    let _ = capture_config_snapshot(
        paths,
        &format!("{mode_tag}:rev-{}({})", bundle.rev, bundle.source_node),
        Some(bundle.rev),
    );

    let mut summary_parts: Vec<String> = Vec::new();

    if apply_anix && let Some(ref anix_b) = bundle.anix {
        let mut defs = anix_b.defaults.clone();
        if sync_state.policy.pin_local_shell {
            defs.shell = None;
        }
        let _ = update_anix_config(
            &paths.anix_config,
            &ProvidersUpdateRequest {
                defaults: Some(defs),
                upsert: Vec::new(),
                delete: Vec::new(),
            },
        )?;
        let _ = update_anix_compact_config(&paths.anix_config, &anix_b.compact)?;
        if let Some(ref mt) = anix_b.models_toml {
            write_models_toml_validated(&paths.models_toml, mt)?;
        }
        summary_parts.push(if sync_state.policy.pin_local_shell {
            "anix(shell-pinned)".into()
        } else {
            "anix".into()
        });
    }

    if apply_providers && let Some(ref provs) = bundle.providers {
        let pinned: BTreeSet<&str> = sync_state
            .policy
            .pinned_providers
            .iter()
            .map(String::as_str)
            .collect();
        let mut upserts = Vec::new();
        let mut skipped = Vec::new();
        for p in provs {
            if pinned.contains(p.name.as_str()) {
                skipped.push(p.name.clone());
            } else {
                upserts.push(p.clone());
            }
        }
        if !upserts.is_empty() {
            let _ = update_anix_config(
                &paths.anix_config,
                &ProvidersUpdateRequest {
                    defaults: None,
                    upsert: upserts.clone(),
                    delete: Vec::new(),
                },
            )?;
        }
        if skipped.is_empty() {
            summary_parts.push(format!("providers({})", upserts.len()));
        } else {
            summary_parts.push(format!(
                "providers({}, pinned:{})",
                upserts.len(),
                skipped.join("+")
            ));
        }
    }

    if apply_agent && let Some(ref agent_b) = bundle.agent {
        let mut cfg = AgentConfig::load_or_init_at(&paths.agent_config)
            .map_err(|e| format!("failed loading config.json: {e}"))?;
        cfg.update_and_save(&paths.agent_config, |c| {
            c.default_mode = agent_b.prefs.default_mode;
            c.bang_mode = agent_b.prefs.bang_mode;
            c.expand_details = agent_b.prefs.expand_details;
            c.auto_resume_last = agent_b.prefs.auto_resume_last;
            c.replay_turns = agent_b.prefs.replay_turns;
            c.max_turns = agent_b.prefs.max_turns;
            c.always_allowed_commands = agent_b.prefs.always_allowed_commands.clone();
            if let Some(ref cur) = agent_b.prefs.currency
                && !cur.trim().is_empty()
            {
                c.currency = cur.trim().to_owned();
            }
            if let Some(ref sb) = agent_b.prefs.status_bar
                && !sb.trim().is_empty()
            {
                c.status_bar = sb.clone();
            }
        })
        .map_err(|e| format!("failed updating config.json: {e}"))?;

        let pinned_agents: BTreeSet<&str> = sync_state
            .policy
            .pinned_agents
            .iter()
            .map(String::as_str)
            .collect();
        let mut applied_agents = 0usize;
        for (name, content) in &agent_b.agents {
            if pinned_agents.contains(name.as_str()) {
                continue;
            }
            save_agent_file(&paths.agents_dir, name, content)?;
            applied_agents += 1;
        }
        summary_parts.push(format!("agent(files:{applied_agents})"));
    }

    let summary = summary_parts.join(", ");
    sync_state.applied_cluster_rev = bundle.rev;
    sync_state.applied_from_node = Some(bundle.source_node.clone());
    sync_state.last_sync_at = Some(now_rfc3339());
    sync_state.last_sync_summary = Some(summary.clone());
    save_node_sync_state(&paths.sync_state, sync_state)?;

    Ok((true, summary))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_paths(tag: &str) -> (PathBuf, NodeConfigPaths) {
        let root = std::env::temp_dir().join(format!(
            "anix-cluster-cfg-{tag}-{}",
            Uuid::new_v4().simple()
        ));
        fs::create_dir_all(&root).unwrap();
        let paths = NodeConfigPaths {
            anix_config: root.join("anix/config.toml"),
            models_toml: root.join("anix-agent/models.toml"),
            agent_config: root.join("anix-agent/config.json"),
            agents_dir: root.join("anix-agent/agents"),
            sync_state: root.join("anix-agent/config-sync.json"),
            snapshots: root.join("state/config-snapshots.json"),
            cluster_baseline: root.join("state/cluster-config-baseline.json"),
        };
        (root, paths)
    }

    #[test]
    fn cluster_apply_respects_provider_agent_and_shell_pins_and_bounds_snapshots() {
        let (src_root, src_paths) = test_paths("src");
        let (dst_root, dst_paths) = test_paths("dst");

        // Source node has two providers, shell=zsh, custom default.agent + reviewer.agent.
        update_anix_config(
            &src_paths.anix_config,
            &ProvidersUpdateRequest {
                defaults: Some(AnixDefaultsView {
                    model: Some("openai/gpt-5".into()),
                    shell: Some("zsh".into()),
                    max_turns: Some(30),
                    max_tokens: Some(128_000),
                    compact_threshold: Some(0.85),
                }),
                upsert: vec![
                    ProviderUpsertRequest {
                        name: "openai".into(),
                        bin: "anix-provider-openai-responses".into(),
                        base_url: Some("https://cluster.example/v1".into()),
                        api_key_env: None,
                        api_key: Some("sk-cluster-secret-1111".into()),
                        clear_api_key: false,
                        timeout_sec: Some(120),
                    },
                    ProviderUpsertRequest {
                        name: "anthropic".into(),
                        bin: "anix-provider-anthropic".into(),
                        base_url: Some("https://anth.example/v1".into()),
                        api_key_env: None,
                        api_key: Some("sk-anth-secret-2222".into()),
                        clear_api_key: false,
                        timeout_sec: Some(90),
                    },
                ],
                delete: vec![],
            },
        )
        .unwrap();
        save_agent_file(&src_paths.agents_dir, "default.agent", "cluster default").unwrap();
        save_agent_file(&src_paths.agents_dir, "reviewer.agent", "cluster reviewer").unwrap();

        let bundle = export_node_config_bundle(
            &src_paths,
            "debian-dev",
            1,
            ConfigSectionSelection {
                anix: true,
                providers: true,
                agent: true,
            },
            None,
            None,
        )
        .unwrap();

        // Redacted browser view must NEVER leak plaintext API keys.
        let redacted_json = serde_json::to_string(&bundle.to_redacted_view()).unwrap();
        assert!(!redacted_json.contains("sk-cluster-secret"));
        assert!(!redacted_json.contains("sk-anth-secret"));
        assert!(redacted_json.contains("•••1111"));

        // Destination node pins `openai` (local proxy URL), pins `default.agent`, and keeps `shell=msh`.
        update_anix_config(
            &dst_paths.anix_config,
            &ProvidersUpdateRequest {
                defaults: Some(AnixDefaultsView {
                    shell: Some("msh".into()),
                    ..Default::default()
                }),
                upsert: vec![ProviderUpsertRequest {
                    name: "openai".into(),
                    bin: "anix-provider-openai-responses".into(),
                    base_url: Some("https://local-china-proxy/v1".into()),
                    api_key_env: None,
                    api_key: Some("sk-local-only-9999".into()),
                    clear_api_key: false,
                    timeout_sec: Some(60),
                }],
                delete: vec![],
            },
        )
        .unwrap();
        save_agent_file(&dst_paths.agents_dir, "default.agent", "local custom").unwrap();

        let mut dst_sync = NodeSyncState {
            policy: NodeSyncPolicy {
                auto_sync_anix: true,
                auto_sync_providers: true,
                auto_sync_agent: true,
                pin_local_shell: true,
                pinned_providers: vec!["openai".into()],
                pinned_agents: vec!["default.agent".into()],
            },
            ..Default::default()
        };

        let (applied, summary) =
            apply_cluster_bundle_to_node(&dst_paths, &bundle, &mut dst_sync, None).unwrap();
        assert!(applied);
        assert!(summary.contains("pinned:openai"));
        assert_eq!(dst_sync.applied_cluster_rev, 1);

        let (defs, provs) = read_anix_config_view(&dst_paths.anix_config).unwrap();
        // Local shell preserved despite anix auto-sync!
        assert_eq!(defs.shell.as_deref(), Some("msh"));
        assert_eq!(defs.max_turns, Some(30));
        // Pinned `openai` kept local URL & key, while unpinned `anthropic` was synced!
        let openai = provs.iter().find(|p| p.name == "openai").unwrap();
        assert_eq!(
            openai.base_url.as_deref(),
            Some("https://local-china-proxy/v1")
        );
        assert_eq!(openai.api_key_hint.as_deref(), Some("•••9999"));
        let anth = provs.iter().find(|p| p.name == "anthropic").unwrap();
        assert_eq!(anth.base_url.as_deref(), Some("https://anth.example/v1"));
        assert_eq!(anth.api_key_hint.as_deref(), Some("•••2222"));

        // Pinned `default.agent` stayed local, while `reviewer.agent` synced!
        let dst_agents = list_agent_files(&dst_paths.agents_dir);
        assert_eq!(
            dst_agents
                .iter()
                .find(|a| a.name == "default.agent")
                .unwrap()
                .content,
            "local custom"
        );
        assert_eq!(
            dst_agents
                .iter()
                .find(|a| a.name == "reviewer.agent")
                .unwrap()
                .content,
            "cluster reviewer"
        );

        // Rollback restores pre-sync state cleanly!
        let snaps = list_config_snapshots(&dst_paths);
        assert_eq!(snaps.len(), 1);
        restore_config_snapshot(&dst_paths, &snaps[0].id).unwrap();
        let (_, provs_rolled) = read_anix_config_view(&dst_paths.anix_config).unwrap();
        assert_eq!(provs_rolled.len(), 1);
        assert_eq!(provs_rolled[0].name, "openai");

        // Snapshots remain strictly bounded at MAX_CONFIG_SNAPSHOTS (5).
        for i in 0..8 {
            capture_config_snapshot(&dst_paths, &format!("iter-{i}"), None).unwrap();
        }
        assert_eq!(
            list_config_snapshots(&dst_paths).len(),
            MAX_CONFIG_SNAPSHOTS
        );

        let _ = fs::remove_dir_all(&src_root);
        let _ = fs::remove_dir_all(&dst_root);
    }

    #[test]
    fn agent_filename_validation_models_toml_guard_and_sync_policy_normalize() {
        assert_eq!(
            validate_agent_filename("code-helper.agent").unwrap(),
            "code-helper.agent"
        );
        assert!(validate_agent_filename("review").is_err());
        assert!(validate_agent_filename("../escape.agent").is_err());
        assert!(validate_agent_filename("sub/dir.agent").is_err());
        assert!(validate_agent_filename("").is_err());

        let root = std::env::temp_dir().join(format!("ax-ccfg-{}", Uuid::new_v4().simple()));
        fs::create_dir_all(&root).unwrap();
        let models_toml = root.join("models.toml");
        write_models_toml_validated(&models_toml, "version = 1\n").expect("valid models.toml");
        // Invalid TOML must fail without clobbering the previous valid file.
        assert!(write_models_toml_validated(&models_toml, "[[[broken toml").is_err());
        assert_eq!(fs::read_to_string(&models_toml).unwrap(), "version = 1\n");

        let agents_dir = root.join("agents");
        let saved =
            save_agent_file(&agents_dir, "audit.agent", "system prompt").expect("save agent");
        assert_eq!(saved, "audit.agent");
        assert!(delete_agent_file(&agents_dir, "audit.agent").expect("delete agent"));
        assert!(!delete_agent_file(&agents_dir, "audit.agent").expect("idempotent delete"));

        let mut pol = NodeSyncPolicy {
            pinned_providers: vec![" openai ".into(), "openai".into(), "".into()],
            pinned_agents: vec![
                "../evil.agent".into(),
                "no-ext".into(),
                "review.agent".into(),
                "review.agent".into(),
            ],
            ..Default::default()
        };
        pol.normalize();
        assert_eq!(pol.pinned_providers, vec!["openai"]);
        assert_eq!(pol.pinned_agents, vec!["review.agent"]);

        let _ = fs::remove_dir_all(&root);
    }
}
