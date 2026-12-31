//! Multi-session headless engine bridging [`WorkbenchHost`] to `anix-web`'s Axum HTTP/WS server.

use std::collections::{HashMap, HashSet, VecDeque};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use anix_proto::trace::ContextWatermark;
use serde::{Deserialize, Serialize};
use tokio::sync::broadcast;
use uuid::Uuid;
use workbench_core::approve::{
    ApprovalResponseWire, ApprovalServer, PendingApproval, PendingElicitation,
};
use workbench_core::attention::{
    AttentionIngestRequest, AttentionIngestResult, AttentionReport, AttentionTracker,
};
use workbench_core::config::{AgentConfig, AgentState};
use workbench_core::import::{
    ImportSource, ImportedRole, discover_all_sessions, find_dsh_session_file, load_external_session,
};
use workbench_core::inflight::{
    InflightRecoveryPolicy, InflightShutdownReason, InflightTurnRecord, clear_inflight_turn,
    load_inflight_turn, mark_inflight_user_cancelled_and_clear, save_inflight_turn,
    scan_inflight_turns,
};
use workbench_core::models::{
    ModelsCacheFile, ModelsFile, evaluate_session_cost, format_money, query_anix_models,
    resolve_context_window,
};
use workbench_core::node_config::{
    AgentPrefsUpdateRequest, AgentPrefsView, resolve_anix_config_path,
};
use workbench_core::session::{
    SessionMeta, SessionStore, effective_import_source, format_provider_model,
    inspect_acp_session_telemetry, normalize_cwd_path, now_rfc3339,
    parse_provider_model_spec_with_cache, resolve_anix_acp_bin, resolve_anix_bin,
    save_session_meta,
};
use workbench_core::usage_stats::NodeUsageStats;
use workbench_core::wal_view::{
    WalGraph, analyze_wal_context, load_recent_replay, resolve_resumable_leaf,
};
use workbench_core::workbench::{
    ApprovalDecision, EnqueueApprovalOutcome, JournalWriteOp, NoticeSeverity, RuntimeEffect,
    SessionRuntime, WorkbenchHost, WorkerRuntime, acp_mode_for_policy,
};
use workbench_core::worker::{
    WorkerHandle, WorkerMessage, WorkerSpec, ensure_maildir, run_anix_fork,
};
use workbench_core::worktree::{
    WorkerIsolation, create_git_worktree, detect_git_status, finalize_isolation,
};
use workbench_proto::{
    ApprovalPolicy, ClientCommand, ContextBreakdownDto, CreateSessionRequest,
    CustomSlashCommandDto, DiffResponse, ExternalSessionDto, HostInfo, ServerEvent,
    SessionListItem, SessionSnapshot, SnapshotOptions, TimelineHistoryPage, TimelineItem,
    TimelinePatch, TimelineView, UploadedMediaDto, WalTreeNodeDto, WalTreeResponse,
    filter_server_event_for_view,
};

const MAX_EVENT_RING: usize = 2048;
const BROADCAST_CAPACITY: usize = 4096;
const PATCH_COALESCE_WINDOW: Duration = Duration::from_millis(20);
const SESSIONS_CHANGED_COALESCE_WINDOW: Duration = Duration::from_millis(750);
const META_FLUSH_COALESCE_WINDOW: Duration = Duration::from_millis(250);
const USAGE_CACHE_TTL: Duration = Duration::from_secs(60);
const OPEN_SESSION_SOFT_CAP: usize = 32;
const OPEN_SESSION_OVER_CAP_IDLE: Duration = Duration::from_secs(120);
const MAX_CACHED_JOURNAL_HANDLES: usize = 32;

/// Live worker process + task telemetry returned by [`WorkbenchEngine::runtime_inventory`].
#[derive(Debug, Clone)]
pub struct EngineWorkerRuntimeInfo {
    pub worker_id: String,
    pub pid: u32,
    pub acp_child_pid: Option<u32>,
    pub alive: bool,
    pub busy: bool,
    pub active_tools: Vec<workbench_proto::ActiveToolSnapshot>,
    pub background_tasks: Vec<workbench_proto::BackgroundTaskSnapshot>,
    pub active_subagents: Vec<workbench_proto::ActiveSubagentSnapshot>,
}

/// Live session runtime state returned by [`WorkbenchEngine::runtime_inventory`].
#[derive(Debug, Clone)]
pub struct EngineSessionRuntimeInfo {
    pub session_id: String,
    pub title: String,
    pub cwd: PathBuf,
    pub backend: String,
    pub acp_profile: Option<String>,
    pub acp_session_id: Option<String>,
    pub parent_session_id: Option<String>,
    pub busy: bool,
    pub workers: Vec<EngineWorkerRuntimeInfo>,
}

/// Complete on-demand inventory of live host workers, ACP mux servers, and active tasks.
#[derive(Debug, Clone)]
pub struct EngineRuntimeInventory {
    pub daemon_pid: u32,
    pub sessions: Vec<EngineSessionRuntimeInfo>,
    pub mux_servers: Vec<anix_acp::mux::MuxServerProcessInfo>,
}

/// Summary of one currently busy session returned by [`WorkbenchEngine::drain_status`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BusySessionInfo {
    pub session_id: String,
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bot_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub acp_profile: Option<String>,
    pub busy_secs: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt_summary: Option<String>,
}

/// Live drain state and active busy-session snapshot (`GET/POST /api/daemon/drain`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DrainStatus {
    pub ok: bool,
    pub draining: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub drain_since_unix: Option<i64>,
    pub busy_count: usize,
    pub busy_sessions: Vec<BusySessionInfo>,
    pub inflight_count: usize,
}

/// Options passed from `anix-web` CLI to initialize [`WorkbenchEngine`].
#[derive(Debug, Clone)]
pub struct EngineConfig {
    pub cwd: PathBuf,
    pub anix_bin: Option<PathBuf>,
    pub acp_bin: Option<PathBuf>,
    pub config_file: Option<PathBuf>,
    pub base_shell: Option<String>,
    pub sandbox: Option<String>,
    pub mode: Option<ApprovalPolicy>,
}

/// Summary returned by [`WorkbenchEngine::reload_anix_providers`].
#[derive(Debug, Clone)]
pub struct ProviderReloadSummary {
    pub provider_count: usize,
    pub known_models: Vec<String>,
    pub default_provider: Option<String>,
    pub default_model: Option<String>,
}

/// Metadata for an image/file uploaded via `POST /api/media`.
#[derive(Debug, Clone)]
pub struct StoredMedia {
    pub mime: String,
    pub filename: String,
    pub path: PathBuf,
}

enum PumpEvent {
    Worker {
        session_id: String,
        msg: Box<WorkerMessage>,
    },
    Approval(PendingApproval),
    Elicitation(PendingElicitation),
    Tick,
}

/// Default idle timeout before sleeping an unused ACP child process (15 minutes).
/// Overridable via `ANIX_ACP_IDLE_SLEEP_SECS` (`0` disables idle sleep).
fn acp_idle_sleep_duration() -> Option<Duration> {
    let secs = std::env::var("ANIX_ACP_IDLE_SLEEP_SECS")
        .ok()
        .and_then(|s| s.trim().parse::<u64>().ok())
        .unwrap_or(900);
    (secs > 0).then(|| Duration::from_secs(secs))
}

/// Default idle timeout before unloading a cold persisted `SessionRuntime` with zero live workers
/// from memory (`15 minutes`, overridable via `ANIX_IDLE_SESSION_EVICT_SECS`; `0` disables).
fn idle_session_evict_duration() -> Option<Duration> {
    let secs = std::env::var("ANIX_IDLE_SESSION_EVICT_SECS")
        .ok()
        .and_then(|s| s.trim().parse::<u64>().ok())
        .unwrap_or(900);
    (secs > 0).then(|| Duration::from_secs(secs))
}

#[derive(Debug, Default)]
struct MetaFlushState {
    dirty: HashMap<PathBuf, (u64, SessionMeta)>,
    revs: HashMap<PathBuf, u64>,
    shutdown: bool,
    exited: bool,
}

#[derive(Debug, Default)]
struct ListSessionsFlight {
    in_flight: bool,
    generation: u64,
    last_result: Option<Arc<Vec<SessionListItem>>>,
}

type UsageCacheKey = (String, Option<u32>, bool);

#[derive(Debug, Clone)]
struct UsageCacheEntry {
    stats: Arc<NodeUsageStats>,
    computed_at: Instant,
}

#[derive(Debug, Default)]
struct UsageCacheState {
    entries: HashMap<UsageCacheKey, UsageCacheEntry>,
    refreshing: HashSet<UsageCacheKey>,
}

struct CachedJournalHandle {
    file: std::fs::File,
    #[cfg(unix)]
    dev: u64,
    #[cfg(unix)]
    ino: u64,
}

impl CachedJournalHandle {
    fn open_append(path: &Path) -> io::Result<Self> {
        let file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)?;
        #[cfg(unix)]
        let (dev, ino) = {
            use std::os::unix::fs::MetadataExt;
            let meta = file.metadata()?;
            (meta.dev(), meta.ino())
        };
        Ok(Self {
            file,
            #[cfg(unix)]
            dev,
            #[cfg(unix)]
            ino,
        })
    }

    fn matches_path(&self, path: &Path) -> bool {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            std::fs::metadata(path)
                .map(|m| m.dev() == self.dev && m.ino() == self.ino)
                .unwrap_or(false)
        }
        #[cfg(not(unix))]
        {
            let _ = path;
            false
        }
    }
}

/// Outcome returned by [`WorkbenchEngine::recover_bot_session`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecoverSessionOutcome {
    pub session_id: String,
    pub recycled_mux: bool,
    pub retried: bool,
}

/// Lightweight idle, context-token, and `/compact` capability metrics for a session.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct SessionIdleMetrics {
    pub busy: bool,
    pub compacting: bool,
    pub pending_approvals_count: usize,
    pub pending_elicitations_count: usize,
    pub last_context_tokens: Option<u64>,
    pub last_context_max_tokens: Option<u64>,
    pub turn_count: u32,
    pub created_at_unix: i64,
    pub last_activity_unix: i64,
    pub supports_compact: bool,
}

/// Walk backwards from the tail of a Bot session's timeline to find an unanswered human
/// `UserMessage` (returns `None` if a `BotSay` or `BotRollover` already appeared more recently).
fn find_unanswered_trailing_human_prompt(
    items: &[workbench_proto::TimelineItem],
) -> Option<String> {
    for item in items.iter().rev() {
        match &item.kind {
            workbench_proto::TimelineItemKind::BotSay { .. }
            | workbench_proto::TimelineItemKind::BotRollover { .. } => return None,
            workbench_proto::TimelineItemKind::UserMessage { origin, text, .. } => {
                let is_human = origin.as_ref().is_none_or(|o| o.is_human());
                if is_human && !text.trim().is_empty() {
                    return Some(text.trim().to_owned());
                }
            }
            _ => {}
        }
    }
    None
}

fn run_journal_writer_loop(rx: mpsc::Receiver<JournalWriteOp>) {
    let mut handles: HashMap<PathBuf, CachedJournalHandle> = HashMap::new();
    while let Ok(op) = rx.recv() {
        match op {
            JournalWriteOp::Append { path, line } => {
                // Never recreate a deleted session directory on a stale queued append.
                if !path.parent().is_some_and(Path::exists) {
                    handles.remove(&path);
                    continue;
                }
                // Drop stale handles if `timeline.jsonl` was atomically replaced (new inode) by
                // hydration compaction or another process so appends never land in an unlinked FD.
                if handles.get(&path).is_some_and(|h| !h.matches_path(&path)) {
                    handles.remove(&path);
                }
                if handles.len() >= MAX_CACHED_JOURNAL_HANDLES && !handles.contains_key(&path) {
                    handles.clear();
                }
                let ok = if let Some(h) = handles.get_mut(&path) {
                    h.file.write_all(line.as_bytes()).is_ok()
                } else if let Ok(mut h) = CachedJournalHandle::open_append(&path) {
                    let res = h.file.write_all(line.as_bytes()).is_ok();
                    #[cfg(unix)]
                    if res {
                        handles.insert(path.clone(), h);
                    }
                    res
                } else {
                    false
                };
                if !ok {
                    handles.remove(&path);
                }
            }
            JournalWriteOp::Reset { path, line } => {
                handles.remove(&path);
                if !path.parent().is_some_and(Path::exists) {
                    continue;
                }
                let tmp = path.with_extension("jsonl.tmp");
                if let Ok(mut f) = std::fs::File::create(&tmp)
                    && f.write_all(line.as_bytes()).is_ok()
                    && f.flush().is_ok()
                {
                    let _ = std::fs::rename(&tmp, &path);
                }
            }
            JournalWriteOp::CompactIfOversized {
                path,
                line,
                threshold_bytes,
            } => {
                let bytes = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
                if bytes > threshold_bytes && path.parent().is_some_and(Path::exists) {
                    handles.remove(&path);
                    let tmp = path.with_extension("jsonl.tmp");
                    if let Ok(mut f) = std::fs::File::create(&tmp)
                        && f.write_all(line.as_bytes()).is_ok()
                        && f.flush().is_ok()
                    {
                        let _ = std::fs::rename(&tmp, &path);
                    }
                }
            }
            JournalWriteOp::Close { path } => {
                handles.remove(&path);
            }
            JournalWriteOp::Flush(signal) => {
                for f in handles.values_mut() {
                    let _ = f.file.flush();
                }
                let (lock, cv) = &*signal;
                if let Ok(mut done) = lock.lock() {
                    *done = true;
                    cv.notify_all();
                }
            }
        }
    }
}

fn run_meta_flusher_loop(flusher: Arc<(Mutex<MetaFlushState>, Condvar)>, io_lock: Arc<Mutex<()>>) {
    loop {
        let batch: Vec<(PathBuf, u64, SessionMeta)> = {
            let mut st = flusher.0.lock().unwrap();
            while st.dirty.is_empty() && !st.shutdown {
                st = flusher.1.wait(st).unwrap();
            }
            if st.dirty.is_empty() && st.shutdown {
                st.exited = true;
                flusher.1.notify_all();
                break;
            }
            if !st.shutdown {
                let (next_st, _) = flusher
                    .1
                    .wait_timeout(st, META_FLUSH_COALESCE_WINDOW)
                    .unwrap();
                st = next_st;
            }
            st.dirty
                .drain()
                .map(|(dir, (rev, meta))| (dir, rev, meta))
                .collect()
        };
        for (dir, rev, meta) in batch {
            let _io = io_lock.lock().unwrap_or_else(|p| p.into_inner());
            let still_latest = flusher
                .0
                .lock()
                .ok()
                .is_some_and(|st| st.revs.get(&dir).copied() == Some(rev));
            if still_latest && dir.exists() {
                let _ = save_session_meta(&dir, &meta);
            }
        }
    }
}

#[derive(Debug)]
struct SpawnWorkerRequest {
    spec: WorkerSpec,
    acp_mux_pool: Arc<anix_acp::mux::AcpMuxPool>,
    w_tx: mpsc::Sender<WorkerMessage>,
    reply: mpsc::SyncSender<io::Result<WorkerHandle>>,
}

#[derive(Debug)]
struct EngineInner {
    host: WorkbenchHost,
    media_dir: PathBuf,
    media_store: HashMap<String, StoredMedia>,
    media_order: VecDeque<String>,
    pump_tx: mpsc::Sender<PumpEvent>,
    /// Dedicated long-lived OS thread for `Command::spawn` so child workers are never parented
    /// to transient Tokio `spawn_blocking` or per-connection `attach` threads (critical on Linux).
    spawn_tx: mpsc::Sender<SpawnWorkerRequest>,
    /// Async timeline journal writer channel attached to every open `SessionRuntime`.
    journal_tx: mpsc::Sender<JournalWriteOp>,
    hive_mesh: Option<Arc<anix_hive::MeshSharedState>>,
    acp_mux_pool: Arc<anix_acp::mux::AcpMuxPool>,
}

type StdEventSubscribers = Arc<Mutex<Vec<mpsc::Sender<(u64, ServerEvent)>>>>;

/// Thread-safe multi-session workbench engine powering `anix-agent daemon` and `anix-web`.
#[derive(Clone, Debug)]
pub struct WorkbenchEngine {
    inner: Arc<Mutex<EngineInner>>,
    events_tx: broadcast::Sender<(u64, ServerEvent)>,
    /// Monotonic event sequence cursor for gap-free incremental reconnect (`since_seq`).
    next_seq: Arc<AtomicU64>,
    /// Bounded replay ring buffer of recent `(seq, ServerEvent)` frames.
    event_ring: Arc<Mutex<VecDeque<(u64, ServerEvent)>>>,
    /// Blocking (std) sequenced fan-out used by attached local frontends over `host.sock`.
    std_subs: StdEventSubscribers,
    /// Coalesced async `meta.json` writer keeping NVMe I/O off `self.inner.lock()`.
    meta_flusher: Arc<(Mutex<MetaFlushState>, Condvar)>,
    /// Serializes sync and async `meta.json` writes so stale queued snapshots never overwrite newer state.
    meta_io_lock: Arc<Mutex<()>>,
    /// Single-flight barrier collapsing concurrent `GET /api/sessions` bursts.
    list_sessions_sf: Arc<(Mutex<ListSessionsFlight>, Condvar)>,
    /// Stale-while-revalidate + single-flight cache for `/api/usage/stats`.
    usage_cache: Arc<(Mutex<UsageCacheState>, Condvar)>,
    /// Human attention & reading-time telemetry ledger (`<data_dir>/attention/YYYY-MM.jsonl`).
    attention: Arc<AttentionTracker>,
    /// External UI locale pack directory (`<config_dir>/locales/*.json`).
    locales_dir: PathBuf,
    /// Peer-Equal Synced Store directory (`<data_dir>/store`).
    peer_store_dir: PathBuf,
    /// Installed POSIX plugins directory (`<data_dir>/plugins`).
    plugins_dir: PathBuf,
    /// Monotonic generation bumped whenever `HostInfo` changes (model catalog, ACP cache, MRU).
    host_gen: Arc<AtomicU64>,
    /// Monotonic generation bumped on every `ServerEvent::SessionsChanged` for `/api/sessions` ETag.
    sessions_gen: Arc<AtomicU64>,
    /// Monotonic generation bumped whenever Always-On Bots change (new `bot say`, `mark_read`, CRUD)
    /// so cross-node `ws?mode=events` streams push instant bot unread refreshes across the Hive.
    bots_gen: Arc<AtomicU64>,
    /// Single-flight guard coalescing concurrent background `anix models --json` refreshes.
    models_refresh_in_flight: Arc<AtomicBool>,
    /// Single-flight guard coalescing periodic background retention sweeps.
    retention_in_flight: Arc<AtomicBool>,
    /// Last Unix timestamp when the periodic retention sweep check ran (avoids per-second stat I/O).
    retention_last_check_unix: Arc<AtomicU64>,
    /// Graceful drain mode flag (`POST /api/daemon/drain` / `anix-agent daemon restart --drain`).
    draining: Arc<AtomicBool>,
    /// Unix timestamp when drain mode was entered (`0` when not draining).
    drain_since_unix: Arc<AtomicI64>,
    /// Set to `true` at the start of `Engine::shutdown()` so worker teardown events never erase
    /// shutdown-stamped `inflight.json` checkpoints.
    shutting_down: Arc<AtomicBool>,
}

impl WorkbenchEngine {
    /// Acquire `self.inner`, recovering gracefully if an earlier request handler panicked while
    /// holding the lock so a single bad request cannot permanently wedge the daemon into HTTP 500s.
    fn lock_inner(&self) -> std::sync::MutexGuard<'_, EngineInner> {
        match self.inner.lock() {
            Ok(guard) => guard,
            Err(poisoned) => {
                eprintln!(
                    "[workbench-host] WARNING: recovering poisoned engine lock after an earlier panic"
                );
                poisoned.into_inner()
            }
        }
    }

    pub fn start(cfg: EngineConfig) -> Result<Self, Box<dyn std::error::Error>> {
        let store = SessionStore::open(&cfg.cwd)?;
        let anix_bin = resolve_anix_bin(cfg.anix_bin.as_deref())?;
        let acp_bin = if let Some(ref explicit) = cfg.acp_bin {
            Some(resolve_anix_acp_bin(Some(explicit.as_path()))?)
        } else {
            resolve_anix_acp_bin(None).ok()
        };

        let (agent_config_path, agent_config, _) = AgentConfig::load_or_init();
        let (agent_state_path, agent_state) = AgentState::load_default();
        let models_file_path = ModelsFile::default_path()?;
        let (models_file, _) = ModelsFile::load_at(&models_file_path);
        let models_cache = ModelsCacheFile::load_default();

        let (configured_providers, kernel_default_provider, kernel_default_model) =
            match query_anix_models(&anix_bin, cfg.config_file.as_deref(), None, true) {
                Ok(cat) => (
                    cat.to_configured_providers(),
                    cat.default_provider,
                    cat.default_model,
                ),
                Err(_) => (Vec::new(), None, None),
            };

        // Clean up orphan `ap-<dead_pid>-*.sock` / `mux-<dead_pid>-*.sock` files left behind
        // by crashed daemons without ever touching sockets owned by live processes.
        let _ = workbench_core::platform::cleanup_orphan_runtime_sockets(&store.runtime_dir);

        let (pump_tx, pump_rx) = mpsc::channel::<PumpEvent>();
        let pump_tx_apr = pump_tx.clone();
        let pump_tx_elc = pump_tx.clone();
        let approval_server = ApprovalServer::start_with_elicitation(
            &store.runtime_dir,
            move |pending| {
                let _ = pump_tx_apr.send(PumpEvent::Approval(pending));
            },
            move |pending| {
                let _ = pump_tx_elc.send(PumpEvent::Elicitation(pending));
            },
        )?;

        // Periodic 1s tick for polling exited workers / expired hold leases.
        let pump_tx_tick = pump_tx.clone();
        thread::Builder::new()
            .name("anix-web-tick".into())
            .spawn(move || {
                loop {
                    thread::sleep(Duration::from_secs(1));
                    if pump_tx_tick.send(PumpEvent::Tick).is_err() {
                        break;
                    }
                }
            })?;

        let default_policy = cfg.mode.unwrap_or(agent_config.default_mode);
        let always_allowed: HashSet<String> = agent_config
            .always_allowed_commands
            .iter()
            .cloned()
            .collect();

        let (journal_tx, journal_rx) = mpsc::channel::<JournalWriteOp>();
        thread::Builder::new()
            .name("anix-journal-writer".into())
            .spawn(move || run_journal_writer_loop(journal_rx))?;

        let meta_flusher = Arc::new((Mutex::new(MetaFlushState::default()), Condvar::new()));
        let meta_io_lock = Arc::new(Mutex::new(()));
        let meta_flusher_bg = Arc::clone(&meta_flusher);
        let meta_io_bg = Arc::clone(&meta_io_lock);
        thread::Builder::new()
            .name("anix-meta-flusher".into())
            .spawn(move || run_meta_flusher_loop(meta_flusher_bg, meta_io_bg))?;

        // Pick latest persisted session for this project if one exists, otherwise create a fresh draft.
        let mut initial_session = if let Some(latest) = store.list_sessions().into_iter().next() {
            let native_defaults = if latest.meta.acp_profile.is_none() {
                let (cfg_model, cfg_provider, mut max_t) = store.preview_agent_defaults(
                    &latest.meta.agent_path,
                    kernel_default_provider.as_deref(),
                    kernel_default_model.as_deref(),
                    &configured_providers,
                );
                let m = latest
                    .meta
                    .model
                    .clone()
                    .or(cfg_model)
                    .unwrap_or_else(|| "default".into());
                let p = latest
                    .meta
                    .provider
                    .clone()
                    .or(cfg_provider)
                    .unwrap_or_else(|| "-".into());
                if let Some(win) = resolve_context_window(&models_file, &models_cache, Some(&p), &m)
                {
                    max_t = win.tokens;
                }
                Some((m, p, max_t))
            } else {
                None
            };
            hydration::hydrate_persisted_session_runtime(
                latest.session_dir,
                latest.meta,
                cfg.mode,
                always_allowed,
                &store.home_dir,
                native_defaults,
            )
        } else {
            let agent_path = store.resolve_agent_path(None)?;
            let (dir, meta) = store.draft_session(agent_path, None, None, default_policy);
            let (cfg_model, cfg_provider, mut draft_max_tokens) = store.preview_agent_defaults(
                &meta.agent_path,
                kernel_default_provider.as_deref(),
                kernel_default_model.as_deref(),
                &configured_providers,
            );
            let draft_model = cfg_model.unwrap_or_else(|| "default".into());
            let draft_provider = cfg_provider.unwrap_or_else(|| "-".into());
            if let Some(win) = resolve_context_window(
                &models_file,
                &models_cache,
                Some(&draft_provider),
                &draft_model,
            ) {
                draft_max_tokens = win.tokens;
            }
            SessionRuntime::new(
                dir,
                meta,
                false,
                draft_model,
                draft_provider,
                draft_max_tokens,
                default_policy,
                always_allowed,
                false,
            )
        };
        initial_session
            .timeline
            .set_journal_sink(journal_tx.clone());
        seed_acp_capabilities_from_cache(&mut initial_session, &models_cache);

        let media_dir = store.runtime_dir.join("web-media");
        std::fs::create_dir_all(&media_dir)?;
        let attention = Arc::new(AttentionTracker::new(store.data_dir.join("attention")));
        let peer_store_dir = store.data_dir.join("store");
        let plugins_dir = store.data_dir.join("plugins");
        let locales_dir = agent_config_path
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .join("locales");
        let acp_mux_pool = Arc::new(anix_acp::mux::AcpMuxPool::new(
            store.runtime_dir.clone(),
            store.cwd.clone(),
        ));

        let host = WorkbenchHost::new(
            store,
            anix_bin,
            acp_bin,
            cfg.config_file,
            cfg.base_shell,
            cfg.sandbox,
            Some(approval_server),
            agent_config_path,
            agent_config,
            agent_state_path,
            agent_state,
            models_file_path,
            models_file,
            models_cache,
            configured_providers,
            kernel_default_provider,
            kernel_default_model,
            initial_session,
        );

        let (spawn_tx, spawn_rx) = mpsc::channel::<SpawnWorkerRequest>();
        thread::Builder::new()
            .name("anix-worker-spawner".into())
            .spawn(move || {
                while let Ok(mut req) = spawn_rx.recv() {
                    if req.spec.acp_mux_sock.is_none()
                        && let Some(ref prof) = req.spec.acp_profile
                        && let Ok(Some(sock)) = req.acp_mux_pool.ensure_mux_socket_for_session(
                            prof,
                            req.spec.acp_resume_session.as_deref(),
                            req.spec.acp_mode.as_deref(),
                            Some(req.spec.cwd.as_path()),
                        )
                    {
                        req.spec.acp_mux_sock = Some(sock);
                    }
                    let res = WorkerHandle::spawn(req.spec, req.w_tx);
                    let _ = req.reply.send(res);
                }
            })?;

        let (events_tx, _) = broadcast::channel(BROADCAST_CAPACITY);
        let inner = Arc::new(Mutex::new(EngineInner {
            host,
            media_dir,
            media_store: HashMap::new(),
            media_order: VecDeque::new(),
            pump_tx,
            spawn_tx,
            journal_tx,
            hive_mesh: None,
            acp_mux_pool,
        }));

        // Seed `next_seq` from a JS-safe millisecond epoch (`unix_ms * 1000`, < 2^53) so daemon
        // restarts never reuse old sequence numbers and reconnecting WS clients always receive a
        // fresh full `SessionSnapshot` instead of dropping post-restart patches as "already seen".
        let initial_seq = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .ok()
            .and_then(|d| u64::try_from(d.as_millis()).ok())
            .map(|ms| (ms % 4_000_000_000_000) * 1_000)
            .unwrap_or(0);
        let engine = Self {
            inner,
            events_tx,
            next_seq: Arc::new(AtomicU64::new(initial_seq)),
            event_ring: Arc::new(Mutex::new(VecDeque::with_capacity(MAX_EVENT_RING))),
            std_subs: Arc::new(Mutex::new(Vec::new())),
            meta_flusher,
            meta_io_lock,
            list_sessions_sf: Arc::new((Mutex::new(ListSessionsFlight::default()), Condvar::new())),
            usage_cache: Arc::new((Mutex::new(UsageCacheState::default()), Condvar::new())),
            attention,
            locales_dir,
            peer_store_dir,
            plugins_dir,
            host_gen: Arc::new(AtomicU64::new(1)),
            sessions_gen: Arc::new(AtomicU64::new(1)),
            bots_gen: Arc::new(AtomicU64::new(1)),
            models_refresh_in_flight: Arc::new(AtomicBool::new(false)),
            retention_in_flight: Arc::new(AtomicBool::new(false)),
            retention_last_check_unix: Arc::new(AtomicU64::new(0)),
            draining: Arc::new(AtomicBool::new(false)),
            drain_since_unix: Arc::new(AtomicI64::new(0)),
            shutting_down: Arc::new(AtomicBool::new(false)),
        };
        let pump_engine = engine.clone();
        thread::Builder::new()
            .name("anix-web-pump".into())
            .spawn(move || pump_engine.run_pump_loop(pump_rx))?;

        Ok(engine)
    }

    /// Monotonic host-info generation used by HTTP caches to stay fresh across async refreshes.
    pub fn host_generation(&self) -> u64 {
        self.host_gen.load(Ordering::Acquire)
    }

    /// Monotonic sessions-list generation used for `ETag` / `304 Not Modified` on `GET /api/sessions`.
    pub fn sessions_generation(&self) -> u64 {
        self.sessions_gen.load(Ordering::Acquire)
    }

    /// Monotonic Always-On Bot generation propagated over `ws?mode=events` for cross-node unread sync.
    pub fn bots_generation(&self) -> u64 {
        self.bots_gen.load(Ordering::Acquire)
    }

    /// Bump `bots_gen` and wake event subscribers (`ws?mode=events`) so remote gateways see new
    /// Bot messages and read-cursor changes immediately without polling.
    pub fn bump_bots_generation(&self) -> u64 {
        let next = self.bots_gen.fetch_add(1, Ordering::AcqRel) + 1;
        self.emit(ServerEvent::SessionsChanged);
        next
    }

    /// Notify live UI/cluster streams that session metadata or sidecar state (such as async
    /// questions) changed, bumping `sessions_gen` and broadcasting `ServerEvent::SessionsChanged`.
    pub fn notify_sessions_changed(&self) {
        self.emit(ServerEvent::SessionsChanged);
    }

    /// Broadcast an external host event (used by the daemon workflow supervisor to publish
    /// `ServerEvent::ApprovalRequested` / `ApprovalResolved` for `wf:<run_id>` HITL gates).
    pub fn emit_external_event(&self, event: ServerEvent) {
        self.emit(event);
    }

    /// Spawn a non-blocking, single-flight online `anix models --json` refresh in the background.
    ///
    /// Safe to invoke on daemon startup and after provider config edits; concurrent calls coalesce
    /// and never block request handling or startup latency.
    pub fn spawn_models_refresh(&self) {
        if self
            .models_refresh_in_flight
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return;
        }
        let eng = self.clone();
        let spawned = thread::Builder::new()
            .name("anix-models-refresh".into())
            .spawn(move || {
                struct ResetFlag(Arc<AtomicBool>);
                impl Drop for ResetFlag {
                    fn drop(&mut self) {
                        self.0.store(false, Ordering::Release);
                    }
                }
                let _guard = ResetFlag(Arc::clone(&eng.models_refresh_in_flight));
                let _ = eng.reload_anix_providers(true);
            });
        if spawned.is_err() {
            self.models_refresh_in_flight
                .store(false, Ordering::Release);
        }
    }

    /// Spawn a non-blocking, single-flight retention sweep (clean worktrees, regenerable build
    /// caches, stale debug logs, expired delegated subagents) throttled by `.last-cleanup`.
    pub fn spawn_retention_sweep(&self, force: bool) {
        let now_unix = workbench_core::models::now_unix_secs().max(0) as u64;
        let stamp_path = workbench_core::models::xdg_state_dir()
            .map(|d| d.join(".last-cleanup"))
            .unwrap_or_else(|_| std::env::temp_dir().join("anix-last-cleanup"));
        self.retention_last_check_unix
            .store(now_unix, Ordering::Release);
        if !force
            && !workbench_core::retention::should_run_sweep(
                &stamp_path,
                workbench_core::retention::DEFAULT_SWEEP_INTERVAL_SECS,
                now_unix,
            )
        {
            return;
        }
        if self
            .retention_in_flight
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return;
        }
        let cfg = {
            let guard = self.lock_inner();
            let sessions_dir = guard.host.store.sessions_dir.clone();
            let worktrees_dir = sessions_dir
                .parent()
                .map(|p| p.join("worktrees"))
                .unwrap_or_else(|| {
                    guard
                        .host
                        .store
                        .home_dir
                        .join(".local/share/anix/worktrees")
                });
            let media_dir = guard.media_dir.clone();
            let retention_days = guard.host.agent_config.retention_days;
            let worktree_cleanup_hours = guard.host.agent_config.worktree_cleanup_hours;
            let mut active_session_ids = HashSet::new();
            let mut active_worktree_dirs = HashSet::new();
            for sid in guard.host.open_session_ids() {
                active_session_ids.insert(sid.to_owned());
                if let Some(sess) = guard.host.session(sid) {
                    active_worktree_dirs.insert(normalize_cwd_path(&sess.meta.cwd));
                }
            }
            workbench_core::retention::RetentionConfig {
                sessions_dir,
                worktrees_dir,
                media_dir,
                stamp_path,
                retention_days,
                worktree_cleanup_hours,
                debug_log_days: workbench_core::retention::DEFAULT_DEBUG_LOG_DAYS,
                active_session_ids,
                active_worktree_dirs,
            }
        };
        let eng = self.clone();
        let spawned = thread::Builder::new()
            .name("anix-retention-sweep".into())
            .spawn(move || {
                struct ResetFlag(Arc<AtomicBool>);
                impl Drop for ResetFlag {
                    fn drop(&mut self) {
                        self.0.store(false, Ordering::Release);
                    }
                }
                let _guard = ResetFlag(Arc::clone(&eng.retention_in_flight));
                let report = workbench_core::retention::run_retention_sweep(&cfg);
                if report.subagent_sessions_pruned > 0 {
                    eng.emit(ServerEvent::SessionsChanged);
                }
            });
        if spawned.is_err() {
            self.retention_in_flight.store(false, Ordering::Release);
        }
    }

    pub fn subscribe_events(&self) -> broadcast::Receiver<(u64, ServerEvent)> {
        self.events_tx.subscribe()
    }

    /// Attach an embedded local Hive router so all spawned workers receive `ANIX_HIVE` and
    /// plugins connected to `host.sock` can dynamically register/unregister peers in memory.
    pub fn attach_hive(
        &self,
        mesh_shared: Arc<anix_hive::MeshSharedState>,
        gateway_inbox: PathBuf,
    ) {
        let mut guard = self.lock_inner();
        guard.host.hive_inbox = Some(gateway_inbox);
        guard.hive_mesh = Some(mesh_shared);
    }

    /// Record the daemon's internal `host.web.sock` path so all spawned ACP bridges inherit
    /// `ANIX_HOST_WEB_SOCK` and advertise one static, session-invariant `"anix"` MCP server.
    pub fn set_host_web_sock(&self, web_sock: PathBuf) {
        let mut guard = self.lock_inner();
        guard.host.host_web_sock = Some(web_sock);
    }

    /// Resolved `anix` binary path configured on this engine.
    pub fn anix_bin(&self) -> PathBuf {
        self.lock_inner().host.anix_bin.clone()
    }

    /// Current monotonic event sequence cursor.
    pub fn current_seq(&self) -> u64 {
        self.next_seq.load(Ordering::Acquire)
    }

    /// Subscribe using a plain `std` channel receiving `(seq, ServerEvent)` pairs (used by `host.sock`).
    pub fn subscribe_events_std(&self) -> mpsc::Receiver<(u64, ServerEvent)> {
        let (tx, rx) = mpsc::channel();
        if let Ok(mut subs) = self.std_subs.lock() {
            subs.push(tx);
        }
        rx
    }

    /// Replay missed events since `since_seq` if still in the ring buffer, or return a fresh
    /// (optionally turn-limited) `SessionSnapshot`.
    pub fn subscribe_session(
        &self,
        session_id: &str,
        since_seq: Option<u64>,
        limit_turns: Option<usize>,
    ) -> Result<Vec<(u64, ServerEvent)>, String> {
        self.subscribe_session_with_options(
            session_id,
            since_seq,
            SnapshotOptions {
                limit_turns,
                limit_items: None,
                slim: false,
                view: TimelineView::Full,
            },
        )
    }

    /// Replay missed events since `since_seq` if still in the ring buffer, or return a fresh
    /// `SessionSnapshot` shaped by `opts` (turn/item window + optional slimming).
    pub fn subscribe_session_with_options(
        &self,
        session_id: &str,
        since_seq: Option<u64>,
        opts: SnapshotOptions,
    ) -> Result<Vec<(u64, ServerEvent)>, String> {
        let already_open = self
            .inner
            .lock()
            .ok()
            .is_some_and(|g| g.host.session(session_id).is_some());
        if already_open
            && let Some(last_seq) = since_seq
            && last_seq > 0
            && let Ok(ring) = self.event_ring.lock()
        {
            let cur = self.current_seq();
            // If `last_seq > cur`, the daemon restarted and its sequence counter reset;
            // never treat that as caught up — fall through to a full `SessionSnapshot`.
            if last_seq == cur {
                drop(ring);
                let _ = self.open_or_get_session_with_options(session_id, opts)?;
                return Ok(Vec::new());
            }
            if last_seq < cur
                && let Some(&(oldest_seq, _)) = ring.front()
                && oldest_seq <= last_seq.saturating_add(1)
            {
                let replayed: Vec<(u64, ServerEvent)> = ring
                    .iter()
                    .filter(|(seq, ev)| *seq > last_seq && event_matches_session(ev, session_id))
                    .filter_map(|(seq, ev)| {
                        filter_server_event_for_view(ev.clone(), opts.view).map(|f| (*seq, f))
                    })
                    .collect();
                drop(ring);
                let _ = self.open_or_get_session_with_options(session_id, opts)?;
                return Ok(replayed);
            }
        }

        let (snap, snap_seq) = self.open_or_get_session_with_options_with_seq(session_id, opts)?;
        Ok(vec![(
            snap_seq,
            ServerEvent::Snapshot {
                snapshot: Box::new(snap),
            },
        )])
    }

    fn schedule_meta_persist(&self, dir: PathBuf, meta: SessionMeta) {
        if let Ok(mut st) = self.meta_flusher.0.lock() {
            let next_rev = st.revs.get(&dir).copied().unwrap_or(0).saturating_add(1);
            st.revs.insert(dir.clone(), next_rev);
            st.dirty.insert(dir, (next_rev, meta));
            self.meta_flusher.1.notify_one();
        }
    }

    fn persist_meta_sync(&self, dir: &Path, meta: &SessionMeta) {
        let _io = self.meta_io_lock.lock().unwrap_or_else(|p| p.into_inner());
        if let Ok(mut st) = self.meta_flusher.0.lock() {
            let next_rev = st.revs.get(dir).copied().unwrap_or(0).saturating_add(1);
            st.revs.insert(dir.to_path_buf(), next_rev);
            st.dirty.remove(dir);
        }
        if dir.exists() {
            let _ = save_session_meta(dir, meta);
        }
    }

    fn cancel_meta_persist(&self, dir: &Path) {
        let _io = self.meta_io_lock.lock().unwrap_or_else(|p| p.into_inner());
        if let Ok(mut st) = self.meta_flusher.0.lock() {
            let next_rev = st.revs.get(dir).copied().unwrap_or(0).saturating_add(1);
            st.revs.insert(dir.to_path_buf(), next_rev);
            st.dirty.remove(dir);
        }
    }

    fn flush_meta_now(&self) {
        let batch: Vec<(PathBuf, u64, SessionMeta)> = if let Ok(mut st) = self.meta_flusher.0.lock()
        {
            st.dirty
                .drain()
                .map(|(dir, (rev, meta))| (dir, rev, meta))
                .collect()
        } else {
            Vec::new()
        };
        for (dir, rev, meta) in batch {
            let _io = self.meta_io_lock.lock().unwrap_or_else(|p| p.into_inner());
            let still_latest = self
                .meta_flusher
                .0
                .lock()
                .ok()
                .is_some_and(|st| st.revs.get(&dir).copied() == Some(rev));
            if still_latest && dir.exists() {
                let _ = save_session_meta(&dir, &meta);
            }
        }
    }

    /// Returns `true` when the daemon is in graceful `--drain` mode (Bot supervisor must pause
    /// claiming new events from `inbox/new/` while currently busy sessions finish naturally).
    pub fn is_draining(&self) -> bool {
        self.draining.load(Ordering::Acquire)
    }

    /// Enable or cancel graceful drain mode and return the live [`DrainStatus`] snapshot.
    pub fn set_draining(&self, enabled: bool) -> DrainStatus {
        if enabled {
            if !self.draining.swap(true, Ordering::AcqRel) {
                self.drain_since_unix
                    .store(workbench_proto::now_unix_secs(), Ordering::Release);
            }
        } else {
            self.draining.store(false, Ordering::Release);
            self.drain_since_unix.store(0, Ordering::Release);
        }
        self.drain_status()
    }

    /// Snapshot current drain flag and all currently busy sessions across the host.
    pub fn drain_status(&self) -> DrainStatus {
        let draining = self.draining.load(Ordering::Acquire);
        let since = self.drain_since_unix.load(Ordering::Acquire);
        let drain_since_unix = if draining && since > 0 {
            Some(since)
        } else {
            None
        };
        let now = Instant::now();
        let (busy_sessions, inflight_count) = {
            let guard = self.lock_inner();
            let mut busy = Vec::new();
            let mut inflight_count = 0usize;
            let open_ids: Vec<String> = guard
                .host
                .open_session_ids()
                .into_iter()
                .map(str::to_owned)
                .collect();
            for sid in open_ids {
                let Some(sess) = guard.host.session(&sid) else {
                    continue;
                };
                if sess.active_inflight.is_some() {
                    inflight_count += 1;
                }
                let busy_worker = sess.workers.values().find(|st| {
                    st.handle.busy
                        || st.active_cycle_running
                        || st.awaiting_user_cycle
                        || st.compacting
                        || st.has_pending_inbox_prompts()
                });
                if let Some(st) = busy_worker {
                    let busy_secs = st
                        .busy_since
                        .map(|t| now.saturating_duration_since(t).as_secs())
                        .unwrap_or(0);
                    let bot_id = sess
                        .active_inflight
                        .as_ref()
                        .and_then(|r| r.bot_id.clone())
                        .or_else(|| {
                            sess.meta
                                .workflow_run_id
                                .as_deref()
                                .and_then(|r| r.strip_prefix("bot:"))
                                .map(ToOwned::to_owned)
                        });
                    busy.push(BusySessionInfo {
                        session_id: sess.meta.id.clone(),
                        title: sess.meta.title.clone(),
                        bot_id,
                        acp_profile: sess.meta.acp_profile.clone(),
                        busy_secs,
                        turn_id: sess.active_inflight.as_ref().map(|r| r.turn_id.clone()),
                        prompt_summary: sess
                            .active_inflight
                            .as_ref()
                            .map(|r| r.prompt_summary.clone()),
                    });
                }
            }
            busy.sort_by(|a, b| a.session_id.cmp(&b.session_id));
            (busy, inflight_count)
        };
        DrainStatus {
            ok: true,
            draining,
            drain_since_unix,
            busy_count: busy_sessions.len(),
            busy_sessions,
            inflight_count,
        }
    }

    /// Scan all persisted session directories for unclosed `inflight.json` turn checkpoints.
    pub fn scan_inflight_turns(&self) -> Vec<(PathBuf, InflightTurnRecord)> {
        let sessions_dir = self.sessions_dir();
        scan_inflight_turns(&sessions_dir)
    }

    /// Root persisted sessions directory (`<XDG_DATA_HOME>/anix/sessions`).
    pub fn sessions_dir(&self) -> PathBuf {
        self.lock_inner().host.store.sessions_dir.clone()
    }

    /// Block briefly until all queued asynchronous `timeline.jsonl` appends have been flushed
    /// to disk (used right before rollover DAG extraction and lossless memory recall).
    pub fn flush_timeline_journals(&self) {
        let tx = self.lock_inner().journal_tx.clone();
        let signal = Arc::new((Mutex::new(false), Condvar::new()));
        if tx.send(JournalWriteOp::Flush(Arc::clone(&signal))).is_err() {
            return;
        }
        let (lock, cv) = &*signal;
        if let Ok(guard) = lock.lock() {
            let _ = cv.wait_timeout_while(guard, Duration::from_secs(2), |done| !*done);
        }
    }

    /// Persistent host data directory (`<XDG_DATA_HOME>/anix-agent`).
    pub fn data_dir(&self) -> PathBuf {
        self.lock_inner().host.store.data_dir.clone()
    }

    /// Wake a persisted session's `main` worker so unread Maildir envelopes sitting in
    /// `sessions/<sid>/inbox/new/` after a daemon restart are consumed in FIFO order without
    /// duplicating any prompt files. Returns `Ok(true)` if a worker was spawned, or `Ok(false)`
    /// if the `main` worker is already alive.
    pub fn wake_session_for_pending_inbox(&self, session_id: &str) -> Result<bool, String> {
        let canonical = self.ensure_session_loaded(session_id)?;
        let mut guard = self.lock_inner();
        let already_alive = guard
            .host
            .session(&canonical)
            .and_then(|s| s.workers.get("main"))
            .is_some_and(|w| w.handle.alive);
        if already_alive {
            return Ok(false);
        }
        spawn_main_worker_locked(&mut guard, &canonical).map_err(|e| e.to_string())?;
        Ok(true)
    }

    /// Derive the active [`InflightRecoveryPolicy`] from persistent [`AgentConfig`].
    pub fn inflight_recovery_policy(&self) -> InflightRecoveryPolicy {
        let guard = self.lock_inner();
        InflightRecoveryPolicy::from_agent_config(&guard.host.agent_config)
    }

    /// Resolve a session's directory and metadata from memory (if open) or disk (if cold).
    pub fn session_meta_on_disk_or_open(&self, session_id: &str) -> Option<(PathBuf, SessionMeta)> {
        let guard = self.lock_inner();
        if let Some(sess) = guard.host.session(session_id) {
            return Some((sess.session_dir.clone(), sess.meta.clone()));
        }
        guard.host.store.find_session(session_id)
    }

    /// Update per-session `auto_resume` override (`None` inherits global `auto_resume_sessions`).
    pub fn set_session_auto_resume(
        &self,
        session_id: &str,
        auto_resume: Option<bool>,
    ) -> Result<Option<bool>, String> {
        let mut to_emit = Vec::new();
        let meta_to_save: Option<(PathBuf, SessionMeta)>;
        {
            let mut guard = self.lock_inner();
            if let Some(sess) = guard.host.session_mut(session_id) {
                sess.meta.auto_resume = auto_resume;
                sess.meta.updated_at = now_rfc3339();
                meta_to_save = if sess.persisted {
                    Some((sess.session_dir.clone(), sess.meta.clone()))
                } else {
                    None
                };
                to_emit.push(ServerEvent::SessionsChanged);
            } else if let Some((dir, mut meta)) = guard.host.store.find_session(session_id) {
                meta.auto_resume = auto_resume;
                meta.updated_at = now_rfc3339();
                meta_to_save = Some((dir, meta));
                to_emit.push(ServerEvent::SessionsChanged);
            } else {
                return Err(format!("session `{session_id}` not found"));
            }
        }
        if let Some((dir, meta)) = meta_to_save {
            self.persist_meta_sync(&dir, &meta);
        }
        for ev in to_emit {
            self.emit(ev);
        }
        Ok(auto_resume)
    }

    /// Inspect a session's current inflight checkpoint and per-session `auto_resume` override.
    pub fn session_inflight_info(
        &self,
        session_id: &str,
    ) -> (Option<InflightTurnRecord>, Option<bool>) {
        let guard = self.lock_inner();
        if let Some(sess) = guard.host.session(session_id) {
            let inflight = sess
                .active_inflight
                .clone()
                .or_else(|| load_inflight_turn(&sess.session_dir));
            return (inflight, sess.meta.auto_resume);
        }
        if let Some((dir, meta)) = guard.host.store.find_session(session_id) {
            return (load_inflight_turn(&dir), meta.auto_resume);
        }
        (None, None)
    }

    /// Append a notice into a session's timeline, hydrating cold persisted sessions first
    /// (without spawning any worker) so startup recovery notices are durably persisted to
    /// `timeline.jsonl` and visible immediately on subsequent opens.
    pub fn append_session_notice(&self, session_id: &str, severity: NoticeSeverity, text: String) {
        let Ok(canonical) = self.ensure_session_loaded(session_id) else {
            return;
        };
        let patch_ev = {
            let mut guard = self.lock_inner();
            guard.host.session_mut(&canonical).map(|sess| {
                let patch = sess.timeline.push_notice(severity, Some("main"), text);
                ServerEvent::TimelinePatches {
                    session_id: canonical.clone(),
                    patches: vec![patch],
                }
            })
        };
        if let Some(ev) = patch_ev {
            self.emit(ev);
        }
    }

    /// Read a session's timeline items (from hot memory or cold `timeline.jsonl` / WAL) without
    /// spawning any worker, used by startup `inflight.json` recovery to avoid false-positive
    /// re-runs on turns that already delivered their final reply.
    pub fn session_timeline_items_for_recovery(&self, session_id: &str) -> Vec<TimelineItem> {
        let disk_lookup = {
            let guard = self.lock_inner();
            if let Some(sess) = guard.host.session(session_id) {
                return sess.timeline.items().to_vec();
            }
            guard.host.store.find_session(session_id)
        };
        let Some((dir, meta)) = disk_lookup else {
            return Vec::new();
        };
        let mut tl = workbench_core::workbench::TimelineProjection::new();
        let journal_path = dir.join(workbench_core::workbench::timeline::TIMELINE_JOURNAL_FILE);
        let hydrated = tl.hydrate_from_journal(&journal_path);
        if !hydrated && meta.active_wal.exists() {
            let replay = workbench_core::wal_view::load_recent_replay(
                &meta.active_wal,
                meta.active_leaf,
                80,
            );
            if !replay.is_empty() {
                tl.seed_from_wal_replay("main", &replay);
            }
        }
        tl.items().to_vec()
    }

    /// Stamp every currently busy open session's `inflight.json` with `shutdown_reason` and flush
    /// to disk BEFORE workers are terminated.
    fn stamp_inflight_turns_for_shutdown(&self, reason: InflightShutdownReason) {
        let now_unix = workbench_proto::now_unix_secs();
        let to_flush: Vec<(PathBuf, InflightTurnRecord)> = {
            let mut guard = self.lock_inner();
            let mut batch = Vec::new();
            let open_ids: Vec<String> = guard
                .host
                .open_session_ids()
                .into_iter()
                .map(str::to_owned)
                .collect();
            for sid in open_ids {
                let Some(sess) = guard.host.session_mut(&sid) else {
                    continue;
                };
                if !sess.persisted {
                    continue;
                }
                let is_busy = sess.workers.values().any(|st| {
                    st.handle.busy
                        || st.active_cycle_running
                        || st.awaiting_user_cycle
                        || st.compacting
                });
                if !is_busy {
                    continue;
                }
                let rec = match sess.active_inflight.as_mut() {
                    Some(existing) => {
                        if existing.interrupted_by_user {
                            continue;
                        }
                        existing.shutdown_reason = Some(reason);
                        existing.interrupted_at_unix = Some(now_unix);
                        existing.clone()
                    }
                    None => {
                        let bot_id = sess
                            .meta
                            .workflow_run_id
                            .as_deref()
                            .and_then(|r| r.strip_prefix("bot:"))
                            .map(ToOwned::to_owned);
                        let mut fresh = InflightTurnRecord::start(
                            format!("turn_{}", &Uuid::new_v4().simple().to_string()[..12]),
                            sess.meta.id.clone(),
                            bot_id,
                            "main",
                            &sess.meta.title,
                            sess.meta.source.as_deref().unwrap_or("human"),
                            now_unix,
                            None,
                        );
                        fresh.shutdown_reason = Some(reason);
                        fresh.interrupted_at_unix = Some(now_unix);
                        sess.active_inflight = Some(fresh.clone());
                        fresh
                    }
                };
                batch.push((sess.session_dir.clone(), rec));
            }
            batch
        };
        for (dir, rec) in to_flush {
            let _ = save_inflight_turn(&dir, &rec);
        }
    }

    pub fn shutdown(&self) {
        self.shutting_down.store(true, Ordering::Release);
        self.stamp_inflight_turns_for_shutdown(InflightShutdownReason::DaemonRestart);
        {
            let mut guard = self.lock_inner();
            guard.host.shutdown_all_sessions();
            guard.acp_mux_pool.shutdown();
        }
        if let Ok(mut st) = self.meta_flusher.0.lock() {
            st.shutdown = true;
            self.meta_flusher.1.notify_all();
            let deadline = Instant::now() + Duration::from_secs(2);
            while !st.exited {
                let Some(rem) = deadline.checked_duration_since(Instant::now()) else {
                    break;
                };
                match self.meta_flusher.1.wait_timeout(st, rem) {
                    Ok((next, _)) => st = next,
                    Err(_) => break,
                }
            }
        }
        self.flush_meta_now();
        self.attention.flush_all();
    }

    fn emit(&self, ev: ServerEvent) -> u64 {
        if matches!(ev, ServerEvent::SessionsChanged) {
            self.sessions_gen.fetch_add(1, Ordering::AcqRel);
        }
        let seq = self.next_seq.fetch_add(1, Ordering::SeqCst) + 1;
        if let Ok(mut ring) = self.event_ring.lock() {
            if ring.len() >= MAX_EVENT_RING {
                ring.pop_front();
            }
            ring.push_back((seq, ev.clone()));
        }
        let _ = self.events_tx.send((seq, ev.clone()));
        if let Ok(mut subs) = self.std_subs.lock() {
            subs.retain(|tx| tx.send((seq, ev.clone())).is_ok());
        }
        seq
    }

    fn flush_coalesced_patches(
        &self,
        pending: &mut HashMap<String, Vec<TimelinePatch>>,
        last_flush: &mut Instant,
    ) {
        if pending.is_empty() {
            return;
        }
        for (session_id, patches) in pending.drain() {
            if !patches.is_empty() {
                self.emit(ServerEvent::TimelinePatches {
                    session_id,
                    patches,
                });
            }
        }
        *last_flush = Instant::now();
    }

    fn run_pump_loop(&self, pump_rx: mpsc::Receiver<PumpEvent>) {
        let mut pending_deltas: HashMap<String, Vec<TimelinePatch>> = HashMap::new();
        let mut last_flush = Instant::now();
        let mut sessions_changed_dirty = false;
        let mut last_sessions_changed_emit: Option<Instant> = None;
        let mut sleep_guard = crate::sleep_guard::SleepInhibitor::from_env();

        let flush_sessions_changed = |dirty: &mut bool,
                                      last_emit: &mut Option<Instant>,
                                      force: bool| {
            if !*dirty {
                return;
            }
            let ready = force
                || last_emit.is_none_or(|prev| prev.elapsed() >= SESSIONS_CHANGED_COALESCE_WINDOW);
            if ready {
                *dirty = false;
                *last_emit = Some(Instant::now());
                self.emit(ServerEvent::SessionsChanged);
            }
        };

        while let Ok(ev) = pump_rx.recv() {
            match ev {
                PumpEvent::Worker { session_id, msg } => {
                    let is_pure_delta = matches!(
                        msg.event,
                        workbench_core::worker::WorkerEvent::TextDelta { .. }
                            | workbench_core::worker::WorkerEvent::ReasoningDelta { .. }
                    );
                    if !is_pure_delta {
                        self.flush_coalesced_patches(&mut pending_deltas, &mut last_flush);
                    }
                    let (buffered, sc_dirty) = self.handle_worker_message_inner(
                        &session_id,
                        *msg,
                        if is_pure_delta {
                            Some(&mut pending_deltas)
                        } else {
                            None
                        },
                    );
                    if sc_dirty {
                        sessions_changed_dirty = true;
                    }
                    if !buffered || last_flush.elapsed() >= PATCH_COALESCE_WINDOW {
                        self.flush_coalesced_patches(&mut pending_deltas, &mut last_flush);
                    }
                    flush_sessions_changed(
                        &mut sessions_changed_dirty,
                        &mut last_sessions_changed_emit,
                        false,
                    );
                }
                PumpEvent::Approval(pending) => {
                    self.flush_coalesced_patches(&mut pending_deltas, &mut last_flush);
                    self.handle_incoming_approval(pending);
                }
                PumpEvent::Elicitation(pending) => {
                    self.flush_coalesced_patches(&mut pending_deltas, &mut last_flush);
                    self.handle_incoming_elicitation(pending);
                }
                PumpEvent::Tick => {
                    self.flush_coalesced_patches(&mut pending_deltas, &mut last_flush);
                    let any_busy = self.handle_tick();
                    sleep_guard.set_active(any_busy);
                    flush_sessions_changed(
                        &mut sessions_changed_dirty,
                        &mut last_sessions_changed_emit,
                        true,
                    );
                }
            }
        }
        self.flush_coalesced_patches(&mut pending_deltas, &mut last_flush);
        flush_sessions_changed(
            &mut sessions_changed_dirty,
            &mut last_sessions_changed_emit,
            true,
        );
    }

    fn handle_worker_message_inner(
        &self,
        session_id: &str,
        msg: WorkerMessage,
        mut coalesce_buf: Option<&mut HashMap<String, Vec<TimelinePatch>>>,
    ) -> (bool, bool) {
        let is_delta = matches!(
            msg.event,
            workbench_core::worker::WorkerEvent::TextDelta { .. }
                | workbench_core::worker::WorkerEvent::ReasoningDelta { .. }
        );
        let is_activity_transition = matches!(
            msg.event,
            workbench_core::worker::WorkerEvent::ToolStart { .. }
                | workbench_core::worker::WorkerEvent::ToolInput { .. }
                | workbench_core::worker::WorkerEvent::ToolWaiting { .. }
                | workbench_core::worker::WorkerEvent::ToolEnd { .. }
                | workbench_core::worker::WorkerEvent::CompactStart { .. }
                | workbench_core::worker::WorkerEvent::Compact { .. }
                | workbench_core::worker::WorkerEvent::SubagentUpdate { .. }
                | workbench_core::worker::WorkerEvent::BackgroundTasksUpdate { .. }
                | workbench_core::worker::WorkerEvent::CycleStart { .. }
        );
        let is_clean_worker_exit = matches!(
            msg.event,
            workbench_core::worker::WorkerEvent::Exited { exit_code: 0, .. }
        );
        let wid_for_delta = msg.event.worker_id().to_owned();
        let mut to_emit: Vec<ServerEvent> = Vec::new();
        let mut deferred_meta: Vec<(PathBuf, SessionMeta)> = Vec::new();
        let mut buffered_only = false;
        let mut sessions_changed;
        let mut host_changed = false;
        let mut cache_to_save: Option<ModelsCacheFile> = None;
        {
            let mut guard = self.lock_inner();
            let now = Instant::now();
            let prev_receiving_reasoning = guard
                .host
                .session(session_id)
                .and_then(|s| s.workers.get(&wid_for_delta))
                .is_some_and(|w| w.receiving_reasoning);
            let outcome = {
                let Some(sess) = guard.host.session_mut(session_id) else {
                    return (false, false);
                };
                sess.apply_worker_event(msg, now)
            };
            if !outcome.accepted {
                return (false, false);
            }
            if !outcome.patches.is_empty() {
                if let Some(ref mut buf) = coalesce_buf
                    && outcome
                        .patches
                        .iter()
                        .all(|p| matches!(p, TimelinePatch::AppendDelta { .. }))
                {
                    let slot = buf.entry(session_id.to_owned()).or_default();
                    for patch in outcome.patches {
                        coalesce_push_patch(slot, patch);
                    }
                    buffered_only = true;
                } else {
                    to_emit.push(ServerEvent::TimelinePatches {
                        session_id: session_id.to_owned(),
                        patches: outcome.patches,
                    });
                }
            }
            sessions_changed = is_activity_transition || outcome.activity_touched;
            for effect in outcome.effects {
                match effect {
                    RuntimeEffect::RecordRecentModel { canonical } => {
                        if guard
                            .host
                            .agent_state
                            .recent_models
                            .first()
                            .map(String::as_str)
                            != Some(canonical.as_str())
                        {
                            let path = guard.host.agent_state_path.clone();
                            let _ = guard.host.agent_state.update_and_save(&path, |st| {
                                st.record_recent_model(&canonical);
                            });
                            sessions_changed = true;
                            host_changed = true;
                        }
                    }
                    RuntimeEffect::CacheAcpProfileModels {
                        profile,
                        available_models,
                        model_options,
                        available_thought_levels,
                    } => {
                        let changed = guard.host.models_cache.record_acp_profile(
                            &profile,
                            &available_models,
                            &model_options,
                            &available_thought_levels,
                        );
                        if changed {
                            cache_to_save = Some(guard.host.models_cache.clone());
                            host_changed = true;
                        }
                        // Backfill any other currently open cold ACP sessions of the same profile.
                        let open_ids: Vec<String> = guard
                            .host
                            .open_session_ids()
                            .into_iter()
                            .map(str::to_owned)
                            .collect();
                        for sid in open_ids {
                            if sid == session_id {
                                continue;
                            }
                            if let Some(other) = guard.host.session_mut(&sid)
                                && other
                                    .meta
                                    .acp_profile
                                    .as_deref()
                                    .is_some_and(|p| p.eq_ignore_ascii_case(&profile))
                                && other.capabilities.available_models.is_empty()
                            {
                                other.capabilities.apply_cached_acp_models(
                                    &available_models,
                                    &model_options,
                                    &available_thought_levels,
                                );
                                to_emit.push(ServerEvent::WorkersUpdated {
                                    session_id: sid,
                                    focused_worker: other.focused_worker.clone(),
                                    policy: other.approvals.policy,
                                    capabilities: other.capabilities.clone(),
                                    acp_replay_pending: other.acp_replay_pending,
                                    workers: other.workers_snapshot(now),
                                });
                            }
                        }
                    }
                    RuntimeEffect::PersistMeta => {
                        if let Some(sess) = guard.host.session_mut(session_id)
                            && sess.persisted
                        {
                            sess.take_meta_dirty();
                            deferred_meta.push((sess.session_dir.clone(), sess.meta.clone()));
                        }
                        sessions_changed = true;
                    }
                    RuntimeEffect::WorkerExited { isolation, .. } => {
                        let _ = finalize_isolation(&isolation);
                        sessions_changed = true;
                    }
                    RuntimeEffect::ApprovalsDrained { approval_ids } => {
                        let remaining = guard
                            .host
                            .session(session_id)
                            .map(|s| s.approvals.len())
                            .unwrap_or(0);
                        for aid in approval_ids {
                            to_emit.push(ServerEvent::ApprovalResolved {
                                session_id: session_id.to_owned(),
                                approval_id: aid,
                                remaining_count: remaining,
                            });
                        }
                        sessions_changed = true;
                    }
                    RuntimeEffect::NotifyCycleDone { .. } => {
                        let home_dir = guard.host.store.home_dir.clone();
                        if let Some(sess) = guard.host.session_mut(session_id)
                            && sess
                                .meta
                                .acp_profile
                                .as_deref()
                                .is_some_and(|p| p.eq_ignore_ascii_case("dsh"))
                            && let Some(ref resume_id) = sess.meta.acp_session_id
                        {
                            let tel = inspect_acp_session_telemetry(
                                &home_dir,
                                Some(&sess.session_dir),
                                "dsh",
                                Some(resume_id),
                            );
                            if let Some(w) = sess.workers.get_mut("main") {
                                if let Some(u) = tel.usage
                                    && u.input_tokens.saturating_add(u.output_tokens)
                                        >= w.handle
                                            .session_usage
                                            .input_tokens
                                            .saturating_add(w.handle.session_usage.output_tokens)
                                {
                                    w.handle.session_usage = u;
                                }
                                if let Some(ctx) = tel.context
                                    && ctx.max_tokens > 0
                                {
                                    w.handle.context = Some(ctx);
                                }
                            }
                            if let Some(ctx) = tel.context
                                && ctx.max_tokens > 0
                            {
                                let prev_tokens = sess.meta.last_context_tokens;
                                if workbench_core::session::detect_upstream_context_compaction(
                                    prev_tokens,
                                    ctx.tokens,
                                ) && (!sess.meta.injected_contexts.is_empty()
                                    || sess.meta.visual_ui_spec_version > 0)
                                {
                                    sess.meta.injected_contexts.clear();
                                    sess.meta.visual_ui_spec_version = 0;
                                    let prev = prev_tokens.unwrap_or(0);
                                    let patch = sess.timeline.push_notice(
                                        NoticeSeverity::Info,
                                        Some("main"),
                                        format!(
                                            "🗜 detected upstream context compaction ({prev} → {} tokens); scheduled context re-injection",
                                            ctx.tokens
                                        ),
                                    );
                                    to_emit.push(ServerEvent::TimelinePatches {
                                        session_id: session_id.to_owned(),
                                        patches: vec![patch],
                                    });
                                }
                                sess.meta.last_context_tokens = Some(ctx.tokens);
                                sess.meta.last_context_max_tokens = Some(ctx.max_tokens);
                                if sess.persisted {
                                    deferred_meta
                                        .push((sess.session_dir.clone(), sess.meta.clone()));
                                }
                            }
                        }
                        sessions_changed = true;
                    }
                    RuntimeEffect::AcpSessionReplayed { .. } => {
                        let home_dir = guard.host.store.home_dir.clone();
                        if let Some(sess) = guard.host.session_mut(session_id)
                            && let Some(prof) = sess.meta.acp_profile.clone()
                        {
                            let tel = inspect_acp_session_telemetry(
                                &home_dir,
                                Some(&sess.session_dir),
                                &prof,
                                sess.meta.acp_session_id.as_deref(),
                            );
                            if !tel.per_turn_models.is_empty() {
                                let prov_label = format!("acp:{prof}");
                                let meta_patches = sess.timeline.annotate_replayed_assistant_turns(
                                    "main",
                                    &tel.per_turn_models,
                                    Some(&prov_label),
                                );
                                if !meta_patches.is_empty() {
                                    to_emit.push(ServerEvent::TimelinePatches {
                                        session_id: session_id.to_owned(),
                                        patches: meta_patches,
                                    });
                                }
                            }
                        }
                        sessions_changed = true;
                    }
                    _ => {}
                }
            }
            if wid_for_delta == "main" {
                let deferred_pool_switch = guard.host.session(session_id).is_some_and(|sess| {
                    sess.workers.get("main").is_some_and(|st| {
                        st.handle.alive
                            && !st.handle.busy
                            && !st.awaiting_user_cycle
                            && !st.active_cycle_running
                            && !st.compacting
                            && workbench_proto::acp_mode_requires_pool_switch(
                                sess.meta.acp_profile.as_deref(),
                                st.handle.spec.acp_mode.as_deref(),
                                sess.meta.acp_mode.as_deref(),
                            )
                    })
                });
                if deferred_pool_switch {
                    if let Err(err) = respawn_worker_locked(
                        &mut guard, session_id, "main", None, None, None, None, None,
                    ) {
                        if let Some(sess) = guard.host.session_mut(session_id) {
                            let patch = sess.timeline.push_notice(
                                NoticeSeverity::Warning,
                                Some("main"),
                                format!("Failed switching ACP permission pool: {err}"),
                            );
                            to_emit.push(ServerEvent::TimelinePatches {
                                session_id: session_id.to_owned(),
                                patches: vec![patch],
                            });
                        }
                    } else {
                        if let Some(sess) = guard.host.session_mut(session_id) {
                            let target_mode = sess.meta.acp_mode.clone().unwrap_or_default();
                            let target_policy = workbench_proto::policy_for_acp_mode(&target_mode);
                            if sess.approvals.policy != target_policy
                                || sess.meta.approval_policy != target_policy
                            {
                                sess.approvals.policy = target_policy;
                                sess.meta.approval_policy = target_policy;
                                if sess.persisted {
                                    deferred_meta
                                        .push((sess.session_dir.clone(), sess.meta.clone()));
                                }
                                let drained = sess.approvals.drain_auto_decidable_front_ids();
                                let remaining = sess.approvals.len();
                                for aid in drained {
                                    to_emit.push(ServerEvent::ApprovalResolved {
                                        session_id: session_id.to_owned(),
                                        approval_id: aid,
                                        remaining_count: remaining,
                                    });
                                }
                            }
                            let target_bypass = sess.meta.acp_profile.as_deref().is_some_and(|p| {
                                workbench_proto::is_agy_bypass_mode(p, Some(target_mode.as_str()))
                            });
                            let msg = if target_bypass {
                                "Moved session to agy-yolo pool (--dangerously-skip-permissions)."
                                    .to_owned()
                            } else {
                                format!("Returned session to standard agy pool (`{target_mode}`).")
                            };
                            let patch =
                                sess.timeline
                                    .push_notice(NoticeSeverity::Muted, Some("main"), msg);
                            to_emit.push(ServerEvent::TimelinePatches {
                                session_id: session_id.to_owned(),
                                patches: vec![patch],
                            });
                        }
                        sessions_changed = true;
                    }
                }
            }
            if !is_delta && !self.shutting_down.load(Ordering::Acquire) {
                if let Some(sess) = guard.host.session_mut(session_id)
                    && sess.persisted
                {
                    let worker_idle = sess.workers.get(&wid_for_delta).is_some_and(|w| {
                        !w.handle.busy
                            && !w.active_cycle_running
                            && !w.awaiting_user_cycle
                            && !w.compacting
                            && !w.has_pending_inbox_prompts()
                    });
                    if worker_idle && (sess.active_inflight.is_some() || is_clean_worker_exit) {
                        // Only clear when no other worker on this session is still busy.
                        let any_other_busy = sess.workers.iter().any(|(wid, w)| {
                            wid != &wid_for_delta
                                && (w.handle.busy
                                    || w.active_cycle_running
                                    || w.awaiting_user_cycle
                                    || w.compacting
                                    || w.has_pending_inbox_prompts())
                        });
                        if !any_other_busy {
                            sess.active_inflight = None;
                            let _ = clear_inflight_turn(&sess.session_dir);
                        }
                    }
                }
            }
            if let Some(sess) = guard.host.session(session_id) {
                let reasoning_flipped = sess
                    .workers
                    .get(&wid_for_delta)
                    .is_some_and(|w| w.receiving_reasoning != prev_receiving_reasoning);
                if !is_delta || reasoning_flipped {
                    if reasoning_flipped {
                        sessions_changed = true;
                    }
                    to_emit.push(ServerEvent::WorkersUpdated {
                        session_id: session_id.to_owned(),
                        focused_worker: sess.focused_worker.clone(),
                        policy: sess.approvals.policy,
                        capabilities: sess.capabilities.clone(),
                        acp_replay_pending: sess.acp_replay_pending,
                        workers: sess.workers_snapshot(now),
                    });
                }
            }
        }
        if let Some(cache) = cache_to_save {
            let _ = thread::Builder::new()
                .name("anix-models-cache-save".into())
                .spawn(move || {
                    let _ = cache.save_default();
                });
        }
        if host_changed {
            self.host_gen.fetch_add(1, Ordering::AcqRel);
            to_emit.push(ServerEvent::HostChanged);
        }
        for (dir, meta) in deferred_meta {
            self.schedule_meta_persist(dir, meta);
        }
        let emitted_immediate = !to_emit.is_empty();
        for ev in to_emit {
            self.emit(ev);
        }
        (buffered_only && !emitted_immediate, sessions_changed)
    }

    fn handle_incoming_approval(&self, pending: PendingApproval) {
        let mut to_emit: Vec<ServerEvent> = Vec::new();
        let mut deferred_meta: Option<(PathBuf, SessionMeta)> = None;
        {
            let mut guard = self.lock_inner();
            // Route approval directly via explicit `ANIX_SESSION_ID` when present. Fail closed
            // when an explicit session ID is unknown rather than routing approvals into an
            // unrelated session with potentially looser `Auto` permissions.
            let target_session_id = if let Some(explicit_sid) = pending
                .session_id
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                if guard.host.session(explicit_sid).is_some() {
                    Some(explicit_sid.to_owned())
                } else {
                    None
                }
            } else {
                guard
                    .host
                    .open_session_ids()
                    .into_iter()
                    .map(str::to_owned)
                    .find(|sid| {
                        guard.host.session(sid).is_some_and(|s| {
                            s.workers
                                .get(&pending.worker_id)
                                .is_some_and(|w| w.handle.busy)
                        })
                    })
                    .or_else(|| Some(guard.host.active_session_id().to_owned()))
            };

            let Some(target_session_id) = target_session_id else {
                pending.abort("approval session is no longer open on host");
                return;
            };

            if let Some(sess) = guard.host.session_mut(&target_session_id) {
                if sess.meta.source.as_deref() == Some("system:dreamer") {
                    pending.deny("read-only system:dreamer session cannot execute tools");
                    return;
                }
                sess.touch_activity(Instant::now(), true, true);
                if sess.take_meta_dirty() && sess.persisted {
                    deferred_meta = Some((sess.session_dir.clone(), sess.meta.clone()));
                }
                match sess.approvals.enqueue(target_session_id.clone(), pending) {
                    EnqueueApprovalOutcome::AutoDecided {
                        worker_id,
                        cmd,
                        response: ApprovalResponseWire::Deny { .. },
                    } => {
                        let patch = sess.timeline.push_notice(
                            NoticeSeverity::Warning,
                            Some(&worker_id),
                            format!("⊘ [{worker_id}] plan-mode blocked: $ {cmd}"),
                        );
                        to_emit.push(ServerEvent::TimelinePatches {
                            session_id: target_session_id,
                            patches: vec![patch],
                        });
                    }
                    EnqueueApprovalOutcome::AutoDecided { .. } => {}
                    EnqueueApprovalOutcome::Queued { summary, .. } => {
                        let pending_count = sess.approvals.len();
                        to_emit.push(ServerEvent::ApprovalRequested {
                            session_id: target_session_id,
                            approval: summary,
                            pending_count,
                        });
                        to_emit.push(ServerEvent::SessionsChanged);
                    }
                }
            }
        }
        if let Some((dir, meta)) = deferred_meta {
            self.schedule_meta_persist(dir, meta);
        }
        for ev in to_emit {
            self.emit(ev);
        }
    }

    fn handle_incoming_elicitation(&self, pending: PendingElicitation) {
        let mut to_emit: Vec<ServerEvent> = Vec::new();
        let mut deferred_meta: Option<(PathBuf, SessionMeta)> = None;
        {
            let mut guard = self.lock_inner();
            let target_session_id = if let Some(explicit_sid) = pending
                .session_id
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                if guard.host.session(explicit_sid).is_some() {
                    Some(explicit_sid.to_owned())
                } else {
                    None
                }
            } else {
                Some(guard.host.active_session_id().to_owned())
            };

            let Some(target_session_id) = target_session_id else {
                pending.cancel();
                return;
            };

            if let Some(sess) = guard.host.session_mut(&target_session_id) {
                if sess.meta.source.as_deref() == Some("system:dreamer") {
                    pending.cancel();
                    return;
                }
                sess.touch_activity(Instant::now(), true, true);
                if sess.take_meta_dirty() && sess.persisted {
                    deferred_meta = Some((sess.session_dir.clone(), sess.meta.clone()));
                }
                let (summary, _) = sess
                    .elicitations
                    .enqueue(target_session_id.clone(), pending);
                let pending_count = sess.elicitations.len();
                to_emit.push(ServerEvent::ElicitationRequested {
                    session_id: target_session_id,
                    elicitation: summary,
                    pending_count,
                });
                to_emit.push(ServerEvent::SessionsChanged);
            } else {
                pending.cancel();
            }
        }
        if let Some((dir, meta)) = deferred_meta {
            self.schedule_meta_persist(dir, meta);
        }
        for ev in to_emit {
            self.emit(ev);
        }
    }

    fn handle_tick(&self) -> bool {
        let mut to_emit: Vec<ServerEvent> = Vec::new();
        let mut deferred_meta: Vec<(PathBuf, SessionMeta)> = Vec::new();
        let mut any_busy_worker = false;
        {
            let mut guard = self.lock_inner();
            let now = Instant::now();
            let sids: Vec<String> = guard
                .host
                .open_session_ids()
                .into_iter()
                .map(str::to_owned)
                .collect();
            let idle_sleep = acp_idle_sleep_duration();
            let mut any_sessions_changed = false;
            for sid in sids {
                if let Some(sess) = guard.host.session_mut(&sid) {
                    let exited = sess.poll_tick(now);
                    let mut workers_changed = !exited.is_empty();
                    if !exited.is_empty() {
                        let mut patches = Vec::new();
                        for (wid, code, iso) in exited {
                            let _ = finalize_isolation(&iso);
                            let cancelled_aprs =
                                sess.approvals.cancel_for_worker(&wid, "worker exited");
                            let rem_aprs = sess.approvals.len();
                            for approval_id in cancelled_aprs {
                                to_emit.push(ServerEvent::ApprovalResolved {
                                    session_id: sid.clone(),
                                    approval_id,
                                    remaining_count: rem_aprs,
                                });
                            }
                            let cancelled_elcs = sess.elicitations.cancel_for_worker(&wid);
                            let rem_elcs = sess.elicitations.len();
                            for elicitation_id in cancelled_elcs {
                                to_emit.push(ServerEvent::ElicitationResolved {
                                    session_id: sid.clone(),
                                    elicitation_id,
                                    remaining_count: rem_elcs,
                                });
                            }
                            let sev = if code == 0 {
                                NoticeSeverity::Muted
                            } else {
                                NoticeSeverity::Warning
                            };
                            patches.push(sess.timeline.push_notice(
                                sev,
                                Some(&wid),
                                format!("worker `{wid}` exited (code={code})"),
                            ));
                        }
                        if !patches.is_empty() {
                            to_emit.push(ServerEvent::TimelinePatches {
                                session_id: sid.clone(),
                                patches,
                            });
                        }
                    }

                    // Sleep idle ACP workers ONLY when the backend supports `loadSession` and has
                    // a persisted `acp_session_id`, so sleeping never strands a non-resumable chat.
                    if let Some(max_idle) = idle_sleep
                        && sess.meta.acp_profile.is_some()
                        && sess.capabilities.supports_load_session
                        && sess.meta.acp_session_id.is_some()
                        && sess.approvals.is_empty()
                        && sess.elicitations.is_empty()
                        && let Some(st) = sess.workers.get("main")
                        && st.handle.alive
                        && !st.handle.busy
                        && st.active_tools.is_empty()
                        && st.background_tasks.is_empty()
                        && !st.has_pending_inbox_prompts()
                        && now.duration_since(st.last_activity_at) >= max_idle
                    {
                        if let Some(mut idle_worker) = sess.workers.remove("main") {
                            idle_worker
                                .handle
                                .stop(workbench_core::platform::StopSignal::Terminate);
                            workers_changed = true;
                        }
                    }

                    if sess.any_worker_busy()
                        || sess.workers.values().any(|w| {
                            w.handle.alive
                                && (!w.active_tools.is_empty()
                                    || !w.background_tasks.is_empty()
                                    || w.has_pending_inbox_prompts())
                        })
                    {
                        any_busy_worker = true;
                    }

                    if workers_changed {
                        to_emit.push(ServerEvent::WorkersUpdated {
                            session_id: sid,
                            focused_worker: sess.focused_worker.clone(),
                            policy: sess.approvals.policy,
                            capabilities: sess.capabilities.clone(),
                            acp_replay_pending: sess.acp_replay_pending,
                            workers: sess.workers_snapshot(now),
                        });
                        any_sessions_changed = true;
                    }
                }
            }

            // Reclaim cold persisted `SessionRuntime` instances with zero live workers so
            // daemon RAM and open-session count stay bounded even after 100+ historical sessions.
            if let Some(evict_after) = idle_session_evict_duration() {
                let active_id = guard.host.active_session_id().to_owned();
                let mut idle_candidates: Vec<(String, Instant)> = guard
                    .host
                    .open_session_ids()
                    .into_iter()
                    .filter(|sid| *sid != active_id)
                    .filter_map(|sid| {
                        let sess = guard.host.session(sid)?;
                        if !sess.persisted
                            || sess.any_worker_busy()
                            || sess.workers.values().any(|w| w.handle.alive)
                            || !sess.approvals.is_empty()
                            || !sess.elicitations.is_empty()
                            || !sess.draft_text.is_empty()
                        {
                            return None;
                        }
                        Some((sid.to_owned(), sess.last_accessed_at))
                    })
                    .collect();
                idle_candidates.sort_by_key(|(_, ts)| *ts);

                let mut to_evict: Vec<String> = Vec::new();
                let mut remaining_open = guard.host.open_session_count();
                for (sid, last_ts) in idle_candidates {
                    let idle_for = now.saturating_duration_since(last_ts);
                    if idle_for >= evict_after
                        || (remaining_open > OPEN_SESSION_SOFT_CAP
                            && idle_for >= OPEN_SESSION_OVER_CAP_IDLE)
                    {
                        to_evict.push(sid);
                        remaining_open = remaining_open.saturating_sub(1);
                    }
                }
                for sid in to_evict {
                    if let Some(mut closed) = guard.host.close_session(&sid) {
                        if closed.take_meta_dirty() && closed.persisted {
                            deferred_meta.push((closed.session_dir.clone(), closed.meta.clone()));
                        }
                        let _ = guard.journal_tx.send(JournalWriteOp::Close {
                            path: closed
                                .session_dir
                                .join(workbench_core::workbench::timeline::TIMELINE_JOURNAL_FILE),
                        });
                        closed.shutdown_all_workers();
                        any_sessions_changed = true;
                    }
                }
            }

            if any_sessions_changed {
                to_emit.push(ServerEvent::SessionsChanged);
            }
        }
        for (dir, meta) in deferred_meta {
            self.schedule_meta_persist(dir, meta);
        }
        for ev in to_emit {
            self.emit(ev);
        }
        // Periodic background retention check (only if enabled by startup sweep; checks at most
        // once every 6 hours via an in-memory atomic timestamp so 1s ticks do zero disk I/O).
        let last_chk = self.retention_last_check_unix.load(Ordering::Acquire);
        if last_chk > 0 {
            let now_unix = workbench_core::models::now_unix_secs().max(0) as u64;
            if now_unix.saturating_sub(last_chk)
                >= workbench_core::retention::DEFAULT_SWEEP_INTERVAL_SECS
            {
                self.spawn_retention_sweep(false);
            }
        }
        any_busy_worker
    }

    pub fn active_session_id(&self) -> String {
        self.inner
            .lock()
            .unwrap()
            .host
            .active_session_id()
            .to_owned()
    }

    pub fn host_info(&self) -> HostInfo {
        let (
            store,
            cwd,
            known_models,
            recent_models,
            model_efforts,
            configured_providers,
            acp_models,
            acp_available,
            open_sessions,
            active_session_id,
            default_pinned_nav,
        ) = {
            let guard = self.lock_inner();
            let acp_models = guard
                .host
                .models_cache
                .acp_profiles
                .iter()
                .filter_map(|(prof, cat)| {
                    let opts: Vec<workbench_proto::ModelOptionInfo> = if !cat
                        .model_options
                        .is_empty()
                    {
                        cat.model_options.clone()
                    } else {
                        cat.available_models
                            .iter()
                            .map(|id| workbench_proto::ModelOptionInfo {
                                id: id.clone(),
                                label: workbench_proto::tool_norm::format_model_display_label(id),
                                group: None,
                            })
                            .collect()
                    };
                    (!opts.is_empty()).then(|| (prof.clone(), opts))
                })
                .collect();
            (
                guard.host.store.clone(),
                guard.host.store.cwd.clone(),
                guard
                    .host
                    .collect_known_models(guard.host.kernel_default_provider.as_deref(), &[]),
                guard.host.agent_state.recent_models.clone(),
                guard.host.agent_state.model_efforts.clone(),
                guard
                    .host
                    .configured_providers
                    .iter()
                    .map(|p| p.name.clone())
                    .collect(),
                acp_models,
                guard.host.acp_bin.is_some(),
                guard
                    .host
                    .open_session_ids()
                    .into_iter()
                    .map(str::to_owned)
                    .collect(),
                guard.host.active_session_id().to_owned(),
                guard.host.agent_config.resolve_default_pinned_nav(),
            )
        };
        let (git_branch, git_dirty) = detect_git_status(&cwd);
        let custom_commands = store
            .discover_custom_slash_entries()
            .into_iter()
            .map(|e| CustomSlashCommandDto {
                name: e.slash_name,
                description: e.description,
                source: e.source_tag.to_owned(),
            })
            .collect();
        HostInfo {
            version: workbench_proto::APP_VERSION.to_owned(),
            cwd: cwd.display().to_string(),
            hostname: detect_hostname(),
            git_branch,
            git_dirty,
            acp_available,
            acp_profiles: anix_acp::profiles::discover_profile_statuses(),
            open_sessions,
            active_session_id,
            known_models,
            recent_models,
            model_efforts,
            configured_providers,
            acp_models,
            custom_commands,
            default_pinned_nav,
        }
    }

    /// Controlled installation of a declared ACP profile (`codex`, `claude`, or custom profile with
    /// `npm_package` / `install_argv`). Bumps `host_generation` so HTTP caches refresh immediately.
    pub fn install_acp_profile(
        &self,
        profile: &str,
    ) -> Result<workbench_proto::InstallAcpProfileResponse, String> {
        let res = anix_acp::profiles::install_profile(profile)?;
        if res.installed {
            self.host_gen.fetch_add(1, Ordering::Release);
        }
        Ok(res)
    }

    pub fn anix_config_path(&self) -> PathBuf {
        let guard = self.lock_inner();
        resolve_anix_config_path(guard.host.config_file.as_deref())
    }

    pub fn agent_prefs_view(&self) -> AgentPrefsView {
        let guard = self.lock_inner();
        AgentPrefsView::from(&guard.host.agent_config)
    }

    pub fn update_agent_prefs(&self, req: &AgentPrefsUpdateRequest) -> Result<String, String> {
        let mut to_emit: Vec<ServerEvent> = Vec::new();
        let mut changed = Vec::new();
        {
            let mut guard = self.lock_inner();
            let cfg_path = guard.host.agent_config_path.clone();
            let mut sanitized_cmds: Option<Vec<String>> = None;
            if let Some(ref cmds) = req.always_allowed_commands {
                let mut dedup = Vec::new();
                let mut seen = HashSet::new();
                for raw in cmds {
                    let t = raw.trim();
                    if workbench_core::approve::is_valid_always_allowed_entry(t)
                        && seen.insert(t.to_owned())
                    {
                        dedup.push(t.to_owned());
                    }
                }
                sanitized_cmds = Some(dedup);
            }
            guard
                .host
                .agent_config
                .update_and_save(&cfg_path, |cfg| {
                    if let Some(mode) = req.default_mode {
                        cfg.default_mode = mode;
                        changed.push(format!("default_mode={mode:?}").to_ascii_lowercase());
                    }
                    if let Some(bm) = req.bang_mode {
                        cfg.bang_mode = bm;
                        changed.push(format!("bang_mode={}", bm.as_str()));
                    }
                    if let Some(exp) = req.expand_details {
                        cfg.expand_details = exp;
                        changed.push(format!("expand_details={exp}"));
                    }
                    if let Some(ar) = req.auto_resume_last {
                        cfg.auto_resume_last = ar;
                        changed.push(format!("auto_resume_last={ar}"));
                    }
                    if let Some(ars) = req.auto_resume_sessions {
                        cfg.auto_resume_sessions = ars;
                        changed.push(format!("auto_resume_sessions={ars}"));
                    }
                    if let Some(arb) = req.auto_resume_bots {
                        cfg.auto_resume_bots = arb;
                        changed.push(format!("auto_resume_bots={arb}"));
                    }
                    if let Some(max_att) = req.inflight_max_resume_attempts {
                        let clamped = max_att.min(10);
                        cfg.inflight_max_resume_attempts = clamped;
                        changed.push(format!("inflight_max_resume_attempts={clamped}"));
                    }
                    if let Some(stale) = req.inflight_stale_secs {
                        let clamped = stale.min(86_400);
                        cfg.inflight_stale_secs = clamped;
                        changed.push(format!("inflight_stale_secs={clamped}"));
                    }
                    if let Some(rt) = req.replay_turns {
                        let clamped = rt.clamp(1, 500);
                        cfg.replay_turns = clamped;
                        changed.push(format!("replay_turns={clamped}"));
                    }
                    if let Some(mt) = req.max_turns {
                        cfg.max_turns = mt.map(|n| n.clamp(1, 500));
                        changed.push(format!("max_turns={:?}", cfg.max_turns));
                    }
                    if let Some(ref dedup) = sanitized_cmds {
                        cfg.always_allowed_commands = dedup.clone();
                        changed.push("always_allowed_commands".to_owned());
                    }
                    if let Some(ref cur) = req.currency {
                        let t = cur.trim();
                        if !t.is_empty() {
                            cfg.currency = t.to_owned();
                            changed.push(format!("currency={t}"));
                        }
                    }
                    if let Some(ref sb) = req.status_bar {
                        let t = sb.trim();
                        if !t.is_empty() {
                            cfg.status_bar = sb.clone();
                            changed.push("status_bar".to_owned());
                        }
                    }
                })
                .map_err(|e| format!("failed saving `{}`: {e}", cfg_path.display()))?;

            if let Some(dedup) = sanitized_cmds {
                let allowed_set: HashSet<String> = dedup.into_iter().collect();
                let open_ids: Vec<String> = guard
                    .host
                    .open_session_ids()
                    .into_iter()
                    .map(str::to_owned)
                    .collect();
                for sid in open_ids {
                    if let Some(sess) = guard.host.session_mut(&sid) {
                        let drained = sess
                            .approvals
                            .replace_persistent_always_allowed(allowed_set.clone());
                        let remaining = sess.approvals.len();
                        for aid in drained {
                            to_emit.push(ServerEvent::ApprovalResolved {
                                session_id: sid.clone(),
                                approval_id: aid,
                                remaining_count: remaining,
                            });
                        }
                    }
                }
            }
        }
        for ev in to_emit {
            self.emit(ev);
        }
        if changed.is_empty() {
            Ok("no-op".to_owned())
        } else {
            Ok(changed.join(", "))
        }
    }

    /// Hot-reload on-disk `config.json`, `models.toml`, and Layer 1 provider catalog into memory
    /// (called after Cluster Baseline apply or rollback).
    pub fn reload_local_configs_from_disk(&self) {
        let mut to_emit: Vec<ServerEvent> = Vec::new();
        {
            let mut guard = self.lock_inner();
            let cfg_path = guard.host.agent_config_path.clone();
            if let Ok(cfg) = AgentConfig::load_or_init_at(&cfg_path) {
                let allowed_set: HashSet<String> =
                    cfg.always_allowed_commands.iter().cloned().collect();
                guard.host.agent_config = cfg;
                let open_ids: Vec<String> = guard
                    .host
                    .open_session_ids()
                    .into_iter()
                    .map(str::to_owned)
                    .collect();
                for sid in open_ids {
                    if let Some(sess) = guard.host.session_mut(&sid) {
                        let drained = sess
                            .approvals
                            .replace_persistent_always_allowed(allowed_set.clone());
                        let remaining = sess.approvals.len();
                        for aid in drained {
                            to_emit.push(ServerEvent::ApprovalResolved {
                                session_id: sid.clone(),
                                approval_id: aid,
                                remaining_count: remaining,
                            });
                        }
                    }
                }
            }
            let models_path = guard.host.models_file_path.clone();
            let (mf, _) = ModelsFile::load_at(&models_path);
            guard.host.models_file = mf;
            guard.host.refresh_active_draft_defaults();
        }
        for ev in to_emit {
            self.emit(ev);
        }
        let _ = self.reload_anix_providers(false);
    }

    pub fn reload_anix_providers(
        &self,
        probe_network: bool,
    ) -> Result<ProviderReloadSummary, String> {
        let (anix_bin, config_file) = {
            let guard = self.lock_inner();
            let resolved = resolve_anix_config_path(guard.host.config_file.as_deref());
            let effective_cfg = guard
                .host
                .config_file
                .clone()
                .or_else(|| resolved.is_file().then_some(resolved));
            (guard.host.anix_bin.clone(), effective_cfg)
        };
        let cat = query_anix_models(&anix_bin, config_file.as_deref(), None, !probe_network)
            .map_err(|e| format!("failed querying anix models: {e}"))?;
        let configured = cat.to_configured_providers();
        let provider_count = configured.len();
        let default_provider = cat.default_provider.clone();
        let default_model = cat.default_model.clone();
        let known_models = {
            let mut guard = self.lock_inner();
            guard.host.configured_providers = configured;
            guard.host.kernel_default_provider = default_provider.clone();
            guard.host.kernel_default_model = default_model.clone();
            if probe_network {
                let mut cache = ModelsCacheFile::load_default();
                for (prof, entry) in &guard.host.models_cache.acp_profiles {
                    cache
                        .acp_profiles
                        .entry(prof.clone())
                        .or_insert_with(|| entry.clone());
                }
                let mut updated = false;
                for p in &cat.providers {
                    if p.ok && !p.models.is_empty() {
                        let entries: Vec<workbench_core::models::CachedModel> = p
                            .models
                            .iter()
                            .map(|m| workbench_core::models::CachedModel {
                                id: m.id.clone(),
                                context_length: m.context_length,
                                pricing: m.pricing.clone(),
                            })
                            .collect();
                        cache.providers.insert(p.id.clone(), entries);
                        updated = true;
                    }
                }
                if updated {
                    cache.fetched_at = now_rfc3339();
                    let _ = cache.save_default();
                }
                guard.host.models_cache = cache;
            }
            guard.host.refresh_active_draft_defaults();
            guard
                .host
                .collect_known_models(guard.host.kernel_default_provider.as_deref(), &[])
        };
        self.host_gen.fetch_add(1, Ordering::AcqRel);
        self.emit(ServerEvent::HostChanged);
        Ok(ProviderReloadSummary {
            provider_count,
            known_models,
            default_provider,
            default_model,
        })
    }

    pub fn list_workspace_files(
        &self,
        session_id: Option<&str>,
        query: Option<&str>,
    ) -> Vec<String> {
        let cwd = {
            let guard = self.lock_inner();
            session_id
                .and_then(|sid| guard.host.session(sid))
                .and_then(|s| s.meta.cwd.is_dir().then(|| s.meta.cwd.clone()))
                .unwrap_or_else(|| guard.host.store.cwd.clone())
        };
        let files = scan_workspace_files(&cwd);
        let q = query.unwrap_or("").trim().to_ascii_lowercase();
        if q.is_empty() {
            return files.into_iter().take(50).collect();
        }
        let mut scored: Vec<(i32, String)> = files
            .into_iter()
            .filter_map(|path| fuzzy_file_score(&path, &q).map(|score| (score, path)))
            .collect();
        scored.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.len().cmp(&b.1.len())));
        scored.into_iter().take(50).map(|(_, p)| p).collect()
    }

    pub fn list_sessions(&self) -> Vec<SessionListItem> {
        struct FlightGuard<'a> {
            sf: &'a (Mutex<ListSessionsFlight>, Condvar),
            done: bool,
        }
        impl Drop for FlightGuard<'_> {
            fn drop(&mut self) {
                if !self.done
                    && let Ok(mut st) = self.sf.0.lock()
                {
                    st.in_flight = false;
                    self.sf.1.notify_all();
                }
            }
        }

        let my_gen = {
            let mut st = self.list_sessions_sf.0.lock().unwrap();
            if st.in_flight {
                let wait_gen = st.generation;
                while st.in_flight && st.generation == wait_gen {
                    st = self.list_sessions_sf.1.wait(st).unwrap();
                }
                if let Some(res) = st.last_result.as_ref() {
                    return (**res).clone();
                }
            }
            st.in_flight = true;
            st.generation
        };
        let mut guard = FlightGuard {
            sf: &self.list_sessions_sf,
            done: false,
        };

        let result_arc = Arc::new(self.compute_list_sessions());
        if let Ok(mut st) = self.list_sessions_sf.0.lock() {
            st.in_flight = false;
            st.generation = my_gen.wrapping_add(1);
            st.last_result = Some(Arc::clone(&result_arc));
            self.list_sessions_sf.1.notify_all();
        }
        guard.done = true;
        (*result_arc).clone()
    }

    /// List sessions for HTTP/WebUI/SSE/WS surfaces.
    ///
    /// When `include_archived == true`, returns all persisted and open sessions (used on-demand by
    /// Directory view, `Cmd+K`, and CLI `--all`).
    /// When `include_archived == false` (default), trims dormant >48h cold human sessions (keeping
    /// all active subagents, live/open/busy/unread/pending/draft sessions, Bot sessions, human
    /// sessions updated within 48h, and a floor of the 8 newest cold human sessions) so cluster
    /// SSE/WS/HTTP payloads stay slim forever.
    pub fn list_sessions_filtered(&self, include_archived: bool) -> Vec<SessionListItem> {
        let all = self.list_sessions();
        if include_archived {
            return all;
        }
        let now_unix = workbench_core::models::now_unix_secs().max(0) as u64;
        filter_hot_sessions(all, now_unix)
    }

    fn compute_list_sessions(&self) -> Vec<SessionListItem> {
        // Build every open session directly from live in-memory state so `list_sessions()` never
        // re-parses actively growing `acp-bridge.jsonl` or WAL files for running agents.
        let (store, mut out, open_dirs, mut seen) = {
            let guard = self.lock_inner();
            let project_slug = guard.host.store.project_slug.as_str();
            let mut open_items: Vec<SessionListItem> = Vec::new();
            let mut open_dirs: HashSet<PathBuf> = HashSet::new();
            let mut seen: HashSet<String> = HashSet::new();
            for sid in guard.host.open_session_ids() {
                if let Some(sess) = guard.host.session(sid) {
                    if sess.meta.source.as_deref() == Some("system:dreamer") {
                        open_dirs.insert(sess.session_dir.clone());
                        seen.insert(sess.meta.id.clone());
                        continue;
                    }
                    let is_busy = sess.any_worker_busy();
                    let has_apr = !sess.approvals.is_empty();
                    let has_elc = !sess.elicitations.is_empty();
                    let has_draft = !sess.draft_text.is_empty();
                    // Never expose empty unpersisted 0-turn sessions in `/api/sessions` unless they
                    // hold an active unsent draft so users can switch away and return to finish it.
                    if !sess.persisted && !is_busy && !has_apr && !has_elc && !has_draft {
                        continue;
                    }
                    let has_unread = sess.meta.has_unread();
                    let active_activity = sess.live_activity_summary();
                    let is_current_project = !sess.persisted
                        || sess
                            .session_dir
                            .parent()
                            .and_then(|p| p.file_name())
                            .and_then(|n| n.to_str())
                            .is_some_and(|n| n == project_slug);
                    let model = if sess.persisted {
                        sess.meta.model.clone()
                    } else {
                        sess.meta
                            .model
                            .clone()
                            .or_else(|| Some(sess.draft_model.clone()))
                    };
                    let provider = if sess.persisted {
                        sess.meta.provider.clone()
                    } else {
                        sess.meta
                            .provider
                            .clone()
                            .or_else(|| Some(sess.draft_provider.clone()))
                    };
                    open_dirs.insert(sess.session_dir.clone());
                    seen.insert(sess.meta.id.clone());
                    open_items.push(SessionListItem {
                        id: sess.meta.id.clone(),
                        title: sess.meta.title.clone(),
                        cwd: sess.meta.cwd.display().to_string(),
                        is_current_project,
                        created_at: sess.meta.created_at.clone(),
                        updated_at: sess.meta.updated_at.clone(),
                        model,
                        provider,
                        acp_profile: sess.meta.acp_profile.clone(),
                        acp_session_id: sess.meta.acp_session_id.clone(),
                        import_source: effective_import_source(&sess.meta),
                        parent_session_id: sess.meta.parent_session_id.clone(),
                        parent_node: sess.meta.parent_node.clone(),
                        delegated_by: sess.meta.delegated_by.clone(),
                        workspace_mode: sess.meta.workspace_mode.clone(),
                        policy: Some(sess.approvals.policy),
                        acp_mode: sess
                            .capabilities
                            .mode
                            .as_ref()
                            .and_then(|m| m.current.clone())
                            .filter(|s| !s.is_empty())
                            .or_else(|| sess.meta.acp_mode.clone()),
                        worktree_branch: sess.meta.worktree_branch.clone(),
                        worktree_repo_root: sess
                            .meta
                            .worktree_repo_root
                            .as_ref()
                            .map(|p| p.display().to_string()),
                        workflow_run_id: sess.meta.workflow_run_id.clone(),
                        workflow_step_key: sess.meta.workflow_step_key.clone(),
                        source: sess.meta.source.clone(),
                        muted_in_sidebar: sess.meta.muted_in_sidebar,
                        turn_count: if sess.persisted {
                            sess.effective_turn_count()
                        } else {
                            0
                        },
                        is_open: true,
                        is_busy,
                        has_pending_approval: has_apr,
                        has_pending_elicitation: has_elc,
                        has_unread,
                        last_preview: sess.meta.last_preview.clone(),
                        draft_preview: sess.draft_preview(),
                        active_activity,
                    });
                }
            }
            (guard.host.store.clone(), open_items, open_dirs, seen)
        };

        for item in store.list_all_sessions_skip_dirs(&open_dirs) {
            if item.meta.source.as_deref() == Some("system:dreamer") {
                continue;
            }
            if !seen.insert(item.meta.id.clone()) {
                continue;
            }
            let import_source = effective_import_source(&item.meta);
            let disk_unread = item.meta.has_unread();
            out.push(SessionListItem {
                id: item.meta.id,
                title: item.meta.title,
                cwd: item.meta.cwd.display().to_string(),
                is_current_project: item.is_current_project,
                created_at: item.meta.created_at,
                updated_at: item.meta.updated_at,
                model: item.meta.model,
                provider: item.meta.provider,
                acp_profile: item.meta.acp_profile,
                acp_session_id: item.meta.acp_session_id,
                import_source,
                parent_session_id: item.meta.parent_session_id,
                parent_node: item.meta.parent_node,
                delegated_by: item.meta.delegated_by,
                workspace_mode: item.meta.workspace_mode,
                policy: Some(item.meta.approval_policy),
                acp_mode: item.meta.acp_mode,
                worktree_branch: item.meta.worktree_branch,
                worktree_repo_root: item
                    .meta
                    .worktree_repo_root
                    .as_ref()
                    .map(|p| p.display().to_string()),
                workflow_run_id: item.meta.workflow_run_id,
                workflow_step_key: item.meta.workflow_step_key,
                source: item.meta.source,
                muted_in_sidebar: item.meta.muted_in_sidebar,
                turn_count: item.turn_count,
                is_open: false,
                is_busy: false,
                has_pending_approval: false,
                has_pending_elicitation: false,
                has_unread: disk_unread,
                last_preview: item.meta.last_preview,
                draft_preview: None,
                active_activity: None,
            });
        }
        out.sort_by(|a, b| b.updated_at.cmp(&a.updated_at));
        out
    }

    pub fn collect_usage_stats(
        &self,
        node_id: &str,
        range_days: Option<u32>,
        include_external: bool,
    ) -> NodeUsageStats {
        self.collect_usage_stats_with_options(node_id, range_days, include_external, false)
    }

    /// Return aggregated node usage stats with a 60s TTL + stale-while-revalidate cache and
    /// single-flight deduplication so heavy transcript scans never block or time out WebUI APIs.
    pub fn collect_usage_stats_with_options(
        &self,
        node_id: &str,
        range_days: Option<u32>,
        include_external: bool,
        force_refresh: bool,
    ) -> NodeUsageStats {
        let key: UsageCacheKey = (node_id.to_owned(), range_days, include_external);
        let (home_dir, sessions_dir) = {
            let guard = self.lock_inner();
            (
                guard.host.store.home_dir.clone(),
                guard.host.store.sessions_dir.clone(),
            )
        };

        let mut should_compute_sync = false;
        let mut stale_snapshot: Option<Arc<NodeUsageStats>> = None;
        let mut spawn_bg_refresh = false;
        {
            let mut st = self.usage_cache.0.lock().unwrap();
            if !force_refresh && let Some(entry) = st.entries.get(&key) {
                if entry.computed_at.elapsed() < USAGE_CACHE_TTL {
                    return (*entry.stats).clone();
                }
                stale_snapshot = Some(Arc::clone(&entry.stats));
                if st.refreshing.insert(key.clone()) {
                    spawn_bg_refresh = true;
                }
            } else {
                while st.refreshing.contains(&key) {
                    st = self.usage_cache.1.wait(st).unwrap();
                    if !force_refresh && let Some(entry) = st.entries.get(&key) {
                        return (*entry.stats).clone();
                    }
                }
                st.refreshing.insert(key.clone());
                should_compute_sync = true;
            }
        }

        if let Some(snap) = stale_snapshot {
            if spawn_bg_refresh {
                let cache = Arc::clone(&self.usage_cache);
                let k = key;
                let _ = thread::Builder::new()
                    .name("anix-usage-refresh".into())
                    .spawn(move || {
                        let stats =
                            Arc::new(workbench_core::usage_stats::collect_node_usage_stats(
                                &k.0,
                                &home_dir,
                                &sessions_dir,
                                k.1,
                                k.2,
                            ));
                        if let Ok(mut st) = cache.0.lock() {
                            st.entries.insert(
                                k.clone(),
                                UsageCacheEntry {
                                    stats,
                                    computed_at: Instant::now(),
                                },
                            );
                            st.refreshing.remove(&k);
                            cache.1.notify_all();
                        }
                    });
            }
            return (*snap).clone();
        }

        if should_compute_sync {
            struct RefreshGuard<'a> {
                cache: &'a (Mutex<UsageCacheState>, Condvar),
                key: UsageCacheKey,
                done: bool,
            }
            impl Drop for RefreshGuard<'_> {
                fn drop(&mut self) {
                    if !self.done
                        && let Ok(mut st) = self.cache.0.lock()
                    {
                        st.refreshing.remove(&self.key);
                        self.cache.1.notify_all();
                    }
                }
            }
            let mut rg = RefreshGuard {
                cache: &self.usage_cache,
                key: key.clone(),
                done: false,
            };
            let computed = Arc::new(workbench_core::usage_stats::collect_node_usage_stats(
                node_id,
                &home_dir,
                &sessions_dir,
                range_days,
                include_external,
            ));
            if let Ok(mut st) = self.usage_cache.0.lock() {
                st.entries.insert(
                    key.clone(),
                    UsageCacheEntry {
                        stats: Arc::clone(&computed),
                        computed_at: Instant::now(),
                    },
                );
                st.refreshing.remove(&key);
                self.usage_cache.1.notify_all();
            }
            rg.done = true;
            return (*computed).clone();
        }

        workbench_core::usage_stats::collect_node_usage_stats(
            node_id,
            &home_dir,
            &sessions_dir,
            range_days,
            include_external,
        )
    }

    pub fn ingest_attention(&self, req: AttentionIngestRequest) -> AttentionIngestResult {
        self.attention.ingest(req)
    }

    pub fn query_attention_report(
        &self,
        node_id: &str,
        from_unix: Option<i64>,
        to_unix: Option<i64>,
        range_days: Option<u32>,
        max_spans: Option<usize>,
    ) -> AttentionReport {
        self.attention
            .query_report(node_id, from_unix, to_unix, range_days, max_spans)
    }

    pub fn clear_attention_history(&self) -> io::Result<usize> {
        self.attention.clear_all()
    }

    pub fn locales_dir(&self) -> PathBuf {
        self.locales_dir.clone()
    }

    pub fn peer_store_dir(&self) -> PathBuf {
        self.peer_store_dir.clone()
    }

    pub fn plugins_dir(&self) -> PathBuf {
        self.plugins_dir.clone()
    }

    pub fn plugin_permissions_path(&self) -> PathBuf {
        self.locales_dir
            .parent()
            .map(|p| p.join("plugin-permissions.json"))
            .unwrap_or_else(|| {
                workbench_core::plugins::default_plugin_permissions_path()
                    .unwrap_or_else(|_| PathBuf::from("plugin-permissions.json"))
            })
    }

    pub fn discover_custom_slash_entries(&self) -> Vec<workbench_core::session::CustomSlashEntry> {
        self.lock_inner().host.store.discover_custom_slash_entries()
    }

    pub fn list_external_sessions(&self) -> Vec<ExternalSessionDto> {
        let (home_dir, cwd) = {
            let guard = self.lock_inner();
            (
                guard.host.store.home_dir.clone(),
                guard.host.store.cwd.clone(),
            )
        };
        // Enforce per-source fairness so a busy Claude/Codex history cannot crowd out Antigravity
        // (or vice versa) while preserving the global `matches_cwd` + recency sort order.
        const PER_SOURCE_LIMIT: usize = 250;
        let mut counts: HashMap<&'static str, usize> = HashMap::new();
        discover_all_sessions(&home_dir, &cwd, None)
            .into_iter()
            .filter(|s| {
                let n = counts.entry(s.source.label()).or_insert(0);
                if *n >= PER_SOURCE_LIMIT {
                    return false;
                }
                *n += 1;
                true
            })
            .map(|s| ExternalSessionDto {
                source: s.source.label().to_owned(),
                acp_profile: s.source.acp_profile().to_owned(),
                id: s.id,
                title: s.title,
                cwd: s.cwd,
                updated_at: (!s.updated_at.is_empty()).then_some(s.updated_at),
                model: s.model,
                message_count: s.turn_count,
            })
            .collect()
    }

    pub fn open_or_get_session(&self, session_id: &str) -> Result<SessionSnapshot, String> {
        self.open_or_get_session_with_options(session_id, SnapshotOptions::default())
    }

    /// Open/focus a session and return `(snapshot, seq)` where `seq` was captured BEFORE snapshot
    /// assembly so subsequent broadcast events are never silently dropped on cursor dedup (and any
    /// overlapping patch already reflected in `snapshot` is idempotently ignored via `item.seq`).
    pub fn open_or_get_session_limited_with_seq(
        &self,
        session_id: &str,
        limit_turns: Option<usize>,
    ) -> Result<(SessionSnapshot, u64), String> {
        self.open_or_get_session_with_options_with_seq(
            session_id,
            SnapshotOptions {
                limit_turns,
                limit_items: None,
                slim: false,
                view: TimelineView::Full,
            },
        )
    }

    pub fn open_or_get_session_with_options_with_seq(
        &self,
        session_id: &str,
        opts: SnapshotOptions,
    ) -> Result<(SessionSnapshot, u64), String> {
        let snap_seq = self.current_seq();
        let snap = self.open_or_get_session_with_options(session_id, opts)?;
        Ok((snap, snap_seq))
    }

    pub fn open_or_get_session_limited(
        &self,
        session_id: &str,
        limit_turns: Option<usize>,
    ) -> Result<SessionSnapshot, String> {
        self.open_or_get_session_with_options(
            session_id,
            SnapshotOptions {
                limit_turns,
                limit_items: None,
                slim: false,
                view: TimelineView::Full,
            },
        )
    }

    pub fn open_or_get_session_with_options(
        &self,
        session_id: &str,
        opts: SnapshotOptions,
    ) -> Result<SessionSnapshot, String> {
        self.open_or_get_session_inner(session_id, opts, true, true)
    }

    /// Cold-load or inspect a session snapshot without altering host focus or eagerly spawning
    /// an ACP worker (safe for background status probes and parent pull-watchers).
    pub fn get_session_snapshot_no_focus(
        &self,
        session_id: &str,
        opts: SnapshotOptions,
    ) -> Result<SessionSnapshot, String> {
        self.open_or_get_session_inner(session_id, opts, false, false)
    }

    /// Ensure a session is loaded into memory without changing host focus, returning its canonical ID.
    pub fn ensure_session_loaded(&self, session_id: &str) -> Result<String, String> {
        let snap =
            self.open_or_get_session_inner(session_id, SnapshotOptions::default(), false, false)?;
        Ok(snap.session_id)
    }

    fn finalize_snapshot_view(
        &self,
        mut snap: SessionSnapshot,
        opts: SnapshotOptions,
    ) -> Result<SessionSnapshot, String> {
        if opts.view == TimelineView::BotPure {
            snap.timeline = self.build_bot_pure_snapshot(&snap.session_id, opts)?;
        }
        Ok(snap)
    }

    fn open_or_get_session_inner(
        &self,
        session_id: &str,
        opts: SnapshotOptions,
        focus: bool,
        spawn_acp: bool,
    ) -> Result<SessionSnapshot, String> {
        let now = Instant::now();
        let inner_opts = if opts.view == TimelineView::BotPure {
            SnapshotOptions {
                limit_turns: None,
                limit_items: Some(1),
                slim: true,
                view: TimelineView::BotPure,
            }
        } else {
            opts
        };
        // Fast path & cold-load metadata capture under lock (never hold `inner` during disk I/O).
        let (dir, meta, always_allowed, home_dir, native_defaults) = {
            let mut guard = self.lock_inner();
            if guard.host.session(session_id).is_some() {
                if focus {
                    guard.host.focus_session(session_id);
                }
                if let Some(sess) = guard.host.session_mut(session_id) {
                    sess.touch_access(now);
                }
                let needs_acp_spawn = spawn_acp
                    && guard.host.session(session_id).is_some_and(|s| {
                        s.meta.acp_profile.is_some()
                            && s.acp_replay_pending
                            && s.workers.get("main").is_none_or(|w| !w.handle.alive)
                    });
                if needs_acp_spawn
                    && let Err(err) = spawn_main_worker_locked(&mut guard, session_id)
                {
                    let sess = guard.host.session_mut(session_id).unwrap();
                    sess.acp_replay_pending = false;
                    sess.timeline.push_notice(
                        NoticeSeverity::Error,
                        Some("main"),
                        format!("failed to start ACP worker: {err}"),
                    );
                }
                let snap = guard
                    .host
                    .session(session_id)
                    .unwrap()
                    .snapshot_with_options(now, inner_opts);
                drop(guard);
                return self.finalize_snapshot_view(snap, opts);
            }

            let Some((dir, meta)) = guard.host.store.find_session(session_id) else {
                return Err(format!("session `{session_id}` not found"));
            };
            // Resolve alias queries (`latest`, prefix, external UUID) to the canonical session ID
            // BEFORE cold-hydrating so an already-open runtime is never duplicated or overwritten.
            if guard.host.session(&meta.id).is_some() {
                let canonical = meta.id;
                if focus {
                    guard.host.focus_session(&canonical);
                }
                if let Some(sess) = guard.host.session_mut(&canonical) {
                    sess.touch_access(now);
                }
                let snap = guard
                    .host
                    .session(&canonical)
                    .unwrap()
                    .snapshot_with_options(now, inner_opts);
                drop(guard);
                return self.finalize_snapshot_view(snap, opts);
            }
            let always_allowed: HashSet<String> = guard
                .host
                .agent_config
                .always_allowed_commands
                .iter()
                .cloned()
                .collect();
            let home_dir = guard.host.store.home_dir.clone();
            let native_defaults = if meta.acp_profile.is_none() {
                let (cfg_model, cfg_provider, mut max_t) = guard.host.store.preview_agent_defaults(
                    &meta.agent_path,
                    guard.host.kernel_default_provider.as_deref(),
                    guard.host.kernel_default_model.as_deref(),
                    &guard.host.configured_providers,
                );
                let m = meta
                    .model
                    .clone()
                    .or(cfg_model)
                    .unwrap_or_else(|| "default".into());
                let p = meta
                    .provider
                    .clone()
                    .or(cfg_provider)
                    .unwrap_or_else(|| "-".into());
                if let Some(win) = resolve_context_window(
                    &guard.host.models_file,
                    &guard.host.models_cache,
                    Some(&p),
                    &m,
                ) {
                    max_t = win.tokens;
                }
                Some((m, p, max_t))
            } else {
                None
            };
            (dir, meta, always_allowed, home_dir, native_defaults)
        };

        // Heavy disk I/O (WAL leaf resolution, multi-MB ACP telemetry scan, `timeline.jsonl`
        // hydration, and WAL replay) runs completely lock-free so other clients never stall.
        let canonical_id = meta.id.clone();
        let mut sess = hydration::hydrate_persisted_session_runtime(
            dir,
            meta,
            None,
            always_allowed,
            &home_dir,
            native_defaults,
        );

        let mut guard = self.lock_inner();
        if guard.host.session(&canonical_id).is_some() {
            if focus {
                guard.host.focus_session(&canonical_id);
            }
            if let Some(s) = guard.host.session_mut(&canonical_id) {
                s.touch_access(now);
            }
            let snap = guard
                .host
                .session(&canonical_id)
                .unwrap()
                .snapshot_with_options(now, inner_opts);
            drop(guard);
            return self.finalize_snapshot_view(snap, opts);
        }
        sess.timeline.set_journal_sink(guard.journal_tx.clone());
        seed_acp_capabilities_from_cache(&mut sess, &guard.host.models_cache);
        let id = guard.host.open_session(sess, focus);
        if spawn_acp
            && guard
                .host
                .session(&id)
                .is_some_and(|s| s.meta.acp_profile.is_some() && s.acp_replay_pending)
            && let Err(err) = spawn_main_worker_locked(&mut guard, &id)
        {
            let s = guard.host.session_mut(&id).unwrap();
            s.acp_replay_pending = false;
            s.timeline.push_notice(
                NoticeSeverity::Error,
                Some("main"),
                format!("failed to start ACP worker: {err}"),
            );
        }
        let snap = guard
            .host
            .session(&id)
            .unwrap()
            .snapshot_with_options(now, inner_opts);
        drop(guard);
        let snap = self.finalize_snapshot_view(snap, opts)?;
        if focus {
            self.emit(ServerEvent::SessionsChanged);
        }
        Ok(snap)
    }

    /// Return one backward-paginated slice of earlier timeline items before `before_id`.
    pub fn get_session_history(
        &self,
        session_id: &str,
        before_id: Option<&str>,
        opts: SnapshotOptions,
    ) -> Result<TimelineHistoryPage, String> {
        if opts.view == TimelineView::BotPure {
            return self.get_bot_pure_history(session_id, before_id, opts);
        }
        {
            let guard = self.lock_inner();
            if let Some(sess) = guard.host.session(session_id) {
                return Ok(sess.timeline.history_before(session_id, before_id, opts));
            }
        }
        let canonical = self.ensure_session_loaded(session_id)?;
        let guard = self.lock_inner();
        let Some(sess) = guard.host.session(&canonical) else {
            return Err(format!("session `{session_id}` not found"));
        };
        Ok(sess.timeline.history_before(&canonical, before_id, opts))
    }

    /// Fetch the full, un-slimmed [`TimelineItem`] for lazy card expansion (`GET /api/sessions/{id}/items/{item_id}`).
    pub fn get_session_timeline_item(
        &self,
        session_id: &str,
        item_id: &str,
    ) -> Result<TimelineItem, String> {
        {
            let guard = self.lock_inner();
            if let Some(sess) = guard.host.session(session_id) {
                return sess
                    .timeline
                    .get_item(item_id)
                    .ok_or_else(|| format!("timeline item `{item_id}` not found"));
            }
        }
        let canonical = self.ensure_session_loaded(session_id)?;
        let guard = self.lock_inner();
        let Some(sess) = guard.host.session(&canonical) else {
            return Err(format!("session `{session_id}` not found"));
        };
        sess.timeline
            .get_item(item_id)
            .ok_or_else(|| format!("timeline item `{item_id}` not found"))
    }

    pub fn create_session(&self, req: CreateSessionRequest) -> Result<SessionSnapshot, String> {
        let mut guard = self.lock_inner();
        if req.acp_profile.is_some() && guard.host.acp_bin.is_none() {
            return Err(
                "ACP bridge executable unavailable (pass --acp-bin or use unified `anix-agent`)"
                    .into(),
            );
        }
        let agent_path = guard
            .host
            .store
            .resolve_agent_path(None)
            .map_err(|e| e.to_string())?;
        let acp_mode = req
            .acp_mode
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|raw| {
                if req
                    .acp_profile
                    .as_deref()
                    .is_some_and(|prof| workbench_proto::is_agy_bypass_mode(prof, Some(raw)))
                {
                    workbench_proto::AGY_BYPASS_MODE_ID.to_owned()
                } else {
                    raw.to_owned()
                }
            });
        let policy = acp_mode
            .as_deref()
            .map(workbench_proto::policy_for_acp_mode)
            .or(req.policy)
            .unwrap_or(guard.host.agent_config.default_mode);
        let always_allowed: HashSet<String> = guard
            .host
            .agent_config
            .always_allowed_commands
            .iter()
            .cloned()
            .collect();

        let (provider, model) = if let Some(ref prof) = req.acp_profile {
            (Some(format!("acp:{prof}")), req.model.clone())
        } else if let Some(ref raw_model) = req.model {
            let (p, m) = parse_provider_model_spec_with_cache(
                raw_model,
                &guard.host.configured_providers,
                Some(&guard.host.models_cache),
                req.provider.as_deref(),
            );
            (p.or(req.provider.clone()), Some(m))
        } else {
            (req.provider.clone(), None)
        };

        let is_acp = req.acp_profile.is_some();
        let is_resuming_external = req
            .acp_resume_session
            .as_deref()
            .is_some_and(|s| !s.trim().is_empty());
        let is_delegated = req.parent_session_id.is_some() || req.delegated_by.is_some();
        let should_materialize = is_resuming_external || is_delegated;
        let (dir, mut meta, persisted) = if should_materialize {
            let (d, m) = guard
                .host
                .store
                .create_session(agent_path, model, provider, policy)
                .map_err(|e| e.to_string())?;
            (d, m, true)
        } else {
            let (d, m) = guard
                .host
                .store
                .draft_session(agent_path, model, provider, policy);
            (d, m, false)
        };
        if let Some(ref cwd_str) = req.cwd {
            let p = normalize_cwd_path(&PathBuf::from(cwd_str));
            if p.is_dir() {
                meta.cwd = p;
            }
        }
        if let Some(eff) = req
            .effort
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("default"))
        {
            meta.reasoning_effort = Some(eff.to_owned());
        }
        meta.parent_session_id = req
            .parent_session_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        meta.parent_node = req
            .parent_node
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        meta.parent_bot_id = req
            .parent_bot_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        meta.goal_id = req
            .goal_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        meta.delegated_by = req
            .delegated_by
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        meta.workspace_mode = req
            .workspace_mode
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        meta.worktree_branch = req
            .worktree_branch
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        meta.worktree_repo_root = req
            .worktree_repo_root
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(PathBuf::from);
        meta.workflow_run_id = req
            .workflow_run_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        meta.workflow_step_key = req
            .workflow_step_key
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        meta.source = workbench_core::session::normalize_session_source(req.source.as_deref());
        meta.muted_in_sidebar = req.muted_in_sidebar;
        if let Some(t) = req.title.filter(|s| !s.trim().is_empty()) {
            meta.title = t;
        }
        let home_dir = guard.host.store.home_dir.clone();
        let mut acp_telemetry = None;
        if let Some(ref prof) = req.acp_profile {
            meta.acp_profile = Some(prof.clone());
            meta.acp_mode = acp_mode.clone();
            meta.acp_session_id = req
                .acp_resume_session
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
            if let Some(ref resume_id) = meta.acp_session_id {
                let tel = inspect_acp_session_telemetry(&home_dir, None, prof, Some(resume_id));
                if meta.model.is_none()
                    && let Some(ref m) = tel.model
                {
                    meta.model = Some(m.clone());
                }
                if meta.reasoning_effort.is_none()
                    && let Some(ref eff) = tel.effort
                {
                    meta.reasoning_effort = Some(eff.clone());
                }
                if let Some(c) = tel.context {
                    if workbench_core::session::detect_upstream_context_compaction(
                        meta.last_context_tokens,
                        c.tokens,
                    ) && (!meta.injected_contexts.is_empty() || meta.visual_ui_spec_version > 0)
                    {
                        meta.injected_contexts.clear();
                        meta.visual_ui_spec_version = 0;
                    }
                    meta.last_context_tokens = Some(c.tokens);
                    meta.last_context_max_tokens = Some(c.max_tokens);
                }
                acp_telemetry = Some(tel);
            }
            if meta.title == "New session" {
                meta.title = format!("[acp:{prof}] New session");
            }
        }
        if persisted {
            let _ = save_session_meta(&dir, &meta);
        }

        let mut dsh_hydrated_msgs: Option<Vec<(String, String)>> = None;
        if meta
            .acp_profile
            .as_deref()
            .is_some_and(|p| p.eq_ignore_ascii_case("dsh"))
            && let Some(ref resume_id) = meta.acp_session_id
            && let Some(dsh_path) = find_dsh_session_file(&home_dir, resume_id)
            && let Ok(conv) = load_external_session(&dsh_path, Some(ImportSource::Dsh))
        {
            let mut msgs: Vec<(String, String)> = Vec::new();
            for turn in conv.turns {
                match turn.role {
                    ImportedRole::User => {
                        if !turn.text.trim().is_empty() {
                            msgs.push(("user".to_owned(), turn.text));
                        }
                    }
                    ImportedRole::Assistant => {
                        if let Some(r) = turn.reasoning
                            && !r.trim().is_empty()
                        {
                            msgs.push(("reasoning".to_owned(), r));
                        }
                        if !turn.text.trim().is_empty() {
                            msgs.push(("assistant".to_owned(), turn.text));
                        }
                    }
                }
            }
            if !msgs.is_empty() {
                dsh_hydrated_msgs = Some(msgs);
            }
        }

        let prev_active_id = req
            .background
            .then(|| guard.host.active_session_id().to_owned());
        let acp_replay_pending = meta.acp_profile.is_some()
            && meta.acp_session_id.is_some()
            && dsh_hydrated_msgs.is_none();
        let init_max = meta
            .last_context_max_tokens
            .unwrap_or(if is_acp { 0 } else { 256_000 });
        let mut sess = SessionRuntime::new(
            dir,
            meta,
            persisted,
            "default".into(),
            "-".into(),
            init_max,
            policy,
            always_allowed,
            acp_replay_pending,
        );
        sess.timeline.set_journal_sink(guard.journal_tx.clone());
        seed_acp_capabilities_from_cache(&mut sess, &guard.host.models_cache);
        if let Some(ref tel) = acp_telemetry {
            sess.seed_acp_telemetry(tel.usage, tel.turn_count, tel.context);
        }
        if let Some(ref msgs) = dsh_hydrated_msgs {
            sess.timeline
                .seed_from_acp_replay_preserving_live("main", msgs);
        }
        let id = guard.host.open_session(sess, !req.background);
        guard.host.refresh_session_draft_defaults(&id);
        if let Some(ref prof) = req.acp_profile {
            let s = guard.host.session_mut(&id).unwrap();
            s.draft_provider = format!("acp:{prof}");
            if let Some(ref m) = s.meta.model {
                s.draft_model = m.clone();
            } else if s.draft_model == "default" {
                s.draft_model = prof.clone();
            }
            s.draft_max_tokens = s.meta.last_context_max_tokens.unwrap_or(0);
            if should_materialize && let Err(err) = spawn_main_worker_locked(&mut guard, &id) {
                if let Some(ref prev) = prev_active_id {
                    guard.host.focus_session(prev);
                }
                return Err(format!("failed to start ACP `{prof}` worker: {err}"));
            }
        }
        if let Some(ref prev) = prev_active_id {
            guard.host.focus_session(prev);
        }
        let snap = guard.host.session(&id).unwrap().snapshot(Instant::now());
        drop(guard);
        if persisted {
            self.emit(ServerEvent::SessionsChanged);
        }
        Ok(snap)
    }

    /// Mark a session's latest replies as read (`read_seq = reply_seq`) and broadcast
    /// `SessionsChanged` so every connected browser/device clears its unread indicator in real time.
    ///
    /// Strictly O(1) bounded per session (updates the existing `meta.json` in place, zero side logs).
    pub fn mark_session_read(&self, session_id: &str) -> Result<bool, String> {
        let changed = {
            let mut guard = self.lock_inner();
            if let Some(sess) = guard.host.session_mut(session_id) {
                if sess.meta.read_seq < sess.meta.reply_seq || sess.meta.manually_unread {
                    sess.meta.read_seq = sess.meta.reply_seq;
                    sess.meta.manually_unread = false;
                    sess.persist_meta_if_materialized();
                    true
                } else {
                    false
                }
            } else if let Some((dir, mut meta)) = guard.host.store.find_session(session_id) {
                if meta.read_seq < meta.reply_seq || meta.manually_unread {
                    meta.read_seq = meta.reply_seq;
                    meta.manually_unread = false;
                    workbench_core::session::save_session_meta(&dir, &meta)
                        .map_err(|e| format!("failed saving session read state: {e}"))?;
                    true
                } else {
                    false
                }
            } else {
                return Err(format!("session `{session_id}` not found"));
            }
        };
        if changed {
            self.emit(ServerEvent::SessionsChanged);
        }
        Ok(changed)
    }

    /// Explicitly flag a session as unread (`manually_unread = true`) and broadcast
    /// `SessionsChanged` so every connected client shows the unread indicator until revisited.
    pub fn mark_session_unread(&self, session_id: &str) -> Result<bool, String> {
        let changed = {
            let mut guard = self.lock_inner();
            if let Some(sess) = guard.host.session_mut(session_id) {
                if !sess.meta.has_unread() {
                    sess.meta.manually_unread = true;
                    sess.persist_meta_if_materialized();
                    true
                } else {
                    false
                }
            } else if let Some((dir, mut meta)) = guard.host.store.find_session(session_id) {
                if !meta.has_unread() {
                    meta.manually_unread = true;
                    workbench_core::session::save_session_meta(&dir, &meta)
                        .map_err(|e| format!("failed saving session unread state: {e}"))?;
                    true
                } else {
                    false
                }
            } else {
                return Err(format!("session `{session_id}` not found"));
            }
        };
        if changed {
            self.emit(ServerEvent::SessionsChanged);
        }
        Ok(changed)
    }

    /// Fork a session into a brand-new independent Workbench session, preserving the original.
    ///
    /// - **Native `anix`**: forks the WAL lineage up to `leaf_id` (or the current active leaf)
    ///   using `anix fork` into a fresh session directory and seeds timeline replay immediately.
    /// - **ACP** (`agy`, `codex`, or any backend advertising `sessionCapabilities.fork`): calls
    ///   ACP `session/fork`, binds the returned external session ID to a fresh Workbench session,
    ///   and copies `timeline.jsonl` so rendered history appears instantaneously.
    pub fn fork_session(
        &self,
        source_session_id: &str,
        leaf_id: Option<u64>,
        title: Option<&str>,
    ) -> Result<SessionSnapshot, String> {
        let canonical_src = self.ensure_session_loaded(source_session_id)?;

        let (
            src_title,
            src_cwd,
            src_model,
            src_provider,
            src_effort,
            src_policy,
            src_dir,
            src_wal,
            src_leaf,
            src_acp_profile,
            src_acp_session_id,
            src_acp_mode,
            src_supports_fork,
            src_last_preview,
            src_last_ctx_tokens,
            src_last_ctx_max,
            anix_bin,
            acp_mux_pool,
            store_clone,
            agent_path,
            always_allowed,
        ) = {
            let guard = self.lock_inner();
            let sess = guard
                .host
                .session(&canonical_src)
                .ok_or_else(|| format!("session `{source_session_id}` not found"))?;
            let (wal, leaf) = sess
                .focused()
                .map(|w| (w.handle.spec.wal_path.clone(), w.handle.current_leaf))
                .unwrap_or_else(|| (sess.meta.active_wal.clone(), sess.meta.active_leaf));
            let agent_path = guard
                .host
                .store
                .resolve_agent_path(None)
                .map_err(|e| e.to_string())?;
            let always_allowed: HashSet<String> = guard
                .host
                .agent_config
                .always_allowed_commands
                .iter()
                .cloned()
                .collect();
            (
                sess.meta.title.clone(),
                sess.meta.cwd.clone(),
                sess.meta.model.clone(),
                sess.meta.provider.clone(),
                sess.meta.reasoning_effort.clone(),
                sess.approvals.policy,
                sess.session_dir.clone(),
                wal,
                leaf,
                sess.meta.acp_profile.clone(),
                sess.meta
                    .acp_session_id
                    .clone()
                    .or_else(|| sess.capabilities.external_session_id.clone()),
                sess.meta.acp_mode.clone(),
                sess.capabilities.supports_fork,
                sess.meta.last_preview.clone(),
                sess.meta.last_context_tokens,
                sess.meta.last_context_max_tokens,
                guard.host.anix_bin.clone(),
                Arc::clone(&guard.acp_mux_pool),
                guard.host.store.clone(),
                agent_path,
                always_allowed,
            )
        };

        let forked_title = title
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| {
                let base = src_title.trim();
                if base.starts_with("Fork: ") {
                    base.to_owned()
                } else {
                    format!("Fork: {base}")
                }
            });

        if let Some(prof) = src_acp_profile {
            if !src_supports_fork && !matches!(prof.to_ascii_lowercase().as_str(), "agy" | "codex")
            {
                return Err(format!(
                    "ACP backend `{prof}` does not advertise `session/fork` support"
                ));
            }
            let ext_id = src_acp_session_id.ok_or_else(|| {
                "cannot fork ACP session before its first turn has established an external session ID"
                    .to_owned()
            })?;
            // Perform ACP `session/fork` RPC without holding the engine mutex.
            let new_ext_id = acp_mux_pool.fork_session(
                &prof,
                &ext_id,
                src_acp_mode.as_deref(),
                &src_cwd,
                Duration::from_secs(45),
            )?;

            let (new_dir, mut new_meta) = store_clone
                .create_session(
                    agent_path,
                    src_model.clone(),
                    src_provider.clone(),
                    src_policy,
                )
                .map_err(|e| format!("failed creating forked session directory: {e}"))?;
            new_meta.cwd = src_cwd;
            new_meta.title = forked_title;
            new_meta.reasoning_effort = src_effort;
            new_meta.acp_profile = Some(prof.clone());
            new_meta.acp_session_id = Some(new_ext_id);
            new_meta.acp_mode = src_acp_mode;
            new_meta.last_preview = src_last_preview;
            new_meta.last_context_tokens = src_last_ctx_tokens;
            new_meta.last_context_max_tokens = src_last_ctx_max;
            save_session_meta(&new_dir, &new_meta)
                .map_err(|e| format!("failed saving forked session metadata: {e}"))?;

            let src_journal =
                src_dir.join(workbench_core::workbench::timeline::TIMELINE_JOURNAL_FILE);
            let dst_journal =
                new_dir.join(workbench_core::workbench::timeline::TIMELINE_JOURNAL_FILE);
            let copied_journal =
                src_journal.is_file() && std::fs::copy(&src_journal, &dst_journal).is_ok();

            let new_id = new_meta.id.clone();
            let draft_model = new_meta.model.clone().unwrap_or_else(|| prof.clone());
            let draft_provider = format!("acp:{prof}");
            let mut runtime = SessionRuntime::new(
                new_dir,
                new_meta,
                true,
                draft_model,
                draft_provider,
                256_000,
                src_policy,
                always_allowed,
                !copied_journal,
            );
            runtime.timeline.push_notice(
                NoticeSeverity::Success,
                Some("main"),
                format!("⎇ Forked ACP session from {canonical_src}"),
            );

            let snap = {
                let mut guard = self.lock_inner();
                let models_cache = guard.host.models_cache.clone();
                seed_acp_capabilities_from_cache(&mut runtime, &models_cache);
                guard.host.open_session(runtime, true);
                let sess = guard.host.session(&new_id).unwrap();
                sess.snapshot(Instant::now())
            };
            self.emit(ServerEvent::SessionsChanged);
            return Ok(snap);
        }

        // Native `anix` session fork: fork WAL lineage into a brand-new independent session.
        if !src_wal.is_file() {
            return Err("cannot fork: session has no WAL history yet".to_owned());
        }
        let (new_dir, mut new_meta) = store_clone
            .create_session(
                agent_path,
                src_model.clone(),
                src_provider.clone(),
                src_policy,
            )
            .map_err(|e| format!("failed creating forked session directory: {e}"))?;
        let new_wal = new_meta.active_wal.clone();
        if let Err(err) = run_anix_fork(&anix_bin, &src_wal, leaf_id.or(src_leaf), &new_wal) {
            let _ = std::fs::remove_dir_all(&new_dir);
            return Err(format!("failed forking WAL: {err}"));
        }
        new_meta.cwd = src_cwd;
        new_meta.title = forked_title;
        new_meta.reasoning_effort = src_effort;
        new_meta.active_leaf = None;
        save_session_meta(&new_dir, &new_meta)
            .map_err(|e| format!("failed saving forked session metadata: {e}"))?;

        let new_id = new_meta.id.clone();
        let replay = load_recent_replay(&new_wal, None, 200);
        let snap = {
            let mut guard = self.lock_inner();
            let (cfg_model, cfg_provider, draft_max) = guard.host.store.preview_agent_defaults(
                &new_meta.agent_path,
                new_meta.model.as_deref(),
                new_meta.provider.as_deref(),
                &guard.host.configured_providers,
            );
            let draft_model = new_meta
                .model
                .clone()
                .or(cfg_model)
                .unwrap_or_else(|| "default".into());
            let draft_provider = new_meta
                .provider
                .clone()
                .or(cfg_provider)
                .unwrap_or_else(|| "-".into());
            let mut runtime = SessionRuntime::new(
                new_dir,
                new_meta,
                true,
                draft_model,
                draft_provider,
                draft_max,
                src_policy,
                always_allowed,
                false,
            );
            runtime.timeline.seed_from_wal_replay("main", &replay);
            runtime.timeline.push_notice(
                NoticeSeverity::Success,
                Some("main"),
                match leaf_id {
                    Some(lid) => format!("⎇ Forked from {canonical_src} (leaf #{lid})"),
                    None => format!("⎇ Forked from {canonical_src}"),
                },
            );
            guard.host.open_session(runtime, true);
            let sess = guard.host.session(&new_id).unwrap();
            sess.snapshot(Instant::now())
        };
        self.emit(ServerEvent::SessionsChanged);
        Ok(snap)
    }

    pub fn delete_session(&self, session_id: &str) -> Result<(), String> {
        let mut guard = self.lock_inner();
        if guard.host.active_session_id() == session_id {
            return Err("cannot delete the currently active session".into());
        }
        // Require exact canonical session ID on disk so aliases (`latest`, prefixes, external UUID)
        // can never bypass the active-session guard above.
        if let Some((_, ref found_meta)) = guard.host.store.find_session(session_id) {
            if found_meta.id != session_id {
                return Err(format!(
                    "delete requires exact session id (got `{session_id}`, resolved `{}`)",
                    found_meta.id
                ));
            }
            if guard.host.active_session_id() == found_meta.id {
                return Err("cannot delete the currently active session".into());
            }
        }
        if let Some(mut closed) = guard.host.close_session(session_id) {
            let _ = guard.journal_tx.send(JournalWriteOp::Close {
                path: closed
                    .session_dir
                    .join(workbench_core::workbench::timeline::TIMELINE_JOURNAL_FILE),
            });
            closed.shutdown_all_workers();
        }
        if let Some((dir, meta)) = guard.host.store.find_session(session_id) {
            let _ = guard.journal_tx.send(JournalWriteOp::Close {
                path: dir.join(workbench_core::workbench::timeline::TIMELINE_JOURNAL_FILE),
            });
            self.cancel_meta_persist(&dir);
            if meta.worktree_branch.is_some()
                && let Some(ref repo_root) = meta.worktree_repo_root
                && meta.cwd != *repo_root
                && meta.cwd.is_dir()
            {
                let _ = std::process::Command::new("git")
                    .arg("-C")
                    .arg(repo_root)
                    .args(["worktree", "remove", "--force"])
                    .arg(&meta.cwd)
                    .output();
            }
            guard
                .host
                .store
                .delete_session(&dir)
                .map_err(|e| e.to_string())?;
        }
        drop(guard);
        self.emit(ServerEvent::SessionsChanged);
        Ok(())
    }

    /// Inspect live runtime flags `(has_alive_worker, is_busy)` for a session without loading
    /// cold persisted sessions from disk.
    pub fn session_live_state(&self, session_id: &str) -> (bool, bool) {
        let guard = self.lock_inner();
        let Some(sess) = guard.host.session(session_id) else {
            return (false, false);
        };
        let alive = sess.workers.values().any(|w| w.handle.alive);
        let busy = sess.any_worker_busy()
            || sess.workers.values().any(|w| {
                w.handle.alive
                    && (!w.active_tools.is_empty()
                        || !w.background_tasks.is_empty()
                        || w.has_pending_inbox_prompts())
            });
        (alive, busy)
    }

    /// Inspect lightweight idle, context-token, and `/compact` capability metrics for a session
    /// (live in-memory when open, falling back to `meta.json` on disk without loading the WAL).
    pub fn session_idle_metrics(&self, session_id: &str) -> Option<SessionIdleMetrics> {
        let now_unix = workbench_proto::now_unix_secs();
        let now_inst = Instant::now();
        {
            let guard = self.lock_inner();
            if let Some(sess) = guard.host.session(session_id) {
                let busy = sess.any_worker_busy()
                    || sess.workers.values().any(|w| {
                        w.handle.alive
                            && (!w.active_tools.is_empty()
                                || !w.background_tasks.is_empty()
                                || w.has_pending_inbox_prompts())
                    });
                let compacting = sess.workers.values().any(|w| w.compacting);
                let pending_approvals_count = sess.approvals.len();
                let pending_elicitations_count = sess.elicitations.len();
                let st = sess.focused();
                let last_context_tokens = st
                    .and_then(|w| w.handle.context.map(|c| c.tokens))
                    .or_else(|| sess.seeded_acp_context.map(|c| c.tokens))
                    .or(sess.meta.last_context_tokens);
                let last_context_max_tokens = st
                    .and_then(|w| {
                        w.handle
                            .context
                            .filter(|c| c.max_tokens > 0)
                            .map(|c| u64::from(c.max_tokens))
                    })
                    .or_else(|| {
                        sess.seeded_acp_context
                            .filter(|c| c.max_tokens > 0)
                            .map(|c| u64::from(c.max_tokens))
                    })
                    .or_else(|| {
                        sess.meta
                            .last_context_max_tokens
                            .filter(|m| *m > 0)
                            .map(u64::from)
                    })
                    .or_else(|| (sess.draft_max_tokens > 0).then(|| u64::from(sess.draft_max_tokens)));
                let turn_count = sess.effective_turn_count().min(u32::MAX as usize) as u32;
                let created_at_unix =
                    workbench_proto::parse_rfc3339_unix(&sess.meta.created_at).unwrap_or(0);
                let mut last_activity_unix =
                    workbench_proto::parse_rfc3339_unix(&sess.meta.updated_at)
                        .unwrap_or(created_at_unix);
                for w in sess.workers.values() {
                    let age = now_inst
                        .saturating_duration_since(w.last_activity_at)
                        .as_secs() as i64;
                    let w_unix = now_unix.saturating_sub(age);
                    if w_unix > last_activity_unix {
                        last_activity_unix = w_unix;
                    }
                }
                let has_alive_worker = sess.workers.values().any(|w| w.handle.alive);
                let supports_compact = if has_alive_worker {
                    sess.capabilities.supports_compact
                } else {
                    sess.capabilities.supports_compact || sess.meta.effective_supports_compact()
                };
                return Some(SessionIdleMetrics {
                    busy,
                    compacting,
                    pending_approvals_count,
                    pending_elicitations_count,
                    last_context_tokens,
                    last_context_max_tokens,
                    turn_count,
                    created_at_unix,
                    last_activity_unix,
                    supports_compact,
                });
            }
        }
        let (_, meta) = self.session_meta_on_disk_or_open(session_id)?;
        let created_at_unix = workbench_proto::parse_rfc3339_unix(&meta.created_at).unwrap_or(0);
        let last_activity_unix =
            workbench_proto::parse_rfc3339_unix(&meta.updated_at).unwrap_or(created_at_unix);
        let turn_count = meta
            .completion_seq
            .max(meta.reply_seq)
            .min(u32::MAX as u64) as u32;
        Some(SessionIdleMetrics {
            busy: false,
            compacting: false,
            pending_approvals_count: 0,
            pending_elicitations_count: 0,
            last_context_tokens: meta.last_context_tokens,
            last_context_max_tokens: meta
                .last_context_max_tokens
                .filter(|m| *m > 0)
                .map(u64::from),
            turn_count,
            created_at_unix,
            last_activity_unix,
            supports_compact: meta.effective_supports_compact(),
        })
    }

    /// Programmatically trigger native `/compact` (`Anix-Control: compact`) on a session's main
    /// worker, reusing the exact same codepath as `ClientCommand::Compact`.
    pub fn trigger_session_compact(&self, session_id: &str) -> Result<(), String> {
        let canonical_id = self.ensure_session_loaded(session_id)?;
        self.compact_session_inner(canonical_id, None)
    }

    fn compact_session_inner(
        &self,
        session_id: String,
        worker_id: Option<String>,
    ) -> Result<(), String> {
        let mut to_emit = Vec::new();
        {
            let mut guard = self.lock_inner();
            let Some(sess) = guard.host.session(&session_id) else {
                return Err(format!("session `{session_id}` not open"));
            };
            if !sess.capabilities.supports_compact && !sess.meta.effective_supports_compact() {
                return Err(
                    "compact is not supported by this backend (requires native `anix` or an ACP backend advertising `/compact`)"
                        .into(),
                );
            }
            let is_acp = sess.capabilities.is_acp();
            let wid = worker_id.unwrap_or_else(|| sess.focused_worker.clone());
            if wid == "main" {
                if !sess.persisted || (!is_acp && !sess.meta.active_wal.is_file()) {
                    return Err("nothing to compact yet — send a prompt first".into());
                }
                ensure_main_worker_ready_locked(&mut guard, &session_id)
                    .map_err(|e| e.to_string())?;
            }
            let sess = guard.host.session_mut(&session_id).unwrap();
            let Some(st) = sess.workers.get_mut(&wid) else {
                return Err(format!("worker `{wid}` is not running"));
            };
            st.handle.send_compact().map_err(|e| e.to_string())?;
            st.compacting = true;
            st.awaiting_compact = true;
            if st.busy_since.is_none() {
                st.busy_since = Some(Instant::now());
            }
            if wid == "main"
                && (!sess.meta.injected_contexts.is_empty()
                    || sess.meta.visual_ui_spec_version > 0)
            {
                sess.meta.injected_contexts.clear();
                sess.meta.visual_ui_spec_version = 0;
                sess.persist_meta_if_materialized();
            }
            let patch = sess.timeline.push_notice(
                NoticeSeverity::Info,
                Some(&wid),
                format!("🗜 sent `Anix-Control: compact` to `{wid}`"),
            );
            to_emit.push(ServerEvent::TimelinePatches {
                session_id: session_id.clone(),
                patches: vec![patch],
            });
            to_emit.push(ServerEvent::WorkersUpdated {
                session_id,
                focused_worker: sess.focused_worker.clone(),
                policy: sess.approvals.policy,
                capabilities: sess.capabilities.clone(),
                acp_replay_pending: sess.acp_replay_pending,
                workers: sess.workers_snapshot(Instant::now()),
            });
            to_emit.push(ServerEvent::SessionsChanged);
        }
        for ev in to_emit {
            self.emit(ev);
        }
        Ok(())
    }

    /// Gracefully sleep a session's idle `main` worker process once inactive for at least
    /// `max_idle`, preserving full WAL / resumable ACP session state for zero-process hibernation.
    pub fn sleep_idle_session_worker(&self, session_id: &str, max_idle: Duration) -> bool {
        let now = Instant::now();
        let mut emitted = None;
        {
            let mut guard = self.lock_inner();
            let Some(sess) = guard.host.session_mut(session_id) else {
                return false;
            };
            let acp_resumable = sess.meta.acp_profile.is_none()
                || (sess.capabilities.supports_load_session && sess.meta.acp_session_id.is_some());
            if !acp_resumable || !sess.approvals.is_empty() || !sess.elicitations.is_empty() {
                return false;
            }
            let can_sleep = sess.workers.get("main").is_some_and(|st| {
                st.handle.alive
                    && !st.handle.busy
                    && st.active_tools.is_empty()
                    && st.background_tasks.is_empty()
                    && !st.has_pending_inbox_prompts()
                    && now.saturating_duration_since(st.last_activity_at) >= max_idle
            });
            if !can_sleep {
                return false;
            }
            if let Some(mut idle_worker) = sess.workers.remove("main") {
                idle_worker
                    .handle
                    .stop(workbench_core::platform::StopSignal::Terminate);
                emitted = Some(ServerEvent::WorkersUpdated {
                    session_id: session_id.to_owned(),
                    focused_worker: sess.focused_worker.clone(),
                    policy: sess.approvals.policy,
                    capabilities: sess.capabilities.clone(),
                    acp_replay_pending: sess.acp_replay_pending,
                    workers: sess.workers_snapshot(now),
                });
            }
        }
        if let Some(ev) = emitted {
            self.emit(ev);
            self.emit(ServerEvent::SessionsChanged);
            return true;
        }
        false
    }

    /// Force-restart a Bot's underlying worker + recycle its shared `AcpMuxPool` upstream process
    /// (if multiplexed), and optionally replay the trailing unanswered human `UserMessage`
    /// internally without duplicating the human bubble in `timeline`.
    pub fn recover_bot_session(
        &self,
        session_id: &str,
        retry_last_prompt: bool,
    ) -> Result<RecoverSessionOutcome, String> {
        let canonical_id = self.ensure_session_loaded(session_id)?;
        let now = Instant::now();
        let (
            acp_mux_pool,
            acp_profile,
            acp_session_id,
            acp_mode,
            cwd,
            live_mux_sock,
            pending_human_prompt,
            workers_ev,
        ) = {
            let mut guard = self.lock_inner();
            let acp_mux_pool = Arc::clone(&guard.acp_mux_pool);
            let Some(sess) = guard.host.session_mut(&canonical_id) else {
                return Err(format!("session `{session_id}` not found"));
            };

            let acp_profile = sess.meta.acp_profile.clone();
            let acp_session_id = sess.meta.acp_session_id.clone();
            let acp_mode = sess.meta.acp_mode.clone();
            let cwd = sess.meta.cwd.clone();

            let mut live_mux_sock: Option<PathBuf> = None;
            if let Some(mut worker) = sess.workers.remove("main") {
                live_mux_sock = worker.handle.spec.acp_mux_sock.clone();
                worker
                    .handle
                    .stop(workbench_core::platform::StopSignal::Terminate);
            }
            sess.approvals.abort_all("bot recovered");
            sess.elicitations.cancel_all();
            sess.acp_replay_pending = false;
            sess.active_inflight = None;
            let _ = clear_inflight_turn(&sess.session_dir);

            let pending_human_prompt = if retry_last_prompt {
                find_unanswered_trailing_human_prompt(&sess.timeline.snapshot().items)
            } else {
                None
            };

            let workers_ev = ServerEvent::WorkersUpdated {
                session_id: canonical_id.clone(),
                focused_worker: sess.focused_worker.clone(),
                policy: sess.approvals.policy,
                capabilities: sess.capabilities.clone(),
                acp_replay_pending: sess.acp_replay_pending,
                workers: sess.workers_snapshot(now),
            };
            (
                acp_mux_pool,
                acp_profile,
                acp_session_id,
                acp_mode,
                cwd,
                live_mux_sock,
                pending_human_prompt,
                workers_ev,
            )
        };

        self.emit(workers_ev);

        // Recycle any bound ACP mux upstream process so a poisoned `agy` / `codex` server
        // cannot survive into the recovered turn.
        let mut recycled_mux = false;
        if let Some(ref sock) = live_mux_sock {
            recycled_mux |= acp_mux_pool.recycle_endpoint(sock);
        }
        if !recycled_mux
            && let Some(ref prof) = acp_profile
        {
            recycled_mux |= acp_mux_pool.recycle_for_session(
                prof,
                acp_session_id.as_deref(),
                acp_mode.as_deref(),
                Some(&cwd),
            );
        }

        let mut retried = false;
        if let Some(prompt_text) = pending_human_prompt {
            let sub = PromptSubmission {
                session_id: canonical_id.clone(),
                worker_id: Some("main".to_owned()),
                text: prompt_text,
                media_ids: Vec::new(),
                local_media: Vec::new(),
                delivery: workbench_proto::PromptDelivery::Queue,
                message_id: None,
                visual_ui: None,
            };
            self.submit_prompt_internal_recovery(sub, workbench_proto::PromptOrigin::Human)?;
            retried = true;
        }

        self.emit(ServerEvent::SessionsChanged);
        Ok(RecoverSessionOutcome {
            session_id: canonical_id,
            recycled_mux,
            retried,
        })
    }

    /// Extract the pure human↔bot final conversation turns from a session's timeline (dropping
    /// background workflow/agent/subagent turns, reasoning, tools, and notices) so a Bot
    /// Session Roll-over preserves seamless continuous chat history in `messages.jsonl`.
    pub fn extract_pure_human_turns(
        &self,
        session_id: &str,
        max_entries: usize,
    ) -> Vec<(bool, String, String)> {
        if self.ensure_session_loaded(session_id).is_err() {
            return Vec::new();
        }
        let guard = self.lock_inner();
        let Some(sess) = guard.host.session(session_id) else {
            return Vec::new();
        };
        let snap = sess.timeline.snapshot();
        let mut out: Vec<(bool, String, String)> = Vec::new();
        let mut in_human_turn = false;
        let mut last_assistant: Option<(String, String)> = None;

        let flush_assistant = |last: &mut Option<(String, String)>,
                               out: &mut Vec<(bool, String, String)>| {
            if let Some((ts, txt)) = last.take()
                && !txt.trim().is_empty()
            {
                out.push((false, ts, txt));
            }
        };

        for item in &snap.items {
            match &item.kind {
                workbench_proto::TimelineItemKind::UserMessage {
                    text,
                    origin,
                    steering,
                    ..
                } => {
                    let is_human = origin.as_ref().is_none_or(|o| o.is_human());
                    if !*steering {
                        flush_assistant(&mut last_assistant, &mut out);
                        in_human_turn = is_human;
                    }
                    if is_human && !text.trim().is_empty() {
                        out.push((true, item.ts.clone(), text.clone()));
                    }
                }
                workbench_proto::TimelineItemKind::AssistantMessage { text, .. } => {
                    if in_human_turn && !text.trim().is_empty() {
                        last_assistant = Some((item.ts.clone(), text.clone()));
                    }
                }
                _ => {}
            }
        }
        flush_assistant(&mut last_assistant, &mut out);
        if max_entries > 0 && out.len() > max_entries {
            let drop_n = out.len() - max_entries;
            out.drain(..drop_n);
        }
        out
    }

    /// Load (if needed) and return a cloned `SessionMeta` for any persisted or active session
    /// (including zero-turn drafts that `list_sessions()` omits).
    pub fn session_meta(
        &self,
        session_id: &str,
    ) -> Result<workbench_core::session::SessionMeta, String> {
        let canonical_id = self.ensure_session_loaded(session_id)?;
        let guard = self.lock_inner();
        guard
            .host
            .session(&canonical_id)
            .map(|s| s.meta.clone())
            .ok_or_else(|| format!("session `{session_id}` not found"))
    }

    /// Attach an existing standalone session to a `Bot` (`Promote Session -> Bot`), updating its
    /// `source = "bot:<id>"` and optional `muted_in_sidebar` flag and returning its `SessionMeta`.
    pub fn attach_session_to_bot(
        &self,
        session_id: &str,
        bot_id: &str,
        mute_in_sidebar: bool,
    ) -> Result<workbench_core::session::SessionMeta, String> {
        let canonical_id = self.ensure_session_loaded(session_id)?;
        let meta = {
            let mut guard = self.lock_inner();
            let Some(sess) = guard.host.session_mut(&canonical_id) else {
                return Err(format!("session `{session_id}` not found"));
            };
            sess.meta.source = Some(format!("bot:{bot_id}"));
            sess.meta.muted_in_sidebar = mute_in_sidebar;
            sess.meta.updated_at = workbench_proto::now_rfc3339();
            if !sess.persisted {
                let _ = std::fs::create_dir_all(&sess.session_dir);
                sess.persisted = true;
            }
            sess.persist_meta_if_materialized();
            sess.meta.clone()
        };
        self.emit(ServerEvent::SessionsChanged);
        Ok(meta)
    }

    /// Snapshot all open sessions with live workers/tasks and all shared ACP mux upstream PIDs.
    pub fn runtime_inventory(&self) -> EngineRuntimeInventory {
        let now = Instant::now();
        let guard = self.lock_inner();
        let mux_servers = guard.acp_mux_pool.active_servers_snapshot();
        let mut sessions = Vec::new();
        for sid in guard.host.open_session_ids() {
            let Some(sess) = guard.host.session(sid) else {
                continue;
            };
            let workers: Vec<EngineWorkerRuntimeInfo> = sess
                .workers
                .iter()
                .map(|(wid, w)| {
                    let snap = w.snapshot(wid, now, false, None);
                    EngineWorkerRuntimeInfo {
                        worker_id: wid.clone(),
                        pid: w.handle.pid,
                        acp_child_pid: w.acp_child_pid,
                        alive: w.handle.alive,
                        busy: w.handle.busy,
                        active_tools: snap.active_tools,
                        background_tasks: snap.background_tasks,
                        active_subagents: snap.active_subagents,
                    }
                })
                .collect();
            let has_live_worker = workers.iter().any(|w| {
                w.alive
                    || w.busy
                    || !w.active_tools.is_empty()
                    || !w.background_tasks.is_empty()
                    || !w.active_subagents.is_empty()
            });
            if !has_live_worker && !sess.any_worker_busy() {
                continue;
            }
            let backend = sess
                .meta
                .acp_profile
                .as_deref()
                .map(|p| format!("acp:{p}"))
                .unwrap_or_else(|| "anix".to_owned());
            sessions.push(EngineSessionRuntimeInfo {
                session_id: sess.meta.id.clone(),
                title: sess.meta.title.clone(),
                cwd: sess.meta.cwd.clone(),
                backend,
                acp_profile: sess.meta.acp_profile.clone(),
                acp_session_id: sess.meta.acp_session_id.clone(),
                parent_session_id: sess.meta.parent_session_id.clone(),
                busy: sess.any_worker_busy(),
                workers,
            });
        }
        EngineRuntimeInventory {
            daemon_pid: std::process::id(),
            sessions,
            mux_servers,
        }
    }

    /// Deliver an out-of-band `Anix-Control: cancel_task` envelope (`tool_call/cancel` or
    /// `terminal/cancel`) to a live ACP worker without aborting its enclosing prompt turn.
    pub fn cancel_session_acp_task(
        &self,
        session_id: &str,
        worker_id: Option<&str>,
        kind: &str,
        task_id: &str,
    ) -> Result<(), String> {
        let tid = task_id.trim();
        if tid.is_empty() {
            return Err("missing `task_id`".to_owned());
        }
        let norm_kind = match kind.trim().to_ascii_lowercase().as_str() {
            "terminal" => "terminal",
            _ => "tool_call",
        };
        let guard = self.lock_inner();
        let sess = guard
            .host
            .session(session_id)
            .ok_or_else(|| format!("session `{session_id}` is not active"))?;
        let wid = worker_id
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(&sess.focused_worker);
        let worker = sess
            .workers
            .get(wid)
            .ok_or_else(|| format!("worker `{wid}` is not running on session `{session_id}`"))?;
        if !worker.handle.alive {
            return Err(format!("worker `{wid}` is not alive"));
        }
        let body = serde_json::json!({
            "kind": norm_kind,
            "id": tid,
        })
        .to_string();
        worker
            .handle
            .send_control("cancel_task", &body)
            .map_err(|e| format!("failed delivering cancel_task control: {e}"))
    }

    pub fn get_wal_tree(
        &self,
        session_id: &str,
        max_nodes: Option<usize>,
    ) -> Result<WalTreeResponse, String> {
        let (wal_path, leaf, is_acp) = {
            let guard = self.lock_inner();
            if let Some(sess) = guard.host.session(session_id) {
                let is_acp = !sess.capabilities.supports_wal_tree;
                let (w, l) = sess
                    .focused()
                    .map(|st| (st.handle.spec.wal_path.clone(), st.handle.current_leaf))
                    .unwrap_or_else(|| (sess.meta.active_wal.clone(), sess.meta.active_leaf));
                (w, l, is_acp)
            } else if let Some((_, meta)) = guard.host.store.find_session(session_id) {
                (
                    meta.active_wal,
                    meta.active_leaf,
                    meta.acp_profile.is_some(),
                )
            } else {
                return Err(format!("session `{session_id}` not found"));
            }
        };

        if is_acp {
            return Ok(WalTreeResponse {
                session_id: session_id.to_owned(),
                supported: false,
                active_leaf: None,
                total_nodes: 0,
                branch_count: 0,
                nodes: Vec::new(),
            });
        }

        if !wal_path.is_file() {
            return Ok(WalTreeResponse {
                session_id: session_id.to_owned(),
                supported: true,
                active_leaf: leaf,
                total_nodes: 0,
                branch_count: 0,
                nodes: Vec::new(),
            });
        }

        let graph = WalGraph::load(&wal_path, leaf).map_err(|e| e.to_string())?;
        // Compute child counts & depth/lane layout for interactive SVG rendering.
        let mut children_count: HashMap<u64, usize> = HashMap::new();
        for r in &graph.rows {
            if let Some(pid) = r.parent_id {
                *children_count.entry(pid).or_insert(0) += 1;
            }
        }
        let mut depth_map: HashMap<u64, usize> = HashMap::new();
        let mut lane_map: HashMap<u64, usize> = HashMap::new();
        let mut next_lane = 1usize;
        let mut first_child_seen: HashSet<u64> = HashSet::new();

        let mut nodes = Vec::with_capacity(graph.rows.len());
        for r in &graph.rows {
            let depth = r
                .parent_id
                .and_then(|p| depth_map.get(&p).copied())
                .map(|d| d + 1)
                .unwrap_or(0);
            let lane = match r.parent_id {
                None => 0,
                Some(pid) => {
                    let parent_lane = lane_map.get(&pid).copied().unwrap_or(0);
                    if first_child_seen.insert(pid) {
                        parent_lane
                    } else {
                        let l = next_lane;
                        next_lane += 1;
                        l
                    }
                }
            };
            depth_map.insert(r.id, depth);
            lane_map.insert(r.id, lane);

            nodes.push(WalTreeNodeDto {
                id: r.id,
                parent_id: r.parent_id,
                kind: r.kind.clone(),
                ts: r.ts.clone(),
                preview: r.preview.clone(),
                full_text: r.full_text.clone(),
                depth,
                lane,
                prefix: r.tree_prefix.clone(),
                on_active_lineage: r.on_active_lineage,
                is_head: r.is_head,
                is_branch_point: children_count.get(&r.id).copied().unwrap_or(0) > 1,
            });
        }

        let total_nodes = nodes.len();
        let branch_count =
            children_count.values().filter(|&&c| c > 1).count() + usize::from(total_nodes > 0);
        if let Some(limit) = max_nodes
            && limit > 0
            && nodes.len() > limit
        {
            nodes = nodes.split_off(nodes.len() - limit);
        }
        Ok(WalTreeResponse {
            session_id: session_id.to_owned(),
            supported: true,
            active_leaf: graph.head_id.or(leaf),
            total_nodes,
            branch_count,
            nodes,
        })
    }

    pub fn get_context_breakdown(&self, session_id: &str) -> Result<ContextBreakdownDto, String> {
        let guard = self.lock_inner();
        let Some(sess) = guard.host.session(session_id) else {
            return Err(format!("session `{session_id}` is not open"));
        };
        let st = sess.focused();
        let max_tokens = st
            .and_then(|w| w.handle.context.map(|c| u64::from(c.max_tokens)))
            .or_else(|| sess.seeded_acp_context.map(|c| u64::from(c.max_tokens)))
            .unwrap_or_else(|| u64::from(sess.draft_max_tokens));
        let reported_tokens = st
            .and_then(|w| w.handle.context.map(|c| c.tokens))
            .or_else(|| sess.seeded_acp_context.map(|c| c.tokens));
        let live_usage = st.map(|w| w.handle.session_usage).unwrap_or_default();
        let usage = match sess.seeded_acp_usage {
            Some(seeded)
                if seeded.input_tokens.saturating_add(seeded.output_tokens)
                    > live_usage
                        .input_tokens
                        .saturating_add(live_usage.output_tokens) =>
            {
                seeded
            }
            _ => live_usage,
        };

        let cost_display = {
            let (prov, model, turn_log, reported_cost) = if let Some(w) = st {
                let p = if !w.handle.current_provider.is_empty() {
                    Some(w.handle.current_provider.as_str())
                } else {
                    w.handle.spec.provider.as_deref()
                };
                let m = if !w.handle.current_model.is_empty() {
                    w.handle.current_model.as_str()
                } else {
                    w.handle.spec.model.as_deref().unwrap_or(&sess.draft_model)
                };
                (p, m, w.turn_usage_log.as_slice(), w.handle.session_cost_usd)
            } else {
                let p = sess.meta.provider.as_deref().or_else(|| {
                    let dp = sess.draft_provider.trim();
                    (!dp.is_empty() && dp != "-").then_some(dp)
                });
                let m = sess.meta.model.as_deref().unwrap_or(&sess.draft_model);
                (p, m, &[][..], None)
            };
            let cost = evaluate_session_cost(
                turn_log,
                reported_cost,
                &guard.host.models_file,
                &guard.host.models_cache,
                prov,
                model,
                (usage.input_tokens > 0 || usage.output_tokens > 0).then_some(&usage),
                &guard.host.agent_config.currency,
                &guard.host.agent_config.fx_rates,
            );
            cost.map(|c| format_money(c.total, &c.currency))
        };

        if !sess.capabilities.supports_wal_tree {
            let live_or_saved = st
                .and_then(|w| w.handle.context.filter(|c| c.max_tokens > 0))
                .or_else(|| sess.seeded_acp_context.filter(|c| c.max_tokens > 0))
                .or_else(|| {
                    sess.meta
                        .last_context_tokens
                        .zip(sess.meta.last_context_max_tokens)
                        .filter(|(_, m)| *m > 0)
                        .map(|(tokens, max_tokens)| ContextWatermark { tokens, max_tokens })
                });
            let (context_known, active_tokens, eff_max) = match live_or_saved {
                Some(c) => (true, c.tokens, u64::from(c.max_tokens)),
                None => (false, 0, 0),
            };
            let live_turns = st
                .map(|w| w.total_turns as usize)
                .unwrap_or(0)
                .max(sess.seeded_acp_turns as usize);
            let timeline_user_turns = sess
                .timeline
                .items()
                .iter()
                .filter(|it| {
                    matches!(
                        it.kind,
                        workbench_proto::TimelineItemKind::UserMessage { .. }
                    )
                })
                .count();
            return Ok(ContextBreakdownDto {
                supported: false,
                context_known,
                is_estimated: false,
                active_tokens,
                max_tokens: eff_max,
                system_tokens: 0,
                user_tokens: 0,
                assistant_tokens: 0,
                thinking_tokens: 0,
                tool_call_tokens: 0,
                tool_output_tokens: 0,
                turns: live_turns.max(timeline_user_turns),
                cache_read_tokens: usage.cached_tokens.unwrap_or(0),
                input_tokens: usage.input_tokens,
                output_tokens: usage.output_tokens,
                cost_display,
            });
        }

        let (wal_path, leaf) = st
            .map(|w| (w.handle.spec.wal_path.clone(), w.handle.current_leaf))
            .unwrap_or_else(|| (sess.meta.active_wal.clone(), sess.meta.active_leaf));
        let bd = analyze_wal_context(&wal_path, leaf, max_tokens, reported_tokens);
        Ok(ContextBreakdownDto {
            supported: true,
            context_known: true,
            is_estimated: reported_tokens.is_none(),
            active_tokens: bd.total_tokens,
            max_tokens: bd.max_tokens,
            system_tokens: bd.system_tokens,
            user_tokens: bd.user_tokens,
            assistant_tokens: bd.assistant_tokens,
            thinking_tokens: 0,
            tool_call_tokens: bd.tool_tokens,
            tool_output_tokens: bd.fold_tokens,
            turns: bd.message_count,
            cache_read_tokens: usage.cached_tokens.unwrap_or(0),
            input_tokens: usage.input_tokens,
            output_tokens: usage.output_tokens,
            cost_display,
        })
    }

    pub fn get_diff(&self, session_id: Option<&str>) -> DiffResponse {
        let cwd = {
            let guard = self.lock_inner();
            let sess = session_id.and_then(|sid| guard.host.session(sid));
            let base_cwd = sess
                .filter(|s| s.meta.cwd.is_dir())
                .map(|s| s.meta.cwd.clone())
                .unwrap_or_else(|| guard.host.store.cwd.clone());
            sess.and_then(|s| s.focused())
                .map(|w| w.isolation.worker_cwd(&base_cwd).to_path_buf())
                .unwrap_or(base_cwd)
        };
        collect_git_diff(&cwd)
    }

    pub fn store_media(
        &self,
        filename: String,
        mime: String,
        bytes: Vec<u8>,
    ) -> Result<UploadedMediaDto, String> {
        let mut guard = self.lock_inner();
        let id = Uuid::new_v4().to_string();
        let ext = match mime.as_str() {
            "image/png" => "png",
            "image/jpeg" | "image/jpg" => "jpg",
            "image/webp" => "webp",
            "image/gif" => "gif",
            _ => "bin",
        };
        let path = guard.media_dir.join(format!("{id}.{ext}"));
        std::fs::write(&path, &bytes).map_err(|e| e.to_string())?;
        let size = bytes.len();
        let stored = StoredMedia {
            mime: mime.clone(),
            filename: filename.clone(),
            path,
        };
        const MAX_CACHED_MEDIA_ENTRIES: usize = 256;
        while guard.media_store.len() >= MAX_CACHED_MEDIA_ENTRIES {
            let Some(evict_id) = guard.media_order.pop_front() else {
                break;
            };
            guard.media_store.remove(&evict_id);
        }
        guard.media_store.insert(id.clone(), stored);
        guard.media_order.push_back(id.clone());
        Ok(UploadedMediaDto {
            url: format!("/api/media/{id}"),
            id,
            mime,
            filename,
            bytes: size,
        })
    }

    pub fn load_media(&self, id: &str) -> Option<(String, Vec<u8>)> {
        let valid_id = !id.is_empty()
            && id.len() <= 64
            && id.chars().all(|c| c.is_ascii_hexdigit() || c == '-');
        if !valid_id {
            return None;
        }
        let guard = self.lock_inner();
        if let Some(entry) = guard.media_store.get(id)
            && let Ok(bytes) = std::fs::read(&entry.path)
        {
            return Some((entry.mime.clone(), bytes));
        }
        // Fallback to disk scan so `/api/media/{id}` continues working across daemon restarts.
        for (ext, mime) in [
            ("png", "image/png"),
            ("jpg", "image/jpeg"),
            ("webp", "image/webp"),
            ("gif", "image/gif"),
            ("bin", "application/octet-stream"),
        ] {
            let candidate = guard.media_dir.join(format!("{id}.{ext}"));
            if candidate.is_file()
                && let Ok(bytes) = std::fs::read(&candidate)
            {
                return Some((mime.to_owned(), bytes));
            }
        }
        None
    }

    pub fn execute_command(&self, cmd: ClientCommand) -> Result<Option<ServerEvent>, String> {
        self.execute_command_with_origin(cmd, workbench_proto::PromptOrigin::Human)
    }

    pub fn execute_command_with_origin(
        &self,
        cmd: ClientCommand,
        prompt_origin: workbench_proto::PromptOrigin,
    ) -> Result<Option<ServerEvent>, String> {
        match cmd {
            ClientCommand::Subscribe {
                session_id,
                limit_turns,
                limit_items,
                slim,
                view,
                ..
            } => {
                let snap = self.open_or_get_session_with_options(
                    &session_id,
                    SnapshotOptions {
                        limit_turns,
                        limit_items,
                        slim,
                        view,
                    },
                )?;
                Ok(Some(ServerEvent::Snapshot {
                    snapshot: Box::new(snap),
                }))
            }
            ClientCommand::ResolveElicitation {
                session_id,
                elicitation_id,
                decision,
            } => {
                let resolved_count = {
                    let mut guard = self.lock_inner();
                    let Some(sess) = guard.host.session_mut(&session_id) else {
                        return Err(format!("session `{session_id}` not found"));
                    };
                    if sess.elicitations.resolve_by_id(&elicitation_id, decision) {
                        Some(sess.elicitations.len())
                    } else {
                        None
                    }
                };
                if let Some(remaining_count) = resolved_count {
                    self.emit(ServerEvent::ElicitationResolved {
                        session_id,
                        elicitation_id,
                        remaining_count,
                    });
                    self.emit(ServerEvent::SessionsChanged);
                }
                Ok(None)
            }
            ClientCommand::SendPrompt {
                session_id,
                worker_id,
                text,
                media_ids,
                local_media,
                delivery,
                visual_ui,
                client_message_id,
            } => {
                let message_id = client_message_id
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned);
                self.submit_prompt(
                    PromptSubmission {
                        session_id,
                        worker_id,
                        text,
                        media_ids,
                        local_media,
                        delivery,
                        message_id,
                        visual_ui,
                    },
                    prompt_origin,
                )?;
                Ok(None)
            }
            ClientCommand::SteerQueued {
                session_id,
                worker_id,
                message_id,
            } => {
                let mut to_emit = Vec::new();
                {
                    let mut guard = self.lock_inner();
                    let Some(sess) = guard.host.session_mut(&session_id) else {
                        return Err(format!("session `{session_id}` not open"));
                    };
                    let wid = worker_id.unwrap_or_else(|| sess.focused_worker.clone());
                    let supports_native_steer = sess.capabilities.supports_native_steer;
                    if !supports_native_steer {
                        return Err(
                            "this backend does not support mid-turn immediate steering; queued messages will run automatically after the current turn"
                                .to_owned(),
                        );
                    }
                    let acp_profile = sess.meta.acp_profile.clone();
                    let target_acp_mode = sess.meta.acp_mode.clone();
                    let Some(st) = sess.workers.get_mut(&wid) else {
                        return Err(format!("worker `{wid}` is not running"));
                    };
                    if wid == "main"
                        && st.handle.alive
                        && workbench_proto::acp_mode_requires_pool_switch(
                            acp_profile.as_deref(),
                            st.handle.spec.acp_mode.as_deref(),
                            target_acp_mode.as_deref(),
                        )
                    {
                        return Err(
                            "ACP permission pool switch is pending after the current turn; queued messages will run on the new pool instead of steering the outgoing pool"
                                .to_owned(),
                        );
                    }
                    if st.handle.alive && st.handle.busy && !st.queued_prompts.is_empty() {
                        if let Some(ref mid) = message_id {
                            st.handle
                                .send_steer_queued(Some(mid.as_str()))
                                .map_err(|e| e.to_string())?;
                        } else {
                            // Bulk Alt+M steer: prioritize queued human prompts when present in a
                            // mixed queue; otherwise promote all queued items.
                            let human_ids: Vec<String> = st
                                .queued_prompts
                                .iter()
                                .filter(|q| q.origin.is_human())
                                .map(|q| q.id.clone())
                                .collect();
                            if human_ids.is_empty() || human_ids.len() == st.queued_prompts.len() {
                                st.handle
                                    .send_steer_queued(None)
                                    .map_err(|e| e.to_string())?;
                            } else {
                                for mid in human_ids {
                                    st.handle
                                        .send_steer_queued(Some(&mid))
                                        .map_err(|e| e.to_string())?;
                                }
                            }
                        }
                        to_emit.push(ServerEvent::WorkersUpdated {
                            session_id: session_id.clone(),
                            focused_worker: sess.focused_worker.clone(),
                            policy: sess.approvals.policy,
                            capabilities: sess.capabilities.clone(),
                            acp_replay_pending: sess.acp_replay_pending,
                            workers: sess.workers_snapshot(Instant::now()),
                        });
                    }
                }
                for ev in to_emit {
                    self.emit(ev);
                }
                Ok(None)
            }
            ClientCommand::CancelQueued {
                session_id,
                worker_id,
                message_id,
            } => {
                let mut to_emit = Vec::new();
                {
                    let mut guard = self.lock_inner();
                    let Some(sess) = guard.host.session_mut(&session_id) else {
                        return Err(format!("session `{session_id}` not open"));
                    };
                    let wid = worker_id.unwrap_or_else(|| sess.focused_worker.clone());
                    let Some(st) = sess.workers.get_mut(&wid) else {
                        return Err(format!("worker `{wid}` is not running"));
                    };
                    let target = message_id.trim();
                    let removed_disk = st.handle.remove_queued_inbox_prompt(target);
                    let before_held = st.held_maildir_envelopes.len();
                    st.held_maildir_envelopes
                        .retain(|(id, _)| id.as_deref() != Some(target));
                    let removed_held = st.held_maildir_envelopes.len() != before_held;
                    let before = st.queued_prompts.len();
                    st.queued_prompts.retain(|q| q.id != target);
                    if removed_disk || removed_held || st.queued_prompts.len() != before {
                        to_emit.push(ServerEvent::WorkersUpdated {
                            session_id: session_id.clone(),
                            focused_worker: sess.focused_worker.clone(),
                            policy: sess.approvals.policy,
                            capabilities: sess.capabilities.clone(),
                            acp_replay_pending: sess.acp_replay_pending,
                            workers: sess.workers_snapshot(Instant::now()),
                        });
                    }
                }
                for ev in to_emit {
                    self.emit(ev);
                }
                Ok(None)
            }
            ClientCommand::Interrupt {
                session_id,
                worker_id,
            } => {
                let mut to_emit = Vec::new();
                {
                    let mut guard = self.lock_inner();
                    let Some(sess) = guard.host.session_mut(&session_id) else {
                        return Err(format!("session `{session_id}` not open"));
                    };
                    let wid = worker_id.unwrap_or_else(|| sess.focused_worker.clone());
                    let mut had_pending = false;
                    let cancelled_aprs = sess
                        .approvals
                        .cancel_for_worker(&wid, "interrupted by user");
                    if !cancelled_aprs.is_empty() {
                        had_pending = true;
                        let remaining_count = sess.approvals.len();
                        for approval_id in cancelled_aprs {
                            to_emit.push(ServerEvent::ApprovalResolved {
                                session_id: session_id.clone(),
                                approval_id,
                                remaining_count,
                            });
                        }
                    }
                    let cancelled_elcs = sess.elicitations.cancel_for_worker(&wid);
                    if !cancelled_elcs.is_empty() {
                        had_pending = true;
                        let remaining_count = sess.elicitations.len();
                        for elicitation_id in cancelled_elcs {
                            to_emit.push(ServerEvent::ElicitationResolved {
                                session_id: session_id.clone(),
                                elicitation_id,
                                remaining_count,
                            });
                        }
                    }
                    // Guardrail #3: User-initiated Interrupt ALWAYS marks `interrupted_by_user`
                    // and clears `inflight.json` immediately so restart recovery never auto-resumes.
                    let had_inflight = sess.active_inflight.take().is_some();
                    if sess.persisted {
                        mark_inflight_user_cancelled_and_clear(&sess.session_dir);
                    }
                    if let Some(st) = sess.workers.get_mut(&wid)
                        && (st.handle.busy
                            || st.awaiting_user_cycle
                            || st.active_cycle_running
                            || st.has_pending_inbox_prompts()
                            || had_pending
                            || had_inflight)
                    {
                        if st.handle.pid > 0 {
                            workbench_core::platform::signal_pid(
                                st.handle.pid,
                                workbench_core::platform::StopSignal::Interrupt,
                            );
                        }
                        // Remove unread queued prompt files in Maildir `new/` so Stop does not
                        // immediately launch the next queued turn (clients restore queued text
                        // back into the composer draft so nothing is lost).
                        let returned_count = st.queued_prompts.len();
                        let held_count = st.held_maildir_envelopes.len();
                        let discarded = st
                            .handle
                            .discard_queued_inbox_prompts()
                            .saturating_add(held_count);
                        st.held_maildir_envelopes.clear();
                        st.queued_prompts.clear();
                        st.in_flight_steers.clear();
                        st.awaiting_user_cycle = false;
                        st.awaiting_compact = false;
                        let msg = if returned_count > 0 {
                            format!(
                                "⏹ interrupted [{wid}] (SIGINT; {returned_count} queued prompt(s) returned to input)"
                            )
                        } else if discarded > 0 {
                            format!(
                                "⏹ interrupted [{wid}] (SIGINT; cancelled {discarded} queued prompt(s))"
                            )
                        } else {
                            format!("⏹ interrupted [{wid}] (SIGINT)")
                        };
                        let patch =
                            sess.timeline
                                .push_notice(NoticeSeverity::Warning, Some(&wid), msg);
                        to_emit.push(ServerEvent::TimelinePatches {
                            session_id: session_id.clone(),
                            patches: vec![patch],
                        });
                        to_emit.push(ServerEvent::WorkersUpdated {
                            session_id: session_id.clone(),
                            focused_worker: sess.focused_worker.clone(),
                            policy: sess.approvals.policy,
                            capabilities: sess.capabilities.clone(),
                            acp_replay_pending: sess.acp_replay_pending,
                            workers: sess.workers_snapshot(Instant::now()),
                        });
                        if had_pending {
                            to_emit.push(ServerEvent::SessionsChanged);
                        }
                    }
                }
                for ev in to_emit {
                    self.emit(ev);
                }
                Ok(None)
            }
            ClientCommand::ResolveApproval {
                session_id,
                approval_id,
                decision,
            } => {
                let mut to_emit = Vec::new();
                let mut pending_config_persist: Option<(PathBuf, String)> = None;
                {
                    let mut guard = self.lock_inner();
                    let resolved = {
                        let Some(sess) = guard.host.session_mut(&session_id) else {
                            return Err(format!("session `{session_id}` not open"));
                        };
                        if matches!(decision, ApprovalDecision::Edit { .. })
                            && sess.approvals.is_editable(&approval_id) == Some(false)
                        {
                            return Err(
                                "this ACP approval request does not support editing the command"
                                    .to_owned(),
                            );
                        }
                        sess.approvals.resolve(&approval_id, decision)
                    };
                    let Some(res) = resolved else {
                        return Err(format!(
                            "approval `{approval_id}` not found or already resolved"
                        ));
                    };
                    if res.persist_always_allow
                        && let Some(ref bin) = res.added_always_allow_bin
                    {
                        // Update in-memory config immediately; defer disk I/O until AFTER releasing
                        // `lock_inner()` and broadcasting `ApprovalResolved` so approval UX is 0-block.
                        if !guard
                            .host
                            .agent_config
                            .always_allowed_commands
                            .iter()
                            .any(|x| x == bin)
                        {
                            guard
                                .host
                                .agent_config
                                .always_allowed_commands
                                .push(bin.clone());
                        }
                        pending_config_persist =
                            Some((guard.host.agent_config_path.clone(), bin.clone()));
                        // Propagate the new global persistent grant to all other open sessions.
                        let other_ids: Vec<String> = guard
                            .host
                            .open_session_ids()
                            .into_iter()
                            .filter(|sid| *sid != session_id)
                            .map(str::to_owned)
                            .collect();
                        for other_id in other_ids {
                            if let Some(other) = guard.host.session_mut(&other_id) {
                                let drained = other.approvals.add_persistent_always_allowed(bin);
                                let rem = other.approvals.len();
                                for aid in drained {
                                    to_emit.push(ServerEvent::ApprovalResolved {
                                        session_id: other_id.clone(),
                                        approval_id: aid,
                                        remaining_count: rem,
                                    });
                                }
                            }
                        }
                    }
                    if let Some(sess) = guard.host.session_mut(&session_id) {
                        let msg = match res.decision {
                            ApprovalDecision::AllowOnce => {
                                format!("✓ [{}] approved: $ {}", res.worker_id, res.original_cmd)
                            }
                            ApprovalDecision::AllowAlwaysSession => format!(
                                "✓ [{}] always-allowed `{}` for session",
                                res.worker_id,
                                res.added_always_allow_bin.as_deref().unwrap_or("cmd")
                            ),
                            ApprovalDecision::AllowAlwaysPersistent => format!(
                                "✓ [{}] permanently allowed `{}`",
                                res.worker_id,
                                res.added_always_allow_bin.as_deref().unwrap_or("cmd")
                            ),
                            ApprovalDecision::Deny { .. } => format!(
                                "✗ [{}] {} ($ {})",
                                res.worker_id,
                                res.deny_reason.as_deref().unwrap_or("Denied"),
                                res.original_cmd
                            ),
                            ApprovalDecision::Edit { .. } => format!(
                                "✓ [{}] approved edited: $ {}",
                                res.worker_id,
                                res.final_cmd.as_deref().unwrap_or("")
                            ),
                            ApprovalDecision::Abort { .. } => {
                                format!("✗ [{}] aborted: $ {}", res.worker_id, res.original_cmd)
                            }
                        };
                        let sev = match res.decision {
                            ApprovalDecision::Deny { .. } | ApprovalDecision::Abort { .. } => {
                                NoticeSeverity::Warning
                            }
                            _ => NoticeSeverity::Success,
                        };
                        let patch = sess.timeline.push_notice(sev, Some(&res.worker_id), msg);
                        let remaining = sess.approvals.len();
                        to_emit.push(ServerEvent::TimelinePatches {
                            session_id: session_id.clone(),
                            patches: vec![patch],
                        });
                        to_emit.push(ServerEvent::ApprovalResolved {
                            session_id: session_id.clone(),
                            approval_id: res.approval_id,
                            remaining_count: remaining,
                        });
                        // Broadcast every cascade-drained approval ID so UIs/HITL never keep ghost cards.
                        for drained_id in res.auto_resolved_ids {
                            to_emit.push(ServerEvent::ApprovalResolved {
                                session_id: session_id.clone(),
                                approval_id: drained_id,
                                remaining_count: remaining,
                            });
                        }
                        if let Some(next_front) = sess.approvals.front() {
                            to_emit.push(ServerEvent::ApprovalRequested {
                                session_id: session_id.clone(),
                                approval: next_front.summary(),
                                pending_count: remaining,
                            });
                        }
                        to_emit.push(ServerEvent::SessionsChanged);
                    }
                }
                for ev in to_emit {
                    self.emit(ev);
                }
                if let Some((cfg_path, bin_save)) = pending_config_persist {
                    let mut disk_cfg =
                        workbench_core::config::AgentConfig::load_or_init_at(&cfg_path)
                            .unwrap_or_default();
                    let _ = disk_cfg.update_and_save(&cfg_path, |cfg| {
                        if !cfg.always_allowed_commands.iter().any(|x| x == &bin_save) {
                            cfg.always_allowed_commands.push(bin_save.clone());
                        }
                    });
                }
                Ok(None)
            }
            ClientCommand::SetPolicy {
                session_id,
                policy,
                mode,
            } => {
                let mut to_emit = Vec::new();
                {
                    let mut guard = self.lock_inner();
                    let Some(sess) = guard.host.session_mut(&session_id) else {
                        return Err(format!("session `{session_id}` not open"));
                    };
                    let acp_profile = sess.meta.acp_profile.clone();
                    let requested_mode = mode
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(|raw| {
                            if acp_profile.as_deref().is_some_and(|prof| {
                                workbench_proto::is_agy_bypass_mode(prof, Some(raw))
                            }) {
                                workbench_proto::AGY_BYPASS_MODE_ID.to_owned()
                            } else {
                                raw.to_owned()
                            }
                        });
                    let effective_policy = if let Some(ref raw_mode) = requested_mode {
                        workbench_proto::policy_for_acp_mode(raw_mode)
                    } else {
                        policy
                    };
                    let prev_policy = sess.approvals.policy;
                    let prev_meta_policy = sess.meta.approval_policy;
                    let prev_acp_mode = sess.meta.acp_mode.clone();
                    let prev_cap_mode = sess
                        .capabilities
                        .mode
                        .as_ref()
                        .and_then(|m| m.current.clone());
                    let wire_mode = requested_mode
                        .clone()
                        .unwrap_or_else(|| acp_mode_for_policy(effective_policy).to_owned());
                    let is_widening = policy_permissiveness(effective_policy)
                        > policy_permissiveness(prev_policy);

                    let live_acp_state = acp_profile.as_deref().and_then(|prof| {
                        sess.workers
                            .get("main")
                            .filter(|w| w.handle.alive)
                            .map(|w| {
                                let needs_pool_switch =
                                    workbench_proto::acp_mode_requires_pool_switch(
                                        Some(prof),
                                        w.handle.spec.acp_mode.as_deref(),
                                        Some(wire_mode.as_str()),
                                    );
                                (
                                    prof.to_owned(),
                                    needs_pool_switch,
                                    w.handle.busy,
                                    w.awaiting_user_cycle,
                                    w.active_cycle_running,
                                    w.compacting,
                                )
                            })
                    });

                    let mut drained: Vec<String> = Vec::new();
                    let mut remaining = sess.approvals.len();
                    let mut respawn_now = false;

                    if let Some((
                        prof,
                        needs_pool_switch,
                        is_busy,
                        awaiting_cycle,
                        active_cycle,
                        compacting,
                    )) = live_acp_state
                    {
                        if needs_pool_switch {
                            let target_bypass = workbench_proto::is_agy_bypass_mode(
                                prof.as_str(),
                                Some(wire_mode.as_str()),
                            );
                            // Stash any unread prompts out of `<inbox>/new/` immediately so the
                            // outgoing pool (e.g. `agy-yolo`) cannot consume them before switching.
                            if let Some(w) = sess.workers.get_mut("main") {
                                let stashed = w.handle.stash_queued_inbox_prompts();
                                let stashed_count = stashed.len();
                                w.held_maildir_envelopes.extend(stashed);
                                if active_cycle {
                                    // Outgoing worker only needs to finish its active turn; clear
                                    // `awaiting_user_cycle` so `Idle` triggers pool respawn right
                                    // before held prompts are re-delivered to the new pool.
                                    w.awaiting_user_cycle = false;
                                } else if !compacting {
                                    if !is_busy && !awaiting_cycle {
                                        respawn_now = true;
                                    } else if awaiting_cycle
                                        && stashed_count
                                            > w.queued_prompts.len() + w.in_flight_steers.len()
                                    {
                                        // We intercepted even the unstarted initial prompt before
                                        // the outgoing worker read it; respawn immediately.
                                        w.awaiting_user_cycle = false;
                                        w.handle.busy = false;
                                        respawn_now = true;
                                    }
                                }
                            }

                            // Tighten immediately when exiting Turbo (fail-closed); when entering
                            // Turbo, do NOT widen Host approvals until the `agy-yolo` respawn
                            // actually succeeds.
                            if !target_bypass {
                                sess.approvals.policy = effective_policy;
                                sess.meta.approval_policy = effective_policy;
                                drained = sess.approvals.drain_auto_decidable_front_ids();
                                remaining = sess.approvals.len();
                            }
                            sess.meta.acp_mode = Some(wire_mode.clone());
                            if let Some(ref mut mode_spec) = sess.capabilities.mode {
                                mode_spec.current = Some(wire_mode.clone());
                            }
                            if !respawn_now {
                                if sess.persisted {
                                    self.persist_meta_sync(&sess.session_dir, &sess.meta);
                                }
                                let msg = if target_bypass {
                                    "Switching to Turbo (No review) — will move to the no-review agy-yolo pool once the current turn finishes.".to_owned()
                                } else {
                                    format!(
                                        "Switching to `{wire_mode}` — queued prompts are held and will run on the standard agy pool once the current turn finishes."
                                    )
                                };
                                let patch = sess.timeline.push_notice(
                                    NoticeSeverity::Muted,
                                    Some("main"),
                                    msg,
                                );
                                to_emit.push(ServerEvent::TimelinePatches {
                                    session_id: session_id.clone(),
                                    patches: vec![patch],
                                });
                            }
                        } else {
                            // In-place ACP mode switch via `set_config`.
                            let has_backend_modes = sess.capabilities.mode.is_some();
                            if has_backend_modes
                                && let Some(ref mode_spec) = sess.capabilities.mode
                                && !mode_spec.options.is_empty()
                                && is_widening
                                && !is_valid_acp_mode_request(&wire_mode, &mode_spec.options)
                            {
                                return Err(format!(
                                    "ACP backend does not advertise mode `{wire_mode}`"
                                ));
                            }
                            let body = serde_json::json!({
                                "mode": wire_mode,
                            })
                            .to_string();
                            if let Some(w) = sess.workers.get("main") {
                                w.handle
                                    .send_control("set_config", &body)
                                    .map_err(|e| format!("failed sending ACP mode switch: {e}"))?;
                            }

                            // Never widen permissions before the ACP backend confirms via
                            // `RunStart` — except mid-turn `Ask -> Auto` when a pending approval
                            // is actively blocking the bridge from reading `set_config` until the
                            // turn unblocks (and `RunStart` still reconciles/rolls back after).
                            let defer_until_confirm = has_backend_modes
                                && is_widening
                                && ((!is_busy && !awaiting_cycle)
                                    || prev_policy == ApprovalPolicy::Plan
                                    || sess.approvals.is_empty());

                            if !defer_until_confirm {
                                sess.approvals.policy = effective_policy;
                                sess.meta.approval_policy = effective_policy;
                                sess.meta.acp_mode = Some(wire_mode.clone());
                                if let Some(ref mut mode_spec) = sess.capabilities.mode {
                                    mode_spec.current = Some(wire_mode.clone());
                                }
                                drained = sess.approvals.drain_auto_decidable_front_ids();
                                remaining = sess.approvals.len();
                                if sess.persisted {
                                    self.persist_meta_sync(&sess.session_dir, &sess.meta);
                                }
                            }
                        }
                    } else {
                        // Native `anix` or ACP session without a live worker: apply immediately.
                        sess.approvals.policy = effective_policy;
                        sess.meta.approval_policy = effective_policy;
                        if acp_profile.is_some() {
                            sess.meta.acp_mode = Some(wire_mode.clone());
                            if let Some(ref mut mode_spec) = sess.capabilities.mode {
                                mode_spec.current = Some(wire_mode.clone());
                            }
                        }
                        drained = sess.approvals.drain_auto_decidable_front_ids();
                        remaining = sess.approvals.len();
                        if sess.persisted {
                            self.persist_meta_sync(&sess.session_dir, &sess.meta);
                        }
                    }

                    if respawn_now {
                        if let Err(err) = respawn_worker_locked(
                            &mut guard,
                            &session_id,
                            "main",
                            None,
                            None,
                            None,
                            None,
                            None,
                        ) {
                            // Roll back mode/policy if pool switch respawn failed.
                            if let Some(sess) = guard.host.session_mut(&session_id) {
                                sess.approvals.policy = prev_policy;
                                sess.meta.approval_policy = prev_meta_policy;
                                sess.meta.acp_mode = prev_acp_mode;
                                if let Some(ref mut mode_spec) = sess.capabilities.mode {
                                    mode_spec.current = prev_cap_mode;
                                }
                                if sess.persisted {
                                    self.persist_meta_sync(&sess.session_dir, &sess.meta);
                                }
                            }
                            return Err(err.to_string());
                        }
                        let target_bypass = acp_profile.as_deref().is_some_and(|prof| {
                            workbench_proto::is_agy_bypass_mode(prof, Some(wire_mode.as_str()))
                        });
                        if let Some(sess) = guard.host.session_mut(&session_id) {
                            sess.approvals.policy = effective_policy;
                            sess.meta.approval_policy = effective_policy;
                            let post_drained = sess.approvals.drain_auto_decidable_front_ids();
                            drained.extend(post_drained);
                            remaining = sess.approvals.len();
                            if sess.persisted {
                                self.persist_meta_sync(&sess.session_dir, &sess.meta);
                            }
                            let msg = if target_bypass {
                                "Switched to Turbo (No review) — moved session to agy-yolo pool (--dangerously-skip-permissions).".to_owned()
                            } else {
                                format!(
                                    "Switched to `{wire_mode}` — returned session to standard agy pool."
                                )
                            };
                            let patch =
                                sess.timeline
                                    .push_notice(NoticeSeverity::Muted, Some("main"), msg);
                            to_emit.push(ServerEvent::TimelinePatches {
                                session_id: session_id.clone(),
                                patches: vec![patch],
                            });
                        }
                    }
                    for approval_id in drained {
                        to_emit.push(ServerEvent::ApprovalResolved {
                            session_id: session_id.clone(),
                            approval_id,
                            remaining_count: remaining,
                        });
                    }
                    if let Some(sess) = guard.host.session(&session_id) {
                        if let Some(bot_id) = sess
                            .meta
                            .source
                            .as_deref()
                            .and_then(|s| s.strip_prefix("bot:"))
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                        {
                            let bot_store = workbench_core::bots::BotStore::open_default();
                            if let Ok(mut spec) = bot_store.load(bot_id)
                                && (spec.binding.policy != sess.meta.approval_policy
                                    || spec.binding.acp_mode != sess.meta.acp_mode)
                            {
                                spec.binding.policy = sess.meta.approval_policy;
                                spec.binding.acp_mode = sess.meta.acp_mode.clone();
                                let _ = bot_store.save(&spec);
                            }
                        }
                        to_emit.push(ServerEvent::WorkersUpdated {
                            session_id,
                            focused_worker: sess.focused_worker.clone(),
                            policy: sess.approvals.policy,
                            capabilities: sess.capabilities.clone(),
                            acp_replay_pending: sess.acp_replay_pending,
                            workers: sess.workers_snapshot(Instant::now()),
                        });
                    }
                    to_emit.push(ServerEvent::SessionsChanged);
                }
                for ev in to_emit {
                    self.emit(ev);
                }
                Ok(None)
            }
            ClientCommand::SetModel {
                session_id,
                model,
                effort,
            } => {
                let mut to_emit = Vec::new();
                {
                    let mut guard = self.lock_inner();
                    if guard.host.session(&session_id).is_none() {
                        return Err(format!("session `{session_id}` not open"));
                    }
                    guard.host.focus_session(&session_id);
                    if let Some(sess) = guard.host.session_mut(&session_id)
                        && sess.meta.read_seq < sess.meta.reply_seq
                    {
                        sess.meta.read_seq = sess.meta.reply_seq;
                        sess.persist_meta_if_materialized();
                        to_emit.push(ServerEvent::SessionsChanged);
                    }
                    let acp_profile = guard
                        .host
                        .session(&session_id)
                        .and_then(|s| s.meta.acp_profile.clone());
                    let (target_prov, target_model) = if let Some(ref prof) = acp_profile {
                        let raw = model.trim();
                        let bare = raw
                            .split_once('/')
                            .filter(|(p, _)| p.starts_with("acp:"))
                            .map(|(_, m)| m)
                            .unwrap_or(raw);
                        let resolved_model = if bare.is_empty() {
                            guard
                                .host
                                .session(&session_id)
                                .and_then(|s| {
                                    s.focused()
                                        .and_then(|w| {
                                            (!w.handle.current_model.is_empty())
                                                .then(|| w.handle.current_model.clone())
                                        })
                                        .or_else(|| s.meta.model.clone())
                                })
                                .unwrap_or_else(|| prof.clone())
                        } else {
                            bare.to_owned()
                        };
                        (Some(format!("acp:{prof}")), resolved_model)
                    } else {
                        let active_prov = guard.host.session(&session_id).and_then(|s| {
                            s.focused()
                                .and_then(|w| {
                                    (!w.handle.current_provider.is_empty())
                                        .then(|| w.handle.current_provider.clone())
                                })
                                .or_else(|| s.meta.provider.clone())
                        });
                        parse_provider_model_spec_with_cache(
                            &model,
                            &guard.host.configured_providers,
                            Some(&guard.host.models_cache),
                            active_prov.as_deref(),
                        )
                    };
                    if let Some(ref eff) = effort
                        && let Some(s) = guard.host.session_mut(&session_id)
                        && let Some(ref mut ec) = s.capabilities.effort
                    {
                        ec.current = (!eff.trim().is_empty()
                            && !eff.eq_ignore_ascii_case("default"))
                        .then(|| eff.trim().to_owned());
                    }
                    let wid = guard
                        .host
                        .session(&session_id)
                        .unwrap()
                        .focused_worker
                        .clone();
                    let has_worker = guard
                        .host
                        .session(&session_id)
                        .unwrap()
                        .workers
                        .contains_key(&wid);
                    let canonical_for_history =
                        format_provider_model(target_prov.as_deref(), &target_model);
                    if !target_model.trim().is_empty()
                        && target_model.trim() != "default"
                        && acp_profile.as_deref() != Some(target_model.trim())
                    {
                        let state_path = guard.host.agent_state_path.clone();
                        let eff_for_state = effort.clone();
                        let _ = guard.host.agent_state.update_and_save(&state_path, |st| {
                            st.record_recent_model(&canonical_for_history);
                            if let Some(ref e) = eff_for_state {
                                let clean = e.trim();
                                if clean.is_empty() || clean.eq_ignore_ascii_case("default") {
                                    st.model_efforts.remove(&canonical_for_history);
                                } else {
                                    st.model_efforts
                                        .insert(canonical_for_history.clone(), clean.to_owned());
                                }
                            }
                        });
                        self.host_gen.fetch_add(1, Ordering::AcqRel);
                        to_emit.push(ServerEvent::HostChanged);
                    }
                    let is_alive_acp = acp_profile.is_some()
                        && guard
                            .host
                            .session(&session_id)
                            .and_then(|s| s.workers.get(&wid))
                            .is_some_and(|w| w.handle.alive);
                    if is_alive_acp {
                        // Online hot-switch via `Anix-Control: set_config` — avoids killing and
                        // reloading the ACP server process when switching models or effort tiers.
                        let sess = guard.host.session_mut(&session_id).unwrap();
                        let clean_effort = effort
                            .as_deref()
                            .map(str::trim)
                            .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("default"))
                            .map(str::to_owned);
                        sess.meta.provider = target_prov.clone();
                        sess.meta.model = Some(target_model.clone());
                        if effort.is_some() {
                            sess.meta.reasoning_effort = clean_effort.clone();
                        }
                        sess.draft_provider = target_prov
                            .clone()
                            .unwrap_or_else(|| sess.draft_provider.clone());
                        sess.draft_model = target_model.clone();
                        sess.meta.updated_at = now_rfc3339();
                        sess.persist_meta_if_materialized();
                        if let Some(w) = sess.workers.get_mut(&wid) {
                            w.handle.current_model = target_model.clone();
                            w.handle.spec.model = Some(target_model.clone());
                            if effort.is_some() {
                                w.handle.spec.reasoning_effort = clean_effort.clone();
                            }
                            let mut payload = serde_json::Map::new();
                            payload.insert(
                                "model".to_owned(),
                                serde_json::Value::String(target_model.clone()),
                            );
                            if let Some(ref eff) = clean_effort {
                                payload.insert(
                                    "effort".to_owned(),
                                    serde_json::Value::String(eff.clone()),
                                );
                            } else if effort.is_some() {
                                // Explicit reset to default effort tier.
                                payload.insert(
                                    "effort".to_owned(),
                                    serde_json::Value::String("default".to_owned()),
                                );
                            }
                            let _ = w.handle.send_control(
                                "set_config",
                                &serde_json::Value::Object(payload).to_string(),
                            );
                        }
                        guard.host.refresh_session_draft_defaults(&session_id);
                    } else if has_worker {
                        let normalized_effort = effort.as_ref().map(|raw| {
                            let clean = raw.trim();
                            (!clean.is_empty() && !clean.eq_ignore_ascii_case("default"))
                                .then(|| clean.to_owned())
                        });
                        respawn_worker_locked(
                            &mut guard,
                            &session_id,
                            &wid,
                            None,
                            None,
                            Some(target_prov),
                            Some(Some(target_model)),
                            normalized_effort,
                        )
                        .map_err(|e| e.to_string())?;
                        if let Some(sess) = guard.host.session(&session_id)
                            && sess.persisted
                        {
                            self.persist_meta_sync(&sess.session_dir, &sess.meta);
                        }
                    } else {
                        let sess = guard.host.session_mut(&session_id).unwrap();
                        sess.meta.provider = target_prov;
                        sess.meta.model = Some(target_model);
                        if let Some(ref eff) = effort {
                            let clean = eff.trim();
                            sess.meta.reasoning_effort = (!clean.is_empty()
                                && !clean.eq_ignore_ascii_case("default"))
                            .then(|| clean.to_owned());
                        }
                        sess.meta.updated_at = now_rfc3339();
                        if sess.persisted {
                            self.persist_meta_sync(&sess.session_dir, &sess.meta);
                        }
                        guard.host.refresh_session_draft_defaults(&session_id);
                    }
                    let snap = guard
                        .host
                        .session(&session_id)
                        .unwrap()
                        .snapshot(Instant::now());
                    to_emit.push(ServerEvent::Snapshot {
                        snapshot: Box::new(snap),
                    });
                    to_emit.push(ServerEvent::SessionsChanged);
                }
                for ev in to_emit {
                    self.emit(ev);
                }
                Ok(None)
            }
            ClientCommand::FocusWorker {
                session_id,
                worker_id,
            } => {
                let mut guard = self.lock_inner();
                let Some(sess) = guard.host.session_mut(&session_id) else {
                    return Err(format!("session `{session_id}` not open"));
                };
                if !sess.workers.contains_key(&worker_id) && worker_id != "main" {
                    return Err(format!("worker `{worker_id}` not found"));
                }
                sess.focused_worker = worker_id;
                let ev = ServerEvent::WorkersUpdated {
                    session_id,
                    focused_worker: sess.focused_worker.clone(),
                    policy: sess.approvals.policy,
                    capabilities: sess.capabilities.clone(),
                    acp_replay_pending: sess.acp_replay_pending,
                    workers: sess.workers_snapshot(Instant::now()),
                };
                drop(guard);
                self.emit(ev);
                Ok(None)
            }
            ClientCommand::Compact {
                session_id,
                worker_id,
            } => {
                self.compact_session_inner(session_id, worker_id)?;
                Ok(None)
            }
            ClientCommand::RewindLeaf {
                session_id,
                leaf_id,
            } => {
                let mut guard = self.lock_inner();
                let (wid, prev_leaf) = {
                    let Some(sess) = guard.host.session(&session_id) else {
                        return Err(format!("session `{session_id}` not open"));
                    };
                    if !sess.capabilities.supports_rewind {
                        return Err("rewind is only available on native `anix` sessions".into());
                    }
                    let wid = sess.focused_worker.clone();
                    let prev_leaf = sess
                        .focused()
                        .and_then(|w| w.handle.current_leaf)
                        .or(sess.meta.active_leaf);
                    (wid, prev_leaf)
                };
                guard.host.focus_session(&session_id);
                respawn_worker_locked(
                    &mut guard,
                    &session_id,
                    &wid,
                    None,
                    Some(Some(leaf_id)),
                    None,
                    None,
                    None,
                )
                .map_err(|e| e.to_string())?;
                let sess = guard.host.session_mut(&session_id).unwrap();
                sess.pending_rewind_notice = Some(format!(
                    "<system_notice type=\"conversation_rewind\">\nThe user rewound this conversation to earlier leaf #{leaf_id} (from {:?}). Workspace files on disk were NOT reverted.\n</system_notice>",
                    prev_leaf
                ));
                let replay = load_recent_replay(&sess.meta.active_wal, Some(leaf_id), 200);
                sess.timeline.seed_from_wal_replay(&wid, &replay);
                sess.timeline.push_notice(
                    NoticeSeverity::Info,
                    Some(&wid),
                    format!("⎇ [{wid}] rewound active leaf -> #{leaf_id}"),
                );
                let snap = sess.snapshot(Instant::now());
                drop(guard);
                self.emit(ServerEvent::Snapshot {
                    snapshot: Box::new(snap),
                });
                Ok(None)
            }
            ClientCommand::ForkLeaf {
                session_id,
                leaf_id,
                name,
            } => {
                let mut guard = self.lock_inner();
                let (wid, src_wal, cur_leaf, session_dir) = {
                    let Some(sess) = guard.host.session(&session_id) else {
                        return Err(format!("session `{session_id}` not open"));
                    };
                    if !sess.capabilities.supports_fork {
                        return Err("fork is only available on native `anix` sessions".into());
                    }
                    let wid = sess.focused_worker.clone();
                    let (src_wal, cur_leaf) = sess
                        .focused()
                        .map(|w| (w.handle.spec.wal_path.clone(), w.handle.current_leaf))
                        .unwrap_or_else(|| (sess.meta.active_wal.clone(), sess.meta.active_leaf));
                    (wid, src_wal, cur_leaf, sess.session_dir.clone())
                };
                guard.host.focus_session(&session_id);
                if !src_wal.is_file() {
                    return Err("cannot fork: WAL does not exist yet".into());
                }
                let dst_wal = guard
                    .host
                    .store
                    .next_branch_wal_path(&session_dir, name.as_deref());
                run_anix_fork(
                    &guard.host.anix_bin,
                    &src_wal,
                    leaf_id.or(cur_leaf),
                    &dst_wal,
                )
                .map_err(|e| e.to_string())?;
                respawn_worker_locked(
                    &mut guard,
                    &session_id,
                    &wid,
                    Some(dst_wal.clone()),
                    Some(None),
                    None,
                    None,
                    None,
                )
                .map_err(|e| e.to_string())?;
                let sess = guard.host.session_mut(&session_id).unwrap();
                let replay = load_recent_replay(&dst_wal, None, 200);
                sess.timeline.seed_from_wal_replay(&wid, &replay);
                sess.timeline.push_notice(
                    NoticeSeverity::Success,
                    Some(&wid),
                    format!(
                        "⎇ [{wid}] forked branch -> {}",
                        dst_wal
                            .file_name()
                            .map(|s| s.to_string_lossy().to_string())
                            .unwrap_or_default()
                    ),
                );
                let snap = sess.snapshot(Instant::now());
                drop(guard);
                self.emit(ServerEvent::Snapshot {
                    snapshot: Box::new(snap),
                });
                Ok(None)
            }
            ClientCommand::SpawnWorker {
                session_id,
                prompt,
                worktree,
                fork,
            } => {
                let mut guard = self.lock_inner();
                if guard.host.session(&session_id).is_none() {
                    return Err(format!("session `{session_id}` not open"));
                }
                guard.host.focus_session(&session_id);
                ensure_main_worker_ready_locked(&mut guard, &session_id)
                    .map_err(|e| e.to_string())?;

                let (
                    worker_id,
                    session_dir,
                    agent_path,
                    model,
                    provider,
                    effort,
                    src_wal,
                    cur_leaf,
                ) = {
                    let sess = guard.host.session_mut(&session_id).unwrap();
                    let wid = format!("w{}", sess.next_worker_seq);
                    sess.next_worker_seq += 1;
                    let (sw, cl) = sess
                        .focused()
                        .map(|w| (w.handle.spec.wal_path.clone(), w.handle.current_leaf))
                        .unwrap_or_else(|| (sess.meta.active_wal.clone(), sess.meta.active_leaf));
                    (
                        wid,
                        sess.session_dir.clone(),
                        sess.meta.agent_path.clone(),
                        sess.meta.model.clone(),
                        sess.meta.provider.clone(),
                        sess.meta.reasoning_effort.clone(),
                        sw,
                        cl,
                    )
                };

                let worker_dir = session_dir.join("workers").join(&worker_id);
                let worker_inbox = worker_dir.join("inbox");
                ensure_maildir(&worker_inbox).map_err(|e| e.to_string())?;
                let wal_path = if fork && src_wal.is_file() {
                    let dst = worker_dir.join("forked.wal.jsonl");
                    run_anix_fork(&guard.host.anix_bin, &src_wal, cur_leaf, &dst)
                        .map_err(|e| e.to_string())?;
                    dst
                } else {
                    worker_dir.join("worker.wal.jsonl")
                };

                let session_base_cwd = guard
                    .host
                    .session(&session_id)
                    .filter(|s| s.meta.cwd.is_dir())
                    .map(|s| s.meta.cwd.clone())
                    .unwrap_or_else(|| guard.host.store.cwd.clone());
                let isolation = if worktree {
                    let wt_dest = session_dir.join("worktrees").join(&worker_id);
                    create_git_worktree(&session_base_cwd, &wt_dest)?
                } else {
                    WorkerIsolation::Shared
                };

                let main_inbox = session_dir.join("inbox");
                let mut spec = guard.host.build_worker_spec_for_session(
                    &session_id,
                    worker_id.clone(),
                    agent_path,
                    wal_path,
                    worker_inbox,
                    None,
                    model,
                    provider,
                    effort,
                    Some(main_inbox),
                    0,
                );
                spec.cwd = isolation.worker_cwd(&session_base_cwd).to_path_buf();
                let mut handle = spawn_tagged_worker(
                    spec,
                    &session_id,
                    guard.pump_tx.clone(),
                    &guard.spawn_tx,
                    &guard.acp_mux_pool,
                )
                .map_err(|e| {
                    let _ = finalize_isolation(&isolation);
                    e.to_string()
                })?;
                if let Some(ref p) = prompt
                    && !p.trim().is_empty()
                {
                    let _ = handle.send_prompt(p, "main");
                }
                let mut runtime = WorkerRuntime::new(handle);
                runtime.isolation = isolation;
                let sess = guard.host.session_mut(&session_id).unwrap();
                sess.workers.insert(worker_id.clone(), runtime);
                let patch = sess.timeline.push_notice(
                    NoticeSeverity::Info,
                    Some(&worker_id),
                    format!("⚡ spawned worker `{worker_id}`"),
                );
                let snap = sess.snapshot(Instant::now());
                drop(guard);
                self.emit(ServerEvent::TimelinePatches {
                    session_id: session_id.clone(),
                    patches: vec![patch],
                });
                self.emit(ServerEvent::WorkersUpdated {
                    session_id,
                    focused_worker: snap.focused_worker,
                    policy: snap.policy,
                    capabilities: snap.capabilities,
                    acp_replay_pending: snap.acp_replay_pending,
                    workers: snap.workers,
                });
                Ok(None)
            }
            ClientCommand::StopWorker {
                session_id,
                worker_id,
            } => {
                if worker_id == "main" {
                    return Err("cannot stop `main` worker".into());
                }
                let mut to_emit = Vec::new();
                {
                    let mut guard = self.lock_inner();
                    let Some(sess) = guard.host.session_mut(&session_id) else {
                        return Err(format!("session `{session_id}` not open"));
                    };
                    let Some(mut w) = sess.workers.remove(&worker_id) else {
                        return Err(format!("worker `{worker_id}` not found"));
                    };
                    w.handle
                        .stop(workbench_core::platform::StopSignal::Terminate);
                    let iso = std::mem::take(&mut w.isolation);
                    let _ = finalize_isolation(&iso);
                    if sess.focused_worker == worker_id {
                        sess.focused_worker = "main".into();
                    }
                    let patch = sess.timeline.push_notice(
                        NoticeSeverity::Warning,
                        Some(&worker_id),
                        format!("■ stopped worker `{worker_id}`"),
                    );
                    to_emit.push(ServerEvent::TimelinePatches {
                        session_id: session_id.clone(),
                        patches: vec![patch],
                    });
                    to_emit.push(ServerEvent::WorkersUpdated {
                        session_id,
                        focused_worker: sess.focused_worker.clone(),
                        policy: sess.approvals.policy,
                        capabilities: sess.capabilities.clone(),
                        acp_replay_pending: sess.acp_replay_pending,
                        workers: sess.workers_snapshot(Instant::now()),
                    });
                    to_emit.push(ServerEvent::SessionsChanged);
                }
                for ev in to_emit {
                    self.emit(ev);
                }
                Ok(None)
            }
            ClientCommand::RenameSession { session_id, title } => {
                let trimmed = title.trim().to_owned();
                if trimmed.is_empty() {
                    return Err("title cannot be empty".into());
                }
                let mut guard = self.lock_inner();
                if let Some(sess) = guard.host.session_mut(&session_id) {
                    sess.meta.title = trimmed.clone();
                    sess.meta.updated_at = now_rfc3339();
                    sess.persist_meta_if_materialized();
                    let snap = sess.snapshot(Instant::now());
                    drop(guard);
                    self.emit(ServerEvent::SessionsChanged);
                    self.emit(ServerEvent::Snapshot {
                        snapshot: Box::new(snap),
                    });
                    return Ok(None);
                }
                if let Some((dir, mut meta)) = guard.host.store.find_session(&session_id) {
                    meta.title = trimmed;
                    meta.updated_at = now_rfc3339();
                    save_session_meta(&dir, &meta).map_err(|e| e.to_string())?;
                    drop(guard);
                    self.emit(ServerEvent::SessionsChanged);
                    return Ok(None);
                }
                Err(format!("session `{session_id}` not found"))
            }
            ClientCommand::SetDraft {
                session_id,
                text,
                client_id,
            } => {
                let source_client_id = client_id
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty() && s.len() <= 128 && !s.contains(['\r', '\n']))
                    .map(str::to_owned);
                let mut to_emit: Vec<ServerEvent> = Vec::new();
                {
                    let mut guard = self.lock_inner();
                    if let Some(sess) = guard.host.session_mut(&session_id)
                        && let Some((prev_preview, next_preview, rev)) = sess.set_draft_text(&text)
                    {
                        to_emit.push(ServerEvent::DraftUpdated {
                            session_id: sess.meta.id.clone(),
                            text: sess.draft_text.clone(),
                            rev,
                            source_client_id,
                        });
                        if prev_preview != next_preview {
                            to_emit.push(ServerEvent::SessionsChanged);
                        }
                    }
                }
                for ev in to_emit {
                    self.emit(ev);
                }
                Ok(None)
            }
            ClientCommand::RegisterPeer {
                id,
                endpoint,
                capabilities,
                labels,
                taints,
                cost_tier,
            } => {
                let mesh = self.lock_inner().hive_mesh.clone();
                let Some(mesh) = mesh else {
                    return Err("embedded Hive router is not enabled on this host".into());
                };
                if id.trim().is_empty() {
                    return Err("peer `id` cannot be empty".into());
                }
                mesh.register_local_peer(anix_hive::PeerCard {
                    id,
                    endpoint: anix_hive::Endpoint::from(endpoint),
                    capabilities,
                    labels,
                    taints,
                    is_relay: false,
                    cost_tier: cost_tier.unwrap_or(0),
                    max_concurrency: 4,
                    timeout_ms: 60_000,
                    enabled: true,
                });
                Ok(None)
            }
            ClientCommand::UnregisterPeer { id } => {
                let mesh = self.lock_inner().hive_mesh.clone();
                if let Some(mesh) = mesh {
                    mesh.unregister_local_peer(id);
                }
                Ok(None)
            }
        }
    }
}

fn spawn_tagged_worker(
    spec: WorkerSpec,
    session_id: &str,
    pump_tx: mpsc::Sender<PumpEvent>,
    spawn_tx: &mpsc::Sender<SpawnWorkerRequest>,
    acp_mux_pool: &Arc<anix_acp::mux::AcpMuxPool>,
) -> io::Result<WorkerHandle> {
    let (w_tx, w_rx) = mpsc::channel::<WorkerMessage>();
    let (reply_tx, reply_rx) = mpsc::sync_channel::<io::Result<WorkerHandle>>(1);
    spawn_tx
        .send(SpawnWorkerRequest {
            spec,
            acp_mux_pool: Arc::clone(acp_mux_pool),
            w_tx,
            reply: reply_tx,
        })
        .map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "worker spawner thread stopped"))?;
    let handle = reply_rx.recv().map_err(|_| {
        io::Error::new(
            io::ErrorKind::BrokenPipe,
            "worker spawner thread exited before replying",
        )
    })??;
    let sid = session_id.to_owned();
    let _ = thread::Builder::new()
        .name(format!("anix-web-relay-{sid}"))
        .spawn(move || {
            while let Ok(msg) = w_rx.recv() {
                if pump_tx
                    .send(PumpEvent::Worker {
                        session_id: sid.clone(),
                        msg: Box::new(msg),
                    })
                    .is_err()
                {
                    break;
                }
            }
        });
    Ok(handle)
}

fn ensure_main_worker_ready_locked(guard: &mut EngineInner, session_id: &str) -> io::Result<()> {
    if !guard.host.session(session_id).unwrap().persisted {
        let (dir, meta) = {
            let s = guard.host.session(session_id).unwrap();
            (s.session_dir.clone(), s.meta.clone())
        };
        guard.host.store.materialize_session(&dir, &meta)?;
        guard.host.session_mut(session_id).unwrap().mark_persisted();
    }
    let (needs_spawn, needs_pool_respawn) = {
        let sess = guard.host.session(session_id).unwrap();
        match sess.workers.get("main") {
            None => (true, false),
            Some(st) if !st.handle.alive => (true, false),
            Some(st) => {
                let switch = !st.handle.busy
                    && !st.awaiting_user_cycle
                    && !st.active_cycle_running
                    && !st.compacting
                    && workbench_proto::acp_mode_requires_pool_switch(
                        sess.meta.acp_profile.as_deref(),
                        st.handle.spec.acp_mode.as_deref(),
                        sess.meta.acp_mode.as_deref(),
                    );
                (false, switch)
            }
        }
    };
    if needs_spawn {
        spawn_main_worker_locked(guard, session_id)?;
    } else if needs_pool_respawn {
        respawn_worker_locked(guard, session_id, "main", None, None, None, None, None)?;
    }
    Ok(())
}

fn coalesce_push_patch(buf: &mut Vec<TimelinePatch>, patch: TimelinePatch) {
    if let TimelinePatch::AppendDelta {
        seq,
        id,
        field,
        delta,
    } = patch
    {
        if let Some(TimelinePatch::AppendDelta {
            seq: prev_seq,
            id: prev_id,
            field: prev_field,
            delta: prev_delta,
        }) = buf.last_mut()
            && *prev_id == id
            && *prev_field == field
        {
            *prev_seq = seq;
            prev_delta.push_str(&delta);
            return;
        }
        buf.push(TimelinePatch::AppendDelta {
            seq,
            id,
            field,
            delta,
        });
    } else {
        buf.push(patch);
    }
}

fn event_matches_session(ev: &ServerEvent, session_id: &str) -> bool {
    match ev {
        ServerEvent::Snapshot { snapshot } => snapshot.session_id == session_id,
        ServerEvent::TimelinePatches {
            session_id: sid, ..
        }
        | ServerEvent::WorkersUpdated {
            session_id: sid, ..
        }
        | ServerEvent::DraftUpdated {
            session_id: sid, ..
        }
        | ServerEvent::ApprovalRequested {
            session_id: sid, ..
        }
        | ServerEvent::ApprovalResolved {
            session_id: sid, ..
        }
        | ServerEvent::ElicitationRequested {
            session_id: sid, ..
        }
        | ServerEvent::ElicitationResolved {
            session_id: sid, ..
        } => sid == session_id,
        ServerEvent::SessionsChanged | ServerEvent::HostChanged => true,
        ServerEvent::Error {
            session_id: sid, ..
        } => sid.as_deref().is_none_or(|s| s == session_id),
    }
}

fn spawn_main_worker_locked(guard: &mut EngineInner, session_id: &str) -> io::Result<()> {
    if let Some(mut old) = guard
        .host
        .session_mut(session_id)
        .unwrap()
        .workers
        .remove("main")
    {
        old.handle
            .stop(workbench_core::platform::StopSignal::Terminate);
    }
    {
        let sess = guard.host.session_mut(session_id).unwrap();
        let safe_leaf = resolve_resumable_leaf(&sess.meta.active_wal, sess.meta.active_leaf);
        if safe_leaf != sess.meta.active_leaf {
            sess.meta.active_leaf = safe_leaf;
            sess.persist_meta_if_materialized();
        }
    }
    let (agent_path, active_wal, inbox_dir, active_leaf, meta_model, meta_provider, effort) = {
        let sess = guard.host.session(session_id).unwrap();
        let eff_model = sess.meta.model.as_deref().unwrap_or(&sess.draft_model);
        let eff_provider = sess.meta.provider.as_deref().or_else(|| {
            let p = sess.draft_provider.trim();
            (!p.is_empty() && p != "-").then_some(p)
        });
        let effort = sess.meta.reasoning_effort.clone().or_else(|| {
            guard
                .host
                .agent_state
                .effort_for_provider_model(eff_provider, eff_model)
                .map(ToOwned::to_owned)
        });
        (
            sess.meta.agent_path.clone(),
            sess.meta.active_wal.clone(),
            sess.main_inbox_dir(),
            sess.meta.active_leaf,
            sess.meta.model.clone(),
            sess.meta.provider.clone(),
            effort,
        )
    };
    let spec = guard.host.build_worker_spec_for_session(
        session_id,
        "main".into(),
        agent_path,
        active_wal,
        inbox_dir,
        active_leaf,
        meta_model,
        meta_provider,
        effort,
        None,
        0,
    );
    let handle = spawn_tagged_worker(
        spec,
        session_id,
        guard.pump_tx.clone(),
        &guard.spawn_tx,
        &guard.acp_mux_pool,
    )?;
    let home_dir = guard.host.store.home_dir.clone();
    let fresh_acp_tel = guard.host.session(session_id).and_then(|sess| {
        let prof = sess.meta.acp_profile.as_deref()?;
        // Avoid re-scanning large transcripts when the session already holds a seeded baseline
        // (e.g. eager spawn right after `select_session`/`create_session`).
        if sess.seeded_acp_usage.is_some() {
            return None;
        }
        Some(inspect_acp_session_telemetry(
            &home_dir,
            Some(&sess.session_dir),
            prof,
            sess.meta.acp_session_id.as_deref(),
        ))
    });
    let sess = guard.host.session_mut(session_id).unwrap();
    sess.workers
        .insert("main".into(), WorkerRuntime::new(handle));
    if let Some(tel) = fresh_acp_tel {
        let fallback_ctx = sess
            .meta
            .last_context_tokens
            .zip(sess.meta.last_context_max_tokens)
            .filter(|(_, max)| *max > 0)
            .map(|(tokens, max_tokens)| ContextWatermark { tokens, max_tokens });
        sess.seed_acp_telemetry(tel.usage, tel.turn_count, tel.context.or(fallback_ctx));
    } else if sess.seeded_acp_usage.is_some()
        || sess.seeded_acp_turns > 0
        || sess.seeded_acp_context.is_some()
    {
        let u = sess.seeded_acp_usage;
        let t = sess.seeded_acp_turns as usize;
        let c = sess.seeded_acp_context;
        sess.seed_acp_telemetry(u, t, c);
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn respawn_worker_locked(
    guard: &mut EngineInner,
    session_id: &str,
    worker_id: &str,
    new_wal: Option<PathBuf>,
    new_leaf: Option<Option<u64>>,
    new_provider: Option<Option<String>>,
    new_model: Option<Option<String>>,
    new_effort: Option<Option<String>>,
) -> io::Result<()> {
    let keep_plan = new_wal.is_none() && new_leaf.is_none();
    let Some(mut old) = guard
        .host
        .session_mut(session_id)
        .unwrap()
        .workers
        .remove(worker_id)
    else {
        if worker_id == "main" {
            let sess = guard.host.session_mut(session_id).unwrap();
            if let Some(w) = new_wal {
                sess.meta.active_wal = w;
            }
            if let Some(l) = new_leaf {
                sess.meta.active_leaf = l;
            }
            if let Some(p) = new_provider {
                sess.meta.provider = p;
            }
            if let Some(m) = new_model {
                sess.meta.model = m;
            }
            if let Some(e) = new_effort {
                sess.meta.reasoning_effort = e;
            }
            sess.meta.updated_at = now_rfc3339();
            sess.persist_meta_if_materialized();
            guard.host.refresh_session_draft_defaults(session_id);
        }
        return Ok(());
    };
    let (prev_plan, prev_plan_untouched_cycles) = if keep_plan {
        (
            std::mem::take(&mut old.plan_steps),
            old.plan_untouched_cycles,
        )
    } else {
        (Vec::new(), 0)
    };
    let prev_turn_log = if keep_plan {
        std::mem::take(&mut old.turn_usage_log)
    } else {
        Vec::new()
    };
    let prev_context = if keep_plan { old.handle.context } else { None };
    let prev_usage = if keep_plan {
        Some(old.handle.session_usage)
    } else {
        None
    };
    let prev_cost_usd = if keep_plan {
        old.handle.session_cost_usd
    } else {
        None
    };
    let prev_turns = if keep_plan { old.total_turns } else { 0 };
    let (mut held_envelopes, held_queued, held_in_flight_steers) = if keep_plan {
        let mut envs = std::mem::take(&mut old.held_maildir_envelopes);
        envs.extend(old.handle.stash_queued_inbox_prompts());
        (
            envs,
            std::mem::take(&mut old.queued_prompts),
            std::mem::take(&mut old.in_flight_steers),
        )
    } else {
        (Vec::new(), Vec::new(), Vec::new())
    };
    old.handle
        .stop(workbench_core::platform::StopSignal::Terminate);
    if worker_id == "main"
        && old.handle.spec.acp_mux_sock.is_some()
        && let Some(ref sid) = guard
            .host
            .session(session_id)
            .and_then(|s| s.meta.acp_session_id.clone())
    {
        guard.acp_mux_pool.release_session(sid);
    }

    let mut spec = old.handle.spec.clone();
    // Refresh from latest session metadata before applying overrides so respawn never rolls back
    // `active_leaf`, `model`, `provider`, `reasoning_effort`, `session_id`, `is_delegated`, or `max_turns`.
    if worker_id == "main"
        && let Some(sess) = guard.host.session(session_id)
    {
        spec.session_id = sess.meta.id.clone();
        spec.wal_path = sess.meta.active_wal.clone();
        spec.leaf = sess.meta.active_leaf;
        if sess.meta.provider.is_some() {
            spec.provider = sess.meta.provider.clone();
        }
        if sess.meta.model.is_some() {
            spec.model = sess.meta.model.clone();
        }
        spec.reasoning_effort = sess.meta.reasoning_effort.clone();
        spec.is_delegated =
            sess.meta.parent_session_id.is_some() || sess.meta.delegated_by.is_some();
        spec.max_turns = guard.host.agent_config.max_turns;
    }
    if let Some(w) = new_wal {
        spec.wal_path = w;
    }
    if let Some(l) = new_leaf {
        spec.leaf = l;
    }
    if let Some(p) = new_provider {
        spec.provider = p;
    }
    if let Some(m) = new_model {
        spec.model = m;
    }
    if let Some(e) = new_effort {
        spec.reasoning_effort = e;
    }
    spec.leaf = resolve_resumable_leaf(&spec.wal_path, spec.leaf);

    {
        let sess = guard.host.session(session_id).unwrap();
        let eff_model = spec.model.as_deref().unwrap_or(&sess.draft_model);
        let eff_provider = spec.provider.as_deref().or_else(|| {
            let p = sess.draft_provider.trim();
            (!p.is_empty() && p != "-").then_some(p)
        });
        let eff_dialect = guard.host.dialect_for_provider(eff_provider);
        spec.max_tokens = resolve_context_window(
            &guard.host.models_file,
            &guard.host.models_cache,
            eff_provider,
            eff_model,
        )
        .map(|w| w.tokens);
        spec.effort_params = Some(
            guard
                .host
                .models_file
                .resolve_effort_profile(eff_provider, eff_dialect, eff_model)
                .resolve_params(spec.reasoning_effort.as_deref()),
        );
    }

    if worker_id == "main" {
        let acp_bin = guard.host.acp_bin.clone();
        let sess = guard.host.session_mut(session_id).unwrap();
        spec.acp_profile = sess.meta.acp_profile.clone();
        spec.acp_bin = acp_bin;
        spec.acp_mux_sock = None;
        spec.acp_resume_session = sess.meta.acp_session_id.clone();
        spec.acp_log_path = sess
            .meta
            .acp_profile
            .as_ref()
            .map(|_| sess.session_dir.join("acp-bridge.jsonl"));
        spec.acp_mode = sess.meta.acp_profile.as_ref().map(|_| {
            sess.meta
                .acp_mode
                .clone()
                .unwrap_or_else(|| acp_mode_for_policy(sess.approvals.policy).to_owned())
        });
        if sess.meta.cwd.is_dir() {
            spec.cwd = sess.meta.cwd.clone();
        }
        sess.meta.active_wal = spec.wal_path.clone();
        sess.meta.active_leaf = spec.leaf;
        sess.meta.provider = spec.provider.clone();
        sess.meta.model = spec.model.clone();
        sess.meta.reasoning_effort = spec.reasoning_effort.clone();
        sess.meta.updated_at = now_rfc3339();
        sess.persist_meta_if_materialized();
        guard.host.refresh_session_draft_defaults(session_id);
    }

    let handle = spawn_tagged_worker(
        spec,
        session_id,
        guard.pump_tx.clone(),
        &guard.spawn_tx,
        &guard.acp_mux_pool,
    )?;
    let mut runtime = WorkerRuntime::new(handle);
    runtime.plan_steps = prev_plan;
    runtime.plan_untouched_cycles = prev_plan_untouched_cycles;
    if !prev_turn_log.is_empty() {
        runtime.turn_usage_log = prev_turn_log;
    }
    if let Some(ctx) = prev_context {
        runtime.handle.context = Some(ctx);
    }
    if let Some(u) = prev_usage {
        runtime.handle.session_usage = u;
    }
    if prev_cost_usd.is_some() {
        runtime.handle.session_cost_usd = prev_cost_usd;
    }
    if prev_turns > 0 {
        runtime.total_turns = prev_turns;
    }
    if !held_envelopes.is_empty() {
        runtime.queued_prompts = held_queued;
        runtime.in_flight_steers = held_in_flight_steers;
        runtime.awaiting_user_cycle = true;
        if runtime.busy_since.is_none() {
            runtime.busy_since = Some(Instant::now());
        }
        for (_, raw) in held_envelopes.drain(..) {
            let _ = runtime.handle.redeliver_raw_maildir(&raw);
        }
    }
    guard
        .host
        .session_mut(session_id)
        .unwrap()
        .workers
        .insert(worker_id.to_owned(), runtime);
    Ok(())
}

fn policy_permissiveness(p: ApprovalPolicy) -> u8 {
    match p {
        ApprovalPolicy::Plan => 0,
        ApprovalPolicy::Ask => 1,
        ApprovalPolicy::Auto => 2,
    }
}

fn is_valid_acp_mode_request(wire_mode: &str, options: &[workbench_proto::ModeOptionInfo]) -> bool {
    let trimmed = wire_mode.trim();
    if trimmed.is_empty() {
        return false;
    }
    if options
        .iter()
        .any(|opt| opt.id.eq_ignore_ascii_case(trimmed))
    {
        return true;
    }
    // Logical policies (`plan`/`ask`/`auto`) map to backend-specific mode IDs inside `anix-acp`.
    let target_policy = workbench_proto::policy_for_acp_mode(trimmed);
    matches!(
        trimmed.to_ascii_lowercase().as_str(),
        "plan" | "ask" | "auto"
    ) && options
        .iter()
        .any(|opt| workbench_proto::policy_for_acp_mode(&opt.id) == target_policy)
}

use hydration::{
    collect_git_diff, filter_hot_sessions, fuzzy_file_score, seed_acp_capabilities_from_cache,
};
#[cfg(test)]
use hydration::is_cold_subagent_item;

fn truncate_line(s: &str, max_chars: usize) -> String {
    let single = s
        .lines()
        .find(|l| !l.trim().is_empty())
        .unwrap_or("")
        .trim();
    let mut out = String::new();
    for (i, ch) in single.chars().enumerate() {
        if i >= max_chars {
            out.push('…');
            break;
        }
        out.push(ch);
    }
    out
}

fn detect_hostname() -> String {
    workbench_core::platform::detect_hostname()
}

fn scan_workspace_files(cwd: &Path) -> Vec<String> {
    workbench_proto::scan_workspace_files(cwd)
}

#[cfg(test)]
mod journal_writer_tests {
    use super::*;

    #[test]
    fn journal_writer_reopens_after_external_atomic_rename() {
        let dir = std::env::temp_dir().join(format!(
            "anix-journal-inode-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("timeline.jsonl");

        let (tx, rx) = mpsc::channel::<JournalWriteOp>();
        let writer = thread::spawn(move || run_journal_writer_loop(rx));

        // First append opens and caches inode A.
        tx.send(JournalWriteOp::Append {
            path: path.clone(),
            line: "{\"op\":\"append\",\"seq\":1}\n".to_owned(),
        })
        .unwrap();
        // Wait briefly for the writer thread to materialize inode A.
        for _ in 0..50 {
            if std::fs::read_to_string(&path)
                .map(|s| s.contains("\"seq\":1"))
                .unwrap_or(false)
            {
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }

        // Simulate synchronous compaction during `hydrate_from_journal` atomically replacing
        // `timeline.jsonl` with a brand-new inode B behind the writer thread's back.
        let tmp = path.with_extension("jsonl.tmp");
        std::fs::write(&tmp, "{\"op\":\"reset\",\"seq\":10,\"items\":[]}\n").unwrap();
        std::fs::rename(&tmp, &path).unwrap();

        // Subsequent append MUST detect the inode change, reopen inode B, and persist there
        // instead of writing silently into unlinked inode A.
        tx.send(JournalWriteOp::Append {
            path: path.clone(),
            line: "{\"op\":\"append\",\"seq\":11}\n".to_owned(),
        })
        .unwrap();
        drop(tx);
        writer.join().unwrap();

        let final_contents = std::fs::read_to_string(&path).unwrap();
        assert!(
            final_contents.contains("\"seq\":10"),
            "compacted reset must stay on disk: {final_contents}"
        );
        assert!(
            final_contents.contains("\"seq\":11"),
            "append after external rename must land in the new inode, not the unlinked FD: {final_contents}"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[path = "engine/bot_pure.rs"]
mod bot_pure;
#[path = "engine/delegation.rs"]
mod delegation;
pub use delegation::{IdempotentMessageBegin, SessionDeliveryProbe};
mod hydration;
#[path = "engine/prompt.rs"]
mod prompt;

pub use prompt::{PromptSubmission, PromptSubmitOutcome};

#[cfg(test)]
#[path = "engine_tests.rs"]
mod engine_tests;
