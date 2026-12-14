//! WebSocket & REST wire protocol types shared between `anix-web`, Tauri Desktop, and attach clients.

use std::collections::BTreeMap;
use std::path::PathBuf;

use anix_proto::provider::TokenUsage;
use anix_proto::trace::ContextWatermark;
use serde::{Deserialize, Serialize};

use crate::capabilities::{BackendCapabilities, ModelOptionInfo};
use crate::timeline::{TimelinePatch, TimelineSnapshot};
use crate::{
    ApprovalDecision, ApprovalPolicy, ApprovalSummary, ElicitationDecision, ElicitationSummary,
    PlanStep,
};

/// Wire protocol version negotiated during `HostFrame::Hello`.
pub const PROTOCOL_VERSION: u32 = 1;

/// Capability flags advertised by this host daemon in `HostFrame::Hello`.
pub const HOST_CAPABILITIES: &[&str] = &[
    "local_media",
    "seq_replay",
    "elicitation",
    "hive_reload",
    "ttl_register",
    "slim_timeline",
];

/// Serializable snapshot of a running tool call for WebUI / Desktop clients.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActiveToolSnapshot {
    pub id: String,
    pub name: String,
    pub cmd: String,
    pub elapsed_ms: u64,
    #[serde(default)]
    pub category: crate::ToolCategory,
}

/// Serializable snapshot of a running sub-agent (`asub` or legacy supervisor) for WebUI / Desktop.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueuedPromptSnapshot {
    pub id: String,
    pub text: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActiveSubagentSnapshot {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pid: Option<u32>,
    pub agent: String,
    pub model: String,
    pub task: String,
    pub is_async: bool,
    pub elapsed_ms: u64,
}

/// Serializable telemetry & status snapshot for one supervised worker.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkerSnapshot {
    pub worker_id: String,
    pub alive: bool,
    pub busy: bool,
    pub compacting: bool,
    pub receiving_reasoning: bool,
    pub provider: String,
    pub model: String,
    /// Clean daemon-resolved human display label for `model` (e.g. `DeepSeek-V4.1-Flash`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current_leaf: Option<u64>,
    pub session_usage: TokenUsage,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_cost_usd: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context: Option<ContextWatermark>,
    pub total_turns: u64,
    pub total_tools: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_exit_code: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub live_tps: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_ttft_ms: Option<u64>,
    pub active_tools: Vec<ActiveToolSnapshot>,
    pub plan_steps: Vec<PlanStep>,
    /// Full text + message ID of messages currently queued (in FIFO order), displayed in the
    /// unified Queue Drawer and restored back into the composer draft if the user clicks Stop.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub queued_prompts: Vec<QueuedPromptSnapshot>,
    pub active_holds_count: usize,
    pub active_subagents_count: usize,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub active_subagents: Vec<ActiveSubagentSnapshot>,
}

/// Complete serializable snapshot of one open workbench session.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionSnapshot {
    pub session_id: String,
    pub title: String,
    pub cwd: PathBuf,
    pub persisted: bool,
    pub focused_worker: String,
    pub policy: ApprovalPolicy,
    pub capabilities: BackendCapabilities,
    pub acp_replay_pending: bool,
    #[serde(default)]
    pub draft_model: String,
    #[serde(default)]
    pub draft_provider: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub draft_effort: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub import_source: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_node: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delegated_by: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_mode: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree_branch: Option<String>,
    pub workers: Vec<WorkerSnapshot>,
    pub pending_approvals: Vec<ApprovalSummary>,
    #[serde(default)]
    pub pending_elicitations: Vec<ElicitationSummary>,
    pub timeline: TimelineSnapshot,
}

/// Summary row in the left-hand Sessions sidebar (`GET /api/sessions`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionListItem {
    pub id: String,
    pub title: String,
    pub cwd: String,
    pub is_current_project: bool,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub created_at: String,
    pub updated_at: String,
    pub model: Option<String>,
    pub provider: Option<String>,
    pub acp_profile: Option<String>,
    pub acp_session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub import_source: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_node: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delegated_by: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_mode: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree_branch: Option<String>,
    /// Original repository root for managed worktree sessions (keeps orphan worktrees grouped under their real project).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree_repo_root: Option<String>,
    pub turn_count: usize,
    pub is_open: bool,
    pub is_busy: bool,
    pub has_pending_approval: bool,
    #[serde(default)]
    pub has_pending_elicitation: bool,
    #[serde(default)]
    pub has_unread: bool,
    /// Bounded (~140-char) plain-text snippet of the most recent assistant reply for Priority Triage cards.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_preview: Option<String>,
    /// Live running activity summary while busy or waiting for approval/input (e.g.
    /// `"Running run_command: cargo test"`, `"Thinking…"`, `"Approval: bash"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_activity: Option<String>,
}

/// Custom slash command (`commands/*.md`) or skill (`skills/*/SKILL.md`) discovered for `/`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CustomSlashCommandDto {
    pub name: String,
    pub description: String,
    pub source: String,
}

/// Host environment overview (`GET /api/host`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HostInfo {
    pub version: String,
    pub cwd: String,
    pub hostname: String,
    pub git_branch: Option<String>,
    pub git_dirty: bool,
    pub acp_available: bool,
    pub open_sessions: Vec<String>,
    pub active_session_id: String,
    pub known_models: Vec<String>,
    #[serde(default)]
    pub recent_models: Vec<String>,
    #[serde(default)]
    pub model_efforts: BTreeMap<String, String>,
    pub configured_providers: Vec<String>,
    /// Cached model catalogs per ACP profile (e.g. `agy`, `codex`, `claude`, `dsh`) for
    /// cold sessions and the New Session modal before an ACP worker is spawned.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub acp_models: BTreeMap<String, Vec<ModelOptionInfo>>,
    #[serde(default)]
    pub custom_commands: Vec<CustomSlashCommandDto>,
}

/// Request payload for `POST /api/sessions` (create a new native or ACP session).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CreateSessionRequest {
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub provider: Option<String>,
    #[serde(default)]
    pub effort: Option<String>,
    #[serde(default)]
    pub acp_profile: Option<String>,
    #[serde(default)]
    pub acp_resume_session: Option<String>,
    #[serde(default)]
    pub cwd: Option<String>,
    #[serde(default)]
    pub policy: Option<ApprovalPolicy>,
    /// Optional backend-native ACP mode ID (e.g. Codex `agent-full-access`, Claude `acceptEdits`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub acp_mode: Option<String>,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub parent_session_id: Option<String>,
    #[serde(default)]
    pub parent_node: Option<String>,
    #[serde(default)]
    pub delegated_by: Option<String>,
    #[serde(default)]
    pub workspace_mode: Option<String>,
    #[serde(default)]
    pub worktree_branch: Option<String>,
    #[serde(default)]
    pub worktree_repo_root: Option<String>,
    /// When `true`, open the session in the background without changing the host's focused session.
    #[serde(default)]
    pub background: bool,
}

/// Discovered external agent session (Antigravity / Claude Code / Codex) for native ACP `session/load`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExternalSessionDto {
    pub source: String,
    pub acp_profile: String,
    pub id: String,
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub updated_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    pub message_count: usize,
}

/// One node row in the interactive WAL DAG tree (`GET /api/sessions/:id/tree`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WalTreeNodeDto {
    pub id: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_id: Option<u64>,
    pub kind: String,
    pub ts: String,
    pub preview: String,
    pub full_text: String,
    pub depth: usize,
    pub lane: usize,
    pub prefix: String,
    pub on_active_lineage: bool,
    pub is_head: bool,
    pub is_branch_point: bool,
}

/// Response for `GET /api/sessions/:id/tree`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WalTreeResponse {
    pub session_id: String,
    pub supported: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_leaf: Option<u64>,
    pub total_nodes: usize,
    pub branch_count: usize,
    pub nodes: Vec<WalTreeNodeDto>,
}

const fn default_true() -> bool {
    true
}

/// Context composition breakdown (`GET /api/sessions/:id/context`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ContextBreakdownDto {
    pub supported: bool,
    #[serde(default = "default_true")]
    pub context_known: bool,
    #[serde(default)]
    pub is_estimated: bool,
    pub active_tokens: u64,
    pub max_tokens: u64,
    pub system_tokens: u64,
    pub user_tokens: u64,
    pub assistant_tokens: u64,
    pub thinking_tokens: u64,
    pub tool_call_tokens: u64,
    pub tool_output_tokens: u64,
    pub turns: usize,
    pub cache_read_tokens: u64,
    pub input_tokens: u64,
    pub output_tokens: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost_display: Option<String>,
}

/// Per-file diff entry (`GET /api/diff`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiffFileDto {
    pub path: String,
    pub status: String,
    pub additions: usize,
    pub deletions: usize,
    pub diff: String,
}

/// Response for `GET /api/diff`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiffResponse {
    pub cwd: String,
    pub branch: Option<String>,
    pub is_git_repo: bool,
    pub files: Vec<DiffFileDto>,
    pub raw_diff: String,
}

/// Uploaded media reference returned by `POST /api/media` (passed by ID/path into `SendPrompt`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UploadedMediaDto {
    pub id: String,
    pub mime: String,
    pub filename: String,
    pub bytes: usize,
    pub url: String,
}

/// Delivery semantics when submitting a user prompt while a worker is busy.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PromptDelivery {
    /// Queue safely until the current turn finishes naturally (default; never cancels in-flight work).
    #[default]
    Queue,
    /// Inject immediately into the active turn via the backend's native non-cancelling steering channel.
    Steer,
}

/// Typed commands sent by WebUI / Desktop clients over WebSocket (`/ws`).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ClientCommand {
    /// Subscribe to a session's live events and receive either missed events since `since_seq`
    /// or an immediate `SessionSnapshot` (optionally capped to the last `limit_turns` turns).
    Subscribe {
        session_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        since_seq: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        limit_turns: Option<usize>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        limit_items: Option<usize>,
        #[serde(default)]
        slim: bool,
    },
    /// Send a user prompt (queued by default when busy, or steered via native channel when `delivery=Steer`).
    SendPrompt {
        session_id: String,
        #[serde(default)]
        worker_id: Option<String>,
        text: String,
        #[serde(default)]
        media_ids: Vec<String>,
        /// Optional local `(mime, path)` attachments forwarded by same-machine attached TUIs.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        local_media: Vec<(String, PathBuf)>,
        #[serde(default)]
        delivery: PromptDelivery,
    },
    /// Promote queued inbox message(s) on a busy worker to immediate native steering (`Steer` / `Alt+M`).
    /// When `message_id` is `Some`, steers only that specific queued message; when `None`, steers all queued messages in FIFO order.
    SteerQueued {
        session_id: String,
        #[serde(default)]
        worker_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        message_id: Option<String>,
    },
    /// Remove a specific pending queued message from a busy worker's inbox (delete or edit back to input).
    CancelQueued {
        session_id: String,
        #[serde(default)]
        worker_id: Option<String>,
        message_id: String,
    },
    /// Interrupt the busy worker (`SIGINT`).
    Interrupt {
        session_id: String,
        #[serde(default)]
        worker_id: Option<String>,
    },
    /// Atomically resolve a pending shell approval across all connected clients.
    ResolveApproval {
        session_id: String,
        approval_id: String,
        decision: ApprovalDecision,
    },
    /// Atomically answer/decline/cancel a pending ACP `elicitation/create` across all clients.
    ResolveElicitation {
        session_id: String,
        elicitation_id: String,
        decision: ElicitationDecision,
    },
    /// Change live approval policy (`ask` | `auto` | `plan`) and/or backend-native ACP mode ID.
    SetPolicy {
        session_id: String,
        policy: ApprovalPolicy,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        mode: Option<String>,
    },
    /// Switch active model / provider / effort on the session.
    SetModel {
        session_id: String,
        model: String,
        #[serde(default)]
        effort: Option<String>,
    },
    /// Focus a different worker (`main`, `w1`, ...) inside the session.
    FocusWorker {
        session_id: String,
        worker_id: String,
    },
    /// Send `Anix-Control: compact` to the worker.
    Compact {
        session_id: String,
        #[serde(default)]
        worker_id: Option<String>,
    },
    /// Rewind the session's active WAL leaf to an earlier node (without reverting disk files).
    RewindLeaf { session_id: String, leaf_id: u64 },
    /// Fork a new WAL branch from `leaf_id` (or active leaf) and switch the worker onto it.
    ForkLeaf {
        session_id: String,
        #[serde(default)]
        leaf_id: Option<u64>,
        #[serde(default)]
        name: Option<String>,
    },
    /// Spawn a background worker (optionally with git worktree isolation).
    SpawnWorker {
        session_id: String,
        #[serde(default)]
        prompt: Option<String>,
        #[serde(default)]
        worktree: bool,
        #[serde(default)]
        fork: bool,
    },
    /// Terminate a non-`main` background worker owned by the host.
    StopWorker {
        session_id: String,
        worker_id: String,
    },
    /// Rename a session.
    RenameSession { session_id: String, title: String },
    /// Dynamically register a local Hive peer / channel sidecar (auto-unregistered on disconnect).
    RegisterPeer {
        id: String,
        endpoint: String,
        #[serde(default)]
        capabilities: Vec<String>,
        #[serde(default)]
        labels: BTreeMap<String, String>,
        #[serde(default)]
        taints: Vec<String>,
        #[serde(default)]
        cost_tier: Option<u8>,
    },
    /// Unregister a dynamically registered Hive peer.
    UnregisterPeer { id: String },
}

/// Typed live events broadcast from `anix-web` to connected WebUI / Desktop clients over `/ws`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ServerEvent {
    /// Complete session state snapshot (sent on subscribe or major state changes).
    Snapshot { snapshot: Box<SessionSnapshot> },
    /// Incremental timeline patch for real-time streaming without resending the full timeline.
    TimelinePatches {
        session_id: String,
        patches: Vec<TimelinePatch>,
    },
    /// Live worker telemetry / busy / context / plan update.
    WorkersUpdated {
        session_id: String,
        focused_worker: String,
        policy: ApprovalPolicy,
        capabilities: BackendCapabilities,
        acp_replay_pending: bool,
        workers: Vec<WorkerSnapshot>,
    },
    /// New interactive shell approval waiting for user confirmation.
    ApprovalRequested {
        session_id: String,
        approval: ApprovalSummary,
        pending_count: usize,
    },
    /// An approval was resolved (by this client or another attached client); dismiss modal.
    ApprovalResolved {
        session_id: String,
        approval_id: String,
        remaining_count: usize,
    },
    /// New interactive ACP `elicitation/create` question/form waiting for user response.
    ElicitationRequested {
        session_id: String,
        elicitation: ElicitationSummary,
        pending_count: usize,
    },
    /// An elicitation was answered/declined/canceled by any connected client; dismiss modal.
    ElicitationResolved {
        session_id: String,
        elicitation_id: String,
        remaining_count: usize,
    },
    /// The list of sessions changed (created, renamed, deleted, or busy state flipped).
    SessionsChanged,
    /// Host metadata changed (provider catalog refreshed, ACP profile models cached, or MRU updated).
    HostChanged,
    /// Non-fatal command or runtime error message for toast display.
    Error {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        session_id: Option<String>,
        message: String,
    },
}

/// Frames streamed from the `anix-agent` host daemon to attached frontends over a local socket.
///
/// One process (`workbench-host`) owns every worker and authoritative timeline; TUI / WebUI /
/// Desktop clients attach, send [`ClientCommand`]s, and consume identical sequenced [`ServerEvent`]s.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum HostFrame {
    /// Handshake sent immediately after the socket is accepted, carrying version & capabilities.
    Hello {
        pid: u32,
        version: String,
        #[serde(default)]
        protocol_version: u32,
        #[serde(default)]
        build_id: String,
        #[serde(default)]
        capabilities: Vec<String>,
        socket: String,
        hostname: String,
    },
    /// Sequenced workbench event (snapshots, timeline patches, approvals, elicitations, worker telemetry).
    Event {
        #[serde(default)]
        seq: u64,
        event: ServerEvent,
    },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn client_command_and_server_event_roundtrip_json() {
        let cmd = ClientCommand::ResolveApproval {
            session_id: "s-123".into(),
            approval_id: "apr-1".into(),
            decision: ApprovalDecision::AllowAlwaysSession,
        };
        let raw = serde_json::to_string(&cmd).unwrap();
        let parsed: ClientCommand = serde_json::from_str(&raw).unwrap();
        assert!(matches!(
            parsed,
            ClientCommand::ResolveApproval {
                decision: ApprovalDecision::AllowAlwaysSession,
                ..
            }
        ));

        let ev = ServerEvent::ApprovalResolved {
            session_id: "s-123".into(),
            approval_id: "apr-1".into(),
            remaining_count: 0,
        };
        let ev_raw = serde_json::to_string(&ev).unwrap();
        let ev_parsed: ServerEvent = serde_json::from_str(&ev_raw).unwrap();
        assert!(matches!(
            ev_parsed,
            ServerEvent::ApprovalResolved {
                remaining_count: 0,
                ..
            }
        ));
    }
}
