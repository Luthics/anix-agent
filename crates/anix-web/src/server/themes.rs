//! VS Code-style Pure-JSON Semantic Color Themes (`/api/themes`).
//!
//! Aggregates color themes from two zero-bloat sources:
//! 1. Installed POSIX plugins declaring `manifest.themes` (`id = "plugin:<plugin_id>:<theme_id>"`).
//! 2. User-imported JSON theme packs under `<config_dir>/themes/<id>.json` (`id = "user:<id>"`).
//!
//! Security invariant: themes are strictly pure JSON objects mapping a fixed allowlist of
//! semantic token names (`bg`, `surface`, `border`, `text`, `accent`, etc.) to validated CSS
//! value primitives — arbitrary CSS stylesheets or `url(...)` / `expression(...)` are rejected.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path as FsPath, PathBuf};

use workbench_core::plugins::{
    discover_plugins, resolve_contained_plugin_path, validate_plugin_scope,
};

use super::*;

const MAX_THEME_BYTES: usize = 64 * 1024;

const ALLOWED_COLOR_KEYS: &[&str] = &[
    "bg",
    "bg-subtle",
    "surface",
    "surface-elevated",
    "surface-hover",
    "surface-active",
    "border",
    "border-subtle",
    "border-strong",
    "text",
    "text-secondary",
    "text-muted",
    "accent",
    "accent-soft",
    "success",
    "warn",
    "danger",
];

const ALLOWED_FONT_KEYS: &[&str] = &["font", "font-mono"];
const ALLOWED_RADIUS_KEYS: &[&str] = &["radius-sm", "radius-md", "radius-lg"];

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct ColorThemeDto {
    pub id: String,
    pub slug: String,
    pub label: String,
    /// `"dark"`, `"light"`, `"both"`, or `"common"`.
    pub base: String,
    pub source: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub plugin_id: Option<String>,
    pub removable: bool,
    #[serde(default)]
    pub tokens: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub dark_tokens: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub light_tokens: BTreeMap<String, String>,
}

struct ParsedTheme {
    label: String,
    base: String,
    tokens: BTreeMap<String, String>,
    dark_tokens: BTreeMap<String, String>,
    light_tokens: BTreeMap<String, String>,
}

fn themes_dir_for_engine(engine: &WorkbenchEngine) -> PathBuf {
    let locales_dir = engine.locales_dir();
    locales_dir
        .parent()
        .map(|p| p.join("themes"))
        .unwrap_or_else(|| locales_dir.join("themes"))
}

fn is_safe_css_value_base(raw: &str) -> bool {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > 160 {
        return false;
    }
    if trimmed
        .chars()
        .any(|c| c.is_control() || matches!(c, ';' | '{' | '}' | '<' | '>' | '\\'))
    {
        return false;
    }
    let lower = trimmed.to_ascii_lowercase();
    for forbidden in ["url(", "expression(", "@import", "javascript:", "var("] {
        if lower.contains(forbidden) {
            return false;
        }
    }
    true
}

fn is_valid_color_value(raw: &str) -> bool {
    if !is_safe_css_value_base(raw) {
        return false;
    }
    let trimmed = raw.trim();
    if let Some(hex) = trimmed.strip_prefix('#') {
        return matches!(hex.len(), 3 | 4 | 6 | 8) && hex.bytes().all(|b| b.is_ascii_hexdigit());
    }
    let lower = trimmed.to_ascii_lowercase();
    if let Some(prefix) = ["rgb(", "rgba(", "hsl(", "hsla(", "oklch(", "color-mix("]
        .iter()
        .find(|p| lower.starts_with(**p))
    {
        return lower.ends_with(')')
            && lower.len() > prefix.len() + 1
            && trimmed.bytes().all(|b| {
                b.is_ascii_alphanumeric()
                    || matches!(
                        b,
                        b'(' | b')' | b',' | b'.' | b'%' | b'/' | b' ' | b'-' | b'#'
                    )
            });
    }
    false
}

fn is_valid_radius_value(raw: &str) -> bool {
    if !is_safe_css_value_base(raw) {
        return false;
    }
    let trimmed = raw.trim();
    if trimmed == "0" {
        return true;
    }
    for suffix in ["px", "rem", "em"] {
        if let Some(num) = trimmed.strip_suffix(suffix) {
            return !num.is_empty()
                && num
                    .parse::<f32>()
                    .is_ok_and(|n| n.is_finite() && (0.0..=64.0).contains(&n));
        }
    }
    false
}

fn is_valid_font_value(raw: &str) -> bool {
    is_safe_css_value_base(raw)
        && raw.bytes().all(|b| {
            b.is_ascii_alphanumeric()
                || matches!(b, b' ' | b',' | b'-' | b'_' | b'\'' | b'"' | b'.')
        })
}

fn validate_theme_token(raw_key: &str, raw_val: &str) -> Option<(String, String)> {
    let key = raw_key
        .trim()
        .to_ascii_lowercase()
        .strip_prefix("--anix-")
        .unwrap_or(raw_key.trim())
        .to_ascii_lowercase();
    let val = raw_val.trim();
    let ok = if ALLOWED_COLOR_KEYS.contains(&key.as_str()) {
        is_valid_color_value(val)
    } else if ALLOWED_RADIUS_KEYS.contains(&key.as_str()) {
        is_valid_radius_value(val)
    } else if ALLOWED_FONT_KEYS.contains(&key.as_str()) {
        is_valid_font_value(val)
    } else {
        false
    };
    ok.then(|| (key, val.to_owned()))
}

fn extract_validated_tokens(
    obj: &serde_json::Map<String, serde_json::Value>,
) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    for (k, v) in obj {
        if let Some(s) = v.as_str()
            && let Some((ck, cv)) = validate_theme_token(k, s)
        {
            out.insert(ck, cv);
        }
    }
    out
}

/// Parse a pure-JSON semantic color theme file.
///
/// Supports:
/// - Single-mode (`base: "dark" | "light"`) or mode-agnostic (`base: "common"`):
///   `{ "label": "...", "base": "dark"|"light"|"common", "tokens": { ... } }` (or flat map).
/// - Adaptive dual-mode (`base: "both"`):
///   `{ "label": "...", "base": "both", "common": { ... }, "dark": { ... }, "light": { ... } }`.
fn parse_theme_json(
    fallback_slug: &str,
    fallback_label: Option<&str>,
    fallback_base: Option<&str>,
    raw_bytes: &[u8],
) -> Result<ParsedTheme, String> {
    if raw_bytes.len() > MAX_THEME_BYTES {
        return Err(format!(
            "theme file exceeds {} KiB limit",
            MAX_THEME_BYTES / 1024
        ));
    }
    let val: serde_json::Value =
        serde_json::from_slice(raw_bytes).map_err(|e| format!("invalid theme JSON: {e}"))?;
    let obj = val
        .as_object()
        .ok_or_else(|| "theme pack must be a JSON object".to_owned())?;

    let label = obj
        .get("label")
        .or_else(|| obj.get("name"))
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or(fallback_label)
        .unwrap_or(fallback_slug)
        .chars()
        .take(64)
        .collect::<String>();

    let dark_tokens = obj
        .get("dark")
        .or_else(|| obj.get("dark_tokens"))
        .and_then(|v| v.as_object())
        .map(extract_validated_tokens)
        .unwrap_or_default();
    let light_tokens = obj
        .get("light")
        .or_else(|| obj.get("light_tokens"))
        .and_then(|v| v.as_object())
        .map(extract_validated_tokens)
        .unwrap_or_default();

    let common_src = obj
        .get("common")
        .or_else(|| obj.get("tokens"))
        .or_else(|| obj.get("colors"))
        .and_then(|v| v.as_object())
        .unwrap_or(obj);
    let tokens = extract_validated_tokens(common_src);

    let inferred_both = !dark_tokens.is_empty() || !light_tokens.is_empty();
    let base_raw = obj
        .get("base")
        .and_then(|v| v.as_str())
        .map(|s| s.trim().to_ascii_lowercase())
        .or_else(|| {
            if inferred_both {
                Some("both".to_owned())
            } else {
                fallback_base.map(|s| s.trim().to_ascii_lowercase())
            }
        })
        .unwrap_or_else(|| "dark".to_owned());

    if !matches!(base_raw.as_str(), "dark" | "light" | "both" | "common") {
        return Err(format!(
            "theme `base` must be `dark`, `light`, `both`, or `common` (got `{base_raw}`)"
        ));
    }

    if tokens.is_empty() && dark_tokens.is_empty() && light_tokens.is_empty() {
        return Err(
            "theme must contain at least one valid semantic color/typography token".to_owned(),
        );
    }

    Ok(ParsedTheme {
        label,
        base: base_raw,
        tokens,
        dark_tokens,
        light_tokens,
    })
}

fn collect_all_themes(plugins_dir: &FsPath, themes_dir: &FsPath) -> Vec<ColorThemeDto> {
    let mut out = Vec::new();

    // 1. Themes declared by installed POSIX plugins (`manifest.themes`).
    for plugin in discover_plugins(plugins_dir) {
        for spec in &plugin.manifest.themes {
            let Ok(path) = resolve_contained_plugin_path(&plugin.dir, &spec.file) else {
                continue;
            };
            let Ok(bytes) = fs::read(&path) else {
                continue;
            };
            let Ok(parsed) =
                parse_theme_json(&spec.id, Some(&spec.label), Some(&spec.base), &bytes)
            else {
                continue;
            };
            out.push(ColorThemeDto {
                id: format!("plugin:{}:{}", plugin.manifest.id, spec.id),
                slug: spec.id.clone(),
                label: parsed.label,
                base: parsed.base,
                source: "plugin".to_owned(),
                plugin_id: Some(plugin.manifest.id.clone()),
                removable: false,
                tokens: parsed.tokens,
                dark_tokens: parsed.dark_tokens,
                light_tokens: parsed.light_tokens,
            });
        }
    }

    // 2. User-imported JSON theme packs under `<config_dir>/themes/<slug>.json`.
    if let Ok(rd) = fs::read_dir(themes_dir) {
        let mut user_items = Vec::new();
        for entry in rd.flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("json") {
                continue;
            }
            let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
                continue;
            };
            let Ok(slug) = validate_plugin_scope(stem) else {
                continue;
            };
            let Ok(bytes) = fs::read(&path) else {
                continue;
            };
            let Ok(parsed) = parse_theme_json(&slug, None, None, &bytes) else {
                continue;
            };
            user_items.push(ColorThemeDto {
                id: format!("user:{slug}"),
                slug,
                label: parsed.label,
                base: parsed.base,
                source: "user".to_owned(),
                plugin_id: None,
                removable: true,
                tokens: parsed.tokens,
                dark_tokens: parsed.dark_tokens,
                light_tokens: parsed.light_tokens,
            });
        }
        user_items.sort_by(|a, b| a.slug.cmp(&b.slug));
        out.extend(user_items);
    }

    out
}

/// `GET /api/themes` — list all installed plugin themes and user-imported JSON color themes.
pub(super) async fn api_list_themes(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<TokenQuery>,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers, q.token.as_deref()) {
        return resp;
    }
    let plugins_dir = state.engine.plugins_dir();
    let themes_dir = themes_dir_for_engine(&state.engine);
    match tokio::task::spawn_blocking(move || {
        let themes = collect_all_themes(&plugins_dir, &themes_dir);
        (themes_dir.display().to_string(), themes)
    })
    .await
    {
        Ok((dir, themes)) => Json(serde_json::json!({
            "ok": true,
            "themes_dir": dir,
            "themes": themes,
        }))
        .into_response(),
        Err(err) => json_err(StatusCode::INTERNAL_SERVER_ERROR, err.to_string()),
    }
}

/// `PUT /api/themes/{id}` — validate and save a user JSON color theme under `<config_dir>/themes/`.
pub(super) async fn api_put_theme(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(raw_id): Path<String>,
    Query(q): Query<TokenQuery>,
    body: axum::body::Bytes,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers, q.token.as_deref()) {
        return resp;
    }
    let slug = match validate_plugin_scope(raw_id.trim_start_matches("user:")) {
        Ok(s) => s,
        Err(err) => return json_err(StatusCode::BAD_REQUEST, err),
    };
    let parsed = match parse_theme_json(&slug, None, None, &body) {
        Ok(p) => p,
        Err(err) => return json_err(StatusCode::BAD_REQUEST, err),
    };
    let dir = themes_dir_for_engine(&state.engine);
    let save_slug = slug.clone();
    let save_label = parsed.label.clone();
    let save_base = parsed.base.clone();
    let save_tokens = parsed.tokens.clone();
    let save_dark = parsed.dark_tokens.clone();
    let save_light = parsed.light_tokens.clone();
    let save_res = tokio::task::spawn_blocking(move || {
        let _ = workbench_proto::ensure_dir_0700(&dir);
        let payload = if save_base == "both" {
            serde_json::json!({
                "label": save_label,
                "base": save_base,
                "common": save_tokens,
                "dark": save_dark,
                "light": save_light,
            })
        } else {
            serde_json::json!({
                "label": save_label,
                "base": save_base,
                "tokens": save_tokens,
            })
        };
        let bytes =
            serde_json::to_vec_pretty(&payload).map_err(|e| format!("serialize theme: {e}"))?;
        let path = dir.join(format!("{save_slug}.json"));
        workbench_proto::write_file_atomic_0600(&path, &bytes)
            .map_err(|e| format!("write `{}`: {e}", path.display()))
    })
    .await;

    match save_res {
        Ok(Ok(())) => Json(serde_json::json!({
            "ok": true,
            "theme": ColorThemeDto {
                id: format!("user:{slug}"),
                slug,
                label: parsed.label,
                base: parsed.base,
                source: "user".to_owned(),
                plugin_id: None,
                removable: true,
                tokens: parsed.tokens,
                dark_tokens: parsed.dark_tokens,
                light_tokens: parsed.light_tokens,
            },
        }))
        .into_response(),
        Ok(Err(err)) => json_err(StatusCode::INTERNAL_SERVER_ERROR, err),
        Err(err) => json_err(StatusCode::INTERNAL_SERVER_ERROR, err.to_string()),
    }
}

/// `DELETE /api/themes/{id}` — remove a user-imported JSON color theme from `<config_dir>/themes/`.
pub(super) async fn api_delete_theme(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(raw_id): Path<String>,
    Query(q): Query<TokenQuery>,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers, q.token.as_deref()) {
        return resp;
    }
    let slug = match validate_plugin_scope(raw_id.trim_start_matches("user:")) {
        Ok(s) => s,
        Err(err) => return json_err(StatusCode::BAD_REQUEST, err),
    };
    let dir = themes_dir_for_engine(&state.engine);
    let rm_slug = slug.clone();
    match tokio::task::spawn_blocking(move || {
        let path = dir.join(format!("{rm_slug}.json"));
        if !path.is_file() {
            return Ok(false);
        }
        fs::remove_file(&path).map_err(|e| format!("remove theme `{}`: {e}", path.display()))?;
        Ok::<bool, String>(true)
    })
    .await
    {
        Ok(Ok(removed)) => Json(serde_json::json!({
            "ok": true,
            "id": format!("user:{slug}"),
            "removed": removed,
        }))
        .into_response(),
        Ok(Err(err)) => json_err(StatusCode::INTERNAL_SERVER_ERROR, err),
        Err(err) => json_err(StatusCode::INTERNAL_SERVER_ERROR, err.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn theme_token_validator_accepts_safe_tokens_and_rejects_css_injection() {
        assert_eq!(
            validate_theme_token("bg", "#1a1b26"),
            Some(("bg".into(), "#1a1b26".into()))
        );
        assert_eq!(
            validate_theme_token("--anix-accent", "rgba(122, 162, 247, 0.9)"),
            Some(("accent".into(), "rgba(122, 162, 247, 0.9)".into()))
        );
        assert_eq!(
            validate_theme_token("radius-md", "10px"),
            Some(("radius-md".into(), "10px".into()))
        );
        // Reject CSS injection, unknown keys, url(), var(), semicolons.
        assert!(validate_theme_token("bg", "url(https://evil.example/x)").is_none());
        assert!(validate_theme_token("bg", "#000; body { display: none }").is_none());
        assert!(validate_theme_token("unknown-key", "#123456").is_none());
        assert!(validate_theme_token("radius-md", "999px").is_none());
    }
}
