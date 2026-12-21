//! Thin POSIX Plugin Host HTTP endpoints (`/api/plugins` & `/plugins/{id}/{*asset}`).
//!
//! Core serves static assets from `${XDG_DATA_HOME}/anix-agent/plugins/<id>/` under the exact
//! same authentication boundary as the WebUI. Plugins talk to `/api/store/ns/<ns>` using plain
//! HTTP/JSON — zero plugin code runs inside the Rust daemon.

use super::*;
use workbench_core::peer_store::PeerStore;
use workbench_core::plugins::{discover_plugins, load_plugin, resolve_contained_plugin_path};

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
