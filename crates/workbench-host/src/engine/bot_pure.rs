//! Unified `TimelineView::BotPure` projection, native `BotSay` / `BotRollover` emission,
//! and single-source `timeline.jsonl` + `prev_session_id` rollover chain pagination.

use std::collections::HashSet;
use std::path::Path;

use workbench_core::bots::BotMessage;
use workbench_core::session::{SessionMeta, now_rfc3339};
use workbench_core::wal_view::{ReplayEntry, load_recent_replay};
use workbench_core::workbench::TimelineProjection;
use workbench_core::workbench::timeline::TIMELINE_JOURNAL_FILE;
use workbench_proto::{
    DEFAULT_BOT_PURE_LIMIT_ITEMS, ServerEvent, SnapshotOptions, TimelineHistoryPage, TimelineItem,
    TimelineSnapshot, TimelineView, is_bot_pure_item,
};

use super::WorkbenchEngine;

/// Maximum number of rolled-over predecessor sessions walked when assembling `BotPure` history.
const MAX_ROLLOVER_CHAIN_DEPTH: usize = 16;

fn load_cold_session_pure_items(dir: &Path, meta: &SessionMeta) -> Vec<TimelineItem> {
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
            let needs_materialize = guard
                .host
                .session(&canonical)
                .map(|s| !s.persisted)
                .ok_or_else(|| format!("session `{session_id}` not found"))?;
            if needs_materialize {
                let (dir, meta) = {
                    let s = guard.host.session(&canonical).unwrap();
                    (s.session_dir.clone(), s.meta.clone())
                };
                if guard.host.store.materialize_session(&dir, &meta).is_ok()
                    && let Some(s) = guard.host.session_mut(&canonical)
                {
                    s.mark_persisted();
                }
            }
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
            let needs_materialize = guard
                .host
                .session(&canonical)
                .map(|s| !s.persisted)
                .ok_or_else(|| format!("session `{new_session_id}` not found"))?;
            if needs_materialize {
                let (d, m) = {
                    let s = guard.host.session(&canonical).unwrap();
                    (s.session_dir.clone(), s.meta.clone())
                };
                if guard.host.store.materialize_session(&d, &m).is_ok()
                    && let Some(s) = guard.host.session_mut(&canonical)
                {
                    s.mark_persisted();
                }
            }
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

    /// Assemble the chronological `BotPure` stream purely from `sess.timeline` + the
    /// `prev_session_id` rollover chain (zero `messages.jsonl` reads or legacy backfill).
    pub(super) fn collect_bot_pure_timeline(
        &self,
        session_id: &str,
    ) -> Result<(String, u64, Vec<TimelineItem>), String> {
        let canonical = self.ensure_session_loaded(session_id)?;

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
            let mem_segment = {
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
                    (sid, items, sess.meta.prev_session_id.clone())
                })
            };
            if let Some((sid, items, prev_link)) = mem_segment {
                visited.insert(sid);
                reverse_segments.push(items);
                next_prev = prev_link;
                continue;
            }

            // Cold path: resolve directory under lock, read `timeline.jsonl` lock-free.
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
        let (_canonical, head_seq, merged) = self.collect_bot_pure_timeline(session_id)?;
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
        let (canonical, _head_seq, merged) = self.collect_bot_pure_timeline(session_id)?;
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
