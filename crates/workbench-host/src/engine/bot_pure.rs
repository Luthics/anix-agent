//! Unified `TimelineView::BotPure` projection, native `BotSay` / `BotRollover` emission,
//! legacy `messages.jsonl` automatic compatibility merge, and cross-rollover chained history.

use std::collections::{HashMap, HashSet};

use workbench_core::bots::{BotMessage, BotMessageKind, BotStore};
use workbench_core::session::{SessionMeta, now_rfc3339};
use workbench_core::wal_view::{ReplayEntry, load_recent_replay};
use workbench_core::workbench::TimelineProjection;
use workbench_core::workbench::timeline::TIMELINE_JOURNAL_FILE;
use workbench_proto::{
    DEFAULT_BOT_PURE_LIMIT_ITEMS, PromptOrigin, ServerEvent, SnapshotOptions, TimelineHistoryPage,
    TimelineItem, TimelineItemKind, TimelineSnapshot, TimelineView, is_bot_pure_item,
    parse_rfc3339_unix, unix_secs_to_rfc3339,
};

use super::WorkbenchEngine;

/// Maximum number of rolled-over predecessor sessions walked when assembling `BotPure` history.
const MAX_ROLLOVER_CHAIN_DEPTH: usize = 16;

/// Parse an RFC 3339 timestamp into Unix milliseconds (preserving `.SSS` fractional precision when
/// present), falling back to `fallback_unix * 1000`.
pub(super) fn parse_rfc3339_millis(ts: &str, fallback_unix: i64) -> i64 {
    let Some(secs) = parse_rfc3339_unix(ts) else {
        return fallback_unix.saturating_mul(1000);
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

struct ChainSegment {
    session_id: String,
    items: Vec<TimelineItem>,
}

fn load_cold_session_pure_items(dir: &std::path::Path, meta: &SessionMeta) -> Vec<TimelineItem> {
    let mut tl = TimelineProjection::new();
    let journal_path = dir.join(TIMELINE_JOURNAL_FILE);
    let hydrated = tl.hydrate_from_journal(&journal_path);
    if hydrated {
        return tl
            .items()
            .iter()
            .filter(|it| is_bot_pure_item(it))
            .cloned()
            .collect();
    }
    // Fallback for retired native sessions that only wrote `main.wal.jsonl` without `timeline.jsonl`.
    if meta.active_wal.exists() {
        let replay = load_recent_replay(&meta.active_wal, meta.active_leaf, 200);
        let mut out = Vec::new();
        for (idx, entry) in replay.into_iter().enumerate() {
            if let ReplayEntry::User { text, origin } = entry {
                let item = TimelineItem {
                    seq: 0,
                    id: format!("wal-u-{idx}"),
                    ts: meta.updated_at.clone(),
                    kind: TimelineItemKind::UserMessage {
                        worker_id: "main".to_owned(),
                        text,
                        origin,
                        steering: false,
                        media: Vec::new(),
                    },
                };
                if is_bot_pure_item(&item) {
                    out.push(item);
                }
            }
        }
        return out;
    }
    Vec::new()
}

fn bot_message_to_synthetic_item(m: &BotMessage) -> TimelineItem {
    let ts = if m.ts.trim().is_empty() {
        unix_secs_to_rfc3339(m.created_at_unix)
    } else {
        m.ts.clone()
    };
    match m.kind {
        BotMessageKind::Proactive => TimelineItem {
            seq: 0,
            id: format!("botsay-{}", m.id),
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
            id: format!("rollover-{}", m.id),
            ts,
            kind: TimelineItemKind::BotRollover {
                from_session_id: m.previous_session_id.clone().unwrap_or_default(),
                note: (!m.text.trim().is_empty()).then(|| m.text.clone()),
            },
        },
        BotMessageKind::ArchiveUser => TimelineItem {
            seq: 0,
            id: format!("archive-{}", m.id),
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
            id: format!("archive-{}", m.id),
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

/// Stable chronological two-pointer merge of native timeline items (already in exact sequence
/// order) with un-migrated legacy `messages.jsonl` entries for the same shift. On equal-millisecond
/// timestamps, favors native items (e.g., a human prompt precedes the bot's reply in the same second).
fn merge_native_and_legacy_shift(
    native: Vec<TimelineItem>,
    legacy: Vec<(i64, TimelineItem)>,
) -> Vec<TimelineItem> {
    if legacy.is_empty() {
        return native;
    }
    if native.is_empty() {
        return legacy.into_iter().map(|(_, it)| it).collect();
    }
    let mut out = Vec::with_capacity(native.len() + legacy.len());
    let mut i = 0usize;
    let mut j = 0usize;
    let native_ts: Vec<i64> = native
        .iter()
        .map(|it| parse_rfc3339_millis(&it.ts, 0))
        .collect();
    while i < native.len() && j < legacy.len() {
        if native_ts[i] <= legacy[j].0 {
            out.push(native[i].clone());
            i += 1;
        } else {
            out.push(legacy[j].1.clone());
            j += 1;
        }
    }
    while i < native.len() {
        out.push(native[i].clone());
        i += 1;
    }
    while j < legacy.len() {
        out.push(legacy[j].1.clone());
        j += 1;
    }
    out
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

    /// Assemble the complete chronological `BotPure` item stream for `session_id`, combining:
    /// 1. Native `is_bot_pure_item` items from `session_id` and its `prev_session_id` rollover chain
    ///    (namespacing ancestor IDs as `<ancestor_sid>::<item_id>` to avoid collisions).
    /// 2. Legacy `bots/<id>/messages.jsonl` entries (`Proactive`, `Rollover`, `ArchiveUser`,
    ///    `ArchiveAssistant`) not yet natively present in the chain, guaranteeing 100% zero-loss
    ///    compatibility for pre-upgrade Bots.
    pub(super) fn collect_bot_pure_timeline_with_store(
        &self,
        session_id: &str,
        bot_store: &BotStore,
    ) -> Result<(String, u64, Vec<TimelineItem>), String> {
        let canonical = self.ensure_session_loaded(session_id)?;
        let (head_seq, head_meta, head_items) = {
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
            (sess.timeline.seq(), sess.meta.clone(), pure)
        };

        let mut visited: HashSet<String> = HashSet::new();
        visited.insert(canonical.clone());

        let mut reverse_segments: Vec<ChainSegment> = vec![ChainSegment {
            session_id: canonical.clone(),
            items: head_items,
        }];

        // Walk `prev_session_id` chain backwards (oldest loaded last, then reversed).
        let mut next_prev = head_meta.prev_session_id.clone();
        while let Some(prev_sid) = next_prev {
            if reverse_segments.len() >= MAX_ROLLOVER_CHAIN_DEPTH {
                break;
            }
            if prev_sid.trim().is_empty() || !visited.insert(prev_sid.clone()) {
                break;
            }
            // Fast path: check in-memory open sessions first.
            let mem_hit: Option<(String, Option<String>, Vec<TimelineItem>)> = {
                let guard = self.lock_inner();
                guard.host.session(&prev_sid).map(|sess| {
                    let sid = sess.meta.id.clone();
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
                    (sid, sess.meta.prev_session_id.clone(), items)
                })
            };

            if let Some((sid, parent_prev, items)) = mem_hit {
                visited.insert(sid.clone());
                reverse_segments.push(ChainSegment {
                    session_id: sid,
                    items,
                });
                next_prev = parent_prev;
                continue;
            }

            // Cold path: look up session directory under lock, then read disk lock-free.
            let disk_lookup = {
                let guard = self.lock_inner();
                guard.host.store.find_session(&prev_sid)
            };
            let Some((dir, meta)) = disk_lookup else {
                break;
            };
            let sid = meta.id.clone();
            visited.insert(sid.clone());
            let mut items = load_cold_session_pure_items(&dir, &meta);
            for it in &mut items {
                it.id = format!("{sid}::{}", it.id);
            }
            reverse_segments.push(ChainSegment {
                session_id: sid,
                items,
            });
            next_prev = meta.prev_session_id;
        }

        // Chronological shift order: oldest ancestor -> ... -> current head session.
        reverse_segments.reverse();
        let segments = reverse_segments;

        let mut segment_idx_by_sid: HashMap<String, usize> = HashMap::new();
        let mut seen_bot_say_ids: HashSet<String> = HashSet::new();
        let mut seen_rollover_from: HashSet<String> = HashSet::new();
        for (idx, seg) in segments.iter().enumerate() {
            segment_idx_by_sid.insert(seg.session_id.clone(), idx);
            for it in &seg.items {
                match &it.kind {
                    TimelineItemKind::BotSay { message_id, .. } => {
                        seen_bot_say_ids.insert(message_id.clone());
                    }
                    TimelineItemKind::BotRollover {
                        from_session_id, ..
                    } if !from_session_id.is_empty() => {
                        seen_rollover_from.insert(from_session_id.clone());
                    }
                    _ => {}
                }
            }
        }

        let mut pre_chain_archive: Vec<TimelineItem> = Vec::new();
        let mut per_segment_legacy: Vec<Vec<(i64, TimelineItem)>> =
            (0..segments.len()).map(|_| Vec::new()).collect();

        if let Some(bot_id) = resolve_bot_id_for_session(&head_meta, bot_store) {
            let bot_messages = bot_store.list_messages(&bot_id, 0);
            let last_rollover_idx = bot_messages
                .iter()
                .rposition(|m| m.kind == BotMessageKind::Rollover);
            let head_seg_idx = segments.len().saturating_sub(1);

            for (msg_idx, m) in bot_messages.iter().enumerate() {
                match m.kind {
                    BotMessageKind::Proactive => {
                        if seen_bot_say_ids.contains(&m.id) {
                            continue;
                        }
                        let item = bot_message_to_synthetic_item(m);
                        let ts_ms = parse_rfc3339_millis(&item.ts, m.created_at_unix);
                        if let Some(ref msid) = m.session_id {
                            if let Some(&seg_idx) = segment_idx_by_sid.get(msid) {
                                per_segment_legacy[seg_idx].push((ts_ms, item));
                            } else {
                                pre_chain_archive.push(item);
                            }
                        } else if last_rollover_idx.is_none_or(|r| msg_idx > r) {
                            per_segment_legacy[head_seg_idx].push((ts_ms, item));
                        } else {
                            pre_chain_archive.push(item);
                        }
                    }
                    BotMessageKind::Rollover => {
                        if let Some(ref prev_sid) = m.previous_session_id
                            && seen_rollover_from.contains(prev_sid)
                        {
                            continue;
                        }
                        pre_chain_archive.push(bot_message_to_synthetic_item(m));
                    }
                    BotMessageKind::ArchiveUser | BotMessageKind::ArchiveAssistant => {
                        if let Some(ref msid) = m.session_id
                            && segment_idx_by_sid.contains_key(msid)
                        {
                            // Native timeline for `msid` is already in `segments`; avoid duplicating.
                            continue;
                        }
                        pre_chain_archive.push(bot_message_to_synthetic_item(m));
                    }
                }
            }
        }

        let mut merged: Vec<TimelineItem> = Vec::new();
        let mut seen_item_ids: HashSet<String> = HashSet::new();
        for item in pre_chain_archive {
            if seen_item_ids.insert(item.id.clone()) {
                merged.push(item);
            }
        }
        for (seg, legacy) in segments.into_iter().zip(per_segment_legacy.into_iter()) {
            for item in merge_native_and_legacy_shift(seg.items, legacy) {
                if seen_item_ids.insert(item.id.clone()) {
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
