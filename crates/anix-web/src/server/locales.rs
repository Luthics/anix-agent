//! External JSON locale pack storage (`<config_dir>/locales/<code>.json`) for zero-bloat
//! dynamic WebUI internationalization. Core binary ships English-only; users and communities
//! drop or upload flat JSON packs without rebuilding.

use std::collections::BTreeMap;
use std::fs;
use std::time::UNIX_EPOCH;

use super::*;

const MAX_LOCALE_BYTES: usize = 1024 * 1024;
const MAX_LOCALE_KEYS: usize = 8_192;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct LocalePackDto {
    pub code: String,
    pub name: String,
    #[serde(default = "default_locale_version")]
    pub version: u32,
    pub messages: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Serialize)]
struct LocaleSummaryDto {
    code: String,
    name: String,
    version: u32,
    key_count: usize,
    updated_at: String,
}

fn default_locale_version() -> u32 {
    1
}

fn validate_locale_code(raw: &str) -> Result<String, &'static str> {
    let code = raw.trim();
    if code.is_empty() || code.len() > 32 {
        return Err("locale code must be 1..=32 ASCII characters");
    }
    let mut chars = code.chars();
    if !chars.next().is_some_and(|c| c.is_ascii_alphanumeric()) {
        return Err("locale code must start with an ASCII letter or digit");
    }
    if !code
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
    {
        return Err("locale code may only contain ASCII letters, digits, `-`, and `_`");
    }
    Ok(code.to_owned())
}

fn parse_locale_pack(code: &str, raw_bytes: &[u8]) -> Result<LocalePackDto, String> {
    if raw_bytes.len() > MAX_LOCALE_BYTES {
        return Err(format!(
            "locale pack exceeds {} KiB limit",
            MAX_LOCALE_BYTES / 1024
        ));
    }
    let val: serde_json::Value =
        serde_json::from_slice(raw_bytes).map_err(|e| format!("invalid JSON: {e}"))?;
    let obj = val
        .as_object()
        .ok_or_else(|| "locale pack must be a JSON object".to_owned())?;

    let (name, version, msg_map_val) =
        if let Some(msgs) = obj.get("messages").and_then(|v| v.as_object()) {
            let name = obj
                .get("name")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or(code)
                .chars()
                .take(64)
                .collect::<String>();
            let version = obj
                .get("version")
                .and_then(|v| v.as_u64())
                .and_then(|v| u32::try_from(v).ok())
                .filter(|&v| v > 0)
                .unwrap_or(1);
            (name, version, msgs)
        } else {
            (code.to_owned(), 1, obj)
        };

    if msg_map_val.len() > MAX_LOCALE_KEYS {
        return Err(format!(
            "locale pack has too many entries (max {MAX_LOCALE_KEYS})"
        ));
    }

    let mut messages = BTreeMap::new();
    for (k, v) in msg_map_val {
        let key = k.trim();
        if key.is_empty() || key.starts_with('_') {
            continue;
        }
        if let Some(s) = v.as_str() {
            messages.insert(key.to_owned(), s.to_owned());
        }
    }
    if messages.is_empty() {
        return Err("locale pack must contain at least one string message".to_owned());
    }

    Ok(LocalePackDto {
        code: code.to_owned(),
        name,
        version,
        messages,
    })
}

fn file_updated_rfc3339(path: &std::path::Path) -> String {
    fs::metadata(path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| workbench_proto::unix_secs_to_rfc3339(d.as_secs() as i64))
        .unwrap_or_default()
}

/// `GET /api/locales` — list installed external JSON locale packs under `<config_dir>/locales`.
pub(super) async fn api_list_locales(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<TokenQuery>,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers, q.token.as_deref()) {
        return resp;
    }
    let dir = state.engine.locales_dir();
    match tokio::task::spawn_blocking(move || {
        let mut out: Vec<LocaleSummaryDto> = Vec::new();
        if let Ok(rd) = fs::read_dir(&dir) {
            for entry in rd.flatten() {
                let path = entry.path();
                if !path.is_file() || path.extension().and_then(|s| s.to_str()) != Some("json") {
                    continue;
                }
                let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
                    continue;
                };
                let Ok(code) = validate_locale_code(stem) else {
                    continue;
                };
                let Ok(bytes) = fs::read(&path) else {
                    continue;
                };
                let Ok(pack) = parse_locale_pack(&code, &bytes) else {
                    continue;
                };
                out.push(LocaleSummaryDto {
                    code: pack.code,
                    name: pack.name,
                    version: pack.version,
                    key_count: pack.messages.len(),
                    updated_at: file_updated_rfc3339(&path),
                });
            }
        }
        out.sort_by(|a, b| {
            a.code
                .to_ascii_lowercase()
                .cmp(&b.code.to_ascii_lowercase())
        });
        (dir.display().to_string(), out)
    })
    .await
    {
        Ok((locales_dir, locales)) => Json(serde_json::json!({
            "ok": true,
            "locales_dir": locales_dir,
            "locales": locales,
        }))
        .into_response(),
        Err(err) => (StatusCode::INTERNAL_SERVER_ERROR, err.to_string()).into_response(),
    }
}

/// `GET /api/locales/{code}` — fetch a single external locale pack JSON.
pub(super) async fn api_get_locale(
    State(state): State<AppState>,
    Path(raw_code): Path<String>,
    headers: HeaderMap,
    Query(q): Query<TokenQuery>,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers, q.token.as_deref()) {
        return resp;
    }
    let code = match validate_locale_code(&raw_code) {
        Ok(c) => c,
        Err(msg) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({ "ok": false, "error": msg })),
            )
                .into_response();
        }
    };
    let path = state.engine.locales_dir().join(format!("{code}.json"));
    match tokio::task::spawn_blocking(move || {
        if !path.is_file() {
            return Err((
                StatusCode::NOT_FOUND,
                format!("locale `{code}` not installed"),
            ));
        }
        let bytes = fs::read(&path).map_err(|e| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("failed reading locale `{code}`: {e}"),
            )
        })?;
        parse_locale_pack(&code, &bytes).map_err(|e| (StatusCode::UNPROCESSABLE_ENTITY, e))
    })
    .await
    {
        Ok(Ok(pack)) => Json(pack).into_response(),
        Ok(Err((st, msg))) => {
            (st, Json(serde_json::json!({ "ok": false, "error": msg }))).into_response()
        }
        Err(err) => (StatusCode::INTERNAL_SERVER_ERROR, err.to_string()).into_response(),
    }
}

/// `PUT /api/locales/{code}` — validate and atomically install/update an external locale pack.
pub(super) async fn api_put_locale(
    State(state): State<AppState>,
    Path(raw_code): Path<String>,
    headers: HeaderMap,
    Query(q): Query<TokenQuery>,
    body: axum::body::Bytes,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers, q.token.as_deref()) {
        return resp;
    }
    let code = match validate_locale_code(&raw_code) {
        Ok(c) => c,
        Err(msg) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({ "ok": false, "error": msg })),
            )
                .into_response();
        }
    };
    if code.eq_ignore_ascii_case("en") || code.eq_ignore_ascii_case("auto") {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({
                "ok": false,
                "error": "`en` and `auto` are built-in and cannot be overwritten"
            })),
        )
            .into_response();
    }
    let pack = match parse_locale_pack(&code, &body) {
        Ok(p) => p,
        Err(msg) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({ "ok": false, "error": msg })),
            )
                .into_response();
        }
    };
    let path = state.engine.locales_dir().join(format!("{code}.json"));
    let summary = LocaleSummaryDto {
        code: pack.code.clone(),
        name: pack.name.clone(),
        version: pack.version,
        key_count: pack.messages.len(),
        updated_at: workbench_proto::now_rfc3339(),
    };
    match tokio::task::spawn_blocking(move || {
        let pretty = serde_json::to_vec_pretty(&pack).map_err(|e| e.to_string())?;
        workbench_proto::write_file_atomic_0600(&path, &pretty).map_err(|e| e.to_string())
    })
    .await
    {
        Ok(Ok(())) => Json(serde_json::json!({ "ok": true, "locale": summary })).into_response(),
        Ok(Err(err)) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({ "ok": false, "error": err })),
        )
            .into_response(),
        Err(err) => (StatusCode::INTERNAL_SERVER_ERROR, err.to_string()).into_response(),
    }
}

/// `DELETE /api/locales/{code}` — uninstall an external locale pack.
pub(super) async fn api_delete_locale(
    State(state): State<AppState>,
    Path(raw_code): Path<String>,
    headers: HeaderMap,
    Query(q): Query<TokenQuery>,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers, q.token.as_deref()) {
        return resp;
    }
    let code = match validate_locale_code(&raw_code) {
        Ok(c) => c,
        Err(msg) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({ "ok": false, "error": msg })),
            )
                .into_response();
        }
    };
    let path = state.engine.locales_dir().join(format!("{code}.json"));
    match tokio::task::spawn_blocking(move || match fs::remove_file(&path) {
        Ok(()) => Ok(true),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(err) => Err(err.to_string()),
    })
    .await
    {
        Ok(Ok(removed)) => {
            Json(serde_json::json!({ "ok": true, "removed": removed })).into_response()
        }
        Ok(Err(err)) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({ "ok": false, "error": err })),
        )
            .into_response(),
        Err(err) => (StatusCode::INTERNAL_SERVER_ERROR, err.to_string()).into_response(),
    }
}
