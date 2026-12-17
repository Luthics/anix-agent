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

/// Options controlling timeline tail slicing and slim wire projection.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SnapshotOptions {
    pub limit_turns: Option<usize>,
    pub limit_items: Option<usize>,
    pub slim: bool,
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
}

/// One backward-paginated slice of earlier timeline items (`GET /api/sessions/{id}/history`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TimelineHistoryPage {
    pub session_id: String,
    pub items: Vec<TimelineItem>,
    pub total_items: usize,
    pub has_more: bool,
}
