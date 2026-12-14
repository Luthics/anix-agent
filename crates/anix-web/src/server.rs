//! Axum HTTP + WebSocket server exposing `WorkbenchEngine` and the embedded WebUI frontend.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::convert::Infallible;
use std::io::Write as _;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex as StdMutex, OnceLock};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use anix_hive::{MeshSharedState, build_mesh_router};
use axum::body::{Body, Bytes, HttpBody as _};
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{DefaultBodyLimit, Multipart, Path, Query, Request, State};
use axum::http::{HeaderMap, HeaderName, HeaderValue, StatusCode, Uri, header};
use axum::middleware::{self, Next};
use axum::response::sse::{Event as SseEvent, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::{any, delete, get, post, put};
use axum::{Json, Router};
use flate2::Compression;
use flate2::write::GzEncoder;
use futures_util::{SinkExt, StreamExt, stream};
use hive_auth::{PairingStatus, WebAuthManager, connect_pq_async, ct_eq};
#[cfg(test)]
use hive_wire::device::NodeCapabilityAction;
use hive_wire::device::{NodeDescribeSchema, ToolInvokeRequest, ToolInvokeResponse};
use rust_embed::Embed;
use serde::{Deserialize, Serialize};
use workbench_core::cluster_config::{
    AgentFileUpdateRequest, AnixConfigUpdateRequest, ClusterConfigBundle, ClusterConfigMeta,
    ConfigSectionSelection, NodeConfigPaths, NodeSyncPolicy, apply_cluster_bundle_to_node,
    capture_config_snapshot, delete_agent_file, export_node_config_bundle, list_agent_files,
    list_config_snapshots, load_cluster_baseline, load_node_sync_state, read_anix_compact_view,
    read_models_toml_raw, restore_config_snapshot, save_agent_file, save_cluster_baseline,
    save_node_sync_state, update_anix_compact_config, write_models_toml_validated,
};
use workbench_core::node_config::{
    AgentPrefsUpdateRequest, AnixDefaultsView, HiveNodeConfigUpdateRequest, NodeConfigSnapshot,
    ProvidersUpdateRequest, append_config_audit, read_anix_config_view, read_hive_node_config,
    read_provider_for_daemon_sync, read_recent_config_audit, update_anix_config,
    update_hive_node_config,
};
use workbench_proto::{
    ClientCommand, CreateSessionRequest, HostInfo, ServerEvent, SnapshotOptions,
};

use crate::engine::WorkbenchEngine;
use crate::fleet;

const HOST_CACHE_TTL: Duration = Duration::from_secs(3);

#[derive(Embed)]
#[folder = "web/dist"]
struct WebAssets;

#[derive(Clone, Debug)]
pub struct HiveWebState {
    pub mesh_shared: Arc<MeshSharedState>,
    pub gateway_inbox: PathBuf,
    /// Optional channel to trigger immediate `anix-agent hive apply` reconciliation on the daemon.
    pub reconcile_tx: Option<std::sync::mpsc::Sender<Option<PathBuf>>>,
}

#[derive(Clone, Debug)]
pub struct AppState {
    pub engine: WorkbenchEngine,
    /// Require browser `HttpOnly` session cookie for `/api/*` and `/ws*`.
    pub auth_required: bool,
    /// True ONLY on the local IPC (`host.web.sock`) listener; unlocks `/api/auth/approve`,
    /// `/api/auth/login-ticket`, and `/api/internal/shutdown`.
    pub local_ipc: bool,
    pub web_auth: Arc<WebAuthManager>,
    /// Machine-internal loopback IPC secret used ONLY when `local_ipc == true` on Windows
    /// (replaces Unix domain socket `0600` permissions; never used for human browser auth).
    pub internal_ipc_token: Option<Arc<String>>,
    pub dev_ui_dir: Option<PathBuf>,
    pub hive: Option<HiveWebState>,
    pub host_cache: Arc<tokio::sync::RwLock<Option<(Instant, u64, HostInfo)>>>,
    /// Optional shutdown trigger wired ONLY on the host daemon's internal `host.web.sock`
    /// listener so `anix-agent daemon stop` can request graceful shutdown cross-platform.
    pub shutdown_notify: Option<Arc<tokio::sync::Notify>>,
    /// Count of active synchronous `/wait`, `/delegate`, or `/send?wait_s` callers per child session
    /// so the reactive parent-wakeup watcher suppresses duplicate inbox messages while a parent is
    /// already synchronously awaiting the same event.
    pub active_waiters: Arc<StdMutex<HashMap<String, usize>>>,
}

/// Lenient boolean query-parameter deserializer so Axum `Query<T>` endpoints accept both
/// standard booleans (`true`/`false`) and common query flags (`1`/`0`/`yes`/`no`/`on`/`off`/bare flag).
fn deserialize_opt_bool_lenient<'de, D>(deserializer: D) -> Result<Option<bool>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    struct OptBoolVisitor;

    impl<'de> serde::de::Visitor<'de> for OptBoolVisitor {
        type Value = Option<bool>;

        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("a boolean query parameter (true/false/1/0/yes/no/on/off)")
        }

        fn visit_none<E>(self) -> Result<Self::Value, E> {
            Ok(None)
        }

        fn visit_unit<E>(self) -> Result<Self::Value, E> {
            Ok(None)
        }

        fn visit_some<D2>(self, d: D2) -> Result<Self::Value, D2::Error>
        where
            D2: serde::Deserializer<'de>,
        {
            d.deserialize_any(OptBoolVisitor)
        }

        fn visit_bool<E>(self, v: bool) -> Result<Self::Value, E> {
            Ok(Some(v))
        }

        fn visit_i64<E>(self, v: i64) -> Result<Self::Value, E> {
            Ok(Some(v != 0))
        }

        fn visit_u64<E>(self, v: u64) -> Result<Self::Value, E> {
            Ok(Some(v != 0))
        }

        fn visit_str<E>(self, v: &str) -> Result<Self::Value, E>
        where
            E: serde::de::Error,
        {
            match v.trim().to_ascii_lowercase().as_str() {
                "" | "1" | "true" | "yes" | "on" => Ok(Some(true)),
                "0" | "false" | "no" | "off" => Ok(Some(false)),
                other => Err(E::custom(format!("invalid boolean query value `{other}`"))),
            }
        }
    }

    deserializer.deserialize_option(OptBoolVisitor)
}

#[derive(Debug, Deserialize)]
struct TokenQuery {
    token: Option<String>,
}

#[derive(Debug, Deserialize)]
struct MeshQuery {
    entry: Option<String>,
    token: Option<String>,
}

#[derive(Debug, Deserialize)]
struct DiffQuery {
    session_id: Option<String>,
    token: Option<String>,
}

#[derive(Debug, Deserialize)]
struct FilesQuery {
    session_id: Option<String>,
    q: Option<String>,
    token: Option<String>,
}

#[derive(Debug, Deserialize)]
struct TreeQuery {
    limit: Option<usize>,
    token: Option<String>,
}

fn check_auth(
    state: &AppState,
    headers: &HeaderMap,
    query_token: Option<&str>,
) -> Result<(), Response> {
    if state.local_ipc {
        if let Some(expected) = state.internal_ipc_token.as_deref() {
            if let Some(auth) = headers
                .get(header::AUTHORIZATION)
                .and_then(|v| v.to_str().ok())
                .and_then(|s| s.strip_prefix("Bearer "))
                && ct_eq(auth.as_bytes(), expected.as_bytes())
            {
                return Ok(());
            }
            if let Some(qt) = query_token
                && ct_eq(qt.as_bytes(), expected.as_bytes())
            {
                return Ok(());
            }
            return Err((
                StatusCode::UNAUTHORIZED,
                [(header::CONTENT_TYPE, "application/json")],
                r#"{"ok":false,"error":"internal IPC authentication required"}"#,
            )
                .into_response());
        }
        return Ok(());
    }
    if !state.auth_required {
        return Ok(());
    }
    // Primary and only human browser auth: `HttpOnly; SameSite=Strict` session cookie.
    if let Some(cookie_hdr) = headers.get(header::COOKIE).and_then(|v| v.to_str().ok())
        && state.web_auth.verify_cookie_header(cookie_hdr).is_some()
    {
        return Ok(());
    }
    let body = serde_json::json!({
        "ok": false,
        "error": "authentication required",
        "auth_mode": "pairing",
    });
    Err((
        StatusCode::UNAUTHORIZED,
        [(header::CONTENT_TYPE, "application/json")],
        serde_json::to_vec(&body).unwrap_or_default(),
    )
        .into_response())
}

pub fn build_router(state: AppState) -> Router {
    let mesh_router = state
        .hive
        .as_ref()
        .map(|h| build_mesh_router(Arc::clone(&h.mesh_shared)));

    let base = Router::new()
        .route("/", get(serve_index))
        .route("/assets/{*path}", get(serve_asset))
        .route("/auth/redeem", get(auth_redeem_one_time))
        .route("/api/auth/status", get(api_auth_status))
        .route("/api/auth/pair/start", post(api_auth_pair_start))
        .route("/api/auth/pair/poll", get(api_auth_pair_poll))
        .route("/api/auth/logout", post(api_auth_logout))
        .route("/api/auth/approve", post(api_auth_approve))
        .route("/api/auth/login-ticket", post(api_auth_login_ticket))
        .route("/api/auth/sessions", get(api_auth_list_sessions))
        .route("/api/auth/sessions/{id}", delete(api_auth_revoke_session))
        .route("/api/host", get(api_host))
        .route("/api/internal/shutdown", post(api_internal_shutdown))
        .route("/api/hive/status", get(api_hive_status))
        .route("/api/hive/mesh", get(api_hive_mesh))
        .route("/api/hive/stream", get(api_hive_stream))
        .route(
            "/api/hive/invite",
            get(api_hive_invite).post(api_hive_create_invite),
        )
        .route("/api/hive/certs", get(api_hive_certs))
        .route("/api/hive/revoke", post(api_hive_revoke))
        .route("/api/hive/exec", post(api_hive_exec))
        .route("/api/hive/send", post(api_hive_send))
        .route(
            "/api/hive/nodes/{node_id}/describe",
            get(api_hive_node_describe),
        )
        .route("/api/hive/nodes/{node_id}/tool", post(api_hive_node_tool))
        .route("/api/hive/nodes/{node_id}/chat", post(api_hive_node_chat))
        .route("/api/hive/nodes/{node_id}/ping", post(api_hive_node_ping))
        .route("/api/hive/reconcile", post(api_hive_reconcile))
        .route("/api/hive/reload", post(api_hive_reconcile))
        .route("/api/hive/register", post(api_hive_register))
        .route("/api/hive/register/{id}", delete(api_hive_unregister))
        .route("/api/hive/notifications", get(api_hive_notifications))
        .route(
            "/api/hive/notifications/{id}/ack",
            post(api_hive_notification_ack),
        )
        .route(
            "/api/hive/notifications/{id}",
            delete(api_hive_notification_delete),
        )
        .route(
            "/api/hive/policy",
            get(api_hive_policy).post(api_hive_apply_policy),
        )
        .route("/api/nodes/{node_id}/{*rest}", any(api_node_http_proxy))
        .route("/ws/nodes/{node_id}", get(ws_node_proxy_handler))
        .route("/api/config/node", get(api_config_get_node))
        .route("/api/config/anix", put(api_config_update_anix))
        .route("/api/config/providers", put(api_config_update_providers))
        .route(
            "/api/config/providers/test",
            post(api_config_test_providers),
        )
        .route(
            "/api/config/providers/sync",
            post(api_config_sync_providers),
        )
        .route("/api/config/agent", put(api_config_update_agent))
        .route(
            "/api/config/agents/{name}",
            put(api_config_put_agent_file).delete(api_config_delete_agent_file),
        )
        .route(
            "/api/config/sync-policy",
            put(api_config_update_sync_policy),
        )
        .route("/api/config/rollback", post(api_config_rollback))
        .route("/api/config/cluster/meta", get(api_config_cluster_meta))
        .route(
            "/api/config/cluster/bundle",
            get(api_config_cluster_get_bundle).put(api_config_cluster_put_bundle),
        )
        .route(
            "/api/config/internal/export",
            post(api_config_internal_export),
        )
        .route(
            "/api/config/cluster/promote",
            post(api_config_cluster_promote),
        )
        .route("/api/config/cluster/apply", post(api_config_cluster_apply))
        .route("/api/config/hive", put(api_config_update_hive))
        .route("/api/fleet/info", get(api_fleet_info))
        .route("/api/fleet/latest", get(api_fleet_latest))
        .route("/api/fleet/matrix", get(api_fleet_matrix))
        .route(
            "/api/fleet/upgrade/chunk",
            post(api_fleet_upgrade_chunk).layer(DefaultBodyLimit::max(4 * 1024 * 1024)),
        )
        .route("/api/fleet/upgrade/apply", post(api_fleet_upgrade_apply))
        .route("/api/fleet/push-upgrade", post(api_fleet_push_upgrade))
        .route("/api/external-sessions", get(api_external_sessions))
        .route("/api/usage/stats", get(api_usage_stats))
        .route(
            "/api/sessions",
            get(api_list_sessions).post(api_create_session),
        )
        .route("/api/sessions/delegate", post(api_delegate_session))
        .route(
            "/api/sessions/{id}",
            get(api_get_session).delete(api_delete_session),
        )
        .route("/api/sessions/{id}/history", get(api_session_history))
        .route(
            "/api/sessions/{id}/items/{item_id}",
            get(api_session_timeline_item),
        )
        .route("/api/sessions/{id}/read", post(api_mark_session_read))
        .route("/api/sessions/{id}/send", post(api_send_session_message))
        .route("/api/sessions/{id}/steer", post(api_steer_session_queued))
        .route(
            "/api/sessions/{id}/queue/cancel",
            post(api_cancel_session_queued),
        )
        .route("/api/sessions/{id}/status", get(api_session_status))
        .route("/api/sessions/{id}/wait", post(api_session_wait))
        .route("/api/sessions/{id}/approve", post(api_session_approve))
        .route("/api/sessions/{id}/cancel", post(api_session_cancel))
        .route("/api/sessions/{id}/tree", get(api_session_tree))
        .route("/api/sessions/{id}/context", get(api_session_context))
        .route("/api/diff", get(api_diff))
        .route("/api/files", get(api_files))
        .route("/api/file", get(api_read_file))
        .route(
            "/api/media",
            post(api_upload_media).layer(DefaultBodyLimit::max(25 * 1024 * 1024)),
        )
        .route("/api/media/{id}", get(api_get_media))
        .route("/ws", get(ws_handler))
        .fallback(get(serve_spa_fallback))
        .with_state(state);

    let router = match mesh_router {
        Some(mesh) => base.merge(mesh),
        None => base,
    };
    router.layer(middleware::from_fn(gzip_response_middleware))
}

const HTTP_GZIP_MIN_BYTES: usize = 1024;
const HTTP_GZIP_MAX_BYTES: usize = 32 * 1024 * 1024;
const WS_GZIP_MIN_BYTES: usize = 4096;

fn parse_bool_param(val: Option<&str>) -> bool {
    matches!(val, Some("1" | "true" | "yes" | "on"))
}

fn gzip_bytes(raw: &[u8]) -> Option<Vec<u8>> {
    let mut enc = GzEncoder::new(Vec::with_capacity(raw.len() / 3), Compression::fast());
    enc.write_all(raw).ok()?;
    let gz = enc.finish().ok()?;
    (gz.len() + 32 < raw.len()).then_some(gz)
}

pub(crate) fn encode_ws_outgoing(text: String, compress: bool) -> Message {
    if compress
        && text.len() >= WS_GZIP_MIN_BYTES
        && let Some(gz) = gzip_bytes(text.as_bytes())
    {
        return Message::Binary(gz.into());
    }
    Message::Text(text.into())
}

fn is_compressible_content_type(ct: &str) -> bool {
    let mime = ct.split(';').next().unwrap_or("").trim();
    if mime.is_empty() {
        return true;
    }
    if mime.eq_ignore_ascii_case("text/event-stream") {
        return false;
    }
    mime.starts_with("text/")
        || mime.eq_ignore_ascii_case("application/json")
        || mime.eq_ignore_ascii_case("application/javascript")
        || mime.eq_ignore_ascii_case("application/xml")
        || mime.eq_ignore_ascii_case("image/svg+xml")
        || mime.ends_with("+json")
        || mime.ends_with("+xml")
}

pub(crate) async fn gzip_response_middleware(req: Request, next: Next) -> Response {
    let accepts_gzip = req
        .headers()
        .get(header::ACCEPT_ENCODING)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|ae| {
            ae.split(',').any(|part| {
                part.split(';')
                    .next()
                    .unwrap_or("")
                    .trim()
                    .eq_ignore_ascii_case("gzip")
            })
        });
    let is_upgrade = req.headers().contains_key(header::UPGRADE);
    let resp = next.run(req).await;
    if !accepts_gzip || is_upgrade {
        return resp;
    }
    let status = resp.status();
    if status == StatusCode::SWITCHING_PROTOCOLS
        || status == StatusCode::NO_CONTENT
        || status == StatusCode::NOT_MODIFIED
        || status.is_informational()
    {
        return resp;
    }
    if resp.headers().contains_key(header::CONTENT_ENCODING) {
        return resp;
    }
    if let Some(ct) = resp
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        && !is_compressible_content_type(ct)
    {
        return resp;
    }
    if let Some(cl) = resp
        .headers()
        .get(header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.parse::<usize>().ok())
        && !(HTTP_GZIP_MIN_BYTES..=HTTP_GZIP_MAX_BYTES).contains(&cl)
    {
        return resp;
    }

    let (mut parts, body) = resp.into_parts();
    let Ok(bytes) = axum::body::to_bytes(body, HTTP_GZIP_MAX_BYTES).await else {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    if bytes.len() < HTTP_GZIP_MIN_BYTES {
        return Response::from_parts(parts, Body::from(bytes));
    }
    let Some(gz) = gzip_bytes(&bytes) else {
        return Response::from_parts(parts, Body::from(bytes));
    };
    parts
        .headers
        .insert(header::CONTENT_ENCODING, HeaderValue::from_static("gzip"));
    parts
        .headers
        .insert(header::VARY, HeaderValue::from_static("Accept-Encoding"));
    if let Ok(len_val) = HeaderValue::from_str(&gz.len().to_string()) {
        parts.headers.insert(header::CONTENT_LENGTH, len_val);
    } else {
        parts.headers.remove(header::CONTENT_LENGTH);
    }
    Response::from_parts(parts, Body::from(gz))
}

pub(crate) fn embedded_ui_build_id() -> &'static str {
    static BUILD_ID: OnceLock<String> = OnceLock::new();
    BUILD_ID.get_or_init(|| {
        use sha2::{Digest, Sha256};
        if let Some(file) = WebAssets::get("index.html") {
            if let Ok(html) = std::str::from_utf8(file.data.as_ref())
                && let Some(start) = html.find("/assets/index-")
            {
                let rest = &html[start + "/assets/".len()..];
                if let Some(end) = rest.find(".js") {
                    let asset = &rest[..end + 3];
                    if asset.len() <= 48 && !asset.contains('"') && !asset.contains(' ') {
                        return asset.to_owned();
                    }
                }
            }
            let hash = Sha256::digest(file.data.as_ref());
            let mut hex = String::with_capacity(12);
            for b in &hash[..6] {
                hex.push_str(&format!("{b:02x}"));
            }
            hex
        } else {
            "dev".to_owned()
        }
    })
}

fn serve_embedded_file(path: &str, immutable: bool) -> Option<Response> {
    let file = WebAssets::get(path)?;
    let mime = mime_guess::from_path(path).first_or_octet_stream();
    if immutable {
        return Some(
            (
                [
                    (header::CONTENT_TYPE, mime.as_ref().to_owned()),
                    (
                        header::CACHE_CONTROL,
                        "public, max-age=31536000, immutable".to_owned(),
                    ),
                ],
                file.data.into_owned(),
            )
                .into_response(),
        );
    }
    Some(
        (
            [
                (
                    header::CONTENT_TYPE,
                    format!("{}; charset=utf-8", mime.as_ref()),
                ),
                (
                    header::CACHE_CONTROL,
                    "no-store, no-cache, must-revalidate, max-age=0".to_owned(),
                ),
                (header::PRAGMA, "no-cache".to_owned()),
                (header::EXPIRES, "0".to_owned()),
                (
                    HeaderName::from_static("x-anix-ui-build"),
                    embedded_ui_build_id().to_owned(),
                ),
            ],
            file.data.into_owned(),
        )
            .into_response(),
    )
}

pub(crate) fn serve_ui_index(dev_ui_dir: Option<&std::path::Path>) -> Response {
    if let Some(dir) = dev_ui_dir
        && let Ok(bytes) = std::fs::read(dir.join("index.html"))
    {
        return (
            [
                (header::CONTENT_TYPE, "text/html; charset=utf-8"),
                (
                    header::CACHE_CONTROL,
                    "no-store, no-cache, must-revalidate, max-age=0",
                ),
                (header::PRAGMA, "no-cache"),
                (header::EXPIRES, "0"),
            ],
            bytes,
        )
            .into_response();
    }
    serve_embedded_file("index.html", false)
        .unwrap_or_else(|| (StatusCode::NOT_FOUND, "missing web/dist/index.html").into_response())
}

pub(crate) fn serve_ui_asset(dev_ui_dir: Option<&std::path::Path>, path: &str) -> Response {
    if path.contains("..") {
        return (StatusCode::BAD_REQUEST, "invalid path").into_response();
    }
    let rel = format!("assets/{path}");
    if let Some(dir) = dev_ui_dir
        && let Ok(bytes) = std::fs::read(dir.join(&rel))
    {
        let mime = mime_guess::from_path(&rel).first_or_octet_stream();
        return ([(header::CONTENT_TYPE, mime.as_ref().to_owned())], bytes).into_response();
    }
    serve_embedded_file(&rel, true)
        .unwrap_or_else(|| (StatusCode::NOT_FOUND, "asset not found").into_response())
}

async fn serve_index(State(state): State<AppState>) -> Response {
    serve_ui_index(state.dev_ui_dir.as_deref())
}

async fn serve_asset(State(state): State<AppState>, Path(path): Path<String>) -> Response {
    serve_ui_asset(state.dev_ui_dir.as_deref(), &path)
}

async fn serve_spa_fallback(State(state): State<AppState>) -> Response {
    serve_index(State(state)).await
}

async fn api_internal_shutdown(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<TokenQuery>,
) -> Response {
    if !state.local_ipc {
        return StatusCode::NOT_FOUND.into_response();
    }
    let Some(ref notify) = state.shutdown_notify else {
        return StatusCode::NOT_FOUND.into_response();
    };
    if let Err(resp) = check_auth(&state, &headers, q.token.as_deref()) {
        return resp;
    }
    notify.notify_waiters();
    (StatusCode::OK, "shutting down").into_response()
}

// ─────────────────────────────── Human WebUI Pairing & Session Auth ───────────────────────────────

#[derive(Debug, Deserialize)]
struct PairPollQuery {
    id: String,
}

#[derive(Debug, Deserialize)]
struct RedeemQuery {
    code: String,
}

#[derive(Debug, Deserialize)]
struct ApprovePairingRequest {
    code: String,
    #[serde(default)]
    label: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
struct LoginTicketRequest {
    #[serde(default)]
    label: Option<String>,
}

fn is_https_request(headers: &HeaderMap) -> bool {
    headers
        .get("x-forwarded-proto")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|p| p.eq_ignore_ascii_case("https"))
}

async fn api_auth_status(State(state): State<AppState>, headers: HeaderMap) -> Response {
    let cookie_ok = headers
        .get(header::COOKIE)
        .and_then(|v| v.to_str().ok())
        .and_then(|c| state.web_auth.verify_cookie_header(c))
        .is_some();
    let authenticated = !state.auth_required || cookie_ok;
    (
        [
            (header::CONTENT_TYPE, "application/json"),
            (header::CACHE_CONTROL, "no-store, no-cache, must-revalidate"),
        ],
        serde_json::to_vec(&serde_json::json!({
            "ok": true,
            "auth_required": state.auth_required,
            "authenticated": authenticated,
            "pairing_enabled": true,
            "ui_build": embedded_ui_build_id(),
        }))
        .unwrap_or_default(),
    )
        .into_response()
}

async fn api_auth_pair_start(State(state): State<AppState>, headers: HeaderMap) -> Response {
    let ua = headers
        .get(header::USER_AGENT)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("Browser");
    let view = state.web_auth.start_pairing(ua);
    Json(serde_json::json!({
        "ok": true,
        "challenge_id": view.challenge_id,
        "code": view.code,
        "expires_at": view.expires_at,
        "status": view.status,
    }))
    .into_response()
}

async fn api_auth_pair_poll(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<PairPollQuery>,
) -> Response {
    let (status, secret) = state.web_auth.poll_pairing(&q.id);
    if status == PairingStatus::Approved
        && let Some(sec) = secret
    {
        let cookie = WebAuthManager::build_set_cookie_header(&sec, is_https_request(&headers));
        let mut resp = Json(serde_json::json!({
            "ok": true,
            "status": "approved",
        }))
        .into_response();
        if let Ok(hv) = HeaderValue::from_str(&cookie) {
            resp.headers_mut().append(header::SET_COOKIE, hv);
        }
        return resp;
    }
    Json(serde_json::json!({
        "ok": true,
        "status": status,
    }))
    .into_response()
}

async fn auth_redeem_one_time(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<RedeemQuery>,
) -> Response {
    let ua = headers
        .get(header::USER_AGENT)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("Browser");
    match state.web_auth.redeem_one_time_login(&q.code, ua) {
        Ok((secret, _view)) => {
            let cookie =
                WebAuthManager::build_set_cookie_header(&secret, is_https_request(&headers));
            let mut resp = (StatusCode::FOUND, [(header::LOCATION, "/")]).into_response();
            if let Ok(hv) = HeaderValue::from_str(&cookie) {
                resp.headers_mut().append(header::SET_COOKIE, hv);
            }
            resp
        }
        Err(err) => (
            StatusCode::UNAUTHORIZED,
            format!("One-time login link invalid or expired: {err}"),
        )
            .into_response(),
    }
}

async fn api_auth_logout() -> Response {
    let clear = WebAuthManager::build_clear_cookie_header();
    let mut resp = Json(serde_json::json!({ "ok": true })).into_response();
    if let Ok(hv) = HeaderValue::from_str(&clear) {
        resp.headers_mut().append(header::SET_COOKIE, hv);
    }
    resp
}

async fn api_auth_approve(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<TokenQuery>,
    Json(req): Json<ApprovePairingRequest>,
) -> Response {
    if !state.local_ipc {
        return (
            StatusCode::FORBIDDEN,
            Json(serde_json::json!({
                "ok": false,
                "error": "pairing approval is strictly restricted to local IPC (`anix-agent web approve`)"
            })),
        )
            .into_response();
    }
    if let Err(resp) = check_auth(&state, &headers, q.token.as_deref()) {
        return resp;
    }
    match state.web_auth.approve_pairing_code(&req.code, req.label) {
        Ok(session) => Json(serde_json::json!({
            "ok": true,
            "session": session,
        }))
        .into_response(),
        Err(err) => (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({
                "ok": false,
                "error": err.to_string(),
            })),
        )
            .into_response(),
    }
}

async fn api_auth_login_ticket(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<TokenQuery>,
    body: axum::body::Bytes,
) -> Response {
    if !state.local_ipc {
        return (
            StatusCode::FORBIDDEN,
            Json(serde_json::json!({
                "ok": false,
                "error": "login ticket minting is strictly restricted to local IPC (`anix-agent web login`)"
            })),
        )
            .into_response();
    }
    if let Err(resp) = check_auth(&state, &headers, q.token.as_deref()) {
        return resp;
    }
    let req: LoginTicketRequest = if body.is_empty() {
        LoginTicketRequest::default()
    } else {
        serde_json::from_slice(&body).unwrap_or_default()
    };
    let ticket = state.web_auth.create_one_time_login(req.label);
    Json(serde_json::json!({
        "ok": true,
        "code": ticket.code,
        "expires_at": ticket.expires_at,
    }))
    .into_response()
}

async fn api_auth_list_sessions(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<TokenQuery>,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers, q.token.as_deref()) {
        return resp;
    }
    let sessions = state.web_auth.list_sessions();
    let pending = if state.local_ipc {
        state.web_auth.list_pending_pairings()
    } else {
        Vec::new()
    };
    Json(serde_json::json!({
        "ok": true,
        "sessions": sessions,
        "pending_pairings": pending,
    }))
    .into_response()
}

async fn api_auth_revoke_session(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<TokenQuery>,
    Path(id): Path<String>,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers, q.token.as_deref()) {
        return resp;
    }
    match state.web_auth.revoke_session(&id) {
        Ok(removed) => Json(serde_json::json!({
            "ok": true,
            "removed": removed,
        }))
        .into_response(),
        Err(err) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({
                "ok": false,
                "error": err.to_string(),
            })),
        )
            .into_response(),
    }
}

async fn api_host(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<TokenQuery>,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers, q.token.as_deref()) {
        return resp;
    }
    let current_gen = state.engine.host_generation();
    {
        let guard = state.host_cache.read().await;
        if let Some((ts, cached_gen, ref cached)) = *guard
            && cached_gen == current_gen
            && ts.elapsed() < HOST_CACHE_TTL
        {
            return Json(cached.clone()).into_response();
        }
    }
    let engine = state.engine.clone();
    match tokio::task::spawn_blocking(move || (engine.host_generation(), engine.host_info())).await
    {
        Ok((gen_after, info)) => {
            let mut guard = state.host_cache.write().await;
            *guard = Some((Instant::now(), gen_after, info.clone()));
            Json(info).into_response()
        }
        Err(err) => (StatusCode::INTERNAL_SERVER_ERROR, err.to_string()).into_response(),
    }
}

#[derive(Debug, Deserialize)]
pub(crate) struct HiveSendRequest {
    target: String,
    message: String,
    #[serde(default = "default_true")]
    wait: bool,
    #[serde(default = "default_hive_timeout")]
    timeout_sec: u64,
}

const fn default_true() -> bool {
    true
}

const fn default_hive_timeout() -> u64 {
    15
}

pub(crate) fn hive_status_response(hive: Option<&HiveWebState>) -> Response {
    let Some(hive) = hive else {
        return Json(serde_json::json!({
            "enabled": false,
            "hint": "Run `anix-agent hive invite` (or `anix-agent daemon restart`) to enable embedded Hive Mesh routing."
        }))
        .into_response();
    };
    let topology = hive.mesh_shared.topology_snapshot();
    Json(serde_json::json!({
        "enabled": true,
        "node_id": hive.mesh_shared.node_id,
        "advertise": hive.mesh_shared.advertise(),
        "gateway_inbox": hive.gateway_inbox.display().to_string(),
        "dlq_dir": hive.gateway_inbox.join("dead_letter").display().to_string(),
        "topology": topology,
    }))
    .into_response()
}

pub(crate) async fn hive_send_response(
    hive: Option<&HiveWebState>,
    req: HiveSendRequest,
) -> Response {
    let Some(hive) = hive else {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({
                "ok": false,
                "error": "Hive Mesh is not enabled on this server (run `anix-agent hive invite` or `anix-agent daemon restart`)."
            })),
        )
            .into_response();
    };
    let gateway = hive.gateway_inbox.clone();
    let wakeup = Arc::clone(&hive.mesh_shared.wakeup);
    let target = req.target;
    let message = req.message;
    let wait = req.wait;
    let timeout_sec = req.timeout_sec.clamp(1, 120);
    match tokio::task::spawn_blocking(move || {
        anix_hive::cli::send_via_gateway_with_wakeup(
            &gateway,
            &target,
            &message,
            wait,
            timeout_sec,
            Some("anix-web"),
            Some(wakeup.as_ref()),
        )
    })
    .await
    {
        Ok(Ok((exit_code, reply))) => Json(serde_json::json!({
            "ok": exit_code == 0,
            "exit_code": exit_code,
            "reply": reply,
        }))
        .into_response(),
        Ok(Err(err)) => (
            StatusCode::BAD_GATEWAY,
            Json(serde_json::json!({ "ok": false, "error": err })),
        )
            .into_response(),
        Err(err) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({ "ok": false, "error": err.to_string() })),
        )
            .into_response(),
    }
}

#[derive(Debug, Default, Deserialize)]
struct HiveReconcileRequest {
    #[serde(default)]
    config_path: Option<PathBuf>,
}

async fn api_hive_reconcile(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<TokenQuery>,
    body: axum::body::Bytes,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers, q.token.as_deref()) {
        return resp;
    }
    let Some(ref hive) = state.hive else {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({
                "ok": false,
                "error": "embedded Hive is not active on this server"
            })),
        )
            .into_response();
    };
    let req: HiveReconcileRequest = if body.is_empty() {
        HiveReconcileRequest::default()
    } else {
        serde_json::from_slice(&body).unwrap_or_default()
    };
    let cfg_path = req
        .config_path
        .unwrap_or_else(anix_hive::resolve_default_config_path);
    let cfg = match anix_hive::HiveStackConfig::load(&cfg_path) {
        Ok(c) => c,
        Err(err) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({ "ok": false, "error": err })),
            )
                .into_response();
        }
    };
    let live_topo = hive.mesh_shared.topology_snapshot();
    let plan = anix_hive::compute_deployment_plan(&cfg.deployments, &live_topo.peers);
    if let Some(ref tx) = hive.reconcile_tx {
        let _ = tx.send(Some(cfg_path.clone()));
    }
    Json(serde_json::json!({
        "ok": true,
        "config": cfg_path.display().to_string(),
        "deployments": cfg.deployments.len(),
        "plan": plan,
    }))
    .into_response()
}

async fn api_hive_register(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<TokenQuery>,
    body: axum::body::Bytes,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers, q.token.as_deref()) {
        return resp;
    }
    let Some(ref hive) = state.hive else {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({
                "ok": false,
                "error": "embedded Hive is not active on this server"
            })),
        )
            .into_response();
    };
    match serde_json::from_slice::<anix_hive::RegisterPeerPayload>(&body) {
        Ok(payload) => {
            let id = payload.card.id.clone();
            let ttl_secs = payload.ttl_secs.filter(|&s| s > 0);
            hive.mesh_shared
                .register_local_peer_with_ttl(payload.card, ttl_secs);
            Json(serde_json::json!({
                "ok": true,
                "id": id,
                "ttl_secs": ttl_secs,
            }))
            .into_response()
        }
        Err(err) => (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({
                "ok": false,
                "error": format!("invalid registration payload: {err}")
            })),
        )
            .into_response(),
    }
}

async fn api_hive_unregister(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<TokenQuery>,
    Path(id): Path<String>,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers, q.token.as_deref()) {
        return resp;
    }
    let Some(ref hive) = state.hive else {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({
                "ok": false,
                "error": "embedded Hive is not active on this server"
            })),
        )
            .into_response();
    };
    hive.mesh_shared.unregister_local_peer(id.clone());
    Json(serde_json::json!({ "ok": true, "id": id })).into_response()
}

async fn api_hive_status(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<TokenQuery>,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers, q.token.as_deref()) {
        return resp;
    }
    hive_status_response(state.hive.as_ref())
}

async fn api_hive_send(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<TokenQuery>,
    Json(req): Json<HiveSendRequest>,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers, q.token.as_deref()) {
        return resp;
    }
    hive_send_response(state.hive.as_ref(), req).await
}

async fn api_hive_mesh(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<MeshQuery>,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers, q.token.as_deref()) {
        return resp;
    }
    let Some(ref hive) = state.hive else {
        return Json(serde_json::json!({
            "ok": false,
            "entry": "",
            "local_node_id": null,
            "crawled_at_ms": 0,
            "gateways_crawled": 0,
            "errors": ["Hive Mesh is not enabled on this host."],
            "nodes": [],
            "edges": [],
            "events": []
        }))
        .into_response();
    };
    let shared = Arc::clone(&hive.mesh_shared);
    let entry = q.entry;
    match tokio::task::spawn_blocking(move || {
        anix_hive::crawl_mesh_from_shared(&shared, entry.as_deref())
    })
    .await
    {
        Ok(view) => Json(view).into_response(),
        Err(err) => (StatusCode::INTERNAL_SERVER_ERROR, err.to_string()).into_response(),
    }
}

async fn api_hive_invite(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<TokenQuery>,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers, q.token.as_deref()) {
        return resp;
    }
    let Some(ref hive) = state.hive else {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({
                "ok": false,
                "error": "Hive Mesh is not active on this host"
            })),
        )
            .into_response();
    };
    let topo = hive.mesh_shared.topology_snapshot();
    let adv_clean = topo
        .advertise
        .strip_prefix("anixh://")
        .unwrap_or(&topo.advertise)
        .to_string();
    let direct_uri = format!("anixh://{adv_clean}");
    let join_cmd = "anix-agent hive invite   # then run `anix-agent hive join <anixjoin1_...>` on the new node".to_owned();
    Json(serde_json::json!({
        "ok": true,
        "node_id": topo.node_id,
        "advertise": adv_clean,
        "direct_uri": direct_uri,
        "relay_url": topo.relay_url,
        "relay_connected": topo.relay_connected,
        "pq_enabled": hive.mesh_shared.pq_config().is_some(),
        "join_cmd": join_cmd,
    }))
    .into_response()
}

#[derive(Debug, Deserialize)]
struct NotificationsQuery {
    #[serde(default, deserialize_with = "deserialize_opt_bool_lenient")]
    unread: Option<bool>,
    token: Option<String>,
}

async fn api_hive_notifications(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<NotificationsQuery>,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers, q.token.as_deref()) {
        return resp;
    }
    let Some(ref hive) = state.hive else {
        return Json(serde_json::json!({
            "ok": true,
            "unread_count": 0,
            "notifications": [],
        }))
        .into_response();
    };
    let store = hive.mesh_shared.notifications();
    let list = store.list(q.unread.unwrap_or(false));
    let unread_count = store.unread_count();
    Json(serde_json::json!({
        "ok": true,
        "unread_count": unread_count,
        "notifications": list,
    }))
    .into_response()
}

async fn api_hive_notification_ack(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<TokenQuery>,
    Path(id): Path<String>,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers, q.token.as_deref()) {
        return resp;
    }
    let Some(ref hive) = state.hive else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    let updated = hive.mesh_shared.notifications().ack(&id);
    Json(serde_json::json!({
        "ok": true,
        "acknowledged": updated,
        "unread_count": hive.mesh_shared.notifications().unread_count(),
    }))
    .into_response()
}

async fn api_hive_notification_delete(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<TokenQuery>,
    Path(id): Path<String>,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers, q.token.as_deref()) {
        return resp;
    }
    let Some(ref hive) = state.hive else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    let deleted = hive.mesh_shared.notifications().delete(&id);
    Json(serde_json::json!({
        "ok": true,
        "deleted": deleted,
        "unread_count": hive.mesh_shared.notifications().unread_count(),
    }))
    .into_response()
}

async fn api_hive_policy(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<TokenQuery>,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers, q.token.as_deref()) {
        return resp;
    }
    let Some(ref hive) = state.hive else {
        return Json(serde_json::json!({
            "ok": true,
            "policy_rev": 0,
            "rules": [],
        }))
        .into_response();
    };
    let policy_rev = hive
        .mesh_shared
        .pq_config()
        .map(|p| p.verifier.policy_rev())
        .unwrap_or(0);
    let is_ca = hive.mesh_shared.admin_authority().is_some();
    let cluster_fp = hive
        .mesh_shared
        .pq_config()
        .map(|p| hive_auth::short_fp(&p.verifier.cluster_fp()));
    let ring_epoch = hive
        .mesh_shared
        .pq_config()
        .map(|p| p.verifier.ring_epoch())
        .unwrap_or(0);
    let signed_rules = hive
        .mesh_shared
        .pq_config()
        .and_then(|p| p.verifier.current_policy())
        .map(|pol| pol.payload.rules);
    let rules = signed_rules.unwrap_or_else(|| hive.mesh_shared.acl_engine().rules().to_vec());
    Json(serde_json::json!({
        "ok": true,
        "is_ca": is_ca,
        "cluster_fp": cluster_fp,
        "ring_epoch": ring_epoch,
        "policy_rev": policy_rev,
        "rules": rules,
    }))
    .into_response()
}

#[derive(Debug, Deserialize)]
struct CreateInviteRequest {
    #[serde(default = "default_invite_role")]
    role: String,
    #[serde(default)]
    tags: Vec<String>,
    #[serde(default = "default_invite_ttl")]
    ttl_secs: u64,
    #[serde(default = "default_invite_uses")]
    uses: u32,
}

fn default_invite_role() -> String {
    "worker".to_owned()
}
fn default_invite_ttl() -> u64 {
    600
}
fn default_invite_uses() -> u32 {
    1
}

async fn api_hive_create_invite(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<TokenQuery>,
    Json(req): Json<CreateInviteRequest>,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers, q.token.as_deref()) {
        return resp;
    }
    let Some(ref hive) = state.hive else {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "ok": false, "error": "Hive Mesh is not active" })),
        )
            .into_response();
    };
    let role = match hive_auth::NodeRole::parse(&req.role) {
        Ok(r) => r,
        Err(err) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({ "ok": false, "error": err.to_string() })),
            )
                .into_response();
        }
    };
    let Some(auth_arc) = hive.mesh_shared.admin_authority() else {
        return (
            StatusCode::FORBIDDEN,
            Json(serde_json::json!({
                "ok": false,
                "error": "This host is not an active cluster admin (run on any admin node)"
            })),
        )
            .into_response();
    };
    if hive.mesh_shared.pq_config().is_none() {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "ok": false, "error": "PQ identity not initialized" })),
        )
            .into_response();
    }
    let topo = hive.mesh_shared.topology_snapshot();
    let seed_addr = topo
        .advertise
        .strip_prefix("anixh://")
        .unwrap_or(&topo.advertise)
        .to_owned();
    let shareable_relay = topo
        .relay_url
        .as_deref()
        .filter(|u| {
            let low = u.to_ascii_lowercase();
            !low.contains("127.0.0.1") && !low.contains("localhost") && !low.contains("[::1]")
        })
        .map(ToOwned::to_owned);
    let tags: Vec<String> = req
        .tags
        .into_iter()
        .map(|t| t.trim().to_owned())
        .filter(|t| !t.is_empty())
        .collect();
    let ttl_secs = req.ttl_secs.clamp(60, 7 * 24 * 3600);
    let uses = req.uses.clamp(1, 100);
    let store = hive
        .mesh_shared
        .identity_store()
        .unwrap_or_else(hive_auth::IdentityStore::default_store);

    let result = {
        let Ok(mut auth) = auth_arc.lock() else {
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        };
        auth.issue_ticket(
            seed_addr.clone(),
            shareable_relay.clone(),
            role,
            tags.clone(),
            ttl_secs,
            uses,
        )
        .and_then(|t| {
            store.save_admin_authority(&auth)?;
            let encoded = hive_auth::encode_enrollment_ticket(&t)?;
            Ok((t, encoded))
        })
    };

    match result {
        Ok((ticket, encoded)) => Json(serde_json::json!({
            "ok": true,
            "ticket": encoded,
            "join_cmd": format!("anix-agent hive join {encoded}"),
            "role": role.as_str(),
            "tags": tags,
            "uses": uses,
            "expires_at": ticket.payload.expires_at,
            "seed_addr": seed_addr,
            "relay_url": shareable_relay,
        }))
        .into_response(),
        Err(err) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({ "ok": false, "error": err.to_string() })),
        )
            .into_response(),
    }
}

async fn api_hive_certs(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<TokenQuery>,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers, q.token.as_deref()) {
        return resp;
    }
    let Some(ref hive) = state.hive else {
        return Json(serde_json::json!({ "ok": true, "enrolled": false })).into_response();
    };
    let Some(pq_cfg) = hive.mesh_shared.pq_config() else {
        return Json(serde_json::json!({ "ok": true, "enrolled": false })).into_response();
    };
    let ring = pq_cfg.verifier.current_ring();
    let crl = pq_cfg.verifier.current_crl();
    let local_cert = &pq_cfg.cert.payload;
    let local_fp = pq_cfg
        .cert
        .key_fingerprint()
        .map(|fp| hive_auth::short_fp(&fp))
        .unwrap_or_default();

    let mut is_ca = false;
    let mut issued = Vec::new();
    if let Some(auth_arc) = hive.mesh_shared.admin_authority()
        && let Ok(auth) = auth_arc.lock()
    {
        is_ca = auth.is_active_admin();
        for rec in auth.issued_certs() {
            let revoked = rec.revoked
                || crl.payload.revoked_serials.contains(&rec.serial)
                || crl
                    .payload
                    .revoked_nodes
                    .iter()
                    .any(|n| n.eq_ignore_ascii_case(&rec.node_id));
            issued.push(serde_json::json!({
                "serial": rec.serial,
                "node_id": rec.node_id,
                "role": rec.role.as_str(),
                "tags": rec.tags,
                "key_fp": hive_auth::short_fp(&rec.key_fp),
                "issued_at": rec.issued_at,
                "revoked": revoked,
            }));
        }
    }
    let admins: Vec<_> = ring
        .payload
        .admins
        .iter()
        .map(|a| {
            serde_json::json!({
                "node_id": a.node_id,
                "key_fp": hive_auth::short_fp(&a.key_fp),
                "added_at": a.added_at,
            })
        })
        .collect();

    Json(serde_json::json!({
        "ok": true,
        "enrolled": true,
        "is_ca": is_ca,
        "cluster_id": ring.payload.cluster_id,
        "cluster_fp": hive_auth::short_fp(&ring.payload.cluster_fp),
        "ring_epoch": ring.payload.epoch,
        "admins": admins,
        "crl_rev": crl.payload.rev,
        "revoked_nodes": crl.payload.revoked_nodes,
        "local_cert": {
            "node_id": local_cert.node_id,
            "role": local_cert.role.as_str(),
            "serial": local_cert.serial,
            "tags": local_cert.tags,
            "key_fp": local_fp,
        },
        "issued": issued,
    }))
    .into_response()
}

#[derive(Debug, Deserialize)]
struct RevokeNodeRequest {
    node_id: String,
}

async fn api_hive_revoke(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<TokenQuery>,
    Json(req): Json<RevokeNodeRequest>,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers, q.token.as_deref()) {
        return resp;
    }
    let Some(ref hive) = state.hive else {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "ok": false, "error": "Hive Mesh is not active" })),
        )
            .into_response();
    };
    let node_id = req.node_id.trim().to_owned();
    if node_id.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "ok": false, "error": "node_id is required" })),
        )
            .into_response();
    }
    let Some(auth_arc) = hive.mesh_shared.admin_authority() else {
        return (
            StatusCode::FORBIDDEN,
            Json(serde_json::json!({
                "ok": false,
                "error": "This host is not an active cluster admin"
            })),
        )
            .into_response();
    };
    let Some(pq_cfg) = hive.mesh_shared.pq_config() else {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "ok": false, "error": "PQ identity not initialized" })),
        )
            .into_response();
    };
    let store = hive
        .mesh_shared
        .identity_store()
        .unwrap_or_else(hive_auth::IdentityStore::default_store);
    let outcome = {
        let Ok(mut auth) = auth_arc.lock() else {
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        };
        match auth.revoke_node(&node_id).and_then(|o| {
            store.save_admin_authority(&auth)?;
            Ok(o)
        }) {
            Ok(o) => o,
            Err(err) => {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(serde_json::json!({ "ok": false, "error": err.to_string() })),
                )
                    .into_response();
            }
        }
    };
    let ring_updates: Vec<_> = outcome.new_ring.iter().cloned().collect();
    if let Some(relay) = hive.mesh_shared.relay_client() {
        relay.broadcast_trust_sync(&ring_updates, Some(&outcome.crl), None);
    }
    let peers = hive.mesh_shared.topology_snapshot().peers;
    let pq_pool = hive.mesh_shared.pq_pool();
    let crl_push = outcome.crl.clone();
    let ring_push = ring_updates;
    let target_revoked = node_id.clone();
    let pushed = tokio::task::spawn_blocking(move || {
        let mut ok_peers = Vec::new();
        for peer in &peers {
            if !peer.id.eq_ignore_ascii_case(&target_revoked)
                && peer.endpoint.starts_with("anixh://")
            {
                if !ring_push.is_empty() {
                    let _ = anix_hive::mesh_http::push_trust_to_peer(
                        &peer.endpoint,
                        &pq_cfg,
                        Some(&pq_pool),
                        &ring_push,
                    );
                }
                if anix_hive::mesh_http::push_crl_to_peer(
                    &peer.endpoint,
                    &pq_cfg,
                    Some(&pq_pool),
                    &crl_push,
                )
                .is_ok()
                {
                    ok_peers.push(peer.id.clone());
                }
            }
        }
        ok_peers
    })
    .await
    .unwrap_or_default();

    Json(serde_json::json!({
        "ok": true,
        "node_id": node_id,
        "ring_epoch": outcome.new_ring.as_ref().map(|r| r.payload.epoch),
        "crl_rev": outcome.crl.payload.rev,
        "pushed_peers": pushed,
    }))
    .into_response()
}

#[derive(Debug, Deserialize)]
struct ApplyPolicyRequest {
    rules: Vec<hive_auth::AclRule>,
}

async fn api_hive_apply_policy(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<TokenQuery>,
    Json(req): Json<ApplyPolicyRequest>,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers, q.token.as_deref()) {
        return resp;
    }
    let Some(ref hive) = state.hive else {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "ok": false, "error": "Hive Mesh is not active" })),
        )
            .into_response();
    };
    let Some(auth_arc) = hive.mesh_shared.admin_authority() else {
        return (
            StatusCode::FORBIDDEN,
            Json(serde_json::json!({
                "ok": false,
                "error": "This host is not an active cluster admin (run on any admin node)"
            })),
        )
            .into_response();
    };
    let Some(pq_cfg) = hive.mesh_shared.pq_config() else {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "ok": false, "error": "PQ identity not initialized" })),
        )
            .into_response();
    };
    let store = hive
        .mesh_shared
        .identity_store()
        .unwrap_or_else(hive_auth::IdentityStore::default_store);

    let policy = {
        let Ok(mut auth) = auth_arc.lock() else {
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        };
        match auth.sign_policy(req.rules.clone()).and_then(|p| {
            store.save_admin_authority(&auth)?;
            Ok(p)
        }) {
            Ok(p) => p,
            Err(err) => {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(serde_json::json!({ "ok": false, "error": err.to_string() })),
                )
                    .into_response();
            }
        }
    };
    if let Some(relay) = hive.mesh_shared.relay_client() {
        relay.broadcast_trust_sync(&[], None, Some(&policy));
    }
    // Clear any stale duplicate local rules so SignedPolicy is the single source of truth.
    hive.mesh_shared.set_acl_rules(Vec::new());
    hive.mesh_shared.refresh_effective_acl();

    // Persist updated `[[acl]]` to local `hive.toml` if present so CLI & WebUI stay in sync.
    let cfg_path = anix_hive::resolve_default_config_path();
    if cfg_path.is_file()
        && let Ok(mut cfg) = anix_hive::HiveStackConfig::load(&cfg_path)
    {
        cfg.acl = req.rules;
        let _ = cfg.save(&cfg_path);
    }

    let peers = hive.mesh_shared.topology_snapshot().peers;
    let pq_pool = hive.mesh_shared.pq_pool();
    let pol_push = policy.clone();
    let (pushed, failed) = tokio::task::spawn_blocking(move || {
        let mut ok_peers = Vec::new();
        let mut err_peers = Vec::new();
        for peer in &peers {
            if peer.endpoint.starts_with("anixh://") {
                match anix_hive::mesh_http::push_policy_to_peer(
                    &peer.endpoint,
                    &pq_cfg,
                    Some(&pq_pool),
                    &pol_push,
                ) {
                    Ok(()) => ok_peers.push(peer.id.clone()),
                    Err(e) => err_peers.push(format!("{}: {e}", peer.id)),
                }
            }
        }
        (ok_peers, err_peers)
    })
    .await
    .unwrap_or_default();

    Json(serde_json::json!({
        "ok": true,
        "policy_rev": policy.payload.rev,
        "rules": policy.payload.rules,
        "pushed_peers": pushed,
        "failed_peers": failed,
    }))
    .into_response()
}

#[derive(Debug, Deserialize)]
struct HiveExecRequest {
    target: String,
    cmd: String,
    #[serde(default)]
    cwd: Option<String>,
    #[serde(default = "default_exec_timeout")]
    timeout_sec: u64,
    #[serde(default)]
    shell: Option<String>,
}

fn default_exec_timeout() -> u64 {
    60
}

async fn api_hive_exec(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<TokenQuery>,
    Json(req): Json<HiveExecRequest>,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers, q.token.as_deref()) {
        return resp;
    }
    let Some(ref hive) = state.hive else {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "ok": false, "error": "Hive Mesh is not active" })),
        )
            .into_response();
    };
    let peer_id = req
        .target
        .trim()
        .strip_prefix("peer://")
        .or_else(|| req.target.trim().strip_prefix("cap://exec."))
        .unwrap_or(req.target.trim())
        .to_ascii_lowercase();
    if peer_id.is_empty() || req.cmd.trim().is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "ok": false, "error": "target and cmd are required" })),
        )
            .into_response();
    }
    let timeout_sec = req.timeout_sec.clamp(1, 300);
    let payload = serde_json::json!({
        "cmd": req.cmd,
        "cwd": req.cwd,
        "timeout_sec": timeout_sec,
        "shell": req.shell,
    })
    .to_string();
    let gateway = hive.gateway_inbox.clone();
    let wakeup = Arc::clone(&hive.mesh_shared.wakeup);
    let cap_uri = format!("cap://exec.{peer_id}");
    let wait_sec = timeout_sec.saturating_add(15);

    match tokio::task::spawn_blocking(move || {
        anix_hive::cli::send_via_gateway_with_wakeup(
            &gateway,
            &cap_uri,
            &payload,
            true,
            wait_sec,
            Some("anix-web"),
            Some(wakeup.as_ref()),
        )
    })
    .await
    {
        Ok(Ok((code, body))) => {
            if let Ok(parsed) = serde_json::from_str::<serde_json::Value>(&body) {
                Json(parsed).into_response()
            } else {
                Json(serde_json::json!({
                    "ok": code == 0,
                    "node_id": peer_id,
                    "exit_code": code,
                    "stdout": if code == 0 { body.clone() } else { String::new() },
                    "stderr": if code != 0 { body } else { String::new() },
                    "timed_out": false,
                    "duration_ms": 0,
                }))
                .into_response()
            }
        }
        Ok(Err(err)) => (
            StatusCode::BAD_GATEWAY,
            Json(serde_json::json!({ "ok": false, "error": err })),
        )
            .into_response(),
        Err(err) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({ "ok": false, "error": err.to_string() })),
        )
            .into_response(),
    }
}

struct DropCancelGuard(Arc<AtomicBool>);

impl Drop for DropCancelGuard {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

async fn api_hive_stream(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<MeshQuery>,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers, q.token.as_deref()) {
        return resp;
    }
    let Some(ref hive) = state.hive else {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({
                "ok": false,
                "error": "Hive Mesh is not active on this host"
            })),
        )
            .into_response();
    };

    let shared = Arc::clone(&hive.mesh_shared);
    let entry = q.entry;
    let (tx, rx) = tokio::sync::mpsc::channel::<String>(16);
    let cancel = Arc::new(AtomicBool::new(false));
    let cancel_bg = Arc::clone(&cancel);

    tokio::spawn(async move {
        let mut local_rx = shared.sse_tx.subscribe();
        let (remote_tx, mut remote_rx) = tokio::sync::mpsc::unbounded_channel::<()>();
        let mut watched_addrs: BTreeSet<String> = BTreeSet::new();
        let local_adv_norm = anix_hive::normalize_host_port(&shared.advertise()).ok();

        let spawn_remote_watchers =
            |view: &anix_hive::GlobalMeshView,
             watched: &mut BTreeSet<String>,
             rtx: &tokio::sync::mpsc::UnboundedSender<()>,
             tok: Option<String>,
             pq_cfg: Option<Arc<hive_auth::PqServerConfig>>,
             stop_flag: &Arc<AtomicBool>| {
                for node in &view.nodes {
                    if node.kind != "gateway" || node.is_local {
                        continue;
                    }
                    let Some(ref adv) = node.advertise else {
                        continue;
                    };
                    let Ok(addr) = anix_hive::normalize_host_port(adv) else {
                        continue;
                    };
                    if local_adv_norm.as_deref() == Some(addr.as_str()) {
                        continue;
                    }
                    if !watched.insert(addr.clone()) {
                        continue;
                    }
                    let rtx = rtx.clone();
                    let tok = tok.clone();
                    let pq_cfg = pq_cfg.clone();
                    let stop_flag = Arc::clone(stop_flag);
                    std::thread::spawn(move || {
                        let mut connected_once = false;
                        while !stop_flag.load(Ordering::Relaxed) {
                            let mut skip_first = !connected_once;
                            let res = anix_hive::subscribe_upstream_sse_pq(
                                &addr,
                                tok.as_deref(),
                                pq_cfg.as_deref(),
                                || {
                                    if stop_flag.load(Ordering::Relaxed) {
                                        return false;
                                    }
                                    connected_once = true;
                                    if skip_first {
                                        skip_first = false;
                                        return true;
                                    }
                                    rtx.send(()).is_ok()
                                },
                            );
                            if stop_flag.load(Ordering::Relaxed) {
                                break;
                            }
                            let _ = rtx.send(());
                            let wait = if res.is_ok() {
                                Duration::from_secs(1)
                            } else {
                                Duration::from_secs(4)
                            };
                            std::thread::sleep(wait);
                        }
                    });
                }
            };

        let mut last_payload = String::new();
        let mut heartbeat = tokio::time::interval(Duration::from_secs(15));
        heartbeat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let _ = heartbeat.tick().await;

        let mut first = true;
        while !cancel_bg.load(Ordering::Relaxed) {
            if !first {
                tokio::select! {
                    _ = tx.closed() => break,
                    res = local_rx.recv() => {
                        if matches!(res, Err(tokio::sync::broadcast::error::RecvError::Closed)) {
                            break;
                        }
                        tokio::time::sleep(Duration::from_millis(80)).await;
                        while local_rx.try_recv().is_ok() {}
                        while remote_rx.try_recv().is_ok() {}
                    }
                    maybe = remote_rx.recv() => {
                        if maybe.is_none() {
                            break;
                        }
                        tokio::time::sleep(Duration::from_millis(120)).await;
                        while local_rx.try_recv().is_ok() {}
                        while remote_rx.try_recv().is_ok() {}
                    }
                    _ = heartbeat.tick() => {}
                }
            }
            first = false;
            if cancel_bg.load(Ordering::Relaxed) {
                break;
            }
            let s = Arc::clone(&shared);
            let e = entry.clone();
            let Ok(view) = tokio::task::spawn_blocking(move || {
                anix_hive::crawl_mesh_from_shared(&s, e.as_deref())
            })
            .await
            else {
                continue;
            };
            spawn_remote_watchers(
                &view,
                &mut watched_addrs,
                &remote_tx,
                shared.token(),
                shared.pq_config(),
                &cancel_bg,
            );
            if let Ok(json) = serde_json::to_string(&view)
                && json != last_payload
            {
                last_payload = json.clone();
                if tx.send(json).await.is_err() {
                    break;
                }
            }
        }
    });

    let guard = DropCancelGuard(cancel);
    let sse_stream = stream::unfold((rx, guard), |(mut rx, guard)| async move {
        rx.recv().await.map(|data| {
            (
                Ok::<SseEvent, Infallible>(SseEvent::default().data(data)),
                (rx, guard),
            )
        })
    });

    Sse::new(sse_stream)
        .keep_alive(KeepAlive::new().interval(Duration::from_secs(15)))
        .into_response()
}

fn is_hop_by_hop_hdr(name: &HeaderName) -> bool {
    anix_hive::is_hop_by_hop_header(name)
}

fn query_token_str(query: Option<&str>) -> Option<&str> {
    let q = query?;
    for pair in q.split('&') {
        if let Some((k, v)) = pair.split_once('=')
            && k == "token"
        {
            return Some(v);
        }
    }
    None
}

const DIRECT_POOL_IDLE_TTL: Duration = Duration::from_secs(50);
const DIRECT_POOL_MAX_PER_ADDR: usize = 4;

type DirectHttpSender = hyper::client::conn::http1::SendRequest<Body>;
type DirectHttpIdleMap = HashMap<String, Vec<(Instant, DirectHttpSender)>>;

struct DirectHttpPool {
    idle: StdMutex<DirectHttpIdleMap>,
}

impl DirectHttpPool {
    fn new() -> Self {
        Self {
            idle: StdMutex::new(HashMap::new()),
        }
    }

    async fn checkout(&self, key: &str) -> Option<hyper::client::conn::http1::SendRequest<Body>> {
        let now = Instant::now();
        loop {
            let candidate = {
                let mut map = self.idle.lock().ok()?;
                let list = map.get_mut(key)?;
                list.retain(|(ts, s)| {
                    now.saturating_duration_since(*ts) < DIRECT_POOL_IDLE_TTL && !s.is_closed()
                });
                let popped = list.pop().map(|(_, s)| s);
                if list.is_empty() {
                    map.remove(key);
                }
                popped
            };
            let mut sender = candidate?;
            if sender.ready().await.is_ok() && !sender.is_closed() {
                return Some(sender);
            }
        }
    }

    fn checkin(&self, key: String, sender: hyper::client::conn::http1::SendRequest<Body>) {
        if sender.is_closed() {
            return;
        }
        if let Ok(mut map) = self.idle.lock() {
            let now = Instant::now();
            let list = map.entry(key).or_default();
            list.retain(|(ts, s)| {
                now.saturating_duration_since(*ts) < DIRECT_POOL_IDLE_TTL && !s.is_closed()
            });
            if list.len() < DIRECT_POOL_MAX_PER_ADDR {
                list.push((now, sender));
            }
        }
    }
}

fn direct_http_pool() -> &'static Arc<DirectHttpPool> {
    static POOL: OnceLock<Arc<DirectHttpPool>> = OnceLock::new();
    POOL.get_or_init(|| Arc::new(DirectHttpPool::new()))
}

struct PooledIncomingBody {
    inner: hyper::body::Incoming,
    pool: Arc<DirectHttpPool>,
    key: String,
    sender: Option<hyper::client::conn::http1::SendRequest<Body>>,
    eof: bool,
}

impl PooledIncomingBody {
    fn maybe_return(&mut self) {
        if self.eof
            && let Some(sender) = self.sender.take()
        {
            self.pool.checkin(self.key.clone(), sender);
        }
    }
}

impl Drop for PooledIncomingBody {
    fn drop(&mut self) {
        self.maybe_return();
    }
}

impl hyper::body::Body for PooledIncomingBody {
    type Data = Bytes;
    type Error = hyper::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<hyper::body::Frame<Self::Data>, Self::Error>>> {
        let res = Pin::new(&mut self.inner).poll_frame(cx);
        match &res {
            Poll::Ready(None) => {
                self.eof = true;
                self.maybe_return();
            }
            Poll::Ready(Some(Ok(_))) if self.inner.is_end_stream() => {
                self.eof = true;
                self.maybe_return();
            }
            Poll::Ready(Some(Err(_))) => {
                self.sender = None;
            }
            _ => {}
        }
        res
    }

    fn is_end_stream(&self) -> bool {
        self.inner.is_end_stream()
    }

    fn size_hint(&self) -> hyper::body::SizeHint {
        self.inner.size_hint()
    }
}

async fn connect_direct_http_sender(
    node_id: &str,
    addr: &str,
    connect_timeout: Duration,
    pq_cfg: Option<Arc<hive_auth::PqServerConfig>>,
) -> Result<hyper::client::conn::http1::SendRequest<Body>, (StatusCode, String)> {
    match tokio::time::timeout(connect_timeout, tokio::net::TcpStream::connect(addr)).await {
        Ok(Ok(tcp)) => {
            let _ = tcp.set_nodelay(true);
            if let Some(pq_cfg) = pq_cfg {
                match tokio::time::timeout(Duration::from_secs(8), connect_pq_async(tcp, &pq_cfg))
                    .await
                {
                    Ok(Ok(pq_stream)) => {
                        let io = hyper_util::rt::TokioIo::new(pq_stream);
                        match hyper::client::conn::http1::handshake(io).await {
                            Ok((s, conn)) => {
                                tokio::spawn(async move {
                                    let _ = conn.await;
                                });
                                Ok(s)
                            }
                            Err(err) => Err((
                                StatusCode::BAD_GATEWAY,
                                format!("HTTP handshake with node `{node_id}` failed: {err}"),
                            )),
                        }
                    }
                    Ok(Err(err)) => Err((
                        StatusCode::BAD_GATEWAY,
                        format!("APQT/1 PQ handshake with node `{node_id}` failed: {err}"),
                    )),
                    Err(_) => Err((
                        StatusCode::GATEWAY_TIMEOUT,
                        format!("APQT/1 PQ handshake with node `{node_id}` timed out"),
                    )),
                }
            } else {
                let io = hyper_util::rt::TokioIo::new(tcp);
                match hyper::client::conn::http1::handshake(io).await {
                    Ok((s, conn)) => {
                        tokio::spawn(async move {
                            let _ = conn.await;
                        });
                        Ok(s)
                    }
                    Err(err) => Err((
                        StatusCode::BAD_GATEWAY,
                        format!("handshake with node `{node_id}` failed: {err}"),
                    )),
                }
            }
        }
        Ok(Err(err)) => Err((
            StatusCode::BAD_GATEWAY,
            format!("cannot connect to node `{node_id}` ({addr}): {err}"),
        )),
        Err(_) => Err((
            StatusCode::GATEWAY_TIMEOUT,
            format!("timed out connecting to node `{node_id}` ({addr})"),
        )),
    }
}

fn build_proxy_upstream_request(
    method: &hyper::Method,
    upstream_uri: &Uri,
    src_headers: &HeaderMap,
    addr: &str,
    token: Option<&str>,
    body: Body,
) -> Option<hyper::Request<Body>> {
    let mut out_req = hyper::Request::builder()
        .method(method.clone())
        .uri(upstream_uri.clone());
    if let Some(hdrs) = out_req.headers_mut() {
        for (name, val) in src_headers {
            if !is_hop_by_hop_hdr(name)
                && name != header::HOST
                && name != header::AUTHORIZATION
                && name.as_str() != "x-hive-token"
            {
                hdrs.append(name.clone(), val.clone());
            }
        }
        if let Ok(hv) = HeaderValue::from_str(addr) {
            hdrs.insert(header::HOST, hv);
        }
        if let Some(tok) = token {
            if let Ok(hv) = HeaderValue::from_str(tok) {
                hdrs.insert(HeaderName::from_static("x-hive-token"), hv);
            }
            if let Ok(hv) = HeaderValue::from_str(&format!("Bearer {tok}")) {
                hdrs.insert(header::AUTHORIZATION, hv);
            }
        }
        hdrs.insert(header::CONNECTION, HeaderValue::from_static("keep-alive"));
    }
    out_req.body(body).ok()
}

async fn api_node_http_proxy(
    State(state): State<AppState>,
    Path((node_id, rest)): Path<(String, String)>,
    req: Request,
) -> Response {
    if let Err(resp) = check_auth(&state, req.headers(), query_token_str(req.uri().query())) {
        return resp;
    }
    let Some(ref hive) = state.hive else {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({
                "ok": false,
                "error": "Hive Mesh is not enabled on this host"
            })),
        )
            .into_response();
    };

    let shared = Arc::clone(&hive.mesh_shared);
    let target_node = node_id.clone();
    let direct_addr = tokio::task::spawn_blocking(move || {
        anix_hive::resolve_node_http_addr(&shared, &target_node)
    })
    .await
    .ok()
    .flatten();
    let relay_fallback = hive
        .mesh_shared
        .relay_client()
        .filter(|r| r.has_peer(&node_id));

    if direct_addr.is_none() && relay_fallback.is_none() {
        return (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({
                "ok": false,
                "error": format!("remote node `{node_id}` not found or unreachable in Hive mesh")
            })),
        )
            .into_response();
    }

    let (parts, body) = req.into_parts();
    let clean_rest = rest.trim_start_matches('/');
    let query_str = parts.uri.query().map(ToOwned::to_owned);

    // 1. Try direct TCP (+ APQT/1) with HTTP/1.1 keep-alive pooling when a direct address is known;
    //    fall back cleanly to Relay on connect/handshake failure so mixed Tailscale/NAT topologies never stall.
    let mut direct_err: Option<(StatusCode, String)> = None;
    if let Some(ref addr) = direct_addr {
        let path_and_query = match query_str.as_deref() {
            Some(q) if !q.is_empty() => format!("/v1/workbench/{clean_rest}?{q}"),
            _ => format!("/v1/workbench/{clean_rest}"),
        };
        let Ok(upstream_uri) = path_and_query.parse::<Uri>() else {
            return (StatusCode::BAD_REQUEST, "invalid proxy path").into_response();
        };
        let connect_timeout = if relay_fallback.is_some() {
            Duration::from_secs(3)
        } else {
            Duration::from_secs(6)
        };
        let pq_cfg = hive.mesh_shared.pq_config();
        let hive_token = hive.mesh_shared.token();
        let pool = direct_http_pool();
        let pool_key = format!("{}|{}", addr, if pq_cfg.is_some() { "pq" } else { "plain" });
        let is_idempotent_empty =
            parts.method == hyper::Method::GET || parts.method == hyper::Method::HEAD;

        let pooled_sender = pool.checkout(&pool_key).await;
        let used_pooled = pooled_sender.is_some();
        let sender_res = match pooled_sender {
            Some(s) => Ok(s),
            None => {
                connect_direct_http_sender(&node_id, addr, connect_timeout, pq_cfg.clone()).await
            }
        };

        match sender_res {
            Ok(mut sender) => {
                let Some(out_req) = build_proxy_upstream_request(
                    &parts.method,
                    &upstream_uri,
                    &parts.headers,
                    addr,
                    hive_token.as_deref(),
                    body,
                ) else {
                    return (StatusCode::INTERNAL_SERVER_ERROR, "proxy build failed")
                        .into_response();
                };
                let first_resp = sender.send_request(out_req).await;
                let (active_sender, upstream_resp) = match first_resp {
                    Ok(r) => (sender, Ok(r)),
                    Err(_err) if used_pooled && is_idempotent_empty => {
                        // Pooled keep-alive connection was closed remotely; retry once on a fresh socket.
                        match connect_direct_http_sender(
                            &node_id,
                            addr,
                            connect_timeout,
                            pq_cfg.clone(),
                        )
                        .await
                        {
                            Ok(mut fresh) => {
                                let Some(retry_req) = build_proxy_upstream_request(
                                    &parts.method,
                                    &upstream_uri,
                                    &parts.headers,
                                    addr,
                                    hive_token.as_deref(),
                                    Body::empty(),
                                ) else {
                                    return (
                                        StatusCode::INTERNAL_SERVER_ERROR,
                                        "proxy build failed",
                                    )
                                        .into_response();
                                };
                                let retry_res = fresh.send_request(retry_req).await;
                                (fresh, retry_res)
                            }
                            Err(e) => {
                                if let Some(relay) = relay_fallback {
                                    // Body was empty for GET/HEAD; fall back to relay directly.
                                    return relay_http_fallback(
                                        relay,
                                        &node_id,
                                        &parts,
                                        clean_rest,
                                        query_str.as_deref(),
                                        Vec::new(),
                                    )
                                    .await;
                                }
                                return e.into_response();
                            }
                        }
                    }
                    Err(err) => (sender, Err(err)),
                };
                match upstream_resp {
                    Ok(r) => {
                        let (mut resp_parts, resp_body) = r.into_parts();
                        let server_wants_close = resp_parts
                            .headers
                            .get(header::CONNECTION)
                            .and_then(|v| v.to_str().ok())
                            .is_some_and(|v| v.to_ascii_lowercase().contains("close"));
                        resp_parts
                            .headers
                            .retain(|name, _| !is_hop_by_hop_hdr(name));
                        if server_wants_close || active_sender.is_closed() {
                            return Response::from_parts(resp_parts, Body::new(resp_body));
                        }
                        if resp_body.is_end_stream() {
                            pool.checkin(pool_key, active_sender);
                            return Response::from_parts(resp_parts, Body::new(resp_body));
                        }
                        let wrapped = PooledIncomingBody {
                            inner: resp_body,
                            pool: Arc::clone(pool),
                            key: pool_key,
                            sender: Some(active_sender),
                            eof: false,
                        };
                        return Response::from_parts(resp_parts, Body::new(wrapped));
                    }
                    Err(err) => {
                        drop(active_sender);
                        return (
                            StatusCode::BAD_GATEWAY,
                            format!("remote node `{node_id}` request failed: {err}"),
                        )
                            .into_response();
                    }
                }
            }
            Err(e) => direct_err = Some(e),
        }
    }

    // 2. Blind-E2E Relay Tunnel fallback (handles one-way NAT nodes with zero inbound ports).
    if let Some(relay) = relay_fallback {
        let body_bytes = match axum::body::to_bytes(body, 26 * 1024 * 1024).await {
            Ok(b) => b.to_vec(),
            Err(err) => {
                return (
                    StatusCode::PAYLOAD_TOO_LARGE,
                    format!("request body too large for relay tunnel: {err}"),
                )
                    .into_response();
            }
        };
        return relay_http_fallback(
            relay,
            &node_id,
            &parts,
            clean_rest,
            query_str.as_deref(),
            body_bytes,
        )
        .await;
    }

    match direct_err {
        Some((code, msg)) => (code, msg).into_response(),
        None => (
            StatusCode::NOT_FOUND,
            format!("remote node `{node_id}` not found in Hive mesh"),
        )
            .into_response(),
    }
}

async fn relay_http_fallback(
    relay: anix_hive::RelayClientHandle,
    node_id: &str,
    parts: &axum::http::request::Parts,
    clean_rest: &str,
    query_str: Option<&str>,
    body_bytes: Vec<u8>,
) -> Response {
    let fwd_headers: Vec<(String, String)> = parts
        .headers
        .iter()
        .filter(|(name, _)| {
            !is_hop_by_hop_hdr(name)
                && *name != header::HOST
                && *name != header::AUTHORIZATION
                && name.as_str() != "x-hive-token"
        })
        .filter_map(|(k, v)| {
            v.to_str()
                .ok()
                .map(|vs| (k.as_str().to_owned(), vs.to_owned()))
        })
        .collect();
    let path_and_query = match query_str {
        Some(q) if !q.is_empty() => format!("/{clean_rest}?{q}"),
        _ => format!("/{clean_rest}"),
    };
    match relay
        .tunnel_http(
            node_id,
            parts.method.as_str().to_owned(),
            path_and_query,
            fwd_headers,
            body_bytes,
            Duration::from_secs(30),
        )
        .await
    {
        Ok(resp) => {
            let status = StatusCode::from_u16(resp.status).unwrap_or(StatusCode::BAD_GATEWAY);
            let mut builder = Response::builder().status(status);
            if let Some(hdrs) = builder.headers_mut() {
                for (k, v) in resp.headers {
                    if let (Ok(hn), Ok(hv)) = (
                        HeaderName::from_bytes(k.as_bytes()),
                        HeaderValue::from_str(&v),
                    ) && !is_hop_by_hop_hdr(&hn)
                    {
                        hdrs.append(hn, hv);
                    }
                }
            }
            builder.body(Body::from(resp.body)).unwrap_or_else(|_| {
                (StatusCode::BAD_GATEWAY, "relay response build failed").into_response()
            })
        }
        Err(err) => (
            StatusCode::BAD_GATEWAY,
            Json(serde_json::json!({
                "ok": false,
                "error": format!("relay tunnel to `{node_id}` failed: {err}")
            })),
        )
            .into_response(),
    }
}

async fn ws_node_proxy_handler(
    State(state): State<AppState>,
    Path(node_id): Path<String>,
    headers: HeaderMap,
    uri: Uri,
    ws: WebSocketUpgrade,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers, query_token_str(uri.query())) {
        return resp;
    }
    let Some(ref hive) = state.hive else {
        return (
            StatusCode::BAD_REQUEST,
            "Hive Mesh is not enabled on this host",
        )
            .into_response();
    };
    let shared = Arc::clone(&hive.mesh_shared);
    let target_node = node_id.clone();
    let direct_addr = tokio::task::spawn_blocking(move || {
        anix_hive::resolve_node_http_addr(&shared, &target_node)
    })
    .await
    .ok()
    .flatten();
    let relay_fallback = hive
        .mesh_shared
        .relay_client()
        .filter(|r| r.has_peer(&node_id));

    if direct_addr.is_none() && relay_fallback.is_none() {
        return (
            StatusCode::NOT_FOUND,
            format!("remote node `{node_id}` not found in Hive mesh"),
        )
            .into_response();
    }
    let hive_token = hive.mesh_shared.token();
    let pq_cfg = hive.mesh_shared.pq_config();
    let client_gz = uri
        .query()
        .is_some_and(|q| q.split('&').any(|pair| pair == "gz=1" || pair == "gz=true"));
    let forward_query = uri
        .query()
        .map(|q| {
            q.split('&')
                .filter(|pair| !pair.starts_with("token="))
                .collect::<Vec<_>>()
                .join("&")
        })
        .filter(|q| !q.is_empty());
    ws.on_upgrade(move |client_ws| {
        bridge_remote_node_ws(
            client_ws,
            node_id,
            direct_addr,
            forward_query,
            client_gz,
            hive_token,
            pq_cfg,
            relay_fallback,
        )
    })
}

#[allow(clippy::too_many_arguments)]
async fn bridge_remote_node_ws(
    client_ws: WebSocket,
    node_id: String,
    direct_addr: Option<String>,
    forward_query: Option<String>,
    client_gz: bool,
    hive_token: Option<String>,
    pq_cfg: Option<Arc<hive_auth::PqServerConfig>>,
    relay_fallback: Option<anix_hive::RelayClientHandle>,
) {
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;

    if let Some(addr) = direct_addr {
        let ws_url = match forward_query.as_deref() {
            Some(q) => format!("ws://{addr}/v1/workbench/ws?{q}"),
            None => format!("ws://{addr}/v1/workbench/ws"),
        };
        if let Ok(mut req) = ws_url.into_client_request() {
            if pq_cfg.is_none()
                && let Some(ref tok) = hive_token
            {
                if let Ok(hv) = HeaderValue::from_str(tok) {
                    req.headers_mut()
                        .insert(HeaderName::from_static("x-hive-token"), hv);
                }
                if let Ok(hv) = HeaderValue::from_str(&format!("Bearer {tok}")) {
                    req.headers_mut().insert(header::AUTHORIZATION, hv);
                }
            }
            let connect_timeout = if relay_fallback.is_some() {
                Duration::from_secs(3)
            } else {
                Duration::from_secs(8)
            };
            if let Some(ref cfg) = pq_cfg {
                if let Ok(Ok(tcp)) =
                    tokio::time::timeout(connect_timeout, tokio::net::TcpStream::connect(&addr))
                        .await
                {
                    let _ = tcp.set_nodelay(true);
                    if let Ok(Ok(pq_stream)) =
                        tokio::time::timeout(Duration::from_secs(8), connect_pq_async(tcp, cfg))
                            .await
                        && let Ok((upstream_ws, _)) =
                            tokio_tungstenite::client_async(req, pq_stream).await
                    {
                        pump_remote_ws(client_ws, upstream_ws, client_gz).await;
                        return;
                    }
                }
            } else if let Ok(Ok((upstream_ws, _))) =
                tokio::time::timeout(connect_timeout, tokio_tungstenite::connect_async(req)).await
            {
                pump_remote_ws(client_ws, upstream_ws, client_gz).await;
                return;
            }
        }
    }

    if let Some(relay) = relay_fallback {
        // Relay WS tunnel carries UTF-8 text frames; strip `gz=` upstream so remote emits text,
        // and gzip large frames here before sending over public internet to the browser.
        let query = forward_query
            .as_deref()
            .map(|q| {
                q.split('&')
                    .filter(|pair| !pair.starts_with("gz="))
                    .collect::<Vec<_>>()
                    .join("&")
            })
            .unwrap_or_default();
        if let Ok(mut tunnel) = relay
            .open_ws_tunnel(&node_id, query, Duration::from_secs(12))
            .await
        {
            let (mut client_tx, mut client_rx) = client_ws.split();
            loop {
                tokio::select! {
                    maybe_client = client_rx.next() => {
                        let Some(Ok(msg)) = maybe_client else { break };
                        match msg {
                            Message::Text(t) => {
                                if tunnel.send_text(t.to_string()).is_err() {
                                    break;
                                }
                            }
                            Message::Close(_) => break,
                            _ => {}
                        }
                    }
                    maybe_up = tunnel.recv_text() => {
                        let Some(text) = maybe_up else { break };
                        if client_tx.send(encode_ws_outgoing(text, client_gz)).await.is_err() {
                            break;
                        }
                    }
                }
            }
            tunnel.close();
        }
    }
}

async fn pump_remote_ws<S>(
    client_ws: WebSocket,
    upstream_ws: tokio_tungstenite::WebSocketStream<S>,
    client_gz: bool,
) where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    use tokio_tungstenite::tungstenite::Message as TungMsg;

    let (mut client_tx, mut client_rx) = client_ws.split();
    let (mut up_tx, mut up_rx) = upstream_ws.split();

    let c2u = async {
        while let Some(Ok(msg)) = client_rx.next().await {
            let mapped = match msg {
                Message::Text(t) => TungMsg::Text(t.as_str().into()),
                Message::Binary(b) => TungMsg::Binary(b),
                Message::Ping(p) => TungMsg::Ping(p),
                Message::Pong(p) => TungMsg::Pong(p),
                Message::Close(_) => {
                    let _ = up_tx.send(TungMsg::Close(None)).await;
                    break;
                }
            };
            if up_tx.send(mapped).await.is_err() {
                break;
            }
        }
    };

    let u2c = async {
        while let Some(Ok(msg)) = up_rx.next().await {
            let mapped = match msg {
                TungMsg::Text(t) => encode_ws_outgoing(t.to_string(), client_gz),
                TungMsg::Binary(b) => Message::Binary(b),
                TungMsg::Ping(p) => Message::Ping(p),
                TungMsg::Pong(p) => Message::Pong(p),
                TungMsg::Close(_) => {
                    let _ = client_tx.send(Message::Close(None)).await;
                    break;
                }
                TungMsg::Frame(_) => continue,
            };
            if client_tx.send(mapped).await.is_err() {
                break;
            }
        }
    };

    tokio::select! {
        _ = c2u => {}
        _ = u2c => {}
    }
}

#[derive(Debug, Deserialize)]
struct UsageStatsQuery {
    token: Option<String>,
    range_days: Option<u32>,
    #[serde(default, deserialize_with = "deserialize_opt_bool_lenient")]
    include_external: Option<bool>,
    #[serde(default, deserialize_with = "deserialize_opt_bool_lenient")]
    force: Option<bool>,
}

async fn api_usage_stats(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<UsageStatsQuery>,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers, q.token.as_deref()) {
        return resp;
    }
    let range_days = q.range_days.filter(|&d| d > 0);
    let include_external = q.include_external.unwrap_or(true);
    let force_refresh = q.force.unwrap_or(false);
    let node_id = state
        .hive
        .as_ref()
        .map(|h| h.mesh_shared.node_id.clone())
        .unwrap_or_else(|| "local".to_owned());
    let engine = state.engine.clone();
    match tokio::task::spawn_blocking(move || {
        engine.collect_usage_stats_with_options(
            &node_id,
            range_days,
            include_external,
            force_refresh,
        )
    })
    .await
    {
        Ok(stats) => Json(stats).into_response(),
        Err(err) => (StatusCode::INTERNAL_SERVER_ERROR, err.to_string()).into_response(),
    }
}

async fn api_external_sessions(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<TokenQuery>,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers, q.token.as_deref()) {
        return resp;
    }
    let engine = state.engine.clone();
    match tokio::task::spawn_blocking(move || engine.list_external_sessions()).await {
        Ok(list) => Json(list).into_response(),
        Err(err) => (StatusCode::INTERNAL_SERVER_ERROR, err.to_string()).into_response(),
    }
}

#[derive(Debug, Deserialize)]
struct SessionsListQuery {
    token: Option<String>,
    #[serde(default, deserialize_with = "deserialize_opt_bool_lenient")]
    include_archived: Option<bool>,
}

fn etag_matches(headers: &HeaderMap, expected: &str) -> bool {
    let Some(raw) = headers
        .get(header::IF_NONE_MATCH)
        .and_then(|v| v.to_str().ok())
    else {
        return false;
    };
    raw.split(',').any(|part| {
        let cand = part.trim();
        cand == "*" || cand == expected || cand.strip_prefix("W/") == Some(expected)
    })
}

async fn api_list_sessions(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<SessionsListQuery>,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers, q.token.as_deref()) {
        return resp;
    }
    let include_archived = q.include_archived.unwrap_or(false);
    let sess_gen = state.engine.sessions_generation();
    let etag = if include_archived {
        format!("\"sg-{sess_gen}-all\"")
    } else {
        // Include a 15-minute bucket so finished subagents transition cleanly to cold even on idle hosts.
        let bucket = (workbench_core::models::now_unix_secs().max(0) as u64) / 900;
        format!("\"sg-{sess_gen}-hot-{bucket}\"")
    };
    if etag_matches(&headers, &etag) {
        return (
            StatusCode::NOT_MODIFIED,
            [
                (header::ETAG, etag),
                (header::CACHE_CONTROL, "no-cache".to_owned()),
            ],
        )
            .into_response();
    }
    let engine = state.engine.clone();
    match tokio::task::spawn_blocking(move || engine.list_sessions_filtered(include_archived)).await
    {
        Ok(list) => {
            let mut resp = Json(list).into_response();
            if let Ok(val) = header::HeaderValue::from_str(&etag) {
                resp.headers_mut().insert(header::ETAG, val);
            }
            resp.headers_mut().insert(
                header::CACHE_CONTROL,
                header::HeaderValue::from_static("no-cache"),
            );
            resp
        }
        Err(err) => (StatusCode::INTERNAL_SERVER_ERROR, err.to_string()).into_response(),
    }
}

async fn api_create_session(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<TokenQuery>,
    Json(req): Json<CreateSessionRequest>,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers, q.token.as_deref()) {
        return resp;
    }
    match state.engine.create_session(req) {
        Ok(snap) => (StatusCode::CREATED, Json(snap)).into_response(),
        Err(msg) => (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "error": msg })),
        )
            .into_response(),
    }
}

#[derive(Debug, Deserialize)]
struct SessionGetQuery {
    #[serde(default)]
    token: Option<String>,
    #[serde(default)]
    limit_turns: Option<usize>,
    #[serde(default)]
    limit_items: Option<usize>,
    #[serde(default)]
    slim: Option<String>,
}

#[derive(Debug, Deserialize)]
struct SessionHistoryQuery {
    #[serde(default)]
    token: Option<String>,
    #[serde(default)]
    before_id: Option<String>,
    #[serde(default)]
    limit_turns: Option<usize>,
    #[serde(default)]
    limit_items: Option<usize>,
    #[serde(default)]
    slim: Option<String>,
}

#[derive(Debug, Deserialize)]
struct SendSessionMessageRequest {
    #[serde(default)]
    text: String,
    #[serde(default)]
    worker_id: Option<String>,
    #[serde(default)]
    media_ids: Vec<String>,
    #[serde(default)]
    from_session: Option<String>,
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    notify: bool,
    #[serde(default)]
    hop: u8,
    /// Optional hybrid-wait seconds after delivering prompt (used by MCP `send`).
    #[serde(default)]
    wait_s: Option<u64>,
    /// Delivery mode when the worker is currently busy (`queue` default, `steer` for immediate native steer).
    #[serde(default)]
    delivery: workbench_proto::PromptDelivery,
}

#[derive(Debug, Default, Deserialize)]
struct SteerSessionRequest {
    #[serde(default)]
    worker_id: Option<String>,
    #[serde(default)]
    message_id: Option<String>,
}

#[derive(Debug, Deserialize)]
struct CancelQueuedRequest {
    #[serde(default)]
    worker_id: Option<String>,
    message_id: String,
}

const MAX_CROSS_SESSION_HOPS: u8 = 2;

async fn api_get_session(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Query(q): Query<SessionGetQuery>,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers, q.token.as_deref()) {
        return resp;
    }
    let engine = state.engine.clone();
    let opts = SnapshotOptions {
        limit_turns: q.limit_turns,
        limit_items: q.limit_items,
        slim: parse_bool_param(q.slim.as_deref()),
    };
    match tokio::task::spawn_blocking(move || engine.open_or_get_session_with_options(&id, opts))
        .await
    {
        Ok(Ok(snap)) => Json(snap).into_response(),
        Ok(Err(msg)) => (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({ "error": msg })),
        )
            .into_response(),
        Err(err) => (StatusCode::INTERNAL_SERVER_ERROR, err.to_string()).into_response(),
    }
}

async fn api_session_history(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Query(q): Query<SessionHistoryQuery>,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers, q.token.as_deref()) {
        return resp;
    }
    let engine = state.engine.clone();
    let opts = SnapshotOptions {
        limit_turns: q.limit_turns.or(Some(15)),
        limit_items: q.limit_items.or(Some(120)),
        slim: q.slim.as_deref().is_none_or(|v| parse_bool_param(Some(v))),
    };
    let before_id = q.before_id;
    match tokio::task::spawn_blocking(move || {
        engine.get_session_history(&id, before_id.as_deref(), opts)
    })
    .await
    {
        Ok(Ok(page)) => Json(page).into_response(),
        Ok(Err(msg)) => (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({ "error": msg })),
        )
            .into_response(),
        Err(err) => (StatusCode::INTERNAL_SERVER_ERROR, err.to_string()).into_response(),
    }
}

async fn api_session_timeline_item(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((id, item_id)): Path<(String, String)>,
    Query(q): Query<TokenQuery>,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers, q.token.as_deref()) {
        return resp;
    }
    let engine = state.engine.clone();
    match tokio::task::spawn_blocking(move || engine.get_session_timeline_item(&id, &item_id)).await
    {
        Ok(Ok(item)) => Json(item).into_response(),
        Ok(Err(msg)) => (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({ "error": msg })),
        )
            .into_response(),
        Err(err) => (StatusCode::INTERNAL_SERVER_ERROR, err.to_string()).into_response(),
    }
}

async fn api_mark_session_read(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Query(q): Query<TokenQuery>,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers, q.token.as_deref()) {
        return resp;
    }
    let engine = state.engine.clone();
    match tokio::task::spawn_blocking(move || engine.mark_session_read(&id)).await {
        Ok(Ok(changed)) => {
            Json(serde_json::json!({ "ok": true, "changed": changed })).into_response()
        }
        Ok(Err(msg)) => (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({ "ok": false, "error": msg })),
        )
            .into_response(),
        Err(err) => (StatusCode::INTERNAL_SERVER_ERROR, err.to_string()).into_response(),
    }
}

async fn api_send_session_message(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Query(q): Query<TokenQuery>,
    Json(req): Json<SendSessionMessageRequest>,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers, q.token.as_deref()) {
        return resp;
    }
    let text = req.text.trim();
    if text.is_empty() && req.media_ids.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "ok": false, "error": "message text must not be empty" })),
        )
            .into_response();
    }
    if req.hop >= MAX_CROSS_SESSION_HOPS {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({
                "ok": false,
                "error": format!(
                    "cross-session hop limit reached (hop={} >= max {}); refusing to create an agent loop",
                    req.hop, MAX_CROSS_SESSION_HOPS
                )
            })),
        )
            .into_response();
    }

    if req.notify {
        let from_label = req
            .from_session
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("local-session");
        let title = req
            .title
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| format!("Message for session `{id}`"));
        if let Some(ref hive) = state.hive {
            let payload = anix_hive::notifications::NotifyPayload {
                title,
                body: format!("[from session: {from_label} -> target session: {id}]\n{text}"),
                severity: "info".to_owned(),
            };
            let rec = anix_hive::notifications::NotificationRecord::from_caller(
                &hive_auth::VerifiedCaller::LocalAdmin,
                payload,
            );
            let stored = hive.mesh_shared.notifications().push(rec);
            if let Ok(ev) = serde_json::to_string(&serde_json::json!({
                "event": "notification",
                "notification": stored,
            })) {
                hive.mesh_shared.broadcast_sse_json(ev);
            }
            return Json(serde_json::json!({
                "ok": true,
                "mode": "notify",
                "session_id": id,
                "notification_id": stored.id,
            }))
            .into_response();
        }
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({
                "ok": false,
                "error": "local Hive notification inbox is unavailable on this daemon"
            })),
        )
            .into_response();
    }

    let next_hop = req.hop.saturating_add(1);
    let formatted = if let Some(ref from_sid) = req
        .from_session
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        format!("[from session: {from_sid} | anix-hop: {next_hop}]\n{text}")
    } else {
        text.to_owned()
    };

    let engine = state.engine.clone();
    let target_sid = id.clone();
    let wait_s = req.wait_s.filter(|&s| s > 0).map(|s| s.clamp(1, 120));
    let mut rx = wait_s.map(|_| state.engine.subscribe_events());
    let initial_turns = if wait_s.is_some() {
        let eng = state.engine.clone();
        let sid_q = target_sid.clone();
        tokio::task::spawn_blocking(move || {
            eng.session_delegation_status(&sid_q)
                .ok()
                .and_then(|v| v.get("turns").and_then(serde_json::Value::as_u64))
                .unwrap_or(0)
        })
        .await
        .unwrap_or(0)
    } else {
        0
    };
    let cmd = ClientCommand::SendPrompt {
        session_id: id,
        worker_id: req.worker_id,
        text: formatted,
        media_ids: req.media_ids,
        local_media: Vec::new(),
        delivery: req.delivery,
    };
    match tokio::task::spawn_blocking(move || engine.execute_command(cmd)).await {
        Ok(Ok(_)) => {
            if let (Some(secs), Some(ref mut event_rx)) = (wait_s, rx.as_mut()) {
                let _waiter = WaiterGuard::enter(&state.active_waiters, &target_sid);
                match wait_for_session_turn_end(
                    &state.engine,
                    &target_sid,
                    event_rx,
                    true,
                    initial_turns,
                    Duration::from_secs(secs),
                )
                .await
                {
                    Ok(mut snap) => {
                        if let Some(obj) = snap.as_object_mut() {
                            obj.insert("ok".to_owned(), serde_json::json!(true));
                            obj.insert("mode".to_owned(), serde_json::json!("prompt"));
                            obj.insert("hop".to_owned(), serde_json::json!(next_hop));
                        }
                        return Json(snap).into_response();
                    }
                    Err(err) => {
                        return (
                            StatusCode::BAD_REQUEST,
                            Json(serde_json::json!({ "ok": false, "error": err })),
                        )
                            .into_response();
                    }
                }
            }
            Json(serde_json::json!({
                "ok": true,
                "mode": "prompt",
                "session_id": target_sid,
                "hop": next_hop,
            }))
            .into_response()
        }
        Ok(Err(msg)) => (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "ok": false, "error": msg })),
        )
            .into_response(),
        Err(err) => (StatusCode::INTERNAL_SERVER_ERROR, err.to_string()).into_response(),
    }
}

async fn api_steer_session_queued(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Query(q): Query<TokenQuery>,
    body: Option<Json<SteerSessionRequest>>,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers, q.token.as_deref()) {
        return resp;
    }
    let req = body.map(|Json(r)| r).unwrap_or_default();
    let engine = state.engine.clone();
    let sid = id.clone();
    let cmd = ClientCommand::SteerQueued {
        session_id: id,
        worker_id: req.worker_id,
        message_id: req.message_id,
    };
    match tokio::task::spawn_blocking(move || engine.execute_command(cmd)).await {
        Ok(Ok(_)) => Json(serde_json::json!({
            "ok": true,
            "session_id": sid,
        }))
        .into_response(),
        Ok(Err(msg)) => (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "ok": false, "error": msg })),
        )
            .into_response(),
        Err(err) => (StatusCode::INTERNAL_SERVER_ERROR, err.to_string()).into_response(),
    }
}

async fn api_cancel_session_queued(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Query(q): Query<TokenQuery>,
    Json(req): Json<CancelQueuedRequest>,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers, q.token.as_deref()) {
        return resp;
    }
    if req.message_id.trim().is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "ok": false, "error": "message_id must not be empty" })),
        )
            .into_response();
    }
    let engine = state.engine.clone();
    let sid = id.clone();
    let cmd = ClientCommand::CancelQueued {
        session_id: id,
        worker_id: req.worker_id,
        message_id: req.message_id,
    };
    match tokio::task::spawn_blocking(move || engine.execute_command(cmd)).await {
        Ok(Ok(_)) => Json(serde_json::json!({
            "ok": true,
            "session_id": sid,
        }))
        .into_response(),
        Ok(Err(msg)) => (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "ok": false, "error": msg })),
        )
            .into_response(),
        Err(err) => (StatusCode::INTERNAL_SERVER_ERROR, err.to_string()).into_response(),
    }
}

#[derive(Debug, Deserialize)]
struct DelegateSessionApiRequest {
    profile: String,
    task: String,
    #[serde(default)]
    cwd: Option<String>,
    #[serde(default)]
    parent_session_id: Option<String>,
    #[serde(default)]
    parent_node: Option<String>,
    #[serde(default)]
    delegated_by: Option<String>,
    #[serde(default)]
    workspace: Option<String>,
    #[serde(default)]
    policy: Option<String>,
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    effort: Option<String>,
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    context_files: Vec<String>,
    #[serde(default)]
    wait_s: Option<u64>,
}

#[derive(Debug, Default, Deserialize)]
struct WaitSessionApiRequest {
    #[serde(default)]
    timeout_s: Option<u64>,
}

#[derive(Debug, Deserialize)]
struct ApproveSessionApiRequest {
    approval_id: String,
    action: String,
    #[serde(default)]
    reason: Option<String>,
    #[serde(default)]
    cmd: Option<String>,
}

struct WaiterGuard {
    map: Arc<StdMutex<HashMap<String, usize>>>,
    session_id: String,
}

impl WaiterGuard {
    fn enter(map: &Arc<StdMutex<HashMap<String, usize>>>, session_id: &str) -> Self {
        if let Ok(mut g) = map.lock() {
            *g.entry(session_id.to_owned()).or_insert(0) += 1;
        }
        Self {
            map: Arc::clone(map),
            session_id: session_id.to_owned(),
        }
    }
}

impl Drop for WaiterGuard {
    fn drop(&mut self) {
        if let Ok(mut g) = self.map.lock()
            && let Some(cnt) = g.get_mut(&self.session_id)
        {
            if *cnt <= 1 {
                g.remove(&self.session_id);
            } else {
                *cnt -= 1;
            }
        }
    }
}

fn has_active_waiter(map: &Arc<StdMutex<HashMap<String, usize>>>, session_id: &str) -> bool {
    map.lock()
        .ok()
        .and_then(|g| g.get(session_id).copied())
        .unwrap_or(0)
        > 0
}

fn create_managed_worktree(
    base_cwd: &std::path::Path,
) -> Result<(PathBuf, String, PathBuf), String> {
    let top = std::process::Command::new("git")
        .arg("-C")
        .arg(base_cwd)
        .args(["rev-parse", "--show-toplevel"])
        .output()
        .map_err(|e| format!("failed checking git repository: {e}"))?;
    if !top.status.success() {
        return Err(
            "`workspace: worktree` requires a git repository (use `readonly` for non-git directories)"
                .to_owned(),
        );
    }
    let repo_root = PathBuf::from(String::from_utf8_lossy(&top.stdout).trim());
    let data_home = std::env::var_os("XDG_DATA_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| workbench_proto::discover_home_dir().map(|h| h.join(".local").join("share")))
        .unwrap_or_else(std::env::temp_dir);
    let short = &uuid::Uuid::new_v4().simple().to_string()[..8];
    let wt_dir = data_home
        .join("anix")
        .join("worktrees")
        .join(format!("sub-{short}"));
    if let Some(parent) = wt_dir.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let branch = format!("anix/sub-{short}");
    let out = std::process::Command::new("git")
        .arg("-C")
        .arg(&repo_root)
        .args(["worktree", "add", "-b", &branch])
        .arg(&wt_dir)
        .arg("HEAD")
        .output()
        .map_err(|e| format!("failed spawning `git worktree add`: {e}"))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        return Err(format!("`git worktree add` failed: {}", stderr.trim()));
    }
    Ok((wt_dir, branch, repo_root))
}

fn parse_delegated_policy(
    raw: Option<&str>,
    is_native: bool,
) -> Result<(Option<workbench_proto::ApprovalPolicy>, Option<String>), String> {
    let Some(val) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok((None, None));
    };
    match val.to_ascii_lowercase().as_str() {
        "auto" => Ok((Some(workbench_proto::ApprovalPolicy::Auto), None)),
        "ask" => Ok((Some(workbench_proto::ApprovalPolicy::Ask), None)),
        "plan" | "readonly" | "ro" => Ok((Some(workbench_proto::ApprovalPolicy::Plan), None)),
        other
            if !is_native
                && other.len() <= 64
                && other
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | ':')) =>
        {
            let aligned = workbench_proto::policy_for_acp_mode(val);
            Ok((Some(aligned), Some(val.to_owned())))
        }
        other => Err(format!(
            "unknown permission policy `{other}` (expected `auto`, `ask`, `plan`, or a backend-native ACP mode ID such as `agent-full-access`)"
        )),
    }
}

fn resolve_delegated_policy(
    explicit_policy: Option<workbench_proto::ApprovalPolicy>,
    workspace_mode: &str,
    parent_policy: Option<workbench_proto::ApprovalPolicy>,
    node_default_policy: workbench_proto::ApprovalPolicy,
) -> workbench_proto::ApprovalPolicy {
    if let Some(p) = explicit_policy {
        return p;
    }
    if workspace_mode == "readonly" {
        workbench_proto::ApprovalPolicy::Plan
    } else {
        parent_policy.unwrap_or(node_default_policy)
    }
}

fn build_delegated_prompt(
    task: &str,
    workspace_mode: &str,
    policy: workbench_proto::ApprovalPolicy,
    cwd: &std::path::Path,
    parent_session_id: Option<&str>,
    parent_node: Option<&str>,
    context_files: &[String],
) -> String {
    let mut out = String::new();
    out.push_str("[Anix Delegated Subagent]\n");
    if let Some(pid) = parent_session_id {
        if let Some(pnode) = parent_node {
            out.push_str(&format!("- parent_session: {pnode}:{pid}\n"));
        } else {
            out.push_str(&format!("- parent_session: {pid}\n"));
        }
    }
    out.push_str(&format!("- workspace_mode: {workspace_mode}\n"));
    out.push_str(&format!("- permission_policy: {}\n", policy.as_str()));
    out.push_str(&format!("- cwd: {}\n", cwd.display()));
    out.push_str(
        "- owner_protocol: You were spawned by an orchestrator agent, not a human user. If you hit ambiguity or need clarification, DO NOT wait for human UI input — end your turn and ask your orchestrator clearly in your reply so it can answer via follow-up.\n",
    );
    if workspace_mode == "worktree" {
        out.push_str(
            "- constraint: Isolated git worktree. Leave changes clean and summarize modified files.\n",
        );
    } else if policy == workbench_proto::ApprovalPolicy::Plan {
        out.push_str(
            "- constraint: READ-ONLY mode. Do NOT modify files or run mutating commands.\n",
        );
    } else {
        out.push_str(
            "- constraint: Shared workspace directory. Only make changes explicitly requested by the task.\n",
        );
    }
    if !context_files.is_empty() {
        out.push_str("- context_files:\n");
        for f in context_files {
            out.push_str(&format!("  - {f}\n"));
        }
    }
    out.push_str("\nTask:\n");
    out.push_str(task.trim());
    out
}

async fn wait_for_session_turn_end(
    engine: &WorkbenchEngine,
    session_id: &str,
    rx: &mut tokio::sync::broadcast::Receiver<(u64, workbench_proto::ServerEvent)>,
    require_busy_or_turn_advance: bool,
    initial_turns: u64,
    timeout: Duration,
) -> Result<serde_json::Value, String> {
    let deadline = Instant::now() + timeout;
    let mut saw_busy = false;
    loop {
        let eng = engine.clone();
        let sid = session_id.to_owned();
        let snap = tokio::task::spawn_blocking(move || eng.session_delegation_status(&sid))
            .await
            .map_err(|e| e.to_string())??;
        let has_pending_approval = snap
            .get("has_pending_approval")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false);
        if has_pending_approval {
            // Immediately return pending approvals to the waiting parent agent so the
            // orchestrator can inspect & resolve them via `anix.approve` without deadlocking.
            return Ok(snap);
        }
        let is_busy = snap
            .get("status")
            .and_then(serde_json::Value::as_str)
            .is_some_and(|s| s == "running");
        let turns = snap
            .get("turns")
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(0);
        if is_busy {
            saw_busy = true;
        } else if !require_busy_or_turn_advance || saw_busy || turns > initial_turns {
            return Ok(snap);
        }
        let now = Instant::now();
        if now >= deadline {
            return Ok(snap);
        }
        let step = (deadline - now).min(Duration::from_millis(400));
        let _ = tokio::time::timeout(step, rx.recv()).await;
    }
}

fn is_delegated_list_item(s: &workbench_proto::SessionListItem) -> bool {
    s.parent_session_id
        .as_deref()
        .is_some_and(|p| !p.trim().is_empty())
        || s.delegated_by
            .as_deref()
            .is_some_and(|d| !d.trim().is_empty())
}

/// Resolve the parent Workbench session for a delegated subagent:
/// - Never attaches a subagent under another delegated sibling (prevents staircase chains like W1 -> W2 -> W3).
/// - Normalizes any explicit parent ID up to its top-level root ancestor (1-level subagent tree).
/// - When inferred from the shared static `"anix"` MCP server, matches busy non-delegated root sessions by
///   exact `cwd` -> deepest ancestor `cwd` -> descendant `cwd` -> single busy root fallback.
fn resolve_delegated_parent_session_id(
    explicit_parent: Option<&str>,
    explicit_cwd: Option<&std::path::Path>,
    sessions: &[workbench_proto::SessionListItem],
) -> Option<String> {
    let by_id: std::collections::HashMap<&str, &workbench_proto::SessionListItem> =
        sessions.iter().map(|s| (s.id.as_str(), s)).collect();

    if let Some(raw_pid) = explicit_parent.map(str::trim).filter(|s| !s.is_empty()) {
        let mut cur = raw_pid;
        let mut visited = std::collections::HashSet::new();
        visited.insert(cur);
        for _ in 0..16 {
            let Some(item) = by_id.get(cur) else {
                break;
            };
            let Some(next_pid) = item
                .parent_session_id
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                break;
            };
            if !visited.insert(next_pid) {
                break;
            }
            cur = next_pid;
        }
        return Some(cur.to_owned());
    }

    let busy_roots: Vec<&workbench_proto::SessionListItem> = sessions
        .iter()
        .filter(|s| s.is_busy && !is_delegated_list_item(s))
        .collect();

    if let Some(want_cwd) = explicit_cwd {
        if let Some(m) = busy_roots
            .iter()
            .find(|s| std::path::Path::new(&s.cwd) == want_cwd)
        {
            return Some(m.id.clone());
        }
        if let Some(m) = busy_roots
            .iter()
            .filter_map(|s| {
                let root = std::path::Path::new(&s.cwd);
                want_cwd
                    .starts_with(root)
                    .then_some((root.components().count(), *s))
            })
            .max_by_key(|(depth, _)| *depth)
            .map(|(_, s)| s)
        {
            return Some(m.id.clone());
        }
        if let Some(m) = busy_roots
            .iter()
            .find(|s| std::path::Path::new(&s.cwd).starts_with(want_cwd))
        {
            return Some(m.id.clone());
        }
    }

    (busy_roots.len() == 1).then(|| busy_roots[0].id.clone())
}

async fn api_delegate_session(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<TokenQuery>,
    Json(req): Json<DelegateSessionApiRequest>,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers, q.token.as_deref()) {
        return resp;
    }
    let profile = req.profile.trim().to_owned();
    let task = req.task.trim().to_owned();
    if profile.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({
                "ok": false,
                "error": "`profile` is required (e.g. `codex`, `agy`, `claude`, `gemini`, or `anix`)"
            })),
        )
            .into_response();
    }
    if task.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "ok": false, "error": "`task` must not be empty" })),
        )
            .into_response();
    }
    let workspace_mode = match req
        .workspace
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("readonly")
        .to_ascii_lowercase()
        .as_str()
    {
        "readonly" | "read-only" | "ro" => "readonly".to_owned(),
        "worktree" | "wt" => "worktree".to_owned(),
        other => {
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({
                    "ok": false,
                    "error": format!("unknown workspace mode `{other}` (expected `readonly` or `worktree`)")
                })),
            )
                .into_response();
        }
    };

    let is_native = profile.eq_ignore_ascii_case("anix");
    let (explicit_policy, explicit_acp_mode) =
        match parse_delegated_policy(req.policy.as_deref(), is_native) {
            Ok(p) => p,
            Err(err) => {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(serde_json::json!({ "ok": false, "error": err })),
                )
                    .into_response();
            }
        };

    let explicit_parent = req
        .parent_session_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let local_node_id = state.hive.as_ref().map(|h| h.mesh_shared.node_id.clone());
    let parent_node = req
        .parent_node
        .as_deref()
        .map(str::trim)
        .filter(|s| {
            !s.is_empty()
                && !s.eq_ignore_ascii_case("local")
                && local_node_id.as_deref() != Some(*s)
        })
        .map(str::to_owned);
    let explicit_cwd = req
        .cwd
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .filter(|p| p.is_dir());

    // For local parents, resolve strictly to a non-delegated local root session (never chain
    // sibling subagents). For cross-node parents, preserve the remote `(parent_node, parent_sid)`
    // verbatim so approvals & completions wake the remote parent orchestrator.
    let (parent_sid, parent_info) = if parent_node.is_some() {
        (explicit_parent.clone(), None)
    } else {
        let all_sessions = state.engine.list_sessions();
        let resolved = resolve_delegated_parent_session_id(
            explicit_parent.as_deref(),
            explicit_cwd.as_deref(),
            &all_sessions,
        );
        let info = resolved
            .as_deref()
            .and_then(|pid| state.engine.session_cwd_and_policy(pid));
        (resolved, info)
    };

    let base_cwd = explicit_cwd
        .or_else(|| parent_info.as_ref().map(|(c, _)| c.clone()))
        .unwrap_or_else(|| PathBuf::from(state.engine.host_info().cwd));

    let (exec_cwd, wt_branch, wt_repo_root) = if workspace_mode == "worktree" {
        match tokio::task::spawn_blocking(move || create_managed_worktree(&base_cwd)).await {
            Ok(Ok((wt, br, root))) => (wt, Some(br), Some(root)),
            Ok(Err(err)) => {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(serde_json::json!({ "ok": false, "error": err })),
                )
                    .into_response();
            }
            Err(err) => {
                return (StatusCode::INTERNAL_SERVER_ERROR, err.to_string()).into_response();
            }
        }
    } else {
        (base_cwd, None, None)
    };

    let node_default_policy = state.engine.default_approval_policy();
    let policy = resolve_delegated_policy(
        explicit_policy,
        &workspace_mode,
        parent_info.map(|(_, p)| p),
        node_default_policy,
    );
    let short_title = req
        .title
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| {
            let line = task.lines().next().unwrap_or(&task).trim();
            let preview: String = line.chars().take(48).collect();
            if is_native {
                format!("[sub] {preview}")
            } else {
                format!("[acp:{profile}] {preview}")
            }
        });

    let create_req = CreateSessionRequest {
        model: req.model.clone(),
        provider: None,
        effort: req.effort.clone(),
        acp_profile: (!is_native).then(|| profile.clone()),
        acp_resume_session: None,
        cwd: Some(exec_cwd.display().to_string()),
        policy: Some(policy),
        acp_mode: explicit_acp_mode,
        title: Some(short_title),
        parent_session_id: parent_sid.clone(),
        parent_node: parent_node.clone(),
        delegated_by: Some(
            req.delegated_by
                .clone()
                .unwrap_or_else(|| "mcp:anix".to_owned()),
        ),
        workspace_mode: Some(workspace_mode.clone()),
        worktree_branch: wt_branch,
        worktree_repo_root: wt_repo_root.map(|p| p.display().to_string()),
        background: true,
    };

    let mut rx = state.engine.subscribe_events();
    let eng_create = state.engine.clone();
    let created = match tokio::task::spawn_blocking(move || eng_create.create_session(create_req))
        .await
    {
        Ok(Ok(snap)) => snap,
        Ok(Err(err)) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({ "ok": false, "error": err })),
            )
                .into_response();
        }
        Err(err) => return (StatusCode::INTERNAL_SERVER_ERROR, err.to_string()).into_response(),
    };

    let sid = created.session_id.clone();
    let prompt_text = build_delegated_prompt(
        &task,
        &workspace_mode,
        policy,
        &exec_cwd,
        parent_sid.as_deref(),
        parent_node.as_deref(),
        &req.context_files,
    );
    let eng_send = state.engine.clone();
    let sid_send = sid.clone();
    let send_res = tokio::task::spawn_blocking(move || {
        eng_send.execute_command(ClientCommand::SendPrompt {
            session_id: sid_send,
            worker_id: None,
            text: prompt_text,
            media_ids: Vec::new(),
            local_media: Vec::new(),
            delivery: workbench_proto::PromptDelivery::Queue,
        })
    })
    .await;
    match send_res {
        Ok(Ok(_)) => {}
        Ok(Err(err)) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({ "ok": false, "id": sid, "error": err })),
            )
                .into_response();
        }
        Err(err) => return (StatusCode::INTERNAL_SERVER_ERROR, err.to_string()).into_response(),
    }

    let wait_s = req.wait_s.unwrap_or(45).clamp(1, 120);
    let _waiter = WaiterGuard::enter(&state.active_waiters, &sid);
    match wait_for_session_turn_end(
        &state.engine,
        &sid,
        &mut rx,
        true,
        0,
        Duration::from_secs(wait_s),
    )
    .await
    {
        Ok(mut snap) => {
            if let Some(obj) = snap.as_object_mut() {
                obj.insert("ok".to_owned(), serde_json::json!(true));
            }
            Json(snap).into_response()
        }
        Err(err) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({ "ok": false, "id": sid, "error": err })),
        )
            .into_response(),
    }
}

async fn api_session_status(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Query(q): Query<TokenQuery>,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers, q.token.as_deref()) {
        return resp;
    }
    let eng = state.engine.clone();
    match tokio::task::spawn_blocking(move || eng.session_delegation_status(&id)).await {
        Ok(Ok(mut snap)) => {
            if let Some(obj) = snap.as_object_mut() {
                obj.insert("ok".to_owned(), serde_json::json!(true));
            }
            Json(snap).into_response()
        }
        Ok(Err(err)) => (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({ "ok": false, "error": err })),
        )
            .into_response(),
        Err(err) => (StatusCode::INTERNAL_SERVER_ERROR, err.to_string()).into_response(),
    }
}

async fn api_session_wait(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Query(q): Query<TokenQuery>,
    body: axum::body::Bytes,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers, q.token.as_deref()) {
        return resp;
    }
    let req: WaitSessionApiRequest = if body.is_empty() {
        WaitSessionApiRequest::default()
    } else {
        serde_json::from_slice(&body).unwrap_or_default()
    };
    let timeout_s = req.timeout_s.unwrap_or(45).clamp(1, 120);
    let mut rx = state.engine.subscribe_events();
    let _waiter = WaiterGuard::enter(&state.active_waiters, &id);
    match wait_for_session_turn_end(
        &state.engine,
        &id,
        &mut rx,
        false,
        0,
        Duration::from_secs(timeout_s),
    )
    .await
    {
        Ok(mut snap) => {
            if let Some(obj) = snap.as_object_mut() {
                obj.insert("ok".to_owned(), serde_json::json!(true));
            }
            Json(snap).into_response()
        }
        Err(err) => (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({ "ok": false, "error": err })),
        )
            .into_response(),
    }
}

fn parse_approval_decision(
    req: &ApproveSessionApiRequest,
) -> Result<workbench_proto::ApprovalDecision, String> {
    let reason = req
        .reason
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    match req.action.trim().to_ascii_lowercase().as_str() {
        "allow_once" | "allow" | "approve" => Ok(workbench_proto::ApprovalDecision::AllowOnce),
        "allow_always_session" | "allow_session" => {
            Ok(workbench_proto::ApprovalDecision::AllowAlwaysSession)
        }
        "allow_always_persistent" | "allow_always" => {
            Ok(workbench_proto::ApprovalDecision::AllowAlwaysPersistent)
        }
        "deny" | "reject" => Ok(workbench_proto::ApprovalDecision::Deny { reason }),
        "abort" => Ok(workbench_proto::ApprovalDecision::Abort { reason }),
        "edit" => {
            let cmd = req
                .cmd
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| "`cmd` is required when `action` is `edit`".to_owned())?;
            Ok(workbench_proto::ApprovalDecision::Edit {
                cmd: cmd.to_owned(),
            })
        }
        other => Err(format!(
            "unknown approval action `{other}` (expected allow_once|allow_always_session|allow_always_persistent|deny|edit|abort)"
        )),
    }
}

async fn api_session_approve(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Query(q): Query<TokenQuery>,
    Json(req): Json<ApproveSessionApiRequest>,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers, q.token.as_deref()) {
        return resp;
    }
    let approval_id = req.approval_id.trim().to_owned();
    if approval_id.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "ok": false, "error": "`approval_id` must not be empty" })),
        )
            .into_response();
    }
    let decision = match parse_approval_decision(&req) {
        Ok(d) => d,
        Err(err) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({ "ok": false, "error": err })),
            )
                .into_response();
        }
    };
    let eng = state.engine.clone();
    let sid = id.clone();
    let apr_id = approval_id.clone();
    match tokio::task::spawn_blocking(move || {
        eng.execute_command(ClientCommand::ResolveApproval {
            session_id: sid,
            approval_id: apr_id,
            decision,
        })
    })
    .await
    {
        Ok(Ok(_)) => {}
        Ok(Err(err)) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({ "ok": false, "error": err })),
            )
                .into_response();
        }
        Err(err) => return (StatusCode::INTERNAL_SERVER_ERROR, err.to_string()).into_response(),
    }

    let eng2 = state.engine.clone();
    match tokio::task::spawn_blocking(move || eng2.session_delegation_status(&id)).await {
        Ok(Ok(mut snap)) => {
            if let Some(obj) = snap.as_object_mut() {
                obj.insert("ok".to_owned(), serde_json::json!(true));
                obj.insert(
                    "resolved_approval_id".to_owned(),
                    serde_json::json!(approval_id),
                );
            }
            Json(snap).into_response()
        }
        Ok(Err(err)) => (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({ "ok": false, "error": err })),
        )
            .into_response(),
        Err(err) => (StatusCode::INTERNAL_SERVER_ERROR, err.to_string()).into_response(),
    }
}

fn format_parent_approval_wakeup(
    child_ref: &str,
    title: &str,
    approval: &workbench_proto::ApprovalSummary,
) -> String {
    format!(
        "[Subagent Approval Required]\n\
         - child_id: {child_ref}\n\
         - title: {title}\n\
         - approval_id: {}\n\
         - cwd: {}\n\
         - command: {}\n\n\
         Review this command against your delegated task scope. Call `anix` MCP `approve(id=\"{child_ref}\", approval_id=\"{}\", action=\"allow_once\"|\"allow_always_session\"|\"deny\", reason=...)` to resolve it, or ask the user in your own reply if human confirmation is needed.",
        approval.approval_id, approval.cwd, approval.cmd, approval.approval_id
    )
}

fn format_parent_completion_wakeup(child_ref: &str, snap: &serde_json::Value) -> String {
    let title = snap
        .get("title")
        .and_then(serde_json::Value::as_str)
        .unwrap_or(child_ref);
    let status = snap
        .get("status")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("done");
    let turns = snap
        .get("turns")
        .and_then(serde_json::Value::as_u64)
        .unwrap_or(0);
    let mut msg = format!(
        "[Subagent Turn Completed]\n\
         - child_id: {child_ref}\n\
         - title: {title}\n\
         - status: {status}\n\
         - turns: {turns}\n"
    );
    if let Some(branch) = snap
        .get("branch")
        .and_then(serde_json::Value::as_str)
        .filter(|s| !s.trim().is_empty())
    {
        msg.push_str(&format!("- branch: {branch}\n"));
    }
    if let Some(diffstat) = snap
        .get("diffstat")
        .and_then(serde_json::Value::as_str)
        .filter(|s| !s.trim().is_empty())
    {
        msg.push_str(&format!("- diffstat:\n{diffstat}\n"));
    }
    if let Some(summary) = snap
        .get("summary")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        msg.push_str(&format!("\nLatest reply:\n{summary}\n"));
    }
    msg.push_str(&format!(
        "\n(If the subagent asked a clarifying question or needs follow-up, answer it via `anix` MCP `send(id=\"{child_ref}\", message=\"...\")`.)"
    ));
    msg
}

async fn deliver_parent_wakeup(
    state: AppState,
    parent_node: Option<String>,
    parent_session_id: String,
    child_ref: String,
    text: String,
) {
    let local_node_id = state.hive.as_ref().map(|h| h.mesh_shared.node_id.clone());
    let remote_target = parent_node.as_deref().map(str::trim).filter(|n| {
        !n.is_empty() && !n.eq_ignore_ascii_case("local") && local_node_id.as_deref() != Some(*n)
    });

    if let Some(remote_node) = remote_target {
        let Some(ref hive) = state.hive else {
            return;
        };
        let payload = serde_json::json!({
            "text": text,
            "from_session": child_ref,
            "hop": 1,
            "delivery": "queue",
        });
        if let Ok(bytes) = serde_json::to_vec(&payload) {
            let api_path = format!("api/sessions/{parent_session_id}/send");
            let _ = call_internal_json_on_remote_node(hive, remote_node, "POST", &api_path, &bytes)
                .await;
        }
        return;
    }

    let eng = state.engine.clone();
    let _ = tokio::task::spawn_blocking(move || {
        eng.execute_command(ClientCommand::SendPrompt {
            session_id: parent_session_id,
            worker_id: None,
            text,
            media_ids: Vec::new(),
            local_media: Vec::new(),
            delivery: workbench_proto::PromptDelivery::Queue,
        })
    })
    .await;
}

/// Daemon background watcher implementing reactive parent ownership ("whoever spawns a subagent
/// owns it"): automatically wakes up the parent session (local or remote Hive node) whenever a
/// delegated child requests approval or finishes a turn, unless the parent is already synchronously
/// blocking inside `/wait` / `/delegate` / `/send?wait_s`.
pub async fn run_delegated_parent_wakeup_loop(state: AppState, stop: Arc<AtomicBool>) {
    let mut rx = state.engine.subscribe_events();
    let mut was_busy: HashMap<String, bool> = state
        .engine
        .list_sessions()
        .into_iter()
        .map(|s| (s.id, s.is_busy))
        .collect();
    let mut notified_approvals: HashSet<String> = HashSet::new();
    let mut last_notified_turn: HashMap<String, (u64, String)> = HashMap::new();

    loop {
        if stop.load(Ordering::Relaxed) {
            break;
        }
        let ev = match tokio::time::timeout(Duration::from_secs(2), rx.recv()).await {
            Ok(Ok((_, ev))) => ev,
            Ok(Err(tokio::sync::broadcast::error::RecvError::Lagged(_))) => continue,
            Ok(Err(tokio::sync::broadcast::error::RecvError::Closed)) => break,
            Err(_) => continue,
        };

        match ev {
            ServerEvent::Snapshot { snapshot } => {
                let busy = snapshot.workers.iter().any(|w| w.busy);
                was_busy.insert(snapshot.session_id.clone(), busy);
            }
            ServerEvent::ApprovalResolved { approval_id, .. } => {
                notified_approvals.remove(&approval_id);
            }
            ServerEvent::ApprovalRequested {
                session_id,
                approval,
                ..
            } => {
                if notified_approvals.len() > 2048 {
                    notified_approvals.clear();
                }
                if !notified_approvals.insert(approval.approval_id.clone()) {
                    continue;
                }
                let eng = state.engine.clone();
                let sid = session_id.clone();
                let Ok(Ok(snap)) =
                    tokio::task::spawn_blocking(move || eng.session_delegation_status(&sid)).await
                else {
                    continue;
                };
                if has_active_waiter(&state.active_waiters, &session_id) {
                    continue;
                }
                let Some(parent_sid) = snap
                    .get("parent_session_id")
                    .and_then(serde_json::Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
                else {
                    continue;
                };
                let parent_node = snap
                    .get("parent_node")
                    .and_then(serde_json::Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned);
                let title = snap
                    .get("title")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or(&session_id);
                let local_node = state.hive.as_ref().map(|h| h.mesh_shared.node_id.as_str());
                let child_ref = match (&parent_node, local_node) {
                    (Some(_), Some(ln)) => format!("{ln}:{session_id}"),
                    _ => session_id.clone(),
                };
                let msg = format_parent_approval_wakeup(&child_ref, title, &approval);
                let st_send = state.clone();
                tokio::spawn(async move {
                    deliver_parent_wakeup(st_send, parent_node, parent_sid, child_ref, msg).await;
                });
            }
            ServerEvent::WorkersUpdated {
                session_id,
                workers,
                ..
            } => {
                let now_busy = workers.iter().any(|w| w.busy);
                let prev_busy = was_busy
                    .insert(session_id.clone(), now_busy)
                    .unwrap_or(false);
                if !(prev_busy && !now_busy) {
                    continue;
                }
                let eng = state.engine.clone();
                let sid = session_id.clone();
                let Ok(Ok(snap)) =
                    tokio::task::spawn_blocking(move || eng.session_delegation_status(&sid)).await
                else {
                    continue;
                };
                if has_active_waiter(&state.active_waiters, &session_id) {
                    continue;
                }
                if snap
                    .get("has_pending_approval")
                    .and_then(serde_json::Value::as_bool)
                    .unwrap_or(false)
                {
                    continue;
                }
                let Some(parent_sid) = snap
                    .get("parent_session_id")
                    .and_then(serde_json::Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
                else {
                    continue;
                };
                let turns = snap
                    .get("turns")
                    .and_then(serde_json::Value::as_u64)
                    .unwrap_or(0);
                let summary_str = snap
                    .get("summary")
                    .and_then(serde_json::Value::as_str)
                    .map(str::trim)
                    .unwrap_or("")
                    .to_owned();
                if turns == 0 && summary_str.is_empty() {
                    // Ignore initial ACP process boot idle transition before any turn ran.
                    continue;
                }
                let dedup_key = (turns, summary_str);
                if last_notified_turn.get(&session_id) == Some(&dedup_key) {
                    continue;
                }
                if last_notified_turn.len() > 2048 {
                    last_notified_turn.clear();
                }
                last_notified_turn.insert(session_id.clone(), dedup_key);
                let parent_node = snap
                    .get("parent_node")
                    .and_then(serde_json::Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned);
                let local_node = state.hive.as_ref().map(|h| h.mesh_shared.node_id.as_str());
                let child_ref = match (&parent_node, local_node) {
                    (Some(_), Some(ln)) => format!("{ln}:{session_id}"),
                    _ => session_id.clone(),
                };
                let msg = format_parent_completion_wakeup(&child_ref, &snap);
                let st_send = state.clone();
                tokio::spawn(async move {
                    deliver_parent_wakeup(st_send, parent_node, parent_sid, child_ref, msg).await;
                });
            }
            _ => {}
        }
    }
}

async fn api_session_cancel(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Query(q): Query<TokenQuery>,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers, q.token.as_deref()) {
        return resp;
    }
    let eng = state.engine.clone();
    let sid = id.clone();
    let _ = tokio::task::spawn_blocking(move || {
        eng.execute_command(ClientCommand::Interrupt {
            session_id: sid,
            worker_id: None,
        })
    })
    .await;
    let eng2 = state.engine.clone();
    match tokio::task::spawn_blocking(move || eng2.session_delegation_status(&id)).await {
        Ok(Ok(mut snap)) => {
            if let Some(obj) = snap.as_object_mut() {
                obj.insert("ok".to_owned(), serde_json::json!(true));
                obj.insert("cancelled".to_owned(), serde_json::json!(true));
            }
            Json(snap).into_response()
        }
        Ok(Err(err)) => (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({ "ok": false, "error": err })),
        )
            .into_response(),
        Err(err) => (StatusCode::INTERNAL_SERVER_ERROR, err.to_string()).into_response(),
    }
}

async fn api_delete_session(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Query(q): Query<TokenQuery>,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers, q.token.as_deref()) {
        return resp;
    }
    match state.engine.delete_session(&id) {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(msg) => (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "error": msg })),
        )
            .into_response(),
    }
}

async fn api_session_tree(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Query(q): Query<TreeQuery>,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers, q.token.as_deref()) {
        return resp;
    }
    let limit = Some(q.limit.unwrap_or(120));
    let engine = state.engine.clone();
    match tokio::task::spawn_blocking(move || engine.get_wal_tree(&id, limit)).await {
        Ok(Ok(tree)) => Json(tree).into_response(),
        Ok(Err(msg)) => (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({ "error": msg })),
        )
            .into_response(),
        Err(err) => (StatusCode::INTERNAL_SERVER_ERROR, err.to_string()).into_response(),
    }
}

async fn api_session_context(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Query(q): Query<TokenQuery>,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers, q.token.as_deref()) {
        return resp;
    }
    let engine = state.engine.clone();
    match tokio::task::spawn_blocking(move || engine.get_context_breakdown(&id)).await {
        Ok(Ok(bd)) => Json(bd).into_response(),
        Ok(Err(msg)) => (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({ "error": msg })),
        )
            .into_response(),
        Err(err) => (StatusCode::INTERNAL_SERVER_ERROR, err.to_string()).into_response(),
    }
}

async fn api_diff(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<DiffQuery>,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers, q.token.as_deref()) {
        return resp;
    }
    let engine = state.engine.clone();
    let sid = q.session_id;
    match tokio::task::spawn_blocking(move || engine.get_diff(sid.as_deref())).await {
        Ok(diff) => Json(diff).into_response(),
        Err(err) => (StatusCode::INTERNAL_SERVER_ERROR, err.to_string()).into_response(),
    }
}

async fn api_files(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<FilesQuery>,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers, q.token.as_deref()) {
        return resp;
    }
    let engine = state.engine.clone();
    let sid = q.session_id;
    let query = q.q;
    match tokio::task::spawn_blocking(move || {
        engine.list_workspace_files(sid.as_deref(), query.as_deref())
    })
    .await
    {
        Ok(files) => Json(files).into_response(),
        Err(err) => (StatusCode::INTERNAL_SERVER_ERROR, err.to_string()).into_response(),
    }
}

#[derive(Debug, Deserialize)]
struct ReadFileQuery {
    path: String,
    #[serde(default)]
    session_id: Option<String>,
    #[serde(default, deserialize_with = "deserialize_opt_bool_lenient")]
    raw: Option<bool>,
    #[serde(default, deserialize_with = "deserialize_opt_bool_lenient")]
    download: Option<bool>,
    #[serde(default)]
    token: Option<String>,
}

#[derive(Debug, Serialize)]
struct DirEntryDto {
    name: String,
    path: String,
    is_dir: bool,
    size: u64,
}

fn infer_code_lang(path: &std::path::Path) -> &'static str {
    let ext = path
        .extension()
        .and_then(|s| s.to_str())
        .map(|s| s.to_ascii_lowercase());
    match ext.as_deref() {
        Some("rs") => "rust",
        Some("ts" | "mts" | "cts") => "typescript",
        Some("tsx") => "tsx",
        Some("js" | "mjs" | "cjs") => "javascript",
        Some("jsx") => "jsx",
        Some("py") => "python",
        Some("sh" | "bash" | "zsh") => "bash",
        Some("json" | "jsonl") => "json",
        Some("toml" | "ini" | "cfg" | "conf") => "ini",
        Some("yml" | "yaml") => "yaml",
        Some("md" | "markdown") => "markdown",
        Some("html" | "htm" | "xml" | "vue" | "svg") => "xml",
        Some("css" | "scss") => "css",
        Some("sql") => "sql",
        Some("go") => "go",
        Some("java") => "java",
        Some("c" | "h") => "c",
        Some("cc" | "cpp" | "cxx" | "hpp") => "cpp",
        Some("diff" | "patch") => "diff",
        _ => "text",
    }
}

fn is_safe_inline_image_ext(path: &std::path::Path) -> Option<&'static str> {
    let ext = path
        .extension()
        .and_then(|s| s.to_str())
        .map(|s| s.to_ascii_lowercase());
    match ext.as_deref() {
        Some("png") => Some("image/png"),
        Some("jpg" | "jpeg") => Some("image/jpeg"),
        Some("gif") => Some("image/gif"),
        Some("webp") => Some("image/webp"),
        Some("bmp") => Some("image/bmp"),
        Some("ico") => Some("image/x-icon"),
        _ => None,
    }
}

fn resolve_preview_path(
    raw: &str,
    base_cwd: &std::path::Path,
) -> Result<std::path::PathBuf, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.contains('\0') {
        return Err("invalid file path".to_owned());
    }
    let owned_decoded;
    let stripped = if trimmed.starts_with("file://") {
        owned_decoded = workbench_proto::decode_file_uri(trimmed)
            .ok_or_else(|| "invalid file:// URI".to_owned())?;
        owned_decoded.as_str()
    } else {
        trimmed
    };
    let expanded = if let Some(rest) = stripped.strip_prefix("~/")
        && let Some(home) = workbench_core::platform::discover_home_dir()
    {
        home.join(rest)
    } else {
        let p = std::path::PathBuf::from(stripped);
        if p.is_absolute() { p } else { base_cwd.join(p) }
    };
    Ok(expanded)
}

async fn api_read_file(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<ReadFileQuery>,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers, q.token.as_deref()) {
        return resp;
    }
    const MAX_TEXT_PREVIEW_BYTES: u64 = 512 * 1024;
    const MAX_RAW_DOWNLOAD_BYTES: u64 = 25 * 1024 * 1024;
    const MAX_DIR_ENTRIES: usize = 500;

    let engine = state.engine.clone();
    let sid = q.session_id.clone();
    let raw_path = q.path.clone();
    let want_raw = q.raw.unwrap_or(false);
    let want_download = q.download.unwrap_or(false);

    let res = tokio::task::spawn_blocking(move || -> Result<Response, (StatusCode, String)> {
        let base_cwd = sid
            .as_deref()
            .and_then(|id| engine.open_or_get_session_limited(id, Some(1)).ok())
            .map(|s| s.cwd)
            .unwrap_or_else(|| engine.host_info().cwd.into());
        let resolved =
            resolve_preview_path(&raw_path, &base_cwd).map_err(|e| (StatusCode::BAD_REQUEST, e))?;
        let meta = std::fs::metadata(&resolved).map_err(|e| {
            let code = if e.kind() == std::io::ErrorKind::NotFound {
                StatusCode::NOT_FOUND
            } else if e.kind() == std::io::ErrorKind::PermissionDenied {
                StatusCode::FORBIDDEN
            } else {
                StatusCode::BAD_REQUEST
            };
            (code, format!("cannot access `{}`: {e}", resolved.display()))
        })?;

        let display_path = resolved.display().to_string();
        let name = resolved
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or(&display_path)
            .to_owned();

        if meta.is_dir() {
            if want_raw || want_download {
                return Err((
                    StatusCode::BAD_REQUEST,
                    "cannot download a directory".into(),
                ));
            }
            let rd = std::fs::read_dir(&resolved).map_err(|e| {
                (
                    StatusCode::FORBIDDEN,
                    format!("cannot read directory `{display_path}`: {e}"),
                )
            })?;
            let mut entries = Vec::new();
            let mut truncated = false;
            for item in rd.flatten() {
                if entries.len() >= MAX_DIR_ENTRIES {
                    truncated = true;
                    break;
                }
                let p = item.path();
                let em = item.metadata().ok();
                let is_dir = em.as_ref().is_some_and(|m| m.is_dir());
                let size = em.as_ref().map(|m| m.len()).unwrap_or(0);
                entries.push(DirEntryDto {
                    name: item.file_name().to_string_lossy().into_owned(),
                    path: p.display().to_string(),
                    is_dir,
                    size,
                });
            }
            entries.sort_by(|a, b| {
                b.is_dir.cmp(&a.is_dir).then_with(|| {
                    a.name
                        .to_ascii_lowercase()
                        .cmp(&b.name.to_ascii_lowercase())
                })
            });
            let parent = resolved.parent().map(|p| p.display().to_string());
            return Ok(Json(serde_json::json!({
                "ok": true,
                "kind": "dir",
                "path": display_path,
                "name": name,
                "parent": parent,
                "entries": entries,
                "truncated": truncated,
            }))
            .into_response());
        }

        let size = meta.len();
        if want_raw || want_download {
            if size > MAX_RAW_DOWNLOAD_BYTES {
                return Err((
                    StatusCode::PAYLOAD_TOO_LARGE,
                    format!("file exceeds 25 MiB transfer limit ({size} bytes)"),
                ));
            }
            let bytes = std::fs::read(&resolved).map_err(|e| {
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    format!("failed reading `{display_path}`: {e}"),
                )
            })?;
            let safe_name = name.replace(['"', '\r', '\n', '\\'], "_");
            if want_raw && !want_download {
                if let Some(img_mime) = is_safe_inline_image_ext(&resolved) {
                    return Ok((
                        [
                            (header::CONTENT_TYPE, img_mime.to_owned()),
                            (header::X_CONTENT_TYPE_OPTIONS, "nosniff".to_owned()),
                            (header::CACHE_CONTROL, "private, max-age=60".to_owned()),
                        ],
                        bytes,
                    )
                        .into_response());
                }
            }
            let mime = mime_guess::from_path(&resolved)
                .first_or_octet_stream()
                .essence_str()
                .to_owned();
            return Ok((
                [
                    (header::CONTENT_TYPE, mime),
                    (header::X_CONTENT_TYPE_OPTIONS, "nosniff".to_owned()),
                    (
                        header::CONTENT_DISPOSITION,
                        format!("attachment; filename=\"{safe_name}\""),
                    ),
                ],
                bytes,
            )
                .into_response());
        }

        if let Some(img_mime) = is_safe_inline_image_ext(&resolved) {
            return Ok(Json(serde_json::json!({
                "ok": true,
                "kind": "image",
                "path": display_path,
                "name": name,
                "size": size,
                "mime": img_mime,
            }))
            .into_response());
        }

        use std::io::Read;
        let mut f = std::fs::File::open(&resolved).map_err(|e| {
            (
                StatusCode::FORBIDDEN,
                format!("cannot open `{display_path}`: {e}"),
            )
        })?;
        let to_read = size.min(MAX_TEXT_PREVIEW_BYTES) as usize;
        let mut buf = vec![0u8; to_read];
        let mut total_read = 0usize;
        while total_read < to_read {
            let n = f.read(&mut buf[total_read..]).map_err(|e| {
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    format!("read failed: {e}"),
                )
            })?;
            if n == 0 {
                break;
            }
            total_read += n;
        }
        buf.truncate(total_read);

        let probe_len = buf.len().min(8192);
        let is_binary = buf[..probe_len].contains(&0);
        if is_binary {
            let mime = mime_guess::from_path(&resolved)
                .first_or_octet_stream()
                .essence_str()
                .to_owned();
            return Ok(Json(serde_json::json!({
                "ok": true,
                "kind": "binary",
                "path": display_path,
                "name": name,
                "size": size,
                "mime": mime,
            }))
            .into_response());
        }

        let content = String::from_utf8_lossy(&buf).into_owned();
        let total_lines = content.lines().count();
        let truncated = size > MAX_TEXT_PREVIEW_BYTES;
        let lang = infer_code_lang(&resolved);
        Ok(Json(serde_json::json!({
            "ok": true,
            "kind": "text",
            "path": display_path,
            "name": name,
            "size": size,
            "content": content,
            "total_lines": total_lines,
            "truncated": truncated,
            "lang": lang,
        }))
        .into_response())
    })
    .await;

    match res {
        Ok(Ok(resp)) => resp,
        Ok(Err((code, msg))) => {
            (code, Json(serde_json::json!({ "ok": false, "error": msg }))).into_response()
        }
        Err(err) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({ "ok": false, "error": err.to_string() })),
        )
            .into_response(),
    }
}

async fn api_upload_media(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<TokenQuery>,
    mut multipart: Multipart,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers, q.token.as_deref()) {
        return resp;
    }
    while let Ok(Some(field)) = multipart.next_field().await {
        let filename = field.file_name().unwrap_or("attachment.png").to_owned();
        let mime = field
            .content_type()
            .unwrap_or("application/octet-stream")
            .to_owned();
        match field.bytes().await {
            Ok(data) if !data.is_empty() => {
                return match state.engine.store_media(filename, mime, data.to_vec()) {
                    Ok(dto) => (StatusCode::CREATED, Json(dto)).into_response(),
                    Err(msg) => (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        Json(serde_json::json!({ "error": msg })),
                    )
                        .into_response(),
                };
            }
            Ok(_) => {}
            Err(err) => {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(serde_json::json!({ "error": err.to_string() })),
                )
                    .into_response();
            }
        }
    }
    (
        StatusCode::BAD_REQUEST,
        Json(serde_json::json!({ "error": "missing file upload field" })),
    )
        .into_response()
}

async fn api_get_media(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Query(q): Query<TokenQuery>,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers, q.token.as_deref()) {
        return resp;
    }
    match state.engine.load_media(&id) {
        Some((mime, bytes)) => ([(header::CONTENT_TYPE, mime)], bytes).into_response(),
        None => (StatusCode::NOT_FOUND, "media not found").into_response(),
    }
}

struct WsInitParams {
    session_id: Option<String>,
    since_seq: Option<u64>,
    opts: SnapshotOptions,
    compress: bool,
}

async fn ws_handler(
    ws: WebSocketUpgrade,
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    let q_tok = params.get("token").map(String::as_str);
    if let Err(resp) = check_auth(&state, &headers, q_tok) {
        return resp;
    }
    let limit_turns = params
        .get("limit_turns")
        .and_then(|s| s.parse::<usize>().ok())
        .or(Some(30));
    let limit_items = params
        .get("limit_items")
        .and_then(|s| s.parse::<usize>().ok());
    let since_seq = params.get("since_seq").and_then(|s| s.parse::<u64>().ok());
    let slim = parse_bool_param(params.get("slim").map(String::as_str));
    let compress = parse_bool_param(params.get("gz").map(String::as_str));
    let init = WsInitParams {
        session_id: params.get("session_id").cloned(),
        since_seq,
        opts: SnapshotOptions {
            limit_turns,
            limit_items,
            slim,
        },
        compress,
    };
    ws.on_upgrade(move |socket| handle_ws_client(socket, state.engine, init))
}

fn serialize_ws_event(ev: &ServerEvent, seq: u64) -> Option<String> {
    let mut val = serde_json::to_value(ev).ok()?;
    if let Some(obj) = val.as_object_mut() {
        obj.insert("_seq".to_owned(), serde_json::json!(seq));
    }
    serde_json::to_string(&val).ok()
}

async fn handle_ws_client(socket: WebSocket, engine: WorkbenchEngine, init: WsInitParams) {
    let (mut ws_tx, mut ws_rx) = socket.split();
    let mut rx = engine.subscribe_events();
    let mut subscribed_session: Option<String> = init.session_id;
    let mut last_opts = init.opts;
    let compress = init.compress;

    let init_sid = subscribed_session
        .clone()
        .unwrap_or_else(|| engine.active_session_id());
    let init_since = init.since_seq;
    let eng_init = engine.clone();
    if let Ok(Ok(frames)) = tokio::task::spawn_blocking(move || {
        eng_init.subscribe_session_with_options(&init_sid, init_since, last_opts)
    })
    .await
    {
        if let Some((_, ServerEvent::Snapshot { snapshot })) = frames.first() {
            subscribed_session = Some(snapshot.session_id.clone());
        } else if subscribed_session.is_none() {
            subscribed_session = Some(engine.active_session_id());
        }
        for (seq, ev) in frames {
            if let Some(json) = serialize_ws_event(&ev, seq)
                && ws_tx
                    .send(encode_ws_outgoing(json, compress))
                    .await
                    .is_err()
            {
                return;
            }
        }
    }

    const LAG_RESYNC_COOLDOWN: Duration = Duration::from_millis(1500);
    let mut last_lag_resync: Option<Instant> = None;

    loop {
        tokio::select! {
            broadcast_res = rx.recv() => {
                match broadcast_res {
                    Ok((seq, ev)) => {
                        let should_send = match &ev {
                            ServerEvent::SessionsChanged
                            | ServerEvent::HostChanged
                            | ServerEvent::ApprovalRequested { .. }
                            | ServerEvent::ApprovalResolved { .. }
                            | ServerEvent::ElicitationRequested { .. }
                            | ServerEvent::ElicitationResolved { .. }
                            | ServerEvent::Error { .. } => true,
                            ServerEvent::Snapshot { snapshot } => {
                                subscribed_session.as_deref() == Some(snapshot.session_id.as_str())
                            }
                            ServerEvent::TimelinePatches { session_id, .. }
                            | ServerEvent::WorkersUpdated { session_id, .. } => {
                                subscribed_session.as_deref() == Some(session_id.as_str())
                            }
                        };
                        if should_send
                            && let Some(json) = serialize_ws_event(&ev, seq)
                            && ws_tx.send(encode_ws_outgoing(json, compress)).await.is_err()
                        {
                            break;
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                        // Rate-limit full snapshot resyncs and run snapshot assembly on the
                        // blocking pool so a slow link never stalls Tokio workers or loops.
                        if last_lag_resync
                            .is_some_and(|prev| prev.elapsed() < LAG_RESYNC_COOLDOWN)
                        {
                            continue;
                        }
                        if let Some(sid) = subscribed_session.clone() {
                            last_lag_resync = Some(Instant::now());
                            let eng_lag = engine.clone();
                            let opts_lag = last_opts;
                            if let Ok(Ok((snap, snap_seq))) = tokio::task::spawn_blocking(move || {
                                eng_lag.open_or_get_session_with_options_with_seq(&sid, opts_lag)
                            })
                            .await
                                && let Some(json) = serialize_ws_event(
                                    &ServerEvent::Snapshot {
                                        snapshot: Box::new(snap),
                                    },
                                    snap_seq,
                                )
                                && ws_tx.send(encode_ws_outgoing(json, compress)).await.is_err()
                            {
                                break;
                            }
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                }
            }
            incoming = ws_rx.next() => {
                match incoming {
                    Some(Ok(Message::Text(txt))) => {
                        match serde_json::from_str::<ClientCommand>(&txt) {
                            Ok(ClientCommand::Subscribe {
                                session_id,
                                since_seq,
                                limit_turns,
                                limit_items,
                                slim,
                            }) => {
                                subscribed_session = Some(session_id.clone());
                                let opts = SnapshotOptions {
                                    limit_turns,
                                    limit_items,
                                    slim,
                                };
                                last_opts = opts;
                                let eng_cmd = engine.clone();
                                let res = tokio::task::spawn_blocking(move || {
                                    eng_cmd.subscribe_session_with_options(&session_id, since_seq, opts)
                                })
                                .await;
                                match res {
                                    Ok(Ok(frames)) => {
                                        let mut failed = false;
                                        for (seq, ev) in frames {
                                            if let Some(json) = serialize_ws_event(&ev, seq)
                                                && ws_tx.send(encode_ws_outgoing(json, compress)).await.is_err()
                                            {
                                                failed = true;
                                                break;
                                            }
                                        }
                                        if failed {
                                            break;
                                        }
                                    }
                                    Ok(Err(message)) => {
                                        let err_ev = ServerEvent::Error {
                                            session_id: subscribed_session.clone(),
                                            message,
                                        };
                                        if let Ok(json) = serde_json::to_string(&err_ev) {
                                            let _ = ws_tx.send(Message::Text(json.into())).await;
                                        }
                                    }
                                    Err(err) => {
                                        let err_ev = ServerEvent::Error {
                                            session_id: subscribed_session.clone(),
                                            message: err.to_string(),
                                        };
                                        if let Ok(json) = serde_json::to_string(&err_ev) {
                                            let _ = ws_tx.send(Message::Text(json.into())).await;
                                        }
                                    }
                                }
                            }
                            Ok(cmd) => {
                                let eng_cmd = engine.clone();
                                let res = tokio::task::spawn_blocking(move || {
                                    eng_cmd.execute_command(cmd)
                                })
                                .await;
                                match res {
                                    Ok(Ok(Some(direct_ev))) => {
                                        if let Some(json) = serialize_ws_event(&direct_ev, engine.current_seq())
                                            && ws_tx.send(Message::Text(json.into())).await.is_err()
                                        {
                                            break;
                                        }
                                    }
                                    Ok(Ok(None)) => {}
                                    Ok(Err(message)) => {
                                        let err_ev = ServerEvent::Error {
                                            session_id: subscribed_session.clone(),
                                            message,
                                        };
                                        if let Ok(json) = serde_json::to_string(&err_ev) {
                                            let _ = ws_tx.send(Message::Text(json.into())).await;
                                        }
                                    }
                                    Err(err) => {
                                        let err_ev = ServerEvent::Error {
                                            session_id: subscribed_session.clone(),
                                            message: err.to_string(),
                                        };
                                        if let Ok(json) = serde_json::to_string(&err_ev) {
                                            let _ = ws_tx.send(Message::Text(json.into())).await;
                                        }
                                    }
                                }
                            }
                            Err(err) => {
                                let err_ev = ServerEvent::Error {
                                    session_id: subscribed_session.clone(),
                                    message: format!("invalid command JSON: {err}"),
                                };
                                if let Ok(json) = serde_json::to_string(&err_ev) {
                                    let _ = ws_tx.send(Message::Text(json.into())).await;
                                }
                            }
                        }
                    }
                    Some(Ok(Message::Close(_))) | None => break,
                    Some(Ok(_)) => {}
                    Some(Err(_)) => break,
                }
            }
        }
    }
}

// ─────────────────────────────── Node Configuration Management APIs ───────────────────────────────

fn verified_audit_caller(state: &AppState, headers: &HeaderMap) -> (String, bool) {
    if state.local_ipc
        && let Some(raw) = headers
            .get("x-anix-verified-caller")
            .and_then(|v| v.to_str().ok())
            .map(str::trim)
            .filter(|s| !s.is_empty())
    {
        let is_remote = raw != "local:admin";
        return (raw.to_owned(), is_remote);
    }
    ("local:web".to_owned(), false)
}

fn node_config_paths(state: &AppState) -> NodeConfigPaths {
    NodeConfigPaths::default_with_anix_path(state.engine.anix_config_path())
}

/// Strictly enforce that daemon-to-daemon secret export/bundle endpoints can NEVER be called from
/// a browser (`proxy.rs` strips `x-anix-verified-caller`; only `mesh_http` / `relay` stamp it after
/// PQ ML-DSA-65 + admin ACL verification).
fn require_daemon_peer_caller(state: &AppState, headers: &HeaderMap) -> Result<String, Response> {
    if state.local_ipc
        && let Some(raw) = headers
            .get("x-anix-verified-caller")
            .and_then(|v| v.to_str().ok())
            .map(str::trim)
            .filter(|s| !s.is_empty())
    {
        return Ok(raw.to_owned());
    }
    Err((
        StatusCode::FORBIDDEN,
        Json(serde_json::json!({
            "ok": false,
            "error": "daemon-to-daemon config bundle endpoints are restricted to authenticated Hive peers"
        })),
    )
        .into_response())
}

fn build_node_config_snapshot(state: &AppState) -> Result<NodeConfigSnapshot, String> {
    let paths = node_config_paths(state);
    let (defaults, providers) = read_anix_config_view(&paths.anix_config)?;
    let compact = read_anix_compact_view(&paths.anix_config)?;
    let models_toml = read_models_toml_raw(&paths.models_toml);
    let agent = state.engine.agent_prefs_view();
    let agents = list_agent_files(&paths.agents_dir);
    let sync_state = load_node_sync_state(&paths.sync_state);
    let snapshots = list_config_snapshots(&paths);
    let cluster_baseline =
        load_cluster_baseline(&paths.cluster_baseline).map(|b| b.to_redacted_view());
    let hive = state.hive.as_ref().map(|h| {
        let hive_path = anix_hive::resolve_default_config_path();
        let fallback_id = h.mesh_shared.node_id.as_str();
        read_hive_node_config(&hive_path, fallback_id).unwrap_or_else(|_| {
            workbench_core::node_config::HiveNodeConfigView {
                config_path: hive_path.display().to_string(),
                exists: false,
                node_id: fallback_id.to_owned(),
                spawner_enabled: true,
                spawner_max_agents: 8,
                ..Default::default()
            }
        })
    });
    let audit_recent = read_recent_config_audit(15);
    Ok(NodeConfigSnapshot {
        ok: true,
        config_path: paths.anix_config.display().to_string(),
        defaults,
        compact,
        models_toml,
        providers,
        agent,
        agents,
        sync_state,
        snapshots,
        cluster_baseline,
        hive,
        audit_recent,
    })
}

async fn api_config_get_node(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<TokenQuery>,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers, q.token.as_deref()) {
        return resp;
    }
    let st = state.clone();
    match tokio::task::spawn_blocking(move || build_node_config_snapshot(&st)).await {
        Ok(Ok(snap)) => Json(snap).into_response(),
        Ok(Err(err)) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({ "ok": false, "error": err })),
        )
            .into_response(),
        Err(err) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({ "ok": false, "error": err.to_string() })),
        )
            .into_response(),
    }
}

async fn api_config_update_providers(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<TokenQuery>,
    Json(req): Json<ProvidersUpdateRequest>,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers, q.token.as_deref()) {
        return resp;
    }
    let (caller, _) = verified_audit_caller(&state, &headers);
    let st = state.clone();
    let res = tokio::task::spawn_blocking(move || {
        let paths = node_config_paths(&st);
        let _ = capture_config_snapshot(&paths, "edit:providers", None);
        let summary = update_anix_config(&paths.anix_config, &req)?;
        append_config_audit(&caller, "providers", &summary);
        let _ = st.engine.reload_anix_providers(false);
        st.engine.spawn_models_refresh();
        let snap = build_node_config_snapshot(&st)?;
        Ok::<_, String>((summary, snap))
    })
    .await;

    *state.host_cache.write().await = None;
    match res {
        Ok(Ok((summary, snap))) => Json(serde_json::json!({
            "ok": true,
            "summary": summary,
            "config": snap,
        }))
        .into_response(),
        Ok(Err(err)) => (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "ok": false, "error": err })),
        )
            .into_response(),
        Err(err) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({ "ok": false, "error": err.to_string() })),
        )
            .into_response(),
    }
}

async fn api_config_test_providers(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<TokenQuery>,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers, q.token.as_deref()) {
        return resp;
    }
    let eng = state.engine.clone();
    let res = tokio::task::spawn_blocking(move || eng.reload_anix_providers(true)).await;
    *state.host_cache.write().await = None;
    match res {
        Ok(Ok(summary)) => Json(serde_json::json!({
            "ok": true,
            "provider_count": summary.provider_count,
            "model_count": summary.known_models.len(),
            "known_models": summary.known_models,
            "default_provider": summary.default_provider,
            "default_model": summary.default_model,
        }))
        .into_response(),
        Ok(Err(err)) => (
            StatusCode::BAD_GATEWAY,
            Json(serde_json::json!({ "ok": false, "error": err })),
        )
            .into_response(),
        Err(err) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({ "ok": false, "error": err.to_string() })),
        )
            .into_response(),
    }
}

#[derive(Debug, Deserialize)]
struct ProviderSyncRequest {
    provider_names: Vec<String>,
    target_nodes: Vec<String>,
    #[serde(default)]
    sync_defaults: bool,
}

async fn call_internal_json_on_remote_node(
    hive: &HiveWebState,
    node_id: &str,
    method: &str,
    api_path: &str,
    payload: &[u8],
) -> Result<Vec<u8>, String> {
    let shared = Arc::clone(&hive.mesh_shared);
    let target = node_id.to_owned();
    let direct_addr =
        tokio::task::spawn_blocking(move || anix_hive::resolve_node_http_addr(&shared, &target))
            .await
            .ok()
            .flatten();
    let relay_fallback = hive
        .mesh_shared
        .relay_client()
        .filter(|r| r.has_peer(node_id));

    if direct_addr.is_none() && relay_fallback.is_none() {
        return Err(format!("node `{node_id}` is unreachable"));
    }

    let clean_path = api_path.trim_start_matches('/');
    if let Some(ref addr) = direct_addr {
        let timeout = if relay_fallback.is_some() {
            Duration::from_secs(3)
        } else {
            Duration::from_secs(6)
        };
        if let Ok(Ok(tcp)) =
            tokio::time::timeout(timeout, tokio::net::TcpStream::connect(addr)).await
        {
            let sender_opt = if let Some(pq_cfg) = hive.mesh_shared.pq_config() {
                if let Ok(Ok(pq_stream)) =
                    tokio::time::timeout(Duration::from_secs(8), connect_pq_async(tcp, &pq_cfg))
                        .await
                    && let Ok((s, conn)) = hyper::client::conn::http1::handshake(
                        hyper_util::rt::TokioIo::new(pq_stream),
                    )
                    .await
                {
                    tokio::spawn(async move {
                        let _ = conn.await;
                    });
                    Some(s)
                } else {
                    None
                }
            } else if let Ok((s, conn)) =
                hyper::client::conn::http1::handshake(hyper_util::rt::TokioIo::new(tcp)).await
            {
                tokio::spawn(async move {
                    let _ = conn.await;
                });
                Some(s)
            } else {
                None
            };

            if let Some(mut sender) = sender_opt {
                let uri = format!("/v1/workbench/{clean_path}")
                    .parse::<Uri>()
                    .map_err(|e| format!("invalid URI: {e}"))?;
                let mut builder = hyper::Request::builder()
                    .method(method)
                    .uri(uri)
                    .header(header::CONTENT_TYPE, "application/json")
                    .header(header::CONNECTION, "close");
                if let Ok(hv) = HeaderValue::from_str(addr) {
                    builder = builder.header(header::HOST, hv);
                }
                if let Some(tok) = hive.mesh_shared.token() {
                    if let Ok(hv) = HeaderValue::from_str(&tok) {
                        builder = builder.header("x-hive-token", hv);
                    }
                    if let Ok(hv) = HeaderValue::from_str(&format!("Bearer {tok}")) {
                        builder = builder.header(header::AUTHORIZATION, hv);
                    }
                }
                let req = builder
                    .body(Body::from(payload.to_vec()))
                    .map_err(|e| format!("build request: {e}"))?;
                let resp = sender
                    .send_request(req)
                    .await
                    .map_err(|e| format!("request failed: {e}"))?;
                let status = resp.status();
                let body_bytes = axum::body::to_bytes(Body::new(resp.into_body()), 1024 * 1024)
                    .await
                    .unwrap_or_default();
                if status.is_success() {
                    return Ok(body_bytes.to_vec());
                }
                let msg = String::from_utf8_lossy(&body_bytes);
                return Err(format!("HTTP {}: {}", status.as_u16(), msg.trim()));
            }
        }
    }

    if let Some(relay) = relay_fallback {
        let resp = relay
            .tunnel_http(
                node_id,
                method.to_owned(),
                format!("/{clean_path}"),
                vec![("content-type".into(), "application/json".into())],
                payload.to_vec(),
                Duration::from_secs(20),
            )
            .await?;
        if (200..300).contains(&resp.status) {
            return Ok(resp.body);
        }
        let msg = String::from_utf8_lossy(&resp.body);
        return Err(format!("HTTP {}: {}", resp.status, msg.trim()));
    }

    Err(format!("failed connecting to `{node_id}`"))
}

async fn send_internal_json_to_remote_node(
    hive: &HiveWebState,
    node_id: &str,
    method: &str,
    api_path: &str,
    payload: &[u8],
) -> Result<(), String> {
    call_internal_json_on_remote_node(hive, node_id, method, api_path, payload)
        .await
        .map(|_| ())
}

/// Daemon-to-daemon provider sync: reads secrets from THIS daemon's `config.toml` and ships them
/// directly to target Hive nodes over APQT/1 or Blind-E2E Relay Tunnel (secrets never enter browser).
async fn api_config_sync_providers(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<TokenQuery>,
    Json(req): Json<ProviderSyncRequest>,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers, q.token.as_deref()) {
        return resp;
    }
    let Some(ref hive) = state.hive else {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({
                "ok": false,
                "error": "Hive Mesh is not enabled on this host"
            })),
        )
            .into_response();
    };
    if req.provider_names.is_empty() || req.target_nodes.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({
                "ok": false,
                "error": "select at least one provider and one target node"
            })),
        )
            .into_response();
    }

    let (caller, _) = verified_audit_caller(&state, &headers);
    let cfg_path = state.engine.anix_config_path();
    let names = req.provider_names.clone();
    let sync_defaults = req.sync_defaults;
    let payload_res = tokio::task::spawn_blocking(move || {
        let mut upserts = Vec::new();
        for name in &names {
            upserts.push(read_provider_for_daemon_sync(&cfg_path, name.trim())?);
        }
        let defaults = if sync_defaults {
            let (defs, _) = read_anix_config_view(&cfg_path)?;
            Some(AnixDefaultsView {
                model: defs.model,
                ..Default::default()
            })
        } else {
            None
        };
        serde_json::to_vec(&ProvidersUpdateRequest {
            defaults,
            upsert: upserts,
            delete: Vec::new(),
        })
        .map_err(|e| format!("encode sync payload: {e}"))
    })
    .await;

    let payload = match payload_res {
        Ok(Ok(bytes)) => bytes,
        Ok(Err(err)) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({ "ok": false, "error": err })),
            )
                .into_response();
        }
        Err(err) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({ "ok": false, "error": err.to_string() })),
            )
                .into_response();
        }
    };

    let mut results = Vec::new();
    let mut all_ok = true;
    for target in &req.target_nodes {
        let node = target.trim();
        if node.is_empty() || node == hive.mesh_shared.node_id {
            continue;
        }
        match send_internal_json_to_remote_node(hive, node, "PUT", "api/config/providers", &payload)
            .await
        {
            Ok(()) => results.push(serde_json::json!({ "node_id": node, "ok": true })),
            Err(err) => {
                all_ok = false;
                results.push(serde_json::json!({ "node_id": node, "ok": false, "error": err }));
            }
        }
    }

    let summary = format!(
        "sync [{}] -> [{}]",
        req.provider_names.join(","),
        req.target_nodes.join(",")
    );
    append_config_audit(&caller, "providers_sync", &summary);

    Json(serde_json::json!({
        "ok": all_ok,
        "results": results,
    }))
    .into_response()
}

async fn api_config_update_agent(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<TokenQuery>,
    Json(req): Json<AgentPrefsUpdateRequest>,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers, q.token.as_deref()) {
        return resp;
    }
    let (caller, _) = verified_audit_caller(&state, &headers);
    let st = state.clone();
    let res = tokio::task::spawn_blocking(move || {
        let paths = node_config_paths(&st);
        let _ = capture_config_snapshot(&paths, "edit:agent", None);
        let summary = st.engine.update_agent_prefs(&req)?;
        append_config_audit(&caller, "agent", &summary);
        let snap = build_node_config_snapshot(&st)?;
        Ok::<_, String>((summary, snap))
    })
    .await;

    *state.host_cache.write().await = None;
    match res {
        Ok(Ok((summary, snap))) => Json(serde_json::json!({
            "ok": true,
            "summary": summary,
            "config": snap,
        }))
        .into_response(),
        Ok(Err(err)) => (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "ok": false, "error": err })),
        )
            .into_response(),
        Err(err) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({ "ok": false, "error": err.to_string() })),
        )
            .into_response(),
    }
}

async fn api_config_update_hive(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<TokenQuery>,
    Json(req): Json<HiveNodeConfigUpdateRequest>,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers, q.token.as_deref()) {
        return resp;
    }
    let Some(ref hive) = state.hive else {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({
                "ok": false,
                "error": "embedded Hive is not active on this node"
            })),
        )
            .into_response();
    };
    let (caller, is_remote) = verified_audit_caller(&state, &headers);
    let reconcile_tx = hive.reconcile_tx.clone();
    let st = state.clone();
    let res = tokio::task::spawn_blocking(move || {
        let hive_path = anix_hive::resolve_default_config_path();
        let summary = update_hive_node_config(&hive_path, &req, is_remote)?;
        append_config_audit(&caller, "hive", &summary);
        if let Some(ref tx) = reconcile_tx {
            let _ = tx.send(Some(hive_path));
        }
        let snap = build_node_config_snapshot(&st)?;
        Ok::<_, String>((summary, snap))
    })
    .await;

    match res {
        Ok(Ok((summary, snap))) => Json(serde_json::json!({
            "ok": true,
            "summary": summary,
            "config": snap,
        }))
        .into_response(),
        Ok(Err(err)) => (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "ok": false, "error": err })),
        )
            .into_response(),
        Err(err) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({ "ok": false, "error": err.to_string() })),
        )
            .into_response(),
    }
}

async fn api_config_update_anix(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<TokenQuery>,
    Json(req): Json<AnixConfigUpdateRequest>,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers, q.token.as_deref()) {
        return resp;
    }
    let (caller, _) = verified_audit_caller(&state, &headers);
    let st = state.clone();
    let res = tokio::task::spawn_blocking(move || {
        let paths = node_config_paths(&st);
        let _ = capture_config_snapshot(&paths, "edit:anix", None);
        let mut parts = Vec::new();
        if let Some(ref defs) = req.defaults {
            let s = update_anix_config(
                &paths.anix_config,
                &ProvidersUpdateRequest {
                    defaults: Some(defs.clone()),
                    upsert: Vec::new(),
                    delete: Vec::new(),
                },
            )?;
            parts.push(s);
        }
        if let Some(ref comp) = req.compact {
            let s = update_anix_compact_config(&paths.anix_config, comp)?;
            parts.push(s);
        }
        if let Some(ref mt) = req.models_toml {
            write_models_toml_validated(&paths.models_toml, mt)?;
            parts.push("models.toml".to_owned());
        }
        let summary = if parts.is_empty() {
            "no-op".to_owned()
        } else {
            parts.join(", ")
        };
        append_config_audit(&caller, "anix", &summary);
        st.engine.reload_local_configs_from_disk();
        st.engine.spawn_models_refresh();
        let snap = build_node_config_snapshot(&st)?;
        Ok::<_, String>((summary, snap))
    })
    .await;

    *state.host_cache.write().await = None;
    match res {
        Ok(Ok((summary, snap))) => Json(serde_json::json!({
            "ok": true,
            "summary": summary,
            "config": snap,
        }))
        .into_response(),
        Ok(Err(err)) => (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "ok": false, "error": err })),
        )
            .into_response(),
        Err(err) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({ "ok": false, "error": err.to_string() })),
        )
            .into_response(),
    }
}

async fn api_config_put_agent_file(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(name): Path<String>,
    Query(q): Query<TokenQuery>,
    Json(req): Json<AgentFileUpdateRequest>,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers, q.token.as_deref()) {
        return resp;
    }
    let (caller, _) = verified_audit_caller(&state, &headers);
    let st = state.clone();
    let res = tokio::task::spawn_blocking(move || {
        let paths = node_config_paths(&st);
        let _ = capture_config_snapshot(&paths, &format!("edit:agent-file:{name}"), None);
        let saved = save_agent_file(&paths.agents_dir, &name, &req.content)?;
        let summary = format!("save:{saved}");
        append_config_audit(&caller, "agents", &summary);
        let snap = build_node_config_snapshot(&st)?;
        Ok::<_, String>((summary, snap))
    })
    .await;
    match res {
        Ok(Ok((summary, snap))) => Json(serde_json::json!({
            "ok": true,
            "summary": summary,
            "config": snap,
        }))
        .into_response(),
        Ok(Err(err)) => (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "ok": false, "error": err })),
        )
            .into_response(),
        Err(err) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({ "ok": false, "error": err.to_string() })),
        )
            .into_response(),
    }
}

async fn api_config_delete_agent_file(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(name): Path<String>,
    Query(q): Query<TokenQuery>,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers, q.token.as_deref()) {
        return resp;
    }
    let (caller, _) = verified_audit_caller(&state, &headers);
    let st = state.clone();
    let res = tokio::task::spawn_blocking(move || {
        let paths = node_config_paths(&st);
        let _ = capture_config_snapshot(&paths, &format!("delete:agent-file:{name}"), None);
        let removed = delete_agent_file(&paths.agents_dir, &name)?;
        let summary = if removed {
            format!("delete:{name}")
        } else {
            format!("missing:{name}")
        };
        append_config_audit(&caller, "agents", &summary);
        let snap = build_node_config_snapshot(&st)?;
        Ok::<_, String>((summary, snap))
    })
    .await;
    match res {
        Ok(Ok((summary, snap))) => Json(serde_json::json!({
            "ok": true,
            "summary": summary,
            "config": snap,
        }))
        .into_response(),
        Ok(Err(err)) => (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "ok": false, "error": err })),
        )
            .into_response(),
        Err(err) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({ "ok": false, "error": err.to_string() })),
        )
            .into_response(),
    }
}

async fn api_config_update_sync_policy(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<TokenQuery>,
    Json(policy): Json<NodeSyncPolicy>,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers, q.token.as_deref()) {
        return resp;
    }
    let (caller, _) = verified_audit_caller(&state, &headers);
    let st = state.clone();
    let res = tokio::task::spawn_blocking(move || {
        let paths = node_config_paths(&st);
        let mut sync_st = load_node_sync_state(&paths.sync_state);
        sync_st.policy = policy;
        sync_st.policy.normalize();
        save_node_sync_state(&paths.sync_state, &sync_st)?;
        let summary = format!(
            "auto_sync(anix={},providers={},agent={}) pinned_providers={} pinned_agents={} pin_shell={}",
            sync_st.policy.auto_sync_anix,
            sync_st.policy.auto_sync_providers,
            sync_st.policy.auto_sync_agent,
            sync_st.policy.pinned_providers.len(),
            sync_st.policy.pinned_agents.len(),
            sync_st.policy.pin_local_shell
        );
        append_config_audit(&caller, "sync_policy", &summary);
        let snap = build_node_config_snapshot(&st)?;
        Ok::<_, String>((summary, snap))
    })
    .await;
    match res {
        Ok(Ok((summary, snap))) => Json(serde_json::json!({
            "ok": true,
            "summary": summary,
            "config": snap,
        }))
        .into_response(),
        Ok(Err(err)) => (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "ok": false, "error": err })),
        )
            .into_response(),
        Err(err) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({ "ok": false, "error": err.to_string() })),
        )
            .into_response(),
    }
}

#[derive(Debug, Deserialize)]
struct RollbackConfigRequest {
    snapshot_id: String,
}

async fn api_config_rollback(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<TokenQuery>,
    Json(req): Json<RollbackConfigRequest>,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers, q.token.as_deref()) {
        return resp;
    }
    let (caller, _) = verified_audit_caller(&state, &headers);
    let st = state.clone();
    let res = tokio::task::spawn_blocking(move || {
        let paths = node_config_paths(&st);
        let summary = restore_config_snapshot(&paths, req.snapshot_id.trim())?;
        append_config_audit(&caller, "rollback", &summary);
        st.engine.reload_local_configs_from_disk();
        let snap = build_node_config_snapshot(&st)?;
        Ok::<_, String>((summary, snap))
    })
    .await;
    *state.host_cache.write().await = None;
    match res {
        Ok(Ok((summary, snap))) => Json(serde_json::json!({
            "ok": true,
            "summary": summary,
            "config": snap,
        }))
        .into_response(),
        Ok(Err(err)) => (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "ok": false, "error": err })),
        )
            .into_response(),
        Err(err) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({ "ok": false, "error": err.to_string() })),
        )
            .into_response(),
    }
}

async fn api_config_cluster_meta(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<TokenQuery>,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers, q.token.as_deref()) {
        return resp;
    }
    let st = state.clone();
    let meta = tokio::task::spawn_blocking(move || {
        let paths = node_config_paths(&st);
        load_cluster_baseline(&paths.cluster_baseline)
            .map(|b| b.meta())
            .unwrap_or_default()
    })
    .await
    .unwrap_or_default();
    Json(meta).into_response()
}

async fn api_config_cluster_get_bundle(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Response {
    if let Err(resp) = require_daemon_peer_caller(&state, &headers) {
        return resp;
    }
    let st = state.clone();
    match tokio::task::spawn_blocking(move || {
        let paths = node_config_paths(&st);
        load_cluster_baseline(&paths.cluster_baseline)
    })
    .await
    {
        Ok(Some(bundle)) => Json(bundle).into_response(),
        Ok(None) => (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({ "ok": false, "error": "no cluster baseline stored on this node" })),
        )
            .into_response(),
        Err(err) => (StatusCode::INTERNAL_SERVER_ERROR, err.to_string()).into_response(),
    }
}

async fn api_config_cluster_put_bundle(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(bundle): Json<ClusterConfigBundle>,
) -> Response {
    let caller = match require_daemon_peer_caller(&state, &headers) {
        Ok(c) => c,
        Err(resp) => return resp,
    };
    if bundle.rev == 0 {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "ok": false, "error": "cluster bundle rev must be >= 1" })),
        )
            .into_response();
    }
    let st = state.clone();
    let res = tokio::task::spawn_blocking(move || {
        let paths = node_config_paths(&st);
        let local_rev = load_cluster_baseline(&paths.cluster_baseline)
            .map(|b| b.rev)
            .unwrap_or(0);
        if bundle.rev < local_rev {
            return Ok::<_, String>((
                false,
                format!("ignored stale rev {} < {}", bundle.rev, local_rev),
            ));
        }
        save_cluster_baseline(&paths.cluster_baseline, &bundle)?;
        let mut sync_st = load_node_sync_state(&paths.sync_state);
        if sync_st.policy.any_auto_sync() && bundle.rev > sync_st.applied_cluster_rev {
            let (applied, summary) =
                apply_cluster_bundle_to_node(&paths, &bundle, &mut sync_st, None)?;
            if applied {
                append_config_audit(
                    &caller,
                    "cluster_autosync",
                    &format!("rev={} from={} ({summary})", bundle.rev, bundle.source_node),
                );
                st.engine.reload_local_configs_from_disk();
                return Ok((true, summary));
            }
        }
        Ok((false, format!("stored baseline rev={}", bundle.rev)))
    })
    .await;

    *state.host_cache.write().await = None;
    match res {
        Ok(Ok((applied, summary))) => Json(serde_json::json!({
            "ok": true,
            "applied": applied,
            "summary": summary,
        }))
        .into_response(),
        Ok(Err(err)) => (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "ok": false, "error": err })),
        )
            .into_response(),
        Err(err) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({ "ok": false, "error": err.to_string() })),
        )
            .into_response(),
    }
}

#[derive(Debug, Deserialize)]
struct InternalExportRequest {
    sections: ConfigSectionSelection,
    #[serde(default)]
    provider_names: Option<Vec<String>>,
    next_rev: u64,
}

async fn api_config_internal_export(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<InternalExportRequest>,
) -> Response {
    if let Err(resp) = require_daemon_peer_caller(&state, &headers) {
        return resp;
    }
    let st = state.clone();
    let res = tokio::task::spawn_blocking(move || {
        let paths = node_config_paths(&st);
        let self_id = st
            .hive
            .as_ref()
            .map(|h| h.mesh_shared.node_id.clone())
            .unwrap_or_else(|| "local".to_owned());
        let existing = load_cluster_baseline(&paths.cluster_baseline);
        export_node_config_bundle(
            &paths,
            &self_id,
            req.next_rev,
            req.sections,
            req.provider_names.as_deref(),
            existing.as_ref(),
        )
    })
    .await;
    match res {
        Ok(Ok(bundle)) => Json(bundle).into_response(),
        Ok(Err(err)) => (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "ok": false, "error": err })),
        )
            .into_response(),
        Err(err) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({ "ok": false, "error": err.to_string() })),
        )
            .into_response(),
    }
}

#[derive(Debug, Deserialize)]
struct ClusterPromoteRequest {
    /// Node whose validated local config is promoted to Cluster Baseline (defaults to this node).
    #[serde(default)]
    source_node_id: Option<String>,
    sections: ConfigSectionSelection,
    #[serde(default)]
    provider_names: Option<Vec<String>>,
    /// When `true` (default), verify providers on `source_node_id` via `anix models --json` before promoting.
    #[serde(default = "default_true_serde")]
    require_provider_test: bool,
    /// Optional explicit peer list to push to (defaults to all online Hive peers).
    #[serde(default)]
    target_nodes: Option<Vec<String>>,
}

fn default_true_serde() -> bool {
    true
}

/// Promote ANY node's validated config into the leaderless Cluster Baseline (`rev + 1`) and
/// distribute it daemon-to-daemon to online peers (respecting each peer's `auto_sync_*` & pins).
async fn api_config_cluster_promote(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<TokenQuery>,
    Json(req): Json<ClusterPromoteRequest>,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers, q.token.as_deref()) {
        return resp;
    }
    if !req.sections.any() {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({
                "ok": false,
                "error": "select at least one config section (anix, providers, or agent)"
            })),
        )
            .into_response();
    }

    let (caller, _) = verified_audit_caller(&state, &headers);
    let local_node_id = state
        .hive
        .as_ref()
        .map(|h| h.mesh_shared.node_id.clone())
        .unwrap_or_else(|| "local".to_owned());
    let source_node = req
        .source_node_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(&local_node_id)
        .to_owned();
    let source_is_local = source_node == local_node_id;

    // 1. Pre-flight provider validation on the source node so broken configs can never pollute the cluster!
    if req.sections.providers && req.require_provider_test {
        if source_is_local {
            let st_chk = state.clone();
            let has_local_provs = tokio::task::spawn_blocking(move || {
                let paths = node_config_paths(&st_chk);
                read_anix_config_view(&paths.anix_config)
                    .map(|(_, p)| !p.is_empty())
                    .unwrap_or(false)
            })
            .await
            .unwrap_or(false);
            if !has_local_provs {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(serde_json::json!({
                        "ok": false,
                        "error": format!("pre-flight check blocked promote: `{source_node}` has 0 configured providers")
                    })),
                )
                    .into_response();
            }
            let eng = state.engine.clone();
            match tokio::task::spawn_blocking(move || eng.reload_anix_providers(true)).await {
                Ok(Ok(summary))
                    if summary.provider_count > 0 && !summary.known_models.is_empty() => {}
                Ok(Ok(_)) => {
                    return (
                        StatusCode::BAD_REQUEST,
                        Json(serde_json::json!({
                            "ok": false,
                            "error": format!("pre-flight check blocked promote: `{source_node}` returned 0 working models")
                        })),
                    )
                        .into_response();
                }
                Ok(Err(err)) => {
                    return (
                        StatusCode::BAD_REQUEST,
                        Json(serde_json::json!({
                            "ok": false,
                            "error": format!("pre-flight provider test failed on `{source_node}`: {err}")
                        })),
                    )
                        .into_response();
                }
                Err(err) => {
                    return (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        Json(serde_json::json!({ "ok": false, "error": err.to_string() })),
                    )
                        .into_response();
                }
            }
        } else {
            let Some(ref hive) = state.hive else {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(serde_json::json!({ "ok": false, "error": "Hive Mesh is not enabled" })),
                )
                    .into_response();
            };
            match call_internal_json_on_remote_node(
                hive,
                &source_node,
                "POST",
                "api/config/providers/test",
                b"{}",
            )
            .await
            {
                Ok(bytes) => {
                    let v: serde_json::Value = serde_json::from_slice(&bytes).unwrap_or_default();
                    let pcount = v
                        .get("provider_count")
                        .and_then(|x| x.as_u64())
                        .unwrap_or(0);
                    let mcount = v.get("model_count").and_then(|x| x.as_u64()).unwrap_or(0);
                    if pcount == 0 || mcount == 0 {
                        return (
                            StatusCode::BAD_REQUEST,
                            Json(serde_json::json!({
                                "ok": false,
                                "error": format!("pre-flight check blocked promote: `{source_node}` has {pcount} provider(s) and {mcount} working model(s)")
                            })),
                        )
                            .into_response();
                    }
                }
                Err(err) => {
                    return (
                        StatusCode::BAD_REQUEST,
                        Json(serde_json::json!({
                            "ok": false,
                            "error": format!("pre-flight provider test failed on `{source_node}`: {err}")
                        })),
                    )
                        .into_response();
                }
            }
        }
    }

    // 2. Discover highest known cluster `rev` across local + online peers so `next_rev` is strictly monotonic.
    let st_for_rev = state.clone();
    let mut max_rev = tokio::task::spawn_blocking(move || {
        let paths = node_config_paths(&st_for_rev);
        load_cluster_baseline(&paths.cluster_baseline)
            .map(|b| b.rev)
            .unwrap_or(0)
    })
    .await
    .unwrap_or(0);

    let online_peers: Vec<String> = state
        .hive
        .as_ref()
        .map(|h| {
            h.mesh_shared
                .topology_snapshot()
                .peers
                .into_iter()
                .filter(|p| {
                    (p.endpoint.starts_with("anixh://") || p.endpoint.starts_with("anixr://"))
                        && !anix_hive::is_edge_device_peer(&p.id, &p.capabilities, &p.labels)
                })
                .map(|p| p.id)
                .collect()
        })
        .unwrap_or_default();

    if let Some(ref hive) = state.hive {
        for peer_id in &online_peers {
            if let Ok(bytes) = call_internal_json_on_remote_node(
                hive,
                peer_id,
                "GET",
                "api/config/cluster/meta",
                b"",
            )
            .await
                && let Ok(meta) = serde_json::from_slice::<ClusterConfigMeta>(&bytes)
            {
                max_rev = max_rev.max(meta.rev);
            }
        }
    }
    let next_rev = max_rev.saturating_add(1);

    // 3. Export daemon-to-daemon bundle from `source_node` (local OR remote!).
    let bundle_res: Result<ClusterConfigBundle, String> = if source_is_local {
        let st_exp = state.clone();
        let src = source_node.clone();
        let sec = req.sections;
        let pnames = req.provider_names.clone();
        tokio::task::spawn_blocking(move || {
            let paths = node_config_paths(&st_exp);
            let existing = load_cluster_baseline(&paths.cluster_baseline);
            export_node_config_bundle(
                &paths,
                &src,
                next_rev,
                sec,
                pnames.as_deref(),
                existing.as_ref(),
            )
        })
        .await
        .map_err(|e| e.to_string())
        .and_then(|r| r)
    } else {
        let Some(ref hive) = state.hive else {
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({ "ok": false, "error": "Hive Mesh is not enabled" })),
            )
                .into_response();
        };
        let export_body = serde_json::json!({
            "sections": req.sections,
            "provider_names": req.provider_names,
            "next_rev": next_rev,
        });
        let bytes = serde_json::to_vec(&export_body).unwrap_or_default();
        match call_internal_json_on_remote_node(
            hive,
            &source_node,
            "POST",
            "api/config/internal/export",
            &bytes,
        )
        .await
        {
            Ok(resp_bytes) => {
                let mut exported: ClusterConfigBundle = serde_json::from_slice(&resp_bytes)
                    .map_err(|e| format!("decode export bundle: {e}"))
                    .unwrap_or_default();
                if exported.rev == 0 {
                    Err(format!(
                        "invalid empty bundle exported from `{source_node}`"
                    ))
                } else {
                    let st_m = state.clone();
                    if let Ok(Some(existing)) = tokio::task::spawn_blocking(move || {
                        let paths = node_config_paths(&st_m);
                        load_cluster_baseline(&paths.cluster_baseline)
                    })
                    .await
                    {
                        if exported.anix.is_none() {
                            exported.anix = existing.anix;
                        }
                        if exported.providers.is_none() {
                            exported.providers = existing.providers;
                        }
                        if exported.agent.is_none() {
                            exported.agent = existing.agent;
                        }
                    }
                    Ok(exported)
                }
            }
            Err(err) => Err(format!(
                "failed exporting config from `{source_node}`: {err}"
            )),
        }
    };

    let bundle = match bundle_res {
        Ok(b) => b,
        Err(err) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({ "ok": false, "error": err })),
            )
                .into_response();
        }
    };

    // 4. Persist locally (and auto-apply locally if source was remote & local auto_sync is ON).
    let st_save = state.clone();
    let bundle_local = bundle.clone();
    let caller_local = caller.clone();
    let _ = tokio::task::spawn_blocking(move || {
        let paths = node_config_paths(&st_save);
        let _ = save_cluster_baseline(&paths.cluster_baseline, &bundle_local);
        let mut sync_st = load_node_sync_state(&paths.sync_state);
        if source_is_local {
            sync_st.applied_cluster_rev = bundle_local.rev;
            sync_st.applied_from_node = Some(bundle_local.source_node.clone());
            let _ = save_node_sync_state(&paths.sync_state, &sync_st);
        } else if sync_st.policy.any_auto_sync()
            && bundle_local.rev > sync_st.applied_cluster_rev
            && let Ok((true, summary)) =
                apply_cluster_bundle_to_node(&paths, &bundle_local, &mut sync_st, None)
        {
            append_config_audit(
                &caller_local,
                "cluster_autosync",
                &format!(
                    "rev={} from={} ({summary})",
                    bundle_local.rev, bundle_local.source_node
                ),
            );
            st_save.engine.reload_local_configs_from_disk();
        }
    })
    .await;

    // 5. Distribute bundle to online peers (each peer saves baseline & honors its own auto_sync/pins!).
    let payload = serde_json::to_vec(&bundle).unwrap_or_default();
    let push_targets: Vec<String> = req.target_nodes.unwrap_or(online_peers);
    let mut results = Vec::new();
    if let Some(ref hive) = state.hive {
        for peer in &push_targets {
            let p = peer.trim();
            if p.is_empty() || p == local_node_id {
                continue;
            }
            match call_internal_json_on_remote_node(
                hive,
                p,
                "PUT",
                "api/config/cluster/bundle",
                &payload,
            )
            .await
            {
                Ok(resp_bytes) => {
                    let v: serde_json::Value = serde_json::from_slice(&resp_bytes)
                        .unwrap_or_else(|_| serde_json::json!({}));
                    results.push(serde_json::json!({
                        "node_id": p,
                        "ok": true,
                        "applied": v.get("applied").and_then(|x| x.as_bool()).unwrap_or(false),
                        "summary": v.get("summary").and_then(|x| x.as_str()).unwrap_or("stored"),
                    }));
                }
                Err(err) => {
                    results.push(serde_json::json!({
                        "node_id": p,
                        "ok": false,
                        "error": err,
                    }));
                }
            }
        }
    }

    append_config_audit(
        &caller,
        "cluster_promote",
        &format!("rev={} source={}", bundle.rev, bundle.source_node),
    );
    *state.host_cache.write().await = None;

    let st_snap = state.clone();
    let snap = tokio::task::spawn_blocking(move || build_node_config_snapshot(&st_snap))
        .await
        .ok()
        .and_then(Result::ok);

    Json(serde_json::json!({
        "ok": true,
        "rev": bundle.rev,
        "source_node": bundle.source_node,
        "baseline": bundle.to_redacted_view(),
        "results": results,
        "config": snap,
    }))
    .into_response()
}

#[derive(Debug, Deserialize)]
struct ClusterApplyRequest {
    sections: ConfigSectionSelection,
}

/// Manually apply the latest Cluster Baseline (pulling from peers first if stale) to THIS node,
/// honoring all local pins (`pinned_providers`, `pinned_agents`, `pin_local_shell`).
async fn api_config_cluster_apply(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<TokenQuery>,
    Json(req): Json<ClusterApplyRequest>,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers, q.token.as_deref()) {
        return resp;
    }
    if !req.sections.any() {
        return (
            StatusCode::BAD_REQUEST,
            Json(
                serde_json::json!({ "ok": false, "error": "select at least one section to apply" }),
            ),
        )
            .into_response();
    }
    let (caller, _) = verified_audit_caller(&state, &headers);
    let _ = pull_fresher_cluster_baseline_from_peers(&state, false).await;

    let st = state.clone();
    let res = tokio::task::spawn_blocking(move || {
        let paths = node_config_paths(&st);
        let Some(bundle) = load_cluster_baseline(&paths.cluster_baseline) else {
            return Err("no Cluster Baseline exists yet — promote a validated node first".into());
        };
        let mut sync_st = load_node_sync_state(&paths.sync_state);
        let (applied, summary) =
            apply_cluster_bundle_to_node(&paths, &bundle, &mut sync_st, Some(req.sections))?;
        if applied {
            append_config_audit(
                &caller,
                "cluster_apply",
                &format!("rev={} from={} ({summary})", bundle.rev, bundle.source_node),
            );
            st.engine.reload_local_configs_from_disk();
        }
        let snap = build_node_config_snapshot(&st)?;
        Ok::<_, String>((applied, summary, snap))
    })
    .await;

    *state.host_cache.write().await = None;
    match res {
        Ok(Ok((applied, summary, snap))) => Json(serde_json::json!({
            "ok": true,
            "applied": applied,
            "summary": summary,
            "config": snap,
        }))
        .into_response(),
        Ok(Err(err)) => (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "ok": false, "error": err })),
        )
            .into_response(),
        Err(err) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({ "ok": false, "error": err.to_string() })),
        )
            .into_response(),
    }
}

/// Poll online Hive peers for a newer `ClusterConfigMeta.rev`, fetch the full bundle over
/// APQT/1 or Blind-E2E `anixr://` Relay, persist locally, and optionally auto-apply when
/// `auto_apply_if_enabled` is true and this node has `auto_sync_*` enabled.
async fn pull_fresher_cluster_baseline_from_peers(
    state: &AppState,
    auto_apply_if_enabled: bool,
) -> bool {
    let Some(ref hive) = state.hive else {
        return false;
    };
    let st_local = state.clone();
    let local_rev = tokio::task::spawn_blocking(move || {
        let paths = node_config_paths(&st_local);
        load_cluster_baseline(&paths.cluster_baseline)
            .map(|b| b.rev)
            .unwrap_or(0)
    })
    .await
    .unwrap_or(0);

    let peers: Vec<String> = hive
        .mesh_shared
        .topology_snapshot()
        .peers
        .into_iter()
        .filter(|p| {
            (p.endpoint.starts_with("anixh://") || p.endpoint.starts_with("anixr://"))
                && !anix_hive::is_edge_device_peer(&p.id, &p.capabilities, &p.labels)
        })
        .map(|p| p.id)
        .collect();

    let mut best_peer: Option<(String, u64)> = None;
    for peer_id in peers {
        if let Ok(bytes) =
            call_internal_json_on_remote_node(hive, &peer_id, "GET", "api/config/cluster/meta", b"")
                .await
            && let Ok(meta) = serde_json::from_slice::<ClusterConfigMeta>(&bytes)
            && meta.rev > local_rev
            && best_peer.as_ref().is_none_or(|(_, r)| meta.rev > *r)
        {
            best_peer = Some((peer_id, meta.rev));
        }
    }

    let Some((peer_id, _)) = best_peer else {
        return false;
    };

    let Ok(bytes) =
        call_internal_json_on_remote_node(hive, &peer_id, "GET", "api/config/cluster/bundle", b"")
            .await
    else {
        return false;
    };
    let Ok(bundle) = serde_json::from_slice::<ClusterConfigBundle>(&bytes) else {
        return false;
    };
    if bundle.rev <= local_rev {
        return false;
    }

    let st_apply = state.clone();
    let applied = tokio::task::spawn_blocking(move || {
        let paths = node_config_paths(&st_apply);
        if save_cluster_baseline(&paths.cluster_baseline, &bundle).is_err() {
            return false;
        }
        if !auto_apply_if_enabled {
            return true;
        }
        let mut sync_st = load_node_sync_state(&paths.sync_state);
        if sync_st.policy.any_auto_sync()
            && bundle.rev > sync_st.applied_cluster_rev
            && let Ok((true, summary)) =
                apply_cluster_bundle_to_node(&paths, &bundle, &mut sync_st, None)
        {
            append_config_audit(
                "autosync:daemon",
                "cluster_autosync",
                &format!(
                    "pulled rev={} via={} from={} ({summary})",
                    bundle.rev, peer_id, bundle.source_node
                ),
            );
            st_apply.engine.reload_local_configs_from_disk();
        }
        true
    })
    .await
    .unwrap_or(false);

    if applied {
        *state.host_cache.write().await = None;
    }
    applied
}

/// Lightweight background loop inside `anix-agent daemon` so offline/restarting nodes converge
/// automatically to the latest Cluster Baseline `rev` whenever `auto_sync_*` is enabled.
pub async fn run_cluster_config_autosync_loop(state: AppState, shutdown: Arc<AtomicBool>) {
    tokio::time::sleep(Duration::from_secs(8)).await;
    let mut ticker = tokio::time::interval(Duration::from_secs(45));
    loop {
        if shutdown.load(Ordering::Acquire) {
            break;
        }
        let _ = pull_fresher_cluster_baseline_from_peers(&state, true).await;
        ticker.tick().await;
    }
}

// ─────────────────────────────── Light / IoT Node Capability Protocol (Plan C) ───────────────────────────────

fn default_chat_timeout_sec() -> u64 {
    60
}

#[derive(Debug, Default, Deserialize)]
struct NodeDescribeQuery {
    #[serde(default)]
    token: Option<String>,
    #[serde(default, deserialize_with = "deserialize_opt_bool_lenient")]
    force: Option<bool>,
}

#[derive(Debug, Deserialize)]
struct HiveNodeChatRequest {
    message: String,
    #[serde(default)]
    target_cap: Option<String>,
    #[serde(default = "default_chat_timeout_sec")]
    timeout_sec: u64,
}

fn build_fallback_node_describe(
    node_id: &str,
    topo: &anix_hive::TopologySnapshot,
) -> (NodeDescribeSchema, bool, bool) {
    let peer = topo.peers.iter().find(|p| p.id == node_id);
    let (caps, labels, os, arch) = if let Some(p) = peer {
        (
            p.capabilities.clone(),
            p.labels.clone(),
            p.labels.get("os").cloned().unwrap_or_default(),
            p.labels.get("arch").cloned().unwrap_or_default(),
        )
    } else if topo.node_id == node_id {
        (
            topo.capabilities.clone(),
            topo.labels.clone(),
            topo.os.clone(),
            topo.arch.clone(),
        )
    } else {
        (Vec::new(), BTreeMap::new(), String::new(), String::new())
    };

    let describe_cap = format!("describe.{node_id}");
    let tool_cap = format!("tool.{node_id}");
    let has_describe = caps.iter().any(|c| c == &describe_cap);
    let has_tool = caps.iter().any(|c| c == &tool_cap);
    let runtime = labels.get("runtime").cloned().unwrap_or_default();
    let kind = labels
        .get("node_kind")
        .or_else(|| labels.get("kind"))
        .cloned()
        .unwrap_or_else(|| "iot".to_owned());

    let user_caps: Vec<String> = caps
        .iter()
        .filter(|c| {
            !c.starts_with("ping.")
                && !c.starts_with("describe.")
                && !c.starts_with("tool.")
                && !c.starts_with("spawn.")
                && !c.starts_with("exec.")
                && !c.starts_with("notify.")
        })
        .cloned()
        .collect();

    let schema = NodeDescribeSchema {
        schema_version: 1,
        node_id: node_id.to_owned(),
        kind,
        runtime,
        os,
        arch,
        supports_chat: true,
        supports_tool_direct: Some(has_tool),
        supports_history: None,
        supports_set_model: None,
        model: None,
        dialect: None,
        models: Vec::new(),
        labels,
        capabilities: user_caps,
        actions: Vec::new(),
    };
    (schema, has_describe, has_tool)
}

fn merge_describe_with_topology(
    mut parsed: NodeDescribeSchema,
    node_id: &str,
    fallback: &NodeDescribeSchema,
    has_tool_cap: bool,
) -> NodeDescribeSchema {
    if parsed.node_id.is_empty() {
        parsed.node_id = node_id.to_owned();
    }
    if parsed.runtime.is_empty() {
        parsed.runtime = fallback.runtime.clone();
    }
    if parsed.os.is_empty() {
        parsed.os = fallback.os.clone();
    }
    if parsed.arch.is_empty() {
        parsed.arch = fallback.arch.clone();
    }
    if parsed.labels.is_empty() {
        parsed.labels = fallback.labels.clone();
    }
    if parsed.capabilities.is_empty() {
        parsed.capabilities = fallback.capabilities.clone();
    }
    if parsed.supports_tool_direct.is_none() {
        parsed.supports_tool_direct = Some(has_tool_cap || !parsed.actions.is_empty());
    }
    parsed
}

async fn api_hive_node_describe(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(node_id): Path<String>,
    Query(q): Query<NodeDescribeQuery>,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers, q.token.as_deref()) {
        return resp;
    }
    let node_id = node_id.trim().to_owned();
    if node_id.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "ok": false, "error": "node_id is required" })),
        )
            .into_response();
    }
    let Some(ref hive) = state.hive else {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({
                "ok": false,
                "error": "Hive Mesh is not enabled on this server"
            })),
        )
            .into_response();
    };

    // Use the authenticated browser session and the gateway signing identity.
    // Unenrolled gateways have no trustworthy cluster scope, so skip disk caching.
    let chat_scope = hive.mesh_shared.pq_config().and_then(|pq| {
        let session = if state.auth_required {
            state
                .web_auth
                .verify_cookie_header(headers.get(header::COOKIE)?.to_str().ok()?)?
        } else {
            "local".to_owned()
        };
        let caller = (
            pq.cert.key_fingerprint().ok()?,
            &pq.cert.payload.node_id,
            session,
        );
        Some(serde_json::json!({
            "cluster_fp": pq.verifier.cluster_fp(),
            "caller": hive_auth::sha256_hex(&serde_json::to_vec(&caller).ok()?),
        }))
    });
    let topo = hive.mesh_shared.topology_snapshot();
    let (fallback_schema, has_describe, has_tool) = build_fallback_node_describe(&node_id, &topo);
    let should_probe = has_describe || q.force.unwrap_or(false);

    if !should_probe {
        return Json(serde_json::json!({
            "ok": true,
            "source": "fallback",
            "latency_ms": 0,
            "chat_scope": chat_scope,
            "schema": fallback_schema,
        }))
        .into_response();
    }

    let gateway = hive.gateway_inbox.clone();
    let wakeup = Arc::clone(&hive.mesh_shared.wakeup);
    let target = format!("cap://describe.{node_id}");
    let started = std::time::Instant::now();
    let probe = tokio::task::spawn_blocking(move || {
        anix_hive::cli::send_via_gateway_with_wakeup(
            &gateway,
            &target,
            "",
            true,
            8,
            Some("anix-web"),
            Some(wakeup.as_ref()),
        )
    })
    .await;
    let latency_ms = started.elapsed().as_millis() as u64;

    match probe {
        Ok(Ok((0, reply))) => match serde_json::from_str::<NodeDescribeSchema>(reply.trim()) {
            Ok(parsed) => {
                let merged =
                    merge_describe_with_topology(parsed, &node_id, &fallback_schema, has_tool);
                Json(serde_json::json!({
                    "ok": true,
                    "source": "describe",
                    "latency_ms": latency_ms,
                    "chat_scope": chat_scope,
                    "schema": merged,
                }))
                .into_response()
            }
            Err(err) => Json(serde_json::json!({
                "ok": true,
                "source": "fallback",
                "latency_ms": latency_ms,
                "describe_error": format!("invalid describe JSON: {err}"),
                "chat_scope": chat_scope,
                "schema": fallback_schema,
            }))
            .into_response(),
        },
        Ok(Ok((code, reply))) => Json(serde_json::json!({
            "ok": true,
            "source": "fallback",
            "latency_ms": latency_ms,
            "describe_error": if reply.trim().is_empty() {
                format!("describe exited with code {code}")
            } else {
                reply
            },
            "chat_scope": chat_scope,
            "schema": fallback_schema,
        }))
        .into_response(),
        Ok(Err(err)) => Json(serde_json::json!({
            "ok": true,
            "source": "fallback",
            "latency_ms": latency_ms,
            "describe_error": err,
            "chat_scope": chat_scope,
            "schema": fallback_schema,
        }))
        .into_response(),
        Err(err) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({ "ok": false, "error": err.to_string() })),
        )
            .into_response(),
    }
}

async fn api_hive_node_tool(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(node_id): Path<String>,
    Query(q): Query<TokenQuery>,
    Json(req): Json<ToolInvokeRequest>,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers, q.token.as_deref()) {
        return resp;
    }
    let node_id = node_id.trim().to_owned();
    let tool_name = req.tool.trim().to_owned();
    if node_id.is_empty() || tool_name.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({
                "ok": false,
                "error": "node_id and tool name are required"
            })),
        )
            .into_response();
    }
    let Some(ref hive) = state.hive else {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({
                "ok": false,
                "error": "Hive Mesh is not enabled on this server"
            })),
        )
            .into_response();
    };

    let args = if req.args.is_null() {
        serde_json::json!({})
    } else {
        req.args
    };
    let payload = serde_json::to_string(&ToolInvokeRequest {
        tool: tool_name,
        args,
        timeout_sec: None,
    })
    .expect("JSON tool arguments");

    let gateway = hive.gateway_inbox.clone();
    let wakeup = Arc::clone(&hive.mesh_shared.wakeup);
    let target = format!("cap://tool.{node_id}");
    let timeout_sec = req.timeout_sec.unwrap_or(15).clamp(1, 60);
    let started = std::time::Instant::now();
    match tokio::task::spawn_blocking(move || {
        anix_hive::cli::send_via_gateway_with_wakeup(
            &gateway,
            &target,
            &payload,
            true,
            timeout_sec,
            Some("anix-web"),
            Some(wakeup.as_ref()),
        )
    })
    .await
    {
        Ok(Ok((exit_code, reply))) => {
            let latency_ms = started.elapsed().as_millis() as u64;
            let parsed = serde_json::from_str::<serde_json::Value>(reply.trim()).ok();
            Json(ToolInvokeResponse {
                ok: Some(exit_code == 0),
                exit_code: Some(exit_code),
                latency_ms: Some(latency_ms),
                raw: Some(reply),
                result: Some(parsed.unwrap_or_default()),
                ..Default::default()
            })
            .into_response()
        }
        Ok(Err(err)) => (
            StatusCode::BAD_GATEWAY,
            Json(ToolInvokeResponse {
                ok: Some(false),
                latency_ms: Some(started.elapsed().as_millis() as u64),
                error: Some(err),
                ..Default::default()
            }),
        )
            .into_response(),
        Err(err) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({ "ok": false, "error": err.to_string() })),
        )
            .into_response(),
    }
}

async fn api_hive_node_chat(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(node_id): Path<String>,
    Query(q): Query<TokenQuery>,
    Json(req): Json<HiveNodeChatRequest>,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers, q.token.as_deref()) {
        return resp;
    }
    let node_id = node_id.trim().to_owned();
    let msg = req.message.trim().to_owned();
    if node_id.is_empty() || msg.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({
                "ok": false,
                "error": "node_id and message are required"
            })),
        )
            .into_response();
    }
    let Some(ref hive) = state.hive else {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({
                "ok": false,
                "error": "Hive Mesh is not enabled on this server"
            })),
        )
            .into_response();
    };

    let target = req
        .target_cap
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|cap| {
            if cap.starts_with("cap://") || cap.starts_with("peer://") {
                cap.to_owned()
            } else {
                format!("cap://{cap}")
            }
        })
        .unwrap_or_else(|| format!("peer://{node_id}"));

    let gateway = hive.gateway_inbox.clone();
    let wakeup = Arc::clone(&hive.mesh_shared.wakeup);
    let target_for_resp = target.clone();
    let timeout_sec = req.timeout_sec.clamp(1, 120);
    let started = std::time::Instant::now();
    match tokio::task::spawn_blocking(move || {
        anix_hive::cli::send_via_gateway_with_wakeup(
            &gateway,
            &target,
            &msg,
            true,
            timeout_sec,
            Some("anix-web"),
            Some(wakeup.as_ref()),
        )
    })
    .await
    {
        Ok(Ok((exit_code, reply))) => Json(serde_json::json!({
            "ok": exit_code == 0,
            "exit_code": exit_code,
            "latency_ms": started.elapsed().as_millis() as u64,
            "target": target_for_resp,
            "reply": reply,
        }))
        .into_response(),
        Ok(Err(err)) => (
            StatusCode::BAD_GATEWAY,
            Json(serde_json::json!({
                "ok": false,
                "latency_ms": started.elapsed().as_millis() as u64,
                "target": target_for_resp,
                "error": err,
            })),
        )
            .into_response(),
        Err(err) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({ "ok": false, "error": err.to_string() })),
        )
            .into_response(),
    }
}

async fn api_hive_node_ping(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(node_id): Path<String>,
    Query(q): Query<TokenQuery>,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers, q.token.as_deref()) {
        return resp;
    }
    let node_id = node_id.trim().to_owned();
    if node_id.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "ok": false, "error": "node_id is required" })),
        )
            .into_response();
    }
    let Some(ref hive) = state.hive else {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({
                "ok": false,
                "error": "Hive Mesh is not enabled on this server"
            })),
        )
            .into_response();
    };

    let gateway = hive.gateway_inbox.clone();
    let wakeup = Arc::clone(&hive.mesh_shared.wakeup);
    let target = format!("cap://ping.{node_id}");
    let started = std::time::Instant::now();
    match tokio::task::spawn_blocking(move || {
        anix_hive::cli::send_via_gateway_with_wakeup(
            &gateway,
            &target,
            "ping",
            true,
            8,
            Some("anix-web"),
            Some(wakeup.as_ref()),
        )
    })
    .await
    {
        Ok(Ok((exit_code, reply))) => Json(serde_json::json!({
            "ok": exit_code == 0,
            "exit_code": exit_code,
            "latency_ms": started.elapsed().as_millis() as u64,
            "reply": reply,
        }))
        .into_response(),
        Ok(Err(err)) => (
            StatusCode::BAD_GATEWAY,
            Json(serde_json::json!({
                "ok": false,
                "latency_ms": started.elapsed().as_millis() as u64,
                "error": err,
            })),
        )
            .into_response(),
        Err(err) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({ "ok": false, "error": err.to_string() })),
        )
            .into_response(),
    }
}

// ─────────────────────────────── Fleet Version Matrix & Push Upgrade APIs ───────────────────────────────

#[derive(Debug, Default, Deserialize)]
struct FleetLatestQuery {
    #[serde(default)]
    token: Option<String>,
    #[serde(default, deserialize_with = "deserialize_opt_bool_lenient")]
    refresh: Option<bool>,
}

#[derive(Debug, Default, Deserialize)]
struct FleetMatrixQuery {
    #[serde(default)]
    token: Option<String>,
    #[serde(default, deserialize_with = "deserialize_opt_bool_lenient")]
    refresh_latest: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct FleetNodeInfo {
    ok: bool,
    node_id: String,
    version: String,
    target: String,
    os: String,
    arch: String,
    install_prefix: String,
    config_applied_rev: u64,
    cluster_baseline_rev: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    applied_from_node: Option<String>,
    auto_sync_anix: bool,
    auto_sync_providers: bool,
    auto_sync_agent: bool,
    pinned_count: usize,
    uptime_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct FleetMatrixNode {
    node_id: String,
    is_local: bool,
    online: bool,
    fleet_supported: bool,
    scheme: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    target: Option<String>,
    os: String,
    arch: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    install_prefix: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    config_applied_rev: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    cluster_baseline_rev: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    applied_from_node: Option<String>,
    auto_sync_anix: bool,
    auto_sync_providers: bool,
    auto_sync_agent: bool,
    pinned_count: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    uptime_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

#[derive(Debug, Deserialize)]
struct FleetUpgradeChunkRequest {
    upload_id: String,
    filename: String,
    offset: u64,
    total_bytes: u64,
    data_b64: String,
}

#[derive(Debug, Deserialize)]
struct FleetUpgradeApplyRequest {
    upload_id: String,
    filename: String,
    sha256: String,
    #[serde(default = "default_true_serde")]
    restart_daemon: bool,
    #[serde(default)]
    restart_web: bool,
}

#[derive(Debug, Deserialize)]
struct FleetPushUpgradeRequest {
    #[serde(default)]
    tag: Option<String>,
    nodes: Vec<String>,
    #[serde(default = "default_true_serde")]
    restart_daemon: bool,
    #[serde(default)]
    restart_web: bool,
}

#[derive(Debug, Clone, Serialize)]
struct FleetPushNodeResult {
    node_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    target: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    prev_version: Option<String>,
    ok: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    installed_path: Option<String>,
    bytes_pushed: u64,
    duration_ms: u64,
    restart_scheduled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

fn build_local_fleet_info(state: &AppState) -> FleetNodeInfo {
    let paths = node_config_paths(state);
    let sync_st = load_node_sync_state(&paths.sync_state);
    let baseline_rev = load_cluster_baseline(&paths.cluster_baseline)
        .map(|b| b.rev)
        .unwrap_or(0);
    let (node_id, uptime_ms) = if let Some(ref hive) = state.hive {
        let topo = hive.mesh_shared.topology_snapshot();
        (topo.node_id, topo.uptime_ms)
    } else {
        ("local".to_owned(), 0)
    };
    let install_prefix = fleet::resolve_install_prefix()
        .map(|p| p.display().to_string())
        .unwrap_or_default();

    FleetNodeInfo {
        ok: true,
        node_id,
        version: workbench_proto::APP_VERSION.to_owned(),
        target: fleet::detect_current_target().to_owned(),
        os: std::env::consts::OS.to_owned(),
        arch: std::env::consts::ARCH.to_owned(),
        install_prefix,
        config_applied_rev: sync_st.applied_cluster_rev,
        cluster_baseline_rev: baseline_rev,
        applied_from_node: sync_st.applied_from_node,
        auto_sync_anix: sync_st.policy.auto_sync_anix,
        auto_sync_providers: sync_st.policy.auto_sync_providers,
        auto_sync_agent: sync_st.policy.auto_sync_agent,
        pinned_count: sync_st.policy.pinned_providers.len() + sync_st.policy.pinned_agents.len(),
        uptime_ms,
    }
}

async fn api_fleet_info(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<TokenQuery>,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers, q.token.as_deref()) {
        return resp;
    }
    let st = state.clone();
    match tokio::task::spawn_blocking(move || build_local_fleet_info(&st)).await {
        Ok(info) => Json(info).into_response(),
        Err(err) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({ "ok": false, "error": err.to_string() })),
        )
            .into_response(),
    }
}

async fn api_fleet_latest(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<FleetLatestQuery>,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers, q.token.as_deref()) {
        return resp;
    }
    let refresh = q.refresh.unwrap_or(false);
    let res = tokio::task::spawn_blocking(move || {
        let cached_tags = fleet::list_cached_tags();
        match fleet::resolve_latest_github_tag(fleet::DEFAULT_AGENT_REPO, refresh) {
            Ok(tag) => (Some(tag), cached_tags, None),
            Err(err) => (None, cached_tags, Some(err)),
        }
    })
    .await;

    match res {
        Ok((latest_tag, cached_tags, error)) => Json(serde_json::json!({
            "ok": true,
            "latest_tag": latest_tag,
            "current_version": workbench_proto::APP_VERSION,
            "cached_tags": cached_tags,
            "error": error,
        }))
        .into_response(),
        Err(err) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({ "ok": false, "error": err.to_string() })),
        )
            .into_response(),
    }
}

async fn api_fleet_matrix(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<FleetMatrixQuery>,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers, q.token.as_deref()) {
        return resp;
    }

    let refresh_latest = q.refresh_latest.unwrap_or(false);
    let st_local = state.clone();
    let local_bundle = tokio::task::spawn_blocking(move || {
        let local_info = build_local_fleet_info(&st_local);
        let cached_tags = fleet::list_cached_tags();
        let latest_tag = if refresh_latest {
            fleet::resolve_latest_github_tag(fleet::DEFAULT_AGENT_REPO, true).ok()
        } else {
            fleet::cached_latest_github_tag()
        };
        (local_info, cached_tags, latest_tag)
    })
    .await;

    let (local_info, cached_tags, latest_tag) = match local_bundle {
        Ok(v) => v,
        Err(err) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({ "ok": false, "error": err.to_string() })),
            )
                .into_response();
        }
    };

    let local_node_id = local_info.node_id.clone();
    let mut max_baseline_rev = local_info.cluster_baseline_rev;

    let mut nodes: Vec<FleetMatrixNode> = vec![FleetMatrixNode {
        node_id: local_info.node_id.clone(),
        is_local: true,
        online: true,
        fleet_supported: true,
        scheme: "local".to_owned(),
        version: Some(local_info.version),
        target: Some(local_info.target),
        os: local_info.os,
        arch: local_info.arch,
        install_prefix: Some(local_info.install_prefix),
        config_applied_rev: Some(local_info.config_applied_rev),
        cluster_baseline_rev: Some(local_info.cluster_baseline_rev),
        applied_from_node: local_info.applied_from_node,
        auto_sync_anix: local_info.auto_sync_anix,
        auto_sync_providers: local_info.auto_sync_providers,
        auto_sync_agent: local_info.auto_sync_agent,
        pinned_count: local_info.pinned_count,
        uptime_ms: Some(local_info.uptime_ms),
        error: None,
    }];

    if let Some(ref hive) = state.hive {
        let topo = hive.mesh_shared.topology_snapshot();
        let workbench_peers: Vec<_> = topo
            .peers
            .into_iter()
            .filter(|p| {
                p.id != local_node_id
                    && (p.endpoint.starts_with("anixh://") || p.endpoint.starts_with("anixr://"))
                    && !anix_hive::is_edge_device_peer(&p.id, &p.capabilities, &p.labels)
            })
            .collect();

        let hive_cloned = hive.clone();
        let peer_rows: Vec<FleetMatrixNode> = stream::iter(workbench_peers)
            .map(move |peer| {
                let hive_ref = hive_cloned.clone();
                async move {
                    let fallback_os = peer.labels.get("os").cloned().unwrap_or_default();
                    let fallback_arch = peer.labels.get("arch").cloned().unwrap_or_default();
                    let inferred_target =
                        fleet::infer_target_from_os_arch(&fallback_os, &fallback_arch)
                            .map(ToOwned::to_owned);
                    let scheme = peer.scheme.clone();
                    match call_internal_json_on_remote_node(
                        &hive_ref,
                        &peer.id,
                        "GET",
                        "api/fleet/info",
                        b"",
                    )
                    .await
                    {
                        Ok(bytes) => match serde_json::from_slice::<FleetNodeInfo>(&bytes) {
                            Ok(info) => FleetMatrixNode {
                                node_id: peer.id,
                                is_local: false,
                                online: true,
                                fleet_supported: true,
                                scheme,
                                version: Some(info.version),
                                target: Some(info.target),
                                os: info.os,
                                arch: info.arch,
                                install_prefix: Some(info.install_prefix),
                                config_applied_rev: Some(info.config_applied_rev),
                                cluster_baseline_rev: Some(info.cluster_baseline_rev),
                                applied_from_node: info.applied_from_node,
                                auto_sync_anix: info.auto_sync_anix,
                                auto_sync_providers: info.auto_sync_providers,
                                auto_sync_agent: info.auto_sync_agent,
                                pinned_count: info.pinned_count,
                                uptime_ms: Some(info.uptime_ms),
                                error: None,
                            },
                            Err(err) => FleetMatrixNode {
                                node_id: peer.id,
                                is_local: false,
                                online: true,
                                fleet_supported: false,
                                scheme,
                                version: None,
                                target: inferred_target,
                                os: fallback_os,
                                arch: fallback_arch,
                                install_prefix: None,
                                config_applied_rev: None,
                                cluster_baseline_rev: None,
                                applied_from_node: None,
                                auto_sync_anix: false,
                                auto_sync_providers: false,
                                auto_sync_agent: false,
                                pinned_count: 0,
                                uptime_ms: None,
                                error: Some(format!("decode fleet info: {err}")),
                            },
                        },
                        Err(err) => {
                            let is_old_node = err.starts_with("HTTP 404");
                            FleetMatrixNode {
                                node_id: peer.id,
                                is_local: false,
                                online: is_old_node,
                                fleet_supported: false,
                                scheme,
                                version: None,
                                target: inferred_target,
                                os: fallback_os,
                                arch: fallback_arch,
                                install_prefix: None,
                                config_applied_rev: None,
                                cluster_baseline_rev: None,
                                applied_from_node: None,
                                auto_sync_anix: false,
                                auto_sync_providers: false,
                                auto_sync_agent: false,
                                pinned_count: 0,
                                uptime_ms: None,
                                error: Some(if is_old_node {
                                    "pre-fleet version (upgrade once to enable remote push)"
                                        .to_owned()
                                } else {
                                    err
                                }),
                            }
                        }
                    }
                }
            })
            .buffer_unordered(4)
            .collect()
            .await;

        for row in &peer_rows {
            if let Some(rev) = row.cluster_baseline_rev {
                max_baseline_rev = max_baseline_rev.max(rev);
            }
        }
        nodes.extend(peer_rows);
    }

    // Keep local node first, remote peers sorted deterministically by node_id.
    if nodes.len() > 1 {
        nodes[1..].sort_by(|a, b| a.node_id.cmp(&b.node_id));
    }

    Json(serde_json::json!({
        "ok": true,
        "local_node_id": local_node_id,
        "cluster_baseline_rev": max_baseline_rev,
        "latest_tag": latest_tag,
        "cached_tags": cached_tags,
        "nodes": nodes,
    }))
    .into_response()
}

async fn api_fleet_upgrade_chunk(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<TokenQuery>,
    Json(req): Json<FleetUpgradeChunkRequest>,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers, q.token.as_deref()) {
        return resp;
    }
    let res = tokio::task::spawn_blocking(move || {
        fleet::stage_upload_chunk(
            &req.upload_id,
            &req.filename,
            req.offset,
            req.total_bytes,
            &req.data_b64,
        )
    })
    .await;

    match res {
        Ok(Ok(staged)) => Json(staged).into_response(),
        Ok(Err(err)) => (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "ok": false, "error": err })),
        )
            .into_response(),
        Err(err) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({ "ok": false, "error": err.to_string() })),
        )
            .into_response(),
    }
}

async fn api_fleet_upgrade_apply(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<TokenQuery>,
    Json(req): Json<FleetUpgradeApplyRequest>,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers, q.token.as_deref()) {
        return resp;
    }
    let (caller, _) = verified_audit_caller(&state, &headers);
    let restart_daemon = req.restart_daemon;
    let restart_web = req.restart_web;
    let res = tokio::task::spawn_blocking(move || {
        let applied = fleet::apply_staged_upgrade(
            &req.upload_id,
            &req.filename,
            &req.sha256,
            None,
            restart_daemon,
            restart_web,
        )?;
        let short_sha: String = applied.sha256.chars().take(12).collect();
        append_config_audit(
            &caller,
            "fleet_upgrade",
            &format!(
                "prev={} installed={} sha256={} restart_daemon={} restart_web={}",
                applied.prev_version,
                applied.installed_path,
                short_sha,
                restart_daemon,
                restart_web
            ),
        );
        Ok::<_, String>(applied)
    })
    .await;

    match res {
        Ok(Ok(applied)) => Json(applied).into_response(),
        Ok(Err(err)) => (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "ok": false, "error": err })),
        )
            .into_response(),
        Err(err) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({ "ok": false, "error": err.to_string() })),
        )
            .into_response(),
    }
}

async fn api_fleet_push_upgrade(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<TokenQuery>,
    Json(req): Json<FleetPushUpgradeRequest>,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers, q.token.as_deref()) {
        return resp;
    }

    let (caller, _) = verified_audit_caller(&state, &headers);
    let local_node_id = state
        .hive
        .as_ref()
        .map(|h| h.mesh_shared.node_id.clone())
        .unwrap_or_else(|| "local".to_owned());

    // Deduplicate requested node IDs while scheduling remote nodes BEFORE the local admin node
    // (so if `restart_daemon` or `restart_web` is set on the local node, it finishes pushing all
    // remote nodes before restarting itself).
    let mut seen = BTreeSet::new();
    let mut remote_nodes: Vec<String> = Vec::new();
    let mut include_local = false;
    for raw in &req.nodes {
        let nid = raw.trim();
        if nid.is_empty() {
            continue;
        }
        let canonical = if nid == "local" || nid == local_node_id {
            local_node_id.as_str()
        } else {
            nid
        };
        if !seen.insert(canonical.to_owned()) {
            continue;
        }
        if canonical == local_node_id {
            include_local = true;
        } else {
            remote_nodes.push(canonical.to_owned());
        }
    }
    if remote_nodes.is_empty() && !include_local {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({
                "ok": false,
                "error": "select at least one node to upgrade"
            })),
        )
            .into_response();
    }

    // 1. Resolve target release tag on this admin node.
    let raw_tag = req.tag.clone();
    let tag_res = tokio::task::spawn_blocking(move || match raw_tag {
        Some(ref t) if !t.trim().is_empty() => fleet::normalize_release_tag(t),
        _ => fleet::resolve_latest_github_tag(fleet::DEFAULT_AGENT_REPO, false),
    })
    .await;
    let tag = match tag_res {
        Ok(Ok(t)) => t,
        Ok(Err(err)) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({ "ok": false, "error": err })),
            )
                .into_response();
        }
        Err(err) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({ "ok": false, "error": err.to_string() })),
            )
                .into_response();
        }
    };

    // 2. Probe target triple + current version for each requested node.
    struct NodePlan {
        node_id: String,
        is_local: bool,
        target: String,
        prev_version: String,
    }
    let mut plans: Vec<NodePlan> = Vec::new();
    let mut results: Vec<FleetPushNodeResult> = Vec::new();

    for nid in remote_nodes {
        let Some(ref hive) = state.hive else {
            results.push(FleetPushNodeResult {
                node_id: nid,
                target: None,
                prev_version: None,
                ok: false,
                installed_path: None,
                bytes_pushed: 0,
                duration_ms: 0,
                restart_scheduled: false,
                error: Some("Hive Mesh is not active on this server".to_owned()),
            });
            continue;
        };
        match call_internal_json_on_remote_node(hive, &nid, "GET", "api/fleet/info", b"").await {
            Ok(bytes) => match serde_json::from_slice::<FleetNodeInfo>(&bytes) {
                Ok(info) => {
                    plans.push(NodePlan {
                        node_id: nid,
                        is_local: false,
                        target: info.target,
                        prev_version: info.version,
                    });
                }
                Err(err) => results.push(FleetPushNodeResult {
                    node_id: nid,
                    target: None,
                    prev_version: None,
                    ok: false,
                    installed_path: None,
                    bytes_pushed: 0,
                    duration_ms: 0,
                    restart_scheduled: false,
                    error: Some(format!("invalid fleet info response: {err}")),
                }),
            },
            Err(err) => results.push(FleetPushNodeResult {
                node_id: nid,
                target: None,
                prev_version: None,
                ok: false,
                installed_path: None,
                bytes_pushed: 0,
                duration_ms: 0,
                restart_scheduled: false,
                error: Some(if err.starts_with("HTTP 404") {
                    "target node is running a pre-fleet version without `/api/fleet/upgrade/*`"
                        .to_owned()
                } else {
                    err
                }),
            }),
        }
    }

    if include_local {
        plans.push(NodePlan {
            node_id: local_node_id.clone(),
            is_local: true,
            target: fleet::detect_current_target().to_owned(),
            prev_version: workbench_proto::APP_VERSION.to_owned(),
        });
    }

    // 3. Download + SHA-256 verify each unique target archive ONCE into bounded local cache.
    let unique_targets: BTreeSet<String> = plans.iter().map(|p| p.target.clone()).collect();
    let mut cached_assets: HashMap<String, Result<fleet::CachedReleaseAsset, String>> =
        HashMap::new();
    for target in unique_targets {
        let tag_c = tag.clone();
        let target_c = target.clone();
        let asset_res = tokio::task::spawn_blocking(move || {
            fleet::ensure_cached_release_asset(fleet::DEFAULT_AGENT_REPO, &tag_c, &target_c)
        })
        .await
        .map_err(|e| e.to_string())
        .and_then(|r| r);
        cached_assets.insert(target, asset_res);
    }

    // 4. Push chunks + apply on remote nodes first, then apply locally if requested.
    use base64::Engine as _;
    let b64 = base64::engine::general_purpose::STANDARD;

    for plan in plans {
        let started = Instant::now();
        let asset = match cached_assets.get(&plan.target) {
            Some(Ok(a)) => a.clone(),
            Some(Err(err)) => {
                results.push(FleetPushNodeResult {
                    node_id: plan.node_id,
                    target: Some(plan.target),
                    prev_version: Some(plan.prev_version),
                    ok: false,
                    installed_path: None,
                    bytes_pushed: 0,
                    duration_ms: started.elapsed().as_millis() as u64,
                    restart_scheduled: false,
                    error: Some(err.clone()),
                });
                continue;
            }
            None => continue,
        };

        if plan.is_local {
            let restart_daemon = req.restart_daemon;
            let restart_web = req.restart_web;
            let caller_c = caller.clone();
            let prev_ver = plan.prev_version.clone();
            let asset_path = asset.path.clone();
            let asset_sha = asset.sha256.clone();
            let local_res = tokio::task::spawn_blocking(move || {
                let (dst, sha) = fleet::verify_and_install_archive(&asset_path, &asset_sha, None)?;
                let restart_scheduled = if restart_daemon || restart_web {
                    fleet::schedule_delayed_restart(dst.clone(), restart_daemon, restart_web);
                    true
                } else {
                    false
                };
                let short_sha: String = sha.chars().take(12).collect();
                append_config_audit(
                    &caller_c,
                    "fleet_upgrade",
                    &format!(
                        "local prev={} installed={} sha256={} restart_daemon={} restart_web={}",
                        prev_ver,
                        dst.display(),
                        short_sha,
                        restart_daemon,
                        restart_web
                    ),
                );
                Ok::<_, String>((dst.display().to_string(), restart_scheduled))
            })
            .await
            .map_err(|e| e.to_string())
            .and_then(|r| r);

            match local_res {
                Ok((installed_path, restart_scheduled)) => results.push(FleetPushNodeResult {
                    node_id: plan.node_id,
                    target: Some(plan.target),
                    prev_version: Some(plan.prev_version),
                    ok: true,
                    installed_path: Some(installed_path),
                    bytes_pushed: asset.bytes,
                    duration_ms: started.elapsed().as_millis() as u64,
                    restart_scheduled,
                    error: None,
                }),
                Err(err) => results.push(FleetPushNodeResult {
                    node_id: plan.node_id,
                    target: Some(plan.target),
                    prev_version: Some(plan.prev_version),
                    ok: false,
                    installed_path: None,
                    bytes_pushed: 0,
                    duration_ms: started.elapsed().as_millis() as u64,
                    restart_scheduled: false,
                    error: Some(err),
                }),
            }
            continue;
        }

        // Remote push: read cached archive bytes, stream 384 KiB base64 chunks, then apply.
        let Some(ref hive) = state.hive else {
            continue;
        };
        let asset_path = asset.path.clone();
        let raw_bytes = match tokio::task::spawn_blocking(move || std::fs::read(&asset_path))
            .await
            .map_err(|e| e.to_string())
            .and_then(|r| r.map_err(|e| format!("failed reading cached archive: {e}")))
        {
            Ok(b) => b,
            Err(err) => {
                results.push(FleetPushNodeResult {
                    node_id: plan.node_id,
                    target: Some(plan.target),
                    prev_version: Some(plan.prev_version),
                    ok: false,
                    installed_path: None,
                    bytes_pushed: 0,
                    duration_ms: started.elapsed().as_millis() as u64,
                    restart_scheduled: false,
                    error: Some(err),
                });
                continue;
            }
        };

        let upload_id = format!("flt-{}", &uuid::Uuid::new_v4().simple().to_string()[..12]);
        let total_bytes = raw_bytes.len() as u64;
        let mut offset = 0usize;
        let mut push_err: Option<String> = None;

        while offset < raw_bytes.len() {
            let end = (offset + fleet::FLEET_CHUNK_BYTES).min(raw_bytes.len());
            let chunk_body = serde_json::json!({
                "upload_id": upload_id,
                "filename": asset.filename,
                "offset": offset as u64,
                "total_bytes": total_bytes,
                "data_b64": b64.encode(&raw_bytes[offset..end]),
            });
            let payload = serde_json::to_vec(&chunk_body).unwrap_or_default();
            if let Err(err) = call_internal_json_on_remote_node(
                hive,
                &plan.node_id,
                "POST",
                "api/fleet/upgrade/chunk",
                &payload,
            )
            .await
            {
                push_err = Some(format!("chunk at offset {offset} failed: {err}"));
                break;
            }
            offset = end;
        }

        if let Some(err) = push_err {
            results.push(FleetPushNodeResult {
                node_id: plan.node_id,
                target: Some(plan.target),
                prev_version: Some(plan.prev_version),
                ok: false,
                installed_path: None,
                bytes_pushed: offset as u64,
                duration_ms: started.elapsed().as_millis() as u64,
                restart_scheduled: false,
                error: Some(err),
            });
            continue;
        }

        let apply_body = serde_json::json!({
            "upload_id": upload_id,
            "filename": asset.filename,
            "sha256": asset.sha256,
            "restart_daemon": req.restart_daemon,
            "restart_web": req.restart_web,
        });
        let apply_payload = serde_json::to_vec(&apply_body).unwrap_or_default();
        match call_internal_json_on_remote_node(
            hive,
            &plan.node_id,
            "POST",
            "api/fleet/upgrade/apply",
            &apply_payload,
        )
        .await
        {
            Ok(resp_bytes) => {
                match serde_json::from_slice::<fleet::ApplyUpgradeResult>(&resp_bytes) {
                    Ok(applied) => results.push(FleetPushNodeResult {
                        node_id: plan.node_id,
                        target: Some(plan.target),
                        prev_version: Some(applied.prev_version),
                        ok: applied.ok,
                        installed_path: Some(applied.installed_path),
                        bytes_pushed: total_bytes,
                        duration_ms: started.elapsed().as_millis() as u64,
                        restart_scheduled: applied.restart_scheduled,
                        error: None,
                    }),
                    Err(err) => results.push(FleetPushNodeResult {
                        node_id: plan.node_id,
                        target: Some(plan.target),
                        prev_version: Some(plan.prev_version),
                        ok: false,
                        installed_path: None,
                        bytes_pushed: total_bytes,
                        duration_ms: started.elapsed().as_millis() as u64,
                        restart_scheduled: false,
                        error: Some(format!("decode apply result: {err}")),
                    }),
                }
            }
            Err(err) => results.push(FleetPushNodeResult {
                node_id: plan.node_id,
                target: Some(plan.target),
                prev_version: Some(plan.prev_version),
                ok: false,
                installed_path: None,
                bytes_pushed: total_bytes,
                duration_ms: started.elapsed().as_millis() as u64,
                restart_scheduled: false,
                error: Some(format!("apply failed: {err}")),
            }),
        }
    }

    let all_ok = results.iter().all(|r| r.ok);
    let node_list: Vec<&str> = results.iter().map(|r| r.node_id.as_str()).collect();
    append_config_audit(
        &caller,
        "fleet_push_upgrade",
        &format!("tag={tag} nodes=[{}] all_ok={all_ok}", node_list.join(",")),
    );

    Json(serde_json::json!({
        "ok": all_ok,
        "tag": tag,
        "results": results,
    }))
    .into_response()
}

#[cfg(test)]
mod light_node_tests {
    use super::*;

    #[test]
    fn fallback_describe_filters_internal_caps_and_reads_labels() {
        let mut labels = BTreeMap::new();
        labels.insert("os".into(), "espidf".into());
        labels.insert("arch".into(), "xtensa".into());
        labels.insert("chip".into(), "esp32s3-n16r8".into());
        labels.insert("runtime".into(), "anix-esp32-hive".into());

        let topo = anix_hive::TopologySnapshot {
            ok: true,
            node_id: "mac".into(),
            listen: Some("127.0.0.1:19001".into()),
            advertise: "127.0.0.1:19001".into(),
            os: "macos".into(),
            arch: "aarch64".into(),
            uptime_ms: 1000,
            inflight: 0,
            dlq_count: 0,
            workbench_available: true,
            relay_url: None,
            relay_connected: true,
            relays: Vec::new(),
            capabilities: vec!["spawn.agent".into()],
            labels: BTreeMap::new(),
            taints: Vec::new(),
            seeds: Vec::new(),
            peers: vec![anix_hive::TopologyPeerView {
                id: "esp32-s3".into(),
                endpoint: "anixr://esp32-s3".into(),
                scheme: "anixr".into(),
                capabilities: vec![
                    "esp32s3".into(),
                    "rgb_led".into(),
                    "gpio".into(),
                    "device_info".into(),
                    "ping.esp32-s3".into(),
                    "describe.esp32-s3".into(),
                    "tool.esp32-s3".into(),
                ],
                labels,
                taints: Vec::new(),
                is_relay: true,
                dynamic: true,
                enabled: true,
                cost_tier: 2,
                max_concurrency: 4,
                inflight: 0,
                ewma_latency_ms: 110.0,
                successes: 3,
                failures: 0,
                pheromones: BTreeMap::new(),
            }],
            recent_events: Vec::new(),
        };

        let (schema, has_describe, has_tool) = build_fallback_node_describe("esp32-s3", &topo);
        assert!(has_describe);
        assert!(has_tool);
        assert_eq!(schema.node_id, "esp32-s3");
        assert_eq!(schema.os, "espidf");
        assert_eq!(schema.arch, "xtensa");
        assert_eq!(schema.runtime, "anix-esp32-hive");
        assert_eq!(schema.supports_tool_direct, Some(true));
        assert_eq!(
            schema.capabilities,
            vec!["esp32s3", "rgb_led", "gpio", "device_info"]
        );
    }

    #[test]
    fn describe_preserves_flat_and_android_safety_metadata() {
        let meta = serde_json::json!({
            "sensitivity": "medium", "side_effect": false, "requires_presence": true,
            "auto_query": false, "background_allowed": false, "approval": "prompt_owner", "backend":"framework"
        });
        for nested in [false, true] {
            let mut raw = if nested {
                serde_json::json!({"safety": meta})
            } else {
                meta.clone()
            };
            raw["name"] = "clipboard_read".into();
            let action: NodeCapabilityAction = serde_json::from_value(raw).unwrap();
            let mut result = serde_json::to_value(action).unwrap();
            let obj = result.as_object_mut().unwrap();
            for field in ["name", "kind", "description", "parameters"] {
                obj.remove(field);
            }
            assert_eq!(if nested { &result["safety"] } else { &result }, &meta);
        }
        let legacy: NodeCapabilityAction = serde_json::from_str(r#"{"name":"rgb_led"}"#).unwrap();
        assert_eq!(
            serde_json::to_value(legacy).unwrap(),
            serde_json::json!({
                "name": "rgb_led", "kind": "action", "description": "", "parameters": null
            })
        );
    }

    #[test]
    fn merge_describe_hydrates_missing_metadata_from_topology() {
        let raw = r#"{
            "schema_version": 1,
            "node_id": "esp32-s3",
            "kind": "iot",
            "supports_chat": true,
            "actions": [
                {
                    "name": "rgb_led",
                    "kind": "action",
                    "description": "Set onboard RGB LED",
                    "parameters": {"type": "object", "properties": {"r": {"type": "integer"}}},
                    "ui": {"widget": "rgb_sliders"}
                }
            ]
        }"#;
        let parsed: NodeDescribeSchema = serde_json::from_str(raw).unwrap();
        let mut labels = BTreeMap::new();
        labels.insert("chip".into(), "esp32s3-n16r8".into());
        let fallback = NodeDescribeSchema {
            schema_version: 1,
            node_id: "esp32-s3".into(),
            kind: "iot".into(),
            runtime: "anix-esp32-hive".into(),
            os: "espidf".into(),
            arch: "xtensa".into(),
            supports_chat: true,
            supports_tool_direct: Some(true),
            supports_history: None,
            supports_set_model: None,
            model: None,
            dialect: None,
            models: Vec::new(),
            labels,
            capabilities: vec!["rgb_led".into()],
            actions: Vec::new(),
        };

        let merged = merge_describe_with_topology(parsed, "esp32-s3", &fallback, true);
        assert_eq!(merged.runtime, "anix-esp32-hive");
        assert_eq!(merged.os, "espidf");
        assert_eq!(
            merged.labels.get("chip").map(String::as_str),
            Some("esp32s3-n16r8")
        );
        assert_eq!(merged.supports_tool_direct, Some(true));
        assert_eq!(merged.actions.len(), 1);
        assert_eq!(
            merged.actions[0]
                .ui
                .as_ref()
                .and_then(|u| u.widget.as_deref()),
            Some("rgb_sliders")
        );
    }

    #[test]
    fn resolve_delegated_policy_respects_explicit_parent_and_node_default() {
        use workbench_proto::ApprovalPolicy;

        // Explicit policy always wins (even on readonly).
        assert_eq!(
            resolve_delegated_policy(
                Some(ApprovalPolicy::Auto),
                "readonly",
                Some(ApprovalPolicy::Plan),
                ApprovalPolicy::Ask
            ),
            ApprovalPolicy::Auto
        );
        assert_eq!(
            resolve_delegated_policy(
                Some(ApprovalPolicy::Plan),
                "worktree",
                Some(ApprovalPolicy::Auto),
                ApprovalPolicy::Auto
            ),
            ApprovalPolicy::Plan
        );

        // Omitted policy + readonly => Plan.
        assert_eq!(
            resolve_delegated_policy(
                None,
                "readonly",
                Some(ApprovalPolicy::Auto),
                ApprovalPolicy::Auto
            ),
            ApprovalPolicy::Plan
        );

        // Omitted policy + worktree => inherit parent first, else target node's default_mode (NOT hardcoded Ask).
        assert_eq!(
            resolve_delegated_policy(
                None,
                "worktree",
                Some(ApprovalPolicy::Auto),
                ApprovalPolicy::Ask
            ),
            ApprovalPolicy::Auto
        );
        assert_eq!(
            resolve_delegated_policy(None, "worktree", None, ApprovalPolicy::Auto),
            ApprovalPolicy::Auto
        );
        assert_eq!(
            resolve_delegated_policy(None, "worktree", None, ApprovalPolicy::Ask),
            ApprovalPolicy::Ask
        );

        // Parser checks (native rejects arbitrary mode IDs; ACP accepts backend-native mode IDs).
        assert_eq!(parse_delegated_policy(None, true).unwrap(), (None, None));
        assert_eq!(
            parse_delegated_policy(Some("  "), true).unwrap(),
            (None, None)
        );
        assert_eq!(
            parse_delegated_policy(Some("AUTO"), true).unwrap(),
            (Some(ApprovalPolicy::Auto), None)
        );
        assert_eq!(
            parse_delegated_policy(Some("ask"), true).unwrap(),
            (Some(ApprovalPolicy::Ask), None)
        );
        assert_eq!(
            parse_delegated_policy(Some("plan"), true).unwrap(),
            (Some(ApprovalPolicy::Plan), None)
        );
        assert!(parse_delegated_policy(Some("agent-full-access"), true).is_err());
        assert_eq!(
            parse_delegated_policy(Some("agent-full-access"), false).unwrap(),
            (Some(ApprovalPolicy::Auto), Some("agent-full-access".into()))
        );
        assert_eq!(
            parse_delegated_policy(Some("workspace-write"), false).unwrap(),
            (Some(ApprovalPolicy::Ask), Some("workspace-write".into()))
        );
        assert_eq!(
            parse_delegated_policy(Some("read-only"), false).unwrap(),
            (Some(ApprovalPolicy::Plan), Some("read-only".into()))
        );
        assert!(parse_delegated_policy(Some("bad mode; rm -rf /"), false).is_err());
    }

    #[test]
    fn gzip_and_ws_compression_roundtrip_and_thresholds() {
        use std::io::Read as _;

        // Small payloads remain uncompressed text frames.
        let small = r#"{"type":"timeline_patches","patches":[]}"#.to_owned();
        assert!(matches!(
            encode_ws_outgoing(small.clone(), true),
            Message::Text(_)
        ));
        // Large JSON payloads compress into gzip binary frames when `compress == true`.
        let large = format!(
            "{{\"type\":\"snapshot\",\"items\":[{}]}}",
            (0..200)
                .map(|i| format!(
                    "{{\"id\":\"t-{i}\",\"kind\":\"tool_call\",\"cmd\":\"cargo test\"}}"
                ))
                .collect::<Vec<_>>()
                .join(",")
        );
        assert!(large.len() > WS_GZIP_MIN_BYTES);
        assert!(matches!(
            encode_ws_outgoing(large.clone(), false),
            Message::Text(_)
        ));
        match encode_ws_outgoing(large.clone(), true) {
            Message::Binary(bytes) => {
                assert!(bytes.len() < large.len() / 2);
                assert_eq!(&bytes[..2], &[0x1f, 0x8b]);
                let mut dec = flate2::read::GzDecoder::new(bytes.as_ref());
                let mut out = String::new();
                dec.read_to_string(&mut out).expect("gunzip ws payload");
                assert_eq!(out, large);
            }
            other => panic!("expected gzip Binary frame, got {other:?}"),
        }

        // SSE and binary images must never be gzipped; JSON/JS/CSS/HTML should.
        assert!(!is_compressible_content_type("text/event-stream"));
        assert!(!is_compressible_content_type("image/png"));
        assert!(is_compressible_content_type(
            "application/json; charset=utf-8"
        ));
        assert!(is_compressible_content_type("application/javascript"));
        assert!(is_compressible_content_type("text/css"));
    }

    #[test]
    fn query_bool_flags_accept_numeric_and_standard_values() {
        let q1: Query<ReadFileQuery> = Query::try_from_uri(
            &"/api/file?path=%2Ftmp%2Fa.png&raw=1"
                .parse::<Uri>()
                .unwrap(),
        )
        .expect("raw=1 must parse");
        assert_eq!(q1.0.path, "/tmp/a.png");
        assert_eq!(q1.0.raw, Some(true));
        assert_eq!(q1.0.download, None);

        let q2: Query<ReadFileQuery> = Query::try_from_uri(
            &"/api/file?path=%2Ftmp%2Fa.png&raw=true&download=0"
                .parse::<Uri>()
                .unwrap(),
        )
        .expect("raw=true&download=0 must parse");
        assert_eq!(q2.0.raw, Some(true));
        assert_eq!(q2.0.download, Some(false));

        let q3: Query<ReadFileQuery> = Query::try_from_uri(
            &"/api/file?path=%2Ftmp%2Fa.png&download=1"
                .parse::<Uri>()
                .unwrap(),
        )
        .expect("download=1 must parse");
        assert_eq!(q3.0.download, Some(true));

        let q4: Query<FleetLatestQuery> =
            Query::try_from_uri(&"/api/fleet/latest?refresh=1".parse::<Uri>().unwrap())
                .expect("refresh=1 must parse");
        assert_eq!(q4.0.refresh, Some(true));

        let q5: Query<FleetMatrixQuery> =
            Query::try_from_uri(&"/api/fleet/matrix?refresh_latest=1".parse::<Uri>().unwrap())
                .expect("refresh_latest=1 must parse");
        assert_eq!(q5.0.refresh_latest, Some(true));

        let q6: Query<NodeDescribeQuery> = Query::try_from_uri(
            &"/api/hive/nodes/n1/describe?force=1"
                .parse::<Uri>()
                .unwrap(),
        )
        .expect("force=1 must parse");
        assert_eq!(q6.0.force, Some(true));

        let q7: Query<NotificationsQuery> =
            Query::try_from_uri(&"/api/hive/notifications?unread=1".parse::<Uri>().unwrap())
                .expect("unread=1 must parse");
        assert_eq!(q7.0.unread, Some(true));

        let q8: Query<UsageStatsQuery> = Query::try_from_uri(
            &"/api/usage/stats?include_external=0"
                .parse::<Uri>()
                .unwrap(),
        )
        .expect("include_external=0 must parse");
        assert_eq!(q8.0.include_external, Some(false));
    }

    #[test]
    fn resolve_delegated_parent_never_chains_sibling_subagents_and_matches_ancestor_cwd() {
        let mk =
            |id: &str, cwd: &str, busy: bool, parent: Option<&str>, delegated_by: Option<&str>| {
                workbench_proto::SessionListItem {
                    id: id.to_owned(),
                    title: id.to_owned(),
                    cwd: cwd.to_owned(),
                    is_current_project: false,
                    created_at: "2026-12-13T00:00:00Z".to_owned(),
                    updated_at: "2026-12-13T00:00:00Z".to_owned(),
                    model: None,
                    provider: None,
                    acp_profile: Some("codex".to_owned()),
                    acp_session_id: None,
                    import_source: None,
                    parent_session_id: parent.map(str::to_owned),
                    parent_node: None,
                    delegated_by: delegated_by.map(str::to_owned),
                    workspace_mode: None,
                    worktree_branch: None,
                    worktree_repo_root: None,
                    turn_count: 1,
                    is_open: true,
                    is_busy: busy,
                    has_pending_approval: false,
                    has_pending_elicitation: false,
                    has_unread: false,
                    last_preview: None,
                    active_activity: None,
                }
            };

        // Sibling readonly subagent W1 is newest and busy in the same cwd,
        // while root session ai-dj-neon is older and busy: W2 must attach to ai-dj-neon, NOT W1!
        let sessions = vec![
            mk(
                "s-w1",
                "/proj/ai-dj",
                true,
                Some("s-root"),
                Some("mcp:anix"),
            ),
            mk("s-root", "/proj/ai-dj", true, None, None),
            mk("s-other", "/proj/spark", true, None, None),
        ];
        assert_eq!(
            resolve_delegated_parent_session_id(
                None,
                Some(std::path::Path::new("/proj/ai-dj")),
                &sessions
            )
            .as_deref(),
            Some("s-root")
        );

        // Explicit child parent normalizes all the way up to the top-level root (flattens staircase).
        let chain = vec![
            mk("s-w2", "/proj/ai-dj", false, Some("s-w1"), Some("mcp:anix")),
            mk(
                "s-w1",
                "/proj/ai-dj",
                false,
                Some("s-root"),
                Some("mcp:anix"),
            ),
            mk("s-root", "/proj/ai-dj", false, None, None),
        ];
        assert_eq!(
            resolve_delegated_parent_session_id(Some("s-w2"), None, &chain).as_deref(),
            Some("s-root")
        );

        // Ancestor cwd match: orchestrator in `/works/anix` delegates into `/works/anix/anix-tui`
        // while a sibling readonly subagent is already busy in `/works/anix/anix-tui`.
        let ancestor_cases = vec![
            mk(
                "s-a22",
                "/works/anix/anix-tui",
                true,
                None,
                Some("mcp:anix"),
            ),
            mk("s-orch", "/works/anix", true, None, None),
            mk("s-spark", "/works/spark", true, None, None),
        ];
        assert_eq!(
            resolve_delegated_parent_session_id(
                None,
                Some(std::path::Path::new("/works/anix/anix-tui")),
                &ancestor_cases
            )
            .as_deref(),
            Some("s-orch")
        );

        // If only delegated sessions are busy (e.g. external IDE delegated), do NOT attach to a delegated sibling.
        let external_only = vec![mk(
            "s-a22",
            "/works/anix/anix-tui",
            true,
            None,
            Some("mcp:anix"),
        )];
        assert_eq!(
            resolve_delegated_parent_session_id(
                None,
                Some(std::path::Path::new("/works/anix/anix-tui")),
                &external_only
            ),
            None
        );
    }

    #[test]
    fn delegated_parent_wakeup_helpers_approval_parsing_and_waiter_guard() {
        let req_allow = ApproveSessionApiRequest {
            approval_id: "apr-1".into(),
            action: "allow_always_session".into(),
            reason: None,
            cmd: None,
        };
        assert_eq!(
            parse_approval_decision(&req_allow).unwrap(),
            workbench_proto::ApprovalDecision::AllowAlwaysSession
        );

        let req_deny = ApproveSessionApiRequest {
            approval_id: "apr-2".into(),
            action: "deny".into(),
            reason: Some("do not touch Disk 0".into()),
            cmd: None,
        };
        assert_eq!(
            parse_approval_decision(&req_deny).unwrap(),
            workbench_proto::ApprovalDecision::Deny {
                reason: Some("do not touch Disk 0".into()),
            }
        );

        let req_bad_edit = ApproveSessionApiRequest {
            approval_id: "apr-3".into(),
            action: "edit".into(),
            reason: None,
            cmd: None,
        };
        assert!(parse_approval_decision(&req_bad_edit).is_err());

        let prompt = build_delegated_prompt(
            "Build VM",
            "readonly",
            workbench_proto::ApprovalPolicy::Auto,
            std::path::Path::new("/tmp/vms"),
            Some("s-parent"),
            Some("luthicszhao-mb3"),
            &[],
        );
        assert!(prompt.contains("parent_session: luthicszhao-mb3:s-parent"));
        assert!(prompt.contains("orchestrator agent, not a human user"));

        let apr = workbench_proto::ApprovalSummary {
            approval_id: "apr-42".into(),
            session_id: "s-child".into(),
            worker_id: "main".into(),
            cmd: "rm -rf /tmp/foo".into(),
            cwd: "/tmp".into(),
            always_allow_bin: None,
            remote: false,
        };
        let apr_msg = format_parent_approval_wakeup("luthics-yii:s-child", "Phase 1", &apr);
        assert!(apr_msg.contains("approval_id: apr-42"));
        assert!(apr_msg.contains("approve(id=\"luthics-yii:s-child\", approval_id=\"apr-42\""));

        let done_msg = format_parent_completion_wakeup(
            "luthics-yii:s-child",
            &serde_json::json!({
                "title": "Phase 1",
                "status": "done",
                "turns": 3,
                "summary": "Can I write VM files under D:\\VMs?",
            }),
        );
        assert!(done_msg.contains("child_id: luthics-yii:s-child"));
        assert!(done_msg.contains("Can I write VM files under D:\\VMs?"));
        assert!(done_msg.contains("send(id=\"luthics-yii:s-child\""));

        let waiters: Arc<StdMutex<HashMap<String, usize>>> =
            Arc::new(StdMutex::new(HashMap::new()));
        assert!(!has_active_waiter(&waiters, "s-child"));
        {
            let _g1 = WaiterGuard::enter(&waiters, "s-child");
            assert!(has_active_waiter(&waiters, "s-child"));
            {
                let _g2 = WaiterGuard::enter(&waiters, "s-child");
                assert!(has_active_waiter(&waiters, "s-child"));
            }
            assert!(has_active_waiter(&waiters, "s-child"));
        }
        assert!(!has_active_waiter(&waiters, "s-child"));
    }
}
