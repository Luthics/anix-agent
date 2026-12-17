//! Human attention & reading-time telemetry ledger for `anix-web` (desktop & mobile/PWA).
//!
//! Stores collapsed, closed focus spans in monthly append-only JSONL files under
//! `<data_dir>/attention/YYYY-MM.jsonl` without polluting session WALs.
//!
//! Key invariants:
//! - **Zero ghost reading**: In-memory open spans automatically close at `last_ts` after
//!   [`PULSE_GAP_SECS`] of silence even if a mobile browser is suspended or force-killed.
//! - **Crash-safe checkpointing**: Long uninterrupted reading sessions periodically flush
//!   chunks every [`CHECKPOINT_SECS`] seconds and are seamlessly coalesced on read.
//! - **1.0x human attention ceiling**: Simultaneous spans across multiple tabs or devices
//!   (e.g., laptop + phone) are deduplicated via Last-Active-Wins timeline splitting so
//!   total human attention never exceeds wall-clock time.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use serde::{Deserialize, Serialize};
use workbench_proto::time::{civil_from_days, now_rfc3339, now_unix_secs};
use workbench_proto::truncate_single_line;

/// Maximum silence between consecutive heartbeats before an open span is closed at `last_ts`.
/// Frontend heartbeats arrive every ~20s and go idle after ~75s of no interaction.
pub const PULSE_GAP_SECS: i64 = 95;

/// Flush long continuous reading spans every 5 minutes so daemon restarts never lose hours.
pub const CHECKPOINT_SECS: i64 = 300;

/// Minimum span duration (seconds) persisted to disk to filter accidental 1–2s misclicks.
pub const MIN_SPAN_SECS: i64 = 3;

/// Hard upper bound for a single client-submitted offline span (4 hours).
pub const MAX_SUBMITTED_SPAN_SECS: i64 = 4 * 3600;

/// Hard cap on simultaneously tracked live `client_id` entries in RAM.
const MAX_OPEN_CLIENTS: usize = 128;

/// Maximum spans accepted in a single offline catch-up batch.
const MAX_INGEST_BATCH: usize = 200;

/// Default maximum deduplicated spans returned in one HTTP report payload (`limit=0` returns all).
pub const DEFAULT_REPORT_SPANS: usize = 10_000;

/// Adjacent same-session spans separated by `<= 60s` merge into one logical focus block.
const FOCUS_BLOCK_MERGE_GAP_SECS: i64 = 60;

/// Switching to a different session within 30 minutes counts as a context switch.
const CONTEXT_SWITCH_WINDOW_SECS: i64 = 1_800;

/// Physical client form factor.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AttentionDevice {
    #[default]
    Desktop,
    Mobile,
}

/// What the user is doing while focused on the page.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AttentionKind {
    /// Reading conversation output, code blocks, or diffs without active typing.
    #[default]
    Reading,
    /// Actively typing or editing in the prompt composer.
    Composing,
    /// Reviewing a pending approval or interactive elicitation card.
    Reviewing,
    /// Viewing non-chat pages (Hive topology, Usage dashboard, IoT console).
    Browsing,
}

impl AttentionKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Reading => "reading",
            Self::Composing => "composing",
            Self::Reviewing => "reviewing",
            Self::Browsing => "browsing",
        }
    }
}

/// Real-time focus heartbeat sent by `anix-web` (or future external plugins).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttentionPulse {
    /// Client-side Unix timestamp in seconds (`<= 0` falls back to server clock).
    #[serde(default)]
    pub ts: i64,
    /// Producer identifier (`"webui"`, or future `"plugin:*"`).
    #[serde(default = "default_source")]
    pub source: String,
    /// Stable per-browser/PWA instance ID for coalescing open spans.
    pub client_id: String,
    #[serde(default)]
    pub device: AttentionDevice,
    #[serde(default)]
    pub kind: AttentionKind,
    /// Top-level WebUI view (`"chat"`, `"hive"`, `"usage"`, `"iot"`).
    #[serde(default = "default_view")]
    pub view: String,
    /// Remote Hive node ID when inspecting another host (`None` = local host).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub node_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backend: Option<String>,
    /// `true` = user is actively focused; `false` = immediately close the open span.
    #[serde(default = "default_true")]
    pub active: bool,
}

/// Closed attention interval persisted as one JSONL row in `attention/YYYY-MM.jsonl`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttentionSpan {
    pub start: i64,
    pub end: i64,
    /// Original activation timestamp (Unix seconds) preserved across 5-minute checkpoint splits
    /// so long-open clients never outrank a genuinely newer device interaction during deduplication.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub activated_at: Option<i64>,
    #[serde(default = "default_source")]
    pub source: String,
    #[serde(default)]
    pub client_id: String,
    #[serde(default)]
    pub device: AttentionDevice,
    #[serde(default)]
    pub kind: AttentionKind,
    #[serde(default = "default_view")]
    pub view: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub node_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backend: Option<String>,
}

impl AttentionSpan {
    pub fn duration_secs(&self) -> u64 {
        self.end.saturating_sub(self.start).max(0) as u64
    }

    pub fn effective_activated_at(&self) -> i64 {
        self.activated_at.unwrap_or(self.start)
    }

    fn same_context(&self, other: &Self) -> bool {
        self.source == other.source
            && self.client_id == other.client_id
            && self.device == other.device
            && self.kind == other.kind
            && self.view == other.view
            && self.node_id == other.node_id
            && self.session_id == other.session_id
            && self.backend == other.backend
    }
}

/// Request payload accepted by `POST /api/attention/pulse`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AttentionIngestRequest {
    #[serde(default)]
    pub pulse: Option<AttentionPulse>,
    /// Optional closed spans buffered offline on mobile/weak networks.
    #[serde(default)]
    pub spans: Vec<AttentionSpan>,
}

/// Result returned by `POST /api/attention/pulse`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttentionIngestResult {
    pub ok: bool,
    pub accepted_pulse: bool,
    pub persisted_spans: usize,
    pub open_clients: usize,
}

/// Per-session attention consumption leaderboard row.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttentionSessionRank {
    pub session_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub node_id: Option<String>,
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backend: Option<String>,
    pub total_secs: u64,
    pub reading_secs: u64,
    pub composing_secs: u64,
    pub reviewing_secs: u64,
    pub desktop_secs: u64,
    pub mobile_secs: u64,
    pub visits: u64,
    pub first_seen: i64,
    pub last_seen: i64,
}

/// Response returned by `GET /api/attention/spans`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AttentionReport {
    pub node_id: String,
    pub generated_at: String,
    pub from_unix: i64,
    pub to_unix: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub range_days: Option<u32>,
    /// Deduplicated net human attention seconds (never exceeds wall-clock time).
    pub total_secs: u64,
    /// Sum of raw spans prior to cross-client overlap deduplication.
    pub raw_secs: u64,
    pub desktop_secs: u64,
    pub mobile_secs: u64,
    pub by_kind: BTreeMap<String, u64>,
    pub context_switches: u64,
    pub avg_focus_secs: u64,
    pub longest_focus_secs: u64,
    pub active_sessions: u64,
    pub top_sessions: Vec<AttentionSessionRank>,
    /// Total deduplicated spans in `[from_unix, to_unix]` prior to any `limit` truncation.
    #[serde(default)]
    pub total_spans: usize,
    /// `true` when `spans` was truncated to the requested `limit`.
    #[serde(default)]
    pub truncated: bool,
    /// Deduplicated, coalesced attention spans sorted ascending by `start` (UTC Unix seconds).
    pub spans: Vec<AttentionSpan>,
}

#[derive(Debug, Clone)]
struct OpenSpan {
    start: i64,
    last_ts: i64,
    activated_at: i64,
    source: String,
    client_id: String,
    device: AttentionDevice,
    kind: AttentionKind,
    view: String,
    node_id: Option<String>,
    session_id: Option<String>,
    session_title: Option<String>,
    cwd: Option<String>,
    backend: Option<String>,
}

impl OpenSpan {
    fn from_pulse(p: &AttentionPulse, ts: i64) -> Self {
        Self::from_pulse_with_origin(p, ts, ts)
    }

    fn from_pulse_with_origin(p: &AttentionPulse, ts: i64, activated_at: i64) -> Self {
        Self {
            start: ts,
            last_ts: ts,
            activated_at,
            source: p.source.clone(),
            client_id: p.client_id.clone(),
            device: p.device,
            kind: p.kind,
            view: p.view.clone(),
            node_id: p.node_id.clone(),
            session_id: p.session_id.clone(),
            session_title: p.session_title.clone(),
            cwd: p.cwd.clone(),
            backend: p.backend.clone(),
        }
    }

    fn matches_pulse(&self, p: &AttentionPulse) -> bool {
        self.source == p.source
            && self.device == p.device
            && self.kind == p.kind
            && self.view == p.view
            && self.node_id == p.node_id
            && self.session_id == p.session_id
            && self.backend == p.backend
    }

    fn into_span(self, end_ts: i64) -> Option<AttentionSpan> {
        let end = end_ts.max(self.last_ts);
        if end - self.start < MIN_SPAN_SECS {
            return None;
        }
        Some(AttentionSpan {
            start: self.start,
            end,
            activated_at: Some(self.activated_at),
            source: self.source,
            client_id: self.client_id,
            device: self.device,
            kind: self.kind,
            view: self.view,
            node_id: self.node_id,
            session_id: self.session_id,
            session_title: self.session_title,
            cwd: self.cwd,
            backend: self.backend,
        })
    }

    fn snapshot_span(&self) -> Option<AttentionSpan> {
        if self.last_ts - self.start < MIN_SPAN_SECS {
            return None;
        }
        Some(AttentionSpan {
            start: self.start,
            end: self.last_ts,
            activated_at: Some(self.activated_at),
            source: self.source.clone(),
            client_id: self.client_id.clone(),
            device: self.device,
            kind: self.kind,
            view: self.view.clone(),
            node_id: self.node_id.clone(),
            session_id: self.session_id.clone(),
            session_title: self.session_title.clone(),
            cwd: self.cwd.clone(),
            backend: self.backend.clone(),
        })
    }
}

#[derive(Debug, Default)]
struct TrackerState {
    open: HashMap<String, OpenSpan>,
}

/// Thread-safe attention span collector and monthly JSONL ledger.
#[derive(Debug)]
pub struct AttentionTracker {
    dir: PathBuf,
    state: Mutex<TrackerState>,
    io_lock: Mutex<()>,
}

impl AttentionTracker {
    pub fn new(dir: PathBuf) -> Self {
        Self {
            dir,
            state: Mutex::new(TrackerState::default()),
            io_lock: Mutex::new(()),
        }
    }

    pub fn ledger_dir(&self) -> &Path {
        &self.dir
    }

    /// Ingest a live pulse and/or offline-buffered closed spans using the current wall clock.
    pub fn ingest(&self, req: AttentionIngestRequest) -> AttentionIngestResult {
        self.ingest_at(req, now_unix_secs())
    }

    /// Deterministic ingest entry point for tests and controlled clocks.
    pub fn ingest_at(&self, req: AttentionIngestRequest, now: i64) -> AttentionIngestResult {
        let mut to_persist: Vec<AttentionSpan> = Vec::new();
        let mut accepted_pulse = false;

        // 1. Validate offline-buffered closed spans.
        for raw_span in req.spans.into_iter().take(MAX_INGEST_BATCH) {
            if let Some(clean) = sanitize_span(raw_span, now) {
                to_persist.push(clean);
            }
        }

        // 2. Process real-time pulse + sweep expired open clients.
        let open_clients = {
            let mut st = lock_or_recover(&self.state);
            drain_expired(&mut st.open, now, &mut to_persist);

            if let Some(raw_pulse) = req.pulse
                && let Some((pulse, ts)) = sanitize_pulse(raw_pulse, now)
            {
                accepted_pulse = true;
                apply_pulse(&mut st.open, pulse, ts, &mut to_persist);
            }
            st.open.len()
        };

        let persisted_spans = if to_persist.is_empty() {
            0
        } else {
            self.append_spans(&to_persist).unwrap_or(0)
        };

        AttentionIngestResult {
            ok: true,
            accepted_pulse,
            persisted_spans,
            open_clients,
        }
    }

    /// Flush all currently open spans to disk (called on graceful daemon shutdown).
    pub fn flush_all(&self) -> usize {
        self.flush_all_at(now_unix_secs())
    }

    pub fn flush_all_at(&self, _now: i64) -> usize {
        let mut to_persist = Vec::new();
        {
            let mut st = lock_or_recover(&self.state);
            for (_, open) in st.open.drain() {
                let end = open.last_ts;
                if let Some(span) = open.into_span(end) {
                    to_persist.push(span);
                }
            }
        }
        if to_persist.is_empty() {
            0
        } else {
            self.append_spans(&to_persist).unwrap_or(0)
        }
    }

    /// Query deduplicated attention spans & summary metrics over `[from_unix, to_unix]`.
    ///
    /// Pass `max_spans = Some(0)` for an untruncated read-only export.
    pub fn query_report(
        &self,
        node_id: &str,
        from_unix: Option<i64>,
        to_unix: Option<i64>,
        range_days: Option<u32>,
        max_spans: Option<usize>,
    ) -> AttentionReport {
        self.query_report_at(
            node_id,
            from_unix,
            to_unix,
            range_days,
            max_spans,
            now_unix_secs(),
        )
    }

    pub fn query_report_at(
        &self,
        node_id: &str,
        from_unix: Option<i64>,
        to_unix: Option<i64>,
        range_days: Option<u32>,
        max_spans: Option<usize>,
        now: i64,
    ) -> AttentionReport {
        // First sweep expired open spans to disk and snapshot live in-flight spans.
        let (expired, live_snapshots) = {
            let mut st = lock_or_recover(&self.state);
            let mut expired = Vec::new();
            drain_expired(&mut st.open, now, &mut expired);
            let live: Vec<AttentionSpan> = st
                .open
                .values()
                .filter_map(OpenSpan::snapshot_span)
                .collect();
            (expired, live)
        };
        if !expired.is_empty() {
            let _ = self.append_spans(&expired);
        }

        let to_ts = to_unix.unwrap_or(now).max(0);
        let from_ts = match (from_unix, range_days) {
            (Some(f), _) => f.max(0),
            (None, Some(days)) if days > 0 => to_ts.saturating_sub(i64::from(days) * 86_400),
            (None, _) => 0,
        };

        let mut raw_spans = self.read_spans_in_window(from_ts, to_ts);
        for live in live_snapshots {
            if let Some(clipped) = clip_span(live, from_ts, to_ts) {
                raw_spans.push(clipped);
            }
        }

        build_attention_report(node_id, from_ts, to_ts, range_days, max_spans, raw_spans)
    }

    /// Clear all in-memory open spans and remove persisted monthly JSONL files.
    pub fn clear_all(&self) -> io::Result<usize> {
        {
            let mut st = lock_or_recover(&self.state);
            st.open.clear();
        }
        let _io = lock_or_recover(&self.io_lock);
        if !self.dir.exists() {
            return Ok(0);
        }
        let mut removed = 0usize;
        for entry in fs::read_dir(&self.dir)?.flatten() {
            let p = entry.path();
            if p.is_file()
                && p.extension().and_then(|s| s.to_str()) == Some("jsonl")
                && fs::remove_file(&p).is_ok()
            {
                removed += 1;
            }
        }
        Ok(removed)
    }

    fn append_spans(&self, spans: &[AttentionSpan]) -> io::Result<usize> {
        let _io = lock_or_recover(&self.io_lock);
        ensure_dir_secure(&self.dir)?;

        // Group writes by UTC YYYY-MM shard to minimize open/close syscalls.
        let mut by_month: BTreeMap<String, Vec<&AttentionSpan>> = BTreeMap::new();
        for span in spans {
            let key = month_shard_name(span.start);
            by_month.entry(key).or_default().push(span);
        }

        let mut written = 0usize;
        for (shard, list) in by_month {
            let path = self.dir.join(format!("{shard}.jsonl"));
            let mut file = open_append_secure(&path)?;
            for span in list {
                if let Ok(line) = serde_json::to_string(span) {
                    writeln!(file, "{line}")?;
                    written += 1;
                }
            }
            file.flush()?;
        }
        Ok(written)
    }

    fn read_spans_in_window(&self, from_ts: i64, to_ts: i64) -> Vec<AttentionSpan> {
        let _io = lock_or_recover(&self.io_lock);
        let Ok(rd) = fs::read_dir(&self.dir) else {
            return Vec::new();
        };
        let min_shard = (from_ts > 0).then(|| month_shard_name(from_ts.saturating_sub(86_400)));
        let max_shard = (to_ts > 0).then(|| month_shard_name(to_ts.saturating_add(86_400)));

        let mut shard_paths: Vec<(String, PathBuf)> = rd
            .flatten()
            .filter_map(|e| {
                let p = e.path();
                if !p.is_file() {
                    return None;
                }
                let name = p.file_name()?.to_str()?;
                let stem = name.strip_suffix(".jsonl")?;
                if !is_month_shard_stem(stem) {
                    return None;
                }
                if let Some(ref lo) = min_shard
                    && stem < lo.as_str()
                {
                    return None;
                }
                if let Some(ref hi) = max_shard
                    && stem > hi.as_str()
                {
                    return None;
                }
                Some((stem.to_owned(), p))
            })
            .collect();
        shard_paths.sort_by(|a, b| a.0.cmp(&b.0));

        let mut out = Vec::new();
        for (_, path) in shard_paths {
            let Ok(file) = File::open(&path) else {
                continue;
            };
            for line in BufReader::new(file).lines().map_while(Result::ok) {
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }
                let Ok(span) = serde_json::from_str::<AttentionSpan>(trimmed) else {
                    continue;
                };
                if let Some(clipped) = clip_span(span, from_ts, to_ts) {
                    out.push(clipped);
                }
            }
        }
        out
    }
}

fn default_source() -> String {
    "webui".to_owned()
}

fn default_view() -> String {
    "chat".to_owned()
}

const fn default_true() -> bool {
    true
}

fn lock_or_recover<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    match m.lock() {
        Ok(g) => g,
        Err(poisoned) => poisoned.into_inner(),
    }
}

fn clean_opt_str(raw: Option<String>, max_chars: usize) -> Option<String> {
    raw.and_then(|s| {
        let cleaned = truncate_single_line(&s, max_chars);
        (!cleaned.is_empty()).then_some(cleaned)
    })
}

fn clean_required_str(raw: &str, fallback: &str, max_chars: usize) -> String {
    let cleaned = truncate_single_line(raw, max_chars);
    if cleaned.is_empty() {
        fallback.to_owned()
    } else {
        cleaned
    }
}

fn sanitize_pulse(mut p: AttentionPulse, now: i64) -> Option<(AttentionPulse, i64)> {
    let client_id = truncate_single_line(&p.client_id, 64);
    if client_id.is_empty() {
        return None;
    }
    let ts = if p.ts <= 0 {
        now
    } else {
        // Clamp client clock skew so faulty device clocks cannot corrupt timelines.
        p.ts.clamp(now.saturating_sub(300), now.saturating_add(60))
    };
    p.ts = ts;
    p.client_id = client_id;
    p.source = clean_required_str(&p.source, "webui", 40);
    p.view = clean_required_str(&p.view, "chat", 24);
    p.node_id = clean_opt_str(p.node_id, 64);
    p.session_id = clean_opt_str(p.session_id, 128);
    p.session_title = clean_opt_str(p.session_title, 120);
    p.cwd = clean_opt_str(p.cwd, 256);
    p.backend = clean_opt_str(p.backend, 32);
    Some((p, ts))
}

fn sanitize_span(mut s: AttentionSpan, now: i64) -> Option<AttentionSpan> {
    if s.start <= 0 || s.end <= s.start {
        return None;
    }
    let dur = s.end - s.start;
    if !(MIN_SPAN_SECS..=MAX_SUBMITTED_SPAN_SECS).contains(&dur) {
        return None;
    }
    // Reject far-future spans (> 5 min ahead) or pre-2020 bogus epochs.
    if s.end > now.saturating_add(300) || s.start < 1_577_836_800 {
        return None;
    }
    if let Some(act) = s.activated_at {
        if act <= 0 || act > s.start {
            s.activated_at = Some(s.start);
        }
    }
    s.source = clean_required_str(&s.source, "webui", 40);
    s.client_id = clean_required_str(&s.client_id, "offline", 64);
    s.view = clean_required_str(&s.view, "chat", 24);
    s.node_id = clean_opt_str(s.node_id, 64);
    s.session_id = clean_opt_str(s.session_id, 128);
    s.session_title = clean_opt_str(s.session_title, 120);
    s.cwd = clean_opt_str(s.cwd, 256);
    s.backend = clean_opt_str(s.backend, 32);
    Some(s)
}

fn drain_expired(open: &mut HashMap<String, OpenSpan>, now: i64, out: &mut Vec<AttentionSpan>) {
    let expired_keys: Vec<String> = open
        .iter()
        .filter(|(_, v)| now - v.last_ts > PULSE_GAP_SECS)
        .map(|(k, _)| k.clone())
        .collect();
    for k in expired_keys {
        if let Some(span_state) = open.remove(&k) {
            let end = span_state.last_ts;
            if let Some(span) = span_state.into_span(end) {
                out.push(span);
            }
        }
    }
}

fn apply_pulse(
    open: &mut HashMap<String, OpenSpan>,
    pulse: AttentionPulse,
    ts: i64,
    out: &mut Vec<AttentionSpan>,
) {
    if let Some(mut existing) = open.remove(&pulse.client_id) {
        let gap = ts - existing.last_ts;
        if gap > PULSE_GAP_SECS {
            let prev_end = existing.last_ts;
            if let Some(span) = existing.into_span(prev_end) {
                out.push(span);
            }
            if pulse.active {
                insert_open_bounded(open, OpenSpan::from_pulse(&pulse, ts), out);
            }
            return;
        }

        if existing.matches_pulse(&pulse) {
            if pulse.session_title.is_some() {
                existing.session_title = pulse.session_title.clone();
            }
            if pulse.cwd.is_some() {
                existing.cwd = pulse.cwd.clone();
            }
            if ts > existing.last_ts {
                existing.last_ts = ts;
            }
            if !pulse.active {
                let end = existing.last_ts;
                if let Some(span) = existing.into_span(end) {
                    out.push(span);
                }
                return;
            }
            // Periodic crash-safe checkpoint for long uninterrupted reading sessions.
            // Preserve the original `activated_at` so a background checkpoint never outranks
            // a newer real interaction on another device during overlap deduplication.
            if existing.last_ts - existing.start >= CHECKPOINT_SECS {
                let split_at = existing.last_ts;
                let origin_ts = existing.activated_at;
                let next_open = OpenSpan::from_pulse_with_origin(&pulse, split_at, origin_ts);
                if let Some(span) = existing.into_span(split_at) {
                    out.push(span);
                }
                insert_open_bounded(open, next_open, out);
            } else {
                open.insert(existing.client_id.clone(), existing);
            }
            return;
        }

        // Context changed (e.g. switched session or transitioned reading <-> composing).
        // Close the previous span seamlessly at `ts` if within gap.
        let close_ts = ts.max(existing.last_ts);
        if let Some(span) = existing.into_span(close_ts) {
            out.push(span);
        }
        if pulse.active {
            insert_open_bounded(open, OpenSpan::from_pulse(&pulse, close_ts), out);
        }
    } else if pulse.active {
        insert_open_bounded(open, OpenSpan::from_pulse(&pulse, ts), out);
    }
}

fn insert_open_bounded(
    open: &mut HashMap<String, OpenSpan>,
    entry: OpenSpan,
    out: &mut Vec<AttentionSpan>,
) {
    if open.len() >= MAX_OPEN_CLIENTS && !open.contains_key(&entry.client_id) {
        // Evict the stalest open client to keep memory strictly bounded.
        if let Some(oldest_key) = open
            .iter()
            .min_by_key(|(_, v)| v.last_ts)
            .map(|(k, _)| k.clone())
            && let Some(evicted) = open.remove(&oldest_key)
        {
            let end = evicted.last_ts;
            if let Some(span) = evicted.into_span(end) {
                out.push(span);
            }
        }
    }
    open.insert(entry.client_id.clone(), entry);
}

fn clip_span(mut span: AttentionSpan, from_ts: i64, to_ts: i64) -> Option<AttentionSpan> {
    if span.end <= span.start {
        return None;
    }
    if from_ts > 0 && span.end <= from_ts {
        return None;
    }
    if to_ts > 0 && span.start >= to_ts {
        return None;
    }
    if from_ts > 0 && span.start < from_ts {
        span.start = from_ts;
    }
    if to_ts > 0 && span.end > to_ts {
        span.end = to_ts;
    }
    (span.end > span.start).then_some(span)
}

/// Deduplicate overlapping spans across tabs/devices via **Last-Active-Wins**:
/// whenever a newer span starts while an older span is still active, the newer span owns
/// `[new.start, new.end]` and the older span is split around it.
///
/// Guarantees that the returned spans are strictly non-overlapping (`prev.end <= cur.start`),
/// sorted by `start`, and adjacent identical-context fragments (e.g., 5-min checkpoints) are
/// coalesced seamlessly.
pub fn deduplicate_overlapping_spans(mut spans: Vec<AttentionSpan>) -> Vec<AttentionSpan> {
    spans.retain(|s| s.end > s.start);
    if spans.is_empty() {
        return spans;
    }
    spans.sort_by(|a, b| {
        a.effective_activated_at()
            .cmp(&b.effective_activated_at())
            .then_with(|| a.start.cmp(&b.start))
            .then_with(|| a.end.cmp(&b.end))
            .then_with(|| a.client_id.cmp(&b.client_id))
    });

    // Maintain a strictly non-overlapping sorted list of painted spans.
    let mut timeline: Vec<AttentionSpan> = Vec::with_capacity(spans.len());
    for cur in spans {
        let mut next: Vec<AttentionSpan> = Vec::with_capacity(timeline.len() + 2);
        let mut inserted = false;
        for seg in timeline {
            if seg.end <= cur.start {
                next.push(seg);
                continue;
            }
            if seg.start >= cur.end {
                if !inserted {
                    next.push(cur.clone());
                    inserted = true;
                }
                next.push(seg);
                continue;
            }
            // Overlaps with `cur`: keep left remainder before `cur.start`.
            if seg.start < cur.start {
                let mut left = seg.clone();
                left.end = cur.start;
                if left.end > left.start {
                    next.push(left);
                }
            }
            if !inserted {
                next.push(cur.clone());
                inserted = true;
            }
            // Keep right remainder after `cur.end`.
            if seg.end > cur.end {
                let mut right = seg;
                right.start = cur.end;
                if right.end > right.start {
                    next.push(right);
                }
            }
        }
        if !inserted {
            next.push(cur);
        }
        timeline = next;
    }

    coalesce_adjacent_spans(timeline)
}

fn coalesce_adjacent_spans(spans: Vec<AttentionSpan>) -> Vec<AttentionSpan> {
    let mut merged: Vec<AttentionSpan> = Vec::with_capacity(spans.len());
    for span in spans {
        if span.end <= span.start {
            continue;
        }
        if let Some(last) = merged.last_mut()
            && last.same_context(&span)
            && span.start <= last.end
        {
            if span.end > last.end {
                last.end = span.end;
            }
            let merged_origin = last
                .effective_activated_at()
                .min(span.effective_activated_at());
            last.activated_at = Some(merged_origin);
            if span.session_title.is_some() {
                last.session_title = span.session_title;
            }
            if span.cwd.is_some() {
                last.cwd = span.cwd;
            }
            continue;
        }
        merged.push(span);
    }
    merged
}

/// Build an [`AttentionReport`] from raw spans in `[from_ts, to_ts]`.
pub fn build_attention_report(
    node_id: &str,
    from_ts: i64,
    to_ts: i64,
    range_days: Option<u32>,
    max_spans: Option<usize>,
    raw_spans: Vec<AttentionSpan>,
) -> AttentionReport {
    let raw_secs: u64 = raw_spans.iter().map(AttentionSpan::duration_secs).sum();
    let deduped = deduplicate_overlapping_spans(raw_spans);

    let mut total_secs = 0u64;
    let mut desktop_secs = 0u64;
    let mut mobile_secs = 0u64;
    let mut by_kind: BTreeMap<String, u64> = BTreeMap::new();
    let mut context_switches = 0u64;

    struct FocusBlockAcc {
        session_id: Option<String>,
        node_id: Option<String>,
        end: i64,
        dur: u64,
    }

    // Logical focus blocks (same session merged across <= 60s reading/composing transitions).
    let mut focus_blocks: Vec<u64> = Vec::new();
    let mut cur_block: Option<FocusBlockAcc> = None;
    let mut last_chat_session: Option<(String, Option<String>, i64)> = None;

    let mut active_session_keys: HashSet<(String, Option<String>)> = HashSet::new();
    let mut sess_map: HashMap<(String, Option<String>), AttentionSessionRank> = HashMap::new();
    let mut last_visit_key: Option<(String, Option<String>, i64)> = None;

    for span in &deduped {
        let dur = span.duration_secs();
        if dur == 0 {
            continue;
        }
        total_secs = total_secs.saturating_add(dur);
        match span.device {
            AttentionDevice::Desktop => desktop_secs = desktop_secs.saturating_add(dur),
            AttentionDevice::Mobile => mobile_secs = mobile_secs.saturating_add(dur),
        }
        *by_kind.entry(span.kind.as_str().to_owned()).or_insert(0) += dur;

        // Track context switches between distinct chat sessions within 30 minutes.
        if let Some(ref sid) = span.session_id {
            let cur_key = (sid.clone(), span.node_id.clone());
            active_session_keys.insert(cur_key.clone());

            if let Some((ref prev_sid, ref prev_node, prev_end)) = last_chat_session
                && (prev_sid != sid || prev_node != &span.node_id)
                && span.start - prev_end <= CONTEXT_SWITCH_WINDOW_SECS
            {
                context_switches = context_switches.saturating_add(1);
            }
            last_chat_session = Some((sid.clone(), span.node_id.clone(), span.end));

            let is_new_visit = match &last_visit_key {
                Some((prev_sid, prev_node, prev_end)) => {
                    prev_sid != sid
                        || prev_node != &span.node_id
                        || span.start - *prev_end > FOCUS_BLOCK_MERGE_GAP_SECS
                }
                None => true,
            };
            last_visit_key = Some((sid.clone(), span.node_id.clone(), span.end));

            let entry = sess_map
                .entry(cur_key)
                .or_insert_with(|| AttentionSessionRank {
                    session_id: sid.clone(),
                    node_id: span.node_id.clone(),
                    title: span.session_title.clone().unwrap_or_else(|| sid.clone()),
                    cwd: span.cwd.clone(),
                    backend: span.backend.clone(),
                    total_secs: 0,
                    reading_secs: 0,
                    composing_secs: 0,
                    reviewing_secs: 0,
                    desktop_secs: 0,
                    mobile_secs: 0,
                    visits: 0,
                    first_seen: span.start,
                    last_seen: span.end,
                });
            if let Some(ref t) = span.session_title
                && !t.is_empty()
            {
                entry.title = t.clone();
            }
            if span.cwd.is_some() {
                entry.cwd = span.cwd.clone();
            }
            if span.backend.is_some() {
                entry.backend = span.backend.clone();
            }
            entry.total_secs = entry.total_secs.saturating_add(dur);
            match span.kind {
                AttentionKind::Reading => {
                    entry.reading_secs = entry.reading_secs.saturating_add(dur)
                }
                AttentionKind::Composing => {
                    entry.composing_secs = entry.composing_secs.saturating_add(dur)
                }
                AttentionKind::Reviewing => {
                    entry.reviewing_secs = entry.reviewing_secs.saturating_add(dur)
                }
                AttentionKind::Browsing => {}
            }
            match span.device {
                AttentionDevice::Desktop => {
                    entry.desktop_secs = entry.desktop_secs.saturating_add(dur)
                }
                AttentionDevice::Mobile => {
                    entry.mobile_secs = entry.mobile_secs.saturating_add(dur)
                }
            }
            if is_new_visit {
                entry.visits = entry.visits.saturating_add(1);
            }
            if span.start < entry.first_seen {
                entry.first_seen = span.start;
            }
            if span.end > entry.last_seen {
                entry.last_seen = span.end;
            }
        }

        // Accumulate logical focus blocks across all spans.
        match &mut cur_block {
            Some(blk)
                if blk.session_id == span.session_id
                    && blk.node_id == span.node_id
                    && span.start - blk.end <= FOCUS_BLOCK_MERGE_GAP_SECS =>
            {
                blk.end = span.end;
                blk.dur = blk.dur.saturating_add(dur);
            }
            Some(blk) => {
                focus_blocks.push(blk.dur);
                cur_block = Some(FocusBlockAcc {
                    session_id: span.session_id.clone(),
                    node_id: span.node_id.clone(),
                    end: span.end,
                    dur,
                });
            }
            None => {
                cur_block = Some(FocusBlockAcc {
                    session_id: span.session_id.clone(),
                    node_id: span.node_id.clone(),
                    end: span.end,
                    dur,
                });
            }
        }
    }
    if let Some(blk) = cur_block {
        focus_blocks.push(blk.dur);
    }

    let longest_focus_secs = focus_blocks.iter().copied().max().unwrap_or(0);
    let avg_focus_secs = if focus_blocks.is_empty() {
        0
    } else {
        focus_blocks.iter().sum::<u64>() / focus_blocks.len() as u64
    };

    let mut top_sessions: Vec<AttentionSessionRank> = sess_map.into_values().collect();
    top_sessions.sort_by_key(|s| std::cmp::Reverse(s.total_secs));
    top_sessions.truncate(25);

    let total_spans = deduped.len();
    let effective_limit = max_spans.unwrap_or(DEFAULT_REPORT_SPANS);
    let (spans, truncated) = if effective_limit > 0 && deduped.len() > effective_limit {
        (deduped[deduped.len() - effective_limit..].to_vec(), true)
    } else {
        (deduped, false)
    };

    AttentionReport {
        node_id: node_id.to_owned(),
        generated_at: now_rfc3339(),
        from_unix: from_ts,
        to_unix: to_ts,
        range_days,
        total_secs,
        raw_secs,
        desktop_secs,
        mobile_secs,
        by_kind,
        context_switches,
        avg_focus_secs,
        longest_focus_secs,
        active_sessions: active_session_keys.len() as u64,
        top_sessions,
        total_spans,
        truncated,
        spans,
    }
}

fn month_shard_name(unix_secs: i64) -> String {
    let (year, month, _) = civil_from_days(unix_secs.div_euclid(86_400));
    format!("{year:04}-{month:02}")
}

fn is_month_shard_stem(stem: &str) -> bool {
    let b = stem.as_bytes();
    b.len() == 7
        && b[4] == b'-'
        && b[0..4].iter().all(u8::is_ascii_digit)
        && b[5..7].iter().all(u8::is_ascii_digit)
}

fn ensure_dir_secure(dir: &Path) -> io::Result<()> {
    fs::create_dir_all(dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let _ = fs::set_permissions(dir, fs::Permissions::from_mode(0o700));
    }
    Ok(())
}

fn open_append_secure(path: &Path) -> io::Result<File> {
    let mut opts = OpenOptions::new();
    opts.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        opts.mode(0o600);
    }
    opts.open(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_pulse(
        ts: i64,
        client_id: &str,
        device: AttentionDevice,
        kind: AttentionKind,
        sid: Option<&str>,
        active: bool,
    ) -> AttentionPulse {
        AttentionPulse {
            ts,
            source: "webui".into(),
            client_id: client_id.into(),
            device,
            kind,
            view: if sid.is_some() {
                "chat".into()
            } else {
                "usage".into()
            },
            node_id: None,
            session_id: sid.map(ToOwned::to_owned),
            session_title: sid.map(|s| format!("Title {s}")),
            cwd: Some("/tmp/proj".into()),
            backend: Some("anix".into()),
            active,
        }
    }

    fn temp_dir(tag: &str) -> PathBuf {
        let p = std::env::temp_dir().join(format!(
            "anix-attention-test-{tag}-{}-{}",
            std::process::id(),
            now_unix_secs()
        ));
        let _ = fs::remove_dir_all(&p);
        p
    }

    #[test]
    fn pulse_coalesces_reading_and_auto_closes_on_idle_gap_without_ghost_time() {
        let dir = temp_dir("idle");
        let tracker = AttentionTracker::new(dir.clone());
        let t0 = 1_797_400_000i64; // 2026-12-16 UTC

        // User reads session s1 for 60s (pulses every 20s) then locks phone (no close pulse sent).
        for step in [0, 20, 40, 60] {
            tracker.ingest_at(
                AttentionIngestRequest {
                    pulse: Some(test_pulse(
                        t0 + step,
                        "phone-1",
                        AttentionDevice::Mobile,
                        AttentionKind::Reading,
                        Some("s1"),
                        true,
                    )),
                    spans: vec![],
                },
                t0 + step,
            );
        }

        // 2 hours later, user unlocks phone and queries report -> expired span must close at t0+60!
        let report =
            tracker.query_report_at("mac", Some(t0 - 10), Some(t0 + 7200), None, None, t0 + 7200);
        assert_eq!(report.total_secs, 60);
        assert_eq!(report.mobile_secs, 60);
        assert_eq!(report.desktop_secs, 0);
        assert_eq!(report.spans.len(), 1);
        assert_eq!(report.spans[0].start, t0);
        assert_eq!(report.spans[0].end, t0 + 60);
        assert_eq!(report.total_spans, 1);
        assert!(!report.truncated);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn deduplicates_simultaneous_desktop_and_mobile_via_last_active_wins() {
        let t0 = 1_797_400_000i64;
        // Desktop open on s1 from 0..120; Mobile activates on s2 from 40..80.
        let s_desk = AttentionSpan {
            start: t0,
            end: t0 + 120,
            activated_at: Some(t0),
            source: "webui".into(),
            client_id: "desk-1".into(),
            device: AttentionDevice::Desktop,
            kind: AttentionKind::Reading,
            view: "chat".into(),
            node_id: None,
            session_id: Some("s1".into()),
            session_title: Some("Session 1".into()),
            cwd: None,
            backend: Some("anix".into()),
        };
        let s_mob = AttentionSpan {
            start: t0 + 40,
            end: t0 + 80,
            activated_at: Some(t0 + 40),
            source: "webui".into(),
            client_id: "mob-1".into(),
            device: AttentionDevice::Mobile,
            kind: AttentionKind::Reviewing,
            view: "chat".into(),
            node_id: None,
            session_id: Some("s2".into()),
            session_title: Some("Session 2".into()),
            cwd: None,
            backend: Some("codex".into()),
        };

        let report =
            build_attention_report("mac", t0, t0 + 200, Some(1), None, vec![s_desk, s_mob]);
        // Raw = 120 + 40 = 160s, but human wall-clock attention must be capped at 120s!
        assert_eq!(report.raw_secs, 160);
        assert_eq!(report.total_secs, 120);
        assert_eq!(report.desktop_secs, 80); // [0..40] + [80..120]
        assert_eq!(report.mobile_secs, 40); // [40..80]
        assert_eq!(report.spans.len(), 3);
        assert_eq!(report.context_switches, 2); // s1 -> s2 -> s1
        assert_eq!(report.active_sessions, 2);
        assert_eq!(report.by_kind.get("reading"), Some(&80));
        assert_eq!(report.by_kind.get("reviewing"), Some(&40));
    }

    #[test]
    fn context_switch_and_checkpoint_coalescing_and_offline_batch() {
        let dir = temp_dir("ckpt");
        let tracker = AttentionTracker::new(dir.clone());
        let t0 = 1_797_400_000i64;

        // 7 minutes continuous reading triggers 5-min checkpoint flush, coalesced back into 1 span.
        for step in (0..=420).step_by(20) {
            tracker.ingest_at(
                AttentionIngestRequest {
                    pulse: Some(test_pulse(
                        t0 + step,
                        "desk-1",
                        AttentionDevice::Desktop,
                        AttentionKind::Reading,
                        Some("s1"),
                        true,
                    )),
                    spans: vec![],
                },
                t0 + step,
            );
        }
        // Switch immediately to composing on s1 for 30s, then switch to s2 reading for 60s.
        tracker.ingest_at(
            AttentionIngestRequest {
                pulse: Some(test_pulse(
                    t0 + 425,
                    "desk-1",
                    AttentionDevice::Desktop,
                    AttentionKind::Composing,
                    Some("s1"),
                    true,
                )),
                spans: vec![],
            },
            t0 + 425,
        );
        tracker.ingest_at(
            AttentionIngestRequest {
                pulse: Some(test_pulse(
                    t0 + 455,
                    "desk-1",
                    AttentionDevice::Desktop,
                    AttentionKind::Reading,
                    Some("s2"),
                    true,
                )),
                spans: vec![],
            },
            t0 + 455,
        );
        tracker.ingest_at(
            AttentionIngestRequest {
                pulse: Some(test_pulse(
                    t0 + 515,
                    "desk-1",
                    AttentionDevice::Desktop,
                    AttentionKind::Reading,
                    Some("s2"),
                    false,
                )),
                spans: vec![],
            },
            t0 + 515,
        );

        // Also submit an offline mobile span from 10 minutes earlier.
        let offline = AttentionSpan {
            start: t0 - 600,
            end: t0 - 480,
            activated_at: Some(t0 - 600),
            source: "webui".into(),
            client_id: "phone-offline".into(),
            device: AttentionDevice::Mobile,
            kind: AttentionKind::Reading,
            view: "chat".into(),
            node_id: None,
            session_id: Some("s3".into()),
            session_title: Some("Subway reading".into()),
            cwd: None,
            backend: Some("agy".into()),
        };
        let res = tracker.ingest_at(
            AttentionIngestRequest {
                pulse: None,
                spans: vec![offline],
            },
            t0 + 520,
        );
        assert_eq!(res.persisted_spans, 1);

        let report = tracker.query_report_at(
            "mac",
            Some(t0 - 1000),
            Some(t0 + 1000),
            None,
            None,
            t0 + 520,
        );
        // 120s (offline s3) + 425s (s1 reading) + 30s (s1 composing) + 60s (s2 reading) = 635s
        assert_eq!(report.total_secs, 635);
        assert!(report.total_secs <= report.raw_secs);
        assert_eq!(report.mobile_secs, 120);
        assert_eq!(report.desktop_secs, 515);
        // s3 -> s1 (within 10m) and s1 -> s2 => 2 switches
        assert_eq!(report.context_switches, 2);
        // Longest focus block = s1 (425 reading + 30 composing merged = 455s)
        assert_eq!(report.longest_focus_secs, 455);
        assert_eq!(report.top_sessions[0].session_id, "s1");
        assert_eq!(report.top_sessions[0].total_secs, 455);

        let removed = tracker.clear_all().expect("clear attention shards");
        assert_eq!(removed, 1);
        let empty = tracker.query_report_at(
            "mac",
            Some(t0 - 1000),
            Some(t0 + 1000),
            None,
            None,
            t0 + 525,
        );
        assert_eq!(empty.total_secs, 0);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn checkpoint_split_preserves_activation_order_and_respects_limit() {
        let dir = temp_dir("origin-prio");
        let tracker = AttentionTracker::new(dir.clone());
        let t0 = 1_797_400_000i64;

        // Desktop starts at t0 and crosses the 300s checkpoint boundary (0..400).
        // Meanwhile mobile genuinely activates later at t0+250..t0+350.
        // Because desktop's checkpoint chunk [300..400] retains `activated_at = t0`,
        // mobile (activated at t0+250) must still own [250..350]!
        for step in (0..=400).step_by(20) {
            tracker.ingest_at(
                AttentionIngestRequest {
                    pulse: Some(test_pulse(
                        t0 + step,
                        "desk-1",
                        AttentionDevice::Desktop,
                        AttentionKind::Reading,
                        Some("s1"),
                        true,
                    )),
                    spans: vec![],
                },
                t0 + step,
            );
            if (250..=350).contains(&step) {
                tracker.ingest_at(
                    AttentionIngestRequest {
                        pulse: Some(test_pulse(
                            t0 + step,
                            "mob-1",
                            AttentionDevice::Mobile,
                            AttentionKind::Reviewing,
                            Some("s2"),
                            true,
                        )),
                        spans: vec![],
                    },
                    t0 + step,
                );
            }
        }
        tracker.ingest_at(
            AttentionIngestRequest {
                pulse: Some(test_pulse(
                    t0 + 350,
                    "mob-1",
                    AttentionDevice::Mobile,
                    AttentionKind::Reviewing,
                    Some("s2"),
                    false,
                )),
                spans: vec![],
            },
            t0 + 350,
        );
        tracker.ingest_at(
            AttentionIngestRequest {
                pulse: Some(test_pulse(
                    t0 + 400,
                    "desk-1",
                    AttentionDevice::Desktop,
                    AttentionKind::Reading,
                    Some("s1"),
                    false,
                )),
                spans: vec![],
            },
            t0 + 400,
        );

        let full = tracker.query_report_at(
            "mac",
            Some(t0 - 10),
            Some(t0 + 500),
            None,
            Some(0),
            t0 + 410,
        );
        // Mobile ran [260..350] = 90s (first pulse >=250 was at 260); Desktop gets the remaining 310s.
        assert_eq!(full.total_secs, 400);
        assert_eq!(full.mobile_secs, 90);
        assert_eq!(full.desktop_secs, 310);
        assert!(full.total_secs <= full.raw_secs);
        assert_eq!(full.total_spans, 3);
        assert!(!full.truncated);

        // Verify explicit limit sets `truncated = true` while preserving `total_spans`.
        let capped = tracker.query_report_at(
            "mac",
            Some(t0 - 10),
            Some(t0 + 500),
            None,
            Some(2),
            t0 + 410,
        );
        assert_eq!(capped.spans.len(), 2);
        assert_eq!(capped.total_spans, 3);
        assert!(capped.truncated);

        let _ = fs::remove_dir_all(&dir);
    }
}
