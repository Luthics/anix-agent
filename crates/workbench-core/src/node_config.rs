//! Structured, comment-preserving, write-only-secret node configuration manager.
//!
//! Covers three whitelisted configuration layers for both local and remote Hive nodes:
//! - Layer 1 Providers & Defaults (`~/.config/anix/config.toml`)
//! - Layer 3 Agent UX & Approval Preferences (`~/.config/anix-agent/config.json`)
//! - Layer 4 Hive Mesh Node Network Settings (`~/.config/anix-hive/hive.toml` or `anix-agent/hive.toml`)
//!
//! Security invariants:
//! - API keys are strictly **write-only**: `ProviderConfigView` never carries a plaintext key,
//!   only `has_api_key` + a non-reversible last-4-char hint.
//! - File edits preserve user comments via `toml_edit`, validate all fields against a strict
//!   schema, write atomically with `0600` permissions on Unix, and append a secret-free audit log.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use toml_edit::{Array, DocumentMut, Item, Table, value};
use workbench_proto::ApprovalPolicy;

use crate::cluster_config::{
    AgentFileView, AnixCompactView, ClusterBaselineView, ConfigSnapshotSummary, NodeSyncState,
};
use crate::config::{AgentConfig, BangMode};
use crate::session::now_rfc3339;

/// Well-known Layer 1 provider binaries offered as UI presets.
pub const KNOWN_PROVIDER_BINS: &[(&str, &str)] = &[
    ("openai-responses", "anix-provider-openai-responses"),
    ("openai-compat", "anix-provider-openai-compat"),
    ("anthropic", "anix-provider-anthropic"),
];

/// Resolve Layer 1 `anix` config path (`~/.config/anix/config.toml` unless overridden).
pub fn resolve_anix_config_path(override_path: Option<&Path>) -> PathBuf {
    if let Some(p) = override_path {
        return p.to_path_buf();
    }
    if let Ok(xdg) = std::env::var("XDG_CONFIG_HOME") {
        let t = xdg.trim();
        if !t.is_empty() {
            return PathBuf::from(t).join("anix").join("config.toml");
        }
    }
    workbench_proto::discover_home_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join(".config")
        .join("anix")
        .join("config.toml")
}

/// Resolve the local config audit log path (`~/.local/state/anix-agent/config-audit.jsonl`).
pub fn config_audit_log_path() -> PathBuf {
    if let Ok(xdg) = std::env::var("XDG_STATE_HOME") {
        let t = xdg.trim();
        if !t.is_empty() {
            return PathBuf::from(t)
                .join("anix-agent")
                .join("config-audit.jsonl");
        }
    }
    workbench_proto::discover_home_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join(".local")
        .join("state")
        .join("anix-agent")
        .join("config-audit.jsonl")
}

// ─────────────────────────────── Wire DTOs (Safe Read Views) ───────────────────────────────

/// Redacted view of a single Layer 1 provider in `~/.config/anix/config.toml`.
/// Intentionally omits any plaintext `api_key` field.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderConfigView {
    pub name: String,
    pub bin: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_key_env: Option<String>,
    pub has_api_key: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_key_hint: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_sec: Option<u64>,
}

/// Layer 1 `[defaults]` section of `~/.config/anix/config.toml`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct AnixDefaultsView {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shell: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_turns: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_tokens: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compact_threshold: Option<f64>,
}

fn default_true() -> bool {
    true
}

fn default_inflight_max_resume_attempts() -> u32 {
    crate::inflight::DEFAULT_INFLIGHT_MAX_RESUME_ATTEMPTS
}

fn default_inflight_stale_secs() -> u64 {
    crate::inflight::DEFAULT_INFLIGHT_STALE_SECS
}

/// Layer 3 interactive preferences view (`~/.config/anix-agent/config.json`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentPrefsView {
    pub default_mode: ApprovalPolicy,
    pub bang_mode: BangMode,
    pub expand_details: bool,
    pub auto_resume_last: bool,
    #[serde(default = "default_true")]
    pub auto_resume_sessions: bool,
    #[serde(default = "default_true")]
    pub auto_resume_bots: bool,
    #[serde(default = "default_inflight_max_resume_attempts")]
    pub inflight_max_resume_attempts: u32,
    #[serde(default = "default_inflight_stale_secs")]
    pub inflight_stale_secs: u64,
    pub replay_turns: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_turns: Option<u32>,
    pub always_allowed_commands: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub currency: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status_bar: Option<String>,
}

impl From<&AgentConfig> for AgentPrefsView {
    fn from(c: &AgentConfig) -> Self {
        Self {
            default_mode: c.default_mode,
            bang_mode: c.bang_mode,
            expand_details: c.expand_details,
            auto_resume_last: c.auto_resume_last,
            auto_resume_sessions: c.auto_resume_sessions,
            auto_resume_bots: c.auto_resume_bots,
            inflight_max_resume_attempts: c.inflight_max_resume_attempts,
            inflight_stale_secs: c.inflight_stale_secs,
            replay_turns: c.replay_turns,
            max_turns: c.max_turns,
            always_allowed_commands: c.always_allowed_commands.clone(),
            currency: Some(c.currency.clone()),
            status_bar: Some(c.status_bar.clone()),
        }
    }
}

/// Whitelisted Hive node network/spawner configuration view (`hive.toml`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HiveNodeConfigView {
    pub config_path: String,
    pub exists: bool,
    pub node_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub listen: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub advertise: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub relay: Option<String>,
    pub direct_reachable: bool,
    #[serde(default)]
    pub labels: BTreeMap<String, String>,
    #[serde(default)]
    pub taints: Vec<String>,
    pub spawner_enabled: bool,
    pub spawner_max_agents: usize,
}

/// Aggregate response for `GET /api/config/node`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NodeConfigSnapshot {
    pub ok: bool,
    pub config_path: String,
    pub defaults: AnixDefaultsView,
    #[serde(default)]
    pub compact: AnixCompactView,
    #[serde(default)]
    pub models_toml: String,
    pub providers: Vec<ProviderConfigView>,
    pub agent: AgentPrefsView,
    #[serde(default)]
    pub agents: Vec<AgentFileView>,
    #[serde(default)]
    pub sync_state: NodeSyncState,
    #[serde(default)]
    pub snapshots: Vec<ConfigSnapshotSummary>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cluster_baseline: Option<ClusterBaselineView>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hive: Option<HiveNodeConfigView>,
    pub audit_recent: Vec<ConfigAuditEntry>,
}

// ─────────────────────────────── Mutation Requests ───────────────────────────────

/// Write-only upsert payload for a single Layer 1 provider.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProviderUpsertRequest {
    pub name: String,
    pub bin: String,
    #[serde(default)]
    pub base_url: Option<String>,
    #[serde(default)]
    pub api_key_env: Option<String>,
    /// Write-only: omitted or empty string preserves existing stored `api_key`.
    #[serde(default)]
    pub api_key: Option<String>,
    /// Explicit flag to clear an existing stored `api_key`.
    #[serde(default)]
    pub clear_api_key: bool,
    #[serde(default)]
    pub timeout_sec: Option<u64>,
}

/// Request for `PUT /api/config/providers`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ProvidersUpdateRequest {
    #[serde(default)]
    pub defaults: Option<AnixDefaultsView>,
    #[serde(default)]
    pub upsert: Vec<ProviderUpsertRequest>,
    #[serde(default)]
    pub delete: Vec<String>,
}

/// Distinguish omitted JSON field (`None`) from explicit `null` (`Some(None)`) vs value (`Some(Some(v))`).
fn deserialize_nullable_opt<'de, D, T>(deserializer: D) -> Result<Option<Option<T>>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    Option::<T>::deserialize(deserializer).map(Some)
}

/// Request for `PUT /api/config/agent`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AgentPrefsUpdateRequest {
    #[serde(default)]
    pub default_mode: Option<ApprovalPolicy>,
    #[serde(default)]
    pub bang_mode: Option<BangMode>,
    #[serde(default)]
    pub expand_details: Option<bool>,
    #[serde(default)]
    pub auto_resume_last: Option<bool>,
    #[serde(default)]
    pub auto_resume_sessions: Option<bool>,
    #[serde(default)]
    pub auto_resume_bots: Option<bool>,
    #[serde(default)]
    pub inflight_max_resume_attempts: Option<u32>,
    #[serde(default)]
    pub inflight_stale_secs: Option<u64>,
    #[serde(default)]
    pub replay_turns: Option<usize>,
    /// `Some(Some(n))` sets `max_turns = n`; `Some(None)` clears override to defer to Layer 1.
    #[serde(default, deserialize_with = "deserialize_nullable_opt")]
    pub max_turns: Option<Option<u32>>,
    #[serde(default)]
    pub always_allowed_commands: Option<Vec<String>>,
    #[serde(default)]
    pub currency: Option<String>,
    #[serde(default)]
    pub status_bar: Option<String>,
}

/// Request for `PUT /api/config/hive`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct HiveNodeConfigUpdateRequest {
    #[serde(default, deserialize_with = "deserialize_nullable_opt")]
    pub listen: Option<Option<String>>,
    #[serde(default, deserialize_with = "deserialize_nullable_opt")]
    pub advertise: Option<Option<String>>,
    #[serde(default, deserialize_with = "deserialize_nullable_opt")]
    pub relay: Option<Option<String>>,
    #[serde(default)]
    pub direct_reachable: Option<bool>,
    #[serde(default)]
    pub labels: Option<BTreeMap<String, String>>,
    #[serde(default)]
    pub taints: Option<Vec<String>>,
    #[serde(default)]
    pub spawner_enabled: Option<bool>,
    #[serde(default)]
    pub spawner_max_agents: Option<usize>,
}

/// Structured audit record persisted to `config-audit.jsonl` (never contains secret values).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConfigAuditEntry {
    pub ts: String,
    pub caller: String,
    pub section: String,
    pub summary: String,
}

// ─────────────────────────────── Layer 1 Providers Read/Write ───────────────────────────────

pub(crate) fn mask_secret_hint(secret: &str) -> Option<String> {
    let t = secret.trim();
    if t.is_empty() {
        return None;
    }
    let chars: Vec<char> = t.chars().collect();
    if chars.len() < 8 {
        Some("••••".to_owned())
    } else {
        let tail: String = chars[chars.len() - 4..].iter().collect();
        Some(format!("•••{tail}"))
    }
}

pub fn read_anix_config_view(
    path: &Path,
) -> Result<(AnixDefaultsView, Vec<ProviderConfigView>), String> {
    let raw = match fs::read_to_string(path) {
        Ok(s) => s,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Ok((AnixDefaultsView::default(), Vec::new()));
        }
        Err(e) => return Err(format!("failed reading `{}`: {e}", path.display())),
    };
    let doc: toml::Value =
        toml::from_str(&raw).map_err(|e| format!("invalid TOML in `{}`: {e}", path.display()))?;

    let defaults = if let Some(d) = doc.get("defaults").and_then(|v| v.as_table()) {
        AnixDefaultsView {
            model: d
                .get("model")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned),
            shell: d.get("shell").and_then(|v| v.as_str()).map(str::to_owned),
            max_turns: d
                .get("max_turns")
                .and_then(|v| v.as_integer())
                .and_then(|n| u32::try_from(n).ok()),
            max_tokens: d
                .get("max_tokens")
                .and_then(|v| v.as_integer())
                .and_then(|n| u32::try_from(n).ok()),
            compact_threshold: d.get("compact_threshold").and_then(|v| v.as_float()),
        }
    } else {
        AnixDefaultsView::default()
    };

    let mut providers = Vec::new();
    if let Some(tbl) = doc.get("providers").and_then(|v| v.as_table()) {
        for (name, val) in tbl {
            let Some(pt) = val.as_table() else { continue };
            let raw_key = pt
                .get("api_key")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty());
            providers.push(ProviderConfigView {
                name: name.clone(),
                bin: pt
                    .get("bin")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_owned(),
                base_url: pt
                    .get("base_url")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned),
                api_key_env: pt
                    .get("api_key_env")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned),
                has_api_key: raw_key.is_some(),
                api_key_hint: raw_key.and_then(mask_secret_hint),
                timeout_sec: pt
                    .get("timeout_sec")
                    .and_then(|v| v.as_integer())
                    .and_then(|n| u64::try_from(n).ok()),
            });
        }
    }
    providers.sort_by(|a, b| a.name.cmp(&b.name));
    Ok((defaults, providers))
}

/// Internal-only helper for daemon-to-daemon provider sync over APQT/1 or Blind-E2E Relay.
/// **NEVER expose this return value to browser/HTTP GET responses.**
pub fn read_provider_for_daemon_sync(
    path: &Path,
    provider_name: &str,
) -> Result<ProviderUpsertRequest, String> {
    let raw = fs::read_to_string(path)
        .map_err(|e| format!("failed reading `{}`: {e}", path.display()))?;
    let doc: toml::Value =
        toml::from_str(&raw).map_err(|e| format!("invalid TOML in `{}`: {e}", path.display()))?;
    let pt = doc
        .get("providers")
        .and_then(|v| v.as_table())
        .and_then(|t| t.get(provider_name))
        .and_then(|v| v.as_table())
        .ok_or_else(|| {
            format!(
                "provider `{provider_name}` not found in `{}`",
                path.display()
            )
        })?;

    Ok(ProviderUpsertRequest {
        name: provider_name.to_owned(),
        bin: pt
            .get("bin")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_owned(),
        base_url: pt
            .get("base_url")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned),
        api_key_env: pt
            .get("api_key_env")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned),
        api_key: pt
            .get("api_key")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned),
        clear_api_key: false,
        timeout_sec: pt
            .get("timeout_sec")
            .and_then(|v| v.as_integer())
            .and_then(|n| u64::try_from(n).ok()),
    })
}

fn validate_provider_name(name: &str) -> Result<(), String> {
    let t = name.trim();
    if t.is_empty() || t.len() > 64 {
        return Err("provider name must be 1..=64 characters".into());
    }
    if !t
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
    {
        return Err(format!(
            "invalid provider name `{t}` (allowed: A-Z, a-z, 0-9, -, _, .)"
        ));
    }
    Ok(())
}

fn validate_provider_bin(bin: &str) -> Result<(), String> {
    let t = bin.trim();
    if t.is_empty() || t.len() > 128 {
        return Err("provider `bin` must be 1..=128 characters".into());
    }
    if t.contains('/') || t.contains('\\') || t.contains("..") {
        return Err(format!(
            "provider `bin` must be an executable basename without path separators (`{t}`)"
        ));
    }
    if !t
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
    {
        return Err(format!("invalid provider `bin` `{t}`"));
    }
    Ok(())
}

fn validate_http_url(url: &str) -> Result<(), String> {
    let t = url.trim();
    if !(t.starts_with("http://") || t.starts_with("https://")) {
        return Err(format!(
            "invalid base_url `{t}` (must start with http:// or https://)"
        ));
    }
    if t.contains('\n') || t.contains('\r') || t.contains(' ') {
        return Err(format!("invalid whitespace in base_url `{t}`"));
    }
    Ok(())
}

fn validate_env_name(env_name: &str) -> Result<(), String> {
    let t = env_name.trim();
    if t.is_empty() || t.len() > 128 {
        return Err("api_key_env must be 1..=128 characters".into());
    }
    if !t.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
        return Err(format!(
            "invalid api_key_env `{t}` (allowed: A-Z, a-z, 0-9, _)"
        ));
    }
    Ok(())
}

/// Apply comment-preserving updates to `~/.config/anix/config.toml` atomically (`0600`).
/// Returns a human-readable summary of changed fields (never containing secrets).
pub fn update_anix_config(path: &Path, req: &ProvidersUpdateRequest) -> Result<String, String> {
    for p in &req.upsert {
        validate_provider_name(&p.name)?;
        validate_provider_bin(&p.bin)?;
        if let Some(ref u) = p.base_url {
            let trimmed = u.trim();
            if !trimmed.is_empty() {
                validate_http_url(trimmed)?;
            }
        }
        if let Some(ref e) = p.api_key_env {
            let trimmed = e.trim();
            if !trimmed.is_empty() {
                validate_env_name(trimmed)?;
            }
        }
    }
    for name in &req.delete {
        validate_provider_name(name)?;
    }

    let existing = match fs::read_to_string(path) {
        Ok(s) => s,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(format!("failed reading `{}`: {e}", path.display())),
    };
    let mut doc = existing
        .parse::<DocumentMut>()
        .map_err(|e| format!("failed parsing `{}`: {e}", path.display()))?;

    let mut summary_parts: Vec<String> = Vec::new();

    if let Some(ref defs) = req.defaults {
        if !doc.contains_key("defaults") {
            doc["defaults"] = Item::Table(Table::new());
        }
        let tbl = doc["defaults"]
            .as_table_mut()
            .ok_or_else(|| "`defaults` in config.toml is not a table".to_owned())?;
        if let Some(ref m) = defs.model {
            let t = m.trim();
            if t.is_empty() {
                tbl.remove("model");
            } else {
                tbl["model"] = value(t);
            }
        }
        if let Some(ref sh) = defs.shell {
            let t = sh.trim();
            if !t.is_empty() {
                tbl["shell"] = value(t);
            }
        }
        if let Some(mt) = defs.max_turns {
            tbl["max_turns"] = value(i64::from(mt.clamp(1, 500)));
        }
        if let Some(tok) = defs.max_tokens {
            tbl["max_tokens"] = value(i64::from(tok.clamp(1024, 10_000_000)));
        }
        if let Some(th) = defs.compact_threshold
            && (0.1..=0.99).contains(&th)
        {
            tbl["compact_threshold"] = value(th);
        }
        summary_parts.push("defaults".to_owned());
    }

    if !req.upsert.is_empty() || !req.delete.is_empty() {
        if !doc.contains_key("providers") {
            let mut tbl = Table::new();
            tbl.set_implicit(true);
            doc["providers"] = Item::Table(tbl);
        }
        let providers_tbl = doc["providers"]
            .as_table_mut()
            .ok_or_else(|| "`providers` in config.toml is not a table".to_owned())?;

        for name in &req.delete {
            let key = name.trim();
            if providers_tbl.remove(key).is_some() {
                summary_parts.push(format!("delete:{key}"));
            }
        }

        for p in &req.upsert {
            let key = p.name.trim();
            if !providers_tbl.contains_key(key) {
                providers_tbl[key] = Item::Table(Table::new());
            }
            let pt = providers_tbl[key]
                .as_table_mut()
                .ok_or_else(|| format!("`providers.{key}` is not a table"))?;
            pt["bin"] = value(p.bin.trim());
            match p.base_url.as_deref().map(str::trim) {
                Some(u) if !u.is_empty() => pt["base_url"] = value(u),
                _ => {
                    pt.remove("base_url");
                }
            }
            match p.api_key_env.as_deref().map(str::trim) {
                Some(e) if !e.is_empty() => pt["api_key_env"] = value(e),
                _ => {
                    pt.remove("api_key_env");
                }
            }
            if p.clear_api_key {
                pt.remove("api_key");
            } else if let Some(raw_key) = p.api_key.as_deref().map(str::trim)
                && !raw_key.is_empty()
            {
                pt["api_key"] = value(raw_key);
            }
            match p.timeout_sec {
                Some(secs) if secs > 0 => pt["timeout_sec"] = value(secs.min(3600) as i64),
                Some(_) => {
                    pt.remove("timeout_sec");
                }
                None => {}
            }
            let key_tag = if p.clear_api_key {
                " (key cleared)"
            } else if p.api_key.as_deref().is_some_and(|s| !s.trim().is_empty()) {
                " (key updated)"
            } else {
                ""
            };
            summary_parts.push(format!("upsert:{key}{key_tag}"));
        }
    }

    let rendered = doc.to_string();
    // Double-check round-trip parseability before replacing disk file.
    let _: toml::Value =
        toml::from_str(&rendered).map_err(|e| format!("generated invalid TOML: {e}"))?;
    write_file_atomic_0600(path, rendered.as_bytes())?;

    if summary_parts.is_empty() {
        Ok("no-op".to_owned())
    } else {
        Ok(summary_parts.join(", "))
    }
}

// ─────────────────────────────── Hive Node Config Read/Write ───────────────────────────────

pub fn read_hive_node_config(
    path: &Path,
    fallback_node_id: &str,
) -> Result<HiveNodeConfigView, String> {
    let raw = match fs::read_to_string(path) {
        Ok(s) => s,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Ok(HiveNodeConfigView {
                config_path: path.display().to_string(),
                exists: false,
                node_id: fallback_node_id.to_owned(),
                spawner_enabled: true,
                spawner_max_agents: 8,
                ..Default::default()
            });
        }
        Err(e) => return Err(format!("failed reading `{}`: {e}", path.display())),
    };
    let doc: toml::Value =
        toml::from_str(&raw).map_err(|e| format!("invalid TOML in `{}`: {e}", path.display()))?;

    let node_id = doc
        .get("node_id")
        .and_then(|v| v.as_str())
        .unwrap_or(fallback_node_id)
        .to_owned();
    let listen = doc
        .get("listen")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let advertise = doc
        .get("advertise")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let relay = doc
        .get("relay")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let direct_reachable = doc
        .get("direct_reachable")
        .and_then(|v| v.as_bool())
        .unwrap_or(advertise.is_some());

    let mut labels = BTreeMap::new();
    if let Some(tbl) = doc.get("labels").and_then(|v| v.as_table()) {
        for (k, v) in tbl {
            if let Some(s) = v.as_str() {
                labels.insert(k.clone(), s.to_owned());
            }
        }
    }
    let taints = doc
        .get("taints")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default();
    let spawner_tbl = doc.get("spawner").and_then(|v| v.as_table());
    let spawner_enabled = spawner_tbl
        .and_then(|t| t.get("enabled"))
        .and_then(|v| v.as_bool())
        .unwrap_or(true);
    let spawner_max_agents = spawner_tbl
        .and_then(|t| t.get("max_agents"))
        .and_then(|v| v.as_integer())
        .and_then(|n| usize::try_from(n).ok())
        .unwrap_or(8);

    Ok(HiveNodeConfigView {
        config_path: path.display().to_string(),
        exists: true,
        node_id,
        listen,
        advertise,
        relay,
        direct_reachable,
        labels,
        taints,
        spawner_enabled,
        spawner_max_agents,
    })
}

/// Apply whitelisted, anti-lockout-guarded updates to `hive.toml` via `toml_edit`.
pub fn update_hive_node_config(
    path: &Path,
    req: &HiveNodeConfigUpdateRequest,
    is_remote_caller: bool,
) -> Result<String, String> {
    let existing = fs::read_to_string(path).map_err(|e| {
        format!(
            "hive config `{}` unavailable ({e}); run `anix-agent hive join` or `hive deploy init` first",
            path.display()
        )
    })?;
    let mut doc = existing
        .parse::<DocumentMut>()
        .map_err(|e| format!("failed parsing `{}`: {e}", path.display()))?;

    let mut changed: Vec<String> = Vec::new();

    if let Some(ref opt_listen) = req.listen {
        match opt_listen.as_deref().map(str::trim) {
            Some(l) if !l.is_empty() => {
                if !l.contains(':') || l.contains(' ') {
                    return Err(format!("invalid listen address `{l}` (expected host:port)"));
                }
                doc["listen"] = value(l);
            }
            _ => {
                doc.remove("listen");
            }
        }
        changed.push("listen".into());
    }
    if let Some(ref opt_adv) = req.advertise {
        match opt_adv.as_deref().map(str::trim) {
            Some(a) if !a.is_empty() => {
                if !a.contains(':') || a.contains(' ') {
                    return Err(format!(
                        "invalid advertise address `{a}` (expected host:port)"
                    ));
                }
                doc["advertise"] = value(a);
            }
            _ => {
                doc.remove("advertise");
            }
        }
        changed.push("advertise".into());
    }
    if let Some(ref opt_relay) = req.relay {
        match opt_relay.as_deref().map(str::trim) {
            Some(r) if !r.is_empty() => {
                if !(r.starts_with("http://")
                    || r.starts_with("https://")
                    || r.starts_with("ws://")
                    || r.starts_with("wss://"))
                {
                    return Err(format!(
                        "invalid relay URL `{r}` (must start with http(s):// or ws(s)://)"
                    ));
                }
                doc["relay"] = value(r);
            }
            _ => {
                doc.remove("relay");
            }
        }
        changed.push("relay".into());
    }
    if let Some(dr) = req.direct_reachable {
        doc["direct_reachable"] = value(dr);
        changed.push(format!("direct_reachable={dr}"));
    }

    // Anti-lockout guard: a remote admin must NEVER leave a remote node with neither a direct
    // listener nor a Relay URL, which would orphan it off the mesh permanently.
    if is_remote_caller {
        let has_listen = doc
            .get("listen")
            .and_then(|v| v.as_str())
            .is_some_and(|s| !s.trim().is_empty());
        let has_relay = doc
            .get("relay")
            .and_then(|v| v.as_str())
            .is_some_and(|s| !s.trim().is_empty());
        if !has_listen && !has_relay {
            return Err(
                "anti-lockout: remote update cannot clear both `listen` and `relay` (would disconnect this node from the mesh)"
                    .into(),
            );
        }
    }

    if let Some(ref labels) = req.labels {
        if labels.is_empty() {
            doc.remove("labels");
        } else {
            let mut tbl = Table::new();
            for (k, v) in labels {
                let kt = k.trim();
                let vt = v.trim();
                if kt.is_empty() || vt.is_empty() {
                    continue;
                }
                tbl[kt] = value(vt);
            }
            doc["labels"] = Item::Table(tbl);
        }
        changed.push("labels".into());
    }
    if let Some(ref taints) = req.taints {
        if taints.is_empty() {
            doc.remove("taints");
        } else {
            let mut arr = Array::new();
            for t in taints {
                let tt = t.trim();
                if !tt.is_empty() {
                    arr.push(tt);
                }
            }
            doc["taints"] = value(arr);
        }
        changed.push("taints".into());
    }
    if req.spawner_enabled.is_some() || req.spawner_max_agents.is_some() {
        if !doc.contains_key("spawner") {
            doc["spawner"] = Item::Table(Table::new());
        }
        let sp = doc["spawner"]
            .as_table_mut()
            .ok_or_else(|| "`spawner` in hive.toml is not a table".to_owned())?;
        if let Some(en) = req.spawner_enabled {
            sp["enabled"] = value(en);
            changed.push(format!("spawner.enabled={en}"));
        }
        if let Some(max_a) = req.spawner_max_agents {
            let clamped = max_a.clamp(1, 64) as i64;
            sp["max_agents"] = value(clamped);
            changed.push(format!("spawner.max_agents={clamped}"));
        }
    }

    let rendered = doc.to_string();
    let _: toml::Value =
        toml::from_str(&rendered).map_err(|e| format!("generated invalid hive.toml: {e}"))?;
    write_file_atomic_0600(path, rendered.as_bytes())?;

    if changed.is_empty() {
        Ok("no-op".into())
    } else {
        Ok(changed.join(", "))
    }
}

// ─────────────────────────────── Audit Log & Atomic 0600 IO ───────────────────────────────

pub fn append_config_audit(caller: &str, section: &str, summary: &str) {
    let path = config_audit_log_path();
    let _ = append_config_audit_at(&path, caller, section, summary);
}

/// Maximum entries retained in `config-audit.jsonl` (strictly bounded).
const MAX_CONFIG_AUDIT_ENTRIES: usize = 100;

pub fn append_config_audit_at(
    path: &Path,
    caller: &str,
    section: &str,
    summary: &str,
) -> std::io::Result<()> {
    let mut entries: Vec<ConfigAuditEntry> = fs::read_to_string(path)
        .ok()
        .map(|raw| {
            raw.lines()
                .filter_map(|l| serde_json::from_str::<ConfigAuditEntry>(l).ok())
                .collect()
        })
        .unwrap_or_default();
    entries.push(ConfigAuditEntry {
        ts: now_rfc3339(),
        caller: caller.to_owned(),
        section: section.to_owned(),
        summary: summary.to_owned(),
    });
    if entries.len() > MAX_CONFIG_AUDIT_ENTRIES {
        let drop_n = entries.len() - MAX_CONFIG_AUDIT_ENTRIES;
        entries.drain(..drop_n);
    }
    let mut buf = String::new();
    for entry in &entries {
        if let Ok(line) = serde_json::to_string(entry) {
            buf.push_str(&line);
            buf.push('\n');
        }
    }
    write_file_atomic_0600(path, buf.as_bytes()).map_err(std::io::Error::other)
}

pub fn read_recent_config_audit(limit: usize) -> Vec<ConfigAuditEntry> {
    read_recent_config_audit_at(&config_audit_log_path(), limit)
}

pub fn read_recent_config_audit_at(path: &Path, limit: usize) -> Vec<ConfigAuditEntry> {
    let Ok(raw) = fs::read_to_string(path) else {
        return Vec::new();
    };
    let mut entries: Vec<ConfigAuditEntry> = raw
        .lines()
        .filter_map(|l| serde_json::from_str::<ConfigAuditEntry>(l).ok())
        .collect();
    if entries.len() > limit {
        entries.drain(..entries.len() - limit);
    }
    entries.reverse();
    entries
}

pub(crate) fn write_file_atomic_0600(path: &Path, bytes: &[u8]) -> Result<(), String> {
    workbench_proto::write_file_atomic_0600(path, bytes)
        .map_err(|e| format!("failed atomically writing `{}`: {e}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use uuid::Uuid;

    fn temp_path(tag: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("anix-node-cfg-{tag}-{}", Uuid::new_v4().simple()));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn provider_config_preserves_comments_and_enforces_write_only_secrets() {
        let dir = temp_path("providers");
        let cfg = dir.join("config.toml");
        fs::write(
            &cfg,
            "# Human comment preserved\n[defaults]\nmodel = \"openai/gpt-5\"\n\n[providers.openai]\nbin = \"anix-provider-openai-responses\"\nbase_url = \"https://api.example.com/v1\"\napi_key = \"sk-super-secret-9999\"\n",
        )
        .unwrap();

        let (defs, provs) = read_anix_config_view(&cfg).unwrap();
        assert_eq!(defs.model.as_deref(), Some("openai/gpt-5"));
        assert_eq!(provs.len(), 1);
        assert!(provs[0].has_api_key);
        assert_eq!(provs[0].api_key_hint.as_deref(), Some("•••9999"));
        let serialized = serde_json::to_string(&provs).unwrap();
        assert!(!serialized.contains("sk-super-secret"));

        // Editing base_url with empty api_key MUST keep existing secret intact!
        let summary = update_anix_config(
            &cfg,
            &ProvidersUpdateRequest {
                defaults: Some(AnixDefaultsView {
                    model: Some("openai/gpt-5.2".into()),
                    ..Default::default()
                }),
                upsert: vec![ProviderUpsertRequest {
                    name: "openai".into(),
                    bin: "anix-provider-openai-responses".into(),
                    base_url: Some("https://new.example.com/v1".into()),
                    api_key_env: None,
                    api_key: Some(String::new()),
                    clear_api_key: false,
                    timeout_sec: Some(90),
                }],
                delete: vec![],
            },
        )
        .unwrap();
        assert!(!summary.contains("sk-super-secret"));
        let raw_after = fs::read_to_string(&cfg).unwrap();
        assert!(raw_after.contains("# Human comment preserved"));
        assert!(raw_after.contains("sk-super-secret-9999"));
        assert!(raw_after.contains("https://new.example.com/v1"));
        assert!(raw_after.contains("model = \"openai/gpt-5.2\""));

        // Explicit clear_api_key removes secret.
        update_anix_config(
            &cfg,
            &ProvidersUpdateRequest {
                upsert: vec![ProviderUpsertRequest {
                    name: "openai".into(),
                    bin: "anix-provider-openai-responses".into(),
                    base_url: Some("https://new.example.com/v1".into()),
                    api_key_env: Some("OPENAI_API_KEY".into()),
                    api_key: None,
                    clear_api_key: true,
                    timeout_sec: Some(90),
                }],
                ..Default::default()
            },
        )
        .unwrap();
        let (_, provs2) = read_anix_config_view(&cfg).unwrap();
        assert!(!provs2[0].has_api_key);
        assert_eq!(provs2[0].api_key_env.as_deref(), Some("OPENAI_API_KEY"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn hive_config_anti_lockout_blocks_clearing_both_listen_and_relay_remotely() {
        let dir = temp_path("hive");
        let cfg = dir.join("hive.toml");
        fs::write(
            &cfg,
            "# Cluster node config\nnode_id = \"vps-1\"\nlisten = \"0.0.0.0:19001\"\nrelay = \"http://1.2.3.4:39777\"\ndirect_reachable = true\n",
        )
        .unwrap();

        let err = update_hive_node_config(
            &cfg,
            &HiveNodeConfigUpdateRequest {
                listen: Some(None),
                relay: Some(None),
                ..Default::default()
            },
            true,
        )
        .unwrap_err();
        assert!(err.contains("anti-lockout"));

        // Valid update succeeds and keeps comment.
        update_hive_node_config(
            &cfg,
            &HiveNodeConfigUpdateRequest {
                direct_reachable: Some(false),
                spawner_max_agents: Some(12),
                ..Default::default()
            },
            true,
        )
        .unwrap();
        let view = read_hive_node_config(&cfg, "fallback").unwrap();
        assert!(!view.direct_reachable);
        assert_eq!(view.spawner_max_agents, 12);
        assert!(
            fs::read_to_string(&cfg)
                .unwrap()
                .contains("# Cluster node config")
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn secret_masking_validators_and_audit_log_enforce_safety() {
        // Empty secrets return None; short secrets (< 8 chars) never expose plaintext characters.
        assert_eq!(mask_secret_hint("   "), None);
        assert_eq!(mask_secret_hint("abc").as_deref(), Some("••••"));
        assert_eq!(mask_secret_hint("1234567").as_deref(), Some("••••"));
        let hint = mask_secret_hint("sk-1234567890abcdef").expect("non-empty hint");
        assert_eq!(hint, "•••cdef");
        assert!(!hint.contains("sk-"));
        assert!(!hint.contains("567890"));

        assert!(validate_provider_name("openai-responses").is_ok());
        assert!(validate_provider_name("bad name").is_err());
        assert!(validate_provider_name("").is_err());
        assert!(validate_provider_bin("anix-provider-openai").is_ok());
        assert!(validate_provider_bin("../evil").is_err());
        assert!(validate_provider_bin("/usr/bin/sh").is_err());
        assert!(validate_http_url("https://api.openai.com/v1").is_ok());
        assert!(validate_http_url("file:///etc/passwd").is_err());
        assert!(validate_http_url("https://evil.com\r\nX-Inject: 1").is_err());
        assert!(validate_env_name("OPENAI_API_KEY").is_ok());
        assert!(validate_env_name("BAD-ENV").is_err());
        assert!(validate_env_name("").is_err());

        // Audit log tolerates corrupt lines and respects limit (newest first).
        let dir = temp_path("audit");
        let log_path = dir.join("audit.jsonl");
        fs::create_dir_all(&dir).unwrap();
        fs::write(&log_path, "corrupt-not-json\n").unwrap();
        append_config_audit_at(&log_path, "local:web", "providers", "first").unwrap();
        append_config_audit_at(&log_path, "admin@mac", "hive", "second").unwrap();
        append_config_audit_at(&log_path, "local:web", "agent", "third").unwrap();

        let recent = read_recent_config_audit_at(&log_path, 2);
        assert_eq!(recent.len(), 2);
        assert_eq!(recent[0].summary, "third");
        assert_eq!(recent[1].summary, "second");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn nullable_opt_distinguishes_omitted_null_and_present_values() {
        let omitted: AgentPrefsUpdateRequest = serde_json::from_str("{}").unwrap();
        assert_eq!(omitted.max_turns, None);

        let cleared: AgentPrefsUpdateRequest =
            serde_json::from_str(r#"{"max_turns": null}"#).unwrap();
        assert_eq!(cleared.max_turns, Some(None));

        let set_val: AgentPrefsUpdateRequest =
            serde_json::from_str(r#"{"max_turns": 42}"#).unwrap();
        assert_eq!(set_val.max_turns, Some(Some(42)));

        let hive_clear: HiveNodeConfigUpdateRequest =
            serde_json::from_str(r#"{"listen": null, "relay": "http://1.2.3.4:39777"}"#).unwrap();
        assert_eq!(hive_clear.listen, Some(None));
        assert_eq!(hive_clear.advertise, None);
        assert_eq!(
            hive_clear.relay,
            Some(Some("http://1.2.3.4:39777".to_owned()))
        );
    }
}
