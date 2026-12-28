//! Canonical serializable timeline DTOs (`TimelineItem`, `TimelinePatch`, `TimelineSnapshot`).

use serde::{Deserialize, Serialize};

use crate::{PlanStep, PromptOrigin};

/// Canonical semantic category for a tool call (computed once by daemon, consumed by WebUI & TUI).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolCategory {
    Read,
    ReadImage,
    Write,
    Edit,
    Search,
    Commands,
    WebSearch,
    WebFetch,
    Subagents,
    Plan,
    Questions,
    #[default]
    Tools,
}

/// Visual tone for a structured tool parameter chip.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolChipTone {
    #[default]
    Default,
    Warn,
    Accent,
}

/// Single structured parameter chip rendered on a tool call card (e.g. `cwd`, `unsandboxed`, `wait 5s`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolParamChip {
    pub key: String,
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default)]
    pub tone: ToolChipTone,
}

/// Structured tool-kind specific payload normalized once by daemon.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ToolCallDetail {
    Shell {
        command: String,
        command_first_line: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cwd: Option<String>,
        #[serde(default)]
        unsandboxed: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        background_label: Option<String>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        chips: Vec<ToolParamChip>,
    },
    Plan {
        steps: Vec<PlanStep>,
        summary: String,
    },
}

/// Canonical normalized presentation metadata computed by daemon for any `ToolCall`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolCallMeta {
    pub category: ToolCategory,
    /// Human-readable short summary (e.g. `toolSummary`, `Check camera LAN reachability`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    /// Optional structured shell or plan payload.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<ToolCallDetail>,
}

/// Semantic severity for workbench notices (mapped to terminal colors or web badges by each UI).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NoticeSeverity {
    Info,
    Success,
    Muted,
    Warning,
    Error,
    Accent,
}

/// Which text field of a streaming timeline item received an incremental delta.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeltaField {
    Reasoning,
    AssistantText,
}

/// Media attachment reference rendered on a user timeline bubble.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TimelineMedia {
    pub id: String,
    pub url: String,
    pub mime: String,
    pub filename: String,
}

/// First-class participant identity attached to multi-party or external-protocol timeline messages.
///
/// Always optional (`None` on legacy single-user sessions) so existing `timeline.jsonl` logs
/// deserialize unchanged with zero migration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MessageSender {
    pub id: String,
    pub name: String,
    /// Participant role/source kind (`"human"` | `"bot"` | `"external_bot"` | `"bridge"` | `"system"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    /// `true` when sent by the local viewer (right-aligned bubble); `false` for other parties (left-aligned).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub is_self: Option<bool>,
    /// Optional 1–2 char monogram shown in the compact sender avatar.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub avatar_text: Option<String>,
    /// Optional subtle source/protocol badge (e.g. `"External Bot"`, `"Bridge"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub badge: Option<String>,
}

/// Structured conversation / execution item stored in a session timeline.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum TimelineItemKind {
    UserMessage {
        worker_id: String,
        text: String,
        /// Authoritative daemon-stamped provenance (`None` for legacy/imported history).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        origin: Option<PromptOrigin>,
        #[serde(default)]
        steering: bool,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        media: Vec<TimelineMedia>,
        /// Optional first-class participant identity for multi-party / external-protocol rooms.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        sender: Option<MessageSender>,
    },
    Reasoning {
        worker_id: String,
        text: String,
        #[serde(default)]
        streaming: bool,
        /// When non-empty, `text` is a collapsed preview and the full reasoning (`omitted_bytes`
        /// original UTF-8 bytes) can be fetched on demand via `/api/sessions/{id}/items/{item_id}`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        omitted_bytes: Option<usize>,
    },
    AssistantMessage {
        worker_id: String,
        text: String,
        #[serde(default)]
        streaming: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        model: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        provider: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        input_tokens: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        output_tokens: Option<u64>,
    },
    ToolCall {
        tool_call_id: String,
        worker_id: String,
        name: String,
        cmd: String,
        /// Optional structured/formatted tool input arguments (bounded) shown when expanded.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        input: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        output: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        exit_code: Option<i32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        turn_id: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        duration_ms: Option<u64>,
        #[serde(default)]
        running: bool,
        #[serde(default)]
        waiting: bool,
        /// When non-empty, large `input`/`output` payloads were omitted from a slim snapshot
        /// (`omitted_bytes` original UTF-8 bytes) and can be hydrated on expand via
        /// `/api/sessions/{id}/items/{item_id}`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        omitted_bytes: Option<usize>,
        /// Daemon-normalized semantic category, human summary, and structured shell/plan detail.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        meta: Option<Box<ToolCallMeta>>,
    },
    Notice {
        severity: NoticeSeverity,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        worker_id: Option<String>,
        text: String,
    },
    Compact {
        worker_id: String,
        reason: String,
        checkpoint_turn: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        ctx_pct: Option<u64>,
    },
    Fold {
        worker_id: String,
        from_turn: u64,
        to_turn: u64,
        summary: String,
    },
    /// First-class explicit Bot-to-Human reply (`anix-agent bot say`), stored directly in the
    /// session timeline so Bot chat uses the unified WebSocket / cache / pagination pipeline.
    BotSay {
        message_id: String,
        text: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        title: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        level: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        goal_id: Option<String>,
        /// Optional first-class participant identity (e.g. external protocol bot / bridged sender).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        sender: Option<MessageSender>,
    },
    /// Subtle session roll-over divider linking a fresh Bot shift to its retired predecessor.
    BotRollover {
        from_session_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        note: Option<String>,
    },
}

/// Sequence-numbered timeline entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TimelineItem {
    pub seq: u64,
    pub id: String,
    pub ts: String,
    #[serde(flatten)]
    pub kind: TimelineItemKind,
}

/// Incremental mutation emitted for live WebUI / Desktop / attach sync.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum TimelinePatch {
    Append {
        item: TimelineItem,
    },
    AppendDelta {
        seq: u64,
        id: String,
        field: DeltaField,
        delta: String,
    },
    Finalize {
        seq: u64,
        id: String,
    },
    UpdateAssistantMeta {
        seq: u64,
        id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        model: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        provider: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        input_tokens: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        output_tokens: Option<u64>,
    },
    UpdateToolInput {
        seq: u64,
        id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cmd: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        input: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        meta: Option<Box<ToolCallMeta>>,
    },
    UpdateToolOutput {
        seq: u64,
        id: String,
        raw_output: String,
    },
    SetToolWaiting {
        seq: u64,
        id: String,
        waiting: bool,
    },
    FinishTool {
        seq: u64,
        id: String,
        exit_code: i32,
        turn_id: u64,
        duration_ms: u64,
    },
    Reset {
        seq: u64,
        items: Vec<TimelineItem>,
    },
}

/// Default item window for `TimelineView::BotPure` snapshots & backward pagination.
pub const DEFAULT_BOT_PURE_LIMIT_ITEMS: usize = 40;

/// Wire projection view controlling which timeline items are returned and streamed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TimelineView {
    /// Full underlying workbench transcript (tools, reasoning, assistant text, notices, etc.).
    #[default]
    Full,
    /// Pure human ↔ Bot dialogue stream (human `UserMessage`s incl. steering, `BotSay`, `BotRollover`).
    BotPure,
}

impl TimelineView {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Full => "full",
            Self::BotPure => "bot_pure",
        }
    }

    pub fn parse_opt(raw: Option<&str>) -> Self {
        match raw.map(str::trim).map(str::to_ascii_lowercase).as_deref() {
            Some("bot_pure") | Some("bot-pure") | Some("botpure") => Self::BotPure,
            _ => Self::Full,
        }
    }
}

/// Returns `true` when `item` belongs in the pure human ↔ Bot conversation view.
/// Matches ALL direct human `UserMessage`s (whether `steering` is `true` or `false`),
/// explicit `BotSay` replies, `BotRollover` shift dividers, and fatal `Error` notices
/// (routine `Info`/`Muted`/`Warning` notices stay hidden to keep Bot chat noise-free).
pub fn is_bot_pure_item(item: &TimelineItem) -> bool {
    match &item.kind {
        TimelineItemKind::UserMessage {
            origin,
            text,
            media,
            ..
        } => {
            let is_human = origin.as_ref().is_none_or(|o| o.is_human());
            is_human && (!text.trim().is_empty() || !media.is_empty())
        }
        TimelineItemKind::BotSay { .. } | TimelineItemKind::BotRollover { .. } => true,
        TimelineItemKind::Notice {
            severity: NoticeSeverity::Error,
            ..
        } => true,
        _ => false,
    }
}

/// Filter outbound `TimelinePatch` frames according to a subscriber's `TimelineView`.
/// In `BotPure` view, hidden `tool_call`, `reasoning`, `assistant_message`, and `append_delta`
/// traffic is dropped on the server so clients only receive visible pure dialogue updates.
pub fn filter_patches_for_view(patches: &[TimelinePatch], view: TimelineView) -> Vec<TimelinePatch> {
    if view == TimelineView::Full {
        return patches.to_vec();
    }
    let mut out = Vec::new();
    for patch in patches {
        match patch {
            TimelinePatch::Append { item } if is_bot_pure_item(item) => {
                out.push(TimelinePatch::Append { item: item.clone() });
            }
            TimelinePatch::Reset { seq, items } => {
                out.push(TimelinePatch::Reset {
                    seq: *seq,
                    items: items
                        .iter()
                        .filter(|it| is_bot_pure_item(it))
                        .cloned()
                        .collect(),
                });
            }
            _ => {}
        }
    }
    out
}

/// Options controlling timeline tail slicing, slim wire projection, and semantic view filtering.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SnapshotOptions {
    pub limit_turns: Option<usize>,
    pub limit_items: Option<usize>,
    pub slim: bool,
    pub view: TimelineView,
}

/// Serializable point-in-time snapshot of a session's timeline.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TimelineSnapshot {
    pub seq: u64,
    pub items: Vec<TimelineItem>,
    /// Total number of timeline items held in memory before `limit_turns` / `limit_items` slicing.
    #[serde(default)]
    pub total_items: usize,
    /// True when earlier items were omitted due to tail windowing.
    #[serde(default)]
    pub truncated: bool,
    /// Wire projection view used to build this snapshot (`full` by default).
    #[serde(default)]
    pub view: TimelineView,
}

/// One backward-paginated slice of earlier timeline items (`GET /api/sessions/{id}/history`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TimelineHistoryPage {
    pub session_id: String,
    pub items: Vec<TimelineItem>,
    pub total_items: usize,
    pub has_more: bool,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::AgentMessageIntent;

    fn mk_item(id: &str, kind: TimelineItemKind) -> TimelineItem {
        TimelineItem {
            seq: 1,
            id: id.to_owned(),
            ts: "2026-12-28T10:00:00Z".to_owned(),
            kind,
        }
    }

    #[test]
    fn bot_pure_filter_keeps_human_including_steering_and_drops_background_and_tools() {
        let human = mk_item(
            "u1",
            TimelineItemKind::UserMessage {
                worker_id: "main".into(),
                text: "hello".into(),
                origin: Some(PromptOrigin::Human),
                steering: false,
                media: Vec::new(),
                sender: None,
            },
        );
        let human_steer = mk_item(
            "u2",
            TimelineItemKind::UserMessage {
                worker_id: "main".into(),
                text: "steer during workflow".into(),
                origin: Some(PromptOrigin::Human),
                steering: true,
                media: Vec::new(),
                sender: None,
            },
        );
        let legacy_human = mk_item(
            "u3",
            TimelineItemKind::UserMessage {
                worker_id: "main".into(),
                text: "legacy".into(),
                origin: None,
                steering: false,
                media: Vec::new(),
                sender: None,
            },
        );
        let workflow_wake = mk_item(
            "w1",
            TimelineItemKind::UserMessage {
                worker_id: "main".into(),
                text: "[Bot Wakeup Event]".into(),
                origin: Some(PromptOrigin::Workflow {
                    run_id: "bot:test".into(),
                    step: "ev_1".into(),
                }),
                steering: false,
                media: Vec::new(),
                sender: None,
            },
        );
        let peer_msg = mk_item(
            "a1",
            TimelineItemKind::UserMessage {
                worker_id: "main".into(),
                text: "peer ping".into(),
                origin: Some(PromptOrigin::Agent {
                    node_id: None,
                    session_id: Some("s-1".into()),
                    hop: 1,
                    intent: Some(AgentMessageIntent::Notice),
                    message_id: None,
                    in_reply_to: None,
                }),
                steering: false,
                media: Vec::new(),
                sender: None,
            },
        );
        let bot_say = mk_item(
            "bs1",
            TimelineItemKind::BotSay {
                message_id: "bm_1".into(),
                text: "done!".into(),
                title: None,
                level: Some("ambient".into()),
                goal_id: None,
                sender: None,
            },
        );
        let rollover = mk_item(
            "r1",
            TimelineItemKind::BotRollover {
                from_session_id: "s-prev".into(),
                note: Some("shift handoff".into()),
            },
        );
        let tool = mk_item(
            "t1",
            TimelineItemKind::ToolCall {
                tool_call_id: "tc1".into(),
                worker_id: "main".into(),
                name: "shell".into(),
                cmd: "ls".into(),
                input: None,
                output: None,
                exit_code: Some(0),
                turn_id: Some(1),
                duration_ms: Some(10),
                running: false,
                waiting: false,
                omitted_bytes: None,
                meta: None,
            },
        );
        let assistant = mk_item(
            "as1",
            TimelineItemKind::AssistantMessage {
                worker_id: "main".into(),
                text: "internal summary".into(),
                streaming: false,
                model: None,
                provider: None,
                input_tokens: None,
                output_tokens: None,
            },
        );

        let err_notice = mk_item(
            "n_err",
            TimelineItemKind::Notice {
                worker_id: Some("main".into()),
                severity: NoticeSeverity::Error,
                text: "✗ [main] provider error: failed to construct executor".into(),
            },
        );
        let warn_notice = mk_item(
            "n_warn",
            TimelineItemKind::Notice {
                worker_id: Some("main".into()),
                severity: NoticeSeverity::Warning,
                text: "⚠ [main] minor warning".into(),
            },
        );
        let info_notice = mk_item(
            "n_info",
            TimelineItemKind::Notice {
                worker_id: Some("main".into()),
                severity: NoticeSeverity::Info,
                text: "info".into(),
            },
        );
        let muted_notice = mk_item(
            "n_muted",
            TimelineItemKind::Notice {
                worker_id: Some("main".into()),
                severity: NoticeSeverity::Muted,
                text: "finished (exit=0)".into(),
            },
        );

        assert!(is_bot_pure_item(&human));
        assert!(is_bot_pure_item(&human_steer));
        assert!(is_bot_pure_item(&legacy_human));
        assert!(is_bot_pure_item(&bot_say));
        assert!(is_bot_pure_item(&rollover));
        assert!(is_bot_pure_item(&err_notice));
        assert!(!is_bot_pure_item(&warn_notice));
        assert!(!is_bot_pure_item(&info_notice));
        assert!(!is_bot_pure_item(&muted_notice));
        assert!(!is_bot_pure_item(&workflow_wake));
        assert!(!is_bot_pure_item(&peer_msg));
        assert!(!is_bot_pure_item(&tool));
        assert!(!is_bot_pure_item(&assistant));

        let patches = vec![
            TimelinePatch::Append { item: human.clone() },
            TimelinePatch::Append { item: tool.clone() },
            TimelinePatch::AppendDelta {
                seq: 2,
                id: "as1".into(),
                field: DeltaField::AssistantText,
                delta: "chunk".into(),
            },
            TimelinePatch::Append {
                item: bot_say.clone(),
            },
            TimelinePatch::FinishTool {
                seq: 3,
                id: "t1".into(),
                exit_code: 0,
                turn_id: 1,
                duration_ms: 5,
            },
            TimelinePatch::Reset {
                seq: 4,
                items: vec![workflow_wake, human_steer.clone(), assistant, rollover.clone()],
            },
        ];

        let filtered = filter_patches_for_view(&patches, TimelineView::BotPure);
        assert_eq!(filtered.len(), 3);
        assert!(matches!(&filtered[0], TimelinePatch::Append { item } if item.id == "u1"));
        assert!(matches!(&filtered[1], TimelinePatch::Append { item } if item.id == "bs1"));
        match &filtered[2] {
            TimelinePatch::Reset { seq, items } => {
                assert_eq!(*seq, 4);
                let ids: Vec<&str> = items.iter().map(|it| it.id.as_str()).collect();
                assert_eq!(ids, vec!["u2", "r1"]);
            }
            other => panic!("expected Reset patch, got {other:?}"),
        }

        // Full view passes all patches untouched.
        assert_eq!(filter_patches_for_view(&patches, TimelineView::Full).len(), patches.len());
    }

    #[test]
    fn timeline_view_serde_and_parse_roundtrip() {
        assert_eq!(TimelineView::default(), TimelineView::Full);
        assert_eq!(TimelineView::parse_opt(Some("bot_pure")), TimelineView::BotPure);
        assert_eq!(TimelineView::parse_opt(Some("BOT-PURE")), TimelineView::BotPure);
        assert_eq!(TimelineView::parse_opt(None), TimelineView::Full);
        assert_eq!(TimelineView::parse_opt(Some("unknown")), TimelineView::Full);
        let snap: TimelineSnapshot = serde_json::from_str(r#"{"seq":1,"items":[]}"#).unwrap();
        assert_eq!(snap.view, TimelineView::Full);
        let pure_snap = TimelineSnapshot {
            seq: 2,
            items: Vec::new(),
            total_items: 0,
            truncated: false,
            view: TimelineView::BotPure,
        };
        let encoded = serde_json::to_string(&pure_snap).unwrap();
        assert!(encoded.contains(r#""view":"bot_pure""#));
    }

    #[test]
    fn message_sender_roundtrips_and_legacy_json_omits_sender_cleanly() {
        // 1. Legacy JSON without `sender` deserializes with `sender: None` and omits it on re-encode.
        let legacy_user = r#"{"seq":1,"id":"m1","ts":"2026-12-28T10:00:00Z","kind":"user_message","worker_id":"main","text":"hi"}"#;
        let parsed_user: TimelineItem = serde_json::from_str(legacy_user).unwrap();
        match &parsed_user.kind {
            TimelineItemKind::UserMessage { sender, text, .. } => {
                assert_eq!(text, "hi");
                assert!(sender.is_none());
            }
            other => panic!("expected UserMessage, got {other:?}"),
        }
        assert!(!serde_json::to_string(&parsed_user).unwrap().contains("sender"));

        let legacy_bot = r#"{"seq":2,"id":"b1","ts":"2026-12-28T10:00:01Z","kind":"bot_say","message_id":"bm_1","text":"ok"}"#;
        let parsed_bot: TimelineItem = serde_json::from_str(legacy_bot).unwrap();
        match &parsed_bot.kind {
            TimelineItemKind::BotSay { sender, text, .. } => {
                assert_eq!(text, "ok");
                assert!(sender.is_none());
            }
            other => panic!("expected BotSay, got {other:?}"),
        }
        assert!(!serde_json::to_string(&parsed_bot).unwrap().contains("sender"));

        // 2. Populated `MessageSender` round-trips cleanly on both UserMessage and BotSay.
        let sender = MessageSender {
            id: "ext:coze-1".into(),
            name: "Alice".into(),
            kind: Some("external_bot".into()),
            is_self: Some(false),
            avatar_text: Some("AL".into()),
            badge: Some("A2A".into()),
        };
        let item = mk_item(
            "bs_sender",
            TimelineItemKind::BotSay {
                message_id: "bm_sender".into(),
                text: "hello from external protocol".into(),
                title: None,
                level: Some("ambient".into()),
                goal_id: None,
                sender: Some(sender.clone()),
            },
        );
        let raw = serde_json::to_string(&item).unwrap();
        assert!(raw.contains(r#""avatar_text":"AL""#));
        assert!(raw.contains(r#""is_self":false"#));
        let back: TimelineItem = serde_json::from_str(&raw).unwrap();
        assert_eq!(back, item);
    }
}
