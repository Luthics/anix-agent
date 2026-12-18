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
use flate2::read::GzDecoder;
use flate2::write::GzEncoder;
use futures_util::{SinkExt, StreamExt, stream};
use hive_auth::{PairingStatus, WebAuthManager, connect_pq_async, ct_eq};
#[cfg(test)]
use hive_wire::device::NodeCapabilityAction;
use hive_wire::device::{NodeDescribeSchema, ToolInvokeRequest, ToolInvokeResponse};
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

mod web_assets {
    include!(concat!(env!("OUT_DIR"), "/web_assets.rs"));
}

fn gunzip_bytes(data: &[u8]) -> Option<Vec<u8>> {
    use std::io::Read as _;
    let mut dec = GzDecoder::new(data);
    let mut out = Vec::new();
    dec.read_to_end(&mut out).ok()?;
    Some(out)
}

fn read_embedded_asset_raw(path: &str) -> Option<Vec<u8>> {
    let asset = web_assets::get_embedded_asset(path)?;
    if asset.gzipped {
        gunzip_bytes(asset.bytes)
    } else {
        Some(asset.bytes.to_vec())
    }
}

pub(crate) fn request_accepts_gzip(headers: &HeaderMap) -> bool {
    headers
        .get(header::ACCEPT_ENCODING)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|ae| {
            ae.split(',').any(|part| {
                let mut segs = part.split(';');
                let enc = segs.next().unwrap_or("").trim();
                if !enc.eq_ignore_ascii_case("gzip") {
                    return false;
                }
                for param in segs {
                    if let Some((k, v)) = param.split_once('=')
                        && k.trim().eq_ignore_ascii_case("q")
                        && v.trim().parse::<f32>().ok() == Some(0.0)
                    {
                        return false;
                    }
                }
                true
            })
        })
}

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
    /// Last completion wakeup key `(summary_id_or_status, summary)` already delivered to a child's
    /// parent (either synchronously by `/delegate` / `/send?wait_s` / `/wait`, or asynchronously by
    /// `run_delegated_parent_wakeup_loop`) so a late `WorkersUpdated` event never double-notifies.
    pub delivered_wakeup_keys: Arc<StdMutex<HashMap<String, (String, String)>>>,
    /// Bounded in-memory guard for peer-to-peer agent `send` messages: deduplicates repeated
    /// replies to the same `in_reply_to` request ID and enforces per-session-pair loop/flood limits.
    pub peer_guard: Arc<StdMutex<PeerMessageGuard>>,
}

/// Bounded in-memory loop-prevention and reply-deduplication state for peer `anix.send`.
#[derive(Debug, Default)]
pub struct PeerMessageGuard {
    /// `(sender_key, target_sid, in_reply_to)` -> timestamp of first accepted reply.
    replied_ids: HashMap<(String, String, String), Instant>,
    /// `(sender_key, target_sid)` -> recent `(timestamp, text_hash)` deliveries in the sliding window.
    recent_sends: HashMap<(String, String), Vec<(Instant, u64)>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum PeerGuardOutcome {
    Allow,
    DuplicateReply,
    RateLimited(String),
}

impl PeerMessageGuard {
    const REPLY_DEDUP_WINDOW: Duration = Duration::from_secs(600);
    const DUPLICATE_TEXT_WINDOW: Duration = Duration::from_secs(15);
    const PAIR_RATE_WINDOW: Duration = Duration::from_secs(60);
    const MAX_MESSAGES_PER_PAIR_WINDOW: usize = 8;

    fn hash_text(text: &str) -> u64 {
        use std::hash::{Hash, Hasher};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        text.trim().hash(&mut h);
        h.finish()
    }

    pub(super) fn check_and_record(
        &mut self,
        sender_key: &str,
        target_sid: &str,
        intent: Option<workbench_proto::AgentMessageIntent>,
        in_reply_to: Option<&str>,
        text: &str,
        now: Instant,
    ) -> PeerGuardOutcome {
        // Prune expired state lazily to keep memory strictly bounded.
        if self.replied_ids.len() > 256 {
            self.replied_ids
                .retain(|_, ts| now.saturating_duration_since(*ts) < Self::REPLY_DEDUP_WINDOW);
        }
        if self.recent_sends.len() > 256 {
            self.recent_sends.retain(|_, v| {
                v.retain(|(ts, _)| now.saturating_duration_since(*ts) < Self::PAIR_RATE_WINDOW);
                !v.is_empty()
            });
        }

        if intent == Some(workbench_proto::AgentMessageIntent::Reply)
            && let Some(irt) = in_reply_to.map(str::trim).filter(|s| !s.is_empty())
        {
            let rkey = (sender_key.to_owned(), target_sid.to_owned(), irt.to_owned());
            if let Some(prev) = self.replied_ids.get(&rkey)
                && now.saturating_duration_since(*prev) < Self::REPLY_DEDUP_WINDOW
            {
                return PeerGuardOutcome::DuplicateReply;
            }
        }

        let pkey = (sender_key.to_owned(), target_sid.to_owned());
        let text_hash = Self::hash_text(text);
        let history = self.recent_sends.entry(pkey).or_default();
        history.retain(|(ts, _)| now.saturating_duration_since(*ts) < Self::PAIR_RATE_WINDOW);

        if history.iter().any(|(ts, h)| {
            *h == text_hash && now.saturating_duration_since(*ts) < Self::DUPLICATE_TEXT_WINDOW
        }) {
            return PeerGuardOutcome::RateLimited(
                "duplicate peer message suppressed within 15s to prevent agent loop".to_owned(),
            );
        }
        if history.len() >= Self::MAX_MESSAGES_PER_PAIR_WINDOW {
            return PeerGuardOutcome::RateLimited(format!(
                "peer message rate limit exceeded (max {}/min per session pair) to prevent agent loop",
                Self::MAX_MESSAGES_PER_PAIR_WINDOW
            ));
        }

        history.push((now, text_hash));
        if intent == Some(workbench_proto::AgentMessageIntent::Reply)
            && let Some(irt) = in_reply_to.map(str::trim).filter(|s| !s.is_empty())
        {
            self.replied_ids.insert(
                (sender_key.to_owned(), target_sid.to_owned(), irt.to_owned()),
                now,
            );
        }
        PeerGuardOutcome::Allow
    }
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
            "/api/attention/pulse",
            post(api_attention_pulse).layer(DefaultBodyLimit::max(256 * 1024)),
        )
        .route(
            "/api/attention/spans",
            get(api_attention_spans).delete(api_attention_clear),
        )
        .route("/api/locales", get(api_list_locales))
        .route(
            "/api/locales/{code}",
            get(api_get_locale)
                .put(api_put_locale)
                .delete(api_delete_locale)
                .layer(DefaultBodyLimit::max(1024 * 1024)),
        )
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
        .route("/api/sessions/{id}/unread", post(api_mark_session_unread))
        .route("/api/sessions/{id}/fork", post(api_fork_session))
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
        .route("/api/sessions/{id}/detach", post(api_detach_session))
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
    let accepts_gzip = request_accepts_gzip(req.headers());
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

pub(super) fn json_err(status: StatusCode, msg: impl Into<String>) -> Response {
    (
        status,
        Json(serde_json::json!({ "ok": false, "error": msg.into() })),
    )
        .into_response()
}

pub(super) fn require_hive(state: &AppState) -> Result<&HiveWebState, Response> {
    state.hive.as_ref().ok_or_else(|| {
        json_err(
            StatusCode::BAD_REQUEST,
            "embedded Hive is not active on this node",
        )
    })
}

pub(crate) fn embedded_ui_build_id() -> &'static str {
    static BUILD_ID: OnceLock<String> = OnceLock::new();
    BUILD_ID.get_or_init(|| {
        use sha2::{Digest, Sha256};
        if let Some(raw) = read_embedded_asset_raw("index.html") {
            if let Ok(html) = std::str::from_utf8(&raw)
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
            let hash = Sha256::digest(&raw);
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

fn serve_embedded_file(path: &str, immutable: bool, headers: &HeaderMap) -> Option<Response> {
    let asset = web_assets::get_embedded_asset(path)?;
    let mime = mime_guess::from_path(path).first_or_octet_stream();
    let (body, serve_gzip) = if asset.gzipped {
        if request_accepts_gzip(headers) {
            (Body::from(asset.bytes), true)
        } else {
            (Body::from(gunzip_bytes(asset.bytes)?), false)
        }
    } else {
        (Body::from(asset.bytes), false)
    };

    let mut resp = Response::new(body);
    let hdrs = resp.headers_mut();
    if immutable {
        if let Ok(ct) = HeaderValue::from_str(mime.as_ref()) {
            hdrs.insert(header::CONTENT_TYPE, ct);
        }
        hdrs.insert(
            header::CACHE_CONTROL,
            HeaderValue::from_static("public, max-age=31536000, immutable"),
        );
    } else {
        if let Ok(ct) = HeaderValue::from_str(&format!("{}; charset=utf-8", mime.as_ref())) {
            hdrs.insert(header::CONTENT_TYPE, ct);
        }
        hdrs.insert(
            header::CACHE_CONTROL,
            HeaderValue::from_static("no-store, no-cache, must-revalidate, max-age=0"),
        );
        hdrs.insert(header::PRAGMA, HeaderValue::from_static("no-cache"));
        hdrs.insert(header::EXPIRES, HeaderValue::from_static("0"));
        if let Ok(build_val) = HeaderValue::from_str(embedded_ui_build_id()) {
            hdrs.insert(HeaderName::from_static("x-anix-ui-build"), build_val);
        }
    }
    if asset.gzipped {
        hdrs.insert(header::VARY, HeaderValue::from_static("Accept-Encoding"));
        if serve_gzip {
            hdrs.insert(header::CONTENT_ENCODING, HeaderValue::from_static("gzip"));
        }
    }
    Some(resp)
}

pub(crate) fn serve_ui_index(
    dev_ui_dir: Option<&std::path::Path>,
    headers: &HeaderMap,
) -> Response {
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
    serve_embedded_file("index.html", false, headers)
        .unwrap_or_else(|| (StatusCode::NOT_FOUND, "missing web/dist/index.html").into_response())
}

pub(crate) fn serve_ui_asset(
    dev_ui_dir: Option<&std::path::Path>,
    path: &str,
    headers: &HeaderMap,
) -> Response {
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
    serve_embedded_file(&rel, true, headers)
        .unwrap_or_else(|| (StatusCode::NOT_FOUND, "asset not found").into_response())
}

async fn serve_index(State(state): State<AppState>, headers: HeaderMap) -> Response {
    serve_ui_index(state.dev_ui_dir.as_deref(), &headers)
}

async fn serve_asset(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(path): Path<String>,
) -> Response {
    serve_ui_asset(state.dev_ui_dir.as_deref(), &path, &headers)
}

async fn serve_spa_fallback(State(state): State<AppState>, headers: HeaderMap) -> Response {
    serve_index(State(state), headers).await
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

mod attention;
mod auth;
mod config;
mod files_ws;
mod fleet_api;
mod hive;
mod light_node;
mod locales;
mod node_proxy;
mod sessions;
#[cfg(test)]
mod tests;
mod wakeup;

use attention::*;
use auth::*;
use config::*;
use files_ws::*;
use fleet_api::*;
use hive::*;
use light_node::*;
use locales::*;
use node_proxy::*;
use sessions::*;
use wakeup::*;

pub use config::run_cluster_config_autosync_loop;
pub use wakeup::{run_delegated_parent_wakeup_loop, run_remote_subagent_pull_loop};
