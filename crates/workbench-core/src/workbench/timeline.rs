//! Canonical UI-agnostic session timeline projection (`TimelineProjection`).
//!
//! Wire DTOs (`TimelineItem`, `TimelineItemKind`, `TimelinePatch`, `TimelineSnapshot`,
//! `DeltaField`, `NoticeSeverity`) live in `workbench-proto` and are re-exported here.

use std::collections::{BTreeMap, HashMap};
use std::fs::{self, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use crate::session::{AcpTurnMeta, now_rfc3339};
use crate::wal_view::ReplayEntry;
pub use workbench_proto::timeline::{
    DEFAULT_BOT_PURE_LIMIT_ITEMS, DeltaField, NoticeSeverity, SnapshotOptions, TimelineHistoryPage,
    TimelineItem, TimelineItemKind, TimelineMedia, TimelinePatch, TimelineSnapshot, TimelineView,
    filter_patches_for_view, is_bot_pure_item,
};

/// Crash-safe append-only journal persisting a bounded recent tail of live timeline state
/// (tool calls, reasoning, partial/interrupted turns, and messages) for sessions without a
/// native `main.wal.jsonl` (in particular live ACP sessions).
pub const TIMELINE_JOURNAL_FILE: &str = "timeline.jsonl";

/// Maximum recent user turns retained when compacting `timeline.jsonl` on disk.
pub const MAX_JOURNAL_TURNS: usize = 80;
/// Maximum persisted tool output size per card in `timeline.jsonl` (32 KiB).
const MAX_JOURNAL_TOOL_OUTPUT_BYTES: usize = 32 * 1024;
/// Auto-compact `timeline.jsonl` once it exceeds this many lines or bytes.
const JOURNAL_COMPACT_LINES: usize = 400;
const JOURNAL_COMPACT_BYTES: u64 = 2 * 1024 * 1024;

const STREAM_CHECKPOINT_INTERVAL: Duration = Duration::from_millis(1500);
const STREAM_CHECKPOINT_BYTES: usize = 512;

/// Asynchronous disk write command emitted by [`TimelineProjection`] when backed by a
/// non-blocking host disk-writer thread (zero filesystem syscalls under engine mutexes).
#[derive(Debug, Clone)]
pub enum JournalWriteOp {
    Append {
        path: PathBuf,
        line: String,
    },
    Reset {
        path: PathBuf,
        line: String,
    },
    CompactIfOversized {
        path: PathBuf,
        line: String,
        threshold_bytes: u64,
    },
    /// Drop any cached file handle for `path` (e.g. after session eviction, deletion, or
    /// synchronous journal compaction during hydration) so appends never target an unlinked inode.
    Close {
        path: PathBuf,
    },
}

/// In-memory canonical timeline projection for one session.
#[derive(Debug, Default, Clone)]
pub struct TimelineProjection {
    seq: u64,
    next_item_num: u64,
    items: Vec<TimelineItem>,
    /// Active streaming reasoning item index per worker.
    active_reasoning: BTreeMap<String, usize>,
    /// Active streaming assistant text item index per worker.
    active_assistant: BTreeMap<String, usize>,
    /// Running tool item index by `(worker_id, tool_call_id)`.
    active_tools: BTreeMap<(String, String), usize>,
    /// Optional crash-safe local journal path (`<session_dir>/timeline.jsonl`).
    journal_path: Option<PathBuf>,
    /// Optional async writer channel offloading journal appends/compactions off the hot pump lock.
    journal_sink: Option<mpsc::Sender<JournalWriteOp>>,
    /// Periodic checkpoint watermarks for streaming items `(last_flush_at, flushed_bytes)`.
    stream_checkpoints: BTreeMap<String, (Instant, usize)>,
}

impl TimelineProjection {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn seq(&self) -> u64 {
        self.seq
    }

    pub fn items(&self) -> &[TimelineItem] {
        &self.items
    }

    /// Attach a local append-only `timeline.jsonl` journal without modifying current items.
    pub fn attach_journal(&mut self, path: PathBuf) {
        self.journal_path = Some(path);
    }

    /// Offload all subsequent `timeline.jsonl` appends/resets to an asynchronous disk writer.
    pub fn set_journal_sink(&mut self, sink: mpsc::Sender<JournalWriteOp>) {
        if let Some(ref path) = self.journal_path {
            let _ = sink.send(JournalWriteOp::Close { path: path.clone() });
        }
        self.journal_sink = Some(sink);
    }

    /// Hydrate this projection from an existing `timeline.jsonl` journal (if present) and
    /// attach `path` for subsequent writes. Tolerates a truncated final line caused by `SIGKILL`
    /// and normalizes leftover in-flight `streaming`/`running` flags to `false`.
    ///
    /// Returns `true` when at least one historical timeline item was restored.
    pub fn hydrate_from_journal(&mut self, path: &Path) -> bool {
        self.journal_path = Some(path.to_path_buf());
        let Ok(file) = fs::File::open(path) else {
            return false;
        };
        let reader = BufReader::new(file);
        let mut items: Vec<TimelineItem> = Vec::new();
        let mut idx_by_id: HashMap<String, usize> = HashMap::new();
        let mut max_seq: u64 = 0;
        let mut line_count: usize = 0;

        for line in reader.lines() {
            let Ok(raw) = line else {
                break;
            };
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                continue;
            }
            line_count = line_count.saturating_add(1);
            let Ok(patch) = serde_json::from_str::<TimelinePatch>(trimmed) else {
                // Ignore a partially written trailing line after an abrupt crash/SIGKILL.
                continue;
            };
            apply_patch_to_vec(&mut items, &mut idx_by_id, &mut max_seq, patch);
        }

        if items.is_empty() {
            return false;
        }

        let mut max_id_num: u64 = 0;
        for item in &mut items {
            if let Some(num) = parse_item_id_suffix(&item.id) {
                max_id_num = max_id_num.max(num);
            }
            max_seq = max_seq.max(item.seq);
            match &mut item.kind {
                TimelineItemKind::Reasoning { streaming, .. }
                | TimelineItemKind::AssistantMessage { streaming, .. } => {
                    *streaming = false;
                }
                TimelineItemKind::ToolCall {
                    name,
                    cmd,
                    input,
                    output,
                    running,
                    waiting,
                    meta,
                    ..
                } => {
                    *running = false;
                    *waiting = false;
                    *meta = Some(Box::new(workbench_proto::tool_norm::normalize_tool_call(
                        name,
                        cmd,
                        input.as_deref(),
                    )));
                    if meta
                        .as_ref()
                        .is_some_and(|m| m.category == workbench_proto::ToolCategory::Commands)
                        && let Some(raw_out) = output.as_deref()
                    {
                        let unwrapped = workbench_proto::tool_norm::unwrap_shell_output(raw_out);
                        if unwrapped != raw_out {
                            *output = Some(unwrapped);
                        }
                    }
                }
                _ => {}
            }
        }

        self.items = items;
        self.seq = max_seq;
        self.next_item_num = self.next_item_num.max(max_id_num);
        self.active_reasoning.clear();
        self.active_assistant.clear();
        self.active_tools.clear();
        self.stream_checkpoints.clear();

        let file_bytes = fs::metadata(path).map(|m| m.len()).unwrap_or(0);
        if line_count > JOURNAL_COMPACT_LINES || file_bytes > JOURNAL_COMPACT_BYTES {
            self.compact_journal(MAX_JOURNAL_TURNS);
        }
        true
    }

    /// Atomically compact `timeline.jsonl` down to at most the last `max_turns` user turns
    /// (with capped tool outputs) when the journal file has grown past compaction thresholds.
    pub fn compact_journal_if_needed(&self) {
        let Some(ref path) = self.journal_path else {
            return;
        };
        if let Some(ref sink) = self.journal_sink {
            let bounded = bound_items_for_journal(&self.items, MAX_JOURNAL_TURNS);
            let reset = TimelinePatch::Reset {
                seq: self.seq,
                items: bounded,
            };
            if let Ok(mut line) = serde_json::to_string(&reset) {
                line.push('\n');
                let _ = sink.send(JournalWriteOp::CompactIfOversized {
                    path: path.clone(),
                    line,
                    threshold_bytes: JOURNAL_COMPACT_BYTES,
                });
            }
            return;
        }
        let file_bytes = fs::metadata(path).map(|m| m.len()).unwrap_or(0);
        if file_bytes > JOURNAL_COMPACT_BYTES {
            self.compact_journal(MAX_JOURNAL_TURNS);
        }
    }

    /// Atomically rewrite `timeline.jsonl` to a single bounded `Reset` frame containing at most
    /// the last `max_turns` user turns and capped tool outputs.
    pub fn compact_journal(&self, max_turns: usize) {
        if self.journal_path.is_none() {
            return;
        }
        let bounded = bound_items_for_journal(&self.items, max_turns);
        let reset = TimelinePatch::Reset {
            seq: self.seq,
            items: bounded,
        };
        self.write_reset_atomic(&reset);
    }

    fn write_reset_atomic(&self, reset: &TimelinePatch) {
        let Some(ref path) = self.journal_path else {
            return;
        };
        let Ok(mut line) = serde_json::to_string(reset) else {
            return;
        };
        line.push('\n');
        if let Some(ref sink) = self.journal_sink {
            let _ = sink.send(JournalWriteOp::Reset {
                path: path.clone(),
                line,
            });
            return;
        }
        if let Some(parent) = path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let tmp = path.with_extension("jsonl.tmp");
        if let Ok(mut f) = fs::File::create(&tmp)
            && f.write_all(line.as_bytes()).is_ok()
            && f.flush().is_ok()
        {
            let _ = fs::rename(&tmp, path);
        }
    }

    fn persist_patch(&self, patch: &TimelinePatch) {
        let Some(ref path) = self.journal_path else {
            return;
        };
        if let TimelinePatch::Reset { seq, items } = patch {
            let bounded = TimelinePatch::Reset {
                seq: *seq,
                items: bound_items_for_journal(items, MAX_JOURNAL_TURNS),
            };
            self.write_reset_atomic(&bounded);
            return;
        }
        let sanitized = sanitize_patch_for_journal(patch);
        let Ok(mut line) = serde_json::to_string(&sanitized) else {
            return;
        };
        line.push('\n');
        if let Some(ref sink) = self.journal_sink {
            let _ = sink.send(JournalWriteOp::Append {
                path: path.clone(),
                line,
            });
            return;
        }
        if let Some(parent) = path.parent()
            && !parent.exists()
        {
            let _ = fs::create_dir_all(parent);
        }
        if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(path) {
            let _ = f.write_all(line.as_bytes());
        }
    }

    fn maybe_checkpoint_stream(&mut self, id: &str, idx: usize, cur_len: usize) {
        if self.journal_path.is_none() {
            return;
        }
        let now = Instant::now();
        let should_flush = match self.stream_checkpoints.get(id) {
            Some(&(last_ts, last_len)) => {
                cur_len >= last_len.saturating_add(STREAM_CHECKPOINT_BYTES)
                    || now.duration_since(last_ts) >= STREAM_CHECKPOINT_INTERVAL
            }
            None => cur_len >= STREAM_CHECKPOINT_BYTES,
        };
        if should_flush && let Some(item) = self.items.get(idx).cloned() {
            self.stream_checkpoints
                .insert(id.to_owned(), (now, cur_len));
            self.persist_patch(&TimelinePatch::Append { item });
        }
    }

    pub fn snapshot(&self) -> TimelineSnapshot {
        TimelineSnapshot {
            seq: self.seq,
            total_items: self.items.len(),
            truncated: false,
            view: TimelineView::Full,
            items: self.items.clone(),
        }
    }

    /// Return a tail-windowed snapshot containing at most `limit_turns` recent user turns
    /// (plus all trailing items after the Nth-from-last `UserMessage`), keeping large session
    /// reconnects sub-millisecond.
    pub fn snapshot_limited(&self, limit_turns: Option<usize>) -> TimelineSnapshot {
        self.snapshot_with_options(SnapshotOptions {
            limit_turns,
            limit_items: None,
            slim: false,
            view: TimelineView::Full,
        })
    }

    /// Return a tail-windowed and optionally slimmed/filtered snapshot of the timeline.
    pub fn snapshot_with_options(&self, opts: SnapshotOptions) -> TimelineSnapshot {
        if opts.view == TimelineView::BotPure {
            let filtered: Vec<TimelineItem> = self
                .items
                .iter()
                .filter(|it| is_bot_pure_item(it))
                .cloned()
                .collect();
            let total_items = filtered.len();
            let cap = opts
                .limit_items
                .filter(|&n| n > 0)
                .unwrap_or(DEFAULT_BOT_PURE_LIMIT_ITEMS);
            let start_idx = total_items.saturating_sub(cap);
            return TimelineSnapshot {
                seq: self.seq,
                total_items,
                truncated: start_idx > 0,
                view: TimelineView::BotPure,
                items: filtered[start_idx..].to_vec(),
            };
        }
        let total_items = self.items.len();
        let start_idx =
            compute_window_start(&self.items, total_items, opts.limit_turns, opts.limit_items);
        let items = project_items(&self.items[start_idx..], opts.slim);
        TimelineSnapshot {
            seq: self.seq,
            total_items,
            truncated: start_idx > 0,
            view: TimelineView::Full,
            items,
        }
    }

    /// Return one backward-paginated slice of items strictly before `before_id` (or the tail if
    /// `before_id` is `None`).
    pub fn history_before(
        &self,
        session_id: &str,
        before_id: Option<&str>,
        opts: SnapshotOptions,
    ) -> TimelineHistoryPage {
        if opts.view == TimelineView::BotPure {
            let filtered: Vec<TimelineItem> = self
                .items
                .iter()
                .filter(|it| is_bot_pure_item(it))
                .cloned()
                .collect();
            let total_items = filtered.len();
            let end_idx = match before_id {
                Some(id) => match filtered.iter().position(|it| it.id == id) {
                    Some(idx) => idx,
                    None => {
                        return TimelineHistoryPage {
                            session_id: session_id.to_owned(),
                            items: Vec::new(),
                            total_items,
                            has_more: false,
                        };
                    }
                },
                None => total_items,
            };
            let cap = opts
                .limit_items
                .filter(|&n| n > 0)
                .unwrap_or(DEFAULT_BOT_PURE_LIMIT_ITEMS);
            let start_idx = end_idx.saturating_sub(cap);
            return TimelineHistoryPage {
                session_id: session_id.to_owned(),
                items: filtered[start_idx..end_idx].to_vec(),
                total_items,
                has_more: start_idx > 0,
            };
        }
        let total_items = self.items.len();
        let end_idx = match before_id {
            Some(id) => match self.items.iter().position(|it| it.id == id) {
                Some(idx) => idx,
                None => {
                    return TimelineHistoryPage {
                        session_id: session_id.to_owned(),
                        items: Vec::new(),
                        total_items,
                        has_more: false,
                    };
                }
            },
            None => total_items,
        };
        let start_idx =
            compute_window_start(&self.items, end_idx, opts.limit_turns, opts.limit_items);
        let items = project_items(&self.items[start_idx..end_idx], opts.slim);
        TimelineHistoryPage {
            session_id: session_id.to_owned(),
            items,
            total_items,
            has_more: start_idx > 0,
        }
    }

    /// Fetch the full, un-slimmed [`TimelineItem`] by its stable `id` (used for lazy hydration).
    pub fn get_item(&self, item_id: &str) -> Option<TimelineItem> {
        self.items.iter().find(|it| it.id == item_id).cloned()
    }

    fn bump_seq(&mut self) -> u64 {
        self.seq = self.seq.saturating_add(1);
        self.seq
    }

    fn next_id(&mut self, prefix: &str) -> String {
        self.next_item_num = self.next_item_num.saturating_add(1);
        format!("{prefix}-{}", self.next_item_num)
    }

    fn append_item(&mut self, id: String, kind: TimelineItemKind) -> (usize, TimelinePatch) {
        let (idx, patch) = self.append_item_inner(id, kind, true);
        (idx, patch)
    }

    fn append_item_inner(
        &mut self,
        id: String,
        kind: TimelineItemKind,
        persist: bool,
    ) -> (usize, TimelinePatch) {
        let seq = self.bump_seq();
        let item = TimelineItem {
            seq,
            id,
            ts: now_rfc3339(),
            kind,
        };
        let idx = self.items.len();
        self.items.push(item.clone());
        let patch = TimelinePatch::Append { item };
        if persist {
            self.persist_patch(&patch);
        }
        (idx, patch)
    }

    /// Append a first-class explicit `BotSay` item into the session timeline (deduped by
    /// `message_id`), persisted to `timeline.jsonl` and returned as a live `TimelinePatch`.
    pub fn push_bot_say(
        &mut self,
        message_id: String,
        text: String,
        title: Option<String>,
        level: Option<String>,
        goal_id: Option<String>,
        ts_override: Option<String>,
    ) -> Option<TimelinePatch> {
        if self.items.iter().any(|it| {
            matches!(
                &it.kind,
                TimelineItemKind::BotSay { message_id: existing, .. } if existing == &message_id
            )
        }) {
            return None;
        }
        let seq = self.bump_seq();
        let ts = ts_override
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(now_rfc3339);
        let item = TimelineItem {
            seq,
            id: format!("botmsg-{message_id}"),
            ts,
            kind: TimelineItemKind::BotSay {
                message_id,
                text,
                title,
                level,
                goal_id,
            },
        };
        self.items.push(item.clone());
        let patch = TimelinePatch::Append { item };
        self.persist_patch(&patch);
        Some(patch)
    }

    /// Idempotently backfill legacy `messages.jsonl` records into this timeline in chronological
    /// order and atomically rewrite `timeline.jsonl` on disk.
    ///
    /// - `pre_shift`: historical items predating this session (e.g. legacy pre-rollover archive).
    /// - `in_shift`: items belonging to this session (interleaved with `self.items` via a stable
    ///   two-pointer timestamp merge that preserves exact existing order and favors existing items
    ///   on equal timestamps).
    ///
    /// Returns the number of newly inserted items (`0` when already backfilled / no-op).
    pub fn backfill_bot_pure_items(
        &mut self,
        pre_shift: Vec<TimelineItem>,
        in_shift: Vec<TimelineItem>,
    ) -> usize {
        use std::collections::HashSet;

        if pre_shift.is_empty() && in_shift.is_empty() {
            return 0;
        }

        let mut seen_ids: HashSet<String> = self.items.iter().map(|it| it.id.clone()).collect();
        let mut seen_bot_say: HashSet<String> = HashSet::new();
        let mut seen_rollover_from: HashSet<String> = HashSet::new();
        for it in &self.items {
            match &it.kind {
                TimelineItemKind::BotSay { message_id, .. } => {
                    seen_bot_say.insert(message_id.clone());
                }
                TimelineItemKind::BotRollover {
                    from_session_id, ..
                } if !from_session_id.is_empty() => {
                    seen_rollover_from.insert(from_session_id.clone());
                }
                _ => {}
            }
        }

        let mut keep = |it: TimelineItem| -> Option<TimelineItem> {
            match &it.kind {
                TimelineItemKind::BotSay { message_id, .. } => {
                    if !seen_bot_say.insert(message_id.clone()) {
                        return None;
                    }
                }
                TimelineItemKind::BotRollover {
                    from_session_id, ..
                } if !from_session_id.is_empty() => {
                    if !seen_rollover_from.insert(from_session_id.clone()) {
                        return None;
                    }
                }
                _ => {}
            }
            if !seen_ids.insert(it.id.clone()) {
                return None;
            }
            Some(it)
        };

        let fresh_pre: Vec<TimelineItem> = pre_shift.into_iter().filter_map(&mut keep).collect();
        let fresh_in: Vec<TimelineItem> = in_shift.into_iter().filter_map(&mut keep).collect();
        let inserted = fresh_pre.len() + fresh_in.len();
        if inserted == 0 {
            return 0;
        }

        // Preserve any active live item IDs so we can remap indices after inserting.
        let active_reasoning_ids: Vec<(String, String)> = self
            .active_reasoning
            .iter()
            .filter_map(|(w, &idx)| self.items.get(idx).map(|it| (w.clone(), it.id.clone())))
            .collect();
        let active_assistant_ids: Vec<(String, String)> = self
            .active_assistant
            .iter()
            .filter_map(|(w, &idx)| self.items.get(idx).map(|it| (w.clone(), it.id.clone())))
            .collect();
        let active_tool_ids: Vec<((String, String), String)> = self
            .active_tools
            .iter()
            .filter_map(|(k, &idx)| self.items.get(idx).map(|it| (k.clone(), it.id.clone())))
            .collect();

        let existing = std::mem::take(&mut self.items);
        let mut merged = Vec::with_capacity(fresh_pre.len() + existing.len() + fresh_in.len());
        merged.extend(fresh_pre);

        if fresh_in.is_empty() {
            merged.extend(existing);
        } else if existing.is_empty() {
            merged.extend(fresh_in);
        } else {
            let ex_ts: Vec<i64> = existing.iter().map(|it| parse_ts_millis(&it.ts)).collect();
            let in_ts: Vec<i64> = fresh_in.iter().map(|it| parse_ts_millis(&it.ts)).collect();
            let (mut i, mut j) = (0usize, 0usize);
            while i < existing.len() && j < fresh_in.len() {
                if ex_ts[i] <= in_ts[j] {
                    merged.push(existing[i].clone());
                    i += 1;
                } else {
                    merged.push(fresh_in[j].clone());
                    j += 1;
                }
            }
            merged.extend(existing.into_iter().skip(i));
            merged.extend(fresh_in.into_iter().skip(j));
        }

        // Assign clean monotonic `seq` values (keeping existing seq >= prior max).
        let mut next_seq: u64 = 0;
        for it in &mut merged {
            next_seq = next_seq.saturating_add(1).max(it.seq);
            it.seq = next_seq;
        }
        self.seq = self.seq.max(next_seq);
        self.items = merged;

        // Rebuild live active indices in case backfill ran while a turn was streaming.
        self.active_reasoning.clear();
        self.active_assistant.clear();
        self.active_tools.clear();
        if !active_reasoning_ids.is_empty()
            || !active_assistant_ids.is_empty()
            || !active_tool_ids.is_empty()
        {
            let pos: HashMap<&str, usize> = self
                .items
                .iter()
                .enumerate()
                .map(|(idx, it)| (it.id.as_str(), idx))
                .collect();
            for (w, id) in active_reasoning_ids {
                if let Some(&idx) = pos.get(id.as_str()) {
                    self.active_reasoning.insert(w, idx);
                }
            }
            for (w, id) in active_assistant_ids {
                if let Some(&idx) = pos.get(id.as_str()) {
                    self.active_assistant.insert(w, idx);
                }
            }
            for (k, id) in active_tool_ids {
                if let Some(&idx) = pos.get(id.as_str()) {
                    self.active_tools.insert(k, idx);
                }
            }
        }

        // Atomically rewrite `timeline.jsonl` so backfilled items are immediately durable.
        self.compact_journal(MAX_JOURNAL_TURNS);
        inserted
    }

    /// Append a first-class `BotRollover` shift-handoff divider linking to `from_session_id`.
    pub fn push_bot_rollover(
        &mut self,
        from_session_id: String,
        note: Option<String>,
    ) -> TimelinePatch {
        let id = self.next_id("rollover");
        let (_, patch) = self.append_item(
            id,
            TimelineItemKind::BotRollover {
                from_session_id,
                note,
            },
        );
        patch
    }

    /// Clear the timeline and emit a `Reset` patch.
    pub fn clear(&mut self) -> TimelinePatch {
        self.items.clear();
        self.active_reasoning.clear();
        self.active_assistant.clear();
        self.active_tools.clear();
        self.stream_checkpoints.clear();
        let seq = self.bump_seq();
        let patch = TimelinePatch::Reset {
            seq,
            items: Vec::new(),
        };
        self.persist_patch(&patch);
        patch
    }

    /// Replace the timeline with historical WAL replay entries.
    pub fn seed_from_wal_replay(
        &mut self,
        worker_id: &str,
        entries: &[ReplayEntry],
    ) -> TimelinePatch {
        self.items.clear();
        self.active_reasoning.clear();
        self.active_assistant.clear();
        self.active_tools.clear();
        for entry in entries {
            match entry {
                ReplayEntry::User { text, origin } => {
                    let id = self.next_id("msg");
                    self.append_item(
                        id,
                        TimelineItemKind::UserMessage {
                            worker_id: worker_id.to_owned(),
                            text: text.clone(),
                            origin: origin.clone(),
                            steering: false,
                            media: Vec::new(),
                        },
                    );
                }
                ReplayEntry::Thought { text } => {
                    let id = self.next_id("reason");
                    self.append_item(
                        id,
                        TimelineItemKind::Reasoning {
                            worker_id: worker_id.to_owned(),
                            text: text.clone(),
                            streaming: false,
                            omitted_bytes: None,
                        },
                    );
                }
                ReplayEntry::Assistant {
                    text,
                    input_tokens,
                    output_tokens,
                } => {
                    let id = self.next_id("msg");
                    self.append_item(
                        id,
                        TimelineItemKind::AssistantMessage {
                            worker_id: worker_id.to_owned(),
                            text: text.clone(),
                            streaming: false,
                            model: None,
                            provider: None,
                            input_tokens: *input_tokens,
                            output_tokens: *output_tokens,
                        },
                    );
                }
                ReplayEntry::Tool {
                    name,
                    cmd,
                    exit_code,
                    output,
                } => {
                    let id = self.next_id("tool");
                    let meta = Some(Box::new(workbench_proto::tool_norm::normalize_tool_call(
                        name, cmd, None,
                    )));
                    let clean_output = output.as_deref().map(|raw| {
                        if meta
                            .as_ref()
                            .is_some_and(|m| m.category == workbench_proto::ToolCategory::Commands)
                        {
                            workbench_proto::tool_norm::unwrap_shell_output(raw)
                        } else {
                            raw.to_owned()
                        }
                    });
                    self.append_item(
                        id.clone(),
                        TimelineItemKind::ToolCall {
                            tool_call_id: id,
                            worker_id: worker_id.to_owned(),
                            name: name.clone(),
                            cmd: cmd.clone(),
                            input: None,
                            output: clean_output,
                            exit_code: *exit_code,
                            turn_id: None,
                            duration_ms: None,
                            running: false,
                            waiting: false,
                            omitted_bytes: None,
                            meta,
                        },
                    );
                }
                ReplayEntry::Fold {
                    from_turn,
                    to_turn,
                    summary,
                } => {
                    let id = self.next_id("fold");
                    self.append_item(
                        id,
                        TimelineItemKind::Fold {
                            worker_id: worker_id.to_owned(),
                            from_turn: *from_turn,
                            to_turn: *to_turn,
                            summary: summary.clone(),
                        },
                    );
                }
                ReplayEntry::Compact { summary } => {
                    let id = self.next_id("compact");
                    self.append_item(
                        id,
                        TimelineItemKind::Compact {
                            worker_id: worker_id.to_owned(),
                            reason: summary.clone(),
                            checkpoint_turn: 0,
                            ctx_pct: None,
                        },
                    );
                }
            }
        }
        let seq = self.bump_seq();
        TimelinePatch::Reset {
            seq,
            items: self.items.clone(),
        }
    }

    /// Replace the timeline with ACP `session/load` replay messages (`(role, text)`).
    pub fn seed_from_acp_replay(
        &mut self,
        worker_id: &str,
        messages: &[(String, String)],
    ) -> TimelinePatch {
        self.seed_from_acp_replay_inner(worker_id, messages, false)
    }

    /// Seed the timeline with ACP `session/load` replay messages (`(role, text)`) while
    /// preserving any live messages/notices that arrived before `session/load` finished.
    pub fn seed_from_acp_replay_preserving_live(
        &mut self,
        worker_id: &str,
        messages: &[(String, String)],
    ) -> TimelinePatch {
        self.seed_from_acp_replay_inner(worker_id, messages, true)
    }

    fn seed_from_acp_replay_inner(
        &mut self,
        worker_id: &str,
        messages: &[(String, String)],
        preserve_live: bool,
    ) -> TimelinePatch {
        let existing_live = if preserve_live {
            std::mem::take(&mut self.items)
        } else {
            self.items.clear();
            Vec::new()
        };
        let old_reasoning = std::mem::take(&mut self.active_reasoning);
        let old_assistant = std::mem::take(&mut self.active_assistant);
        let old_tools = std::mem::take(&mut self.active_tools);

        for (role, text) in messages {
            let (prefix, kind) = build_replay_item_kind(worker_id, role, text);
            let id = self.next_id(prefix);
            self.append_item_inner(id, kind, false);
        }

        let offset = self.items.len();
        if !existing_live.is_empty() {
            self.items.extend(existing_live);
            for (w, idx) in old_reasoning {
                self.active_reasoning.insert(w, idx + offset);
            }
            for (w, idx) in old_assistant {
                self.active_assistant.insert(w, idx + offset);
            }
            for (k, idx) in old_tools {
                self.active_tools.insert(k, idx + offset);
            }
        }

        let seq = self.bump_seq();
        let patch = TimelinePatch::Reset {
            seq,
            items: self.items.clone(),
        };
        self.persist_patch(&patch);
        patch
    }

    /// Merge only genuinely newer turns from ACP `session/load` onto an already-hydrated local
    /// `timeline.jsonl` (for example, when turns were added outside `anix-agent` or before a cold
    /// journal reopen), without disturbing existing local tool calls, reasoning, or interrupted
    /// turns.
    ///
    /// Critical ordering invariant: when a newly submitted live user prompt woke up a slept ACP
    /// worker before `session/load` finished, that unanswered live prompt already sits at the tail
    /// of `self.items` while `session/load` only contains history strictly *before* it. We strip
    /// the unanswered live tail for anchor matching, splice the older replayed turns *before* the
    /// live tail, shift active stream/tool indices, and emit a `Reset` patch so every UI and
    /// journal stays in exact chronological order.
    pub fn merge_acp_replay_tail(
        &mut self,
        worker_id: &str,
        messages: &[(String, String)],
    ) -> Vec<TimelinePatch> {
        let local_users: Vec<(usize, String)> = self
            .items
            .iter()
            .enumerate()
            .filter_map(|(idx, it)| match &it.kind {
                TimelineItemKind::UserMessage {
                    worker_id: wid,
                    text,
                    ..
                } if wid == worker_id => Some((idx, normalize_replay_user_text(text))),
                _ => None,
            })
            .collect();
        let replay_users: Vec<(usize, String)> = messages
            .iter()
            .enumerate()
            .filter(|(_, (role, _))| role == "user")
            .map(|(i, (_, text))| (i, normalize_replay_user_text(text)))
            .collect();
        if replay_users.is_empty() {
            return Vec::new();
        }

        let replay_texts: Vec<&str> = replay_users.iter().map(|(_, t)| t.as_str()).collect();

        // Always detect unanswered live prompt(s) sitting strictly after the last settled
        // response (`AssistantMessage`/`Reasoning`/`ToolCall`/`Compact`) for `worker_id` FIRST.
        // Matching against the full local user list before separating pending prompts can hit an
        // earlier occurrence of a repeated short prompt (e.g. `"now"`, `"ok"`, `"继续"`) via a
        // 1-item anchor and re-append already-settled historical turns *after* the live prompt.
        let last_settled_idx = self.items.iter().rposition(|it| match &it.kind {
            TimelineItemKind::AssistantMessage { worker_id: wid, .. }
            | TimelineItemKind::Reasoning { worker_id: wid, .. }
            | TimelineItemKind::ToolCall { worker_id: wid, .. }
            | TimelineItemKind::Compact { worker_id: wid, .. } => wid == worker_id,
            _ => false,
        });
        let tail_search_from = last_settled_idx.map_or(0, |i| i + 1);
        let first_unanswered_user_idx = self.items[tail_search_from..]
            .iter()
            .position(|it| {
                matches!(
                    &it.kind,
                    TimelineItemKind::UserMessage { worker_id: wid, .. } if wid == worker_id
                )
            })
            .map(|rel| tail_search_from + rel);

        let split_idx = match first_unanswered_user_idx {
            Some(u_idx) => {
                // Keep any custom-command / skill notice immediately preceding the live prompt
                // attached to the live prompt tail.
                if u_idx > tail_search_from
                    && matches!(
                        &self.items[u_idx - 1].kind,
                        TimelineItemKind::Notice {
                            severity: NoticeSeverity::Info,
                            worker_id: Some(wid),
                            text,
                        } if wid == worker_id
                            && (text.starts_with("running custom command ")
                                || text.starts_with("invoking skill "))
                    )
                {
                    u_idx - 1
                } else {
                    u_idx
                }
            }
            None => self.items.len(),
        };

        let settled_local_texts: Vec<&str> = local_users
            .iter()
            .filter(|(idx, _)| *idx < split_idx)
            .map(|(_, t)| t.as_str())
            .collect();
        let pending_local_texts: Vec<&str> = local_users
            .iter()
            .filter(|(idx, _)| *idx >= split_idx)
            .map(|(_, t)| t.as_str())
            .collect();

        // Anchor the settled local history into `replay_texts`.
        let settled_end: usize = if settled_local_texts.is_empty() {
            0
        } else if let Some(end) = match_trailing_user_anchor(&settled_local_texts, &replay_texts) {
            end
        } else if let Some(end) =
            match_settled_anchor_with_walkback(&settled_local_texts, &replay_texts)
        {
            end
        } else if settled_local_texts.len() < MAX_JOURNAL_TURNS
            && replay_users.len() > settled_local_texts.len()
        {
            settled_local_texts.len()
        } else {
            return Vec::new();
        };

        if settled_end >= replay_users.len() {
            return Vec::new();
        }

        // If any unanswered trailing local prompt(s) already appear immediately after
        // `settled_end` in `replay_texts` (e.g. reopening after a crash followed by external CLI
        // turns), append only the genuinely newer turns after them; otherwise splice the missing
        // historical turns *before* the live prompt tail (`split_idx`).
        let (insert_idx, start_user_idx) = if pending_local_texts.is_empty() {
            (self.items.len(), settled_end)
        } else if replay_texts
            .get(settled_end..settled_end + pending_local_texts.len())
            .is_some_and(|slice| slice == pending_local_texts.as_slice())
        {
            (self.items.len(), settled_end + pending_local_texts.len())
        } else {
            (split_idx, settled_end)
        };

        if start_user_idx >= replay_users.len() {
            return Vec::new();
        }
        let start_idx = replay_users[start_user_idx].0;
        let to_insert = &messages[start_idx..];
        if to_insert.is_empty() {
            return Vec::new();
        }

        if insert_idx >= self.items.len() {
            let mut patches = Vec::new();
            for (role, text) in to_insert {
                let (prefix, kind) = build_replay_item_kind(worker_id, role, text);
                let id = self.next_id(prefix);
                let (_, patch) = self.append_item(id, kind);
                patches.push(patch);
            }
            return patches;
        }

        // Splice historical replay items *before* the trailing live prompt(s), shift active
        // indices for any live items that moved right, and emit a single atomic `Reset`.
        let trailing_live = self.items.split_off(insert_idx);
        for (role, text) in to_insert {
            let (prefix, kind) = build_replay_item_kind(worker_id, role, text);
            let id = self.next_id(prefix);
            self.append_item_inner(id, kind, false);
        }
        let inserted = self.items.len().saturating_sub(insert_idx);
        self.items.extend(trailing_live);
        if inserted > 0 {
            for idx in self.active_reasoning.values_mut() {
                if *idx >= insert_idx {
                    *idx += inserted;
                }
            }
            for idx in self.active_assistant.values_mut() {
                if *idx >= insert_idx {
                    *idx += inserted;
                }
            }
            for idx in self.active_tools.values_mut() {
                if *idx >= insert_idx {
                    *idx += inserted;
                }
            }
        }
        let seq = self.bump_seq();
        let patch = TimelinePatch::Reset {
            seq,
            items: self.items.clone(),
        };
        self.persist_patch(&patch);
        vec![patch]
    }

    /// Attach per-turn model/token provenance recovered from an external transcript (e.g.
    /// Antigravity `transcript.jsonl`) onto replayed assistant turns from tail backwards.
    pub fn annotate_replayed_assistant_turns(
        &mut self,
        worker_id: &str,
        turns: &[AcpTurnMeta],
        provider: Option<&str>,
    ) -> Vec<TimelinePatch> {
        if turns.is_empty() {
            return Vec::new();
        }
        let assistant_indices: Vec<usize> = self
            .items
            .iter()
            .enumerate()
            .filter_map(|(i, item)| match &item.kind {
                TimelineItemKind::AssistantMessage { worker_id: wid, .. } if wid == worker_id => {
                    Some(i)
                }
                _ => None,
            })
            .collect();
        if assistant_indices.is_empty() {
            return Vec::new();
        }
        let pair_count = assistant_indices.len().min(turns.len());
        let a_start = assistant_indices.len() - pair_count;
        let t_start = turns.len() - pair_count;
        let mut patches = Vec::new();
        for offset in 0..pair_count {
            let idx = assistant_indices[a_start + offset];
            let meta = &turns[t_start + offset];
            if meta.model.is_none() && meta.input_tokens.is_none() && meta.output_tokens.is_none() {
                continue;
            }
            if let Some(item) = self.items.get_mut(idx)
                && let TimelineItemKind::AssistantMessage {
                    model,
                    provider: item_prov,
                    input_tokens,
                    output_tokens,
                    ..
                } = &mut item.kind
            {
                if meta.model.is_some() {
                    *model = meta.model.clone();
                }
                if let Some(p) = provider.filter(|s| !s.is_empty()) {
                    *item_prov = Some(p.to_owned());
                }
                if meta.input_tokens.is_some() {
                    *input_tokens = meta.input_tokens;
                }
                if meta.output_tokens.is_some() {
                    *output_tokens = meta.output_tokens;
                }
                let id = item.id.clone();
                let m = model.clone();
                let p = item_prov.clone();
                let in_t = *input_tokens;
                let out_t = *output_tokens;
                let seq = self.bump_seq();
                if let Some(it) = self.items.get_mut(idx) {
                    it.seq = seq;
                }
                let patch = TimelinePatch::UpdateAssistantMeta {
                    seq,
                    id,
                    model: m,
                    provider: p,
                    input_tokens: in_t,
                    output_tokens: out_t,
                };
                self.persist_patch(&patch);
                patches.push(patch);
            }
        }
        patches
    }

    pub fn push_user_message(
        &mut self,
        worker_id: &str,
        text: impl Into<String>,
        steering: bool,
    ) -> TimelinePatch {
        self.push_user_message_with_origin(
            worker_id,
            text,
            Some(workbench_proto::PromptOrigin::Human),
            steering,
            Vec::new(),
        )
    }

    pub fn push_user_message_with_media(
        &mut self,
        worker_id: &str,
        text: impl Into<String>,
        steering: bool,
        media: Vec<TimelineMedia>,
    ) -> TimelinePatch {
        self.push_user_message_with_origin(
            worker_id,
            text,
            Some(workbench_proto::PromptOrigin::Human),
            steering,
            media,
        )
    }

    pub fn push_user_message_with_origin(
        &mut self,
        worker_id: &str,
        text: impl Into<String>,
        origin: Option<workbench_proto::PromptOrigin>,
        steering: bool,
        media: Vec<TimelineMedia>,
    ) -> TimelinePatch {
        let id = self.next_id("msg");
        let (_, patch) = self.append_item(
            id,
            TimelineItemKind::UserMessage {
                worker_id: worker_id.to_owned(),
                text: text.into(),
                origin,
                steering,
                media,
            },
        );
        patch
    }

    pub fn push_reasoning_delta(&mut self, worker_id: &str, delta: &str) -> TimelinePatch {
        if let Some(&idx) = self.active_reasoning.get(worker_id)
            && let Some(item) = self.items.get_mut(idx)
            && let TimelineItemKind::Reasoning { text, .. } = &mut item.kind
        {
            text.push_str(delta);
            let cur_len = text.len();
            let id = item.id.clone();
            let seq = self.bump_seq();
            if let Some(it) = self.items.get_mut(idx) {
                it.seq = seq;
            }
            self.maybe_checkpoint_stream(&id, idx, cur_len);
            return TimelinePatch::AppendDelta {
                seq,
                id,
                field: DeltaField::Reasoning,
                delta: delta.to_owned(),
            };
        }
        let id = self.next_id("reason");
        let (idx, patch) = self.append_item(
            id.clone(),
            TimelineItemKind::Reasoning {
                worker_id: worker_id.to_owned(),
                text: delta.to_owned(),
                streaming: true,
                omitted_bytes: None,
            },
        );
        self.stream_checkpoints
            .insert(id, (Instant::now(), delta.len()));
        self.active_reasoning.insert(worker_id.to_owned(), idx);
        patch
    }

    pub fn push_text_delta(&mut self, worker_id: &str, delta: &str) -> Vec<TimelinePatch> {
        self.push_text_delta_with_meta(worker_id, delta, None, None)
    }

    pub fn push_text_delta_with_meta(
        &mut self,
        worker_id: &str,
        delta: &str,
        model: Option<&str>,
        provider: Option<&str>,
    ) -> Vec<TimelinePatch> {
        let mut patches = Vec::new();
        // Close any active reasoning block as soon as assistant text starts streaming.
        if let Some(patch) = self.finalize_reasoning(worker_id) {
            patches.push(patch);
        }
        if let Some(&idx) = self.active_assistant.get(worker_id)
            && let Some(item) = self.items.get_mut(idx)
            && let TimelineItemKind::AssistantMessage { text, .. } = &mut item.kind
        {
            text.push_str(delta);
            let cur_len = text.len();
            let id = item.id.clone();
            let seq = self.bump_seq();
            if let Some(it) = self.items.get_mut(idx) {
                it.seq = seq;
            }
            self.maybe_checkpoint_stream(&id, idx, cur_len);
            patches.push(TimelinePatch::AppendDelta {
                seq,
                id,
                field: DeltaField::AssistantText,
                delta: delta.to_owned(),
            });
            return patches;
        }
        let id = self.next_id("msg");
        let (idx, patch) = self.append_item(
            id.clone(),
            TimelineItemKind::AssistantMessage {
                worker_id: worker_id.to_owned(),
                text: delta.to_owned(),
                streaming: true,
                model: model
                    .map(str::trim)
                    .filter(|s| !s.is_empty() && *s != "default")
                    .map(ToOwned::to_owned),
                provider: provider
                    .map(str::trim)
                    .filter(|s| !s.is_empty() && *s != "-")
                    .map(ToOwned::to_owned),
                input_tokens: None,
                output_tokens: None,
            },
        );
        self.stream_checkpoints
            .insert(id, (Instant::now(), delta.len()));
        self.active_assistant.insert(worker_id.to_owned(), idx);
        patches.push(patch);
        patches
    }

    /// Attach or update model/provider/usage provenance on the active (or latest) assistant
    /// message for `worker_id` (typically upon `LlmResponse`).
    pub fn annotate_last_assistant_meta(
        &mut self,
        worker_id: &str,
        model: Option<&str>,
        provider: Option<&str>,
        input_tokens: Option<u64>,
        output_tokens: Option<u64>,
    ) -> Option<TimelinePatch> {
        let target_idx = self.active_assistant.get(worker_id).copied().or_else(|| {
            self.items.iter().rposition(|item| {
                matches!(
                    &item.kind,
                    TimelineItemKind::AssistantMessage { worker_id: wid, .. } if wid == worker_id
                )
            })
        })?;
        let item = self.items.get_mut(target_idx)?;
        let TimelineItemKind::AssistantMessage {
            model: item_model,
            provider: item_prov,
            input_tokens: item_in,
            output_tokens: item_out,
            ..
        } = &mut item.kind
        else {
            return None;
        };
        let clean_model = model
            .map(str::trim)
            .filter(|s| !s.is_empty() && *s != "default")
            .map(ToOwned::to_owned);
        let clean_prov = provider
            .map(str::trim)
            .filter(|s| !s.is_empty() && *s != "-")
            .map(ToOwned::to_owned);
        if clean_model.is_some() {
            *item_model = clean_model;
        }
        if clean_prov.is_some() {
            *item_prov = clean_prov;
        }
        if input_tokens.is_some() {
            *item_in = input_tokens;
        }
        if output_tokens.is_some() {
            *item_out = output_tokens;
        }
        let id = item.id.clone();
        let m = item_model.clone();
        let p = item_prov.clone();
        let in_t = *item_in;
        let out_t = *item_out;
        let seq = self.bump_seq();
        if let Some(it) = self.items.get_mut(target_idx) {
            it.seq = seq;
        }
        let patch = TimelinePatch::UpdateAssistantMeta {
            seq,
            id,
            model: m,
            provider: p,
            input_tokens: in_t,
            output_tokens: out_t,
        };
        self.persist_patch(&patch);
        Some(patch)
    }

    pub fn finalize_reasoning(&mut self, worker_id: &str) -> Option<TimelinePatch> {
        let idx = self.active_reasoning.remove(worker_id)?;
        let item = self.items.get_mut(idx)?;
        if let TimelineItemKind::Reasoning { streaming, .. } = &mut item.kind {
            *streaming = false;
        }
        let id = item.id.clone();
        let mut snapshot_item = item.clone();
        let seq = self.bump_seq();
        if let Some(it) = self.items.get_mut(idx) {
            it.seq = seq;
        }
        snapshot_item.seq = seq;
        self.stream_checkpoints.remove(&id);
        // Persist complete finalized text in one compact upsert record.
        self.persist_patch(&TimelinePatch::Append {
            item: snapshot_item,
        });
        Some(TimelinePatch::Finalize { seq, id })
    }

    pub fn finalize_assistant(&mut self, worker_id: &str) -> Option<TimelinePatch> {
        let idx = self.active_assistant.remove(worker_id)?;
        let item = self.items.get_mut(idx)?;
        if let TimelineItemKind::AssistantMessage { streaming, .. } = &mut item.kind {
            *streaming = false;
        }
        let id = item.id.clone();
        let mut snapshot_item = item.clone();
        let seq = self.bump_seq();
        if let Some(it) = self.items.get_mut(idx) {
            it.seq = seq;
        }
        snapshot_item.seq = seq;
        self.stream_checkpoints.remove(&id);
        // Persist complete finalized text in one compact upsert record.
        self.persist_patch(&TimelinePatch::Append {
            item: snapshot_item,
        });
        Some(TimelinePatch::Finalize { seq, id })
    }

    pub fn finalize_streams(&mut self, worker_id: &str) -> Vec<TimelinePatch> {
        let mut patches = Vec::new();
        if let Some(p) = self.finalize_reasoning(worker_id) {
            patches.push(p);
        }
        if let Some(p) = self.finalize_assistant(worker_id) {
            patches.push(p);
        }
        patches
    }

    pub fn on_tool_start(
        &mut self,
        worker_id: &str,
        tool_call_id: &str,
        name: &str,
        cmd: &str,
        input: Option<&str>,
    ) -> Vec<TimelinePatch> {
        let mut patches = self.finalize_streams(worker_id);
        let id = self.next_id("tool");
        let input_opt = input.filter(|s| !s.is_empty()).map(str::to_owned);
        let meta = Some(Box::new(workbench_proto::tool_norm::normalize_tool_call(
            name,
            cmd,
            input_opt.as_deref(),
        )));
        let (idx, patch) = self.append_item(
            id,
            TimelineItemKind::ToolCall {
                tool_call_id: tool_call_id.to_owned(),
                worker_id: worker_id.to_owned(),
                name: name.to_owned(),
                cmd: cmd.to_owned(),
                input: input_opt,
                output: None,
                exit_code: None,
                turn_id: None,
                duration_ms: None,
                running: true,
                waiting: false,
                omitted_bytes: None,
                meta,
            },
        );
        self.active_tools
            .insert((worker_id.to_owned(), tool_call_id.to_owned()), idx);
        patches.push(patch);
        patches
    }

    pub fn on_tool_input(
        &mut self,
        worker_id: &str,
        tool_call_id: &str,
        new_cmd: Option<&str>,
        new_input: Option<&str>,
    ) -> Option<TimelinePatch> {
        let &idx = self
            .active_tools
            .get(&(worker_id.to_owned(), tool_call_id.to_owned()))?;
        let item = self.items.get_mut(idx)?;
        let cmd_opt = new_cmd.filter(|s| !s.is_empty()).map(str::to_owned);
        let input_opt = new_input.filter(|s| !s.is_empty()).map(str::to_owned);
        if cmd_opt.is_none() && input_opt.is_none() {
            return None;
        }
        let mut updated_meta = None;
        if let TimelineItemKind::ToolCall {
            name,
            cmd,
            input,
            meta,
            ..
        } = &mut item.kind
        {
            if let Some(ref c) = cmd_opt {
                *cmd = c.clone();
            }
            if let Some(ref inp) = input_opt {
                *input = Some(inp.clone());
            }
            let recomputed = Box::new(workbench_proto::tool_norm::normalize_tool_call(
                name,
                cmd,
                input.as_deref(),
            ));
            *meta = Some(recomputed.clone());
            updated_meta = Some(recomputed);
        }
        let id = item.id.clone();
        let seq = self.bump_seq();
        if let Some(it) = self.items.get_mut(idx) {
            it.seq = seq;
        }
        let patch = TimelinePatch::UpdateToolInput {
            seq,
            id,
            cmd: cmd_opt,
            input: input_opt,
            meta: updated_meta,
        };
        self.persist_patch(&patch);
        Some(patch)
    }

    pub fn on_tool_output(
        &mut self,
        worker_id: &str,
        tool_call_id: &str,
        raw_output: &str,
    ) -> Option<TimelinePatch> {
        let &idx = self
            .active_tools
            .get(&(worker_id.to_owned(), tool_call_id.to_owned()))?;
        let item = self.items.get_mut(idx)?;
        let clean_output = if let TimelineItemKind::ToolCall {
            name, output, meta, ..
        } = &mut item.kind
        {
            let is_shell = meta
                .as_ref()
                .is_some_and(|m| m.category == workbench_proto::ToolCategory::Commands)
                || workbench_proto::tool_norm::is_shell_tool_name(name);
            let formatted = if is_shell {
                workbench_proto::tool_norm::unwrap_shell_output(raw_output)
            } else {
                raw_output.to_owned()
            };
            *output = Some(formatted.clone());
            formatted
        } else {
            raw_output.to_owned()
        };
        let id = item.id.clone();
        let seq = self.bump_seq();
        if let Some(it) = self.items.get_mut(idx) {
            it.seq = seq;
        }
        let patch = TimelinePatch::UpdateToolOutput {
            seq,
            id,
            raw_output: clean_output,
        };
        self.persist_patch(&patch);
        Some(patch)
    }

    pub fn on_tool_waiting(
        &mut self,
        worker_id: &str,
        tool_call_id: &str,
        waiting: bool,
    ) -> Option<TimelinePatch> {
        let &idx = self
            .active_tools
            .get(&(worker_id.to_owned(), tool_call_id.to_owned()))?;
        let item = self.items.get_mut(idx)?;
        if let TimelineItemKind::ToolCall {
            waiting: w,
            running,
            ..
        } = &mut item.kind
        {
            *w = waiting;
            if waiting {
                *running = true;
            }
        }
        let id = item.id.clone();
        let seq = self.bump_seq();
        if let Some(it) = self.items.get_mut(idx) {
            it.seq = seq;
        }
        let patch = TimelinePatch::SetToolWaiting { seq, id, waiting };
        self.persist_patch(&patch);
        Some(patch)
    }

    pub fn on_tool_end(
        &mut self,
        worker_id: &str,
        tool_call_id: &str,
        exit_code: i32,
        turn_id: u64,
        duration_ms: u64,
    ) -> Option<TimelinePatch> {
        let idx = self
            .active_tools
            .remove(&(worker_id.to_owned(), tool_call_id.to_owned()))?;
        let item = self.items.get_mut(idx)?;
        if let TimelineItemKind::ToolCall {
            exit_code: ec,
            turn_id: tid,
            duration_ms: dur,
            running,
            waiting,
            ..
        } = &mut item.kind
        {
            *ec = Some(exit_code);
            *tid = Some(turn_id);
            *dur = Some(duration_ms);
            *running = false;
            *waiting = false;
        }
        let id = item.id.clone();
        let seq = self.bump_seq();
        if let Some(it) = self.items.get_mut(idx) {
            it.seq = seq;
        }
        let patch = TimelinePatch::FinishTool {
            seq,
            id,
            exit_code,
            turn_id,
            duration_ms,
        };
        self.persist_patch(&patch);
        Some(patch)
    }

    pub fn push_notice(
        &mut self,
        severity: NoticeSeverity,
        worker_id: Option<&str>,
        text: impl Into<String>,
    ) -> TimelinePatch {
        let id = self.next_id("notice");
        let (_, patch) = self.append_item(
            id,
            TimelineItemKind::Notice {
                severity,
                worker_id: worker_id.map(str::to_owned),
                text: text.into(),
            },
        );
        patch
    }

    pub fn push_compact(
        &mut self,
        worker_id: &str,
        reason: &str,
        checkpoint_turn: u64,
        ctx_pct: Option<u64>,
    ) -> TimelinePatch {
        let id = self.next_id("compact");
        let (_, patch) = self.append_item(
            id,
            TimelineItemKind::Compact {
                worker_id: worker_id.to_owned(),
                reason: reason.to_owned(),
                checkpoint_turn,
                ctx_pct,
            },
        );
        patch
    }

    pub fn push_fold(
        &mut self,
        worker_id: &str,
        from_turn: u64,
        to_turn: u64,
        summary: &str,
    ) -> TimelinePatch {
        let id = self.next_id("fold");
        let (_, patch) = self.append_item(
            id,
            TimelineItemKind::Fold {
                worker_id: worker_id.to_owned(),
                from_turn,
                to_turn,
                summary: summary.to_owned(),
            },
        );
        patch
    }
}

fn parse_item_id_suffix(id: &str) -> Option<u64> {
    id.rsplit_once('-')?.1.parse::<u64>().ok()
}

fn truncate_utf8_head_tail(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s.to_owned();
    }
    let half = max_bytes / 2;
    let mut head_end = half.min(s.len());
    while head_end > 0 && !s.is_char_boundary(head_end) {
        head_end -= 1;
    }
    let mut tail_start = s.len().saturating_sub(half);
    while tail_start < s.len() && !s.is_char_boundary(tail_start) {
        tail_start += 1;
    }
    if head_end >= tail_start {
        return s.to_owned();
    }
    let omitted = tail_start - head_end;
    format!(
        "{}\n… [truncated {omitted} bytes in local journal] …\n{}",
        &s[..head_end],
        &s[tail_start..]
    )
}

fn sanitize_item_for_journal(item: &TimelineItem) -> TimelineItem {
    let mut out = item.clone();
    if let TimelineItemKind::ToolCall {
        ref mut input,
        ref mut output,
        ..
    } = out.kind
    {
        if let Some(raw_in) = input.as_mut()
            && raw_in.len() > MAX_JOURNAL_TOOL_OUTPUT_BYTES
        {
            *raw_in = truncate_utf8_head_tail(raw_in, MAX_JOURNAL_TOOL_OUTPUT_BYTES);
        }
        if let Some(raw_out) = output.as_mut()
            && raw_out.len() > MAX_JOURNAL_TOOL_OUTPUT_BYTES
        {
            *raw_out = truncate_utf8_head_tail(raw_out, MAX_JOURNAL_TOOL_OUTPUT_BYTES);
        }
    }
    out
}

fn sanitize_patch_for_journal(patch: &TimelinePatch) -> TimelinePatch {
    match patch {
        TimelinePatch::Append { item } => TimelinePatch::Append {
            item: sanitize_item_for_journal(item),
        },
        TimelinePatch::UpdateToolInput {
            seq,
            id,
            cmd,
            input: Some(raw_in),
            meta,
        } if raw_in.len() > MAX_JOURNAL_TOOL_OUTPUT_BYTES => TimelinePatch::UpdateToolInput {
            seq: *seq,
            id: id.clone(),
            cmd: cmd.clone(),
            input: Some(truncate_utf8_head_tail(
                raw_in,
                MAX_JOURNAL_TOOL_OUTPUT_BYTES,
            )),
            meta: meta.clone(),
        },
        TimelinePatch::UpdateToolOutput {
            seq,
            id,
            raw_output,
        } if raw_output.len() > MAX_JOURNAL_TOOL_OUTPUT_BYTES => TimelinePatch::UpdateToolOutput {
            seq: *seq,
            id: id.clone(),
            raw_output: truncate_utf8_head_tail(raw_output, MAX_JOURNAL_TOOL_OUTPUT_BYTES),
        },
        other => other.clone(),
    }
}

/// Maximum pure human ↔ Bot items retained from older turns when compacting `timeline.jsonl`
/// so long-running bots with many background wakeups never lose historical human/BotSay messages.
const MAX_JOURNAL_PRESERVED_BOT_PURE_ITEMS: usize = 500;

fn parse_ts_millis(ts: &str) -> i64 {
    let Some(secs) = workbench_proto::parse_rfc3339_unix(ts) else {
        return 0;
    };
    let mut frac_ms: i64 = 0;
    let s = ts.trim();
    if s.len() > 19
        && let Some(after_dot) = s[19..].strip_prefix('.')
    {
        let digits: String = after_dot
            .chars()
            .take_while(|c| c.is_ascii_digit())
            .take(3)
            .collect();
        if !digits.is_empty()
            && let Ok(val) = digits.parse::<i64>()
        {
            frac_ms = match digits.len() {
                1 => val * 100,
                2 => val * 10,
                _ => val,
            };
        }
    }
    secs.saturating_mul(1000).saturating_add(frac_ms)
}

fn is_bot_session_timeline(items: &[TimelineItem]) -> bool {
    items.iter().any(|it| match &it.kind {
        TimelineItemKind::BotSay { .. } | TimelineItemKind::BotRollover { .. } => true,
        TimelineItemKind::UserMessage {
            origin: Some(workbench_proto::PromptOrigin::Workflow { run_id, .. }),
            ..
        } => run_id.starts_with("bot:"),
        _ => false,
    })
}

fn bound_items_for_journal(items: &[TimelineItem], max_turns: usize) -> Vec<TimelineItem> {
    if max_turns == 0 {
        return items.iter().map(sanitize_item_for_journal).collect();
    }
    let user_positions: Vec<usize> = items
        .iter()
        .enumerate()
        .filter_map(|(i, it)| matches!(it.kind, TimelineItemKind::UserMessage { .. }).then_some(i))
        .collect();
    if user_positions.len() <= max_turns {
        return items.iter().map(sanitize_item_for_journal).collect();
    }
    let cut_idx = user_positions[user_positions.len() - max_turns];
    if !is_bot_session_timeline(items) {
        return items[cut_idx..]
            .iter()
            .map(sanitize_item_for_journal)
            .collect();
    }
    let mut preserved_pure: Vec<TimelineItem> = items[..cut_idx]
        .iter()
        .filter(|it| is_bot_pure_item(it))
        .map(sanitize_item_for_journal)
        .collect();
    if preserved_pure.len() > MAX_JOURNAL_PRESERVED_BOT_PURE_ITEMS {
        let drop_n = preserved_pure.len() - MAX_JOURNAL_PRESERVED_BOT_PURE_ITEMS;
        preserved_pure.drain(..drop_n);
    }
    preserved_pure.extend(items[cut_idx..].iter().map(sanitize_item_for_journal));
    preserved_pure
}

fn apply_patch_to_vec(
    items: &mut Vec<TimelineItem>,
    idx_by_id: &mut HashMap<String, usize>,
    max_seq: &mut u64,
    patch: TimelinePatch,
) {
    match patch {
        TimelinePatch::Reset {
            seq,
            items: new_items,
        } => {
            *max_seq = (*max_seq).max(seq);
            items.clear();
            idx_by_id.clear();
            for item in new_items {
                *max_seq = (*max_seq).max(item.seq);
                let idx = items.len();
                idx_by_id.insert(item.id.clone(), idx);
                items.push(item);
            }
        }
        TimelinePatch::Append { item } => {
            *max_seq = (*max_seq).max(item.seq);
            if let Some(&idx) = idx_by_id.get(&item.id) {
                items[idx] = item;
            } else {
                let idx = items.len();
                idx_by_id.insert(item.id.clone(), idx);
                items.push(item);
            }
        }
        TimelinePatch::AppendDelta {
            seq,
            id,
            field,
            delta,
        } => {
            *max_seq = (*max_seq).max(seq);
            if let Some(&idx) = idx_by_id.get(&id)
                && let Some(item) = items.get_mut(idx)
            {
                item.seq = seq;
                match (&mut item.kind, field) {
                    (TimelineItemKind::Reasoning { text, .. }, DeltaField::Reasoning)
                    | (
                        TimelineItemKind::AssistantMessage { text, .. },
                        DeltaField::AssistantText,
                    ) => {
                        text.push_str(&delta);
                    }
                    _ => {}
                }
            }
        }
        TimelinePatch::Finalize { seq, id } => {
            *max_seq = (*max_seq).max(seq);
            if let Some(&idx) = idx_by_id.get(&id)
                && let Some(item) = items.get_mut(idx)
            {
                item.seq = seq;
                match &mut item.kind {
                    TimelineItemKind::Reasoning { streaming, .. }
                    | TimelineItemKind::AssistantMessage { streaming, .. } => {
                        *streaming = false;
                    }
                    _ => {}
                }
            }
        }
        TimelinePatch::UpdateAssistantMeta {
            seq,
            id,
            model,
            provider,
            input_tokens,
            output_tokens,
        } => {
            *max_seq = (*max_seq).max(seq);
            if let Some(&idx) = idx_by_id.get(&id)
                && let Some(item) = items.get_mut(idx)
                && let TimelineItemKind::AssistantMessage {
                    model: m,
                    provider: p,
                    input_tokens: in_t,
                    output_tokens: out_t,
                    ..
                } = &mut item.kind
            {
                item.seq = seq;
                if model.is_some() {
                    *m = model;
                }
                if provider.is_some() {
                    *p = provider;
                }
                if input_tokens.is_some() {
                    *in_t = input_tokens;
                }
                if output_tokens.is_some() {
                    *out_t = output_tokens;
                }
            }
        }
        TimelinePatch::UpdateToolInput {
            seq,
            id,
            cmd: new_cmd,
            input: new_input,
            meta: new_meta,
        } => {
            *max_seq = (*max_seq).max(seq);
            if let Some(&idx) = idx_by_id.get(&id)
                && let Some(item) = items.get_mut(idx)
                && let TimelineItemKind::ToolCall {
                    name,
                    cmd,
                    input,
                    meta,
                    ..
                } = &mut item.kind
            {
                item.seq = seq;
                if let Some(c) = new_cmd {
                    *cmd = c;
                }
                if let Some(inp) = new_input {
                    *input = Some(inp);
                }
                *meta = new_meta.or_else(|| {
                    Some(Box::new(workbench_proto::tool_norm::normalize_tool_call(
                        name,
                        cmd,
                        input.as_deref(),
                    )))
                });
            }
        }
        TimelinePatch::UpdateToolOutput {
            seq,
            id,
            raw_output,
        } => {
            *max_seq = (*max_seq).max(seq);
            if let Some(&idx) = idx_by_id.get(&id)
                && let Some(item) = items.get_mut(idx)
                && let TimelineItemKind::ToolCall { output, .. } = &mut item.kind
            {
                item.seq = seq;
                *output = Some(raw_output);
            }
        }
        TimelinePatch::SetToolWaiting { seq, id, waiting } => {
            *max_seq = (*max_seq).max(seq);
            if let Some(&idx) = idx_by_id.get(&id)
                && let Some(item) = items.get_mut(idx)
                && let TimelineItemKind::ToolCall {
                    waiting: w,
                    running,
                    ..
                } = &mut item.kind
            {
                item.seq = seq;
                *w = waiting;
                if waiting {
                    *running = true;
                }
            }
        }
        TimelinePatch::FinishTool {
            seq,
            id,
            exit_code,
            turn_id,
            duration_ms,
        } => {
            *max_seq = (*max_seq).max(seq);
            if let Some(&idx) = idx_by_id.get(&id)
                && let Some(item) = items.get_mut(idx)
                && let TimelineItemKind::ToolCall {
                    exit_code: ec,
                    turn_id: tid,
                    duration_ms: dur,
                    running,
                    waiting,
                    ..
                } = &mut item.kind
            {
                item.seq = seq;
                *ec = Some(exit_code);
                *tid = Some(turn_id);
                *dur = Some(duration_ms);
                *running = false;
                *waiting = false;
            }
        }
    }
}

/// Thresholds for slim wire projection (strips collapsed heavy payloads; hydrated lazily on expand).
const SLIM_REASONING_THRESHOLD_BYTES: usize = 320;
const SLIM_REASONING_PREVIEW_BYTES: usize = 240;
const SLIM_TOOL_INPUT_THRESHOLD_BYTES: usize = 512;
const SLIM_TOOL_OUTPUT_THRESHOLD_BYTES: usize = 256;

fn compute_window_start(
    items: &[TimelineItem],
    end_idx: usize,
    limit_turns: Option<usize>,
    limit_items: Option<usize>,
) -> usize {
    if end_idx == 0 {
        return 0;
    }
    let turn_cut = match limit_turns.filter(|&n| n > 0) {
        Some(limit) => {
            let user_positions: Vec<usize> = items[..end_idx]
                .iter()
                .enumerate()
                .filter_map(|(i, it)| {
                    matches!(it.kind, TimelineItemKind::UserMessage { .. }).then_some(i)
                })
                .collect();
            if user_positions.len() > limit {
                user_positions[user_positions.len() - limit]
            } else {
                0
            }
        }
        None => 0,
    };
    let item_cut = match limit_items.filter(|&n| n > 0) {
        Some(max_items) if end_idx > max_items => {
            let raw = end_idx - max_items;
            // Prefer starting cleanly on a `UserMessage` boundary near `raw`, unless that would
            // collapse the slice below 1/3 of `max_items` (e.g., a single mega-turn with 200 tools).
            if let Some(rel) = items[raw..end_idx]
                .iter()
                .position(|it| matches!(it.kind, TimelineItemKind::UserMessage { .. }))
            {
                let snapped = raw + rel;
                if end_idx - snapped >= (max_items / 3).max(1) {
                    snapped
                } else {
                    raw
                }
            } else {
                raw
            }
        }
        _ => 0,
    };
    turn_cut.max(item_cut)
}

fn project_items(slice: &[TimelineItem], slim: bool) -> Vec<TimelineItem> {
    if !slim {
        return slice.to_vec();
    }
    slice.iter().map(slim_timeline_item).collect()
}

fn truncate_utf8_prefix(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s.to_owned();
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    s[..end].to_owned()
}

pub fn slim_timeline_item(item: &TimelineItem) -> TimelineItem {
    let mut out = item.clone();
    match &mut out.kind {
        TimelineItemKind::Reasoning {
            text,
            streaming,
            omitted_bytes,
            ..
        } if !*streaming && text.len() > SLIM_REASONING_THRESHOLD_BYTES => {
            *omitted_bytes = Some(text.len());
            *text = truncate_utf8_prefix(text, SLIM_REASONING_PREVIEW_BYTES);
        }
        TimelineItemKind::ToolCall {
            input,
            output,
            running,
            omitted_bytes,
            meta,
            ..
        } if !*running => {
            let input_heavy = input
                .as_ref()
                .is_some_and(|s| s.len() > SLIM_TOOL_INPUT_THRESHOLD_BYTES);
            let output_heavy = output
                .as_ref()
                .is_some_and(|s| s.len() > SLIM_TOOL_OUTPUT_THRESHOLD_BYTES);
            if input_heavy || output_heavy {
                let total =
                    input.as_ref().map_or(0, String::len) + output.as_ref().map_or(0, String::len);
                *omitted_bytes = Some(total);
                if input_heavy {
                    *input = None;
                    if let Some(m) = meta.as_mut()
                        && let Some(workbench_proto::ToolCallDetail::Shell {
                            command,
                            command_first_line,
                            ..
                        }) = m.detail.as_mut()
                        && command.len() > SLIM_TOOL_INPUT_THRESHOLD_BYTES
                    {
                        *command = command_first_line.clone();
                    }
                }
                if output_heavy {
                    *output = None;
                }
            }
        }
        _ => {}
    }
    out
}

fn normalize_replay_user_text(s: &str) -> String {
    let raw = match workbench_proto::extract_framed_prompt(s) {
        Some((_, clean)) => clean,
        None => s.to_owned(),
    };
    workbench_proto::strip_anix_ui_spec_prefix(&raw)
        .replace("\r\n", "\n")
        .trim()
        .to_owned()
}

fn match_trailing_user_anchor(local: &[&str], replay: &[&str]) -> Option<usize> {
    if local.is_empty() || replay.is_empty() {
        return None;
    }
    if local.len() == 1 {
        let needle = local[0];
        for end in (1..=replay.len()).rev() {
            if replay[end - 1] == needle {
                return Some(end);
            }
        }
        return None;
    }
    // 1. Prefer exact contiguous suffix matches of length 4..=2 (searching from the newest end).
    for anchor_len in [4usize, 3, 2] {
        if local.len() < anchor_len || replay.len() < anchor_len {
            continue;
        }
        let needle = &local[local.len() - anchor_len..];
        for end in (anchor_len..=replay.len()).rev() {
            if &replay[end - anchor_len..end] == needle {
                return Some(end);
            }
        }
    }
    // 2. Allow a gapped suffix match when one nearby settled turn differed in text (e.g. a
    //    custom slash command or image-only placeholder), requiring the last item to match AND
    //    at least one additional aligned match within a 6-turn window (>= 50% agreement).
    let last_local = local[local.len() - 1];
    for end in (2..=replay.len()).rev() {
        if replay[end - 1] != last_local {
            continue;
        }
        let window = local.len().min(end).min(6);
        let matches = (0..window)
            .filter(|&d| local[local.len() - 1 - d] == replay[end - 1 - d])
            .count();
        if matches >= 2 && matches * 2 >= window {
            return Some(end);
        }
    }
    // 3. When `local.len() >= 2`, a 1-item match is ONLY safe at the very end of `replay`
    //    (confirming replay has zero newer turns so we safely no-op). Never allow a 1-item
    //    interior match (`end < replay.len()`), which would duplicate historical turns whenever
    //    a short prompt like `"now"` or `"ok"` appeared earlier in the conversation.
    if replay[replay.len() - 1] == last_local {
        return Some(replay.len());
    }
    None
}

fn match_settled_anchor_with_walkback(settled_local: &[&str], replay: &[&str]) -> Option<usize> {
    let min_prefix = if settled_local.len() >= 3 { 2 } else { 1 };
    let max_drop = 5usize.min(settled_local.len().saturating_sub(min_prefix));
    for drop_tail in 1..=max_drop {
        let prefix = &settled_local[..settled_local.len() - drop_tail];
        if let Some(mut end) = match_trailing_user_anchor(prefix, replay) {
            let skipped = &settled_local[settled_local.len() - drop_tail..];
            for local_msg in skipped {
                if let Some(replay_msg) = replay.get(end)
                    && !local_msg.is_empty()
                    && (replay_msg == local_msg
                        || replay_msg.contains(local_msg)
                        || local_msg.contains(replay_msg))
                {
                    end += 1;
                }
            }
            return Some(end);
        }
    }
    None
}

fn build_replay_item_kind(
    worker_id: &str,
    role: &str,
    text: &str,
) -> (&'static str, TimelineItemKind) {
    match role {
        "user" => {
            let (origin, clean_text) = match workbench_proto::extract_framed_prompt(text) {
                Some((orig, clean)) => (
                    Some(orig),
                    workbench_proto::strip_anix_ui_spec_prefix(&clean),
                ),
                None => (None, workbench_proto::strip_anix_ui_spec_prefix(text)),
            };
            (
                "msg",
                TimelineItemKind::UserMessage {
                    worker_id: worker_id.to_owned(),
                    text: clean_text,
                    origin,
                    steering: false,
                    media: Vec::new(),
                },
            )
        }
        "reasoning" => (
            "reason",
            TimelineItemKind::Reasoning {
                worker_id: worker_id.to_owned(),
                text: text.to_owned(),
                streaming: false,
                omitted_bytes: None,
            },
        ),
        _ => (
            "msg",
            TimelineItemKind::AssistantMessage {
                worker_id: worker_id.to_owned(),
                text: text.to_owned(),
                streaming: false,
                model: None,
                provider: None,
                input_tokens: None,
                output_tokens: None,
            },
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn streaming_deltas_coalesce_auto_finalize_and_roundtrip_json() {
        let mut tl = TimelineProjection::new();
        tl.push_user_message("main", "check git status", false);
        tl.push_reasoning_delta("main", "Let me ");
        tl.push_reasoning_delta("main", "inspect.");

        let p_text = tl.push_text_delta("main", "Running ");
        // Starting text must auto-finalize the open reasoning item before appending assistant text.
        assert!(matches!(p_text[0], TimelinePatch::Finalize { .. }));
        assert!(matches!(p_text[1], TimelinePatch::Append { .. }));

        let p_text2 = tl.push_text_delta("main", "git status.");
        assert!(matches!(
            p_text2.as_slice(),
            [TimelinePatch::AppendDelta {
                field: DeltaField::AssistantText,
                ..
            }]
        ));

        let p_tool = tl.on_tool_start("main", "tc-1", "shell", "git status", None);
        assert!(matches!(p_tool[0], TimelinePatch::Finalize { .. }));
        assert!(matches!(p_tool[1], TimelinePatch::Append { .. }));

        assert!(
            tl.on_tool_output("main", "tc-1", "On branch main\n")
                .is_some()
        );
        assert!(tl.on_tool_end("main", "tc-1", 0, 3, 42).is_some());

        let snap = tl.snapshot();
        assert_eq!(snap.items.len(), 4);
        assert!(snap.seq >= 8);
        match &snap.items[1].kind {
            TimelineItemKind::Reasoning {
                text, streaming, ..
            } => {
                assert_eq!(text, "Let me inspect.");
                assert!(!streaming);
            }
            other => panic!("expected Reasoning, got {other:?}"),
        }
        match &snap.items[2].kind {
            TimelineItemKind::AssistantMessage {
                text, streaming, ..
            } => {
                assert_eq!(text, "Running git status.");
                assert!(!streaming);
            }
            other => panic!("expected AssistantMessage, got {other:?}"),
        }
        match &snap.items[3].kind {
            TimelineItemKind::ToolCall {
                exit_code,
                duration_ms,
                running,
                output,
                ..
            } => {
                assert_eq!(*exit_code, Some(0));
                assert_eq!(*duration_ms, Some(42));
                assert!(!running);
                assert_eq!(output.as_deref(), Some("On branch main\n"));
            }
            other => panic!("expected ToolCall, got {other:?}"),
        }

        let json = serde_json::to_string(&snap).expect("serialize timeline snapshot");
        let back: TimelineSnapshot =
            serde_json::from_str(&json).expect("deserialize timeline snapshot");
        assert_eq!(back, snap);
    }

    #[test]
    fn wal_and_acp_replays_reset_timeline_cleanly() {
        let mut tl = TimelineProjection::new();
        tl.push_user_message("main", "stale", false);
        let reset = tl.seed_from_wal_replay(
            "main",
            &[
                ReplayEntry::User {
                    text: "hi".into(),
                    origin: Some(workbench_proto::PromptOrigin::Human),
                },
                ReplayEntry::Thought {
                    text: "thinking".into(),
                },
                ReplayEntry::Tool {
                    name: "msh".into(),
                    cmd: "ls".into(),
                    exit_code: Some(0),
                    output: Some("Cargo.toml".into()),
                },
                ReplayEntry::Assistant {
                    text: "done".into(),
                    input_tokens: None,
                    output_tokens: None,
                },
                ReplayEntry::Fold {
                    from_turn: 1,
                    to_turn: 3,
                    summary: "earlier work".into(),
                },
            ],
        );
        assert!(matches!(reset, TimelinePatch::Reset { items, .. } if items.len() == 5));
        assert_eq!(tl.items().len(), 5);

        let acp_reset = tl.seed_from_acp_replay(
            "main",
            &[
                ("user".into(), "hello".into()),
                ("assistant".into(), "world".into()),
            ],
        );
        assert!(matches!(acp_reset, TimelinePatch::Reset { items, .. } if items.len() == 2));
        assert_eq!(tl.items().len(), 2);
    }

    #[test]
    fn timeline_journal_survives_kill_with_interrupted_tools_and_partial_lines() {
        let dir = std::env::temp_dir().join(format!(
            "anix-tl-journal-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&dir).unwrap();
        let journal = dir.join(TIMELINE_JOURNAL_FILE);

        let mut tl = TimelineProjection::new();
        tl.attach_journal(journal.clone());

        // Turn 1: user -> reasoning -> tool (completed) -> assistant
        tl.push_user_message("main", "fix bug", false);
        tl.push_reasoning_delta("main", "inspecting files");
        tl.on_tool_start("main", "tc-1", "edit", "src/lib.rs", None);
        tl.on_tool_output("main", "tc-1", "Applied 2 edits");
        tl.on_tool_end("main", "tc-1", 0, 1, 42);
        tl.push_text_delta("main", "Done!");
        tl.finalize_assistant("main");

        // Turn 2: interrupted mid-flight (tool still running, NO final assistant text!)
        tl.push_user_message("main", "refactor ui", false);
        tl.on_tool_start("main", "tc-2", "write_file", "web/App.tsx", None);
        tl.on_tool_output("main", "tc-2", "Created file.");
        // Simulate SIGKILL mid-write by appending a corrupt truncated JSON line.
        {
            let mut f = OpenOptions::new().append(true).open(&journal).unwrap();
            f.write_all(b"{\"op\":\"append\",\"item\":{\"truncated")
                .unwrap();
        }

        // Hydrate into a fresh daemon projection.
        let mut restored = TimelineProjection::new();
        assert!(restored.hydrate_from_journal(&journal));
        assert_eq!(restored.items().len(), 6);
        assert!(matches!(
            &restored.items()[5].kind,
            TimelineItemKind::ToolCall {
                tool_call_id,
                running: false,
                waiting: false,
                output: Some(out),
                ..
            } if tool_call_id == "tc-2" && out == "Created file."
        ));

        // Ensure new IDs after restart do not collide with hydrated IDs.
        let new_patch = restored.push_user_message("main", "continue", false);
        if let TimelinePatch::Append { item } = new_patch {
            assert_ne!(item.id, restored.items()[0].id);
        } else {
            panic!("expected Append patch");
        }

        // ACP replay with fewer/equal turns must NOT clobber our richer local timeline.
        let extra = restored.merge_acp_replay_tail(
            "main",
            &[
                ("user".into(), "fix bug".into()),
                ("assistant".into(), "Done!".into()),
                ("user".into(), "refactor ui".into()),
            ],
        );
        assert!(extra.is_empty());
        assert_eq!(restored.items().len(), 7);

        // External CLI adding a brand-new 4th turn appends cleanly to the tail.
        let extra2 = restored.merge_acp_replay_tail(
            "main",
            &[
                ("user".into(), "fix bug".into()),
                ("assistant".into(), "Done!".into()),
                ("user".into(), "refactor ui".into()),
                ("user".into(), "continue".into()),
                ("user".into(), "external cli turn".into()),
                ("assistant".into(), "external reply".into()),
            ],
        );
        assert_eq!(extra2.len(), 2);
        assert_eq!(restored.items().len(), 9);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn acp_replay_preserving_live_keeps_pending_user_prompt_and_reasoning() {
        let mut tl = TimelineProjection::new();
        tl.push_user_message("main", "sent while loading", false);

        tl.seed_from_acp_replay_preserving_live(
            "main",
            &[
                ("user".into(), "first".into()),
                ("reasoning".into(), "thinking...".into()),
                ("assistant".into(), "reply".into()),
            ],
        );
        assert_eq!(tl.items().len(), 4);
        assert!(matches!(
            &tl.items()[1].kind,
            TimelineItemKind::Reasoning { text, streaming: false, .. } if text == "thinking..."
        ));
        assert!(matches!(
            &tl.items()[3].kind,
            TimelineItemKind::UserMessage { text, .. } if text == "sent while loading"
        ));
    }

    #[test]
    fn timeline_journal_bounds_turns_and_truncates_oversized_tool_output() {
        let dir = std::env::temp_dir().join(format!(
            "anix-tl-bound-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&dir).unwrap();
        let journal = dir.join(TIMELINE_JOURNAL_FILE);

        let mut tl = TimelineProjection::new();
        tl.attach_journal(journal.clone());

        for i in 1..=5 {
            tl.push_user_message("main", format!("turn {i}"), false);
            if i == 5 {
                let big = "x".repeat(60 * 1024);
                tl.on_tool_start("main", "tc-big", "msh", "cargo build", None);
                tl.on_tool_output("main", "tc-big", &big);
                tl.on_tool_end("main", "tc-big", 0, 1, 100);
            }
            tl.push_text_delta("main", &format!("reply {i}"));
            tl.finalize_assistant("main");
        }

        // Verify snapshot_limited marks truncated & total_items accurately.
        let lim = tl.snapshot_limited(Some(2));
        assert!(lim.truncated);
        assert_eq!(lim.total_items, tl.items().len());
        assert!(lim.items.len() < lim.total_items);

        // Compact journal to last 2 turns and hydrate cleanly.
        tl.compact_journal(2);
        let mut restored = TimelineProjection::new();
        assert!(restored.hydrate_from_journal(&journal));
        let user_msgs: Vec<&str> = restored
            .items()
            .iter()
            .filter_map(|it| match &it.kind {
                TimelineItemKind::UserMessage { text, .. } => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(user_msgs, vec!["turn 4", "turn 5"]);
        let tool_out = restored
            .items()
            .iter()
            .find_map(|it| match &it.kind {
                TimelineItemKind::ToolCall { output, .. } => output.as_deref(),
                _ => None,
            })
            .expect("tool output persisted");
        assert!(tool_out.contains("truncated"));
        assert!(tool_out.len() < MAX_JOURNAL_TOOL_OUTPUT_BYTES + 128);

        // Verify ACP replay merge after compaction aligns by overlap and never duplicates turns.
        let full_replay: Vec<(String, String)> = (1..=6)
            .flat_map(|i| {
                [
                    ("user".to_owned(), format!("turn {i}")),
                    ("assistant".to_owned(), format!("reply {i}")),
                ]
            })
            .collect();
        let added = restored.merge_acp_replay_tail("main", &full_replay);
        assert_eq!(
            added.len(),
            2,
            "only turn 6 user+assistant should be appended"
        );
        let after_users: Vec<&str> = restored
            .items()
            .iter()
            .filter_map(|it| match &it.kind {
                TimelineItemKind::UserMessage { text, .. } => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(after_users, vec!["turn 4", "turn 5", "turn 6"]);

        // Re-running with identical replay must be a no-op (zero duplicates).
        assert!(
            restored
                .merge_acp_replay_tail("main", &full_replay)
                .is_empty()
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn tool_input_deferred_update_persists_through_journal() {
        let dir = std::env::temp_dir().join(format!(
            "anix-tl-tool-input-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&dir).unwrap();
        let journal = dir.join(TIMELINE_JOURNAL_FILE);

        let mut tl = TimelineProjection::new();
        tl.attach_journal(journal.clone());
        tl.push_user_message("main", "edit config", false);
        tl.on_tool_start("main", "call_1", "edit", "Editing files", None);
        let patch = tl
            .on_tool_input(
                "main",
                "call_1",
                Some("src/main.rs:42"),
                Some("{\n  \"path\": \"src/main.rs\",\n  \"line\": 42\n}"),
            )
            .expect("UpdateToolInput emitted");
        assert!(matches!(patch, TimelinePatch::UpdateToolInput { .. }));
        tl.on_tool_end("main", "call_1", 0, 1, 15);

        let mut restored = TimelineProjection::new();
        assert!(restored.hydrate_from_journal(&journal));
        let found = restored
            .items()
            .iter()
            .find_map(|it| match &it.kind {
                TimelineItemKind::ToolCall { cmd, input, .. } => {
                    Some((cmd.as_str(), input.as_deref()))
                }
                _ => None,
            })
            .expect("tool call restored");
        assert_eq!(found.0, "src/main.rs:42");
        assert!(
            found
                .1
                .unwrap_or_default()
                .contains("\"path\": \"src/main.rs\"")
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn slim_snapshot_cursor_pagination_and_item_hydration_work() {
        let mut tl = TimelineProjection::new();
        for turn in 0..4 {
            tl.push_user_message("main", format!("turn {turn}"), false);
            tl.push_reasoning_delta("main", &"r".repeat(600));
            tl.finalize_reasoning("main");
            let tc = format!("tc-{turn}");
            tl.on_tool_start("main", &tc, "msh", "cat big.log", Some(&"a".repeat(800)));
            tl.on_tool_output("main", &tc, &"o".repeat(4000));
            tl.on_tool_end("main", &tc, 0, turn as u64 + 1, 12);
            tl.push_text_delta("main", &format!("answer {turn}"));
            tl.finalize_assistant("main");
        }
        // 4 turns * 4 items = 16 items total.
        let opts = SnapshotOptions {
            limit_turns: Some(2),
            limit_items: Some(120),
            slim: true,
            view: TimelineView::Full,
        };
        let snap = tl.snapshot_with_options(opts);
        assert_eq!(snap.total_items, 16);
        assert!(snap.truncated);
        assert_eq!(snap.items.len(), 8);

        // Reasoning & ToolCall payloads should be slimmed with `omitted_bytes`.
        let reason_item = &snap.items[1];
        match &reason_item.kind {
            TimelineItemKind::Reasoning {
                text,
                omitted_bytes,
                ..
            } => {
                assert!(text.len() <= SLIM_REASONING_PREVIEW_BYTES);
                assert_eq!(*omitted_bytes, Some(600));
            }
            other => panic!("expected Reasoning, got {other:?}"),
        }
        let tool_item = &snap.items[2];
        match &tool_item.kind {
            TimelineItemKind::ToolCall {
                input,
                output,
                omitted_bytes,
                ..
            } => {
                assert!(input.is_none());
                assert!(output.is_none());
                assert_eq!(*omitted_bytes, Some(4800));
            }
            other => panic!("expected ToolCall, got {other:?}"),
        }

        // Lazy hydration returns the full original item untouched.
        let full_tool = tl.get_item(&tool_item.id).expect("full tool item");
        match &full_tool.kind {
            TimelineItemKind::ToolCall {
                input,
                output,
                omitted_bytes,
                ..
            } => {
                assert_eq!(input.as_deref().map(str::len), Some(800));
                assert_eq!(output.as_deref().map(str::len), Some(4000));
                assert_eq!(*omitted_bytes, None);
            }
            other => panic!("expected full ToolCall, got {other:?}"),
        }

        // Backward cursor pagination fetches the remaining 2 earlier turns cleanly.
        let first_id = snap.items[0].id.clone();
        let page1 = tl.history_before("s-1", Some(&first_id), opts);
        assert_eq!(page1.items.len(), 8);
        assert!(!page1.has_more);
        assert_eq!(page1.total_items, 16);
        assert_ne!(page1.items.last().unwrap().id, first_id);
    }

    #[test]
    fn merge_acp_replay_tail_splices_missing_history_before_woken_live_user_prompt() {
        let mut tl = TimelineProjection::new();
        // Settled historical turns already in local timeline.jsonl.
        tl.push_user_message("main", "turn 1", false);
        tl.push_text_delta("main", "reply 1");
        tl.finalize_assistant("main");
        tl.push_user_message("main", "turn 2", false);
        tl.push_text_delta("main", "reply 2");
        tl.finalize_assistant("main");

        // User wakes up the slept ACP worker with a brand-new live prompt BEFORE `session/load`
        // finishes delivering 2 external/missed historical turns ("turn 3" and "turn 4").
        tl.push_user_message("main", "new live prompt", false);

        let replay = vec![
            ("user".into(), "turn 1".into()),
            ("assistant".into(), "reply 1".into()),
            ("user".into(), "turn 2".into()),
            ("assistant".into(), "reply 2".into()),
            ("user".into(), "turn 3".into()),
            ("reasoning".into(), "thinking 3".into()),
            ("assistant".into(), "reply 3".into()),
            ("user".into(), "turn 4".into()),
            ("assistant".into(), "reply 4".into()),
        ];

        let patches = tl.merge_acp_replay_tail("main", &replay);
        assert_eq!(patches.len(), 1);
        assert!(
            matches!(patches[0], TimelinePatch::Reset { .. }),
            "splicing before a live tail must emit an atomic Reset patch"
        );

        let summary: Vec<(&str, &str)> = tl
            .items()
            .iter()
            .map(|it| match &it.kind {
                TimelineItemKind::UserMessage { text, .. } => ("user", text.as_str()),
                TimelineItemKind::Reasoning { text, .. } => ("reasoning", text.as_str()),
                TimelineItemKind::AssistantMessage { text, .. } => ("assistant", text.as_str()),
                _ => ("other", ""),
            })
            .collect();
        assert_eq!(
            summary,
            vec![
                ("user", "turn 1"),
                ("assistant", "reply 1"),
                ("user", "turn 2"),
                ("assistant", "reply 2"),
                ("user", "turn 3"),
                ("reasoning", "thinking 3"),
                ("assistant", "reply 3"),
                ("user", "turn 4"),
                ("assistant", "reply 4"),
                ("user", "new live prompt"),
            ]
        );
    }

    #[test]
    fn merge_acp_replay_tail_does_not_duplicate_when_only_live_prompt_is_new() {
        let mut tl = TimelineProjection::new();
        tl.push_user_message("main", "turn 1", false);
        tl.push_text_delta("main", "reply 1");
        tl.finalize_assistant("main");
        tl.push_user_message("main", "new live prompt", false);

        // Backend has no extra turns beyond turn 1.
        let replay = vec![
            ("user".into(), "turn 1".into()),
            ("assistant".into(), "reply 1".into()),
        ];
        let patches = tl.merge_acp_replay_tail("main", &replay);
        assert!(patches.is_empty());
        assert_eq!(tl.items().len(), 3);
    }

    #[test]
    fn merge_acp_replay_tail_appends_when_no_live_prompt_pending() {
        let mut tl = TimelineProjection::new();
        tl.push_user_message("main", "turn 1", false);
        tl.push_text_delta("main", "reply 1");
        tl.finalize_assistant("main");

        let replay = vec![
            ("user".into(), "turn 1".into()),
            ("assistant".into(), "reply 1".into()),
            ("user".into(), "turn 2".into()),
            ("assistant".into(), "reply 2".into()),
        ];
        let patches = tl.merge_acp_replay_tail("main", &replay);
        assert_eq!(patches.len(), 2);
        assert!(
            patches
                .iter()
                .all(|p| matches!(p, TimelinePatch::Append { .. }))
        );
    }

    #[test]
    fn merge_acp_replay_tail_matches_framed_agent_and_subagent_prompts_without_duplicating() {
        let mut tl = TimelineProjection::new();
        let agent_origin = workbench_proto::PromptOrigin::Agent {
            node_id: Some("worker-1".into()),
            session_id: Some("s-caller".into()),
            hop: 1,
            intent: None,
            message_id: None,
            in_reply_to: None,
        };
        tl.push_user_message_with_origin(
            "main",
            "please inspect tests",
            Some(agent_origin.clone()),
            false,
            Vec::new(),
        );
        tl.push_text_delta("main", "done inspecting");
        tl.finalize_assistant("main");

        let sub_origin = workbench_proto::PromptOrigin::Subagent {
            node_id: Some("worker-1".into()),
            session_id: "s-child".into(),
            event: workbench_proto::SubagentEvent::Completed,
        };
        let framed_agent =
            workbench_proto::format_model_prompt(&agent_origin, "please inspect tests");
        let framed_sub = workbench_proto::format_model_prompt(&sub_origin, "all checks green");

        let replay = vec![
            ("user".into(), framed_agent),
            ("assistant".into(), "done inspecting".into()),
            ("user".into(), framed_sub),
            ("assistant".into(), "acknowledged".into()),
        ];
        let patches = tl.merge_acp_replay_tail("main", &replay);
        // Only the genuinely new subagent turn (user + assistant) is appended, with decoded origin.
        assert_eq!(patches.len(), 2);
        assert!(matches!(
            &tl.items()[2].kind,
            TimelineItemKind::UserMessage { text, origin, .. }
                if text == "all checks green" && origin.as_ref() == Some(&sub_origin)
        ));
    }

    #[test]
    fn merge_acp_replay_tail_does_not_duplicate_when_woken_with_repeated_short_prompt() {
        let mut tl = TimelineProjection::new();
        // Earlier history already contains `"now"`, followed by 3 more settled turns.
        for (u, a) in [
            ("now", "still offline at 00:31"),
            ("ok, axen", "agreed on axen"),
            ("we didn't do it", "fair point"),
            ("is it back?", "still offline at 01:17"),
        ] {
            tl.push_user_message("main", u, false);
            tl.push_text_delta("main", a);
            tl.finalize_assistant("main");
        }

        // Idle ACP worker slept; hours later user wakes it with `"now"` again before
        // `session/load` finishes replaying the 4 earlier settled turns.
        tl.push_user_message("main", "now", false);
        let before_len = tl.items().len();

        let replay = vec![
            ("user".into(), "now".into()),
            ("assistant".into(), "still offline at 00:31".into()),
            ("user".into(), "ok, axen".into()),
            ("assistant".into(), "agreed on axen".into()),
            ("user".into(), "we didn't do it".into()),
            ("assistant".into(), "fair point".into()),
            ("user".into(), "is it back?".into()),
            ("assistant".into(), "still offline at 01:17".into()),
        ];

        let patches = tl.merge_acp_replay_tail("main", &replay);
        assert!(
            patches.is_empty(),
            "repeated live prompt must NOT match an earlier occurrence and re-append settled turns"
        );
        assert_eq!(tl.items().len(), before_len);
        assert!(matches!(
            &tl.items().last().unwrap().kind,
            TimelineItemKind::UserMessage { text, .. } if text == "now"
        ));
    }

    #[test]
    fn merge_acp_replay_tail_splices_external_turn_before_repeated_short_live_prompt() {
        let mut tl = TimelineProjection::new();
        for (u, a) in [
            ("now", "reply 0"),
            ("turn 2", "reply 2"),
            ("turn 3", "reply 3"),
        ] {
            tl.push_user_message("main", u, false);
            tl.push_text_delta("main", a);
            tl.finalize_assistant("main");
        }
        // User wakes slept worker with `"now"` again while 1 external turn (`"turn 4"`) was also
        // added on the backend before `"now"`.
        tl.push_user_message("main", "now", false);

        let replay = vec![
            ("user".into(), "now".into()),
            ("assistant".into(), "reply 0".into()),
            ("user".into(), "turn 2".into()),
            ("assistant".into(), "reply 2".into()),
            ("user".into(), "turn 3".into()),
            ("assistant".into(), "reply 3".into()),
            ("user".into(), "turn 4".into()),
            ("assistant".into(), "reply 4".into()),
        ];

        let patches = tl.merge_acp_replay_tail("main", &replay);
        assert_eq!(patches.len(), 1);
        assert!(matches!(patches[0], TimelinePatch::Reset { .. }));

        let users: Vec<&str> = tl
            .items()
            .iter()
            .filter_map(|it| match &it.kind {
                TimelineItemKind::UserMessage { text, .. } => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(users, vec!["now", "turn 2", "turn 3", "turn 4", "now"]);
        assert!(matches!(
            &tl.items().last().unwrap().kind,
            TimelineItemKind::UserMessage { text, .. } if text == "now"
        ));
    }

    #[test]
    fn merge_acp_replay_tail_handles_gapped_custom_command_and_rejects_single_item_interior_match()
    {
        // 1. Gapped suffix match: turn 3 was a custom slash command expanded on backend; turn 5 is
        //    genuinely new and should be appended without duplicating turns 1..4.
        let mut tl = TimelineProjection::new();
        for (u, a) in [
            ("turn 1", "reply 1"),
            ("turn 2", "reply 2"),
            ("/review", "review reply"),
            ("ok", "ok reply"),
        ] {
            tl.push_user_message("main", u, false);
            tl.push_text_delta("main", a);
            tl.finalize_assistant("main");
        }
        let replay = vec![
            ("user".into(), "turn 1".into()),
            ("assistant".into(), "reply 1".into()),
            ("user".into(), "turn 2".into()),
            ("assistant".into(), "reply 2".into()),
            ("user".into(), "Expanded review instructions...".into()),
            ("assistant".into(), "review reply".into()),
            ("user".into(), "ok".into()),
            ("assistant".into(), "ok reply".into()),
            ("user".into(), "turn 5".into()),
            ("assistant".into(), "reply 5".into()),
        ];
        let patches = tl.merge_acp_replay_tail("main", &replay);
        assert_eq!(patches.len(), 2);
        let users: Vec<&str> = tl
            .items()
            .iter()
            .filter_map(|it| match &it.kind {
                TimelineItemKind::UserMessage { text, .. } => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(users, vec!["turn 1", "turn 2", "/review", "ok", "turn 5"]);

        // 2. Diverged replay sharing only a single interior `"now"` must NEVER duplicate turns.
        let mut diverged = TimelineProjection::new();
        for (u, a) in [("turn A", "rA"), ("turn B", "rB"), ("now", "rNow")] {
            diverged.push_user_message("main", u, false);
            diverged.push_text_delta("main", a);
            diverged.finalize_assistant("main");
        }
        let unrelated_replay = vec![
            ("user".into(), "now".into()),
            ("assistant".into(), "old rNow".into()),
            ("user".into(), "unrelated 1".into()),
            ("assistant".into(), "u1".into()),
            ("user".into(), "unrelated 2".into()),
            ("assistant".into(), "u2".into()),
        ];
        assert!(
            diverged
                .merge_acp_replay_tail("main", &unrelated_replay)
                .is_empty()
        );
        assert_eq!(diverged.items().len(), 6);
    }

    #[test]
    fn bot_pure_filters_before_slicing_preserves_steering_and_paginates() {
        let mut tl = TimelineProjection::new();
        // Mix 12 background workflow turns with 3 human prompts (one steered into a workflow turn)
        // and 3 BotSay replies + 1 BotRollover divider.
        tl.push_bot_rollover("s-prev-0".into(), Some("Fresh shift".into()));
        for i in 0..12 {
            tl.push_user_message_with_origin(
                "main",
                format!("[Bot Wakeup Event] tick {i}"),
                Some(workbench_proto::PromptOrigin::Workflow {
                    run_id: "bot:demo".into(),
                    step: format!("ev_{i}"),
                }),
                false,
                Vec::new(),
            );
            tl.on_tool_start("main", &format!("tc-{i}"), "msh", "ls", None);
            tl.on_tool_end("main", &format!("tc-{i}"), 0, i as u64 + 1, 5);
            tl.push_text_delta("main", "internal hidden note");
            tl.finalize_assistant("main");
            if i == 1 {
                tl.push_user_message_with_origin(
                    "main",
                    "human normal 1",
                    Some(workbench_proto::PromptOrigin::Human),
                    false,
                    Vec::new(),
                );
                let p = tl.push_bot_say(
                    "bm_1".into(),
                    "reply 1".into(),
                    None,
                    Some("ambient".into()),
                    None,
                    None,
                );
                assert!(p.is_some());
                // Duplicate message_id must be ignored.
                assert!(
                    tl.push_bot_say("bm_1".into(), "dup".into(), None, None, None, None)
                        .is_none()
                );
            }
            if i == 6 {
                // Human steers directly into an active background workflow turn!
                tl.push_user_message_with_origin(
                    "main",
                    "human steered mid-workflow",
                    Some(workbench_proto::PromptOrigin::Human),
                    true,
                    Vec::new(),
                );
                assert!(
                    tl.push_bot_say(
                        "bm_2".into(),
                        "reply 2".into(),
                        Some("Update".into()),
                        Some("interrupt".into()),
                        Some("g_1".into()),
                        None,
                    )
                    .is_some()
                );
            }
            if i == 11 {
                tl.push_user_message_with_origin(
                    "main",
                    "human normal 3",
                    Some(workbench_proto::PromptOrigin::Human),
                    false,
                    Vec::new(),
                );
                assert!(
                    tl.push_bot_say("bm_3".into(), "reply 3".into(), None, None, None, None)
                        .is_some()
                );
            }
        }

        // Even with limit_turns=1 (which in Full view would drop everything before tick 11),
        // BotPure ignores limit_turns, filters FIRST, and slices pure items cleanly!
        let snap = tl.snapshot_with_options(SnapshotOptions {
            limit_turns: Some(1),
            limit_items: Some(4),
            slim: true,
            view: TimelineView::BotPure,
        });
        assert_eq!(snap.view, TimelineView::BotPure);
        assert_eq!(snap.total_items, 7); // 1 rollover + 3 human + 3 botsay
        assert!(snap.truncated);
        assert_eq!(snap.items.len(), 4);
        assert!(matches!(
            &snap.items[0].kind,
            TimelineItemKind::UserMessage { text, steering: true, .. } if text == "human steered mid-workflow"
        ));
        assert!(matches!(
            &snap.items[1].kind,
            TimelineItemKind::BotSay { message_id, .. } if message_id == "bm_2"
        ));
        assert!(matches!(
            &snap.items[2].kind,
            TimelineItemKind::UserMessage { text, .. } if text == "human normal 3"
        ));
        assert!(matches!(
            &snap.items[3].kind,
            TimelineItemKind::BotSay { message_id, .. } if message_id == "bm_3"
        ));

        // Backward pagination from the first item in `snap` returns the earlier 3 pure items!
        let page = tl.history_before(
            "s-demo",
            Some(&snap.items[0].id),
            SnapshotOptions {
                limit_turns: None,
                limit_items: Some(4),
                slim: true,
                view: TimelineView::BotPure,
            },
        );
        assert_eq!(page.total_items, 7);
        assert!(!page.has_more);
        assert_eq!(page.items.len(), 3);
        assert!(matches!(
            &page.items[0].kind,
            TimelineItemKind::BotRollover { from_session_id, .. } if from_session_id == "s-prev-0"
        ));
        assert!(matches!(
            &page.items[1].kind,
            TimelineItemKind::UserMessage { text, .. } if text == "human normal 1"
        ));
        assert!(matches!(
            &page.items[2].kind,
            TimelineItemKind::BotSay { message_id, .. } if message_id == "bm_1"
        ));
    }

    #[test]
    fn journal_compaction_preserves_older_bot_pure_items_beyond_turn_cap() {
        let mut tl = TimelineProjection::new();
        tl.push_user_message_with_origin(
            "main",
            "ancient human question",
            Some(workbench_proto::PromptOrigin::Human),
            false,
            Vec::new(),
        );
        tl.push_bot_say("bm_old".into(), "ancient bot reply".into(), None, None, None, None);
        for i in 0..10 {
            tl.push_user_message_with_origin(
                "main",
                format!("bg wake {i}"),
                Some(workbench_proto::PromptOrigin::Workflow {
                    run_id: "bot:x".into(),
                    step: format!("ev_{i}"),
                }),
                false,
                Vec::new(),
            );
            tl.push_text_delta("main", "bg output");
            tl.finalize_assistant("main");
        }
        let bounded = bound_items_for_journal(tl.items(), 3);
        assert!(bounded.iter().any(|it| matches!(
            &it.kind,
            TimelineItemKind::UserMessage { text, .. } if text == "ancient human question"
        )));
        assert!(bounded.iter().any(|it| matches!(
            &it.kind,
            TimelineItemKind::BotSay { message_id, .. } if message_id == "bm_old"
        )));
    }
}
