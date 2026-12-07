//! Canonical UI-agnostic session timeline projection (`TimelineProjection`).
//!
//! Wire DTOs (`TimelineItem`, `TimelineItemKind`, `TimelinePatch`, `TimelineSnapshot`,
//! `DeltaField`, `NoticeSeverity`) live in `workbench-proto` and are re-exported here.

use std::collections::BTreeMap;

use crate::session::{AcpTurnMeta, now_rfc3339};
use crate::wal_view::ReplayEntry;
pub use workbench_proto::timeline::{
    DeltaField, NoticeSeverity, TimelineItem, TimelineItemKind, TimelinePatch, TimelineSnapshot,
};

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

    pub fn snapshot(&self) -> TimelineSnapshot {
        TimelineSnapshot {
            seq: self.seq,
            items: self.items.clone(),
        }
    }

    /// Return a tail-windowed snapshot containing at most `limit_turns` recent user turns
    /// (plus all trailing items after the Nth-from-last `UserMessage`), keeping large session
    /// reconnects sub-millisecond.
    pub fn snapshot_limited(&self, limit_turns: Option<usize>) -> TimelineSnapshot {
        let Some(limit) = limit_turns.filter(|&n| n > 0) else {
            return self.snapshot();
        };
        let mut user_positions: Vec<usize> = self
            .items
            .iter()
            .enumerate()
            .filter_map(|(i, it)| {
                matches!(it.kind, TimelineItemKind::UserMessage { .. }).then_some(i)
            })
            .collect();
        if user_positions.len() <= limit {
            return self.snapshot();
        }
        let cut_idx = user_positions.remove(user_positions.len() - limit);
        TimelineSnapshot {
            seq: self.seq,
            items: self.items[cut_idx..].to_vec(),
        }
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
        let seq = self.bump_seq();
        let item = TimelineItem {
            seq,
            id,
            ts: now_rfc3339(),
            kind,
        };
        let idx = self.items.len();
        self.items.push(item.clone());
        (idx, TimelinePatch::Append { item })
    }

    /// Clear the timeline and emit a `Reset` patch.
    pub fn clear(&mut self) -> TimelinePatch {
        self.items.clear();
        self.active_reasoning.clear();
        self.active_assistant.clear();
        self.active_tools.clear();
        let seq = self.bump_seq();
        TimelinePatch::Reset {
            seq,
            items: Vec::new(),
        }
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
                ReplayEntry::User { text } => {
                    let id = self.next_id("msg");
                    self.append_item(
                        id,
                        TimelineItemKind::UserMessage {
                            worker_id: worker_id.to_owned(),
                            text: text.clone(),
                            steering: false,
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
                    self.append_item(
                        id.clone(),
                        TimelineItemKind::ToolCall {
                            tool_call_id: id,
                            worker_id: worker_id.to_owned(),
                            name: name.clone(),
                            cmd: cmd.clone(),
                            output: output.clone(),
                            exit_code: *exit_code,
                            turn_id: None,
                            duration_ms: None,
                            running: false,
                            waiting: false,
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
        self.items.clear();
        self.active_reasoning.clear();
        self.active_assistant.clear();
        self.active_tools.clear();
        for (role, text) in messages {
            let id = self.next_id("msg");
            let kind = if role == "user" {
                TimelineItemKind::UserMessage {
                    worker_id: worker_id.to_owned(),
                    text: text.clone(),
                    steering: false,
                }
            } else {
                TimelineItemKind::AssistantMessage {
                    worker_id: worker_id.to_owned(),
                    text: text.clone(),
                    streaming: false,
                    model: None,
                    provider: None,
                    input_tokens: None,
                    output_tokens: None,
                }
            };
            self.append_item(id, kind);
        }
        let seq = self.bump_seq();
        TimelinePatch::Reset {
            seq,
            items: self.items.clone(),
        }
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
                patches.push(TimelinePatch::UpdateAssistantMeta {
                    seq,
                    id,
                    model: m,
                    provider: p,
                    input_tokens: in_t,
                    output_tokens: out_t,
                });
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
        let id = self.next_id("msg");
        let (_, patch) = self.append_item(
            id,
            TimelineItemKind::UserMessage {
                worker_id: worker_id.to_owned(),
                text: text.into(),
                steering,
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
            let id = item.id.clone();
            let seq = self.bump_seq();
            return TimelinePatch::AppendDelta {
                seq,
                id,
                field: DeltaField::Reasoning,
                delta: delta.to_owned(),
            };
        }
        let id = self.next_id("reason");
        let (idx, patch) = self.append_item(
            id,
            TimelineItemKind::Reasoning {
                worker_id: worker_id.to_owned(),
                text: delta.to_owned(),
                streaming: true,
            },
        );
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
            let id = item.id.clone();
            let seq = self.bump_seq();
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
            id,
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
        Some(TimelinePatch::UpdateAssistantMeta {
            seq,
            id,
            model: m,
            provider: p,
            input_tokens: in_t,
            output_tokens: out_t,
        })
    }

    pub fn finalize_reasoning(&mut self, worker_id: &str) -> Option<TimelinePatch> {
        let idx = self.active_reasoning.remove(worker_id)?;
        let item = self.items.get_mut(idx)?;
        if let TimelineItemKind::Reasoning { streaming, .. } = &mut item.kind {
            *streaming = false;
        }
        let id = item.id.clone();
        let seq = self.bump_seq();
        Some(TimelinePatch::Finalize { seq, id })
    }

    pub fn finalize_assistant(&mut self, worker_id: &str) -> Option<TimelinePatch> {
        let idx = self.active_assistant.remove(worker_id)?;
        let item = self.items.get_mut(idx)?;
        if let TimelineItemKind::AssistantMessage { streaming, .. } = &mut item.kind {
            *streaming = false;
        }
        let id = item.id.clone();
        let seq = self.bump_seq();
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
    ) -> Vec<TimelinePatch> {
        let mut patches = self.finalize_streams(worker_id);
        let id = self.next_id("tool");
        let (idx, patch) = self.append_item(
            id,
            TimelineItemKind::ToolCall {
                tool_call_id: tool_call_id.to_owned(),
                worker_id: worker_id.to_owned(),
                name: name.to_owned(),
                cmd: cmd.to_owned(),
                output: None,
                exit_code: None,
                turn_id: None,
                duration_ms: None,
                running: true,
                waiting: false,
            },
        );
        self.active_tools
            .insert((worker_id.to_owned(), tool_call_id.to_owned()), idx);
        patches.push(patch);
        patches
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
        if let TimelineItemKind::ToolCall { output, .. } = &mut item.kind {
            *output = Some(raw_output.to_owned());
        }
        let id = item.id.clone();
        let seq = self.bump_seq();
        Some(TimelinePatch::UpdateToolOutput {
            seq,
            id,
            raw_output: raw_output.to_owned(),
        })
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
        Some(TimelinePatch::SetToolWaiting { seq, id, waiting })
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
        Some(TimelinePatch::FinishTool {
            seq,
            id,
            exit_code,
            turn_id,
            duration_ms,
        })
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

        let p_tool = tl.on_tool_start("main", "tc-1", "shell", "git status");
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
                ReplayEntry::User { text: "hi".into() },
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
}
