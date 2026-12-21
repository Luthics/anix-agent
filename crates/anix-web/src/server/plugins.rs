//! Thin POSIX Plugin Host HTTP endpoints (`/api/plugins` & `/plugins/{id}/{*asset}`).
//!
//! Core serves static assets from `${XDG_DATA_HOME}/anix-agent/plugins/<id>/` under the exact
//! same authentication boundary as the WebUI. Plugins talk to `/api/store/ns/<ns>` using plain
//! HTTP/JSON — zero plugin code runs inside the Rust daemon.

use super::*;
use workbench_core::peer_store::PeerStore;
use workbench_core::plugins::{discover_plugins, load_plugin, resolve_contained_plugin_path};
use workbench_core::session::CustomSlashKind;

#[derive(Debug, Default, Deserialize)]
pub(super) struct MentionsQuery {
    #[serde(default)]
    token: Option<String>,
    #[serde(default)]
    q: Option<String>,
}

pub(super) async fn api_list_plugins(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<TokenQuery>,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers, q.token.as_deref()) {
        return resp;
    }
    let plugins_dir = state.engine.plugins_dir();
    let store_dir = state.engine.peer_store_dir();
    match tokio::task::spawn_blocking(move || {
        let plugins = discover_plugins(&plugins_dir);
        let policy = PeerStore::open(store_dir).load_policy();
        let items: Vec<serde_json::Value> = plugins
            .into_iter()
            .map(|p| {
                let synced_ns: Vec<String> = p
                    .manifest
                    .namespaces
                    .iter()
                    .filter(|ns| policy.is_synced(ns))
                    .cloned()
                    .collect();
                serde_json::json!({
                    "id": p.manifest.id,
                    "name": p.manifest.name,
                    "version": p.manifest.version,
                    "description": p.manifest.description,
                    "icon": p.manifest.icon,
                    "entry": p.manifest.entry,
                    "bin": p.manifest.bin,
                    "context": p.manifest.context,
                    "mention": p.manifest.mention,
                    "namespaces": p.manifest.namespaces,
                    "synced_namespaces": synced_ns,
                    "has_ui": p.has_ui,
                    "has_bin": p.has_bin,
                })
            })
            .collect();
        (plugins_dir.display().to_string(), items)
    })
    .await
    {
        Ok((dir, plugins)) => Json(serde_json::json!({
            "ok": true,
            "plugins_dir": dir,
            "plugins": plugins,
        }))
        .into_response(),
        Err(err) => json_err(StatusCode::INTERNAL_SERVER_ERROR, err.to_string()),
    }
}

async fn serve_plugin_asset_inner(
    state: AppState,
    headers: HeaderMap,
    token: Option<&str>,
    plugin_id: String,
    rel_asset: Option<String>,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers, token) {
        return resp;
    }
    let plugins_dir = state.engine.plugins_dir();
    let loaded = tokio::task::spawn_blocking(move || {
        let plugin = load_plugin(&plugins_dir, &plugin_id)?;
        let rel = match rel_asset {
            Some(r) if !r.trim().is_empty() => r,
            _ => plugin
                .manifest
                .entry
                .clone()
                .ok_or_else(|| format!("plugin `{}` does not declare a UI `entry`", plugin.manifest.id))?,
        };
        let resolved = resolve_contained_plugin_path(&plugin.dir, &rel)?;
        let bytes = std::fs::read(&resolved)
            .map_err(|e| format!("read plugin asset `{}`: {e}", resolved.display()))?;
        let mime = mime_guess::from_path(&resolved)
            .first_or_octet_stream()
            .as_ref()
            .to_owned();
        Ok::<_, String>((bytes, mime))
    })
    .await;

    match loaded {
        Ok(Ok((bytes, mime))) => {
            let content_type = if mime.starts_with("text/")
                || mime == "application/javascript"
                || mime == "application/json"
            {
                format!("{mime}; charset=utf-8")
            } else {
                mime
            };
            (
                StatusCode::OK,
                [
                    (header::CONTENT_TYPE, content_type),
                    (
                        header::CACHE_CONTROL,
                        "no-store, no-cache, must-revalidate".to_owned(),
                    ),
                    (
                        header::HeaderName::from_static("x-content-type-options"),
                        "nosniff".to_owned(),
                    ),
                    (
                        header::HeaderName::from_static("content-security-policy"),
                        "frame-ancestors 'self'".to_owned(),
                    ),
                ],
                bytes,
            )
                .into_response()
        }
        Ok(Err(err)) => {
            let status = if err.contains("escapes") || err.contains("unsafe") || err.contains("invalid") {
                StatusCode::BAD_REQUEST
            } else {
                StatusCode::NOT_FOUND
            };
            json_err(status, err)
        }
        Err(err) => json_err(StatusCode::INTERNAL_SERVER_ERROR, err.to_string()),
    }
}

pub(super) async fn serve_plugin_entry(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Query(q): Query<TokenQuery>,
) -> Response {
    serve_plugin_asset_inner(state, headers, q.token.as_deref(), id, None).await
}

pub(super) async fn serve_plugin_asset(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((id, asset)): Path<(String, String)>,
    Query(q): Query<TokenQuery>,
) -> Response {
    serve_plugin_asset_inner(state, headers, q.token.as_deref(), id, Some(asset)).await
}

/// `GET /api/mentions?q=<query>` — unified `@mention` autocomplete across installed POSIX plugins
/// (their declared `@prefix` & PeerStore records) and installed Skills (`@skill:<name>`).
pub(super) async fn api_list_mentions(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<MentionsQuery>,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers, q.token.as_deref()) {
        return resp;
    }
    let query = q.q.unwrap_or_default().trim().to_ascii_lowercase();
    let plugins_dir = state.engine.plugins_dir();
    let store_dir = state.engine.peer_store_dir();
    let engine = state.engine.clone();

    match tokio::task::spawn_blocking(move || {
        let mut items: Vec<serde_json::Value> = Vec::new();
        let plugins = discover_plugins(&plugins_dir);
        let store = PeerStore::open(store_dir);

        // 1. POSIX plugins declaring `mention` (root `@<prefix>` + matching PeerStore records).
        for p in &plugins {
            let Some(ref m) = p.manifest.mention else {
                continue;
            };
            let prefix = m.prefix.as_str();
            let prefix_colon = format!("{prefix}:");
            let matches_root = query.is_empty()
                || prefix.contains(&query)
                || p.manifest.name.to_ascii_lowercase().contains(&query)
                || p.manifest.id.contains(&query);

            if matches_root && !query.starts_with(&prefix_colon) {
                items.push(serde_json::json!({
                    "id": format!("plugin:{}", p.manifest.id),
                    "kind": "plugin",
                    "label": format!("@{prefix}"),
                    "insert_value": format!("@{prefix} "),
                    "description": if p.manifest.description.is_empty() {
                        format!("Load {} plugin context", p.manifest.name)
                    } else {
                        p.manifest.description.clone()
                    },
                    "badge": p.manifest.name,
                }));
            }

            if let Some(ref ns) = m.namespace
                && let Ok(records) = store.list_records(ns, false, m.key_prefix.as_deref())
            {
                let sub_q = query
                    .strip_prefix(&prefix_colon)
                    .unwrap_or(query.as_str())
                    .trim();
                let kp = m.key_prefix.as_deref().unwrap_or("");
                let mut record_hits = 0usize;
                for rec in records {
                    let short_key = rec.key.strip_prefix(kp).unwrap_or(&rec.key);
                    let title = rec
                        .value
                        .get("title")
                        .or_else(|| rec.value.get("name"))
                        .and_then(|v| v.as_str())
                        .unwrap_or(short_key);
                    let status = rec
                        .value
                        .get("status")
                        .and_then(|v| v.as_str())
                        .unwrap_or("");
                    let group = rec
                        .value
                        .get("group")
                        .and_then(|v| v.as_str())
                        .unwrap_or("");
                    let hay = format!(
                        "{prefix}:{short_key} {title} {group} {status}"
                    )
                    .to_ascii_lowercase();
                    if !sub_q.is_empty() && !hay.contains(sub_q) {
                        continue;
                    }
                    let desc = if !group.is_empty() && !status.is_empty() {
                        format!("{title} · {group} ({status})")
                    } else if !status.is_empty() {
                        format!("{title} ({status})")
                    } else {
                        title.to_owned()
                    };
                    items.push(serde_json::json!({
                        "id": format!("plugin_rec:{}:{}", p.manifest.id, short_key),
                        "kind": "plugin_record",
                        "label": format!("@{prefix}:{short_key}"),
                        "insert_value": format!("@{prefix}:{short_key} "),
                        "description": desc,
                        "badge": prefix,
                    }));
                    record_hits += 1;
                    if record_hits >= 16 {
                        break;
                    }
                }
            }
        }

        // 2. Installed Skills (`~/.config/anix/skills/*/SKILL.md`, `~/.agents/skills/*/SKILL.md`).
        let skill_sub_q = query.strip_prefix("skill:").unwrap_or(query.as_str()).trim();
        let explicit_skill = query.starts_with("skill:");
        let mut skill_hits = 0usize;
        for entry in engine.discover_custom_slash_entries() {
            if !matches!(entry.kind, CustomSlashKind::Skill(_)) {
                continue;
            }
            let name = entry.slash_name.trim_start_matches('/');
            let hay = format!("skill:{name} {}", entry.description).to_ascii_lowercase();
            let matched = if explicit_skill {
                skill_sub_q.is_empty() || hay.contains(skill_sub_q)
            } else {
                query.is_empty() || hay.contains(&query)
            };
            if !matched {
                continue;
            }
            items.push(serde_json::json!({
                "id": format!("skill:{name}"),
                "kind": "skill",
                "label": format!("@skill:{name}"),
                "insert_value": format!("@skill:{name} "),
                "description": entry.description,
                "badge": "skill",
            }));
            skill_hits += 1;
            if skill_hits >= 16 {
                break;
            }
        }

        items.truncate(28);
        items
    })
    .await
    {
        Ok(items) => Json(serde_json::json!({
            "ok": true,
            "items": items,
        }))
        .into_response(),
        Err(err) => json_err(StatusCode::INTERNAL_SERVER_ERROR, err.to_string()),
    }
}
