//! Lightweight Hive Relay / DERP server & outbound WebSocket client.
//!
//! Architecture:
//! - Nodes behind NAT / firewalls (or without Tailscale) open a single **outbound** WebSocket
//!   connection (`GET /v1/relay/ws`) to a public Relay VPS — zero inbound ports required.
//! - The Relay maintains a live directory of all connected nodes (`node_id`, `advertise_addr`,
//!   `direct_reachable`, `capabilities`, `labels`, `taints`) and broadcasts updates immediately.
//! - When two nodes can reach each other directly (Tailscale / LAN), `HiveGateway` delivers
//!   point-to-point HTTP first and falls back to Relay WS automatically on failure.
//! - For one-way NAT nodes (`direct_reachable == false`), traffic rides the Relay WS directly.

use std::collections::{BTreeMap, HashMap};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock, mpsc as std_mpsc};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axum::extract::ws::{Message as AxumWsMsg, WebSocket, WebSocketUpgrade};
use axum::extract::{Path as AxumPath, Query, State};
use axum::http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64_STD;
use futures_util::{SinkExt, StreamExt};
use hive_auth::{
    Action, CertVerifier, EnrollRequest, IdentityStore, NodeCert, PqServerConfig, RelayChallenge,
    RelayRegisterProof, RelaySealedEnvelope, RelaySessionCache, SignedCrl, SignedPolicy,
    SignedTrustRing, VerifiedCaller, ct_eq,
};
use hive_router::{Endpoint, MaildirEnvelope, PeerCard};
use http_body_util::BodyExt;
use hyper::body::Bytes;
use serde::{Deserialize, Serialize};
use tokio::sync::{mpsc as tokio_mpsc, oneshot};
use tokio_tungstenite::tungstenite::Message as TungMsg;
use uuid::Uuid;

use crate::maildir;
use crate::mesh_http::{
    MeshSharedState, WakeSignal, append_internal_token_query, connect_local_workbench,
    is_hop_by_hop_header,
};

pub type RelayPeerInfo = hive_wire::relay::RelayPeerInfo<NodeCert>;
pub type RelayFrame =
    hive_wire::relay::RelayFrame<NodeCert, RelayRegisterProof, RelaySealedEnvelope, EnrollRequest>;
type RelayTunnelPayload =
    hive_wire::relay::RelayTunnelPayload<SignedTrustRing, SignedCrl, SignedPolicy>;

/// Host routing operations on the shared relay directory record.
pub trait RelayPeerInfoExt {
    fn to_relay_card(&self) -> PeerCard;
    fn direct_candidate_endpoint(&self) -> Option<String>;
    fn metadata_eq(&self, other: &Self) -> bool;
}

impl RelayPeerInfoExt for RelayPeerInfo {
    /// Convert this relay-learned peer into a guaranteed-reachable `anixr://<node_id>` fallback
    /// `PeerCard`. Direct P2P upgrade (`anixh://<advertise_addr>`) is performed independently per
    /// peer pair only after an actual `APQT/1` direct gossip probe succeeds.
    fn to_relay_card(&self) -> PeerCard {
        let mut caps = self.capabilities.clone();
        let ping_cap = format!("ping.{}", self.node_id.to_ascii_lowercase());
        if !caps.iter().any(|c| c.eq_ignore_ascii_case(&ping_cap)) {
            caps.push(ping_cap);
        }
        let mut labels = self.labels.clone();
        if !self.os.is_empty() {
            labels.entry("os".into()).or_insert_with(|| self.os.clone());
        }
        if !self.arch.is_empty() {
            labels
                .entry("arch".into())
                .or_insert_with(|| self.arch.clone());
        }
        PeerCard {
            id: self.node_id.clone(),
            endpoint: Endpoint::from(format!("anixr://{}", self.node_id)),
            capabilities: caps,
            labels,
            taints: self.taints.clone(),
            // Relay-learned peers are reached directly via Blind-E2E `anixr://<node_id>`,
            // never as multi-hop transit gateways for other nodes.
            is_relay: false,
            cost_tier: 2,
            max_concurrency: 16,
            timeout_ms: 60_000,
            enabled: true,
        }
    }

    /// Extract normalized `anixh://host:port` candidate direct endpoint if advertised.
    fn direct_candidate_endpoint(&self) -> Option<String> {
        let addr = self.advertise_addr.as_deref()?.trim();
        if addr.is_empty() || addr.starts_with("local://") || addr.starts_with("anixr://") {
            return None;
        }
        if addr.contains("://") {
            Some(addr.to_owned())
        } else {
            Some(format!("anixh://{addr}"))
        }
    }

    /// Compare peer directory metadata ignoring transient `last_seen_sec` heartbeat timestamps.
    fn metadata_eq(&self, other: &Self) -> bool {
        self.node_id == other.node_id
            && self.advertise_addr == other.advertise_addr
            && self.direct_reachable == other.direct_reachable
            && self.capabilities == other.capabilities
            && self.labels == other.labels
            && self.taints == other.taints
            && self.os == other.os
            && self.arch == other.arch
            && self.session_epoch == other.session_epoch
            && self.cert == other.cert
    }
}

/// Decrypted HTTP response returned by [`RelayClientHandle::tunnel_http`].
#[derive(Debug, Clone)]
pub struct RelayHttpResponse {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

/// Events delivered to a locally-opened [`RelayWsClientStream`].
#[derive(Debug)]
enum RelayWsClientEvent {
    Opened { ok: bool, error: Option<String> },
    Text(String),
    Closed,
}

/// Live client-side WebSocket stream tunneled end-to-end encrypted through the Relay VPS.
#[derive(Debug)]
pub struct RelayWsClientStream {
    stream_id: String,
    to_node: String,
    handle: RelayClientHandle,
    rx: tokio_mpsc::UnboundedReceiver<RelayWsClientEvent>,
}

impl RelayWsClientStream {
    pub fn send_text(&self, text: String) -> Result<(), String> {
        self.handle.send_tunnel_payload(
            &self.to_node,
            &RelayTunnelPayload::WsClientText {
                stream_id: self.stream_id.clone(),
                text,
            },
        )
    }

    pub async fn recv_text(&mut self) -> Option<String> {
        while let Some(ev) = self.rx.recv().await {
            match ev {
                RelayWsClientEvent::Text(t) => return Some(t),
                RelayWsClientEvent::Closed => return None,
                RelayWsClientEvent::Opened { .. } => continue,
            }
        }
        None
    }

    pub fn close(self) {
        let _ = self.handle.send_tunnel_payload(
            &self.to_node,
            &RelayTunnelPayload::WsClose {
                stream_id: self.stream_id.clone(),
            },
        );
        if let Ok(mut map) = self.handle.client_ws_streams.lock() {
            map.remove(&self.stream_id);
        }
    }
}

// ─────────────────────────────── Relay Server (DERP Hub) ───────────────────────────────

/// Bounded per-connection outbound queue on the Relay Hub. Prevents a slow or stalled
/// cross-region peer from accumulating unbounded RAM or burying live frames behind stale ones.
const RELAY_CONN_QUEUE_CAP: usize = 256;

#[derive(Debug)]
struct ConnectedNode {
    conn_id: u64,
    cluster_fp: String,
    info: RelayPeerInfo,
    tx: tokio_mpsc::Sender<RelayFrame>,
}

/// Thread-safe directory & packet forwarder for `anix-agent hive relay`.
#[derive(Debug)]
pub struct RelayHub {
    pub token: Option<String>,
    pub advertise_url: String,
    /// Optional Cluster CA verifier if the Relay is dedicated to a single cluster.
    verifier: RwLock<Option<Arc<CertVerifier>>>,
    /// Optional disk IdentityStore to live-reload TrustChain & CRL revocations on `RegisterAuth`.
    verifier_store: Option<IdentityStore>,
    next_conn_id: AtomicU64,
    /// Connected nodes partitioned strictly by `(cluster_fp, node_id)`.
    nodes: RwLock<HashMap<(String, String), ConnectedNode>>,
    pending_enrolls: Mutex<HashMap<String, oneshot::Sender<(u16, String)>>>,
}

impl RelayHub {
    pub fn new(token: Option<String>, advertise_url: String) -> Arc<Self> {
        Self::new_pq(token, advertise_url, None)
    }

    /// Create a strict Post-Quantum RelayHub requiring ML-DSA-65 challenge-response & E2E sealed frames.
    pub fn new_pq(
        token: Option<String>,
        advertise_url: String,
        verifier: Option<Arc<CertVerifier>>,
    ) -> Arc<Self> {
        Arc::new(Self {
            token,
            advertise_url,
            verifier: RwLock::new(verifier),
            verifier_store: None,
            next_conn_id: AtomicU64::new(1),
            nodes: RwLock::new(HashMap::new()),
            pending_enrolls: Mutex::new(HashMap::new()),
        })
    }

    /// Create a cluster-dedicated RelayHub backed by a local [`IdentityStore`] that live-reloads
    /// TrustRing & CRL updates on every new `RegisterAuth` handshake.
    pub fn new_with_store(
        token: Option<String>,
        advertise_url: String,
        store: IdentityStore,
        initial_verifier: Arc<CertVerifier>,
    ) -> Arc<Self> {
        Arc::new(Self {
            token,
            advertise_url,
            verifier: RwLock::new(Some(initial_verifier)),
            verifier_store: Some(store),
            next_conn_id: AtomicU64::new(1),
            nodes: RwLock::new(HashMap::new()),
            pending_enrolls: Mutex::new(HashMap::new()),
        })
    }

    /// Return the active cluster [`CertVerifier`], refreshing from disk on initial handshakes
    /// so admin revocations and trust-ring rotations apply immediately without restarting Relay.
    fn active_verifier(&self, refresh_from_disk: bool) -> Option<Arc<CertVerifier>> {
        if refresh_from_disk
            && let Some(ref store) = self.verifier_store
            && let Ok(fresh) = store.load_verifier()
        {
            let arc = Arc::new(fresh);
            if let Ok(mut guard) = self.verifier.write() {
                *guard = Some(arc.clone());
            }
            return Some(arc);
        }
        self.verifier.read().ok().and_then(|g| g.clone())
    }

    pub fn snapshot_peers(&self) -> Vec<RelayPeerInfo> {
        let Ok(guard) = self.nodes.read() else {
            return Vec::new();
        };
        let mut peers: Vec<RelayPeerInfo> = guard.values().map(|n| n.info.clone()).collect();
        peers.sort_by(|a, b| a.node_id.cmp(&b.node_id));
        peers
    }

    pub fn snapshot_peers_for_cluster(&self, cluster_fp: &str) -> Vec<RelayPeerInfo> {
        let Ok(guard) = self.nodes.read() else {
            return Vec::new();
        };
        let mut peers: Vec<RelayPeerInfo> = guard
            .values()
            .filter(|n| n.cluster_fp == cluster_fp)
            .map(|n| n.info.clone())
            .collect();
        peers.sort_by(|a, b| a.node_id.cmp(&b.node_id));
        peers
    }

    fn register_node(&self, conn_id: u64, info: RelayPeerInfo, tx: tokio_mpsc::Sender<RelayFrame>) {
        let cluster_fp = info
            .cert
            .as_ref()
            .map(|c| c.payload.cluster_fp.clone())
            .unwrap_or_default();
        let key = (cluster_fp.clone(), info.node_id.clone());
        let mut directory_changed = true;
        if let Ok(mut guard) = self.nodes.write() {
            if let Some(existing) = guard.get_mut(&key)
                && existing.conn_id == conn_id
                && existing.info.metadata_eq(&info)
            {
                // Steady-state heartbeat on the same live connection with identical metadata:
                // refresh `last_seen_sec` silently without flooding every peer with 50KB Directory frames!
                existing.info.last_seen_sec = info.last_seen_sec;
                directory_changed = false;
            } else {
                guard.insert(
                    key,
                    ConnectedNode {
                        conn_id,
                        cluster_fp: cluster_fp.clone(),
                        info,
                        tx,
                    },
                );
            }
        }
        if directory_changed {
            self.broadcast_directory_for_cluster(&cluster_fp);
        }
    }

    fn unregister_conn(&self, cluster_fp: &str, node_id: &str, conn_id: u64) {
        let mut removed = false;
        let key = (cluster_fp.to_owned(), node_id.to_owned());
        if let Ok(mut guard) = self.nodes.write()
            && guard.get(&key).is_some_and(|n| n.conn_id == conn_id)
        {
            guard.remove(&key);
            removed = true;
        }
        if removed {
            self.broadcast_directory_for_cluster(cluster_fp);
        }
    }

    fn broadcast_directory_for_cluster(&self, cluster_fp: &str) {
        let peers = self.snapshot_peers_for_cluster(cluster_fp);
        let frame = RelayFrame::Directory { peers };
        if let Ok(guard) = self.nodes.read() {
            for node in guard.values() {
                if node.cluster_fp == cluster_fp {
                    let _ = node.tx.try_send(frame.clone());
                }
            }
        }
    }

    fn forward_to_in_cluster(
        &self,
        cluster_fp: &str,
        to_node: &str,
        frame: RelayFrame,
    ) -> Result<(), String> {
        let Ok(guard) = self.nodes.read() else {
            return Err("relay directory lock poisoned".into());
        };
        let key = (cluster_fp.to_owned(), to_node.to_owned());
        let Some(target) = guard.get(&key) else {
            return Err(format!("node `{to_node}` is not connected to relay"));
        };
        target.tx.try_send(frame).map_err(|err| match err {
            tokio_mpsc::error::TrySendError::Full(_) => {
                format!("node `{to_node}` relay send queue full (slow or stalled peer)")
            }
            tokio_mpsc::error::TrySendError::Closed(_) => {
                format!("node `{to_node}` connection closed")
            }
        })
    }

    fn forward_enroll_to(&self, to_node: &str, frame: RelayFrame) -> Result<(), String> {
        let Ok(guard) = self.nodes.read() else {
            return Err("relay directory lock poisoned".into());
        };
        let Some(target) = guard.values().find(|n| n.info.node_id == to_node) else {
            return Err(format!("node `{to_node}` is not connected to relay"));
        };
        target.tx.try_send(frame).map_err(|err| match err {
            tokio_mpsc::error::TrySendError::Full(_) => {
                format!("node `{to_node}` relay send queue full (slow or stalled peer)")
            }
            tokio_mpsc::error::TrySendError::Closed(_) => {
                format!("node `{to_node}` connection closed")
            }
        })
    }
}

#[derive(Debug, Deserialize)]
struct RelayQuery {
    token: Option<String>,
}

fn check_relay_auth(
    hub: &RelayHub,
    headers: &HeaderMap,
    query_token: Option<&str>,
) -> Result<(), Response> {
    let Some(ref expected) = hub.token else {
        return Ok(());
    };
    let supplied = headers
        .get("x-hive-token")
        .and_then(|v| v.to_str().ok())
        .or_else(|| {
            headers
                .get(header::AUTHORIZATION)
                .and_then(|v| v.to_str().ok())
                .and_then(|s| s.strip_prefix("Bearer "))
        })
        .or(query_token);
    if supplied.is_some_and(|s| ct_eq(s.as_bytes(), expected.as_bytes())) {
        Ok(())
    } else {
        Err((StatusCode::UNAUTHORIZED, "unauthorized relay token").into_response())
    }
}

/// Build the Axum router serving `/v1/relay/ws`, `/v1/relay/peers`, `/v1/health`, and `/join.md`.
pub fn build_relay_router(hub: Arc<RelayHub>) -> Router {
    Router::new()
        .route("/", get(relay_join_md))
        .route("/join.md", get(relay_join_md))
        .route("/v1/health", get(relay_health))
        .route("/v1/relay/peers", get(relay_peers))
        .route("/v1/relay/enroll/{node_id}", post(relay_enroll_handler))
        .route("/v1/relay/ws", get(relay_ws_handler))
        .with_state(hub)
}

/// Forward an already-encrypted `EnrollRequest` opaquely to an online inviting admin over its
/// Relay WebSocket so NAT-behind admins can onboard new nodes without direct inbound ports.
async fn relay_enroll_handler(
    State(hub): State<Arc<RelayHub>>,
    AxumPath(node_id): AxumPath<String>,
    body: axum::body::Bytes,
) -> Response {
    let req: EnrollRequest = match serde_json::from_slice(&body) {
        Ok(r) => r,
        Err(err) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({
                    "ok": false,
                    "error": format!("malformed EnrollRequest JSON: {err}")
                })),
            )
                .into_response();
        }
    };
    let req_id = Uuid::new_v4().simple().to_string();
    let (tx, rx) = oneshot::channel();
    if let Ok(mut map) = hub.pending_enrolls.lock() {
        map.insert(req_id.clone(), tx);
    }
    if let Err(err) = hub.forward_enroll_to(
        &node_id,
        RelayFrame::EnrollForward {
            req_id: req_id.clone(),
            request: Box::new(req),
        },
    ) {
        if let Ok(mut map) = hub.pending_enrolls.lock() {
            map.remove(&req_id);
        }
        return (
            StatusCode::BAD_GATEWAY,
            Json(serde_json::json!({ "ok": false, "error": err })),
        )
            .into_response();
    }
    match tokio::time::timeout(Duration::from_secs(15), rx).await {
        Ok(Ok((status, resp_body))) => (
            StatusCode::from_u16(status).unwrap_or(StatusCode::BAD_GATEWAY),
            [(header::CONTENT_TYPE, "application/json")],
            resp_body,
        )
            .into_response(),
        Ok(Err(_)) => (
            StatusCode::BAD_GATEWAY,
            Json(serde_json::json!({
                "ok": false,
                "error": format!("inviting admin `{node_id}` disconnected during enrollment")
            })),
        )
            .into_response(),
        Err(_) => {
            if let Ok(mut map) = hub.pending_enrolls.lock() {
                map.remove(&req_id);
            }
            (
                StatusCode::GATEWAY_TIMEOUT,
                Json(serde_json::json!({
                    "ok": false,
                    "error": format!("enrollment timed out waiting for `{node_id}` via relay")
                })),
            )
                .into_response()
        }
    }
}

async fn relay_health(State(_hub): State<Arc<RelayHub>>) -> Response {
    // Minimal liveness probe only: never expose connected peer counts or cluster metadata publicly.
    Json(serde_json::json!({
        "ok": true,
        "role": "hive-relay",
    }))
    .into_response()
}

async fn relay_join_md(State(_hub): State<Arc<RelayHub>>) -> Response {
    (
        [(header::CONTENT_TYPE, "text/markdown; charset=utf-8")],
        "# Anix Hive Relay\n",
    )
        .into_response()
}

async fn relay_peers(
    State(hub): State<Arc<RelayHub>>,
    headers: HeaderMap,
    Query(q): Query<RelayQuery>,
) -> Response {
    // Fail-closed: `/v1/relay/peers` is an admin-only debug endpoint and MUST NEVER be exposed
    // without an explicit `--token` secret configured on the Relay server.
    if hub.token.is_none() {
        return (StatusCode::NOT_FOUND, "not found").into_response();
    }
    if let Err(resp) = check_relay_auth(&hub, &headers, q.token.as_deref()) {
        return resp;
    }
    Json(serde_json::json!({
        "ok": true,
        "peers": hub.snapshot_peers(),
    }))
    .into_response()
}

async fn relay_ws_handler(
    State(hub): State<Arc<RelayHub>>,
    headers: HeaderMap,
    Query(q): Query<RelayQuery>,
    ws: WebSocketUpgrade,
) -> Response {
    if let Err(resp) = check_relay_auth(&hub, &headers, q.token.as_deref()) {
        return resp;
    }
    ws.on_upgrade(move |socket| handle_relay_socket(hub, socket))
}

async fn handle_relay_socket(hub: Arc<RelayHub>, socket: WebSocket) {
    const RELAY_IDLE_TIMEOUT: Duration = Duration::from_secs(90);

    let conn_id = hub.next_conn_id.fetch_add(1, Ordering::Relaxed);
    let (mut ws_tx, mut ws_rx) = socket.split();
    let (out_tx, mut out_rx) = tokio_mpsc::channel::<RelayFrame>(RELAY_CONN_QUEUE_CAP);

    let writer = tokio::spawn(async move {
        while let Some(frame) = out_rx.recv().await {
            if let Ok(json) = serde_json::to_string(&frame)
                && ws_tx.send(AxumWsMsg::Text(json.into())).await.is_err()
            {
                break;
            }
        }
    });

    let mut registered_node: Option<(String, String)> = None;
    let challenge = RelayChallenge::generate();
    let _ = out_tx.try_send(RelayFrame::Challenge {
        nonce_b64: challenge.nonce_b64.clone(),
        advertise_url: (!hub.advertise_url.trim().is_empty()).then(|| hub.advertise_url.clone()),
    });

    while let Ok(Some(Ok(msg))) = tokio::time::timeout(RELAY_IDLE_TIMEOUT, ws_rx.next()).await {
        let text = match msg {
            AxumWsMsg::Text(t) => t.to_string(),
            AxumWsMsg::Close(_) => break,
            _ => continue,
        };
        let Ok(frame) = serde_json::from_str::<RelayFrame>(&text) else {
            let _ = out_tx.try_send(RelayFrame::Error {
                message: "invalid RelayFrame JSON".into(),
            });
            continue;
        };
        match frame {
            RelayFrame::RegisterAuth {
                proof,
                advertise_addr,
                direct_reachable,
                capabilities,
                labels,
                taints,
                os,
                arch,
            } => {
                let verifier = hub.active_verifier(registered_node.is_none());
                match hive_auth::verify_relay_register_proof(
                    &proof,
                    &challenge.nonce_b64,
                    verifier.as_deref(),
                ) {
                    Ok(verified_node_id) => {
                        let cluster_fp = proof.cert.payload.cluster_fp.clone();
                        registered_node = Some((cluster_fp, verified_node_id.clone()));
                        let info = RelayPeerInfo {
                            node_id: verified_node_id,
                            advertise_addr,
                            direct_reachable,
                            capabilities,
                            labels,
                            taints,
                            os,
                            arch,
                            last_seen_sec: now_unix_sec(),
                            session_epoch: conn_id,
                            cert: Some(proof.cert),
                        };
                        hub.register_node(conn_id, info, out_tx.clone());
                    }
                    Err(err) => {
                        let _ = out_tx.try_send(RelayFrame::Error {
                            message: format!("relay ML-DSA-65 auth failed: {err}"),
                        });
                        break;
                    }
                }
            }
            RelayFrame::SealedDeliver {
                from_node,
                to_node,
                sealed,
            } => {
                let Some((ref cluster_fp, ref authed_from)) = registered_node else {
                    let _ = out_tx.try_send(RelayFrame::Error {
                        message: "must complete RegisterAuth before sending frames".into(),
                    });
                    continue;
                };
                let _ = from_node;
                // Relay is 100% blind: forwards opaque ciphertext while enforcing verified `from_node`
                // and strict cluster isolation.
                if let Err(err) = hub.forward_to_in_cluster(
                    cluster_fp,
                    &to_node,
                    RelayFrame::SealedDeliver {
                        from_node: authed_from.clone(),
                        to_node: to_node.clone(),
                        sealed,
                    },
                ) {
                    let _ = out_tx.try_send(RelayFrame::Error { message: err });
                }
            }
            RelayFrame::SealedReply {
                from_node,
                to_node,
                sealed,
            } => {
                let Some((ref cluster_fp, ref authed_from)) = registered_node else {
                    let _ = out_tx.try_send(RelayFrame::Error {
                        message: "must complete RegisterAuth before sending frames".into(),
                    });
                    continue;
                };
                let _ = from_node;
                if let Err(err) = hub.forward_to_in_cluster(
                    cluster_fp,
                    &to_node,
                    RelayFrame::SealedReply {
                        from_node: authed_from.clone(),
                        to_node: to_node.clone(),
                        sealed,
                    },
                ) {
                    let _ = out_tx.try_send(RelayFrame::Error { message: err });
                }
            }
            RelayFrame::SealedTunnel {
                from_node,
                to_node,
                sealed,
            } => {
                let Some((ref cluster_fp, ref authed_from)) = registered_node else {
                    let _ = out_tx.try_send(RelayFrame::Error {
                        message: "must complete RegisterAuth before sending frames".into(),
                    });
                    continue;
                };
                let _ = from_node;
                if let Err(err) = hub.forward_to_in_cluster(
                    cluster_fp,
                    &to_node,
                    RelayFrame::SealedTunnel {
                        from_node: authed_from.clone(),
                        to_node: to_node.clone(),
                        sealed,
                    },
                ) {
                    let _ = out_tx.try_send(RelayFrame::Error { message: err });
                }
            }
            RelayFrame::RekeyRequest { from_node, to_node } => {
                let Some((ref cluster_fp, ref authed_from)) = registered_node else {
                    continue;
                };
                let _ = from_node;
                let _ = hub.forward_to_in_cluster(
                    cluster_fp,
                    &to_node,
                    RelayFrame::RekeyRequest {
                        from_node: authed_from.clone(),
                        to_node: to_node.clone(),
                    },
                );
            }
            RelayFrame::EnrollReply {
                req_id,
                status,
                body,
            } => {
                if registered_node.is_none() {
                    continue;
                }
                if let Ok(mut map) = hub.pending_enrolls.lock()
                    && let Some(tx) = map.remove(&req_id)
                {
                    let _ = tx.send((status, body));
                }
            }
            RelayFrame::Challenge { .. }
            | RelayFrame::Directory { .. }
            | RelayFrame::EnrollForward { .. }
            | RelayFrame::Error { .. } => {}
        }
    }

    if let Some((ref cluster_fp, ref node_id)) = registered_node {
        hub.unregister_conn(cluster_fp, node_id, conn_id);
    }
    writer.abort();
}

/// Run a standalone `anix-agent hive relay` TCP server until `SIGINT`/`SIGTERM`.
pub fn run_relay_server(
    bind: SocketAddr,
    advertise: Option<String>,
    token: Option<String>,
) -> Result<(), String> {
    run_relay_server_with_options(bind, advertise, token, None, false)
}

/// Run a standalone `anix-agent hive relay` TCP server with explicit cluster verifier controls.
pub fn run_relay_server_with_options(
    bind: SocketAddr,
    advertise: Option<String>,
    token: Option<String>,
    identity_dir: Option<PathBuf>,
    open_relay: bool,
) -> Result<(), String> {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|e| format!("failed building tokio runtime: {e}"))?;

    rt.block_on(async move {
        let listener = tokio::net::TcpListener::bind(bind)
            .await
            .map_err(|e| format!("failed binding relay on `{bind}`: {e}"))?;
        let local_addr = listener
            .local_addr()
            .map_err(|e| format!("local_addr failed: {e}"))?;
        let advertise_url = advertise.unwrap_or_else(|| format!("http://{local_addr}"));
        let (hub, auth_mode) = if open_relay {
            (
                RelayHub::new(token.clone(), advertise_url.clone()),
                "open multi-tenant (cluster_fp isolated)".to_owned(),
            )
        } else {
            let store = identity_dir
                .map(IdentityStore::new)
                .unwrap_or_else(IdentityStore::default_store);
            match store.load_verifier() {
                Ok(ver) => {
                    let cluster_fp = ver.cluster_fp().to_owned();
                    let short_fp = &cluster_fp[..cluster_fp.len().min(12)];
                    let hub = RelayHub::new_with_store(
                        token.clone(),
                        advertise_url.clone(),
                        store,
                        Arc::new(ver),
                    );
                    (
                        hub,
                        format!("strict cluster ML-DSA-65 verifier (cluster={short_fp}…)"),
                    )
                }
                Err(_) => (
                    RelayHub::new(token.clone(), advertise_url.clone()),
                    "blind multi-tenant (no local trust_ring found; cluster_fp isolated)"
                        .to_owned(),
                ),
            }
        };
        let app = build_relay_router(hub);

        eprintln!("◈ anix-agent hive relay v{}", env!("CARGO_PKG_VERSION"));
        eprintln!("  listen:    {local_addr}");
        eprintln!("  advertise: {advertise_url}");
        eprintln!("  auth:      {auth_mode}");
        eprintln!("  press Ctrl+C to stop");

        use axum::serve::ListenerExt as _;
        let listener = listener.tap_io(|tcp_stream| {
            crate::mesh_http::configure_mesh_tcp_socket(tcp_stream);
        });

        axum::serve(listener, app)
            .with_graceful_shutdown(async {
                let _ = tokio::signal::ctrl_c().await;
            })
            .await
            .map_err(|e| format!("relay serve error: {e}"))
    })
}

// ─────────────────────────────── Relay Client (Outbound WS) ───────────────────────────────

/// Local node descriptor published to the Relay on connect & capability updates.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RelaySelfInfo {
    pub node_id: String,
    pub advertise_addr: Option<String>,
    pub direct_reachable: bool,
    pub capabilities: Vec<String>,
    pub labels: BTreeMap<String, String>,
    pub taints: Vec<String>,
}

/// Maximum concurrent Relay connections per node (keeps memory tiny while providing full
/// multi-region redundancy & automatic Tailscale-style DERP failover).
pub const MAX_RELAY_SLOTS: usize = 6;

/// Normalize a Relay hub URL into canonical form (`http://host[:port]` or `https://host[:port]`),
/// stripping trailing slashes and `/v1/relay/ws`.
pub fn normalize_relay_url(raw: &str) -> Option<String> {
    let mut s = raw.trim().trim_end_matches('/').to_owned();
    if s.is_empty() {
        return None;
    }
    if let Some(stripped) = s.strip_suffix("/v1/relay/ws") {
        s = stripped.trim_end_matches('/').to_owned();
    } else if let Some(stripped) = s.strip_suffix("/v1/relay") {
        s = stripped.trim_end_matches('/').to_owned();
    }
    if let Some(rest) = s.strip_prefix("ws://") {
        s = format!("http://{rest}");
    } else if let Some(rest) = s.strip_prefix("wss://") {
        s = format!("https://{rest}");
    } else if !s.contains("://") {
        s = format!("http://{s}");
    }
    if s.starts_with("http://") || s.starts_with("https://") {
        Some(s)
    } else {
        None
    }
}

/// Returns `true` when `url` is a cluster-routable (non-loopback / non-unspecified) Relay URL
/// suitable for gossiping to remote peers.
pub fn is_public_relay_url(url: &str) -> bool {
    let Some(norm) = normalize_relay_url(url) else {
        return false;
    };
    let after_scheme = norm.split_once("://").map(|(_, r)| r).unwrap_or(&norm);
    let authority = after_scheme.split('/').next().unwrap_or("");
    let host = if authority.starts_with('[') {
        authority
            .split(']')
            .next()
            .unwrap_or("")
            .trim_start_matches('[')
    } else {
        authority.split(':').next().unwrap_or("")
    };
    let lower = host.trim().to_ascii_lowercase();
    !lower.is_empty()
        && lower != "localhost"
        && lower != "127.0.0.1"
        && lower != "0.0.0.0"
        && lower != "::1"
        && lower != "::"
        && !lower.starts_with("127.")
}

/// Status summary of one Relay hub connection inside [`RelayClientHandle`].
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RelayEndpointStatus {
    pub url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub advertise_url: Option<String>,
    pub connected: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rtt_ms: Option<u64>,
    #[serde(default)]
    pub peer_count: usize,
}

#[derive(Debug)]
struct RelaySlot {
    relay_url: String,
    advertise_url: RwLock<Option<String>>,
    out_tx: tokio_mpsc::UnboundedSender<RelayFrame>,
    connected: AtomicBool,
    /// Smoothed measured RTT in milliseconds (`0` = not measured yet).
    rtt_ms: AtomicU64,
    peers: RwLock<Vec<RelayPeerInfo>>,
    peer_certs: RwLock<HashMap<String, NodeCert>>,
    last_challenge: RwLock<Option<String>>,
    shutdown: AtomicBool,
}

impl RelaySlot {
    fn is_connected(&self) -> bool {
        self.connected.load(Ordering::Acquire)
    }

    fn effective_rtt_ms(&self) -> u64 {
        let v = self.rtt_ms.load(Ordering::Acquire);
        if v == 0 { u64::MAX / 2 } else { v }
    }

    fn measured_rtt_ms(&self) -> Option<u64> {
        let v = self.rtt_ms.load(Ordering::Acquire);
        (v > 0).then_some(v)
    }

    fn record_rtt(&self, sample_ms: u64) {
        let s = sample_ms.max(1);
        let prev = self.rtt_ms.load(Ordering::Acquire);
        let next = if prev == 0 {
            s
        } else {
            ((prev * 7) + (s * 3)) / 10
        };
        self.rtt_ms.store(next.max(1), Ordering::Release);
    }

    fn advertise_url(&self) -> Option<String> {
        self.advertise_url.read().ok().and_then(|g| g.clone())
    }

    fn matches_url(&self, canonical: &str) -> bool {
        if self.relay_url.eq_ignore_ascii_case(canonical) {
            return true;
        }
        self.advertise_url()
            .is_some_and(|adv| adv.eq_ignore_ascii_case(canonical))
    }

    fn peer_cert(&self, node_id: &str) -> Option<NodeCert> {
        self.peer_certs.read().ok().and_then(|g| {
            g.get(node_id)
                .filter(|cert| cert.payload.node_id == node_id)
                .cloned()
        })
    }
}

#[derive(Debug)]
struct RelayPoolContext {
    token: Option<String>,
    inbox_dir: PathBuf,
    reply_inbox_dir: PathBuf,
    wakeup: Arc<WakeSignal>,
    directory_tx: Mutex<std_mpsc::Sender<Vec<RelayPeerInfo>>>,
    remote_envelope_tx: Option<Mutex<std_mpsc::Sender<(VerifiedCaller, MaildirEnvelope)>>>,
    mesh_shared: Option<Arc<MeshSharedState>>,
}

type ClientWsStreamMap = HashMap<String, (String, tokio_mpsc::UnboundedSender<RelayWsClientEvent>)>;
type ServerWsStreamMap = HashMap<String, (String, tokio_mpsc::UnboundedSender<String>)>;
type PeerSendLockMap = HashMap<String, Arc<Mutex<()>>>;

/// Cloneable multi-Relay pool handle used by `HiveGateway` & `TransportDispatcher`.
///
/// Automatically maintains persistent outbound WebSocket connections to all discovered cluster
/// Relays, measures live RTT per Relay, routes each peer through the lowest-latency connected
/// Relay hosting that peer, and fails over instantaneously if any Relay drops.
#[derive(Debug, Clone)]
pub struct RelayClientHandle {
    node_id: String,
    slots: Arc<RwLock<Vec<Arc<RelaySlot>>>>,
    self_info: Arc<RwLock<RelaySelfInfo>>,
    shutdown: Arc<AtomicBool>,
    pq_config: Option<Arc<PqServerConfig>>,
    e2e_cache: Arc<RelaySessionCache>,
    /// Serializes `(pick_slot_for_peer -> e2e_cache.seal_for -> slot.out_tx.send)` and failover
    /// unpin/invalidation per peer so concurrent senders can never interleave monotonic PQ E2E
    /// sequence numbers out-of-order.
    peer_send_locks: Arc<Mutex<PeerSendLockMap>>,
    /// Pins each peer to its active connected Relay slot (`peer_id -> slot.relay_url`) so
    /// monotonic PQ E2E sequence numbers stay strictly ordered on a single WebSocket.
    pinned_peer_slots: Arc<Mutex<HashMap<String, String>>>,
    pending_http: Arc<Mutex<HashMap<String, oneshot::Sender<RelayHttpResponse>>>>,
    client_ws_streams: Arc<Mutex<ClientWsStreamMap>>,
    server_ws_streams: Arc<Mutex<ServerWsStreamMap>>,
    ctx: Arc<RelayPoolContext>,
}

impl RelayClientHandle {
    /// Primary (fastest connected, or first configured) Relay URL.
    pub fn relay_url(&self) -> String {
        let Ok(slots) = self.slots.read() else {
            return String::new();
        };
        if let Some(best) = slots
            .iter()
            .filter(|s| s.is_connected())
            .min_by_key(|s| s.effective_rtt_ms())
        {
            return best.relay_url.clone();
        }
        slots
            .first()
            .map(|s| s.relay_url.clone())
            .unwrap_or_default()
    }

    pub fn is_connected(&self) -> bool {
        self.slots
            .read()
            .ok()
            .is_some_and(|slots| slots.iter().any(|s| s.is_connected()))
    }

    /// Snapshot status of every Relay endpoint currently in this node's pool (ordered by RTT).
    pub fn relay_statuses(&self) -> Vec<RelayEndpointStatus> {
        let Ok(slots) = self.slots.read() else {
            return Vec::new();
        };
        let mut out: Vec<RelayEndpointStatus> = slots
            .iter()
            .map(|s| RelayEndpointStatus {
                url: s.relay_url.clone(),
                advertise_url: s.advertise_url(),
                connected: s.is_connected(),
                rtt_ms: s.measured_rtt_ms(),
                peer_count: s.peers.read().map(|p| p.len()).unwrap_or(0),
            })
            .collect();
        out.sort_by(|a, b| {
            b.connected
                .cmp(&a.connected)
                .then_with(|| {
                    a.rtt_ms
                        .unwrap_or(u64::MAX)
                        .cmp(&b.rtt_ms.unwrap_or(u64::MAX))
                })
                .then_with(|| a.url.cmp(&b.url))
        });
        out
    }

    /// Return all cluster-routable (non-loopback) Relay URLs known to this pool — including
    /// public `advertise_url`s announced by local `127.0.0.1` Relays in `Challenge` frames.
    pub fn public_relay_urls(&self) -> Vec<String> {
        let Ok(slots) = self.slots.read() else {
            return Vec::new();
        };
        let mut out = Vec::new();
        for s in slots.iter() {
            for cand in [s.advertise_url(), Some(s.relay_url.clone())]
                .into_iter()
                .flatten()
            {
                if is_public_relay_url(&cand)
                    && let Some(norm) = normalize_relay_url(&cand)
                    && !out.iter().any(|u: &String| u.eq_ignore_ascii_case(&norm))
                {
                    out.push(norm);
                }
            }
        }
        out
    }

    /// Dynamically add a newly discovered Relay URL to the live pool (idempotent, zero downtime).
    /// Returns `true` if a new Relay connection slot was spawned.
    pub fn add_relay(&self, raw_url: &str) -> bool {
        if self.shutdown.load(Ordering::Acquire) {
            return false;
        }
        let Some(url) = normalize_relay_url(raw_url) else {
            return false;
        };
        let slot = {
            let Ok(mut slots) = self.slots.write() else {
                return false;
            };
            if slots.len() >= MAX_RELAY_SLOTS || slots.iter().any(|s| s.matches_url(&url)) {
                return false;
            }
            let (out_tx, out_rx) = tokio_mpsc::unbounded_channel::<RelayFrame>();
            let slot = Arc::new(RelaySlot {
                relay_url: url.clone(),
                advertise_url: RwLock::new(None),
                out_tx,
                connected: AtomicBool::new(false),
                rtt_ms: AtomicU64::new(0),
                peers: RwLock::new(Vec::new()),
                peer_certs: RwLock::new(HashMap::new()),
                last_challenge: RwLock::new(None),
                shutdown: AtomicBool::new(false),
            });
            slots.push(Arc::clone(&slot));
            (slot, out_rx)
        };
        spawn_relay_slot_worker(self.clone(), slot.0, slot.1);
        true
    }

    /// Publish the merged union of peers across all currently connected Relay slots to `HiveGateway`.
    fn publish_merged_directory(&self) {
        let Ok(slots) = self.slots.read() else {
            return;
        };
        // Sort connected slots fastest-first so duplicate peers prefer the lowest-RTT slot's view.
        let mut ordered: Vec<Arc<RelaySlot>> =
            slots.iter().filter(|s| s.is_connected()).cloned().collect();
        ordered.sort_by_key(|s| s.effective_rtt_ms());

        let mut merged: BTreeMap<String, RelayPeerInfo> = BTreeMap::new();
        for s in ordered {
            let Ok(list) = s.peers.read() else {
                continue;
            };
            for p in list.iter() {
                merged
                    .entry(p.node_id.clone())
                    .and_modify(|cur| {
                        if cur.cert.is_none() && p.cert.is_some() {
                            *cur = p.clone();
                        }
                    })
                    .or_insert_with(|| p.clone());
            }
        }
        let peers: Vec<RelayPeerInfo> = merged.into_values().collect();
        if let Ok(tx) = self.ctx.directory_tx.lock() {
            let _ = tx.send(peers);
        }
        self.ctx.wakeup.notify();
    }

    /// Returns `true` if `canonical_url` is the announced public `advertise_url` of a local
    /// (loopback/non-public) Relay slot in this pool — used so nodes broadcast their local Relay's
    /// public URL to peers without persisting it into their own `discovered-relays.json`.
    pub fn is_local_alias(&self, raw_url: &str) -> bool {
        let Some(canonical) = normalize_relay_url(raw_url) else {
            return false;
        };
        self.slots.read().ok().is_some_and(|slots| {
            slots.iter().any(|s| {
                !is_public_relay_url(&s.relay_url)
                    && s.advertise_url()
                        .is_some_and(|adv| adv.eq_ignore_ascii_case(&canonical))
            })
        })
    }

    fn peer_send_lock(&self, peer: &str) -> Arc<Mutex<()>> {
        if let Ok(mut locks) = self.peer_send_locks.lock() {
            return Arc::clone(
                locks
                    .entry(peer.to_owned())
                    .or_insert_with(|| Arc::new(Mutex::new(()))),
            );
        }
        Arc::new(Mutex::new(()))
    }

    /// Dynamically remove and shut down a Relay slot from the live pool (e.g. when a learned
    /// Relay's TTL expires or the user removes it from `hive.toml`).
    pub fn remove_relay(&self, raw_url: &str) -> bool {
        let Some(canonical) = normalize_relay_url(raw_url) else {
            return false;
        };
        let removed: Vec<Arc<RelaySlot>> = {
            let Ok(mut slots) = self.slots.write() else {
                return false;
            };
            let mut evicted = Vec::new();
            let mut i = 0;
            while i < slots.len() {
                if slots[i].relay_url.eq_ignore_ascii_case(&canonical) {
                    evicted.push(slots.remove(i));
                } else {
                    i += 1;
                }
            }
            evicted
        };
        if removed.is_empty() {
            return false;
        }
        for s in removed {
            s.shutdown.store(true, Ordering::Release);
            s.connected.store(false, Ordering::Release);
            self.unpin_peers_for_slot(&s.relay_url);
        }
        self.publish_merged_directory();
        true
    }

    /// Record a slot's `Challenge.advertise_url` and deduplicate if another ALREADY-CONNECTED slot
    /// connects to the exact same Relay Hub (preferring the local loopback slot over a public
    /// hairpin). Never retires `slot` when the duplicate candidate is not connected, so a working
    /// fallback endpoint is never discarded in favor of an unreachable address.
    /// Returns `true` if `slot` itself was retired as a duplicate and should disconnect.
    fn reconcile_slot_advertise(&self, slot: &Arc<RelaySlot>, adv: &str) -> bool {
        let changed = if let Ok(mut slot_adv) = slot.advertise_url.write() {
            let c = slot_adv.as_deref() != Some(adv);
            *slot_adv = Some(adv.to_owned());
            c
        } else {
            false
        };

        let mut self_retired = false;
        let mut evicted_urls: Vec<String> = Vec::new();
        if let Ok(mut slots) = self.slots.write() {
            let self_idx = slots.iter().position(|s| Arc::ptr_eq(s, slot));
            let dup_idx = slots.iter().enumerate().find_map(|(i, other)| {
                if Arc::ptr_eq(other, slot) {
                    return None;
                }
                if other.relay_url.eq_ignore_ascii_case(adv)
                    || other
                        .advertise_url()
                        .is_some_and(|a| a.eq_ignore_ascii_case(adv))
                {
                    Some(i)
                } else {
                    None
                }
            });
            if let (Some(si), Some(di)) = (self_idx, dup_idx) {
                let other_connected = slots[di].is_connected();
                let self_is_local = !is_public_relay_url(&slots[si].relay_url);
                let dup_is_local = !is_public_relay_url(&slots[di].relay_url);
                let remove_idx = if !other_connected {
                    None
                } else if self_is_local && !dup_is_local {
                    Some(di)
                } else {
                    Some(si)
                };
                if let Some(idx) = remove_idx {
                    let removed = slots.remove(idx);
                    removed.shutdown.store(true, Ordering::Release);
                    removed.connected.store(false, Ordering::Release);
                    evicted_urls.push(removed.relay_url.clone());
                    if idx == si {
                        self_retired = true;
                    }
                }
            }
        }
        for url in evicted_urls {
            self.unpin_peers_for_slot(&url);
        }
        if changed || self_retired {
            self.ctx.wakeup.notify();
        }
        self_retired
    }

    /// Unpin every peer pinned to `slot_url`, invalidate their outbound PQ E2E sessions under each
    /// peer's send lock so failover establishes a fresh monotonic sequence on the new Relay, and
    /// close both client-side and server-side WS tunnels belonging to those peers.
    fn unpin_peers_for_slot(&self, slot_url: &str) {
        let candidates: Vec<String> = if let Ok(pins) = self.pinned_peer_slots.lock() {
            pins.iter()
                .filter(|(_, u)| u.eq_ignore_ascii_case(slot_url))
                .map(|(p, _)| p.clone())
                .collect()
        } else {
            Vec::new()
        };
        for peer in &candidates {
            let lock = self.peer_send_lock(peer);
            let _guard = lock.lock();
            let was_still_pinned = if let Ok(mut pins) = self.pinned_peer_slots.lock() {
                if pins
                    .get(peer)
                    .is_some_and(|u| u.eq_ignore_ascii_case(slot_url))
                {
                    pins.remove(peer);
                    true
                } else {
                    false
                }
            } else {
                false
            };
            if was_still_pinned {
                self.e2e_cache.invalidate_peer(peer);
                self.close_ws_tunnels_for_peer(peer);
            }
        }
    }

    pub(crate) fn evict_revoked(&self, crl: &SignedCrl) {
        for peer in self.e2e_cache.evict_revoked(crl) {
            self.close_ws_tunnels_for_peer(&peer);
        }
    }

    fn close_ws_tunnels_for_peer(&self, peer: &str) {
        if let Ok(mut map) = self.client_ws_streams.lock() {
            let ids: Vec<String> = map
                .iter()
                .filter(|(_, (p, _))| p == peer)
                .map(|(id, _)| id.clone())
                .collect();
            for id in ids {
                if let Some((_, tx)) = map.remove(&id) {
                    let _ = tx.send(RelayWsClientEvent::Closed);
                }
            }
        }
        if let Ok(mut map) = self.server_ws_streams.lock() {
            let ids: Vec<String> = map
                .iter()
                .filter(|(_, (p, _))| p == peer)
                .map(|(id, _)| id.clone())
                .collect();
            for id in ids {
                map.remove(&id);
            }
        }
    }

    fn pick_slot_for_peer(&self, to_node: &str) -> Result<(Arc<RelaySlot>, NodeCert), String> {
        let Ok(slots) = self.slots.read() else {
            return Err("relay pool lock poisoned".to_owned());
        };
        let pinned_url = self
            .pinned_peer_slots
            .lock()
            .ok()
            .and_then(|pins| pins.get(to_node).cloned());

        // 1. Keep using the peer's pinned connected slot so PQ E2E frames stay strictly ordered
        //    on a single WebSocket and never trip replay protection across competing hubs.
        if let Some(ref cur_url) = pinned_url
            && let Some(slot) = slots
                .iter()
                .find(|s| s.relay_url.eq_ignore_ascii_case(cur_url) && s.is_connected())
            && let Some(cert) = slot.peer_cert(to_node)
        {
            return Ok((Arc::clone(slot), cert));
        }

        // 2. Initial selection or failover: pick lowest-RTT connected slot hosting `to_node`.
        let mut best: Option<(u64, Arc<RelaySlot>, NodeCert)> = None;
        let mut any_connected = false;
        for s in slots.iter() {
            if !s.is_connected() {
                continue;
            }
            any_connected = true;
            if let Some(cert) = s.peer_cert(to_node) {
                let rtt = s.effective_rtt_ms();
                if best.as_ref().is_none_or(|(b_rtt, _, _)| rtt < *b_rtt) {
                    best = Some((rtt, Arc::clone(s), cert));
                }
            }
        }
        if let Some((_, slot, cert)) = best {
            let switched = pinned_url
                .as_deref()
                .is_some_and(|prev| !prev.eq_ignore_ascii_case(&slot.relay_url));
            if let Ok(mut pins) = self.pinned_peer_slots.lock() {
                pins.insert(to_node.to_owned(), slot.relay_url.clone());
            }
            if switched {
                self.e2e_cache.invalidate_peer(to_node);
                self.close_ws_tunnels_for_peer(to_node);
            }
            return Ok((slot, cert));
        }
        if !any_connected {
            Err("all relays are currently disconnected".to_owned())
        } else {
            Err(format!(
                "node `{to_node}` is not connected to any active relay in pool"
            ))
        }
    }

    /// Returns `true` if ANY connected Relay in the pool has an active PQ certificate for `node_id`.
    pub fn has_peer(&self, node_id: &str) -> bool {
        self.pq_config.is_some()
            && self.slots.read().ok().is_some_and(|slots| {
                slots
                    .iter()
                    .any(|s| s.is_connected() && s.peer_cert(node_id).is_some())
            })
    }

    pub fn clear_e2e_sessions(&self) {
        self.e2e_cache.clear();
    }

    /// Broadcast signed `TrustRing` / `SignedCrl` / `SignedPolicy` updates to all currently
    /// connected Relay peers across the pool (deduped per `node_id`) over Blind-E2E `SealedTunnel`.
    pub fn broadcast_trust_sync(
        &self,
        ring_updates: &[SignedTrustRing],
        crl: Option<&SignedCrl>,
        policy: Option<&SignedPolicy>,
    ) {
        if !self.is_connected() || self.pq_config.is_none() {
            return;
        }
        let mut peer_ids = std::collections::BTreeSet::new();
        if let Ok(slots) = self.slots.read() {
            for s in slots.iter().filter(|s| s.is_connected()) {
                if let Ok(g) = s.peer_certs.read() {
                    peer_ids.extend(g.keys().cloned());
                }
            }
        }
        if peer_ids.is_empty() {
            return;
        }
        let payload = RelayTunnelPayload::TrustSync {
            ring_updates: ring_updates.to_vec(),
            crl: crl.cloned(),
            policy: policy.cloned(),
        };
        for peer in peer_ids {
            let _ = self.send_tunnel_payload(&peer, &payload);
        }
    }

    fn send_tunnel_payload(
        &self,
        to_node: &str,
        payload: &RelayTunnelPayload,
    ) -> Result<(), String> {
        let Some(ref pq) = self.pq_config else {
            return Err(
                "blind-E2E Relay tunnel requires enrolled Post-Quantum identity".to_owned(),
            );
        };
        let plain =
            serde_json::to_vec(payload).map_err(|e| format!("encode relay tunnel payload: {e}"))?;
        let lock = self.peer_send_lock(to_node);
        let _send_guard = lock.lock();
        let (slot, peer_cert) = self.pick_slot_for_peer(to_node)?;
        let sealed = self
            .e2e_cache
            .seal_for(&pq.identity, &pq.cert, &peer_cert, &pq.verifier, &plain)
            .map_err(|e| format!("relay tunnel E2E seal failed for `{to_node}`: {e}"))?;
        slot.out_tx
            .send(RelayFrame::SealedTunnel {
                from_node: self.node_id.clone(),
                to_node: to_node.to_owned(),
                sealed: Box::new(sealed),
            })
            .map_err(|_| "relay client outbound channel closed".to_owned())
    }

    /// Blocking convenience wrapper to fetch a remote Relay peer's `/_hive/topology` JSON
    /// end-to-end encrypted through the Blind Relay (for `crawler.rs` BFS topology discovery).
    pub fn fetch_topology_blocking(
        &self,
        to_node: &str,
        timeout: Duration,
    ) -> Result<Vec<u8>, String> {
        let fut = self.tunnel_http(
            to_node,
            "GET".into(),
            "/_hive/topology".into(),
            Vec::new(),
            Vec::new(),
            timeout,
        );
        let resp = if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.block_on(fut)?
        } else {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(|e| format!("failed building relay topology runtime: {e}"))?;
            rt.block_on(fut)?
        };
        if (200..300).contains(&resp.status) {
            Ok(resp.body)
        } else {
            Err(format!(
                "relay topology fetch from `{to_node}` failed (HTTP {})",
                resp.status
            ))
        }
    }

    /// Forward a single Workbench HTTP request end-to-end encrypted through the Relay VPS.
    pub async fn tunnel_http(
        &self,
        to_node: &str,
        method: String,
        path_and_query: String,
        headers: Vec<(String, String)>,
        body: Vec<u8>,
        timeout: Duration,
    ) -> Result<RelayHttpResponse, String> {
        let req_id = Uuid::new_v4().simple().to_string();
        let (tx, rx) = oneshot::channel();
        if let Ok(mut guard) = self.pending_http.lock() {
            guard.insert(req_id.clone(), tx);
        }
        let payload = RelayTunnelPayload::HttpRequest {
            req_id: req_id.clone(),
            method,
            path_and_query,
            headers,
            body_b64: BASE64_STD.encode(body),
        };
        if let Err(err) = self.send_tunnel_payload(to_node, &payload) {
            if let Ok(mut guard) = self.pending_http.lock() {
                guard.remove(&req_id);
            }
            return Err(err);
        }
        match tokio::time::timeout(timeout, rx).await {
            Ok(Ok(resp)) => Ok(resp),
            Ok(Err(_)) => Err(format!(
                "relay HTTP tunnel to `{to_node}` closed unexpectedly"
            )),
            Err(_) => {
                if let Ok(mut guard) = self.pending_http.lock() {
                    guard.remove(&req_id);
                }
                Err(format!(
                    "timed out waiting for relay HTTP response from `{to_node}`"
                ))
            }
        }
    }

    /// Open a persistent end-to-end encrypted Workbench WebSocket stream through the Relay VPS.
    pub async fn open_ws_tunnel(
        &self,
        to_node: &str,
        query: String,
        human_ingress: bool,
        timeout: Duration,
    ) -> Result<RelayWsClientStream, String> {
        let stream_id = Uuid::new_v4().simple().to_string();
        let (tx, mut rx) = tokio_mpsc::unbounded_channel();
        if let Ok(mut guard) = self.client_ws_streams.lock() {
            guard.insert(stream_id.clone(), (to_node.to_owned(), tx));
        }
        if let Err(err) = self.send_tunnel_payload(
            to_node,
            &RelayTunnelPayload::WsOpen {
                stream_id: stream_id.clone(),
                query,
                human_ingress,
            },
        ) {
            if let Ok(mut guard) = self.client_ws_streams.lock() {
                guard.remove(&stream_id);
            }
            return Err(err);
        }
        match tokio::time::timeout(timeout, rx.recv()).await {
            Ok(Some(RelayWsClientEvent::Opened { ok: true, .. })) => Ok(RelayWsClientStream {
                stream_id,
                to_node: to_node.to_owned(),
                handle: self.clone(),
                rx,
            }),
            Ok(Some(RelayWsClientEvent::Opened { ok: false, error })) => {
                if let Ok(mut guard) = self.client_ws_streams.lock() {
                    guard.remove(&stream_id);
                }
                Err(error.unwrap_or_else(|| format!("node `{to_node}` rejected WS tunnel")))
            }
            Ok(_) => {
                if let Ok(mut guard) = self.client_ws_streams.lock() {
                    guard.remove(&stream_id);
                }
                Err(format!("relay WS tunnel to `{to_node}` closed during open"))
            }
            Err(_) => {
                if let Ok(mut guard) = self.client_ws_streams.lock() {
                    guard.remove(&stream_id);
                }
                Err(format!("timed out opening relay WS tunnel to `{to_node}`"))
            }
        }
    }

    pub fn update_self(&self, info: RelaySelfInfo) {
        if let Ok(mut slot) = self.self_info.write() {
            if *slot == info {
                return;
            }
            *slot = info.clone();
        }
        let Ok(slots) = self.slots.read() else {
            return;
        };
        for s in slots.iter() {
            let slot_adv = s.advertise_url();
            let frame = build_register_frame(
                &info,
                self.pq_config.as_deref(),
                s.last_challenge
                    .read()
                    .ok()
                    .and_then(|g| g.clone())
                    .as_deref(),
                &s.relay_url,
                slot_adv.as_deref(),
            );
            if let Some(f) = frame {
                let _ = s.out_tx.send(f);
            }
        }
    }

    pub fn deliver(&self, to_node: &str, envelope: MaildirEnvelope) -> Result<(), String> {
        self.deliver_checked(to_node, envelope, None)
    }

    fn deliver_checked(
        &self,
        to_node: &str,
        envelope: MaildirEnvelope,
        expected: Option<&NodeCert>,
    ) -> Result<(), String> {
        let Some(ref pq) = self.pq_config else {
            return Err(
                "anixr:// relay delivery requires an enrolled Post-Quantum identity".into(),
            );
        };
        let plain = serde_json::to_vec(&envelope)
            .map_err(|e| format!("encode envelope for relay E2E: {e}"))?;
        let lock = self.peer_send_lock(to_node);
        let _send_guard = lock.lock();
        let (slot, peer_cert) = self.pick_slot_for_peer(to_node)?;
        if expected.is_some_and(|cert| cert != &peer_cert) {
            return Err("relay peer changed during authorization".into());
        }
        let sealed = self
            .e2e_cache
            .seal_for(&pq.identity, &pq.cert, &peer_cert, &pq.verifier, &plain)
            .map_err(|e| format!("relay E2E seal failed for `{to_node}`: {e}"))?;
        slot.out_tx
            .send(RelayFrame::SealedDeliver {
                from_node: self.node_id.clone(),
                to_node: to_node.to_owned(),
                sealed: Box::new(sealed),
            })
            .map_err(|_| "relay client outbound channel closed".to_owned())
    }

    pub fn reply(&self, to_node: &str, envelope: MaildirEnvelope) -> Result<(), String> {
        let Some(ref pq) = self.pq_config else {
            return Err("anixr:// relay reply requires an enrolled Post-Quantum identity".into());
        };
        let plain = serde_json::to_vec(&envelope)
            .map_err(|e| format!("encode reply for relay E2E: {e}"))?;
        let lock = self.peer_send_lock(to_node);
        let _send_guard = lock.lock();
        let (slot, peer_cert) = self.pick_slot_for_peer(to_node)?;
        let sealed = self
            .e2e_cache
            .seal_for(&pq.identity, &pq.cert, &peer_cert, &pq.verifier, &plain)
            .map_err(|e| format!("relay E2E reply seal failed for `{to_node}`: {e}"))?;
        slot.out_tx
            .send(RelayFrame::SealedReply {
                from_node: self.node_id.clone(),
                to_node: to_node.to_owned(),
                sealed: Box::new(sealed),
            })
            .map_err(|_| "relay client outbound channel closed".to_owned())
    }

    pub fn shutdown(&self) {
        self.shutdown.store(true, Ordering::Release);
        if let Ok(slots) = self.slots.read() {
            for s in slots.iter() {
                s.shutdown.store(true, Ordering::Release);
            }
        }
    }
}

fn build_register_frame(
    info: &RelaySelfInfo,
    pq_config: Option<&PqServerConfig>,
    challenge_nonce: Option<&str>,
    slot_relay_url: &str,
    slot_advertise_url: Option<&str>,
) -> Option<RelayFrame> {
    let pq = pq_config?;
    let nonce = challenge_nonce?;
    let proof = hive_auth::create_relay_register_proof(&pq.identity, &pq.cert, nonce);
    let effective_direct = if !info.direct_reachable {
        false
    } else if let Some(ref adv) = info.advertise_addr
        && !adv.trim().is_empty()
    {
        let relay_hint = slot_advertise_url.unwrap_or(slot_relay_url);
        !(crate::net::is_public_endpoint(relay_hint) && !crate::net::is_public_endpoint(adv))
    } else {
        false
    };
    Some(RelayFrame::RegisterAuth {
        proof: Box::new(proof),
        advertise_addr: info.advertise_addr.clone(),
        direct_reachable: effective_direct,
        capabilities: info.capabilities.clone(),
        labels: info.labels.clone(),
        taints: info.taints.clone(),
        os: std::env::consts::OS.to_string(),
        arch: std::env::consts::ARCH.to_string(),
    })
}

/// Convert `http(s)://host:port` / `ws(s)://host:port` / `anixh://host:port` / `host:port` into a Relay WS URI.
pub fn relay_ws_uri(raw: &str, token: Option<&str>) -> String {
    hive_wire::edge::normalize_relay_ws_url(raw, token)
}

/// Start a PQ-authenticated, blind-E2E outbound WebSocket Relay pool with a single initial Relay URL.
#[allow(clippy::too_many_arguments)]
pub fn start_relay_client_pq(
    relay_url: String,
    token: Option<String>,
    pq_config: Option<Arc<PqServerConfig>>,
    initial_self: RelaySelfInfo,
    inbox_dir: PathBuf,
    reply_inbox_dir: PathBuf,
    wakeup: Arc<WakeSignal>,
    directory_tx: std_mpsc::Sender<Vec<RelayPeerInfo>>,
    remote_envelope_tx: Option<std_mpsc::Sender<(VerifiedCaller, MaildirEnvelope)>>,
    mesh_shared: Option<Arc<MeshSharedState>>,
) -> RelayClientHandle {
    start_relay_pool_pq(
        vec![relay_url],
        token,
        pq_config,
        initial_self,
        inbox_dir,
        reply_inbox_dir,
        wakeup,
        directory_tx,
        remote_envelope_tx,
        mesh_shared,
    )
}

/// Start a PQ-authenticated, blind-E2E multi-Relay pool seeded with one or more Relay URLs.
/// Additional Relays learned later via cluster gossip can be attached live via [`RelayClientHandle::add_relay`].
#[allow(clippy::too_many_arguments)]
pub fn start_relay_pool_pq(
    initial_relays: Vec<String>,
    token: Option<String>,
    pq_config: Option<Arc<PqServerConfig>>,
    initial_self: RelaySelfInfo,
    inbox_dir: PathBuf,
    reply_inbox_dir: PathBuf,
    wakeup: Arc<WakeSignal>,
    directory_tx: std_mpsc::Sender<Vec<RelayPeerInfo>>,
    remote_envelope_tx: Option<std_mpsc::Sender<(VerifiedCaller, MaildirEnvelope)>>,
    mesh_shared: Option<Arc<MeshSharedState>>,
) -> RelayClientHandle {
    let node_id = initial_self.node_id.clone();
    let handle = RelayClientHandle {
        node_id,
        slots: Arc::new(RwLock::new(Vec::new())),
        self_info: Arc::new(RwLock::new(initial_self)),
        shutdown: Arc::new(AtomicBool::new(false)),
        pq_config,
        e2e_cache: Arc::new(RelaySessionCache::new()),
        peer_send_locks: Arc::new(Mutex::new(HashMap::new())),
        pinned_peer_slots: Arc::new(Mutex::new(HashMap::new())),
        pending_http: Arc::new(Mutex::new(HashMap::new())),
        client_ws_streams: Arc::new(Mutex::new(HashMap::new())),
        server_ws_streams: Arc::new(Mutex::new(HashMap::new())),
        ctx: Arc::new(RelayPoolContext {
            token,
            inbox_dir,
            reply_inbox_dir,
            wakeup,
            directory_tx: Mutex::new(directory_tx),
            remote_envelope_tx: remote_envelope_tx.map(Mutex::new),
            mesh_shared,
        }),
    };
    for url in initial_relays {
        handle.add_relay(&url);
    }
    handle
}

fn open_sealed_or_rekey(
    handle: &RelayClientHandle,
    slot: &RelaySlot,
    node_id: &str,
    from_node: &str,
    sealed: &RelaySealedEnvelope,
) -> Option<(Vec<u8>, VerifiedCaller)> {
    let pq = handle.pq_config.as_ref()?;
    match handle
        .e2e_cache
        .open_from(&pq.identity, node_id, from_node, sealed, &pq.verifier)
    {
        Ok(v) => Some(v),
        Err(err) => {
            let msg = err.to_string();
            if msg.contains("unknown relay E2E session") || msg.contains("expired") {
                let _ = slot.out_tx.send(RelayFrame::RekeyRequest {
                    from_node: node_id.to_owned(),
                    to_node: from_node.to_owned(),
                });
            }
            None
        }
    }
}

fn spawn_relay_slot_worker(
    handle: RelayClientHandle,
    slot: Arc<RelaySlot>,
    mut out_rx: tokio_mpsc::UnboundedReceiver<RelayFrame>,
) {
    let node_id = handle.node_id.clone();
    let ws_uri = relay_ws_uri(&slot.relay_url, handle.ctx.token.as_deref());
    let _ = thread::Builder::new()
        .name(format!("anix-hive-relay-{node_id}"))
        .spawn(move || {
            let Ok(rt) = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            else {
                return;
            };
            let peer_epochs: Mutex<HashMap<String, u64>> = Mutex::new(HashMap::new());
            rt.block_on(async move {
                let mut backoff = Duration::from_secs(1);
                while !handle.shutdown.load(Ordering::Acquire)
                    && !slot.shutdown.load(Ordering::Acquire)
                {
                    let connect_started = std::time::Instant::now();
                    match tokio_tungstenite::connect_async(&ws_uri).await {
                        Ok((ws_stream, _)) => {
                            backoff = Duration::from_secs(1);
                            let mut probe_sent_at = Some(connect_started);
                            if let Ok(mut ch) = slot.last_challenge.write() {
                                *ch = None;
                            }
                            let (mut tx, mut rx) = ws_stream.split();

                            let mut heartbeat = tokio::time::interval(Duration::from_secs(25));
                            heartbeat.tick().await; // consume immediate tick

                            loop {
                                if handle.shutdown.load(Ordering::Acquire)
                                    || slot.shutdown.load(Ordering::Acquire)
                                {
                                    let _ = tx.send(TungMsg::Close(None)).await;
                                    break;
                                }
                                tokio::select! {
                                    maybe_out = out_rx.recv() => {
                                        let Some(frame) = maybe_out else { break };
                                        if let Ok(s) = serde_json::to_string(&frame)
                                            && tx.send(TungMsg::Text(s.into())).await.is_err()
                                        {
                                            break;
                                        }
                                    }
                                    _ = heartbeat.tick() => {
                                        probe_sent_at = Some(std::time::Instant::now());
                                        let _ = tx.send(TungMsg::Ping(Bytes::from_static(b"anix"))).await;
                                        let ch = slot.last_challenge.read().ok().and_then(|g| g.clone());
                                        let slot_adv = slot.advertise_url();
                                        if let Ok(info) = handle.self_info.read().map(|g| g.clone())
                                            && let Some(reg) = build_register_frame(
                                                &info,
                                                handle.pq_config.as_deref(),
                                                ch.as_deref(),
                                                &slot.relay_url,
                                                slot_adv.as_deref(),
                                            )
                                            && let Ok(s) = serde_json::to_string(&reg)
                                            && tx.send(TungMsg::Text(s.into())).await.is_err()
                                        {
                                            break;
                                        }
                                    }
                                    maybe_in = rx.next() => {
                                        let Some(Ok(msg)) = maybe_in else { break };
                                        let text = match msg {
                                            TungMsg::Text(t) => t.to_string(),
                                            TungMsg::Pong(_) => {
                                                if let Some(t0) = probe_sent_at.take() {
                                                    slot.record_rtt(t0.elapsed().as_millis() as u64);
                                                }
                                                continue;
                                            }
                                            TungMsg::Close(_) => break,
                                            _ => continue,
                                        };
                                        let Ok(frame) = serde_json::from_str::<RelayFrame>(&text) else {
                                            continue;
                                        };
                                        match frame {
                                            RelayFrame::Challenge { nonce_b64, advertise_url } => {
                                                if let Some(adv) = advertise_url
                                                    .as_deref()
                                                    .and_then(normalize_relay_url)
                                                    && handle.reconcile_slot_advertise(&slot, &adv)
                                                {
                                                    let _ = tx.send(TungMsg::Close(None)).await;
                                                    break;
                                                }
                                                if let Ok(mut ch) = slot.last_challenge.write() {
                                                    *ch = Some(nonce_b64.clone());
                                                }
                                                let slot_adv = slot.advertise_url();
                                                if let Ok(info) = handle.self_info.read().map(|g| g.clone())
                                                    && let Some(reg) = build_register_frame(
                                                        &info,
                                                        handle.pq_config.as_deref(),
                                                        Some(&nonce_b64),
                                                        &slot.relay_url,
                                                        slot_adv.as_deref(),
                                                    )
                                                    && let Ok(s) = serde_json::to_string(&reg)
                                                {
                                                    probe_sent_at = Some(std::time::Instant::now());
                                                    let _ = tx.send(TungMsg::Text(s.into())).await;
                                                }
                                            }
                                            RelayFrame::Directory { peers } => {
                                                if let Some(t0) = probe_sent_at.take() {
                                                    slot.record_rtt(t0.elapsed().as_millis() as u64);
                                                }
                                                slot.connected.store(true, Ordering::Release);
                                                if let Ok(mut map) = slot.peer_certs.write() {
                                                    map.clear();
                                                    for p in &peers {
                                                        if let Some(ref c) = p.cert {
                                                            map.insert(p.node_id.clone(), c.clone());
                                                        }
                                                    }
                                                }
                                                if let Ok(mut epochs) = peer_epochs.lock() {
                                                    let mut next_epochs = HashMap::with_capacity(peers.len());
                                                    for p in &peers {
                                                        if let Some(&prev) = epochs.get(&p.node_id)
                                                            && prev != p.session_epoch
                                                        {
                                                            handle.e2e_cache.invalidate_peer(&p.node_id);
                                                        }
                                                        next_epochs.insert(p.node_id.clone(), p.session_epoch);
                                                    }
                                                    *epochs = next_epochs;
                                                }
                                                if let Ok(mut list) = slot.peers.write() {
                                                    *list = peers;
                                                }
                                                handle.publish_merged_directory();
                                            }
                                            RelayFrame::RekeyRequest { from_node, .. } => {
                                                handle.e2e_cache.invalidate_outbound_peer(&from_node);
                                            }
                                            RelayFrame::SealedDeliver { from_node, sealed, .. } => {
                                                let Some((plain, caller)) = open_sealed_or_rekey(
                                                    &handle, &slot, &node_id, &from_node, &sealed,
                                                ) else {
                                                    continue;
                                                };
                                                let Ok(mut envelope) = serde_json::from_slice::<MaildirEnvelope>(&plain) else {
                                                    continue;
                                                };
                                                envelope.headers.reply_to = Some(format!("anixr-reply://{from_node}"));
                                                if let Some(ref rtx_lock) = handle.ctx.remote_envelope_tx {
                                                    if let Ok(rtx) = rtx_lock.lock() {
                                                        let _ = rtx.send((caller, envelope));
                                                    }
                                                } else {
                                                    let _ = maildir::deliver_maildir(&handle.ctx.inbox_dir, &envelope);
                                                }
                                                handle.ctx.wakeup.notify();
                                            }
                                            RelayFrame::SealedReply { from_node, sealed, .. } => {
                                                let Some((plain, _caller)) = open_sealed_or_rekey(
                                                    &handle, &slot, &node_id, &from_node, &sealed,
                                                ) else {
                                                    continue;
                                                };
                                                if let Ok(envelope) = serde_json::from_slice::<MaildirEnvelope>(&plain) {
                                                    let _ = maildir::deliver_maildir(&handle.ctx.reply_inbox_dir, &envelope);
                                                    handle.ctx.wakeup.notify();
                                                }
                                            }
                                            RelayFrame::SealedTunnel { from_node, sealed, .. } => {
                                                let Some((plain, caller)) = open_sealed_or_rekey(
                                                    &handle, &slot, &node_id, &from_node, &sealed,
                                                ) else {
                                                    continue;
                                                };
                                                let Ok(payload) = serde_json::from_slice::<RelayTunnelPayload>(&plain) else {
                                                    continue;
                                                };
                                                match payload {
                                                    RelayTunnelPayload::HttpResponse {
                                                        req_id,
                                                        status,
                                                        headers,
                                                        body_b64,
                                                    } => {
                                                        let body = BASE64_STD.decode(&body_b64).unwrap_or_default();
                                                        if let Ok(mut map) = handle.pending_http.lock()
                                                            && let Some(tx) = map.remove(&req_id)
                                                        {
                                                            let _ = tx.send(RelayHttpResponse {
                                                                status,
                                                                headers,
                                                                body,
                                                            });
                                                        }
                                                    }
                                                    RelayTunnelPayload::WsOpened {
                                                        stream_id,
                                                        ok,
                                                        error,
                                                    } => {
                                                        if let Ok(map) = handle.client_ws_streams.lock()
                                                            && let Some((_, tx)) = map.get(&stream_id)
                                                        {
                                                            let _ = tx.send(RelayWsClientEvent::Opened { ok, error });
                                                        }
                                                    }
                                                    RelayTunnelPayload::WsServerText { stream_id, text } => {
                                                        if let Ok(map) = handle.client_ws_streams.lock()
                                                            && let Some((_, tx)) = map.get(&stream_id)
                                                        {
                                                            let _ = tx.send(RelayWsClientEvent::Text(text));
                                                        }
                                                    }
                                                    RelayTunnelPayload::WsClose { stream_id } => {
                                                        if let Ok(mut map) = handle.client_ws_streams.lock()
                                                            && let Some((_, tx)) = map.remove(&stream_id)
                                                        {
                                                            let _ = tx.send(RelayWsClientEvent::Closed);
                                                        }
                                                        if let Ok(mut map) = handle.server_ws_streams.lock() {
                                                            map.remove(&stream_id);
                                                        }
                                                    }
                                                    RelayTunnelPayload::HttpRequest {
                                                        req_id,
                                                        method,
                                                        path_and_query,
                                                        headers,
                                                        body_b64,
                                                    } => {
                                                        if let Some(ref shared) = handle.ctx.mesh_shared {
                                                            let shared_c = Arc::clone(shared);
                                                            let h_c = handle.clone();
                                                            let from_c = from_node.clone();
                                                            tokio::spawn(async move {
                                                                handle_incoming_tunnel_http(
                                                                    shared_c,
                                                                    h_c,
                                                                    from_c,
                                                                    caller,
                                                                    req_id,
                                                                    method,
                                                                    path_and_query,
                                                                    headers,
                                                                    body_b64,
                                                                )
                                                                .await;
                                                            });
                                                        }
                                                    }
                                                    RelayTunnelPayload::WsOpen {
                                                        stream_id,
                                                        query,
                                                        human_ingress,
                                                    } => {
                                                        if let Some(ref shared) = handle.ctx.mesh_shared {
                                                            let shared_c = Arc::clone(shared);
                                                            let h_c = handle.clone();
                                                            let from_c = from_node.clone();
                                                            let srv_map = Arc::clone(&handle.server_ws_streams);
                                                            tokio::spawn(async move {
                                                                handle_incoming_tunnel_ws(
                                                                    shared_c,
                                                                    h_c,
                                                                    from_c,
                                                                    caller,
                                                                    stream_id,
                                                                    query,
                                                                    human_ingress,
                                                                    srv_map,
                                                                )
                                                                .await;
                                                            });
                                                        }
                                                    }
                                                    RelayTunnelPayload::WsClientText { stream_id, text } => {
                                                        if let Ok(map) = handle.server_ws_streams.lock()
                                                            && let Some((_, tx)) = map.get(&stream_id)
                                                        {
                                                            let _ = tx.send(text);
                                                        }
                                                    }
                                                    RelayTunnelPayload::TrustSync {
                                                        ring_updates,
                                                        crl,
                                                        policy,
                                                    } => {
                                                        let Some(ref pq) = handle.pq_config else {
                                                            continue;
                                                        };
                                                        if !ring_updates.is_empty()
                                                            && let Ok(true) = pq.verifier.update_trust_ring(&ring_updates)
                                                        {
                                                            let chain = pq.verifier.trust_chain();
                                                            if let Some(ref shared) = handle.ctx.mesh_shared
                                                                && let Some(store) = shared.identity_store()
                                                            {
                                                                let _ = store.save_trust_chain(&chain);
                                                            }
                                                            if let Some(ref cb) = pq.on_ring_updated {
                                                                cb(&chain);
                                                            }
                                                        }
                                                        if let Some(c) = crl {
                                                            let _ = pq.verifier.update_crl(c);
                                                        }
                                                        if let Some(p) = policy
                                                            && let Ok(true) = pq.verifier.update_policy(p.clone())
                                                        {
                                                            if let Some(ref shared) = handle.ctx.mesh_shared {
                                                                if let Some(store) = shared.identity_store() {
                                                                    let _ = store.save_policy(&p);
                                                                }
                                                                shared.refresh_effective_acl();
                                                            }
                                                            if let Some(ref cb) = pq.on_policy_updated {
                                                                cb(&p);
                                                            }
                                                        }
                                                    }
                                                }
                                            }
                                            RelayFrame::EnrollForward { req_id, request } => {
                                                let (status, body) = if let Some(ref shared) = handle.ctx.mesh_shared {
                                                    if let Some(auth_arc) = shared.admin_authority() {
                                                        let res = {
                                                            let Ok(mut auth) = auth_arc.lock() else {
                                                                let _ = slot.out_tx.send(RelayFrame::EnrollReply {
                                                                    req_id,
                                                                    status: 500,
                                                                    body: r#"{"ok":false,"error":"admin lock poisoned"}"#.into(),
                                                                });
                                                                continue;
                                                            };
                                                            let out = auth.process_enroll_request(&request);
                                                            if out.is_ok()
                                                                && let Some(store) = shared.identity_store()
                                                            {
                                                                let _ = store.save_admin_authority(&auth);
                                                            }
                                                            out
                                                        };
                                                        match res {
                                                            Ok(outcome) => {
                                                                if let Some(new_ring) = outcome.new_ring {
                                                                    shared.broadcast_governance_update(vec![new_ring], None, None);
                                                                }
                                                                (
                                                                    200,
                                                                    serde_json::to_string(&outcome.response)
                                                                        .unwrap_or_default(),
                                                                )
                                                            }
                                                            Err(err) => (
                                                                403,
                                                                serde_json::json!({
                                                                    "ok": false,
                                                                    "error": err.to_string(),
                                                                })
                                                                .to_string(),
                                                            ),
                                                        }
                                                    } else {
                                                        (
                                                            404,
                                                            r#"{"ok":false,"error":"target node is not an active cluster admin"}"#.into(),
                                                        )
                                                    }
                                                } else {
                                                    (
                                                        503,
                                                        r#"{"ok":false,"error":"mesh state unavailable"}"#.into(),
                                                    )
                                                };
                                                let _ = slot.out_tx.send(RelayFrame::EnrollReply {
                                                    req_id,
                                                    status,
                                                    body,
                                                });
                                            }
                                            RelayFrame::RegisterAuth { .. }
                                            | RelayFrame::EnrollReply { .. }
                                            | RelayFrame::Error { .. } => {}
                                        }
                                    }
                                }
                            }
                            slot.connected.store(false, Ordering::Release);
                            if let Ok(mut list) = slot.peers.write() {
                                list.clear();
                            }
                            if let Ok(mut certs) = slot.peer_certs.write() {
                                certs.clear();
                            }
                            handle.unpin_peers_for_slot(&slot.relay_url);
                            handle.publish_merged_directory();
                            if !handle.is_connected() {
                                if let Ok(mut map) = handle.pending_http.lock() {
                                    map.clear();
                                }
                                if let Ok(mut map) = handle.client_ws_streams.lock() {
                                    for (_, (_, tx)) in map.drain() {
                                        let _ = tx.send(RelayWsClientEvent::Closed);
                                    }
                                }
                                if let Ok(mut map) = handle.server_ws_streams.lock() {
                                    map.clear();
                                }
                            }
                        }
                        Err(_) => {
                            let was_connected = slot.connected.swap(false, Ordering::AcqRel);
                            if was_connected {
                                if let Ok(mut list) = slot.peers.write() {
                                    list.clear();
                                }
                                if let Ok(mut certs) = slot.peer_certs.write() {
                                    certs.clear();
                                }
                                handle.publish_merged_directory();
                            }
                        }
                    }

                    if handle.shutdown.load(Ordering::Acquire)
                        || slot.shutdown.load(Ordering::Acquire)
                    {
                        break;
                    }
                    tokio::time::sleep(backoff).await;
                    backoff = (backoff * 2).min(Duration::from_secs(15));
                }
            });
        });
}

fn now_unix_sec() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

#[allow(clippy::too_many_arguments)]
async fn handle_incoming_tunnel_http(
    state: Arc<MeshSharedState>,
    relay: RelayClientHandle,
    from_node: String,
    caller: VerifiedCaller,
    req_id: String,
    method: String,
    path_and_query: String,
    headers: Vec<(String, String)>,
    body_b64: String,
) {
    if state.caller_revoked(&caller) {
        return;
    }
    let send_err = |status: u16, msg: String| {
        let body = serde_json::json!({ "ok": false, "error": msg }).to_string();
        let _ = relay.send_tunnel_payload(
            &from_node,
            &RelayTunnelPayload::HttpResponse {
                req_id: req_id.clone(),
                status,
                headers: vec![("content-type".into(), "application/json".into())],
                body_b64: BASE64_STD.encode(body.as_bytes()),
            },
        );
    };

    let clean_path = path_and_query
        .split('?')
        .next()
        .unwrap_or("")
        .trim_start_matches('/');
    if method.eq_ignore_ascii_case("GET") && clean_path == "_hive/topology" {
        let target = state.local_node_target();
        let dec =
            state
                .acl_engine()
                .check_for_target(&caller, target.as_ref(), &Action::MeshTopology);
        if !dec.allowed {
            send_err(403, format!("ACL denied: {}", dec.reason));
            return;
        }
        let body = serde_json::to_vec(&state.topology_snapshot()).unwrap_or_default();
        let _ = relay.send_tunnel_payload(
            &from_node,
            &RelayTunnelPayload::HttpResponse {
                req_id,
                status: 200,
                headers: vec![("content-type".into(), "application/json".into())],
                body_b64: BASE64_STD.encode(&body),
            },
        );
        return;
    }
    let action = Action::for_workbench_http(&method, clean_path);
    let target = state.local_node_target();
    let dec = state
        .acl_engine()
        .check_for_target(&caller, target.as_ref(), &action);
    if !dec.allowed {
        send_err(403, format!("ACL denied: {}", dec.reason));
        return;
    }

    let Some(web_sock) = state.workbench_web_sock() else {
        send_err(404, "workbench bridge not enabled on this node".into());
        return;
    };
    let Ok(http_method) = Method::from_bytes(method.as_bytes()) else {
        send_err(400, "invalid HTTP method".into());
        return;
    };
    let body_bytes = BASE64_STD.decode(&body_b64).unwrap_or_default();
    let src_headers: Vec<(HeaderName, HeaderValue)> = headers
        .into_iter()
        .filter_map(|(k, v)| {
            Some((
                HeaderName::from_bytes(k.as_bytes()).ok()?,
                HeaderValue::from_str(&v).ok()?,
            ))
        })
        .collect();
    let acl_plugin_access =
        crate::mesh_http::acl_plugin_access_for_action(&state, &caller, &action);
    let upstream_resp = match crate::mesh_http::forward_to_local_workbench(
        &web_sock,
        http_method,
        &path_and_query,
        src_headers,
        &caller,
        acl_plugin_access,
        axum::body::Body::from(body_bytes),
    )
    .await
    {
        Ok(r) => r,
        Err((status, msg)) => {
            send_err(status.as_u16(), msg);
            return;
        }
    };
    let status = upstream_resp.status().as_u16();
    let resp_headers: Vec<(String, String)> = upstream_resp
        .headers()
        .iter()
        .filter(|(k, _)| !is_hop_by_hop_header(k))
        .filter_map(|(k, v)| {
            v.to_str()
                .ok()
                .map(|vs| (k.as_str().to_owned(), vs.to_owned()))
        })
        .collect();
    let resp_bytes = upstream_resp
        .into_body()
        .collect()
        .await
        .map(|c| c.to_bytes().to_vec())
        .unwrap_or_default();

    let _ = relay.send_tunnel_payload(
        &from_node,
        &RelayTunnelPayload::HttpResponse {
            req_id,
            status,
            headers: resp_headers,
            body_b64: BASE64_STD.encode(resp_bytes),
        },
    );
}

#[allow(clippy::too_many_arguments)]
/// Fail-closed gate matching `mesh_http::workbench_ws_upgrade`: only verified Admin nodes (or
/// local Admin) are permitted to assert `x-anix-ingress: human` across an E2E Relay WS tunnel.
/// Non-Admin callers (`Worker` / `Observer` / `Device` / `Iot`) are strictly stripped even if they
/// set `human_ingress: true` on the wire.
pub(crate) fn should_forward_tunnel_ws_human_ingress(
    caller: &VerifiedCaller,
    requested_human_ingress: bool,
) -> bool {
    requested_human_ingress
        && matches!(
            caller,
            VerifiedCaller::LocalAdmin
                | VerifiedCaller::RemoteNode {
                    role: hive_auth::NodeRole::Admin,
                    ..
                }
        )
}

fn apply_tunnel_ws_identity_headers(
    headers: &mut axum::http::HeaderMap,
    caller: &VerifiedCaller,
    requested_human_ingress: bool,
) {
    if let Ok(val) = HeaderValue::from_str(caller.display_id()) {
        headers.insert(HeaderName::from_static("x-anix-verified-caller"), val);
    }
    headers.insert(
        HeaderName::from_static("x-anix-verified-role"),
        HeaderValue::from_static(caller.role().as_str()),
    );
    if should_forward_tunnel_ws_human_ingress(caller, requested_human_ingress) {
        headers.insert(
            HeaderName::from_static("x-anix-ingress"),
            HeaderValue::from_static("human"),
        );
    }
}

#[allow(clippy::too_many_arguments)]
async fn handle_incoming_tunnel_ws(
    state: Arc<MeshSharedState>,
    relay: RelayClientHandle,
    from_node: String,
    caller: VerifiedCaller,
    stream_id: String,
    query: String,
    human_ingress: bool,
    server_ws_streams: Arc<Mutex<ServerWsStreamMap>>,
) {
    if state.caller_revoked(&caller) {
        return;
    }
    let send_open_err = |msg: String| {
        let _ = relay.send_tunnel_payload(
            &from_node,
            &RelayTunnelPayload::WsOpened {
                stream_id: stream_id.clone(),
                ok: false,
                error: Some(msg),
            },
        );
    };

    let target = state.local_node_target();
    let dec = state
        .acl_engine()
        .check_for_target(&caller, target.as_ref(), &Action::WorkbenchRead);
    if !dec.allowed {
        send_open_err(format!("ACL denied: {}", dec.reason));
        return;
    }

    let Some(web_sock) = state.workbench_web_sock() else {
        send_open_err("workbench bridge not enabled on this node".into());
        return;
    };
    let (stream, upstream_token) = match connect_local_workbench(&web_sock).await {
        Ok(pair) => pair,
        Err(err) => {
            send_open_err(format!("local workbench socket unavailable: {err}"));
            return;
        }
    };
    let pq = if query.is_empty() {
        "/ws".to_owned()
    } else {
        format!("/ws?{query}")
    };
    let authed_pq = append_internal_token_query(&pq, upstream_token.as_deref());
    let ws_url = format!("ws://localhost{authed_pq}");
    let mut ws_req =
        match tokio_tungstenite::tungstenite::client::IntoClientRequest::into_client_request(ws_url)
        {
            Ok(r) => r,
            Err(err) => {
                send_open_err(format!("invalid local workbench WS request: {err}"));
                return;
            }
        };
    apply_tunnel_ws_identity_headers(ws_req.headers_mut(), &caller, human_ingress);
    let (ws_stream, _) = match tokio_tungstenite::client_async(ws_req, stream).await {
        Ok(pair) => pair,
        Err(err) => {
            send_open_err(format!("local workbench WS handshake failed: {err}"));
            return;
        }
    };

    let (client_tx, mut client_rx) = tokio_mpsc::unbounded_channel::<String>();
    if let Ok(mut map) = server_ws_streams.lock() {
        map.insert(stream_id.clone(), (from_node.clone(), client_tx));
    }
    if relay
        .send_tunnel_payload(
            &from_node,
            &RelayTunnelPayload::WsOpened {
                stream_id: stream_id.clone(),
                ok: true,
                error: None,
            },
        )
        .is_err()
    {
        if let Ok(mut map) = server_ws_streams.lock() {
            map.remove(&stream_id);
        }
        return;
    }

    let (mut up_tx, mut up_rx) = ws_stream.split();
    loop {
        tokio::select! {
            maybe_client = client_rx.recv() => {
                let Some(text) = maybe_client else { break };
                if state.caller_revoked(&caller) { break; }
                if let Ok(v) = serde_json::from_str::<serde_json::Value>(&text)
                    && let Some(cmd_type) = v.get("type").and_then(|t| t.as_str())
                {
                    let act = Action::for_workbench_ws_command(cmd_type);
                    let d = state.acl_engine().check_for_target(&caller, target.as_ref(), &act);
                    if !d.allowed {
                        let err_ev = serde_json::json!({
                            "type": "error",
                            "message": format!("ACL denied for `{cmd_type}`: {}", d.reason),
                        })
                        .to_string();
                        let _ = relay.send_tunnel_payload(
                            &from_node,
                            &RelayTunnelPayload::WsServerText {
                                stream_id: stream_id.clone(),
                                text: err_ev,
                            },
                        );
                        continue;
                    }
                }
                if up_tx.send(TungMsg::Text(text.into())).await.is_err() {
                    break;
                }
            }
            maybe_up = up_rx.next() => {
                let Some(Ok(msg)) = maybe_up else { break };
                if state.caller_revoked(&caller) {
                    break;
                }
                match msg {
                    TungMsg::Text(t) => {
                        if relay.send_tunnel_payload(
                            &from_node,
                            &RelayTunnelPayload::WsServerText {
                                stream_id: stream_id.clone(),
                                text: t.to_string(),
                            },
                        ).is_err() {
                            break;
                        }
                    }
                    TungMsg::Close(_) => break,
                    _ => {}
                }
            }
        }
    }

    if let Ok(mut map) = server_ws_streams.lock() {
        map.remove(&stream_id);
    }
    let _ = relay.send_tunnel_payload(&from_node, &RelayTunnelPayload::WsClose { stream_id });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn peer_info(node_id: &str, epoch: u64, last_seen_sec: u64, caps: &[&str]) -> RelayPeerInfo {
        RelayPeerInfo {
            node_id: node_id.to_owned(),
            advertise_addr: None,
            direct_reachable: false,
            capabilities: caps.iter().map(|s| (*s).to_owned()).collect(),
            labels: BTreeMap::new(),
            taints: Vec::new(),
            os: "linux".into(),
            arch: "x86_64".into(),
            last_seen_sec,
            session_epoch: epoch,
            cert: None,
        }
    }

    #[test]
    fn relay_hub_skips_directory_broadcast_on_steady_state_heartbeat() {
        let hub = RelayHub::new(None, "http://127.0.0.1:39777".into());
        let (tx_a, mut rx_a) = tokio_mpsc::channel(16);
        let (tx_b, mut rx_b) = tokio_mpsc::channel(16);

        // Initial registrations MUST broadcast Directory.
        hub.register_node(
            1,
            peer_info("node-a", 1, 100, &["ping.node-a"]),
            tx_a.clone(),
        );
        assert!(rx_a.try_recv().is_ok());

        hub.register_node(
            2,
            peer_info("node-b", 2, 101, &["ping.node-b"]),
            tx_b.clone(),
        );
        assert!(rx_a.try_recv().is_ok());
        assert!(rx_b.try_recv().is_ok());

        // Steady-state heartbeat (only `last_seen_sec` changed, same conn_id) MUST NOT broadcast!
        hub.register_node(
            1,
            peer_info("node-a", 1, 125, &["ping.node-a"]),
            tx_a.clone(),
        );
        assert!(
            rx_a.try_recv().is_err(),
            "heartbeat must not trigger Directory broadcast"
        );
        assert!(
            rx_b.try_recv().is_err(),
            "heartbeat must not flood peers with Directory frames"
        );
        assert_eq!(
            hub.snapshot_peers()
                .into_iter()
                .find(|p| p.node_id == "node-a")
                .unwrap()
                .last_seen_sec,
            125
        );

        // Capability change MUST broadcast Directory.
        hub.register_node(
            1,
            peer_info("node-a", 1, 130, &["ping.node-a", "exec.node-a"]),
            tx_a,
        );
        assert!(rx_a.try_recv().is_ok());
        assert!(rx_b.try_recv().is_ok());

        // Reconnect with new `conn_id` (`session_epoch`) MUST broadcast Directory for auto-rekey.
        let (tx_a2, mut rx_a2) = tokio_mpsc::channel(16);
        hub.register_node(
            3,
            peer_info("node-a", 3, 135, &["ping.node-a", "exec.node-a"]),
            tx_a2,
        );
        assert!(rx_a2.try_recv().is_ok());
        assert!(rx_b.try_recv().is_ok());
    }

    #[test]
    fn normalize_and_public_relay_url_rules() {
        assert_eq!(
            normalize_relay_url("ws://relay.example.com/v1/relay/ws/").as_deref(),
            Some("http://relay.example.com")
        );
        assert_eq!(
            normalize_relay_url("https://relay.example.com/v1/relay/").as_deref(),
            Some("https://relay.example.com")
        );
        assert_eq!(
            normalize_relay_url("http://1.1.1.1:39777/").as_deref(),
            Some("http://1.1.1.1:39777")
        );
        assert!(is_public_relay_url("http://relay.example.com"));
        assert!(is_public_relay_url("http://1.1.1.1:39777"));
        assert!(!is_public_relay_url("http://127.0.0.1:39777"));
        assert!(!is_public_relay_url("http://localhost:39777"));
        assert!(!is_public_relay_url("http://0.0.0.0:39777"));
        assert!(!is_public_relay_url("http://[::1]:39777"));
    }

    #[tokio::test]
    async fn relay_http_endpoints_fail_closed_and_hide_peer_inventory() {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

        async fn raw_get(addr: SocketAddr, path: &str, token: Option<&str>) -> String {
            let mut s = tokio::net::TcpStream::connect(addr).await.unwrap();
            let mut req = format!("GET {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n");
            if let Some(tok) = token {
                req.push_str(&format!("X-Hive-Token: {tok}\r\n"));
            }
            req.push_str("\r\n");
            s.write_all(req.as_bytes()).await.unwrap();
            let mut resp = String::new();
            s.read_to_string(&mut resp).await.unwrap();
            resp
        }

        // 1. Without --token, /v1/relay/peers MUST return 404 (fail-closed) and /v1/health & /
        //    MUST NOT disclose connected peer counts.
        let hub = RelayHub::new(None, "http://1.1.1.1:39777".into());
        let (tx, _rx) = tokio_mpsc::channel(4);
        hub.register_node(1, peer_info("secret-node", 1, 100, &["exec.secret-node"]), tx);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            let _ = axum::serve(listener, build_relay_router(hub)).await;
        });

        let peers_resp = raw_get(addr, "/v1/relay/peers", None).await;
        assert!(peers_resp.starts_with("HTTP/1.1 404"), "got: {peers_resp}");

        let health_resp = raw_get(addr, "/v1/health", None).await;
        assert!(health_resp.starts_with("HTTP/1.1 200"), "got: {health_resp}");
        assert!(!health_resp.contains("connected_nodes"));
        assert!(!health_resp.contains("secret-node"));

        let root_resp = raw_get(addr, "/", None).await;
        assert!(root_resp.starts_with("HTTP/1.1 200"), "got: {root_resp}");
        assert!(!root_resp.contains("Connected nodes"));
        assert!(!root_resp.contains("secret-node"));
        srv.abort();

        // 2. With --token configured, /v1/relay/peers requires exact token match.
        let tok_hub = RelayHub::new(Some("super-secret".into()), "http://127.0.0.1:39777".into());
        let tok_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let tok_addr = tok_listener.local_addr().unwrap();
        let tok_srv = tokio::spawn(async move {
            let _ = axum::serve(tok_listener, build_relay_router(tok_hub)).await;
        });

        let unauth = raw_get(tok_addr, "/v1/relay/peers", None).await;
        assert!(unauth.starts_with("HTTP/1.1 401"), "got: {unauth}");

        let authed = raw_get(tok_addr, "/v1/relay/peers", Some("super-secret")).await;
        assert!(authed.starts_with("HTTP/1.1 200"), "got: {authed}");
        tok_srv.abort();
    }

    #[test]
    fn relay_hub_isolates_directories_and_routing_by_cluster_fp() {
        let dir_a = std::env::temp_dir().join(format!("anix-relay-iso-a-{}", Uuid::new_v4()));
        let dir_b = std::env::temp_dir().join(format!("anix-relay-iso-b-{}", Uuid::new_v4()));
        let (_, _, cert_a) = IdentityStore::new(&dir_a)
            .bootstrap_or_load_admin("shared-name", Some("cluster-a"))
            .unwrap();
        let (_, _, cert_b) = IdentityStore::new(&dir_b)
            .bootstrap_or_load_admin("shared-name", Some("cluster-b"))
            .unwrap();
        let fp_a = cert_a.payload.cluster_fp.clone();
        let fp_b = cert_b.payload.cluster_fp.clone();
        assert_ne!(fp_a, fp_b);

        let hub = RelayHub::new(None, "http://127.0.0.1:39777".into());
        let (tx_a, mut rx_a) = tokio_mpsc::channel(8);
        let (tx_b, mut rx_b) = tokio_mpsc::channel(8);

        let mut info_a = peer_info("shared-name", 1, 100, &["exec.a"]);
        info_a.cert = Some(cert_a);
        let mut info_b = peer_info("shared-name", 2, 101, &["exec.b"]);
        info_b.cert = Some(cert_b);

        hub.register_node(1, info_a, tx_a);
        hub.register_node(2, info_b, tx_b);

        // Cluster A MUST ONLY receive its own peer list (never cluster B, and never overwritten).
        let Some(RelayFrame::Directory { peers: peers_a }) = rx_a.try_recv().ok() else {
            panic!("expected Directory for cluster A");
        };
        assert_eq!(peers_a.len(), 1);
        assert_eq!(peers_a[0].capabilities, vec!["exec.a"]);
        assert!(
            rx_a.try_recv().is_err(),
            "cluster B registration must not broadcast to cluster A"
        );

        let Some(RelayFrame::Directory { peers: peers_b }) = rx_b.try_recv().ok() else {
            panic!("expected Directory for cluster B");
        };
        assert_eq!(peers_b.len(), 1);
        assert_eq!(peers_b[0].capabilities, vec!["exec.b"]);

        let _ = std::fs::remove_dir_all(&dir_a);
        let _ = std::fs::remove_dir_all(&dir_b);
    }

    #[test]
    fn ws_open_human_ingress_serde_is_backward_compatible_and_fail_closed_by_role() {
        // 1. Legacy peers omitting `human_ingress` deserialize cleanly to `false`.
        let legacy: RelayTunnelPayload =
            serde_json::from_str(r#"{"kind":"ws_open","stream_id":"st-1","query":"slim=1"}"#)
                .expect("legacy ws_open must deserialize");
        match legacy {
            RelayTunnelPayload::WsOpen {
                stream_id,
                query,
                human_ingress,
            } => {
                assert_eq!(stream_id, "st-1");
                assert_eq!(query, "slim=1");
                assert!(!human_ingress);
            }
            other => panic!("unexpected variant: {other:?}"),
        }

        // 2. New peers setting `human_ingress: true` round-trip accurately.
        let human_payload = RelayTunnelPayload::WsOpen {
            stream_id: "st-2".into(),
            query: "session_id=s-1".into(),
            human_ingress: true,
        };
        let encoded = serde_json::to_string(&human_payload).expect("serialize ws_open");
        assert!(encoded.contains(r#""human_ingress":true"#));
        let decoded: RelayTunnelPayload =
            serde_json::from_str(&encoded).expect("deserialize ws_open");
        assert!(matches!(
            decoded,
            RelayTunnelPayload::WsOpen {
                human_ingress: true,
                ..
            }
        ));

        // 3. Verified Admin caller + `human_ingress = true` -> forwards `x-anix-ingress: human`.
        let admin_caller = VerifiedCaller::RemoteNode {
            node_id: "cdn-01".into(),
            role: hive_auth::NodeRole::Admin,
            tags: vec![],
            cert_serial: 1,
            key_fp: "fp-admin".into(),
        };
        let mut admin_headers = axum::http::HeaderMap::new();
        apply_tunnel_ws_identity_headers(&mut admin_headers, &admin_caller, true);
        assert_eq!(
            admin_headers
                .get("x-anix-ingress")
                .and_then(|v| v.to_str().ok()),
            Some("human")
        );
        assert_eq!(
            admin_headers
                .get("x-anix-verified-caller")
                .and_then(|v| v.to_str().ok()),
            Some("cdn-01")
        );
        assert_eq!(
            admin_headers
                .get("x-anix-verified-role")
                .and_then(|v| v.to_str().ok()),
            Some("admin")
        );

        // 4. Verified Admin caller + `human_ingress = false` (e.g. background events WS) -> NO header.
        let mut admin_bg_headers = axum::http::HeaderMap::new();
        apply_tunnel_ws_identity_headers(&mut admin_bg_headers, &admin_caller, false);
        assert!(admin_bg_headers.get("x-anix-ingress").is_none());

        // 5. LocalAdmin + `human_ingress = true` -> forwards `x-anix-ingress: human`.
        let mut local_headers = axum::http::HeaderMap::new();
        apply_tunnel_ws_identity_headers(&mut local_headers, &VerifiedCaller::LocalAdmin, true);
        assert_eq!(
            local_headers
                .get("x-anix-ingress")
                .and_then(|v| v.to_str().ok()),
            Some("human")
        );

        // 6. Non-Admin roles (`Worker`, `Readonly`) + `human_ingress = true` -> FAIL-CLOSED stripped!
        for role in [hive_auth::NodeRole::Worker, hive_auth::NodeRole::Readonly] {
            let caller = VerifiedCaller::RemoteNode {
                node_id: "untrusted-node".into(),
                role,
                tags: vec![],
                cert_serial: 9,
                key_fp: "fp-non-admin".into(),
            };
            let mut hdrs = axum::http::HeaderMap::new();
            apply_tunnel_ws_identity_headers(&mut hdrs, &caller, true);
            assert!(
                hdrs.get("x-anix-ingress").is_none(),
                "role {role:?} must NEVER receive x-anix-ingress: human"
            );
        }
    }
}
