//! `workbench-proto` — UI-agnostic Layer 3 wire protocol and serializable DTOs for Anix Workbench.
//!
//! Shared by `workbench-core`, `anix-agent`, `anix-web`, and future Tauri Desktop clients.

pub mod capabilities;
pub mod context_inject;
pub mod local_ipc;
pub mod os_proc;
pub mod paths;
pub mod protocol;
pub mod time;
pub mod timeline;
pub mod tool_norm;
pub mod visual_ui;

use serde::{Deserialize, Serialize};

pub use capabilities::{
    AGY_BYPASS_MODE_ID, AcpRunStartMeta, BackendCapabilities, BackendKind, EffortControlSpec,
    ModeControlSpec, ModeOptionInfo, ModelOptionInfo, acp_mode_requires_pool_switch,
    agy_bypass_mode_option, is_agy_bypass_mode, policy_for_acp_mode,
};
pub use context_inject::{
    ANIX_PLATFORM_CTX_ID, ANIX_PLATFORM_CTX_PROMPT, ANIX_PLATFORM_CTX_VERSION,
    ANIX_PLUGINS_CTX_ID, apply_incremental_context, context_content_hash, extract_at_mentions,
    format_context_ref, prepend_context_blocks, strip_anix_injected_prefixes,
};
pub use local_ipc::{
    ENV_HOST_SOCKET, LocalHttpBytesResponse, LocalIpcError, LocalStream, append_query_param,
    connect_authenticated_local_stream, decode_chunked_body, decode_chunked_bytes,
    default_host_socket_path, host_web_socket_path, local_http_ipc_bytes, local_http_ipc_json,
    read_loopback_descriptor, replace_query_param, send_http1_close_request,
    send_http1_close_request_full, verify_loopback_auth_line,
};
pub use paths::{
    anix_agent_cache_dir, anix_agent_config_dir, anix_agent_state_dir, claim_maildir_file,
    create_named_git_worktree, decode_file_uri, decode_process_output, deliver_maildir_bytes,
    discover_home_dir, ensure_dir_0700, ensure_maildir, expand_tilde, is_executable_file,
    list_maildir_new, resolve_anix_agent_bin, resolve_anix_bin, resolve_command_on_path,
    resolve_exe_candidate, scan_workspace_files, shell_quote, strip_frontmatter,
    strip_windows_verbatim_prefix, truncate_single_line, wrap_powershell_utf8_command,
    write_file_atomic_0600, xdg_cache_root, xdg_config_root, xdg_data_root, xdg_state_root,
};
pub use protocol::{
    AcpProfileStatusDto, ActiveSubagentSnapshot, ActiveToolSnapshot, AgentMessageIntent,
    BackgroundTaskSnapshot, ClientCommand, ContextBreakdownDto, CreateSessionRequest,
    CustomSlashCommandDto, DiffFileDto, DiffResponse, ExternalSessionDto, HOST_CAPABILITIES,
    HostFrame, HostInfo, InstallAcpProfileRequest, InstallAcpProfileResponse, PROTOCOL_VERSION,
    ParsedSendTarget, PromptDelivery, PromptOrigin, QueuedPromptSnapshot, RemoteChildRef,
    ServerEvent, SessionListItem, SessionSnapshot, SubagentEvent, UploadedMediaDto, WalTreeNodeDto,
    WalTreeResponse, WorkerSnapshot, extract_framed_prompt, filter_server_event_for_view,
    format_bot_send_id,
    format_model_prompt, is_active_delegate_activity, is_active_mcp_tool_activity,
    is_delegated_session_item, is_edge_device_peer, is_light_iot_peer, parse_send_target,
    resolve_active_mcp_caller_session_id, resolve_active_mcp_caller_session_id_with_cwd,
    resolve_delegated_parent_session_id,
};
pub use time::{
    civil_from_days, days_from_civil, now_rfc3339, now_unix_secs, parse_duration_secs,
    parse_rfc3339_unix, unix_secs_to_date, unix_secs_to_rfc3339,
};
pub use tool_norm::{parse_acp_cost_usd, parse_acp_usage_value};
pub use timeline::{
    DEFAULT_BOT_PURE_LIMIT_ITEMS, DeltaField, MessageSender, NoticeSeverity, SnapshotOptions,
    TimelineHistoryPage, TimelineItem, TimelineItemKind, TimelineMedia, TimelinePatch,
    TimelineSnapshot, TimelineView, ToolCallDetail, ToolCallMeta, ToolCategory, ToolChipTone,
    ToolParamChip, filter_patches_for_view, is_bot_pure_item,
};
pub use visual_ui::{
    ANIX_UI_DISABLE_PROMPT, ANIX_UI_SPEC_PROMPT, ANIX_UI_SPEC_VERSION, strip_anix_ui_spec_prefix,
    wrap_visual_ui_prompt,
};

/// Canonical runtime application version across CLI, TUI, WebUI, daemon, and wire handshake.
///
/// - Exact release tag (`HEAD` tagged `v<pkg_version>` or `GITHUB_REF_TYPE=tag`): exact
///   `<pkg_version>` (e.g. `0.0.20`).
/// - Post-release untagged commits (`v<pkg_version>` already exists on an earlier commit):
///   `<major>.<minor>.<patch+1>-dev.<7-char-git-hash>` (e.g. `0.0.21-dev.76e1ff0`), keeping
///   SemVer ordering strictly greater than the shipped release and less than the next release.
/// - Pre-release untagged commits (`Cargo.toml` contains `-dev` or `v<pkg_version>` does not
///   exist yet): `<pkg_version>-dev.<7-char-git-hash>` (or `<pkg_version>.<hash>` if `-dev` is
///   already present).
/// - Non-git source tarball builds: exact `<pkg_version>`.
pub const APP_VERSION: &str = env!("ANIX_APP_VERSION");

/// Live approval policy enforced by Layer 3 `approve-wrap` + IPC server.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "clap", derive(clap::ValueEnum))]
#[serde(rename_all = "lowercase")]
pub enum ApprovalPolicy {
    /// Auto-allow safe read-only pipelines & session `always` commands; prompt interactively for others.
    #[default]
    Ask,
    /// Automatically approve all shell commands without prompting.
    Auto,
    /// Read-only planning mode: auto-allow safe read-only commands, deny mutating commands to model.
    Plan,
}

impl ApprovalPolicy {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Ask => "ask",
            Self::Auto => "auto",
            Self::Plan => "plan",
        }
    }

    pub const fn cycle_next(self) -> Self {
        match self {
            Self::Ask => Self::Auto,
            Self::Auto => Self::Plan,
            Self::Plan => Self::Ask,
        }
    }

    pub fn parse_str(raw: &str) -> Result<Self, String> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "ask" => Ok(Self::Ask),
            "auto" => Ok(Self::Auto),
            "plan" => Ok(Self::Plan),
            other => Err(format!("invalid mode `{other}` (expected ask|auto|plan)")),
        }
    }
}

/// Status of an ephemeral live progress checklist step published via `aplan` / `plan_update`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PlanStepStatus {
    Pending,
    InProgress,
    Done,
    Skipped,
    Failed,
}

/// Single checklist item emitted by `anix-core` on `--trace-fd` as a `plan_update` event.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanStep {
    pub title: String,
    pub status: PlanStepStatus,
}

/// Serializable summary of a pending approval (safe to broadcast to WebUI / Desktop).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApprovalSummary {
    pub approval_id: String,
    pub session_id: String,
    pub worker_id: String,
    pub cmd: String,
    pub cwd: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub always_allow_bin: Option<String>,
    /// `true` when the backend executes the edited command string returned by `Edit`
    /// (true for native `anix` shell wrapper; false for ACP permission callbacks).
    #[serde(default = "default_true")]
    pub editable: bool,
    /// `true` when mirrored from a remote `anix-agent` host rather than executing on this host.
    #[serde(default, skip_serializing_if = "is_false")]
    pub remote: bool,
}

fn default_true() -> bool {
    true
}

fn is_false(v: &bool) -> bool {
    !*v
}

/// Decision submitted by any UI client (TUI key, WebUI button, Desktop notification).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum ApprovalDecision {
    AllowOnce,
    AllowAlwaysSession,
    AllowAlwaysPersistent,
    Deny {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
    },
    Edit {
        cmd: String,
    },
    Abort {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
    },
}

/// Presentation mode for a standard ACP `elicitation/create` interactive request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ElicitationMode {
    #[default]
    Form,
    Url,
}

/// Serializable summary of a pending ACP `elicitation/create` question/form waiting for user input.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ElicitationSummary {
    pub elicitation_id: String,
    pub session_id: String,
    pub worker_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
    #[serde(default)]
    pub mode: ElicitationMode,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    /// JSON Schema (`type: "object"`, `properties`, `required`, `oneOf`, `enum`, `items`, etc.).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub requested_schema: Option<serde_json::Value>,
}

/// User response to an interactive ACP `elicitation/create` request (maps directly to ACP wire spec).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum ElicitationDecision {
    Accept {
        #[serde(default)]
        content: serde_json::Map<String, serde_json::Value>,
    },
    Decline,
    Cancel,
}
