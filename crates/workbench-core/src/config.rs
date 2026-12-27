//! Layer 3 persistent user configuration (`${XDG_CONFIG_HOME:-~/.config}/anix-agent/config.json`),
//! analogous to `~/.claude.json` / `~/.claude/settings.json`.
//!
//! Strictly scoped to interactive Layer 3 UX preferences (leaving Layer 1 kernel settings such as
//! providers, models, and API keys in `~/.config/anix/config.toml`).

use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::session::ensure_dir_0700;
use crate::statusbar_presets::{DEFAULT_STATUS_BAR, resolve_preset};
use workbench_proto::ApprovalPolicy;

/// Optional host-level environment variable overriding default pinned sidebar nav items
/// (comma-separated nav IDs such as `plugin:eidren:im,plugin:eidren:tickets`, or `none` / empty
/// to fold all core views into "More" by default while keeping them accessible anytime).
pub const ENV_WEB_DEFAULT_PINNED_NAV: &str = "ANIX_WEB_DEFAULT_PINNED_NAV";

/// Parse a comma-separated list of sidebar nav IDs (`none` or empty string yields an empty list).
pub fn parse_default_pinned_nav_csv(raw: &str) -> Vec<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("none") {
        return Vec::new();
    }
    let mut out = Vec::new();
    for part in trimmed.split(',') {
        let item = part.trim();
        if !item.is_empty() && !out.iter().any(|existing| existing == item) {
            out.push(item.to_owned());
        }
    }
    out
}

/// Behavior after an inline `! <cmd>` direct shell command completes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum BangMode {
    /// Run locally; do NOT immediately wake the model, but attach output to your next prompt.
    #[default]
    Attach,
    /// Run locally and immediately deliver command + output to the worker's Maildir to trigger the model.
    Trigger,
    /// Run locally and display output only; do NOT trigger or send to the model.
    Silent,
}

impl BangMode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Attach => "attach",
            Self::Trigger => "trigger",
            Self::Silent => "silent",
        }
    }

    pub fn parse_str(raw: &str) -> Result<Self, String> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "attach" | "context" => Ok(Self::Attach),
            "trigger" | "auto" | "on" | "true" => Ok(Self::Trigger),
            "silent" | "off" | "false" | "none" => Ok(Self::Silent),
            other => Err(format!(
                "invalid bang_mode `{other}` (expected attach|trigger|silent)"
            )),
        }
    }
}

/// Persistent Layer 3 user UI preferences stored at `~/.config/anix-agent/config.json`.
///
/// Only explicit preferences mutated via TUI commands (`/config`, `/statusbar`, `Always allow`)
/// live here. Human-authored model pricing & effort profiles live in read-only
/// `~/.config/anix-agent/models.toml`; incidental runtime state (`recent_models`, `model_efforts`)
/// lives in `$XDG_STATE_HOME/anix-agent/state.json`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AgentConfig {
    /// Default shell approval policy when `--mode` is not explicitly passed on CLI (`ask|auto|plan`).
    pub default_mode: ApprovalPolicy,
    /// What to do after `! <cmd>` finishes (`attach` [default] | `trigger` | `silent`).
    pub bang_mode: BangMode,
    /// Whether thinking blocks and tool outputs start expanded (`Ctrl+O`).
    pub expand_details: bool,
    /// Whether bare `anix-agent` automatically resumes the most recent session in `cwd`.
    pub auto_resume_last: bool,
    /// Whether busy regular (non-Bot) sessions automatically resume after a daemon restart/crash
    /// (subject to crash-loop, staleness TTL, and user-cancel guardrails; default: `true`).
    pub auto_resume_sessions: bool,
    /// Whether busy Always-On Bot sessions automatically resume after a daemon restart/crash
    /// (subject to the same guardrails; default: `true`).
    pub auto_resume_bots: bool,
    /// Maximum automatic resume attempts per interrupted `turn_id` before circuit-breaking (default: `2`).
    pub inflight_max_resume_attempts: u32,
    /// Maximum seconds since interruption before skipping blind auto-resume and notifying human (default: `1800`).
    pub inflight_stale_secs: u64,
    /// Number of recent turns replayed on `-r` / `/resume`.
    pub replay_turns: usize,
    /// Shell executable used to run inline `! <cmd>` commands (defaults to `$SHELL` or `/bin/sh`).
    pub bang_shell: String,
    /// Persistent allowlist of command basenames auto-approved in `ask` mode.
    pub always_allowed_commands: Vec<String>,
    /// Emit terminal bell + OSC 9 notification when a turn exceeds this many seconds or requires
    /// shell approval (`0` disables notifications, default `10`).
    pub notify_after_secs: u64,
    /// Display currency for `{cost}`, `/context`, and `/model` (`"native"` shows each model's
    /// native currency; `"CNY"`, `"USD"`, `"EUR"`, ... converts all spend to that currency).
    pub currency: String,
    /// Optional FX rate overrides (units of currency per `1.0 USD`, e.g. `{"CNY": 7.25}`).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub fx_rates: BTreeMap<String, f64>,
    /// Optional explicit `--max-turns` override forwarded to native `anix` workers
    /// (`None` defers to `~/.config/anix/config.toml` `defaults.max_turns`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_turns: Option<u32>,
    /// Days to retain expired delegated subagent sessions, non-Git CoW copies, and temp media
    /// (`0` disables automatic deletion while still cleaning debug logs and clean worktrees).
    pub retention_days: u32,
    /// Hours of inactivity before sweeping clean managed worktrees and regenerable build caches.
    pub worktree_cleanup_hours: u32,
    /// DIY status bar template rendered dynamically with `{var}` placeholders (see `/statusbar vars`).
    pub status_bar: String,
    /// Optional host-level default pinned WebUI sidebar nav IDs (unlisted views remain available
    /// under "More", Command Palette, and direct URLs; user browser customization still overrides).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_pinned_nav: Option<Vec<String>>,
}

impl AgentConfig {
    /// Resolve effective host default pinned nav IDs (`$ANIX_WEB_DEFAULT_PINNED_NAV` overrides
    /// `config.json`'s `default_pinned_nav`; `None` preserves Anix built-in smart defaults).
    pub fn resolve_default_pinned_nav(&self) -> Option<Vec<String>> {
        if let Ok(raw) = std::env::var(ENV_WEB_DEFAULT_PINNED_NAV) {
            return Some(parse_default_pinned_nav_csv(&raw));
        }
        self.default_pinned_nav.clone()
    }
}

/// Machine-maintained incidental Layer 3 state stored at `$XDG_STATE_HOME/anix-agent/state.json`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AgentState {
    /// Recently used LLM `provider/model` IDs (newest first) surfaced by `/model` picker & completion.
    pub recent_models: Vec<String>,
    /// Last selected `reasoning_effort` per `provider/model` ID.
    pub model_efforts: BTreeMap<String, String>,
}

impl Default for AgentConfig {
    fn default() -> Self {
        let bang_shell = crate::platform::default_shell();
        Self {
            default_mode: ApprovalPolicy::Ask,
            bang_mode: BangMode::Attach,
            expand_details: false,
            auto_resume_last: false,
            auto_resume_sessions: true,
            auto_resume_bots: true,
            inflight_max_resume_attempts: crate::inflight::DEFAULT_INFLIGHT_MAX_RESUME_ATTEMPTS,
            inflight_stale_secs: crate::inflight::DEFAULT_INFLIGHT_STALE_SECS,
            replay_turns: 8,
            bang_shell,
            always_allowed_commands: Vec::new(),
            notify_after_secs: 10,
            currency: crate::pricing::DISPLAY_CURRENCY_NATIVE.to_owned(),
            fx_rates: BTreeMap::new(),
            max_turns: None,
            retention_days: 30,
            worktree_cleanup_hours: 24,
            status_bar: DEFAULT_STATUS_BAR.to_owned(),
            default_pinned_nav: None,
        }
    }
}

/// Target wire mapping for a single logical reasoning effort tier in `model_effort_profiles`.
///
/// Supports three ergonomic JSON forms in `~/.config/anix-agent/config.json`:
/// - `null` -> omit effort params (use provider default / strip override)
/// - `"high"` -> shorthand for `{"reasoning_effort": "high"}`
/// - `{"thinking": {"type": "disabled"}}` -> arbitrary `anix --param KEY=VALUE` JSON pairs
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum EffortMappingTarget {
    /// Omit reasoning parameters (`null` in JSON).
    Omit,
    /// Shorthand mapping to `reasoning_effort=<string>` (e.g. `"high"`, `"none"`, `"max"`).
    Effort(String),
    /// Explicit map of `anix --param KEY=VALUE` JSON entries.
    Params(BTreeMap<String, serde_json::Value>),
}

impl EffortMappingTarget {
    /// Expand this mapping target into `(key, json_value)` pairs passed to `anix --param`.
    pub fn to_params(&self) -> Vec<(String, serde_json::Value)> {
        match self {
            Self::Omit => Vec::new(),
            Self::Effort(s) => {
                let t = s.trim();
                if t.is_empty() || t.eq_ignore_ascii_case("default") {
                    Vec::new()
                } else {
                    vec![(
                        "reasoning_effort".into(),
                        serde_json::Value::String(t.to_owned()),
                    )]
                }
            }
            Self::Params(map) => map
                .iter()
                .filter(|(_, v)| !v.is_null())
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect(),
        }
    }

    /// Concise human-readable wire preview shown in `/model` overlay and Tab completion.
    pub fn wire_preview(&self) -> String {
        let params = self.to_params();
        if params.is_empty() {
            return "(omit / null)".into();
        }
        params
            .into_iter()
            .map(|(k, v)| match v {
                serde_json::Value::String(s) => format!("{k}={s}"),
                other => format!("{k}={other}"),
            })
            .collect::<Vec<_>>()
            .join(", ")
    }
}

/// Resolved per-model reasoning effort spectrum and wire mapping table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedEffortProfile {
    /// Origin badge displayed in `/model` preview (e.g. `config: deepseek-*` or `builtin: deepseek-compat`).
    pub source_label: String,
    /// Ordered logical tiers (excluding `"default"`, which is always prepended at index 0).
    pub tiers: Vec<(String, EffortMappingTarget)>,
}

impl ResolvedEffortProfile {
    /// Ordered effort options for the `/model` slider (`"default"` first), preserving any
    /// custom saved `current` value so users who ran `/model effort <custom>` never lose it.
    pub fn levels_with_current(&self, current: Option<&str>) -> Vec<String> {
        let mut levels = Vec::with_capacity(self.tiers.len() + 2);
        levels.push("default".to_owned());
        for (name, _) in &self.tiers {
            if !name.eq_ignore_ascii_case("default")
                && !levels.iter().any(|l| l.eq_ignore_ascii_case(name))
            {
                levels.push(name.clone());
            }
        }
        if let Some(cur) = current.map(str::trim).filter(|s| !s.is_empty())
            && !cur.eq_ignore_ascii_case("default")
            && !levels.iter().any(|l| l.eq_ignore_ascii_case(cur))
        {
            levels.push(cur.to_ascii_lowercase());
        }
        levels
    }

    /// Resolve a logical effort tier to its wire target (`None` means use provider default).
    pub fn resolve_target(&self, effort: Option<&str>) -> Option<EffortMappingTarget> {
        let norm = effort.and_then(normalize_effort_input)?;
        if let Some((_, target)) = self
            .tiers
            .iter()
            .find(|(name, _)| name.eq_ignore_ascii_case(&norm))
        {
            Some(target.clone())
        } else {
            // Custom tier entered manually via `/model effort <custom>`: pass through verbatim.
            Some(EffortMappingTarget::Effort(norm))
        }
    }

    /// Resolve a logical effort tier directly into `(key, value)` pairs for `anix --param`.
    pub fn resolve_params(&self, effort: Option<&str>) -> Vec<(String, serde_json::Value)> {
        self.resolve_target(effort)
            .map(|t| t.to_params())
            .unwrap_or_default()
    }

    /// Human-readable wire preview string for `/model` overlay and completion hints.
    pub fn wire_preview(&self, effort: Option<&str>) -> String {
        match self.resolve_target(effort) {
            None => "(provider default)".into(),
            Some(target) => target.wire_preview(),
        }
    }
}

/// Normalize user-entered reasoning effort (`"default"` / `"auto"` / `"-"` / `"reset"` -> `None`).
pub fn normalize_effort_input(raw: &str) -> Option<String> {
    let lowered = raw.trim().to_ascii_lowercase();
    if lowered.is_empty() || matches!(lowered.as_str(), "default" | "auto" | "-" | "reset") {
        None
    } else {
        Some(lowered)
    }
}

/// Built-in provider-aware + model-family fallback effort profile when no rule in
/// `config.json` `model_effort_profiles` matches `(provider, model)`.
pub fn builtin_effort_profile(provider: Option<&str>, model: &str) -> ResolvedEffortProfile {
    let p = provider.unwrap_or("").trim().to_ascii_lowercase();
    let m = model.trim().to_ascii_lowercase();
    let is_responses = p.contains("responses");
    let is_anthropic = p.contains("anthropic") || m.contains("claude");

    let effort_tier = |name: &str, wire: &str| {
        (
            name.to_owned(),
            EffortMappingTarget::Effort(wire.to_owned()),
        )
    };
    let params_tier = |name: &str, entries: Vec<(&str, serde_json::Value)>| {
        let map = entries
            .into_iter()
            .map(|(k, v)| (k.to_owned(), v))
            .collect();
        (name.to_owned(), EffortMappingTarget::Params(map))
    };

    if is_anthropic {
        ResolvedEffortProfile {
            source_label: "builtin: anthropic".into(),
            tiers: vec![
                effort_tier("off", "off"),
                effort_tier("low", "low"),
                effort_tier("medium", "medium"),
                effort_tier("high", "high"),
                effort_tier("max", "max"),
            ],
        }
    } else if m.contains("deepseek") {
        if is_responses {
            ResolvedEffortProfile {
                source_label: "builtin: deepseek-responses".into(),
                tiers: vec![
                    effort_tier("off", "none"),
                    effort_tier("low", "low"),
                    effort_tier("medium", "medium"),
                    effort_tier("high", "high"),
                    effort_tier("xhigh", "xhigh"),
                    effort_tier("max", "max"),
                ],
            }
        } else {
            // DeepSeek Chat Completions / `openai-compat`: uses `thinking.type` + `reasoning_effort`.
            ResolvedEffortProfile {
                source_label: "builtin: deepseek-compat".into(),
                tiers: vec![
                    params_tier(
                        "off",
                        vec![("thinking", serde_json::json!({ "type": "disabled" }))],
                    ),
                    params_tier(
                        "low",
                        vec![
                            ("thinking", serde_json::json!({ "type": "enabled" })),
                            ("reasoning_effort", serde_json::json!("low")),
                        ],
                    ),
                    params_tier(
                        "medium",
                        vec![
                            ("thinking", serde_json::json!({ "type": "enabled" })),
                            ("reasoning_effort", serde_json::json!("medium")),
                        ],
                    ),
                    params_tier(
                        "high",
                        vec![
                            ("thinking", serde_json::json!({ "type": "enabled" })),
                            ("reasoning_effort", serde_json::json!("high")),
                        ],
                    ),
                    params_tier(
                        "xhigh",
                        vec![
                            ("thinking", serde_json::json!({ "type": "enabled" })),
                            ("reasoning_effort", serde_json::json!("xhigh")),
                        ],
                    ),
                    params_tier(
                        "max",
                        vec![
                            ("thinking", serde_json::json!({ "type": "enabled" })),
                            ("reasoning_effort", serde_json::json!("max")),
                        ],
                    ),
                ],
            }
        }
    } else if m.starts_with("gpt-")
        || m.starts_with("o1")
        || m.starts_with("o3")
        || m.starts_with("o4")
        || m.contains("codex")
    {
        ResolvedEffortProfile {
            source_label: "builtin: openai".into(),
            tiers: vec![
                effort_tier("none", "none"),
                effort_tier("low", "low"),
                effort_tier("medium", "medium"),
                effort_tier("high", "high"),
                effort_tier("xhigh", "xhigh"),
            ],
        }
    } else if m.contains("qwen") && !is_responses {
        ResolvedEffortProfile {
            source_label: "builtin: qwen-compat".into(),
            tiers: vec![
                params_tier("off", vec![("enable_thinking", serde_json::json!(false))]),
                params_tier("on", vec![("enable_thinking", serde_json::json!(true))]),
            ],
        }
    } else if m.contains("glm") && !is_responses {
        ResolvedEffortProfile {
            source_label: "builtin: glm-compat".into(),
            tiers: vec![
                params_tier(
                    "off",
                    vec![("thinking", serde_json::json!({ "type": "disabled" }))],
                ),
                params_tier(
                    "on",
                    vec![("thinking", serde_json::json!({ "type": "enabled" }))],
                ),
            ],
        }
    } else if m.contains("gemini") {
        ResolvedEffortProfile {
            source_label: "builtin: gemini".into(),
            tiers: vec![
                effort_tier("off", "none"),
                effort_tier("low", "low"),
                effort_tier("medium", "medium"),
                effort_tier("high", "high"),
                effort_tier("max", "max"),
            ],
        }
    } else {
        ResolvedEffortProfile {
            source_label: "builtin: generic".into(),
            tiers: vec![
                effort_tier("off", if is_responses { "none" } else { "off" }),
                effort_tier("low", "low"),
                effort_tier("medium", "medium"),
                effort_tier("high", "high"),
                effort_tier("xhigh", "xhigh"),
                effort_tier("max", "max"),
            ],
        }
    }
}

pub(crate) fn effort_sort_rank(name: &str) -> u8 {
    match name.trim().to_ascii_lowercase().as_str() {
        "default" => 0,
        "off" | "none" | "disabled" => 1,
        "minimal" | "min" => 2,
        "low" => 3,
        "medium" | "med" => 4,
        "on" | "enabled" => 5,
        "high" => 6,
        "xhigh" => 7,
        "max" => 8,
        "ultra" => 9,
        "persistent" => 10,
        _ => 50,
    }
}

impl AgentConfig {
    /// Resolve `${XDG_CONFIG_HOME:-~/.config}/anix-agent/config.json`.
    pub fn default_path() -> io::Result<PathBuf> {
        Ok(crate::models::xdg_config_dir()?.join("config.json"))
    }

    /// Load config from `path`, or materialize defaults (chmod `0600`) if missing.
    pub fn load_or_init_at(path: &Path) -> io::Result<Self> {
        if path.is_file() {
            let raw = fs::read_to_string(path)?;
            let cfg: Self = serde_json::from_str(&raw).map_err(|e| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("invalid JSON in `{}`: {e}", path.display()),
                )
            })?;
            return Ok(cfg);
        }
        let cfg = Self::default();
        cfg.save_to(path)?;
        Ok(cfg)
    }

    /// Load or create the default user config file, returning `(path, config, optional_warning)`.
    pub fn load_or_init() -> (PathBuf, Self, Option<String>) {
        let Ok(path) = Self::default_path() else {
            return (
                PathBuf::from("~/.config/anix-agent/config.json"),
                Self::default(),
                None,
            );
        };
        match Self::load_or_init_at(&path) {
            Ok(cfg) => (path, cfg, None),
            Err(err) => (
                path,
                Self::default(),
                Some(format!(
                    "failed loading config.json (using defaults): {err}"
                )),
            ),
        }
    }

    /// Re-read the latest on-disk `config.json`, apply `patch` to both `latest` and `self`,
    /// and atomically write back — avoiding lost updates when multiple TUI instances run.
    pub fn update_and_save<F>(&mut self, path: &Path, mut patch: F) -> io::Result<()>
    where
        F: FnMut(&mut Self),
    {
        let mut latest = if path.is_file() {
            fs::read_to_string(path)
                .ok()
                .and_then(|raw| serde_json::from_str::<Self>(&raw).ok())
                .unwrap_or_else(|| self.clone())
        } else {
            self.clone()
        };
        patch(&mut latest);
        patch(self);
        latest.save_to(path)
    }

    /// Atomically write config JSON to `path` (`tmp -> fsync -> rename`, mode `0600`).
    pub fn save_to(&self, path: &Path) -> io::Result<()> {
        let Some(parent) = path.parent() else {
            return Err(io::Error::other("invalid config path"));
        };
        ensure_dir_0700(parent)?;
        let tmp = parent.join(format!(".config_{}.tmp", Uuid::new_v4().simple()));
        let mut json = serde_json::to_string_pretty(self)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        json.push('\n');
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        let mut f = crate::platform::open_private_file(&mut opts, &tmp)?;
        f.write_all(json.as_bytes())?;
        f.sync_data()?;
        drop(f);
        fs::rename(&tmp, path).inspect_err(|_| {
            let _ = fs::remove_file(&tmp);
        })
    }

    /// Mutate a named configuration key via `/config <key> <value>`.
    pub fn set_field(&mut self, key: &str, value: &str) -> Result<String, String> {
        match key.trim() {
            "bang_mode" => {
                let m = BangMode::parse_str(value)?;
                self.bang_mode = m;
                Ok(format!("bang_mode = \"{}\"", m.as_str()))
            }
            "bang_trigger_model" => {
                let m = BangMode::parse_str(value)?;
                self.bang_mode = m;
                Ok(format!("bang_mode = \"{}\"", m.as_str()))
            }
            "default_mode" => {
                let p = ApprovalPolicy::parse_str(value)?;
                self.default_mode = p;
                Ok(format!("default_mode = \"{}\"", p.as_str()))
            }
            "expand_details" => {
                let b = parse_bool(value)?;
                self.expand_details = b;
                Ok(format!("expand_details = {b}"))
            }
            "auto_resume_last" => {
                let b = parse_bool(value)?;
                self.auto_resume_last = b;
                Ok(format!("auto_resume_last = {b}"))
            }
            "auto_resume_sessions" => {
                let b = parse_bool(value)?;
                self.auto_resume_sessions = b;
                Ok(format!("auto_resume_sessions = {b}"))
            }
            "auto_resume_bots" => {
                let b = parse_bool(value)?;
                self.auto_resume_bots = b;
                Ok(format!("auto_resume_bots = {b}"))
            }
            "inflight_max_resume_attempts" => {
                let n: u32 = value
                    .trim()
                    .parse()
                    .map_err(|_| format!("invalid integer `{value}`"))?;
                self.inflight_max_resume_attempts = n.min(10);
                Ok(format!(
                    "inflight_max_resume_attempts = {}",
                    self.inflight_max_resume_attempts
                ))
            }
            "inflight_stale_secs" => {
                let n: u64 = value
                    .trim()
                    .parse()
                    .map_err(|_| format!("invalid integer `{value}`"))?;
                self.inflight_stale_secs = n.min(86_400);
                Ok(format!("inflight_stale_secs = {}", self.inflight_stale_secs))
            }
            "replay_turns" => {
                let n: usize = value
                    .trim()
                    .parse()
                    .map_err(|_| format!("invalid integer `{value}`"))?;
                self.replay_turns = n.min(200);
                Ok(format!("replay_turns = {}", self.replay_turns))
            }
            "notify_after_secs" => {
                let n: u64 = value
                    .trim()
                    .parse()
                    .map_err(|_| format!("invalid integer `{value}`"))?;
                self.notify_after_secs = n.min(3600);
                Ok(format!("notify_after_secs = {}", self.notify_after_secs))
            }
            "bang_shell" => {
                let s = value.trim();
                if s.is_empty() {
                    return Err("bang_shell cannot be empty".into());
                }
                self.bang_shell = s.to_owned();
                Ok(format!("bang_shell = \"{s}\""))
            }
            "currency" => {
                let norm = crate::pricing::normalize_display_currency(value)?;
                self.currency = norm.clone();
                Ok(format!("currency = \"{norm}\""))
            }
            "fx" | "fx_rates" => {
                let trimmed = value.trim();
                if trimmed.eq_ignore_ascii_case("reset") || trimmed.eq_ignore_ascii_case("clear") {
                    self.fx_rates.clear();
                    return Ok("fx_rates = {} (cleared)".into());
                }
                let mut updated = Vec::new();
                for token in trimmed.split_whitespace() {
                    let (raw_code, raw_rate) = token.split_once('=').ok_or_else(|| {
                        format!("invalid fx entry `{token}` (expected e.g. `CNY=7.25` or `reset`)")
                    })?;
                    let code = crate::pricing::normalize_currency(raw_code);
                    if code == "USD" {
                        return Err("USD is the base currency (always 1.0)".into());
                    }
                    let rate: f64 = raw_rate
                        .trim()
                        .parse()
                        .map_err(|_| format!("invalid rate `{raw_rate}` for `{code}`"))?;
                    if !rate.is_finite() || rate <= 0.0 {
                        return Err(format!("rate for `{code}` must be positive"));
                    }
                    self.fx_rates.insert(code.clone(), rate);
                    updated.push(format!("{code}={rate}"));
                }
                if updated.is_empty() {
                    return Err("expected `CODE=RATE` (e.g. `CNY=7.25`) or `reset`".into());
                }
                Ok(format!("fx_rates updated: {}", updated.join(", ")))
            }
            "status_bar" => {
                let tpl = resolve_preset(value)
                    .map(ToOwned::to_owned)
                    .unwrap_or_else(|| value.to_owned());
                if tpl.trim().is_empty() {
                    return Err("status_bar template cannot be empty".into());
                }
                self.status_bar = tpl.clone();
                Ok(format!("status_bar = \"{tpl}\""))
            }
            other => Err(format!(
                "unknown config key `{other}` (valid: bang_mode, default_mode, currency, fx, notify_after_secs, status_bar, auto_resume_last, expand_details, replay_turns, bang_shell)"
            )),
        }
    }
}

impl AgentState {
    /// Resolve `${XDG_STATE_HOME:-~/.local/state}/anix-agent/state.json`.
    pub fn default_path() -> io::Result<PathBuf> {
        Ok(crate::models::xdg_state_dir()?.join("state.json"))
    }

    /// Load state from `path` (missing or corrupt state gracefully falls back to empty defaults).
    pub fn load_at(path: &Path) -> Self {
        let Ok(raw) = fs::read_to_string(path) else {
            return Self::default();
        };
        serde_json::from_str(&raw).unwrap_or_default()
    }

    pub fn load_default() -> (PathBuf, Self) {
        let Ok(path) = Self::default_path() else {
            return (
                PathBuf::from("~/.local/state/anix-agent/state.json"),
                Self::default(),
            );
        };
        let state = Self::load_at(&path);
        (path, state)
    }

    /// Re-read latest on-disk `state.json`, apply `patch` to both `latest` and `self`, and save.
    pub fn update_and_save<F>(&mut self, path: &Path, mut patch: F) -> io::Result<()>
    where
        F: FnMut(&mut Self),
    {
        let mut latest = if path.is_file() {
            Self::load_at(path)
        } else {
            self.clone()
        };
        patch(&mut latest);
        patch(self);
        latest.save_to(path)
    }

    /// Atomically persist state JSON to `path` (`tmp -> fsync -> rename`, mode `0600`).
    pub fn save_to(&self, path: &Path) -> io::Result<()> {
        let Some(parent) = path.parent() else {
            return Err(io::Error::other("invalid state path"));
        };
        ensure_dir_0700(parent)?;
        let tmp = parent.join(format!(".state_{}.tmp", Uuid::new_v4().simple()));
        let mut json = serde_json::to_string_pretty(self)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        json.push('\n');
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        let mut f = crate::platform::open_private_file(&mut opts, &tmp)?;
        f.write_all(json.as_bytes())?;
        f.sync_data()?;
        drop(f);
        fs::rename(&tmp, path).inspect_err(|_| {
            let _ = fs::remove_file(&tmp);
        })
    }

    /// Record a model ID at the front of `recent_models` (deduped, capped at 20).
    /// Returns `true` if `recent_models` changed.
    pub fn record_recent_model(&mut self, model: &str) -> bool {
        let trimmed = model.trim();
        if trimmed.is_empty() || trimmed == "default" || trimmed == "-" {
            return false;
        }
        if self.recent_models.first().map(String::as_str) == Some(trimmed) {
            return false;
        }
        self.recent_models.retain(|m| m != trimmed);
        self.recent_models.insert(0, trimmed.to_owned());
        self.recent_models.truncate(20);
        true
    }

    /// Remove a model ID from `recent_models`. Returns `true` if removed.
    pub fn remove_recent_model(&mut self, model: &str) -> bool {
        let before = self.recent_models.len();
        self.recent_models.retain(|m| m != model);
        self.recent_models.len() != before
    }

    /// Look up the saved reasoning effort for `model` (`None` = use model/provider default).
    pub fn effort_for_model(&self, model: &str) -> Option<&str> {
        let key = model.trim();
        if key.is_empty() || key == "default" || key == "-" {
            return None;
        }
        self.model_efforts
            .get(key)
            .map(String::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("default"))
    }

    /// Look up the saved reasoning effort preferring canonical `provider/model`, falling back to
    /// bare `model` for backward compatibility.
    pub fn effort_for_provider_model(&self, provider: Option<&str>, model: &str) -> Option<&str> {
        let m = model.trim();
        if let Some(p) = provider
            .map(str::trim)
            .filter(|s| !s.is_empty() && *s != "-")
        {
            let canonical = crate::session::format_provider_model(Some(p), m);
            if let Some(eff) = self.effort_for_model(&canonical) {
                return Some(eff);
            }
        }
        self.effort_for_model(m)
    }

    /// Save (or clear when `None`) the preferred reasoning effort for `model`.
    /// Returns `true` if `model_efforts` changed.
    pub fn set_model_effort(&mut self, model: &str, effort: Option<&str>) -> bool {
        let key = model.trim();
        if key.is_empty() || key == "default" || key == "-" {
            return false;
        }
        match effort.and_then(normalize_effort_input) {
            Some(norm) => {
                if self.model_efforts.get(key).map(String::as_str) == Some(norm.as_str()) {
                    return false;
                }
                self.model_efforts.insert(key.to_owned(), norm);
                true
            }
            None => self.model_efforts.remove(key).is_some(),
        }
    }
}

fn parse_bool(raw: &str) -> Result<bool, String> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "true" | "1" | "yes" | "on" => Ok(true),
        "false" | "0" | "no" | "off" => Ok(false),
        other => Err(format!("invalid boolean `{other}` (expected true|false)")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_round_trips_and_merges_concurrent_updates() {
        let dir = std::env::temp_dir().join(format!(
            "ax-cfg-{}",
            &Uuid::new_v4().simple().to_string()[..8]
        ));
        let path = dir.join("config.json");
        let mut cfg_a = AgentConfig::load_or_init_at(&path).unwrap();
        let mut cfg_b = AgentConfig::load_or_init_at(&path).unwrap();
        assert_eq!(cfg_a.bang_mode, BangMode::Attach);
        assert_eq!(cfg_a.default_mode, ApprovalPolicy::Ask);
        assert_eq!(cfg_a.notify_after_secs, 10);

        cfg_a
            .update_and_save(&path, |c| {
                c.always_allowed_commands.push("cargo".into());
            })
            .unwrap();
        cfg_b
            .update_and_save(&path, |c| {
                c.set_field("bang_mode", "trigger").unwrap();
                c.set_field("auto_resume_last", "true").unwrap();
                c.set_field("notify_after_secs", "0").unwrap();
                c.set_field("currency", "rmb").unwrap();
                c.set_field("fx", "CNY=7.20").unwrap();
            })
            .unwrap();

        let reloaded = AgentConfig::load_or_init_at(&path).unwrap();
        assert_eq!(reloaded.always_allowed_commands, vec!["cargo"]);
        assert_eq!(reloaded.bang_mode, BangMode::Trigger);
        assert!(reloaded.auto_resume_last);
        assert_eq!(reloaded.notify_after_secs, 0);
        assert_eq!(reloaded.currency, "CNY");
        assert_eq!(reloaded.fx_rates.get("CNY"), Some(&7.20));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn builtin_effort_profiles_and_state_persistence_work() {
        let ds_compat = builtin_effort_profile(Some("openai-compat"), "deepseek-v4.1");
        assert_eq!(ds_compat.source_label, "builtin: deepseek-compat");
        assert_eq!(
            ds_compat.resolve_params(Some("off")),
            vec![("thinking".into(), serde_json::json!({ "type": "disabled" }))]
        );
        assert_eq!(
            ds_compat.resolve_params(Some("xhigh")),
            vec![
                ("reasoning_effort".into(), serde_json::json!("xhigh")),
                ("thinking".into(), serde_json::json!({ "type": "enabled" })),
            ]
        );

        let ds_resp = builtin_effort_profile(Some("openai-responses"), "deepseek-v4.1");
        assert_eq!(ds_resp.source_label, "builtin: deepseek-responses");
        assert_eq!(
            ds_resp.resolve_params(Some("off")),
            vec![("reasoning_effort".into(), serde_json::json!("none"))]
        );

        let gpt = builtin_effort_profile(Some("openai-responses"), "gpt-5.4");
        assert_eq!(
            gpt.levels_with_current(Some("minimal")),
            vec![
                "default", "none", "low", "medium", "high", "xhigh", "minimal"
            ]
        );

        let qwen = builtin_effort_profile(Some("openai-compat"), "qwen3-235b");
        assert_eq!(
            qwen.resolve_params(Some("off")),
            vec![("enable_thinking".into(), serde_json::json!(false))]
        );

        let dir = std::env::temp_dir().join(format!(
            "ax-state-{}",
            &Uuid::new_v4().simple().to_string()[..8]
        ));
        let path = dir.join("state.json");
        let mut state = AgentState::default();
        assert!(state.record_recent_model("ds/deepseek-v4.1"));
        assert!(state.set_model_effort("deepseek-v4.1", Some("low")));
        assert_eq!(
            state.effort_for_provider_model(Some("ds"), "deepseek-v4.1"),
            Some("low")
        );
        assert!(state.set_model_effort("ds/deepseek-v4.1", Some("xhigh")));
        assert_eq!(
            state.effort_for_provider_model(Some("ds"), "deepseek-v4.1"),
            Some("xhigh")
        );
        // Non-ASCII model names whose UTF-8 char boundary falls inside `prefix.len()` must not panic.
        assert_eq!(
            state.effort_for_provider_model(Some("acp:agy"), "中文的模型"),
            None
        );
        state.save_to(&path).unwrap();
        let reloaded = AgentState::load_at(&path);
        assert_eq!(reloaded, state);

        let _ = fs::remove_dir_all(&dir);
    }
}
