//! Event-driven Axum HTTP/1.1 Mesh transport server & client for Mac <-> Windows/Linux gateway links.
//!
//! Endpoints (mountable either standalone via [`MeshHttpServer`] or inside `anix-web` via [`build_mesh_router`]):
//! - `GET  /join.md` (and `GET /` on standalone server): human/agent-readable Markdown join guide.
//! - `GET  /v1/health`: liveness & basic node metadata.
//! - `GET  /v1/events`: Server-Sent Events stream of live [`TopologySnapshot`] updates.
//! - `GET  /v1/topology`: full local topology snapshot with peers, latencies, and recent route events.
//! - `GET  /v1/peers`: this gateway's announcement (`node_id`, `advertise`, aggregated capabilities).
//! - `POST /v1/gossip`: bidirectional peer announcement exchange.
//! - `POST /v1/envelope`: inject a routed `MaildirEnvelope` from a remote gateway into local inbox.
//! - `POST /v1/reply`: deliver a correlated reply envelope from a remote gateway into `.hive-replies`.

use std::collections::BTreeMap;
use std::convert::Infallible;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::path::PathBuf;
#[cfg(unix)]
use std::sync::atomic::{AtomicI32, Ordering};
use std::sync::{Arc, Condvar, Mutex, RwLock, mpsc};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use axum::Router;
use axum::body::{Body, Bytes};
use axum::extract::ws::{Message as AxumWsMsg, WebSocket, WebSocketUpgrade};
use axum::extract::{DefaultBodyLimit, Path as AxumPath, Request, State};
use axum::http::{HeaderMap, HeaderName, HeaderValue, StatusCode, Uri, header};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::{any, delete, get, post};
use futures_util::{SinkExt, StreamExt, stream};
use hive_router::{Endpoint, MaildirEnvelope, PeerCard};
use serde::{Deserialize, Serialize};
use tokio::sync::{broadcast, oneshot};

use crate::maildir;

const MAX_HTTP_BODY_BYTES: usize = 2 * 1024 * 1024;

/// Lightweight cross-thread wakeup signal used to wake [`crate::HiveGateway`] immediately
/// when an HTTP `/v1/envelope`, `/v1/reply`, or `/v1/gossip` arrives.
#[derive(Debug)]
pub struct WakeSignal {
    notified: Mutex<bool>,
    cv: Condvar,
    #[cfg(unix)]
    wake_fd: AtomicI32,
}

impl Default for WakeSignal {
    fn default() -> Self {
        Self::new()
    }
}

impl WakeSignal {
    pub fn new() -> Self {
        Self {
            notified: Mutex::new(false),
            cv: Condvar::new(),
            #[cfg(unix)]
            wake_fd: AtomicI32::new(-1),
        }
    }

    #[cfg(unix)]
    pub fn set_wake_fd(&self, fd: i32) {
        self.wake_fd.store(fd, Ordering::Release);
    }

    pub fn notify(&self) {
        if let Ok(mut flag) = self.notified.lock() {
            *flag = true;
            self.cv.notify_all();
        }
        #[cfg(unix)]
        {
            let fd = self.wake_fd.load(Ordering::Acquire);
            if fd >= 0 {
                let b = 1u8;
                // SAFETY: Non-blocking 1-byte write to attached self-pipe FD.
                unsafe {
                    let _ = libc::write(fd, (&b as *const u8).cast(), 1);
                }
            }
        }
    }

    /// Block until notified or `timeout` elapses. Returns `true` if woken by signal.
    pub fn wait_timeout(&self, timeout: Duration) -> bool {
        let Ok(mut flag) = self.notified.lock() else {
            thread::sleep(timeout);
            return false;
        };
        if *flag {
            *flag = false;
            return true;
        }
        let Ok((mut guard, _)) = self.cv.wait_timeout(flag, timeout) else {
            return false;
        };
        if *guard {
            *guard = false;
            true
        } else {
            false
        }
    }
}

/// Dynamic hot-reload network configuration sent to a running `HiveGateway` so
/// `hive join`, `hive invite`, and `hive apply` take effect without restarting `anix-agent daemon`.
#[derive(Debug, Clone)]
pub struct NetworkReloadConfig {
    pub listen_addr: Option<String>,
    pub advertise_addr: Option<String>,
    pub token: Option<String>,
    pub seeds: Vec<String>,
    pub relay_url: Option<String>,
    pub direct_reachable: bool,
    pub labels: BTreeMap<String, String>,
    pub taints: Vec<String>,
}

/// Dynamic local peer registration & live network hot-reload command (used by plugins, sidecars,
/// `HiveReconciler`, `POST /api/hive/register`, and `POST /api/hive/reload`).
#[derive(Debug, Clone)]
pub enum LocalPeerCmd {
    Register {
        card: PeerCard,
        ttl_secs: Option<u64>,
    },
    Unregister(String),
    ReloadNetwork(Box<NetworkReloadConfig>),
}

/// JSON payload accepted by `POST /v1/register` and `POST /api/hive/register`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RegisterPeerPayload {
    #[serde(flatten)]
    pub card: PeerCard,
    /// Optional lease TTL in seconds; if omitted or 0, stays registered until explicitly unregistered.
    #[serde(default)]
    pub ttl_secs: Option<u64>,
}

/// Lightweight peer hint carried in gossip announcements for 3+ node P2P transitive mesh discovery.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KnownPeerHint {
    pub node_id: String,
    pub advertise: String,
}

/// Bidirectional gossip payload advertised by a Hive gateway.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PeerAnnouncement {
    pub node_id: String,
    pub advertise: String,
    #[serde(default)]
    pub revision: u64,
    #[serde(default)]
    pub capabilities: Vec<String>,
    #[serde(default)]
    pub labels: BTreeMap<String, String>,
    #[serde(default)]
    pub taints: Vec<String>,
    #[serde(default)]
    pub os: String,
    #[serde(default)]
    pub arch: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub known_peers: Vec<KnownPeerHint>,
}

impl PeerAnnouncement {
    /// Convert a remote gateway's announcement into a routable `PeerCard`.
    pub fn into_peer_card(self) -> PeerCard {
        let ep = if self.advertise.contains("://") {
            self.advertise
        } else {
            format!("anixh://{}", self.advertise)
        };
        let mut caps = self.capabilities;
        let ping_cap = format!("ping.{}", self.node_id.to_ascii_lowercase());
        if !caps.iter().any(|c| c.eq_ignore_ascii_case(&ping_cap)) {
            caps.push(ping_cap);
        }
        let mut labels = self.labels;
        if !self.os.is_empty() {
            labels.entry("os".into()).or_insert_with(|| self.os.clone());
        }
        if !self.arch.is_empty() {
            labels
                .entry("arch".into())
                .or_insert_with(|| self.arch.clone());
        }
        PeerCard {
            id: self.node_id,
            endpoint: Endpoint::from(ep),
            capabilities: caps,
            labels,
            taints: self.taints,
            is_relay: true,
            cost_tier: 1,
            max_concurrency: 16,
            timeout_ms: 60_000,
            enabled: true,
        }
    }
}

/// Single peer entry exposed in `GET /v1/topology`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TopologyPeerView {
    pub id: String,
    pub endpoint: String,
    pub scheme: String,
    pub capabilities: Vec<String>,
    #[serde(default)]
    pub labels: BTreeMap<String, String>,
    #[serde(default)]
    pub taints: Vec<String>,
    pub is_relay: bool,
    pub dynamic: bool,
    pub enabled: bool,
    pub cost_tier: u8,
    pub max_concurrency: u32,
    pub inflight: u32,
    pub ewma_latency_ms: f64,
    pub successes: u64,
    pub failures: u64,
    pub pheromones: BTreeMap<String, f64>,
}

/// Recent routing event record exposed in `GET /v1/topology` for live traffic animation.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RouteEventRecord {
    pub seq: u64,
    pub ts_ms: u64,
    pub kind: String,
    pub node_id: String,
    pub target: String,
    pub peer_id: Option<String>,
    pub exit_code: Option<i32>,
    pub detail: String,
}

/// Full local topology snapshot returned by `GET /v1/topology`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TopologySnapshot {
    pub ok: bool,
    pub node_id: String,
    pub advertise: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub listen: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub seeds: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub relay_url: Option<String>,
    #[serde(default)]
    pub relay_connected: bool,
    #[serde(default)]
    pub workbench_available: bool,
    #[serde(default)]
    pub dlq_count: usize,
    pub os: String,
    pub arch: String,
    pub uptime_ms: u64,
    pub inflight: usize,
    pub capabilities: Vec<String>,
    #[serde(default)]
    pub labels: BTreeMap<String, String>,
    #[serde(default)]
    pub taints: Vec<String>,
    pub peers: Vec<TopologyPeerView>,
    pub recent_events: Vec<RouteEventRecord>,
}

/// Shared state read by Axum handlers (both standalone and mounted inside `anix-web`).
#[derive(Debug)]
pub struct MeshSharedState {
    pub node_id: String,
    advertise: RwLock<String>,
    token: RwLock<Option<String>>,
    pub inbox_dir: PathBuf,
    pub reply_inbox_dir: PathBuf,
    pub self_announcement: RwLock<PeerAnnouncement>,
    pub topology: RwLock<TopologySnapshot>,
    pub sse_tx: broadcast::Sender<String>,
    pub join_markdown: RwLock<String>,
    pub gossip_tx: mpsc::Sender<PeerAnnouncement>,
    pub local_peer_tx: mpsc::Sender<LocalPeerCmd>,
    pub wakeup: Arc<WakeSignal>,
    workbench_web_sock: RwLock<Option<PathBuf>>,
    started_at: std::time::Instant,
}

impl MeshSharedState {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        node_id: String,
        advertise: String,
        token: Option<String>,
        inbox_dir: PathBuf,
        reply_inbox_dir: PathBuf,
        join_markdown: String,
        gossip_tx: mpsc::Sender<PeerAnnouncement>,
        local_peer_tx: mpsc::Sender<LocalPeerCmd>,
        wakeup: Arc<WakeSignal>,
    ) -> Arc<Self> {
        let initial_ann = PeerAnnouncement {
            node_id: node_id.clone(),
            advertise: advertise.clone(),
            revision: 1,
            capabilities: vec![format!("ping.{}", node_id.to_ascii_lowercase())],
            labels: BTreeMap::new(),
            taints: Vec::new(),
            os: std::env::consts::OS.to_string(),
            arch: std::env::consts::ARCH.to_string(),
            known_peers: Vec::new(),
        };

        let initial_topology = TopologySnapshot {
            ok: true,
            node_id: node_id.clone(),
            advertise: advertise.clone(),
            listen: None,
            seeds: Vec::new(),
            relay_url: None,
            relay_connected: false,
            workbench_available: false,
            dlq_count: 0,
            os: std::env::consts::OS.to_string(),
            arch: std::env::consts::ARCH.to_string(),
            uptime_ms: 0,
            inflight: 0,
            capabilities: initial_ann.capabilities.clone(),
            labels: BTreeMap::new(),
            taints: Vec::new(),
            peers: Vec::new(),
            recent_events: Vec::new(),
        };

        let (sse_tx, _) = broadcast::channel(64);
        Arc::new(Self {
            node_id,
            advertise: RwLock::new(advertise),
            token: RwLock::new(token),
            inbox_dir,
            reply_inbox_dir,
            self_announcement: RwLock::new(initial_ann),
            topology: RwLock::new(initial_topology),
            sse_tx,
            join_markdown: RwLock::new(join_markdown),
            gossip_tx,
            local_peer_tx,
            wakeup,
            workbench_web_sock: RwLock::new(None),
            started_at: std::time::Instant::now(),
        })
    }

    pub fn set_workbench_web_sock(&self, path: PathBuf) {
        if let Ok(mut slot) = self.workbench_web_sock.write() {
            *slot = Some(path);
        }
        if let Ok(mut topo) = self.topology.write() {
            topo.workbench_available = true;
        }
    }

    pub fn workbench_web_sock(&self) -> Option<PathBuf> {
        self.workbench_web_sock.read().ok().and_then(|g| g.clone())
    }

    pub fn has_workbench_web_sock(&self) -> bool {
        self.workbench_web_sock
            .read()
            .ok()
            .is_some_and(|g| g.is_some())
    }

    pub fn advertise(&self) -> String {
        self.advertise
            .read()
            .map(|g| g.clone())
            .unwrap_or_else(|_| format!("local://{}", self.node_id))
    }

    pub fn set_advertise(&self, adv: String) {
        if let Ok(mut g) = self.advertise.write() {
            *g = adv.clone();
        }
        if let Ok(mut ann) = self.self_announcement.write() {
            ann.advertise = adv;
        }
    }

    pub fn token(&self) -> Option<String> {
        self.token.read().ok().and_then(|g| g.clone())
    }

    pub fn set_token(&self, token: Option<String>) {
        if let Ok(mut g) = self.token.write() {
            *g = token;
        }
    }

    /// Hot-reload network settings (`listen`, `advertise`, `token`, `seeds`, `relay`, `labels`, `taints`)
    /// inside a running `HiveGateway` without restarting `anix-agent daemon`.
    pub fn reload_network(&self, cfg: NetworkReloadConfig) {
        let _ = self
            .local_peer_tx
            .send(LocalPeerCmd::ReloadNetwork(Box::new(cfg)));
        self.wakeup.notify();
    }

    /// Dynamically register (or update) a local peer / plugin in memory without touching config files.
    pub fn register_local_peer(&self, card: PeerCard) {
        self.register_local_peer_with_ttl(card, None);
    }

    /// Dynamically register (or renew) a local peer with an optional TTL lease (in seconds).
    pub fn register_local_peer_with_ttl(&self, card: PeerCard, ttl_secs: Option<u64>) {
        let ttl = ttl_secs.filter(|&s| s > 0);
        let _ = self.local_peer_tx.send(LocalPeerCmd::Register {
            card,
            ttl_secs: ttl,
        });
        self.wakeup.notify();
    }

    /// Dynamically unregister a local peer / plugin (e.g. when its socket closes or deployment stops).
    pub fn unregister_local_peer(&self, peer_id: impl Into<String>) {
        let _ = self
            .local_peer_tx
            .send(LocalPeerCmd::Unregister(peer_id.into()));
        self.wakeup.notify();
    }

    pub fn update_capabilities(
        &self,
        revision: u64,
        advertise: String,
        capabilities: Vec<String>,
        labels: BTreeMap<String, String>,
        taints: Vec<String>,
        known_peers: Vec<KnownPeerHint>,
    ) {
        if let Ok(mut ann) = self.self_announcement.write() {
            ann.revision = revision;
            ann.advertise = advertise;
            ann.capabilities = capabilities;
            ann.labels = labels;
            ann.taints = taints;
            ann.known_peers = known_peers;
        }
    }

    pub fn update_topology(&self, mut snapshot: TopologySnapshot) {
        snapshot.workbench_available = self.has_workbench_web_sock();
        let json = serde_json::to_string(&snapshot).ok();
        if let Ok(mut slot) = self.topology.write() {
            *slot = snapshot;
        }
        if let Some(payload) = json {
            let _ = self.sse_tx.send(payload);
        }
    }

    pub fn update_join_markdown(&self, md: String) {
        if let Ok(mut slot) = self.join_markdown.write() {
            *slot = md;
        }
    }

    pub fn topology_snapshot(&self) -> TopologySnapshot {
        let uptime_ms = self.started_at.elapsed().as_millis() as u64;
        let mut snap =
            self.topology
                .read()
                .map(|g| g.clone())
                .unwrap_or_else(|_| TopologySnapshot {
                    ok: true,
                    node_id: self.node_id.clone(),
                    advertise: self.advertise(),
                    listen: None,
                    seeds: Vec::new(),
                    relay_url: None,
                    relay_connected: false,
                    workbench_available: self.has_workbench_web_sock(),
                    dlq_count: 0,
                    os: std::env::consts::OS.to_string(),
                    arch: std::env::consts::ARCH.to_string(),
                    uptime_ms,
                    inflight: 0,
                    capabilities: Vec::new(),
                    labels: BTreeMap::new(),
                    taints: Vec::new(),
                    peers: Vec::new(),
                    recent_events: Vec::new(),
                });
        snap.uptime_ms = uptime_ms;
        snap.workbench_available = self.has_workbench_web_sock();
        snap
    }
}

/// Build the Axum router exposing all Hive Mesh endpoints (`/join.md`, `/v1/*`).
///
/// Can be mounted directly onto `anix-web`'s router so WebUI and Hive Mesh share a single port.
pub fn build_mesh_router(state: Arc<MeshSharedState>) -> Router {
    Router::new()
        .route("/join.md", get(handle_join_md))
        .route("/v1/health", get(handle_health))
        .route("/v1/events", get(handle_events))
        .route("/v1/topology", get(handle_topology))
        .route("/v1/peers", get(handle_peers))
        .route("/v1/gossip", post(handle_gossip))
        .route("/v1/register", post(handle_register_peer))
        .route("/v1/register/{id}", delete(handle_unregister_peer))
        .route("/v1/envelope", post(handle_envelope))
        .route("/v1/reply", post(handle_reply))
        .route("/v1/workbench/ws", get(handle_workbench_ws))
        .route("/v1/workbench/{*rest}", any(handle_workbench_http))
        .layer(DefaultBodyLimit::max(MAX_HTTP_BODY_BYTES))
        .with_state(state)
}

fn check_mesh_auth(headers: &HeaderMap, state: &MeshSharedState) -> Result<(), Response> {
    let Some(expected) = state.token() else {
        return Ok(());
    };
    let supplied = headers
        .get("x-hive-token")
        .and_then(|v| v.to_str().ok())
        .or_else(|| {
            headers
                .get(header::AUTHORIZATION)
                .and_then(|v| v.to_str().ok())
                .and_then(|v| {
                    v.strip_prefix("Bearer ")
                        .or_else(|| v.strip_prefix("bearer "))
                })
        });
    if supplied == Some(expected.as_str()) {
        Ok(())
    } else {
        Err((
            StatusCode::UNAUTHORIZED,
            [(header::CONTENT_TYPE, "application/json")],
            r#"{"ok":false,"error":"invalid or missing hive token"}"#,
        )
            .into_response())
    }
}

async fn handle_join_md(State(state): State<Arc<MeshSharedState>>) -> Response {
    let md = state
        .join_markdown
        .read()
        .map(|g| g.clone())
        .unwrap_or_default();
    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, "text/markdown; charset=utf-8")],
        md,
    )
        .into_response()
}

async fn handle_health(State(state): State<Arc<MeshSharedState>>) -> Response {
    let caps = state
        .self_announcement
        .read()
        .map(|g| g.capabilities.clone())
        .unwrap_or_default();
    let payload = serde_json::json!({
        "ok": true,
        "node_id": state.node_id,
        "advertise": state.advertise(),
        "os": std::env::consts::OS,
        "arch": std::env::consts::ARCH,
        "capabilities": caps,
    });
    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, "application/json")],
        serde_json::to_vec(&payload).unwrap_or_default(),
    )
        .into_response()
}

async fn handle_topology(
    State(state): State<Arc<MeshSharedState>>,
    headers: HeaderMap,
) -> Response {
    if let Err(resp) = check_mesh_auth(&headers, &state) {
        return resp;
    }
    let bytes = state
        .topology
        .read()
        .ok()
        .and_then(|g| serde_json::to_vec(&*g).ok())
        .unwrap_or_else(|| b"{}".to_vec());
    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, "application/json")],
        bytes,
    )
        .into_response()
}

async fn handle_peers(State(state): State<Arc<MeshSharedState>>, headers: HeaderMap) -> Response {
    if let Err(resp) = check_mesh_auth(&headers, &state) {
        return resp;
    }
    let ann = state.self_announcement.read().map(|g| g.clone()).ok();
    let bytes = serde_json::to_vec(&ann).unwrap_or_else(|_| b"{}".to_vec());
    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, "application/json")],
        bytes,
    )
        .into_response()
}

async fn handle_events(State(state): State<Arc<MeshSharedState>>, headers: HeaderMap) -> Response {
    if let Err(resp) = check_mesh_auth(&headers, &state) {
        return resp;
    }
    let rx = state.sse_tx.subscribe();
    let initial = state
        .topology
        .read()
        .ok()
        .and_then(|g| serde_json::to_string(&*g).ok());

    let stream = stream::unfold((initial, rx), |(mut init, mut rx)| async move {
        if let Some(first) = init.take() {
            let ev = Event::default().event("topology").data(first);
            return Some((Ok::<Event, Infallible>(ev), (None, rx)));
        }
        loop {
            match rx.recv().await {
                Ok(payload) => {
                    let ev = Event::default().event("topology").data(payload);
                    return Some((Ok::<Event, Infallible>(ev), (None, rx)));
                }
                Err(broadcast::error::RecvError::Lagged(_)) => continue,
                Err(broadcast::error::RecvError::Closed) => return None,
            }
        }
    });

    Sse::new(stream)
        .keep_alive(
            KeepAlive::new()
                .interval(Duration::from_secs(20))
                .text("keepalive"),
        )
        .into_response()
}

async fn handle_gossip(
    State(state): State<Arc<MeshSharedState>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if let Err(resp) = check_mesh_auth(&headers, &state) {
        return resp;
    }
    match serde_json::from_slice::<PeerAnnouncement>(&body) {
        Ok(remote) => {
            let _ = state.gossip_tx.send(remote);
            state.wakeup.notify();
            let mine = state.self_announcement.read().map(|g| g.clone()).ok();
            let bytes = serde_json::to_vec(&mine).unwrap_or_else(|_| b"{}".to_vec());
            (
                StatusCode::OK,
                [(header::CONTENT_TYPE, "application/json")],
                bytes,
            )
                .into_response()
        }
        Err(err) => {
            let resp = serde_json::json!({"ok": false, "error": format!("bad gossip JSON: {err}")});
            (
                StatusCode::BAD_REQUEST,
                [(header::CONTENT_TYPE, "application/json")],
                serde_json::to_vec(&resp).unwrap_or_default(),
            )
                .into_response()
        }
    }
}

async fn handle_register_peer(
    State(state): State<Arc<MeshSharedState>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if let Err(resp) = check_mesh_auth(&headers, &state) {
        return resp;
    }
    match serde_json::from_slice::<RegisterPeerPayload>(&body) {
        Ok(payload) => {
            let id = payload.card.id.clone();
            let ttl_secs = payload.ttl_secs.filter(|&s| s > 0);
            state.register_local_peer_with_ttl(payload.card, ttl_secs);
            let resp = serde_json::json!({"ok": true, "id": id, "ttl_secs": ttl_secs});
            (
                StatusCode::OK,
                [(header::CONTENT_TYPE, "application/json")],
                serde_json::to_vec(&resp).unwrap_or_default(),
            )
                .into_response()
        }
        Err(err) => {
            let resp =
                serde_json::json!({"ok": false, "error": format!("bad PeerCard JSON: {err}")});
            (
                StatusCode::BAD_REQUEST,
                [(header::CONTENT_TYPE, "application/json")],
                serde_json::to_vec(&resp).unwrap_or_default(),
            )
                .into_response()
        }
    }
}

async fn handle_unregister_peer(
    State(state): State<Arc<MeshSharedState>>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
) -> Response {
    if let Err(resp) = check_mesh_auth(&headers, &state) {
        return resp;
    }
    state.unregister_local_peer(id.clone());
    let resp = serde_json::json!({"ok": true, "id": id});
    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, "application/json")],
        serde_json::to_vec(&resp).unwrap_or_default(),
    )
        .into_response()
}

async fn handle_envelope(
    State(state): State<Arc<MeshSharedState>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if let Err(resp) = check_mesh_auth(&headers, &state) {
        return resp;
    }
    match serde_json::from_slice::<MaildirEnvelope>(&body) {
        Ok(env) => {
            let dir = state.inbox_dir.clone();
            let res = tokio::task::spawn_blocking(move || maildir::deliver_maildir(&dir, &env))
                .await
                .unwrap_or_else(|e| Err(std::io::Error::other(format!("task join error: {e}"))));
            match res {
                Ok(_) => {
                    state.wakeup.notify();
                    (
                        StatusCode::ACCEPTED,
                        [(header::CONTENT_TYPE, "application/json")],
                        r#"{"ok":true}"#,
                    )
                        .into_response()
                }
                Err(err) => {
                    let resp = serde_json::json!({"ok": false, "error": format!("inbox write failed: {err}")});
                    (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        [(header::CONTENT_TYPE, "application/json")],
                        serde_json::to_vec(&resp).unwrap_or_default(),
                    )
                        .into_response()
                }
            }
        }
        Err(err) => {
            let resp =
                serde_json::json!({"ok": false, "error": format!("bad envelope JSON: {err}")});
            (
                StatusCode::BAD_REQUEST,
                [(header::CONTENT_TYPE, "application/json")],
                serde_json::to_vec(&resp).unwrap_or_default(),
            )
                .into_response()
        }
    }
}

async fn handle_reply(
    State(state): State<Arc<MeshSharedState>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if let Err(resp) = check_mesh_auth(&headers, &state) {
        return resp;
    }
    match serde_json::from_slice::<MaildirEnvelope>(&body) {
        Ok(env) => {
            let dir = state.reply_inbox_dir.clone();
            let res = tokio::task::spawn_blocking(move || maildir::deliver_maildir(&dir, &env))
                .await
                .unwrap_or_else(|e| Err(std::io::Error::other(format!("task join error: {e}"))));
            match res {
                Ok(_) => {
                    state.wakeup.notify();
                    (
                        StatusCode::ACCEPTED,
                        [(header::CONTENT_TYPE, "application/json")],
                        r#"{"ok":true}"#,
                    )
                        .into_response()
                }
                Err(err) => {
                    let resp = serde_json::json!({"ok": false, "error": format!("reply write failed: {err}")});
                    (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        [(header::CONTENT_TYPE, "application/json")],
                        serde_json::to_vec(&resp).unwrap_or_default(),
                    )
                        .into_response()
                }
            }
        }
        Err(err) => {
            let resp = serde_json::json!({"ok": false, "error": format!("bad reply JSON: {err}")});
            (
                StatusCode::BAD_REQUEST,
                [(header::CONTENT_TYPE, "application/json")],
                serde_json::to_vec(&resp).unwrap_or_default(),
            )
                .into_response()
        }
    }
}

fn check_mesh_auth_with_query(
    headers: &HeaderMap,
    query: Option<&str>,
    state: &MeshSharedState,
) -> Result<(), Response> {
    if check_mesh_auth(headers, state).is_ok() {
        return Ok(());
    }
    if let Some(expected) = state.token()
        && let Some(q) = query
    {
        for pair in q.split('&') {
            if let Some((k, v)) = pair.split_once('=')
                && k == "token"
                && v == expected.as_str()
            {
                return Ok(());
            }
        }
    }
    Err((
        StatusCode::UNAUTHORIZED,
        [(header::CONTENT_TYPE, "application/json")],
        r#"{"ok":false,"error":"invalid or missing hive token"}"#,
    )
        .into_response())
}

fn is_hop_by_hop_header(name: &HeaderName) -> bool {
    matches!(
        name.as_str(),
        "connection"
            | "keep-alive"
            | "proxy-authenticate"
            | "proxy-authorization"
            | "te"
            | "trailers"
            | "transfer-encoding"
            | "upgrade"
    )
}

#[cfg(unix)]
type WorkbenchUpstream = tokio::net::UnixStream;
#[cfg(not(unix))]
type WorkbenchUpstream = tokio::net::TcpStream;

#[cfg(unix)]
async fn connect_local_workbench(
    web_sock: &std::path::Path,
) -> std::io::Result<(WorkbenchUpstream, Option<String>)> {
    let stream = tokio::net::UnixStream::connect(web_sock).await?;
    Ok((stream, None))
}

#[cfg(not(unix))]
async fn connect_local_workbench(
    web_sock: &std::path::Path,
) -> std::io::Result<(WorkbenchUpstream, Option<String>)> {
    let raw = std::fs::read_to_string(web_sock)?;
    let mut parts = raw.split_whitespace();
    let (Some(addr), Some(tok)) = (parts.next(), parts.next()) else {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "malformed local workbench descriptor",
        ));
    };
    let stream = tokio::net::TcpStream::connect(addr).await?;
    let _ = stream.set_nodelay(true);
    Ok((stream, Some(tok.to_owned())))
}

fn append_internal_token_query(path_and_query: &str, token: Option<&str>) -> String {
    let Some(tok) = token else {
        return path_and_query.to_owned();
    };
    let (path, query) = match path_and_query.split_once('?') {
        Some((p, q)) => (p, Some(q)),
        None => (path_and_query, None),
    };
    let mut kept: Vec<&str> = query
        .map(|q| {
            q.split('&')
                .filter(|pair| !pair.is_empty() && !pair.starts_with("token="))
                .collect()
        })
        .unwrap_or_default();
    let tok_pair = format!("token={tok}");
    kept.push(&tok_pair);
    format!("{path}?{}", kept.join("&"))
}

async fn handle_workbench_http(
    State(state): State<Arc<MeshSharedState>>,
    AxumPath(rest): AxumPath<String>,
    req: Request,
) -> Response {
    if let Err(resp) = check_mesh_auth_with_query(req.headers(), req.uri().query(), &state) {
        return resp;
    }
    let Some(web_sock) = state.workbench_web_sock() else {
        return (
            StatusCode::NOT_FOUND,
            [(header::CONTENT_TYPE, "application/json")],
            r#"{"ok":false,"error":"workbench bridge not enabled on this node"}"#,
        )
            .into_response();
    };
    let (stream, upstream_token) = match connect_local_workbench(&web_sock).await {
        Ok(pair) => pair,
        Err(err) => {
            return (
                StatusCode::BAD_GATEWAY,
                format!("local workbench socket unavailable: {err}"),
            )
                .into_response();
        }
    };
    let io = hyper_util::rt::TokioIo::new(stream);
    let (mut sender, conn) = match hyper::client::conn::http1::handshake(io).await {
        Ok(pair) => pair,
        Err(err) => {
            return (
                StatusCode::BAD_GATEWAY,
                format!("local workbench handshake failed: {err}"),
            )
                .into_response();
        }
    };
    tokio::spawn(async move {
        let _ = conn.await;
    });

    let (parts, body) = req.into_parts();
    let clean_rest = rest.trim_start_matches('/');
    let path_and_query = match parts.uri.query() {
        Some(q) if !q.is_empty() => format!("/{clean_rest}?{q}"),
        _ => format!("/{clean_rest}"),
    };
    let authed_pq = append_internal_token_query(&path_and_query, upstream_token.as_deref());
    let Ok(upstream_uri) = authed_pq.parse::<Uri>() else {
        return (StatusCode::BAD_REQUEST, "invalid workbench path").into_response();
    };

    let mut out_req = hyper::Request::builder()
        .method(parts.method)
        .uri(upstream_uri);
    if let Some(hdrs) = out_req.headers_mut() {
        for (name, val) in &parts.headers {
            if !is_hop_by_hop_header(name)
                && name != header::HOST
                && name != header::AUTHORIZATION
                && name.as_str() != "x-hive-token"
            {
                hdrs.append(name.clone(), val.clone());
            }
        }
        if let Some(ref tok) = upstream_token
            && let Ok(val) = HeaderValue::from_str(&format!("Bearer {tok}"))
        {
            hdrs.insert(header::AUTHORIZATION, val);
        }
        hdrs.insert(header::HOST, HeaderValue::from_static("localhost"));
        hdrs.insert(header::CONNECTION, HeaderValue::from_static("close"));
    }
    let Ok(out_req) = out_req.body(body) else {
        return (StatusCode::INTERNAL_SERVER_ERROR, "proxy build failed").into_response();
    };
    let upstream_resp = match sender.send_request(out_req).await {
        Ok(r) => r,
        Err(err) => {
            return (
                StatusCode::BAD_GATEWAY,
                format!("local workbench request failed: {err}"),
            )
                .into_response();
        }
    };
    let (mut resp_parts, resp_body) = upstream_resp.into_parts();
    resp_parts
        .headers
        .retain(|name, _| !is_hop_by_hop_header(name));
    Response::from_parts(resp_parts, Body::new(resp_body))
}

async fn handle_workbench_ws(
    State(state): State<Arc<MeshSharedState>>,
    headers: HeaderMap,
    uri: Uri,
    ws: WebSocketUpgrade,
) -> Response {
    if let Err(resp) = check_mesh_auth_with_query(&headers, uri.query(), &state) {
        return resp;
    }
    let Some(web_sock) = state.workbench_web_sock() else {
        return (
            StatusCode::NOT_FOUND,
            [(header::CONTENT_TYPE, "application/json")],
            r#"{"ok":false,"error":"workbench bridge not enabled on this node"}"#,
        )
            .into_response();
    };
    let (upstream_stream, upstream_token) = match connect_local_workbench(&web_sock).await {
        Ok(pair) => pair,
        Err(err) => {
            return (
                StatusCode::BAD_GATEWAY,
                format!("local workbench socket unavailable: {err}"),
            )
                .into_response();
        }
    };
    let raw_pq = match uri.query() {
        Some(q) if !q.is_empty() => format!("/ws?{q}"),
        _ => "/ws".to_string(),
    };
    let authed_pq = append_internal_token_query(&raw_pq, upstream_token.as_deref());
    let target_uri = format!("ws://localhost{authed_pq}");
    ws.on_upgrade(move |client_ws| bridge_workbench_ws(client_ws, upstream_stream, target_uri))
}

async fn bridge_workbench_ws(
    client_ws: WebSocket,
    upstream_stream: WorkbenchUpstream,
    target_uri: String,
) {
    use tokio_tungstenite::tungstenite::Message as TungMsg;

    let Ok((upstream_ws, _)) = tokio_tungstenite::client_async(&target_uri, upstream_stream).await
    else {
        return;
    };
    let (mut client_tx, mut client_rx) = client_ws.split();
    let (mut up_tx, mut up_rx) = upstream_ws.split();

    let c2u = async {
        while let Some(Ok(msg)) = client_rx.next().await {
            let mapped = match msg {
                AxumWsMsg::Text(t) => TungMsg::Text(t.as_str().into()),
                AxumWsMsg::Binary(b) => TungMsg::Binary(b),
                AxumWsMsg::Ping(p) => TungMsg::Ping(p),
                AxumWsMsg::Pong(p) => TungMsg::Pong(p),
                AxumWsMsg::Close(_) => {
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
                TungMsg::Text(t) => AxumWsMsg::Text(t.as_str().into()),
                TungMsg::Binary(b) => AxumWsMsg::Binary(b),
                TungMsg::Ping(p) => AxumWsMsg::Ping(p),
                TungMsg::Pong(p) => AxumWsMsg::Pong(p),
                TungMsg::Close(_) => {
                    let _ = client_tx.send(AxumWsMsg::Close(None)).await;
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

/// Running standalone Axum Mesh HTTP server bound to a TCP socket.
#[derive(Debug)]
pub struct MeshHttpServer {
    local_addr: SocketAddr,
    shared: Arc<MeshSharedState>,
    shutdown_tx: Option<oneshot::Sender<()>>,
    handle: Option<JoinHandle<()>>,
}

impl MeshHttpServer {
    #[allow(clippy::too_many_arguments)]
    pub fn start(
        listen_addr: &str,
        node_id: String,
        advertise_override: Option<String>,
        token: Option<String>,
        inbox_dir: PathBuf,
        reply_inbox_dir: PathBuf,
        join_markdown: String,
        gossip_tx: mpsc::Sender<PeerAnnouncement>,
        local_peer_tx: mpsc::Sender<LocalPeerCmd>,
        wakeup: Arc<WakeSignal>,
    ) -> Result<Self, String> {
        let std_listener = std::net::TcpListener::bind(listen_addr)
            .map_err(|e| format!("failed binding mesh HTTP listener on `{listen_addr}`: {e}"))?;
        let local_addr = std_listener
            .local_addr()
            .map_err(|e| format!("failed reading mesh listener local_addr: {e}"))?;
        std_listener
            .set_nonblocking(true)
            .map_err(|e| format!("failed setting mesh listener nonblocking: {e}"))?;

        let advertise = advertise_override.unwrap_or_else(|| local_addr.to_string());
        let shared = MeshSharedState::new(
            node_id,
            advertise,
            token,
            inbox_dir,
            reply_inbox_dir,
            join_markdown,
            gossip_tx,
            local_peer_tx,
            wakeup,
        );
        Self::spawn_with_listener(std_listener, local_addr, shared)
    }

    /// Bind a new Mesh HTTP listener reusing an existing `Arc<MeshSharedState>` (for live hot-reload).
    pub fn start_with_shared(
        listen_addr: &str,
        shared: Arc<MeshSharedState>,
    ) -> Result<Self, String> {
        let std_listener = std::net::TcpListener::bind(listen_addr)
            .map_err(|e| format!("failed binding mesh HTTP listener on `{listen_addr}`: {e}"))?;
        let local_addr = std_listener
            .local_addr()
            .map_err(|e| format!("failed reading mesh listener local_addr: {e}"))?;
        std_listener
            .set_nonblocking(true)
            .map_err(|e| format!("failed setting mesh listener nonblocking: {e}"))?;
        Self::spawn_with_listener(std_listener, local_addr, shared)
    }

    fn spawn_with_listener(
        std_listener: std::net::TcpListener,
        local_addr: SocketAddr,
        shared: Arc<MeshSharedState>,
    ) -> Result<Self, String> {
        let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();
        let router_state = Arc::clone(&shared);
        let handle = thread::spawn(move || {
            let rt = match tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()
            {
                Ok(rt) => rt,
                Err(_) => return,
            };
            rt.block_on(async move {
                let Ok(listener) = tokio::net::TcpListener::from_std(std_listener) else {
                    return;
                };
                let app = build_mesh_router(Arc::clone(&router_state)).merge(
                    Router::new()
                        .route("/", get(handle_join_md))
                        .with_state(router_state),
                );
                let _ = axum::serve(listener, app)
                    .with_graceful_shutdown(async move {
                        let _ = shutdown_rx.await;
                    })
                    .await;
            });
        });

        Ok(Self {
            local_addr,
            shared,
            shutdown_tx: Some(shutdown_tx),
            handle: Some(handle),
        })
    }

    pub fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    pub fn advertise(&self) -> String {
        self.shared.advertise()
    }

    pub fn shared(&self) -> Arc<MeshSharedState> {
        Arc::clone(&self.shared)
    }

    pub fn update_capabilities(
        &self,
        revision: u64,
        capabilities: Vec<String>,
        labels: BTreeMap<String, String>,
        taints: Vec<String>,
        known_peers: Vec<KnownPeerHint>,
    ) {
        self.shared.update_capabilities(
            revision,
            self.shared.advertise(),
            capabilities,
            labels,
            taints,
            known_peers,
        );
    }

    pub fn update_topology(&self, snapshot: TopologySnapshot) {
        self.shared.update_topology(snapshot);
    }

    pub fn update_join_markdown(&self, md: String) {
        self.shared.update_join_markdown(md);
    }
}

impl Drop for MeshHttpServer {
    fn drop(&mut self) {
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(());
        }
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

/// Extract `host:port` from `anixh://host:port[/...]`, `hive://host:port[/...]`, `http://host:port[/...]`, or bare `host:port`.
pub fn parse_mesh_host_port(endpoint: &str) -> Result<String, String> {
    let rest = endpoint
        .strip_prefix("anixh://")
        .or_else(|| endpoint.strip_prefix("hive://"))
        .or_else(|| endpoint.strip_prefix("http://"))
        .unwrap_or(endpoint);
    let host_port = rest.split('/').next().unwrap_or("").trim();
    if host_port.is_empty() || !host_port.contains(':') {
        return Err(format!(
            "invalid hive mesh address `{endpoint}` (expected `anixh://host:port`)"
        ));
    }
    Ok(host_port.to_string())
}

/// Send an HTTP/1.1 `POST` with JSON payload to a remote Hive gateway.
pub fn post_json(
    endpoint: &str,
    path: &str,
    token: Option<&str>,
    body: &[u8],
    timeout_ms: u64,
) -> Result<(u16, Vec<u8>), String> {
    let host_port = parse_mesh_host_port(endpoint)?;
    let timeout = Duration::from_millis(timeout_ms.clamp(500, 30_000));
    let addr = host_port
        .to_socket_addrs()
        .map_err(|e| format!("failed resolving `{host_port}`: {e}"))?
        .next()
        .ok_or_else(|| format!("no socket address resolved for `{host_port}`"))?;

    let mut stream = TcpStream::connect_timeout(&addr, timeout)
        .map_err(|e| format!("failed connecting to `{host_port}`: {e}"))?;
    let _ = stream.set_nodelay(true);
    let _ = stream.set_read_timeout(Some(timeout));
    let _ = stream.set_write_timeout(Some(timeout));

    let mut req = format!(
        "POST {path} HTTP/1.1\r\nHost: {host_port}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n",
        body.len()
    );
    if let Some(tok) = token {
        req.push_str(&format!("X-Hive-Token: {tok}\r\n"));
    }
    req.push_str("\r\n");

    let mut frame = Vec::with_capacity(req.len() + body.len());
    frame.extend_from_slice(req.as_bytes());
    frame.extend_from_slice(body);

    stream
        .write_all(&frame)
        .and_then(|()| stream.flush())
        .map_err(|e| format!("failed sending HTTP request to `{host_port}{path}`: {e}"))?;

    let mut raw_resp = Vec::new();
    stream
        .read_to_end(&mut raw_resp)
        .map_err(|e| format!("failed reading HTTP response from `{host_port}{path}`: {e}"))?;

    let split_pos = raw_resp
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or_else(|| format!("malformed HTTP response from `{host_port}{path}`"))?;
    let head = String::from_utf8_lossy(&raw_resp[..split_pos]);
    let status = head
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|code| code.parse::<u16>().ok())
        .ok_or_else(|| format!("missing HTTP status from `{host_port}{path}`"))?;
    let resp_body = raw_resp[split_pos + 4..].to_vec();
    Ok((status, resp_body))
}

/// Deliver a routed envelope to a remote Hive gateway via `POST /v1/envelope`.
pub fn send_remote_envelope(
    endpoint: &str,
    token: Option<&str>,
    envelope: &MaildirEnvelope,
    timeout_ms: u64,
) -> Result<(), String> {
    let payload =
        serde_json::to_vec(envelope).map_err(|e| format!("failed encoding envelope JSON: {e}"))?;
    let (status, resp_body) = post_json(endpoint, "/v1/envelope", token, &payload, timeout_ms)?;
    if (200..300).contains(&status) {
        Ok(())
    } else {
        Err(format!(
            "remote gateway `{endpoint}` rejected envelope (HTTP {status}): {}",
            String::from_utf8_lossy(&resp_body).trim()
        ))
    }
}

/// Deliver a correlated reply back to a remote Hive gateway via `POST /v1/reply`.
pub fn send_remote_reply(
    endpoint: &str,
    token: Option<&str>,
    reply: &MaildirEnvelope,
    timeout_ms: u64,
) -> Result<(), String> {
    let payload =
        serde_json::to_vec(reply).map_err(|e| format!("failed encoding reply JSON: {e}"))?;
    let (status, resp_body) = post_json(endpoint, "/v1/reply", token, &payload, timeout_ms)?;
    if (200..300).contains(&status) {
        Ok(())
    } else {
        Err(format!(
            "remote gateway `{endpoint}` rejected reply (HTTP {status}): {}",
            String::from_utf8_lossy(&resp_body).trim()
        ))
    }
}

/// Perform a bidirectional gossip handshake with a seed gateway (`POST /v1/gossip`).
pub fn gossip_with_seed(
    seed_endpoint: &str,
    token: Option<&str>,
    mine: &PeerAnnouncement,
) -> Result<PeerAnnouncement, String> {
    let payload =
        serde_json::to_vec(mine).map_err(|e| format!("failed encoding gossip JSON: {e}"))?;
    let (status, resp_body) = post_json(seed_endpoint, "/v1/gossip", token, &payload, 5_000)?;
    if !(200..300).contains(&status) {
        return Err(format!(
            "gossip with `{seed_endpoint}` failed (HTTP {status}): {}",
            String::from_utf8_lossy(&resp_body).trim()
        ));
    }
    serde_json::from_slice::<PeerAnnouncement>(&resp_body)
        .map_err(|e| format!("invalid gossip response from `{seed_endpoint}`: {e}"))
}

/// Generate a ready-to-paste Markdown join guide for Windows/macOS/Linux peers.
pub fn default_join_markdown(
    repo_url: &str,
    node_id: &str,
    advertise: &str,
    lan_hint: Option<&str>,
    token: Option<&str>,
) -> String {
    let token_flag_ps = match token {
        Some(t) => format!(" `--token {t}`"),
        None => String::new(),
    };
    let token_arg_ps = match token {
        Some(t) => format!(" --token \"{t}\""),
        None => String::new(),
    };
    let lan_line = match lan_hint {
        Some(lan) => format!("- LAN 备选地址: `anixh://{lan}` (`http://{lan}/join.md`)\n"),
        None => String::new(),
    };

    format!(
        r#"# Anix Hive 接入指南（`anix-agent`）

当前主机节点：**`{node_id}`**
- Tailscale 接入地址：`anixh://{advertise}`
{lan_line}- 仓库地址：`{repo_url}`
- 鉴权 Token：{token_note}

---

## 1. 一键加入蜂巢（macOS / Linux / Windows 通用）

```sh
anix-agent hive join "anixh://{advertise}"{token_arg_ps}
```

## 2. 双向连通性实测

```sh
anix-agent hive send --wait --timeout 15 peer://{node_id} "hello from remote"
```
"#,
        token_note = if token.is_some() {
            format!("已启用（启动时传{token_flag_ps}）")
        } else {
            "未设置（仅限 Tailscale 内网测试）".into()
        },
    )
}
