//! Zero-config idle Dreaming engine for Always-On Bots (Personal Bot v2 Phase 2).
//!
//! Architectural invariants:
//! - Pure-`std` Rust (zero SQLite / C / regex dependencies).
//! - Dreamer LLM is strictly read-only and emits a single JSON proposal; this module validates
//!   and atomically commits changes behind **5 mechanical guardrails**:
//!   1. Rolling 14-copy pre-write snapshot (`snapshots/dream-*`).
//!   2. Byte-for-byte immutability of every `<!-- PINNED:START --> ... <!-- PINNED:END -->` block.
//!   3. Anti-collapse protection, `MEMORY.md <= 8 KB`, `HANDOFF.md <= 2 KB`, strict topic filename
//!      allowlist (`^[a-z0-9][a-z0-9_-]{0,63}\.md$`), and per-topic `<= 32 KB` cap.
//!   4. Evidence-backed Goal closure (`action == "done"` requires a verified `bm_*` message ID
//!      created on or after `goal.created_at_unix`).
//!   5. Atomic `.dream.lock` (`O_CREAT | O_EXCL`) with automatic stale-lock reclamation (`> 600s`
//!      or dead PID).

use std::collections::HashSet;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use serde::{Deserialize, Serialize};
use workbench_proto::timeline::TimelineItemKind;
use workbench_proto::{
    ensure_dir_0700, now_unix_secs, unix_secs_to_rfc3339, write_file_atomic_0600,
};

use crate::bot_memory::{
    MAX_HANDOFF_CONTEXT_BYTES, MEMORY_SOFT_BUDGET_BYTES, PINNED_END_MARKER, PINNED_START_MARKER,
    list_memory_topic_files, locate_session_timeline_path, truncate_utf8_bytes,
};
use crate::bots::{
    BotGoalPatch, BotGoalStatus, BotSpec, BotStore, validate_bot_id,
};
use crate::workbench::timeline::read_timeline_journal_readonly;

/// Hard byte ceiling on the 0-LLM signal bundle passed to a Dreamer turn (~9K–12K tokens).
pub const DREAM_SIGNAL_MAX_BYTES: usize = 36 * 1024;
/// Hard byte ceiling on any single L3 topic file under `bots/<id>/memory/<topic>.md`.
pub const MAX_DREAM_TOPIC_BYTES: usize = 32 * 1024;
/// Hard byte ceiling on a compressed tool fingerprint line inside the signal bundle.
pub const MAX_DREAM_TOOL_FINGERPRINT_BYTES: usize = 120;
/// Minimum age (seconds) after which an orphaned `.dream.lock` is reclaimed even if PID check is unavailable.
pub const DREAM_LOCK_STALE_SECS: i64 = 600;
/// Minimum session turns required before max-age (`7d`) alone triggers Deep Dreaming + Rollover.
pub const DEFAULT_ROLLOVER_MAX_AGE_MIN_TURNS: u32 = 30;
/// Token growth since `last_compact_tokens` that allows re-triggering `/compact` before cooldown elapses.
pub const COMPACT_TOKEN_GROWTH_RETRIGGER: u64 = 40_000;
/// Age threshold (seconds) classifying an open goal as stale for 0-LLM Light Dream short-circuiting.
pub const STALE_OPEN_GOAL_SECS: i64 = 24 * 3600;
/// Minimum cooldown (seconds) before re-attempting Light Dream purely for `MEMORY.md > 8 KB`.
const MEMORY_OVERFLOW_DREAM_COOLDOWN_SECS: i64 = 1800;

static SNAPSHOT_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Create a uniquely-named rolling snapshot under `bots/<id>/snapshots/<prefix>-<ms>-<seq>/`,
/// retaining the 14 most recent snapshots.
pub fn create_bot_snapshot(
    store: &BotStore,
    bot_id: &str,
    prefix: &str,
) -> Result<PathBuf, String> {
    let clean_prefix: String = prefix
        .trim()
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
        .take(24)
        .collect();
    let base = if clean_prefix.is_empty() {
        "dream".to_owned()
    } else {
        clean_prefix
    };
    let unix_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    let seq = SNAPSHOT_COUNTER.fetch_add(1, Ordering::Relaxed) % 10_000;
    let tag = format!("{base}-{unix_ms:013}-{seq:04}");
    store.snapshot_bot_state(bot_id, &tag)
}

/// Execution mode for a Dreaming pass.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BotDreamMode {
    Light,
    Deep,
}

impl BotDreamMode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Light => "light",
            Self::Deep => "deep",
        }
    }

    pub fn parse_str(raw: &str) -> Result<Self, String> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "light" => Ok(Self::Light),
            "deep" => Ok(Self::Deep),
            other => Err(format!(
                "invalid dream mode `{other}` (expected `light` or `deep`)"
            )),
        }
    }
}

fn default_true() -> bool {
    true
}
fn default_idle_compact_secs() -> u64 {
    900
}
fn default_compact_token_threshold() -> u64 {
    200_000
}
fn default_compact_cooldown_secs() -> u64 {
    7_200
}
fn default_idle_light_dream_secs() -> u64 {
    1_800
}
fn default_light_dream_interval_secs() -> u64 {
    21_600
}
fn default_light_dream_min_turns() -> u32 {
    4
}
fn default_light_dream_turn_trigger() -> u32 {
    20
}
fn default_idle_deep_dream_secs() -> u64 {
    1_200
}
fn default_rollover_token_threshold() -> u64 {
    380_000
}
fn default_rollover_turn_threshold() -> u32 {
    250
}
fn default_rollover_max_session_age_secs() -> u64 {
    7 * 86_400
}
fn default_rollover_cooldown_secs() -> u64 {
    21_600
}

/// Zero-config declarative idle Dreaming, auto-`/compact`, and auto-Rollover thresholds on `BotSpec`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BotDreamPolicy {
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default = "default_idle_compact_secs")]
    pub idle_compact_secs: u64,
    #[serde(default = "default_compact_token_threshold")]
    pub compact_token_threshold: u64,
    #[serde(default = "default_compact_cooldown_secs")]
    pub compact_cooldown_secs: u64,
    #[serde(default = "default_idle_light_dream_secs")]
    pub idle_light_dream_secs: u64,
    #[serde(default = "default_light_dream_interval_secs")]
    pub light_dream_interval_secs: u64,
    #[serde(default = "default_light_dream_min_turns")]
    pub light_dream_min_turns: u32,
    #[serde(default = "default_light_dream_turn_trigger")]
    pub light_dream_turn_trigger: u32,
    #[serde(default = "default_idle_deep_dream_secs")]
    pub idle_deep_dream_secs: u64,
    #[serde(default = "default_rollover_token_threshold")]
    pub rollover_token_threshold: u64,
    #[serde(default = "default_rollover_turn_threshold")]
    pub rollover_turn_threshold: u32,
    #[serde(default = "default_rollover_max_session_age_secs")]
    pub rollover_max_session_age_secs: u64,
    #[serde(default = "default_rollover_cooldown_secs")]
    pub rollover_cooldown_secs: u64,
}

impl Default for BotDreamPolicy {
    fn default() -> Self {
        Self {
            enabled: default_true(),
            idle_compact_secs: default_idle_compact_secs(),
            compact_token_threshold: default_compact_token_threshold(),
            compact_cooldown_secs: default_compact_cooldown_secs(),
            idle_light_dream_secs: default_idle_light_dream_secs(),
            light_dream_interval_secs: default_light_dream_interval_secs(),
            light_dream_min_turns: default_light_dream_min_turns(),
            light_dream_turn_trigger: default_light_dream_turn_trigger(),
            idle_deep_dream_secs: default_idle_deep_dream_secs(),
            rollover_token_threshold: default_rollover_token_threshold(),
            rollover_turn_threshold: default_rollover_turn_threshold(),
            rollover_max_session_age_secs: default_rollover_max_session_age_secs(),
            rollover_cooldown_secs: default_rollover_cooldown_secs(),
        }
    }
}

impl BotDreamPolicy {
    pub fn is_default(&self) -> bool {
        *self == Self::default()
    }
}

/// Persisted incremental Dreaming cursor, `/compact` watermark, and failure backoff state
/// (`bots/<id>/dream_state.json`, atomic `0600`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BotDreamState {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_dream_session_id: Option<String>,
    #[serde(default)]
    pub last_dream_seq: u64,
    #[serde(default)]
    pub last_dream_at_unix: i64,
    #[serde(default)]
    pub last_dream_turn_count: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_mode: Option<BotDreamMode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_summary: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
    #[serde(default)]
    pub last_compact_at_unix: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_compact_tokens: Option<u64>,
    #[serde(default)]
    pub last_rollover_at_unix: i64,
    #[serde(default)]
    pub consecutive_failures: u32,
    #[serde(default)]
    pub backoff_until_unix: i64,
}

/// Exponential failure backoff schedule: 30m -> 2h -> 6h -> 24h.
pub const fn dream_failure_backoff_secs(consecutive_failures: u32) -> i64 {
    match consecutive_failures {
        0 => 0,
        1 => 1_800,
        2 => 7_200,
        3 => 21_600,
        _ => 86_400,
    }
}

/// Load `bots/<id>/dream_state.json` (returns default when missing or invalid).
pub fn load_dream_state(store: &BotStore, bot_id: &str) -> BotDreamState {
    let Ok(clean) = validate_bot_id(bot_id) else {
        return BotDreamState::default();
    };
    let Ok(raw) = fs::read_to_string(store.dream_state_path(&clean)) else {
        return BotDreamState::default();
    };
    serde_json::from_str(&raw).unwrap_or_default()
}

/// Persist `bots/<id>/dream_state.json` atomically with `0600` permissions.
pub fn save_dream_state(
    store: &BotStore,
    bot_id: &str,
    state: &BotDreamState,
) -> Result<(), String> {
    let clean = validate_bot_id(bot_id)?;
    store.ensure_bot_layout(&clean)?;
    let bytes = serde_json::to_vec_pretty(state)
        .map_err(|e| format!("failed encoding dream_state.json for `{clean}`: {e}"))?;
    write_file_atomic_0600(&store.dream_state_path(&clean), &bytes)
        .map_err(|e| format!("failed writing dream_state.json for `{clean}`: {e}"))
}

/// Snapshot of runtime session & bot metrics fed into [`evaluate_bot_dream_decision`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DreamIdleMetrics {
    pub bot_enabled: bool,
    pub busy: bool,
    pub compacting: bool,
    pub pending_inbox: usize,
    pub pending_approvals: usize,
    pub pending_elicitations: usize,
    pub supports_compact: bool,
    pub session_id: Option<String>,
    pub last_context_tokens: Option<u64>,
    pub turn_count: u32,
    pub session_age_secs: u64,
    pub idle_secs: u64,
    pub memory_bytes: usize,
}

/// Pure deterministic maintenance decision computed by the Bot supervisor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BotDreamDecision {
    None,
    DeepDreamAndRollover { reason: String },
    IdleCompact { reason: String },
    LightDream { reason: String },
}

/// Single-source-of-truth idle gating evaluator shared by the daemon supervisor and tests.
///
/// Priority order:
/// 1. Deep Dreaming + automatic Rollover (token / turn / age pressure + cooldown).
/// 2. Idle native `/compact` (token pressure + cooldown or +40K growth since last compact).
/// 3. Light Dreaming (`MEMORY.md > 8 KB`, turn trigger, or interval + min turns).
pub fn evaluate_bot_dream_decision(
    policy: &BotDreamPolicy,
    state: &BotDreamState,
    metrics: &DreamIdleMetrics,
    now_unix: i64,
) -> BotDreamDecision {
    if !policy.enabled
        || !metrics.bot_enabled
        || metrics.busy
        || metrics.compacting
        || metrics.pending_inbox > 0
        || metrics.pending_approvals > 0
        || metrics.pending_elicitations > 0
        || now_unix < state.backoff_until_unix
    {
        return BotDreamDecision::None;
    }

    let tokens = metrics.last_context_tokens.unwrap_or(0);

    // 1. Deep Dreaming + Automatic Rollover.
    let rollover_cooldown_ok = state.last_rollover_at_unix <= 0
        || now_unix.saturating_sub(state.last_rollover_at_unix)
            >= policy.rollover_cooldown_secs as i64;
    if metrics.idle_secs >= policy.idle_deep_dream_secs && rollover_cooldown_ok {
        let deep_reason = if policy.rollover_token_threshold > 0
            && tokens >= policy.rollover_token_threshold
        {
            Some(format!(
                "context_tokens={tokens} >= {}",
                policy.rollover_token_threshold
            ))
        } else if policy.rollover_turn_threshold > 0
            && metrics.turn_count >= policy.rollover_turn_threshold
        {
            Some(format!(
                "turn_count={} >= {}",
                metrics.turn_count, policy.rollover_turn_threshold
            ))
        } else if policy.rollover_max_session_age_secs > 0
            && metrics.session_age_secs >= policy.rollover_max_session_age_secs
            && metrics.turn_count >= DEFAULT_ROLLOVER_MAX_AGE_MIN_TURNS
        {
            Some(format!(
                "session_age={}s >= {}s with {} turns",
                metrics.session_age_secs,
                policy.rollover_max_session_age_secs,
                metrics.turn_count
            ))
        } else {
            None
        };
        if let Some(reason) = deep_reason {
            return BotDreamDecision::DeepDreamAndRollover { reason };
        }
    }

    // 2. Idle automatic native `/compact`.
    if metrics.idle_secs >= policy.idle_compact_secs
        && metrics.supports_compact
        && policy.compact_token_threshold > 0
        && tokens >= policy.compact_token_threshold
    {
        let cooldown_elapsed = state.last_compact_at_unix <= 0
            || now_unix.saturating_sub(state.last_compact_at_unix)
                >= policy.compact_cooldown_secs as i64;
        let token_growth_retrigger = state
            .last_compact_tokens
            .is_some_and(|prev| tokens >= prev.saturating_add(COMPACT_TOKEN_GROWTH_RETRIGGER));
        if cooldown_elapsed || token_growth_retrigger {
            let reason = if token_growth_retrigger && !cooldown_elapsed {
                format!(
                    "context_tokens={tokens} grew >= {} since last compact",
                    COMPACT_TOKEN_GROWTH_RETRIGGER
                )
            } else {
                format!(
                    "context_tokens={tokens} >= {}",
                    policy.compact_token_threshold
                )
            };
            return BotDreamDecision::IdleCompact { reason };
        }
    }

    // 3. Light Dreaming.
    if metrics.idle_secs >= policy.idle_light_dream_secs {
        let same_session = metrics.session_id.is_some()
            && state.last_dream_session_id == metrics.session_id;
        let delta_turns = if same_session {
            metrics.turn_count.saturating_sub(state.last_dream_turn_count)
        } else {
            metrics.turn_count
        };
        let since_last_dream = if state.last_dream_at_unix <= 0 {
            i64::MAX
        } else {
            now_unix.saturating_sub(state.last_dream_at_unix)
        };

        if metrics.memory_bytes > MEMORY_SOFT_BUDGET_BYTES
            && since_last_dream >= MEMORY_OVERFLOW_DREAM_COOLDOWN_SECS
        {
            return BotDreamDecision::LightDream {
                reason: format!(
                    "memory_bytes={} > {}",
                    metrics.memory_bytes, MEMORY_SOFT_BUDGET_BYTES
                ),
            };
        }
        if policy.light_dream_turn_trigger > 0 && delta_turns >= policy.light_dream_turn_trigger {
            return BotDreamDecision::LightDream {
                reason: format!(
                    "delta_turns={delta_turns} >= {}",
                    policy.light_dream_turn_trigger
                ),
            };
        }
        if since_last_dream >= policy.light_dream_interval_secs as i64
            && delta_turns >= policy.light_dream_min_turns
        {
            return BotDreamDecision::LightDream {
                reason: format!(
                    "interval_elapsed with delta_turns={delta_turns} >= {}",
                    policy.light_dream_min_turns
                ),
            };
        }
    }

    BotDreamDecision::None
}

/// Bounded 0-LLM signal bundle extracted from L1/L2/L3/L4 + open goals for a Dreamer turn.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DreamSignalBundle {
    pub bot_id: String,
    pub session_id: String,
    pub mode: BotDreamMode,
    pub from_seq: u64,
    pub latest_seq: u64,
    pub new_timeline_events: usize,
    pub new_bot_messages: usize,
    pub new_notes_count: usize,
    pub new_events: usize,
    pub memory_bytes: usize,
    pub open_goals_count: usize,
    pub stale_open_goals: usize,
    pub has_actionable_signal: bool,
    pub truncated: bool,
    pub payload_bytes: usize,
    #[serde(skip_serializing)]
    pub prompt_payload: String,
}

fn compact_one_line(text: &str, max_bytes: usize) -> String {
    let squashed: String = text
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    let cut = truncate_utf8_bytes(&squashed, max_bytes);
    cut.trim().to_owned()
}

fn format_tool_fingerprint(
    name: &str,
    cmd: &str,
    exit_code: Option<i32>,
    running: bool,
    summary: Option<&str>,
) -> String {
    let status = match exit_code {
        Some(0) => "ok".to_owned(),
        Some(code) => format!("exit={code}"),
        None if running => "running".to_owned(),
        None => "done".to_owned(),
    };
    let prefix = format!("[tool: {}] ", compact_one_line(name, 28));
    let suffix = format!(" -> {status}");
    let avail = MAX_DREAM_TOOL_FINGERPRINT_BYTES
        .saturating_sub(prefix.len())
        .saturating_sub(suffix.len());
    let detail_raw = summary
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| cmd.trim());
    let detail = if avail == 0 {
        String::new()
    } else {
        compact_one_line(detail_raw, avail)
    };
    let line = if detail.is_empty() {
        format!("[tool: {}]{suffix}", compact_one_line(name, 48))
    } else {
        format!("{prefix}{detail}{suffix}")
    };
    truncate_utf8_bytes(&line, MAX_DREAM_TOOL_FINGERPRINT_BYTES).to_owned()
}

fn file_mtime_unix(path: &Path) -> i64 {
    fs::metadata(path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Pure-Rust 0-LLM incremental signal extractor with strict `<= 36 KB` hard budget.
///
/// Resets the `seq` cursor automatically whenever `session_id` differs from
/// `dream_state.last_dream_session_id`. When truncating to fit 36 KB, always preserves the
/// complete `MEMORY.md`, `memory/*.md` catalog, open `goals.json`, and the **newest** turns.
pub fn extract_dream_signal_bundle(
    store: &BotStore,
    sessions_dir: &Path,
    bot_id: &str,
    session_id: &str,
    dream_state: &BotDreamState,
    mode: BotDreamMode,
    now_unix: i64,
) -> Result<DreamSignalBundle, String> {
    let clean_bot = validate_bot_id(bot_id)?;
    let clean_sid = session_id.trim();

    let same_session = !clean_sid.is_empty()
        && dream_state.last_dream_session_id.as_deref() == Some(clean_sid);
    let from_seq = if same_session {
        dream_state.last_dream_seq
    } else {
        0
    };
    let last_dream_at = dream_state.last_dream_at_unix;

    // 1. Current MEMORY.md + memory/*.md catalog.
    let memory_md = store.read_memory(&clean_bot);
    let memory_bytes = memory_md.len();
    let topics = list_memory_topic_files(store, &clean_bot);

    // 2. Open goals.
    let open_goals = store.list_goals(&clean_bot, true);
    let open_goals_count = open_goals.len();
    let stale_open_goals = open_goals
        .iter()
        .filter(|g| now_unix.saturating_sub(g.updated_at_unix) >= STALE_OPEN_GOAL_SECS)
        .count();

    // 3. Incremental timeline.jsonl events (seq > from_seq).
    let mut latest_seq = from_seq;
    let mut timeline_entries: Vec<String> = Vec::new();
    let mut seen_bot_msg_ids: HashSet<String> = HashSet::new();
    if !clean_sid.is_empty()
        && let Some(tpath) = locate_session_timeline_path(sessions_dir, clean_sid)
    {
        for item in read_timeline_journal_readonly(&tpath) {
            if item.seq > latest_seq {
                latest_seq = item.seq;
            }
            if item.seq <= from_seq {
                continue;
            }
            match &item.kind {
                TimelineItemKind::UserMessage { text, origin, .. } => {
                    let trimmed = text.trim();
                    if trimmed.is_empty() {
                        continue;
                    }
                    let role = if origin.as_ref().is_none_or(|o| o.is_human()) {
                        "Human"
                    } else {
                        "Trigger"
                    };
                    let body = truncate_utf8_bytes(trimmed, 1024);
                    timeline_entries.push(format!("[seq={} {}] {role}: {body}", item.seq, item.ts));
                }
                TimelineItemKind::AssistantMessage { text, .. } => {
                    let trimmed = text.trim();
                    if trimmed.is_empty() {
                        continue;
                    }
                    let body = truncate_utf8_bytes(trimmed, 900);
                    timeline_entries
                        .push(format!("[seq={} {}] Assistant: {body}", item.seq, item.ts));
                }
                TimelineItemKind::BotSay {
                    message_id,
                    title,
                    text,
                    goal_id,
                    ..
                } => {
                    let trimmed = text.trim();
                    if trimmed.is_empty() {
                        continue;
                    }
                    if !message_id.trim().is_empty() {
                        seen_bot_msg_ids.insert(message_id.trim().to_owned());
                    }
                    let mut meta = format!("id={message_id}");
                    if let Some(g) = goal_id.as_deref().filter(|s| !s.trim().is_empty()) {
                        meta.push_str(&format!(" goal={g}"));
                    }
                    if let Some(t) = title.as_deref().filter(|s| !s.trim().is_empty()) {
                        meta.push_str(&format!(" title={}", compact_one_line(t, 60)));
                    }
                    let body = truncate_utf8_bytes(trimmed, 1024);
                    timeline_entries.push(format!(
                        "[seq={} {} bot_say {meta}] {body}",
                        item.seq, item.ts
                    ));
                }
                TimelineItemKind::ToolCall {
                    name,
                    cmd,
                    exit_code,
                    running,
                    meta,
                    ..
                } => {
                    let fp = format_tool_fingerprint(
                        name,
                        cmd,
                        *exit_code,
                        *running,
                        meta.as_deref().and_then(|m| m.summary.as_deref()),
                    );
                    timeline_entries.push(format!("[seq={}] {fp}", item.seq));
                }
                TimelineItemKind::BotRollover {
                    from_session_id,
                    note,
                } => {
                    let n = note.as_deref().unwrap_or("").trim();
                    timeline_entries.push(format!(
                        "[seq={} {}] Rollover from {from_session_id}: {}",
                        item.seq,
                        item.ts,
                        compact_one_line(n, 160)
                    ));
                }
                _ => {}
            }
        }
    }
    let new_timeline_events = timeline_entries.len();

    // 4. Incremental messages.jsonl entries (`created_at_unix > last_dream_at_unix`) with exact `bm_*` IDs.
    let mut bot_msg_entries: Vec<String> = Vec::new();
    for msg in store.list_messages(&clean_bot, 500) {
        if msg.created_at_unix <= last_dream_at {
            continue;
        }
        let body = truncate_utf8_bytes(msg.text.trim(), 900);
        if body.is_empty() {
            continue;
        }
        let mut hdr = format!(
            "- [id={} unix={} ts={}",
            msg.id, msg.created_at_unix, msg.ts
        );
        if let Some(g) = msg.goal_id.as_deref().filter(|s| !s.trim().is_empty()) {
            hdr.push_str(&format!(" goal={g}"));
        }
        if let Some(t) = msg.title.as_deref().filter(|s| !s.trim().is_empty()) {
            hdr.push_str(&format!(" title={}", compact_one_line(t, 60)));
        }
        hdr.push_str("] ");
        hdr.push_str(body);
        bot_msg_entries.push(hdr);
    }
    // Count distinct new messages (avoid double-counting BotSay already seen in timeline).
    let new_bot_messages = bot_msg_entries.len();

    // 5. Incremental notes/*.md (mtime > last_dream_at_unix).
    let mut note_entries: Vec<(i64, String, String)> = Vec::new();
    if let Ok(rd) = fs::read_dir(store.notes_dir(&clean_bot)) {
        for entry in rd.flatten() {
            let path = entry.path();
            if !path.is_file() {
                continue;
            }
            let Some(fname) = path.file_name().and_then(|s| s.to_str()) else {
                continue;
            };
            if !fname.ends_with(".md") {
                continue;
            }
            let mtime = file_mtime_unix(&path);
            if mtime <= last_dream_at {
                continue;
            }
            if let Ok(raw) = fs::read_to_string(&path) {
                let trimmed = raw.trim();
                if !trimmed.is_empty() {
                    note_entries.push((mtime, fname.to_owned(), trimmed.to_owned()));
                }
            }
        }
    }
    note_entries.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    let new_notes_count = note_entries.len();

    // Total incremental signal events.
    let new_events = new_timeline_events + new_bot_messages + new_notes_count;

    // 0-LLM short-circuit check.
    let has_actionable_signal = match mode {
        BotDreamMode::Deep => true,
        BotDreamMode::Light => {
            !(new_events == 0
                && memory_bytes <= MEMORY_SOFT_BUDGET_BYTES
                && stale_open_goals == 0)
        }
    };

    // Assemble fixed high-priority prefix: metadata header + complete MEMORY.md + memory/*.md catalog + Open Goals.
    let mut priority_section = String::new();
    priority_section.push_str(&format!(
        "## Dream Context\n- bot_id: `{clean_bot}`\n- session_id: `{clean_sid}`\n- mode: `{}`\n- now: `{}` (unix={now_unix})\n- memory_bytes: {memory_bytes} (soft budget {MEMORY_SOFT_BUDGET_BYTES})\n\n",
        mode.as_str(),
        unix_secs_to_rfc3339(now_unix),
    ));

    // Complete MEMORY.md (hard-capped only in extreme >20 KB edge cases so goals/recent turns fit).
    let mut truncated = false;
    priority_section.push_str("## Current MEMORY.md\n");
    if memory_md.trim().is_empty() {
        priority_section.push_str("(empty)\n\n");
    } else if memory_md.len() <= 20 * 1024 {
        priority_section.push_str(&memory_md);
        if !memory_md.ends_with('\n') {
            priority_section.push('\n');
        }
        priority_section.push('\n');
    } else {
        truncated = true;
        // Preserve pinned blocks + tail up to 20 KB.
        let mut kept = String::new();
        for blk in extract_pinned_blocks(&memory_md) {
            kept.push_str(blk);
            kept.push_str("\n\n");
        }
        let rem = (20 * 1024usize).saturating_sub(kept.len()).saturating_sub(64);
        if rem > 0 {
            let tail_start = memory_md.len().saturating_sub(rem);
            let mut s = tail_start;
            while s < memory_md.len() && !memory_md.is_char_boundary(s) {
                s += 1;
            }
            kept.push_str("...[middle truncated]...\n");
            kept.push_str(&memory_md[s..]);
        }
        priority_section.push_str(&kept);
        if !kept.ends_with('\n') {
            priority_section.push('\n');
        }
        priority_section.push('\n');
    }

    priority_section.push_str("## Existing L3 Topic Files (`memory/*.md`)\n");
    if topics.is_empty() {
        priority_section.push_str("(none)\n\n");
    } else {
        for (fname, path, heading) in &topics {
            let sz = fs::metadata(path).map(|m| m.len()).unwrap_or(0);
            if heading.is_empty() {
                priority_section.push_str(&format!("- `memory/{fname}` ({sz} B)\n"));
            } else {
                priority_section.push_str(&format!("- `memory/{fname}` ({sz} B): {heading}\n"));
            }
        }
        priority_section.push('\n');
    }

    priority_section.push_str("## Open Goals (`goals.json`)\n");
    if open_goals.is_empty() {
        priority_section.push_str("(none)\n\n");
    } else {
        for g in &open_goals {
            let mut line = format!(
                "- id=`{}` status=`{}` created_unix={} updated_unix={} title={}",
                g.id,
                g.status.as_str(),
                g.created_at_unix,
                g.updated_at_unix,
                compact_one_line(&g.title, 140),
            );
            if let Some(wake) = g.wake_contract.compact_label() {
                line.push_str(&format!(" | wake={wake}"));
            }
            if !g.note.trim().is_empty() {
                line.push_str(&format!(" | note={}", compact_one_line(&g.note, 180)));
            }
            line.push('\n');
            priority_section.push_str(&line);
        }
        priority_section.push('\n');
    }

    // Remaining byte budget for incremental signals (newest turns prioritized!).
    let mut prompt_payload = if priority_section.len() >= DREAM_SIGNAL_MAX_BYTES {
        truncated = true;
        truncate_utf8_bytes(&priority_section, DREAM_SIGNAL_MAX_BYTES).to_owned()
    } else {
        let mut out = priority_section;
        let remaining_total = DREAM_SIGNAL_MAX_BYTES.saturating_sub(out.len());

        // Split remaining budget: up to 25% for notes, 25% for messages.jsonl, and the rest (plus unused) for newest timeline turns.
        let notes_budget = (remaining_total / 4).min(6 * 1024);
        let msgs_budget = (remaining_total / 4).min(6 * 1024);

        // Incremental notes/*.md (newest first when tight).
        if !note_entries.is_empty() && notes_budget > 64 {
            let header = "## Incremental Working Notes (`notes/*.md`)\n";
            let mut sec = String::new();
            let mut kept_notes: Vec<String> = Vec::new();
            let mut used = header.len() + 1;
            for (mtime, fname, content) in note_entries.iter().rev() {
                let entry_hdr = format!("### notes/{fname} (mtime={mtime})\n");
                let max_body = notes_budget
                    .saturating_sub(used)
                    .saturating_sub(entry_hdr.len())
                    .saturating_sub(4);
                if max_body < 32 {
                    truncated = true;
                    break;
                }
                let body = if content.len() > max_body {
                    truncated = true;
                    truncate_utf8_bytes(content, max_body)
                } else {
                    content.as_str()
                };
                let block = format!("{entry_hdr}{body}\n");
                used += block.len();
                kept_notes.push(block);
            }
            if !kept_notes.is_empty() {
                kept_notes.reverse();
                sec.push_str(header);
                for b in kept_notes {
                    sec.push_str(&b);
                }
                sec.push('\n');
                if out.len() + sec.len() <= DREAM_SIGNAL_MAX_BYTES {
                    out.push_str(&sec);
                }
            }
        }

        // Incremental messages.jsonl (exact bm_* IDs for Goal closure evidence, newest retained).
        if !bot_msg_entries.is_empty() && msgs_budget > 64 {
            let header = "## Incremental Bot Messages (`messages.jsonl`, cite `bm_*` for done goals)\n";
            let mut kept_msgs: Vec<&str> = Vec::new();
            let mut used = header.len() + 1;
            for entry in bot_msg_entries.iter().rev() {
                let need = entry.len() + 1;
                if used + need > msgs_budget {
                    truncated = true;
                    break;
                }
                used += need;
                kept_msgs.push(entry.as_str());
            }
            if !kept_msgs.is_empty() {
                kept_msgs.reverse();
                let mut sec = String::from(header);
                for e in kept_msgs {
                    sec.push_str(e);
                    sec.push('\n');
                }
                sec.push('\n');
                if out.len() + sec.len() <= DREAM_SIGNAL_MAX_BYTES {
                    out.push_str(&sec);
                }
            }
        }

        // Incremental timeline.jsonl events (keep NEWEST turns within all remaining budget up to 36 KB).
        let timeline_budget = DREAM_SIGNAL_MAX_BYTES.saturating_sub(out.len());
        if !timeline_entries.is_empty() && timeline_budget > 64 {
            let header = "## Incremental Session Transcript (newest turns preserved)\n";
            let omitted_banner = "...[earlier turns omitted to respect 36 KB dream budget]...\n";
            let mut kept_turns: Vec<&str> = Vec::new();
            let mut used = header.len() + omitted_banner.len() + 1;
            let mut omitted_any = false;
            for entry in timeline_entries.iter().rev() {
                let need = entry.len() + 1;
                if used + need > timeline_budget {
                    omitted_any = true;
                    truncated = true;
                    break;
                }
                used += need;
                kept_turns.push(entry.as_str());
            }
            if !kept_turns.is_empty() {
                kept_turns.reverse();
                out.push_str(header);
                if omitted_any {
                    out.push_str(omitted_banner);
                }
                for t in kept_turns {
                    out.push_str(t);
                    out.push('\n');
                }
            }
        }

        if out.len() > DREAM_SIGNAL_MAX_BYTES {
            truncated = true;
            truncate_utf8_bytes(&out, DREAM_SIGNAL_MAX_BYTES).to_owned()
        } else {
            out
        }
    };

    // Final safety guarantee.
    if prompt_payload.len() > DREAM_SIGNAL_MAX_BYTES {
        truncated = true;
        prompt_payload = truncate_utf8_bytes(&prompt_payload, DREAM_SIGNAL_MAX_BYTES).to_owned();
    }
    let payload_bytes = prompt_payload.len();

    // Note: keep seen_bot_msg_ids used purely to avoid unused variable warnings if needed.
    let _ = seen_bot_msg_ids.len();

    Ok(DreamSignalBundle {
        bot_id: clean_bot,
        session_id: clean_sid.to_owned(),
        mode,
        from_seq,
        latest_seq,
        new_timeline_events,
        new_bot_messages,
        new_notes_count,
        new_events,
        memory_bytes,
        open_goals_count,
        stale_open_goals,
        has_actionable_signal,
        truncated,
        payload_bytes,
        prompt_payload,
    })
}

/// Proposed write/delete for a single L3 topic file `bots/<id>/memory/<filename>`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DreamTopicWrite {
    pub filename: String,
    #[serde(default)]
    pub content: String,
    #[serde(default)]
    pub delete: bool,
}

/// Allowed goal mutation actions emitted by the Dreamer JSON protocol.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DreamGoalAction {
    Done,
    Parked,
    Note,
}

/// Single proposed update against an open goal in `goals.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DreamGoalUpdate {
    pub goal_id: String,
    pub action: DreamGoalAction,
    #[serde(default)]
    pub note: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub evidence_message_id: Option<String>,
}

/// Strict JSON contract emitted by the read-only Dreamer LLM turn.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DreamProposal {
    pub summary: String,
    #[serde(default)]
    pub memory_md: Option<String>,
    #[serde(default)]
    pub memory_topics: Vec<DreamTopicWrite>,
    #[serde(default)]
    pub handoff_md: Option<String>,
    #[serde(default)]
    pub goal_updates: Vec<DreamGoalUpdate>,
}

/// Strip one optional outer Markdown code fence (` ```json ... ``` ` or ` ``` ... ``` `).
fn strip_single_json_fence(raw: &str) -> &str {
    let trimmed = raw.trim();
    let Some(after_open) = trimmed.strip_prefix("```") else {
        return trimmed;
    };
    let Some(nl_idx) = after_open.find('\n') else {
        return trimmed;
    };
    let lang = after_open[..nl_idx].trim();
    if !lang.is_empty() && !lang.eq_ignore_ascii_case("json") {
        return trimmed;
    }
    let body = &after_open[nl_idx + 1..];
    let Some(stripped_end) = body.trim_end().strip_suffix("```") else {
        return trimmed;
    };
    stripped_end.trim()
}

/// Parse strict JSON output from a Dreamer LLM turn (strips a single optional ` ```json ` fence).
pub fn parse_dream_proposal(raw: &str) -> Result<DreamProposal, String> {
    let cleaned = strip_single_json_fence(raw);
    if cleaned.is_empty() {
        return Err("dreamer output was empty".to_owned());
    }
    let proposal: DreamProposal = serde_json::from_str(cleaned)
        .map_err(|e| format!("invalid dream proposal JSON: {e}"))?;
    if proposal.summary.trim().is_empty() {
        return Err("dream proposal `summary` must not be empty".to_owned());
    }
    Ok(proposal)
}

/// Build the strict read-only Dreamer prompt from a `DreamSignalBundle`.
pub fn build_dreamer_prompt(bot: &BotSpec, bundle: &DreamSignalBundle) -> String {
    let mode_instr = match bundle.mode {
        BotDreamMode::Light => {
            "Mode: LIGHT DREAMING (incremental memory & goal hygiene).\n\
             - Update `memory_md` ONLY if durable facts changed or `MEMORY.md` exceeds 8 KB (split detailed sections into `memory_topics`). Otherwise set `memory_md: null`.\n\
             - Set `handoff_md: null`."
        }
        BotDreamMode::Deep => {
            "Mode: DEEP DREAMING (pre-rollover consolidation & handoff).\n\
             - MUST produce a crisp, actionable `handoff_md` (<= 2048 bytes) summarizing active workstreams, exact next steps, blockers, and key pointers for the next clean session.\n\
             - Consolidate durable facts into `memory_md` (<= 8192 bytes) and move detailed runbooks into `memory_topics`.\n\
             - `summary` will be persisted as the retired session's `dag.jsonl` summary node."
        }
    };

    format!(
        "You are an offline read-only Memory Dreamer consolidating state for Always-On Bot `{}` (`{}`).\n\
         STRICT RULES:\n\
         1. DO NOT invoke ANY tools, shell commands, file writes, or approvals. Read ONLY the input below.\n\
         2. Output ONLY a single valid JSON object matching this exact schema (no prose before/after):\n\
            {{\n\
              \"summary\": \"one-sentence summary of this consolidation\",\n\
              \"memory_md\": \"full updated MEMORY.md (<= 8192 UTF-8 bytes) or null if unchanged\",\n\
              \"memory_topics\": [{{\"filename\": \"topic-slug.md\", \"content\": \"...\", \"delete\": false}}],\n\
              \"handoff_md\": \"concise handoff (<= 2048 bytes, required in deep mode, else null)\",\n\
              \"goal_updates\": [{{\"goal_id\": \"g_...\", \"action\": \"done|parked|note\", \"note\": \"...\", \"evidence_message_id\": \"bm_...\"}}]\n\
            }}\n\
         3. Every `<!-- PINNED:START --> ... <!-- PINNED:END -->` block in `MEMORY.md` MUST be preserved BYTE-FOR-BYTE.\n\
         4. Never delete large portions of `MEMORY.md` without moving the sunk details into `memory_topics`.\n\
         5. Topic filenames MUST match `^[a-z0-9][a-z0-9_-]{{0,63}}\\.md$` (lowercase ASCII, <= 32 KB each).\n\
         6. `goal_updates` with `action: \"done\"` MUST cite an exact `evidence_message_id` (`bm_*`) from the input messages created at or after `goal.created_at_unix`. Never fabricate IDs.\n\
         7. {mode_instr}\n\n\
         ---\n\
         {}",
        bot.name, bot.id, bundle.prompt_payload
    )
}

/// Extract all `<!-- PINNED:START --> ... <!-- PINNED:END -->` blocks verbatim in order.
pub fn extract_pinned_blocks(content: &str) -> Vec<&str> {
    let mut blocks = Vec::new();
    let mut rest = content;
    while let Some(start) = rest.find(PINNED_START_MARKER) {
        let from_start = &rest[start..];
        let after_marker = &from_start[PINNED_START_MARKER.len()..];
        let Some(end_rel) = after_marker.find(PINNED_END_MARKER) else {
            break;
        };
        let end = PINNED_START_MARKER.len() + end_rel + PINNED_END_MARKER.len();
        blocks.push(&from_start[..end]);
        rest = &from_start[end..];
    }
    blocks
}

/// Strict pure-Rust validation equivalent to `^[a-z0-9][a-z0-9_-]{0,63}\.md$`.
pub fn is_valid_topic_filename(name: &str) -> bool {
    let Some(stem) = name.strip_suffix(".md") else {
        return false;
    };
    let bytes = stem.as_bytes();
    if bytes.is_empty() || bytes.len() > 64 {
        return false;
    }
    let first = bytes[0];
    if !(first.is_ascii_lowercase() || first.is_ascii_digit()) {
        return false;
    }
    bytes.iter().all(|b| {
        b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'_' | b'-')
    })
}

/// Audit report returned by [`apply_dream_proposal_with_guardrails`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DreamApplyReport {
    pub summary: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub snapshot_dir: Option<String>,
    pub applied_memory_md: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory_md_bytes: Option<usize>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub written_topics: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub deleted_topics: Vec<String>,
    pub applied_handoff_md: bool,
    pub handoff_truncated: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub updated_goals: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub rejected_reasons: Vec<String>,
}

/// Apply a [`DreamProposal`] atomically behind Guardrails 1–4.
///
/// Caller should hold [`DreamLockGuard`] (Guardrail 5) for the duration of the Dream turn.
pub fn apply_dream_proposal_with_guardrails(
    store: &BotStore,
    bot_id: &str,
    proposal: &DreamProposal,
) -> Result<DreamApplyReport, String> {
    let clean_bot = validate_bot_id(bot_id)?;
    if !store.spec_path(&clean_bot).is_file() {
        return Err(format!("bot `{clean_bot}` does not exist"));
    }
    store.ensure_bot_layout(&clean_bot)?;

    let mut report = DreamApplyReport {
        summary: proposal.summary.trim().to_owned(),
        ..DreamApplyReport::default()
    };

    // Guardrail 1: Always take a rolling 14-copy snapshot BEFORE any disk mutation.
    let snap_dir = create_bot_snapshot(store, &clean_bot, "dream")?;
    report.snapshot_dir = Some(snap_dir.display().to_string());

    // Pre-validate L3 `memory_topics` so we know exact sunk bytes for Guardrail 3 anti-collapse.
    // Defer `delete: true` topic removals until AFTER Guardrail 2 & 3 validate `memory_md` so a
    // rejected `memory_md` never leaves a merged topic deleted from disk.
    let topics_dir = store.memory_topics_dir(&clean_bot);
    let mut accepted_topic_writes: Vec<(String, PathBuf, String)> = Vec::new();
    let mut pending_topic_deletes: Vec<(String, PathBuf)> = Vec::new();
    let mut sunk_topic_bytes: usize = 0;

    for tw in &proposal.memory_topics {
        if !is_valid_topic_filename(&tw.filename) {
            report.rejected_reasons.push(format!(
                "rejected topic `{}`: filename must match ^[a-z0-9][a-z0-9_-]{{0,63}}\\.md$",
                tw.filename
            ));
            continue;
        }
        let target_path = topics_dir.join(&tw.filename);
        if tw.delete {
            pending_topic_deletes.push((tw.filename.clone(), target_path));
        } else {
            if tw.content.len() > MAX_DREAM_TOPIC_BYTES {
                report.rejected_reasons.push(format!(
                    "rejected topic `{}`: size {} B exceeds hard cap {} B",
                    tw.filename,
                    tw.content.len(),
                    MAX_DREAM_TOPIC_BYTES
                ));
                continue;
            }
            let existing_len = fs::metadata(&target_path)
                .map(|m| m.len() as usize)
                .unwrap_or(0);
            let added_bytes = tw.content.len().saturating_sub(existing_len);
            sunk_topic_bytes = sunk_topic_bytes.saturating_add(added_bytes);
            accepted_topic_writes.push((tw.filename.clone(), target_path, tw.content.clone()));
        }
    }

    // Apply non-destructive L3 topic writes atomically.
    if !accepted_topic_writes.is_empty() {
        ensure_dir_0700(&topics_dir)
            .map_err(|e| format!("failed creating memory topics dir for `{clean_bot}`: {e}"))?;
        for (fname, path, content) in accepted_topic_writes {
            write_file_atomic_0600(&path, content.as_bytes())
                .map_err(|e| format!("failed writing topic `{fname}`: {e}"))?;
            report.written_topics.push(fname);
        }
    }

    // Guardrail 2 & 3 on L4 `MEMORY.md`.
    let mut memory_accepted = true;
    if let Some(ref proposed_mem) = proposal.memory_md {
        let old_mem = store.read_memory(&clean_bot);
        let mut memory_ok = true;

        // Guardrail 2: Every PINNED block in old MEMORY.md must survive byte-for-byte in order.
        let pinned_blocks = extract_pinned_blocks(&old_mem);
        if !pinned_blocks.is_empty() {
            let mut search_from = 0usize;
            for blk in &pinned_blocks {
                match proposed_mem[search_from..].find(blk) {
                    Some(rel) => {
                        search_from += rel + blk.len();
                    }
                    None => {
                        memory_ok = false;
                        report.rejected_reasons.push(
                            "rejected memory_md: PINNED block was missing or modified (guardrail #2)"
                                .to_owned(),
                        );
                        break;
                    }
                }
            }
        }

        // Guardrail 3a: Hard <= 8 KB soft-budget enforcement on Dreamer output.
        if memory_ok && proposed_mem.len() > MEMORY_SOFT_BUDGET_BYTES {
            memory_ok = false;
            report.rejected_reasons.push(format!(
                "rejected memory_md: proposed size {} B exceeds {} B budget (guardrail #3)",
                proposed_mem.len(),
                MEMORY_SOFT_BUDGET_BYTES
            ));
        }

        // Guardrail 3b: Anti-collapse check.
        // If old MEMORY.md >= 512 B and proposed shrinks by > 60% while sunk topic writes
        // absorbed < 25% of the reduction, reject as lazy model collapse.
        if memory_ok && old_mem.len() >= 512 {
            let reduction = old_mem.len().saturating_sub(proposed_mem.len());
            let shrunk_over_60pct = reduction.saturating_mul(100) > old_mem.len().saturating_mul(60);
            let topics_under_25pct =
                sunk_topic_bytes.saturating_mul(100) < reduction.saturating_mul(25);
            if shrunk_over_60pct && topics_under_25pct {
                memory_ok = false;
                report.rejected_reasons.push(format!(
                    "rejected memory_md: anti-collapse triggered (old={} B -> proposed={} B, reduction={} B, sunk_topics={} B)",
                    old_mem.len(),
                    proposed_mem.len(),
                    reduction,
                    sunk_topic_bytes
                ));
            }
        }

        if memory_ok {
            store.write_memory(&clean_bot, proposed_mem)?;
            report.applied_memory_md = true;
            report.memory_md_bytes = Some(proposed_mem.len());
        } else {
            memory_accepted = false;
        }
    }

    // Apply deferred L3 topic deletions ONLY if `memory_md` was omitted or passed all guardrails.
    for (fname, path) in pending_topic_deletes {
        if !memory_accepted {
            report.rejected_reasons.push(format!(
                "skipped deleting topic `{fname}`: memory_md was rejected by guardrails"
            ));
            continue;
        }
        if path.is_file() {
            fs::remove_file(&path)
                .map_err(|e| format!("failed deleting topic `{fname}`: {e}"))?;
            report.deleted_topics.push(fname);
        }
    }

    // Guardrail 3c: `HANDOFF.md` strictly capped at `MAX_HANDOFF_CONTEXT_BYTES` (2048 B).
    if let Some(ref raw_handoff) = proposal.handoff_md {
        let trimmed = raw_handoff.trim();
        if !trimmed.is_empty() {
            let (bounded, was_trunc) = if trimmed.len() > MAX_HANDOFF_CONTEXT_BYTES {
                (
                    truncate_utf8_bytes(trimmed, MAX_HANDOFF_CONTEXT_BYTES).trim_end(),
                    true,
                )
            } else {
                (trimmed, false)
            };
            store.write_handoff(&clean_bot, bounded)?;
            report.applied_handoff_md = true;
            report.handoff_truncated = was_trunc;
        }
    }

    // Guardrail 4: Strong-evidence Goal closure + provenance-tagged updates.
    if !proposal.goal_updates.is_empty() {
        let goals = store.list_goals(&clean_bot, false);
        let messages = store.list_messages(&clean_bot, 500);

        for upd in &proposal.goal_updates {
            let gid = upd.goal_id.trim();
            if gid.is_empty() {
                report
                    .rejected_reasons
                    .push("rejected goal update: empty goal_id".to_owned());
                continue;
            }
            let Some(existing_goal) = goals.iter().find(|g| g.id == gid) else {
                report
                    .rejected_reasons
                    .push(format!("rejected goal `{gid}`: goal not found"));
                continue;
            };
            if !existing_goal.status.is_open() {
                report.rejected_reasons.push(format!(
                    "rejected goal `{gid}`: goal is already `{}`",
                    existing_goal.status.as_str()
                ));
                continue;
            }

            let raw_note = upd.note.trim();
            let tagged_note = if raw_note.is_empty() {
                None
            } else if raw_note.starts_with("[dream]") {
                Some(raw_note.to_owned())
            } else {
                Some(format!("[dream] {raw_note}"))
            };

            match upd.action {
                DreamGoalAction::Done => {
                    let ev_id = upd
                        .evidence_message_id
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| s.starts_with("bm_"));
                    let Some(ev_id) = ev_id else {
                        report.rejected_reasons.push(format!(
                            "rejected goal `{gid}` done: missing valid `evidence_message_id` (bm_*) (guardrail #4)"
                        ));
                        continue;
                    };
                    let verified_msg = messages.iter().find(|m| {
                        m.id == ev_id && m.created_at_unix >= existing_goal.created_at_unix
                    });
                    let Some(msg) = verified_msg else {
                        report.rejected_reasons.push(format!(
                            "rejected goal `{gid}` done: evidence `{ev_id}` not found or predates goal creation (guardrail #4)"
                        ));
                        continue;
                    };
                    let evidence_str = format!(
                        "{ev_id}: {}",
                        compact_one_line(&msg.text, 220)
                    );
                    store.update_goal(
                        &clean_bot,
                        gid,
                        BotGoalPatch {
                            status: Some(BotGoalStatus::Done),
                            note: tagged_note.or_else(|| {
                                Some(format!("[dream] verified by {ev_id}"))
                            }),
                            closed_by: Some(Some("dreamer".to_owned())),
                            evidence: Some(Some(evidence_str)),
                            ..BotGoalPatch::default()
                        },
                    )?;
                    report.updated_goals.push(format!("{gid}:done"));
                }
                DreamGoalAction::Parked => {
                    store.update_goal(
                        &clean_bot,
                        gid,
                        BotGoalPatch {
                            status: Some(BotGoalStatus::Parked),
                            note: tagged_note.or_else(|| {
                                Some("[dream] parked during idle consolidation".to_owned())
                            }),
                            closed_by: Some(Some("dreamer".to_owned())),
                            ..BotGoalPatch::default()
                        },
                    )?;
                    report.updated_goals.push(format!("{gid}:parked"));
                }
                DreamGoalAction::Note => {
                    let Some(note) = tagged_note else {
                        report.rejected_reasons.push(format!(
                            "rejected goal `{gid}` note: empty note"
                        ));
                        continue;
                    };
                    store.update_goal(
                        &clean_bot,
                        gid,
                        BotGoalPatch {
                            note: Some(note),
                            ..BotGoalPatch::default()
                        },
                    )?;
                    report.updated_goals.push(format!("{gid}:note"));
                }
            }
        }
    }

    Ok(report)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct DreamLockPayload {
    pid: u32,
    dreamer_session_id: String,
    acquired_at_unix: i64,
    token: String,
}

/// Guardrail 5: Crash-safe atomic `.dream.lock` (`O_CREAT | O_EXCL`) with automatic reclamation
/// of locks older than 600s or owned by an exited PID.
#[derive(Debug)]
pub struct DreamLockGuard {
    path: PathBuf,
    token: String,
}

impl DreamLockGuard {
    pub fn try_acquire(
        store: &BotStore,
        bot_id: &str,
        pid: u32,
        dreamer_sid: &str,
    ) -> Result<Self, String> {
        Self::try_acquire_at(store, bot_id, pid, dreamer_sid, now_unix_secs())
    }

    pub fn try_acquire_at(
        store: &BotStore,
        bot_id: &str,
        pid: u32,
        dreamer_sid: &str,
        now_unix: i64,
    ) -> Result<Self, String> {
        let clean = validate_bot_id(bot_id)?;
        store.ensure_bot_layout(&clean)?;
        let path = store.dream_lock_path(&clean);
        let token = uuid::Uuid::new_v4().simple().to_string();
        let payload = DreamLockPayload {
            pid,
            dreamer_session_id: dreamer_sid.trim().to_owned(),
            acquired_at_unix: now_unix,
            token: token.clone(),
        };
        let encoded = serde_json::to_vec(&payload)
            .map_err(|e| format!("failed encoding .dream.lock: {e}"))?;

        for attempt in 0..2 {
            match OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&path)
            {
                Ok(mut f) => {
                    #[cfg(unix)]
                    {
                        use std::os::unix::fs::PermissionsExt;
                        let _ = f.set_permissions(fs::Permissions::from_mode(0o600));
                    }
                    f.write_all(&encoded)
                        .map_err(|e| format!("failed writing .dream.lock: {e}"))?;
                    let _ = f.sync_all();
                    return Ok(Self { path, token });
                }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists && attempt == 0 => {
                    let stale = match fs::read_to_string(&path)
                        .ok()
                        .and_then(|s| serde_json::from_str::<DreamLockPayload>(&s).ok())
                    {
                        None => true,
                        Some(existing) => {
                            let age = now_unix.saturating_sub(existing.acquired_at_unix);
                            let alive = workbench_proto::os_proc::pid_is_alive(existing.pid);
                            age > DREAM_LOCK_STALE_SECS || !alive
                        }
                    };
                    if stale {
                        let _ = fs::remove_file(&path);
                        continue;
                    }
                    return Err(format!(
                        "dream lock already held for bot `{clean}` at `{}`",
                        path.display()
                    ));
                }
                Err(e) => {
                    return Err(format!(
                        "failed acquiring .dream.lock for bot `{clean}`: {e}"
                    ));
                }
            }
        }
        Err(format!("failed acquiring .dream.lock for bot `{clean}`"))
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for DreamLockGuard {
    fn drop(&mut self) {
        // Only remove if our own lock token is still inside (avoids unlinking a lock reclaimed
        // after an unexpected process stall).
        let is_ours = fs::read_to_string(&self.path)
            .ok()
            .and_then(|s| serde_json::from_str::<DreamLockPayload>(&s).ok())
            .is_none_or(|p| p.token == self.token);
        if is_ours {
            let _ = fs::remove_file(&self.path);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bots::{BotGoal, BotMessage, BotMessageKind, BotSpec};
    use crate::workbench::timeline::TIMELINE_JOURNAL_FILE;
    use workbench_proto::timeline::{TimelineItem, TimelinePatch};

    fn temp_store(label: &str) -> (PathBuf, BotStore) {
        let root = std::env::temp_dir().join(format!(
            "anix-dream-test-{label}-{}",
            uuid::Uuid::new_v4().simple()
        ));
        fs::create_dir_all(&root).unwrap();
        let store = BotStore::open(root.join("bots"));
        (root, store)
    }

    fn seed_bot(store: &BotStore, id: &str) -> BotSpec {
        let spec = BotSpec::new(id, "Dream Bot").unwrap();
        store.save(&spec).unwrap();
        spec
    }

    fn write_timeline(sessions_dir: &Path, sid: &str, items: &[TimelineItem]) {
        let dir = sessions_dir.join("proj-a").join(sid);
        fs::create_dir_all(&dir).unwrap();
        let mut buf = String::new();
        for it in items {
            let patch = TimelinePatch::Append { item: it.clone() };
            buf.push_str(&serde_json::to_string(&patch).unwrap());
            buf.push('\n');
        }
        fs::write(dir.join(TIMELINE_JOURNAL_FILE), buf).unwrap();
    }

    #[test]
    fn policy_defaults_and_partial_toml_roundtrip() {
        let def = BotDreamPolicy::default();
        assert!(def.enabled);
        assert_eq!(def.idle_compact_secs, 900);
        assert_eq!(def.compact_token_threshold, 200_000);
        assert_eq!(def.compact_cooldown_secs, 7_200);
        assert_eq!(def.idle_light_dream_secs, 1_800);
        assert_eq!(def.light_dream_interval_secs, 21_600);
        assert_eq!(def.light_dream_min_turns, 4);
        assert_eq!(def.light_dream_turn_trigger, 20);
        assert_eq!(def.idle_deep_dream_secs, 1_200);
        assert_eq!(def.rollover_token_threshold, 380_000);
        assert_eq!(def.rollover_turn_threshold, 250);
        assert_eq!(def.rollover_max_session_age_secs, 7 * 86_400);
        assert_eq!(def.rollover_cooldown_secs, 21_600);

        let partial: BotDreamPolicy = toml::from_str("enabled = false\n").unwrap();
        assert!(!partial.enabled);
        assert_eq!(partial.rollover_token_threshold, 380_000);
        assert!(!partial.is_default());

        assert_eq!(dream_failure_backoff_secs(0), 0);
        assert_eq!(dream_failure_backoff_secs(1), 1_800);
        assert_eq!(dream_failure_backoff_secs(2), 7_200);
        assert_eq!(dream_failure_backoff_secs(3), 21_600);
        assert_eq!(dream_failure_backoff_secs(4), 86_400);
        assert_eq!(dream_failure_backoff_secs(9), 86_400);

        let (root, store) = temp_store("spec-roundtrip");
        let mut spec = seed_bot(&store, "rtbot");
        let raw_default = fs::read_to_string(store.spec_path("rtbot")).unwrap();
        assert!(
            !raw_default.contains("[dream]"),
            "default dream policy should stay omitted from bot.toml"
        );
        spec.dream.enabled = false;
        spec.dream.rollover_token_threshold = 300_000;
        store.save(&spec).unwrap();
        let reloaded = store.load("rtbot").unwrap();
        assert!(!reloaded.dream.enabled);
        assert_eq!(reloaded.dream.rollover_token_threshold, 300_000);

        let ds = BotDreamState {
            last_dream_session_id: Some("s-1".into()),
            last_dream_seq: 42,
            last_dream_at_unix: 12_345,
            last_dream_turn_count: 10,
            last_mode: Some(BotDreamMode::Light),
            last_summary: Some("ok".into()),
            last_error: None,
            last_compact_at_unix: 12_000,
            last_compact_tokens: Some(210_000),
            last_rollover_at_unix: 10_000,
            consecutive_failures: 1,
            backoff_until_unix: 14_145,
        };
        save_dream_state(&store, "rtbot", &ds).unwrap();
        assert_eq!(load_dream_state(&store, "rtbot"), ds);
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn parse_dream_proposal_accepts_fenced_json_and_rejects_invalid() {
        let raw = "```json\n{\"summary\":\"Consolidated prefs\",\"memory_md\":\"# Mem\",\"memory_topics\":[],\"handoff_md\":null,\"goal_updates\":[]}\n```";
        let p = parse_dream_proposal(raw).unwrap();
        assert_eq!(p.summary, "Consolidated prefs");
        assert_eq!(p.memory_md.as_deref(), Some("# Mem"));

        assert!(parse_dream_proposal("not json").is_err());
        assert!(parse_dream_proposal("{\"summary\":\"  \"}").is_err());
    }

    #[test]
    fn guardrail2_rejects_even_single_byte_change_in_pinned_block() {
        let (root, store) = temp_store("g2-pinned");
        seed_bot(&store, "alpha");
        let original = "\
# Memory\n\
<!-- PINNED:START -->\n\
- NEVER restart mb3 PID 7006\n\
<!-- PINNED:END -->\n\
Some transient detail.\n";
        store.write_memory("alpha", original).unwrap();

        // Alter 1 byte inside PINNED (`7006` -> `7007`).
        let altered = original.replace("7006", "7007");
        let proposal = DreamProposal {
            summary: "Bad pinned mutation".into(),
            memory_md: Some(altered.clone()),
            memory_topics: vec![],
            handoff_md: None,
            goal_updates: vec![],
        };
        let report = apply_dream_proposal_with_guardrails(&store, "alpha", &proposal).unwrap();
        assert!(!report.applied_memory_md);
        assert!(
            report
                .rejected_reasons
                .iter()
                .any(|r| r.contains("PINNED")),
            "expected PINNED rejection, got {:?}",
            report.rejected_reasons
        );
        assert_eq!(store.read_memory("alpha"), original);

        // Regression (Fix 3): when memory_md is rejected for mutating PINNED, a `delete: true`
        // topic in the SAME proposal must NOT be deleted from disk!
        let topic_dir = store.memory_topics_dir("alpha");
        fs::create_dir_all(&topic_dir).unwrap();
        let topic_file = topic_dir.join("runbook.md");
        fs::write(&topic_file, "# Runbook\nCritical steps.\n").unwrap();
        let bad_with_delete = DreamProposal {
            summary: "Merge runbook back but mutate PINNED".into(),
            memory_md: Some(altered),
            memory_topics: vec![DreamTopicWrite {
                filename: "runbook.md".into(),
                content: String::new(),
                delete: true,
            }],
            handoff_md: None,
            goal_updates: vec![],
        };
        let del_rep =
            apply_dream_proposal_with_guardrails(&store, "alpha", &bad_with_delete).unwrap();
        assert!(!del_rep.applied_memory_md);
        assert!(del_rep.deleted_topics.is_empty());
        assert!(
            topic_file.is_file(),
            "topic file must remain intact on disk when memory_md is rejected"
        );
        assert!(
            del_rep
                .rejected_reasons
                .iter()
                .any(|r| r.contains("skipped deleting topic `runbook.md`")),
            "expected skipped-delete reason, got {:?}",
            del_rep.rejected_reasons
        );

        // Preserve PINNED byte-for-byte -> succeeds AND allows deleting merged topic.
        let valid = "\
# Memory\n\
<!-- PINNED:START -->\n\
- NEVER restart mb3 PID 7006\n\
<!-- PINNED:END -->\n\
Clean concise summary.\n";
        let ok_prop = DreamProposal {
            summary: "Clean update".into(),
            memory_md: Some(valid.to_owned()),
            memory_topics: vec![DreamTopicWrite {
                filename: "runbook.md".into(),
                content: String::new(),
                delete: true,
            }],
            handoff_md: None,
            goal_updates: vec![],
        };
        let ok_rep = apply_dream_proposal_with_guardrails(&store, "alpha", &ok_prop).unwrap();
        assert!(ok_rep.applied_memory_md);
        assert_eq!(ok_rep.deleted_topics, vec!["runbook.md"]);
        assert!(!topic_file.exists());
        assert_eq!(store.read_memory("alpha"), valid);
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn guardrail3_anti_collapse_rejects_unbacked_shrink_but_allows_topic_split() {
        let (root, store) = temp_store("g3-collapse");
        seed_bot(&store, "beta");
        let big_mem = format!("# Memory\n{}\n", "Detailed deployment note. ".repeat(80));
        assert!(big_mem.len() > 1500);
        store.write_memory("beta", &big_mem).unwrap();

        // Shrink by > 70% with NO topic split -> rejected!
        let collapsed = DreamProposal {
            summary: "Lazy collapse".into(),
            memory_md: Some("# Memory\nShort.\n".into()),
            memory_topics: vec![],
            handoff_md: None,
            goal_updates: vec![],
        };
        let rep = apply_dream_proposal_with_guardrails(&store, "beta", &collapsed).unwrap();
        assert!(!rep.applied_memory_md);
        assert!(
            rep.rejected_reasons
                .iter()
                .any(|r| r.contains("anti-collapse")),
            "expected anti-collapse rejection, got {:?}",
            rep.rejected_reasons
        );
        assert_eq!(store.read_memory("beta"), big_mem);

        // Split detailed content into `memory/deploy-notes.md` (>25% of reduction) -> passes!
        let sunk_body = format!("# Deploy Notes\n{}\n", "Detailed deployment note. ".repeat(40));
        let split_prop = DreamProposal {
            summary: "Split deploy runbook to L3 topic".into(),
            memory_md: Some("# Memory\n- See `memory/deploy-notes.md`.\n".into()),
            memory_topics: vec![DreamTopicWrite {
                filename: "deploy-notes.md".into(),
                content: sunk_body.clone(),
                delete: false,
            }],
            handoff_md: None,
            goal_updates: vec![],
        };
        let ok_rep = apply_dream_proposal_with_guardrails(&store, "beta", &split_prop).unwrap();
        assert!(ok_rep.applied_memory_md);
        assert_eq!(ok_rep.written_topics, vec!["deploy-notes.md"]);
        assert_eq!(
            fs::read_to_string(store.memory_topics_dir("beta").join("deploy-notes.md")).unwrap(),
            sunk_body
        );
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn guardrail3_rejects_path_traversal_and_oversized_memory_and_truncates_handoff() {
        let (root, store) = temp_store("g3-paths");
        seed_bot(&store, "gamma");
        assert!(is_valid_topic_filename("a.md"));
        assert!(is_valid_topic_filename("release_notes-2026.md"));
        assert!(!is_valid_topic_filename("../escape.md"));
        assert!(!is_valid_topic_filename("sub/file.md"));
        assert!(!is_valid_topic_filename("Upper.md"));
        assert!(!is_valid_topic_filename("-leading.md"));
        assert!(!is_valid_topic_filename("noext"));
        assert!(!is_valid_topic_filename(&format!("{}.md", "a".repeat(65))));

        let prop = DreamProposal {
            summary: "Path & size tests".into(),
            memory_md: Some("x".repeat(MEMORY_SOFT_BUDGET_BYTES + 10)),
            memory_topics: vec![
                DreamTopicWrite {
                    filename: "../pwn.md".into(),
                    content: "evil".into(),
                    delete: false,
                },
                DreamTopicWrite {
                    filename: "too-big.md".into(),
                    content: "y".repeat(MAX_DREAM_TOPIC_BYTES + 1),
                    delete: false,
                },
            ],
            handoff_md: Some("H".repeat(MAX_HANDOFF_CONTEXT_BYTES + 500)),
            goal_updates: vec![],
        };
        let rep = apply_dream_proposal_with_guardrails(&store, "gamma", &prop).unwrap();
        assert!(!rep.applied_memory_md);
        assert!(rep.written_topics.is_empty());
        assert_eq!(rep.rejected_reasons.len(), 3);
        assert!(rep.applied_handoff_md);
        assert!(rep.handoff_truncated);
        assert!(store.read_handoff("gamma").len() <= MAX_HANDOFF_CONTEXT_BYTES);
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn guardrail4_requires_real_bm_evidence_for_done_goal() {
        let (root, store) = temp_store("g4-goals");
        seed_bot(&store, "delta");

        // Pre-existing message BEFORE goal creation.
        let mut old_msg = BotMessage::new("delta", BotMessageKind::Proactive, "old report");
        old_msg.created_at_unix = 1000;
        let old_msg = store.append_message(&old_msg).unwrap();

        let mut goal = BotGoal::new("Ship release").unwrap();
        goal.created_at_unix = 2000;
        goal.updated_at_unix = 2000;
        let goal = store.create_goal("delta", goal).unwrap();

        // 1. Fabricated evidence ID -> rejected.
        let bad1 = DreamProposal {
            summary: "Fake done".into(),
            memory_md: None,
            memory_topics: vec![],
            handoff_md: None,
            goal_updates: vec![DreamGoalUpdate {
                goal_id: goal.id.clone(),
                action: DreamGoalAction::Done,
                note: "done".into(),
                evidence_message_id: Some("bm_doesnotexist".into()),
            }],
        };
        let r1 = apply_dream_proposal_with_guardrails(&store, "delta", &bad1).unwrap();
        assert!(r1.updated_goals.is_empty());
        assert_eq!(store.open_goal_count("delta"), 1);

        // 2. Old message predating goal creation -> rejected.
        let bad2 = DreamProposal {
            summary: "Stale evidence".into(),
            memory_md: None,
            memory_topics: vec![],
            handoff_md: None,
            goal_updates: vec![DreamGoalUpdate {
                goal_id: goal.id.clone(),
                action: DreamGoalAction::Done,
                note: "done".into(),
                evidence_message_id: Some(old_msg.id.clone()),
            }],
        };
        let r2 = apply_dream_proposal_with_guardrails(&store, "delta", &bad2).unwrap();
        assert!(r2.updated_goals.is_empty());
        assert_eq!(store.open_goal_count("delta"), 1);

        // 3. Real bm_* created after goal -> accepted!
        let mut real_msg =
            BotMessage::new("delta", BotMessageKind::Proactive, "Release 0.0.21 shipped!");
        real_msg.created_at_unix = 2500;
        let real_msg = store.append_message(&real_msg).unwrap();

        let good = DreamProposal {
            summary: "Verified completion".into(),
            memory_md: None,
            memory_topics: vec![],
            handoff_md: None,
            goal_updates: vec![DreamGoalUpdate {
                goal_id: goal.id.clone(),
                action: DreamGoalAction::Done,
                note: "Shipped cleanly".into(),
                evidence_message_id: Some(real_msg.id.clone()),
            }],
        };
        let r3 = apply_dream_proposal_with_guardrails(&store, "delta", &good).unwrap();
        assert_eq!(r3.updated_goals, vec![format!("{}:done", goal.id)]);
        assert_eq!(store.open_goal_count("delta"), 0);
        let closed = store.list_goals("delta", false);
        assert_eq!(closed[0].status, BotGoalStatus::Done);
        assert_eq!(closed[0].closed_by.as_deref(), Some("dreamer"));
        assert!(closed[0].note.starts_with("[dream] "));
        assert!(
            closed[0]
                .evidence
                .as_deref()
                .unwrap_or("")
                .contains(&real_msg.id)
        );
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn guardrail1_rolling_14_snapshots_and_guardrail5_atomic_lock() {
        let (root, store) = temp_store("g1-g5");
        seed_bot(&store, "eps");
        store.write_memory("eps", "# Mem\n").unwrap();

        for i in 0..17 {
            let prop = DreamProposal {
                summary: format!("Pass {i}"),
                memory_md: Some(format!("# Mem\nPass {i}\n")),
                memory_topics: vec![],
                handoff_md: None,
                goal_updates: vec![],
            };
            apply_dream_proposal_with_guardrails(&store, "eps", &prop).unwrap();
        }
        let snaps: Vec<_> = fs::read_dir(store.snapshots_dir("eps"))
            .unwrap()
            .flatten()
            .filter(|e| e.path().is_dir())
            .collect();
        assert_eq!(snaps.len(), 14, "must retain strictly 14 rolling snapshots");

        // Guardrail 5: active PID lock blocks concurrent acquire, drop releases, stale lock reclaimed.
        let pid = std::process::id();
        {
            let _g1 = DreamLockGuard::try_acquire_at(&store, "eps", pid, "s-d1", 10_000).unwrap();
            assert!(
                DreamLockGuard::try_acquire_at(&store, "eps", pid, "s-d2", 10_010).is_err(),
                "second concurrent lock must fail"
            );
            // After > 600s stale threshold -> reclaimed!
            let _g2 = DreamLockGuard::try_acquire_at(&store, "eps", pid, "s-d3", 10_700).unwrap();
            // Dropping _g1 must NOT unlink _g2's lock because token differs!
            drop(_g1);
            assert!(store.dream_lock_path("eps").is_file());
        }
        assert!(
            !store.dream_lock_path("eps").exists(),
            "dropping active lock must unlink .dream.lock"
        );
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn extractor_respects_36kb_budget_incremental_cursor_and_short_circuit() {
        let (root, store) = temp_store("extract");
        let sessions_dir = root.join("sessions");
        seed_bot(&store, "zeta");
        store.write_memory("zeta", "# Mem\nCompact.\n").unwrap();

        // Empty session + small memory + no stale goals -> Light short-circuits!
        let st0 = BotDreamState::default();
        let b0 = extract_dream_signal_bundle(
            &store,
            &sessions_dir,
            "zeta",
            "s-1",
            &st0,
            BotDreamMode::Light,
            5_000,
        )
        .unwrap();
        assert!(!b0.has_actionable_signal);
        assert_eq!(b0.new_events, 0);

        // Deep mode always actionable even with 0 new events.
        let b0_deep = extract_dream_signal_bundle(
            &store,
            &sessions_dir,
            "zeta",
            "s-1",
            &st0,
            BotDreamMode::Deep,
            5_000,
        )
        .unwrap();
        assert!(b0_deep.has_actionable_signal);

        // Write 80 noisy timeline turns (> 36 KB total) + tool calls with huge stdout.
        let mut items = Vec::new();
        for seq in 1..=80u64 {
            items.push(TimelineItem {
                seq,
                id: format!("it-{seq}"),
                ts: "2026-12-30T00:00:00Z".into(),
                kind: if seq % 3 == 0 {
                    TimelineItemKind::ToolCall {
                        tool_call_id: format!("tc-{seq}"),
                        worker_id: "main".into(),
                        name: "run_command".into(),
                        cmd: format!("cargo test --step {seq}"),
                        input: None,
                        output: Some("HUGE STDOUT ".repeat(500)),
                        exit_code: Some(0),
                        turn_id: Some(seq),
                        duration_ms: Some(12),
                        running: false,
                        waiting: false,
                        omitted_bytes: None,
                        meta: None,
                    }
                } else {
                    TimelineItemKind::UserMessage {
                        worker_id: "main".into(),
                        text: format!("Turn #{seq} detail: {}", "payload ".repeat(110)),
                        origin: None,
                        steering: false,
                        media: vec![],
                        sender: None,
                    }
                },
            });
        }
        write_timeline(&sessions_dir, "s-1", &items);

        let b1 = extract_dream_signal_bundle(
            &store,
            &sessions_dir,
            "zeta",
            "s-1",
            &st0,
            BotDreamMode::Light,
            5_000,
        )
        .unwrap();
        assert!(b1.has_actionable_signal);
        assert!(b1.payload_bytes <= DREAM_SIGNAL_MAX_BYTES);
        assert!(b1.truncated);
        assert_eq!(b1.latest_seq, 80);
        // Newest turn (#80) MUST be preserved!
        assert!(b1.prompt_payload.contains("Turn #80"));
        assert!(!b1.prompt_payload.contains("HUGE STDOUT"));
        // Verify tool fingerprints stay strictly <= 120 bytes.
        for line in b1.prompt_payload.lines() {
            if let Some(idx) = line.find("[tool:") {
                assert!(
                    line[idx..].len() <= MAX_DREAM_TOOL_FINGERPRINT_BYTES,
                    "tool fingerprint exceeded 120 B: {}",
                    &line[idx..]
                );
            }
        }

        // Incremental notes/*.md and messages.jsonl with exact bm_* IDs.
        let notes_dir = store.notes_dir("zeta");
        fs::create_dir_all(&notes_dir).unwrap();
        fs::write(notes_dir.join("2026-12-30.md"), "Found latency root cause in proxy.").unwrap();
        let mut bm = BotMessage::new("zeta", BotMessageKind::Proactive, "Deployed patch cleanly.");
        bm.created_at_unix = 5_050;
        let bm = store.append_message(&bm).unwrap();

        let st_mid = BotDreamState {
            last_dream_session_id: Some("s-1".into()),
            last_dream_seq: 80,
            last_dream_at_unix: 5_000,
            ..BotDreamState::default()
        };
        let b_inc = extract_dream_signal_bundle(
            &store,
            &sessions_dir,
            "zeta",
            "s-1",
            &st_mid,
            BotDreamMode::Light,
            5_100,
        )
        .unwrap();
        assert!(b_inc.has_actionable_signal);
        assert_eq!(b_inc.new_timeline_events, 0);
        assert_eq!(b_inc.new_bot_messages, 1);
        assert_eq!(b_inc.new_notes_count, 1);
        assert!(b_inc.prompt_payload.contains(&bm.id));
        assert!(b_inc.prompt_payload.contains("Found latency root cause"));

        // Advancing cursor to seq=80 and timestamp past both note mtime and bm yields 0 new events -> short-circuits!
        let st1 = BotDreamState {
            last_dream_session_id: Some("s-1".into()),
            last_dream_seq: 80,
            last_dream_at_unix: now_unix_secs() + 3600,
            ..BotDreamState::default()
        };
        let b2 = extract_dream_signal_bundle(
            &store,
            &sessions_dir,
            "zeta",
            "s-1",
            &st1,
            BotDreamMode::Light,
            5_100,
        )
        .unwrap();
        assert!(!b2.has_actionable_signal);
        assert_eq!(b2.new_events, 0);

        // Switching to a new session resets cursor to 0 automatically!
        write_timeline(&sessions_dir, "s-2", &items[..2]);
        let b3 = extract_dream_signal_bundle(
            &store,
            &sessions_dir,
            "zeta",
            "s-2",
            &st1,
            BotDreamMode::Light,
            5_200,
        )
        .unwrap();
        assert_eq!(b3.from_seq, 0);
        assert_eq!(b3.latest_seq, 2);
        assert_eq!(b3.new_timeline_events, 2);
        assert!(b3.has_actionable_signal);

        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn evaluate_decision_precedence_and_thresholds() {
        let policy = BotDreamPolicy::default();
        let state = BotDreamState::default();
        let now = 100_000i64;

        // Busy -> always None.
        let mut m = DreamIdleMetrics {
            bot_enabled: true,
            busy: true,
            supports_compact: true,
            session_id: Some("s-1".into()),
            last_context_tokens: Some(400_000),
            turn_count: 300,
            session_age_secs: 10 * 86_400,
            idle_secs: 3600,
            memory_bytes: 10_000,
            ..DreamIdleMetrics::default()
        };
        assert_eq!(
            evaluate_bot_dream_decision(&policy, &state, &m, now),
            BotDreamDecision::None
        );

        // Idle + 400K tokens -> DeepDreamAndRollover takes priority over IdleCompact and LightDream.
        m.busy = false;
        assert!(matches!(
            evaluate_bot_dream_decision(&policy, &state, &m, now),
            BotDreamDecision::DeepDreamAndRollover { .. }
        ));

        // 220K tokens + idle 15m -> IdleCompact.
        m.last_context_tokens = Some(220_000);
        m.turn_count = 10;
        m.session_age_secs = 3600;
        m.idle_secs = 900;
        m.memory_bytes = 1000;
        assert!(matches!(
            evaluate_bot_dream_decision(&policy, &state, &m, now),
            BotDreamDecision::IdleCompact { .. }
        ));

        // During compact cooldown (< 2h), 230K (+10K) does NOT retrigger, 260K (+40K) DOES retrigger!
        let compacted_state = BotDreamState {
            last_compact_at_unix: now - 600,
            last_compact_tokens: Some(220_000),
            ..BotDreamState::default()
        };
        m.last_context_tokens = Some(230_000);
        assert_eq!(
            evaluate_bot_dream_decision(&policy, &compacted_state, &m, now),
            BotDreamDecision::None
        );
        m.last_context_tokens = Some(260_000);
        assert!(matches!(
            evaluate_bot_dream_decision(&policy, &compacted_state, &m, now),
            BotDreamDecision::IdleCompact { .. }
        ));

        // 50K tokens, idle 30m, 4 turns -> LightDream.
        m.last_context_tokens = Some(50_000);
        m.turn_count = 4;
        m.idle_secs = 1_800;
        assert!(matches!(
            evaluate_bot_dream_decision(&policy, &state, &m, now),
            BotDreamDecision::LightDream { .. }
        ));
    }
}
