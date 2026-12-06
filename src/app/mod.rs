//! Main Layer 3 Inline TUI workbench (`DynamicInlineTerminal` + `insert_before`),
//! driving persistent `anix` workers via Maildir, `--trace-fd 9`, and UDS `approve-wrap`.

mod commands;
mod overlays;
mod render;
mod terminal;
mod util;

use std::collections::{BTreeMap, HashSet, VecDeque};
use std::error::Error;
use std::io;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use anix_proto::provider::TokenUsage;
use crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::layout::Size;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Paragraph, Widget};

use crate::approve::{
    ApprovalResponseWire, ApprovalServer, PendingApproval, extract_argv0, try_auto_decide,
};
use crate::cli::{ApprovalPolicy, Cli};
use crate::config::{
    AgentConfig, AgentState, BangMode, ResolvedEffortProfile, normalize_effort_input,
};
use crate::import::{
    ExternalSessionSummary, ImportSource, discover_all_sessions, load_external_session,
    write_imported_wal,
};
use crate::input::{
    BuiltinSlashCommand, COMPLETION_VISIBLE_ROWS, CompletionContext, CompletionMenu, InputAction,
    InputBox, SLASH_COMMAND_SPECS, resolve_builtin_slash,
};
use crate::markdown::{
    MarkdownStreamer, diff_line_style, extract_last_code_block, looks_like_unified_diff,
    render_diff_line, render_markdown, wrap_prefixed_lines,
};
use crate::models::{
    CachedModel, CostBreakdown, ModelsCacheFile, ModelsFile, TurnUsageRecord,
    evaluate_session_cost, format_money, now_unix_secs, parse_rfc3339_unix, query_anix_models,
    resolve_context_window, resolve_model_price_hint, resolve_session_cost,
};
use crate::session::{
    ConfiguredProvider, CustomSlashEntry, CustomSlashKind, HistoryEntry, SessionMeta, SessionStore,
    SessionSummary, format_provider_model, format_relative_time, now_rfc3339,
    parse_provider_model_spec, resolve_anix_acp_bin, resolve_anix_bin, save_session_meta,
};
use crate::statusbar::{
    AVAILABLE_VARS, DEFAULT_STATUS_BAR, PRESET_DSH, PRESET_DSH2, PRESET_FULL, PRESET_MINIMAL,
    StatusVars, SystemTelemetry, detect_git_branch, detect_git_dirty, detect_hostname,
    local_time_hm_hms, render_status_bar_lines, resolve_preset, sample_system_telemetry,
    status_bar_line_count,
};
use crate::wal_view::{
    ContextBreakdown, DetailEntry, ExportMetadata, ReplayEntry, RewindPoint, WalGraph,
    analyze_wal_context, export_wal_to_markdown, load_last_assistant_reply, load_recent_replay,
    load_wal_detail_entries, load_wal_reported_cost, load_wal_turn_usages, load_wal_usage_summary,
    resolve_resumable_leaf,
};
use crate::worker::{
    PlanStep, PlanStepStatus, TrackedHold, TrackedSubagent, WorkerEvent, WorkerHandle,
    WorkerMessage, WorkerSpec, ensure_maildir, run_anix_fork,
};
use crate::worktree::{
    IsolationExitStatus, WorkerIsolation, create_cow_copy, create_git_worktree, finalize_isolation,
};

use overlays::{
    ConfigPicker, ConfigTab, DiffViewer, HistorySearchPicker, HookState, ImportPicker, ImportTab,
    MemoryEntryKind, MemoryPicker, ModelPicker, Overlay, ResumeMode, ResumePicker, ResumeTab,
    RewindPicker, TranscriptViewer,
};
use terminal::{DynamicInlineTerminal, RenderTarget, TerminalGuard, UiTerminal, clear_tty_flusho};
use util::{
    anix_config_dir, anix_hooks_pre_context_dir, anix_memory_dir, capture_clipboard_image,
    fmt_duration, fmt_k, pad_display_width, parse_memory_frontmatter_type, read_clipboard_text,
    resolve_anix_hook_bin, resolve_shared_project_root, scan_workspace_files, strip_frontmatter,
    synthesize_untracked_diff, tail_preview, truncate_single_line, write_clipboard_text,
};

const RESUME_PAGE_SIZE: usize = 6;
const SPINNER_FRAMES: &[&str] = &["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];

struct BangResult {
    cmd: String,
    exit_code: i32,
    output: String,
    override_mode: Option<BangMode>,
}

struct ModelSyncResult {
    configured: Option<Vec<ConfiguredProvider>>,
    default_provider: Option<String>,
    default_model: Option<String>,
    fetched: BTreeMap<String, Vec<CachedModel>>,
    ok_providers: usize,
    errors: Vec<String>,
}

enum AppEvent {
    Key(KeyEvent),
    Paste(String),
    Resize,
    Tick,
    Worker(WorkerMessage),
    Approval(PendingApproval),
    BangDone(BangResult),
    ModelsSynced(ModelSyncResult),
}

#[derive(Debug, Clone)]
struct ToolRunState {
    id: String,
    name: String,
    cmd: String,
    output: Option<String>,
    exit_code: Option<i32>,
    turn_id: Option<u64>,
    started_at: Instant,
    duration: Option<Duration>,
}

/// Tracks per-turn & per-cycle LLM throughput (TPS), TTFT, and non-overlapping LLM vs. tool
/// durations so tool execution, interactive approval waits, and inter-turn gaps never drag down
/// status bar TPS.
#[derive(Debug, Default)]
pub(super) struct TurnTpsTracker {
    /// Start of the current LLM API request (`LlmRequestStart`).
    llm_req_started_at: Option<Instant>,
    /// Start of current TTFT wait (set on `CycleStart`, `LlmRequestStart`, and when all tools end).
    turn_wait_since: Option<Instant>,
    /// Start of the active LLM streaming window (only `Some` while receiving deltas for this turn).
    stream_started_at: Option<Instant>,
    /// Timestamp of the latest received delta in this turn (prevents live TPS decay while tool
    /// call JSON arguments stream silently before `LlmResponse`).
    stream_last_delta_at: Option<Instant>,
    /// Streamed reasoning + text characters for the current LLM turn only.
    stream_chars: usize,
    /// Wall-clock start of the active tool execution span (`active_tools` transitioning `0 -> 1`).
    tool_phase_started_at: Option<Instant>,
    /// Accumulated LLM generation duration (ms) across completed turns in this cycle (excludes
    /// tool execution, interactive approvals, and inter-turn TTFT gaps).
    cycle_gen_ms: u64,
    /// Accumulated LLM request duration (ms) across completed turns in this cycle.
    cycle_llm_ms: u64,
    /// Accumulated non-overlapping wall-clock tool execution duration (ms) in this cycle.
    cycle_tool_ms: u64,
    pub(super) last_ttft_ms: Option<u64>,
    pub(super) last_tps: Option<f64>,
    pub(super) last_llm_ms: Option<u64>,
    pub(super) last_tool_ms: Option<u64>,
    pub(super) last_elapsed_ms: Option<u64>,
}

impl TurnTpsTracker {
    pub(super) fn on_cycle_start(&mut self, now: Instant) {
        self.llm_req_started_at = None;
        self.turn_wait_since = Some(now);
        self.stream_started_at = None;
        self.stream_last_delta_at = None;
        self.stream_chars = 0;
        self.tool_phase_started_at = None;
        self.cycle_gen_ms = 0;
        self.cycle_llm_ms = 0;
        self.cycle_tool_ms = 0;
    }

    pub(super) fn on_llm_request_start(&mut self, now: Instant) {
        // Close any dangling tool span defensively before the next LLM request starts.
        if let Some(phase_start) = self.tool_phase_started_at.take() {
            self.cycle_tool_ms = self
                .cycle_tool_ms
                .saturating_add(now.saturating_duration_since(phase_start).as_millis() as u64);
        }
        self.llm_req_started_at = Some(now);
        self.turn_wait_since = Some(now);
        self.stream_started_at = None;
        self.stream_last_delta_at = None;
        self.stream_chars = 0;
    }

    pub(super) fn on_stream_delta(&mut self, char_count: usize, now: Instant) {
        if let Some(since) = self.turn_wait_since.take() {
            self.last_ttft_ms = Some(now.saturating_duration_since(since).as_millis() as u64);
        }
        if self.stream_started_at.is_none() {
            self.stream_started_at = Some(now);
        }
        self.stream_last_delta_at = Some(now);
        self.stream_chars = self.stream_chars.saturating_add(char_count);
    }

    pub(super) fn on_llm_response(&mut self, usage: Option<&TokenUsage>, now: Instant) {
        let req_ms = self
            .llm_req_started_at
            .take()
            .map(|t| now.saturating_duration_since(t).as_millis() as u64);
        let raw_gen_ms = self
            .stream_started_at
            .take()
            .map(|t| now.saturating_duration_since(t).as_millis() as u64);
        let wait_ms = self
            .turn_wait_since
            .take()
            .map(|t| now.saturating_duration_since(t).as_millis() as u64);
        self.stream_last_delta_at = None;
        let chars = std::mem::take(&mut self.stream_chars);

        let turn_req_ms = req_ms.or(raw_gen_ms).or(wait_ms);
        // Prefer pure decode duration (first delta -> llm_response) when streaming lasted >=100ms;
        // fall back to full request duration for oneshot/single-chunk responses or silent tool calls.
        let turn_gen_ms = match raw_gen_ms {
            Some(g) if g >= 100 => Some(g),
            _ => turn_req_ms
                .filter(|&r| r > 0)
                .or_else(|| raw_gen_ms.filter(|&g| g > 0)),
        };

        if let Some(r) = turn_req_ms {
            self.cycle_llm_ms = self.cycle_llm_ms.saturating_add(r);
        }
        if let Some(g) = turn_gen_ms {
            self.cycle_gen_ms = self.cycle_gen_ms.saturating_add(g);
        }

        if let Some(u) = usage
            && u.output_tokens > 0
            && let Some(ms) = turn_gen_ms
            && ms > 0
        {
            self.last_tps = Some(u.output_tokens as f64 / (ms as f64 / 1000.0));
        } else if chars >= 8
            && let Some(ms) = raw_gen_ms
            && ms >= 250
        {
            self.last_tps = Some((chars as f64 / 3.5) / (ms as f64 / 1000.0));
        }
    }

    pub(super) fn on_tool_start(&mut self, active_tools_before: usize, now: Instant) {
        if let Some(since) = self.turn_wait_since.take() {
            self.last_ttft_ms = Some(now.saturating_duration_since(since).as_millis() as u64);
        }
        // Defensive fallback if a trace stream emits `ToolStart` without a preceding `LlmResponse`:
        // freeze the current LLM stream window immediately so tool time is never counted in TPS.
        let had_stream = self.stream_started_at.is_some();
        if let Some(started) = self.stream_started_at.take() {
            let end_at = self.stream_last_delta_at.take().unwrap_or(now);
            let ms = end_at.saturating_duration_since(started).as_millis() as u64;
            let wall_ms = now.saturating_duration_since(started).as_millis() as u64;
            self.cycle_gen_ms = self.cycle_gen_ms.saturating_add(wall_ms);
            let chars = std::mem::take(&mut self.stream_chars);
            if chars >= 8 && ms >= 250 {
                self.last_tps = Some((chars as f64 / 3.5) / (ms as f64 / 1000.0));
            }
        } else {
            self.stream_last_delta_at = None;
            self.stream_chars = 0;
        }
        if let Some(req_start) = self.llm_req_started_at.take() {
            let r_ms = now.saturating_duration_since(req_start).as_millis() as u64;
            self.cycle_llm_ms = self.cycle_llm_ms.saturating_add(r_ms);
            if !had_stream {
                self.cycle_gen_ms = self.cycle_gen_ms.saturating_add(r_ms);
            }
        }
        if active_tools_before == 0 && self.tool_phase_started_at.is_none() {
            self.tool_phase_started_at = Some(now);
        }
    }

    pub(super) fn on_tool_end(&mut self, active_tools_after: usize, now: Instant) {
        if active_tools_after == 0 {
            if let Some(phase_start) = self.tool_phase_started_at.take() {
                self.cycle_tool_ms = self
                    .cycle_tool_ms
                    .saturating_add(now.saturating_duration_since(phase_start).as_millis() as u64);
            }
            self.turn_wait_since = Some(now);
        }
    }

    pub(super) fn on_cycle_end(
        &mut self,
        cycle_elapsed: Option<Duration>,
        cycle_usage: Option<&TokenUsage>,
        now: Instant,
    ) {
        if let Some(phase_start) = self.tool_phase_started_at.take() {
            self.cycle_tool_ms = self
                .cycle_tool_ms
                .saturating_add(now.saturating_duration_since(phase_start).as_millis() as u64);
        }
        let had_stream = self.stream_started_at.is_some();
        if let Some(started) = self.stream_started_at.take() {
            let ms = now.saturating_duration_since(started).as_millis() as u64;
            self.cycle_gen_ms = self.cycle_gen_ms.saturating_add(ms);
        }
        if let Some(req_start) = self.llm_req_started_at.take() {
            let r_ms = now.saturating_duration_since(req_start).as_millis() as u64;
            self.cycle_llm_ms = self.cycle_llm_ms.saturating_add(r_ms);
            if !had_stream {
                self.cycle_gen_ms = self.cycle_gen_ms.saturating_add(r_ms);
            }
        }

        let total_ms = cycle_elapsed.map(|d| d.as_millis() as u64);
        let tool_ms = self.cycle_tool_ms;
        let llm_ms = if self.cycle_llm_ms > 0 {
            Some(self.cycle_llm_ms)
        } else {
            total_ms.map(|tot| tot.saturating_sub(tool_ms))
        };

        if let Some(tot) = total_ms {
            self.last_elapsed_ms = Some(tot);
        }
        if let Some(llm) = llm_ms {
            self.last_llm_ms = Some(llm);
        }
        self.last_tool_ms = Some(tool_ms);

        if let Some(cu) = cycle_usage
            && cu.output_tokens > 0
        {
            let denom_ms = if self.cycle_gen_ms >= 100 {
                Some(self.cycle_gen_ms)
            } else {
                llm_ms
                    .filter(|&ms| ms > 0)
                    .or_else(|| (self.cycle_gen_ms > 0).then_some(self.cycle_gen_ms))
            };
            if let Some(ms) = denom_ms {
                self.last_tps = Some(cu.output_tokens as f64 / (ms as f64 / 1000.0));
            }
        }

        self.turn_wait_since = None;
        self.stream_started_at = None;
        self.stream_last_delta_at = None;
        self.stream_chars = 0;
        self.llm_req_started_at = None;
        self.tool_phase_started_at = None;
    }

    pub(super) fn on_abort_or_idle(&mut self) {
        self.turn_wait_since = None;
        self.stream_started_at = None;
        self.stream_last_delta_at = None;
        self.stream_chars = 0;
        self.llm_req_started_at = None;
        self.tool_phase_started_at = None;
    }

    pub(super) fn live_tps(
        &self,
        busy: bool,
        has_active_tools: bool,
        awaiting_approval: bool,
    ) -> Option<f64> {
        if busy
            && !has_active_tools
            && !awaiting_approval
            && let Some(since) = self.stream_started_at
            && let Some(last_delta) = self.stream_last_delta_at
            && self.stream_chars >= 8
        {
            let secs = last_delta.saturating_duration_since(since).as_secs_f64();
            if secs >= 0.25 {
                // Approximate ~3.5 chars/token over the exact [first_delta, last_delta] window
                // until exact `llm_response` / `cycle_usage` arrives.
                return Some((self.stream_chars as f64 / 3.5) / secs);
            }
        }
        self.last_tps
    }
}

struct WorkerUiState {
    handle: WorkerHandle,
    streaming_reasoning: String,
    receiving_reasoning: bool,
    compacting: bool,
    text_streamer: MarkdownStreamer,
    turn_reply_buf: String,
    last_assistant_reply: String,
    active_tools: Vec<ToolRunState>,
    active_subagents: Vec<TrackedSubagent>,
    plan_steps: Vec<PlanStep>,
    isolation: WorkerIsolation,
    awaiting_user_cycle: bool,
    busy_since: Option<Instant>,
    tps: TurnTpsTracker,
    total_turns: u64,
    /// Turns already counted live via `LlmResponse` within the active cycle (reconciled on `CycleEnd`).
    cycle_turns_seen: u64,
    total_tools: u64,
    last_exit_code: Option<i32>,
    queued_steering: Vec<String>,
    detail_log: Vec<DetailEntry>,
    /// Per-turn LLM usage records (with timestamps & model identity) for accurate tiered /
    /// time-scheduled / expression billing across turns.
    turn_usage_log: Vec<TurnUsageRecord>,
}

impl WorkerUiState {
    fn new(mut handle: WorkerHandle) -> Self {
        // Pre-seed resumed session stats directly from WAL so status bar & `/context` reflect
        // prior usage immediately on frame 1 (overridden authoritatively once `RunStart` arrives).
        let (wal_usage, wal_ctx) =
            load_wal_usage_summary(&handle.spec.wal_path, handle.current_leaf);
        if wal_usage.input_tokens > 0 || wal_usage.output_tokens > 0 {
            handle.session_usage = wal_usage;
        }
        handle.session_cost_usd = load_wal_reported_cost(&handle.spec.wal_path);
        let turn_usage_log = load_wal_turn_usages(
            &handle.spec.wal_path,
            handle.current_leaf,
            handle.spec.provider.as_deref(),
            handle.spec.model.as_deref().unwrap_or(""),
        );
        if let Some(tokens) = wal_ctx {
            handle.context = Some(anix_proto::trace::ContextWatermark {
                tokens,
                max_tokens: handle.spec.max_tokens.unwrap_or(256_000),
            });
        }
        let is_acp_boot = handle.spec.acp_profile.is_some();
        if is_acp_boot {
            handle.busy = true;
        }
        Self {
            handle,
            streaming_reasoning: String::new(),
            receiving_reasoning: false,
            compacting: false,
            text_streamer: MarkdownStreamer::new(),
            turn_reply_buf: String::new(),
            last_assistant_reply: String::new(),
            active_tools: Vec::new(),
            active_subagents: Vec::new(),
            plan_steps: Vec::new(),
            isolation: WorkerIsolation::Shared,
            awaiting_user_cycle: false,
            busy_since: is_acp_boot.then(Instant::now),
            tps: TurnTpsTracker::default(),
            total_turns: 0,
            cycle_turns_seen: 0,
            total_tools: 0,
            last_exit_code: None,
            queued_steering: Vec::new(),
            detail_log: Vec::new(),
            turn_usage_log,
        }
    }

    fn push_detail(&mut self, entry: DetailEntry) {
        self.detail_log.push(entry);
        if self.detail_log.len() > 60 {
            self.detail_log.drain(0..self.detail_log.len() - 60);
        }
    }
}

/// Apply per-turn `LlmResponse` telemetry live to the focused worker's session usage, context
/// watermark, and turn counter so the status bar stays accurate throughout long multi-tool cycles
/// before `CycleEnd` arrives with the kernel's authoritative snapshot.
fn apply_live_llm_response_stats(
    session_usage: &mut TokenUsage,
    session_cost_usd: &mut Option<f64>,
    context: &mut Option<anix_proto::trace::ContextWatermark>,
    fallback_max_tokens: u32,
    total_turns: &mut u64,
    cycle_turns_seen: &mut u64,
    usage: Option<&TokenUsage>,
) {
    *total_turns = total_turns.saturating_add(1);
    *cycle_turns_seen = cycle_turns_seen.saturating_add(1);
    if let Some(u) = usage {
        session_usage.add_assign(u);
        if let Some(c) = u.cost.filter(|v| v.is_finite() && *v >= 0.0) {
            *session_cost_usd = Some(session_cost_usd.unwrap_or(0.0) + c);
        }
        let ctx_tokens = u.input_tokens.saturating_add(u.output_tokens);
        if ctx_tokens > 0 {
            let max_tokens = context
                .as_ref()
                .map(|c| c.max_tokens)
                .filter(|&m| m > 0)
                .unwrap_or(if fallback_max_tokens > 0 {
                    fallback_max_tokens
                } else {
                    256_000
                });
            *context = Some(anix_proto::trace::ContextWatermark {
                tokens: ctx_tokens,
                max_tokens,
            });
        }
    }
}

/// Reconcile `CycleEnd.turns` against turns already counted live on `LlmResponse` so turns are
/// neither missed (when a trace omits `llm_response`) nor double-counted.
fn reconcile_cycle_end_turns(
    total_turns: &mut u64,
    cycle_turns_seen: &mut u64,
    reported_turns: u32,
) {
    let remaining = u64::from(reported_turns).saturating_sub(*cycle_turns_seen);
    *total_turns = total_turns.saturating_add(remaining);
    *cycle_turns_seen = 0;
}

enum ApprovalSubMode {
    Choose,
    DenyReason { buf: String },
    EditCmd { buf: String },
}

struct ActiveApproval {
    pending: PendingApproval,
    submode: ApprovalSubMode,
}

struct Workbench {
    store: SessionStore,
    anix_bin: PathBuf,
    acp_bin: Option<PathBuf>,
    acp_available_models: Vec<String>,
    acp_thought_config_id: Option<String>,
    acp_thought_levels: Vec<String>,
    acp_replay_pending: bool,
    config_file: Option<PathBuf>,
    base_shell: Option<String>,
    sandbox: Option<String>,
    approval_server: ApprovalServer,
    worker_event_tx: mpsc::Sender<WorkerMessage>,
    app_tx: mpsc::Sender<AppEvent>,

    agent_config_path: PathBuf,
    agent_config: AgentConfig,
    agent_state_path: PathBuf,
    agent_state: AgentState,
    models_file_path: PathBuf,
    models_file: ModelsFile,
    models_cache: ModelsCacheFile,
    configured_providers: Vec<ConfiguredProvider>,
    kernel_default_provider: Option<String>,
    kernel_default_model: Option<String>,
    models_refreshing: bool,

    session_dir: PathBuf,
    meta: SessionMeta,
    /// False for a fresh in-memory draft session until the user actually sends their first message.
    session_persisted: bool,
    /// One-shot `<system_notice type="conversation_rewind">` prepended to the next user prompt after
    /// `/rewind` or switching to a historical `/tree` leaf (disk files are intentionally not reverted).
    pending_rewind_notice: Option<String>,
    /// Last persisted session `(id, title)` cleared via `/clear` or `/new`, shown at the top as `/resume <id>`.
    last_cleared_session: Option<(String, String)>,
    draft_model: String,
    draft_provider: String,
    draft_max_tokens: u32,
    policy: ApprovalPolicy,
    always_allowed: HashSet<String>,
    expand_details: bool,

    workers: BTreeMap<String, WorkerUiState>,
    focused_worker: String,
    next_worker_seq: u32,

    input: InputBox,
    history_entries: Vec<HistoryEntry>,
    stashed_prompt: Option<String>,
    last_esc_at: Option<Instant>,
    reader_paused: Arc<AtomicBool>,
    custom_commands: Vec<CustomSlashEntry>,
    hint_line: Option<String>,
    running_bang_cmd: Option<String>,
    pending_bang_context: Vec<String>,
    approval_queue: VecDeque<PendingApproval>,
    active_approval: Option<ActiveApproval>,
    overlay: Overlay,

    spinner_idx: usize,
    hostname: String,
    git_branch: Option<String>,
    git_dirty: bool,
    sys_telemetry: SystemTelemetry,
    last_git_check: Instant,
    workspace_files: Vec<String>,
    workspace_files_refreshed: Option<Instant>,
    should_quit: bool,
}

/// Check whether an OS PID is still alive without signaling it.
pub(super) fn pid_is_alive(pid: u32) -> bool {
    crate::platform::pid_is_alive(pid)
}

/// Boot and run the interactive `anix-tui` Inline TUI workbench.
pub fn run_interactive(cli: Cli) -> Result<(), Box<dyn Error>> {
    let cwd = std::env::current_dir()?;
    let store = SessionStore::open(&cwd)?;
    let anix_bin = resolve_anix_bin(cli.anix_bin.as_deref())?;
    let acp_bin_explicit = cli.acp_bin.clone();
    let acp_bin = if cli.acp.is_some() || acp_bin_explicit.is_some() {
        Some(resolve_anix_acp_bin(acp_bin_explicit.as_deref())?)
    } else {
        resolve_anix_acp_bin(None).ok()
    };
    let (agent_config_path, agent_config, config_warn) = AgentConfig::load_or_init();
    let (agent_state_path, agent_state) = AgentState::load_default();
    let (models_file_path, models_file, models_warn) = ModelsFile::load_default();
    let models_cache = ModelsCacheFile::load_default();
    let mut startup_warnings: Vec<String> = Vec::new();
    if let Some(w) = config_warn {
        startup_warnings.push(w);
    }
    if let Some(w) = models_warn {
        startup_warnings.push(w);
    }
    let (configured_providers, kernel_default_provider, kernel_default_model) =
        match query_anix_models(&anix_bin, cli.config.as_deref(), None, true) {
            Ok(cat) => {
                let configured = cat.to_configured_providers();
                (configured, cat.default_provider, cat.default_model)
            }
            Err(err) => {
                startup_warnings.push(err);
                (Vec::new(), None, None)
            }
        };
    if let Some(w) = models_file.check_dangling_providers(&configured_providers) {
        startup_warnings.push(w);
    }
    let (cli_provider, cli_model) = match (&cli.provider, &cli.model) {
        (Some(p), m) => (Some(p.clone()), m.clone()),
        (None, Some(raw_m)) => {
            let (parsed_p, parsed_m) =
                parse_provider_model_spec(raw_m, &configured_providers, None);
            (parsed_p, Some(parsed_m))
        }
        (None, None) => (None, None),
    };
    let effective_mode = cli.mode.unwrap_or(agent_config.default_mode);
    let effective_resume = cli.resume.clone().or_else(|| {
        if agent_config.auto_resume_last {
            Some("latest".to_owned())
        } else {
            None
        }
    });

    let (session_dir, mut meta, is_resumed) = if let Some(ref query) = effective_resume {
        match store.find_session(query) {
            Some((dir, mut m)) => {
                if let Some(ref a) = cli.agent {
                    m.agent_path = store.resolve_agent_path(Some(a))?;
                }
                if let Some(ref model) = cli_model {
                    m.model = Some(model.clone());
                }
                if let Some(ref prov) = cli_provider {
                    m.provider = Some(prov.clone());
                }
                if let Some(explicit_mode) = cli.mode {
                    m.approval_policy = explicit_mode;
                }
                (dir, m, true)
            }
            None => {
                let agent_path = store.resolve_agent_path(cli.agent.as_deref())?;
                let (dir, m) = store.draft_session(
                    agent_path,
                    cli_model.clone(),
                    cli_provider.clone(),
                    effective_mode,
                );
                (dir, m, false)
            }
        }
    } else {
        let agent_path = store.resolve_agent_path(cli.agent.as_deref())?;
        let (dir, m) = store.draft_session(agent_path, cli_model, cli_provider, effective_mode);
        (dir, m, false)
    };

    if let Some(ref acp_prof) = cli.acp {
        let trimmed = acp_prof.trim();
        if !trimmed.is_empty() {
            let changed = meta.acp_profile.as_deref() != Some(trimmed);
            meta.acp_profile = Some(trimmed.to_owned());
            meta.provider = Some(format!("acp:{trimmed}"));
            if changed {
                meta.acp_session_id = None;
            }
        }
    }
    if effective_mode != meta.approval_policy && !is_resumed {
        meta.approval_policy = effective_mode;
    }
    if is_resumed {
        let safe_leaf = resolve_resumable_leaf(&meta.active_wal, meta.active_leaf);
        if safe_leaf != meta.active_leaf {
            meta.active_leaf = safe_leaf;
            let _ = save_session_meta(&session_dir, &meta);
        }
    }

    let (app_tx, app_rx) = mpsc::channel::<AppEvent>();
    let (worker_tx, worker_rx) = mpsc::channel::<WorkerMessage>();

    // Forward all worker trace/stderr events into the unified event loop.
    let tx_w = app_tx.clone();
    thread::spawn(move || {
        while let Ok(ev) = worker_rx.recv() {
            if tx_w.send(AppEvent::Worker(ev)).is_err() {
                break;
            }
        }
    });

    // Start session-scoped 0600 UDS approval server.
    let tx_a = app_tx.clone();
    let approval_server = ApprovalServer::start(&store.runtime_dir, move |pending| {
        let _ = tx_a.send(AppEvent::Approval(pending));
    })?;

    // Enter raw mode & initialize dynamic-height inline viewport (NO alternate screen hijack!).
    let _guard = TerminalGuard::enter()?;
    let mut terminal = DynamicInlineTerminal::enter()?;

    // Start dedicated crossterm keyboard + resize + tick thread (pausable for `$EDITOR` / `Ctrl+Z`).
    let stop_flag = Arc::new(AtomicBool::new(false));
    let reader_paused = Arc::new(AtomicBool::new(false));
    let stop_reader = Arc::clone(&stop_flag);
    let paused_reader = Arc::clone(&reader_paused);
    let tx_term = app_tx.clone();
    let reader_handle = thread::spawn(move || {
        let mut last_tick = Instant::now();
        while !stop_reader.load(Ordering::Relaxed) {
            if paused_reader.load(Ordering::Acquire) {
                thread::sleep(Duration::from_millis(25));
                continue;
            }
            if event::poll(Duration::from_millis(60)).unwrap_or(false) {
                if paused_reader.load(Ordering::Acquire) {
                    continue;
                }
                match event::read() {
                    Ok(Event::Key(k)) if k.kind != KeyEventKind::Release => {
                        if tx_term.send(AppEvent::Key(k)).is_err() {
                            break;
                        }
                    }
                    Ok(Event::Paste(text)) => {
                        if tx_term.send(AppEvent::Paste(text)).is_err() {
                            break;
                        }
                    }
                    Ok(Event::Resize(_, _)) if tx_term.send(AppEvent::Resize).is_err() => {
                        break;
                    }
                    _ => {}
                }
            }
            if last_tick.elapsed() >= Duration::from_millis(120) {
                last_tick = Instant::now();
                if tx_term.send(AppEvent::Tick).is_err() {
                    break;
                }
            }
        }
    });

    let policy = meta.approval_policy;
    let expand_details = agent_config.expand_details;
    let always_allowed: HashSet<String> = agent_config
        .always_allowed_commands
        .iter()
        .cloned()
        .collect();
    let hostname = detect_hostname();
    let git_branch = detect_git_branch(&store.cwd);
    let git_dirty = git_branch
        .as_ref()
        .is_some_and(|_| detect_git_dirty(&store.cwd));
    let sys_telemetry = sample_system_telemetry();
    let custom_commands = store.discover_custom_slash_entries();
    let (cfg_model, cfg_provider, mut draft_max_tokens) = store.preview_agent_defaults(
        &meta.agent_path,
        kernel_default_provider.as_deref(),
        kernel_default_model.as_deref(),
        &configured_providers,
    );
    let draft_model = meta
        .model
        .clone()
        .or(cfg_model)
        .unwrap_or_else(|| "default".into());
    let draft_provider = meta
        .provider
        .clone()
        .or(cfg_provider)
        .unwrap_or_else(|| "-".into());
    if let Some(win) = resolve_context_window(
        &models_file,
        &models_cache,
        Some(&draft_provider),
        &draft_model,
    ) {
        draft_max_tokens = win.tokens;
    }
    let history_entries = store.load_input_history(500);
    let mut input = InputBox::new();
    input.load_history(history_entries.iter().map(|e| e.text.clone()).collect());
    let mut app = Workbench {
        store,
        anix_bin,
        acp_bin,
        acp_available_models: Vec::new(),
        acp_thought_config_id: None,
        acp_thought_levels: Vec::new(),
        acp_replay_pending: is_resumed && meta.acp_profile.is_some(),
        config_file: cli.config,
        base_shell: cli.shell,
        sandbox: cli.sandbox,
        approval_server,
        worker_event_tx: worker_tx,
        app_tx,
        agent_config_path,
        agent_config,
        agent_state_path,
        agent_state,
        models_file_path,
        models_file,
        models_cache,
        configured_providers,
        kernel_default_provider,
        kernel_default_model,
        models_refreshing: false,
        session_dir,
        meta,
        session_persisted: is_resumed,
        pending_rewind_notice: None,
        last_cleared_session: None,
        draft_model,
        draft_provider,
        draft_max_tokens,
        policy,
        always_allowed,
        expand_details,
        workers: BTreeMap::new(),
        focused_worker: "main".into(),
        next_worker_seq: 1,
        input,
        history_entries,
        stashed_prompt: None,
        last_esc_at: None,
        reader_paused,
        custom_commands,
        hint_line: None,
        running_bang_cmd: None,
        pending_bang_context: Vec::new(),
        approval_queue: VecDeque::new(),
        active_approval: None,
        overlay: Overlay::None,
        spinner_idx: 0,
        hostname,
        git_branch,
        git_dirty,
        sys_telemetry,
        last_git_check: Instant::now(),
        workspace_files: Vec::new(),
        workspace_files_refreshed: None,
        should_quit: false,
    };

    app.print_banner(&mut terminal, is_resumed)?;
    if is_resumed {
        if app.meta.acp_profile.is_none() {
            app.replay_active_wal(&mut terminal)?;
        }
        app.spawn_main_worker(&mut terminal)?;
    } else if app.meta.acp_profile.is_some() {
        app.spawn_main_worker(&mut terminal)?;
    }

    if let Some(initial_prompt) = cli.prompt
        && !initial_prompt.trim().is_empty()
    {
        app.submit_user_input(
            &mut terminal,
            initial_prompt.clone(),
            initial_prompt,
            Vec::new(),
        )?;
    }

    for warn in startup_warnings {
        app.push_notice(&mut terminal, Color::Yellow, format!("⚠ {warn}"))?;
    }

    let init_sz = terminal.size().unwrap_or(Size::new(80, 24));
    terminal.draw_dynamic(app.desired_viewport_height(init_sz), |f| app.render(f))?;
    app.sync_window_title(&mut terminal);

    while !app.should_quit {
        let Ok(ev) = app_rx.recv() else { break };
        match ev {
            AppEvent::Key(key) => {
                app.handle_key(&mut terminal, key)?;
            }
            AppEvent::Paste(raw) => {
                app.handle_paste(&mut terminal, raw);
            }
            AppEvent::Resize => {
                terminal.on_resize();
            }
            AppEvent::Tick => {
                app.on_tick(&mut terminal)?;
            }
            AppEvent::Worker(wev) => {
                app.handle_worker_event(&mut terminal, wev)?;
            }
            AppEvent::Approval(pending) => {
                app.handle_incoming_approval(&mut terminal, pending)?;
            }
            AppEvent::BangDone(res) => {
                app.handle_bang_done(&mut terminal, res)?;
            }
            AppEvent::ModelsSynced(res) => {
                app.handle_models_synced(res);
            }
        }
        // Drain any immediately queued events before redrawing to keep streaming ultra-smooth.
        while !app.should_quit {
            match app_rx.try_recv() {
                Ok(AppEvent::Key(k)) => app.handle_key(&mut terminal, k)?,
                Ok(AppEvent::Paste(raw)) => app.handle_paste(&mut terminal, raw),
                Ok(AppEvent::Resize) => terminal.on_resize(),
                Ok(AppEvent::Tick) => app.on_tick(&mut terminal)?,
                Ok(AppEvent::Worker(w)) => app.handle_worker_event(&mut terminal, w)?,
                Ok(AppEvent::Approval(a)) => app.handle_incoming_approval(&mut terminal, a)?,
                Ok(AppEvent::BangDone(r)) => app.handle_bang_done(&mut terminal, r)?,
                Ok(AppEvent::ModelsSynced(r)) => app.handle_models_synced(r),
                Err(_) => break,
            }
        }
        if !app.should_quit {
            let cur_sz = terminal.size().unwrap_or(Size::new(80, 24));
            let _ = terminal.begin_sync_update();
            let frame_res = app.commit_ready_stream(&mut terminal).and_then(|()| {
                terminal.draw_dynamic(app.desired_viewport_height(cur_sz), |f| app.render(f))
            });
            let _ = terminal.end_sync_update();
            frame_res?;
            app.sync_window_title(&mut terminal);
        }
    }

    stop_flag.store(true, Ordering::Relaxed);
    app.shutdown_all_workers();
    let _ = reader_handle.join();
    let _ = terminal.finish();
    Ok(())
}

impl Workbench {
    fn sync_window_title(&self, terminal: &mut UiTerminal) {
        let dir = self
            .store
            .cwd
            .file_name()
            .and_then(|s| s.to_str())
            .filter(|s| !s.is_empty())
            .unwrap_or("anix");
        let is_busy = self.running_bang_cmd.is_some()
            || self
                .workers
                .get(&self.focused_worker)
                .is_some_and(|w| w.handle.busy);
        let title = if self.active_approval.is_some() {
            format!("⚠ anix-tui [approve] — {dir}")
        } else if is_busy {
            format!("▶ anix-tui — {dir}")
        } else {
            format!("anix-tui — {dir}")
        };
        terminal.set_window_title(&title);
    }

    fn term_width(&self, terminal: &UiTerminal) -> usize {
        terminal
            .size()
            .map(|s| (s.width as usize).saturating_sub(1))
            .unwrap_or(79)
            .max(30)
    }

    fn push_lines(&self, terminal: &mut UiTerminal, lines: Vec<Line<'static>>) -> io::Result<()> {
        if lines.is_empty() {
            return Ok(());
        }
        let max_chunk = terminal
            .size()
            .map(|s| s.height.saturating_sub(2).max(1) as usize)
            .unwrap_or(20);
        for chunk in lines.chunks(max_chunk) {
            let chunk_vec = chunk.to_vec();
            let h = chunk_vec.len() as u16;
            terminal.insert_before(h, |buf| {
                Paragraph::new(chunk_vec).render(buf.area, buf);
            })?;
        }
        Ok(())
    }

    fn push_notice(
        &self,
        terminal: &mut UiTerminal,
        color: Color,
        text: impl AsRef<str>,
    ) -> io::Result<()> {
        let width = self.term_width(terminal);
        let lines = wrap_prefixed_lines(
            text.as_ref(),
            "",
            Style::default().fg(color),
            Style::default().fg(color),
            width,
        );
        self.push_lines(terminal, lines)
    }

    fn print_banner(&self, terminal: &mut UiTerminal, resumed: bool) -> io::Result<()> {
        let agent_name = self
            .meta
            .agent_path
            .file_name()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_else(|| "default.agent".into());
        let tag = if resumed { "resumed" } else { "new" };
        let header = Line::from(vec![
            Span::styled(
                "◈ anix-tui ",
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                format!("v{} ", env!("CARGO_PKG_VERSION")),
                Style::default().fg(Color::DarkGray),
            ),
            Span::styled(
                format!("({tag} {}) ", self.meta.id),
                Style::default().fg(Color::Green),
            ),
            Span::styled(
                format!("agent:{agent_name} "),
                Style::default().fg(Color::White),
            ),
            Span::styled(
                format!("cwd:{}", self.store.cwd.display()),
                Style::default().fg(Color::DarkGray),
            ),
        ]);
        self.push_lines(terminal, vec![header, Line::default()])
    }

    fn replay_active_wal(&self, terminal: &mut UiTerminal) -> io::Result<()> {
        let entries = load_recent_replay(
            &self.meta.active_wal,
            self.meta.active_leaf,
            self.agent_config.replay_turns,
        );
        if entries.is_empty() {
            return Ok(());
        }
        let user_turns = entries
            .iter()
            .filter(|e| matches!(e, ReplayEntry::User { .. }))
            .count();
        let count_label = if user_turns > 0 {
            format!("{user_turns} turn(s)")
        } else {
            format!("{} item(s)", entries.len())
        };
        let width = self.term_width(terminal);
        let mut lines = vec![Line::from(Span::styled(
            format!("─── resumed last {count_label} ───"),
            Style::default().fg(Color::DarkGray),
        ))];
        for entry in entries {
            match entry {
                ReplayEntry::User { text } => {
                    lines.extend(wrap_prefixed_lines(
                        &text,
                        "❯ ",
                        Style::default()
                            .fg(Color::Cyan)
                            .add_modifier(Modifier::BOLD),
                        Style::default().fg(Color::White),
                        width,
                    ));
                    lines.push(Line::default());
                }
                ReplayEntry::Thought { text } => {
                    lines.extend(self.format_reasoning_lines(&text, width));
                }
                ReplayEntry::Tool {
                    name,
                    cmd,
                    exit_code,
                    output,
                } => {
                    lines.extend(self.format_tool_card_lines(
                        &name,
                        &cmd,
                        exit_code.unwrap_or(0),
                        None,
                        output.as_deref(),
                        width,
                    ));
                }
                ReplayEntry::Assistant { text } => {
                    lines.extend(render_markdown(&text, width));
                    lines.push(Line::default());
                }
                ReplayEntry::Fold {
                    from_turn,
                    to_turn,
                    summary,
                } => {
                    lines.extend(wrap_prefixed_lines(
                        &format!("⊟ folded turns {from_turn}..{to_turn}: {summary}"),
                        "",
                        Style::default().fg(Color::DarkGray),
                        Style::default().fg(Color::DarkGray),
                        width,
                    ));
                }
            }
        }
        if !lines.last().is_some_and(|l| l.spans.is_empty()) {
            lines.push(Line::default());
        }
        self.push_lines(terminal, lines)
    }

    fn main_inbox_dir(&self) -> PathBuf {
        self.session_dir.join("inbox")
    }

    #[allow(clippy::too_many_arguments)]
    fn build_worker_spec(
        &self,
        id: String,
        agent_path: PathBuf,
        wal_path: PathBuf,
        inbox_dir: PathBuf,
        leaf: Option<u64>,
        model: Option<String>,
        provider: Option<String>,
        reasoning_effort: Option<String>,
        notify_dir: Option<PathBuf>,
        idle_timeout_secs: u64,
    ) -> WorkerSpec {
        let eff_model = model.as_deref().unwrap_or(&self.draft_model);
        let eff_provider = provider.as_deref().or_else(|| {
            let p = self.draft_provider.trim();
            (!p.is_empty() && p != "-").then_some(p)
        });
        let eff_dialect = self.dialect_for_provider(eff_provider);
        let max_tokens = resolve_context_window(
            &self.models_file,
            &self.models_cache,
            eff_provider,
            eff_model,
        )
        .map(|w| w.tokens);
        let effort_params = Some(
            self.models_file
                .resolve_effort_profile(eff_provider, eff_dialect, eff_model)
                .resolve_params(reasoning_effort.as_deref()),
        );
        let is_main = id == "main";
        WorkerSpec {
            id,
            anix_bin: self.anix_bin.clone(),
            agent_path,
            cwd: self.store.cwd.clone(),
            wal_path,
            inbox_dir,
            leaf,
            config_file: self.config_file.clone(),
            provider,
            model,
            max_tokens,
            reasoning_effort,
            effort_params,
            base_shell: self.base_shell.clone(),
            approve_sock: self.approval_server.socket_path().to_path_buf(),
            sandbox: self.sandbox.clone(),
            notify_dir,
            idle_timeout_secs,
            self_exe: None,
            acp_profile: if is_main {
                self.meta.acp_profile.clone()
            } else {
                None
            },
            acp_bin: self.acp_bin.clone(),
            acp_resume_session: if is_main {
                self.meta.acp_session_id.clone()
            } else {
                None
            },
            acp_log_path: if is_main && self.meta.acp_profile.is_some() {
                Some(self.session_dir.join("acp-bridge.jsonl"))
            } else {
                None
            },
        }
    }

    pub(super) fn reload_catalog_offline(&mut self) -> Option<String> {
        let (mf, warn) = ModelsFile::load_at(&self.models_file_path);
        self.models_file = mf;
        if let Ok(cat) = query_anix_models(&self.anix_bin, self.config_file.as_deref(), None, true)
        {
            self.configured_providers = cat.to_configured_providers();
            self.kernel_default_provider = cat.default_provider;
            self.kernel_default_model = cat.default_model;
        }
        warn.or_else(|| {
            self.models_file
                .check_dangling_providers(&self.configured_providers)
        })
    }

    fn refresh_draft_defaults(&mut self) {
        let (cfg_model, cfg_provider, max_tok) = self.store.preview_agent_defaults(
            &self.meta.agent_path,
            self.kernel_default_provider.as_deref(),
            self.kernel_default_model.as_deref(),
            &self.configured_providers,
        );
        self.draft_model = self
            .meta
            .model
            .clone()
            .or(cfg_model)
            .unwrap_or_else(|| "default".into());
        self.draft_provider = self
            .meta
            .provider
            .clone()
            .or(cfg_provider)
            .unwrap_or_else(|| "-".into());
        self.draft_max_tokens = resolve_context_window(
            &self.models_file,
            &self.models_cache,
            Some(&self.draft_provider),
            &self.draft_model,
        )
        .map(|w| w.tokens)
        .unwrap_or(max_tok);
    }

    fn persist_meta_if_materialized(&self) {
        if self.session_persisted {
            let _ = save_session_meta(&self.session_dir, &self.meta);
        }
    }

    /// Materialize the draft session directory on disk (if not yet persisted) and ensure the
    /// `main` `anix` worker process is running.
    fn ensure_main_worker_ready(&mut self, terminal: &mut UiTerminal) -> io::Result<()> {
        if !self.session_persisted {
            self.store
                .materialize_session(&self.session_dir, &self.meta)?;
            self.session_persisted = true;
        }
        let needs_spawn = self.workers.get("main").is_none_or(|st| !st.handle.alive);
        if needs_spawn {
            self.spawn_main_worker(terminal)?;
        }
        Ok(())
    }

    pub(super) fn dialect_for_provider(&self, provider: Option<&str>) -> Option<&str> {
        let p = provider
            .map(str::trim)
            .filter(|s| !s.is_empty() && *s != "-")?;
        if let Some(cp) = self
            .configured_providers
            .iter()
            .find(|cp| cp.name.eq_ignore_ascii_case(p))
            && let Some(d) = cp.inferred_dialect()
        {
            return Some(d);
        }
        let low = p.to_ascii_lowercase();
        if low.contains("anthropic") {
            Some("anthropic")
        } else if low.contains("responses") {
            Some("openai-responses")
        } else if low.contains("compat") {
            Some("openai-compat")
        } else {
            None
        }
    }

    fn spawn_main_worker(&mut self, terminal: &mut UiTerminal) -> io::Result<()> {
        if let Some(mut old) = self.workers.remove("main") {
            old.handle.stop(crate::platform::StopSignal::Terminate);
        }
        let safe_leaf = resolve_resumable_leaf(&self.meta.active_wal, self.meta.active_leaf);
        if safe_leaf != self.meta.active_leaf {
            self.meta.active_leaf = safe_leaf;
            self.persist_meta_if_materialized();
        }
        let eff_model = self.meta.model.as_deref().unwrap_or(&self.draft_model);
        let eff_provider = self.meta.provider.as_deref().or_else(|| {
            let p = self.draft_provider.trim();
            (!p.is_empty() && p != "-").then_some(p)
        });
        let effort = self.meta.reasoning_effort.clone().or_else(|| {
            self.agent_state
                .effort_for_provider_model(eff_provider, eff_model)
                .map(ToOwned::to_owned)
        });
        let spec = self.build_worker_spec(
            "main".into(),
            self.meta.agent_path.clone(),
            self.meta.active_wal.clone(),
            self.main_inbox_dir(),
            self.meta.active_leaf,
            self.meta.model.clone(),
            self.meta.provider.clone(),
            effort,
            None,
            0,
        );
        match WorkerHandle::spawn(spec, self.worker_event_tx.clone()) {
            Ok(handle) => {
                self.workers
                    .insert("main".into(), WorkerUiState::new(handle));
                Ok(())
            }
            Err(err) => {
                self.push_notice(
                    terminal,
                    Color::Red,
                    format!("failed to start `anix` worker: {err}"),
                )?;
                Err(err)
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn respawn_worker(
        &mut self,
        terminal: &mut UiTerminal,
        worker_id: &str,
        new_wal: Option<PathBuf>,
        new_leaf: Option<Option<u64>>,
        new_provider: Option<Option<String>>,
        new_model: Option<Option<String>>,
        new_agent: Option<PathBuf>,
        new_effort: Option<Option<String>>,
    ) -> io::Result<()> {
        let keep_plan = new_wal.is_none() && new_leaf.is_none();
        let Some(mut old) = self.workers.remove(worker_id) else {
            // Still an unsaved draft session (no `anix` spawned yet): just update in-memory meta!
            if worker_id == "main" {
                if let Some(w) = new_wal {
                    self.meta.active_wal = w;
                }
                if let Some(l) = new_leaf {
                    self.meta.active_leaf = l;
                }
                if let Some(p) = new_provider {
                    self.meta.provider = p;
                }
                if let Some(m) = new_model {
                    self.meta.model = m;
                }
                if let Some(a) = new_agent {
                    self.meta.agent_path = a;
                }
                if let Some(e) = new_effort {
                    self.meta.reasoning_effort = e;
                }
                self.meta.updated_at = now_rfc3339();
                self.refresh_draft_defaults();
                self.persist_meta_if_materialized();
            }
            return Ok(());
        };
        let prev_plan = if keep_plan {
            std::mem::take(&mut old.plan_steps)
        } else {
            Vec::new()
        };
        let prev_turn_log = if keep_plan {
            std::mem::take(&mut old.turn_usage_log)
        } else {
            Vec::new()
        };
        old.handle.stop(crate::platform::StopSignal::Terminate);
        let mut spec = old.handle.spec.clone();
        if let Some(w) = new_wal {
            spec.wal_path = w;
        }
        if let Some(l) = new_leaf {
            spec.leaf = l;
        }
        if let Some(p) = new_provider {
            spec.provider = p;
        }
        if let Some(m) = new_model {
            spec.model = m;
        }
        if let Some(a) = new_agent {
            spec.agent_path = a;
        }
        if let Some(e) = new_effort {
            spec.reasoning_effort = e;
        }
        spec.leaf = resolve_resumable_leaf(&spec.wal_path, spec.leaf);
        let eff_model = spec.model.as_deref().unwrap_or(&self.draft_model);
        let eff_provider = spec.provider.as_deref().or_else(|| {
            let p = self.draft_provider.trim();
            (!p.is_empty() && p != "-").then_some(p)
        });
        let eff_dialect = self.dialect_for_provider(eff_provider);
        spec.max_tokens = resolve_context_window(
            &self.models_file,
            &self.models_cache,
            eff_provider,
            eff_model,
        )
        .map(|w| w.tokens);
        spec.effort_params = Some(
            self.models_file
                .resolve_effort_profile(eff_provider, eff_dialect, eff_model)
                .resolve_params(spec.reasoning_effort.as_deref()),
        );

        if worker_id == "main" {
            spec.acp_profile = self.meta.acp_profile.clone();
            spec.acp_bin = self.acp_bin.clone();
            spec.acp_resume_session = self.meta.acp_session_id.clone();
            spec.acp_log_path = self
                .meta
                .acp_profile
                .as_ref()
                .map(|_| self.session_dir.join("acp-bridge.jsonl"));
            self.meta.active_wal = spec.wal_path.clone();
            self.meta.active_leaf = spec.leaf;
            self.meta.provider = spec.provider.clone();
            self.meta.model = spec.model.clone();
            self.meta.agent_path = spec.agent_path.clone();
            self.meta.reasoning_effort = spec.reasoning_effort.clone();
            self.meta.updated_at = now_rfc3339();
            self.refresh_draft_defaults();
            self.persist_meta_if_materialized();
        }

        match WorkerHandle::spawn(spec, self.worker_event_tx.clone()) {
            Ok(handle) => {
                let mut ui_state = WorkerUiState::new(handle);
                ui_state.plan_steps = prev_plan;
                if !prev_turn_log.is_empty() {
                    ui_state.turn_usage_log = prev_turn_log;
                }
                self.workers.insert(worker_id.to_owned(), ui_state);
                Ok(())
            }
            Err(err) => self.push_notice(
                terminal,
                Color::Red,
                format!("failed to respawn worker `{worker_id}`: {err}"),
            ),
        }
    }

    pub(super) fn record_rewind_notice(
        &mut self,
        from_leaf: Option<u64>,
        to_leaf: u64,
        forked: bool,
    ) {
        self.pending_rewind_notice = Some(format_rewind_notice(from_leaf, to_leaf, forked));
    }

    fn report_and_finalize_isolation(
        &self,
        terminal: &mut UiTerminal,
        worker_id: &str,
        iso: &WorkerIsolation,
    ) -> io::Result<()> {
        match finalize_isolation(iso) {
            IsolationExitStatus::None => Ok(()),
            IsolationExitStatus::WorktreeCleaned => self.push_notice(
                terminal,
                Color::DarkGray,
                format!("🧹 [{worker_id}] auto-removed clean git worktree"),
            ),
            IsolationExitStatus::WorktreePreserved {
                path,
                changed_files,
                commits_ahead,
            } => self.push_notice(
                terminal,
                Color::Cyan,
                format!(
                    "⚡ [{worker_id}] preserved worktree ({changed_files} changed, {commits_ahead} commit(s)): {}",
                    path.display()
                ),
            ),
            IsolationExitStatus::CopyPreserved { path } => self.push_notice(
                terminal,
                Color::Cyan,
                format!(
                    "⚡ [{worker_id}] preserved isolated copy: {}",
                    path.display()
                ),
            ),
        }
    }

    fn shutdown_all_workers(&mut self) {
        if let Some(active) = self.active_approval.take() {
            active.pending.abort("workbench shutting down");
        }
        while let Some(p) = self.approval_queue.pop_front() {
            p.abort("workbench shutting down");
        }
        for (_, mut w) in std::mem::take(&mut self.workers) {
            for sub in &w.active_subagents {
                if let Some(pid) = sub.pid
                    && pid > 0
                {
                    crate::platform::signal_pid(pid, crate::platform::StopSignal::Terminate);
                }
            }
            w.handle.stop(crate::platform::StopSignal::Terminate);
            let _ = finalize_isolation(&w.isolation);
        }
    }

    fn on_tick(&mut self, terminal: &mut UiTerminal) -> io::Result<()> {
        self.spinner_idx = (self.spinner_idx + 1) % SPINNER_FRAMES.len();
        if self.last_git_check.elapsed() >= Duration::from_secs(3) {
            self.last_git_check = Instant::now();
            self.sys_telemetry = sample_system_telemetry();
            self.git_branch = detect_git_branch(&self.store.cwd);
            let any_busy = self.workers.values().any(|w| w.handle.busy);
            if !any_busy {
                self.git_dirty = self
                    .git_branch
                    .as_ref()
                    .is_some_and(|_| detect_git_dirty(&self.store.cwd));
            }
        }
        let mut exited: Vec<(String, i32, WorkerIsolation)> = Vec::new();
        for (id, st) in &mut self.workers {
            if let Some(code) = st.handle.poll_exit() {
                let iso = std::mem::take(&mut st.isolation);
                exited.push((id.clone(), code, iso));
            }
            let now = Instant::now();
            st.handle.holds.retain(|h| h.deadline > now);
            st.active_subagents
                .retain(|s| s.pid.is_none_or(pid_is_alive));
        }
        for (id, code, iso) in exited {
            self.push_notice(
                terminal,
                if code == 0 {
                    Color::DarkGray
                } else {
                    Color::Yellow
                },
                format!("worker `{id}` exited (code={code})"),
            )?;
            self.report_and_finalize_isolation(terminal, &id, &iso)?;
        }
        self.promote_next_approval();
        Ok(())
    }

    fn promote_next_approval(&mut self) {
        if self.active_approval.is_some() {
            return;
        }
        while let Some(pending) = self.approval_queue.pop_front() {
            if let Some(decision) = try_auto_decide(self.policy, &self.always_allowed, &pending.cmd)
            {
                match decision {
                    ApprovalResponseWire::Allow { cmd } => pending.allow(cmd),
                    ApprovalResponseWire::Deny { reason } => pending.deny(reason),
                    ApprovalResponseWire::Abort { reason } => pending.abort(reason),
                }
            } else {
                self.active_approval = Some(ActiveApproval {
                    pending,
                    submode: ApprovalSubMode::Choose,
                });
                break;
            }
        }
    }

    fn handle_incoming_approval(
        &mut self,
        terminal: &mut UiTerminal,
        pending: PendingApproval,
    ) -> io::Result<()> {
        if let Some(decision) = try_auto_decide(self.policy, &self.always_allowed, &pending.cmd) {
            match decision {
                ApprovalResponseWire::Allow { cmd } => pending.allow(cmd),
                ApprovalResponseWire::Deny { reason } => {
                    let wid = pending.worker_id.clone();
                    let cmd = pending.cmd.clone();
                    pending.deny(reason);
                    self.push_notice(
                        terminal,
                        Color::Yellow,
                        format!("⊘ [{wid}] plan-mode blocked: $ {cmd}"),
                    )?;
                }
                ApprovalResponseWire::Abort { reason } => pending.abort(reason),
            }
            return Ok(());
        }
        let had_active = self.active_approval.is_some();
        let cmd_preview = truncate_single_line(&pending.cmd, 48);
        self.approval_queue.push_back(pending);
        self.promote_next_approval();
        if !had_active && self.active_approval.is_some() && self.agent_config.notify_after_secs > 0
        {
            terminal.notify_user(&format!("anix-tui: approval required — {cmd_preview}"));
        }
        Ok(())
    }

    fn handle_worker_event(
        &mut self,
        terminal: &mut UiTerminal,
        msg: WorkerMessage,
    ) -> io::Result<()> {
        let wid = msg.event.worker_id();
        match self.workers.get(wid) {
            Some(st) if st.handle.instance_id == msg.instance_id => {}
            _ => return Ok(()),
        }
        let ev = msg.event;
        let width = self.term_width(terminal);
        match ev {
            WorkerEvent::RunStart {
                worker_id,
                model,
                provider,
                leaf_id,
                session_usage,
                session_cost_usd,
                context,
                acp_meta,
                ..
            } => {
                if worker_id == "main"
                    && let Some(meta) = acp_meta
                {
                    if let Some(ref sid) = meta.session_id {
                        self.meta.acp_session_id = Some(sid.clone());
                        self.persist_meta_if_materialized();
                    }
                    if !meta.available_models.is_empty() {
                        self.acp_available_models = meta.available_models;
                    }
                    if meta.thought_config_id.is_some() {
                        self.acp_thought_config_id = meta.thought_config_id;
                    }
                    if !meta.available_thought_levels.is_empty() {
                        self.acp_thought_levels = meta.available_thought_levels;
                    }
                    if let Some(ref lvl) = meta.thought_level {
                        if let Some(st) = self.workers.get_mut(&worker_id) {
                            st.handle.spec.reasoning_effort = Some(lvl.clone());
                        }
                        if self.meta.reasoning_effort.is_none() {
                            self.meta.reasoning_effort = Some(lvl.clone());
                        }
                    }
                }
                let canonical = format_provider_model(Some(&provider), &model);
                if !provider.starts_with("acp:")
                    && self.agent_state.recent_models.first().map(String::as_str)
                        != Some(canonical.as_str())
                {
                    let c = canonical.clone();
                    let _ = self
                        .agent_state
                        .update_and_save(&self.agent_state_path, |st| {
                            st.record_recent_model(&c);
                        });
                }
                if let Some(st) = self.workers.get_mut(&worker_id) {
                    st.handle.current_model = model;
                    st.handle.current_provider = provider;
                    // Backfill pre-seeded WAL turn records that lacked explicit `spec.model/provider`.
                    for rec in &mut st.turn_usage_log {
                        if rec.provider.is_none() && !st.handle.current_provider.is_empty() {
                            rec.provider = Some(st.handle.current_provider.clone());
                        }
                        if rec.model.is_empty() && !st.handle.current_model.is_empty() {
                            rec.model = st.handle.current_model.clone();
                        }
                    }
                    if let Some(lid) = leaf_id {
                        st.handle.current_leaf =
                            resolve_resumable_leaf(&st.handle.spec.wal_path, Some(lid));
                    }
                    if let Some(u) = session_usage {
                        st.handle.session_usage = u;
                    }
                    if session_cost_usd.is_some() {
                        st.handle.session_cost_usd = session_cost_usd;
                    }
                    if let Some(c) = context {
                        st.handle.context = Some(c);
                    }
                }
            }
            WorkerEvent::CycleStart {
                worker_id,
                cycle_id,
                source,
            } => {
                let mut woke_async = false;
                if let Some(st) = self.workers.get_mut(&worker_id) {
                    st.handle.busy = true;
                    st.compacting = false;
                    st.receiving_reasoning = false;
                    st.streaming_reasoning.clear();
                    st.text_streamer.reset();
                    st.turn_reply_buf.clear();
                    if !st.plan_steps.is_empty()
                        && st.plan_steps.iter().all(|s| {
                            matches!(s.status, PlanStepStatus::Done | PlanStepStatus::Skipped)
                        })
                    {
                        st.plan_steps.clear();
                    }
                    if st.busy_since.is_none() {
                        st.busy_since = Some(Instant::now());
                    }
                    st.cycle_turns_seen = 0;
                    st.tps.on_cycle_start(Instant::now());
                    if !st.awaiting_user_cycle {
                        woke_async = true;
                    }
                    st.awaiting_user_cycle = false;
                }
                if woke_async && source == "inbox" {
                    self.push_notice(
                        terminal,
                        Color::Cyan,
                        format!("✉ [{worker_id}] woke from Maildir inbox (cycle #{cycle_id})"),
                    )?;
                }
            }
            WorkerEvent::InboxSteered { worker_id, count } => {
                if let Some(st) = self.workers.get_mut(&worker_id) {
                    let drop_n = (count as usize).min(st.queued_steering.len());
                    st.queued_steering.drain(0..drop_n);
                }
                self.push_notice(
                    terminal,
                    Color::Cyan,
                    format!("✉ [{worker_id}] steered +{count} inbox msg(s) into active cycle"),
                )?;
            }
            WorkerEvent::LlmRequestStart { worker_id } => {
                if let Some(st) = self.workers.get_mut(&worker_id) {
                    st.tps.on_llm_request_start(Instant::now());
                }
            }
            WorkerEvent::LlmResponse {
                worker_id,
                ts,
                usage,
            } => {
                if let Some(st) = self.workers.get_mut(&worker_id) {
                    st.tps.on_llm_response(usage.as_ref(), Instant::now());
                    let fallback_max = st
                        .handle
                        .context
                        .as_ref()
                        .map(|c| c.max_tokens)
                        .filter(|&m| m > 0)
                        .or_else(|| st.handle.spec.max_tokens.filter(|&m| m > 0))
                        .unwrap_or(self.draft_max_tokens);
                    // For ACP workers, `context_update` (driven by ACP `usage_update`) reports the
                    // authoritative active context window; don't overwrite it with a multi-step
                    // summed `llm_response` token total.
                    let preserve_acp_ctx =
                        st.handle.spec.acp_profile.is_some() && st.handle.context.is_some();
                    let saved_acp_ctx = if preserve_acp_ctx {
                        st.handle.context
                    } else {
                        None
                    };
                    apply_live_llm_response_stats(
                        &mut st.handle.session_usage,
                        &mut st.handle.session_cost_usd,
                        &mut st.handle.context,
                        fallback_max,
                        &mut st.total_turns,
                        &mut st.cycle_turns_seen,
                        usage.as_ref(),
                    );
                    if preserve_acp_ctx {
                        st.handle.context = saved_acp_ctx;
                    }
                    if let Some(u) = usage {
                        let ts_unix = parse_rfc3339_unix(&ts).unwrap_or_else(now_unix_secs);
                        let prov = (!st.handle.current_provider.is_empty())
                            .then(|| st.handle.current_provider.clone())
                            .or_else(|| st.handle.spec.provider.clone());
                        let model = if !st.handle.current_model.is_empty() {
                            st.handle.current_model.clone()
                        } else {
                            st.handle.spec.model.clone().unwrap_or_default()
                        };
                        st.turn_usage_log.push(TurnUsageRecord {
                            ts_unix,
                            provider: prov,
                            model,
                            usage: u,
                            is_aggregate_baseline: false,
                        });
                    }
                }
            }
            WorkerEvent::ReasoningDelta { worker_id, text } => {
                if let Some(st) = self.workers.get_mut(&worker_id) {
                    st.tps.on_stream_delta(text.chars().count(), Instant::now());
                    st.receiving_reasoning = true;
                    st.streaming_reasoning.push_str(&text);
                }
            }
            WorkerEvent::TextDelta { worker_id, text } => {
                if let Some(st) = self.workers.get_mut(&worker_id) {
                    st.tps.on_stream_delta(text.chars().count(), Instant::now());
                    st.receiving_reasoning = false;
                    st.turn_reply_buf.push_str(&text);
                    st.text_streamer.push_delta(&text);
                }
            }
            WorkerEvent::ToolStart {
                worker_id,
                tool_call_id,
                tool_name,
                cmd,
            } => {
                if let Some(st) = self.workers.get_mut(&worker_id) {
                    st.receiving_reasoning = false;
                }
                // Flush any preliminary assistant text/thinking before tool execution.
                if worker_id == self.focused_worker {
                    self.flush_focused_buffers(terminal, false)?;
                }
                if let Some(st) = self.workers.get_mut(&worker_id) {
                    let now = Instant::now();
                    st.tps.on_tool_start(st.active_tools.len(), now);
                    st.total_tools = st.total_tools.saturating_add(1);
                    if !st.turn_reply_buf.trim().is_empty() {
                        st.last_assistant_reply = std::mem::take(&mut st.turn_reply_buf);
                    } else {
                        st.turn_reply_buf.clear();
                    }
                    st.active_tools.push(ToolRunState {
                        id: tool_call_id,
                        name: tool_name,
                        cmd,
                        output: None,
                        exit_code: None,
                        turn_id: None,
                        started_at: now,
                        duration: None,
                    });
                }
            }
            WorkerEvent::ToolOutput {
                worker_id,
                tool_call_id,
                raw_output,
            } => {
                if let Some(st) = self.workers.get_mut(&worker_id)
                    && let Some(t) = st.active_tools.iter_mut().find(|t| t.id == tool_call_id)
                {
                    t.output = Some(raw_output);
                }
            }
            WorkerEvent::ToolEnd {
                worker_id,
                tool_call_id,
                turn_id,
                exit_code,
                ..
            } => {
                let finished = self.workers.get_mut(&worker_id).and_then(|st| {
                    // Clean up any sync sub-agent that may have exited abruptly before emitting `finished`.
                    st.active_subagents
                        .retain(|s| s.is_async || s.pid.is_some_and(pid_is_alive));
                    st.active_tools
                        .iter()
                        .position(|t| t.id == tool_call_id)
                        .map(|idx| {
                            let mut t = st.active_tools.remove(idx);
                            let now = Instant::now();
                            let dur = now.saturating_duration_since(t.started_at);
                            st.tps.on_tool_end(st.active_tools.len(), now);
                            t.exit_code = Some(exit_code);
                            t.turn_id = Some(turn_id);
                            t.duration = Some(dur);
                            st.push_detail(DetailEntry::Tool {
                                ts: now_rfc3339(),
                                name: t.name.clone(),
                                cmd: t.cmd.clone(),
                                exit_code: Some(exit_code),
                                output: t.output.clone().unwrap_or_default(),
                            });
                            t
                        })
                });
                if let Some(tool) = finished
                    && worker_id == self.focused_worker
                {
                    self.print_tool_card(terminal, &tool, width)?;
                }
            }
            WorkerEvent::HoldStarted {
                worker_id,
                id,
                deadline_sec,
                label,
            } => {
                if let Some(st) = self.workers.get_mut(&worker_id) {
                    st.handle.holds.retain(|h| h.id != id);
                    st.handle.holds.push(TrackedHold {
                        id: id.clone(),
                        label: label.clone(),
                        deadline: Instant::now() + Duration::from_secs(deadline_sec),
                    });
                }
                let lbl = label.unwrap_or_else(|| id.clone());
                self.push_notice(
                    terminal,
                    Color::Magenta,
                    format!("⏳ [{worker_id}] hold started: {lbl} ({deadline_sec}s lease)"),
                )?;
            }
            WorkerEvent::HoldReleased {
                worker_id,
                id,
                reason,
            } => {
                if let Some(st) = self.workers.get_mut(&worker_id) {
                    st.handle.holds.retain(|h| h.id != id);
                    st.active_subagents.retain(|s| s.id != id);
                }
                self.push_notice(
                    terminal,
                    Color::DarkGray,
                    format!("✓ [{worker_id}] hold released: {id} ({reason})"),
                )?;
            }
            WorkerEvent::HoldExpired {
                worker_id,
                id,
                label,
            } => {
                if let Some(st) = self.workers.get_mut(&worker_id) {
                    st.handle.holds.retain(|h| h.id != id);
                    st.active_subagents.retain(|s| s.id != id);
                }
                let lbl = label.unwrap_or(id);
                self.push_notice(
                    terminal,
                    Color::Yellow,
                    format!("⌛ [{worker_id}] hold expired: {lbl}"),
                )?;
            }
            WorkerEvent::Compact {
                worker_id,
                ts,
                reason,
                checkpoint_turn,
                leaf_id,
                compact_usage,
                cumulative_usage,
                cumulative_cost_usd,
                context,
            } => {
                let mut resolved_leaf = None;
                let mut ctx_suffix = String::new();
                if let Some(st) = self.workers.get_mut(&worker_id) {
                    // Always reset stream buffers on compaction so no internal summary delta
                    // (including from older `anix` binaries) can leak into the next turn or
                    // trigger premature per-token Thought flushing.
                    st.text_streamer.reset();
                    st.streaming_reasoning.clear();
                    st.receiving_reasoning = false;
                    st.turn_reply_buf.clear();
                    st.compacting = false;
                    if reason.eq_ignore_ascii_case("Anix-Control: compact") {
                        st.handle.busy = false;
                        st.busy_since = None;
                        st.tps.on_abort_or_idle();
                    }
                    if let Some(u) = cumulative_usage {
                        st.handle.session_usage = u;
                    }
                    if cumulative_cost_usd.is_some() {
                        st.handle.session_cost_usd = cumulative_cost_usd;
                    }
                    if let Some(cu) = compact_usage {
                        let ts_unix = parse_rfc3339_unix(&ts).unwrap_or_else(now_unix_secs);
                        let prov = (!st.handle.current_provider.is_empty())
                            .then(|| st.handle.current_provider.clone())
                            .or_else(|| st.handle.spec.provider.clone());
                        let model = if !st.handle.current_model.is_empty() {
                            st.handle.current_model.clone()
                        } else {
                            st.handle.spec.model.clone().unwrap_or_default()
                        };
                        st.turn_usage_log.push(TurnUsageRecord {
                            ts_unix,
                            provider: prov,
                            model,
                            usage: cu,
                            is_aggregate_baseline: false,
                        });
                    }
                    if let Some(c) = context {
                        let pct = if c.max_tokens > 0 {
                            (c.tokens.saturating_mul(100) / u64::from(c.max_tokens)).min(100)
                        } else {
                            0
                        };
                        ctx_suffix = format!(" · ctx {pct}%");
                        st.handle.context = Some(c);
                    }
                    if leaf_id.is_some() {
                        let safe_leaf = resolve_resumable_leaf(&st.handle.spec.wal_path, leaf_id);
                        st.handle.current_leaf = safe_leaf;
                        resolved_leaf = safe_leaf;
                    }
                }
                if worker_id == "main" && resolved_leaf.is_some() {
                    self.meta.active_leaf = resolved_leaf;
                    let _ = save_session_meta(&self.session_dir, &self.meta);
                }
                self.push_notice(
                    terminal,
                    Color::Cyan,
                    format!(
                        "🗜 [{worker_id}] compacted context ({reason}, checkpoint turn #{checkpoint_turn}{ctx_suffix})"
                    ),
                )?;
            }
            WorkerEvent::Fold {
                worker_id,
                from_turn,
                to_turn,
                summary,
            } => {
                self.push_notice(
                    terminal,
                    Color::DarkGray,
                    format!("⊟ [{worker_id}] folded turns {from_turn}..{to_turn}: {summary}"),
                )?;
            }
            WorkerEvent::PlanUpdate { worker_id, steps } => {
                if let Some(st) = self.workers.get_mut(&worker_id) {
                    st.plan_steps = steps;
                }
            }
            WorkerEvent::SubagentUpdate {
                worker_id,
                id,
                started,
                pid,
                agent,
                model,
                task,
                is_async,
                ..
            } => {
                if let Some(st) = self.workers.get_mut(&worker_id) {
                    st.active_subagents.retain(|s| s.id != id);
                    if started {
                        st.active_subagents.push(TrackedSubagent {
                            id,
                            pid,
                            agent,
                            model,
                            task,
                            is_async,
                            started_at: Instant::now(),
                        });
                    }
                }
            }
            WorkerEvent::CycleEnd {
                worker_id,
                reason,
                exit_code,
                turns,
                cycle_usage,
                session_usage,
                session_cost_usd,
                context,
                leaf_id,
                ..
            } => {
                let mut cycle_elapsed: Option<Duration> = None;
                let mut resolved_leaf: Option<u64> = None;
                let mut has_leaf_update = false;
                if let Some(st) = self.workers.get_mut(&worker_id) {
                    let now = Instant::now();
                    cycle_elapsed = st.busy_since.map(|t| now.saturating_duration_since(t));
                    st.tps
                        .on_cycle_end(cycle_elapsed, cycle_usage.as_ref(), now);
                    reconcile_cycle_end_turns(&mut st.total_turns, &mut st.cycle_turns_seen, turns);
                    st.last_exit_code = Some(exit_code);
                    st.handle.busy = false;
                    st.busy_since = None;
                    st.compacting = false;
                    st.receiving_reasoning = false;
                    st.active_tools.clear();
                    st.queued_steering.clear();
                    if !st.turn_reply_buf.trim().is_empty() {
                        st.last_assistant_reply = std::mem::take(&mut st.turn_reply_buf);
                    } else {
                        st.turn_reply_buf.clear();
                    }
                    if let Some(u) = session_usage {
                        st.handle.session_usage = u;
                    }
                    if session_cost_usd.is_some() {
                        st.handle.session_cost_usd = session_cost_usd;
                    }
                    if context.is_some() {
                        st.handle.context = context;
                    }
                    if leaf_id.is_some() {
                        let safe_leaf = resolve_resumable_leaf(&st.handle.spec.wal_path, leaf_id);
                        st.handle.current_leaf = safe_leaf;
                        resolved_leaf = safe_leaf;
                        has_leaf_update = true;
                    }
                }
                if worker_id == "main" {
                    if has_leaf_update {
                        self.meta.active_leaf = resolved_leaf;
                    }
                    self.meta.updated_at = now_rfc3339();
                    let _ = save_session_meta(&self.session_dir, &self.meta);
                }

                if worker_id == self.focused_worker {
                    self.flush_focused_buffers(terminal, true)?;
                } else if let Some(st) = self.workers.get_mut(&worker_id) {
                    let preview =
                        truncate_single_line(&st.text_streamer.first_nonempty_preview(), 64);
                    st.streaming_reasoning.clear();
                    st.text_streamer.reset();
                    self.push_notice(
                        terminal,
                        Color::Cyan,
                        format!(
                            "✓ [worker:{worker_id}] cycle done ({reason}, {turns}t): {preview}"
                        ),
                    )?;
                }

                if self.agent_config.notify_after_secs > 0
                    && let Some(elapsed) = cycle_elapsed
                    && elapsed >= Duration::from_secs(self.agent_config.notify_after_secs)
                {
                    terminal.notify_user(&format!(
                        "anix-tui: [{worker_id}] finished ({})",
                        fmt_duration(elapsed)
                    ));
                }
            }
            WorkerEvent::Idle { worker_id, .. } => {
                if worker_id == "main" {
                    self.acp_replay_pending = false;
                }
                if let Some(st) = self.workers.get_mut(&worker_id) {
                    st.handle.busy = false;
                    st.busy_since = None;
                    st.cycle_turns_seen = 0;
                    st.compacting = false;
                    st.tps.on_abort_or_idle();
                    st.queued_steering.clear();
                }
            }
            WorkerEvent::ProviderError {
                worker_id,
                code,
                message,
            } => {
                if let Some(st) = self.workers.get_mut(&worker_id) {
                    st.handle.busy = false;
                    st.busy_since = None;
                    st.cycle_turns_seen = 0;
                    st.compacting = false;
                    st.receiving_reasoning = false;
                    st.streaming_reasoning.clear();
                    st.text_streamer.reset();
                    st.turn_reply_buf.clear();
                    st.tps.on_abort_or_idle();
                    st.queued_steering.clear();
                }
                self.push_notice(
                    terminal,
                    Color::Red,
                    format!("✗ [{worker_id}] provider error ({code}): {message}"),
                )?;
            }
            WorkerEvent::Warning { worker_id, message } => {
                self.push_notice(
                    terminal,
                    Color::Yellow,
                    format!("⚠ [{worker_id}] {message}"),
                )?;
            }
            WorkerEvent::ContextUpdate { worker_id, context } => {
                if let Some(st) = self.workers.get_mut(&worker_id) {
                    st.handle.context = Some(context);
                }
            }
            WorkerEvent::SessionReplay {
                worker_id,
                messages,
            } => {
                if worker_id == "main" && self.acp_replay_pending {
                    self.acp_replay_pending = false;
                    let keep = self.agent_config.replay_turns.saturating_mul(2).max(2);
                    let total_user_turns = messages.iter().filter(|(r, _)| r == "user").count();
                    let slice = if messages.len() > keep {
                        &messages[messages.len() - keep..]
                    } else {
                        &messages[..]
                    };
                    let user_turns = slice.iter().filter(|(r, _)| r == "user").count();
                    let header = if slice.len() < messages.len() && total_user_turns > user_turns {
                        format!(
                            "─── resumed ACP session (last {user_turns} of {total_user_turns} turns · /config replay_turns) ───"
                        )
                    } else if user_turns > 0 {
                        format!("─── resumed ACP session ({user_turns} turn(s)) ───")
                    } else {
                        format!("─── resumed ACP session ({} msg(s)) ───", slice.len())
                    };
                    let mut lines = vec![Line::from(Span::styled(
                        header,
                        Style::default().fg(Color::DarkGray),
                    ))];
                    for (role, text) in slice {
                        if role == "user" {
                            lines.extend(wrap_prefixed_lines(
                                text,
                                "❯ ",
                                Style::default()
                                    .fg(Color::Cyan)
                                    .add_modifier(Modifier::BOLD),
                                Style::default().fg(Color::White),
                                width,
                            ));
                            lines.push(Line::default());
                        } else {
                            lines.extend(render_markdown(text, width));
                            lines.push(Line::default());
                        }
                    }
                    self.push_lines(terminal, lines)?;
                }
            }
            WorkerEvent::StderrLine { worker_id, line } => {
                self.push_notice(
                    terminal,
                    Color::DarkGray,
                    format!("[{worker_id} stderr] {line}"),
                )?;
            }
            WorkerEvent::Exited {
                worker_id,
                exit_code,
            } => {
                if worker_id == "main" {
                    self.acp_replay_pending = false;
                }
                let mut iso = WorkerIsolation::Shared;
                if let Some(st) = self.workers.get_mut(&worker_id) {
                    st.handle.alive = false;
                    st.handle.busy = false;
                    st.busy_since = None;
                    st.cycle_turns_seen = 0;
                    st.compacting = false;
                    st.receiving_reasoning = false;
                    st.streaming_reasoning.clear();
                    st.text_streamer.reset();
                    st.turn_reply_buf.clear();
                    st.active_tools.clear();
                    st.tps.on_abort_or_idle();
                    st.queued_steering.clear();
                    iso = std::mem::take(&mut st.isolation);
                }
                if worker_id == "main" && exit_code != 0 {
                    let safe_leaf =
                        resolve_resumable_leaf(&self.meta.active_wal, self.meta.active_leaf);
                    if safe_leaf != self.meta.active_leaf {
                        self.meta.active_leaf = safe_leaf;
                        if let Some(st) = self.workers.get_mut("main") {
                            st.handle.current_leaf = safe_leaf;
                        }
                        self.persist_meta_if_materialized();
                    }
                }
                self.push_notice(
                    terminal,
                    if exit_code == 0 {
                        Color::DarkGray
                    } else {
                        Color::Yellow
                    },
                    format!("● [{worker_id}] finished (exit={exit_code})"),
                )?;
                self.report_and_finalize_isolation(terminal, &worker_id, &iso)?;
            }
        }
        Ok(())
    }

    fn format_reasoning_lines(&self, reasoning: &str, width: usize) -> Vec<Line<'static>> {
        let mut lines = Vec::new();
        let trimmed_reason = reasoning.trim();
        if trimmed_reason.is_empty() {
            return lines;
        }
        if self.expand_details {
            lines.push(Line::from(vec![
                Span::styled("○ ", Style::default().fg(Color::DarkGray)),
                Span::styled(
                    "Thought",
                    Style::default()
                        .fg(Color::Gray)
                        .add_modifier(Modifier::BOLD),
                ),
            ]));
            for chunk_line in trimmed_reason.lines() {
                lines.extend(wrap_prefixed_lines(
                    chunk_line,
                    "",
                    Style::default().fg(Color::DarkGray),
                    Style::default()
                        .fg(Color::DarkGray)
                        .add_modifier(Modifier::ITALIC),
                    width,
                ));
            }
        } else {
            let char_count = trimmed_reason.chars().count();
            let preview = truncate_single_line(trimmed_reason, width.saturating_sub(30));
            lines.push(Line::from(vec![
                Span::styled("○ ", Style::default().fg(Color::DarkGray)),
                Span::styled(
                    format!("Thought ({char_count} chars · ^O): "),
                    Style::default().fg(Color::DarkGray),
                ),
                Span::styled(
                    preview,
                    Style::default()
                        .fg(Color::DarkGray)
                        .add_modifier(Modifier::ITALIC),
                ),
            ]));
        }
        lines
    }

    /// Incrementally commit completed Markdown lines/blocks from the focused worker straight into
    /// native terminal scrollback during streaming, eliminating 5-line truncation and final jumps.
    fn commit_ready_stream(&mut self, terminal: &mut UiTerminal) -> io::Result<()> {
        if self.active_approval.is_some() || !matches!(self.overlay, Overlay::None) {
            return Ok(());
        }
        let width = self.term_width(terminal);
        let (reasoning_to_flush, ready_text) = {
            let Some(st) = self.workers.get_mut(&self.focused_worker) else {
                return Ok(());
            };
            let reasoning = if !st.receiving_reasoning
                && st.text_streamer.has_visible_content()
                && !st.streaming_reasoning.trim().is_empty()
            {
                let r = std::mem::take(&mut st.streaming_reasoning);
                st.push_detail(DetailEntry::Thought {
                    ts: now_rfc3339(),
                    text: r.clone(),
                });
                r
            } else {
                String::new()
            };
            let ready = st.text_streamer.take_ready_lines(width);
            (reasoning, ready)
        };

        let mut lines = self.format_reasoning_lines(&reasoning_to_flush, width);
        lines.extend(ready_text);
        if !lines.is_empty() {
            self.push_lines(terminal, lines)?;
        }
        Ok(())
    }

    fn flush_focused_buffers(
        &mut self,
        terminal: &mut UiTerminal,
        add_trailing_blank: bool,
    ) -> io::Result<()> {
        let width = self.term_width(terminal);
        let (reasoning, tail_lines, emitted_text) = {
            let Some(st) = self.workers.get_mut(&self.focused_worker) else {
                return Ok(());
            };
            let reasoning = std::mem::take(&mut st.streaming_reasoning);
            if !reasoning.trim().is_empty() {
                st.push_detail(DetailEntry::Thought {
                    ts: now_rfc3339(),
                    text: reasoning.clone(),
                });
            }
            let (tail, had_text) = st.text_streamer.finish(width);
            (reasoning, tail, had_text)
        };

        let mut lines = self.format_reasoning_lines(&reasoning, width);
        lines.extend(tail_lines);
        if add_trailing_blank && emitted_text {
            lines.push(Line::default());
        }

        self.push_lines(terminal, lines)
    }

    fn print_tool_card(
        &self,
        terminal: &mut UiTerminal,
        tool: &ToolRunState,
        width: usize,
    ) -> io::Result<()> {
        let lines = self.format_tool_card_lines(
            &tool.name,
            &tool.cmd,
            tool.exit_code.unwrap_or(0),
            tool.duration,
            tool.output.as_deref(),
            width,
        );
        self.push_lines(terminal, lines)
    }

    fn format_tool_card_lines(
        &self,
        name: &str,
        cmd: &str,
        rc: i32,
        duration: Option<Duration>,
        output: Option<&str>,
        width: usize,
    ) -> Vec<Line<'static>> {
        let dot_color = if rc == 0 { Color::Green } else { Color::Red };
        let cmd_preview = truncate_single_line(cmd, width.saturating_sub(24));
        let mut header_spans = vec![
            Span::styled("● ", Style::default().fg(dot_color)),
            Span::styled(
                format!("{name}("),
                Style::default()
                    .fg(Color::White)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(cmd_preview, Style::default().fg(Color::Gray)),
            Span::styled(
                ")",
                Style::default()
                    .fg(Color::White)
                    .add_modifier(Modifier::BOLD),
            ),
        ];
        if rc != 0 {
            header_spans.push(Span::styled(
                format!(" [rc={rc}]"),
                Style::default().fg(Color::Red),
            ));
        }
        let mut meta_parts = Vec::new();
        if let Some(dur) = duration {
            meta_parts.push(fmt_duration(dur));
        }
        if let Some(raw) = output {
            let n = raw.lines().count();
            if n > 0 {
                meta_parts.push(if n == 1 {
                    "1 line".to_owned()
                } else {
                    format!("{n} lines")
                });
            }
        }
        if !meta_parts.is_empty() {
            header_spans.push(Span::styled(
                format!(" · {}", meta_parts.join(" · ")),
                Style::default().fg(Color::DarkGray),
            ));
        }
        let mut lines = vec![Line::from(header_spans)];

        if let Some(raw) = output {
            let out_lines: Vec<&str> = raw.lines().collect();
            let is_diff = looks_like_unified_diff(raw);
            if self.expand_details {
                for l in out_lines.iter().take(60) {
                    if is_diff {
                        lines.extend(render_diff_line("", "", l, width));
                    } else {
                        lines.extend(wrap_prefixed_lines(
                            l,
                            "",
                            Style::default().fg(Color::DarkGray),
                            Style::default().fg(Color::Gray),
                            width,
                        ));
                    }
                }
                if out_lines.len() > 60 {
                    lines.push(Line::from(Span::styled(
                        format!("… +{} more lines", out_lines.len() - 60),
                        Style::default().fg(Color::DarkGray),
                    )));
                }
            } else if !out_lines.is_empty() {
                let shown = out_lines.len().min(3);
                for l in &out_lines[..shown] {
                    let line_style = if is_diff {
                        diff_line_style(l)
                    } else {
                        Style::default().fg(Color::DarkGray)
                    };
                    lines.push(Line::from(Span::styled(
                        truncate_single_line(l, width.saturating_sub(1)),
                        line_style,
                    )));
                }
                if out_lines.len() > shown {
                    lines.push(Line::from(Span::styled(
                        format!("… +{} lines (ctrl+o to expand)", out_lines.len() - shown),
                        Style::default().fg(Color::DarkGray),
                    )));
                }
            }
        }
        lines
    }

    fn handle_key(&mut self, terminal: &mut UiTerminal, key: KeyEvent) -> io::Result<()> {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);

        // Global shortcuts that work regardless of overlay (except typing inside approval input).
        if key.code == KeyCode::Char('d')
            && ctrl
            && self.input.is_empty()
            && self.active_approval.is_none()
        {
            self.should_quit = true;
            return Ok(());
        }
        if key.code == KeyCode::Char('c') && ctrl {
            if self.active_approval.is_some() {
                if let Some(active) = self.active_approval.take() {
                    active.pending.deny("Cancelled by user (Ctrl+C)");
                }
                self.promote_next_approval();
                return Ok(());
            }
            if !matches!(self.overlay, Overlay::None) {
                self.overlay = Overlay::None;
                return Ok(());
            }
            if !self.input.is_empty() {
                self.input.clear();
                self.hint_line = None;
                return Ok(());
            }
            // Interrupt busy focused worker cleanly or exit if idle.
            if self.interrupt_focused_worker(terminal)? {
                return Ok(());
            }
            self.should_quit = true;
            return Ok(());
        }

        if key.code == KeyCode::Char('z') && ctrl {
            return self.suspend_to_shell(terminal);
        }

        // Priority 1: Interactive Approval Card
        if self.active_approval.is_some() {
            return self.handle_approval_key(terminal, key);
        }

        // Global live toggles
        if key.code == KeyCode::BackTab
            || (key.code == KeyCode::Tab && key.modifiers.contains(KeyModifiers::SHIFT))
        {
            self.policy = self.policy.cycle_next();
            self.meta.approval_policy = self.policy;
            self.persist_meta_if_materialized();
            self.hint_line = Some(format!(
                "approval mode switched -> {}",
                self.policy.as_str()
            ));
            return Ok(());
        }
        if key.code == KeyCode::Char('o') && ctrl {
            if matches!(self.overlay, Overlay::Transcript(_)) {
                self.overlay = Overlay::None;
                return Ok(());
            }
            if matches!(self.overlay, Overlay::None) {
                return self.open_transcript_overlay(terminal);
            }
        }
        if key.code == KeyCode::Char('w') && ctrl {
            if matches!(self.overlay, Overlay::Workers { .. }) {
                self.overlay = Overlay::None;
            } else {
                self.overlay = Overlay::Workers { selected: 0 };
            }
            return Ok(());
        }
        if key.code == KeyCode::Char('r') && ctrl && matches!(self.overlay, Overlay::None) {
            self.open_history_search();
            return Ok(());
        }

        // Priority 2: Active interactive overlay (`/tree`, `/workers`, `/sessions`, `?`, `Ctrl+O`, `Ctrl+R`)
        if !matches!(self.overlay, Overlay::None) {
            return self.handle_overlay_key(terminal, key);
        }

        // Pressing `?` on an empty prompt opens Claude-Code-style shortcuts panel right below prompt.
        if key.code == KeyCode::Char('?') && !ctrl && self.input.is_empty() {
            self.overlay = Overlay::Shortcuts;
            return Ok(());
        }

        // `Ctrl+G`: edit current prompt in `$VISUAL` / `$EDITOR` / `vi`
        if key.code == KeyCode::Char('g') && ctrl {
            return self.open_in_external_editor(terminal);
        }

        // `Ctrl+V`: paste clipboard image as `[Image #N]` attachment (falling back to clipboard text)
        if key.code == KeyCode::Char('v') && ctrl {
            self.handle_ctrl_v_paste(terminal);
            return Ok(());
        }

        // `Ctrl+S`: stash non-empty draft prompt or restore stashed draft
        if key.code == KeyCode::Char('s') && ctrl {
            if !self.input.is_empty() {
                let draft = self.input.expanded_text();
                self.stashed_prompt = Some(draft);
                self.input.clear();
                self.hint_line =
                    Some("stashed draft (press Ctrl+S or send a command to restore)".into());
            } else if let Some(saved) = self.stashed_prompt.take() {
                self.input.set_text(saved);
                self.hint_line = Some("restored stashed draft".into());
            } else {
                self.hint_line = Some("nothing to stash".into());
            }
            return Ok(());
        }

        // `Esc` when no completion dropdown is open:
        // - If focused worker is busy -> single Esc interrupts active inference cleanly (preserving any draft!)
        // - Otherwise double-tap `Esc` within 450ms -> clear non-empty input, or open `/rewind` when empty
        if key.code == KeyCode::Esc && self.input.completion().is_none() {
            self.hint_line = None;
            if self.interrupt_focused_worker(terminal)? {
                self.last_esc_at = None;
                return Ok(());
            }
            let now = Instant::now();
            let is_double = self
                .last_esc_at
                .is_some_and(|prev| now.duration_since(prev) <= Duration::from_millis(450));
            if !self.input.is_empty() {
                if is_double {
                    self.input.clear();
                    self.last_esc_at = None;
                    self.hint_line = Some("cleared input".into());
                } else {
                    self.last_esc_at = Some(now);
                    self.hint_line = Some("press Esc again to clear input".into());
                }
            } else if is_double {
                self.last_esc_at = None;
                self.open_rewind_picker(terminal)?;
            } else {
                self.last_esc_at = Some(now);
                self.hint_line = Some("press Esc again to /rewind conversation".into());
            }
            return Ok(());
        }
        self.last_esc_at = None;

        // Priority 3: Multi-line input box with live `/command` & `@path` dropdown palette
        let agent_names: Vec<String> = self
            .store
            .list_available_agents()
            .into_iter()
            .map(|(n, _)| n)
            .collect();
        let worker_names: Vec<String> = self.workers.keys().cloned().collect();
        let session_pairs: Vec<(String, String)> = if self.input.text().starts_with("/resume")
            || self.input.text().starts_with("/sessions")
        {
            self.store
                .list_sessions()
                .into_iter()
                .take(12)
                .map(|s| (s.meta.id, s.meta.title))
                .collect()
        } else {
            Vec::new()
        };
        let models = self.known_models();
        let active_provider = self.focused_provider();
        if key.code == KeyCode::Char('@') || self.input.text().contains('@') {
            self.ensure_workspace_files_fresh();
        }
        let comp_ctx = CompletionContext {
            cwd: &self.store.cwd,
            files: &self.workspace_files,
            agents: &agent_names,
            workers: &worker_names,
            sessions: &session_pairs,
            models: &models,
            provider: active_provider.as_deref(),
            configured_providers: &self.configured_providers,
            models_file: Some(&self.models_file),
            custom_commands: &self.custom_commands,
        };
        match self.input.handle_key(key, comp_ctx) {
            InputAction::None => {
                self.hint_line = None;
            }
            InputAction::Submit {
                display,
                payload,
                media,
            } => {
                self.hint_line = None;
                let trimmed_payload = payload.trim();
                let trimmed_display = display.trim();
                if !trimmed_payload.is_empty() || !media.is_empty() {
                    if !trimmed_payload.is_empty() {
                        self.record_persistent_history(trimmed_payload);
                    }
                    self.submit_user_input(
                        terminal,
                        trimmed_display.to_owned(),
                        trimmed_payload.to_owned(),
                        media,
                    )?;
                    // Auto-restore stashed draft after sending an interruptive command/message.
                    if self.input.is_empty()
                        && let Some(stashed) = self.stashed_prompt.take()
                    {
                        self.input.set_text(stashed);
                        self.hint_line = Some("restored stashed draft".into());
                    }
                }
            }
        }
        Ok(())
    }

    fn interrupt_focused_worker(&mut self, terminal: &mut UiTerminal) -> io::Result<bool> {
        let wid = self.focused_worker.clone();
        let pid = self
            .workers
            .get(&wid)
            .filter(|st| st.handle.busy)
            .map(|st| st.handle.pid);
        let Some(pid) = pid else {
            return Ok(false);
        };
        if pid > 0 {
            crate::platform::signal_pid(pid, crate::platform::StopSignal::Interrupt);
        }
        if let Some(st) = self.workers.get_mut(&wid) {
            st.queued_steering.clear();
        }
        self.push_notice(
            terminal,
            Color::Yellow,
            format!("⏹ interrupted [{wid}] (SIGINT)"),
        )?;
        Ok(true)
    }

    fn record_persistent_history(&mut self, text: &str) {
        let trimmed = text.trim();
        if trimmed.is_empty() {
            return;
        }
        if self
            .history_entries
            .last()
            .is_some_and(|prev| prev.text == trimmed)
        {
            return;
        }
        let entry = HistoryEntry {
            ts: now_rfc3339(),
            cwd: self.store.cwd.display().to_string(),
            text: trimmed.to_owned(),
        };
        self.history_entries.push(entry);
        if self.history_entries.len() > 500 {
            let excess = self.history_entries.len() - 500;
            self.history_entries.drain(0..excess);
        }
        let _ = self.store.append_input_history(trimmed);
    }

    fn handle_paste(&mut self, _terminal: &mut UiTerminal, raw: String) {
        let single_line = raw.replace("\r\n", " ").replace(['\r', '\n'], " ");
        if let Some(ref mut active) = self.active_approval {
            match &mut active.submode {
                ApprovalSubMode::EditCmd { buf } | ApprovalSubMode::DenyReason { buf } => {
                    buf.push_str(&single_line);
                }
                ApprovalSubMode::Choose => {}
            }
            return;
        }
        if matches!(self.overlay, Overlay::Models(_)) {
            if let Overlay::Models(mut picker) = std::mem::replace(&mut self.overlay, Overlay::None)
            {
                picker.query.push_str(&single_line);
                picker.selected = 0;
                self.sync_model_picker_effort(&mut picker);
                self.overlay = Overlay::Models(picker);
            }
            return;
        }
        match &mut self.overlay {
            Overlay::HistorySearch(picker) => {
                picker.query.push_str(&single_line);
                picker.selected = 0;
                return;
            }
            Overlay::Import(picker) => {
                picker.query.push_str(&single_line);
                picker.selected = 0;
                picker.clamp_selection();
                return;
            }
            Overlay::Sessions(picker) => {
                match &mut picker.mode {
                    ResumeMode::Browse => {
                        picker.query.push_str(&single_line);
                        picker.selected = 0;
                        picker.clamp_selection();
                    }
                    ResumeMode::Rename { buf } => buf.push_str(&single_line),
                    ResumeMode::ConfirmDelete => {}
                }
                return;
            }
            Overlay::Config(picker) if picker.tab == ConfigTab::Settings => {
                picker.filter.push_str(&single_line);
                picker.selected = 0;
                return;
            }
            Overlay::None => {}
            _ => return,
        }

        let agent_names: Vec<String> = self
            .store
            .list_available_agents()
            .into_iter()
            .map(|(n, _)| n)
            .collect();
        let worker_names: Vec<String> = self.workers.keys().cloned().collect();
        let session_pairs: Vec<(String, String)> = Vec::new();
        let models = self.known_models();
        let active_provider = self.focused_provider();
        if raw.contains('@') || self.input.text().contains('@') {
            self.ensure_workspace_files_fresh();
        }
        let comp_ctx = CompletionContext {
            cwd: &self.store.cwd,
            files: &self.workspace_files,
            agents: &agent_names,
            workers: &worker_names,
            sessions: &session_pairs,
            models: &models,
            provider: active_provider.as_deref(),
            configured_providers: &self.configured_providers,
            models_file: Some(&self.models_file),
            custom_commands: &self.custom_commands,
        };
        if let Some(fold_hint) = self.input.handle_paste(&raw, comp_ctx) {
            self.hint_line = Some(fold_hint);
        } else {
            self.hint_line = None;
        }
    }

    fn handle_ctrl_v_paste(&mut self, terminal: &mut UiTerminal) {
        match capture_clipboard_image(&self.store.runtime_dir) {
            Ok(Some((mime, path))) => {
                let tok = self.input.attach_image(mime, path);
                self.hint_line = Some(format!("attached clipboard image {tok}"));
            }
            Ok(None) => {
                if let Some(text) = read_clipboard_text() {
                    self.handle_paste(terminal, text);
                } else {
                    self.hint_line = Some("clipboard is empty (no image or text found)".into());
                }
            }
            Err(err) => {
                self.hint_line = Some(format!("clipboard image failed: {err}"));
            }
        }
    }

    fn ensure_workspace_files_fresh(&mut self) {
        let stale = self
            .workspace_files_refreshed
            .is_none_or(|t| t.elapsed() >= Duration::from_secs(5));
        if stale {
            self.workspace_files = scan_workspace_files(&self.store.cwd);
            self.workspace_files_refreshed = Some(Instant::now());
        }
    }

    fn handle_approval_key(&mut self, terminal: &mut UiTerminal, key: KeyEvent) -> io::Result<()> {
        let Some(mut active) = self.active_approval.take() else {
            return Ok(());
        };
        match active.submode {
            ApprovalSubMode::Choose => match key.code {
                KeyCode::Char('y') | KeyCode::Char('Y') | KeyCode::Enter => {
                    let wid = active.pending.worker_id.clone();
                    let cmd = active.pending.cmd.clone();
                    active.pending.allow(cmd.clone());
                    self.push_notice(
                        terminal,
                        Color::Green,
                        format!("✓ [{wid}] approved: $ {cmd}"),
                    )?;
                    self.promote_next_approval();
                    return Ok(());
                }
                KeyCode::Char('a') | KeyCode::Char('A') => {
                    let wid = active.pending.worker_id.clone();
                    let cmd = active.pending.cmd.clone();
                    if let Some(bin) = extract_argv0(&cmd) {
                        self.always_allowed.insert(bin.clone());
                        self.push_notice(
                            terminal,
                            Color::Green,
                            format!("✓ [{wid}] always-allowed `{bin}` for this session"),
                        )?;
                    }
                    active.pending.allow(cmd);
                    self.promote_next_approval();
                    return Ok(());
                }
                KeyCode::Char('p') | KeyCode::Char('P') => {
                    let wid = active.pending.worker_id.clone();
                    let cmd = active.pending.cmd.clone();
                    if let Some(bin) = extract_argv0(&cmd) {
                        self.always_allowed.insert(bin.clone());
                        let bin_save = bin.clone();
                        match self
                            .agent_config
                            .update_and_save(&self.agent_config_path, |cfg| {
                                if !cfg.always_allowed_commands.iter().any(|x| x == &bin_save) {
                                    cfg.always_allowed_commands.push(bin_save.clone());
                                }
                            }) {
                            Ok(()) => {
                                self.push_notice(
                                    terminal,
                                    Color::Green,
                                    format!(
                                        "✓ [{wid}] permanently allowed `{bin}` (saved to {})",
                                        self.agent_config_path.display()
                                    ),
                                )?;
                            }
                            Err(err) => {
                                self.push_notice(
                                    terminal,
                                    Color::Yellow,
                                    format!(
                                        "✓ [{wid}] allowed `{bin}` for this session (save failed: {err})"
                                    ),
                                )?;
                            }
                        }
                    }
                    active.pending.allow(cmd);
                    self.promote_next_approval();
                    return Ok(());
                }
                KeyCode::Char('n') | KeyCode::Char('N') => {
                    active.submode = ApprovalSubMode::DenyReason { buf: String::new() };
                }
                KeyCode::Char('e') | KeyCode::Char('E') => {
                    let cmd = active.pending.cmd.clone();
                    active.submode = ApprovalSubMode::EditCmd { buf: cmd };
                }
                KeyCode::Esc => {
                    let wid = active.pending.worker_id.clone();
                    let cmd = active.pending.cmd.clone();
                    active.pending.deny("Denied by user");
                    self.push_notice(
                        terminal,
                        Color::Yellow,
                        format!("✗ [{wid}] denied: $ {cmd}"),
                    )?;
                    self.promote_next_approval();
                    return Ok(());
                }
                _ => {}
            },
            ApprovalSubMode::DenyReason { mut buf } => match key.code {
                KeyCode::Enter => {
                    let wid = active.pending.worker_id.clone();
                    let cmd = active.pending.cmd.clone();
                    let reason = if buf.trim().is_empty() {
                        "Denied by user".to_owned()
                    } else {
                        format!("Denied by user: {}", buf.trim())
                    };
                    active.pending.deny(reason.clone());
                    self.push_notice(
                        terminal,
                        Color::Yellow,
                        format!("✗ [{wid}] {reason} ($ {cmd})"),
                    )?;
                    self.promote_next_approval();
                    return Ok(());
                }
                KeyCode::Esc => {
                    active.submode = ApprovalSubMode::Choose;
                }
                KeyCode::Backspace => {
                    buf.pop();
                    active.submode = ApprovalSubMode::DenyReason { buf };
                }
                KeyCode::Char(c) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                    buf.push(c);
                    active.submode = ApprovalSubMode::DenyReason { buf };
                }
                _ => {
                    active.submode = ApprovalSubMode::DenyReason { buf };
                }
            },
            ApprovalSubMode::EditCmd { mut buf } => match key.code {
                KeyCode::Enter => {
                    let wid = active.pending.worker_id.clone();
                    let final_cmd = buf.trim().to_owned();
                    if final_cmd.is_empty() {
                        active.pending.deny("Edited command was empty");
                    } else {
                        active.pending.allow(final_cmd.clone());
                        self.push_notice(
                            terminal,
                            Color::Green,
                            format!("✓ [{wid}] approved edited: $ {final_cmd}"),
                        )?;
                    }
                    self.promote_next_approval();
                    return Ok(());
                }
                KeyCode::Esc => {
                    active.submode = ApprovalSubMode::Choose;
                }
                KeyCode::Backspace => {
                    buf.pop();
                    active.submode = ApprovalSubMode::EditCmd { buf };
                }
                KeyCode::Char(c) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                    buf.push(c);
                    active.submode = ApprovalSubMode::EditCmd { buf };
                }
                _ => {
                    active.submode = ApprovalSubMode::EditCmd { buf };
                }
            },
        }
        self.active_approval = Some(active);
        Ok(())
    }
}

fn format_rewind_notice(from_leaf: Option<u64>, to_leaf: u64, forked: bool) -> String {
    let from_desc = from_leaf
        .map(|l| format!("leaf #{l}"))
        .unwrap_or_else(|| "the previous branch".to_owned());
    let action = if forked {
        "forked a new conversation branch from"
    } else {
        "rewound this conversation to"
    };
    format!(
        "<system_notice type=\"conversation_rewind\">\n\
         The user {action} earlier leaf #{to_leaf} (from {from_desc}). \
         Workspace files on disk were NOT reverted and may still contain edits from discarded turns. \
         Re-inspect relevant files (or `git status` / `git diff`) before assuming their state.\n\
         </system_notice>"
    )
}

#[cfg(test)]
mod tps_tests {
    use super::*;

    fn usage_out(output_tokens: u64) -> TokenUsage {
        TokenUsage {
            output_tokens,
            ..TokenUsage::default()
        }
    }

    #[test]
    fn tps_does_not_decay_during_tool_execution_or_inter_turn_wait() {
        let mut t = TurnTpsTracker::default();
        let t0 = Instant::now();

        t.on_cycle_start(t0);
        // Turn 1: 500ms TTFT, then streams 350 chars over 2.0s (~50 t/s), provider reports 120 out tokens.
        t.on_llm_request_start(t0);
        t.on_stream_delta(70, t0 + Duration::from_millis(500));
        t.on_stream_delta(280, t0 + Duration::from_millis(2500));
        assert_eq!(t.last_ttft_ms, Some(500));

        let live_turn1 = t.live_tps(true, false, false).expect("live tps in turn 1");
        assert!(
            (live_turn1 - 50.0).abs() < 0.5,
            "expected ~50 t/s, got {live_turn1}"
        );

        // Even if model spends 3s emitting silent tool_call JSON before llm_response, live TPS
        // reflects [first_delta, last_delta] instead of ticking downward.
        let live_before_resp = t.live_tps(true, false, false).expect("steady before resp");
        assert!((live_before_resp - live_turn1).abs() < 1e-6);

        // Turn 1 llm_response arrives at t0 + 2.5s -> exact 120 tokens / 2.0s = 60.0 t/s.
        t.on_llm_response(Some(&usage_out(120)), t0 + Duration::from_millis(2500));
        let frozen = t.last_tps.expect("frozen tps on llm_response");
        assert!(
            (frozen - 60.0).abs() < 0.1,
            "expected 60.0 t/s, got {frozen}"
        );

        // Shell tool runs for 30 seconds: live TPS MUST stay frozen at 60.0 t/s!
        t.on_tool_start(0, t0 + Duration::from_millis(2505));
        assert_eq!(t.live_tps(true, true, false), Some(frozen));
        assert_eq!(t.live_tps(true, true, true), Some(frozen));
        t.on_tool_end(0, t0 + Duration::from_millis(32505));

        // Waiting for Turn 2 first token (1.5s TTFT): still displays frozen 60.0 t/s!
        t.on_llm_request_start(t0 + Duration::from_millis(32510));
        assert_eq!(t.live_tps(true, false, false), Some(frozen));

        // Turn 2: first delta at +1.5s, streams 700 chars over 2.0s (~100 t/s), reports 200 tokens.
        t.on_stream_delta(140, t0 + Duration::from_millis(34010));
        t.on_stream_delta(560, t0 + Duration::from_millis(36010));
        assert_eq!(t.last_ttft_ms, Some(1500));
        let live_turn2 = t.live_tps(true, false, false).expect("live tps in turn 2");
        assert!(
            (live_turn2 - 100.0).abs() < 0.5,
            "expected ~100 t/s in turn 2, got {live_turn2}"
        );

        t.on_llm_response(Some(&usage_out(200)), t0 + Duration::from_millis(36010));
        t.on_cycle_end(
            Some(Duration::from_millis(36015)),
            Some(&usage_out(320)),
            t0 + Duration::from_millis(36015),
        );

        // Cycle total output = 320 tokens over 4.0s pure generation (2.0s + 2.0s) = 80.0 t/s.
        // The 30s tool execution has ZERO effect on final TPS!
        let final_tps = t.last_tps.expect("final tps");
        assert!(
            (final_tps - 80.0).abs() < 0.2,
            "expected 80.0 t/s excluding 30s tool, got {final_tps}"
        );
        assert_eq!(t.last_tool_ms, Some(30_000));
        assert_eq!(t.last_llm_ms, Some(6_000));
        assert_eq!(t.last_elapsed_ms, Some(36_015));
    }

    #[test]
    fn fallback_without_llm_response_freezes_tps_on_tool_start() {
        let mut t = TurnTpsTracker::default();
        let t0 = Instant::now();

        t.on_cycle_start(t0);
        t.on_stream_delta(70, t0 + Duration::from_millis(200));
        t.on_stream_delta(280, t0 + Duration::from_millis(2200));

        // Tool starts without a preceding `LlmResponse` event.
        t.on_tool_start(0, t0 + Duration::from_millis(2200));
        let frozen = t.live_tps(true, true, false).expect("frozen fallback tps");
        assert!(
            (frozen - 50.0).abs() < 0.5,
            "expected ~50 t/s, got {frozen}"
        );

        // Tool runs for 60 seconds and finishes; cycle ends with 100 output tokens.
        t.on_tool_end(0, t0 + Duration::from_millis(62_200));
        t.on_cycle_end(
            Some(Duration::from_millis(62_200)),
            Some(&usage_out(100)),
            t0 + Duration::from_millis(62_200),
        );

        let final_tps = t.last_tps.expect("final tps");
        assert!(
            (final_tps - 50.0).abs() < 0.5,
            "expected ~50 t/s excluding 60s tool, got {final_tps}"
        );
        assert_eq!(t.last_tool_ms, Some(60_000));
    }

    #[test]
    fn parallel_overlapping_tools_track_wall_clock_span_not_sum() {
        let mut t = TurnTpsTracker::default();
        let t0 = Instant::now();

        t.on_cycle_start(t0);
        t.on_llm_request_start(t0);
        t.on_llm_response(Some(&usage_out(40)), t0 + Duration::from_millis(1000));

        // Two overlapping tools: A=[1s..11s], B=[3s..13s] -> wall clock = 12s (NOT 20s).
        t.on_tool_start(0, t0 + Duration::from_millis(1000));
        t.on_tool_start(1, t0 + Duration::from_millis(3000));
        t.on_tool_end(1, t0 + Duration::from_millis(11_000));
        t.on_tool_end(0, t0 + Duration::from_millis(13_000));

        t.on_cycle_end(
            Some(Duration::from_millis(13_000)),
            Some(&usage_out(40)),
            t0 + Duration::from_millis(13_000),
        );

        assert_eq!(t.last_tool_ms, Some(12_000));
        assert_eq!(t.last_llm_ms, Some(1_000));
        let final_tps = t.last_tps.expect("final tps");
        assert!(
            (final_tps - 40.0).abs() < 0.2,
            "expected 40.0 t/s, got {final_tps}"
        );
    }

    #[test]
    fn live_llm_response_updates_usage_context_and_reconciles_turns_without_double_count() {
        let mut session_usage = TokenUsage::default();
        let mut session_cost_usd = None;
        let mut context = Some(anix_proto::trace::ContextWatermark {
            tokens: 0,
            max_tokens: 128_000,
        });
        let mut total_turns = 0;
        let mut cycle_turns_seen = 0;

        let u1 = TokenUsage {
            input_tokens: 4_000,
            output_tokens: 500,
            cached_tokens: Some(1_000),
            cache_write_tokens: Some(200),
            reasoning_tokens: Some(150),
            cost: Some(0.012),
        };
        apply_live_llm_response_stats(
            &mut session_usage,
            &mut session_cost_usd,
            &mut context,
            256_000,
            &mut total_turns,
            &mut cycle_turns_seen,
            Some(&u1),
        );
        assert_eq!(total_turns, 1);
        assert_eq!(cycle_turns_seen, 1);
        assert_eq!(session_usage.input_tokens, 4_000);
        assert_eq!(session_usage.output_tokens, 500);
        assert_eq!(session_usage.cached(), 1_000);
        assert_eq!(session_usage.reasoning(), 150);
        assert!((session_cost_usd.unwrap() - 0.012).abs() < 1e-9);
        assert_eq!(
            context,
            Some(anix_proto::trace::ContextWatermark {
                tokens: 4_500,
                max_tokens: 128_000,
            })
        );

        let u2 = TokenUsage {
            input_tokens: 12_000,
            output_tokens: 800,
            cached_tokens: Some(4_000),
            cache_write_tokens: Some(0),
            reasoning_tokens: Some(250),
            cost: Some(0.025),
        };
        apply_live_llm_response_stats(
            &mut session_usage,
            &mut session_cost_usd,
            &mut context,
            256_000,
            &mut total_turns,
            &mut cycle_turns_seen,
            Some(&u2),
        );
        assert_eq!(total_turns, 2);
        assert_eq!(cycle_turns_seen, 2);
        assert_eq!(session_usage.input_tokens, 16_000);
        assert_eq!(session_usage.output_tokens, 1_300);
        assert_eq!(session_usage.cached(), 5_000);
        assert_eq!(session_usage.reasoning(), 400);
        assert!((session_cost_usd.unwrap() - 0.037).abs() < 1e-9);
        assert_eq!(
            context,
            Some(anix_proto::trace::ContextWatermark {
                tokens: 12_800,
                max_tokens: 128_000,
            })
        );

        // CycleEnd reports 2 turns: must NOT double-count, and resets cycle_turns_seen.
        reconcile_cycle_end_turns(&mut total_turns, &mut cycle_turns_seen, 2);
        assert_eq!(total_turns, 2);
        assert_eq!(cycle_turns_seen, 0);

        // Second cycle where trace omitted LlmResponse (e.g. legacy kernel): CycleEnd adds all 3.
        reconcile_cycle_end_turns(&mut total_turns, &mut cycle_turns_seen, 3);
        assert_eq!(total_turns, 5);
        assert_eq!(cycle_turns_seen, 0);
    }

    #[test]
    fn live_llm_response_zero_or_missing_usage_preserves_context_and_fallback_max() {
        let mut session_usage = TokenUsage::default();
        let mut session_cost_usd = None;
        let mut context = None;
        let mut total_turns = 0;
        let mut cycle_turns_seen = 0;

        // First response with real usage seeds context using fallback_max_tokens.
        let u1 = TokenUsage {
            input_tokens: 9_000,
            output_tokens: 1_000,
            ..TokenUsage::default()
        };
        apply_live_llm_response_stats(
            &mut session_usage,
            &mut session_cost_usd,
            &mut context,
            200_000,
            &mut total_turns,
            &mut cycle_turns_seen,
            Some(&u1),
        );
        assert_eq!(
            context,
            Some(anix_proto::trace::ContextWatermark {
                tokens: 10_000,
                max_tokens: 200_000,
            })
        );

        // Subsequent response with missing or zero usage increments turns but keeps context intact.
        apply_live_llm_response_stats(
            &mut session_usage,
            &mut session_cost_usd,
            &mut context,
            200_000,
            &mut total_turns,
            &mut cycle_turns_seen,
            None,
        );
        apply_live_llm_response_stats(
            &mut session_usage,
            &mut session_cost_usd,
            &mut context,
            200_000,
            &mut total_turns,
            &mut cycle_turns_seen,
            Some(&TokenUsage::default()),
        );
        assert_eq!(total_turns, 3);
        assert_eq!(cycle_turns_seen, 3);
        assert_eq!(session_cost_usd, None);
        assert_eq!(
            context,
            Some(anix_proto::trace::ContextWatermark {
                tokens: 10_000,
                max_tokens: 200_000,
            })
        );
    }

    #[test]
    fn rewind_notice_explains_disk_files_were_not_reverted() {
        let rewound = format_rewind_notice(Some(18), 5, false);
        assert!(rewound.contains("type=\"conversation_rewind\""));
        assert!(rewound.contains("leaf #5"));
        assert!(rewound.contains("leaf #18"));
        assert!(rewound.contains("NOT reverted"));

        let forked = format_rewind_notice(None, 3, true);
        assert!(forked.contains("forked a new conversation branch"));
        assert!(forked.contains("leaf #3"));
    }
}
