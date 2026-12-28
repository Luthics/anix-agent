//! Main Layer 3 Inline TUI workbench (`DynamicInlineTerminal` + `insert_before`),
//! driving persistent `anix` workers via Maildir, `--trace-fd 9`, and UDS `approve-wrap`.

mod commands;
mod elicitation;
mod overlays;
mod render;
mod terminal;
mod util;

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::error::Error;
use std::io;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::layout::Size;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Paragraph, Widget};

use crate::approve::extract_argv0;
use crate::cli::{ApprovalPolicy, Cli};
use crate::config::{
    AgentConfig, AgentState, BangMode, ResolvedEffortProfile, normalize_effort_input,
};
use crate::hostclient::{ClientEvent, ClientLinkState, HostClient, ReconnectClient, WakeCallback};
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
    CachedModel, CostBreakdown, ModelsCacheFile, ModelsFile, evaluate_session_cost, format_money,
    now_unix_secs, query_anix_models, resolve_context_window, resolve_model_price_hint,
    resolve_session_cost,
};
use crate::proto::{
    ClientCommand, DeltaField, ServerEvent, TimelineItem, TimelineItemKind, TimelinePatch,
    WorkerSnapshot,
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
    load_wal_detail_entries, resolve_resumable_leaf,
};
use crate::workbench::{
    ApprovalDecision, NoticeSeverity, QueuedApproval, SessionRuntime, ToolRunState, WorkbenchHost,
    WorkerRuntime,
};
#[cfg(test)]
use crate::workbench::{TurnTpsTracker, apply_live_llm_response_stats, reconcile_cycle_end_turns};
use crate::worker::{
    PlanStep, PlanStepStatus, TrackedSubagent, WorkerHandle, WorkerMessage, WorkerSpec,
};
use crate::worktree::{IsolationExitStatus, WorkerIsolation, finalize_isolation};

use elicitation::{ElicitationFormState, ElicitationKeyOutcome};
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
    BangDone(BangResult),
    ModelsSynced(ModelSyncResult),
    HostWake,
}

/// CLI options retained so [`ReconnectClient`] can lazily auto-start a fresh local
/// `anix-agent daemon` if the daemon exits or upgrades.
#[derive(Clone)]
struct DaemonLaunchOpts {
    cwd: PathBuf,
    config: Option<PathBuf>,
    shell: Option<String>,
    mode: Option<ApprovalPolicy>,
    anix_bin: Option<PathBuf>,
    acp_bin: Option<PathBuf>,
    sandbox: Option<String>,
}

enum ApprovalSubMode {
    Choose,
    DenyReason { buf: String },
    EditCmd { buf: String },
}

fn severity_to_color(severity: NoticeSeverity) -> Color {
    match severity {
        NoticeSeverity::Info => Color::Cyan,
        NoticeSeverity::Success => Color::Green,
        NoticeSeverity::Muted => Color::DarkGray,
        NoticeSeverity::Warning => Color::Yellow,
        NoticeSeverity::Error => Color::Red,
        NoticeSeverity::Accent => Color::Magenta,
    }
}

/// Interactive Inline TUI frontend layered cleanly on top of [`WorkbenchHost`] and
/// [`SessionRuntime`]. Only terminal-specific state (Ratatui streamers, input box, overlays,
/// approval edit cursor, spinner) lives here.
struct Workbench {
    host: WorkbenchHost,
    /// TUI-only incremental Markdown streamers keyed by worker ID.
    text_streamers: BTreeMap<String, MarkdownStreamer>,
    /// TUI-only input cursor mode for the currently displayed front approval.
    approval_submode: ApprovalSubMode,
    /// TUI-only interactive form/URL state for the currently displayed front ACP elicitation.
    elicitation_form: Option<ElicitationFormState>,

    worker_event_tx: mpsc::Sender<WorkerMessage>,
    app_tx: mpsc::Sender<AppEvent>,

    /// Auto-reconnecting thin client attached to the authoritative `anix-agent daemon` socket.
    reconnect_client: ReconnectClient,
    /// CLI options used to lazily auto-spawn a local daemon in default mode (when `allow_auto_spawn`).
    daemon_opts: DaemonLaunchOpts,
    /// Authoritative remote timeline items indexed by `TimelineItem.id` (drives incremental patch rendering).
    remote_items: HashMap<String, TimelineItem>,
    /// Timeline item IDs already committed to terminal scrollback (prevents duplicate prints on reconnect).
    printed_items: HashSet<String>,
    /// Prompts submitted by this TUI in attached mode, used to suppress printing our own
    /// echoed `TimelineItem::UserMessage` while still printing prompts sent from WebUI/other TUIs.
    local_submitted_prompts: VecDeque<(String, String)>,

    /// Last persisted session `(id, title)` cleared via `/clear` or `/new`, shown at the top as `/resume <id>`.
    last_cleared_session: Option<(String, String)>,
    expand_details: bool,

    input: InputBox,
    host_supports_drafts: bool,
    draft_rev: u64,
    draft_synced_text: String,
    draft_last_observed_text: String,
    draft_last_edit_at: Option<Instant>,
    local_drafts: HashMap<String, String>,
    history_entries: Vec<HistoryEntry>,
    stashed_prompt: Option<String>,
    last_esc_at: Option<Instant>,
    reader_paused: Arc<AtomicBool>,
    custom_commands: Vec<CustomSlashEntry>,
    hint_line: Option<String>,
    running_bang_cmd: Option<String>,
    pending_bang_context: Vec<String>,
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

/// Boot and run the interactive `anix-agent` Inline TUI workbench.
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
    let (agent_config_path, mut agent_config, config_warn) = AgentConfig::load_or_init();
    if let Some(mt) = cli.max_turns {
        agent_config.max_turns = Some(mt);
    }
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
        match store.find_session_for_acp(query, cli.acp.as_deref()) {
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
                if cli.resume.is_some() && query != "latest" {
                    return Err(io::Error::new(
                        io::ErrorKind::NotFound,
                        format!(
                            "no session matching `{query}` found (checked session ID, acp_session_id, and external_session_id; run `/resume` to list sessions)"
                        ),
                    )
                    .into());
                }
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
    let (worker_tx, _worker_rx) = mpsc::channel::<WorkerMessage>();

    let daemon_opts = DaemonLaunchOpts {
        cwd: cwd.clone(),
        config: cli.config.clone(),
        shell: cli.shell.clone(),
        mode: cli.mode,
        anix_bin: cli.anix_bin.clone(),
        acp_bin: cli.acp_bin.clone(),
        sandbox: cli.sandbox.clone(),
    };
    let wake_tx = app_tx.clone();
    let wake_cb: WakeCallback = Arc::new(move || {
        let _ = wake_tx.send(AppEvent::HostWake);
    });

    // Resolve host daemon attachment BEFORE entering raw terminal mode.
    // TUI is strictly a thin client: `--attach <path>` connects without auto-spawn; default mode
    // connects to or auto-spawns the local `anix-agent daemon`.
    let reconnect_client: ReconnectClient = if let Some(ref raw_path) = cli.attach {
        let path = if raw_path.as_os_str().is_empty() {
            HostClient::default_socket_path()
        } else {
            raw_path.clone()
        };
        let client = HostClient::connect_with_wake(&path, Some(Arc::clone(&wake_cb)))
            .map_err(|err| format!("failed to attach to host socket {}: {err}", path.display()))?;
        ReconnectClient::from_connected(client, false, Some(wake_cb))
    } else {
        let default_sock = HostClient::default_socket_path();
        let client =
            match HostClient::try_connect_with_wake(&default_sock, Some(Arc::clone(&wake_cb))) {
                Some(client) => client,
                None => spawn_detached_host_daemon(
                    &daemon_opts,
                    &default_sock,
                    Some(Arc::clone(&wake_cb)),
                )
                .map_err(|err| {
                    format!(
                        "failed to connect or auto-start host daemon at {}: {err}",
                        default_sock.display()
                    )
                })?,
            };
        ReconnectClient::from_connected(client, true, Some(wake_cb))
    };

    // Thin-client TUI relies on the host daemon's `ApprovalServer` (no local UDS socket needed).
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
    let acp_replay_pending = is_resumed && meta.acp_profile.is_some();
    let initial_session = SessionRuntime::new(
        session_dir,
        meta,
        is_resumed,
        draft_model,
        draft_provider,
        draft_max_tokens,
        policy,
        always_allowed,
        acp_replay_pending,
    );
    let host = WorkbenchHost::new(
        store,
        anix_bin,
        acp_bin,
        cli.config,
        cli.shell,
        cli.sandbox,
        None,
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
        initial_session,
    );
    let mut app = Workbench {
        host,
        text_streamers: BTreeMap::new(),
        approval_submode: ApprovalSubMode::Choose,
        elicitation_form: None,
        worker_event_tx: worker_tx,
        app_tx,
        reconnect_client,
        daemon_opts,
        remote_items: HashMap::new(),
        printed_items: HashSet::new(),
        local_submitted_prompts: VecDeque::new(),
        last_cleared_session: None,
        expand_details,
        input,
        host_supports_drafts: false,
        draft_rev: 0,
        draft_synced_text: String::new(),
        draft_last_observed_text: String::new(),
        draft_last_edit_at: None,
        local_drafts: HashMap::new(),
        history_entries,
        stashed_prompt: None,
        last_esc_at: None,
        reader_paused,
        custom_commands,
        hint_line: None,
        running_bang_cmd: None,
        pending_bang_context: Vec::new(),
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
    app.poll_host_client(&mut terminal)?;
    if is_resumed {
        if app.session().meta.acp_profile.is_none() {
            app.replay_active_wal(&mut terminal)?;
        }
        app.spawn_main_worker(&mut terminal)?;
    } else if app.session().meta.acp_profile.is_some() {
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
            AppEvent::BangDone(res) => {
                app.handle_bang_done(&mut terminal, res)?;
            }
            AppEvent::ModelsSynced(res) => {
                app.handle_models_synced(res);
            }
            AppEvent::HostWake => {
                app.poll_host_client(&mut terminal)?;
            }
        }
        // Drain any immediately queued events before redrawing to keep streaming ultra-smooth.
        while !app.should_quit {
            match app_rx.try_recv() {
                Ok(AppEvent::Key(k)) => app.handle_key(&mut terminal, k)?,
                Ok(AppEvent::Paste(raw)) => app.handle_paste(&mut terminal, raw),
                Ok(AppEvent::Resize) => terminal.on_resize(),
                Ok(AppEvent::Tick) => app.on_tick(&mut terminal)?,
                Ok(AppEvent::BangDone(r)) => app.handle_bang_done(&mut terminal, r)?,
                Ok(AppEvent::ModelsSynced(r)) => app.handle_models_synced(r),
                Ok(AppEvent::HostWake) => app.poll_host_client(&mut terminal)?,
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
    app.sync_draft_now();
    app.shutdown_all_workers();
    let _ = reader_handle.join();
    let _ = terminal.finish();
    Ok(())
}

impl Workbench {
    pub(super) fn session(&self) -> &SessionRuntime {
        self.host.active_session()
    }

    pub(super) fn session_mut(&mut self) -> &mut SessionRuntime {
        self.host.active_session_mut()
    }

    pub(super) fn streamer(&self, worker_id: &str) -> Option<&MarkdownStreamer> {
        self.text_streamers.get(worker_id)
    }

    pub(super) fn streamer_mut(&mut self, worker_id: &str) -> &mut MarkdownStreamer {
        self.text_streamers.entry(worker_id.to_owned()).or_default()
    }

    pub(super) fn reset_streamer(&mut self, worker_id: &str) {
        if let Some(s) = self.text_streamers.get_mut(worker_id) {
            s.reset();
        }
    }

    pub(super) fn clear_streamers(&mut self) {
        self.text_streamers.clear();
    }

    pub(super) fn active_approval(&self) -> Option<&QueuedApproval> {
        self.session().approvals.front()
    }

    pub(super) fn has_active_approval(&self) -> bool {
        !self.session().approvals.is_empty()
    }

    pub(super) fn has_active_elicitation(&self) -> bool {
        !self.session().elicitations.is_empty()
    }

    pub(super) fn sync_elicitation_form(&mut self) {
        let front = self.session().elicitations.front().map(|e| e.summary());
        match front {
            Some(summary) => {
                if self
                    .elicitation_form
                    .as_ref()
                    .is_none_or(|f| f.elicitation_id != summary.elicitation_id)
                {
                    self.elicitation_form = Some(ElicitationFormState::from_summary(&summary));
                }
            }
            None => {
                self.elicitation_form = None;
            }
        }
    }

    pub(super) fn resolve_front_elicitation(
        &mut self,
        terminal: &mut UiTerminal,
        decision: workbench_proto::ElicitationDecision,
    ) -> io::Result<()> {
        let Some(front) = self.session().elicitations.front() else {
            self.elicitation_form = None;
            return Ok(());
        };
        let elicitation_id = front.elicitation_id.clone();
        let session_id = self.session().meta.id.clone();
        let is_remote = front.remote;

        let summary_label = match &decision {
            workbench_proto::ElicitationDecision::Accept { content } => {
                if content.is_empty() {
                    "accepted".to_owned()
                } else {
                    let pairs: Vec<String> =
                        content.iter().map(|(k, v)| format!("{k}={v}")).collect();
                    format!("answered ({})", truncate_single_line(&pairs.join(", "), 64))
                }
            }
            workbench_proto::ElicitationDecision::Decline => "declined".to_owned(),
            workbench_proto::ElicitationDecision::Cancel => "cancelled".to_owned(),
        };

        if is_remote {
            self.session_mut()
                .elicitations
                .dismiss_remote(&elicitation_id);
            if let Err(err) = self.send_host_command(&ClientCommand::ResolveElicitation {
                session_id,
                elicitation_id: elicitation_id.clone(),
                decision,
            }) {
                self.push_notice(
                    terminal,
                    Color::Red,
                    format!("failed sending elicitation answer to host: {err}"),
                )?;
            }
        } else {
            self.session_mut()
                .elicitations
                .resolve_by_id(&elicitation_id, decision);
        }
        self.sync_elicitation_form();
        self.push_notice(
            terminal,
            Color::DarkGray,
            format!("◈ question {elicitation_id}: {summary_label}"),
        )
    }

    pub(super) fn live_host_client(&self) -> Option<HostClient> {
        self.reconnect_client.raw_client()
    }

    pub(super) fn send_host_command(&self, cmd: &ClientCommand) -> io::Result<()> {
        let Some(client) = self.live_host_client() else {
            return Err(io::Error::new(
                io::ErrorKind::NotConnected,
                "not connected to host daemon (reconnecting…)",
            ));
        };
        client.send(cmd)
    }

    fn normalized_input_draft(&self) -> String {
        let raw = self.input.text();
        if raw.trim().is_empty() {
            String::new()
        } else {
            raw.to_owned()
        }
    }

    pub(super) fn sync_draft_now(&mut self) {
        let current = self.normalized_input_draft();
        let sid = self.session().meta.id.clone();
        self.draft_last_observed_text = current.clone();
        self.draft_last_edit_at = None;
        if current.is_empty() {
            self.local_drafts.remove(&sid);
        } else {
            self.local_drafts.insert(sid.clone(), current.clone());
        }
        if current == self.draft_synced_text {
            return;
        }
        self.draft_synced_text = current.clone();
        if self.host_supports_drafts {
            let _ = self.send_host_command(&ClientCommand::SetDraft {
                session_id: sid,
                text: current,
                client_id: Some(format!("tui_{}", std::process::id())),
            });
        }
    }

    pub(super) fn tick_draft_sync(&mut self) {
        let current = self.normalized_input_draft();
        if current != self.draft_last_observed_text {
            self.draft_last_observed_text = current;
            self.draft_last_edit_at = Some(Instant::now());
            return;
        }
        if let Some(edited_at) = self.draft_last_edit_at
            && edited_at.elapsed() >= Duration::from_millis(350)
        {
            self.sync_draft_now();
        }
    }

    pub(super) fn reset_draft_for_active_session(&mut self) {
        let sid = self.session().meta.id.clone();
        let restored = if self.host_supports_drafts {
            String::new()
        } else {
            self.local_drafts.get(&sid).cloned().unwrap_or_default()
        };
        self.input.set_text(restored.clone());
        self.draft_rev = 0;
        self.draft_synced_text = restored.clone();
        self.draft_last_observed_text = restored;
        self.draft_last_edit_at = None;
    }

    pub(super) fn mark_draft_cleared_on_send(&mut self) {
        let sid = self.session().meta.id.clone();
        self.local_drafts.remove(&sid);
        self.draft_synced_text.clear();
        self.draft_last_observed_text.clear();
        self.draft_last_edit_at = None;
    }

    fn reconcile_incoming_draft(&mut self, incoming_text: String, incoming_rev: u64) {
        if incoming_rev <= self.draft_rev {
            return;
        }
        let local = self.normalized_input_draft();
        let local_dirty = local != self.draft_synced_text || self.draft_last_edit_at.is_some();
        self.draft_rev = incoming_rev;
        if incoming_text == local {
            self.draft_synced_text = incoming_text;
            self.draft_last_observed_text = local;
            self.draft_last_edit_at = None;
            return;
        }
        if !local_dirty {
            self.input.set_text(incoming_text.clone());
            self.draft_synced_text = incoming_text.clone();
            self.draft_last_observed_text = incoming_text;
            self.draft_last_edit_at = None;
        }
    }

    pub(super) fn reconnect_host_now(&mut self, terminal: &mut UiTerminal) -> io::Result<()> {
        self.reconnect_client.trigger_reconnect_now();
        self.push_notice(
            terminal,
            Color::Cyan,
            format!(
                "◈ reconnecting to host daemon at {}…",
                self.reconnect_client.socket_path().display()
            ),
        )?;
        self.poll_host_client(terminal)
    }

    pub(super) fn poll_host_client(&mut self, terminal: &mut UiTerminal) -> io::Result<()> {
        let opts = self.daemon_opts.clone();
        let events = self
            .reconnect_client
            .poll(|sock, wake| spawn_detached_host_daemon(&opts, sock, wake));
        for ev in events {
            match ev {
                ClientEvent::Connected {
                    info,
                    reconnected,
                    pid_changed,
                } => {
                    self.host_supports_drafts = info.has_capability("session_draft");
                    let msg = if reconnected {
                        if pid_changed {
                            format!(
                                "◈ reconnected to restarted host daemon (pid={}@{})",
                                info.pid, info.hostname
                            )
                        } else {
                            format!(
                                "◈ reconnected to host daemon (pid={}@{})",
                                info.pid, info.hostname
                            )
                        }
                    } else {
                        format!(
                            "◈ attached to host daemon (pid={}@{})",
                            info.pid, info.hostname
                        )
                    };
                    self.push_notice(
                        terminal,
                        if reconnected {
                            Color::Green
                        } else {
                            Color::DarkGray
                        },
                        msg,
                    )?;
                    if info.is_outdated() {
                        self.push_notice(
                            terminal,
                            Color::Yellow,
                            format!(
                                "⚠ host daemon protocol v{} is older than this TUI (v{}); run `anix-agent daemon restart` when convenient",
                                info.protocol_version,
                                workbench_proto::PROTOCOL_VERSION,
                            ),
                        )?;
                    }
                    if self.session().persisted {
                        let sid = self.session().meta.id.clone();
                        // Always request an authoritative snapshot on reconnect (`use_since_seq = false`)
                        // because `handle_host_disconnected` cleared local pending approvals,
                        // elicitations, and worker busy state; empty incremental replay would
                        // leave pending interactive cards hidden.
                        let _ = self.reconnect_client.send_subscribe(sid, false, Some(30));
                        // Re-bind remote worker handles to the new live socket connection.
                        if reconnected && let Some(client) = self.live_host_client() {
                            let specs: Vec<(String, WorkerSpec)> = self
                                .session()
                                .workers
                                .iter()
                                .map(|(wid, st)| (wid.clone(), st.handle.spec.clone()))
                                .collect();
                            for (wid, spec) in specs {
                                if let Ok(handle) = WorkerHandle::attach_existing(
                                    spec,
                                    self.worker_event_tx.clone(),
                                    client.clone(),
                                ) && let Some(st) = self.session_mut().workers.get_mut(&wid)
                                {
                                    st.handle = handle;
                                }
                            }
                        }
                    }
                }
                ClientEvent::Disconnected => {
                    self.handle_host_disconnected(terminal)?;
                }
                ClientEvent::Server { event, .. } => {
                    self.handle_server_event(terminal, event)?;
                }
            }
        }
        Ok(())
    }

    pub(super) fn set_session_policy(&mut self, policy: ApprovalPolicy) {
        self.set_session_policy_with_mode(policy, None);
    }

    pub(super) fn set_session_policy_with_mode(
        &mut self,
        policy: ApprovalPolicy,
        mode: Option<String>,
    ) {
        let effective_policy = mode
            .as_deref()
            .map(workbench_proto::policy_for_acp_mode)
            .unwrap_or(policy);
        {
            let sess = self.session_mut();
            sess.approvals.policy = effective_policy;
            sess.meta.approval_policy = effective_policy;
            if sess.meta.acp_profile.is_some() {
                sess.meta.acp_mode = mode.clone();
                if let Some(ref mut mode_spec) = sess.capabilities.mode {
                    mode_spec.current = mode.clone();
                }
            }
        }
        if let Some(client) = self.live_host_client()
            && self.session().persisted
        {
            let _ = client.send(&ClientCommand::SetPolicy {
                session_id: self.session().meta.id.clone(),
                policy: effective_policy,
                mode,
            });
        } else {
            self.persist_meta_if_materialized();
        }
    }

    pub(super) fn spawn_or_attach_worker(&mut self, spec: WorkerSpec) -> io::Result<WorkerHandle> {
        let Some(client) = self.live_host_client() else {
            return Err(io::Error::new(
                io::ErrorKind::NotConnected,
                "not connected to host daemon (reconnecting…)",
            ));
        };
        WorkerHandle::attach(spec, self.worker_event_tx.clone(), client)
    }

    fn handle_host_disconnected(&mut self, terminal: &mut UiTerminal) -> io::Result<()> {
        // Flush any partial streamed markdown cleanly before entering reconnecting state;
        // preserve scrollback, input draft, and session metadata. Never spawn local workers!
        let width = self.term_width(terminal);
        let focused = self.session().focused_worker.clone();
        let (tail_lines, _) = self.streamer_mut(&focused).finish(width);
        if !tail_lines.is_empty() {
            let _ = self.push_lines(terminal, tail_lines);
        }
        self.clear_streamers();
        self.local_submitted_prompts.clear();
        self.session_mut().approvals.clear_remote();
        self.session_mut().elicitations.clear_remote();
        self.elicitation_form = None;
        if !self.has_active_approval() {
            self.approval_submode = ApprovalSubMode::Choose;
        }
        for st in self.session_mut().workers.values_mut() {
            st.handle.alive = false;
            st.handle.busy = false;
            st.busy_since = None;
            st.interrupt_sent_at = None;
            st.active_tools.clear();
            st.receiving_reasoning = false;
        }
        self.push_notice(
            terminal,
            Color::Yellow,
            "⚠ disconnected from host daemon — reconnecting… (scrollback & draft preserved; run `/reconnect` to retry immediately)",
        )
    }

    fn sync_remote_workers(
        &mut self,
        terminal: &mut UiTerminal,
        workers: &[WorkerSnapshot],
    ) -> io::Result<()> {
        let Some(client) = self.live_host_client() else {
            return Ok(());
        };
        let mut newly_attached: Vec<String> = Vec::new();
        for ws in workers {
            if !self.session().workers.contains_key(&ws.worker_id) {
                let (agent_path, wal_path, inbox_dir, active_leaf, model, provider, effort) = {
                    let sess = self.session();
                    let (wal, inbox) = if ws.worker_id == "main" {
                        (sess.meta.active_wal.clone(), sess.main_inbox_dir())
                    } else {
                        let wdir = sess.session_dir.join("workers").join(&ws.worker_id);
                        (wdir.join("worker.wal.jsonl"), wdir.join("inbox"))
                    };
                    (
                        sess.meta.agent_path.clone(),
                        wal,
                        inbox,
                        ws.current_leaf.or(sess.meta.active_leaf),
                        (!ws.model.is_empty())
                            .then(|| ws.model.clone())
                            .or_else(|| sess.meta.model.clone()),
                        (!ws.provider.is_empty())
                            .then(|| ws.provider.clone())
                            .or_else(|| sess.meta.provider.clone()),
                        sess.meta.reasoning_effort.clone(),
                    )
                };
                let spec = self.build_worker_spec(
                    ws.worker_id.clone(),
                    agent_path,
                    wal_path,
                    inbox_dir,
                    active_leaf,
                    model,
                    provider,
                    effort,
                    None,
                    0,
                );
                if let Ok(handle) = WorkerHandle::attach_existing(
                    spec,
                    self.worker_event_tx.clone(),
                    client.clone(),
                ) {
                    self.session_mut()
                        .workers
                        .insert(ws.worker_id.clone(), WorkerRuntime::new(handle));
                    if ws.worker_id != "main" {
                        newly_attached.push(ws.worker_id.clone());
                    }
                }
            }
            if let Some(st) = self.session_mut().workers.get_mut(&ws.worker_id) {
                st.handle.alive = ws.alive;
                st.handle.busy = ws.busy;
                st.compacting = ws.compacting;
                st.receiving_reasoning = ws.receiving_reasoning;
                if !ws.model.is_empty() {
                    st.handle.current_model = ws.model.clone();
                }
                if !ws.provider.is_empty() {
                    st.handle.current_provider = ws.provider.clone();
                }
                if ws.current_leaf.is_some() {
                    st.handle.current_leaf = ws.current_leaf;
                }
                if ws.context.is_some() {
                    st.handle.context = ws.context;
                }
                st.handle.session_usage = ws.session_usage;
                if ws.session_cost_usd.is_some() {
                    st.handle.session_cost_usd = ws.session_cost_usd;
                }
                if ws.live_tps.is_some() {
                    st.tps.last_tps = ws.live_tps;
                }
                if ws.last_ttft_ms.is_some() {
                    st.tps.last_ttft_ms = ws.last_ttft_ms;
                }
                if ws.last_exit_code.is_some() {
                    st.last_exit_code = ws.last_exit_code;
                }
                st.total_turns = st.total_turns.max(ws.total_turns);
                st.total_tools = st.total_tools.max(ws.total_tools);
                st.plan_steps = ws.plan_steps.clone();
                if ws.active_tools.is_empty() {
                    st.active_tools.clear();
                } else {
                    let now = Instant::now();
                    let prev_starts: HashMap<String, Instant> = st
                        .active_tools
                        .iter()
                        .map(|t| (t.id.clone(), t.started_at))
                        .collect();
                    st.active_tools = ws
                        .active_tools
                        .iter()
                        .map(|t| ToolRunState {
                            id: t.id.clone(),
                            name: t.name.clone(),
                            cmd: t.cmd.clone(),
                            output: None,
                            exit_code: None,
                            turn_id: None,
                            started_at: prev_starts.get(&t.id).copied().unwrap_or_else(|| {
                                now.checked_sub(Duration::from_millis(t.elapsed_ms))
                                    .unwrap_or(now)
                            }),
                            duration: None,
                            backgrounded: t.backgrounded,
                            cancellable: t.cancellable,
                            terminal_id: t.terminal_id.clone(),
                        })
                        .collect();
                }
                st.queued_prompts = ws
                    .queued_prompts
                    .iter()
                    .map(|q| crate::workbench::QueuedPrompt {
                        id: q.id.clone(),
                        origin: q.origin.clone(),
                        preview: q.text.clone(),
                        display: q.text.clone(),
                        media: Vec::new(),
                        custom_notice: None,
                    })
                    .collect();
                if ws.busy && st.busy_since.is_none() {
                    st.busy_since = Some(Instant::now());
                } else if !ws.busy {
                    st.busy_since = None;
                    st.interrupt_sent_at = None;
                }
            }
        }
        for wid in newly_attached {
            self.push_notice(
                terminal,
                Color::Cyan,
                format!("⚡ [synced] attached to worker `{wid}`"),
            )?;
        }
        // Remove any non-`main` remote workers that were stopped on the host by another client.
        if !workers.is_empty() {
            let live_ids: HashSet<&str> = workers.iter().map(|w| w.worker_id.as_str()).collect();
            let removed: Vec<String> = self
                .session()
                .workers
                .iter()
                .filter(|(wid, st)| {
                    wid.as_str() != "main"
                        && st.handle.is_remote()
                        && !live_ids.contains(wid.as_str())
                })
                .map(|(wid, _)| wid.clone())
                .collect();
            for wid in removed {
                if let Some(mut old) = self.session_mut().workers.remove(&wid) {
                    old.handle.stop(crate::platform::StopSignal::Terminate);
                }
                self.text_streamers.remove(&wid);
            }
        }
        Ok(())
    }

    fn handle_server_event(
        &mut self,
        terminal: &mut UiTerminal,
        event: ServerEvent,
    ) -> io::Result<()> {
        match event {
            ServerEvent::Snapshot { snapshot } => {
                let active_sid = self.session().meta.id.clone();
                if snapshot.session_id != active_sid {
                    return Ok(());
                }
                let incoming_draft_text = snapshot.draft_text.clone();
                let incoming_draft_rev = snapshot.draft_rev;
                let prev_front_id = self.active_approval().map(|a| a.approval_id.clone());
                {
                    let sess = self.session_mut();
                    sess.approvals.policy = snapshot.policy;
                    sess.meta.approval_policy = snapshot.policy;
                    sess.capabilities = snapshot.capabilities;
                    sess.acp_replay_pending = snapshot.acp_replay_pending;
                    sess.draft_text = incoming_draft_text.clone();
                    sess.draft_rev = incoming_draft_rev;
                    if !snapshot.title.is_empty() {
                        sess.meta.title = snapshot.title;
                    }
                    if !snapshot.focused_worker.is_empty() {
                        sess.focused_worker = snapshot.focused_worker;
                    }
                    if !snapshot.draft_model.is_empty() {
                        sess.draft_model = snapshot.draft_model;
                    }
                    if !snapshot.draft_provider.is_empty() {
                        sess.draft_provider = snapshot.draft_provider;
                    }
                    if snapshot.draft_effort.is_some() {
                        sess.meta.reasoning_effort = snapshot.draft_effort;
                    }
                    sess.approvals.clear_remote();
                    for apr in snapshot.pending_approvals {
                        sess.approvals.enqueue_remote(apr);
                    }
                    sess.elicitations.clear_remote();
                    for elc in snapshot.pending_elicitations {
                        sess.elicitations.enqueue_remote(elc);
                    }
                }
                self.sync_elicitation_form();
                // Record snapshot items in `remote_items` and mark historical completed items as
                // already known so reconnects never re-dump scrollback.
                self.remote_items.clear();
                for item in snapshot.timeline.items {
                    let is_completed = match &item.kind {
                        TimelineItemKind::AssistantMessage { streaming, .. }
                        | TimelineItemKind::Reasoning { streaming, .. } => !streaming,
                        TimelineItemKind::ToolCall { running, .. } => !running,
                        _ => true,
                    };
                    if is_completed {
                        self.printed_items.insert(item.id.clone());
                    }
                    self.remote_items.insert(item.id.clone(), item);
                }
                let new_front_id = self.active_approval().map(|a| a.approval_id.clone());
                if new_front_id != prev_front_id {
                    self.approval_submode = ApprovalSubMode::Choose;
                }
                self.sync_remote_workers(terminal, &snapshot.workers)?;
                self.reconcile_incoming_draft(incoming_draft_text, incoming_draft_rev);
            }
            ServerEvent::DraftUpdated {
                session_id,
                text,
                rev,
                source_client_id,
            } => {
                if session_id != self.session().meta.id {
                    return Ok(());
                }
                {
                    let sess = self.session_mut();
                    if rev >= sess.draft_rev {
                        sess.draft_text = text.clone();
                        sess.draft_rev = rev;
                    }
                }
                let is_self_non_empty = !text.is_empty()
                    && source_client_id
                        .as_deref()
                        .is_some_and(|cid| cid == format!("tui_{}", std::process::id()));
                if !is_self_non_empty {
                    self.reconcile_incoming_draft(text, rev);
                }
            }
            ServerEvent::WorkersUpdated {
                session_id,
                focused_worker,
                policy,
                capabilities,
                acp_replay_pending,
                workers,
            } => {
                if session_id != self.session().meta.id {
                    return Ok(());
                }
                {
                    let sess = self.session_mut();
                    sess.approvals.policy = policy;
                    sess.meta.approval_policy = policy;
                    sess.capabilities = capabilities;
                    sess.acp_replay_pending = acp_replay_pending;
                    if !focused_worker.is_empty() {
                        sess.focused_worker = focused_worker;
                    }
                }
                self.sync_remote_workers(terminal, &workers)?;
            }
            ServerEvent::TimelinePatches {
                session_id,
                patches,
            } => {
                if session_id != self.session().meta.id {
                    return Ok(());
                }
                for patch in patches {
                    self.apply_timeline_patch(terminal, patch)?;
                }
            }
            ServerEvent::ApprovalRequested {
                session_id,
                approval,
                ..
            } => {
                if session_id != self.session().meta.id {
                    return Ok(());
                }
                let became_front = self
                    .session_mut()
                    .approvals
                    .enqueue_remote(approval.clone());
                if became_front {
                    self.approval_submode = ApprovalSubMode::Choose;
                    if self.host.agent_config.notify_after_secs > 0 {
                        let cmd_preview = truncate_single_line(&approval.cmd, 48);
                        terminal
                            .notify_user(&format!("anix-agent: approval required — {cmd_preview}"));
                    }
                }
            }
            ServerEvent::ApprovalResolved {
                session_id,
                approval_id,
                ..
            } => {
                if session_id != self.session().meta.id {
                    return Ok(());
                }
                if self.session_mut().approvals.dismiss_remote(&approval_id) {
                    self.approval_submode = ApprovalSubMode::Choose;
                    self.push_notice(
                        terminal,
                        Color::DarkGray,
                        format!("◈ approval {approval_id} resolved by another client"),
                    )?;
                }
            }
            ServerEvent::ElicitationRequested {
                session_id,
                elicitation,
                ..
            } => {
                if session_id != self.session().meta.id {
                    return Ok(());
                }
                let became_front = self
                    .session_mut()
                    .elicitations
                    .enqueue_remote(elicitation.clone());
                self.sync_elicitation_form();
                if became_front && self.host.agent_config.notify_after_secs > 0 {
                    let preview = truncate_single_line(&elicitation.message, 48);
                    terminal.notify_user(&format!("anix-agent: agent question — {preview}"));
                }
            }
            ServerEvent::ElicitationResolved {
                session_id,
                elicitation_id,
                ..
            } => {
                if session_id != self.session().meta.id {
                    return Ok(());
                }
                if self
                    .session_mut()
                    .elicitations
                    .dismiss_remote(&elicitation_id)
                {
                    self.sync_elicitation_form();
                    self.push_notice(
                        terminal,
                        Color::DarkGray,
                        format!("◈ question {elicitation_id} resolved by another client"),
                    )?;
                }
            }
            ServerEvent::Error {
                session_id,
                message,
            } => {
                if session_id
                    .as_deref()
                    .is_none_or(|sid| sid == self.session().meta.id)
                {
                    let focused = self.session().focused_worker.clone();
                    if let Some(st) = self.session_mut().workers.get_mut(&focused)
                        && st.handle.busy
                    {
                        st.handle.busy = false;
                        st.busy_since = None;
                        st.interrupt_sent_at = None;
                        st.receiving_reasoning = false;
                        st.queued_prompts.clear();
                        self.reset_streamer(&focused);
                    }
                    self.push_notice(terminal, Color::Red, format!("host error: {message}"))?;
                }
            }
            ServerEvent::SessionsChanged => {
                if let Overlay::Sessions(ref mut picker) = self.overlay {
                    picker.all_items = self.host.store.list_all_sessions();
                    picker.clamp_selection();
                }
            }
            ServerEvent::HostChanged => {
                self.host.models_cache = ModelsCacheFile::load_default();
                let _ = self.reload_catalog_offline();
            }
        }
        Ok(())
    }

    fn apply_timeline_patch(
        &mut self,
        terminal: &mut UiTerminal,
        patch: TimelinePatch,
    ) -> io::Result<()> {
        let width = self.term_width(terminal);
        let focused = self.session().focused_worker.clone();
        match patch {
            TimelinePatch::Reset { items, .. } => {
                let was_acp_replay = self.session().meta.acp_profile.is_some()
                    && !items.is_empty()
                    && self.remote_items.is_empty();
                self.remote_items.clear();
                self.printed_items.clear();
                if was_acp_replay {
                    let messages: Vec<(String, String)> = items
                        .iter()
                        .filter_map(|it| match &it.kind {
                            TimelineItemKind::UserMessage { text, .. } => {
                                Some(("user".to_owned(), text.clone()))
                            }
                            TimelineItemKind::AssistantMessage { text, .. } => {
                                Some(("assistant".to_owned(), text.clone()))
                            }
                            _ => None,
                        })
                        .collect();
                    if !messages.is_empty() {
                        let keep = self.host.agent_config.replay_turns.saturating_mul(2).max(2);
                        let total_user_turns = messages.iter().filter(|(r, _)| r == "user").count();
                        let slice = if messages.len() > keep {
                            &messages[messages.len() - keep..]
                        } else {
                            &messages[..]
                        };
                        let user_turns = slice.iter().filter(|(r, _)| r == "user").count();
                        let header = if slice.len() < messages.len()
                            && total_user_turns > user_turns
                        {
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
                for item in items {
                    self.printed_items.insert(item.id.clone());
                    self.remote_items.insert(item.id.clone(), item);
                }
            }
            TimelinePatch::Append { item } => {
                let item_id = item.id.clone();
                self.remote_items.insert(item_id.clone(), item.clone());
                match item.kind {
                    TimelineItemKind::UserMessage {
                        worker_id,
                        text,
                        origin,
                        steering,
                        media,
                        ..
                    } => {
                        if let Some(pos) = self
                            .local_submitted_prompts
                            .iter()
                            .position(|(w, t)| w == &worker_id && t == &text)
                        {
                            self.local_submitted_prompts.remove(pos);
                            self.printed_items.insert(item_id);
                            return Ok(());
                        }
                        if !self.printed_items.insert(item_id) {
                            return Ok(());
                        }
                        self.commit_ready_stream(terminal)?;
                        let (prefix, prefix_color) = tui_prompt_prefix(origin.as_ref(), &worker_id);
                        let shown_text = if !media.is_empty() && !text.contains('[') {
                            format!("[{} image(s)] {text}", media.len())
                        } else {
                            text.clone()
                        };
                        let mut lines = wrap_prefixed_lines(
                            &shown_text,
                            &prefix,
                            Style::default()
                                .fg(prefix_color)
                                .add_modifier(Modifier::BOLD),
                            Style::default().fg(Color::White),
                            width,
                        );
                        lines.push(Line::default());
                        self.push_lines(terminal, lines)?;
                        let sess = self.session_mut();
                        if let Some(st) = sess.workers.get_mut(&worker_id) {
                            st.awaiting_user_cycle = true;
                            st.handle.busy = true;
                            if st.busy_since.is_none() {
                                st.busy_since = Some(Instant::now());
                            }
                        }
                        sess.timeline.push_user_message_with_origin(
                            &worker_id, text, origin, steering, media,
                        );
                    }
                    TimelineItemKind::Reasoning {
                        worker_id,
                        text,
                        streaming,
                        ..
                    } => {
                        if streaming {
                            if let Some(st) = self.session_mut().workers.get_mut(&worker_id) {
                                st.receiving_reasoning = true;
                                st.streaming_reasoning.push_str(&text);
                            }
                        } else if !text.is_empty()
                            && worker_id == focused
                            && self.printed_items.insert(item_id)
                        {
                            let lines = self.format_reasoning_lines(&text, width);
                            self.push_lines(terminal, lines)?;
                        }
                    }
                    TimelineItemKind::AssistantMessage {
                        worker_id,
                        text,
                        streaming,
                        ..
                    } => {
                        if streaming {
                            if let Some(st) = self.session_mut().workers.get_mut(&worker_id) {
                                st.receiving_reasoning = false;
                            }
                            if !text.is_empty() {
                                self.streamer_mut(&worker_id).push_delta(&text);
                            }
                        } else if !text.is_empty()
                            && worker_id == focused
                            && self.printed_items.insert(item_id)
                        {
                            let mut lines = render_markdown(&text, width);
                            lines.push(Line::default());
                            self.push_lines(terminal, lines)?;
                        }
                    }
                    TimelineItemKind::ToolCall {
                        tool_call_id,
                        worker_id,
                        name,
                        cmd,
                        output,
                        exit_code,
                        turn_id,
                        duration_ms,
                        running,
                        ..
                    } => {
                        if running {
                            if let Some(st) = self.session_mut().workers.get_mut(&worker_id) {
                                if !st.active_tools.iter().any(|t| t.id == tool_call_id) {
                                    st.active_tools.push(ToolRunState {
                                        id: tool_call_id,
                                        name,
                                        cmd,
                                        output,
                                        exit_code,
                                        turn_id,
                                        started_at: Instant::now(),
                                        duration: None,
                                        backgrounded: false,
                                        cancellable: false,
                                        terminal_id: None,
                                    });
                                }
                            }
                        } else if worker_id == focused && self.printed_items.insert(item_id) {
                            self.commit_ready_stream(terminal)?;
                            let lines = self.format_tool_card_lines(
                                &name,
                                &cmd,
                                exit_code.unwrap_or(0),
                                duration_ms.map(Duration::from_millis),
                                output.as_deref(),
                                width,
                            );
                            self.push_lines(terminal, lines)?;
                        }
                    }
                    TimelineItemKind::Notice { severity, text, .. } => {
                        if self.printed_items.insert(item_id) {
                            self.push_notice(terminal, severity_to_color(severity), text)?;
                        }
                    }
                    TimelineItemKind::Compact { reason, .. } => {
                        if self.printed_items.insert(item_id) {
                            self.push_notice(terminal, Color::DarkGray, format!("🗜 {reason}"))?;
                        }
                    }
                    TimelineItemKind::Fold {
                        from_turn,
                        to_turn,
                        summary,
                        ..
                    } => {
                        if self.printed_items.insert(item_id) {
                            self.push_notice(
                                terminal,
                                Color::DarkGray,
                                format!("⊟ folded turns {from_turn}..{to_turn}: {summary}"),
                            )?;
                        }
                    }
                    TimelineItemKind::BotSay { title, text, .. } => {
                        if self.printed_items.insert(item_id) {
                            let label = match title {
                                Some(t) if !t.trim().is_empty() => format!("🤖 [{t}] {text}"),
                                _ => format!("🤖 {text}"),
                            };
                            self.push_notice(terminal, Color::Cyan, label)?;
                        }
                    }
                    TimelineItemKind::BotRollover { note, .. } => {
                        if self.printed_items.insert(item_id) {
                            let label = note.unwrap_or_else(|| "Started fresh working session".into());
                            self.push_notice(terminal, Color::DarkGray, format!("↻ {label}"))?;
                        }
                    }
                }
            }
            TimelinePatch::AppendDelta {
                id, field, delta, ..
            } => {
                if let Some(item) = self.remote_items.get_mut(&id) {
                    match (&mut item.kind, field) {
                        (
                            TimelineItemKind::AssistantMessage {
                                worker_id, text, ..
                            },
                            DeltaField::AssistantText,
                        ) => {
                            text.push_str(&delta);
                            let wid = worker_id.clone();
                            if let Some(st) = self.session_mut().workers.get_mut(&wid) {
                                st.receiving_reasoning = false;
                            }
                            self.streamer_mut(&wid).push_delta(&delta);
                        }
                        (
                            TimelineItemKind::Reasoning {
                                worker_id, text, ..
                            },
                            DeltaField::Reasoning,
                        ) => {
                            text.push_str(&delta);
                            let wid = worker_id.clone();
                            if let Some(st) = self.session_mut().workers.get_mut(&wid) {
                                st.receiving_reasoning = true;
                                st.streaming_reasoning.push_str(&delta);
                            }
                        }
                        _ => {}
                    }
                }
            }
            TimelinePatch::UpdateAssistantMeta {
                id,
                model,
                provider,
                input_tokens,
                output_tokens,
                ..
            } => {
                if let Some(item) = self.remote_items.get_mut(&id)
                    && let TimelineItemKind::AssistantMessage {
                        model: m,
                        provider: p,
                        input_tokens: in_t,
                        output_tokens: out_t,
                        ..
                    } = &mut item.kind
                {
                    if model.is_some() {
                        *m = model;
                    }
                    if provider.is_some() {
                        *p = provider;
                    }
                    if input_tokens.is_some() {
                        *in_t = input_tokens;
                    }
                    if output_tokens.is_some() {
                        *out_t = output_tokens;
                    }
                }
            }
            TimelinePatch::UpdateToolInput {
                id,
                cmd,
                input,
                meta,
                ..
            } => {
                if let Some(item) = self.remote_items.get_mut(&id)
                    && let TimelineItemKind::ToolCall {
                        cmd: cmd_slot,
                        input: input_slot,
                        meta: meta_slot,
                        worker_id,
                        tool_call_id,
                        ..
                    } = &mut item.kind
                {
                    if let Some(ref c) = cmd {
                        *cmd_slot = c.clone();
                    }
                    if let Some(ref inp) = input {
                        *input_slot = Some(inp.clone());
                    }
                    if meta.is_some() {
                        *meta_slot = meta;
                    }
                    if let Some(ref c) = cmd {
                        let wid = worker_id.clone();
                        let tcid = tool_call_id.clone();
                        if let Some(st) = self.session_mut().workers.get_mut(&wid)
                            && let Some(t) = st.active_tools.iter_mut().find(|t| t.id == tcid)
                        {
                            t.cmd = c.clone();
                        }
                    }
                }
            }
            TimelinePatch::UpdateToolOutput { id, raw_output, .. } => {
                if let Some(item) = self.remote_items.get_mut(&id)
                    && let TimelineItemKind::ToolCall {
                        output: slot,
                        worker_id,
                        tool_call_id,
                        ..
                    } = &mut item.kind
                {
                    *slot = Some(raw_output.clone());
                    let wid = worker_id.clone();
                    let tcid = tool_call_id.clone();
                    if let Some(st) = self.session_mut().workers.get_mut(&wid)
                        && let Some(t) = st.active_tools.iter_mut().find(|t| t.id == tcid)
                    {
                        t.output = Some(raw_output);
                    }
                }
            }
            TimelinePatch::SetToolWaiting { id, waiting, .. } => {
                if let Some(item) = self.remote_items.get_mut(&id)
                    && let TimelineItemKind::ToolCall { waiting: slot, .. } = &mut item.kind
                {
                    *slot = waiting;
                }
            }
            TimelinePatch::FinishTool {
                id,
                exit_code,
                turn_id,
                duration_ms,
                ..
            } => {
                let finished = if let Some(item) = self.remote_items.get_mut(&id)
                    && let TimelineItemKind::ToolCall {
                        tool_call_id,
                        worker_id,
                        name,
                        cmd,
                        output: slot_out,
                        exit_code: slot_rc,
                        turn_id: slot_turn,
                        duration_ms: slot_dur,
                        running,
                        waiting,
                        ..
                    } = &mut item.kind
                {
                    *running = false;
                    *waiting = false;
                    *slot_rc = Some(exit_code);
                    *slot_turn = Some(turn_id);
                    *slot_dur = Some(duration_ms);
                    Some((
                        worker_id.clone(),
                        tool_call_id.clone(),
                        name.clone(),
                        cmd.clone(),
                        exit_code,
                        duration_ms,
                        slot_out.clone(),
                    ))
                } else {
                    None
                };
                if let Some((wid, tcid, name, cmd, rc, dur_ms, out)) = finished {
                    if let Some(st) = self.session_mut().workers.get_mut(&wid) {
                        st.active_tools.retain(|t| t.id != tcid);
                    }
                    if wid == focused && self.printed_items.insert(id) {
                        self.commit_ready_stream(terminal)?;
                        let lines = self.format_tool_card_lines(
                            &name,
                            &cmd,
                            rc,
                            Some(Duration::from_millis(dur_ms)),
                            out.as_deref(),
                            width,
                        );
                        self.push_lines(terminal, lines)?;
                    }
                }
            }
            TimelinePatch::Finalize { id, .. } => {
                enum FinalizeAction {
                    Reasoning { worker_id: String, text: String },
                    Assistant { worker_id: String, text: String },
                }
                let action = if let Some(item) = self.remote_items.get_mut(&id) {
                    match &mut item.kind {
                        TimelineItemKind::Reasoning {
                            worker_id,
                            text,
                            streaming,
                            ..
                        } => {
                            *streaming = false;
                            Some(FinalizeAction::Reasoning {
                                worker_id: worker_id.clone(),
                                text: text.clone(),
                            })
                        }
                        TimelineItemKind::AssistantMessage {
                            worker_id,
                            text,
                            streaming,
                            ..
                        } => {
                            *streaming = false;
                            Some(FinalizeAction::Assistant {
                                worker_id: worker_id.clone(),
                                text: text.clone(),
                            })
                        }
                        _ => None,
                    }
                } else {
                    None
                };

                match action {
                    Some(FinalizeAction::Reasoning { worker_id, text }) => {
                        let pending_reason =
                            if let Some(st) = self.session_mut().workers.get_mut(&worker_id) {
                                st.receiving_reasoning = false;
                                let taken = st.take_streaming_reasoning_to_detail();
                                if taken.trim().is_empty() { text } else { taken }
                            } else {
                                text
                            };
                        if worker_id == focused
                            && !pending_reason.trim().is_empty()
                            && self.printed_items.insert(id)
                        {
                            let lines = self.format_reasoning_lines(&pending_reason, width);
                            self.push_lines(terminal, lines)?;
                        }
                    }
                    Some(FinalizeAction::Assistant { worker_id, text }) => {
                        let reasoning = self
                            .session_mut()
                            .workers
                            .get_mut(&worker_id)
                            .map(WorkerRuntime::take_streaming_reasoning_to_detail)
                            .unwrap_or_default();
                        if worker_id == focused {
                            if self.printed_items.insert(id) {
                                let (tail_lines, emitted_text) =
                                    self.streamer_mut(&worker_id).finish(width);
                                let mut lines = self.format_reasoning_lines(&reasoning, width);
                                if !emitted_text && !text.trim().is_empty() {
                                    lines.extend(render_markdown(&text, width));
                                    lines.push(Line::default());
                                } else {
                                    lines.extend(tail_lines);
                                    if emitted_text {
                                        lines.push(Line::default());
                                    }
                                }
                                self.push_lines(terminal, lines)?;
                            } else {
                                self.reset_streamer(&worker_id);
                            }
                        } else {
                            self.reset_streamer(&worker_id);
                        }
                    }
                    None => {}
                }
            }
        }
        Ok(())
    }

    fn sync_window_title(&self, terminal: &mut UiTerminal) {
        let dir = self
            .host
            .store
            .cwd
            .file_name()
            .and_then(|s| s.to_str())
            .filter(|s| !s.is_empty())
            .unwrap_or("anix");
        let is_busy = self.running_bang_cmd.is_some()
            || self.session().focused().is_some_and(|w| w.handle.busy);
        let title = if self.has_active_approval() {
            format!("⚠ anix-agent [approve] — {dir}")
        } else if self.has_active_elicitation() {
            format!("❓ anix-agent [question] — {dir}")
        } else if is_busy {
            format!("▶ anix-agent — {dir}")
        } else {
            format!("anix-agent — {dir}")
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
        let sess = self.session();
        let agent_name = sess
            .meta
            .agent_path
            .file_name()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_else(|| "default.agent".into());
        let tag = if resumed { "resumed" } else { "new" };
        let attach_badge = if self.reconnect_client.is_connected() {
            " · attached"
        } else {
            " · reconnecting"
        };
        let header = Line::from(vec![
            Span::styled(
                "◈ anix-agent ",
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                format!("v{} ", workbench_proto::APP_VERSION),
                Style::default().fg(Color::DarkGray),
            ),
            Span::styled(
                format!("({tag} {}{attach_badge}) ", sess.meta.id),
                Style::default().fg(Color::Green),
            ),
            Span::styled(
                format!("agent:{agent_name} "),
                Style::default().fg(Color::White),
            ),
            Span::styled(
                format!("cwd:{}", self.host.store.cwd.display()),
                Style::default().fg(Color::DarkGray),
            ),
        ]);
        self.push_lines(terminal, vec![header, Line::default()])
    }

    fn replay_active_wal(&mut self, terminal: &mut UiTerminal) -> io::Result<()> {
        let entries = {
            let sess = self.session();
            load_recent_replay(
                &sess.meta.active_wal,
                sess.meta.active_leaf,
                self.host.agent_config.replay_turns,
            )
        };
        if entries.is_empty() {
            return Ok(());
        }
        self.session_mut()
            .timeline
            .seed_from_wal_replay("main", &entries);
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
                ReplayEntry::User { text, origin } => {
                    let (prefix, prefix_color) = tui_prompt_prefix(origin.as_ref(), "main");
                    lines.extend(wrap_prefixed_lines(
                        &text,
                        &prefix,
                        Style::default()
                            .fg(prefix_color)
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
                ReplayEntry::Assistant { text, .. } => {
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
                ReplayEntry::Compact { summary } => {
                    lines.extend(wrap_prefixed_lines(
                        &format!("🗜 {summary}"),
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
        self.host.build_active_worker_spec(
            id,
            agent_path,
            wal_path,
            inbox_dir,
            leaf,
            model,
            provider,
            reasoning_effort,
            notify_dir,
            idle_timeout_secs,
        )
    }

    pub(super) fn reload_catalog_offline(&mut self) -> Option<String> {
        self.host.reload_catalog_offline()
    }

    fn refresh_draft_defaults(&mut self) {
        self.host.refresh_active_draft_defaults();
    }

    fn persist_meta_if_materialized(&self) {
        self.session().persist_meta_if_materialized();
    }

    /// Materialize the draft session directory on disk (if not yet persisted) and ensure the
    /// `main` `anix` worker process is running.
    fn ensure_main_worker_ready(&mut self, terminal: &mut UiTerminal) -> io::Result<()> {
        if !self.session().persisted {
            let dir = self.session().session_dir.clone();
            let meta = self.session().meta.clone();
            self.host.store.materialize_session(&dir, &meta)?;
            self.session_mut().mark_persisted();
        }
        let needs_spawn = self
            .session()
            .workers
            .get("main")
            .is_none_or(|st| !st.handle.alive);
        if needs_spawn {
            self.spawn_main_worker(terminal)?;
        }
        Ok(())
    }

    pub(super) fn dialect_for_provider(&self, provider: Option<&str>) -> Option<&str> {
        self.host.dialect_for_provider(provider)
    }

    fn spawn_main_worker(&mut self, terminal: &mut UiTerminal) -> io::Result<()> {
        if self.live_host_client().is_some() && !self.session().persisted {
            let dir = self.session().session_dir.clone();
            let meta = self.session().meta.clone();
            self.host.store.materialize_session(&dir, &meta)?;
            self.session_mut().mark_persisted();
        }
        if let Some(mut old) = self.session_mut().workers.remove("main") {
            old.handle.stop(crate::platform::StopSignal::Terminate);
        }
        self.reset_streamer("main");
        let safe_leaf = {
            let sess = self.session();
            resolve_resumable_leaf(&sess.meta.active_wal, sess.meta.active_leaf)
        };
        if safe_leaf != self.session().meta.active_leaf {
            self.session_mut().meta.active_leaf = safe_leaf;
            self.persist_meta_if_materialized();
        }
        let (agent_path, active_wal, inbox_dir, active_leaf, meta_model, meta_provider, effort) = {
            let sess = self.session();
            let eff_model = sess.meta.model.as_deref().unwrap_or(&sess.draft_model);
            let eff_provider = sess.meta.provider.as_deref().or_else(|| {
                let p = sess.draft_provider.trim();
                (!p.is_empty() && p != "-").then_some(p)
            });
            let effort = sess.meta.reasoning_effort.clone().or_else(|| {
                self.host
                    .agent_state
                    .effort_for_provider_model(eff_provider, eff_model)
                    .map(ToOwned::to_owned)
            });
            (
                sess.meta.agent_path.clone(),
                sess.meta.active_wal.clone(),
                sess.main_inbox_dir(),
                sess.meta.active_leaf,
                sess.meta.model.clone(),
                sess.meta.provider.clone(),
                effort,
            )
        };
        let spec = self.build_worker_spec(
            "main".into(),
            agent_path,
            active_wal,
            inbox_dir,
            active_leaf,
            meta_model,
            meta_provider,
            effort,
            None,
            0,
        );
        match self.spawn_or_attach_worker(spec) {
            Ok(handle) => {
                self.session_mut()
                    .workers
                    .insert("main".into(), WorkerRuntime::new(handle));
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
        let Some(mut old) = self.session_mut().workers.remove(worker_id) else {
            // Still an unsaved draft session (no `anix` spawned yet): just update in-memory meta!
            if worker_id == "main" {
                let sess = self.session_mut();
                if let Some(w) = new_wal {
                    sess.meta.active_wal = w;
                }
                if let Some(l) = new_leaf {
                    sess.meta.active_leaf = l;
                }
                if let Some(p) = new_provider {
                    sess.meta.provider = p;
                }
                if let Some(m) = new_model {
                    sess.meta.model = m;
                }
                if let Some(a) = new_agent {
                    sess.meta.agent_path = a;
                }
                if let Some(e) = new_effort {
                    sess.meta.reasoning_effort = e;
                }
                sess.meta.updated_at = now_rfc3339();
                self.refresh_draft_defaults();
                self.persist_meta_if_materialized();
            }
            return Ok(());
        };
        self.reset_streamer(worker_id);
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
        {
            let sess = self.session();
            let eff_model = spec.model.as_deref().unwrap_or(&sess.draft_model);
            let eff_provider = spec.provider.as_deref().or_else(|| {
                let p = sess.draft_provider.trim();
                (!p.is_empty() && p != "-").then_some(p)
            });
            let eff_dialect = self.dialect_for_provider(eff_provider);
            spec.max_tokens = resolve_context_window(
                &self.host.models_file,
                &self.host.models_cache,
                eff_provider,
                eff_model,
            )
            .map(|w| w.tokens);
            spec.effort_params = Some(
                self.host
                    .models_file
                    .resolve_effort_profile(eff_provider, eff_dialect, eff_model)
                    .resolve_params(spec.reasoning_effort.as_deref()),
            );
        }

        if worker_id == "main" {
            let acp_bin = self.host.acp_bin.clone();
            {
                let sess = self.session_mut();
                spec.acp_profile = sess.meta.acp_profile.clone();
                spec.acp_bin = acp_bin;
                spec.acp_resume_session = sess.meta.acp_session_id.clone();
                spec.acp_log_path = sess
                    .meta
                    .acp_profile
                    .as_ref()
                    .map(|_| sess.session_dir.join("acp-bridge.jsonl"));
                sess.meta.active_wal = spec.wal_path.clone();
                sess.meta.active_leaf = spec.leaf;
                sess.meta.provider = spec.provider.clone();
                sess.meta.model = spec.model.clone();
                sess.meta.agent_path = spec.agent_path.clone();
                sess.meta.reasoning_effort = spec.reasoning_effort.clone();
                sess.meta.updated_at = now_rfc3339();
            }
            self.refresh_draft_defaults();
            self.persist_meta_if_materialized();
        }

        match self.spawn_or_attach_worker(spec) {
            Ok(handle) => {
                let mut runtime = WorkerRuntime::new(handle);
                runtime.plan_steps = prev_plan;
                if !prev_turn_log.is_empty() {
                    runtime.turn_usage_log = prev_turn_log;
                }
                self.session_mut()
                    .workers
                    .insert(worker_id.to_owned(), runtime);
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
        self.session_mut().pending_rewind_notice =
            Some(format_rewind_notice(from_leaf, to_leaf, forked));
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
        self.approval_submode = ApprovalSubMode::Choose;
        self.clear_streamers();
        self.host.shutdown_all_sessions();
    }

    fn on_tick(&mut self, terminal: &mut UiTerminal) -> io::Result<()> {
        self.spinner_idx = (self.spinner_idx + 1) % SPINNER_FRAMES.len();
        self.tick_draft_sync();
        self.poll_host_client(terminal)?;
        if self.last_git_check.elapsed() >= Duration::from_secs(3) {
            self.last_git_check = Instant::now();
            self.sys_telemetry = sample_system_telemetry();
            self.git_branch = detect_git_branch(&self.host.store.cwd);
            let any_busy = self.session().any_worker_busy();
            if !any_busy {
                self.git_dirty = self
                    .git_branch
                    .as_ref()
                    .is_some_and(|_| detect_git_dirty(&self.host.store.cwd));
            }
        }
        let exited = self.session_mut().poll_tick(Instant::now());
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
        if !self.has_active_approval() {
            self.approval_submode = ApprovalSubMode::Choose;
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
        if self.has_active_approval()
            || self.has_active_elicitation()
            || !matches!(self.overlay, Overlay::None)
        {
            return Ok(());
        }
        let width = self.term_width(terminal);
        let focused = self.session().focused_worker.clone();
        let has_visible = self
            .streamer(&focused)
            .is_some_and(MarkdownStreamer::has_visible_content);
        let reasoning_to_flush = {
            let Some(st) = self.session_mut().workers.get_mut(&focused) else {
                return Ok(());
            };
            if !st.receiving_reasoning && has_visible && !st.streaming_reasoning.trim().is_empty() {
                st.take_streaming_reasoning_to_detail()
            } else {
                String::new()
            }
        };
        let ready_text = self.streamer_mut(&focused).take_ready_lines(width);

        let mut lines = self.format_reasoning_lines(&reasoning_to_flush, width);
        lines.extend(ready_text);
        if !lines.is_empty() {
            self.push_lines(terminal, lines)?;
        }
        Ok(())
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
            && !self.has_active_approval()
            && !self.has_active_elicitation()
        {
            self.should_quit = true;
            return Ok(());
        }
        if key.code == KeyCode::Char('c') && ctrl {
            if self.has_active_approval() {
                self.resolve_front_approval(
                    terminal,
                    ApprovalDecision::Deny {
                        reason: Some("Cancelled by user (Ctrl+C)".into()),
                    },
                )?;
                return Ok(());
            }
            if self.has_active_elicitation() {
                self.resolve_front_elicitation(
                    terminal,
                    workbench_proto::ElicitationDecision::Cancel,
                )?;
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
        if self.has_active_approval() {
            return self.handle_approval_key(terminal, key);
        }

        // Priority 1b: Interactive ACP Elicitation Card (`elicitation/create`)
        if self.has_active_elicitation() {
            self.sync_elicitation_form();
            if let Some(ref mut form) = self.elicitation_form {
                if let ElicitationKeyOutcome::Resolve(decision) = form.handle_key(key) {
                    return self.resolve_front_elicitation(terminal, decision);
                }
            }
            return Ok(());
        }

        // Global live toggles
        if key.code == KeyCode::BackTab
            || (key.code == KeyCode::Tab && key.modifiers.contains(KeyModifiers::SHIFT))
        {
            let next_policy = self.session().approvals.policy.cycle_next();
            self.set_session_policy(next_policy);
            self.hint_line = Some(format!(
                "approval mode switched -> {}",
                next_policy.as_str()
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

        // `Alt+M`: promote queued messages to immediate lossless mid-turn steering (when supported).
        if matches!(key.code, KeyCode::Char('m' | 'M'))
            && key.modifiers.contains(KeyModifiers::ALT)
            && !ctrl
        {
            if self.session().capabilities.supports_native_steer {
                let wid = self.session().focused_worker.clone();
                if let Some(st) = self.session_mut().workers.get_mut(&wid)
                    && st.handle.busy
                    && !st.queued_prompts.is_empty()
                {
                    if let Err(err) = st.handle.send_steer_queued(None) {
                        self.push_notice(
                            terminal,
                            Color::Red,
                            format!("failed steering queued prompt on `{wid}`: {err}"),
                        )?;
                    } else {
                        self.hint_line =
                            Some("steering queued prompt into active turn…".to_owned());
                    }
                    return Ok(());
                }
            }
            return Ok(());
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
            .host
            .store
            .list_available_agents()
            .into_iter()
            .map(|(n, _)| n)
            .collect();
        let worker_names: Vec<String> = self.session().workers.keys().cloned().collect();
        let session_pairs: Vec<(String, String)> = if self.input.text().starts_with("/resume")
            || self.input.text().starts_with("/sessions")
        {
            self.host
                .store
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
            cwd: &self.host.store.cwd,
            files: &self.workspace_files,
            agents: &agent_names,
            workers: &worker_names,
            sessions: &session_pairs,
            models: &models,
            provider: active_provider.as_deref(),
            configured_providers: &self.host.configured_providers,
            models_file: Some(&self.host.models_file),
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
        let wid = self.session().focused_worker.clone();
        let target = self
            .session()
            .workers
            .get(&wid)
            .filter(|st| st.handle.busy)
            .map(|st| {
                (
                    st.handle.is_remote(),
                    st.handle.pid,
                    st.interrupt_sent_at.is_some(),
                )
            });
        let Some((is_remote, pid, already_interrupted)) = target else {
            return Ok(false);
        };
        let restored_queued: Vec<String> = self
            .session_mut()
            .workers
            .get_mut(&wid)
            .map(|st| {
                let _ = st.handle.discard_queued_inbox_prompts();
                // Strictly restore Human-authored queued drafts so Agent/Subagent messages are
                // never laundered into the interactive composer on interrupt.
                std::mem::take(&mut st.queued_prompts)
                    .into_iter()
                    .filter(|q| q.origin.is_human())
                    .map(|q| q.display)
                    .filter(|s| !s.trim().is_empty())
                    .collect()
            })
            .unwrap_or_default();
        if !restored_queued.is_empty() {
            let joined = restored_queued.join("\n\n");
            if self.input.is_empty() {
                self.input.set_text(joined);
            } else {
                let existing = self.input.expanded_text();
                self.input.set_text(format!("{joined}\n\n{existing}"));
            }
        }
        let mut send_failed = false;
        if is_remote {
            let session_id = self.session().meta.id.clone();
            if let Err(err) = self.send_host_command(&ClientCommand::Interrupt {
                session_id,
                worker_id: Some(wid.clone()),
            }) {
                send_failed = true;
                self.push_notice(
                    terminal,
                    Color::Red,
                    format!("failed interrupting remote worker `{wid}`: {err}"),
                )?;
            }
        } else if pid > 0 {
            crate::platform::signal_pid(pid, crate::platform::StopSignal::Interrupt);
        }
        if send_failed || already_interrupted {
            if let Some(st) = self.session_mut().workers.get_mut(&wid) {
                st.handle.busy = false;
                st.busy_since = None;
                st.interrupt_sent_at = None;
                st.receiving_reasoning = false;
                st.active_tools.clear();
                st.queued_prompts.clear();
            }
            self.reset_streamer(&wid);
            if !send_failed {
                self.push_notice(
                    terminal,
                    Color::Yellow,
                    format!("⏹ force-cleared [{wid}] streaming state"),
                )?;
            }
            return Ok(true);
        }
        if let Some(st) = self.session_mut().workers.get_mut(&wid) {
            st.interrupt_sent_at = Some(Instant::now());
            st.queued_prompts.clear();
        }
        let notice = if !restored_queued.is_empty() {
            format!(
                "⏹ interrupted [{wid}] (SIGINT; {} queued prompt(s) returned to input)",
                restored_queued.len()
            )
        } else {
            format!("⏹ interrupted [{wid}] (SIGINT · press esc again to force-clear)")
        };
        self.push_notice(terminal, Color::Yellow, notice)?;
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
            cwd: self.host.store.cwd.display().to_string(),
            text: trimmed.to_owned(),
        };
        self.history_entries.push(entry);
        if self.history_entries.len() > 500 {
            let excess = self.history_entries.len() - 500;
            self.history_entries.drain(0..excess);
        }
        let _ = self.host.store.append_input_history(trimmed);
    }

    fn handle_paste(&mut self, _terminal: &mut UiTerminal, raw: String) {
        let single_line = raw.replace("\r\n", " ").replace(['\r', '\n'], " ");
        if self.has_active_approval() {
            match &mut self.approval_submode {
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
            .host
            .store
            .list_available_agents()
            .into_iter()
            .map(|(n, _)| n)
            .collect();
        let worker_names: Vec<String> = self.session().workers.keys().cloned().collect();
        let session_pairs: Vec<(String, String)> = Vec::new();
        let models = self.known_models();
        let active_provider = self.focused_provider();
        if raw.contains('@') || self.input.text().contains('@') {
            self.ensure_workspace_files_fresh();
        }
        let comp_ctx = CompletionContext {
            cwd: &self.host.store.cwd,
            files: &self.workspace_files,
            agents: &agent_names,
            workers: &worker_names,
            sessions: &session_pairs,
            models: &models,
            provider: active_provider.as_deref(),
            configured_providers: &self.host.configured_providers,
            models_file: Some(&self.host.models_file),
            custom_commands: &self.custom_commands,
        };
        if let Some(fold_hint) = self.input.handle_paste(&raw, comp_ctx) {
            self.hint_line = Some(fold_hint);
        } else {
            self.hint_line = None;
        }
    }

    fn handle_ctrl_v_paste(&mut self, terminal: &mut UiTerminal) {
        match capture_clipboard_image(&self.host.store.runtime_dir) {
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
            self.workspace_files = scan_workspace_files(&self.host.store.cwd);
            self.workspace_files_refreshed = Some(Instant::now());
        }
    }

    fn resolve_front_approval(
        &mut self,
        terminal: &mut UiTerminal,
        decision: ApprovalDecision,
    ) -> io::Result<()> {
        self.approval_submode = ApprovalSubMode::Choose;
        if let Some((approval_id, session_id, wid, original_cmd)) = self
            .session()
            .approvals
            .front()
            .filter(|entry| entry.remote)
            .map(|entry| {
                (
                    entry.approval_id.clone(),
                    entry.session_id.clone(),
                    entry.pending.worker_id.clone(),
                    entry.pending.cmd.clone(),
                )
            })
        {
            self.session_mut().approvals.dismiss_remote(&approval_id);
            if let Err(err) = self.send_host_command(&ClientCommand::ResolveApproval {
                session_id,
                approval_id,
                decision: decision.clone(),
            }) {
                return self.push_notice(
                    terminal,
                    Color::Red,
                    format!("failed sending approval decision to host: {err}"),
                );
            }
            let (color, msg) = match decision {
                ApprovalDecision::AllowOnce => (
                    Color::Green,
                    format!("✓ [{wid}] approved: $ {original_cmd}"),
                ),
                ApprovalDecision::AllowAlwaysSession => (
                    Color::Green,
                    format!(
                        "✓ [{wid}] always-allowed `{}` for this session",
                        extract_argv0(&original_cmd).unwrap_or_else(|| "cmd".into())
                    ),
                ),
                ApprovalDecision::AllowAlwaysPersistent => (
                    Color::Green,
                    format!(
                        "✓ [{wid}] permanently allowed `{}`",
                        extract_argv0(&original_cmd).unwrap_or_else(|| "cmd".into())
                    ),
                ),
                ApprovalDecision::Deny { ref reason } => (
                    Color::Yellow,
                    format!(
                        "✗ [{wid}] {} ($ {original_cmd})",
                        reason.as_deref().unwrap_or("Denied by user")
                    ),
                ),
                ApprovalDecision::Edit { ref cmd } => (
                    Color::Green,
                    format!("✓ [{wid}] approved edited: $ {}", cmd.trim()),
                ),
                ApprovalDecision::Abort { .. } => (
                    Color::Yellow,
                    format!("✗ [{wid}] aborted: $ {original_cmd}"),
                ),
            };
            return self.push_notice(terminal, color, msg);
        }
        let Some(resolved) = self.session_mut().approvals.resolve_front(decision) else {
            return Ok(());
        };
        let wid = &resolved.worker_id;
        match resolved.decision {
            ApprovalDecision::AllowOnce => {
                self.push_notice(
                    terminal,
                    Color::Green,
                    format!("✓ [{wid}] approved: $ {}", resolved.original_cmd),
                )?;
            }
            ApprovalDecision::AllowAlwaysSession => {
                if let Some(ref bin) = resolved.added_always_allow_bin {
                    self.push_notice(
                        terminal,
                        Color::Green,
                        format!("✓ [{wid}] always-allowed `{bin}` for this session"),
                    )?;
                }
            }
            ApprovalDecision::AllowAlwaysPersistent => {
                if let Some(ref bin) = resolved.added_always_allow_bin {
                    let bin_save = bin.clone();
                    let cfg_path = self.host.agent_config_path.clone();
                    match self.host.agent_config.update_and_save(&cfg_path, |cfg| {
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
                                    cfg_path.display()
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
            }
            ApprovalDecision::Deny { .. } => {
                let reason = resolved.deny_reason.as_deref().unwrap_or("Denied by user");
                self.push_notice(
                    terminal,
                    Color::Yellow,
                    format!("✗ [{wid}] {reason} ($ {})", resolved.original_cmd),
                )?;
            }
            ApprovalDecision::Edit { .. } => {
                if let Some(ref final_cmd) = resolved.final_cmd {
                    self.push_notice(
                        terminal,
                        Color::Green,
                        format!("✓ [{wid}] approved edited: $ {final_cmd}"),
                    )?;
                }
            }
            ApprovalDecision::Abort { .. } => {}
        }
        Ok(())
    }

    fn handle_approval_key(&mut self, terminal: &mut UiTerminal, key: KeyEvent) -> io::Result<()> {
        let Some(front_cmd) = self.active_approval().map(|a| a.pending.cmd.clone()) else {
            return Ok(());
        };
        let submode = std::mem::replace(&mut self.approval_submode, ApprovalSubMode::Choose);
        match submode {
            ApprovalSubMode::Choose => match key.code {
                KeyCode::Char('y') | KeyCode::Char('Y') | KeyCode::Enter => {
                    return self.resolve_front_approval(terminal, ApprovalDecision::AllowOnce);
                }
                KeyCode::Char('a') | KeyCode::Char('A') => {
                    return self
                        .resolve_front_approval(terminal, ApprovalDecision::AllowAlwaysSession);
                }
                KeyCode::Char('p') | KeyCode::Char('P') => {
                    return self
                        .resolve_front_approval(terminal, ApprovalDecision::AllowAlwaysPersistent);
                }
                KeyCode::Char('n') | KeyCode::Char('N') => {
                    self.approval_submode = ApprovalSubMode::DenyReason { buf: String::new() };
                }
                KeyCode::Char('e') | KeyCode::Char('E') => {
                    self.approval_submode = ApprovalSubMode::EditCmd { buf: front_cmd };
                }
                KeyCode::Esc => {
                    return self
                        .resolve_front_approval(terminal, ApprovalDecision::Deny { reason: None });
                }
                _ => {}
            },
            ApprovalSubMode::DenyReason { mut buf } => match key.code {
                KeyCode::Enter => {
                    let reason = (!buf.trim().is_empty()).then(|| buf.trim().to_owned());
                    return self
                        .resolve_front_approval(terminal, ApprovalDecision::Deny { reason });
                }
                KeyCode::Esc => {
                    self.approval_submode = ApprovalSubMode::Choose;
                }
                KeyCode::Backspace => {
                    buf.pop();
                    self.approval_submode = ApprovalSubMode::DenyReason { buf };
                }
                KeyCode::Char(c) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                    buf.push(c);
                    self.approval_submode = ApprovalSubMode::DenyReason { buf };
                }
                _ => {
                    self.approval_submode = ApprovalSubMode::DenyReason { buf };
                }
            },
            ApprovalSubMode::EditCmd { mut buf } => match key.code {
                KeyCode::Enter => {
                    return self
                        .resolve_front_approval(terminal, ApprovalDecision::Edit { cmd: buf });
                }
                KeyCode::Esc => {
                    self.approval_submode = ApprovalSubMode::Choose;
                }
                KeyCode::Backspace => {
                    buf.pop();
                    self.approval_submode = ApprovalSubMode::EditCmd { buf };
                }
                KeyCode::Char(c) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                    buf.push(c);
                    self.approval_submode = ApprovalSubMode::EditCmd { buf };
                }
                _ => {
                    self.approval_submode = ApprovalSubMode::EditCmd { buf };
                }
            },
        }
        Ok(())
    }
}

/// Spawn a detached background `anix-agent daemon` owning `sock_path` (tmux-style auto-host)
/// and wait briefly until it accepts connections.
fn spawn_detached_host_daemon(
    opts: &DaemonLaunchOpts,
    sock_path: &std::path::Path,
    wake: Option<WakeCallback>,
) -> io::Result<HostClient> {
    use std::process::{Command, Stdio};

    let exe = std::env::current_exe()?;
    if let Some(parent) = sock_path.parent() {
        std::fs::create_dir_all(parent)?;
    }

    let mut cmd = Command::new(&exe);
    cmd.arg("daemon")
        .arg("--socket")
        .arg(sock_path)
        .arg("--cwd")
        .arg(&opts.cwd);
    if let Some(ref cfg) = opts.config {
        cmd.arg("--config").arg(cfg);
    }
    if let Some(ref shell) = opts.shell {
        cmd.arg("--shell").arg(shell);
    }
    if let Some(mode) = opts.mode {
        cmd.arg("--mode").arg(mode.as_str());
    }
    if let Some(ref anix_bin) = opts.anix_bin {
        cmd.arg("--anix-bin").arg(anix_bin);
    }
    if let Some(ref acp_bin) = opts.acp_bin {
        cmd.arg("--acp-bin").arg(acp_bin);
    }
    if let Some(ref sandbox) = opts.sandbox {
        cmd.arg(format!("--sandbox={sandbox}"));
    }

    let stderr_io = sock_path
        .parent()
        .and_then(|dir| {
            std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(dir.join("daemon.log"))
                .ok()
        })
        .map(Stdio::from)
        .unwrap_or_else(Stdio::null);

    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(stderr_io);

    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // SAFETY: `setsid()` is async-signal-safe and detaches the daemon into its own session
        // so terminal close / `SIGHUP` / `Ctrl+C` in the TUI never kills background workers.
        unsafe {
            cmd.pre_exec(|| {
                libc::setsid();
                Ok(())
            });
        }
    }

    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        cmd.creation_flags(CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP);
    }

    let _child = cmd.spawn()?;
    let deadline = Instant::now() + Duration::from_secs(6);
    while Instant::now() < deadline {
        if let Some(client) = HostClient::try_connect_with_wake(sock_path, wake.clone()) {
            return Ok(client);
        }
        thread::sleep(Duration::from_millis(25));
    }
    Err(io::Error::new(
        io::ErrorKind::TimedOut,
        format!(
            "timed out waiting for auto-started daemon at {}",
            sock_path.display()
        ),
    ))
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

fn tui_prompt_prefix(
    origin: Option<&workbench_proto::PromptOrigin>,
    worker_id: &str,
) -> (String, Color) {
    match origin {
        Some(workbench_proto::PromptOrigin::Agent {
            node_id,
            session_id,
            ..
        }) => {
            let mut label = String::from("↳ Agent");
            match (node_id.as_deref(), session_id.as_deref()) {
                (Some(n), Some(s)) => label.push_str(&format!(" · {n}:{s}")),
                (Some(n), None) => label.push_str(&format!(" · {n}")),
                (None, Some(s)) => label.push_str(&format!(" · {s}")),
                (None, None) => {}
            }
            label.push_str(": ");
            (label, Color::Yellow)
        }
        Some(workbench_proto::PromptOrigin::Subagent {
            node_id,
            session_id,
            event,
        }) => {
            let child_ref = match node_id.as_deref() {
                Some(n) => format!("{n}:{session_id}"),
                None => session_id.clone(),
            };
            match event {
                workbench_proto::SubagentEvent::Completed => {
                    (format!("✓ Subagent · {child_ref}: "), Color::Green)
                }
                workbench_proto::SubagentEvent::ApprovalRequired => {
                    (format!("! Approval · {child_ref}: "), Color::LightRed)
                }
                workbench_proto::SubagentEvent::WorkflowPaused => {
                    (format!("⏸ Workflow · {child_ref}: "), Color::Yellow)
                }
                workbench_proto::SubagentEvent::WorkflowFinished => {
                    (format!("✓ Workflow · {child_ref}: "), Color::Green)
                }
                workbench_proto::SubagentEvent::WorkflowFailed => {
                    (format!("✗ Workflow · {child_ref}: "), Color::LightRed)
                }
            }
        }
        Some(workbench_proto::PromptOrigin::Workflow { run_id, step }) => {
            let label = if step.is_empty() {
                format!("⚙ Workflow · {run_id}: ")
            } else {
                format!("⚙ Workflow · {run_id}/{step}: ")
            };
            (label, Color::Magenta)
        }
        None | Some(workbench_proto::PromptOrigin::Human) => {
            let prefix = if worker_id == "main" {
                "❯ ".to_owned()
            } else {
                format!("❯ [{worker_id}] ")
            };
            (prefix, Color::Cyan)
        }
    }
}

#[cfg(test)]
mod tps_tests {
    use super::*;
    use anix_proto::provider::TokenUsage;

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
    fn cjk_streaming_uses_script_weighted_tokens_and_sliding_window() {
        let mut t = TurnTpsTracker::default();
        let t0 = Instant::now();

        t.on_cycle_start(t0);
        t.on_llm_request_start(t0);
        // 100 Chinese characters over 1.0s ≈ 85 tokens/s (previously ~28.5 t/s under `/3.5`).
        let chunk = "中".repeat(25);
        t.on_stream_text(&chunk, t0 + Duration::from_millis(500));
        t.on_stream_text(&chunk, t0 + Duration::from_millis(833));
        t.on_stream_text(&chunk, t0 + Duration::from_millis(1166));
        t.on_stream_text(&chunk, t0 + Duration::from_millis(1500));

        let live = t.live_tps(true, false, false).expect("live cjk tps");
        assert!(
            (live - 85.0).abs() < 2.0,
            "expected ~85 t/s for CJK stream, got {live}"
        );
    }

    #[test]
    fn silent_stall_mid_stream_is_excluded_from_decode_tps() {
        let mut t = TurnTpsTracker::default();
        let t0 = Instant::now();

        t.on_cycle_start(t0);
        t.on_llm_request_start(t0);
        // Brief preamble ("正在处理") followed by a 25s silent wait, then 2.0s real burst of 160 est tokens.
        t.on_stream_text("正在处理", t0 + Duration::from_millis(500));
        let burst = "a".repeat(280); // 80 est tokens per chunk
        t.on_stream_text(&burst, t0 + Duration::from_millis(25_500));
        t.on_stream_text(&burst, t0 + Duration::from_millis(27_500));

        // Live sliding window excludes the 25s stall -> ~80 t/s instead of ~6 t/s!
        let live = t.live_tps(true, false, false).expect("live burst tps");
        assert!(
            (live - 80.0).abs() < 2.0,
            "expected ~80 t/s excluding 25s stall, got {live}"
        );

        t.on_llm_response(Some(&usage_out(164)), t0 + Duration::from_millis(27_500));
        t.on_cycle_end(
            Some(Duration::from_millis(27_500)),
            Some(&usage_out(164)),
            t0 + Duration::from_millis(27_500),
        );
        let final_tps = t.last_tps.expect("final tps");
        assert!(
            (final_tps - 82.0).abs() < 2.0,
            "expected ~82 t/s excluding 25s stall, got {final_tps}"
        );
    }

    #[test]
    fn acp_multi_tool_cycle_and_hidden_reasoning_do_not_inflate_tps_or_corrupt_ttft() {
        let mut t = TurnTpsTracker::default();
        let t0 = Instant::now();

        t.on_cycle_start(t0);
        t.on_llm_request_start(t0);
        // Real TTFT = 1200ms, followed by brief 500ms text before Tool 1.
        t.on_stream_text(&"a".repeat(70), t0 + Duration::from_millis(1_200));
        t.on_stream_text(&"a".repeat(70), t0 + Duration::from_millis(1_700));
        assert_eq!(t.last_ttft_ms, Some(1_200));

        // Tool 1 runs for 10s.
        t.on_tool_start(0, t0 + Duration::from_millis(1_700));
        t.on_tool_end(0, t0 + Duration::from_millis(11_700));

        // Silent ACP Turn 2 generates tool-call JSON for 8s without streaming text deltas.
        t.on_tool_start(0, t0 + Duration::from_millis(19_700));
        t.on_tool_end(0, t0 + Duration::from_millis(25_700));

        // Buffered text chunk arrives 27ms after Tool 2 ends -> MUST NOT overwrite real 1200ms TTFT!
        t.on_stream_text(&"a".repeat(140), t0 + Duration::from_millis(25_727));
        t.on_stream_text(&"a".repeat(140), t0 + Duration::from_millis(26_727));
        assert_eq!(
            t.last_ttft_ms,
            Some(1_200),
            "post-tool buffered chunk must not overwrite real TTFT"
        );

        // ACP emits single cumulative usage (1200 output tokens across all turns including tool JSON).
        // Total elapsed = 26.727s, tools = 16.0s -> net non-tool LLM time minus 1.2s TTFT ≈ 9.527s
        // -> realistic ~126 t/s instead of inflated 1200 / 1.5s = 800 t/s!
        t.on_llm_response(Some(&usage_out(1_200)), t0 + Duration::from_millis(26_727));
        t.on_cycle_end(
            Some(Duration::from_millis(26_727)),
            Some(&usage_out(1_200)),
            t0 + Duration::from_millis(26_727),
        );
        let final_tps = t.last_tps.expect("final acp tps");
        assert!(
            (100.0..=145.0).contains(&final_tps),
            "expected realistic ~126 t/s (not ~800 t/s inflation), got {final_tps}"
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
