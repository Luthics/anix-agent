//! Layer 3 model catalog (`~/.config/anix-agent/models.toml`), XDG cache
//! (`$XDG_CACHE_HOME/anix-agent/models-cache.json`), `anix models --json` client,
//! and cost calculation precedence chain.

use std::collections::BTreeMap;
use std::env;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::config::{
    EffortMappingTarget, ResolvedEffortProfile, builtin_effort_profile, effort_sort_rank,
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
            let home = env::var_os("HOME")
                .map(PathBuf::from)
                .ok_or_else(|| io::Error::other("HOME environment variable is not set"))?;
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
            let home = env::var_os("HOME")
                .map(PathBuf::from)
                .ok_or_else(|| io::Error::other("HOME environment variable is not set"))?;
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
            let home = env::var_os("HOME")
                .map(PathBuf::from)
                .ok_or_else(|| io::Error::other("HOME environment variable is not set"))?;
            home.join(".local/state")
        }
    };
    Ok(root.join("anix-agent"))
}

/// Per-1M-token USD pricing declared by the user in `~/.config/anix-agent/models.toml`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelPrice {
    pub input: f64,
    pub output: f64,
    #[serde(default)]
    pub cache_read: Option<f64>,
    #[serde(default)]
    pub cache_write: Option<f64>,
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

/// Human-authored, TUI-read-only model catalog stored at `~/.config/anix-agent/models.toml`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelsFile {
    #[serde(default = "default_models_version")]
    pub version: u32,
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

    /// Load `~/.config/anix-agent/models.toml` read-only, returning `(catalog, optional_warning)`.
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
        let mut dangling = Vec::new();
        for (prov, models) in &parsed.models {
            for (model_id, entry) in models {
                if let Some(ref prof) = entry.effort_profile
                    && !parsed.effort_profiles.contains_key(prof)
                {
                    dangling.push(format!(
                        "{prov}/{model_id} -> unknown effort_profile `{prof}`"
                    ));
                }
            }
        }
        let warn = if dangling.is_empty() {
            None
        } else {
            Some(format!("`{loc}` warning: {}", dangling.join("; ")))
        };
        (parsed, warn)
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

/// Regenerable `/models` discovery cache (`$XDG_CACHE_HOME/anix-agent/models-cache.json`).
/// Never stores user overrides from `models.toml`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModelsCacheFile {
    pub schema: u32,
    #[serde(default)]
    pub fetched_at: String,
    #[serde(default)]
    pub providers: BTreeMap<String, Vec<CachedModel>>,
}

impl Default for ModelsCacheFile {
    fn default() -> Self {
        Self {
            schema: MODELS_CACHE_SCHEMA,
            fetched_at: String::new(),
            providers: BTreeMap::new(),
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
        let mut f = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&tmp)?;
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

    let catalog: AnixModelsCatalog = serde_json::from_slice(&out.stdout)
        .map_err(|err| format!("invalid JSON from `anix models --json`: {err}"))?;
    if catalog.schema != ANIX_MODELS_WIRE_SCHEMA {
        return Err(format!(
            "unsupported `anix models` schema {} (expected {ANIX_MODELS_WIRE_SCHEMA})",
            catalog.schema
        ));
    }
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

/// Resolve a compact `(input_per_mtok, output_per_mtok, estimated)` display hint for Model Picker.
pub fn resolve_model_price_hint(
    models_file: &ModelsFile,
    models_cache: &ModelsCacheFile,
    provider: Option<&str>,
    model: &str,
) -> Option<(f64, f64, bool)> {
    if let Some(p) = models_file
        .entry(provider, model)
        .and_then(|e| e.price.as_ref())
    {
        return Some((p.input, p.output, false));
    }
    if let Some(p) = models_cache
        .find_model(provider, model)
        .and_then(|m| m.pricing.as_ref())
        && let (Some(i), Some(o)) = (p.input, p.output)
    {
        return Some((i, o, true));
    }
    None
}

/// Resolved session spend and whether it is exact (provider-reported or explicit `models.toml`)
/// vs estimated from cached `/models` pricing (`~$...`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CostEstimate {
    pub usd: f64,
    pub estimated: bool,
}

/// Detailed session spend breakdown for `/context`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CostBreakdown {
    pub total_usd: f64,
    pub estimated: bool,
    pub source: &'static str,
    pub uncached_usd: Option<f64>,
    pub cache_read_usd: Option<f64>,
    pub cache_write_usd: Option<f64>,
    pub output_usd: Option<f64>,
}

/// Compute detailed session cost breakdown strictly following precedence:
/// 1. Provider-reported actual `usage.cost` (exact)
/// 2. Explicit `price` in `~/.config/anix-agent/models.toml` (exact)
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
) -> Option<CostBreakdown> {
    if let Some(actual) = provider_reported_cost.filter(|v| v.is_finite() && *v >= 0.0) {
        return Some(CostBreakdown {
            total_usd: actual,
            estimated: false,
            source: "usage.cost",
            uncached_usd: None,
            cache_read_usd: None,
            cache_write_usd: None,
            output_usd: None,
        });
    }
    if in_tokens == 0 && out_tokens == 0 {
        return None;
    }

    let uncached_in = in_tokens
        .saturating_sub(cache_read_tokens)
        .saturating_sub(cache_write_tokens);

    if let Some(price) = models_file
        .entry(provider, model)
        .and_then(|e| e.price.as_ref())
    {
        let cache_read_rate = price.cache_read.unwrap_or(price.input);
        let cache_write_rate = price.cache_write.unwrap_or(price.input);
        let uncached_usd = (uncached_in as f64 * price.input) / 1_000_000.0;
        let cache_read_usd = (cache_read_tokens as f64 * cache_read_rate) / 1_000_000.0;
        let cache_write_usd = (cache_write_tokens as f64 * cache_write_rate) / 1_000_000.0;
        let output_usd = (out_tokens as f64 * price.output) / 1_000_000.0;
        return Some(CostBreakdown {
            total_usd: uncached_usd + cache_read_usd + cache_write_usd + output_usd,
            estimated: false,
            source: "models.toml",
            uncached_usd: Some(uncached_usd),
            cache_read_usd: (cache_read_tokens > 0).then_some(cache_read_usd),
            cache_write_usd: (cache_write_tokens > 0).then_some(cache_write_usd),
            output_usd: Some(output_usd),
        });
    }

    if let Some(pr) = models_cache
        .find_model(provider, model)
        .and_then(|m| m.pricing.as_ref())
        && let (Some(in_rate), Some(out_rate)) = (pr.input, pr.output)
    {
        let cache_read_rate = pr.cache_read.unwrap_or(in_rate);
        let cache_write_rate = pr.cache_write.unwrap_or(in_rate);
        let uncached_usd = (uncached_in as f64 * in_rate) / 1_000_000.0;
        let cache_read_usd = (cache_read_tokens as f64 * cache_read_rate) / 1_000_000.0;
        let cache_write_usd = (cache_write_tokens as f64 * cache_write_rate) / 1_000_000.0;
        let output_usd = (out_tokens as f64 * out_rate) / 1_000_000.0;
        return Some(CostBreakdown {
            total_usd: uncached_usd + cache_read_usd + cache_write_usd + output_usd,
            estimated: true,
            source: "models-cache",
            uncached_usd: Some(uncached_usd),
            cache_read_usd: (cache_read_tokens > 0).then_some(cache_read_usd),
            cache_write_usd: (cache_write_tokens > 0).then_some(cache_write_usd),
            output_usd: Some(output_usd),
        });
    }

    None
}

/// Compute compact session spend estimate using [`resolve_cost_breakdown`].
#[allow(clippy::too_many_arguments)]
pub fn resolve_session_cost(
    provider_reported_cost: Option<f64>,
    models_file: &ModelsFile,
    models_cache: &ModelsCacheFile,
    provider: Option<&str>,
    model: &str,
    in_tokens: u64,
    cache_read_tokens: u64,
    cache_write_tokens: u64,
    out_tokens: u64,
) -> Option<CostEstimate> {
    resolve_cost_breakdown(
        provider_reported_cost,
        models_file,
        models_cache,
        provider,
        model,
        in_tokens,
        cache_read_tokens,
        cache_write_tokens,
        out_tokens,
    )
    .map(|b| CostEstimate {
        usd: b.total_usd,
        estimated: b.estimated,
    })
}

/// Format a USD dollar amount compactly (`$0.0012` / `$0.042` / `$1.25`).
pub fn fmt_usd_amount(usd: f64) -> String {
    if usd < 0.01 {
        format!("${usd:.4}")
    } else if usd < 1.0 {
        format!("${usd:.3}")
    } else {
        format!("${usd:.2}")
    }
}

/// Format per-1M token rate cleanly without trailing zeroes (`$3`, `$0.27`, `$1.1`).
pub fn fmt_rate_short(rate: f64) -> String {
    let s = format!("{rate:.2}");
    let trimmed = s.trim_end_matches('0').trim_end_matches('.');
    format!("${trimmed}")
}

fn ensure_dir_0700(dir: &Path) -> io::Result<()> {
    if !dir.exists() {
        fs::create_dir_all(dir)?;
    }
    let _ = fs::set_permissions(dir, fs::Permissions::from_mode(0o700));
    Ok(())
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
        assert_eq!(price.input, 3.0);
        assert_eq!(price.cache_read, Some(0.3));
        assert_eq!(price.cache_write, Some(3.75));
        assert_eq!(price.output, 15.0);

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

        // 1. Provider-reported cost wins over everything
        let c1 = resolve_session_cost(
            Some(0.042),
            &mf,
            &cache,
            Some("openrouter"),
            "anthropic/claude-sonnet-4.5",
            100_000,
            0,
            0,
            10_000,
        )
        .unwrap();
        assert_eq!(
            c1,
            CostEstimate {
                usd: 0.042,
                estimated: false
            }
        );

        // 2. Explicit models.toml wins over cache (inclusive input = 1M = 200k uncached + 700k read + 100k write)
        let c2 = resolve_session_cost(
            None,
            &mf,
            &cache,
            Some("openrouter"),
            "anthropic/claude-sonnet-4.5",
            1_000_000,
            700_000,
            100_000,
            100_000,
        )
        .unwrap();
        // 0.2*3 + 0.7*0.3 + 0.1*3.75 + 0.1*15 = 0.6 + 0.21 + 0.375 + 1.5 = 2.685
        assert!(!c2.estimated);
        assert!((c2.usd - 2.685).abs() < 1e-6, "got {}", c2.usd);

        // 3. Cache pricing fallback marks estimated = true
        let c3 = resolve_session_cost(
            None,
            &mf,
            &cache,
            Some("openrouter"),
            "openai/gpt-5",
            1_000_000,
            500_000,
            0,
            100_000,
        )
        .unwrap();
        // 0.5*2 + 0.5*0.5 + 0.1*10 = 1.0 + 0.25 + 1.0 = 2.25
        assert!(c3.estimated);
        assert!((c3.usd - 2.25).abs() < 1e-6);

        // 4. Unknown model -> None
        assert!(
            resolve_session_cost(
                None,
                &mf,
                &cache,
                Some("openrouter"),
                "unknown",
                1000,
                0,
                0,
                100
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
                "anthropic/claude-sonnet-4.5"
            ),
            Some((3.0, 15.0, false))
        );
        assert_eq!(
            resolve_model_price_hint(&mf, &cache, Some("openrouter"), "openai/gpt-5"),
            Some((2.0, 10.0, true))
        );
        assert_eq!(fmt_rate_short(3.0), "$3");
        assert_eq!(fmt_rate_short(0.27), "$0.27");
        assert_eq!(fmt_rate_short(1.10), "$1.1");
    }
}
