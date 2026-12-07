//! Local Hive Gateway Maildir daemon driving `HiveRouter`, `TransportDispatcher`, and optional
//! `MeshHttpServer` for bidirectional cross-machine Mac <-> Windows/Linux links.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fs;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use hive_router::{
    Endpoint, HiveRouter, MaildirEnvelope, MaildirHeaders, ReplyAction, RouteAction, RouterConfig,
};
use uuid::Uuid;

use crate::maildir::MultiDirWatcher;
use crate::mesh_http::{
    MeshHttpServer, MeshSharedState, PeerAnnouncement, RouteEventRecord, TopologyPeerView,
    TopologySnapshot, WakeSignal,
};
use crate::transport::{DeliveryOutcome, TransportDispatcher};
use crate::{maildir, mesh_http, registry};

const DEFAULT_REPO_URL: &str = "https://git.i.yii.asia/luthics/anix-hive";
const MAX_RECENT_EVENTS: usize = 64;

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
    /// Optional shared secret token for `/v1/*` Mesh endpoints.
    pub token: Option<String>,
    /// Seed gateway URIs (e.g. `hive://100.64.0.1:19001`) to gossip with periodically.
    pub seeds: Vec<String>,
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
            inbox_dir: PathBuf::from("/tmp/anix-hive/gateway"),
            peers_file: None,
            peers_dir: None,
            plugins_dir: None,
            listen_addr: None,
            advertise_addr: None,
            lan_hint: None,
            token: None,
            seeds: Vec::new(),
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
    router: HiveRouter,
    dispatcher: TransportDispatcher,
    mesh_server: Option<MeshHttpServer>,
    mesh_shared: Option<Arc<MeshSharedState>>,
    wakeup: Arc<WakeSignal>,
    gossip_rx: mpsc::Receiver<PeerAnnouncement>,
    /// Peer IDs learned dynamically via Mesh gossip + last-seen monotonic lease timestamp.
    dynamic_peer_ids: BTreeSet<String>,
    dynamic_peer_last_seen: BTreeMap<String, Instant>,
    self_revision: u64,
    recent_events: VecDeque<RouteEventRecord>,
    event_seq: u64,
    started_at: Instant,
    last_reload: Instant,
    last_gossip: Option<Instant>,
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
        let wakeup = Arc::new(WakeSignal::new());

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
                Arc::clone(&wakeup),
            )?;
            let shared = srv.shared();
            (Some(srv), Some(shared))
        } else {
            (None, None)
        };

        let dispatcher = TransportDispatcher::new(cfg.plugins_dir.clone(), cfg.token.clone());
        let now = Instant::now();
        let gw = Self {
            cfg,
            reply_inbox_dir,
            router,
            dispatcher,
            mesh_server,
            mesh_shared,
            wakeup,
            gossip_rx,
            dynamic_peer_ids: BTreeSet::new(),
            dynamic_peer_last_seen: BTreeMap::new(),
            self_revision: 1,
            recent_events: VecDeque::new(),
            event_seq: 0,
            started_at: now,
            last_reload: now,
            last_gossip: None,
        };
        gw.refresh_self_announcement();
        gw.publish_topology();
        Ok(gw)
    }

    pub fn mesh_shared(&self) -> Option<Arc<MeshSharedState>> {
        self.mesh_shared.clone()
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
            .map(|s| s.advertise.clone())
            .or_else(|| self.cfg.advertise_addr.clone())
    }

    fn now_ms(&self) -> u64 {
        self.started_at.elapsed().as_millis() as u64
    }

    fn next_hop_id() -> String {
        format!("hop_{}", Uuid::new_v4().simple())
    }

    /// Run one full poll/gossip/route/reply/timeout tick. Returns number of events processed.
    pub fn step_once(&mut self) -> usize {
        let mut processed = 0usize;
        let mut topology_changed = false;

        // 0a. Ingest inbound gossip announcements (silent on unchanged keepalives).
        while let Ok(ann) = self.gossip_rx.try_recv() {
            if self.upsert_dynamic_peer(ann, "inbound") {
                topology_changed = true;
            }
        }

        // 0b. Periodic local peer file hot-reload; if local peers/caps changed, bump revision
        //     and immediately push delta to remote seeds (event-driven, zero waiting for keepalive).
        let mut local_caps_changed = false;
        if self.last_reload.elapsed() >= Duration::from_millis(self.cfg.reload_interval_ms) {
            if self.reload_peers() {
                topology_changed = true;
                local_caps_changed = true;
                self.self_revision = self.self_revision.saturating_add(1);
                self.refresh_self_announcement();
            }
            self.last_reload = Instant::now();
        }

        // 0c. Expire stale dynamic peer leases (e.g. remote host shut down cleanly or crashed).
        if self.expire_dynamic_leases() {
            topology_changed = true;
        }

        // 0d. Event-driven immediate push on local change, OR low-frequency silent keepalive (30s).
        let gossip_due = local_caps_changed
            || match self.last_gossip {
                None => !self.cfg.seeds.is_empty(),
                Some(t) => {
                    !self.cfg.seeds.is_empty()
                        && t.elapsed() >= Duration::from_millis(self.cfg.gossip_interval_ms)
                }
            };
        if gossip_due && !self.cfg.seeds.is_empty() {
            if self.run_seed_gossip() {
                topology_changed = true;
            }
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

        // 3. Drain new inbound requests from the gateway Maildir.
        if let Ok(inbound) = maildir::claim_new(&self.cfg.inbox_dir) {
            for claimed in inbound {
                processed += 1;
                let now_ms = self.now_ms();
                let action = self.router.route_inbound(
                    claimed.envelope,
                    Self::next_hop_id(),
                    &reply_ep,
                    now_ms,
                );
                self.execute_route_action(action);
                maildir::archive_done(&self.cfg.inbox_dir, &claimed.filename);
            }
        }

        if processed > 0 || topology_changed {
            self.publish_topology();
        }

        processed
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
    }

    fn current_announcement(&self) -> PeerAnnouncement {
        let mut caps: BTreeSet<String> = BTreeSet::new();
        caps.insert(format!("ping.{}", self.cfg.node_id.to_ascii_lowercase()));
        for st in self.router.peer_states() {
            if st.card.enabled && !self.dynamic_peer_ids.contains(&st.card.id) {
                for c in &st.card.capabilities {
                    caps.insert(c.to_ascii_lowercase());
                }
            }
        }
        PeerAnnouncement {
            node_id: self.cfg.node_id.clone(),
            advertise: self
                .mesh_advertise()
                .unwrap_or_else(|| self.cfg.node_id.clone()),
            revision: self.self_revision,
            capabilities: caps.into_iter().collect(),
            os: std::env::consts::OS.to_string(),
            arch: std::env::consts::ARCH.to_string(),
        }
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
            ts_ms: self.now_ms(),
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
                is_relay: st.card.is_relay,
                dynamic: self.dynamic_peer_ids.contains(&st.card.id),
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
            os: std::env::consts::OS.to_string(),
            arch: std::env::consts::ARCH.to_string(),
            uptime_ms: self.now_ms(),
            inflight: self.router.inflight_count(),
            capabilities: ann.capabilities,
            peers,
            recent_events: self.recent_events.iter().cloned().collect(),
        });
    }

    fn refresh_self_announcement(&self) {
        if let Some(ref shared) = self.mesh_shared {
            let ann = self.current_announcement();
            shared.update_capabilities(ann.revision, ann.capabilities);
            if let Some(ref path) = self.cfg.join_md_path
                && let Ok(md) = fs::read_to_string(path)
            {
                shared.update_join_markdown(md);
            }
        }
    }

    /// Upsert a dynamically discovered remote gateway; returns `true` ONLY when its card changed.
    /// Unchanged periodic keepalives silently refresh `last_seen` with zero log/SSE noise.
    fn upsert_dynamic_peer(&mut self, ann: PeerAnnouncement, direction: &str) -> bool {
        if ann.node_id == self.cfg.node_id {
            return false;
        }
        let node_id = ann.node_id.clone();
        let advertise = ann.advertise.clone();
        let revision = ann.revision;
        let new_card = ann.into_peer_card();
        let prev = self
            .router
            .peer_states()
            .into_iter()
            .find(|p| p.card.id == node_id)
            .map(|p| p.card.clone());

        self.dynamic_peer_ids.insert(node_id.clone());
        self.dynamic_peer_last_seen
            .insert(node_id.clone(), Instant::now());

        let changed = prev.as_ref() != Some(&new_card);
        if changed {
            if self.cfg.verbose {
                let verb = if prev.is_none() { "joined" } else { "updated" };
                eprintln!(
                    "[anix-hive:{}] peer {verb} ({direction}): `{node_id}` ({advertise}) rev={revision} caps={:?}",
                    self.cfg.node_id, new_card.capabilities
                );
            }
            self.router.register_peer(new_card);
        }
        changed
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
            self.dynamic_peer_last_seen.remove(&id);
            self.dynamic_peer_ids.remove(&id);
            self.router.remove_peer(&id);
            if self.cfg.verbose {
                eprintln!(
                    "[anix-hive:{}] peer lease expired (offline): `{id}`",
                    self.cfg.node_id
                );
            }
        }
        true
    }

    fn run_seed_gossip(&mut self) -> bool {
        let mut changed = false;
        let mine = self.current_announcement();
        let seeds = self.cfg.seeds.clone();
        for seed in seeds {
            match mesh_http::gossip_with_seed(&seed, self.cfg.token.as_deref(), &mine) {
                Ok(remote) => {
                    if self.upsert_dynamic_peer(remote, "seed") {
                        changed = true;
                    }
                }
                Err(err) => {
                    if self.cfg.verbose {
                        eprintln!(
                            "[anix-hive:{}] gossip seed `{seed}` unreachable: {err}",
                            self.cfg.node_id
                        );
                    }
                }
            }
        }
        changed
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
            if !fresh_ids.contains(&old.id) && !self.dynamic_peer_ids.contains(&old.id) {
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
        self.refresh_self_announcement();
        changed
    }

    fn deliver_reply_to(
        &self,
        reply_to: &str,
        in_reply_to: &str,
        from: &str,
        exit_code: i32,
        body: &str,
    ) {
        if reply_to.starts_with("hive://") || reply_to.starts_with("http://") {
            let env = MaildirEnvelope {
                headers: MaildirHeaders {
                    message_id: Some(format!("reply_{}", Uuid::new_v4().simple())),
                    reply_to: None,
                    in_reply_to: Some(in_reply_to.to_owned()),
                    from: Some(from.to_owned()),
                    control: None,
                    exit_code: Some(exit_code),
                    media: Vec::new(),
                    extra: Default::default(),
                },
                body: body.to_owned(),
            };
            if let Err(err) =
                mesh_http::send_remote_reply(reply_to, self.cfg.token.as_deref(), &env, 10_000)
                && self.cfg.verbose
            {
                eprintln!(
                    "[anix-hive:{}] failed delivering remote reply to `{reply_to}`: {err}",
                    self.cfg.node_id
                );
            }
        } else {
            let _ = maildir::deliver_reply(Path::new(reply_to), in_reply_to, from, exit_code, body);
        }
    }

    fn execute_route_action(&mut self, action: RouteAction) {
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
                    format!("msg={in_reply_to}"),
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
                if let Some(ref rt) = reply_to {
                    self.deliver_reply_to(rt, &in_reply_to, &self.cfg.node_id, 0, &reply_body);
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
                    format!("hop={hop_message_id} -> {endpoint}"),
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
                    );
                }
            }
        }
    }

    fn execute_reply_action(&mut self, action: ReplyAction) {
        match action {
            ReplyAction::Complete {
                peer_id,
                reply_to,
                in_reply_to,
                exit_code,
                body,
            } => {
                self.record_event(
                    "complete",
                    "",
                    Some(peer_id.clone()),
                    Some(exit_code),
                    format!("msg={in_reply_to}"),
                );
                if self.cfg.verbose {
                    eprintln!(
                        "[anix-hive:{}] complete msg={in_reply_to} via={peer_id} exit={exit_code}",
                        self.cfg.node_id
                    );
                }
                if let Some(ref target) = reply_to {
                    self.deliver_reply_to(target, &in_reply_to, &peer_id, exit_code, &body);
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
        // When forwarding over `hive://` to a remote machine, rewrite `Anix-Reply-To` to our
        // network-reachable `hive://<advertise>` endpoint so the remote gateway can POST the reply back.
        if endpoint.scheme() == Some("hive")
            && let Some(adv) = self.mesh_advertise()
        {
            let remote_reply_ep = if adv.contains("://") {
                adv
            } else {
                format!("hive://{adv}")
            };
            envelope.headers.reply_to = Some(remote_reply_ep);
        }

        let reply_ep = self.reply_inbox_dir.display().to_string();
        match self.dispatcher.deliver(endpoint, &envelope, timeout_ms) {
            Ok(DeliveryOutcome::AsyncAccepted) => {}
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
