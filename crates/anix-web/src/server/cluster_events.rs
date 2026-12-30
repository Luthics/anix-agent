//! Ref-counted Cluster Event Aggregator (`GET /api/cluster/events` SSE).
//!
//! Aggregates real-time workbench state across the local host and all online Hive workbench peers
//! into a single persistent SSE stream to the browser:
//! - `cluster_init`: initial snapshot (`local_node_id`, `sessions_by_node`, `notifications`,
//!   `unread_notifications`, `plugins_rev`) delivered immediately on connect.
//! - `node_sessions`: per-node `SessionListItem[]` updates pushed via lightweight
//!   `/v1/workbench/ws?mode=events` streams (reusing direct APQT/1 + Blind-E2E Relay + ACL)
//!   with automatic ETag-aware HTTP fallback for older peers that do not yet understand `mode=events`.
//! - `node_offline`: emitted when an online remote gateway disappears from the Hive topology.
//! - `notifications`: pushed immediately when `NotificationStore` (`cap://notify`) changes.
//! - `plugins_changed`: pushed immediately when local plugins are installed, removed, or reloaded.
//!
//! Zero-idle-burn guarantee:
//! - When zero browsers are subscribed (`subscribers == 0`), NO upstream remote event streams are
//!   held open. Opening 1..N browser tabs shares a single ref-counted hub; closing the last tab
//!   tears down all upstream watchers after a short grace window (`10s`) to absorb page reloads.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

use axum::http::StatusCode;
use axum::response::sse::{Event as SseEvent, KeepAlive, Sse};
use futures_util::{SinkExt, StreamExt, stream};
use tokio::sync::{Notify, broadcast};
use tokio::task::JoinHandle;
use workbench_proto::SessionListItem;

use super::*;

const MAX_REMOTE_WATCHERS: usize = 32;
const DEFAULT_IDLE_GRACE: Duration = Duration::from_secs(10);
const LOCAL_SESSIONS_DEBOUNCE: Duration = Duration::from_millis(200);
const REMOTE_RECONCILE_INTERVAL: Duration = Duration::from_secs(15);
const LEGACY_POLL_INTERVAL: Duration = Duration::from_secs(15);
const LEGACY_REPROBE_INTERVAL: Duration = Duration::from_secs(300);

const SSE_NOTIF_MAX_TOTAL: usize = 50;
const SSE_NOTIF_RECENT_TARGET: usize = 30;
const SSE_NOTIF_BODY_MAX_CHARS: usize = 320;

fn truncate_utf8_chars_with_ellipsis(text: &str, max_chars: usize) -> String {
    let mut chars = text.chars();
    let mut out = String::new();
    for _ in 0..max_chars {
        match chars.next() {
            Some(c) => out.push(c),
            None => return text.to_owned(),
        }
    }
    if chars.next().is_some() {
        out.push('…');
        out
    } else {
        text.to_owned()
    }
}

/// Compact a full notification inbox for SSE delivery (`cluster_init` & `notifications` frames):
/// - Preserves all unread records (up to 50, newest first).
/// - Backfills recent read records in reverse chronological order up to 30 total items (capped at 50).
/// - Truncates each SSE preview `body` on a safe UTF-8 char boundary at 320 characters (`…` suffix).
///
/// Full untruncated bodies remain available via `GET /api/notifications`.
pub(super) fn compact_notifications_for_sse(
    mut list: Vec<anix_hive::notifications::NotificationRecord>,
) -> Vec<anix_hive::notifications::NotificationRecord> {
    list.sort_by(|a, b| {
        b.created_at_ms
            .cmp(&a.created_at_ms)
            .then_with(|| b.id.cmp(&a.id))
    });

    let mut unread = Vec::new();
    let mut read = Vec::new();
    for rec in list {
        if !rec.read {
            unread.push(rec);
        } else {
            read.push(rec);
        }
    }

    let mut selected: Vec<anix_hive::notifications::NotificationRecord> =
        unread.into_iter().take(SSE_NOTIF_MAX_TOTAL).collect();
    if selected.len() < SSE_NOTIF_RECENT_TARGET {
        let need = SSE_NOTIF_RECENT_TARGET - selected.len();
        selected.extend(read.into_iter().take(need));
    }
    selected.sort_by(|a, b| {
        b.created_at_ms
            .cmp(&a.created_at_ms)
            .then_with(|| b.id.cmp(&a.id))
    });
    for rec in &mut selected {
        rec.body = truncate_utf8_chars_with_ellipsis(&rec.body, SSE_NOTIF_BODY_MAX_CHARS);
    }
    selected
}

/// Declarative sidebar badge state published by a plugin (via `POST /api/plugins/{id}/events`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginBadgeState {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub count: Option<u32>,
    #[serde(default)]
    pub dot: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tone: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
}

/// Optional transient notification pushed by a plugin alongside or without badge updates.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginNotifyPayload {
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub body: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub menu_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subpath: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tone: Option<String>,
}

#[derive(Debug)]
pub struct ClusterEventHub {
    broadcast_tx: broadcast::Sender<String>,
    subscribers: AtomicUsize,
    supervisor_running: AtomicBool,
    wake_supervisor: Notify,
    plugins_rev: AtomicU64,
    idle_grace: Duration,
    /// `node_id` -> `(canonical_sessions_json, sessions)`
    cached_sessions: RwLock<HashMap<String, (String, Vec<SessionListItem>)>>,
    /// `node_id` -> last seen `bots_gen` (monotonic per-node Bot unread/message revision).
    cached_bots_gen: RwLock<HashMap<String, u64>>,
    /// `plugin_id` -> (`menu_id` or `""` for single-entry root -> badge state).
    plugin_badges: RwLock<BTreeMap<String, BTreeMap<String, PluginBadgeState>>>,
}

impl Default for ClusterEventHub {
    fn default() -> Self {
        Self::new()
    }
}

impl ClusterEventHub {
    pub fn new() -> Self {
        Self::with_idle_grace(DEFAULT_IDLE_GRACE)
    }

    pub fn with_idle_grace(idle_grace: Duration) -> Self {
        let (broadcast_tx, _) = broadcast::channel(128);
        Self {
            broadcast_tx,
            subscribers: AtomicUsize::new(0),
            supervisor_running: AtomicBool::new(false),
            wake_supervisor: Notify::new(),
            plugins_rev: AtomicU64::new(0),
            idle_grace,
            cached_sessions: RwLock::new(HashMap::new()),
            cached_bots_gen: RwLock::new(HashMap::new()),
            plugin_badges: RwLock::new(BTreeMap::new()),
        }
    }

    /// Number of active browser SSE clients attached to this hub.
    pub fn subscriber_count(&self) -> usize {
        self.subscribers.load(Ordering::Acquire)
    }

    /// Whether the background supervisor is currently active.
    pub fn is_supervisor_running(&self) -> bool {
        self.supervisor_running.load(Ordering::Acquire)
    }

    pub fn plugins_rev(&self) -> u64 {
        self.plugins_rev.load(Ordering::Acquire)
    }

    /// Bump the local plugin revision and broadcast `plugins_changed` to all connected WebUIs.
    pub fn notify_plugins_changed(&self) -> u64 {
        let rev = self.plugins_rev.fetch_add(1, Ordering::AcqRel) + 1;
        if self.subscribers.load(Ordering::Acquire) > 0 {
            let payload = serde_json::json!({
                "type": "plugins_changed",
                "rev": rev,
            })
            .to_string();
            let _ = self.broadcast_tx.send(payload);
        }
        rev
    }

    /// Snapshot of currently active plugin sidebar badges (`plugin_id -> menu_id -> badge`).
    pub fn plugin_badges_snapshot(&self) -> BTreeMap<String, BTreeMap<String, PluginBadgeState>> {
        self.plugin_badges
            .read()
            .map(|g| g.clone())
            .unwrap_or_default()
    }

    /// Update stored sidebar badge state for `plugin_id` and broadcast `plugin_event` over SSE.
    pub fn update_plugin_events(
        &self,
        plugin_id: &str,
        badges: Option<BTreeMap<String, PluginBadgeState>>,
        notify: Option<PluginNotifyPayload>,
    ) -> BTreeMap<String, PluginBadgeState> {
        let current = if let Some(raw_badges) = badges {
            let mut clean = BTreeMap::new();
            for (raw_key, mut state) in raw_badges.into_iter().take(16) {
                let key = raw_key.trim().to_ascii_lowercase();
                if !key.is_empty() && workbench_core::plugins::validate_plugin_scope(&key).is_err()
                {
                    continue;
                }
                state.tone = state
                    .tone
                    .as_deref()
                    .map(|t| t.trim().to_ascii_lowercase())
                    .filter(|t| {
                        matches!(
                            t.as_str(),
                            "danger" | "accent" | "warn" | "success" | "neutral"
                        )
                    });
                state.label = state
                    .label
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty() && s.len() <= 16)
                    .map(str::to_owned);
                let active = state.count.unwrap_or(0) > 0 || state.dot || state.label.is_some();
                if active {
                    clean.insert(key, state);
                }
            }
            let mut guard = self
                .plugin_badges
                .write()
                .unwrap_or_else(|e| e.into_inner());
            if clean.is_empty() {
                guard.remove(plugin_id);
            } else {
                guard.insert(plugin_id.to_owned(), clean.clone());
            }
            clean
        } else {
            self.plugin_badges
                .read()
                .ok()
                .and_then(|g| g.get(plugin_id).cloned())
                .unwrap_or_default()
        };

        if self.subscribers.load(Ordering::Acquire) > 0 {
            let payload = serde_json::json!({
                "type": "plugin_event",
                "plugin_id": plugin_id,
                "badges": current,
                "notify": notify,
            })
            .to_string();
            let _ = self.broadcast_tx.send(payload);
        }
        current
    }

    /// Clear stored sidebar badge state when a plugin is removed or all plugins reload.
    pub fn clear_plugin_badges(&self, plugin_id: Option<&str>) {
        let mut guard = self
            .plugin_badges
            .write()
            .unwrap_or_else(|e| e.into_inner());
        match plugin_id {
            Some(pid) => {
                guard.remove(pid);
            }
            None => guard.clear(),
        }
    }

    /// Update cached session list for `node_id` and broadcast `node_sessions` if it changed.
    ///
    /// When `has_bots_gen` is `true`, stamps `"has_bots_gen": true` into the SSE frame so
    /// connected browsers immediately mark this node as `bots_gen`-capable on frame 0 and skip
    /// the legacy `node_sessions -> /api/bots` polling bridge.
    fn update_node_sessions(
        &self,
        node_id: &str,
        sessions: Vec<SessionListItem>,
        has_bots_gen: bool,
    ) {
        let Ok(sessions_json) = serde_json::to_string(&sessions) else {
            return;
        };
        let changed = {
            let mut guard = self
                .cached_sessions
                .write()
                .unwrap_or_else(|e| e.into_inner());
            let same = guard
                .get(node_id)
                .is_some_and(|(prev_json, _)| prev_json == &sessions_json);
            if same {
                false
            } else {
                guard.insert(node_id.to_owned(), (sessions_json, sessions.clone()));
                true
            }
        };
        if changed && self.subscribers.load(Ordering::Acquire) > 0 {
            let payload = if has_bots_gen {
                serde_json::json!({
                    "type": "node_sessions",
                    "node_id": node_id,
                    "sessions": sessions,
                    "has_bots_gen": true,
                })
            } else {
                serde_json::json!({
                    "type": "node_sessions",
                    "node_id": node_id,
                    "sessions": sessions,
                })
            }
            .to_string();
            let _ = self.broadcast_tx.send(payload);
        }
    }

    /// Broadcast a lightweight `node_bots_changed` SSE frame whenever `bots_gen` advances on a
    /// local or remote node (e.g. new `bot say`, `mark_read`, Bot CRUD) so every connected browser
    /// refreshes that node's Bot unread counts in real time.
    pub fn notify_node_bots_changed(&self, node_id: &str, bots_gen: u64) {
        let changed = {
            let mut guard = self
                .cached_bots_gen
                .write()
                .unwrap_or_else(|e| e.into_inner());
            let prev = guard.get(node_id).copied();
            if prev == Some(bots_gen) {
                false
            } else {
                guard.insert(node_id.to_owned(), bots_gen);
                // Suppress synthetic initial seed notification (`prev.is_none() && bots_gen <= 1`).
                prev.is_some() || bots_gen > 1
            }
        };
        if changed && self.subscribers.load(Ordering::Acquire) > 0 {
            let payload = serde_json::json!({
                "type": "node_bots_changed",
                "node_id": node_id,
                "bots_gen": bots_gen,
            })
            .to_string();
            let _ = self.broadcast_tx.send(payload);
        }
    }

    /// Convenience helper for local Bot mutations (`bot say`, `mark_read`, CRUD).
    pub fn notify_local_bots_changed(&self, state: &AppState, bots_gen: u64) {
        let local_id = Self::local_node_id(state);
        self.notify_node_bots_changed(&local_id, bots_gen);
    }

    /// Broadcast a lightweight `store_changed` SSE frame whenever a PeerStore namespace/key is
    /// mutated locally or merged from a Hive peer (e.g. `ui_prefs/bot_order`), so every connected
    /// browser refreshes cross-device preferences in real time.
    pub fn notify_store_changed(&self, ns: &str, keys: &[String]) {
        if self.subscribers.load(Ordering::Acquire) == 0 {
            return;
        }
        let payload = serde_json::json!({
            "type": "store_changed",
            "ns": ns,
            "key": keys.first().map(String::as_str),
            "keys": keys,
        })
        .to_string();
        let _ = self.broadcast_tx.send(payload);
    }

    /// Remove an offline remote node from the cache and emit `node_offline`.
    fn remove_node_sessions(&self, node_id: &str) {
        let removed = {
            let mut guard = self
                .cached_sessions
                .write()
                .unwrap_or_else(|e| e.into_inner());
            guard.remove(node_id).is_some()
        };
        if let Ok(mut bg) = self.cached_bots_gen.write() {
            bg.remove(node_id);
        }
        if removed && self.subscribers.load(Ordering::Acquire) > 0 {
            let payload = serde_json::json!({
                "type": "node_offline",
                "node_id": node_id,
            })
            .to_string();
            let _ = self.broadcast_tx.send(payload);
        }
    }

    fn broadcast_notifications(
        &self,
        notifications: Vec<anix_hive::notifications::NotificationRecord>,
        unread_count: usize,
    ) {
        if self.subscribers.load(Ordering::Acquire) == 0 {
            return;
        }
        let compact = compact_notifications_for_sse(notifications);
        let payload = serde_json::json!({
            "type": "notifications",
            "notifications": compact,
            "unread_count": unread_count,
        })
        .to_string();
        let _ = self.broadcast_tx.send(payload);
    }

    fn clear_remote_cache(&self, local_node_id: &str) {
        let mut guard = self
            .cached_sessions
            .write()
            .unwrap_or_else(|e| e.into_inner());
        guard.retain(|k, _| k == local_node_id);
        if let Ok(mut bg) = self.cached_bots_gen.write() {
            bg.retain(|k, _| k == local_node_id);
        }
    }

    fn bots_gen_nodes_for(&self, local_id: &str) -> Vec<String> {
        let mut nodes = vec![local_id.to_owned()];
        if let Ok(guard) = self.cached_bots_gen.read() {
            nodes.extend(guard.keys().cloned());
        }
        nodes.sort();
        nodes.dedup();
        nodes
    }

    fn local_node_id(state: &AppState) -> String {
        state
            .hive
            .as_ref()
            .map(|h| h.mesh_shared.node_id.clone())
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| "local".to_owned())
    }

    /// Build a complete `cluster_init` JSON snapshot (hydrating fresh local sessions & notifications).
    fn build_init_payload(&self, state: &AppState) -> String {
        let local_id = Self::local_node_id(state);
        let local_sessions = state.engine.list_sessions_filtered(false);
        if let Ok(local_json) = serde_json::to_string(&local_sessions) {
            let mut guard = self
                .cached_sessions
                .write()
                .unwrap_or_else(|e| e.into_inner());
            guard.insert(local_id.clone(), (local_json, local_sessions));
        }

        let sessions_by_node: HashMap<String, Vec<SessionListItem>> = {
            let guard = self
                .cached_sessions
                .read()
                .unwrap_or_else(|e| e.into_inner());
            guard
                .iter()
                .map(|(k, (_, v))| (k.clone(), v.clone()))
                .collect()
        };

        let (notifications, unread_notifications) = if let Some(ref hive) = state.hive {
            let store = hive.mesh_shared.notifications();
            let list = store.list(false);
            let unread = list.iter().filter(|r| !r.read).count();
            (compact_notifications_for_sse(list), unread)
        } else {
            (Vec::new(), 0)
        };

        let bots_gen_nodes = self.bots_gen_nodes_for(&local_id);

        serde_json::json!({
            "type": "cluster_init",
            "local_node_id": local_id,
            "sessions_by_node": sessions_by_node,
            "bots_gen_nodes": bots_gen_nodes,
            "notifications": notifications,
            "unread_notifications": unread_notifications,
            "plugins_rev": self.plugins_rev(),
            "plugin_badges": self.plugin_badges_snapshot(),
        })
        .to_string()
    }

    fn subscribe(
        self: &Arc<Self>,
        state: &AppState,
    ) -> (broadcast::Receiver<String>, ClusterSseGuard) {
        let rx = self.broadcast_tx.subscribe();
        self.subscribers.fetch_add(1, Ordering::AcqRel);
        self.ensure_supervisor_running(state.clone());
        self.wake_supervisor.notify_one();
        let guard = ClusterSseGuard {
            hub: Arc::clone(self),
        };
        (rx, guard)
    }

    fn ensure_supervisor_running(self: &Arc<Self>, state: AppState) {
        if self
            .supervisor_running
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return;
        }
        let hub = Arc::clone(self);
        tokio::spawn(async move {
            run_cluster_event_supervisor(hub, state).await;
        });
    }
}

struct ClusterSseGuard {
    hub: Arc<ClusterEventHub>,
}

impl Drop for ClusterSseGuard {
    fn drop(&mut self) {
        let prev = self.hub.subscribers.fetch_sub(1, Ordering::AcqRel);
        if prev <= 1 {
            self.hub.wake_supervisor.notify_one();
        }
    }
}

fn is_remote_workbench_peer(peer: &anix_hive::TopologyPeerView, local_node_id: &str) -> bool {
    if !peer.enabled || peer.is_relay || peer.id == local_node_id || peer.scheme == "maildir" {
        return false;
    }
    !anix_hive::is_light_iot_peer(&peer.id, &peer.capabilities, &peer.labels)
}

pub(super) fn discover_online_remote_workbench_peers(hive: &HiveWebState) -> Vec<String> {
    let topo = hive.mesh_shared.topology_snapshot();
    let local_id = &topo.node_id;
    let mut ids: Vec<String> = topo
        .peers
        .iter()
        .filter(|p| is_remote_workbench_peer(p, local_id))
        .map(|p| p.id.clone())
        .collect();
    ids.sort();
    ids.dedup();
    ids.truncate(MAX_REMOTE_WATCHERS);
    ids
}

async fn run_cluster_event_supervisor(hub: Arc<ClusterEventHub>, state: AppState) {
    loop {
        let local_id = ClusterEventHub::local_node_id(&state);

        // 1. Local engine session watcher (real-time, 200ms debounced).
        let local_engine_task = {
            let hub_c = Arc::clone(&hub);
            let engine_c = state.engine.clone();
            let local_id_c = local_id.clone();
            tokio::spawn(async move {
                run_local_sessions_watcher(hub_c, engine_c, local_id_c).await;
            })
        };

        // 2. Local Hive NotificationStore watcher (instant push on push/ack/delete).
        let notify_task: Option<JoinHandle<()>> = state.hive.as_ref().map(|hive| {
            let hub_c = Arc::clone(&hub);
            let store = hive.mesh_shared.notifications();
            tokio::spawn(async move {
                let mut rx = store.subscribe_changes();
                while rx.changed().await.is_ok() {
                    let store_c = Arc::clone(&store);
                    if let Ok((list, unread)) = tokio::task::spawn_blocking(move || {
                        let list = store_c.list(false);
                        let unread = list.iter().filter(|r| !r.read).count();
                        (list, unread)
                    })
                    .await
                    {
                        hub_c.broadcast_notifications(list, unread);
                    }
                }
            })
        });

        // 3. Remote Hive workbench peer watchers (reconciled live via mesh topology).
        let mut remote_tasks: HashMap<String, (Arc<AtomicBool>, JoinHandle<()>)> = HashMap::new();
        let mut mesh_rx = state
            .hive
            .as_ref()
            .map(|h| h.mesh_shared.sse_tx.subscribe());
        let mut reconcile_tick = tokio::time::interval(REMOTE_RECONCILE_INTERVAL);
        reconcile_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

        let reconcile_remote_peers =
            |remote_tasks: &mut HashMap<String, (Arc<AtomicBool>, JoinHandle<()>)>| {
                let Some(ref hive) = state.hive else {
                    return;
                };
                let wanted: HashSet<String> = discover_online_remote_workbench_peers(hive)
                    .into_iter()
                    .collect();

                // Stop watchers for peers that went offline or disappeared.
                let stale: Vec<String> = remote_tasks
                    .keys()
                    .filter(|id| !wanted.contains(*id))
                    .cloned()
                    .collect();
                for id in stale {
                    if let Some((stop_flag, handle)) = remote_tasks.remove(&id) {
                        stop_flag.store(true, Ordering::Release);
                        handle.abort();
                    }
                    hub.remove_node_sessions(&id);
                }

                // Spawn watchers for newly online peers.
                for peer_id in wanted {
                    if remote_tasks.contains_key(&peer_id) {
                        continue;
                    }
                    let stop_flag = Arc::new(AtomicBool::new(false));
                    let hub_c = Arc::clone(&hub);
                    let hive_c = hive.clone();
                    let peer_c = peer_id.clone();
                    let stop_c = Arc::clone(&stop_flag);
                    let handle = tokio::spawn(async move {
                        run_remote_peer_session_watcher(hub_c, hive_c, peer_c, stop_c).await;
                    });
                    remote_tasks.insert(peer_id, (stop_flag, handle));
                }
            };

        reconcile_remote_peers(&mut remote_tasks);

        // Stay active while at least one browser subscriber is connected.
        let mut idle_deadline: Option<tokio::time::Instant> = None;
        loop {
            if hub.subscribers.load(Ordering::Acquire) == 0 {
                let deadline = *idle_deadline
                    .get_or_insert_with(|| tokio::time::Instant::now() + hub.idle_grace);
                let sleep = tokio::time::sleep_until(deadline);
                tokio::pin!(sleep);
                tokio::select! {
                    _ = hub.wake_supervisor.notified() => {
                        if hub.subscribers.load(Ordering::Acquire) > 0 {
                            idle_deadline = None;
                        }
                    }
                    _ = &mut sleep => {
                        if hub.subscribers.load(Ordering::Acquire) == 0 {
                            break;
                        }
                        idle_deadline = None;
                    }
                }
                continue;
            }
            idle_deadline = None;

            if let Some(ref mut mrx) = mesh_rx {
                tokio::select! {
                    _ = hub.wake_supervisor.notified() => {}
                    _ = reconcile_tick.tick() => {
                        reconcile_remote_peers(&mut remote_tasks);
                    }
                    mesh_res = mrx.recv() => {
                        match mesh_res {
                            Ok(_) | Err(broadcast::error::RecvError::Lagged(_)) => {
                                tokio::time::sleep(Duration::from_millis(250)).await;
                                while mrx.try_recv().is_ok() {}
                                reconcile_remote_peers(&mut remote_tasks);
                            }
                            Err(broadcast::error::RecvError::Closed) => {
                                mesh_rx = None;
                            }
                        }
                    }
                }
            } else {
                tokio::select! {
                    _ = hub.wake_supervisor.notified() => {}
                    _ = reconcile_tick.tick() => {}
                }
            }
        }

        // Teardown all upstream watchers -> true zero idle burn!
        local_engine_task.abort();
        if let Some(h) = notify_task {
            h.abort();
        }
        for (_, (stop_flag, handle)) in remote_tasks.drain() {
            stop_flag.store(true, Ordering::Release);
            handle.abort();
        }
        hub.clear_remote_cache(&local_id);

        hub.supervisor_running.store(false, Ordering::Release);
        // Race guard: if a new browser connected right as we exited, re-acquire and continue.
        if hub.subscribers.load(Ordering::Acquire) > 0
            && hub
                .supervisor_running
                .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
        {
            continue;
        }
        break;
    }
}

async fn run_local_sessions_watcher(
    hub: Arc<ClusterEventHub>,
    engine: WorkbenchEngine,
    local_node_id: String,
) {
    let mut rx = engine.subscribe_events();
    // Hydrate initial local session snapshot.
    let eng_init = engine.clone();
    if let Ok(list) =
        tokio::task::spawn_blocking(move || eng_init.list_sessions_filtered(false)).await
    {
        hub.update_node_sessions(&local_node_id, list, true);
    }

    loop {
        let dirty = match rx.recv().await {
            Ok((_, ev)) => matches!(
                ev,
                ServerEvent::SessionsChanged
                    | ServerEvent::WorkersUpdated { .. }
                    | ServerEvent::ApprovalRequested { .. }
                    | ServerEvent::ApprovalResolved { .. }
                    | ServerEvent::ElicitationRequested { .. }
                    | ServerEvent::ElicitationResolved { .. }
            ),
            Err(broadcast::error::RecvError::Lagged(_)) => true,
            Err(broadcast::error::RecvError::Closed) => break,
        };
        if !dirty {
            continue;
        }
        tokio::time::sleep(LOCAL_SESSIONS_DEBOUNCE).await;
        while rx.try_recv().is_ok() {}

        let eng_c = engine.clone();
        if let Ok(list) =
            tokio::task::spawn_blocking(move || eng_c.list_sessions_filtered(false)).await
        {
            hub.update_node_sessions(&local_node_id, list, true);
        }
    }
}

enum RemoteWsOutcome {
    /// Peer ran an older binary that ignored `?mode=events` and sent a full `snapshot`.
    LegacyPeer,
    /// Peer explicitly rejected us with HTTP 401/403 (ACL denied).
    AuthDenied,
    /// Transient transport/network disconnect.
    Disconnected,
}

fn parse_events_ws_text(
    text: &str,
) -> Result<Option<(Vec<SessionListItem>, Option<u64>)>, RemoteWsOutcome> {
    let Ok(val) = serde_json::from_str::<serde_json::Value>(text) else {
        return Ok(None);
    };
    let kind = val.get("type").and_then(|v| v.as_str()).unwrap_or("");
    match kind {
        "sessions_snapshot" => {
            let bots_gen = val.get("bots_gen").and_then(|v| v.as_u64());
            if let Some(arr) = val.get("sessions")
                && let Ok(list) = serde_json::from_value::<Vec<SessionListItem>>(arr.clone())
            {
                return Ok(Some((list, bots_gen)));
            }
            Ok(None)
        }
        // Older daemon ignored `?mode=events` and immediately sent a full session snapshot.
        "snapshot" => Err(RemoteWsOutcome::LegacyPeer),
        _ => Ok(None),
    }
}

async fn pump_remote_events_ws<S>(
    hub: &ClusterEventHub,
    peer_id: &str,
    stop: &AtomicBool,
    mut upstream_ws: tokio_tungstenite::WebSocketStream<S>,
) -> RemoteWsOutcome
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    use tokio_tungstenite::tungstenite::Message as TungMsg;

    while !stop.load(Ordering::Relaxed) {
        match tokio::time::timeout(Duration::from_secs(60), upstream_ws.next()).await {
            Ok(Some(Ok(TungMsg::Text(txt)))) => match parse_events_ws_text(txt.as_str()) {
                Ok(Some((list, bots_gen))) => {
                    hub.update_node_sessions(peer_id, list, bots_gen.is_some());
                    if let Some(bg) = bots_gen {
                        hub.notify_node_bots_changed(peer_id, bg);
                    }
                }
                Ok(None) => {}
                Err(outcome) => {
                    let _ = upstream_ws.send(TungMsg::Close(None)).await;
                    return outcome;
                }
            },
            Ok(Some(Ok(TungMsg::Ping(p)))) => {
                if upstream_ws.send(TungMsg::Pong(p)).await.is_err() {
                    return RemoteWsOutcome::Disconnected;
                }
            }
            Ok(Some(Ok(TungMsg::Pong(_)))) => {}
            Ok(Some(Ok(TungMsg::Close(_)))) | Ok(None) | Ok(Some(Err(_))) => {
                return RemoteWsOutcome::Disconnected;
            }
            Ok(Some(Ok(_))) => {}
            Err(_) => {
                // Idle check: send a ping to detect half-open TCP links promptly.
                if upstream_ws.send(TungMsg::Ping(Bytes::new())).await.is_err() {
                    return RemoteWsOutcome::Disconnected;
                }
            }
        }
    }
    let _ = upstream_ws.send(TungMsg::Close(None)).await;
    RemoteWsOutcome::Disconnected
}

async fn connect_and_watch_remote_events_ws(
    hub: &ClusterEventHub,
    hive: &HiveWebState,
    peer_id: &str,
    stop: &AtomicBool,
) -> RemoteWsOutcome {
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;

    let shared = Arc::clone(&hive.mesh_shared);
    let target = peer_id.to_owned();
    let direct_addr =
        tokio::task::spawn_blocking(move || anix_hive::resolve_node_http_addr(&shared, &target))
            .await
            .ok()
            .flatten();
    let relay_fallback = hive
        .mesh_shared
        .relay_client()
        .filter(|r| r.has_peer(peer_id));
    let hive_token = hive.mesh_shared.token();
    let pq_cfg = hive.mesh_shared.pq_config();

    let has_relay = relay_fallback.is_some();
    let cooldown = direct_path_cooldown();
    if let Some(addr) = direct_addr
        && cooldown.should_try_direct(&addr, has_relay)
    {
        let ws_url = format!("ws://{addr}/v1/workbench/ws?mode=events");
        if let Ok(mut req) = ws_url.into_client_request() {
            req.headers_mut().insert(
                HeaderName::from_static("x-anix-ingress"),
                HeaderValue::from_static("human"),
            );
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
            let (connect_timeout, pq_timeout) = direct_timeouts(has_relay);
            if let Some(ref cfg) = pq_cfg {
                if let Ok(Ok(tcp)) =
                    tokio::time::timeout(connect_timeout, tokio::net::TcpStream::connect(&addr))
                        .await
                {
                    let _ = tcp.set_nodelay(true);
                    if let Ok(Ok(pq_stream)) =
                        tokio::time::timeout(pq_timeout, connect_pq_async(tcp, cfg)).await
                    {
                        match tokio::time::timeout(
                            pq_timeout,
                            tokio_tungstenite::client_async(req, pq_stream),
                        )
                        .await
                        {
                            Ok(Ok((ws, _))) => {
                                cooldown.record_direct_success(&addr);
                                return pump_remote_events_ws(hub, peer_id, stop, ws).await;
                            }
                            Ok(Err(tokio_tungstenite::tungstenite::Error::Http(resp)))
                                if matches!(
                                    resp.status(),
                                    StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN
                                ) =>
                            {
                                cooldown.record_direct_success(&addr);
                                return RemoteWsOutcome::AuthDenied;
                            }
                            _ => {
                                cooldown.record_direct_failure(&addr);
                            }
                        }
                    } else {
                        cooldown.record_direct_failure(&addr);
                    }
                } else {
                    cooldown.record_direct_failure(&addr);
                }
            } else {
                match tokio::time::timeout(connect_timeout, tokio_tungstenite::connect_async(req))
                    .await
                {
                    Ok(Ok((ws, _))) => {
                        cooldown.record_direct_success(&addr);
                        return pump_remote_events_ws(hub, peer_id, stop, ws).await;
                    }
                    Ok(Err(tokio_tungstenite::tungstenite::Error::Http(resp)))
                        if matches!(
                            resp.status(),
                            StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN
                        ) =>
                    {
                        cooldown.record_direct_success(&addr);
                        return RemoteWsOutcome::AuthDenied;
                    }
                    _ => {
                        cooldown.record_direct_failure(&addr);
                    }
                }
            }
        }
    }

    if let Some(relay) = relay_fallback {
        match relay
            .open_ws_tunnel(peer_id, "mode=events".to_owned(), false, Duration::from_secs(12))
            .await
        {
            Ok(mut tunnel) => {
                while !stop.load(Ordering::Relaxed) {
                    let Some(text) = tunnel.recv_text().await else {
                        break;
                    };
                    match parse_events_ws_text(&text) {
                        Ok(Some((list, bots_gen))) => {
                            hub.update_node_sessions(peer_id, list, bots_gen.is_some());
                            if let Some(bg) = bots_gen {
                                hub.notify_node_bots_changed(peer_id, bg);
                            }
                        }
                        Ok(None) => {}
                        Err(outcome) => {
                            tunnel.close();
                            return outcome;
                        }
                    }
                }
                tunnel.close();
            }
            Err(err) if err.to_ascii_lowercase().contains("acl denied") => {
                return RemoteWsOutcome::AuthDenied;
            }
            Err(_) => {}
        }
    }

    RemoteWsOutcome::Disconnected
}

async fn fetch_remote_sessions_legacy_http(
    hive: &HiveWebState,
    peer_id: &str,
    etag: &mut Option<String>,
) -> Result<Option<Vec<SessionListItem>>, StatusCode> {
    let mut src_hdrs = HeaderMap::new();
    if let Some(ref tag) = *etag
        && let Ok(hv) = HeaderValue::from_str(tag)
    {
        src_hdrs.insert(header::IF_NONE_MATCH, hv);
    }
    let (status, resp_hdrs, body) = call_remote_node_http(
        hive,
        peer_id,
        "GET",
        "api/sessions",
        &src_hdrs,
        b"",
        true,
        Duration::from_secs(12),
        8 * 1024 * 1024,
    )
    .await
    .map_err(|_| StatusCode::BAD_GATEWAY)?;

    if status == StatusCode::NOT_MODIFIED {
        return Ok(None);
    }
    if matches!(status, StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN) {
        return Err(status);
    }
    if status.is_success() {
        if let Some(new_etag) = resp_hdrs.get(header::ETAG).and_then(|v| v.to_str().ok()) {
            *etag = Some(new_etag.to_owned());
        }
        if let Ok(list) = serde_json::from_slice::<Vec<SessionListItem>>(&body) {
            return Ok(Some(list));
        }
    }

    Err(StatusCode::BAD_GATEWAY)
}

async fn run_remote_peer_session_watcher(
    hub: Arc<ClusterEventHub>,
    hive: HiveWebState,
    peer_id: String,
    stop: Arc<AtomicBool>,
) {
    let mut backoff_secs = 2u64;
    let mut legacy_until: Option<Instant> = None;
    let mut legacy_etag: Option<String> = None;

    while !stop.load(Ordering::Relaxed) {
        if let Some(until) = legacy_until {
            if Instant::now() < until {
                match fetch_remote_sessions_legacy_http(&hive, &peer_id, &mut legacy_etag).await {
                    Ok(Some(list)) => {
                        hub.update_node_sessions(&peer_id, list, false);
                    }
                    Ok(None) => {}
                    Err(StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN) => {
                        tokio::time::sleep(Duration::from_secs(60)).await;
                        continue;
                    }
                    Err(_) => {}
                }
                tokio::time::sleep(LEGACY_POLL_INTERVAL).await;
                continue;
            }
            legacy_until = None;
        }

        let started = Instant::now();
        match connect_and_watch_remote_events_ws(&hub, &hive, &peer_id, &stop).await {
            RemoteWsOutcome::LegacyPeer => {
                legacy_until = Some(Instant::now() + LEGACY_REPROBE_INTERVAL);
                legacy_etag = None;
                continue;
            }
            RemoteWsOutcome::AuthDenied => {
                tokio::time::sleep(Duration::from_secs(60)).await;
                continue;
            }
            RemoteWsOutcome::Disconnected => {
                if stop.load(Ordering::Relaxed) {
                    break;
                }
                if started.elapsed() >= Duration::from_secs(15) {
                    backoff_secs = 2;
                }
                tokio::time::sleep(Duration::from_secs(backoff_secs)).await;
                backoff_secs = (backoff_secs * 2).min(15);
            }
        }
    }
}

/// `GET /api/cluster/events` — unified, ref-counted SSE stream of real-time cluster sessions,
/// Hive notifications, and local plugin lifecycle events.
pub(super) async fn api_cluster_events(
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
            "cluster event stream is restricted to the local workbench UI",
        );
    }

    let hub = Arc::clone(&state.cluster_events);
    let (rx, guard) = hub.subscribe(&state);

    let init_state = state.clone();
    let init_hub = Arc::clone(&hub);
    let initial_json = tokio::task::spawn_blocking(move || init_hub.build_init_payload(&init_state))
        .await
        .unwrap_or_else(|_| r#"{"type":"cluster_init","sessions_by_node":{},"notifications":[],"unread_notifications":0,"plugins_rev":0}"#.to_owned());

    struct StreamState {
        initial: Option<String>,
        rx: broadcast::Receiver<String>,
        hub: Arc<ClusterEventHub>,
        app_state: AppState,
        _guard: ClusterSseGuard,
    }

    let s = StreamState {
        initial: Some(initial_json),
        rx,
        hub,
        app_state: state,
        _guard: guard,
    };

    let sse_stream = stream::unfold(s, |mut st| async move {
        if let Some(first) = st.initial.take() {
            return Some((
                Ok::<SseEvent, Infallible>(SseEvent::default().data(first)),
                st,
            ));
        }
        loop {
            match st.rx.recv().await {
                Ok(data) => {
                    return Some((
                        Ok::<SseEvent, Infallible>(SseEvent::default().data(data)),
                        st,
                    ));
                }
                Err(broadcast::error::RecvError::Lagged(_)) => {
                    // Re-hydrate cleanly with a fresh `cluster_init` snapshot after lag.
                    let hub_c = Arc::clone(&st.hub);
                    let state_c = st.app_state.clone();
                    if let Ok(fresh) =
                        tokio::task::spawn_blocking(move || hub_c.build_init_payload(&state_c))
                            .await
                    {
                        return Some((
                            Ok::<SseEvent, Infallible>(SseEvent::default().data(fresh)),
                            st,
                        ));
                    }
                }
                Err(broadcast::error::RecvError::Closed) => return None,
            }
        }
    });

    Sse::new(sse_stream)
        .keep_alive(KeepAlive::new().interval(Duration::from_secs(15)))
        .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    fn sample_peer(
        id: &str,
        scheme: &str,
        caps: &[&str],
        labels: &[(&str, &str)],
        is_relay: bool,
        enabled: bool,
    ) -> anix_hive::TopologyPeerView {
        anix_hive::TopologyPeerView {
            id: id.to_owned(),
            endpoint: format!("{scheme}://127.0.0.1:19001"),
            scheme: scheme.to_owned(),
            capabilities: caps.iter().map(|s| (*s).to_owned()).collect(),
            labels: labels
                .iter()
                .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
                .collect::<BTreeMap<_, _>>(),
            taints: Vec::new(),
            is_relay,
            dynamic: false,
            enabled,
            cost_tier: 1,
            max_concurrency: 4,
            inflight: 0,
            ewma_latency_ms: 10.0,
            successes: 1,
            failures: 0,
            pheromones: BTreeMap::new(),
        }
    }

    #[test]
    fn remote_workbench_peer_filter_handles_direct_relay_maildir_and_iot() {
        let local_id = "mac-local";
        assert!(is_remote_workbench_peer(
            &sample_peer(
                "win-1",
                "http",
                &["spawn.agent", "exec.win-1"],
                &[],
                false,
                true
            ),
            local_id
        ));
        assert!(is_remote_workbench_peer(
            &sample_peer("nat-peer", "relay", &["spawn.agent"], &[], false, true),
            local_id
        ));
        // Local self, maildir workers, pure relays, disabled peers, and IoT/light nodes are excluded.
        assert!(!is_remote_workbench_peer(
            &sample_peer(local_id, "http", &["spawn.agent"], &[], false, true),
            local_id
        ));
        assert!(!is_remote_workbench_peer(
            &sample_peer("worker-1", "maildir", &["spawn.agent"], &[], false, true),
            local_id
        ));
        assert!(!is_remote_workbench_peer(
            &sample_peer("relay-hub", "https", &[], &[], true, true),
            local_id
        ));
        assert!(!is_remote_workbench_peer(
            &sample_peer("offline-1", "http", &["spawn.agent"], &[], false, false),
            local_id
        ));
        assert!(!is_remote_workbench_peer(
            &sample_peer(
                "esp32-lamp",
                "http",
                &["describe.esp32-lamp", "tool.esp32-lamp"],
                &[("os", "espidf")],
                false,
                true
            ),
            local_id
        ));
    }

    #[test]
    fn events_ws_parser_distinguishes_sessions_snapshot_and_legacy_snapshot() {
        let ok = parse_events_ws_text(
            r#"{"type":"sessions_snapshot","gen":3,"bots_gen":7,"sessions":[]}"#,
        );
        assert!(matches!(ok, Ok(Some((ref v, Some(7)))) if v.is_empty()));

        let ok_no_bots = parse_events_ws_text(r#"{"type":"sessions_snapshot","gen":3,"sessions":[]}"#);
        assert!(matches!(ok_no_bots, Ok(Some((ref v, None))) if v.is_empty()));

        let legacy = parse_events_ws_text(r#"{"type":"snapshot","snapshot":{"session_id":"s-1"}}"#);
        assert!(matches!(legacy, Err(RemoteWsOutcome::LegacyPeer)));

        let ignored = parse_events_ws_text(r#"{"type":"host_changed"}"#);
        assert!(matches!(ignored, Ok(None)));
    }

    #[test]
    fn notify_store_changed_broadcasts_sse_frame_only_when_subscribers_present() {
        let hub = ClusterEventHub::new();
        let mut rx = hub.broadcast_tx.subscribe();

        // Zero subscribers: suppressed without queuing traffic.
        hub.notify_store_changed("ui_prefs", &["bot_order".to_owned()]);
        assert!(rx.try_recv().is_err());

        // Active subscriber: emits lightweight `store_changed` frame with `ns`, `key`, and `keys`.
        hub.subscribers.store(1, Ordering::Release);
        hub.notify_store_changed("ui_prefs", &["bot_order".to_owned()]);
        let raw = rx.try_recv().expect("store_changed SSE payload");
        let parsed: serde_json::Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(parsed["type"], "store_changed");
        assert_eq!(parsed["ns"], "ui_prefs");
        assert_eq!(parsed["key"], "bot_order");
        assert_eq!(parsed["keys"], serde_json::json!(["bot_order"]));
    }

    fn sample_notification(
        id: &str,
        created_at_ms: u64,
        read: bool,
        body: String,
    ) -> anix_hive::notifications::NotificationRecord {
        anix_hive::notifications::NotificationRecord {
            id: id.to_owned(),
            created_at_ms,
            from_node: "debian-dev".to_owned(),
            from_role: "admin".to_owned(),
            from_tags: Vec::new(),
            trust: "peer_report".to_owned(),
            severity: "info".to_owned(),
            level: "ambient".to_owned(),
            bot_id: Some("anix-agent".to_owned()),
            request_id: None,
            title: format!("Title {id}"),
            body,
            read,
        }
    }

    #[test]
    fn compact_notifications_for_sse_preserves_unread_caps_size_and_truncates_utf8_cleanly() {
        // 1. 12 unread + 40 read records -> keeps all 12 unread + 18 newest read = 30 total.
        let mut records = Vec::new();
        for i in 0..40u64 {
            records.push(sample_notification(
                &format!("read-{i:02}"),
                1_000 + i * 10,
                true,
                "x".repeat(4_000),
            ));
        }
        // Include older unread items and a multi-byte UTF-8 body right above 320 chars.
        let cjk_long = "你好世界🚀".repeat(80); // 400 chars (> 320)
        let exact_320 = "a".repeat(320);
        for i in 0..12u64 {
            let body = if i == 0 {
                cjk_long.clone()
            } else if i == 1 {
                exact_320.clone()
            } else {
                format!("unread-{i}")
            };
            records.push(sample_notification(
                &format!("unread-{i:02}"),
                100 + i,
                false,
                body,
            ));
        }

        let compact = compact_notifications_for_sse(records);
        assert_eq!(compact.len(), 30);
        assert_eq!(compact.iter().filter(|r| !r.read).count(), 12);
        assert_eq!(compact.iter().filter(|r| r.read).count(), 18);
        // Sorted newest-first.
        assert!(compact.windows(2).all(|w| w[0].created_at_ms >= w[1].created_at_ms));

        let cjk_rec = compact.iter().find(|r| r.id == "unread-00").unwrap();
        assert_eq!(cjk_rec.body.chars().count(), 321); // 320 chars + '…'
        assert!(cjk_rec.body.ends_with('…'));

        let exact_rec = compact.iter().find(|r| r.id == "unread-01").unwrap();
        assert_eq!(exact_rec.body, exact_320);
        assert!(!exact_rec.body.ends_with('…'));

        // 2. 65 unread + 10 read -> caps total at 50 (all unread, newest first), while broadcast
        //    still carries the true full `unread_count = 65`!
        let mut many_unread = Vec::new();
        for i in 0..65u64 {
            many_unread.push(sample_notification(
                &format!("u-{i:02}"),
                5_000 + i,
                false,
                "z".repeat(500),
            ));
        }
        for i in 0..10u64 {
            many_unread.push(sample_notification(
                &format!("r-{i:02}"),
                9_000 + i,
                true,
                "read".to_owned(),
            ));
        }
        let hub = ClusterEventHub::new();
        let mut rx = hub.broadcast_tx.subscribe();
        hub.subscribers.store(1, Ordering::Release);
        let true_unread = many_unread.iter().filter(|r| !r.read).count();
        hub.broadcast_notifications(many_unread, true_unread);
        let raw = rx.try_recv().expect("notifications SSE payload");
        let parsed: serde_json::Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(parsed["type"], "notifications");
        assert_eq!(parsed["unread_count"], 65);
        let sent_list = parsed["notifications"].as_array().unwrap();
        assert_eq!(sent_list.len(), 50);
        assert!(sent_list.iter().all(|item| item["read"] == false));
        assert!(sent_list[0]["id"] == "u-64");
    }

    #[test]
    fn bots_gen_capability_propagates_via_init_list_and_node_sessions_and_cleans_on_offline() {
        let hub = ClusterEventHub::new();
        let mut rx = hub.broadcast_tx.subscribe();
        hub.subscribers.store(1, Ordering::Release);

        // Seed remote bots_gen (even initial 0/1 which suppresses `node_bots_changed` broadcast)
        // and verify `bots_gen_nodes_for` returns local + cached modern peers sorted & deduped.
        hub.notify_node_bots_changed("debian-dev", 0);
        hub.notify_node_bots_changed("cdn-01", 1);
        assert!(rx.try_recv().is_err(), "initial seed <= 1 stays quiet");
        assert_eq!(
            hub.bots_gen_nodes_for("cdn-01"),
            vec!["cdn-01".to_owned(), "debian-dev".to_owned()]
        );

        // `update_node_sessions(..., true)` stamps `"has_bots_gen": true` into `node_sessions`.
        hub.update_node_sessions("debian-dev", Vec::new(), true);
        let raw_modern = rx.try_recv().expect("modern node_sessions frame");
        let parsed_modern: serde_json::Value = serde_json::from_str(&raw_modern).unwrap();
        assert_eq!(parsed_modern["type"], "node_sessions");
        assert_eq!(parsed_modern["node_id"], "debian-dev");
        assert_eq!(parsed_modern["has_bots_gen"], true);

        // `update_node_sessions(..., false)` (legacy peer) omits `"has_bots_gen"`.
        hub.update_node_sessions("luthicszhao-mb3", Vec::new(), false);
        let raw_legacy = rx.try_recv().expect("legacy node_sessions frame");
        let parsed_legacy: serde_json::Value = serde_json::from_str(&raw_legacy).unwrap();
        assert_eq!(parsed_legacy["type"], "node_sessions");
        assert_eq!(parsed_legacy["node_id"], "luthicszhao-mb3");
        assert!(parsed_legacy.get("has_bots_gen").is_none());

        // `remove_node_sessions` removes both cached sessions and cached `bots_gen` entry.
        hub.remove_node_sessions("debian-dev");
        let raw_off = rx.try_recv().expect("node_offline frame");
        let parsed_off: serde_json::Value = serde_json::from_str(&raw_off).unwrap();
        assert_eq!(parsed_off["type"], "node_offline");
        assert_eq!(parsed_off["node_id"], "debian-dev");
        assert_eq!(hub.bots_gen_nodes_for("cdn-01"), vec!["cdn-01".to_owned()]);
    }
}
