//! Canonical serializable timeline DTOs (`TimelineItem`, `TimelinePatch`, `TimelineSnapshot`).

use serde::{Deserialize, Serialize};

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

/// Structured conversation / execution item stored in a session timeline.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum TimelineItemKind {
    UserMessage {
        worker_id: String,
        text: String,
        #[serde(default)]
        steering: bool,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        media: Vec<TimelineMedia>,
    },
    Reasoning {
        worker_id: String,
        text: String,
        #[serde(default)]
        streaming: bool,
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

/// Serializable point-in-time snapshot of a session's timeline.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TimelineSnapshot {
    pub seq: u64,
    pub items: Vec<TimelineItem>,
    /// Total number of timeline items held in memory before `limit_turns` tail slicing.
    #[serde(default)]
    pub total_items: usize,
    /// True when earlier items were omitted due to `limit_turns`.
    #[serde(default)]
    pub truncated: bool,
}
