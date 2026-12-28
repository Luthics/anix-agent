//! Unified `TimelineView::BotPure` projection, native `BotSay` / `BotRollover` emission,
//! one-time idempotent backfill of legacy `messages.jsonl` into `timeline.jsonl`, and
//! pure `timeline` + `prev_session_id` rollover chain pagination.

use std::collections::HashSet;
use std::path::Path;

use workbench_core::bots::{BotMessage, BotMessageKind, BotStore};
use workbench_core::session::{SessionMeta, now_rfc3339, save_session_meta};
use workbench_core::wal_view::{ReplayEntry, load_recent_replay};
use workbench_core::workbench::TimelineProjection;
use workbench_core::workbench::timeline::TIMELINE_JOURNAL_FILE;
use workbench_proto::{
    DEFAULT_BOT_PURE_LIMIT_ITEMS, PromptOrigin, ServerEvent, SnapshotOptions, TimelineHistoryPage,
    TimelineItem, TimelineItemKind, TimelineSnapshot, TimelineView, is_bot_pure_item,
    unix_secs_to_rfc3339,
};

use super::WorkbenchEngine;

/// Maximum number of rolled-over predecessor sessions walked when assembling `BotPure` history.
const MAX_ROLLOVER_CHAIN_DEPTH: usize = 16;

fn bot_id_from_meta(meta: &SessionMeta) -> Option<&str> {
    meta.source
        .as_deref()
        .and_then(|s| s.strip_prefix("bot:"))
        .or_else(|| {
            meta.workflow_run_id
                .as_deref()
                .and_then(|s| s.strip_prefix("bot:"))
        })
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

fn resolve_bot_id_for_session(meta: &SessionMeta, store: &BotStore) -> Option<String> {
    if let Some(id) = bot_id_from_meta(meta) {
        return Some(id.to_owned());
    }
    // Fallback for legacy / manually-attached bot sessions created before `source = "bot:<id>"`.
    for bot in store.list() {
        if bot.session_id.as_deref() == Some(meta.id.as_str())
            || bot.previous_session_ids.iter().any(|r| r == &meta.id)
        {
            return Some(bot.id);
        }
    }
    None
}

fn bot_message_to_backfill_item(m: &BotMessage) -> TimelineItem {
    let ts = if m.ts.trim().is_empty() {
        unix_secs_to_rfc3339(m.created_at_unix)
    } else {
        m.ts.clone()
    };
    let id = format!("botmsg-{}", m.id);
    match m.kind {
        BotMessageKind::Proactive => TimelineItem {
            seq: 0,
            id,
            ts,
            kind: TimelineItemKind::BotSay {
                message_id: m.id.clone(),
                text: m.text.clone(),
                title: m.title.clone(),
                level: m.level.clone(),
                goal_id: m.goal_id.clone(),
            },
        },
        BotMessageKind::Rollover => TimelineItem {
            seq: 0,
            id,
            ts,
            kind: TimelineItemKind::BotRollover {
                from_session_id: m.previous_session_id.clone().unwrap_or_default(),
                note: (!m.text.trim().is_empty()).then(|| m.text.clone()),
            },
        },
        BotMessageKind::ArchiveUser => TimelineItem {
            seq: 0,
            id,
            ts,
            kind: TimelineItemKind::UserMessage {
                worker_id: "main".to_owned(),
                text: m.text.clone(),
                origin: Some(PromptOrigin::Human),
                steering: false,
                media: Vec::new(),
            },
        },
        BotMessageKind::ArchiveAssistant => TimelineItem {
            seq: 0,
            id,
            ts,
            kind: TimelineItemKind::BotSay {
                message_id: m.id.clone(),
                text: m.text.clone(),
                title: None,
                level: Some("ambient".to_owned()),
                goal_id: None,
            },
        },
    }
}

/// Partition legacy `messages.jsonl` entries belonging to `session_id` (plus pre-rollover archive
/// entries when `include_pre_chain` is true, i.e. `prev_session_id.is_none()`).
fn partition_legacy_messages_for_session(
    bot_messages: &[BotMessage],
    session_id: &str,
    include_pre_chain: bool,
) -> (Vec<TimelineItem>, Vec<TimelineItem>) {
    let last_rollover_idx = bot_messages
        .iter()
        .rposition(|m| m.kind == BotMessageKind::Rollover);

    let mut pre_shift = Vec::new();
    let mut in_shift = Vec::new();
    for (idx, m) in bot_messages.iter().enumerate() {
        match m.kind {
            BotMessageKind::Proactive => {
                if m.session_id.as_deref() == Some(session_id) {
                    in_shift.push(bot_message_to_backfill_item(m));
                } else if m.session_id.is_none() && last_rollover_idx.is_none_or(|r| idx > r) {
                    in_shift.push(bot_message_to_backfill_item(m));
                } else if include_pre_chain {
                    pre_shift.push(bot_message_to_backfill_item(m));
                }
            }
            BotMessageKind::Rollover
            | BotMessageKind::ArchiveUser
            | BotMessageKind::ArchiveAssistant => {
                if include_pre_chain {
                    pre_shift.push(bot_message_to_backfill_item(m));
                }
            }
        }
    }
    (pre_shift, in_shift)
}

fn load_cold_session_pure_items(
    dir: &Path,
    meta: &mut SessionMeta,
    bot_store: &BotStore,
) -> Vec<TimelineItem> {
    let mut tl = TimelineProjection::new();
    let journal_path = dir.join(TIMELINE_JOURNAL_FILE);
    let hydrated = tl.hydrate_from_journal(&journal_path);
    if !hydrated && meta.active_wal.exists() {
        let replay = load_recent_replay(&meta.active_wal, meta.active_leaf, 200);
        for entry in replay {
            if let ReplayEntry::User { text, origin } = entry {
                tl.push_user_message_with_origin("main", text, origin, false, Vec::new());
            }
        }
    }

    // One-time backfill for a cold retired predecessor session if it predated the single-source timeline.
    if !meta.bot_messages_backfilled
        && let Some(bot_id) = resolve_bot_id_for_session(meta, bot_store)
    {
        let bot_messages = bot_store.list_messages(&bot_id, 0);
        let (pre, in_s) = partition_legacy_messages_for_session(
            &bot_messages,
            &meta.id,
            meta.prev_session_id.is_none(),
        );
        if tl.backfill_bot_pure_items(pre, in_s) > 0 || !meta.bot_messages_backfilled {
            meta.bot_messages_backfilled = true;
            let _ = save_session_meta(dir, meta);
        }
    }

    tl.items()
        .iter()
        .filter(|it| is_bot_pure_item(it))
        .cloned()
        .collect()
}

impl WorkbenchEngine {
    /// Append a first-class explicit `BotSay` item into `session_id`'s timeline (persisted to
    /// `timeline.jsonl`) and broadcast a live `ServerEvent::TimelinePatches` event.
    pub fn push_bot_say(&self, session_id: &str, msg: &BotMessage) -> Result<bool, String> {
        let canonical = self.ensure_session_loaded(session_id)?;
        let (patch_opt, persist_target) = {
            let mut guard = self.lock_inner();
            let Some(sess) = guard.host.session_mut(&canonical) else {
                return Err(format!("session `{session_id}` not found"));
            };
            let patch = sess.timeline.push_bot_say(
                msg.id.clone(),
                msg.text.clone(),
                msg.title.clone(),
                msg.level.clone(),
                msg.goal_id.clone(),
                Some(msg.ts.clone()),
            );
            if patch.is_some() {
                sess.meta.updated_at = now_rfc3339();
                let target = sess
                    .persisted
                    .then(|| (sess.session_dir.clone(), sess.meta.clone()));
                (patch, target)
            } else {
                (None, None)
            }
        };
        if let Some((dir, meta)) = persist_target {
            self.schedule_meta_persist(dir, meta);
        }
        if let Some(patch) = patch_opt {
            self.emit(ServerEvent::TimelinePatches {
                session_id: canonical,
                patches: vec![patch],
            });
            Ok(true)
        } else {
            Ok(false)
        }
    }

    /// Record a Bot Session Roll-over link (`prev_session_id = from_session_id`) on `new_session_id`,
    /// append a first-class `BotRollover` item to its timeline, persist `meta.json`, and broadcast
    /// the live `TimelinePatches` update.
    pub fn push_bot_rollover(
        &self,
        new_session_id: &str,
        from_session_id: &str,
        note: Option<String>,
    ) -> Result<(), String> {
        let canonical = self.ensure_session_loaded(new_session_id)?;
        let (patch, dir, meta) = {
            let mut guard = self.lock_inner();
            let Some(sess) = guard.host.session_mut(&canonical) else {
                return Err(format!("session `{new_session_id}` not found"));
            };
            sess.meta.prev_session_id = Some(from_session_id.to_owned());
            sess.meta.bot_messages_backfilled = true;
            sess.meta.updated_at = now_rfc3339();
            let patch = sess
                .timeline
                .push_bot_rollover(from_session_id.to_owned(), note);
            (patch, sess.session_dir.clone(), sess.meta.clone())
        };
        self.persist_meta_sync(&dir, &meta);
        self.emit(ServerEvent::TimelinePatches {
            session_id: canonical,
            patches: vec![patch],
        });
        Ok(())
    }

    /// One-time idempotent backfill of legacy `bots/<id>/messages.jsonl` records into an open
    /// Bot session's `timeline.jsonl`. After the first pass stamps `meta.bot_messages_backfilled = true`,
    /// every subsequent call is an O(1) memory flag check with ZERO `messages.jsonl` disk reads!
    pub fn backfill_legacy_bot_messages_if_needed_with_store(
        &self,
        session_id: &str,
        bot_store: &BotStore,
    ) -> Result<usize, String> {
        let meta = {
            let guard = self.lock_inner();
            let Some(sess) = guard.host.session(session_id) else {
                return Err(format!("session `{session_id}` not found"));
            };
            if sess.meta.bot_messages_backfilled {
                return Ok(0);
            }
            sess.meta.clone()
        };

        let Some(bot_id) = resolve_bot_id_for_session(&meta, bot_store) else {
            return Ok(0);
        };

        // Read `messages.jsonl` lock-free.
        let bot_messages = bot_store.list_messages(&bot_id, 0);
        let (pre_shift, in_shift) = partition_legacy_messages_for_session(
            &bot_messages,
            &meta.id,
            meta.prev_session_id.is_none(),
        );

        let (inserted, persist_target) = {
            let mut guard = self.lock_inner();
            let Some(sess) = guard.host.session_mut(session_id) else {
                return Ok(0);
            };
            if sess.meta.bot_messages_backfilled {
                return Ok(0);
            }
            let count = sess.timeline.backfill_bot_pure_items(pre_shift, in_shift);
            sess.meta.bot_messages_backfilled = true;
            let target = sess
                .persisted
                .then(|| (sess.session_dir.clone(), sess.meta.clone()));
            (count, target)
        };

        if let Some((dir, updated_meta)) = persist_target {
            self.persist_meta_sync(&dir, &updated_meta);
        }
        Ok(inserted)
    }

    /// Assemble the chronological `BotPure` stream purely from `sess.timeline` + the
    /// `prev_session_id` rollover chain (triggering one-time legacy backfill only when
    /// `meta.bot_messages_backfilled` is still `false`).
    pub(super) fn collect_bot_pure_timeline_with_store(
        &self,
        session_id: &str,
        bot_store: &BotStore,
    ) -> Result<(String, u64, Vec<TimelineItem>), String> {
        let canonical = self.ensure_session_loaded(session_id)?;
        let _ = self.backfill_legacy_bot_messages_if_needed_with_store(&canonical, bot_store)?;

        let (head_seq, mut next_prev, head_items) = {
            let guard = self.lock_inner();
            let Some(sess) = guard.host.session(&canonical) else {
                return Err(format!("session `{session_id}` not found"));
            };
            let pure: Vec<TimelineItem> = sess
                .timeline
                .items()
                .iter()
                .filter(|it| is_bot_pure_item(it))
                .cloned()
                .collect();
            (
                sess.timeline.seq(),
                sess.meta.prev_session_id.clone(),
                pure,
            )
        };

        // Fast path: single-shift session with no rollover predecessor (zero allocations for chain).
        if next_prev.as_deref().is_none_or(|s| s.trim().is_empty()) {
            return Ok((canonical, head_seq, head_items));
        }

        let mut visited: HashSet<String> = HashSet::new();
        visited.insert(canonical.clone());
        let mut reverse_segments: Vec<Vec<TimelineItem>> = vec![head_items];

        while let Some(prev_sid) = next_prev {
            if reverse_segments.len() >= MAX_ROLLOVER_CHAIN_DEPTH {
                break;
            }
            if prev_sid.trim().is_empty() || !visited.insert(prev_sid.clone()) {
                break;
            }
            // Fast path: predecessor already loaded in memory.
            let mem_is_loaded = {
                let guard = self.lock_inner();
                guard.host.session(&prev_sid).is_some()
            };
            if mem_is_loaded {
                let _ = self.backfill_legacy_bot_messages_if_needed_with_store(&prev_sid, bot_store);
                let guard = self.lock_inner();
                if let Some(sess) = guard.host.session(&prev_sid) {
                    let sid = sess.meta.id.clone();
                    visited.insert(sid.clone());
                    let items: Vec<TimelineItem> = sess
                        .timeline
                        .items()
                        .iter()
                        .filter(|it| is_bot_pure_item(it))
                        .cloned()
                        .map(|mut it| {
                            it.id = format!("{sid}::{}", it.id);
                            it
                        })
                        .collect();
                    reverse_segments.push(items);
                    next_prev = sess.meta.prev_session_id.clone();
                    continue;
                }
            }

            // Cold path: resolve directory under lock, read `timeline.jsonl` lock-free.
            let disk_lookup = {
                let guard = self.lock_inner();
                guard.host.store.find_session(&prev_sid)
            };
            let Some((dir, mut meta)) = disk_lookup else {
                break;
            };
            let sid = meta.id.clone();
            visited.insert(sid.clone());
            let mut items = load_cold_session_pure_items(&dir, &mut meta, bot_store);
            for it in &mut items {
                it.id = format!("{sid}::{}", it.id);
            }
            reverse_segments.push(items);
            next_prev = meta.prev_session_id;
        }

        reverse_segments.reverse();
        let mut merged = Vec::new();
        let mut seen_ids = HashSet::new();
        for seg in reverse_segments {
            for item in seg {
                if seen_ids.insert(item.id.clone()) {
                    merged.push(item);
                }
            }
        }
        Ok((canonical, head_seq, merged))
    }

    pub fn build_bot_pure_snapshot(
        &self,
        session_id: &str,
        opts: SnapshotOptions,
    ) -> Result<TimelineSnapshot, String> {
        let store = BotStore::open_default();
        self.build_bot_pure_snapshot_with_store(session_id, opts, &store)
    }

    pub fn build_bot_pure_snapshot_with_store(
        &self,
        session_id: &str,
        opts: SnapshotOptions,
        bot_store: &BotStore,
    ) -> Result<TimelineSnapshot, String> {
        let (_canonical, head_seq, merged) =
            self.collect_bot_pure_timeline_with_store(session_id, bot_store)?;
        let total_items = merged.len();
        let cap = opts
            .limit_items
            .filter(|&n| n > 0)
            .unwrap_or(DEFAULT_BOT_PURE_LIMIT_ITEMS);
        let start_idx = total_items.saturating_sub(cap);
        Ok(TimelineSnapshot {
            seq: head_seq,
            total_items,
            truncated: start_idx > 0,
            view: TimelineView::BotPure,
            items: merged[start_idx..].to_vec(),
        })
    }

    pub fn get_bot_pure_history(
        &self,
        session_id: &str,
        before_id: Option<&str>,
        opts: SnapshotOptions,
    ) -> Result<TimelineHistoryPage, String> {
        let store = BotStore::open_default();
        self.get_bot_pure_history_with_store(session_id, before_id, opts, &store)
    }

    pub fn get_bot_pure_history_with_store(
        &self,
        session_id: &str,
        before_id: Option<&str>,
        opts: SnapshotOptions,
        bot_store: &BotStore,
    ) -> Result<TimelineHistoryPage, String> {
        let (canonical, _head_seq, merged) =
            self.collect_bot_pure_timeline_with_store(session_id, bot_store)?;
        let total_items = merged.len();
        let end_idx = match before_id {
            Some(id) => match merged.iter().position(|it| it.id == id) {
                Some(idx) => idx,
                None => {
                    return Ok(TimelineHistoryPage {
                        session_id: canonical,
                        items: Vec::new(),
                        total_items,
                        has_more: false,
                    });
                }
            },
            None => total_items,
        };
        let cap = opts
            .limit_items
            .filter(|&n| n > 0)
            .unwrap_or(DEFAULT_BOT_PURE_LIMIT_ITEMS);
        let start_idx = end_idx.saturating_sub(cap);
        Ok(TimelineHistoryPage {
            session_id: canonical,
            items: merged[start_idx..end_idx].to_vec(),
            total_items,
            has_more: start_idx > 0,
        })
    }
}
