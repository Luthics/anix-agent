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
use std::net::SocketAddr;
use std::path::PathBuf;
#[cfg(unix)]
use std::sync::atomic::{AtomicI32, Ordering};
use std::sync::{Arc, Condvar, Mutex, RwLock, mpsc};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use axum::Router;
use axum::body::{Body, Bytes};
use axum::extract::ws::{Message as AxumWsMsg, WebSocket, WebSocketUpgrade};
use axum::extract::{DefaultBodyLimit, Extension, Path as AxumPath, Request, State};
use axum::http::{HeaderMap, HeaderName, HeaderValue, StatusCode, Uri, header};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::{any, delete, get, post};
use futures_util::stream;
use hive_auth::{
    APQT_PREFACE, AclEngine, AclRule, Action, AdminAuthority, EnrollRequest, IdentityStore,
    NodeTarget, PqClientPool, PqServerConfig, SignedCrl, SignedPolicy, SignedTrustRing,
    VerifiedCaller, accept_pq_async,
};
use hive_router::{Endpoint, MaildirEnvelope, PeerCard};
use serde::{Deserialize, Serialize};
use tokio::sync::{broadcast, oneshot};

use crate::maildir;
use crate::notifications::NotificationStore;
use crate::relay::{RelayClientHandle, RelayEndpointStatus};

/// Transport security classification attached to every HTTP request by the listener.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MeshTransportKind {
    /// Arrived over an `APQT/1` post-quantum mutual-auth encrypted stream.
    PqEncrypted,
    /// Arrived over plaintext TCP from loopback (`127.0.0.1` / `::1`).
    PlaintextLoopback,
    /// Arrived over plaintext TCP from a non-loopback network peer.
    PlaintextNetwork,
    /// Arrived over local IPC (`host.web.sock`).
    LocalIpc,
}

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
    pub extra_relays: Vec<String>,
    pub direct_reachable: bool,
    pub labels: BTreeMap<String, String>,
    pub taints: Vec<String>,
    pub identity_dir: Option<PathBuf>,
    pub acl_rules: Vec<AclRule>,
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
    /// Replace locally provided dynamic capabilities & labels (e.g. from permitted healthy POSIX plugins).
    UpdateDynamicProvides {
        capabilities: Vec<String>,
        labels: BTreeMap<String, String>,
    },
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
    /// Optional non-loopback cluster Relay Hub URL propagated via authenticated gossip so
    /// P2P peers without an explicit `relay` setting automatically join the cluster Relay.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub relay_url: Option<String>,
    /// Full Tailscale-style cluster RelayMap (all non-loopback Relay Hub URLs known to this node)
    /// propagated via authenticated gossip for zero-config multi-Relay discovery & failover.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub known_relays: Vec<String>,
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
        let node_lower = self.node_id.to_ascii_lowercase();
        for builtin in [
            format!("ping.{node_lower}"),
            format!("exec.{node_lower}"),
            format!("notify.{node_lower}"),
        ] {
            if !caps.iter().any(|c| c.eq_ignore_ascii_case(&builtin)) {
                caps.push(builtin);
            }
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
            // Ordinary discovered mesh peers are NOT transit relays; multi-hop transit is
            // opt-in only for explicitly configured gateway relays because Blind-E2E `anixr://`
            // Relay handles NAT traversal without breaking per-peer PQ ACL attribution.
            is_relay: false,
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
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub relays: Vec<RelayEndpointStatus>,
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
    /// Post-quantum node identity + cert + TrustRing/CRL-aware verifier (when enrolled).
    pq_config: RwLock<Option<Arc<PqServerConfig>>>,
    /// Peer-equal AdminAuthority handle (present on EVERY active `role = admin` node in TrustRing).
    admin_authority: RwLock<Option<Arc<Mutex<AdminAuthority>>>>,
    /// Identity store used to persist TrustRing, ticket burns, CRL, and ACL policy updates.
    identity_store: RwLock<Option<IdentityStore>>,
    /// P1 #4b Default-Deny Capability ACL engine (cluster `SignedPolicy` + local `hive.toml` rules).
    acl: RwLock<AclEngine>,
    /// Local host `hive.toml` `[[acl]]` rules merged with cluster `SignedPolicy` rules.
    local_acl_rules: RwLock<Vec<AclRule>>,
    /// Passive human-controlled notification inbox (`cap://notify`).
    notifications: Arc<NotificationStore>,
    /// Keep-alive `APQT/1` HTTP/1.1 connection pool for outbound P2P requests.
    pq_pool: Arc<PqClientPool>,
    /// Dedicated channel carrying network-received envelopes with cryptographically verified `VerifiedCaller`.
    remote_envelope_tx: RwLock<Option<mpsc::Sender<(VerifiedCaller, MaildirEnvelope)>>>,
    /// Optional active outbound Relay client handle (enables blind-E2E workbench tunnels through Relay).
    relay_client: RwLock<Option<RelayClientHandle>>,
    /// Monotonic counter bumped whenever the active PQ cluster/verifier identity changes so
    /// established inbound `APQT/1` streams drop immediately instead of keeping a stale verifier.
    pq_epoch_tx: tokio::sync::watch::Sender<u64>,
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
        let node_lower = node_id.to_ascii_lowercase();
        let initial_ann = PeerAnnouncement {
            node_id: node_id.clone(),
            advertise: advertise.clone(),
            revision: 1,
            capabilities: vec![
                format!("ping.{node_lower}"),
                format!("exec.{node_lower}"),
                format!("notify.{node_lower}"),
            ],
            labels: BTreeMap::new(),
            taints: Vec::new(),
            os: std::env::consts::OS.to_string(),
            arch: std::env::consts::ARCH.to_string(),
            known_peers: Vec::new(),
            relay_url: None,
            known_relays: Vec::new(),
        };

        let initial_topology = TopologySnapshot {
            ok: true,
            node_id: node_id.clone(),
            advertise: advertise.clone(),
            listen: None,
            seeds: Vec::new(),
            relay_url: None,
            relays: Vec::new(),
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

        let notif_path = inbox_dir
            .parent()
            .unwrap_or(inbox_dir.as_path())
            .join("notifications.json");
        let (sse_tx, _) = broadcast::channel(64);
        let (pq_epoch_tx, _) = tokio::sync::watch::channel(0u64);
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
            pq_config: RwLock::new(None),
            admin_authority: RwLock::new(None),
            identity_store: RwLock::new(None),
            acl: RwLock::new(AclEngine::default()),
            local_acl_rules: RwLock::new(Vec::new()),
            notifications: Arc::new(NotificationStore::open(Some(notif_path))),
            pq_pool: Arc::new(PqClientPool::new()),
            remote_envelope_tx: RwLock::new(None),
            relay_client: RwLock::new(None),
            pq_epoch_tx,
        })
    }

    pub fn set_pq_auth(
        &self,
        pq_config: Option<Arc<PqServerConfig>>,
        admin_authority: Option<Arc<Mutex<AdminAuthority>>>,
        identity_store: Option<IdentityStore>,
    ) {
        let mut identity_changed = false;
        if let Ok(mut g) = self.pq_config.write() {
            let old_key = g.as_ref().map(|c| {
                (
                    c.cert.payload.cluster_fp.clone(),
                    c.cert.payload.serial,
                    c.cert.payload.node_id.clone(),
                )
            });
            let new_key = pq_config.as_ref().map(|c| {
                (
                    c.cert.payload.cluster_fp.clone(),
                    c.cert.payload.serial,
                    c.cert.payload.node_id.clone(),
                )
            });
            identity_changed = old_key != new_key;
            *g = pq_config;
        }
        if let Ok(mut g) = self.admin_authority.write() {
            *g = admin_authority;
        }
        if let Ok(mut g) = self.identity_store.write() {
            *g = identity_store;
        }
        self.pq_pool.clear();
        if identity_changed {
            self.pq_epoch_tx.send_modify(|v| *v = v.wrapping_add(1));
        }
        self.refresh_effective_acl();
    }

    pub(crate) fn subscribe_pq_epoch(&self) -> tokio::sync::watch::Receiver<u64> {
        self.pq_epoch_tx.subscribe()
    }

    pub fn pq_config(&self) -> Option<Arc<PqServerConfig>> {
        self.pq_config.read().ok().and_then(|g| g.clone())
    }

    pub(crate) fn caller_revoked(&self, caller: &VerifiedCaller) -> bool {
        !caller.is_local()
            && self
                .pq_config()
                .is_none_or(|pq| pq.verifier.caller_revoked(caller))
    }

    pub fn admin_authority(&self) -> Option<Arc<Mutex<AdminAuthority>>> {
        self.admin_authority.read().ok().and_then(|g| g.clone())
    }

    /// Proactively push governance updates (`TrustRing`, `SignedCrl`, `SignedPolicy`) to all online
    /// direct P2P peers (`APQT/1`) and Relay peers (Blind-E2E `SealedTunnel`).
    pub fn broadcast_governance_update(
        &self,
        ring_updates: Vec<SignedTrustRing>,
        crl: Option<SignedCrl>,
        policy: Option<SignedPolicy>,
    ) {
        let Some(pq_cfg) = self.pq_config() else {
            return;
        };
        if let Some(relay) = self.relay_client() {
            relay.broadcast_trust_sync(&ring_updates, crl.as_ref(), policy.as_ref());
        }
        let topo = self.topology_snapshot();
        let pq_pool = self.pq_pool();
        let endpoints: Vec<String> = topo
            .peers
            .into_iter()
            .filter(|p| p.endpoint.starts_with("anixh://"))
            .map(|p| p.endpoint)
            .collect();
        if endpoints.is_empty() {
            return;
        }
        thread::spawn(move || {
            for ep in endpoints {
                if !ring_updates.is_empty() {
                    let _ = push_trust_to_peer(&ep, &pq_cfg, Some(&pq_pool), &ring_updates);
                }
                if let Some(ref c) = crl {
                    let _ = push_crl_to_peer(&ep, &pq_cfg, Some(&pq_pool), c);
                }
                if let Some(ref p) = policy {
                    let _ = push_policy_to_peer(&ep, &pq_cfg, Some(&pq_pool), p);
                }
            }
        });
    }

    pub fn identity_store(&self) -> Option<IdentityStore> {
        self.identity_store.read().ok().and_then(|g| g.clone())
    }

    pub fn pq_pool(&self) -> Arc<PqClientPool> {
        Arc::clone(&self.pq_pool)
    }

    pub fn set_acl_rules(&self, rules: Vec<AclRule>) {
        if let Ok(mut g) = self.local_acl_rules.write() {
            *g = rules;
        }
        self.refresh_effective_acl();
    }

    /// Recompute effective ACL rules by merging Cluster CA `SignedPolicy` rules with local `hive.toml` rules.
    pub fn refresh_effective_acl(&self) {
        let mut combined = Vec::new();
        if let Some(pq) = self.pq_config()
            && let Some(pol) = pq.verifier.current_policy()
        {
            combined.extend(pol.payload.rules);
        }
        if let Ok(local) = self.local_acl_rules.read() {
            combined.extend(local.iter().cloned());
        }
        if let Ok(mut g) = self.acl.write() {
            *g = AclEngine::new(combined);
        }
    }

    pub fn acl_engine(&self) -> AclEngine {
        self.acl.read().map(|g| g.clone()).unwrap_or_default()
    }

    /// Descriptor of THIS host node derived from its enrolled `NodeCert` (used for `[[acl]]` `dst` matching).
    pub fn local_node_target(&self) -> Option<NodeTarget> {
        let pq = self.pq_config()?;
        Some(NodeTarget {
            node_id: pq.cert.payload.node_id.clone(),
            role: pq.cert.payload.role,
            tags: pq.cert.payload.tags.clone(),
        })
    }

    pub fn notifications(&self) -> Arc<NotificationStore> {
        Arc::clone(&self.notifications)
    }

    pub fn broadcast_sse_json(&self, json: String) {
        let _ = self.sse_tx.send(json);
    }

    pub fn set_remote_envelope_tx(&self, tx: mpsc::Sender<(VerifiedCaller, MaildirEnvelope)>) {
        if let Ok(mut g) = self.remote_envelope_tx.write() {
            *g = Some(tx);
        }
    }

    pub fn send_remote_envelope_verified(
        &self,
        caller: VerifiedCaller,
        env: MaildirEnvelope,
    ) -> Result<(), Box<MaildirEnvelope>> {
        if let Ok(guard) = self.remote_envelope_tx.read()
            && let Some(ref tx) = *guard
            && tx.send((caller, env.clone())).is_ok()
        {
            self.wakeup.notify();
            return Ok(());
        }
        Err(Box::new(env))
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

    pub fn set_relay_client(&self, handle: Option<RelayClientHandle>) {
        if let Ok(mut slot) = self.relay_client.write() {
            *slot = handle;
        }
    }

    pub fn relay_client(&self) -> Option<RelayClientHandle> {
        self.relay_client.read().ok().and_then(|g| g.clone())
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

    /// Replace dynamic capabilities & labels contributed by local permitted healthy plugins.
    pub fn update_dynamic_provides(
        &self,
        capabilities: Vec<String>,
        labels: BTreeMap<String, String>,
    ) {
        let _ = self
            .local_peer_tx
            .send(LocalPeerCmd::UpdateDynamicProvides {
                capabilities,
                labels,
            });
        self.wakeup.notify();
    }

    #[allow(clippy::too_many_arguments)]
    pub fn update_capabilities(
        &self,
        revision: u64,
        advertise: String,
        capabilities: Vec<String>,
        labels: BTreeMap<String, String>,
        taints: Vec<String>,
        known_peers: Vec<KnownPeerHint>,
        relay_url: Option<String>,
        known_relays: Vec<String>,
    ) {
        if let Ok(mut ann) = self.self_announcement.write() {
            ann.revision = revision;
            ann.advertise = advertise;
            ann.capabilities = capabilities;
            ann.labels = labels;
            ann.taints = taints;
            ann.known_peers = known_peers;
            ann.relay_url = relay_url;
            ann.known_relays = known_relays;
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
                    relays: Vec::new(),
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
        .route("/v1/enroll", post(handle_enroll))
        .route("/v1/trust", get(handle_get_trust).post(handle_post_trust))
        .route("/v1/crl", get(handle_get_crl).post(handle_post_crl))
        .route(
            "/v1/policy",
            get(handle_get_policy).post(handle_post_policy),
        )
        .route("/v1/events", get(handle_events))
        .route("/v1/topology", get(handle_topology))
        .route("/v1/peers", get(handle_peers))
        .route("/v1/gossip", post(handle_gossip))
        .route("/v1/register", post(handle_register_peer))
        .route("/v1/register/{id}", delete(handle_unregister_peer))
        .route("/v1/envelope", post(handle_envelope))
        .route("/v1/reply", post(handle_reply))
        .route("/v1/workbench/ws", get(handle_workbench_ws))
        .route(
            "/v1/workbench/ws/plugins/{id}/service",
            get(handle_workbench_plugin_ws_root),
        )
        .route(
            "/v1/workbench/ws/plugins/{id}/service/{*path}",
            get(handle_workbench_plugin_ws),
        )
        .route("/v1/workbench/{*rest}", any(handle_workbench_http))
        .layer(DefaultBodyLimit::max(MAX_HTTP_BODY_BYTES))
        .with_state(state)
}

fn json_err(status: StatusCode, msg: &str) -> Response {
    let body = serde_json::json!({ "ok": false, "error": msg });
    (
        status,
        [(header::CONTENT_TYPE, "application/json")],
        serde_json::to_vec(&body).unwrap_or_default(),
    )
        .into_response()
}

/// Authenticate the caller and evaluate the P1 #4b Default-Deny ACL engine for `action`.
fn authenticate_and_authorize(
    caller_ext: Option<&VerifiedCaller>,
    transport_ext: Option<MeshTransportKind>,
    _headers: &HeaderMap,
    _query: Option<&str>,
    state: &MeshSharedState,
    action: &Action,
) -> Result<VerifiedCaller, Response> {
    let transport = transport_ext.unwrap_or(MeshTransportKind::PlaintextNetwork);

    // 1. Cryptographically verified caller from `APQT/1` mutual-auth handshake (or explicit LocalIpc).
    // Plaintext network connections and missing transport metadata are NEVER accepted.
    let caller = if let Some(c) = caller_ext {
        c.clone()
    } else if transport == MeshTransportKind::LocalIpc {
        // Local IPC (`host.web.sock`) without network listener wrapper.
        VerifiedCaller::LocalAdmin
    } else {
        return Err(json_err(
            StatusCode::UPGRADE_REQUIRED,
            "APQT/1 post-quantum mutual-auth transport required (use `anix-agent hive join <ticket>`)",
        ));
    };

    // Hyper may have already buffered the next request on a keep-alive stream.
    if state.caller_revoked(&caller) {
        return Err(json_err(StatusCode::FORBIDDEN, "peer revoked"));
    }

    // 2. Evaluate P1 #4b ACL engine (includes hard lockouts for `MeshRegisterLocal` & `InternalAdmin`).
    let target = state.local_node_target();
    let decision = state
        .acl_engine()
        .check_for_target(&caller, target.as_ref(), action);
    if !decision.allowed {
        return Err(json_err(StatusCode::FORBIDDEN, &decision.reason));
    }
    Ok(caller)
}

async fn handle_enroll(State(state): State<Arc<MeshSharedState>>, body: Bytes) -> Response {
    let Some(auth_arc) = state.admin_authority() else {
        return json_err(
            StatusCode::NOT_FOUND,
            "this node is not an active cluster admin (run `anix-agent hive auth invite` on any admin node)",
        );
    };
    let req: EnrollRequest = match serde_json::from_slice(&body) {
        Ok(r) => r,
        Err(err) => {
            return json_err(
                StatusCode::BAD_REQUEST,
                &format!("malformed EnrollRequest JSON: {err}"),
            );
        }
    };
    let res = {
        let Ok(mut auth) = auth_arc.lock() else {
            return json_err(StatusCode::INTERNAL_SERVER_ERROR, "admin lock poisoned");
        };
        let out = auth.process_enroll_request(&req);
        if out.is_ok()
            && let Some(store) = state.identity_store()
        {
            let _ = store.save_admin_authority(&auth);
        }
        out
    };
    match res {
        Ok(outcome) => {
            if let Some(new_ring) = outcome.new_ring {
                state.broadcast_governance_update(vec![new_ring], None, None);
            }
            (
                StatusCode::OK,
                [(header::CONTENT_TYPE, "application/json")],
                serde_json::to_vec(&outcome.response).unwrap_or_default(),
            )
                .into_response()
        }
        Err(err) => json_err(StatusCode::FORBIDDEN, &err.to_string()),
    }
}

async fn handle_get_trust(
    State(state): State<Arc<MeshSharedState>>,
    caller: Option<Extension<VerifiedCaller>>,
    transport: Option<Extension<MeshTransportKind>>,
    headers: HeaderMap,
) -> Response {
    if let Err(resp) = authenticate_and_authorize(
        caller.as_ref().map(|e| &e.0),
        transport.map(|e| e.0),
        &headers,
        None,
        &state,
        &Action::MeshTopology,
    ) {
        return resp;
    }
    let Some(pq_cfg) = state.pq_config() else {
        return json_err(StatusCode::NOT_FOUND, "PQ auth not enabled on this node");
    };
    let chain = pq_cfg.verifier.trust_chain();
    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, "application/json")],
        serde_json::to_vec(&chain).unwrap_or_default(),
    )
        .into_response()
}

async fn handle_post_trust(
    State(state): State<Arc<MeshSharedState>>,
    caller: Option<Extension<VerifiedCaller>>,
    transport: Option<Extension<MeshTransportKind>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if let Err(resp) = authenticate_and_authorize(
        caller.as_ref().map(|e| &e.0),
        transport.map(|e| e.0),
        &headers,
        None,
        &state,
        &Action::MeshGossip,
    ) {
        return resp;
    }
    let Some(pq_cfg) = state.pq_config() else {
        return json_err(StatusCode::NOT_FOUND, "PQ auth not enabled on this node");
    };
    let updates: Vec<SignedTrustRing> = match serde_json::from_slice(&body) {
        Ok(u) => u,
        Err(err) => {
            return json_err(
                StatusCode::BAD_REQUEST,
                &format!("bad SignedTrustRing list JSON: {err}"),
            );
        }
    };
    match pq_cfg.verifier.update_trust_ring(&updates) {
        Ok(advanced) => {
            if advanced {
                let chain = pq_cfg.verifier.trust_chain();
                if let Some(store) = state.identity_store() {
                    let _ = store.save_trust_chain(&chain);
                }
                if let Some(ref cb) = pq_cfg.on_ring_updated {
                    cb(&chain);
                }
            }
            let payload = serde_json::json!({
                "ok": true,
                "advanced": advanced,
                "ring_epoch": pq_cfg.verifier.ring_epoch(),
            });
            (
                StatusCode::OK,
                [(header::CONTENT_TYPE, "application/json")],
                serde_json::to_vec(&payload).unwrap_or_default(),
            )
                .into_response()
        }
        Err(err) => json_err(StatusCode::BAD_REQUEST, &err.to_string()),
    }
}

async fn handle_get_crl(
    State(state): State<Arc<MeshSharedState>>,
    caller: Option<Extension<VerifiedCaller>>,
    transport: Option<Extension<MeshTransportKind>>,
    headers: HeaderMap,
) -> Response {
    if let Err(resp) = authenticate_and_authorize(
        caller.as_ref().map(|e| &e.0),
        transport.map(|e| e.0),
        &headers,
        None,
        &state,
        &Action::MeshTopology,
    ) {
        return resp;
    }
    let Some(pq_cfg) = state.pq_config() else {
        return json_err(StatusCode::NOT_FOUND, "PQ auth not enabled on this node");
    };
    let crl = pq_cfg.verifier.current_crl();
    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, "application/json")],
        serde_json::to_vec(&crl).unwrap_or_default(),
    )
        .into_response()
}

async fn handle_post_crl(
    State(state): State<Arc<MeshSharedState>>,
    caller: Option<Extension<VerifiedCaller>>,
    transport: Option<Extension<MeshTransportKind>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if let Err(resp) = authenticate_and_authorize(
        caller.as_ref().map(|e| &e.0),
        transport.map(|e| e.0),
        &headers,
        None,
        &state,
        &Action::MeshGossip,
    ) {
        return resp;
    }
    let Some(pq_cfg) = state.pq_config() else {
        return json_err(StatusCode::NOT_FOUND, "PQ auth not enabled on this node");
    };
    let crl: SignedCrl = match serde_json::from_slice(&body) {
        Ok(c) => c,
        Err(err) => return json_err(StatusCode::BAD_REQUEST, &format!("bad CRL JSON: {err}")),
    };
    match pq_cfg.verifier.update_crl(crl) {
        Ok(advanced) => {
            let payload = serde_json::json!({
                "ok": true,
                "advanced": advanced,
                "crl_rev": pq_cfg.verifier.crl_rev(),
            });
            (
                StatusCode::OK,
                [(header::CONTENT_TYPE, "application/json")],
                serde_json::to_vec(&payload).unwrap_or_default(),
            )
                .into_response()
        }
        Err(err) => json_err(StatusCode::BAD_REQUEST, &err.to_string()),
    }
}

async fn handle_get_policy(
    State(state): State<Arc<MeshSharedState>>,
    caller: Option<Extension<VerifiedCaller>>,
    transport: Option<Extension<MeshTransportKind>>,
    headers: HeaderMap,
) -> Response {
    if let Err(resp) = authenticate_and_authorize(
        caller.as_ref().map(|e| &e.0),
        transport.map(|e| e.0),
        &headers,
        None,
        &state,
        &Action::MeshTopology,
    ) {
        return resp;
    }
    let Some(pq_cfg) = state.pq_config() else {
        return json_err(StatusCode::NOT_FOUND, "PQ auth not enabled on this node");
    };
    let policy = pq_cfg.verifier.current_policy();
    let payload = serde_json::json!({
        "ok": true,
        "policy_rev": pq_cfg.verifier.policy_rev(),
        "policy": policy,
    });
    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, "application/json")],
        serde_json::to_vec(&payload).unwrap_or_default(),
    )
        .into_response()
}

async fn handle_post_policy(
    State(state): State<Arc<MeshSharedState>>,
    caller: Option<Extension<VerifiedCaller>>,
    transport: Option<Extension<MeshTransportKind>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if let Err(resp) = authenticate_and_authorize(
        caller.as_ref().map(|e| &e.0),
        transport.map(|e| e.0),
        &headers,
        None,
        &state,
        &Action::MeshGossip,
    ) {
        return resp;
    }
    let Some(pq_cfg) = state.pq_config() else {
        return json_err(StatusCode::NOT_FOUND, "PQ auth not enabled on this node");
    };
    let pol: SignedPolicy = match serde_json::from_slice(&body) {
        Ok(p) => p,
        Err(err) => {
            return json_err(
                StatusCode::BAD_REQUEST,
                &format!("bad SignedPolicy JSON: {err}"),
            );
        }
    };
    match pq_cfg.verifier.update_policy(pol.clone()) {
        Ok(advanced) => {
            if advanced {
                if let Some(store) = state.identity_store() {
                    let _ = store.save_policy(&pol);
                }
                if let Some(ref cb) = pq_cfg.on_policy_updated {
                    cb(&pol);
                }
                state.refresh_effective_acl();
            }
            let payload = serde_json::json!({
                "ok": true,
                "advanced": advanced,
                "policy_rev": pq_cfg.verifier.policy_rev(),
            });
            (
                StatusCode::OK,
                [(header::CONTENT_TYPE, "application/json")],
                serde_json::to_vec(&payload).unwrap_or_default(),
            )
                .into_response()
        }
        Err(err) => json_err(StatusCode::BAD_REQUEST, &err.to_string()),
    }
}

async fn handle_join_md(
    State(state): State<Arc<MeshSharedState>>,
    transport: Option<Extension<MeshTransportKind>>,
) -> Response {
    if !matches!(
        transport,
        Some(Extension(
            MeshTransportKind::PqEncrypted
                | MeshTransportKind::LocalIpc
                | MeshTransportKind::PlaintextLoopback
        ))
    ) {
        return (StatusCode::NOT_FOUND, "not found").into_response();
    }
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

async fn handle_health(
    State(state): State<Arc<MeshSharedState>>,
    transport: Option<Extension<MeshTransportKind>>,
) -> Response {
    if !matches!(
        transport,
        Some(Extension(
            MeshTransportKind::PqEncrypted
                | MeshTransportKind::LocalIpc
                | MeshTransportKind::PlaintextLoopback
        ))
    ) {
        let payload = serde_json::json!({ "ok": true });
        return (
            StatusCode::OK,
            [(header::CONTENT_TYPE, "application/json")],
            serde_json::to_vec(&payload).unwrap_or_default(),
        )
            .into_response();
    }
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
    caller: Option<Extension<VerifiedCaller>>,
    transport: Option<Extension<MeshTransportKind>>,
    headers: HeaderMap,
) -> Response {
    if let Err(resp) = authenticate_and_authorize(
        caller.as_ref().map(|e| &e.0),
        transport.map(|e| e.0),
        &headers,
        None,
        &state,
        &Action::MeshTopology,
    ) {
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

async fn handle_peers(
    State(state): State<Arc<MeshSharedState>>,
    caller: Option<Extension<VerifiedCaller>>,
    transport: Option<Extension<MeshTransportKind>>,
    headers: HeaderMap,
) -> Response {
    if let Err(resp) = authenticate_and_authorize(
        caller.as_ref().map(|e| &e.0),
        transport.map(|e| e.0),
        &headers,
        None,
        &state,
        &Action::MeshTopology,
    ) {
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

async fn handle_events(
    State(state): State<Arc<MeshSharedState>>,
    caller: Option<Extension<VerifiedCaller>>,
    transport: Option<Extension<MeshTransportKind>>,
    headers: HeaderMap,
) -> Response {
    if let Err(resp) = authenticate_and_authorize(
        caller.as_ref().map(|e| &e.0),
        transport.map(|e| e.0),
        &headers,
        None,
        &state,
        &Action::MeshTopology,
    ) {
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
    caller: Option<Extension<VerifiedCaller>>,
    transport: Option<Extension<MeshTransportKind>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let verified_caller = match authenticate_and_authorize(
        caller.as_ref().map(|e| &e.0),
        transport.map(|e| e.0),
        &headers,
        None,
        &state,
        &Action::MeshGossip,
    ) {
        Ok(c) => c,
        Err(resp) => return resp,
    };
    match serde_json::from_slice::<PeerAnnouncement>(&body) {
        Ok(mut remote) => {
            // Bind announced node_id to cryptographically verified peer cert when using PQ auth!
            if let VerifiedCaller::RemoteNode {
                ref node_id,
                ref key_fp,
                ..
            } = verified_caller
                && key_fp != "legacy-token"
                && !remote.node_id.eq_ignore_ascii_case(node_id)
            {
                return json_err(
                    StatusCode::FORBIDDEN,
                    &format!(
                        "gossip node_id `{}` does not match verified certificate `{node_id}`",
                        remote.node_id
                    ),
                );
            }
            if let VerifiedCaller::RemoteNode {
                ref node_id,
                ref key_fp,
                ..
            } = verified_caller
                && key_fp != "legacy-token"
            {
                remote.node_id = node_id.clone();
            }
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
        Err(err) => json_err(StatusCode::BAD_REQUEST, &format!("bad gossip JSON: {err}")),
    }
}

async fn handle_register_peer(
    State(state): State<Arc<MeshSharedState>>,
    caller: Option<Extension<VerifiedCaller>>,
    transport: Option<Extension<MeshTransportKind>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    // Hard-locked to LocalAdmin only (never reachable over network `:19001`).
    if let Err(resp) = authenticate_and_authorize(
        caller.as_ref().map(|e| &e.0),
        transport.map(|e| e.0),
        &headers,
        None,
        &state,
        &Action::MeshRegisterLocal,
    ) {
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
        Err(err) => json_err(
            StatusCode::BAD_REQUEST,
            &format!("bad PeerCard JSON: {err}"),
        ),
    }
}

async fn handle_unregister_peer(
    State(state): State<Arc<MeshSharedState>>,
    caller: Option<Extension<VerifiedCaller>>,
    transport: Option<Extension<MeshTransportKind>>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
) -> Response {
    // Hard-locked to LocalAdmin only (never reachable over network `:19001`).
    if let Err(resp) = authenticate_and_authorize(
        caller.as_ref().map(|e| &e.0),
        transport.map(|e| e.0),
        &headers,
        None,
        &state,
        &Action::MeshRegisterLocal,
    ) {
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
    caller: Option<Extension<VerifiedCaller>>,
    transport: Option<Extension<MeshTransportKind>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    // Require authenticated mesh transport first; fine-grained capability ACL is evaluated below.
    let verified_caller = match authenticate_and_authorize(
        caller.as_ref().map(|e| &e.0),
        transport.map(|e| e.0),
        &headers,
        None,
        &state,
        &Action::MeshGossip,
    ) {
        Ok(c) => c,
        Err(resp) => return resp,
    };
    match serde_json::from_slice::<MaildirEnvelope>(&body) {
        Ok(env) => {
            // Early capability ACL check at the HTTP boundary (returns 403 immediately for unauthorized remote calls).
            if !verified_caller.is_local()
                && let Some(action) = action_for_envelope(&env, &state.node_id)
            {
                let target = state.local_node_target();
                let dec =
                    state
                        .acl_engine()
                        .check_for_target(&verified_caller, target.as_ref(), &action);
                if !dec.allowed {
                    return json_err(StatusCode::FORBIDDEN, &dec.reason);
                }
            }
            // Prefer verified remote channel so `HiveGateway` preserves `VerifiedCaller` provenance
            // without mixing remote network traffic into the trusted local CLI Maildir!
            match state.send_remote_envelope_verified(verified_caller, env) {
                Ok(()) => (
                    StatusCode::ACCEPTED,
                    [(header::CONTENT_TYPE, "application/json")],
                    r#"{"ok":true}"#,
                )
                    .into_response(),
                Err(env) => {
                    let dir = state.inbox_dir.clone();
                    let res =
                        tokio::task::spawn_blocking(move || maildir::deliver_maildir(&dir, &env))
                            .await
                            .unwrap_or_else(|e| {
                                Err(std::io::Error::other(format!("task join error: {e}")))
                            });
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
                        Err(err) => json_err(
                            StatusCode::INTERNAL_SERVER_ERROR,
                            &format!("inbox write failed: {err}"),
                        ),
                    }
                }
            }
        }
        Err(err) => json_err(
            StatusCode::BAD_REQUEST,
            &format!("bad envelope JSON: {err}"),
        ),
    }
}

/// Derive the P1 #4b [`Action`] required for a routed `MaildirEnvelope`.
pub fn action_for_envelope(env: &MaildirEnvelope, local_node_id: &str) -> Option<Action> {
    let meta = hive_router::RoutingMeta::from_headers(&env.headers).ok()?;
    match meta.target {
        hive_router::LogicalTarget::Capability(cap) => Some(Action::Capability(cap)),
        hive_router::LogicalTarget::Peer(peer) => {
            // Direct `peer://<self>` ping probes (`anix-agent hive ping`) map to `cap:ping.<self>`
            // when body looks like a ping or empty; otherwise require `cap:peer.<target>`.
            if peer.eq_ignore_ascii_case(local_node_id)
                && (env.body.trim().is_empty() || env.body.trim().starts_with("ping"))
            {
                Some(Action::Capability(format!(
                    "ping.{}",
                    local_node_id.to_ascii_lowercase()
                )))
            } else {
                Some(Action::Capability(format!(
                    "peer.{}",
                    peer.to_ascii_lowercase()
                )))
            }
        }
        hive_router::LogicalTarget::Swarm(capability) => Some(Action::Capability(capability)),
    }
}

async fn handle_reply(
    State(state): State<Arc<MeshSharedState>>,
    caller: Option<Extension<VerifiedCaller>>,
    transport: Option<Extension<MeshTransportKind>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if let Err(resp) = authenticate_and_authorize(
        caller.as_ref().map(|e| &e.0),
        transport.map(|e| e.0),
        &headers,
        None,
        &state,
        &Action::MeshGossip,
    ) {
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
                Err(err) => json_err(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    &format!("reply write failed: {err}"),
                ),
            }
        }
        Err(err) => json_err(StatusCode::BAD_REQUEST, &format!("bad reply JSON: {err}")),
    }
}

pub fn is_hop_by_hop_header(name: &HeaderName) -> bool {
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
pub(crate) async fn connect_local_workbench(
    web_sock: &std::path::Path,
) -> std::io::Result<(WorkbenchUpstream, Option<String>)> {
    let stream = tokio::net::UnixStream::connect(web_sock).await?;
    Ok((stream, None))
}

#[cfg(not(unix))]
pub(crate) async fn connect_local_workbench(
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

pub(crate) fn append_internal_token_query(path_and_query: &str, token: Option<&str>) -> String {
    workbench_proto::replace_query_param(path_and_query, "token", token)
}

/// Compute the trusted `X-Anix-Acl-Plugin-Access` header value (`"read"`, `"write"`, `"read,write"`,
/// or `""`) for a verified caller targeting a plugin service action.
pub(crate) fn acl_plugin_access_for_action(
    state: &MeshSharedState,
    caller: &VerifiedCaller,
    action: &Action,
) -> Option<&'static str> {
    let Action::PluginService { plugin_id, .. } = action else {
        return None;
    };
    let (read_act, write_act) = Action::for_workbench_plugin_ws(plugin_id);
    let target = state.local_node_target();
    let acl = state.acl_engine();
    let can_read = acl
        .check_for_target(caller, target.as_ref(), &read_act)
        .allowed;
    let can_write = acl
        .check_for_target(caller, target.as_ref(), &write_act)
        .allowed;
    Some(match (can_read, can_write) {
        (true, true) => "read,write",
        (true, false) => "read",
        (false, true) => "write",
        (false, false) => "",
    })
}

fn validate_plugin_route_id(raw: &str) -> Result<String, Response> {
    let clean = raw.trim().to_ascii_lowercase();
    if clean.is_empty()
        || clean.len() > 64
        || clean.contains("..")
        || clean.starts_with('.')
        || clean.ends_with('.')
        || !clean.bytes().all(|b| {
            b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'-' | b'_' | b'.')
        })
    {
        return Err(json_err(
            StatusCode::BAD_REQUEST,
            &format!("invalid plugin id `{raw}`"),
        ));
    }
    Ok(clean)
}

/// Forward an already-authorized HTTP request to this node's local `anix-agent daemon` internal
/// workbench socket, stripping hop-by-hop/auth headers, stamping `x-anix-verified-caller` and
/// `x-anix-verified-role`, and preserving `x-anix-ingress: human` strictly for authenticated
/// cluster `Admin` callers.
pub(crate) async fn forward_to_local_workbench(
    web_sock: &std::path::Path,
    method: axum::http::Method,
    path_and_query: &str,
    src_headers: Vec<(HeaderName, HeaderValue)>,
    verified_caller: &VerifiedCaller,
    acl_plugin_access: Option<&str>,
    body: Body,
) -> Result<hyper::Response<hyper::body::Incoming>, (StatusCode, String)> {
    let (stream, upstream_token) = connect_local_workbench(web_sock).await.map_err(|err| {
        (
            StatusCode::BAD_GATEWAY,
            format!("local workbench socket unavailable: {err}"),
        )
    })?;
    let io = hyper_util::rt::TokioIo::new(stream);
    let (mut sender, conn) = hyper::client::conn::http1::handshake(io)
        .await
        .map_err(|err| {
            (
                StatusCode::BAD_GATEWAY,
                format!("local workbench handshake failed: {err}"),
            )
        })?;
    tokio::spawn(async move {
        let _ = conn.await;
    });

    let normalized_pq = if path_and_query.starts_with('/') {
        path_and_query.to_owned()
    } else {
        format!("/{path_and_query}")
    };
    let authed_pq = append_internal_token_query(&normalized_pq, upstream_token.as_deref());
    let upstream_uri = authed_pq
        .parse::<Uri>()
        .map_err(|_| (StatusCode::BAD_REQUEST, "invalid workbench path".to_owned()))?;

    let caller_is_admin = matches!(
        verified_caller,
        VerifiedCaller::LocalAdmin
            | VerifiedCaller::RemoteNode {
                role: hive_auth::NodeRole::Admin,
                ..
            }
    );
    let mut forwarded_human_ingress = false;
    let mut out_req = hyper::Request::builder().method(method).uri(upstream_uri);
    if let Some(hdrs) = out_req.headers_mut() {
        for (name, val) in src_headers {
            let lower = name.as_str().to_ascii_lowercase();
            if lower == "x-anix-ingress" {
                if caller_is_admin
                    && val
                        .to_str()
                        .ok()
                        .is_some_and(|v| v.trim().eq_ignore_ascii_case("human"))
                {
                    forwarded_human_ingress = true;
                }
                continue;
            }
            if !is_hop_by_hop_header(&name)
                && name != header::HOST
                && name != header::AUTHORIZATION
                && lower != "x-hive-token"
                && lower != "x-anix-verified-caller"
                && lower != "x-anix-verified-role"
                && lower != "x-anix-acl-plugin-access"
                && !lower.starts_with("x-anix-plugin-")
                && lower != "x-anix-caller"
            {
                hdrs.append(name, val);
            }
        }
        if let Ok(val) = HeaderValue::from_str(verified_caller.display_id()) {
            hdrs.insert(HeaderName::from_static("x-anix-verified-caller"), val);
        }
        hdrs.insert(
            HeaderName::from_static("x-anix-verified-role"),
            HeaderValue::from_static(verified_caller.role().as_str()),
        );
        if let Some(access) = acl_plugin_access
            && let Ok(val) = HeaderValue::from_str(access)
        {
            hdrs.insert(HeaderName::from_static("x-anix-acl-plugin-access"), val);
        }
        if forwarded_human_ingress {
            hdrs.insert(
                HeaderName::from_static("x-anix-ingress"),
                HeaderValue::from_static("human"),
            );
        }
        if let Some(ref tok) = upstream_token
            && let Ok(val) = HeaderValue::from_str(&format!("Bearer {tok}"))
        {
            hdrs.insert(header::AUTHORIZATION, val);
        }
        hdrs.insert(header::HOST, HeaderValue::from_static("localhost"));
        hdrs.insert(header::CONNECTION, HeaderValue::from_static("close"));
    }
    let out_req = out_req.body(body).map_err(|_| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            "proxy build failed".to_owned(),
        )
    })?;
    sender.send_request(out_req).await.map_err(|err| {
        (
            StatusCode::BAD_GATEWAY,
            format!("local workbench request failed: {err}"),
        )
    })
}

async fn handle_workbench_http(
    State(state): State<Arc<MeshSharedState>>,
    AxumPath(rest): AxumPath<String>,
    req: Request,
) -> Response {
    let caller_ext = req.extensions().get::<VerifiedCaller>().cloned();
    let transport_ext = req.extensions().get::<MeshTransportKind>().copied();
    let clean_rest = rest.trim_start_matches('/');
    let required_action = Action::for_workbench_http(req.method().as_str(), clean_rest);
    let verified_caller = match authenticate_and_authorize(
        caller_ext.as_ref(),
        transport_ext,
        req.headers(),
        req.uri().query(),
        &state,
        &required_action,
    ) {
        Ok(c) => c,
        Err(resp) => return resp,
    };
    let Some(web_sock) = state.workbench_web_sock() else {
        return (
            StatusCode::NOT_FOUND,
            [(header::CONTENT_TYPE, "application/json")],
            r#"{"ok":false,"error":"workbench bridge not enabled on this node"}"#,
        )
            .into_response();
    };
    let acl_plugin_access =
        acl_plugin_access_for_action(&state, &verified_caller, &required_action);
    let (parts, body) = req.into_parts();
    let raw_rest = parts
        .uri
        .path()
        .strip_prefix("/v1/workbench/")
        .unwrap_or(clean_rest)
        .trim_start_matches('/');
    let path_and_query = match parts.uri.query() {
        Some(q) if !q.is_empty() => format!("/{raw_rest}?{q}"),
        _ => format!("/{raw_rest}"),
    };
    let src_headers: Vec<(HeaderName, HeaderValue)> = parts
        .headers
        .iter()
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    match forward_to_local_workbench(
        &web_sock,
        parts.method,
        &path_and_query,
        src_headers,
        &verified_caller,
        acl_plugin_access,
        body,
    )
    .await
    {
        Ok(upstream_resp) => {
            let (mut resp_parts, resp_body) = upstream_resp.into_parts();
            resp_parts
                .headers
                .retain(|name, _| !is_hop_by_hop_header(name));
            Response::from_parts(resp_parts, Body::new(resp_body))
        }
        Err((status, msg)) => (status, msg).into_response(),
    }
}

async fn handle_workbench_ws(
    State(state): State<Arc<MeshSharedState>>,
    caller: Option<Extension<VerifiedCaller>>,
    transport: Option<Extension<MeshTransportKind>>,
    headers: HeaderMap,
    uri: Uri,
    ws: WebSocketUpgrade,
) -> Response {
    let verified_caller = match authenticate_and_authorize(
        caller.as_ref().map(|e| &e.0),
        transport.map(|e| e.0),
        &headers,
        uri.query(),
        &state,
        &Action::WorkbenchRead,
    ) {
        Ok(c) => c,
        Err(resp) => return resp,
    };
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
    let human_ingress = matches!(
        verified_caller,
        VerifiedCaller::LocalAdmin
            | VerifiedCaller::RemoteNode {
                role: hive_auth::NodeRole::Admin,
                ..
            }
    ) && headers
        .get("x-anix-ingress")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.trim().eq_ignore_ascii_case("human"));
    let target = state.local_node_target();
    ws.on_upgrade(move |client_ws| {
        bridge_workbench_ws(
            client_ws,
            upstream_stream,
            target_uri,
            verified_caller,
            human_ingress,
            target,
            state,
        )
    })
}

use crate::ws_bridge::{WsForwardDecision, map_tungstenite_http_err, pump_axum_tungstenite_ws};

async fn bridge_workbench_ws(
    client_ws: WebSocket,
    upstream_stream: WorkbenchUpstream,
    target_uri: String,
    caller: VerifiedCaller,
    human_ingress: bool,
    target: Option<NodeTarget>,
    state: Arc<MeshSharedState>,
) {
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;

    let Ok(mut ws_req) = target_uri.into_client_request() else {
        return;
    };
    if let Ok(val) = HeaderValue::from_str(caller.display_id()) {
        ws_req
            .headers_mut()
            .insert(HeaderName::from_static("x-anix-verified-caller"), val);
    }
    ws_req.headers_mut().insert(
        HeaderName::from_static("x-anix-verified-role"),
        HeaderValue::from_static(caller.role().as_str()),
    );
    if human_ingress {
        ws_req.headers_mut().insert(
            HeaderName::from_static("x-anix-ingress"),
            HeaderValue::from_static("human"),
        );
    }
    let Ok((upstream_ws, _)) = tokio_tungstenite::client_async(ws_req, upstream_stream).await
    else {
        return;
    };
    pump_axum_tungstenite_ws(
        client_ws,
        upstream_ws,
        |msg| {
            // An already decoded frame can outlive a transport-level CRL check.
            if state.caller_revoked(&caller) {
                return WsForwardDecision::Abort;
            }
            if let AxumWsMsg::Text(t) = msg
                && !caller.is_local()
                && let Ok(val) = serde_json::from_str::<serde_json::Value>(t.as_str())
                && let Some(cmd_type) = val.get("type").and_then(|v| v.as_str())
            {
                let act = Action::for_workbench_ws_command(cmd_type);
                let dec = state
                    .acl_engine()
                    .check_for_target(&caller, target.as_ref(), &act);
                if !dec.allowed {
                    let notice = serde_json::json!({
                        "type": "error",
                        "message": format!("ACL denied: {}", dec.reason),
                    });
                    return WsForwardDecision::ReplyToClient(AxumWsMsg::Text(
                        notice.to_string().into(),
                    ));
                }
            }
            WsForwardDecision::Forward
        },
        |t| AxumWsMsg::Text(t.into()),
        std::future::pending::<()>(),
    )
    .await;
}

async fn handle_workbench_plugin_ws_root(
    State(state): State<Arc<MeshSharedState>>,
    AxumPath(id): AxumPath<String>,
    caller: Option<Extension<VerifiedCaller>>,
    transport: Option<Extension<MeshTransportKind>>,
    headers: HeaderMap,
    uri: Uri,
    ws: WebSocketUpgrade,
) -> Response {
    handle_workbench_plugin_ws_inner(
        state,
        id,
        String::new(),
        caller,
        transport,
        headers,
        uri,
        ws,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn handle_workbench_plugin_ws(
    State(state): State<Arc<MeshSharedState>>,
    AxumPath((id, subpath)): AxumPath<(String, String)>,
    caller: Option<Extension<VerifiedCaller>>,
    transport: Option<Extension<MeshTransportKind>>,
    headers: HeaderMap,
    uri: Uri,
    ws: WebSocketUpgrade,
) -> Response {
    handle_workbench_plugin_ws_inner(state, id, subpath, caller, transport, headers, uri, ws).await
}

#[allow(clippy::too_many_arguments)]
async fn handle_workbench_plugin_ws_inner(
    state: Arc<MeshSharedState>,
    id: String,
    subpath: String,
    caller: Option<Extension<VerifiedCaller>>,
    transport: Option<Extension<MeshTransportKind>>,
    headers: HeaderMap,
    uri: Uri,
    ws: WebSocketUpgrade,
) -> Response {
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;

    let plugin_id = match validate_plugin_route_id(&id) {
        Ok(clean) => clean,
        Err(resp) => return resp,
    };
    let (read_action, write_action) = Action::for_workbench_plugin_ws(&plugin_id);
    let verified_caller = match authenticate_and_authorize(
        caller.as_ref().map(|e| &e.0),
        transport.map(|e| e.0),
        &headers,
        uri.query(),
        &state,
        &read_action,
    ) {
        Ok(c) => c,
        Err(resp) => return resp,
    };
    let Some(web_sock) = state.workbench_web_sock() else {
        return (
            StatusCode::NOT_FOUND,
            [(header::CONTENT_TYPE, "application/json")],
            r#"{"ok":false,"error":"workbench bridge not enabled on this node"}"#,
        )
            .into_response();
    };

    let target = state.local_node_target();
    let write_allowed = state
        .acl_engine()
        .check_for_target(&verified_caller, target.as_ref(), &write_action)
        .allowed;
    let acl_plugin_access = if write_allowed { "read,write" } else { "read" };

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

    let clean_sub = subpath.trim_start_matches('/');
    let base_path = if clean_sub.is_empty() {
        format!("/ws/plugins/{plugin_id}/service")
    } else {
        format!("/ws/plugins/{plugin_id}/service/{clean_sub}")
    };
    let raw_pq = match uri.query() {
        Some(q) if !q.is_empty() => format!("{base_path}?{q}"),
        _ => base_path,
    };
    let authed_pq = append_internal_token_query(&raw_pq, upstream_token.as_deref());
    let target_uri = format!("ws://localhost{authed_pq}");

    let mut ws_req = match target_uri.into_client_request() {
        Ok(r) => r,
        Err(err) => {
            return (
                StatusCode::BAD_REQUEST,
                format!("invalid plugin websocket path: {err}"),
            )
                .into_response();
        }
    };
    if let Ok(val) = HeaderValue::from_str(verified_caller.display_id()) {
        ws_req
            .headers_mut()
            .insert(HeaderName::from_static("x-anix-verified-caller"), val);
    }
    ws_req.headers_mut().insert(
        HeaderName::from_static("x-anix-verified-role"),
        HeaderValue::from_static(verified_caller.role().as_str()),
    );
    ws_req.headers_mut().insert(
        HeaderName::from_static("x-anix-acl-plugin-access"),
        HeaderValue::from_static(acl_plugin_access),
    );
    let human_ingress = matches!(
        verified_caller,
        VerifiedCaller::LocalAdmin
            | VerifiedCaller::RemoteNode {
                role: hive_auth::NodeRole::Admin,
                ..
            }
    ) && headers
        .get("x-anix-ingress")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.trim().eq_ignore_ascii_case("human"));
    if human_ingress {
        ws_req.headers_mut().insert(
            HeaderName::from_static("x-anix-ingress"),
            HeaderValue::from_static("human"),
        );
    }

    let upstream_ws = match tokio::time::timeout(
        Duration::from_secs(10),
        tokio_tungstenite::client_async(ws_req, upstream_stream),
    )
    .await
    {
        Ok(Ok((ws_stream, _))) => ws_stream,
        Ok(Err(err)) => {
            return map_tungstenite_http_err(err, "local plugin websocket handshake failed");
        }
        Err(_) => {
            return (
                StatusCode::GATEWAY_TIMEOUT,
                "local plugin websocket handshake timed out",
            )
                .into_response();
        }
    };

    ws.on_upgrade(move |client_ws| {
        bridge_workbench_plugin_ws(client_ws, upstream_ws, verified_caller, state)
    })
}

async fn bridge_workbench_plugin_ws(
    client_ws: WebSocket,
    upstream_ws: tokio_tungstenite::WebSocketStream<WorkbenchUpstream>,
    caller: VerifiedCaller,
    state: Arc<MeshSharedState>,
) {
    let mut pq_epoch_rx = state.subscribe_pq_epoch();
    pump_axum_tungstenite_ws(
        client_ws,
        upstream_ws,
        |_| {
            if state.caller_revoked(&caller) {
                WsForwardDecision::Abort
            } else {
                WsForwardDecision::Forward
            }
        },
        |t| AxumWsMsg::Text(t.into()),
        async move {
            let _ = pq_epoch_rx.changed().await;
        },
    )
    .await;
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
                let base_app = build_mesh_router(Arc::clone(&router_state)).merge(
                    Router::new()
                        .route("/", get(handle_join_md))
                        .with_state(Arc::clone(&router_state)),
                );
                let mut shutdown_rx = shutdown_rx;
                loop {
                    tokio::select! {
                        _ = &mut shutdown_rx => break,
                        accepted = listener.accept() => {
                            let Ok((stream, _peer_addr)) = accepted else {
                                continue;
                            };
                            configure_mesh_tcp_socket(&stream);
                            let app = base_app.clone();
                            let state = Arc::clone(&router_state);
                            tokio::spawn(async move {
                                serve_mesh_tcp_connection(stream, app, state).await;
                            });
                        }
                    }
                }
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
            None,
            Vec::new(),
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

/// Maximum time allowed to finish reading an incoming HTTP/1.1 request header block on
/// Mesh TCP connections (`19001`). Bounds zombie/Slowloris readers without restricting
/// long-lived SSE streams, WebSocket upgrades, slow `hive exec`, or streaming `hive cp`.
const MESH_HTTP_HEADER_READ_TIMEOUT: Duration = Duration::from_secs(60);

/// Configure accepted Mesh/Relay TCP sockets with `TCP_NODELAY` and kernel-level
/// `SO_KEEPALIVE` (~120s idle+probe window on Linux/macOS) so half-open sockets from
/// sleeping laptops or abrupt NAT drops are reaped automatically.
pub(crate) fn configure_mesh_tcp_socket(stream: &tokio::net::TcpStream) {
    let _ = stream.set_nodelay(true);
    #[cfg(unix)]
    {
        use std::os::unix::io::AsRawFd;
        let fd = stream.as_raw_fd();
        let one: libc::c_int = 1;
        let int_len = std::mem::size_of::<libc::c_int>() as libc::socklen_t;
        // SAFETY: `fd` is an open TCP socket owned by `stream`; `one` and tuning values are valid `c_int`s.
        unsafe {
            let _ = libc::setsockopt(
                fd,
                libc::SOL_SOCKET,
                libc::SO_KEEPALIVE,
                (&one as *const libc::c_int).cast(),
                int_len,
            );
            #[cfg(any(target_os = "linux", target_os = "android"))]
            {
                let idle: libc::c_int = 60;
                let intvl: libc::c_int = 15;
                let cnt: libc::c_int = 4;
                let _ = libc::setsockopt(
                    fd,
                    libc::IPPROTO_TCP,
                    libc::TCP_KEEPIDLE,
                    (&idle as *const libc::c_int).cast(),
                    int_len,
                );
                let _ = libc::setsockopt(
                    fd,
                    libc::IPPROTO_TCP,
                    libc::TCP_KEEPINTVL,
                    (&intvl as *const libc::c_int).cast(),
                    int_len,
                );
                let _ = libc::setsockopt(
                    fd,
                    libc::IPPROTO_TCP,
                    libc::TCP_KEEPCNT,
                    (&cnt as *const libc::c_int).cast(),
                    int_len,
                );
            }
            #[cfg(target_os = "macos")]
            {
                let idle: libc::c_int = 60;
                let intvl: libc::c_int = 15;
                let cnt: libc::c_int = 4;
                let _ = libc::setsockopt(
                    fd,
                    libc::IPPROTO_TCP,
                    libc::TCP_KEEPALIVE,
                    (&idle as *const libc::c_int).cast(),
                    int_len,
                );
                let _ = libc::setsockopt(
                    fd,
                    libc::IPPROTO_TCP,
                    libc::TCP_KEEPINTVL,
                    (&intvl as *const libc::c_int).cast(),
                    int_len,
                );
                let _ = libc::setsockopt(
                    fd,
                    libc::IPPROTO_TCP,
                    libc::TCP_KEEPCNT,
                    (&cnt as *const libc::c_int).cast(),
                    int_len,
                );
            }
        }
    }
}

async fn serve_mesh_tcp_connection(
    stream: tokio::net::TcpStream,
    base_app: Router,
    state: Arc<MeshSharedState>,
) {
    serve_mesh_tcp_connection_with_header_timeout(
        stream,
        base_app,
        state,
        MESH_HTTP_HEADER_READ_TIMEOUT,
    )
    .await;
}

async fn serve_mesh_tcp_connection_with_header_timeout(
    stream: tokio::net::TcpStream,
    base_app: Router,
    state: Arc<MeshSharedState>,
    header_read_timeout: Duration,
) {
    let mut peek_buf = [0u8; 5];
    let peek_n =
        match tokio::time::timeout(Duration::from_secs(5), stream.peek(&mut peek_buf)).await {
            Ok(Ok(n)) if n > 0 => n,
            _ => return,
        };

    if peek_n == APQT_PREFACE.len() && &peek_buf == APQT_PREFACE {
        let peer_disp = stream
            .peer_addr()
            .map(|a| a.to_string())
            .unwrap_or_else(|_| "unknown".into());
        let Some(pq_cfg) = state.pq_config() else {
            eprintln!(
                "[anix-hive] APQT/1 connection from {peer_disp} rejected: PQ identity not initialized on this node"
            );
            return;
        };
        let pq_stream = match tokio::time::timeout(
            Duration::from_secs(10),
            accept_pq_async(stream, &pq_cfg, false),
        )
        .await
        {
            Ok(Ok(s)) => s,
            Ok(Err(err)) => {
                eprintln!("[anix-hive] APQT/1 handshake rejected from {peer_disp}: {err}");
                return;
            }
            Err(_) => {
                eprintln!("[anix-hive] APQT/1 handshake timed out from {peer_disp}");
                return;
            }
        };
        let mut pq_epoch_rx = state.subscribe_pq_epoch();
        let verified_caller = pq_stream.peer().caller.clone();
        let conn_app = base_app
            .layer(Extension(verified_caller))
            .layer(Extension(MeshTransportKind::PqEncrypted));
        let svc = hyper_util::service::TowerToHyperService::new(conn_app);
        let conn = hyper::server::conn::http1::Builder::new()
            .timer(hyper_util::rt::TokioTimer::new())
            .header_read_timeout(header_read_timeout)
            .serve_connection(hyper_util::rt::TokioIo::new(pq_stream), svc)
            .with_upgrades();
        tokio::select! {
            _ = conn => {}
            _ = pq_epoch_rx.changed() => {}
        }
    } else {
        let kind = if stream.peer_addr().is_ok_and(|a| a.ip().is_loopback()) {
            MeshTransportKind::PlaintextLoopback
        } else {
            MeshTransportKind::PlaintextNetwork
        };
        let conn_app = base_app.layer(Extension(kind));
        let svc = hyper_util::service::TowerToHyperService::new(conn_app);
        let _ = hyper::server::conn::http1::Builder::new()
            .timer(hyper_util::rt::TokioTimer::new())
            .header_read_timeout(header_read_timeout)
            .serve_connection(hyper_util::rt::TokioIo::new(stream), svc)
            .with_upgrades()
            .await;
    }
}

pub use crate::mesh_client::{
    enroll_via_relay, enroll_with_seed, gossip_with_seed, gossip_with_seed_pq,
    gossip_with_seed_pq_timeout, parse_mesh_host_port, post_json, post_json_with_pq,
    push_crl_to_peer, push_policy_to_peer, push_trust_to_peer, send_remote_envelope,
    send_remote_envelope_pq, send_remote_reply, send_remote_reply_pq,
};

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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn action_for_envelope_enforces_target_and_ping_mapping() {
        let mut env = MaildirEnvelope {
            headers: hive_router::MaildirHeaders::default(),
            body: "hi".into(),
        };
        env.headers
            .extra
            .insert("to".into(), "cap://exec.mac-1".into());
        assert_eq!(
            action_for_envelope(&env, "mac-1"),
            Some(Action::Capability("exec.mac-1".into()))
        );

        env.headers
            .extra
            .insert("to".into(), "peer://laptop-1".into());
        assert_eq!(
            action_for_envelope(&env, "mac-1"),
            Some(Action::Capability("peer.laptop-1".into()))
        );

        // Self-targeted ping maps to `cap:ping.<self>`; non-ping body stays `cap:peer.<self>`.
        env.headers.extra.insert("to".into(), "peer://mac-1".into());
        env.body = "ping".into();
        assert_eq!(
            action_for_envelope(&env, "mac-1"),
            Some(Action::Capability("ping.mac-1".into()))
        );
        env.body = "run command".into();
        assert_eq!(
            action_for_envelope(&env, "mac-1"),
            Some(Action::Capability("peer.mac-1".into()))
        );

        env.headers
            .extra
            .insert("to".into(), "swarm://alerts".into());
        assert_eq!(
            action_for_envelope(&env, "mac-1"),
            Some(Action::Capability("alerts".into()))
        );

        // Missing `Anix-To` returns None (fail-closed in caller).
        env.headers.extra.clear();
        assert_eq!(action_for_envelope(&env, "mac-1"), None);
    }

    #[test]
    fn parse_mesh_host_port_and_hop_by_hop_headers_behave_safely() {
        assert_eq!(
            parse_mesh_host_port("anixh://100.64.0.1:19001").unwrap(),
            "100.64.0.1:19001"
        );
        assert_eq!(
            parse_mesh_host_port("http://relay.example.com").unwrap(),
            "relay.example.com:80"
        );
        assert_eq!(
            parse_mesh_host_port("http://relay.example.com/v1/relay/enroll/mb3").unwrap(),
            "relay.example.com:80"
        );
        assert_eq!(
            parse_mesh_host_port("https://relay.example.com/path").unwrap(),
            "relay.example.com:443"
        );
        assert_eq!(
            parse_mesh_host_port("https://relay.example.com:443/path").unwrap(),
            "relay.example.com:443"
        );
        assert_eq!(
            parse_mesh_host_port("http://[::1]/v1/health").unwrap(),
            "[::1]:80"
        );
        assert!(parse_mesh_host_port("anixh://no-port.local").is_err());
        assert!(parse_mesh_host_port("   ").is_err());

        assert!(is_hop_by_hop_header(&header::CONNECTION));
        assert!(is_hop_by_hop_header(&header::TRANSFER_ENCODING));
        assert!(!is_hop_by_hop_header(&header::CONTENT_TYPE));

        assert_eq!(
            append_internal_token_query("/api/host?token=outer&a=1", Some("inner")),
            "/api/host?a=1&token=inner"
        );
    }

    #[tokio::test]
    async fn configure_mesh_tcp_socket_enables_keepalive_and_header_timeout_reaps_slow_headers() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let tmp_dir = std::env::temp_dir().join(format!(
            "ax-hive-mesh-keepalive-{}",
            uuid::Uuid::new_v4().simple()
        ));
        let (gossip_tx, _gossip_rx) = mpsc::channel();
        let (local_tx, _local_rx) = mpsc::channel();
        let shared = MeshSharedState::new(
            "test-node".into(),
            addr.to_string(),
            None,
            tmp_dir.join("inbox"),
            tmp_dir.join("replies"),
            String::new(),
            gossip_tx,
            local_tx,
            Arc::new(WakeSignal::new()),
        );
        let app = build_mesh_router(Arc::clone(&shared));

        let app_srv = app.clone();
        let shared_srv = Arc::clone(&shared);
        let server_task = tokio::spawn(async move {
            for _ in 0..2 {
                let Ok((stream, _)) = listener.accept().await else {
                    break;
                };
                configure_mesh_tcp_socket(&stream);
                assert!(stream.nodelay().unwrap());
                #[cfg(unix)]
                {
                    use std::os::unix::io::AsRawFd;
                    let mut val: libc::c_int = 0;
                    let mut len = std::mem::size_of::<libc::c_int>() as libc::socklen_t;
                    // SAFETY: Querying SO_KEEPALIVE on a valid live socket FD.
                    let rc = unsafe {
                        libc::getsockopt(
                            stream.as_raw_fd(),
                            libc::SOL_SOCKET,
                            libc::SO_KEEPALIVE,
                            (&mut val as *mut libc::c_int).cast(),
                            &mut len,
                        )
                    };
                    assert_eq!(rc, 0, "getsockopt(SO_KEEPALIVE) must succeed");
                    assert_ne!(val, 0, "SO_KEEPALIVE must be enabled on accepted mesh socket");
                }
                let app_c = app_srv.clone();
                let st_c = Arc::clone(&shared_srv);
                tokio::spawn(async move {
                    serve_mesh_tcp_connection_with_header_timeout(
                        stream,
                        app_c,
                        st_c,
                        Duration::from_millis(250),
                    )
                    .await;
                });
            }
        });

        // 1. Normal HTTP/1.1 request succeeds cleanly.
        let mut ok_client = tokio::net::TcpStream::connect(addr).await.unwrap();
        ok_client
            .write_all(b"GET /v1/health HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
            .await
            .unwrap();
        let mut ok_resp = Vec::new();
        ok_client.read_to_end(&mut ok_resp).await.unwrap();
        let ok_text = String::from_utf8_lossy(&ok_resp);
        assert!(
            ok_text.starts_with("HTTP/1.1 200 OK"),
            "expected normal health check 200 OK, got: {ok_text}"
        );

        // 2. Slow/incomplete HTTP header stalls after first bytes -> server disconnects after header timeout.
        let mut slow_client = tokio::net::TcpStream::connect(addr).await.unwrap();
        slow_client
            .write_all(b"GET /v1/health HTTP/1.1\r\nHost: loc")
            .await
            .unwrap();
        let mut slow_buf = Vec::new();
        let read_res = tokio::time::timeout(
            Duration::from_secs(3),
            slow_client.read_to_end(&mut slow_buf),
        )
        .await;
        assert!(
            read_res.is_ok(),
            "incomplete HTTP header must be reaped promptly by header_read_timeout"
        );

        server_task.await.unwrap();
    }
}
