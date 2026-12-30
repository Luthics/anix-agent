//! Axum HTTP + WebSocket server exposing `WorkbenchEngine` and the embedded WebUI frontend.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::convert::Infallible;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex as StdMutex, OnceLock};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use anix_hive::{MeshSharedState, MeshTransportKind, build_mesh_router};
use axum::body::{Body, Bytes, HttpBody as _};
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{DefaultBodyLimit, Multipart, Path, Query, Request, State};
use axum::http::{HeaderMap, HeaderName, HeaderValue, StatusCode, Uri, header};
use axum::middleware;
use axum::response::sse::{Event as SseEvent, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::{any, delete, get, post, put};
use axum::{Json, Router};
use futures_util::{SinkExt, StreamExt, stream};
use hive_auth::{PairingStatus, WebAuthManager, connect_pq_async};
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
    AgentPrefsUpdateRequest, HiveNodeConfigUpdateRequest, NodeConfigSnapshot,
    ProvidersUpdateRequest, append_config_audit, read_anix_config_view, read_hive_node_config,
    read_recent_config_audit, update_anix_config, update_hive_node_config,
};
use workbench_proto::{
    ClientCommand, CreateSessionRequest, HostInfo, ServerEvent, SnapshotOptions,
};

use crate::engine::WorkbenchEngine;

const HOST_CACHE_TTL: Duration = Duration::from_secs(3);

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
    /// Generic lazy lifecycle manager for plugin local HTTP services (`/api/plugins/{id}/service/*`).
    pub plugin_services: Arc<PluginServiceManager>,
    /// Live POSIX plugin -> Hive capability/label probe evaluator & publisher.
    pub plugin_caps: Arc<crate::plugin_caps::PluginCapabilitySync>,
    /// Ref-counted cluster event aggregator (`GET /api/cluster/events` SSE).
    pub cluster_events: Arc<ClusterEventHub>,
    /// Ref-counted singleton Hive mesh topology stream hub (`GET /api/hive/stream` SSE).
    pub hive_stream: Arc<HiveStreamHub>,
    /// Active idle Dreamer runs keyed by `bot_id` for 0ms human-activity preemption.
    pub in_flight_dreams: Arc<StdMutex<HashMap<String, InFlightDream>>>,
    /// Active idle `/compact` dispatches keyed by `bot_id` preventing duplicate concurrent triggers.
    pub in_flight_compacts: Arc<StdMutex<HashSet<String>>>,
    /// Global concurrency gate (`permits = 1`) ensuring at most one Bot Dreamer runs at a time.
    pub dream_semaphore: Arc<tokio::sync::Semaphore>,
    /// Process-wide staging registry for streaming cross-node `/api/hive/fs/upload/*` transfers.
    pub hive_fs_uploads: Arc<HiveFsUploadRegistry>,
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
    authz::resolve_principal(state, headers, query_token).map(|_| ())
}

pub fn build_router(state: AppState) -> Router {
    // SECURITY INVARIANT: Hive Mesh HTTP endpoints (`/v1/*`, `/join.md`) MUST ONLY be mounted on
    // the private `0600` local IPC socket (`host.web.sock`), NEVER on public human WebUI TCP listeners.
    let mesh_router = if state.local_ipc {
        state.hive.as_ref().map(|h| {
            build_mesh_router(Arc::clone(&h.mesh_shared))
                .layer(axum::Extension(MeshTransportKind::LocalIpc))
        })
    } else {
        None
    };

    let base = Router::new()
        .route("/", get(serve_index))
        .route("/assets/{*path}", get(serve_asset))
        .route("/auth/redeem", get(auth_redeem_one_time))
        .route("/api/auth/status", get(api_auth_status))
        .route("/api/auth/p/{id}/{*rest}", any(api_auth_plugin_dispatch))
        .route("/api/auth/pair/start", post(api_auth_pair_start))
        .route("/api/auth/pair/poll", get(api_auth_pair_poll))
        .route("/api/auth/logout", post(api_auth_logout))
        .route("/api/auth/approve", post(api_auth_approve))
        .route("/api/auth/login-ticket", post(api_auth_login_ticket))
        .route("/api/auth/sessions", get(api_auth_list_sessions))
        .route("/api/auth/sessions/{id}", delete(api_auth_revoke_session))
        .route("/api/host", get(api_host))
        .route("/api/acp/install", post(api_install_acp_profile))
        .route("/api/internal/shutdown", post(api_internal_shutdown))
        .route(
            "/api/daemon/drain",
            get(api_daemon_drain_status).post(api_daemon_drain_set),
        )
        .route("/api/daemon/inflight", get(api_daemon_inflight))
        .route("/api/hive/status", get(api_hive_status))
        .route("/api/hive/fs/stat", get(api_hive_fs_stat))
        .route("/api/hive/fs/read", get(api_hive_fs_read))
        .route("/api/hive/fs/sha256", get(api_hive_fs_sha256))
        .route("/api/hive/fs/mkdir", post(api_hive_fs_mkdir))
        .route("/api/hive/fs/upload/init", post(api_hive_fs_upload_init))
        .route(
            "/api/hive/fs/upload/chunk",
            post(api_hive_fs_upload_chunk).layer(DefaultBodyLimit::max(2 * 1024 * 1024)),
        )
        .route("/api/hive/fs/upload/finish", post(api_hive_fs_upload_finish))
        .route("/api/hive/fs/upload/{id}", delete(api_hive_fs_upload_abort))
        .route("/api/hive/find", get(api_hive_find))
        .route("/api/hive/mesh", get(api_hive_mesh))
        .route("/api/hive/stream", get(api_hive_stream))
        .route("/api/cluster/events", get(api_cluster_events))
        .route("/api/cluster/tasks", get(api_cluster_tasks))
        .route("/api/cluster/bots", get(api_list_cluster_bots))
        .route("/api/cluster/bots/send", post(api_send_bot_cluster))
        .route("/api/runtime/tasks", get(api_runtime_tasks))
        .route("/api/runtime/tasks/kill", post(api_runtime_task_kill))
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
        .route(
            "/ws/nodes/{node_id}/plugins/{id}/service",
            get(ws_node_plugin_service_proxy_root),
        )
        .route(
            "/ws/nodes/{node_id}/plugins/{id}/service/{*path}",
            get(ws_node_plugin_service_proxy),
        )
        .route("/api/config/node", get(api_config_get_node))
        .route("/api/config/anix", put(api_config_update_anix))
        .route("/api/config/providers", put(api_config_update_providers))
        .route(
            "/api/config/providers/test",
            post(api_config_test_providers),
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
        .route("/api/themes", get(api_list_themes))
        .route(
            "/api/themes/{id}",
            put(api_put_theme)
                .delete(api_delete_theme)
                .layer(DefaultBodyLimit::max(64 * 1024)),
        )
        .route("/api/store/namespaces", get(api_store_list_namespaces))
        .route("/api/store/policy", put(api_store_update_policy))
        .route("/api/store/sync", post(api_store_sync_now))
        .route("/api/store/ns/{ns}", get(api_store_list_records))
        .route(
            "/api/store/ns/{ns}/{*key}",
            put(api_store_put_record).delete(api_store_delete_record),
        )
        .route("/api/store/peer/digest", get(api_store_peer_digest))
        .route("/api/store/peer/records/{ns}", get(api_store_peer_records))
        .route(
            "/api/store/peer/merge",
            post(api_store_peer_merge).layer(DefaultBodyLimit::max(4 * 1024 * 1024)),
        )
        .route("/api/plugins", get(api_list_plugins))
        .route("/api/plugins/probes/refresh", post(api_refresh_plugin_probes))
        .route("/api/plugins/{id}/reload", post(api_reload_plugin))
        .route("/api/plugins/{id}/events", post(api_post_plugin_events))
        .route(
            "/api/plugins/{id}/permissions",
            get(api_get_plugin_permissions).put(api_put_plugin_permissions),
        )
        .route(
            "/api/plugins/{id}/service",
            any(api_plugin_service_proxy_root),
        )
        .route(
            "/api/plugins/{id}/service/{*path}",
            any(api_plugin_service_proxy),
        )
        .route(
            "/ws/plugins/{id}/service",
            get(ws_plugin_service_proxy_root),
        )
        .route(
            "/ws/plugins/{id}/service/{*path}",
            get(ws_plugin_service_proxy),
        )
        .route("/api/mentions", get(api_list_mentions))
        .route("/plugins/{id}", get(serve_plugin_entry))
        .route("/plugins/{id}/{*asset}", get(serve_plugin_asset))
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
        .route(
            "/api/sessions/{id}/elicitation",
            post(api_session_elicitation),
        )
        .route("/api/sessions/{id}/cancel", post(api_session_cancel))
        .route(
            "/api/sessions/{id}/auto-resume",
            put(api_set_session_auto_resume),
        )
        .route("/api/sessions/{id}/tasks", get(api_session_tasks))
        .route(
            "/api/sessions/{id}/tasks/cancel",
            post(api_session_task_cancel),
        )
        .route("/api/sessions/{id}/detach", post(api_detach_session))
        .route("/api/sessions/{id}/tree", get(api_session_tree))
        .route("/api/sessions/{id}/context", get(api_session_context))
        .route(
            "/api/sessions/{id}/questions",
            get(api_list_session_questions).post(api_create_session_question),
        )
        .route(
            "/api/sessions/{id}/questions/{qid}/respond",
            post(api_respond_session_question),
        )
        .route(
            "/api/sessions/{id}/promote-bot",
            post(api_promote_session_to_bot),
        )
        .route("/api/workflows", get(api_list_workflows))
        .route("/api/workflows/run", post(api_run_workflow))
        .route("/api/workflows/runs", get(api_list_workflow_runs))
        .route("/api/workflows/runs/{id}", get(api_get_workflow_run))
        .route(
            "/api/workflows/runs/{id}/step-output",
            get(api_get_workflow_step_output),
        )
        .route(
            "/api/workflows/runs/{id}/answer",
            post(api_answer_workflow_run),
        )
        .route(
            "/api/workflows/runs/{id}/resume",
            post(api_resume_workflow_run),
        )
        .route(
            "/api/workflows/runs/{id}/cancel",
            post(api_cancel_workflow_run),
        )
        .route("/api/workflows/triggers", post(api_toggle_workflow_trigger))
        .route(
            "/api/workflows/triggers/{name}",
            put(api_put_workflow_trigger).delete(api_delete_workflow_trigger),
        )
        .route("/api/workflows/gc", post(api_gc_workflow_runs))
        .route(
            "/api/workflows/hooks/{slug}",
            post(api_workflow_webhook).layer(DefaultBodyLimit::max(1024 * 1024)),
        )
        .route("/api/bots", get(api_list_bots).post(api_create_bot))
        .route("/api/bots/{id}", get(api_get_bot).put(api_update_bot).delete(api_delete_bot))
        .route("/api/bots/{id}/card", get(api_get_bot_card))
        .route("/api/bots/{id}/memory", put(api_put_bot_memory))
        .route("/api/bots/{id}/session", post(api_ensure_bot_session))
        .route("/api/bots/{id}/rollover", post(api_rollover_bot_session))
        .route("/api/bots/{id}/dream", post(api_dream_bot))
        .route("/api/bots/{id}/dream-status", get(api_get_bot_dream_status))
        .route("/api/bots/{id}/recover", post(api_recover_bot))
        .route("/api/bots/{id}/read", post(api_mark_bot_read))
        .route(
            "/api/bots/{id}/goals",
            get(api_list_bot_goals).post(api_create_bot_goal),
        )
        .route(
            "/api/bots/{id}/goals/{goal_id}",
            put(api_update_bot_goal).delete(api_delete_bot_goal),
        )
        .route(
            "/api/bots/{id}/messages",
            get(api_list_bot_messages).post(api_create_bot_message),
        )
        .route("/api/bots/{id}/wake", post(api_wake_bot))
        .route("/api/bots/{id}/send", post(api_send_bot_local))
        .route(
            "/api/bots/{id}/timers",
            get(api_list_bot_timers).post(api_create_bot_timer),
        )
        .route("/api/bots/{id}/timers/{timer_id}", delete(api_cancel_bot_timer))
        .route("/api/bots/{id}/outbox", post(api_bot_outbox))
        .route("/api/memory/grep", post(api_memory_grep))
        .route("/api/memory/describe", post(api_memory_describe))
        .route("/api/memory/expand", post(api_memory_expand))
        .route("/api/bot-requests", get(api_list_all_bot_requests))
        .route(
            "/api/bots/{id}/requests",
            get(api_list_bot_requests).post(api_create_bot_request),
        )
        .route(
            "/api/bots/{id}/requests/{req_id}/respond",
            post(api_respond_bot_request),
        )
        .route("/api/triggers", get(api_list_triggers))
        .route("/api/triggers/toggle", post(api_toggle_trigger))
        .route("/api/triggers/{name}", put(api_put_trigger).delete(api_delete_trigger))
        .route("/api/triggers/{name}/run", post(api_run_trigger_now))
        .route("/api/hooks/{slug}", post(api_unified_webhook).layer(DefaultBodyLimit::max(1024 * 1024)))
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
        .layer(middleware::from_fn_with_state(
            state.clone(),
            forward_auth_middleware,
        ))
        .with_state(state);

    let router = match mesh_router {
        Some(mesh) => base.merge(mesh),
        None => base,
    };
    router.layer(middleware::from_fn(gzip_response_middleware))
}

fn parse_bool_param(val: Option<&str>) -> bool {
    matches!(val, Some("1" | "true" | "yes" | "on"))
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

async fn api_internal_shutdown(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<TokenQuery>,
) -> Response {
    if !state.local_ipc || is_proxied_human_ingress(&state, &headers) {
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

async fn api_install_acp_profile(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<TokenQuery>,
    Json(body): Json<workbench_proto::InstallAcpProfileRequest>,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers, q.token.as_deref()) {
        return resp;
    }
    let profile = body.profile.trim().to_owned();
    if profile.is_empty() {
        return json_err(StatusCode::BAD_REQUEST, "profile is required");
    }
    let engine = state.engine.clone();
    let res = tokio::task::spawn_blocking(move || engine.install_acp_profile(&profile)).await;
    *state.host_cache.write().await = None;
    match res {
        Ok(Ok(payload)) => {
            let status = if payload.ok {
                StatusCode::OK
            } else {
                StatusCode::UNPROCESSABLE_ENTITY
            };
            (status, Json(payload)).into_response()
        }
        Ok(Err(err)) => json_err(StatusCode::BAD_REQUEST, err),
        Err(err) => json_err(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("ACP install task failed: {err}"),
        ),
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

mod assets;
mod attention;
mod async_questions;
mod auth;
mod auth_providers;
mod authz;
mod bot_dream_runner;
mod bots;
mod cluster_events;
mod config;
mod files;
mod files_ws;
mod hive;
mod hive_fs;
mod light_node;
mod locales;
mod memory;
mod node_proxy;
mod plugin_service;
mod plugins;
mod recovery;
mod remote_transport;
mod send_outbox;
mod session_delegate;
mod session_stream;
mod sessions;
mod store;
mod tasks;
#[cfg(test)]
mod tests;
mod themes;
mod triggers;
mod wakeup;
mod workflows;

pub(crate) use assets::*;
use async_questions::*;
use attention::*;
use auth::*;
use auth_providers::*;
use authz::*;
pub use bot_dream_runner::{DreamCancelToken, InFlightDream};
use bot_dream_runner::*;
use bots::*;
pub use cluster_events::ClusterEventHub;
use cluster_events::*;
use config::*;
use files::*;
use files_ws::*;
pub use hive::HiveStreamHub;
use hive::*;
pub use hive_fs::HiveFsUploadRegistry;
use hive_fs::*;
use light_node::*;
use locales::*;
use memory::*;
use node_proxy::*;
use plugin_service::*;
pub use plugin_service::{PluginServiceManager, run_plugin_service_reaper_loop};
use plugins::*;
use recovery::*;
use remote_transport::*;
use send_outbox::*;
use session_delegate::*;
use session_stream::*;
use sessions::*;
use store::*;
use tasks::*;
use themes::*;
use triggers::*;
use wakeup::*;
use workflows::*;

pub use bots::run_bot_supervisor_loop;
pub use config::run_cluster_config_autosync_loop;
pub use send_outbox::run_send_outbox_loop;
pub use store::run_peer_store_autosync_loop;
pub use triggers::{run_trigger_scheduler_loop, run_trigger_scheduler_loop_with_state};
pub use wakeup::{run_delegated_parent_wakeup_loop, run_remote_subagent_pull_loop};
pub use workflows::{handle_hive_workflow_trigger, run_workflow_supervisor_loop};
