//! Centralized workflow trigger registry (`~/.config/anix/workflows.toml`), pure-Rust 5-field
//! Cron parser/matcher, Webhook constant-time secret/HMAC-SHA256 verifier, and Hive caller
//! allowlist matcher.
//!
//! Security invariant: repository scripts in `./.anix/workflows/` are ALWAYS manual-run only.
//! Cron, Webhook, and remote Hive (`cap://wf.<node>`) triggers may ONLY be enabled in this
//! centralized config file by the local human administrator (`LocalAdmin`, never via MCP/agent).

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::ENV_WF_RUN_ID;

pub const WORKFLOWS_CONFIG_VERSION: u32 = 1;
pub const ENV_WF_CONFIG: &str = "ANIX_WF_CONFIG";
pub const ENV_TRIGGERS_CONFIG: &str = "ANIX_TRIGGERS_CONFIG";

fn is_false_bool(v: &bool) -> bool {
    !*v
}

/// Target invoked when a centralized trigger fires (Workflow script, Bot Wakeup, or Direct Bot Say).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum TriggerTarget {
    /// Launch a deterministic durable workflow script via `anix-workflow`.
    Workflow {
        path: PathBuf,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cwd: Option<PathBuf>,
    },
    /// Wake a first-class Always-On `Bot` by enqueuing a Maildir inbox event.
    Bot {
        bot_id: String,
        #[serde(default)]
        prompt: String,
    },
    /// Deterministic zero-LLM direct `bot say` delivery to a Bot's chat stream & Outbox.
    BotSay {
        bot_id: String,
        #[serde(default)]
        text: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        file: Option<PathBuf>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        title: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        level: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        goal_id: Option<String>,
        #[serde(default, skip_serializing_if = "is_false_bool")]
        silent: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        if_goal_open: Option<String>,
    },
}

fn is_empty_path(path: &Path) -> bool {
    path.as_os_str().is_empty()
}

/// Overlap control when a scheduled/webhook/Hive trigger fires while a previous run of the
/// same workflow is still active (`running` or `waiting`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConcurrencyPolicy {
    /// Drop the new trigger when an active run already exists (default, prevents stampedes).
    #[default]
    Skip,
    /// Allow at most 1 pending queued trigger behind the active run.
    Queue,
    /// Cancel the active run and start the new one immediately.
    Replace,
}

impl ConcurrencyPolicy {
    pub fn parse_str(raw: &str) -> Result<Self, String> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "skip" => Ok(Self::Skip),
            "queue" => Ok(Self::Queue),
            "replace" | "cancel_previous" => Ok(Self::Replace),
            other => Err(format!(
                "invalid concurrency policy `{other}` (expected `skip`, `queue`, or `replace`)"
            )),
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Skip => "skip",
            Self::Queue => "queue",
            Self::Replace => "replace",
        }
    }
}

/// Behavior for cron triggers missed while the daemon was offline or laptop asleep.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MissedTriggerPolicy {
    /// Never flood missed ticks on wake (default).
    #[default]
    Skip,
    /// Run at most once if one or more ticks were missed while offline.
    CatchUpOnce,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WebhookTriggerSpec {
    pub slug: String,
    pub secret: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HiveTriggerSpec {
    /// Explicit caller selectors (`node:<id>`, `tag:<tag>`, `role:admin`, `role:worker`, `*`).
    /// Empty list denies all remote Hive callers (fail-closed, even for Admin peers!).
    #[serde(default)]
    pub allow: Vec<String>,
    /// Maximum approval policy permitted for any agent session created/driven by this remote run
    /// (`plan` | `ask` | `auto`; defaults to `ask` when omitted).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_policy: Option<String>,
}

fn is_zero_u64(v: &u64) -> bool {
    *v == 0
}

/// Maximum configurable quiet-window debounce for PeerStore triggers (1 hour).
pub const MAX_STORE_DEBOUNCE_SECS: u64 = 3600;
/// Maximum configurable ceiling on continuous-write debounce wait (24 hours).
pub const MAX_STORE_MAX_WAIT_SECS: u64 = 86_400;

/// Event-driven trigger firing whenever matching records change in PeerStore
/// (local writes, Hive peer pushes, or anti-entropy sync merges).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoreTriggerSpec {
    /// PeerStore namespace to observe (e.g. `board`, `tech_tree`, `memory`).
    pub namespace: String,
    /// Optional record key prefix filter (e.g. `msg/gpu/`). Matches all keys when omitted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key_prefix: Option<String>,
    /// Whether LWW tombstone deletions also trigger this workflow (default `false`).
    #[serde(default)]
    pub include_deletes: bool,
    /// Whether writes originating from this same workflow (`ANIX_WF_NAME`) may re-trigger it
    /// (default `false` to prevent self-trigger feedback loops).
    #[serde(default)]
    pub allow_self_trigger: bool,
    /// Quiet-window debounce in seconds (`0` = immediate dispatch). When `> 0`, bursts of
    /// matching PeerStore writes are coalesced per key (latest record wins) and dispatched once
    /// writes stay quiet for `debounce_secs`.
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    pub debounce_secs: u64,
    /// Optional hard upper bound in seconds on total debounce delay during sustained bursts
    /// (prevents starvation). When `0` and `debounce_secs > 0`, defaults to `min(debounce_secs * 4, 3600)`.
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    pub max_wait_secs: u64,
}

impl StoreTriggerSpec {
    /// Return true when a PeerStore mutation `(ns, key, deleted)` satisfies this trigger filter.
    pub fn matches(&self, ns: &str, key: &str, deleted: bool) -> bool {
        if deleted && !self.include_deletes {
            return false;
        }
        if self.namespace != ns {
            return false;
        }
        if let Some(ref pfx) = self.key_prefix
            && !pfx.is_empty()
            && !key.starts_with(pfx.as_str())
        {
            return false;
        }
        true
    }

    /// Effective hard upper bound on debounce delay in seconds (`0` when debouncing is disabled).
    pub fn effective_max_wait_secs(&self) -> u64 {
        if self.debounce_secs == 0 {
            return 0;
        }
        if self.max_wait_secs > 0 {
            self.max_wait_secs.max(self.debounce_secs)
        } else {
            self.debounce_secs
                .saturating_mul(4)
                .min(MAX_STORE_DEBOUNCE_SECS)
                .max(self.debounce_secs)
        }
    }

    /// Attach validated debounce & max-wait settings to this trigger spec.
    pub fn with_debounce(mut self, debounce_secs: u64, max_wait_secs: u64) -> Result<Self, String> {
        let (d, m) = validate_store_debounce(debounce_secs, max_wait_secs)?;
        self.debounce_secs = d;
        self.max_wait_secs = m;
        Ok(self)
    }
}

/// Validate `(debounce_secs, max_wait_secs)` bounds for a PeerStore trigger.
pub fn validate_store_debounce(debounce_secs: u64, max_wait_secs: u64) -> Result<(u64, u64), String> {
    if debounce_secs > MAX_STORE_DEBOUNCE_SECS {
        return Err(format!(
            "store trigger debounce_secs must be <= {MAX_STORE_DEBOUNCE_SECS}"
        ));
    }
    if max_wait_secs > MAX_STORE_MAX_WAIT_SECS {
        return Err(format!(
            "store trigger max_wait_secs must be <= {MAX_STORE_MAX_WAIT_SECS}"
        ));
    }
    if debounce_secs == 0 {
        return Ok((0, 0));
    }
    if max_wait_secs > 0 && max_wait_secs < debounce_secs {
        return Err(format!(
            "store trigger max_wait_secs ({max_wait_secs}) must be >= debounce_secs ({debounce_secs})"
        ));
    }
    Ok((debounce_secs, max_wait_secs))
}

/// Validate a PeerStore namespace identifier (`[a-z0-9][a-z0-9._-]{0,63}`).
pub fn validate_store_namespace(raw: &str) -> Result<String, String> {
    let clean = raw.trim().to_ascii_lowercase();
    if clean.is_empty() || clean.len() > 64 {
        return Err("store trigger namespace must be 1..=64 characters".to_owned());
    }
    if clean.contains("..") || clean.starts_with('.') || clean.ends_with('.') {
        return Err(format!("invalid store trigger namespace `{raw}`"));
    }
    let bytes = clean.as_bytes();
    if !(bytes[0].is_ascii_lowercase() || bytes[0].is_ascii_digit())
        || !bytes.iter().all(|b| {
            b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'-' | b'_' | b'.')
        })
    {
        return Err(format!(
            "invalid store trigger namespace `{raw}` (expected [a-z0-9][a-z0-9._-]*)"
        ));
    }
    Ok(clean)
}

/// Validate an optional PeerStore key prefix filter (rejects `..`, control chars, backslashes).
pub fn validate_store_key_prefix(raw: &str) -> Result<Option<String>, String> {
    let trimmed = raw.trim().trim_start_matches('/');
    if trimmed.is_empty() {
        return Ok(None);
    }
    if trimmed.len() > 240
        || trimmed.contains("..")
        || trimmed.contains('\\')
        || trimmed.chars().any(char::is_control)
    {
        return Err(format!("invalid store trigger key_prefix `{raw}`"));
    }
    Ok(Some(trimmed.to_owned()))
}

/// Parse CLI shorthand `<namespace>` or `<namespace>:<key_prefix>` into a [`StoreTriggerSpec`].
pub fn parse_store_trigger_arg(
    raw: &str,
    include_deletes: bool,
    allow_self_trigger: bool,
) -> Result<StoreTriggerSpec, String> {
    let (raw_ns, raw_pfx) = match raw.split_once(':') {
        Some((n, p)) => (n, Some(p)),
        None => (raw, None),
    };
    let namespace = validate_store_namespace(raw_ns)?;
    let key_prefix = match raw_pfx {
        Some(p) => validate_store_key_prefix(p)?,
        None => None,
    };
    Ok(StoreTriggerSpec {
        namespace,
        key_prefix,
        include_deletes,
        allow_self_trigger,
        debounce_secs: 0,
        max_wait_secs: 0,
    })
}

/// Centralized trigger registration inside `~/.config/anix/workflows.toml` (or `triggers.toml`).
///
/// Supports routing any trigger source (`schedule` cron, one-shot `fire_at_unix`, `webhook`,
/// `hive`, or `store`) to either a durable `Workflow` script or a first-class Always-On `Bot`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkflowTriggerEntry {
    /// Legacy/shorthand workflow script path (used when `target` is omitted).
    #[serde(default, skip_serializing_if = "is_empty_path")]
    pub path: PathBuf,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<PathBuf>,
    /// Unified target dispatch (`Workflow` or `Bot`). When `None`, falls back to `Workflow { path, cwd }`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<TriggerTarget>,
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// Optional 5-field cron expression (`minute hour dom mon dow`, evaluated in UTC).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub schedule: Option<String>,
    /// Optional one-shot UTC unix timestamp (`once` trigger). Automatically marked fired after dispatch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fire_at_unix: Option<i64>,
    /// Recorded UTC unix timestamp when a one-shot trigger fired (prevents duplicate replay).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fired_at_unix: Option<i64>,
    #[serde(default)]
    pub concurrency: ConcurrencyPolicy,
    #[serde(default)]
    pub missed_trigger: MissedTriggerPolicy,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub webhook: Option<WebhookTriggerSpec>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hive: Option<HiveTriggerSpec>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub store: Option<StoreTriggerSpec>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub default_inputs: BTreeMap<String, String>,
    /// Optional max policy cap for automated (cron/webhook) runs as well.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_policy: Option<String>,
}

impl WorkflowTriggerEntry {
    /// Resolve the canonical [`TriggerTarget`] (falling back to `path`/`cwd` for legacy workflow entries).
    pub fn effective_target(&self) -> Result<TriggerTarget, String> {
        if let Some(ref target) = self.target {
            return Ok(target.clone());
        }
        if !self.path.as_os_str().is_empty() {
            return Ok(TriggerTarget::Workflow {
                path: self.path.clone(),
                cwd: self.cwd.clone(),
            });
        }
        Err("trigger entry has neither `target` nor workflow `path`".to_owned())
    }

    pub fn is_bot_target(&self) -> bool {
        matches!(
            self.target,
            Some(TriggerTarget::Bot { .. } | TriggerTarget::BotSay { .. })
        )
    }

    pub fn is_bot_say_target(&self) -> bool {
        matches!(self.target, Some(TriggerTarget::BotSay { .. }))
    }

    pub fn bot_id(&self) -> Option<&str> {
        match self.target {
            Some(TriggerTarget::Bot { ref bot_id, .. })
            | Some(TriggerTarget::BotSay { ref bot_id, .. }) => Some(bot_id.as_str()),
            _ => None,
        }
    }
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkflowsConfig {
    #[serde(default = "default_cfg_version")]
    pub version: u32,
    #[serde(default, alias = "triggers")]
    pub workflows: BTreeMap<String, WorkflowTriggerEntry>,
}

fn default_cfg_version() -> u32 {
    WORKFLOWS_CONFIG_VERSION
}

impl Default for WorkflowsConfig {
    fn default() -> Self {
        Self {
            version: WORKFLOWS_CONFIG_VERSION,
            workflows: BTreeMap::new(),
        }
    }
}

/// Resolve centralized triggers config path:
/// `$ANIX_TRIGGERS_CONFIG` -> `$ANIX_WF_CONFIG` -> `~/.config/anix/triggers.toml` (if present)
/// -> `~/.config/anix/workflows.toml` (if legacy file exists) -> `~/.config/anix/triggers.toml`.
pub fn default_triggers_config_path() -> PathBuf {
    if let Ok(explicit) = std::env::var(ENV_TRIGGERS_CONFIG)
        && !explicit.trim().is_empty()
    {
        return PathBuf::from(explicit.trim());
    }
    if let Ok(explicit) = std::env::var(ENV_WF_CONFIG)
        && !explicit.trim().is_empty()
    {
        return PathBuf::from(explicit.trim());
    }
    let dir = workbench_proto::xdg_config_root()
        .unwrap_or_else(|| PathBuf::from("."))
        .join("anix");
    let triggers_path = dir.join("triggers.toml");
    if triggers_path.is_file() {
        return triggers_path;
    }
    let legacy_path = dir.join("workflows.toml");
    if legacy_path.is_file() {
        return legacy_path;
    }
    triggers_path
}

/// Alias kept for existing workflow CLI/tests so workflow and trigger tools always share one file.
pub fn default_workflows_config_path() -> PathBuf {
    default_triggers_config_path()
}

pub fn load_workflows_config(path: &Path) -> Result<WorkflowsConfig, String> {
    let raw = match fs::read_to_string(path) {
        Ok(s) => s,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return Ok(WorkflowsConfig::default());
        }
        Err(err) => return Err(format!("failed reading `{}`: {err}", path.display())),
    };
    let cfg: WorkflowsConfig =
        toml::from_str(&raw).map_err(|e| format!("invalid TOML in `{}`: {e}", path.display()))?;
    if cfg.version > WORKFLOWS_CONFIG_VERSION {
        return Err(format!(
            "unsupported workflows.toml version {} (max supported: {WORKFLOWS_CONFIG_VERSION})",
            cfg.version
        ));
    }
    Ok(cfg)
}

pub fn save_workflows_config(path: &Path, cfg: &WorkflowsConfig) -> Result<(), String> {
    let raw =
        toml::to_string_pretty(cfg).map_err(|e| format!("failed encoding workflows.toml: {e}"))?;
    workbench_proto::write_file_atomic_0600(path, raw.as_bytes())
        .map_err(|e| format!("failed writing `{}`: {e}", path.display()))
}

/// Guard ensuring `wf enable` / `wf disable` are invoked directly by a local human admin,
/// NEVER from inside an AI agent subprocess or workflow step (blocking prompt-injection backdoors).
pub fn ensure_local_human_admin_cli() -> Result<(), String> {
    for forbidden in ["ANIX_SESSION_ID", ENV_WF_RUN_ID, "ANIX_AGENT"] {
        if std::env::var(forbidden)
            .ok()
            .is_some_and(|v| !v.trim().is_empty())
        {
            return Err(format!(
                "refusing trigger mutation inside agent/workflow context (`{forbidden}` is set); triggers may only be enabled directly by the local human administrator"
            ));
        }
    }
    Ok(())
}

/// Validate a webhook slug (`[a-z0-9._-]`, 1..=64 chars).
pub fn validate_webhook_slug(raw: &str) -> Result<String, String> {
    let s = raw.trim().to_ascii_lowercase();
    if s.is_empty() || s.len() > 64 {
        return Err("webhook slug must be 1..=64 characters".to_owned());
    }
    if !s
        .bytes()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'.' | b'_' | b'-'))
    {
        return Err(format!(
            "invalid webhook slug `{raw}`: only `[a-z0-9._-]` are allowed"
        ));
    }
    Ok(s)
}

/// Generate a random 32-byte hex webhook secret (`whsec_...`).
pub fn generate_webhook_secret() -> String {
    format!(
        "whsec_{}{}",
        uuid::Uuid::new_v4().simple(),
        uuid::Uuid::new_v4().simple()
    )
}

/// Constant-time byte slice equality check.
pub fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff: u8 = 0;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

/// Compute lowercase hex HMAC-SHA256 (RFC 2104) using `sha2::Sha256` with zero extra crates.
pub fn hmac_sha256_hex(secret: &[u8], message: &[u8]) -> String {
    const BLOCK_SIZE: usize = 64;
    let mut key_block = [0u8; BLOCK_SIZE];
    if secret.len() > BLOCK_SIZE {
        let digest = Sha256::digest(secret);
        key_block[..digest.len()].copy_from_slice(&digest);
    } else {
        key_block[..secret.len()].copy_from_slice(secret);
    }
    let mut ipad = [0x36u8; BLOCK_SIZE];
    let mut opad = [0x5cu8; BLOCK_SIZE];
    for i in 0..BLOCK_SIZE {
        ipad[i] ^= key_block[i];
        opad[i] ^= key_block[i];
    }
    let mut inner = Sha256::new();
    inner.update(ipad);
    inner.update(message);
    let inner_digest = inner.finalize();

    let mut outer = Sha256::new();
    outer.update(opad);
    outer.update(inner_digest);
    let mac = outer.finalize();

    let mut out = String::with_capacity(mac.len() * 2);
    for b in mac {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

/// Verify inbound webhook authentication via either:
/// 1. Direct shared secret (`X-Anix-Webhook-Secret` or `Authorization: Bearer <secret>`), or
/// 2. GitHub/Gitea-compatible `X-Hub-Signature-256: sha256=<hex>` HMAC-SHA256 over the raw body.
pub fn verify_webhook_auth(
    expected_secret: &str,
    bearer_or_header_secret: Option<&str>,
    hub_sig_256: Option<&str>,
    raw_body: &[u8],
) -> bool {
    if expected_secret.is_empty() {
        return false;
    }
    if let Some(provided) = bearer_or_header_secret
        && ct_eq(provided.trim().as_bytes(), expected_secret.as_bytes())
    {
        return true;
    }
    if let Some(sig_hdr) = hub_sig_256
        && let Some(hex_sig) = sig_hdr.trim().strip_prefix("sha256=")
    {
        let expected_mac = hmac_sha256_hex(expected_secret.as_bytes(), raw_body);
        return ct_eq(
            hex_sig.to_ascii_lowercase().as_bytes(),
            expected_mac.as_bytes(),
        );
    }
    false
}

/// Match an authenticated Hive caller against explicit workflow `hive.allow` selectors
/// (`node:<id>`, `tag:<tag>`, `role:<admin|worker|readonly>`, or `*`).
pub fn matches_hive_allowlist(
    allow: &[String],
    caller_node: &str,
    caller_role: &str,
    caller_tags: &[String],
) -> bool {
    for raw in allow {
        let sel = raw.trim();
        if sel == "*" {
            return true;
        }
        if let Some(node) = sel.strip_prefix("node:")
            && node.trim().eq_ignore_ascii_case(caller_node)
        {
            return true;
        }
        if let Some(role) = sel.strip_prefix("role:")
            && role.trim().eq_ignore_ascii_case(caller_role)
        {
            return true;
        }
        if let Some(tag) = sel.strip_prefix("tag:")
            && caller_tags
                .iter()
                .any(|t| t.eq_ignore_ascii_case(tag.trim()))
        {
            return true;
        }
    }
    false
}

/// Parse a human-friendly duration string (`30s`, `5m`, `2h`, `1d`, or bare seconds) into seconds.
pub use workbench_proto::parse_duration_secs;

/// Pure-Rust 5-field Cron expression (`minute hour dom month dow`, UTC).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CronExpr {
    minutes: u64, // bits 0..=59
    hours: u32,   // bits 0..=23
    doms: u32,    // bits 1..=31
    months: u16,  // bits 1..=12
    dows: u8,     // bits 0..=6 (0 = Sunday)
    dom_wild: bool,
    dow_wild: bool,
}

impl CronExpr {
    pub fn parse(raw: &str) -> Result<Self, String> {
        let fields: Vec<&str> = raw.split_whitespace().collect();
        if fields.len() != 5 {
            return Err(format!(
                "invalid cron `{raw}`: expected 5 fields (`minute hour dom month dow`)"
            ));
        }
        let minutes = parse_cron_field(fields[0], 0, 59, false)?;
        let hours = parse_cron_field(fields[1], 0, 23, false)? as u32;
        let dom_wild = fields[2] == "*";
        let doms = parse_cron_field(fields[2], 1, 31, false)? as u32;
        let months = parse_cron_field(fields[3], 1, 12, false)? as u16;
        let dow_wild = fields[4] == "*";
        let dows = parse_cron_field(fields[4], 0, 6, true)? as u8;
        Ok(Self {
            minutes,
            hours,
            doms,
            months,
            dows,
            dom_wild,
            dow_wild,
        })
    }

    /// Returns `true` when the UTC minute represented by `unix_secs` satisfies this expression.
    pub fn matches_unix_utc(&self, unix_secs: i64) -> bool {
        let days = unix_secs.div_euclid(86_400);
        let rem = unix_secs.rem_euclid(86_400);
        let hour = (rem / 3600) as u32;
        let minute = ((rem % 3600) / 60) as u32;
        let (_y, month, dom) = workbench_proto::time::civil_from_days(days);
        // 1970-01-01 was Thursday (dow = 4 where Sunday = 0).
        let dow = (days + 4).rem_euclid(7) as u32;

        if (self.minutes & (1u64 << minute)) == 0 {
            return false;
        }
        if (self.hours & (1u32 << hour)) == 0 {
            return false;
        }
        if (self.months & (1u16 << month)) == 0 {
            return false;
        }
        let dom_ok = (self.doms & (1u32 << dom)) != 0;
        let dow_ok = (self.dows & (1u8 << dow)) != 0;
        if self.dom_wild && self.dow_wild {
            true
        } else if self.dom_wild {
            dow_ok
        } else if self.dow_wild {
            dom_ok
        } else {
            // Standard Vixie cron: if both dom and dow are restricted, match EITHER.
            dom_ok || dow_ok
        }
    }

    /// Compute the next matching UTC unix timestamp strictly after `after_unix` (within 366 days).
    pub fn next_unix_utc(&self, after_unix: i64) -> Option<i64> {
        let mut ts = (after_unix.div_euclid(60) + 1) * 60;
        let limit = ts.saturating_add(366 * 86_400);
        while ts <= limit {
            let days = ts.div_euclid(86_400);
            let rem = ts.rem_euclid(86_400);
            let hour = (rem / 3600) as u32;
            let minute = ((rem % 3600) / 60) as u32;
            let (_y, month, dom) = workbench_proto::time::civil_from_days(days);
            let dow = (days + 4).rem_euclid(7) as u32;

            let month_ok = (self.months & (1u16 << month)) != 0;
            let dom_ok = (self.doms & (1u32 << dom)) != 0;
            let dow_ok = (self.dows & (1u8 << dow)) != 0;
            let day_ok = if self.dom_wild && self.dow_wild {
                true
            } else if self.dom_wild {
                dow_ok
            } else if self.dow_wild {
                dom_ok
            } else {
                dom_ok || dow_ok
            };
            if !month_ok || !day_ok {
                ts = (days + 1) * 86_400;
                continue;
            }
            if (self.hours & (1u32 << hour)) == 0 {
                ts = days * 86_400 + i64::from(hour + 1) * 3600;
                continue;
            }
            if (self.minutes & (1u64 << minute)) != 0 {
                return Some(ts);
            }
            ts += 60;
        }
        None
    }
}

fn parse_cron_field(
    field: &str,
    min: u32,
    max: u32,
    allow_seven_as_zero: bool,
) -> Result<u64, String> {
    let mut mask: u64 = 0;
    for part in field.split(',') {
        let p = part.trim();
        if p.is_empty() {
            return Err(format!("empty cron segment in `{field}`"));
        }
        let (range_part, step) = match p.split_once('/') {
            Some((r, s)) => {
                let st: u32 = s
                    .parse()
                    .ok()
                    .filter(|&v| v > 0)
                    .ok_or_else(|| format!("invalid cron step `{s}` in `{field}`"))?;
                (r, st)
            }
            None => (p, 1),
        };
        let (start, end) = if range_part == "*" {
            (min, max)
        } else if let Some((a, b)) = range_part.split_once('-') {
            let sa = parse_cron_num(a, min, max, allow_seven_as_zero)?;
            let sb = parse_cron_num(b, min, max, allow_seven_as_zero)?;
            if sa > sb {
                return Err(format!("invalid cron range `{range_part}` in `{field}`"));
            }
            (sa, sb)
        } else {
            let single = parse_cron_num(range_part, min, max, allow_seven_as_zero)?;
            if p.contains('/') {
                (single, max)
            } else {
                (single, single)
            }
        };
        let mut cur = start;
        while cur <= end {
            mask |= 1u64 << cur;
            match cur.checked_add(step) {
                Some(next) => cur = next,
                None => break,
            }
        }
    }
    if mask == 0 {
        return Err(format!("cron field `{field}` matched no values"));
    }
    Ok(mask)
}

fn parse_cron_num(raw: &str, min: u32, max: u32, allow_seven_as_zero: bool) -> Result<u32, String> {
    let mut v: u32 = raw
        .trim()
        .parse()
        .map_err(|_| format!("invalid cron number `{raw}`"))?;
    if allow_seven_as_zero && v == 7 {
        v = 0;
    }
    if v < min || v > max {
        return Err(format!("cron value {v} out of range {min}..={max}"));
    }
    Ok(v)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cron_parser_and_utc_matcher_handle_steps_ranges_and_dow() {
        let expr = CronExpr::parse("*/15 9-17 * * 1-5").unwrap();
        // 2026-12-18 is Friday (dow=5). 09:30 UTC matches; 09:31 and 08:00 do not.
        let fri_0930 = workbench_proto::parse_rfc3339_unix("2026-12-18T09:30:00Z").unwrap();
        let fri_0931 = workbench_proto::parse_rfc3339_unix("2026-12-18T09:31:00Z").unwrap();
        let sat_0930 = workbench_proto::parse_rfc3339_unix("2026-12-19T09:30:00Z").unwrap();
        assert!(expr.matches_unix_utc(fri_0930));
        assert!(!expr.matches_unix_utc(fri_0931));
        assert!(!expr.matches_unix_utc(sat_0930));
        assert_eq!(
            expr.next_unix_utc(fri_0930),
            Some(workbench_proto::parse_rfc3339_unix("2026-12-18T09:45:00Z").unwrap())
        );
        assert_eq!(
            expr.next_unix_utc(sat_0930),
            Some(workbench_proto::parse_rfc3339_unix("2026-12-21T09:00:00Z").unwrap())
        );

        // 7 == Sunday alias.
        let sun = CronExpr::parse("0 0 * * 7").unwrap();
        let sun_0000 = workbench_proto::parse_rfc3339_unix("2026-12-20T00:00:00Z").unwrap();
        assert!(sun.matches_unix_utc(sun_0000));
        assert!(CronExpr::parse("bad cron").is_err());
    }

    #[test]
    fn webhook_hmac_and_direct_secret_verify_cleanly() {
        let secret = "whsec_test_secret_123";
        let body = br#"{"action":"opened","number":42}"#;
        let sig = format!("sha256={}", hmac_sha256_hex(secret.as_bytes(), body));
        assert!(verify_webhook_auth(secret, Some(secret), None, body));
        assert!(verify_webhook_auth(secret, None, Some(&sig), body));
        assert!(!verify_webhook_auth(secret, Some("wrong"), None, body));
        assert!(!verify_webhook_auth(
            secret,
            None,
            Some("sha256=deadbeef"),
            body
        ));
    }

    #[test]
    fn hive_allowlist_matches_node_tag_role_and_fails_closed_when_empty() {
        assert!(!matches_hive_allowlist(&[], "esp32-door", "admin", &[]));
        let allow = vec!["node:esp32-door".into(), "tag:sensor".into()];
        assert!(matches_hive_allowlist(&allow, "esp32-door", "worker", &[]));
        assert!(matches_hive_allowlist(
            &allow,
            "esp32-temp",
            "worker",
            &["sensor".into()]
        ));
        assert!(!matches_hive_allowlist(
            &allow,
            "random-admin",
            "admin",
            &[]
        ));
    }

    #[test]
    fn duration_parser_supports_common_units() {
        assert_eq!(parse_duration_secs("30s").unwrap(), 30);
        assert_eq!(parse_duration_secs("5m").unwrap(), 300);
        assert_eq!(parse_duration_secs("2h").unwrap(), 7200);
        assert_eq!(parse_duration_secs("1d").unwrap(), 86_400);
        assert!(parse_duration_secs("0s").is_err());
    }

    #[test]
    fn store_trigger_spec_parses_matches_and_roundtrips_toml() {
        let s1 = parse_store_trigger_arg("board:msg/gpu/", false, false)
            .unwrap()
            .with_debounce(15, 60)
            .unwrap();
        assert_eq!(s1.namespace, "board");
        assert_eq!(s1.key_prefix.as_deref(), Some("msg/gpu/"));
        assert!(!s1.include_deletes);
        assert!(!s1.allow_self_trigger);
        assert_eq!(s1.debounce_secs, 15);
        assert_eq!(s1.max_wait_secs, 60);
        assert_eq!(s1.effective_max_wait_secs(), 60);
        assert!(s1.matches("board", "msg/gpu/task-1", false));
        assert!(!s1.matches("board", "msg/gpu/task-1", true));
        assert!(!s1.matches("board", "msg/other/task-1", false));
        assert!(!s1.matches("tech_tree", "msg/gpu/task-1", false));

        let s2 = parse_store_trigger_arg("board", true, true)
            .unwrap()
            .with_debounce(10, 0)
            .unwrap();
        assert_eq!(s2.key_prefix, None);
        assert!(s2.matches("board", "anything", true));
        assert!(s2.allow_self_trigger);
        assert_eq!(s2.effective_max_wait_secs(), 40);

        assert!(validate_store_debounce(3601, 0).is_err());
        assert!(validate_store_debounce(20, 10).is_err());
        assert_eq!(validate_store_debounce(0, 99).unwrap(), (0, 0));

        assert!(parse_store_trigger_arg("../escape", false, false).is_err());
        assert!(parse_store_trigger_arg("board:../escape", false, false).is_err());

        let mut cfg = WorkflowsConfig::default();
        cfg.workflows.insert(
            "gpu-watcher".into(),
            WorkflowTriggerEntry {
                path: PathBuf::from("/tmp/watch.sh"),
                cwd: Some(PathBuf::from("/tmp")),
                target: None,
                enabled: true,
                schedule: None,
                fire_at_unix: None,
                fired_at_unix: None,
                concurrency: ConcurrencyPolicy::Queue,
                missed_trigger: MissedTriggerPolicy::Skip,
                webhook: None,
                hive: None,
                store: Some(s1.clone()),
                default_inputs: BTreeMap::new(),
                max_policy: Some("ask".into()),
            },
        );
        cfg.workflows.insert(
            "bot-morning".into(),
            WorkflowTriggerEntry {
                path: PathBuf::new(),
                cwd: None,
                target: Some(TriggerTarget::Bot {
                    bot_id: "ops-watchdog".into(),
                    prompt: "Run morning cluster check".into(),
                }),
                enabled: true,
                schedule: Some("0 9 * * *".into()),
                fire_at_unix: None,
                fired_at_unix: None,
                concurrency: ConcurrencyPolicy::Skip,
                missed_trigger: MissedTriggerPolicy::Skip,
                webhook: None,
                hive: None,
                store: None,
                default_inputs: BTreeMap::new(),
                max_policy: None,
            },
        );
        cfg.workflows.insert(
            "bot-morning-say".into(),
            WorkflowTriggerEntry {
                path: PathBuf::new(),
                cwd: None,
                target: Some(TriggerTarget::BotSay {
                    bot_id: "ops-watchdog".into(),
                    text: "Morning check-in!".into(),
                    file: None,
                    title: Some("Daily".into()),
                    level: Some("ambient".into()),
                    goal_id: None,
                    silent: false,
                    if_goal_open: Some("g_morning".into()),
                }),
                enabled: true,
                schedule: Some("0 9 * * *".into()),
                fire_at_unix: None,
                fired_at_unix: None,
                concurrency: ConcurrencyPolicy::Skip,
                missed_trigger: MissedTriggerPolicy::Skip,
                webhook: None,
                hive: None,
                store: None,
                default_inputs: BTreeMap::new(),
                max_policy: None,
            },
        );
        let raw = toml::to_string_pretty(&cfg).unwrap();
        let back: WorkflowsConfig = toml::from_str(&raw).unwrap();
        assert_eq!(back.workflows["gpu-watcher"].store.as_ref(), Some(&s1));
        assert!(matches!(
            back.workflows["gpu-watcher"].effective_target().unwrap(),
            TriggerTarget::Workflow { .. }
        ));
        assert_eq!(back.workflows["bot-morning"].bot_id(), Some("ops-watchdog"));
        assert!(matches!(
            back.workflows["bot-morning"].effective_target().unwrap(),
            TriggerTarget::Bot { ref bot_id, .. } if bot_id == "ops-watchdog"
        ));
        assert!(back.workflows["bot-morning-say"].is_bot_target());
        assert!(back.workflows["bot-morning-say"].is_bot_say_target());
        assert_eq!(
            back.workflows["bot-morning-say"].bot_id(),
            Some("ops-watchdog")
        );
        assert!(matches!(
            back.workflows["bot-morning-say"].effective_target().unwrap(),
            TriggerTarget::BotSay {
                ref bot_id,
                ref text,
                ref if_goal_open,
                ..
            } if bot_id == "ops-watchdog"
                && text == "Morning check-in!"
                && if_goal_open.as_deref() == Some("g_morning")
        ));
    }
}
