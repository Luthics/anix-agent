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
use std::sync::{Arc, RwLock, mpsc as std_mpsc};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axum::extract::ws::{Message as AxumWsMsg, WebSocket, WebSocketUpgrade};
use axum::extract::{Query, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use futures_util::{SinkExt, StreamExt};
use hive_auth::{
    CertVerifier, NodeCert, PqServerConfig, RelayChallenge, RelayRegisterProof,
    RelaySealedEnvelope, RelaySessionCache, VerifiedCaller, ct_eq,
};
use hive_router::{Endpoint, MaildirEnvelope, PeerCard};
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc as tokio_mpsc;
use tokio_tungstenite::tungstenite::Message as TungMsg;

use crate::maildir;
use crate::mesh_http::WakeSignal;

/// Directory record describing one node connected to the Relay hub.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RelayPeerInfo {
    pub node_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub advertise_addr: Option<String>,
    #[serde(default)]
    pub direct_reachable: bool,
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
    #[serde(default)]
    pub last_seen_sec: u64,
    /// Optional CA-signed Post-Quantum `NodeCert` (advertises ML-KEM-768 pubkey for blind E2E Relay).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cert: Option<NodeCert>,
}

impl RelayPeerInfo {
    /// Convert this relay-learned peer into a routable `PeerCard`.
    ///
    /// Direct-reachable nodes advertise `hive://<addr>` so Tailscale/LAN traffic flows P2P
    /// (with automatic fallback to `relay://<node_id>` if direct HTTP fails). One-way NAT nodes
    /// advertise `relay://<node_id>` directly.
    pub fn to_peer_card(&self) -> PeerCard {
        let endpoint = if self.direct_reachable
            && let Some(ref addr) = self.advertise_addr
            && !addr.trim().is_empty()
        {
            if addr.contains("://") {
                Endpoint::from(addr.clone())
            } else {
                Endpoint::from(format!("anixh://{addr}"))
            }
        } else {
            Endpoint::from(format!("relay://{}", self.node_id))
        };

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
            endpoint,
            capabilities: caps,
            labels,
            taints: self.taints.clone(),
            is_relay: true,
            cost_tier: if self.direct_reachable { 1 } else { 2 },
            max_concurrency: 16,
            timeout_ms: 60_000,
            enabled: true,
        }
    }
}

/// Wire protocol exchanged over `/v1/relay/ws`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum RelayFrame {
    /// Sent immediately by Relay server on WebSocket connect to prevent `node_id` spoofing.
    Challenge {
        nonce_b64: String,
    },
    /// Authenticated post-quantum node registration proving ML-DSA-65 ownership of `cert.node_id`.
    RegisterAuth {
        proof: Box<RelayRegisterProof>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        advertise_addr: Option<String>,
        #[serde(default)]
        direct_reachable: bool,
        #[serde(default)]
        capabilities: Vec<String>,
        #[serde(default)]
        labels: BTreeMap<String, String>,
        #[serde(default)]
        taints: Vec<String>,
        #[serde(default)]
        os: String,
        #[serde(default)]
        arch: String,
    },
    /// Legacy unauthenticated registration (accepted only when Relay is not enforcing PQ auth).
    Register {
        node_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        advertise_addr: Option<String>,
        #[serde(default)]
        direct_reachable: bool,
        #[serde(default)]
        capabilities: Vec<String>,
        #[serde(default)]
        labels: BTreeMap<String, String>,
        #[serde(default)]
        taints: Vec<String>,
        #[serde(default)]
        os: String,
        #[serde(default)]
        arch: String,
    },
    Directory {
        peers: Vec<RelayPeerInfo>,
    },
    /// Blind E2E-encrypted envelope forwarded opaquely by the Relay VPS (cannot read plaintext!).
    SealedDeliver {
        from_node: String,
        to_node: String,
        sealed: Box<RelaySealedEnvelope>,
    },
    /// Blind E2E-encrypted reply forwarded opaquely by the Relay VPS.
    SealedReply {
        from_node: String,
        to_node: String,
        sealed: Box<RelaySealedEnvelope>,
    },
    Deliver {
        from_node: String,
        to_node: String,
        envelope: Box<MaildirEnvelope>,
    },
    Reply {
        from_node: String,
        to_node: String,
        envelope: Box<MaildirEnvelope>,
    },
    Error {
        message: String,
    },
}

// ─────────────────────────────── Relay Server (DERP Hub) ───────────────────────────────

#[derive(Debug)]
struct ConnectedNode {
    conn_id: u64,
    info: RelayPeerInfo,
    tx: tokio_mpsc::UnboundedSender<RelayFrame>,
}

/// Thread-safe directory & packet forwarder for `anix-agent hive relay`.
#[derive(Debug)]
pub struct RelayHub {
    pub token: Option<String>,
    pub advertise_url: String,
    /// Optional Cluster CA verifier if the Relay is dedicated to a single cluster.
    pub verifier: Option<Arc<CertVerifier>>,
    /// When `true`, reject legacy plaintext `Register` / `Deliver` frames (enforce PQ challenge + E2E).
    pub require_pq_auth: bool,
    next_conn_id: AtomicU64,
    nodes: RwLock<HashMap<String, ConnectedNode>>,
}

impl RelayHub {
    pub fn new(token: Option<String>, advertise_url: String) -> Arc<Self> {
        Arc::new(Self {
            token,
            advertise_url,
            verifier: None,
            require_pq_auth: false,
            next_conn_id: AtomicU64::new(1),
            nodes: RwLock::new(HashMap::new()),
        })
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
            verifier,
            require_pq_auth: true,
            next_conn_id: AtomicU64::new(1),
            nodes: RwLock::new(HashMap::new()),
        })
    }

    pub fn snapshot_peers(&self) -> Vec<RelayPeerInfo> {
        let Ok(guard) = self.nodes.read() else {
            return Vec::new();
        };
        let mut peers: Vec<RelayPeerInfo> = guard.values().map(|n| n.info.clone()).collect();
        peers.sort_by(|a, b| a.node_id.cmp(&b.node_id));
        peers
    }

    fn register_node(
        &self,
        conn_id: u64,
        info: RelayPeerInfo,
        tx: tokio_mpsc::UnboundedSender<RelayFrame>,
    ) {
        let node_id = info.node_id.clone();
        if let Ok(mut guard) = self.nodes.write() {
            guard.insert(node_id, ConnectedNode { conn_id, info, tx });
        }
        self.broadcast_directory();
    }

    fn unregister_conn(&self, node_id: &str, conn_id: u64) {
        let mut removed = false;
        if let Ok(mut guard) = self.nodes.write()
            && guard.get(node_id).is_some_and(|n| n.conn_id == conn_id)
        {
            guard.remove(node_id);
            removed = true;
        }
        if removed {
            self.broadcast_directory();
        }
    }

    fn broadcast_directory(&self) {
        let peers = self.snapshot_peers();
        let frame = RelayFrame::Directory { peers };
        if let Ok(guard) = self.nodes.read() {
            for node in guard.values() {
                let _ = node.tx.send(frame.clone());
            }
        }
    }

    fn forward_to(&self, to_node: &str, frame: RelayFrame) -> Result<(), String> {
        let Ok(guard) = self.nodes.read() else {
            return Err("relay directory lock poisoned".into());
        };
        let Some(target) = guard.get(to_node) else {
            return Err(format!("node `{to_node}` is not connected to relay"));
        };
        target
            .tx
            .send(frame)
            .map_err(|_| format!("node `{to_node}` connection closed"))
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
        .route("/v1/relay/ws", get(relay_ws_handler))
        .with_state(hub)
}

async fn relay_health(State(hub): State<Arc<RelayHub>>) -> Response {
    let count = hub.snapshot_peers().len();
    Json(serde_json::json!({
        "ok": true,
        "role": "hive-relay",
        "connected_nodes": count,
    }))
    .into_response()
}

async fn relay_join_md(State(hub): State<Arc<RelayHub>>) -> Response {
    let token_flag = if hub.token.is_some() {
        " --token <YOUR_HIVE_TOKEN>"
    } else {
        ""
    };
    let body = format!(
        "# Anix Hive Relay\n\n\
         Connect any machine (Mac / Linux / Windows / NAT) into this Hive cluster:\n\n\
         ```bash\n\
         anix-agent hive join {url}{token_flag}\n\
         ```\n\n\
         Connected nodes: {}\n",
        hub.snapshot_peers().len(),
        url = hub.advertise_url,
    );
    (
        [(header::CONTENT_TYPE, "text/markdown; charset=utf-8")],
        body,
    )
        .into_response()
}

async fn relay_peers(
    State(hub): State<Arc<RelayHub>>,
    headers: HeaderMap,
    Query(q): Query<RelayQuery>,
) -> Response {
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
    let conn_id = hub.next_conn_id.fetch_add(1, Ordering::Relaxed);
    let (mut ws_tx, mut ws_rx) = socket.split();
    let (out_tx, mut out_rx) = tokio_mpsc::unbounded_channel::<RelayFrame>();

    let writer = tokio::spawn(async move {
        while let Some(frame) = out_rx.recv().await {
            if let Ok(json) = serde_json::to_string(&frame)
                && ws_tx.send(AxumWsMsg::Text(json.into())).await.is_err()
            {
                break;
            }
        }
    });

    let mut registered_node: Option<String> = None;
    let challenge = RelayChallenge::generate();
    let _ = out_tx.send(RelayFrame::Challenge {
        nonce_b64: challenge.nonce_b64.clone(),
    });

    while let Some(Ok(msg)) = ws_rx.next().await {
        let text = match msg {
            AxumWsMsg::Text(t) => t.to_string(),
            AxumWsMsg::Close(_) => break,
            _ => continue,
        };
        let Ok(frame) = serde_json::from_str::<RelayFrame>(&text) else {
            let _ = out_tx.send(RelayFrame::Error {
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
            } => match proof.verify(&challenge.nonce_b64, hub.verifier.as_deref()) {
                Ok(verified_node_id) => {
                    registered_node = Some(verified_node_id.clone());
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
                        cert: Some(proof.cert),
                    };
                    hub.register_node(conn_id, info, out_tx.clone());
                }
                Err(err) => {
                    let _ = out_tx.send(RelayFrame::Error {
                        message: format!("relay ML-DSA-65 auth failed: {err}"),
                    });
                    break;
                }
            },
            RelayFrame::Register {
                node_id,
                advertise_addr,
                direct_reachable,
                capabilities,
                labels,
                taints,
                os,
                arch,
            } => {
                if hub.require_pq_auth {
                    let _ = out_tx.send(RelayFrame::Error {
                        message: "relay requires RegisterAuth (ML-DSA-65 challenge-response)"
                            .into(),
                    });
                    continue;
                }
                if node_id.trim().is_empty() {
                    continue;
                }
                registered_node = Some(node_id.clone());
                let info = RelayPeerInfo {
                    node_id,
                    advertise_addr,
                    direct_reachable,
                    capabilities,
                    labels,
                    taints,
                    os,
                    arch,
                    last_seen_sec: now_unix_sec(),
                    cert: None,
                };
                hub.register_node(conn_id, info, out_tx.clone());
            }
            RelayFrame::SealedDeliver {
                from_node,
                to_node,
                sealed,
            } => {
                let Some(ref authed_from) = registered_node else {
                    let _ = out_tx.send(RelayFrame::Error {
                        message: "must complete RegisterAuth before sending frames".into(),
                    });
                    continue;
                };
                let _ = from_node;
                // Relay is 100% blind: forwards opaque ciphertext while enforcing verified `from_node`.
                if let Err(err) = hub.forward_to(
                    &to_node,
                    RelayFrame::SealedDeliver {
                        from_node: authed_from.clone(),
                        to_node: to_node.clone(),
                        sealed,
                    },
                ) {
                    let _ = out_tx.send(RelayFrame::Error { message: err });
                }
            }
            RelayFrame::SealedReply {
                from_node,
                to_node,
                sealed,
            } => {
                let Some(ref authed_from) = registered_node else {
                    let _ = out_tx.send(RelayFrame::Error {
                        message: "must complete RegisterAuth before sending frames".into(),
                    });
                    continue;
                };
                let _ = from_node;
                if let Err(err) = hub.forward_to(
                    &to_node,
                    RelayFrame::SealedReply {
                        from_node: authed_from.clone(),
                        to_node: to_node.clone(),
                        sealed,
                    },
                ) {
                    let _ = out_tx.send(RelayFrame::Error { message: err });
                }
            }
            RelayFrame::Deliver {
                from_node,
                to_node,
                envelope,
            } => {
                if hub.require_pq_auth {
                    let _ = out_tx.send(RelayFrame::Error {
                        message: "relay requires E2E SealedDeliver frames".into(),
                    });
                    continue;
                }
                let effective_from = registered_node.clone().unwrap_or(from_node);
                if let Err(err) = hub.forward_to(
                    &to_node,
                    RelayFrame::Deliver {
                        from_node: effective_from,
                        to_node: to_node.clone(),
                        envelope,
                    },
                ) {
                    let _ = out_tx.send(RelayFrame::Error { message: err });
                }
            }
            RelayFrame::Reply {
                from_node,
                to_node,
                envelope,
            } => {
                if hub.require_pq_auth {
                    let _ = out_tx.send(RelayFrame::Error {
                        message: "relay requires E2E SealedReply frames".into(),
                    });
                    continue;
                }
                let effective_from = registered_node.clone().unwrap_or(from_node);
                if let Err(err) = hub.forward_to(
                    &to_node,
                    RelayFrame::Reply {
                        from_node: effective_from,
                        to_node: to_node.clone(),
                        envelope,
                    },
                ) {
                    let _ = out_tx.send(RelayFrame::Error { message: err });
                }
            }
            RelayFrame::Challenge { .. }
            | RelayFrame::Directory { .. }
            | RelayFrame::Error { .. } => {}
        }
    }

    if let Some(ref node_id) = registered_node {
        hub.unregister_conn(node_id, conn_id);
    }
    writer.abort();
}

/// Run a standalone `anix-agent hive relay` TCP server until `SIGINT`/`SIGTERM`.
pub fn run_relay_server(
    bind: SocketAddr,
    advertise: Option<String>,
    token: Option<String>,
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
        let hub = RelayHub::new(token.clone(), advertise_url.clone());
        let app = build_relay_router(hub);

        eprintln!("◈ anix-agent hive relay v{}", env!("CARGO_PKG_VERSION"));
        eprintln!("  listen:    {local_addr}");
        eprintln!("  advertise: {advertise_url}");
        eprintln!(
            "  join:      anix-agent hive join {advertise_url}{}",
            if token.is_some() {
                " --token <SECRET>"
            } else {
                ""
            }
        );
        eprintln!("  press Ctrl+C to stop");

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
#[derive(Debug, Clone)]
pub struct RelaySelfInfo {
    pub node_id: String,
    pub advertise_addr: Option<String>,
    pub direct_reachable: bool,
    pub capabilities: Vec<String>,
    pub labels: BTreeMap<String, String>,
    pub taints: Vec<String>,
}

/// Cloneable handle used by `HiveGateway` & `TransportDispatcher` to tunnel frames via Relay.
#[derive(Debug, Clone)]
pub struct RelayClientHandle {
    relay_url: String,
    node_id: String,
    out_tx: tokio_mpsc::UnboundedSender<RelayFrame>,
    self_info: Arc<RwLock<RelaySelfInfo>>,
    connected: Arc<AtomicBool>,
    shutdown: Arc<AtomicBool>,
    pq_config: Option<Arc<PqServerConfig>>,
    peer_certs: Arc<RwLock<HashMap<String, NodeCert>>>,
    e2e_cache: Arc<RelaySessionCache>,
    last_challenge: Arc<RwLock<Option<String>>>,
}

impl RelayClientHandle {
    pub fn relay_url(&self) -> &str {
        &self.relay_url
    }

    pub fn is_connected(&self) -> bool {
        self.connected.load(Ordering::Acquire)
    }

    pub fn clear_e2e_sessions(&self) {
        self.e2e_cache.clear();
    }

    pub fn update_self(&self, info: RelaySelfInfo) {
        let frame = build_register_frame(
            &info,
            self.pq_config.as_deref(),
            self.last_challenge
                .read()
                .ok()
                .and_then(|g| g.clone())
                .as_deref(),
        );
        if let Ok(mut slot) = self.self_info.write() {
            *slot = info;
        }
        if let Some(f) = frame {
            let _ = self.out_tx.send(f);
        }
    }

    pub fn deliver(&self, to_node: &str, envelope: MaildirEnvelope) -> Result<(), String> {
        if !self.is_connected() {
            return Err(format!(
                "relay `{}` is currently disconnected",
                self.relay_url
            ));
        }
        if let Some(ref pq) = self.pq_config {
            let peer_cert = self
                .peer_certs
                .read()
                .ok()
                .and_then(|g| g.get(to_node).cloned())
                .ok_or_else(|| {
                    format!(
                        "cannot E2E-encrypt relay message to `{to_node}`: peer certificate not in relay directory"
                    )
                })?;
            let plain = serde_json::to_vec(&envelope)
                .map_err(|e| format!("encode envelope for relay E2E: {e}"))?;
            let sealed = self
                .e2e_cache
                .seal_for(&pq.identity, &pq.cert, &peer_cert, &pq.verifier, &plain)
                .map_err(|e| format!("relay E2E seal failed for `{to_node}`: {e}"))?;
            return self
                .out_tx
                .send(RelayFrame::SealedDeliver {
                    from_node: self.node_id.clone(),
                    to_node: to_node.to_owned(),
                    sealed: Box::new(sealed),
                })
                .map_err(|_| "relay client outbound channel closed".to_owned());
        }
        self.out_tx
            .send(RelayFrame::Deliver {
                from_node: self.node_id.clone(),
                to_node: to_node.to_owned(),
                envelope: Box::new(envelope),
            })
            .map_err(|_| "relay client outbound channel closed".to_owned())
    }

    pub fn reply(&self, to_node: &str, envelope: MaildirEnvelope) -> Result<(), String> {
        if !self.is_connected() {
            return Err(format!(
                "relay `{}` is currently disconnected",
                self.relay_url
            ));
        }
        if let Some(ref pq) = self.pq_config {
            let peer_cert = self
                .peer_certs
                .read()
                .ok()
                .and_then(|g| g.get(to_node).cloned())
                .ok_or_else(|| {
                    format!(
                        "cannot E2E-encrypt relay reply to `{to_node}`: peer certificate not in relay directory"
                    )
                })?;
            let plain = serde_json::to_vec(&envelope)
                .map_err(|e| format!("encode reply for relay E2E: {e}"))?;
            let sealed = self
                .e2e_cache
                .seal_for(&pq.identity, &pq.cert, &peer_cert, &pq.verifier, &plain)
                .map_err(|e| format!("relay E2E reply seal failed for `{to_node}`: {e}"))?;
            return self
                .out_tx
                .send(RelayFrame::SealedReply {
                    from_node: self.node_id.clone(),
                    to_node: to_node.to_owned(),
                    sealed: Box::new(sealed),
                })
                .map_err(|_| "relay client outbound channel closed".to_owned());
        }
        self.out_tx
            .send(RelayFrame::Reply {
                from_node: self.node_id.clone(),
                to_node: to_node.to_owned(),
                envelope: Box::new(envelope),
            })
            .map_err(|_| "relay client outbound channel closed".to_owned())
    }

    pub fn shutdown(&self) {
        self.shutdown.store(true, Ordering::Release);
    }
}

fn build_register_frame(
    info: &RelaySelfInfo,
    pq_config: Option<&PqServerConfig>,
    challenge_nonce: Option<&str>,
) -> Option<RelayFrame> {
    if let Some(pq) = pq_config {
        let nonce = challenge_nonce?;
        let proof = RelayRegisterProof::create(&pq.identity, &pq.cert, nonce);
        return Some(RelayFrame::RegisterAuth {
            proof: Box::new(proof),
            advertise_addr: info.advertise_addr.clone(),
            direct_reachable: info.direct_reachable,
            capabilities: info.capabilities.clone(),
            labels: info.labels.clone(),
            taints: info.taints.clone(),
            os: std::env::consts::OS.to_string(),
            arch: std::env::consts::ARCH.to_string(),
        });
    }
    Some(RelayFrame::Register {
        node_id: info.node_id.clone(),
        advertise_addr: info.advertise_addr.clone(),
        direct_reachable: info.direct_reachable,
        capabilities: info.capabilities.clone(),
        labels: info.labels.clone(),
        taints: info.taints.clone(),
        os: std::env::consts::OS.to_string(),
        arch: std::env::consts::ARCH.to_string(),
    })
}

/// Convert `http(s)://host:port` / `ws(s)://host:port` / `host:port` into a Relay WS URI.
pub fn relay_ws_uri(raw: &str, token: Option<&str>) -> String {
    let trimmed = raw.trim().trim_end_matches('/');
    let base = if let Some(rest) = trimmed.strip_prefix("https://") {
        format!("wss://{rest}")
    } else if let Some(rest) = trimmed.strip_prefix("http://") {
        format!("ws://{rest}")
    } else if trimmed.starts_with("ws://") || trimmed.starts_with("wss://") {
        trimmed.to_owned()
    } else if let Some(rest) = trimmed
        .strip_prefix("anixh://")
        .or_else(|| trimmed.strip_prefix("hive://"))
    {
        format!("ws://{rest}")
    } else {
        format!("ws://{trimmed}")
    };
    let endpoint = if base.ends_with("/v1/relay/ws") {
        base
    } else {
        format!("{base}/v1/relay/ws")
    };
    match token.filter(|t| !t.is_empty()) {
        Some(tok) if endpoint.contains('?') => format!("{endpoint}&token={tok}"),
        Some(tok) => format!("{endpoint}?token={tok}"),
        None => endpoint,
    }
}

/// Start an auto-reconnecting outbound WebSocket Relay client in a background thread.
#[allow(clippy::too_many_arguments)]
pub fn start_relay_client(
    relay_url: String,
    token: Option<String>,
    initial_self: RelaySelfInfo,
    inbox_dir: PathBuf,
    reply_inbox_dir: PathBuf,
    wakeup: Arc<WakeSignal>,
    directory_tx: std_mpsc::Sender<Vec<RelayPeerInfo>>,
) -> RelayClientHandle {
    start_relay_client_pq(
        relay_url,
        token,
        None,
        initial_self,
        inbox_dir,
        reply_inbox_dir,
        wakeup,
        directory_tx,
        None,
    )
}

/// Start a PQ-authenticated, blind-E2E outbound WebSocket Relay client in a background thread.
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
) -> RelayClientHandle {
    let node_id = initial_self.node_id.clone();
    let self_info = Arc::new(RwLock::new(initial_self));
    let connected = Arc::new(AtomicBool::new(false));
    let shutdown = Arc::new(AtomicBool::new(false));
    let peer_certs: Arc<RwLock<HashMap<String, NodeCert>>> = Arc::new(RwLock::new(HashMap::new()));
    let e2e_cache = Arc::new(RelaySessionCache::new());
    let last_challenge: Arc<RwLock<Option<String>>> = Arc::new(RwLock::new(None));
    let (out_tx, mut out_rx) = tokio_mpsc::unbounded_channel::<RelayFrame>();

    let handle = RelayClientHandle {
        relay_url: relay_url.clone(),
        node_id: node_id.clone(),
        out_tx: out_tx.clone(),
        self_info: Arc::clone(&self_info),
        connected: Arc::clone(&connected),
        shutdown: Arc::clone(&shutdown),
        pq_config: pq_config.clone(),
        peer_certs: Arc::clone(&peer_certs),
        e2e_cache: Arc::clone(&e2e_cache),
        last_challenge: Arc::clone(&last_challenge),
    };

    let ws_uri = relay_ws_uri(&relay_url, token.as_deref());
    let _ = thread::Builder::new()
        .name(format!("anix-hive-relay-{node_id}"))
        .spawn(move || {
            let Ok(rt) = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            else {
                return;
            };
            rt.block_on(async move {
                let mut backoff = Duration::from_secs(1);
                while !shutdown.load(Ordering::Acquire) {
                    match tokio_tungstenite::connect_async(&ws_uri).await {
                        Ok((ws_stream, _)) => {
                            backoff = Duration::from_secs(1);
                            if let Ok(mut ch) = last_challenge.write() {
                                *ch = None;
                            }
                            connected.store(true, Ordering::Release);
                            let (mut tx, mut rx) = ws_stream.split();

                            // In legacy non-PQ mode, register immediately. In PQ mode, wait for `Challenge`
                            // frame so we sign the server's random nonce with ML-DSA-65.
                            if pq_config.is_none()
                                && let Ok(info) = self_info.read().map(|g| g.clone())
                                && let Some(reg) = build_register_frame(&info, None, None)
                                && let Ok(s) = serde_json::to_string(&reg)
                            {
                                let _ = tx.send(TungMsg::Text(s.into())).await;
                            }

                            let mut heartbeat = tokio::time::interval(Duration::from_secs(25));
                            heartbeat.tick().await; // consume immediate tick

                            loop {
                                if shutdown.load(Ordering::Acquire) {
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
                                        let ch = last_challenge.read().ok().and_then(|g| g.clone());
                                        if let Ok(info) = self_info.read().map(|g| g.clone())
                                            && let Some(reg) = build_register_frame(
                                                &info,
                                                pq_config.as_deref(),
                                                ch.as_deref(),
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
                                            TungMsg::Close(_) => break,
                                            _ => continue,
                                        };
                                        let Ok(frame) = serde_json::from_str::<RelayFrame>(&text) else {
                                            continue;
                                        };
                                        match frame {
                                            RelayFrame::Challenge { nonce_b64 } => {
                                                if let Ok(mut ch) = last_challenge.write() {
                                                    *ch = Some(nonce_b64.clone());
                                                }
                                                if let Ok(info) = self_info.read().map(|g| g.clone())
                                                    && let Some(reg) = build_register_frame(
                                                        &info,
                                                        pq_config.as_deref(),
                                                        Some(&nonce_b64),
                                                    )
                                                    && let Ok(s) = serde_json::to_string(&reg)
                                                {
                                                    let _ = tx.send(TungMsg::Text(s.into())).await;
                                                }
                                            }
                                            RelayFrame::Directory { peers } => {
                                                if let Ok(mut map) = peer_certs.write() {
                                                    map.clear();
                                                    for p in &peers {
                                                        if let Some(ref c) = p.cert {
                                                            map.insert(p.node_id.clone(), c.clone());
                                                        }
                                                    }
                                                }
                                                let _ = directory_tx.send(peers);
                                                wakeup.notify();
                                            }
                                            RelayFrame::SealedDeliver { from_node, sealed, .. } => {
                                                let Some(ref pq) = pq_config else { continue };
                                                let Ok((plain, caller)) = e2e_cache.open_from(
                                                    &pq.identity,
                                                    &node_id,
                                                    &from_node,
                                                    &sealed,
                                                    &pq.verifier,
                                                ) else {
                                                    continue;
                                                };
                                                let Ok(mut envelope) = serde_json::from_slice::<MaildirEnvelope>(&plain) else {
                                                    continue;
                                                };
                                                envelope.headers.reply_to = Some(format!("relay-reply://{from_node}"));
                                                if let Some(ref rtx) = remote_envelope_tx {
                                                    let _ = rtx.send((caller, envelope));
                                                } else {
                                                    let _ = maildir::deliver_maildir(&inbox_dir, &envelope);
                                                }
                                                wakeup.notify();
                                            }
                                            RelayFrame::SealedReply { from_node, sealed, .. } => {
                                                let Some(ref pq) = pq_config else { continue };
                                                let Ok((plain, _caller)) = e2e_cache.open_from(
                                                    &pq.identity,
                                                    &node_id,
                                                    &from_node,
                                                    &sealed,
                                                    &pq.verifier,
                                                ) else {
                                                    continue;
                                                };
                                                if let Ok(envelope) = serde_json::from_slice::<MaildirEnvelope>(&plain) {
                                                    let _ = maildir::deliver_maildir(&reply_inbox_dir, &envelope);
                                                    wakeup.notify();
                                                }
                                            }
                                            RelayFrame::Deliver { from_node, mut envelope, .. } => {
                                                if pq_config.is_some() {
                                                    // Reject unencrypted Relay payloads when PQ identity is active!
                                                    continue;
                                                }
                                                envelope.headers.reply_to = Some(format!("relay-reply://{from_node}"));
                                                let _ = maildir::deliver_maildir(&inbox_dir, &envelope);
                                                wakeup.notify();
                                            }
                                            RelayFrame::Reply { envelope, .. } => {
                                                if pq_config.is_some() {
                                                    continue;
                                                }
                                                let _ = maildir::deliver_maildir(&reply_inbox_dir, &envelope);
                                                wakeup.notify();
                                            }
                                            RelayFrame::Register { .. }
                                            | RelayFrame::RegisterAuth { .. }
                                            | RelayFrame::Error { .. } => {}
                                        }
                                    }
                                }
                            }
                            connected.store(false, Ordering::Release);
                        }
                        Err(_) => {
                            connected.store(false, Ordering::Release);
                        }
                    }

                    if shutdown.load(Ordering::Acquire) {
                        break;
                    }
                    tokio::time::sleep(backoff).await;
                    backoff = (backoff * 2).min(Duration::from_secs(15));
                }
            });
        });

    handle
}

fn now_unix_sec() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}
