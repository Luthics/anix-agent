//! Thin POSIX Plugin Host HTTP endpoints (`/api/plugins` & `/plugins/{id}/{*asset}`).
//!
//! Core serves static assets from `${XDG_DATA_HOME}/anix-agent/plugins/<id>/` under the exact
//! same authentication boundary as the WebUI. Plugins talk to `/api/store/ns/<ns>` using plain
//! HTTP/JSON — zero plugin code runs inside the Rust daemon.

use super::*;
use workbench_core::peer_store::PeerStore;
use workbench_core::plugins::{
    PluginAccessLevel, PluginPermissionStore, discover_plugins, load_plugin,
    resolve_contained_plugin_path,
};
use workbench_core::session::CustomSlashKind;

#[derive(Debug, Default, Deserialize)]
pub(super) struct MentionsQuery {
    #[serde(default)]
    token: Option<String>,
    #[serde(default)]
    q: Option<String>,
}

#[derive(Debug, Deserialize)]
pub(super) struct PutPluginPermissionsBody {
    scopes: Vec<String>,
}

#[derive(Debug, Deserialize)]
pub(super) struct PostPluginEventsBody {
    #[serde(default)]
    badges: Option<std::collections::BTreeMap<String, PluginBadgeState>>,
    #[serde(default)]
    notify: Option<PluginNotifyPayload>,
}

pub(super) fn is_remote_hive_caller(headers: &HeaderMap) -> bool {
    headers
        .get("x-anix-verified-caller")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|s| !s.trim().is_empty())
}

fn caller_label_from_headers(headers: &HeaderMap) -> String {
    headers
        .get("x-anix-verified-caller")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("local")
        .to_owned()
}

/// Resolve the effective plugin scopes by intersecting host-local `PluginPermissionStore` grants
/// with the trusted Hive ACL ceiling (`X-Anix-Acl-Plugin-Access`) for remote Hive callers.
///
/// Security invariant (fail-closed):
/// - Local callers receive the host's `PluginPermissionStore` grants.
/// - Remote Hive callers (`x-anix-verified-caller` present) are strictly bounded by BOTH the host
///   permission store AND the `x-anix-acl-plugin-access` header stamped by `anix-hive` over
///   trusted `local_ipc`. If `local_ipc == false` or the header omits `write`, write scopes are
///   NEVER granted to the remote caller.
fn resolve_effective_plugin_scopes(
    manifest: &workbench_core::plugins::PluginManifest,
    perm_store: &PluginPermissionStore,
    headers: &HeaderMap,
    local_ipc: bool,
) -> (Vec<String>, bool, bool) {
    let host_scopes = perm_store.effective_scopes(manifest);
    if !is_remote_hive_caller(headers) {
        let allows_read = perm_store.allows_access(manifest, PluginAccessLevel::Read);
        let allows_write = perm_store.allows_access(manifest, PluginAccessLevel::Write);
        return (host_scopes, allows_read, allows_write);
    }

    let (acl_read, acl_write) = if local_ipc {
        let raw = headers
            .get("x-anix-acl-plugin-access")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        let mut r = false;
        let mut w = false;
        for tok in raw.split(',').map(|s| s.trim().to_ascii_lowercase()) {
            match tok.as_str() {
                "read" => r = true,
                "write" => w = true,
                _ => {}
            }
        }
        (r, w)
    } else {
        (false, false)
    };

    if manifest.permissions.is_empty() {
        return (Vec::new(), acl_read, false);
    }

    let host_set: HashSet<&str> = host_scopes.iter().map(String::as_str).collect();
    let effective: Vec<String> = manifest
        .permissions
        .iter()
        .filter(|p| {
            host_set.contains(p.scope.as_str())
                && match p.access {
                    PluginAccessLevel::Read => acl_read,
                    PluginAccessLevel::Write => acl_write,
                }
        })
        .map(|p| p.scope.clone())
        .collect();
    let eff_set: HashSet<&str> = effective.iter().map(String::as_str).collect();
    let allows_read = acl_read
        && manifest
            .permissions
            .iter()
            .any(|p| p.access == PluginAccessLevel::Read && eff_set.contains(p.scope.as_str()));
    let allows_write = acl_write
        && manifest
            .permissions
            .iter()
            .any(|p| p.access == PluginAccessLevel::Write && eff_set.contains(p.scope.as_str()));
    (effective, allows_read, allows_write)
}

pub(super) async fn api_list_plugins(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<TokenQuery>,
) -> Response {
    let plugins_dir = state.engine.plugins_dir();
    api_list_plugins_in_dir(state, plugins_dir, headers, q).await
}

pub(super) async fn api_list_plugins_in_dir(
    state: AppState,
    plugins_dir: std::path::PathBuf,
    headers: HeaderMap,
    q: TokenQuery,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers, q.token.as_deref()) {
        return resp;
    }
    let local_can_edit = !is_remote_hive_caller(&headers);
    let store_dir = state.engine.peer_store_dir();
    let perms_path = state.engine.plugin_permissions_path();
    let provides_status = state.plugin_caps.status_snapshot();
    let all_badges = state.cluster_events.plugin_badges_snapshot();
    match tokio::task::spawn_blocking(move || {
        let plugins = discover_plugins(&plugins_dir);
        let policy = PeerStore::open(store_dir).load_policy();
        let perm_store = PluginPermissionStore::open(perms_path);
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
                let granted_scopes = perm_store.effective_scopes(&p.manifest);
                let provides_allowed = p.manifest.provides.is_empty()
                    || p.manifest
                        .provides
                        .iter()
                        .any(|spec| perm_store.allows_provides_spec(&p.manifest, spec));
                let service_autostart_allowed = perm_store.allows_service_autostart(&p.manifest);
                let prov_status = provides_status.get(&p.manifest.id);
                let badges = all_badges.get(&p.manifest.id);
                serde_json::json!({
                    "id": p.manifest.id,
                    "name": p.manifest.name,
                    "version": p.manifest.version,
                    "description": p.manifest.description,
                    "icon": p.manifest.icon,
                    "entry": p.manifest.entry,
                    "menus": p.manifest.menus,
                    "themes": p.manifest.themes,
                    "default_pinned": p.manifest.default_pinned,
                    "status": p.manifest.status,
                    "attention": p.manifest.attention,
                    "ui_slots": p.manifest.ui_slots,
                    "bin": p.manifest.bin,
                    "context": p.manifest.context,
                    "auto_context": p.manifest.auto_context,
                    "mention": p.manifest.mention,
                    "namespaces": p.manifest.namespaces,
                    "synced_namespaces": synced_ns,
                    "permissions": p.manifest.permissions,
                    "granted_scopes": granted_scopes,
                    "provides": p.manifest.provides,
                    "provides_allowed": provides_allowed,
                    "provides_status": prov_status,
                    "badges": badges,
                    "service_autostart": p.manifest.service.as_ref().is_some_and(|s| s.autostart),
                    "service_autostart_allowed": service_autostart_allowed,
                    "has_ui": p.has_ui,
                    "has_bin": p.has_bin,
                    "has_service": p.has_service,
                    "local_can_edit_permissions": local_can_edit,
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
            "local_can_edit_permissions": local_can_edit,
            "plugins": plugins,
        }))
        .into_response(),
        Err(err) => json_err(StatusCode::INTERNAL_SERVER_ERROR, err.to_string()),
    }
}

/// `POST /api/plugins/probes/refresh` — **LOCAL HOST ONLY**.
///
/// Re-evaluates plugin capability probes immediately, publishes updated provides to Hive, and
/// broadcasts `plugins_changed` so connected UIs display fresh `provides_status` snapshots.
pub(super) async fn api_refresh_plugin_probes(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<TokenQuery>,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers, q.token.as_deref()) {
        return resp;
    }
    if is_remote_hive_caller(&headers) {
        return json_err(
            StatusCode::FORBIDDEN,
            "plugin probe refresh is restricted to local host callers",
        );
    }
    let mgr = Arc::clone(&state.plugin_caps);
    let status = tokio::task::spawn_blocking(move || {
        mgr.evaluate_now(true);
        mgr.trigger_refresh(false);
        mgr.status_snapshot()
    })
    .await;
    match status {
        Ok(provides_status) => {
            let rev = state.cluster_events.notify_plugins_changed();
            Json(serde_json::json!({
                "ok": true,
                "plugins_rev": rev,
                "provides_status": provides_status,
            }))
            .into_response()
        }
        Err(err) => json_err(StatusCode::INTERNAL_SERVER_ERROR, err.to_string()),
    }
}

/// `POST /api/plugins/{id}/reload` — **LOCAL IPC ONLY** (`host.web.sock`).
///
/// Stops any running service subprocess for plugin `{id}` (or all services when `id == "_all"`)
/// so upgrades can cleanly replace binaries (especially on Windows where running `.exe` files are
/// locked) and broadcasts `plugins_changed` over `/api/cluster/events` so open WebUIs refresh their
/// sidebar without a manual page reload.
pub(super) async fn api_reload_plugin(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Query(q): Query<TokenQuery>,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers, q.token.as_deref()) {
        return resp;
    }
    if !state.local_ipc || is_remote_hive_caller(&headers) {
        return json_err(
            StatusCode::FORBIDDEN,
            "plugin reload is restricted to local IPC (host.web.sock)",
        );
    }
    if id == "_all" {
        state.plugin_services.stop_all();
        state.cluster_events.clear_plugin_badges(None);
    } else {
        state.plugin_services.stop_plugin(&id);
        state.cluster_events.clear_plugin_badges(Some(&id));
    }
    state.plugin_caps.trigger_refresh(true);
    {
        let mgr = Arc::clone(&state.plugin_services);
        let plugins_dir = state.engine.plugins_dir();
        let perms_path = state.engine.plugin_permissions_path();
        tokio::task::spawn_blocking(move || mgr.start_autostart_plugins(&plugins_dir, &perms_path));
    }
    let rev = state.cluster_events.notify_plugins_changed();
    Json(serde_json::json!({
        "ok": true,
        "plugin_id": id,
        "plugins_rev": rev,
    }))
    .into_response()
}

/// `POST /api/plugins/{id}/events` — push live sidebar badge counts & optional desktop
/// notifications for plugin `{id}` without keeping any hidden iframe mounted.
///
/// Accepts either standard local auth (local IPC / authenticated browser session) OR a valid
/// `X-Anix-Plugin-Token` belonging to the running local service subprocess for `{id}`.
/// Remote Hive callers are strictly forbidden so untrusted peers cannot spoof local UI alerts.
pub(super) async fn api_post_plugin_events(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Query(q): Query<TokenQuery>,
    Json(body): Json<PostPluginEventsBody>,
) -> Response {
    if is_remote_hive_caller(&headers) {
        return json_err(
            StatusCode::FORBIDDEN,
            "plugin events are restricted to local host callers",
        );
    }
    let clean_id = match workbench_core::plugins::validate_plugin_id(&id) {
        Ok(c) => c,
        Err(err) => return json_err(StatusCode::BAD_REQUEST, err),
    };
    let service_token_ok = headers
        .get("x-anix-plugin-token")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|tok| state.plugin_services.verify_service_token(&clean_id, tok));
    if !service_token_ok && let Err(resp) = check_auth(&state, &headers, q.token.as_deref()) {
        return resp;
    }

    let plugins_dir = state.engine.plugins_dir();
    let check_id = clean_id.clone();
    let exists = tokio::task::spawn_blocking(move || load_plugin(&plugins_dir, &check_id).is_ok())
        .await
        .unwrap_or(false);
    if !exists {
        return json_err(
            StatusCode::NOT_FOUND,
            format!("plugin `{clean_id}` is not installed"),
        );
    }

    let notify = body.notify.and_then(|mut n| {
        n.title = n.title.trim().to_owned();
        if n.title.is_empty() {
            return None;
        }
        if n.title.len() > 160 {
            n.title.truncate(160);
        }
        n.body = n
            .body
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| s.chars().take(400).collect());
        n.menu_id = n
            .menu_id
            .as_deref()
            .and_then(|m| workbench_core::plugins::validate_plugin_scope(m).ok());
        n.subpath = n
            .subpath
            .as_deref()
            .map(|s| s.trim().trim_start_matches('/').to_owned())
            .filter(|s| !s.is_empty() && s.len() <= 240 && !s.contains(".."));
        Some(n)
    });

    let active_badges = state
        .cluster_events
        .update_plugin_events(&clean_id, body.badges, notify);
    Json(serde_json::json!({
        "ok": true,
        "plugin_id": clean_id,
        "badges": active_badges,
    }))
    .into_response()
}

/// `GET /api/plugins/{id}/permissions` — inspect declared permission scopes & currently granted
/// scopes on this host.
pub(super) async fn api_get_plugin_permissions(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Query(q): Query<TokenQuery>,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers, q.token.as_deref()) {
        return resp;
    }
    let local_can_edit = !is_remote_hive_caller(&headers);
    let plugins_dir = state.engine.plugins_dir();
    let perms_path = state.engine.plugin_permissions_path();
    match tokio::task::spawn_blocking(move || {
        let plugin = load_plugin(&plugins_dir, &id)?;
        let perm_store = PluginPermissionStore::open(perms_path);
        let granted = perm_store.effective_scopes(&plugin.manifest);
        Ok::<_, String>((plugin, granted))
    })
    .await
    {
        Ok(Ok((plugin, granted_scopes))) => Json(serde_json::json!({
            "ok": true,
            "plugin_id": plugin.manifest.id,
            "has_service": plugin.has_service,
            "permissions": plugin.manifest.permissions,
            "granted_scopes": granted_scopes,
            "local_can_edit_permissions": local_can_edit,
        }))
        .into_response(),
        Ok(Err(err)) => json_err(StatusCode::NOT_FOUND, err),
        Err(err) => json_err(StatusCode::INTERNAL_SERVER_ERROR, err.to_string()),
    }
}

/// `PUT /api/plugins/{id}/permissions` — **LOCAL HOST ONLY**.
///
/// Updates this machine's locally granted permission scopes for plugin `{id}`. Remote Hive peers
/// (even cluster admins) are rejected both at `hive-auth` (`Action::InternalAdmin`) and here so no
/// remote peer can self-elevate write permissions (e.g. desktop mouse/keyboard control) on another
/// machine.
pub(super) async fn api_put_plugin_permissions(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Query(q): Query<TokenQuery>,
    Json(body): Json<PutPluginPermissionsBody>,
) -> Response {
    let principal = match resolve_principal(&state, &headers, q.token.as_deref()) {
        Ok(p) => p,
        Err(resp) => return resp,
    };
    if let Err(resp) = require_admin(&principal, "modify plugin permissions") {
        return resp;
    }
    if is_remote_hive_caller(&headers) {
        return json_err(
            StatusCode::FORBIDDEN,
            "plugin permissions can only be modified locally on the target host",
        );
    }
    let plugins_dir = state.engine.plugins_dir();
    let perms_path = state.engine.plugin_permissions_path();
    let mgr = Arc::clone(&state.plugin_services);
    let plugin_caps = Arc::clone(&state.plugin_caps);
    let requested = body.scopes;
    match tokio::task::spawn_blocking(move || {
        let plugin = load_plugin(&plugins_dir, &id)?;
        let perm_store = PluginPermissionStore::open(perms_path);
        let granted = perm_store.set_scopes(&plugin.manifest, &requested)?;
        mgr.notify_permissions_changed(&plugin.manifest.id);
        if granted.is_empty() {
            mgr.stop_plugin(&plugin.manifest.id);
        } else if perm_store.allows_service_autostart(&plugin.manifest) {
            let _ = mgr.ensure_running(&plugin);
        }
        plugin_caps.evaluate_now(true);
        plugin_caps.trigger_refresh(false);
        let provides_status = plugin_caps.status_snapshot().remove(&plugin.manifest.id);
        let provides_allowed = plugin.manifest.provides.is_empty()
            || plugin
                .manifest
                .provides
                .iter()
                .any(|spec| perm_store.allows_provides_spec(&plugin.manifest, spec));
        let service_autostart_allowed = perm_store.allows_service_autostart(&plugin.manifest);
        Ok::<_, String>((
            plugin,
            granted,
            provides_allowed,
            service_autostart_allowed,
            provides_status,
        ))
    })
    .await
    {
        Ok(Ok((
            plugin,
            granted_scopes,
            provides_allowed,
            service_autostart_allowed,
            provides_status,
        ))) => {
            state.cluster_events.notify_plugins_changed();
            Json(serde_json::json!({
                "ok": true,
                "plugin_id": plugin.manifest.id,
                "permissions": plugin.manifest.permissions,
                "granted_scopes": granted_scopes,
                "provides_allowed": provides_allowed,
                "service_autostart_allowed": service_autostart_allowed,
                "provides_status": provides_status,
                "local_can_edit_permissions": true,
            }))
            .into_response()
        }
        Ok(Err(err)) => {
            let status = if err.contains("not installed") {
                StatusCode::NOT_FOUND
            } else {
                StatusCode::BAD_REQUEST
            };
            json_err(status, err)
        }
        Err(err) => json_err(StatusCode::INTERNAL_SERVER_ERROR, err.to_string()),
    }
}

async fn plugin_service_proxy_inner(
    state: AppState,
    id: String,
    subpath: String,
    req: Request,
) -> Response {
    let query_opt = req.uri().query().map(str::to_owned);
    let principal = match resolve_principal(&state, req.headers(), query_token_str(query_opt.as_deref())) {
        Ok(p) => p,
        Err(resp) => return resp,
    };
    let method = req.method().clone();
    let required_access = if method == hyper::Method::GET || method == hyper::Method::HEAD {
        PluginAccessLevel::Read
    } else {
        PluginAccessLevel::Write
    };
    let explicit_scope = req
        .headers()
        .get("x-anix-required-scope")
        .and_then(|v| v.to_str().ok())
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty());
    let caller_id = if is_remote_hive_caller(req.headers()) {
        caller_label_from_headers(req.headers())
    } else if principal.is_local_owner() {
        "local".to_owned()
    } else {
        principal.canonical_id()
    };
    let req_headers_clone = req.headers().clone();
    let local_ipc = state.local_ipc;
    let plugins_dir = state.engine.plugins_dir();
    let perms_path = state.engine.plugin_permissions_path();
    let mgr = Arc::clone(&state.plugin_services);

    let prep = tokio::task::spawn_blocking(move || {
        let plugin = load_plugin(&plugins_dir, &id).map_err(|e| (StatusCode::NOT_FOUND, e))?;
        if !plugin.has_service {
            return Err((
                StatusCode::NOT_FOUND,
                format!(
                    "plugin `{}` does not have a runnable local service",
                    plugin.manifest.id
                ),
            ));
        }
        let perm_store = PluginPermissionStore::open(perms_path);
        let (granted_scopes, allows_read, allows_write) = resolve_effective_plugin_scopes(
            &plugin.manifest,
            &perm_store,
            &req_headers_clone,
            local_ipc,
        );
        let permitted = match required_access {
            PluginAccessLevel::Read => allows_read,
            PluginAccessLevel::Write => allows_write,
        };
        if !permitted {
            let access_name = match required_access {
                PluginAccessLevel::Read => "read",
                PluginAccessLevel::Write => "write",
            };
            return Err((
                StatusCode::FORBIDDEN,
                format!(
                    "host denied `{access_name}` access for plugin `{}` (effective scopes: [{}])",
                    plugin.manifest.id,
                    granted_scopes.join(", ")
                ),
            ));
        }
        if let Some(ref need) = explicit_scope
            && !granted_scopes.iter().any(|s| s == need)
        {
            return Err((
                StatusCode::FORBIDDEN,
                format!(
                    "host has not granted scope `{need}` for plugin `{}` (effective: [{}])",
                    plugin.manifest.id,
                    granted_scopes.join(", ")
                ),
            ));
        }
        let (port, token) = mgr
            .ensure_running(&plugin)
            .map_err(|e| (StatusCode::BAD_GATEWAY, e))?;
        Ok::<_, (StatusCode, String)>((port, token, granted_scopes))
    })
    .await;

    let (port, secret_token, granted_scopes) = match prep {
        Ok(Ok(tuple)) => tuple,
        Ok(Err((status, msg))) => return json_err(status, msg),
        Err(err) => return json_err(StatusCode::INTERNAL_SERVER_ERROR, err.to_string()),
    };

    let clean_query = query_opt
        .as_deref()
        .map(|q| {
            q.split('&')
                .filter(|pair| !pair.starts_with("token="))
                .collect::<Vec<_>>()
                .join("&")
        })
        .filter(|q| !q.is_empty());

    let (parts, body) = req.into_parts();
    proxy_http_to_plugin_service(
        PluginProxyTarget {
            port,
            secret_token: &secret_token,
            granted_scopes: &granted_scopes,
            caller_id: &caller_id,
        },
        parts.method,
        &subpath,
        clean_query.as_deref(),
        &parts.headers,
        body,
    )
    .await
}

pub(super) async fn api_plugin_service_proxy_root(
    State(state): State<AppState>,
    Path(id): Path<String>,
    req: Request,
) -> Response {
    plugin_service_proxy_inner(state, id, String::new(), req).await
}

pub(super) async fn api_plugin_service_proxy(
    State(state): State<AppState>,
    Path((id, subpath)): Path<(String, String)>,
    req: Request,
) -> Response {
    plugin_service_proxy_inner(state, id, subpath, req).await
}

async fn ws_plugin_service_proxy_inner(
    state: AppState,
    id: String,
    subpath: String,
    headers: HeaderMap,
    uri: Uri,
    ws: WebSocketUpgrade,
) -> Response {
    let query_opt = uri.query().map(str::to_owned);
    let principal = match resolve_principal(&state, &headers, query_token_str(query_opt.as_deref())) {
        Ok(p) => p,
        Err(resp) => return resp,
    };

    let caller_id = if is_remote_hive_caller(&headers) {
        caller_label_from_headers(&headers)
    } else if principal.is_local_owner() {
        "local".to_owned()
    } else {
        principal.canonical_id()
    };
    let local_ipc = state.local_ipc;
    let plugins_dir = state.engine.plugins_dir();
    let perms_path = state.engine.plugin_permissions_path();
    let mgr = Arc::clone(&state.plugin_services);

    let prep = tokio::task::spawn_blocking(move || {
        let plugin = load_plugin(&plugins_dir, &id).map_err(|e| (StatusCode::NOT_FOUND, e))?;
        if !plugin.has_service {
            return Err((
                StatusCode::NOT_FOUND,
                format!(
                    "plugin `{}` does not have a runnable local service",
                    plugin.manifest.id
                ),
            ));
        }
        let perm_store = PluginPermissionStore::open(perms_path);
        let (granted_scopes, allows_read, _allows_write) =
            resolve_effective_plugin_scopes(&plugin.manifest, &perm_store, &headers, local_ipc);
        if !allows_read {
            return Err((
                StatusCode::FORBIDDEN,
                format!(
                    "host denied `read` access for plugin `{}` (effective scopes: [{}])",
                    plugin.manifest.id,
                    granted_scopes.join(", ")
                ),
            ));
        }
        let (port, token) = mgr
            .ensure_running(&plugin)
            .map_err(|e| (StatusCode::BAD_GATEWAY, e))?;
        Ok::<_, (StatusCode, String)>((plugin.manifest.id, port, token, granted_scopes))
    })
    .await;

    let (plugin_id, port, secret_token, granted_scopes) = match prep {
        Ok(Ok(tuple)) => tuple,
        Ok(Err((status, msg))) => return json_err(status, msg),
        Err(err) => return json_err(StatusCode::INTERNAL_SERVER_ERROR, err.to_string()),
    };

    let clean_query = query_opt
        .as_deref()
        .map(|q| {
            q.split('&')
                .filter(|pair| !pair.starts_with("token="))
                .collect::<Vec<_>>()
                .join("&")
        })
        .filter(|q| !q.is_empty());

    let perm_rx = state.plugin_services.subscribe_permissions(&plugin_id);
    let ws_guard = state.plugin_services.acquire_ws_guard(&plugin_id);

    let upstream_ws = match connect_ws_to_plugin_service(
        PluginProxyTarget {
            port,
            secret_token: &secret_token,
            granted_scopes: &granted_scopes,
            caller_id: &caller_id,
        },
        &subpath,
        clean_query.as_deref(),
    )
    .await
    {
        Ok(stream) => stream,
        Err(resp) => return resp,
    };

    ws.on_upgrade(move |client_ws| pump_plugin_ws(client_ws, upstream_ws, perm_rx, ws_guard))
}

pub(super) async fn ws_plugin_service_proxy_root(
    State(state): State<AppState>,
    Path(id): Path<String>,
    headers: HeaderMap,
    uri: Uri,
    ws: WebSocketUpgrade,
) -> Response {
    ws_plugin_service_proxy_inner(state, id, String::new(), headers, uri, ws).await
}

pub(super) async fn ws_plugin_service_proxy(
    State(state): State<AppState>,
    Path((id, subpath)): Path<(String, String)>,
    headers: HeaderMap,
    uri: Uri,
    ws: WebSocketUpgrade,
) -> Response {
    ws_plugin_service_proxy_inner(state, id, subpath, headers, uri, ws).await
}

fn is_hashed_plugin_asset(rel_path: &str) -> bool {
    let lower = rel_path.to_ascii_lowercase();
    let file_name = lower.rsplit('/').next().unwrap_or(&lower);
    let Some((stem, ext)) = file_name.rsplit_once('.') else {
        return false;
    };
    if !matches!(
        ext,
        "js" | "mjs"
            | "css"
            | "woff"
            | "woff2"
            | "ttf"
            | "otf"
            | "png"
            | "jpg"
            | "jpeg"
            | "webp"
            | "svg"
            | "wasm"
    ) {
        return false;
    }
    // Match Vite / Rollup / Webpack content-hashed assets under `assets/` (e.g. `index-DrKTWXle.js`,
    // `app.a1b2c3d4.css`) where the final `-<hash>` or `.<hash>` segment is 8+ mixed alnum chars.
    let in_assets = lower.contains("/assets/") || lower.starts_with("assets/");
    if !in_assets {
        return false;
    }
    let sep_pos = stem.rfind(['-', '.']);
    let Some(idx) = sep_pos else {
        return false;
    };
    let hash = &stem[idx + 1..];
    hash.len() >= 8
        && hash.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
        && hash.bytes().any(|b| b.is_ascii_digit())
        && hash.bytes().any(|b| b.is_ascii_alphabetic())
}

fn etag_matches_header(if_none_match: Option<&str>, etag: &str) -> bool {
    let Some(raw) = if_none_match else {
        return false;
    };
    let norm_target = etag.trim().strip_prefix("W/").unwrap_or(etag.trim());
    raw.split(',').any(|cand| {
        let c = cand.trim();
        c == "*" || c.strip_prefix("W/").unwrap_or(c) == norm_target
    })
}

fn build_file_etag(meta: &std::fs::Metadata) -> Option<String> {
    let len = meta.len();
    let mtime = meta
        .modified()
        .ok()?
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?
        .as_nanos();
    Some(format!("\"{len:x}-{mtime:x}\""))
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
    let if_none_match = headers
        .get(header::IF_NONE_MATCH)
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);
    let plugins_dir = state.engine.plugins_dir();
    let loaded = tokio::task::spawn_blocking(move || {
        let plugin = load_plugin(&plugins_dir, &plugin_id)?;
        let rel = match rel_asset {
            Some(r) if !r.trim().is_empty() => r,
            _ => plugin
                .manifest
                .entry
                .clone()
                .or_else(|| plugin.manifest.menus.first().map(|m| m.entry.clone()))
                .ok_or_else(|| {
                    format!(
                        "plugin `{}` does not declare a UI `entry` or `menus`",
                        plugin.manifest.id
                    )
                })?,
        };
        let resolved = resolve_contained_plugin_path(&plugin.dir, &rel)?;
        let mime = mime_guess::from_path(&resolved)
            .first_or_octet_stream()
            .as_ref()
            .to_owned();
        let meta = std::fs::metadata(&resolved)
            .map_err(|e| format!("stat plugin asset `{}`: {e}", resolved.display()))?;
        let etag = build_file_etag(&meta);
        let cache_control = if mime == "text/html" {
            "private, no-cache"
        } else if is_hashed_plugin_asset(&rel) {
            "private, max-age=31536000, immutable"
        } else {
            "private, max-age=60, must-revalidate"
        };
        if let Some(ref tag) = etag
            && etag_matches_header(if_none_match.as_deref(), tag)
        {
            return Ok::<_, String>((None, mime, etag, cache_control));
        }
        let bytes = std::fs::read(&resolved)
            .map_err(|e| format!("read plugin asset `{}`: {e}", resolved.display()))?;
        Ok::<_, String>((Some(bytes), mime, etag, cache_control))
    })
    .await;

    match loaded {
        Ok(Ok((maybe_bytes, mime, etag, cache_control))) => {
            let mut resp = match maybe_bytes {
                Some(bytes) => {
                    let content_type = if mime.starts_with("text/")
                        || mime == "application/javascript"
                        || mime == "application/json"
                    {
                        format!("{mime}; charset=utf-8")
                    } else {
                        mime
                    };
                    let mut r = (StatusCode::OK, bytes).into_response();
                    if let Ok(hv) = axum::http::HeaderValue::from_str(&content_type) {
                        r.headers_mut().insert(header::CONTENT_TYPE, hv);
                    }
                    r
                }
                None => StatusCode::NOT_MODIFIED.into_response(),
            };
            let hdrs = resp.headers_mut();
            hdrs.insert(
                header::CACHE_CONTROL,
                axum::http::HeaderValue::from_static(cache_control),
            );
            hdrs.insert(
                header::HeaderName::from_static("x-content-type-options"),
                axum::http::HeaderValue::from_static("nosniff"),
            );
            hdrs.insert(
                header::HeaderName::from_static("content-security-policy"),
                axum::http::HeaderValue::from_static("frame-ancestors 'self'"),
            );
            if let Some(tag) = etag
                && let Ok(hv) = axum::http::HeaderValue::from_str(&tag)
            {
                hdrs.insert(header::ETAG, hv);
            }
            resp
        }
        Ok(Err(err)) => {
            let status =
                if err.contains("escapes") || err.contains("unsafe") || err.contains("invalid") {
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

/// `GET /api/mentions?q=<query>` — unified `@mention` autocomplete across Always-On Bots
/// (`@bot:<id>`), installed POSIX plugins (their declared `@prefix` & PeerStore records),
/// and installed Skills (`@skill:<name>`).
pub(super) async fn api_list_mentions(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<MentionsQuery>,
) -> Response {
    let principal = match resolve_principal(&state, &headers, q.token.as_deref()) {
        Ok(p) => p,
        Err(resp) => return resp,
    };
    let query = q.q.unwrap_or_default().trim().to_ascii_lowercase();
    let plugins_dir = state.engine.plugins_dir();
    let store_dir = state.engine.peer_store_dir();
    let engine = state.engine.clone();

    match tokio::task::spawn_blocking(move || {
        let mut items: Vec<serde_json::Value> = Vec::new();
        let plugins = discover_plugins(&plugins_dir);
        let store = PeerStore::open(store_dir);

        // 0. Always-On Bots (`@bot:<id>`), filtered by Fog-of-War (`can_view_bot`).
        let bot_store = workbench_core::bots::BotStore::open_default();
        let bot_sub_q = query.strip_prefix("bot:").unwrap_or(query.as_str()).trim();
        let explicit_bot = query.starts_with("bot:");
        let mut bot_hits = 0usize;
        for bot in bot_store.list() {
            if !can_view_bot(&principal, &bot) {
                continue;
            }
            let tags_joined = bot.tags.join(" ");
            let hay = format!(
                "bot:{} {} {} {} {}",
                bot.id, bot.id, bot.name, bot.description, tags_joined
            )
            .to_ascii_lowercase();
            let matched = if explicit_bot {
                bot_sub_q.is_empty() || hay.contains(bot_sub_q)
            } else {
                query.is_empty() || hay.contains(&query)
            };
            if !matched {
                continue;
            }
            let desc = if bot.description.trim().is_empty() {
                bot.name.clone()
            } else {
                format!("{} · {}", bot.name, bot.description.trim())
            };
            items.push(serde_json::json!({
                "id": format!("bot:{}", bot.id),
                "kind": "bot",
                "label": format!("@{}", bot.id),
                "insert_value": format!("@{} ", bot.id),
                "description": desc,
                "badge": "Bot",
            }));
            bot_hits += 1;
            if bot_hits >= 12 {
                break;
            }
        }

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
                    let hay = format!("{prefix}:{short_key} {title} {group} {status}")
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
        let skill_sub_q = query
            .strip_prefix("skill:")
            .unwrap_or(query.as_str())
            .trim();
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
