//! Layer 3 model catalog (`~/.config/anix-agent/models.toml`), XDG cache
//! (`$XDG_CACHE_HOME/anix-agent/models-cache.json`), `anix models --json` client,
//! and cost calculation precedence chain.

use std::collections::BTreeMap;
use std::env;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anix_proto::provider::TokenUsage;
use serde::{Deserialize, Serialize};
use uuid::Uuid;
use workbench_proto::ModelOptionInfo;

use crate::config::{
    EffortMappingTarget, ResolvedEffortProfile, builtin_effort_profile, effort_sort_rank,
};
pub use crate::pricing::{
    DISPLAY_CURRENCY_NATIVE, ModelPrice, ModelPriceHint, PriceSchedule, PriceTier, TurnUsageRecord,
    convert_currency, currency_symbol, format_money, format_rate, normalize_currency,
    normalize_display_currency, now_unix_secs, parse_rfc3339_unix,
};
use crate::session::ConfiguredProvider;

/// Current supported schema version for `~/.config/anix-agent/models.toml`.
pub const MODELS_FILE_VERSION: u32 = 1;
/// Current supported schema version for `$XDG_CACHE_HOME/anix-agent/models-cache.json`.
pub const MODELS_CACHE_SCHEMA: u32 = 1;
/// Expected wire schema version from `anix models --json`.
pub const ANIX_MODELS_WIRE_SCHEMA: u32 = 1;

fn default_models_version() -> u32 {
    MODELS_FILE_VERSION
}

/// Resolve `${XDG_CONFIG_HOME:-~/.config}/anix-agent` (strict XDG, even on macOS).
pub fn xdg_config_dir() -> io::Result<PathBuf> {
    let root = match env::var_os("XDG_CONFIG_HOME").filter(|v| !v.is_empty()) {
        Some(dir) => PathBuf::from(dir),
        None => {
            let home = crate::platform::discover_home_dir().ok_or_else(|| {
                io::Error::other("home directory environment variable is not set")
            })?;
            home.join(".config")
        }
    };
    Ok(root.join("anix-agent"))
}

/// Resolve `${XDG_CACHE_HOME:-~/.cache}/anix-agent` (strict XDG, even on macOS).
pub fn xdg_cache_dir() -> io::Result<PathBuf> {
    let root = match env::var_os("XDG_CACHE_HOME").filter(|v| !v.is_empty()) {
        Some(dir) => PathBuf::from(dir),
        None => {
            let home = crate::platform::discover_home_dir().ok_or_else(|| {
                io::Error::other("home directory environment variable is not set")
            })?;
            home.join(".cache")
        }
    };
    Ok(root.join("anix-agent"))
}

/// Resolve `${XDG_STATE_HOME:-~/.local/state}/anix-agent` (strict XDG, even on macOS).
pub fn xdg_state_dir() -> io::Result<PathBuf> {
    let root = match env::var_os("XDG_STATE_HOME").filter(|v| !v.is_empty()) {
        Some(dir) => PathBuf::from(dir),
        None => {
            let home = crate::platform::discover_home_dir().ok_or_else(|| {
                io::Error::other("home directory environment variable is not set")
            })?;
            home.join(".local").join("state")
        }
    };
    Ok(root.join("anix-agent"))
}

/// Optional provider-level pricing defaults declared under `[providers.<name>]` in `models.toml`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProviderPricingConfig {
    /// Default currency for models under this provider (e.g., `"CNY"` for domestic providers).
    #[serde(default)]
    pub currency: Option<String>,
    /// Currency of provider-reported `usage.cost` (e.g., `"CNY"` for a domestic New API gateway;
    /// falls back to `currency`, then `"USD"`).
    #[serde(default)]
    pub cost_currency: Option<String>,
}

/// Per-model metadata declared under `[models.<provider>."<model_id>"]` in `models.toml`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelEntry {
    #[serde(default)]
    pub price: Option<ModelPrice>,
    #[serde(default)]
    pub context_window: Option<u64>,
    #[serde(default)]
    pub effort_profile: Option<String>,
}

/// Human-authored, read-only model catalog stored at `~/.config/anix-agent/models.toml`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelsFile {
    #[serde(default = "default_models_version")]
    pub version: u32,
    /// Optional exchange rates expressed as units per `1.0 USD` (e.g., `[fx_rates]\nCNY = 7.25`).
    #[serde(default)]
    pub fx_rates: BTreeMap<String, f64>,
    /// Optional provider-level currency defaults (`[providers.<name>]`).
    #[serde(default)]
    pub providers: BTreeMap<String, ProviderPricingConfig>,
    /// Named reusable reasoning effort wire mappings (`[effort_profiles.<name>]`).
    #[serde(default)]
    pub effort_profiles: BTreeMap<String, BTreeMap<String, EffortMappingTarget>>,
    /// Two-level key: `models.<provider>."<model_id>"` (preserves `/` in OpenRouter IDs).
    #[serde(default)]
    pub models: BTreeMap<String, BTreeMap<String, ModelEntry>>,
}

impl Default for ModelsFile {
    fn default() -> Self {
        Self {
            version: MODELS_FILE_VERSION,
            fx_rates: BTreeMap::new(),
            providers: BTreeMap::new(),
            effort_profiles: BTreeMap::new(),
            models: BTreeMap::new(),
        }
    }
}

impl ModelsFile {
    /// Resolve `${XDG_CONFIG_HOME:-~/.config}/anix-agent/models.toml`.
    pub fn default_path() -> io::Result<PathBuf> {
        Ok(xdg_config_dir()?.join("models.toml"))
    }

    /// Load `~/.config/anix-agent/models.toml` read-only, returning `(path, catalog, optional_warning)`.
    pub fn load_default() -> (PathBuf, Self, Option<String>) {
        let Ok(path) = Self::default_path() else {
            return (
                PathBuf::from("~/.config/anix-agent/models.toml"),
                Self::default(),
                None,
            );
        };
        let (catalog, warn) = Self::load_at(&path);
        (path, catalog, warn)
    }

    /// Load a `models.toml` file strictly (`deny_unknown_fields`). Never modifies the file.
    pub fn load_at(path: &Path) -> (Self, Option<String>) {
        if !path.is_file() {
            return (Self::default(), None);
        }
        let raw = match fs::read_to_string(path) {
            Ok(s) => s,
            Err(err) => {
                return (
                    Self::default(),
                    Some(format!("failed reading `{}`: {err}", path.display())),
                );
            }
        };
        Self::parse_toml(&raw, Some(path))
    }

    /// Parse `models.toml` contents strictly and return `(catalog, optional_warning)`.
    pub fn parse_toml(raw: &str, path: Option<&Path>) -> (Self, Option<String>) {
        let loc = path
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| "models.toml".to_owned());
        let parsed: Self = match toml::from_str(raw) {
            Ok(v) => v,
            Err(err) => {
                return (Self::default(), Some(format!("invalid `{loc}`: {err}")));
            }
        };
        if parsed.version != MODELS_FILE_VERSION {
            return (
                Self::default(),
                Some(format!(
                    "unsupported `version = {}` in `{loc}` (expected {MODELS_FILE_VERSION})",
                    parsed.version
                )),
            );
        }
        let mut warnings = Vec::new();
        for (code, &rate) in &parsed.fx_rates {
            if !rate.is_finite() || rate <= 0.0 {
                return (
                    Self::default(),
                    Some(format!(
                        "invalid `{loc}`: `fx_rates.{code}` must be a positive finite number"
                    )),
                );
            }
        }
        for (prov, models) in &parsed.models {
            for (model_id, entry) in models {
                if let Some(ref prof) = entry.effort_profile
                    && !parsed.effort_profiles.contains_key(prof)
                {
                    warnings.push(format!(
                        "{prov}/{model_id} -> unknown effort_profile `{prof}`"
                    ));
                }
                if let Some(ref price) = entry.price
                    && let Err(err) = price.validate()
                {
                    return (
                        Self::default(),
                        Some(format!("invalid `{loc}` ({prov}/{model_id}): {err}")),
                    );
                }
            }
        }
        let warn = if warnings.is_empty() {
            None
        } else {
            Some(format!("`{loc}` warning: {}", warnings.join("; ")))
        };
        (parsed, warn)
    }

    /// Look up provider-level pricing defaults (`[providers.<name>]`).
    pub fn provider_config(&self, provider: Option<&str>) -> Option<&ProviderPricingConfig> {
        let prov = provider
            .map(str::trim)
            .filter(|s| !s.is_empty() && *s != "-")?;
        if let Some(cfg) = self.providers.get(prov) {
            return Some(cfg);
        }
        self.providers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(prov))
            .map(|(_, cfg)| cfg)
    }

    /// Default currency for a provider's `models.toml` price declarations.
    pub fn provider_currency(&self, provider: Option<&str>) -> Option<&str> {
        self.provider_config(provider)
            .and_then(|c| c.currency.as_deref())
    }

    /// Currency of upstream provider-reported `usage.cost` (defaults to `"USD"`).
    pub fn provider_cost_currency(&self, provider: Option<&str>) -> String {
        self.provider_config(provider)
            .and_then(|c| c.cost_currency.as_deref().or(c.currency.as_deref()))
            .map(normalize_currency)
            .unwrap_or_else(|| "USD".to_owned())
    }

    /// Look up an exact two-level `(provider, model_id)` entry.
    pub fn entry(&self, provider: Option<&str>, model: &str) -> Option<&ModelEntry> {
        let prov = provider
            .map(str::trim)
            .filter(|s| !s.is_empty() && *s != "-")?;
        let model_id = model.trim();
        if model_id.is_empty() {
            return None;
        }
        if let Some(m) = self.models.get(prov).and_then(|map| map.get(model_id)) {
            return Some(m);
        }
        self.models
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(prov))
            .and_then(|(_, map)| map.get(model_id))
    }

    /// Resolve effective reasoning effort profile for `(provider, dialect, model)`:
    /// 1. Explicit `effort_profile` on `[models.<provider>."<model>"]` in `models.toml`
    /// 2. Built-in dialect/model-family fallback profile.
    pub fn resolve_effort_profile(
        &self,
        provider: Option<&str>,
        dialect: Option<&str>,
        model: &str,
    ) -> ResolvedEffortProfile {
        if let Some(entry) = self.entry(provider, model)
            && let Some(ref prof_name) = entry.effort_profile
            && let Some(mapping) = self.effort_profiles.get(prof_name)
        {
            let mut tiers: Vec<(String, EffortMappingTarget)> = mapping
                .iter()
                .map(|(k, v)| (k.trim().to_ascii_lowercase(), v.clone()))
                .filter(|(k, _)| !k.is_empty())
                .collect();
            tiers.sort_by(|a, b| {
                effort_sort_rank(&a.0)
                    .cmp(&effort_sort_rank(&b.0))
                    .then_with(|| a.0.cmp(&b.0))
            });
            return ResolvedEffortProfile {
                source_label: format!("models.toml ({prof_name})"),
                tiers,
            };
        }
        builtin_effort_profile(dialect.or(provider), model)
    }

    /// Warn about any provider section in `models.toml` that does not exist in `configured`.
    pub fn check_dangling_providers(&self, configured: &[ConfiguredProvider]) -> Option<String> {
        if configured.is_empty() || self.models.is_empty() {
            return None;
        }
        let missing: Vec<&str> = self
            .models
            .keys()
            .filter(|p| !configured.iter().any(|cp| cp.name.eq_ignore_ascii_case(p)))
            .map(String::as_str)
            .collect();
        if missing.is_empty() {
            None
        } else {
            Some(format!(
                "models.toml references unknown provider(s): {} (not in ~/.config/anix/config.toml)",
                missing.join(", ")
            ))
        }
    }
}

/// Standardized per-1M-token USD pricing returned by `anix models --json` and stored in cache.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct CachedModelPricing {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_read: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_write: Option<f64>,
}

/// Cached discovered model entry stored under `$XDG_CACHE_HOME/anix-agent/models-cache.json`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CachedModel {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_length: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pricing: Option<CachedModelPricing>,
}

/// Cached model & thought-level catalog discovered from an ACP backend handshake (`run_start`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CachedAcpProfileCatalog {
    #[serde(default)]
    pub available_models: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub model_options: Vec<ModelOptionInfo>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub available_thought_levels: Vec<String>,
}

/// Regenerable `/models` discovery cache (`$XDG_CACHE_HOME/anix-agent/models-cache.json`).
/// Never stores user overrides from `models.toml`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModelsCacheFile {
    pub schema: u32,
    #[serde(default)]
    pub fetched_at: String,
    #[serde(default)]
    pub providers: BTreeMap<String, Vec<CachedModel>>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub acp_profiles: BTreeMap<String, CachedAcpProfileCatalog>,
}

impl Default for ModelsCacheFile {
    fn default() -> Self {
        Self {
            schema: MODELS_CACHE_SCHEMA,
            fetched_at: String::new(),
            providers: BTreeMap::new(),
            acp_profiles: BTreeMap::new(),
        }
    }
}

impl ModelsCacheFile {
    /// Resolve `${XDG_CACHE_HOME:-~/.cache}/anix-agent/models-cache.json`.
    pub fn default_path() -> io::Result<PathBuf> {
        Ok(xdg_cache_dir()?.join("models-cache.json"))
    }

    /// Load cache from `path`, discarding cleanly on missing file, parse error, or schema mismatch.
    pub fn load_at(path: &Path) -> Self {
        let Ok(raw) = fs::read_to_string(path) else {
            return Self::default();
        };
        match serde_json::from_str::<Self>(&raw) {
            Ok(cache) if cache.schema == MODELS_CACHE_SCHEMA => cache,
            _ => Self::default(),
        }
    }

    pub fn load_default() -> Self {
        Self::default_path()
            .map(|p| Self::load_at(&p))
            .unwrap_or_default()
    }

    /// Atomically write cache JSON (`0600`) to `path`.
    pub fn save_to(&self, path: &Path) -> io::Result<()> {
        let Some(parent) = path.parent() else {
            return Err(io::Error::other("invalid cache path"));
        };
        ensure_dir_0700(parent)?;
        let tmp = parent.join(format!(".models-cache_{}.tmp", Uuid::new_v4().simple()));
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

    pub fn save_default(&self) -> io::Result<()> {
        let path = Self::default_path()?;
        self.save_to(&path)
    }

    pub fn find_model(&self, provider: Option<&str>, model: &str) -> Option<&CachedModel> {
        let prov = provider
            .map(str::trim)
            .filter(|s| !s.is_empty() && *s != "-")?;
        let model_id = model.trim();
        let list = self.providers.get(prov).or_else(|| {
            self.providers
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case(prov))
                .map(|(_, v)| v)
        })?;
        list.iter().find(|m| m.id == model_id)
    }

    /// Look up cached ACP model options for a profile (case-insensitive).
    pub fn acp_profile(&self, profile: &str) -> Option<&CachedAcpProfileCatalog> {
        let key = profile.trim();
        if key.is_empty() {
            return None;
        }
        self.acp_profiles.get(key).or_else(|| {
            self.acp_profiles
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case(key))
                .map(|(_, v)| v)
        })
    }

    /// Update the cached ACP model catalog for `profile`, returning `true` if the cache changed.
    pub fn record_acp_profile(
        &mut self,
        profile: &str,
        available_models: &[String],
        model_options: &[ModelOptionInfo],
        available_thought_levels: &[String],
    ) -> bool {
        let key = profile.trim().to_ascii_lowercase();
        if key.is_empty() || (available_models.is_empty() && model_options.is_empty()) {
            return false;
        }
        let mut entry = self.acp_profiles.get(&key).cloned().unwrap_or_default();
        if !available_models.is_empty() {
            entry.available_models = available_models.to_vec();
        } else if entry.available_models.is_empty() {
            entry.available_models = model_options.iter().map(|o| o.id.clone()).collect();
        }
        if !model_options.is_empty() {
            entry.model_options = model_options.to_vec();
        } else if entry.model_options.is_empty() {
            entry.model_options = available_models
                .iter()
                .map(|id| ModelOptionInfo {
                    id: id.clone(),
                    label: workbench_proto::tool_norm::format_model_display_label(id),
                    group: None,
                })
                .collect();
        }
        if !available_thought_levels.is_empty() {
            entry.available_thought_levels = available_thought_levels.to_vec();
        }
        if self.acp_profiles.get(&key) == Some(&entry) {
            return false;
        }
        self.acp_profiles.insert(key, entry);
        true
    }
}

/// Wire response returned by `anix models --json`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AnixModelsCatalog {
    pub schema: u32,
    #[serde(default)]
    pub default_provider: Option<String>,
    #[serde(default)]
    pub default_model: Option<String>,
    #[serde(default)]
    pub routes: BTreeMap<String, Vec<String>>,
    #[serde(default)]
    pub providers: Vec<AnixProviderReport>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AnixProviderReport {
    pub id: String,
    #[serde(default)]
    pub bin: String,
    pub ok: bool,
    #[serde(default)]
    pub error: Option<String>,
    #[serde(default)]
    pub models: Vec<AnixDiscoveredModel>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AnixDiscoveredModel {
    pub id: String,
    #[serde(default)]
    pub source: String,
    #[serde(default)]
    pub context_length: Option<u64>,
    #[serde(default)]
    pub pricing: Option<CachedModelPricing>,
}

impl AnixModelsCatalog {
    /// Split `default_model = "<provider>/<model>"` (from `anix v0.0.14+`) into
    /// `(default_provider, default_model)` when `default_provider` is absent.
    pub fn normalize_defaults(&mut self) {
        if self.default_provider.is_some() {
            return;
        }
        let Some(raw) = self.default_model.as_deref().map(str::trim) else {
            return;
        };
        if let Some((head, tail)) = raw.split_once('/') {
            let head = head.trim();
            let tail = tail.trim();
            if !head.is_empty()
                && !tail.is_empty()
                && let Some(prov) = self
                    .providers
                    .iter()
                    .find(|p| p.id.eq_ignore_ascii_case(head))
            {
                self.default_provider = Some(prov.id.clone());
                self.default_model = Some(tail.to_owned());
            }
        }
    }

    /// Convert kernel provider reports into lightweight Layer 3 [`ConfiguredProvider`] entries.
    pub fn to_configured_providers(&self) -> Vec<ConfiguredProvider> {
        self.providers
            .iter()
            .map(|p| ConfiguredProvider {
                name: p.id.clone(),
                bin: (!p.bin.trim().is_empty()).then(|| p.bin.clone()),
                models: p
                    .models
                    .iter()
                    .filter(|m| m.source == "static")
                    .map(|m| m.id.clone())
                    .collect(),
            })
            .collect()
    }
}

/// Invoke `anix models --json` (never parses `~/.config/anix/config.toml` or touches API keys).
pub fn query_anix_models(
    anix_bin: &Path,
    config_file: Option<&Path>,
    provider_filter: Option<&str>,
    offline: bool,
) -> Result<AnixModelsCatalog, String> {
    let mut cmd = Command::new(anix_bin);
    cmd.args(["models", "--json"]);
    if offline {
        cmd.arg("--offline");
    }
    if let Some(p) = provider_filter.map(str::trim).filter(|s| !s.is_empty()) {
        cmd.args(["--provider", p]);
    }
    if let Some(cfg) = config_file {
        cmd.arg("--config").arg(cfg);
    }
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let out = cmd
        .output()
        .map_err(|err| format!("failed executing `{}`: {err}", anix_bin.display()))?;

    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_owned();
        if stderr.contains("unrecognized subcommand")
            || stderr.contains("unexpected argument")
            || stderr.contains("missing <SCRIPT.agent>")
        {
            return Err(
                "installed `anix` does not support `anix models --json` — upgrade `anix` first"
                    .into(),
            );
        }
        return Err(if stderr.is_empty() {
            format!("`anix models` exited with status {}", out.status)
        } else {
            stderr
        });
    }

    let mut catalog: AnixModelsCatalog = serde_json::from_slice(&out.stdout)
        .map_err(|err| format!("invalid JSON from `anix models --json`: {err}"))?;
    if catalog.schema != ANIX_MODELS_WIRE_SCHEMA {
        return Err(format!(
            "unsupported `anix models` schema {} (expected {ANIX_MODELS_WIRE_SCHEMA})",
            catalog.schema
        ));
    }
    catalog.normalize_defaults();
    Ok(catalog)
}

/// Resolved context window size and its provenance (`models.toml` or `models-cache`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ResolvedContextWindow {
    pub tokens: u32,
    pub source: &'static str,
}

/// Resolve a model's context window from `models.toml` (explicit) > `models-cache.json` (`/models`).
pub fn resolve_context_window(
    models_file: &ModelsFile,
    models_cache: &ModelsCacheFile,
    provider: Option<&str>,
    model: &str,
) -> Option<ResolvedContextWindow> {
    if let Some(v) = models_file
        .entry(provider, model)
        .and_then(|e| e.context_window)
        .and_then(|n| u32::try_from(n).ok())
        .filter(|&n| n >= 1024)
    {
        return Some(ResolvedContextWindow {
            tokens: v,
            source: "models.toml",
        });
    }
    if let Some(v) = models_cache
        .find_model(provider, model)
        .and_then(|m| m.context_length)
        .and_then(|n| u32::try_from(n).ok())
        .filter(|&n| n >= 1024)
    {
        return Some(ResolvedContextWindow {
            tokens: v,
            source: "models-cache",
        });
    }
    None
}

/// Resolve a compact multi-currency display hint for the `/model` picker (`¥2/¥8`, `$3/$15`,
/// `¥2.4+/¥9.6+`, `¥expr`, `~$3/$15`).
pub fn resolve_model_price_hint(
    models_file: &ModelsFile,
    models_cache: &ModelsCacheFile,
    provider: Option<&str>,
    model: &str,
    display_currency: &str,
    config_fx: &BTreeMap<String, f64>,
    now_unix: i64,
) -> Option<ModelPriceHint> {
    let want_native = display_currency.eq_ignore_ascii_case(DISPLAY_CURRENCY_NATIVE);
    if let Some(p) = models_file
        .entry(provider, model)
        .and_then(|e| e.price.as_ref())
    {
        let prov_cur = models_file.provider_currency(provider);
        let native_hint = p.display_hint(now_unix, prov_cur);
        if want_native || native_hint.currency == normalize_currency(display_currency) {
            return Some(native_hint);
        }
        let target = normalize_currency(display_currency);
        // Convert flat/tiered numeric hint rates to requested display currency when possible.
        if p.expr.is_none()
            && let (Some(ir), Some(or)) = (
                p.input.or_else(|| p.tiers.first().and_then(|t| t.input)),
                p.output.or_else(|| p.tiers.first().and_then(|t| t.output)),
            )
            && let (Some((ci, fb1)), Some((co, fb2))) = (
                convert_currency(
                    ir,
                    &native_hint.currency,
                    &target,
                    &models_file.fx_rates,
                    config_fx,
                ),
                convert_currency(
                    or,
                    &native_hint.currency,
                    &target,
                    &models_file.fx_rates,
                    config_fx,
                ),
            )
        {
            let plus = if p.tiers.len() > 1 { "+" } else { "" };
            return Some(ModelPriceHint {
                display: format!(
                    "{}{plus}/{}{plus}",
                    format_rate(ci, &target),
                    format_rate(co, &target)
                ),
                currency: target,
                estimated: fb1 || fb2,
            });
        }
        return Some(native_hint);
    }
    if let Some(p) = models_cache
        .find_model(provider, model)
        .and_then(|m| m.pricing.as_ref())
        && let (Some(i), Some(o)) = (p.input, p.output)
    {
        if !want_native {
            let target = normalize_currency(display_currency);
            if let (Some((ci, _)), Some((co, _))) = (
                convert_currency(i, "USD", &target, &models_file.fx_rates, config_fx),
                convert_currency(o, "USD", &target, &models_file.fx_rates, config_fx),
            ) {
                return Some(ModelPriceHint {
                    display: format!("{}/{}", format_rate(ci, &target), format_rate(co, &target)),
                    currency: target,
                    estimated: true,
                });
            }
        }
        return Some(ModelPriceHint {
            display: format!("{}/{}", format_rate(i, "USD"), format_rate(o, "USD")),
            currency: "USD".to_owned(),
            estimated: true,
        });
    }
    None
}

/// Resolved session spend and whether it is exact (provider-reported or explicit `models.toml`)
/// vs estimated from cached `/models` pricing or fallback FX (`~`).
#[derive(Debug, Clone, PartialEq)]
pub struct CostEstimate {
    pub amount: f64,
    pub currency: String,
    pub estimated: bool,
}

/// Detailed multi-currency session spend breakdown for `/context`.
#[derive(Debug, Clone, PartialEq)]
pub struct CostBreakdown {
    pub total: f64,
    pub currency: String,
    pub estimated: bool,
    pub source: &'static str,
    pub uncached: Option<f64>,
    pub cache_read: Option<f64>,
    pub cache_write: Option<f64>,
    pub output: Option<f64>,
    pub per_call: Option<f64>,
    pub active_rule: Option<String>,
}

/// Determine target display currency given user setting and active model/provider defaults.
fn resolve_target_currency(
    display_currency: &str,
    models_file: &ModelsFile,
    active_provider: Option<&str>,
    active_model: &str,
    fallback_currency: Option<&str>,
) -> String {
    if !display_currency.eq_ignore_ascii_case(DISPLAY_CURRENCY_NATIVE) {
        return normalize_currency(display_currency);
    }
    if let Some(p) = models_file
        .entry(active_provider, active_model)
        .and_then(|e| e.price.as_ref())
    {
        return p.effective_currency(models_file.provider_currency(active_provider));
    }
    if let Some(pc) = models_file.provider_currency(active_provider) {
        return normalize_currency(pc);
    }
    fallback_currency
        .map(normalize_currency)
        .unwrap_or_else(|| "USD".to_owned())
}

/// Evaluate exact per-turn session spend across `turns`, supporting multi-currency, context tiers,
/// time-window schedules, `per_call`, and `new-api`-style billing expressions.
///
/// Precedence per turn:
/// 1. Provider-reported `usage.cost` (exact)
/// 2. Explicit `price` in `~/.config/anix-agent/models.toml` (exact unless checkpoint aggregate on non-linear rule)
/// 3. Cached `/models` `pricing` in `models-cache.json` (estimated `~`)
/// 4. Unknown -> skipped (`None` if no turn has known pricing)
#[allow(clippy::too_many_arguments)]
pub fn evaluate_session_cost(
    turns: &[TurnUsageRecord],
    provider_reported_total: Option<f64>,
    models_file: &ModelsFile,
    models_cache: &ModelsCacheFile,
    active_provider: Option<&str>,
    active_model: &str,
    session_usage: Option<&TokenUsage>,
    display_currency: &str,
    config_fx: &BTreeMap<String, f64>,
) -> Option<CostBreakdown> {
    let any_turn_has_cost = turns
        .iter()
        .any(|t| t.usage.cost.is_some_and(|v| v.is_finite() && v >= 0.0));

    // If the session reports an authoritative total `usage.cost` without per-turn `usage.cost`
    // (or `turns` is empty), honor precedence #1 directly.
    if !any_turn_has_cost
        && let Some(actual) = provider_reported_total.filter(|v| v.is_finite() && *v >= 0.0)
    {
        let native_cur = models_file.provider_cost_currency(active_provider);
        let target_cur = if display_currency.eq_ignore_ascii_case(DISPLAY_CURRENCY_NATIVE) {
            native_cur.clone()
        } else {
            normalize_currency(display_currency)
        };
        let (total, used_fb) = convert_currency(
            actual,
            &native_cur,
            &target_cur,
            &models_file.fx_rates,
            config_fx,
        )
        .unwrap_or((actual, false));
        let final_cur = if convert_currency(
            actual,
            &native_cur,
            &target_cur,
            &models_file.fx_rates,
            config_fx,
        )
        .is_some()
        {
            target_cur
        } else {
            native_cur
        };
        return Some(CostBreakdown {
            total,
            currency: final_cur,
            estimated: used_fb,
            source: "usage.cost",
            uncached: None,
            cache_read: None,
            cache_write: None,
            output: None,
            per_call: None,
            active_rule: None,
        });
    }

    if turns.is_empty() {
        let u = session_usage?;
        return resolve_cost_breakdown(
            provider_reported_total,
            models_file,
            models_cache,
            active_provider,
            active_model,
            u.input_tokens,
            u.cached(),
            u.cache_write(),
            u.output_tokens,
            display_currency,
            config_fx,
        );
    }

    // Evaluate each turn independently in its native currency first.
    struct RatedTurn {
        total: f64,
        currency: String,
        estimated: bool,
        source: &'static str,
        uncached: Option<f64>,
        cache_read: Option<f64>,
        cache_write: Option<f64>,
        output: Option<f64>,
        per_call: Option<f64>,
        active_rule: Option<String>,
    }

    let mut rated: Vec<RatedTurn> = Vec::with_capacity(turns.len());
    for t in turns {
        let prov = t.provider.as_deref().or(active_provider);
        let model = if t.model.is_empty() {
            active_model
        } else {
            t.model.as_str()
        };

        if let Some(actual) = t.usage.cost.filter(|v| v.is_finite() && *v >= 0.0) {
            rated.push(RatedTurn {
                total: actual,
                currency: models_file.provider_cost_currency(prov),
                estimated: false,
                source: "usage.cost",
                uncached: None,
                cache_read: None,
                cache_write: None,
                output: None,
                per_call: None,
                active_rule: None,
            });
            continue;
        }

        if t.usage.input_tokens == 0 && t.usage.output_tokens == 0 {
            continue;
        }

        if let Some(price) = models_file
            .entry(prov, model)
            .and_then(|e| e.price.as_ref())
            && let Some(tc) = price.evaluate_turn(
                &t.usage,
                t.ts_unix,
                models_file.provider_currency(prov),
                t.is_aggregate_baseline,
            )
        {
            rated.push(RatedTurn {
                total: tc.total,
                currency: tc.currency,
                estimated: t.is_aggregate_baseline && price.is_non_linear(),
                source: "models.toml",
                uncached: tc.uncached,
                cache_read: tc.cache_read,
                cache_write: tc.cache_write,
                output: tc.output,
                per_call: tc.per_call,
                active_rule: tc.active_rule,
            });
            continue;
        }

        if let Some(pr) = models_cache
            .find_model(prov, model)
            .and_then(|m| m.pricing.as_ref())
            && let (Some(in_rate), Some(out_rate)) = (pr.input, pr.output)
        {
            let cr = t.usage.cached();
            let cw = t.usage.cache_write();
            let uncached_in = t.usage.input_tokens.saturating_sub(cr).saturating_sub(cw);
            let cr_rate = pr.cache_read.unwrap_or(in_rate);
            let cw_rate = pr.cache_write.unwrap_or(in_rate);
            let unc = (uncached_in as f64 * in_rate) / 1_000_000.0;
            let cr_v = (cr as f64 * cr_rate) / 1_000_000.0;
            let cw_v = (cw as f64 * cw_rate) / 1_000_000.0;
            let out_v = (t.usage.output_tokens as f64 * out_rate) / 1_000_000.0;
            rated.push(RatedTurn {
                total: unc + cr_v + cw_v + out_v,
                currency: "USD".to_owned(),
                estimated: true,
                source: "models-cache",
                uncached: Some(unc),
                cache_read: (cr > 0).then_some(cr_v),
                cache_write: (cw > 0).then_some(cw_v),
                output: Some(out_v),
                per_call: None,
                active_rule: None,
            });
        }
    }

    if rated.is_empty() {
        return None;
    }

    let first_cur = rated.last().map(|r| r.currency.as_str());
    let target_cur = resolve_target_currency(
        display_currency,
        models_file,
        active_provider,
        active_model,
        first_cur,
    );

    let mut total = 0.0_f64;
    let mut estimated = false;
    let mut source_opt: Option<&'static str> = None;
    let mut all_have_components = true;
    let mut unc_sum = 0.0_f64;
    let mut cr_sum = 0.0_f64;
    let mut cw_sum = 0.0_f64;
    let mut out_sum = 0.0_f64;
    let mut call_sum = 0.0_f64;
    let mut saw_unc = false;
    let mut saw_cr = false;
    let mut saw_cw = false;
    let mut saw_out = false;
    let mut saw_call = false;
    let mut last_rule: Option<String> = None;
    let mut final_currency = target_cur.clone();

    for r in rated {
        let (scale, used_fb) = if r.currency == final_currency {
            (1.0, false)
        } else if let Some((one_conv, fb)) = convert_currency(
            1.0,
            &r.currency,
            &final_currency,
            &models_file.fx_rates,
            config_fx,
        ) {
            (one_conv, fb)
        } else {
            // Unconvertible custom currency: keep native currency if first turn.
            if total == 0.0 {
                final_currency = r.currency.clone();
                (1.0, false)
            } else {
                continue;
            }
        };

        total += r.total * scale;
        estimated |= r.estimated || used_fb;
        source_opt = match source_opt {
            None => Some(r.source),
            Some(prev) if prev == r.source => Some(prev),
            Some(_) => Some("mixed"),
        };
        if r.uncached.is_none() && r.output.is_none() && r.per_call.is_none() {
            all_have_components = false;
        }
        if let Some(v) = r.uncached {
            unc_sum += v * scale;
            saw_unc = true;
        }
        if let Some(v) = r.cache_read {
            cr_sum += v * scale;
            saw_cr = true;
        }
        if let Some(v) = r.cache_write {
            cw_sum += v * scale;
            saw_cw = true;
        }
        if let Some(v) = r.output {
            out_sum += v * scale;
            saw_out = true;
        }
        if let Some(v) = r.per_call {
            call_sum += v * scale;
            saw_call = true;
        }
        if r.active_rule.is_some() {
            last_rule = r.active_rule;
        }
    }

    Some(CostBreakdown {
        total,
        currency: final_currency,
        estimated,
        source: source_opt.unwrap_or("models.toml"),
        uncached: (all_have_components && saw_unc).then_some(unc_sum),
        cache_read: (all_have_components && saw_cr).then_some(cr_sum),
        cache_write: (all_have_components && saw_cw).then_some(cw_sum),
        output: (all_have_components && saw_out).then_some(out_sum),
        per_call: (all_have_components && saw_call).then_some(call_sum),
        active_rule: last_rule,
    })
}

/// Compute detailed session cost breakdown from aggregated session totals (used when per-turn
/// usage history is unavailable) strictly following precedence:
/// 1. Provider-reported actual `usage.cost` (exact)
/// 2. Explicit `price` in `~/.config/anix-agent/models.toml`
/// 3. Cached `/models` `pricing` from `$XDG_CACHE_HOME/anix-agent/models-cache.json` (estimated `~`)
/// 4. Unknown -> `None` (never guess)
#[allow(clippy::too_many_arguments)]
pub fn resolve_cost_breakdown(
    provider_reported_cost: Option<f64>,
    models_file: &ModelsFile,
    models_cache: &ModelsCacheFile,
    provider: Option<&str>,
    model: &str,
    in_tokens: u64,
    cache_read_tokens: u64,
    cache_write_tokens: u64,
    out_tokens: u64,
    display_currency: &str,
    config_fx: &BTreeMap<String, f64>,
) -> Option<CostBreakdown> {
    let synthetic = TurnUsageRecord {
        ts_unix: now_unix_secs(),
        provider: provider.map(ToOwned::to_owned),
        model: model.to_owned(),
        usage: TokenUsage {
            input_tokens: in_tokens,
            output_tokens: out_tokens,
            cached_tokens: (cache_read_tokens > 0).then_some(cache_read_tokens),
            cache_write_tokens: (cache_write_tokens > 0).then_some(cache_write_tokens),
            reasoning_tokens: None,
            cost: None,
        },
        is_aggregate_baseline: true,
    };
    if provider_reported_cost.is_some() {
        return evaluate_session_cost(
            &[],
            provider_reported_cost,
            models_file,
            models_cache,
            provider,
            model,
            Some(&synthetic.usage),
            display_currency,
            config_fx,
        );
    }
    if in_tokens == 0 && out_tokens == 0 {
        return None;
    }
    evaluate_session_cost(
        &[synthetic],
        None,
        models_file,
        models_cache,
        provider,
        model,
        None,
        display_currency,
        config_fx,
    )
}

/// Compute compact session spend estimate using [`evaluate_session_cost`].
#[allow(clippy::too_many_arguments)]
pub fn resolve_session_cost(
    turns: &[TurnUsageRecord],
    provider_reported_cost: Option<f64>,
    models_file: &ModelsFile,
    models_cache: &ModelsCacheFile,
    provider: Option<&str>,
    model: &str,
    session_usage: Option<&TokenUsage>,
    display_currency: &str,
    config_fx: &BTreeMap<String, f64>,
) -> Option<CostEstimate> {
    evaluate_session_cost(
        turns,
        provider_reported_cost,
        models_file,
        models_cache,
        provider,
        model,
        session_usage,
        display_currency,
        config_fx,
    )
    .map(|b| CostEstimate {
        amount: b.total,
        currency: b.currency,
        estimated: b.estimated,
    })
}

/// Format a USD dollar amount compactly (`$0.0012` / `$0.042` / `$1.25`).
pub fn fmt_usd_amount(usd: f64) -> String {
    format_money(usd, "USD")
}

/// Format per-1M token USD rate cleanly without trailing zeroes (`$3`, `$0.27`, `$1.1`).
pub fn fmt_rate_short(rate: f64) -> String {
    format_rate(rate, "USD")
}

fn ensure_dir_0700(dir: &Path) -> io::Result<()> {
    crate::platform::ensure_dir_0700(dir)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_strict_models_toml_and_rejects_typos() {
        let valid = r#"
version = 1

[effort_profiles.anthropic-thinking]
off = "off"
low = { thinking = { type = "enabled", budget_tokens = 2048 } }
high = { thinking = { type = "enabled", budget_tokens = 32000 } }

[models.openrouter."anthropic/claude-sonnet-4.5"]
price = { input = 3.0, output = 15.0, cache_read = 0.3, cache_write = 3.75 }
context_window = 200000
effort_profile = "anthropic-thinking"
"#;
        let (catalog, warn) = ModelsFile::parse_toml(valid, None);
        assert!(warn.is_none(), "unexpected warning: {warn:?}");
        let entry = catalog
            .entry(Some("openrouter"), "anthropic/claude-sonnet-4.5")
            .expect("entry");
        assert_eq!(entry.context_window, Some(200_000));
        let price = entry.price.as_ref().expect("price");
        assert_eq!(price.input, Some(3.0));
        assert_eq!(price.cache_read, Some(0.3));
        assert_eq!(price.cache_write, Some(3.75));
        assert_eq!(price.output, Some(15.0));

        let prof = catalog.resolve_effort_profile(
            Some("openrouter"),
            Some("openai-compat"),
            "anthropic/claude-sonnet-4.5",
        );
        assert_eq!(prof.source_label, "models.toml (anthropic-thinking)");
        assert_eq!(
            prof.resolve_params(Some("high")),
            vec![(
                "thinking".into(),
                serde_json::json!({"type": "enabled", "budget_tokens": 32000})
            )]
        );

        // Typo `ouput` must be caught strictly by deny_unknown_fields!
        let typo = r#"
version = 1
[models.ds."deepseek-chat"]
price = { input = 0.27, ouput = 1.10 }
"#;
        let (_, typo_warn) = ModelsFile::parse_toml(typo, None);
        assert!(
            typo_warn
                .as_deref()
                .is_some_and(|w| w.contains("unknown field") && w.contains("ouput")),
            "expected strict typo error, got: {typo_warn:?}"
        );
    }

    #[test]
    fn resolves_cost_precedence_reported_over_models_toml_over_cache() {
        let toml_raw = r#"
version = 1
[models.openrouter."anthropic/claude-sonnet-4.5"]
price = { input = 3.0, output = 15.0, cache_read = 0.3, cache_write = 3.75 }
"#;
        let (mf, _) = ModelsFile::parse_toml(toml_raw, None);
        let mut cache = ModelsCacheFile::default();
        cache.providers.insert(
            "openrouter".into(),
            vec![
                CachedModel {
                    id: "anthropic/claude-sonnet-4.5".into(),
                    context_length: Some(200_000),
                    pricing: Some(CachedModelPricing {
                        input: Some(9.0),
                        output: Some(99.0),
                        cache_read: None,
                        cache_write: None,
                    }),
                },
                CachedModel {
                    id: "openai/gpt-5".into(),
                    context_length: Some(128_000),
                    pricing: Some(CachedModelPricing {
                        input: Some(2.0),
                        output: Some(10.0),
                        cache_read: Some(0.5),
                        cache_write: None,
                    }),
                },
            ],
        );

        let no_fx = BTreeMap::new();
        let mk_u = |i, cr, cw, o| TokenUsage {
            input_tokens: i,
            output_tokens: o,
            cached_tokens: (cr > 0).then_some(cr),
            cache_write_tokens: (cw > 0).then_some(cw),
            reasoning_tokens: None,
            cost: None,
        };

        // 1. Provider-reported cost wins over everything
        let u1 = mk_u(100_000, 0, 0, 10_000);
        let c1 = resolve_session_cost(
            &[],
            Some(0.042),
            &mf,
            &cache,
            Some("openrouter"),
            "anthropic/claude-sonnet-4.5",
            Some(&u1),
            DISPLAY_CURRENCY_NATIVE,
            &no_fx,
        )
        .unwrap();
        assert_eq!(
            c1,
            CostEstimate {
                amount: 0.042,
                currency: "USD".into(),
                estimated: false
            }
        );

        // 2. Explicit models.toml wins over cache (inclusive input = 1M = 200k uncached + 700k read + 100k write)
        let u2 = mk_u(1_000_000, 700_000, 100_000, 100_000);
        let c2 = resolve_session_cost(
            &[],
            None,
            &mf,
            &cache,
            Some("openrouter"),
            "anthropic/claude-sonnet-4.5",
            Some(&u2),
            DISPLAY_CURRENCY_NATIVE,
            &no_fx,
        )
        .unwrap();
        // 0.2*3 + 0.7*0.3 + 0.1*3.75 + 0.1*15 = 0.6 + 0.21 + 0.375 + 1.5 = 2.685
        assert!(!c2.estimated);
        assert_eq!(c2.currency, "USD");
        assert!((c2.amount - 2.685).abs() < 1e-6, "got {}", c2.amount);

        // 3. Cache pricing fallback marks estimated = true
        let u3 = mk_u(1_000_000, 500_000, 0, 100_000);
        let c3 = resolve_session_cost(
            &[],
            None,
            &mf,
            &cache,
            Some("openrouter"),
            "openai/gpt-5",
            Some(&u3),
            DISPLAY_CURRENCY_NATIVE,
            &no_fx,
        )
        .unwrap();
        // 0.5*2 + 0.5*0.5 + 0.1*10 = 1.0 + 0.25 + 1.0 = 2.25
        assert!(c3.estimated);
        assert_eq!(c3.currency, "USD");
        assert!((c3.amount - 2.25).abs() < 1e-6);

        // 4. Unknown model -> None
        let u4 = mk_u(1000, 0, 0, 100);
        assert!(
            resolve_session_cost(
                &[],
                None,
                &mf,
                &cache,
                Some("openrouter"),
                "unknown",
                Some(&u4),
                DISPLAY_CURRENCY_NATIVE,
                &no_fx,
            )
            .is_none()
        );

        // 5. Context window & price hint precedence (models.toml > models-cache)
        let win = resolve_context_window(&mf, &cache, Some("openrouter"), "openai/gpt-5").unwrap();
        assert_eq!(win.tokens, 128_000);
        assert_eq!(win.source, "models-cache");
        assert_eq!(
            resolve_model_price_hint(
                &mf,
                &cache,
                Some("openrouter"),
                "anthropic/claude-sonnet-4.5",
                DISPLAY_CURRENCY_NATIVE,
                &no_fx,
                0,
            ),
            Some(ModelPriceHint {
                display: "$3/$15".into(),
                currency: "USD".into(),
                estimated: false,
            })
        );
        assert_eq!(
            resolve_model_price_hint(
                &mf,
                &cache,
                Some("openrouter"),
                "openai/gpt-5",
                DISPLAY_CURRENCY_NATIVE,
                &no_fx,
                0,
            ),
            Some(ModelPriceHint {
                display: "$2/$10".into(),
                currency: "USD".into(),
                estimated: true,
            })
        );
        assert_eq!(fmt_rate_short(3.0), "$3");
        assert_eq!(fmt_rate_short(0.27), "$0.27");
        assert_eq!(fmt_rate_short(1.10), "$1.1");
    }

    #[test]
    fn evaluates_per_turn_cny_tiers_schedules_and_fx_conversion() {
        let toml_raw = r#"
version = 1

[fx_rates]
CNY = 7.20

[providers.deepseek]
currency = "CNY"

[models.deepseek."deepseek-chat".price]
input = 2.0
output = 8.0
cache_read = 0.2

[[models.deepseek."deepseek-chat".price.schedules]]
label = "off-peak"
tz = "UTC"
hours = "16:30-00:30"
multiplier = 0.5

[models.qwen."qwen-max".price]
currency = "CNY"

[[models.qwen."qwen-max".price.tiers]]
max_input = 32000
input = 2.4
output = 9.6

[[models.qwen."qwen-max".price.tiers]]
input = 8.0
output = 32.0
"#;
        let (mf, warn) = ModelsFile::parse_toml(toml_raw, None);
        assert!(warn.is_none(), "unexpected warning: {warn:?}");
        let cache = ModelsCacheFile::default();
        let no_fx = BTreeMap::new();

        // 10 turns of 30k input each on qwen-max:
        // Total session input = 300k (>32k!), but EACH turn is <=32k so EVERY turn MUST use 2.4/9.6!
        let ts_day = parse_rfc3339_unix("2026-11-30T08:00:00Z").unwrap();
        let qwen_turns: Vec<TurnUsageRecord> = (0..10)
            .map(|_| TurnUsageRecord {
                ts_unix: ts_day,
                provider: Some("qwen".into()),
                model: "qwen-max".into(),
                usage: TokenUsage {
                    input_tokens: 30_000,
                    output_tokens: 1_000,
                    cached_tokens: None,
                    cache_write_tokens: None,
                    reasoning_tokens: None,
                    cost: None,
                },
                is_aggregate_baseline: false,
            })
            .collect();
        let qwen_bd = evaluate_session_cost(
            &qwen_turns,
            None,
            &mf,
            &cache,
            Some("qwen"),
            "qwen-max",
            None,
            DISPLAY_CURRENCY_NATIVE,
            &no_fx,
        )
        .unwrap();
        // Per turn: 0.03 * 2.4 + 0.001 * 9.6 = 0.072 + 0.0096 = 0.0816 -> 10 turns = 0.816 CNY
        assert_eq!(qwen_bd.currency, "CNY");
        assert!(!qwen_bd.estimated);
        assert!(
            (qwen_bd.total - 0.816).abs() < 1e-6,
            "got {}",
            qwen_bd.total
        );

        // Two turns on deepseek-chat: 1 peak (12:00 UTC) + 1 off-peak (20:00 UTC) -> inherits provider CNY!
        let ds_turns = vec![
            TurnUsageRecord {
                ts_unix: parse_rfc3339_unix("2026-11-30T12:00:00Z").unwrap(),
                provider: Some("deepseek".into()),
                model: "deepseek-chat".into(),
                usage: TokenUsage {
                    input_tokens: 1_000_000,
                    output_tokens: 0,
                    cached_tokens: None,
                    cache_write_tokens: None,
                    reasoning_tokens: None,
                    cost: None,
                },
                is_aggregate_baseline: false,
            },
            TurnUsageRecord {
                ts_unix: parse_rfc3339_unix("2026-11-30T20:00:00Z").unwrap(),
                provider: Some("deepseek".into()),
                model: "deepseek-chat".into(),
                usage: TokenUsage {
                    input_tokens: 1_000_000,
                    output_tokens: 0,
                    cached_tokens: None,
                    cache_write_tokens: None,
                    reasoning_tokens: None,
                    cost: None,
                },
                is_aggregate_baseline: false,
            },
        ];
        // Peak = 2.0 CNY + Off-peak = 1.0 CNY => 3.0 CNY
        let ds_cny = evaluate_session_cost(
            &ds_turns,
            None,
            &mf,
            &cache,
            Some("deepseek"),
            "deepseek-chat",
            None,
            DISPLAY_CURRENCY_NATIVE,
            &no_fx,
        )
        .unwrap();
        assert_eq!(ds_cny.currency, "CNY");
        assert!(!ds_cny.estimated);
        assert!((ds_cny.total - 3.0).abs() < 1e-6);

        // Display in USD using models.toml fx_rates (CNY = 7.20): 3.0 / 7.20 = 0.416666... USD (exact!)
        let ds_usd = evaluate_session_cost(
            &ds_turns,
            None,
            &mf,
            &cache,
            Some("deepseek"),
            "deepseek-chat",
            None,
            "USD",
            &no_fx,
        )
        .unwrap();
        assert_eq!(ds_usd.currency, "USD");
        assert!(!ds_usd.estimated);
        assert!((ds_usd.total - (3.0 / 7.20)).abs() < 1e-6);
    }

    #[test]
    fn normalizes_unified_provider_model_defaults_from_anix_v0_0_14() {
        let raw = r#"{
            "schema": 1,
            "default_model": "openai-responses/gpt-5.4",
            "routes": { "fast": ["openai-responses/gpt-5.4"] },
            "providers": [
                { "id": "openai-responses", "bin": "anix-provider", "ok": true, "models": [] }
            ]
        }"#;
        let mut cat: AnixModelsCatalog = serde_json::from_str(raw).expect("parse catalog");
        cat.normalize_defaults();
        assert_eq!(cat.default_provider.as_deref(), Some("openai-responses"));
        assert_eq!(cat.default_model.as_deref(), Some("gpt-5.4"));
        assert_eq!(cat.routes.get("fast").map(Vec::len), Some(1));
    }

    #[test]
    fn models_cache_persists_acp_profiles_alongside_native_providers() {
        let dir =
            env::temp_dir().join(format!("anix-models-cache-acp-{}", Uuid::new_v4().simple()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("models-cache.json");

        let mut cache = ModelsCacheFile::default();
        cache.providers.insert(
            "openai-responses".into(),
            vec![CachedModel {
                id: "gpt-6.2-sol".into(),
                context_length: Some(256_000),
                pricing: None,
            }],
        );
        let opts = vec![ModelOptionInfo {
            id: "gemini-4-neon".into(),
            label: "Gemini 4 Neon".into(),
            group: Some("Google".into()),
        }];
        assert!(cache.record_acp_profile(
            "AGY",
            &["gemini-4-neon".into()],
            &opts,
            &["low".into(), "high".into()],
        ));
        // Second identical record is a no-op.
        assert!(!cache.record_acp_profile(
            "agy",
            &["gemini-4-neon".into()],
            &opts,
            &["low".into(), "high".into()],
        ));
        cache.save_to(&path).unwrap();

        let reloaded = ModelsCacheFile::load_at(&path);
        assert_eq!(reloaded.providers.len(), 1);
        let agy = reloaded.acp_profile("AGY").expect("acp profile cached");
        assert_eq!(agy.available_models, vec!["gemini-4-neon".to_owned()]);
        assert_eq!(agy.model_options, opts);
        assert_eq!(
            agy.available_thought_levels,
            vec!["low".to_owned(), "high".to_owned()]
        );

        let _ = fs::remove_dir_all(&dir);
    }
}
