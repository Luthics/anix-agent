//! Local Hive Gateway Maildir daemon driving `HiveRouter`, `TransportDispatcher`, and optional
//! `MeshHttpServer` for bidirectional cross-machine Mac <-> Windows/Linux links.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fs;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use hive_auth::{
    AclEngine, AclRule, AdminAuthority, IdentityStore, PqClientPool, PqServerConfig, VerifiedCaller,
};
use hive_router::{
    Endpoint, HiveRouter, KEY_CANCEL_TARGET, KEY_IDEMPOTENCY_KEY, KEY_MSG_KIND, KEY_TRACE_ID,
    LogicalTarget, MaildirEnvelope, MaildirHeaders, MessageKind, PeerCard, ReplyAction,
    RouteAction, RouterConfig, RoutingMeta,
};
use uuid::Uuid;

use crate::egress::{self, EgressProvider, LlmEgressService};
use crate::maildir::MultiDirWatcher;
use crate::mesh_http::{
    KnownPeerHint, LocalPeerCmd, MeshHttpServer, MeshSharedState, NetworkReloadConfig,
    PeerAnnouncement, RouteEventRecord, TopologyPeerView, TopologySnapshot, WakeSignal,
};
use crate::notifications::{NotificationRecord, NotifyPayload};
use crate::relay::{
    RelayClientHandle, RelayPeerInfo, RelayPeerInfoExt, RelaySelfInfo, is_public_relay_url,
    normalize_relay_url, start_relay_pool_pq,
};
use crate::spawner::{AgentSpawner, SpawnerConfig};
use crate::transport::{DeliveryOutcome, TransportDispatcher};
use crate::{maildir, mesh_http, registry};

const DEFAULT_REPO_URL: &str = "https://git.i.yii.asia/luthics/anix-hive";
const MAX_RECENT_EVENTS: usize = 64;
const MAX_IDEMPOTENCY_ENTRIES: usize = 512;
const IDEMPOTENCY_TTL: Duration = Duration::from_secs(600);
const MAX_KNOWN_PEER_HINTS: usize = 16;

/// Configuration for running an `anix-hive daemon` gateway instance.
#[derive(Debug, Clone)]
pub struct DaemonConfig {
    pub node_id: String,
    pub inbox_dir: PathBuf,
    pub peers_file: Option<PathBuf>,
    pub peers_dir: Option<PathBuf>,
    pub plugins_dir: Option<PathBuf>,
    /// Optional TCP bind address for Mesh HTTP server (e.g. `0.0.0.0:19001`).
    pub listen_addr: Option<String>,
    /// Public/Tailscale `host:port` advertised to remote peers (e.g. `100.64.0.1:19001`).
    pub advertise_addr: Option<String>,
    /// Optional LAN `host:port` shown as a fallback hint in `/join.md`.
    pub lan_hint: Option<String>,
    /// Optional shared secret token for `/v1/*` Mesh endpoints (legacy fallback when PQ identity is not enrolled).
    pub token: Option<String>,
    /// Optional custom directory for Post-Quantum identity & Cluster CA files (`~/.config/anix-agent/identity`).
    pub identity_dir: Option<PathBuf>,
    /// Declarative P1 #4b capability ACL rules (`[[acl]]`).
    pub acl_rules: Vec<AclRule>,
    /// Seed gateway URIs (e.g. `anixh://100.64.0.1:19001`) to gossip with periodically.
    pub seeds: Vec<String>,
    /// Optional public Relay/DERP hub URL (e.g. `https://vps:3777` or `http://vps:3777`) for
    /// outbound WebSocket directory sync and NAT/firewall traversal.
    pub relay_url: Option<String>,
    /// Optional additional cluster Relay/DERP hub URLs for multi-Relay redundancy & auto-failover.
    pub extra_relays: Vec<String>,
    /// Whether this node's `advertise_addr` can be dialed directly by other nodes (Tailscale/LAN).
    pub direct_reachable: bool,
    /// Node scheduling labels advertised across the cluster (e.g. `os=macos`, `gpu=m3`).
    pub labels: BTreeMap<String, String>,
    /// Node scheduling taints (e.g. `prod:NoSchedule`).
    pub taints: Vec<String>,
    /// Optional custom Markdown file served at `GET /join.md`.
    pub join_md_path: Option<PathBuf>,
    pub poll_interval_ms: u64,
    pub reload_interval_ms: u64,
    /// Silent keepalive gossip interval (changes are pushed immediately regardless of this timer).
    pub gossip_interval_ms: u64,
    /// Dynamic peer liveness lease timeout (default 90s = 3 missed 30s keepalives).
    pub peer_lease_timeout_ms: u64,
    pub max_attempts: u8,
    pub default_timeout_ms: u64,
    pub verbose: bool,
}

impl Default for DaemonConfig {
    fn default() -> Self {
        Self {
            node_id: "local-hive".into(),
            inbox_dir: crate::stack::default_hive_state_dir().join("inbox"),
            peers_file: None,
            peers_dir: None,
            plugins_dir: None,
            listen_addr: None,
            advertise_addr: None,
            lan_hint: None,
            token: None,
            identity_dir: None,
            acl_rules: Vec::new(),
            seeds: Vec::new(),
            relay_url: None,
            extra_relays: Vec::new(),
            direct_reachable: false,
            labels: BTreeMap::new(),
            taints: Vec::new(),
            join_md_path: None,
            poll_interval_ms: 50,
            reload_interval_ms: 2_000,
            gossip_interval_ms: 30_000,
            peer_lease_timeout_ms: 90_000,
            max_attempts: 3,
            default_timeout_ms: 60_000,
            verbose: false,
        }
    }
}

/// Stateful gateway runner that can be stepped deterministically in tests or run as a daemon loop.
#[derive(Debug)]
pub struct HiveGateway {
    cfg: DaemonConfig,
    reply_inbox_dir: PathBuf,
    dlq_dir: PathBuf,
    router: HiveRouter,
    dispatcher: TransportDispatcher,
    mesh_server: Option<MeshHttpServer>,
    mesh_shared: Option<Arc<MeshSharedState>>,
    wakeup: Arc<WakeSignal>,
    gossip_rx: mpsc::Receiver<PeerAnnouncement>,
    probe_tx: mpsc::Sender<(PeerAnnouncement, u64)>,
    probe_rx: mpsc::Receiver<(PeerAnnouncement, u64)>,
    local_peer_rx: mpsc::Receiver<LocalPeerCmd>,
    remote_envelope_tx: mpsc::Sender<(VerifiedCaller, MaildirEnvelope)>,
    remote_envelope_rx: mpsc::Receiver<(VerifiedCaller, MaildirEnvelope)>,
    acl: AclEngine,
    pq_config: Option<Arc<PqServerConfig>>,
    pq_pool: Option<Arc<PqClientPool>>,
    relay_dir_tx: mpsc::Sender<Vec<RelayPeerInfo>>,
    relay_dir_rx: mpsc::Receiver<Vec<RelayPeerInfo>>,
    relay_client: Option<RelayClientHandle>,
    last_relay_connected: bool,
    /// Public remote cluster Relay URLs learned via gossip (`canonical_url -> last_seen_unix_sec`),
    /// persisted on disk with a 7-day TTL. Local loopback aliases and explicitly configured Relays
    /// are intentionally excluded so restarts never duplicate local hubs or resurrect removed URLs.
    discovered_relays: BTreeMap<String, u64>,
    /// Explicitly removed configured Relay URLs that must not be re-added by peer gossip unless
    /// re-added to `hive.toml` by the user.
    excluded_relays: BTreeSet<String>,
    last_advertised_relays: Vec<String>,
    /// Peer IDs learned dynamically via Mesh gossip + last-seen monotonic lease timestamp.
    dynamic_peer_ids: BTreeSet<String>,
    dynamic_peer_last_seen: BTreeMap<String, Instant>,
    /// Subset of `dynamic_peer_ids` whose outbound direct P2P (`anixh://`) path has been verified
    /// via a successful outbound seed gossip or background direct probe.
    verified_direct_peer_ids: BTreeSet<String>,
    /// Reachable `anixh://` endpoints learned transitively via `PeerAnnouncement.known_peers`.
    discovered_p2p_peers: BTreeSet<String>,
    /// Peer IDs learned dynamically from the Relay/DERP directory.
    relay_peer_ids: BTreeSet<String>,
    /// Latest Relay fallback `PeerCard` (`anixr://<node_id>`) per online Relay peer.
    relay_peer_cards: BTreeMap<String, PeerCard>,
    /// Cooldown timestamps for non-blocking opportunistic direct P2P probes (`anixh://<adv>`).
    direct_probe_cooldowns: BTreeMap<String, Instant>,
    /// Local peers dynamically registered in-memory by plugins/sidecars or `HiveReconciler`.
    registered_local_peer_ids: BTreeSet<String>,
    /// Optional TTL lease deadlines for externally registered local peers (auto-evicted on expiry).
    registered_local_peer_deadlines: BTreeMap<String, Instant>,
    /// Bounded idempotency dedup cache (`key -> (recorded_at, exit_code, body)`).
    idempotency_cache: BTreeMap<String, (Instant, i32, String)>,
    /// Active requests carrying an idempotency key (`orig_msg_id -> idempotency_key`).
    inflight_idempotency: BTreeMap<String, String>,
    /// Optional builtin Agent Spawner capability (`cap://spawn.<node_id>` / `cap://spawn.agent`).
    spawner: Option<AgentSpawner>,
    egress: Option<mpsc::SyncSender<(VerifiedCaller, MaildirEnvelope)>>,
    self_revision: u64,
    recent_events: VecDeque<RouteEventRecord>,
    event_seq: u64,
    started_at: Instant,
    last_reload: Instant,
    last_gossip: Option<Instant>,
    last_gossip_failed: bool,
}

impl HiveGateway {
    pub fn open(cfg: DaemonConfig) -> Result<Self, String> {
        Self::open_inner(cfg, None)
    }

    /// Open a gateway whose Mesh HTTP endpoints (`/join.md`, `/v1/*`) will be mounted onto
    /// an external Axum router (e.g. `anix-agent web --hive`) instead of binding a second port.
    pub fn open_embedded(cfg: DaemonConfig, advertise: String) -> Result<Self, String> {
        Self::open_inner(cfg, Some(advertise))
    }

    fn open_inner(
        mut cfg: DaemonConfig,
        embedded_advertise: Option<String>,
    ) -> Result<Self, String> {
        maildir::ensure_maildir(&cfg.inbox_dir)
            .map_err(|e| format!("failed initializing gateway inbox: {e}"))?;
        let reply_inbox_dir = cfg.inbox_dir.join(".hive-replies");
        maildir::ensure_maildir(&reply_inbox_dir)
            .map_err(|e| format!("failed initializing internal reply inbox: {e}"))?;
        let dlq_dir = cfg.inbox_dir.join("dead_letter");
        maildir::ensure_maildir(&dlq_dir)
            .map_err(|e| format!("failed initializing dead-letter queue: {e}"))?;

        let mut router = HiveRouter::new(
            cfg.node_id.clone(),
            RouterConfig {
                max_attempts: cfg.max_attempts,
                default_timeout_ms: cfg.default_timeout_ms,
            },
        );
        let initial_peers =
            registry::load_peers(cfg.peers_file.as_deref(), cfg.peers_dir.as_deref())?;
        for card in initial_peers {
            router.register_peer(card);
        }

        let (gossip_tx, gossip_rx) = mpsc::channel();
        let (probe_tx, probe_rx) = mpsc::channel();
        let (local_peer_tx, local_peer_rx) = mpsc::channel();
        let (remote_envelope_tx, remote_envelope_rx) = mpsc::channel();
        let (relay_dir_tx, relay_dir_rx) = mpsc::channel();
        let wakeup = Arc::new(WakeSignal::new());
        let acl = AclEngine::new(cfg.acl_rules.clone());

        // Auto-populate standard `os` and `arch` labels if not explicitly set.
        cfg.labels
            .entry("os".into())
            .or_insert_with(|| std::env::consts::OS.to_string());
        cfg.labels
            .entry("arch".into())
            .or_insert_with(|| std::env::consts::ARCH.to_string());

        let (mesh_server, mesh_shared) = if let Some(adv) = embedded_advertise {
            let effective_adv = cfg.advertise_addr.clone().unwrap_or(adv);
            cfg.advertise_addr = Some(effective_adv.clone());
            let join_md = match cfg.join_md_path {
                Some(ref path) => fs::read_to_string(path)
                    .map_err(|e| format!("failed reading --join-md `{}`: {e}", path.display()))?,
                None => mesh_http::default_join_markdown(
                    DEFAULT_REPO_URL,
                    &cfg.node_id,
                    &effective_adv,
                    cfg.lan_hint.as_deref(),
                    cfg.token.as_deref(),
                ),
            };
            let shared = MeshSharedState::new(
                cfg.node_id.clone(),
                effective_adv,
                cfg.token.clone(),
                cfg.inbox_dir.clone(),
                reply_inbox_dir.clone(),
                join_md,
                gossip_tx,
                local_peer_tx,
                Arc::clone(&wakeup),
            );
            (None, Some(shared))
        } else if let Some(ref listen) = cfg.listen_addr {
            let join_md = match cfg.join_md_path {
                Some(ref path) => fs::read_to_string(path)
                    .map_err(|e| format!("failed reading --join-md `{}`: {e}", path.display()))?,
                None => {
                    let adv_preview = cfg.advertise_addr.as_deref().unwrap_or(listen.as_str());
                    mesh_http::default_join_markdown(
                        DEFAULT_REPO_URL,
                        &cfg.node_id,
                        adv_preview,
                        cfg.lan_hint.as_deref(),
                        cfg.token.as_deref(),
                    )
                }
            };
            let srv = MeshHttpServer::start(
                listen,
                cfg.node_id.clone(),
                cfg.advertise_addr.clone(),
                cfg.token.clone(),
                cfg.inbox_dir.clone(),
                reply_inbox_dir.clone(),
                join_md,
                gossip_tx,
                local_peer_tx,
                Arc::clone(&wakeup),
            )?;
            let shared = srv.shared();
            (Some(srv), Some(shared))
        } else {
            // Local-only mode: zero open TCP ports, still expose `MeshSharedState` for local
            // daemon topology inspection and dynamic plugin registration.
            let adv = cfg
                .advertise_addr
                .clone()
                .unwrap_or_else(|| format!("local://{}", cfg.node_id));
            let shared = MeshSharedState::new(
                cfg.node_id.clone(),
                adv,
                cfg.token.clone(),
                cfg.inbox_dir.clone(),
                reply_inbox_dir.clone(),
                String::new(),
                gossip_tx,
                local_peer_tx,
                Arc::clone(&wakeup),
            );
            (None, Some(shared))
        };

        let (pq_config, admin_authority, identity_store) = load_pq_auth_for_node(
            &cfg.node_id,
            cfg.identity_dir.as_deref(),
            mesh_shared.clone(),
        );
        let pq_pool = mesh_shared.as_ref().map(|s| s.pq_pool());
        if let Some(ref shared) = mesh_shared {
            shared.set_acl_rules(cfg.acl_rules.clone());
            shared.set_remote_envelope_tx(remote_envelope_tx.clone());
            shared.set_pq_auth(pq_config.clone(), admin_authority, identity_store);
        }

        let effective_init_adv = cfg.advertise_addr.clone().or_else(|| {
            mesh_shared
                .as_ref()
                .map(|s| s.advertise())
                .filter(|a| !a.is_empty() && !a.starts_with("local://"))
        });
        let (discovered_relays, mut excluded_relays) = load_discovered_relays(&cfg.inbox_dir);
        for u in cfg
            .relay_url
            .iter()
            .chain(cfg.extra_relays.iter())
            .filter_map(|r| normalize_relay_url(r))
        {
            excluded_relays.remove(&u);
        }
        let initial_relays = collect_initial_relay_urls(
            cfg.relay_url.as_deref(),
            &cfg.extra_relays,
            &discovered_relays,
            &excluded_relays,
        );
        let relay_client = if initial_relays.is_empty() {
            None
        } else {
            let init_self = RelaySelfInfo {
                node_id: cfg.node_id.clone(),
                advertise_addr: effective_init_adv.clone(),
                direct_reachable: cfg.direct_reachable,
                capabilities: vec![format!("ping.{}", cfg.node_id.to_ascii_lowercase())],
                labels: cfg.labels.clone(),
                taints: cfg.taints.clone(),
            };
            Some(start_relay_pool_pq(
                initial_relays,
                cfg.token.clone(),
                pq_config.clone(),
                init_self,
                cfg.inbox_dir.clone(),
                reply_inbox_dir.clone(),
                Arc::clone(&wakeup),
                relay_dir_tx.clone(),
                Some(remote_envelope_tx.clone()),
                mesh_shared.clone(),
            ))
        };
        if let Some(ref shared) = mesh_shared {
            shared.set_relay_client(relay_client.clone());
        }

        let dispatcher = TransportDispatcher::new(cfg.plugins_dir.clone(), cfg.token.clone())
            .with_local_node_id(cfg.node_id.clone())
            .with_pq(pq_config.clone(), pq_pool.clone())
            .with_relay(relay_client.clone());
        let now = Instant::now();
        let mut gw = Self {
            cfg,
            reply_inbox_dir,
            dlq_dir,
            router,
            dispatcher,
            mesh_server,
            mesh_shared,
            wakeup,
            gossip_rx,
            probe_tx,
            probe_rx,
            local_peer_rx,
            remote_envelope_tx,
            remote_envelope_rx,
            acl,
            pq_config,
            pq_pool,
            relay_dir_tx,
            relay_dir_rx,
            relay_client,
            last_relay_connected: false,
            discovered_relays,
            excluded_relays,
            last_advertised_relays: Vec::new(),
            dynamic_peer_ids: BTreeSet::new(),
            dynamic_peer_last_seen: BTreeMap::new(),
            verified_direct_peer_ids: BTreeSet::new(),
            discovered_p2p_peers: BTreeSet::new(),
            relay_peer_ids: BTreeSet::new(),
            relay_peer_cards: BTreeMap::new(),
            direct_probe_cooldowns: BTreeMap::new(),
            registered_local_peer_ids: BTreeSet::new(),
            registered_local_peer_deadlines: BTreeMap::new(),
            idempotency_cache: BTreeMap::new(),
            inflight_idempotency: BTreeMap::new(),
            spawner: None,
            egress: None,
            self_revision: 1,
            recent_events: VecDeque::new(),
            event_seq: 0,
            started_at: now,
            last_reload: now,
            last_gossip: None,
            last_gossip_failed: false,
        };
        gw.last_advertised_relays = gw.collect_shareable_relays();
        gw.refresh_self_announcement();
        gw.publish_topology();
        Ok(gw)
    }

    pub fn mesh_shared(&self) -> Option<Arc<MeshSharedState>> {
        self.mesh_shared.clone()
    }

    /// Attach an in-process [`AgentSpawner`] as a builtin capability of this gateway
    /// (`cap://spawn.<node_id>` and `cap://spawn.agent`) with no separate `spawner-*` peer node.
    pub fn attach_spawner(&mut self, cfg: SpawnerConfig) -> Result<(), String> {
        let shared = self
            .mesh_shared
            .as_ref()
            .ok_or_else(|| "cannot attach builtin spawner without mesh_shared".to_string())?;
        let sp = AgentSpawner::open_embedded(cfg, Arc::clone(shared))?;
        self.spawner = Some(sp);
        self.self_revision = self.self_revision.saturating_add(1);
        self.refresh_self_announcement();
        self.publish_topology();
        Ok(())
    }

    /// Advertise a local provider and serialize incremental turns off the gateway loop.
    pub fn attach_llm_egress(&mut self, provider: impl EgressProvider) -> Result<(), String> {
        let mesh = self.mesh_shared().ok_or("egress requires mesh state")?;
        let (tx, rx) = mpsc::sync_channel::<(VerifiedCaller, MaildirEnvelope)>(32);
        let verbose = self.cfg.verbose;
        thread::Builder::new()
            .name("hive-egress".into())
            .spawn(move || {
                let mut service = LlmEgressService::new(mesh.clone(), provider);
                for (caller, request) in rx {
                    let Some(reply_to) = request.headers.reply_to.as_deref() else {
                        continue;
                    };
                    let (code, body) = service.handle_json(&caller, &request.body);
                    let remote = (!caller.is_local()).then(|| caller.display_id());
                    deliver_reply_envelope(
                        reply_to,
                        request.message_id(),
                        &mesh.node_id,
                        code,
                        &body,
                        request.headers.extra.get(KEY_TRACE_ID).map(String::as_str),
                        MessageKind::Reply,
                        mesh.pq_config().as_deref(),
                        Some(&mesh.pq_pool()),
                        mesh.relay_client().as_ref(),
                        remote,
                        verbose,
                    );
                }
            })
            .map_err(|e| e.to_string())?;
        self.egress = Some(tx);
        self.self_revision = self.self_revision.saturating_add(1);
        self.refresh_self_announcement();
        self.publish_topology();
        Ok(())
    }

    pub fn router(&self) -> &HiveRouter {
        &self.router
    }

    pub fn router_mut(&mut self) -> &mut HiveRouter {
        &mut self.router
    }

    pub fn reply_inbox_dir(&self) -> &Path {
        &self.reply_inbox_dir
    }

    pub fn mesh_local_addr(&self) -> Option<SocketAddr> {
        self.mesh_server.as_ref().map(MeshHttpServer::local_addr)
    }

    pub fn mesh_advertise(&self) -> Option<String> {
        self.mesh_shared
            .as_ref()
            .map(|s| s.advertise())
            .or_else(|| self.cfg.advertise_addr.clone())
    }

    pub fn dlq_dir(&self) -> &Path {
        &self.dlq_dir
    }

    fn now_ms(&self) -> u64 {
        self.started_at.elapsed().as_millis() as u64
    }

    fn epoch_ms() -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0)
    }

    fn next_hop_id() -> String {
        format!("hop_{}", Uuid::new_v4().simple())
    }

    /// Run one full poll/gossip/route/reply/timeout tick. Returns number of events processed.
    pub fn step_once(&mut self) -> usize {
        let mut processed = 0usize;
        let mut topology_changed = false;

        // 0. Drive builtin spawner (reap dead child agents & tick in-process echo peers).
        if let Some(ref mut sp) = self.spawner {
            let sp_events = sp.step_embedded();
            if sp_events > 0 {
                processed += sp_events;
                topology_changed = true;
            }
        }

        // 0a. Ingest inbound gossip announcements (silent on unchanged keepalives).
        let mut transitive_discovered = false;
        let mut inbound_peer_changed = false;
        while let Ok(ann) = self.gossip_rx.try_recv() {
            let (changed, new_hints) = self.upsert_dynamic_peer(ann, "inbound");
            if changed {
                topology_changed = true;
                inbound_peer_changed = true;
            }
            if new_hints {
                transitive_discovered = true;
            }
        }
        while let Ok((ann, rtt_ms)) = self.probe_rx.try_recv() {
            let peer_id = ann.node_id.clone();
            let (changed, new_hints) = self.upsert_dynamic_peer(ann, "probe");
            self.router.record_probe_latency(&peer_id, rtt_ms);
            if changed {
                topology_changed = true;
                inbound_peer_changed = true;
            }
            if new_hints {
                transitive_discovered = true;
            }
        }
        if inbound_peer_changed {
            self.refresh_self_announcement();
            transitive_discovered = true;
        }

        // 0a2. Apply dynamic local peer registrations (with optional TTL leases) & hot-reloads.
        let mut local_caps_changed = false;
        while let Ok(cmd) = self.local_peer_rx.try_recv() {
            match cmd {
                LocalPeerCmd::Register { card, ttl_secs } => {
                    let id = card.id.clone();
                    self.dynamic_peer_ids.remove(&id);
                    self.verified_direct_peer_ids.remove(&id);
                    self.relay_peer_ids.remove(&id);
                    self.registered_local_peer_ids.insert(id.clone());
                    if let Some(secs) = ttl_secs.filter(|&s| s > 0) {
                        self.registered_local_peer_deadlines
                            .insert(id.clone(), Instant::now() + Duration::from_secs(secs));
                    } else {
                        self.registered_local_peer_deadlines.remove(&id);
                    }
                    let prev = self
                        .router
                        .peer_states()
                        .into_iter()
                        .find(|st| st.card.id == id)
                        .map(|st| st.card.clone());
                    if prev.as_ref() != Some(&card) {
                        self.router.register_peer(card);
                        topology_changed = true;
                        local_caps_changed = true;
                    }
                }
                LocalPeerCmd::Unregister(id) => {
                    self.registered_local_peer_ids.remove(&id);
                    self.registered_local_peer_deadlines.remove(&id);
                    if self.router.remove_peer(&id) {
                        topology_changed = true;
                        local_caps_changed = true;
                    }
                }
                LocalPeerCmd::ReloadNetwork(reload) => {
                    self.apply_network_reload(*reload);
                    topology_changed = true;
                    local_caps_changed = true;
                }
            }
        }
        // Expire any TTL-leased external service registrations whose heartbeat elapsed.
        if !self.registered_local_peer_deadlines.is_empty() {
            let now = Instant::now();
            let expired_local: Vec<String> = self
                .registered_local_peer_deadlines
                .iter()
                .filter(|(_, dl)| now >= **dl)
                .map(|(id, _)| id.clone())
                .collect();
            for id in expired_local {
                self.registered_local_peer_deadlines.remove(&id);
                self.registered_local_peer_ids.remove(&id);
                if self.router.remove_peer(&id) {
                    topology_changed = true;
                    local_caps_changed = true;
                }
            }
        }

        // 0a3. Apply live Relay/DERP directory snapshots (instant add/update/disconnect eviction).
        while let Ok(peers) = self.relay_dir_rx.try_recv() {
            if self.apply_relay_directory(peers) {
                topology_changed = true;
            }
        }
        // Refresh `last_seen` timestamps for actively connected learned Relays (throttled to 1h),
        // evict any local loopback aliases that may have leaked into older caches, and re-gossip
        // immediately whenever our shareable Relay set changes.
        let now_sec = unix_now_secs();
        let mut cache_dirty = false;
        if let Some(ref rc) = self.relay_client {
            let stale_aliases: Vec<String> = self
                .discovered_relays
                .keys()
                .filter(|u| rc.is_local_alias(u))
                .cloned()
                .collect();
            for alias in stale_aliases {
                self.discovered_relays.remove(&alias);
                cache_dirty = true;
            }
            for st in rc.relay_statuses() {
                if st.connected
                    && let Some(ts) = self.discovered_relays.get_mut(&st.url)
                    && now_sec.saturating_sub(*ts) >= 3600
                {
                    *ts = now_sec;
                    cache_dirty = true;
                }
            }
        }
        let expired_urls = prune_expired_relays(&mut self.discovered_relays, now_sec);
        if !expired_urls.is_empty() {
            cache_dirty = true;
            if let Some(ref rc) = self.relay_client {
                for url in &expired_urls {
                    if !self.is_configured_relay(url) {
                        rc.remove_relay(url);
                    }
                }
            }
        }
        if cache_dirty {
            save_discovered_relays(
                &self.cfg.inbox_dir,
                &self.discovered_relays,
                &self.excluded_relays,
            );
        }

        let current_relays = self.collect_shareable_relays();
        if current_relays != self.last_advertised_relays {
            self.last_advertised_relays = current_relays;
            self.refresh_self_announcement();
            topology_changed = true;
            transitive_discovered = true;
        }
        let cur_relay_conn = self
            .relay_client
            .as_ref()
            .is_some_and(RelayClientHandle::is_connected);
        if cur_relay_conn != self.last_relay_connected {
            self.last_relay_connected = cur_relay_conn;
            topology_changed = true;
        }

        // 0b. Periodic local peer file hot-reload; if local peers/caps changed, bump revision
        //     and immediately push delta to remote seeds & relay.
        if self.last_reload.elapsed() >= Duration::from_millis(self.cfg.reload_interval_ms) {
            if self.reload_peers() {
                topology_changed = true;
                local_caps_changed = true;
            }
            self.last_reload = Instant::now();
        }
        if local_caps_changed {
            self.self_revision = self.self_revision.saturating_add(1);
            self.refresh_self_announcement();
        }

        // 0c. Expire stale dynamic peer leases (e.g. remote host shut down cleanly or crashed).
        if self.expire_dynamic_leases() {
            topology_changed = true;
        }

        // 0d. Event-driven immediate push on local change or transitive peer discovery, fast retry
        //     (1.5s) while a seed is unreachable during startup/restart, OR silent 30s keepalive.
        let has_gossip_targets = !self.cfg.seeds.is_empty()
            || !self.dynamic_peer_ids.is_empty()
            || !self.discovered_p2p_peers.is_empty();
        let relay_connected = self
            .relay_client
            .as_ref()
            .is_some_and(RelayClientHandle::is_connected);
        let retry_interval = if self.last_gossip_failed && !relay_connected {
            Duration::from_millis(self.cfg.gossip_interval_ms.min(1_500))
        } else {
            Duration::from_millis(self.cfg.gossip_interval_ms)
        };
        let gossip_due = has_gossip_targets
            && (local_caps_changed
                || transitive_discovered
                || match self.last_gossip {
                    None => !self.cfg.seeds.is_empty() || !self.discovered_p2p_peers.is_empty(),
                    Some(t) => t.elapsed() >= retry_interval,
                });
        if gossip_due {
            let (changed, any_failed) = self.run_seed_gossip();
            if changed {
                topology_changed = true;
            }
            self.last_gossip_failed = any_failed;
            self.last_gossip = Some(Instant::now());
        }

        let reply_ep = self.reply_inbox_dir.display().to_string();

        // 1. Drain downstream replies first so completed hops free concurrency slots immediately.
        if let Ok(replies) = maildir::claim_new(&self.reply_inbox_dir) {
            for claimed in replies {
                processed += 1;
                let now_ms = self.now_ms();
                let action = self.router.handle_reply(
                    claimed.envelope,
                    Self::next_hop_id(),
                    &reply_ep,
                    now_ms,
                );
                self.execute_reply_action(action);
                maildir::archive_done(&self.reply_inbox_dir, &claimed.filename);
            }
        }

        // 2. Expire any timed-out hops and auto-reroute them.
        let now_ms = self.now_ms();
        let expired = self
            .router
            .expire_timeouts(now_ms, Self::next_hop_id, &reply_ep);
        for action in expired {
            processed += 1;
            self.execute_reply_action(action);
        }

        // 3a. Drain verified remote network / Relay envelopes first (preserving cryptographic `VerifiedCaller`).
        let mut remote_batch = Vec::new();
        while let Ok(item) = self.remote_envelope_rx.try_recv() {
            remote_batch.push(item);
        }
        for (caller, envelope) in remote_batch {
            if self
                .mesh_shared
                .as_ref()
                .is_some_and(|state| state.caller_revoked(&caller))
            {
                continue;
            }
            processed += 1;
            self.process_inbound_envelope(caller, envelope, &reply_ep, &mut topology_changed);
        }

        // 3b. Drain new local inbound requests (and cancel frames) from the gateway Maildir (`LocalAdmin`).
        if let Ok(inbound) = maildir::claim_new(&self.cfg.inbox_dir) {
            for claimed in inbound {
                processed += 1;
                self.process_inbound_envelope(
                    VerifiedCaller::LocalAdmin,
                    claimed.envelope,
                    &reply_ep,
                    &mut topology_changed,
                );
                maildir::archive_done(&self.cfg.inbox_dir, &claimed.filename);
            }
        }

        if processed > 0 || topology_changed {
            self.publish_topology();
        }

        processed
    }

    fn process_inbound_envelope(
        &mut self,
        caller: VerifiedCaller,
        mut envelope: MaildirEnvelope,
        reply_ep: &str,
        topology_changed: &mut bool,
    ) {
        if MessageKind::from_headers(&envelope.headers) == MessageKind::Cancel {
            let target_id = envelope
                .headers
                .extra
                .get(KEY_CANCEL_TARGET)
                .cloned()
                .or_else(|| envelope.headers.in_reply_to.clone())
                .unwrap_or_default();
            if !target_id.is_empty()
                && let Some(cancel_action) =
                    self.router.cancel_inflight(&target_id, Self::next_hop_id())
            {
                self.inflight_idempotency
                    .remove(&cancel_action.original_message_id);
                self.record_event(
                    "cancel",
                    target_id.clone(),
                    Some(cancel_action.peer_id.clone()),
                    Some(130),
                    format!("hop={}", cancel_action.hop_message_id),
                );
                let _ = self.dispatcher.deliver_to_peer(
                    &cancel_action.peer_id,
                    &cancel_action.endpoint,
                    &cancel_action.cancel_envelope,
                    5_000,
                );
                if let Some(ref rt) = cancel_action.reply_to {
                    self.deliver_reply_to(
                        rt,
                        &cancel_action.original_message_id,
                        &self.cfg.node_id,
                        130,
                        "[anix-hive] request canceled",
                        cancel_action.trace_id.as_deref(),
                        MessageKind::Reply,
                    );
                }
            }
            return;
        }

        // Never trust self-declared `Anix-From` on remote envelopes: stamp verified caller identity!
        if !caller.is_local() {
            envelope.headers.from = Some(caller.display_id().to_owned());
            if let Some(action) = mesh_http::action_for_envelope(&envelope, &self.cfg.node_id) {
                let effective_acl = self
                    .mesh_shared
                    .as_ref()
                    .map(|s| s.acl_engine())
                    .unwrap_or_else(|| self.acl.clone());
                let self_target = self
                    .mesh_shared
                    .as_ref()
                    .and_then(|s| s.local_node_target());
                let dec = effective_acl.check_for_target(&caller, self_target.as_ref(), &action);
                if !dec.allowed {
                    let orig_id = envelope.message_id().to_string();
                    let target_uri = envelope
                        .headers
                        .extra
                        .get("to")
                        .cloned()
                        .unwrap_or_default();
                    self.record_event(
                        "acl_denied",
                        target_uri,
                        Some(caller.display_id().to_owned()),
                        Some(77),
                        dec.reason.clone(),
                    );
                    if let Some(ref rt) = envelope.headers.reply_to {
                        self.deliver_reply_to(
                            rt,
                            &orig_id,
                            &self.cfg.node_id,
                            77,
                            &format!("[anix-hive] ACL denied: {}", dec.reason),
                            envelope.headers.extra.get(KEY_TRACE_ID).map(String::as_str),
                            MessageKind::Reply,
                        );
                    }
                    *topology_changed = true;
                    return;
                }
            }
        }

        // Auto-assign `Anix-X-Trace-Id` on ingress when caller omitted it.
        let trace_id = envelope
            .headers
            .extra
            .entry(KEY_TRACE_ID.into())
            .or_insert_with(|| format!("tr-{}", &Uuid::new_v4().simple().to_string()[..12]))
            .clone();

        // Egress replies contain caller-private history. Never consult the shared
        // idempotency cache or allow remote requests to select a local Maildir.
        if let Some(queue) = &self.egress
            && let Ok(meta) = RoutingMeta::from_headers(&envelope.headers)
            && egress::is_target(&meta.target, &self.cfg.node_id, &envelope.body)
            && !meta
                .exclude
                .iter()
                .any(|e| e.eq_ignore_ascii_case(&self.cfg.node_id))
        {
            if !caller.is_local()
                && !envelope.headers.reply_to.as_deref().is_some_and(|rt| {
                    rt.strip_prefix("anixr-reply://") == Some(caller.display_id())
                        || rt.starts_with("anixh://")
                        || rt.starts_with("http://")
                })
            {
                return;
            }
            if let Err(
                mpsc::TrySendError::Full((_, request))
                | mpsc::TrySendError::Disconnected((_, request)),
            ) = queue.try_send((caller, envelope))
                && let Some(ref rt) = request.headers.reply_to
            {
                self.deliver_reply_to(
                    rt,
                    request.message_id(),
                    &self.cfg.node_id,
                    75,
                    "egress unavailable",
                    Some(&trace_id),
                    MessageKind::Reply,
                );
            }
            return;
        }

        // Deduplicate non-idempotent requests by `Anix-X-Idempotency-Key`.
        if let Some(idem_key) = envelope
            .headers
            .extra
            .get(KEY_IDEMPOTENCY_KEY)
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
        {
            self.prune_idempotency_cache();
            if let Some((_, cached_code, cached_body)) =
                self.idempotency_cache.get(&idem_key).cloned()
            {
                let orig_id = envelope.message_id().to_string();
                self.record_event(
                    "idempotent_hit",
                    envelope
                        .headers
                        .extra
                        .get("to")
                        .cloned()
                        .unwrap_or_default(),
                    Some(self.cfg.node_id.clone()),
                    Some(cached_code),
                    format!("key={idem_key} trace={trace_id}"),
                );
                if let Some(ref rt) = envelope.headers.reply_to {
                    self.deliver_reply_to(
                        rt,
                        &orig_id,
                        &self.cfg.node_id,
                        cached_code,
                        &cached_body,
                        Some(&trace_id),
                        MessageKind::Reply,
                    );
                }
                return;
            }
            self.inflight_idempotency
                .insert(envelope.message_id().to_string(), idem_key);
        }

        // Handle builtin capabilities (`cap://notify.*`, `cap://exec.*`, `cap://spawn.*`)
        // directly in memory when targeting this node (all already ACL-verified above!).
        if let Ok(meta) = RoutingMeta::from_headers(&envelope.headers)
            && let LogicalTarget::Capability(ref cap) = meta.target
        {
            let cap_lower = cap.to_ascii_lowercase();
            let node_lower = self.cfg.node_id.to_ascii_lowercase();
            let is_self_excluded = meta
                .exclude
                .iter()
                .any(|e| e.eq_ignore_ascii_case(&self.cfg.node_id));

            // 1. Builtin passive notification inbox (`cap://notify.<self>` or `cap://notify`).
            //    Cryptographically stamps `VerifiedCaller` and NEVER auto-executes!
            let self_notify = format!("notify.{node_lower}");
            if !is_self_excluded && (cap_lower == self_notify || cap_lower == "notify") {
                let orig_id = envelope.message_id().to_string();
                let reply_to = envelope.headers.reply_to.clone();
                let payload = NotifyPayload::parse_body(&envelope.body);
                let rec = NotificationRecord::from_caller(&caller, payload);
                let stored = if let Some(ref shared) = self.mesh_shared {
                    let s = shared.notifications().push(rec);
                    if let Ok(ev) = serde_json::to_string(&serde_json::json!({
                        "event": "notification",
                        "notification": s,
                    })) {
                        shared.broadcast_sse_json(ev);
                    }
                    s
                } else {
                    rec
                };
                let reply_body = serde_json::json!({
                    "ok": true,
                    "id": stored.id,
                    "node_id": self.cfg.node_id,
                    "from_node": stored.from_node,
                    "trust": stored.trust,
                    "status": "queued_for_human_review",
                })
                .to_string();
                self.record_event(
                    "notify_inbox",
                    meta.target.to_uri(),
                    Some(stored.from_node.clone()),
                    Some(0),
                    format!("id={} trust={} trace={trace_id}", stored.id, stored.trust),
                );
                if let Some(idem_key) = self.inflight_idempotency.remove(&orig_id) {
                    self.idempotency_cache
                        .insert(idem_key, (Instant::now(), 0, reply_body.clone()));
                }
                if let Some(ref rt) = reply_to {
                    self.deliver_reply_to(
                        rt,
                        &orig_id,
                        &self.cfg.node_id,
                        0,
                        &reply_body,
                        Some(&trace_id),
                        MessageKind::Reply,
                    );
                }
                *topology_changed = true;
                return;
            }

            // 2. Builtin lightweight remote command/build executor (`cap://exec.<self>` or `cap://exec`).
            //    Runs asynchronously on a worker thread so the gateway loop never blocks.
            let self_exec = format!("exec.{node_lower}");
            if !is_self_excluded && (cap_lower == self_exec || cap_lower == "exec") {
                let orig_id = envelope.message_id().to_string();
                let reply_to = envelope.headers.reply_to.clone();
                let exec_req = ExecRequest::parse_body(&envelope.body);
                self.record_event(
                    "local_exec",
                    meta.target.to_uri(),
                    Some(caller.display_id().to_owned()),
                    None,
                    format!("msg={orig_id} trace={trace_id}"),
                );
                let node_id = self.cfg.node_id.clone();
                let caller_node = match &caller {
                    VerifiedCaller::RemoteNode { node_id, .. } => Some(node_id.clone()),
                    VerifiedCaller::LocalAdmin => None,
                };
                let pq_cfg = self.pq_config.clone();
                let pq_pool = self.pq_pool.clone();
                let relay_client = self.relay_client.clone();
                let trace_clone = trace_id.clone();
                let verbose = self.cfg.verbose;
                let _ = std::thread::Builder::new()
                    .name(format!("hive-exec-{node_lower}"))
                    .spawn(move || {
                        let (exit_code, reply_body) = execute_builtin_command(&node_id, &exec_req);
                        if let Some(ref rt) = reply_to {
                            deliver_reply_envelope(
                                rt,
                                &orig_id,
                                &node_id,
                                exit_code,
                                &reply_body,
                                Some(&trace_clone),
                                MessageKind::Reply,
                                pq_cfg.as_deref(),
                                pq_pool.as_deref(),
                                relay_client.as_ref(),
                                caller_node.as_deref(),
                                verbose,
                            );
                        }
                    });
                *topology_changed = true;
                return;
            }

            // 3. Builtin spawner capability (`cap://spawn.<self>` or `cap://spawn.agent`).
            let self_spawn = format!("spawn.{node_lower}");
            if self.spawner.is_some()
                && !is_self_excluded
                && (cap_lower == self_spawn || cap_lower == "spawn.agent")
            {
                let orig_id = envelope.message_id().to_string();
                let reply_to = envelope.headers.reply_to.clone();
                let (exit_code, reply_body) = self
                    .spawner
                    .as_mut()
                    .expect("checked is_some")
                    .handle_control_json(&envelope.body);
                self.record_event(
                    "local_self",
                    meta.target.to_uri(),
                    Some(self.cfg.node_id.clone()),
                    Some(exit_code),
                    format!("builtin=spawner msg={orig_id} trace={trace_id}"),
                );
                if let Some(idem_key) = self.inflight_idempotency.remove(&orig_id) {
                    self.idempotency_cache
                        .insert(idem_key, (Instant::now(), exit_code, reply_body.clone()));
                }
                if let Some(ref rt) = reply_to {
                    self.deliver_reply_to(
                        rt,
                        &orig_id,
                        &self.cfg.node_id,
                        exit_code,
                        &reply_body,
                        Some(&trace_id),
                        MessageKind::Reply,
                    );
                }
                *topology_changed = true;
                return;
            }
        }

        let now_ms = self.now_ms();
        let orig_copy = envelope.clone();
        let action = self
            .router
            .route_inbound(envelope, Self::next_hop_id(), reply_ep, now_ms);
        if matches!(action, RouteAction::Reject { .. }) {
            self.inflight_idempotency.remove(orig_copy.message_id());
            if let RouteAction::Reject { ref reason, .. } = action {
                self.archive_dead_letter(&orig_copy, reason);
            }
        }
        self.execute_route_action(action, Some(&trace_id));
    }

    /// Run continuously until `shutdown` becomes `true`, waking immediately on Maildir
    /// filesystem events (`kqueue`/`inotify`) or inbound Mesh HTTP traffic.
    pub fn run_until(&mut self, shutdown: Arc<AtomicBool>) {
        let inbox_new = self.cfg.inbox_dir.join("new");
        let reply_new = self.reply_inbox_dir.join("new");
        let watcher = MultiDirWatcher::watch(&[&inbox_new, &reply_new]).ok();
        #[cfg(unix)]
        if let Some(ref w) = watcher {
            self.wakeup.set_wake_fd(w.wake_fd());
        }
        let fallback_wait = Duration::from_millis(self.cfg.poll_interval_ms.clamp(10, 250));
        while !shutdown.load(Ordering::Relaxed) {
            let n = self.step_once();
            if n == 0 {
                if let Some(ref w) = watcher {
                    w.wait(fallback_wait);
                } else if !self.wakeup.wait_timeout(fallback_wait) {
                    thread::yield_now();
                }
            }
        }
        #[cfg(unix)]
        self.wakeup.set_wake_fd(-1);
        if let Some(ref mut sp) = self.spawner {
            sp.stop_all();
        }
        if let Some(ref relay) = self.relay_client {
            relay.shutdown();
        }
    }

    fn apply_network_reload(&mut self, reload: NetworkReloadConfig) {
        let listen_changed = self.cfg.listen_addr != reload.listen_addr;
        let relay_config_changed = self.cfg.relay_url != reload.relay_url
            || self.cfg.extra_relays != reload.extra_relays
            || self.cfg.token != reload.token
            || self.cfg.identity_dir != reload.identity_dir;
        let old_pq_key = self.pq_config.as_ref().map(|c| {
            (
                c.cert.payload.cluster_fp.clone(),
                c.cert.payload.serial,
                c.cert.payload.node_id.clone(),
            )
        });

        let old_configured_relays: BTreeSet<String> = self
            .cfg
            .relay_url
            .iter()
            .chain(self.cfg.extra_relays.iter())
            .filter_map(|u| normalize_relay_url(u))
            .collect();

        self.cfg.listen_addr = reload.listen_addr;
        self.cfg.advertise_addr = reload.advertise_addr;
        self.cfg.token = reload.token;
        self.cfg.seeds = reload.seeds;
        self.cfg.relay_url = reload.relay_url;
        self.cfg.extra_relays = reload.extra_relays;
        self.cfg.direct_reachable = reload.direct_reachable;

        // If the user explicitly removed a configured Relay URL, evict it from the learned cache
        // and record it in `excluded_relays` so peer gossip does not immediately resurrect it.
        // If they re-added a URL to config, clear any prior exclusion.
        if relay_config_changed {
            let new_configured_relays: BTreeSet<String> = self
                .cfg
                .relay_url
                .iter()
                .chain(self.cfg.extra_relays.iter())
                .filter_map(|u| normalize_relay_url(u))
                .collect();
            let mut cache_updated = false;
            for added in &new_configured_relays {
                if self.excluded_relays.remove(added) {
                    cache_updated = true;
                }
            }
            for removed in old_configured_relays.difference(&new_configured_relays) {
                if self.discovered_relays.remove(removed).is_some() {
                    cache_updated = true;
                }
                if is_public_relay_url(removed) && self.excluded_relays.insert(removed.clone()) {
                    cache_updated = true;
                }
            }
            if cache_updated {
                save_discovered_relays(
                    &self.cfg.inbox_dir,
                    &self.discovered_relays,
                    &self.excluded_relays,
                );
            }
        }
        self.cfg.identity_dir = reload.identity_dir;
        self.cfg.acl_rules = reload.acl_rules;
        self.acl = AclEngine::new(self.cfg.acl_rules.clone());
        let (pq_config, admin_authority, identity_store) = load_pq_auth_for_node(
            &self.cfg.node_id,
            self.cfg.identity_dir.as_deref(),
            self.mesh_shared.clone(),
        );
        let new_pq_key = pq_config.as_ref().map(|c| {
            (
                c.cert.payload.cluster_fp.clone(),
                c.cert.payload.serial,
                c.cert.payload.node_id.clone(),
            )
        });
        let pq_changed = old_pq_key != new_pq_key;
        let relay_changed = relay_config_changed || pq_changed;
        if pq_changed {
            if let Some(ref pool) = self.pq_pool {
                pool.clear();
            }
            self.verified_direct_peer_ids.clear();
            self.direct_probe_cooldowns.clear();
        }
        self.pq_config = pq_config.clone();
        self.cfg.labels = reload.labels;
        self.cfg
            .labels
            .entry("os".into())
            .or_insert_with(|| std::env::consts::OS.to_string());
        self.cfg
            .labels
            .entry("arch".into())
            .or_insert_with(|| std::env::consts::ARCH.to_string());
        self.cfg.taints = reload.taints;

        if let Some(ref shared) = self.mesh_shared {
            shared.set_token(self.cfg.token.clone());
            shared.set_acl_rules(self.cfg.acl_rules.clone());
            shared.set_pq_auth(pq_config.clone(), admin_authority, identity_store);
            let new_adv = self
                .cfg
                .advertise_addr
                .clone()
                .or_else(|| self.cfg.listen_addr.clone())
                .unwrap_or_else(|| format!("local://{}", self.cfg.node_id));
            shared.set_advertise(new_adv);

            if listen_changed {
                // Drop old listener first so rebinding the same port succeeds cleanly.
                self.mesh_server = None;
                if let Some(ref listen) = self.cfg.listen_addr {
                    match MeshHttpServer::start_with_shared(listen, Arc::clone(shared)) {
                        Ok(srv) => {
                            if self.cfg.advertise_addr.is_none() {
                                shared.set_advertise(srv.local_addr().to_string());
                            }
                            self.mesh_server = Some(srv);
                        }
                        Err(err) => {
                            eprintln!(
                                "[anix-hive:{}] hot-reload failed binding `{listen}`: {err}",
                                self.cfg.node_id
                            );
                        }
                    }
                }
            }
        }

        if relay_changed {
            if let Some(old_relay) = self.relay_client.take() {
                old_relay.shutdown();
            }
            self.last_relay_connected = false;
            // Clear stale relay-only peers when switching/removing relay.
            let old_relay_ids: Vec<String> = self.relay_peer_ids.iter().cloned().collect();
            for id in old_relay_ids {
                self.relay_peer_ids.remove(&id);
                self.relay_peer_cards.remove(&id);
                if !self.dynamic_peer_ids.contains(&id) {
                    self.router.remove_peer(&id);
                }
            }
            let all_relays = collect_initial_relay_urls(
                self.cfg.relay_url.as_deref(),
                &self.cfg.extra_relays,
                &self.discovered_relays,
                &self.excluded_relays,
            );
            if !all_relays.is_empty() {
                let ann = self.current_announcement();
                let adv = self.relay_advertise_addr();
                let init_self = RelaySelfInfo {
                    node_id: self.cfg.node_id.clone(),
                    advertise_addr: adv.clone(),
                    direct_reachable: self.cfg.direct_reachable,
                    capabilities: ann.capabilities,
                    labels: ann.labels,
                    taints: ann.taints,
                };
                self.relay_client = Some(start_relay_pool_pq(
                    all_relays,
                    self.cfg.token.clone(),
                    self.pq_config.clone(),
                    init_self,
                    self.cfg.inbox_dir.clone(),
                    self.reply_inbox_dir.clone(),
                    Arc::clone(&self.wakeup),
                    self.relay_dir_tx.clone(),
                    Some(self.remote_envelope_tx.clone()),
                    self.mesh_shared.clone(),
                ));
            }
            if let Some(ref shared) = self.mesh_shared {
                shared.set_relay_client(self.relay_client.clone());
            }
        }

        self.dispatcher.set_mesh_token(self.cfg.token.clone());
        self.dispatcher
            .set_pq(self.pq_config.clone(), self.pq_pool.clone());
        self.dispatcher.set_relay(self.relay_client.clone());
        self.last_gossip = None;
        self.last_gossip_failed = false;
        self.self_revision = self.self_revision.saturating_add(1);
        self.refresh_self_announcement();
        self.record_event(
            "reload",
            "",
            Some(self.cfg.node_id.clone()),
            Some(0),
            format!(
                "listen={} seeds={} relay={}",
                self.cfg.listen_addr.as_deref().unwrap_or("none"),
                self.cfg.seeds.len(),
                self.cfg.relay_url.as_deref().unwrap_or("none")
            ),
        );
    }

    fn prune_idempotency_cache(&mut self) {
        self.idempotency_cache
            .retain(|_, (ts, _, _)| ts.elapsed() < IDEMPOTENCY_TTL);
        while self.idempotency_cache.len() > MAX_IDEMPOTENCY_ENTRIES {
            if let Some(oldest_key) = self
                .idempotency_cache
                .iter()
                .min_by_key(|(_, (ts, _, _))| *ts)
                .map(|(k, _)| k.clone())
            {
                self.idempotency_cache.remove(&oldest_key);
            } else {
                break;
            }
        }
    }

    fn archive_dead_letter(&self, original: &MaildirEnvelope, reason: &str) {
        let mut dlq_env = original.clone();
        dlq_env
            .headers
            .extra
            .insert("dlq-reason".into(), reason.to_owned());
        let _ = maildir::deliver_maildir(&self.dlq_dir, &dlq_env);
    }

    fn dlq_count(&self) -> usize {
        fs::read_dir(self.dlq_dir.join("new"))
            .ok()
            .map(|rd| {
                rd.filter_map(Result::ok)
                    .filter(|e| e.path().is_file())
                    .count()
            })
            .unwrap_or(0)
    }

    fn current_announcement(&self) -> PeerAnnouncement {
        let mut caps: BTreeSet<String> = BTreeSet::new();
        let node_lower = self.cfg.node_id.to_ascii_lowercase();
        caps.insert(format!("ping.{node_lower}"));
        caps.insert(format!("exec.{node_lower}"));
        caps.insert(format!("notify.{node_lower}"));
        if self.egress.is_some() {
            caps.insert(egress::CAPABILITY.into());
        }
        if self.spawner.is_some() {
            caps.insert("spawn.agent".into());
            caps.insert(format!("spawn.{node_lower}"));
        }
        let mut known_peers: Vec<KnownPeerHint> = Vec::new();
        for st in self.router.peer_states() {
            if !st.card.enabled {
                continue;
            }
            if !self.dynamic_peer_ids.contains(&st.card.id)
                && !self.relay_peer_ids.contains(&st.card.id)
            {
                for c in &st.card.capabilities {
                    caps.insert(c.to_ascii_lowercase());
                }
            } else if (self.dynamic_peer_ids.contains(&st.card.id)
                || self.relay_peer_ids.contains(&st.card.id))
                && known_peers.len() < MAX_KNOWN_PEER_HINTS
            {
                let ep = st.card.endpoint.as_str();
                if ep.starts_with("anixh://") {
                    known_peers.push(KnownPeerHint {
                        node_id: st.card.id.clone(),
                        advertise: ep.to_string(),
                    });
                }
            }
        }
        let known_relays = self.collect_shareable_relays();
        let advertised_relay = known_relays.first().cloned();
        PeerAnnouncement {
            node_id: self.cfg.node_id.clone(),
            advertise: self
                .mesh_advertise()
                .unwrap_or_else(|| self.cfg.node_id.clone()),
            revision: self.self_revision,
            capabilities: caps.into_iter().collect(),
            labels: self.cfg.labels.clone(),
            taints: self.cfg.taints.clone(),
            os: std::env::consts::OS.to_string(),
            arch: std::env::consts::ARCH.to_string(),
            known_peers,
            relay_url: advertised_relay,
            known_relays,
        }
    }

    fn collect_shareable_relays(&self) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        let mut push_if_public = |raw: &str| {
            if is_public_relay_url(raw)
                && let Some(norm) = normalize_relay_url(raw)
                && !out.iter().any(|u| u.eq_ignore_ascii_case(&norm))
            {
                out.push(norm);
            }
        };
        if let Some(ref rc) = self.relay_client {
            for u in rc.public_relay_urls() {
                push_if_public(&u);
            }
        }
        if let Some(ref u) = self.cfg.relay_url {
            push_if_public(u);
        }
        for u in &self.cfg.extra_relays {
            push_if_public(u);
        }
        for u in self.discovered_relays.keys() {
            push_if_public(u);
        }
        out
    }

    fn is_configured_relay(&self, canonical: &str) -> bool {
        self.cfg
            .relay_url
            .iter()
            .chain(self.cfg.extra_relays.iter())
            .filter_map(|u| normalize_relay_url(u))
            .any(|u| u.eq_ignore_ascii_case(canonical))
    }

    fn adopt_cluster_relay(&mut self, raw_url: &str) -> bool {
        if !is_public_relay_url(raw_url) {
            return false;
        }
        let Some(url) = normalize_relay_url(raw_url) else {
            return false;
        };
        if self.excluded_relays.contains(&url) {
            return false;
        }
        // Never persist our own local loopback Relay's public alias or an explicitly configured
        // Relay into `discovered-relays.json` (prevents restart hairpin kick-loops and ensures
        // removing a configured Relay from `hive.toml` sticks).
        let is_local_alias = self
            .relay_client
            .as_ref()
            .is_some_and(|rc| rc.is_local_alias(&url));
        let mut newly_learned = false;
        if !is_local_alias && !self.is_configured_relay(&url) {
            let now_sec = unix_now_secs();
            let prev = self.discovered_relays.insert(url.clone(), now_sec);
            newly_learned = prev.is_none();
            if newly_learned || prev.is_some_and(|t| now_sec.saturating_sub(t) >= 3600) {
                save_discovered_relays(
                    &self.cfg.inbox_dir,
                    &self.discovered_relays,
                    &self.excluded_relays,
                );
            }
        }
        if let Some(ref rc) = self.relay_client {
            return rc.add_relay(&url) || newly_learned;
        }
        if self.cfg.relay_url.is_none() {
            self.cfg.relay_url = Some(url.clone());
        }
        let ann_self = self.current_announcement();
        let adv = self.relay_advertise_addr();
        let init_self = RelaySelfInfo {
            node_id: self.cfg.node_id.clone(),
            advertise_addr: adv.clone(),
            direct_reachable: self.cfg.direct_reachable,
            capabilities: ann_self.capabilities,
            labels: ann_self.labels,
            taints: ann_self.taints,
        };
        let handle = start_relay_pool_pq(
            vec![url],
            self.cfg.token.clone(),
            self.pq_config.clone(),
            init_self,
            self.cfg.inbox_dir.clone(),
            self.reply_inbox_dir.clone(),
            Arc::clone(&self.wakeup),
            self.relay_dir_tx.clone(),
            Some(self.remote_envelope_tx.clone()),
            self.mesh_shared.clone(),
        );
        self.dispatcher = self.dispatcher.clone().with_relay(Some(handle.clone()));
        if let Some(ref shared) = self.mesh_shared {
            shared.set_relay_client(Some(handle.clone()));
        }
        self.relay_client = Some(handle);
        true
    }

    fn record_event(
        &mut self,
        kind: &str,
        target: impl Into<String>,
        peer_id: Option<String>,
        exit_code: Option<i32>,
        detail: impl Into<String>,
    ) {
        self.event_seq = self.event_seq.saturating_add(1);
        if self.recent_events.len() >= MAX_RECENT_EVENTS {
            self.recent_events.pop_front();
        }
        self.recent_events.push_back(RouteEventRecord {
            seq: self.event_seq,
            ts_ms: Self::epoch_ms(),
            kind: kind.to_string(),
            node_id: self.cfg.node_id.clone(),
            target: target.into(),
            peer_id,
            exit_code,
            detail: detail.into(),
        });
    }

    fn publish_topology(&self) {
        let Some(ref shared) = self.mesh_shared else {
            return;
        };
        let ann = self.current_announcement();
        let peers = self
            .router
            .peer_states()
            .into_iter()
            .map(|st| TopologyPeerView {
                id: st.card.id.clone(),
                endpoint: st.card.endpoint.as_str().to_string(),
                scheme: st.card.endpoint.scheme().unwrap_or("maildir").to_string(),
                capabilities: st.card.capabilities.clone(),
                labels: st.card.labels.clone(),
                taints: st.card.taints.clone(),
                is_relay: st.card.is_relay,
                dynamic: self.dynamic_peer_ids.contains(&st.card.id)
                    || self.relay_peer_ids.contains(&st.card.id)
                    || self.registered_local_peer_ids.contains(&st.card.id),
                enabled: st.card.enabled,
                cost_tier: st.card.cost_tier,
                max_concurrency: st.card.max_concurrency,
                inflight: st.inflight,
                ewma_latency_ms: st.ewma_latency_ms,
                successes: st.successes,
                failures: st.failures,
                pheromones: self.router.peer_pheromones(&st.card.id),
            })
            .collect();
        shared.update_topology(TopologySnapshot {
            ok: true,
            node_id: self.cfg.node_id.clone(),
            advertise: ann.advertise,
            listen: self
                .mesh_server
                .as_ref()
                .map(|s| s.local_addr().to_string())
                .or_else(|| self.cfg.listen_addr.clone()),
            seeds: self.cfg.seeds.clone(),
            relay_url: self
                .relay_client
                .as_ref()
                .map(RelayClientHandle::relay_url)
                .filter(|u| !u.is_empty())
                .or_else(|| self.cfg.relay_url.clone()),
            relays: self
                .relay_client
                .as_ref()
                .map(RelayClientHandle::relay_statuses)
                .unwrap_or_default(),
            relay_connected: self
                .relay_client
                .as_ref()
                .is_some_and(RelayClientHandle::is_connected),
            workbench_available: shared.has_workbench_web_sock(),
            dlq_count: self.dlq_count(),
            os: std::env::consts::OS.to_string(),
            arch: std::env::consts::ARCH.to_string(),
            uptime_ms: self.now_ms(),
            inflight: self.router.inflight_count(),
            capabilities: ann.capabilities,
            labels: self.cfg.labels.clone(),
            taints: self.cfg.taints.clone(),
            peers,
            recent_events: self.recent_events.iter().cloned().collect(),
        });
    }

    fn refresh_self_announcement(&self) {
        let ann = self.current_announcement();
        if let Some(ref shared) = self.mesh_shared {
            shared.update_capabilities(
                ann.revision,
                ann.advertise.clone(),
                ann.capabilities.clone(),
                ann.labels.clone(),
                ann.taints.clone(),
                ann.known_peers.clone(),
                ann.relay_url.clone(),
                ann.known_relays.clone(),
            );
            if let Some(ref path) = self.cfg.join_md_path
                && let Ok(md) = fs::read_to_string(path)
            {
                shared.update_join_markdown(md);
            }
        }
        if let Some(ref relay) = self.relay_client {
            let adv = self.relay_advertise_addr();
            relay.update_self(RelaySelfInfo {
                node_id: self.cfg.node_id.clone(),
                advertise_addr: adv.clone(),
                direct_reachable: self.cfg.direct_reachable,
                capabilities: ann.capabilities,
                labels: ann.labels,
                taints: ann.taints,
            });
        }
    }

    fn relay_advertise_addr(&self) -> Option<String> {
        self.cfg.advertise_addr.clone().or_else(|| {
            self.mesh_advertise()
                .filter(|a| !a.is_empty() && !a.starts_with("local://"))
        })
    }

    fn spawn_direct_probe(&mut self, peer_id: &str, raw_endpoint: &str) {
        const DIRECT_PROBE_COOLDOWN: Duration = Duration::from_secs(60);

        let Ok(hp) = mesh_http::parse_mesh_host_port(raw_endpoint) else {
            return;
        };
        let direct_ep = format!("anixh://{hp}");
        let my_adv_hp = self
            .mesh_advertise()
            .and_then(|a| mesh_http::parse_mesh_host_port(&a).ok());
        if my_adv_hp.as_deref() == Some(hp.as_str()) {
            return;
        }
        let on_cooldown = self
            .direct_probe_cooldowns
            .get(&direct_ep)
            .is_some_and(|t| t.elapsed() < DIRECT_PROBE_COOLDOWN);
        if on_cooldown {
            return;
        }
        self.direct_probe_cooldowns
            .insert(direct_ep.clone(), Instant::now());
        let mine = self.current_announcement();
        let token = self.cfg.token.clone();
        let pq_cfg = self.pq_config.clone();
        let pq_pool = self.pq_pool.clone();
        let probe_tx = self.probe_tx.clone();
        let wakeup = Arc::clone(&self.wakeup);
        let _ = std::thread::Builder::new()
            .name(format!("hive-probe-{peer_id}"))
            .spawn(move || {
                let t0 = Instant::now();
                if let Ok(remote) = mesh_http::gossip_with_seed_pq_timeout(
                    &direct_ep,
                    token.as_deref(),
                    pq_cfg.as_deref(),
                    pq_pool.as_deref(),
                    &mine,
                    1_500,
                ) {
                    let rtt_ms = (t0.elapsed().as_millis() as u64).max(1);
                    let _ = probe_tx.send((remote, rtt_ms));
                    wakeup.notify();
                }
            });
    }

    fn apply_relay_directory(&mut self, peers: Vec<RelayPeerInfo>) -> bool {
        let mut changed = false;
        let mut fresh_ids = BTreeSet::new();

        for p in peers {
            if p.node_id == self.cfg.node_id || self.registered_local_peer_ids.contains(&p.node_id)
            {
                continue;
            }
            fresh_ids.insert(p.node_id.clone());
            let relay_card = p.to_relay_card();
            self.relay_peer_cards
                .insert(p.node_id.clone(), relay_card.clone());
            self.relay_peer_ids.insert(p.node_id.clone());

            let prev = self
                .router
                .peer_states()
                .into_iter()
                .find(|st| st.card.id == p.node_id)
                .map(|st| st.card.clone());

            let has_active_direct = self.verified_direct_peer_ids.contains(&p.node_id)
                && prev
                    .as_ref()
                    .is_some_and(|c| c.endpoint.as_str().starts_with("anixh://"));

            if has_active_direct {
                // NEVER downgrade an active verified Direct P2P link to `anixr://`!
                // Refresh capabilities/labels while preserving the direct endpoint & cost_tier.
                if let Some(mut kept) = prev {
                    let mut updated = false;
                    if kept.capabilities != relay_card.capabilities {
                        kept.capabilities = relay_card.capabilities;
                        updated = true;
                    }
                    if kept.labels != relay_card.labels {
                        kept.labels = relay_card.labels;
                        updated = true;
                    }
                    if kept.taints != relay_card.taints {
                        kept.taints = relay_card.taints;
                        updated = true;
                    }
                    if updated {
                        self.router.register_peer(kept);
                        changed = true;
                    }
                }
            } else {
                // Immediately route via Relay for 0ms connectivity, then opportunistically probe
                // direct P2P (`anixh://<adv>`) on a background thread (Direct-First upgrade!).
                // Clear any unverified inbound direct entry so `departed` eviction stays accurate.
                self.dynamic_peer_ids.remove(&p.node_id);
                self.dynamic_peer_last_seen.remove(&p.node_id);
                if prev.as_ref() != Some(&relay_card) {
                    self.router.register_peer(relay_card);
                    changed = true;
                }
                if let Some(direct_ep) = p.direct_candidate_endpoint() {
                    self.spawn_direct_probe(&p.node_id, &direct_ep);
                }
            }
        }
        let departed: Vec<String> = self
            .relay_peer_ids
            .iter()
            .filter(|id| !fresh_ids.contains(*id))
            .cloned()
            .collect();
        for id in departed {
            self.relay_peer_ids.remove(&id);
            self.relay_peer_cards.remove(&id);
            if !self.dynamic_peer_ids.contains(&id) && self.router.remove_peer(&id) {
                changed = true;
            }
        }
        changed
    }

    /// Upsert a dynamically discovered remote gateway; returns `(topology_changed, new_transitive_hints)`.
    /// Unchanged periodic keepalives silently refresh `last_seen` with zero log/SSE noise.
    fn upsert_dynamic_peer(&mut self, ann: PeerAnnouncement, direction: &str) -> (bool, bool) {
        if ann.node_id == self.cfg.node_id {
            return (false, false);
        }
        let node_id = ann.node_id.clone();
        let advertise = ann.advertise.clone();
        let revision = ann.revision;
        let known_peers = ann.known_peers.clone();
        let learned_relay = ann.relay_url.clone();
        let learned_relays = ann.known_relays.clone();
        let new_card = ann.into_peer_card();
        let prev = self
            .router
            .peer_states()
            .into_iter()
            .find(|p| p.card.id == node_id)
            .map(|p| p.card.clone());

        let is_non_routable_local = advertise.starts_with("local://");
        let is_verified_outbound = !is_non_routable_local && matches!(direction, "seed" | "probe");
        if is_verified_outbound {
            self.verified_direct_peer_ids.insert(node_id.clone());
        }

        // An inbound gossip only proves `peer -> self`, NOT `self -> peer`. When this peer is
        // already reachable via Relay and we have not yet verified outbound direct reachability,
        // keep `anixr://<node_id>` intact and probe `advertise` asynchronously on a background
        // thread (Direct-First upgrade for LAN/Tailscale peers, zero regression for NAT peers).
        let defer_to_relay = !is_verified_outbound
            && !self.verified_direct_peer_ids.contains(&node_id)
            && self.relay_peer_ids.contains(&node_id);

        let changed = if is_non_routable_local {
            false
        } else if defer_to_relay {
            self.spawn_direct_probe(&node_id, &advertise);
            false
        } else {
            self.dynamic_peer_ids.insert(node_id.clone());
            if is_verified_outbound || !self.verified_direct_peer_ids.contains(&node_id) {
                self.dynamic_peer_last_seen
                    .insert(node_id.clone(), Instant::now());
            }
            if !is_verified_outbound
                && !self.verified_direct_peer_ids.contains(&node_id)
                && self.relay_client.is_some()
            {
                self.spawn_direct_probe(&node_id, &advertise);
            }
            let c = prev.as_ref() != Some(&new_card);
            if c {
                if self.cfg.verbose {
                    let verb = if prev.is_none() { "joined" } else { "updated" };
                    eprintln!(
                        "[anix-hive:{}] peer {verb} ({direction}): `{node_id}` ({advertise}) rev={revision} caps={:?}",
                        self.cfg.node_id, new_card.capabilities
                    );
                }
                self.router.register_peer(new_card);
            }
            c
        };

        // 3+ node P2P transitive discovery: learn reachable `anixh://` hints from remote peers.
        let mut new_hints = false;
        let my_adv = self.mesh_advertise().unwrap_or_default();
        for hint in known_peers.into_iter().take(MAX_KNOWN_PEER_HINTS) {
            if hint.node_id == self.cfg.node_id
                || self.dynamic_peer_ids.contains(&hint.node_id)
                || self.relay_peer_ids.contains(&hint.node_id)
                || self.registered_local_peer_ids.contains(&hint.node_id)
            {
                continue;
            }
            if let Ok(hp) = mesh_http::parse_mesh_host_port(&hint.advertise) {
                let uri = format!("anixh://{hp}");
                if my_adv.ends_with(&hp) {
                    continue;
                }
                if self.discovered_p2p_peers.insert(uri) {
                    new_hints = true;
                }
            }
        }

        // Tailscale-style automatic DERPMap convergence: adopt ALL public cluster Relays
        // advertised by authenticated peers into our live multi-Relay pool with zero manual config.
        for rurl in learned_relays.into_iter().chain(learned_relay) {
            if self.adopt_cluster_relay(&rurl) {
                new_hints = true;
            }
        }
        (changed, new_hints)
    }

    fn expire_dynamic_leases(&mut self) -> bool {
        if self.cfg.peer_lease_timeout_ms == 0 {
            return false;
        }
        let ttl = Duration::from_millis(self.cfg.peer_lease_timeout_ms);
        let expired: Vec<String> = self
            .dynamic_peer_last_seen
            .iter()
            .filter(|(_, seen)| seen.elapsed() >= ttl)
            .map(|(id, _)| id.clone())
            .collect();
        if expired.is_empty() {
            return false;
        }
        for id in expired {
            if let Some(ep) = self
                .router
                .peer_states()
                .into_iter()
                .find(|st| st.card.id == id)
                .map(|st| st.card.endpoint.as_str().to_string())
            {
                self.discovered_p2p_peers.remove(&ep);
            }
            self.dynamic_peer_last_seen.remove(&id);
            self.dynamic_peer_ids.remove(&id);
            self.verified_direct_peer_ids.remove(&id);
            if self.relay_peer_ids.contains(&id)
                && let Some(fallback_card) = self.relay_peer_cards.get(&id).cloned()
            {
                // Seamless Direct -> Relay fallback when direct P2P drops while peer is still on Relay.
                self.router.register_peer(fallback_card);
                if self.cfg.verbose {
                    eprintln!(
                        "[anix-hive:{}] direct peer `{id}` lease expired; falling back to anixr://{id}",
                        self.cfg.node_id
                    );
                }
            } else {
                self.router.remove_peer(&id);
                if self.cfg.verbose {
                    eprintln!(
                        "[anix-hive:{}] peer lease expired (offline): `{id}`",
                        self.cfg.node_id
                    );
                }
            }
        }
        true
    }

    fn run_seed_gossip(&mut self) -> (bool, bool) {
        let mut changed = false;
        let mut any_failed = false;
        let relay_connected = self
            .relay_client
            .as_ref()
            .is_some_and(RelayClientHandle::is_connected);
        let verified_endpoints: BTreeSet<String> = self
            .router
            .peer_states()
            .into_iter()
            .filter(|st| self.verified_direct_peer_ids.contains(&st.card.id))
            .map(|st| st.card.endpoint.as_str().to_string())
            .collect();
        let mine = self.current_announcement();
        let mut targets: BTreeSet<String> = BTreeSet::new();
        let mut async_probe_seeds: Vec<String> = Vec::new();
        for seed in &self.cfg.seeds {
            if relay_connected && !verified_endpoints.contains(seed) {
                // When Relay is already connected, never stall the main gateway loop synchronously
                // dialing an unverified/unreachable seed (e.g. Tailscale seed on a non-Tailscale NAT VM).
                // Probe asynchronously with 1.5s timeout + 60s cooldown instead!
                async_probe_seeds.push(seed.clone());
            } else {
                targets.insert(seed.clone());
            }
        }
        for seed in async_probe_seeds {
            self.spawn_direct_probe("seed", &seed);
        }
        for ep in &self.discovered_p2p_peers {
            targets.insert(ep.clone());
        }
        for st in self.router.peer_states() {
            let should_gossip = self.verified_direct_peer_ids.contains(&st.card.id)
                || (self.relay_client.is_none() && self.dynamic_peer_ids.contains(&st.card.id));
            if should_gossip {
                let ep = st.card.endpoint.as_str();
                if ep.starts_with("anixh://") {
                    targets.insert(ep.to_string());
                }
            }
        }
        let mut failed_discovered = Vec::new();
        let my_adv_hp = self
            .mesh_advertise()
            .and_then(|a| mesh_http::parse_mesh_host_port(&a).ok());
        for target in targets {
            if let Some(ref self_hp) = my_adv_hp
                && mesh_http::parse_mesh_host_port(&target).ok().as_deref()
                    == Some(self_hp.as_str())
            {
                continue;
            }
            let gossip_started = Instant::now();
            match mesh_http::gossip_with_seed_pq(
                &target,
                self.cfg.token.as_deref(),
                self.pq_config.as_deref(),
                self.pq_pool.as_deref(),
                &mine,
            ) {
                Ok(remote) => {
                    let rtt_ms = (gossip_started.elapsed().as_millis() as u64).max(1);
                    let peer_id = remote.node_id.clone();
                    let (peer_changed, _) = self.upsert_dynamic_peer(remote, "seed");
                    self.router.record_probe_latency(&peer_id, rtt_ms);
                    if peer_changed {
                        changed = true;
                    }
                }
                Err(err) => {
                    any_failed = true;
                    if self.discovered_p2p_peers.contains(&target)
                        && !self.cfg.seeds.contains(&target)
                    {
                        failed_discovered.push(target.clone());
                    }
                    if self.cfg.verbose {
                        eprintln!(
                            "[anix-hive:{}] gossip peer `{target}` unreachable: {err}",
                            self.cfg.node_id
                        );
                    }
                }
            }
        }
        for stale in failed_discovered {
            self.discovered_p2p_peers.remove(&stale);
        }
        if changed {
            self.refresh_self_announcement();
        }
        (changed, any_failed)
    }

    fn reload_peers(&mut self) -> bool {
        let Ok(cards) = registry::load_peers(
            self.cfg.peers_file.as_deref(),
            self.cfg.peers_dir.as_deref(),
        ) else {
            return false;
        };
        let mut changed = false;
        let fresh_ids: BTreeSet<String> = cards.iter().map(|c| c.id.clone()).collect();
        let existing_cards: Vec<_> = self
            .router
            .peer_states()
            .into_iter()
            .map(|p| p.card.clone())
            .collect();
        for old in &existing_cards {
            if !fresh_ids.contains(&old.id)
                && !self.dynamic_peer_ids.contains(&old.id)
                && !self.relay_peer_ids.contains(&old.id)
                && !self.registered_local_peer_ids.contains(&old.id)
            {
                self.router.remove_peer(&old.id);
                changed = true;
            }
        }
        for card in cards {
            let prev = existing_cards.iter().find(|c| c.id == card.id);
            if prev != Some(&card) {
                changed = true;
            }
            self.dynamic_peer_ids.remove(&card.id);
            self.router.register_peer(card);
        }
        if changed {
            self.refresh_self_announcement();
        }
        changed
    }

    #[allow(clippy::too_many_arguments)]
    fn deliver_reply_to(
        &self,
        reply_to: &str,
        in_reply_to: &str,
        from: &str,
        exit_code: i32,
        body: &str,
        trace_id: Option<&str>,
        kind: MessageKind,
    ) {
        let fallback_node = self
            .router
            .peer_states()
            .into_iter()
            .find(|p| p.card.endpoint.as_str() == reply_to)
            .map(|p| p.card.id.clone());
        deliver_reply_envelope(
            reply_to,
            in_reply_to,
            from,
            exit_code,
            body,
            trace_id,
            kind,
            self.pq_config.as_deref(),
            self.pq_pool.as_deref(),
            self.relay_client.as_ref(),
            fallback_node.as_deref(),
            self.cfg.verbose,
        );
    }

    fn execute_route_action(&mut self, action: RouteAction, trace_id: Option<&str>) {
        match action {
            RouteAction::LocalSelf {
                target,
                reply_to,
                in_reply_to,
                body,
            } => {
                self.record_event(
                    "local_self",
                    target.to_uri(),
                    Some(self.cfg.node_id.clone()),
                    Some(0),
                    format!(
                        "msg={in_reply_to}{}",
                        trace_id.map(|t| format!(" trace={t}")).unwrap_or_default()
                    ),
                );
                if self.cfg.verbose {
                    eprintln!(
                        "[anix-hive:{}] local-self handled target={} msg={in_reply_to}",
                        self.cfg.node_id,
                        target.to_uri()
                    );
                }
                let reply_body = format!(
                    "pong from {} ({}/{}): {}",
                    self.cfg.node_id,
                    std::env::consts::OS,
                    std::env::consts::ARCH,
                    body
                );
                if let Some(idem_key) = self.inflight_idempotency.remove(&in_reply_to) {
                    self.idempotency_cache
                        .insert(idem_key, (Instant::now(), 0, reply_body.clone()));
                }
                if let Some(ref rt) = reply_to {
                    self.deliver_reply_to(
                        rt,
                        &in_reply_to,
                        &self.cfg.node_id,
                        0,
                        &reply_body,
                        trace_id,
                        MessageKind::Reply,
                    );
                }
            }
            RouteAction::Forward {
                peer_id,
                endpoint,
                hop_message_id,
                envelope,
                timeout_ms,
            } => {
                let target_uri = envelope
                    .headers
                    .extra
                    .get("to")
                    .cloned()
                    .unwrap_or_default();
                self.record_event(
                    "forward",
                    target_uri,
                    Some(peer_id.clone()),
                    None,
                    format!(
                        "hop={hop_message_id} -> {endpoint}{}",
                        trace_id.map(|t| format!(" trace={t}")).unwrap_or_default()
                    ),
                );
                if self.cfg.verbose {
                    eprintln!(
                        "[anix-hive:{}] forward hop={hop_message_id} -> peer={peer_id} ({endpoint})",
                        self.cfg.node_id
                    );
                }
                self.dispatch_hop(&peer_id, &endpoint, &hop_message_id, *envelope, timeout_ms);
            }
            RouteAction::Reject {
                reason,
                reply_to,
                in_reply_to,
                exit_code,
            } => {
                self.record_event("reject", "", None, Some(exit_code), reason.clone());
                if self.cfg.verbose {
                    eprintln!(
                        "[anix-hive:{}] reject msg={in_reply_to} code={exit_code}: {reason}",
                        self.cfg.node_id
                    );
                }
                if let Some(ref target) = reply_to {
                    self.deliver_reply_to(
                        target,
                        &in_reply_to,
                        &self.cfg.node_id,
                        exit_code,
                        &format!("[anix-hive] {reason}"),
                        trace_id,
                        MessageKind::Reply,
                    );
                }
            }
        }
    }

    fn execute_reply_action(&mut self, action: ReplyAction) {
        match action {
            ReplyAction::Progress {
                peer_id,
                reply_to,
                in_reply_to,
                trace_id,
                body,
            } => {
                self.record_event(
                    "progress",
                    "",
                    Some(peer_id.clone()),
                    None,
                    format!(
                        "msg={in_reply_to}{}",
                        trace_id
                            .as_deref()
                            .map(|t| format!(" trace={t}"))
                            .unwrap_or_default()
                    ),
                );
                if let Some(ref target) = reply_to {
                    self.deliver_reply_to(
                        target,
                        &in_reply_to,
                        &peer_id,
                        0,
                        &body,
                        trace_id.as_deref(),
                        MessageKind::Progress,
                    );
                }
            }
            ReplyAction::Complete {
                peer_id,
                reply_to,
                in_reply_to,
                trace_id,
                exit_code,
                body,
                failed_envelope,
            } => {
                if exit_code != 0
                    && let Some(ref orig_env) = failed_envelope
                {
                    self.archive_dead_letter(
                        orig_env,
                        &format!("terminal failure via `{peer_id}` (exit={exit_code}): {body}"),
                    );
                }
                if let Some(idem_key) = self.inflight_idempotency.remove(&in_reply_to)
                    && exit_code == 0
                {
                    self.idempotency_cache
                        .insert(idem_key, (Instant::now(), exit_code, body.clone()));
                }
                self.record_event(
                    "complete",
                    "",
                    Some(peer_id.clone()),
                    Some(exit_code),
                    format!(
                        "msg={in_reply_to}{}",
                        trace_id
                            .as_deref()
                            .map(|t| format!(" trace={t}"))
                            .unwrap_or_default()
                    ),
                );
                if self.cfg.verbose {
                    eprintln!(
                        "[anix-hive:{}] complete msg={in_reply_to} via={peer_id} exit={exit_code}",
                        self.cfg.node_id
                    );
                }
                if let Some(ref target) = reply_to {
                    self.deliver_reply_to(
                        target,
                        &in_reply_to,
                        &peer_id,
                        exit_code,
                        &body,
                        trace_id.as_deref(),
                        MessageKind::Reply,
                    );
                }
            }
            ReplyAction::Reroute {
                failed_peer_id,
                reason,
                next_peer_id,
                endpoint,
                hop_message_id,
                envelope,
                timeout_ms,
            } => {
                self.record_event(
                    "reroute",
                    envelope
                        .headers
                        .extra
                        .get("to")
                        .cloned()
                        .unwrap_or_default(),
                    Some(next_peer_id.clone()),
                    None,
                    format!("failed={failed_peer_id} ({reason})"),
                );
                if self.cfg.verbose {
                    eprintln!(
                        "[anix-hive:{}] reroute ({reason}; failed={failed_peer_id}) -> next={next_peer_id} ({endpoint})",
                        self.cfg.node_id
                    );
                }
                self.dispatch_hop(
                    &next_peer_id,
                    &endpoint,
                    &hop_message_id,
                    *envelope,
                    timeout_ms,
                );
            }
            ReplyAction::Ignored { .. } => {}
        }
    }

    fn dispatch_hop(
        &mut self,
        peer_id: &str,
        endpoint: &Endpoint,
        hop_message_id: &str,
        mut envelope: MaildirEnvelope,
        timeout_ms: u64,
    ) {
        // When forwarding over `anixh://` to a remote machine, rewrite `Anix-Reply-To`
        // so the remote gateway can deliver replies back over a reachable path.
        if endpoint.scheme() == Some("anixh")
            && let Some(remote_reply_ep) = select_remote_reply_to(
                &self.cfg.node_id,
                self.mesh_advertise().as_deref(),
                endpoint.as_str(),
                self.cfg.direct_reachable,
                self.relay_client.is_some(),
                self.relay_peer_ids.contains(peer_id),
            )
        {
            envelope.headers.reply_to = Some(remote_reply_ep);
        }

        let reply_ep = self.reply_inbox_dir.display().to_string();
        match self
            .dispatcher
            .deliver_to_peer(peer_id, endpoint, &envelope, timeout_ms)
        {
            Ok(DeliveryOutcome::AsyncAccepted) => {}
            Ok(DeliveryOutcome::AsyncAcceptedViaRelay { direct_error }) => {
                self.record_event(
                    "relay_fallback",
                    envelope
                        .headers
                        .extra
                        .get("to")
                        .cloned()
                        .unwrap_or_default(),
                    Some(peer_id.to_owned()),
                    None,
                    format!(
                        "hop={hop_message_id} direct failed ({direct_error}); delivered via anixr://{peer_id}"
                    ),
                );
                if self.cfg.verbose {
                    eprintln!(
                        "[anix-hive:{}] direct delivery to `{peer_id}` failed ({direct_error}); fell back to anixr://{peer_id}",
                        self.cfg.node_id
                    );
                }
                // Demote stale direct `anixh://` card to Relay immediately so subsequent hops
                // don't keep stalling on the dead direct endpoint until background probe succeeds.
                self.verified_direct_peer_ids.remove(peer_id);
                self.dynamic_peer_ids.remove(peer_id);
                self.dynamic_peer_last_seen.remove(peer_id);
                if let Some(fallback_card) = self.relay_peer_cards.get(peer_id).cloned() {
                    self.router.register_peer(fallback_card);
                    self.publish_topology();
                }
            }
            Ok(DeliveryOutcome::SyncReply { exit_code, body }) => {
                let synthetic_reply = MaildirEnvelope {
                    headers: MaildirHeaders {
                        message_id: Some(format!("sync_{}", Uuid::new_v4().simple())),
                        in_reply_to: Some(hop_message_id.to_owned()),
                        from: Some(peer_id.to_owned()),
                        exit_code: Some(exit_code),
                        ..Default::default()
                    },
                    body,
                };
                let now_ms = self.now_ms();
                let next_action = self.router.handle_reply(
                    synthetic_reply,
                    Self::next_hop_id(),
                    &reply_ep,
                    now_ms,
                );
                self.execute_reply_action(next_action);
            }
            Err(err) => {
                let now_ms = self.now_ms();
                let next_action = self.router.report_delivery_error(
                    hop_message_id,
                    &err,
                    Self::next_hop_id(),
                    &reply_ep,
                    now_ms,
                );
                self.execute_reply_action(next_action);
            }
        }
    }
}

type LoadedPqAuth = (
    Option<Arc<PqServerConfig>>,
    Option<Arc<Mutex<AdminAuthority>>>,
    Option<IdentityStore>,
);

/// Load enrolled Post-Quantum identity, verifier, and peer-equal `AdminAuthority` (for any active
/// `admin` node in the Cluster Trust Ring) from disk.
///
/// When `explicit_dir` is `None`, loads from `~/.config/anix-agent/identity` ONLY if an enrolled
/// certificate exists whose `node_id` matches `node_id` (preventing host keys from leaking into
/// isolated unit tests).
fn load_pq_auth_for_node(
    node_id: &str,
    explicit_dir: Option<&Path>,
    mesh_shared: Option<Arc<MeshSharedState>>,
) -> LoadedPqAuth {
    let store = match explicit_dir {
        Some(dir) => IdentityStore::new(dir),
        None => IdentityStore::default_store(),
    };
    if !store.has_enrolled_identity() {
        return (None, None, None);
    }
    let Ok(cert) = store.load_node_cert() else {
        return (None, None, None);
    };
    if explicit_dir.is_none() && !cert.payload.node_id.eq_ignore_ascii_case(node_id) {
        return (None, None, None);
    }
    let Ok(identity) = store.load_or_create_node_identity() else {
        return (None, None, None);
    };
    let Ok(verifier) = store.load_verifier() else {
        return (None, None, None);
    };
    let identity_arc = Arc::new(identity);
    let cert_arc = Arc::new(cert);

    let persist_ring_store = store.clone();
    let persist_crl_store = store.clone();
    let persist_policy_store = store.clone();
    // Keep the verifier held by established APQT streams and relay slots live
    // across a CLI hot reload. Never roll back to an older on-disk revision.
    let current = mesh_shared.as_ref().and_then(|shared| shared.pq_config());
    let verifier_arc = if let Some(pq) = current
        && pq.cert.payload.cluster_fp == cert_arc.payload.cluster_fp
        && mesh_shared
            .as_ref()
            .and_then(|s| s.identity_store())
            .is_some_and(|old| old.dir() == store.dir())
    {
        let live = &pq.verifier;
        let _ = live.update_trust_ring(&verifier.ring_updates_since(live.ring_epoch()));
        let _ = live.update_crl(verifier.current_crl());
        if let Some(policy) = verifier.current_policy() {
            let _ = live.update_policy(policy);
        }
        Arc::clone(live)
    } else {
        let shared = mesh_shared.as_ref().map(Arc::downgrade);
        Arc::new(verifier.with_crl_callback(move |crl| {
            if let Some(state) = shared.as_ref().and_then(|s| s.upgrade()) {
                state.pq_pool().evict_revoked(crl);
                if let Some(relay) = state.relay_client() {
                    relay.evict_revoked(crl);
                }
            }
            let _ = persist_crl_store.save_crl(crl);
        }))
    };
    let shared_for_policy = mesh_shared.as_ref().map(Arc::downgrade);
    let pq_cfg = Arc::new(
        PqServerConfig::new(
            Arc::clone(&identity_arc),
            Arc::clone(&cert_arc),
            Arc::clone(&verifier_arc),
        )
        .with_ring_callback(move |chain| {
            let _ = persist_ring_store.save_trust_chain(chain);
        })
        .with_policy_callback(move |pol| {
            let _ = persist_policy_store.save_policy(pol);
            if let Some(shared) = shared_for_policy.as_ref().and_then(|s| s.upgrade()) {
                shared.refresh_effective_acl();
            }
        }),
    );
    let admin_authority = store
        .load_admin_authority(identity_arc, &cert_arc, verifier_arc)
        .ok()
        .flatten()
        .map(|auth| Arc::new(Mutex::new(auth)));
    (Some(pq_cfg), admin_authority, Some(store))
}

#[allow(clippy::too_many_arguments)]
fn deliver_reply_envelope(
    reply_to: &str,
    in_reply_to: &str,
    from: &str,
    exit_code: i32,
    body: &str,
    trace_id: Option<&str>,
    kind: MessageKind,
    pq_config: Option<&PqServerConfig>,
    pq_pool: Option<&PqClientPool>,
    relay_client: Option<&RelayClientHandle>,
    fallback_relay_node: Option<&str>,
    verbose: bool,
) {
    let mut extra = BTreeMap::new();
    if kind != MessageKind::Reply {
        extra.insert(KEY_MSG_KIND.into(), kind.as_str().into());
    }
    if let Some(tid) = trace_id {
        extra.insert(KEY_TRACE_ID.into(), tid.to_owned());
    }
    let env = MaildirEnvelope {
        headers: MaildirHeaders {
            message_id: Some(format!("reply_{}", Uuid::new_v4().simple())),
            reply_to: None,
            in_reply_to: Some(in_reply_to.to_owned()),
            from: Some(from.to_owned()),
            control: None,
            exit_code: if kind == MessageKind::Progress {
                None
            } else {
                Some(exit_code)
            },
            media: Vec::new(),
            extra,
        },
        body: body.to_owned(),
    };

    if let Some(target_node) = reply_to.strip_prefix("anixr-reply://") {
        if let Some(relay) = relay_client
            && let Err(err) = relay.reply(target_node, env)
            && verbose
        {
            eprintln!("[anix-hive:{from}] failed delivering relay reply to `{target_node}`: {err}");
        }
    } else if reply_to.starts_with("anixh://") || reply_to.starts_with("http://") {
        let direct_reply_timeout_ms = if relay_client.is_some_and(RelayClientHandle::is_connected)
            && fallback_relay_node.is_some()
        {
            4_000
        } else {
            10_000
        };
        if let Err(err) = mesh_http::send_remote_reply_pq(
            reply_to,
            None,
            pq_config,
            pq_pool,
            &env,
            direct_reply_timeout_ms,
        ) {
            // Automatic Blind-E2E Relay fallback when direct reply fails (e.g. NAT / private IP).
            if let Some(relay) = relay_client
                && let Some(node) = fallback_relay_node
                && relay.has_peer(node)
            {
                if let Err(r_err) = relay.reply(node, env)
                    && verbose
                {
                    eprintln!(
                        "[anix-hive:{from}] direct reply to `{reply_to}` failed ({err}) and relay fallback to `{node}` also failed: {r_err}"
                    );
                }
            } else if verbose {
                eprintln!(
                    "[anix-hive:{from}] failed delivering remote reply to `{reply_to}`: {err}"
                );
            }
        }
    } else {
        let dir = Path::new(reply_to);
        if dir.is_dir() {
            let _ = maildir::deliver_maildir(dir, &env);
        }
    }
}

/// Place a child command in its own process group (Unix) and hide console windows (Windows)
/// so timeouts / shutdowns can terminate the entire process subtree without leaving orphan
/// grandchildren holding stdout/stderr pipes open.
pub(crate) fn configure_child_process_group(cmd: &mut std::process::Command) {
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        cmd.creation_flags(CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP);
    }
}

/// Terminate a child process and every grandchild in its process group cleanly.
pub(crate) fn kill_child_tree(child: &mut std::process::Child) {
    #[cfg(unix)]
    {
        let pgid = child.id() as libc::pid_t;
        if pgid > 0 {
            // SAFETY: child was spawned with `process_group(0)` so its PGID equals its PID.
            unsafe {
                libc::killpg(pgid, libc::SIGTERM);
            }
            let deadline = Instant::now() + Duration::from_millis(150);
            while Instant::now() < deadline {
                if let Ok(Some(_)) = child.try_wait() {
                    // Ensure any straggler grandchildren in the group are terminated too.
                    unsafe {
                        libc::killpg(pgid, libc::SIGKILL);
                    }
                    return;
                }
                std::thread::sleep(Duration::from_millis(15));
            }
            unsafe {
                libc::killpg(pgid, libc::SIGKILL);
            }
        }
        let _ = child.kill();
        let _ = child.wait();
    }
    #[cfg(windows)]
    {
        let pid = child.id();
        let mut tk = std::process::Command::new("taskkill");
        tk.args(["/PID", &pid.to_string(), "/T", "/F"])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        configure_child_process_group(&mut tk);
        let _ = tk.status();
        let _ = child.kill();
        let _ = child.wait();
    }
}

/// Request payload for builtin `cap://exec.<node>` remote build/test execution.
#[derive(Debug, Clone, Default, serde::Deserialize)]
struct ExecRequest {
    #[serde(default)]
    cmd: String,
    #[serde(default)]
    cwd: Option<String>,
    #[serde(default)]
    timeout_sec: Option<u64>,
    #[serde(default)]
    shell: Option<String>,
}

impl ExecRequest {
    fn parse_body(raw: &str) -> Self {
        let trimmed = raw.trim();
        if trimmed.starts_with('{')
            && let Ok(parsed) = serde_json::from_str::<Self>(trimmed)
        {
            return parsed;
        }
        Self {
            cmd: trimmed.to_owned(),
            cwd: None,
            timeout_sec: None,
            shell: None,
        }
    }
}

fn read_bounded_stream<R: std::io::Read>(mut r: R, limit: usize) -> (String, bool) {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    let mut truncated = false;
    loop {
        match r.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                if buf.len() < limit {
                    let take = (limit - buf.len()).min(n);
                    buf.extend_from_slice(&chunk[..take]);
                    if take < n {
                        truncated = true;
                    }
                } else {
                    truncated = true;
                }
            }
            Err(_) => break,
        }
    }
    (String::from_utf8_lossy(&buf).into_owned(), truncated)
}

fn execute_builtin_command(node_id: &str, req: &ExecRequest) -> (i32, String) {
    use std::process::{Command, Stdio};

    const MAX_CAPTURE_BYTES: usize = 256 * 1024;
    let cmd_str = req.cmd.trim();
    if cmd_str.is_empty() {
        return (
            2,
            serde_json::json!({
                "ok": false,
                "node_id": node_id,
                "exit_code": 2,
                "timed_out": false,
                "duration_ms": 0,
                "stdout": "",
                "stderr": "empty command",
            })
            .to_string(),
        );
    }

    let timeout = Duration::from_secs(req.timeout_sec.unwrap_or(300).clamp(1, 1800));
    let started = Instant::now();

    let mut cmd = if cfg!(windows) {
        match req.shell.as_deref() {
            Some("cmd") => {
                let mut c = Command::new("cmd");
                c.arg("/C").arg(cmd_str);
                c
            }
            _ => {
                let mut c = Command::new("powershell");
                c.arg("-NoProfile").arg("-Command").arg(cmd_str);
                c
            }
        }
    } else {
        let shell = req.shell.as_deref().unwrap_or("sh");
        let mut c = Command::new(shell);
        c.arg("-c").arg(cmd_str);
        c
    };

    if let Some(ref dir) = req.cwd {
        let trimmed_dir = dir.trim();
        if !trimmed_dir.is_empty() {
            cmd.current_dir(trimmed_dir);
        }
    }

    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    configure_child_process_group(&mut cmd);

    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(err) => {
            return (
                127,
                serde_json::json!({
                    "ok": false,
                    "node_id": node_id,
                    "exit_code": 127,
                    "timed_out": false,
                    "duration_ms": started.elapsed().as_millis() as u64,
                    "stdout": "",
                    "stderr": format!("failed spawning command: {err}"),
                })
                .to_string(),
            );
        }
    };

    let stdout_pipe = child.stdout.take();
    let stderr_pipe = child.stderr.take();
    let out_handle = std::thread::spawn(move || {
        stdout_pipe
            .map(|p| read_bounded_stream(p, MAX_CAPTURE_BYTES))
            .unwrap_or_else(|| (String::new(), false))
    });
    let err_handle = std::thread::spawn(move || {
        stderr_pipe
            .map(|p| read_bounded_stream(p, MAX_CAPTURE_BYTES))
            .unwrap_or_else(|| (String::new(), false))
    });

    let mut timed_out = false;
    let exit_code = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status.code().unwrap_or(1),
            Ok(None) => {
                if started.elapsed() >= timeout {
                    timed_out = true;
                    kill_child_tree(&mut child);
                    break 124;
                }
                std::thread::sleep(Duration::from_millis(25));
            }
            Err(_) => break 1,
        }
    };

    let (mut stdout, out_trunc) = out_handle.join().unwrap_or_default();
    let (mut stderr, err_trunc) = err_handle.join().unwrap_or_default();
    if out_trunc {
        stdout.push_str("\n...[stdout truncated at 256 KiB]");
    }
    if err_trunc {
        stderr.push_str("\n...[stderr truncated at 256 KiB]");
    }

    let body = serde_json::json!({
        "ok": exit_code == 0 && !timed_out,
        "node_id": node_id,
        "exit_code": exit_code,
        "timed_out": timed_out,
        "duration_ms": started.elapsed().as_millis() as u64,
        "stdout": stdout,
        "stderr": stderr,
    })
    .to_string();
    (exit_code, body)
}

const DISCOVERED_RELAY_TTL_SECS: u64 = 7 * 24 * 3600;

#[derive(Debug, serde::Serialize, serde::Deserialize)]
struct DiscoveredRelaysCache {
    version: u32,
    relays: BTreeMap<String, u64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    excluded: Vec<String>,
}

fn unix_now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn discovered_relays_path(inbox_dir: &Path) -> PathBuf {
    inbox_dir
        .parent()
        .unwrap_or(inbox_dir)
        .join("discovered-relays.json")
}

fn prune_expired_relays(relays: &mut BTreeMap<String, u64>, now_sec: u64) -> Vec<String> {
    let expired: Vec<String> = relays
        .iter()
        .filter(|(url, ts)| {
            !is_public_relay_url(url)
                || (**ts > 0 && now_sec.saturating_sub(**ts) > DISCOVERED_RELAY_TTL_SECS)
        })
        .map(|(url, _)| url.clone())
        .collect();
    for u in &expired {
        relays.remove(u);
    }
    expired
}

fn load_discovered_relays(inbox_dir: &Path) -> (BTreeMap<String, u64>, BTreeSet<String>) {
    let path = discovered_relays_path(inbox_dir);
    let Ok(raw) = std::fs::read_to_string(&path) else {
        return (BTreeMap::new(), BTreeSet::new());
    };
    let now_sec = unix_now_secs();
    let mut out = BTreeMap::new();
    let mut excluded = BTreeSet::new();
    if let Ok(cache) = serde_json::from_str::<DiscoveredRelaysCache>(&raw) {
        for u in cache.excluded {
            if is_public_relay_url(&u)
                && let Some(norm) = normalize_relay_url(&u)
            {
                excluded.insert(norm);
            }
        }
        for (u, ts) in cache.relays {
            if is_public_relay_url(&u)
                && let Some(norm) = normalize_relay_url(&u)
                && !excluded.contains(&norm)
                && now_sec.saturating_sub(ts) <= DISCOVERED_RELAY_TTL_SECS
            {
                out.insert(norm, ts);
            }
        }
        return (out, excluded);
    }
    if let Ok(list) = serde_json::from_str::<Vec<String>>(&raw) {
        for u in list {
            if is_public_relay_url(&u)
                && let Some(norm) = normalize_relay_url(&u)
            {
                out.insert(norm, now_sec);
            }
        }
    }
    (out, excluded)
}

fn save_discovered_relays(
    inbox_dir: &Path,
    relays: &BTreeMap<String, u64>,
    excluded: &BTreeSet<String>,
) {
    let path = discovered_relays_path(inbox_dir);
    let payload = DiscoveredRelaysCache {
        version: 2,
        relays: relays.clone(),
        excluded: excluded.iter().cloned().collect(),
    };
    let Ok(body) = serde_json::to_string_pretty(&payload) else {
        return;
    };
    let tmp = path.with_extension("json.tmp");
    if std::fs::write(&tmp, body).is_ok() {
        let _ = std::fs::rename(&tmp, &path);
    }
}

fn collect_initial_relay_urls(
    primary: Option<&str>,
    extra: &[String],
    discovered: &BTreeMap<String, u64>,
    excluded: &BTreeSet<String>,
) -> Vec<String> {
    let mut out = Vec::new();
    let mut push_unique = |raw: &str| {
        if let Some(norm) = normalize_relay_url(raw)
            && !out.iter().any(|u: &String| u.eq_ignore_ascii_case(&norm))
        {
            out.push(norm);
        }
    };
    if let Some(p) = primary {
        push_unique(p);
    }
    for u in extra {
        push_unique(u);
    }
    for u in discovered.keys() {
        if is_public_relay_url(u) && !excluded.contains(u) {
            push_unique(u);
        }
    }
    out
}

/// Determine whether this node should advertise `direct_reachable = true` in the Relay directory.
///
/// When connected to a PUBLIC Relay (e.g. a VPS with a public IP/domain), a node whose own
/// `advertise_addr` is a private LAN or Tailscale CGNAT IP (`100.64.x.x`, `192.168.x.x`, `10.x`)
/// is NOT directly reachable by public Relay peers — so we automatically advertise
/// `direct_reachable = false` on the Relay without requiring manual `hive.toml` tweaks, while
/// keeping direct P2P gossip intact for LAN/Tailscale peers.
#[cfg(test)]
fn effective_relay_direct_reachable(
    direct_reachable: bool,
    advertise_addr: Option<&str>,
    relay_url: Option<&str>,
) -> bool {
    let Some(adv) = advertise_addr.map(str::trim).filter(|s| !s.is_empty()) else {
        return false;
    };
    if !direct_reachable {
        return false;
    }
    if let Some(rurl) = relay_url
        && crate::net::is_public_endpoint(rurl)
        && !crate::net::is_public_endpoint(adv)
    {
        return false;
    }
    true
}

/// Choose the `Anix-Reply-To` URI stamped onto outbound `anixh://` hops.
///
/// Replies automatically return via `anixr-reply://<node_id>` when:
/// - we have no non-local `advertise`, OR
/// - `!direct_reachable` and the target is on the same Relay, OR
/// - our `advertise` is a private/Tailscale IP while the target is a public IP on the same Relay
///   (even if `direct_reachable = true` was left on in `hive.toml`).
fn select_remote_reply_to(
    self_node_id: &str,
    mesh_advertise: Option<&str>,
    target_endpoint: &str,
    direct_reachable: bool,
    has_relay: bool,
    is_relay_peer: bool,
) -> Option<String> {
    let adv = mesh_advertise
        .map(str::trim)
        .filter(|a| !a.is_empty() && !a.starts_with("local://"));
    let self_non_public = adv.is_some_and(|a| !crate::net::is_public_endpoint(a));
    let target_public = crate::net::is_public_endpoint(target_endpoint);
    let reply_via_relay = has_relay
        && (adv.is_none()
            || (!direct_reachable && is_relay_peer)
            || (is_relay_peer && self_non_public && target_public));
    if reply_via_relay {
        Some(format!("anixr-reply://{self_node_id}"))
    } else {
        adv.map(|a| {
            if a.contains("://") {
                a.to_owned()
            } else {
                format!("anixh://{a}")
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::{effective_relay_direct_reachable, select_remote_reply_to};

    #[test]
    fn select_remote_reply_to_routes_nat_to_public_peer_back_via_relay() {
        // NAT Mac (private Tailscale IP, direct_reachable=false, connected to public Relay)
        // calling a Relay peer -> reply MUST return over Relay.
        assert_eq!(
            select_remote_reply_to(
                "luthicszhao-mb3",
                Some("100.64.0.1:19001"),
                "anixh://49.234.221.216:39778",
                false,
                true,
                true,
            ),
            Some("anixr-reply://luthicszhao-mb3".to_owned())
        );

        // Private/Tailscale Windows node WITH `direct_reachable=true` calling a PUBLIC VPS on Relay
        // -> STILL automatically routes reply over Relay without manual `hive.toml` edits!
        assert_eq!(
            select_remote_reply_to(
                "luthics-yii",
                Some("100.64.0.4:19001"),
                "anixh://49.234.221.216:39778",
                true,
                true,
                true,
            ),
            Some("anixr-reply://luthics-yii".to_owned())
        );

        // Private/Tailscale Windows node WITH `direct_reachable=true` calling a sibling Tailscale peer
        // -> keeps fast direct Tailscale reply!
        assert_eq!(
            select_remote_reply_to(
                "luthics-yii",
                Some("100.64.0.4:19001"),
                "anixh://100.64.0.1:19001",
                true,
                true,
                true,
            ),
            Some("anixh://100.64.0.4:19001".to_owned())
        );

        // Same Mac calling a direct LAN/Tailscale-only peer not on Relay -> keep direct P2P reply.
        assert_eq!(
            select_remote_reply_to(
                "luthicszhao-mb3",
                Some("100.64.0.1:19001"),
                "anixh://100.64.0.4:19001",
                false,
                true,
                false,
            ),
            Some("anixh://100.64.0.1:19001".to_owned())
        );

        // Outbound-only NAT node (no listener -> advertise is `local://...`) -> always Relay.
        assert_eq!(
            select_remote_reply_to(
                "nat-laptop",
                Some("local://nat-laptop"),
                "anixh://49.234.221.216:39778",
                false,
                true,
                false,
            ),
            Some("anixr-reply://nat-laptop".to_owned())
        );

        // Public server (direct_reachable=true) -> direct reply to its public address.
        assert_eq!(
            select_remote_reply_to(
                "vm-0-2-centos",
                Some("49.234.221.216:39778"),
                "anixh://100.64.0.1:19001",
                true,
                true,
                true,
            ),
            Some("anixh://49.234.221.216:39778".to_owned())
        );
    }

    #[test]
    fn effective_relay_direct_reachable_suppresses_private_ips_on_public_relay() {
        // Private Tailscale IP on public VPS Relay -> false even if config says true.
        assert!(!effective_relay_direct_reachable(
            true,
            Some("100.64.0.4:19001"),
            Some("http://49.234.221.216:39777"),
        ));
        // Public VPS on public VPS Relay -> true.
        assert!(effective_relay_direct_reachable(
            true,
            Some("49.234.221.216:39778"),
            Some("http://49.234.221.216:39777"),
        ));
        // Public VPS talking to its own loopback Relay -> true.
        assert!(effective_relay_direct_reachable(
            true,
            Some("49.234.221.216:39778"),
            Some("http://127.0.0.1:39777"),
        ));
        // Private LAN node on private/local test Relay -> true (allows local E2E direct path).
        assert!(effective_relay_direct_reachable(
            true,
            Some("127.0.0.1:19001"),
            Some("http://127.0.0.1:39777"),
        ));
    }

    #[cfg(unix)]
    #[test]
    fn hive_exec_timeout_kills_grandchild_holding_stdout_without_hanging() {
        let started = std::time::Instant::now();
        let req = super::ExecRequest {
            cmd: "sleep 30 & echo started; wait".to_owned(),
            cwd: None,
            timeout_sec: Some(1),
            shell: None,
        };
        let (code, raw) = super::execute_builtin_command("test-node", &req);
        let elapsed = started.elapsed();
        assert_eq!(code, 124, "timed out exec must exit 124: {raw}");
        assert!(
            elapsed < std::time::Duration::from_secs(5),
            "hive exec hung waiting for grandchild stdout pipe ({elapsed:?})"
        );
        let v: serde_json::Value = serde_json::from_str(&raw).expect("valid exec JSON");
        assert_eq!(v["timed_out"], true);
    }
}
