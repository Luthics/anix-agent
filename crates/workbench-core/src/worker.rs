//! Layer 3 supervisor driving `anix` v0.4.0 worker processes strictly through external POSIX
//! protocols: `--inbox`, `--trace-fd`, `-c`/`--leaf`, `anix fork`, `--notify`, and Maildir envelopes.

use std::io::{self, BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, mpsc};
use std::thread;
use std::time::{Duration, Instant};

static NEXT_WORKER_INSTANCE: AtomicU64 = AtomicU64::new(1);

use anix_proto::maildir::{MaildirEnvelope, MaildirHeaders};
use anix_proto::provider::TokenUsage;
use anix_proto::trace::{ContextWatermark, TraceEnvelope};
use serde_json::Value;
use uuid::Uuid;

use crate::hostclient::HostClient;
use crate::lockfile::SessionLock;
use crate::platform::{self, PreparedTrace, StopSignal};
use workbench_proto::ClientCommand;
pub use workbench_proto::{AcpRunStartMeta, PlanStep, PlanStepStatus};

/// Configuration used to launch or respawn a single persistent `anix --inbox` worker.
#[derive(Debug, Clone)]
pub struct WorkerSpec {
    pub id: String,
    /// Canonical owning Workbench session ID (`s-xxxxxxxx`) injected as `ANIX_SESSION_ID`.
    /// When empty, `session_id_of()` derives it from `wal_path` / `inbox_dir`.
    pub session_id: String,
    pub anix_bin: PathBuf,
    pub agent_path: PathBuf,
    pub cwd: PathBuf,
    pub wal_path: PathBuf,
    pub inbox_dir: PathBuf,
    pub leaf: Option<u64>,
    pub config_file: Option<PathBuf>,
    pub provider: Option<String>,
    pub model: Option<String>,
    /// Optional resolved model context window (`--max-tokens <N>`) from `models.toml` / `/models` cache.
    pub max_tokens: Option<u32>,
    /// Optional `--max-turns <N>` override forwarded to native `anix` workers.
    pub max_turns: Option<u32>,
    /// Logical reasoning effort tier shown in UI/status bar (e.g. `"off"`, `"high"`, `"xhigh"`).
    pub reasoning_effort: Option<String>,
    /// Resolved wire `--param KEY=VALUE` pairs for the active reasoning effort mapping.
    /// `Some(vec)` emits exactly those pairs (empty = explicit `null`/omit); `None` falls back to
    /// `--param reasoning_effort=<reasoning_effort>`.
    pub effort_params: Option<Vec<(String, Value)>>,
    /// Underlying shell binary wrapped by `approve-wrap` (`None` -> `msh`, `Some("none")` -> pure-text).
    pub base_shell: Option<String>,
    pub approve_sock: PathBuf,
    pub sandbox: Option<String>,
    /// Optional parent Maildir notified when a spawned background worker exits (`--notify`).
    pub notify_dir: Option<PathBuf>,
    /// Idle timeout in seconds (`0` = stay alive indefinitely; `>0` = exit & fire `--notify` when idle).
    pub idle_timeout_secs: u64,
    /// Optional explicit path to `anix-agent` binary for `approve-wrap` (defaults to `current_exe()`).
    pub self_exe: Option<PathBuf>,
    /// Optional ACP profile (`agy`, `claude`, `codex`, `gemini`, or `.toml` path). When set,
    /// `WorkerHandle::spawn` launches `anix-acp bridge` instead of `anix`.
    pub acp_profile: Option<String>,
    /// Resolved `anix-acp` binary path (used when `acp_profile` is `Some`).
    pub acp_bin: Option<PathBuf>,
    /// Optional existing ACP session ID to resume via `session/load`.
    pub acp_resume_session: Option<String>,
    /// Optional JSONL observation log path for the ACP bridge.
    pub acp_log_path: Option<PathBuf>,
    /// Optional initial ACP mode (`plan`, `default`, `auto`) forwarded via `--mode`.
    pub acp_mode: Option<String>,
    /// Optional shared ACP multiplexer socket hosted by `anix-agent daemon` (`--mux-sock`).
    pub acp_mux_sock: Option<PathBuf>,
    /// Optional local Hive gateway inbox injected as `ANIX_HIVE` into every spawned worker.
    pub hive_inbox: Option<PathBuf>,
    pub host_web_sock: Option<PathBuf>,
    /// True for delegated subagent sessions; suppresses orchestrator MCP injection (1-level depth guard).
    pub is_delegated: bool,
}

/// One background task entry reported by an ACP v2 / async-task trace event.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackgroundTaskEventEntry {
    pub id: String,
    pub kind: String,
    pub title: String,
    pub cmd: String,
    pub cwd: Option<String>,
    pub status: String,
    pub cancellable: bool,
}

/// Typed events streamed asynchronously from a running `anix` worker via `--trace-fd` & stderr.
#[derive(Debug, Clone)]
pub enum WorkerEvent {
    RunStart {
        worker_id: String,
        model: String,
        provider: String,
        shell: String,
        leaf_id: Option<u64>,
        session_usage: Option<TokenUsage>,
        session_cost_usd: Option<f64>,
        context: Option<ContextWatermark>,
        acp_meta: Option<Box<AcpRunStartMeta>>,
    },
    CycleStart {
        worker_id: String,
        cycle_id: u64,
        source: String,
    },
    InboxSteered {
        worker_id: String,
        count: u64,
        message_ids: Vec<String>,
    },
    LlmRequestStart {
        worker_id: String,
    },
    LlmResponse {
        worker_id: String,
        ts: String,
        usage: Option<TokenUsage>,
    },
    ReasoningDelta {
        worker_id: String,
        text: String,
    },
    TextDelta {
        worker_id: String,
        text: String,
    },
    ToolStart {
        worker_id: String,
        tool_call_id: String,
        tool_name: String,
        cmd: String,
        input: Option<String>,
        backgrounded: bool,
        cancellable: bool,
        terminal_id: Option<String>,
    },
    ToolInput {
        worker_id: String,
        tool_call_id: String,
        cmd: Option<String>,
        input: Option<String>,
        backgrounded: bool,
        cancellable: bool,
        terminal_id: Option<String>,
    },
    ToolWaiting {
        worker_id: String,
        tool_call_id: String,
        status: String,
        waiting: bool,
    },
    ToolOutput {
        worker_id: String,
        tool_call_id: String,
        raw_output: String,
    },
    ToolEnd {
        worker_id: String,
        tool_call_id: String,
        turn_id: u64,
        exit_code: i32,
        media_count: u64,
    },
    HoldStarted {
        worker_id: String,
        id: String,
        deadline_sec: u64,
        label: Option<String>,
    },
    HoldReleased {
        worker_id: String,
        id: String,
        reason: String,
    },
    HoldExpired {
        worker_id: String,
        id: String,
        label: Option<String>,
    },
    CompactStart {
        worker_id: String,
        reason: String,
    },
    Compact {
        worker_id: String,
        ts: String,
        reason: String,
        checkpoint_turn: u64,
        leaf_id: Option<u64>,
        compact_usage: Option<TokenUsage>,
        cumulative_usage: Option<TokenUsage>,
        cumulative_cost_usd: Option<f64>,
        context: Option<ContextWatermark>,
    },
    Fold {
        worker_id: String,
        from_turn: u64,
        to_turn: u64,
        summary: String,
    },
    PlanUpdate {
        worker_id: String,
        steps: Vec<PlanStep>,
    },
    SubagentUpdate {
        worker_id: String,
        id: String,
        started: bool,
        pid: Option<u32>,
        agent: String,
        model: String,
        task: String,
        is_async: bool,
        exit_code: Option<i32>,
    },
    BackgroundTasksUpdate {
        worker_id: String,
        state: Option<String>,
        tasks: Vec<BackgroundTaskEventEntry>,
    },
    CycleEnd {
        worker_id: String,
        cycle_id: u64,
        source: String,
        reason: String,
        exit_code: i32,
        turns: u32,
        cycle_usage: Option<TokenUsage>,
        session_usage: Option<TokenUsage>,
        session_cost_usd: Option<f64>,
        context: Option<ContextWatermark>,
        leaf_id: Option<u64>,
    },
    Idle {
        worker_id: String,
        active_holds: u64,
        reason: Option<String>,
    },
    ProviderError {
        worker_id: String,
        code: String,
        message: String,
    },
    Warning {
        worker_id: String,
        message: String,
    },
    ContextUpdate {
        worker_id: String,
        context: ContextWatermark,
    },
    SessionReplay {
        worker_id: String,
        messages: Vec<(String, String)>,
    },
    StderrLine {
        worker_id: String,
        line: String,
    },
    Exited {
        worker_id: String,
        exit_code: i32,
    },
}

impl WorkerEvent {
    pub fn worker_id(&self) -> &str {
        match self {
            Self::RunStart { worker_id, .. }
            | Self::CycleStart { worker_id, .. }
            | Self::InboxSteered { worker_id, .. }
            | Self::LlmRequestStart { worker_id }
            | Self::LlmResponse { worker_id, .. }
            | Self::ReasoningDelta { worker_id, .. }
            | Self::TextDelta { worker_id, .. }
            | Self::ToolStart { worker_id, .. }
            | Self::ToolInput { worker_id, .. }
            | Self::ToolWaiting { worker_id, .. }
            | Self::ToolOutput { worker_id, .. }
            | Self::ToolEnd { worker_id, .. }
            | Self::HoldStarted { worker_id, .. }
            | Self::HoldReleased { worker_id, .. }
            | Self::HoldExpired { worker_id, .. }
            | Self::CompactStart { worker_id, .. }
            | Self::Compact { worker_id, .. }
            | Self::Fold { worker_id, .. }
            | Self::PlanUpdate { worker_id, .. }
            | Self::SubagentUpdate { worker_id, .. }
            | Self::BackgroundTasksUpdate { worker_id, .. }
            | Self::CycleEnd { worker_id, .. }
            | Self::Idle { worker_id, .. }
            | Self::ProviderError { worker_id, .. }
            | Self::Warning { worker_id, .. }
            | Self::ContextUpdate { worker_id, .. }
            | Self::SessionReplay { worker_id, .. }
            | Self::StderrLine { worker_id, .. }
            | Self::Exited { worker_id, .. } => worker_id,
        }
    }
}

/// Worker event tagged with the monotonic `instance_id` of the spawned `anix` process so the UI
/// can safely drop stale trailing events from replaced or intentionally stopped workers.
#[derive(Debug, Clone)]
pub struct WorkerMessage {
    pub instance_id: u64,
    pub event: WorkerEvent,
}

/// Active hold lease tracked by the UI for display in status bar and `/workers`.
#[derive(Debug, Clone)]
pub struct TrackedHold {
    pub id: String,
    pub label: Option<String>,
    pub deadline: Instant,
}

/// Active sub-agent spawned via `asub` and tracked live via `$ANIX_CTL` (`subagent_update`).
#[derive(Debug, Clone)]
pub struct TrackedSubagent {
    pub id: String,
    pub pid: Option<u32>,
    pub agent: String,
    pub model: String,
    pub task: String,
    pub is_async: bool,
    pub started_at: Instant,
}

/// Worker whose child process lives in a remote `anix-agent host` daemon instead of this process.
#[derive(Debug, Clone)]
pub struct RemoteWorker {
    pub client: HostClient,
    pub session_id: String,
}

/// Running `anix --inbox` process handle owned by `anix-agent` (local) or by a host daemon (remote).
#[derive(Debug)]
pub struct WorkerHandle {
    pub instance_id: u64,
    pub spec: WorkerSpec,
    child: Option<Child>,
    child_tree: Option<platform::ChildTreeGuard>,
    remote: Option<RemoteWorker>,
    _owner: Option<Arc<SessionLock>>,
    silenced: Arc<AtomicBool>,
    pub pid: u32,
    pub alive: bool,
    pub busy: bool,
    pub current_model: String,
    pub current_provider: String,
    pub current_leaf: Option<u64>,
    pub context: Option<ContextWatermark>,
    pub session_usage: TokenUsage,
    pub session_cost_usd: Option<f64>,
    pub holds: Vec<TrackedHold>,
}

/// Session root directory (the one holding `main.wal.jsonl` and `inbox/`).
fn session_root_of(spec: &WorkerSpec) -> PathBuf {
    let base = spec
        .wal_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .map(Path::to_path_buf)
        .or_else(|| spec.inbox_dir.parent().map(Path::to_path_buf))
        .unwrap_or_else(|| spec.inbox_dir.clone());
    // Forked branch WALs live under `<session_root>/branches/<branch>.wal.jsonl`.
    if base.file_name().and_then(|s| s.to_str()) == Some("branches")
        && let Some(session_root) = base.parent()
    {
        return session_root.to_path_buf();
    }
    // Background workers live under `<session_root>/workers/<worker_id>/`.
    if let Some(parent) = base.parent()
        && parent.file_name().and_then(|s| s.to_str()) == Some("workers")
        && let Some(session_root) = parent.parent()
    {
        return session_root.to_path_buf();
    }
    base
}

/// Session ID (`s-xxxxxxxx`) as recorded on `WorkerSpec` or derived from the session directory name.
fn session_id_of(spec: &WorkerSpec) -> String {
    let explicit = spec.session_id.trim();
    if !explicit.is_empty() {
        return explicit.to_owned();
    }
    session_root_of(spec)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or_default()
        .to_owned()
}

impl WorkerHandle {
    /// Attach to a worker owned by a remote `anix-agent host` daemon instead of spawning a child.
    ///
    /// The returned handle mirrors the host's raw `--trace-fd` stream into the same
    /// [`WorkerMessage`] channel a local worker would use, so upper layers are unchanged.
    pub fn attach(
        spec: WorkerSpec,
        tx: mpsc::Sender<WorkerMessage>,
        client: HostClient,
    ) -> io::Result<Self> {
        Self::attach_inner(spec, tx, client, true)
    }

    /// Attach to a worker in a session that this client has already subscribed to (avoids
    /// re-sending `ClientCommand::Subscribe` and triggering a redundant `Snapshot`).
    pub fn attach_existing(
        spec: WorkerSpec,
        tx: mpsc::Sender<WorkerMessage>,
        client: HostClient,
    ) -> io::Result<Self> {
        Self::attach_inner(spec, tx, client, false)
    }

    fn attach_inner(
        spec: WorkerSpec,
        _tx: mpsc::Sender<WorkerMessage>,
        client: HostClient,
        send_subscribe: bool,
    ) -> io::Result<Self> {
        let session_id = session_id_of(&spec);
        let instance_id = NEXT_WORKER_INSTANCE.fetch_add(1, Ordering::Relaxed);
        let silenced = Arc::new(AtomicBool::new(false));
        if send_subscribe {
            let _ = client.send(&ClientCommand::Subscribe {
                session_id: session_id.clone(),
                since_seq: None,
                limit_turns: Some(30),
                limit_items: None,
                slim: false,
                view: workbench_proto::TimelineView::Full,
            });
        }

        Ok(Self {
            instance_id,
            spec,
            child: None,
            child_tree: None,
            remote: Some(RemoteWorker { client, session_id }),
            _owner: None,
            silenced,
            pid: 0,
            alive: true,
            busy: false,
            current_model: String::new(),
            current_provider: String::new(),
            current_leaf: None,
            context: None,
            session_usage: TokenUsage::default(),
            session_cost_usd: None,
            holds: Vec::new(),
        })
    }

    /// `true` when the underlying worker runs inside a host daemon rather than this process.
    pub fn is_remote(&self) -> bool {
        self.remote.is_some()
    }

    /// Spawn a persistent `anix --inbox` (or `anix-acp bridge`) child attached to a private OS trace channel.
    pub fn spawn(spec: WorkerSpec, tx: mpsc::Sender<WorkerMessage>) -> io::Result<Self> {
        ensure_maildir(&spec.inbox_dir)?;
        // Exactly one process may own a session's workers; extra frontends must attach instead.
        let owner = match SessionLock::acquire(&session_root_of(&spec), "host") {
            Ok(lock) => Some(lock),
            Err(err) if err.kind() == io::ErrorKind::WouldBlock => {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    err.to_string(),
                ));
            }
            Err(err) => return Err(err),
        };

        let mut cmd = if let Some(ref acp_profile) = spec.acp_profile {
            let acp_bin = spec
                .acp_bin
                .clone()
                .or_else(|| spec.self_exe.clone())
                .unwrap_or_else(env_self_exe);
            let is_standalone_anix_acp = acp_bin
                .file_stem()
                .and_then(|s| s.to_str())
                .is_some_and(|stem| stem.eq_ignore_ascii_case("anix-acp"));
            let mut c = Command::new(&acp_bin);
            c.current_dir(&spec.cwd);
            if !is_standalone_anix_acp {
                c.arg("acp");
            }
            c.args([
                "bridge",
                "--profile",
                acp_profile,
                "--inbox",
                &spec.inbox_dir.display().to_string(),
                "--cwd",
                &spec.cwd.display().to_string(),
                "--approve-ipc",
                &spec.approve_sock.display().to_string(),
                "--worker-id",
                &spec.id,
                "--permission",
                "readonly",
                "--poll-ms",
                "50",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped());

            if let Some(ref model) = spec.model
                && !model.trim().is_empty()
                && model.trim() != "default"
            {
                let bare_model = model
                    .split_once('/')
                    .filter(|(p, _)| p.starts_with("acp:"))
                    .map(|(_, m)| m)
                    .unwrap_or(model.as_str());
                c.args(["--model", bare_model]);
            }
            if let Some(ref effort) = spec.reasoning_effort
                && !effort.trim().is_empty()
                && !effort.trim().eq_ignore_ascii_case("default")
            {
                c.args(["--effort", effort.trim()]);
            }
            if let Some(ref resume_sid) = spec.acp_resume_session
                && !resume_sid.trim().is_empty()
            {
                c.args(["--resume-session", resume_sid]);
            }
            if let Some(ref log_path) = spec.acp_log_path {
                c.args(["--log", &log_path.display().to_string()]);
            }
            if let Some(ref mode) = spec.acp_mode
                && !mode.trim().is_empty()
            {
                c.args(["--mode", mode.trim()]);
            }
            if let Some(ref mux_sock) = spec.acp_mux_sock {
                c.args(["--mux-sock", &mux_sock.display().to_string()]);
            }
            if let Some(ref notify) = spec.notify_dir {
                c.args(["--notify", &notify.display().to_string()]);
            }
            if spec.is_delegated {
                c.arg("--no-mcp");
                c.arg("--no-elicitation");
                c.env("ANIX_ACP_DEPTH", "1");
            }
            c
        } else {
            let mut c = Command::new(&spec.anix_bin);
            let idle_timeout_s = spec.idle_timeout_secs.to_string();
            c.current_dir(&spec.cwd)
                .args([
                    "--inbox",
                    &spec.inbox_dir.display().to_string(),
                    "--idle-timeout",
                    &idle_timeout_s,
                    "--inbox-debounce-ms",
                    "50",
                    "--stderr",
                    "explicit",
                    "-c",
                    &spec.wal_path.display().to_string(),
                ])
                .env("ANIX_TRACE_LEVEL", "wire")
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::piped());

            if let Some(leaf_id) = spec.leaf {
                c.args(["--leaf", &leaf_id.to_string()]);
            }
            if let Some(ref cfg) = spec.config_file {
                c.args(["--config", &cfg.display().to_string()]);
            }
            if let Some(ref model) = spec.model {
                // Q12 guard: never leak an ACP-only model (e.g. `gemini-4-neon`) onto a native `anix` gateway.
                let is_acp_provider = spec
                    .provider
                    .as_deref()
                    .is_some_and(|p| p.starts_with("acp:"));
                if !is_acp_provider && !model.starts_with("acp:") {
                    let target =
                        crate::session::format_provider_model(spec.provider.as_deref(), model);
                    c.args(["--model", &target]);
                }
            }
            if let Some(max_tok) = spec.max_tokens {
                c.args(["--max-tokens", &max_tok.to_string()]);
            }
            if let Some(mt) = spec.max_turns.filter(|&n| n > 0) {
                c.args(["--max-turns", &mt.to_string()]);
            }
            match spec.effort_params {
                Some(ref params) => {
                    for (k, v) in params {
                        c.args(["--param", &format_cli_param(k, v)]);
                    }
                }
                None => {
                    if let Some(ref effort) = spec.reasoning_effort {
                        let eff = effort.trim();
                        if !eff.is_empty() && !eff.eq_ignore_ascii_case("default") {
                            c.args(["--param", &format!("reasoning_effort={eff}")]);
                        }
                    }
                }
            }
            if let Some(ref sb) = spec.sandbox {
                c.arg(format!("--sandbox={sb}"));
            }
            if let Some(ref notify) = spec.notify_dir {
                c.args([
                    "--notify",
                    &notify.display().to_string(),
                    "--notify-id",
                    &spec.id,
                ]);
            }

            // Compose Layer 3 shell wrapper chain unless user requested `shell=none`.
            let base_shell = spec.base_shell.as_deref().unwrap_or("msh");
            if base_shell.eq_ignore_ascii_case("none") {
                c.args(["--shell", "none"]);
            } else {
                let self_exe = spec.self_exe.clone().unwrap_or_else(env_self_exe);
                let shell_chain = format!(
                    "{} approve-wrap --ipc {} --worker-id {} -- {}",
                    workbench_proto::shell_quote(&self_exe.display().to_string()),
                    workbench_proto::shell_quote(&spec.approve_sock.display().to_string()),
                    workbench_proto::shell_quote(&spec.id),
                    base_shell
                );
                c.args(["--shell", &shell_chain]);
            }

            c.arg(&spec.agent_path);
            c
        };

        let session_id = session_id_of(&spec);
        if !session_id.is_empty() {
            cmd.env("ANIX_SESSION_ID", &session_id);
        }
        if let Some(ref hive_inbox) = spec.hive_inbox {
            cmd.env("ANIX_HIVE", hive_inbox);
        }
        if let Some(ref web_sock) = spec.host_web_sock {
            cmd.env("ANIX_HOST_WEB_SOCK", web_sock);
        }

        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            cmd.creation_flags(CREATE_NO_WINDOW);
        }

        let mut prepared_trace = PreparedTrace::prepare(&mut cmd)?;
        let spawn_res = cmd.spawn();
        prepared_trace.after_spawn_close_child_end();

        let mut child = spawn_res?;
        let child_tree = Some(platform::ChildTreeGuard::attach(&child));
        let pid = child.id();
        let instance_id = NEXT_WORKER_INSTANCE.fetch_add(1, Ordering::Relaxed);
        let silenced = Arc::new(AtomicBool::new(false));

        // Spawn trace JSONL reader thread.
        let worker_id_trace = spec.id.clone();
        let tx_trace = tx.clone();
        prepared_trace.start_reader(Arc::clone(&silenced), move |line| {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                return;
            }
            if let Some(event) = parse_trace_line(&worker_id_trace, trimmed) {
                let _ = tx_trace.send(WorkerMessage { instance_id, event });
            }
        });

        // Spawn stderr reader thread for diagnostics & `$ANIX_ERR` output.
        if let Some(stderr_pipe) = child.stderr.take() {
            let worker_id_err = spec.id.clone();
            let tx_err = tx;
            let silenced_err = Arc::clone(&silenced);
            thread::spawn(move || {
                let reader = BufReader::new(stderr_pipe);
                for line_res in reader.lines() {
                    if silenced_err.load(Ordering::Acquire) {
                        break;
                    }
                    let Ok(line) = line_res else { break };
                    if silenced_err.load(Ordering::Acquire) {
                        break;
                    }
                    if !line.trim().is_empty()
                        && tx_err
                            .send(WorkerMessage {
                                instance_id,
                                event: WorkerEvent::StderrLine {
                                    worker_id: worker_id_err.clone(),
                                    line,
                                },
                            })
                            .is_err()
                    {
                        break;
                    }
                }
            });
        }

        Ok(Self {
            instance_id,
            current_model: spec.model.clone().unwrap_or_default(),
            current_provider: spec.provider.clone().unwrap_or_default(),
            current_leaf: spec.leaf,
            spec,
            child: Some(child),
            child_tree,
            remote: None,
            _owner: owner,
            silenced,
            pid,
            alive: true,
            busy: false,
            context: None,
            session_usage: TokenUsage::default(),
            session_cost_usd: None,
            holds: Vec::new(),
        })
    }

    /// Non-blocking check whether the child process has exited unexpectedly.
    pub fn poll_exit(&mut self) -> Option<i32> {
        if let Some(remote) = &self.remote {
            if !remote.client.is_alive() {
                let was_alive = self.alive;
                self.alive = false;
                self.busy = false;
                return was_alive.then_some(0);
            }
            return None;
        }
        let child = self.child.as_mut()?;
        match child.try_wait() {
            Ok(Some(st)) => {
                let was_alive = self.alive;
                let was_silenced = self.silenced.load(Ordering::Acquire);
                self.alive = false;
                self.busy = false;
                self.child = None;
                if was_alive && !was_silenced {
                    Some(st.code().unwrap_or(1))
                } else {
                    None
                }
            }
            _ => None,
        }
    }

    /// Deliver a user prompt atomically to this worker's Maildir inbox (`tmp -> fsync -> new`).
    pub fn send_prompt(&mut self, text: &str, from: &str) -> io::Result<String> {
        self.send_prompt_with_delivery_and_media(
            text,
            from,
            &[],
            workbench_proto::PromptDelivery::Queue,
        )
    }

    /// Deliver a user prompt with optional local image attachments (`Anix-Media: <mime> <path>`).
    pub fn send_prompt_with_media(
        &mut self,
        text: &str,
        from: &str,
        media: &[(String, PathBuf)],
    ) -> io::Result<String> {
        self.send_prompt_with_delivery_and_media(
            text,
            from,
            media,
            workbench_proto::PromptDelivery::Queue,
        )
    }

    /// Deliver a user prompt with explicit Queue vs Steer delivery semantics and optional local media.
    pub fn send_prompt_with_delivery_and_media(
        &mut self,
        text: &str,
        from: &str,
        media: &[(String, PathBuf)],
        delivery: workbench_proto::PromptDelivery,
    ) -> io::Result<String> {
        self.send_prompt_with_reply_media_and_id(text, from, None, media, delivery, None)
    }

    /// Deliver a prompt with explicit Queue vs Steer delivery, optional media, and an optional
    /// caller-supplied `Anix-Message-Id` (for Layer 1 WAL crash-dedup & idempotent workflow turns).
    pub fn send_prompt_with_delivery_media_and_id(
        &mut self,
        text: &str,
        from: &str,
        media: &[(String, PathBuf)],
        delivery: workbench_proto::PromptDelivery,
        explicit_message_id: Option<&str>,
    ) -> io::Result<String> {
        self.send_prompt_with_reply_media_and_id(
            text,
            from,
            None,
            media,
            delivery,
            explicit_message_id,
        )
    }

    /// Promote pending queued prompt(s) in this worker's inbox to immediate native steering.
    /// When `message_id` is `Some`, steers only that specific queued message; when `None`, steers all queued messages.
    pub fn send_steer_queued(&mut self, message_id: Option<&str>) -> io::Result<()> {
        let target_id = message_id
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        if let Some(remote) = &self.remote {
            remote
                .client
                .send(&ClientCommand::SteerQueued {
                    session_id: remote.session_id.clone(),
                    worker_id: Some(self.spec.id.clone()),
                    message_id: target_id,
                })
                .map_err(|e| io::Error::other(format!("host daemon steer_queued failed: {e}")))?;
            return Ok(());
        }
        let env = MaildirEnvelope {
            headers: MaildirHeaders {
                message_id: Some(format!("steer_{}", Uuid::new_v4().simple())),
                from: Some("anix-agent".into()),
                control: Some("steer_queued".into()),
                ..Default::default()
            },
            body: target_id.unwrap_or_default(),
        };
        deliver_maildir_raw(&self.spec.inbox_dir, &env.format()).map(|_| ())
    }

    /// Remove ONE specific unread queued prompt from `<inbox>/new/` by its `Anix-Message-Id`.
    pub fn remove_queued_inbox_prompt(&self, message_id: &str) -> bool {
        let target = message_id.trim();
        if self.remote.is_some() || target.is_empty() {
            return false;
        }
        let new_dir = self.spec.inbox_dir.join("new");
        let Ok(entries) = std::fs::read_dir(&new_dir) else {
            return false;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_file() {
                continue;
            }
            let matches = std::fs::read_to_string(&path).ok().is_some_and(|raw| {
                raw.lines().take_while(|l| !l.trim().is_empty()).any(|l| {
                    let lower = l.to_ascii_lowercase();
                    lower.starts_with("anix-message-id:")
                        && l["anix-message-id:".len()..].trim() == target
                })
            });
            if matches && std::fs::remove_file(&path).is_ok() {
                return true;
            }
        }
        false
    }

    /// Remove unread prompt envelopes (and stray `steer_queued` controls) from `<inbox>/new/`
    /// when stopping an active turn, while preserving `Anix-Control: set_config`.
    pub fn discard_queued_inbox_prompts(&self) -> usize {
        if self.remote.is_some() {
            return 0;
        }
        let new_dir = self.spec.inbox_dir.join("new");
        let Ok(entries) = std::fs::read_dir(&new_dir) else {
            return 0;
        };
        let mut removed = 0usize;
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_file() {
                continue;
            }
            let keep_control = std::fs::read_to_string(&path).ok().is_some_and(|raw| {
                raw.lines().take_while(|l| !l.trim().is_empty()).any(|l| {
                    let lower = l.to_ascii_lowercase();
                    lower.starts_with("anix-control:")
                        && lower["anix-control:".len()..].trim() == "set_config"
                })
            });
            if !keep_control && std::fs::remove_file(&path).is_ok() {
                removed += 1;
            }
        }
        removed
    }

    /// Stash all unread non-control prompt envelopes out of `<inbox>/new/` in FIFO filename order
    /// (leaving `Anix-Control: set_config` intact and removing stray `steer_queued` signals).
    /// Used when an ACP permission-pool switch is pending so the outgoing worker cannot execute
    /// queued prompts under the wrong permission pool.
    pub fn stash_queued_inbox_prompts(&self) -> Vec<(Option<String>, String)> {
        if self.remote.is_some() {
            return Vec::new();
        }
        let new_dir = self.spec.inbox_dir.join("new");
        let Ok(entries) = std::fs::read_dir(&new_dir) else {
            return Vec::new();
        };
        let mut paths: Vec<PathBuf> = entries
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.is_file())
            .collect();
        paths.sort();

        let mut stashed = Vec::new();
        for path in paths {
            let Ok(raw) = std::fs::read_to_string(&path) else {
                continue;
            };
            let mut control: Option<String> = None;
            let mut msg_id: Option<String> = None;
            for line in raw.lines().take_while(|l| !l.trim().is_empty()) {
                let lower = line.to_ascii_lowercase();
                if lower.starts_with("anix-control:") {
                    control = Some(line["anix-control:".len()..].trim().to_ascii_lowercase());
                } else if lower.starts_with("anix-message-id:") {
                    let val = line["anix-message-id:".len()..].trim();
                    if !val.is_empty() {
                        msg_id = Some(val.to_owned());
                    }
                }
            }
            match control.as_deref() {
                Some("set_config") => continue,
                Some("steer_queued") => {
                    let _ = std::fs::remove_file(&path);
                }
                _ => {
                    if std::fs::remove_file(&path).is_ok() {
                        stashed.push((msg_id, raw));
                    }
                }
            }
        }
        stashed
    }

    /// Format a prompt Maildir envelope without writing it to disk (used to hold queued prompts
    /// in memory while an ACP permission-pool respawn is pending).
    pub fn format_prompt_maildir(
        text: &str,
        from: &str,
        reply_to: Option<&Path>,
        media: &[(String, PathBuf)],
        delivery: workbench_proto::PromptDelivery,
    ) -> (String, String) {
        Self::format_prompt_maildir_with_id(text, from, reply_to, media, delivery, None)
    }

    /// Same as [`Self::format_prompt_maildir`], optionally honoring a caller-supplied `Anix-Message-Id`.
    pub fn format_prompt_maildir_with_id(
        text: &str,
        from: &str,
        reply_to: Option<&Path>,
        media: &[(String, PathBuf)],
        delivery: workbench_proto::PromptDelivery,
        explicit_message_id: Option<&str>,
    ) -> (String, String) {
        let msg_id = explicit_message_id
            .map(str::trim)
            .filter(|s| !s.is_empty() && !s.contains(['\r', '\n']))
            .map(str::to_owned)
            .unwrap_or_else(|| format!("ui_{}", Uuid::new_v4().simple()));
        let mut extra_headers = std::collections::BTreeMap::new();
        extra_headers.insert(
            "delivery".to_owned(),
            match delivery {
                workbench_proto::PromptDelivery::Queue => "queue".to_owned(),
                workbench_proto::PromptDelivery::Steer => "steer".to_owned(),
            },
        );
        let env = MaildirEnvelope {
            headers: MaildirHeaders {
                message_id: Some(msg_id.clone()),
                reply_to: reply_to.map(|p| p.display().to_string()),
                from: Some(from.to_owned()),
                extra: extra_headers,
                ..Default::default()
            },
            body: text.to_owned(),
        };
        let encoded = if media.is_empty() {
            env.format()
        } else {
            let mut extra = String::new();
            for (mime, path) in media {
                extra.push_str("Anix-Media: ");
                extra.push_str(mime.trim());
                extra.push(' ');
                extra.push_str(&path.display().to_string().replace(['\r', '\n'], " "));
                extra.push('\n');
            }
            let base = env.format();
            if let Some((hdrs, body)) = base.split_once("\n\n") {
                format!("{hdrs}\n{extra}\n{body}")
            } else {
                format!("{extra}\n{base}")
            }
        };
        (msg_id, encoded)
    }

    /// Re-deliver a previously stashed raw Maildir prompt envelope into `<inbox>/new/`.
    pub fn redeliver_raw_maildir(&mut self, raw: &str) -> io::Result<()> {
        if self.remote.is_some() {
            return Ok(());
        }
        deliver_maildir_raw(&self.spec.inbox_dir, raw)?;
        self.busy = true;
        Ok(())
    }

    /// Deliver a prompt with an optional `Anix-Reply-To` Maildir path.
    pub fn send_prompt_with_reply_to(
        &mut self,
        text: &str,
        from: &str,
        reply_to: Option<&Path>,
    ) -> io::Result<String> {
        self.send_prompt_with_reply_media_and_id(
            text,
            from,
            reply_to,
            &[],
            workbench_proto::PromptDelivery::Queue,
            None,
        )
    }

    fn send_prompt_with_reply_media_and_id(
        &mut self,
        text: &str,
        from: &str,
        reply_to: Option<&Path>,
        media: &[(String, PathBuf)],
        delivery: workbench_proto::PromptDelivery,
        explicit_message_id: Option<&str>,
    ) -> io::Result<String> {
        if let Some(remote) = &self.remote {
            let msg_id = explicit_message_id
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .unwrap_or_else(|| format!("ui_{}", Uuid::new_v4().simple()));
            remote
                .client
                .send(&ClientCommand::SendPrompt {
                    session_id: remote.session_id.clone(),
                    worker_id: Some(self.spec.id.clone()),
                    text: text.to_owned(),
                    media_ids: Vec::new(),
                    local_media: media.to_vec(),
                    delivery,
                    visual_ui: None,
                    client_message_id: Some(msg_id.clone()),
                })
                .map_err(|e| io::Error::other(format!("host daemon send failed: {e}")))?;
            self.busy = true;
            return Ok(msg_id);
        }
        let (msg_id, encoded) = Self::format_prompt_maildir_with_id(
            text,
            from,
            reply_to,
            media,
            delivery,
            explicit_message_id,
        );
        deliver_maildir_raw(&self.spec.inbox_dir, &encoded)?;
        self.busy = true;
        Ok(msg_id)
    }

    /// Trigger online context compaction via Maildir control header (`Anix-Control: compact`).
    pub fn send_compact(&mut self) -> io::Result<()> {
        if let Some(remote) = &self.remote {
            remote
                .client
                .send(&ClientCommand::Compact {
                    session_id: remote.session_id.clone(),
                    worker_id: Some(self.spec.id.clone()),
                })
                .map_err(|e| io::Error::other(format!("host daemon compact failed: {e}")))?;
            self.busy = true;
            return Ok(());
        }
        let env = MaildirEnvelope {
            headers: MaildirHeaders {
                message_id: Some(format!("ctl_{}", Uuid::new_v4().simple())),
                from: Some("anix-agent".into()),
                control: Some("compact".into()),
                ..Default::default()
            },
            body: String::new(),
        };
        deliver_maildir_atomic(&self.spec.inbox_dir, &env)?;
        self.busy = true;
        Ok(())
    }

    /// Deliver an out-of-band control envelope (`Anix-Control: <control>`) to a live worker
    /// without marking it busy (used e.g. for ACP live `set_config` hot-switching).
    pub fn send_control(&self, control: &str, body: &str) -> io::Result<()> {
        if self.remote.is_some() {
            return Ok(());
        }
        let env = MaildirEnvelope {
            headers: MaildirHeaders {
                message_id: Some(format!("ctl_{}", Uuid::new_v4().simple())),
                from: Some("anix-agent".into()),
                control: Some(control.to_owned()),
                ..Default::default()
            },
            body: body.to_owned(),
        };
        deliver_maildir_atomic(&self.spec.inbox_dir, &env)?;
        Ok(())
    }

    /// Gracefully stop the worker (`Interrupt` or `Terminate` -> up to 3.5s grace -> kill).
    pub fn stop(&mut self, sig: StopSignal) {
        // Silence trace/stderr forwarding BEFORE signaling so intentional restarts never leak a
        // trailing `run_end` (`exit=143`) into the UI or corrupt a newly spawned replacement.
        self.silenced.store(true, Ordering::SeqCst);
        if self.remote.is_some() {
            // Host-owned worker: detach locally without disturbing the running turn.
            self.alive = false;
            self.busy = false;
            return;
        }
        let Some(mut child) = self.child.take() else {
            self.alive = false;
            self.busy = false;
            return;
        };
        platform::signal_pid(child.id(), sig);
        if let Some(ref tree) = self.child_tree {
            tree.terminate();
        }
        let deadline = Instant::now() + Duration::from_millis(3500);
        loop {
            match child.try_wait() {
                Ok(Some(_)) => break,
                Ok(None) if Instant::now() < deadline => {
                    thread::sleep(Duration::from_millis(20));
                }
                _ => {
                    let _ = child.kill();
                    let _ = child.wait();
                    break;
                }
            }
        }
        self.child_tree = None;
        self.alive = false;
        self.busy = false;
    }
}

impl Drop for WorkerHandle {
    fn drop(&mut self) {
        self.stop(StopSignal::Terminate);
    }
}

#[cfg(test)]
impl WorkerHandle {
    pub(crate) fn mock_for_test(instance_id: u64, dir: &Path) -> Self {
        Self {
            instance_id,
            spec: WorkerSpec {
                id: "main".into(),
                session_id: String::new(),
                anix_bin: PathBuf::from("anix"),
                agent_path: dir.join("default.agent"),
                cwd: dir.to_path_buf(),
                wal_path: dir.join("main.wal.jsonl"),
                inbox_dir: dir.join("inbox"),
                leaf: None,
                config_file: None,
                provider: Some("acp:agy".into()),
                model: Some("gemini-3".into()),
                max_tokens: None,
                max_turns: None,
                reasoning_effort: None,
                effort_params: None,
                base_shell: None,
                approve_sock: dir.join("approve.sock"),
                sandbox: None,
                notify_dir: None,
                idle_timeout_secs: 0,
                self_exe: None,
                acp_profile: Some("agy".into()),
                acp_bin: None,
                acp_resume_session: None,
                acp_log_path: None,
                acp_mode: None,
                acp_mux_sock: None,
                hive_inbox: None,
                host_web_sock: None,
                is_delegated: false,
            },
            child: None,
            child_tree: None,
            remote: None,
            _owner: None,
            silenced: Arc::new(AtomicBool::new(false)),
            pid: 0,
            alive: true,
            busy: false,
            current_model: "gemini-3".into(),
            current_provider: "acp:agy".into(),
            current_leaf: None,
            context: None,
            session_usage: TokenUsage::default(),
            session_cost_usd: None,
            holds: Vec::new(),
        }
    }
}

/// Invoke `anix fork <src_wal> [--leaf <id>] -o <dst_wal>` via Layer 1 CLI.
pub fn run_anix_fork(
    anix_bin: &Path,
    src_wal: &Path,
    leaf: Option<u64>,
    dst_wal: &Path,
) -> io::Result<String> {
    let mut cmd = Command::new(anix_bin);
    cmd.arg("fork").arg(src_wal);
    if let Some(lid) = leaf {
        cmd.args(["--leaf", &lid.to_string()]);
    }
    cmd.arg("-o").arg(dst_wal);
    let out = cmd.output()?;
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).trim().to_owned())
    } else {
        Err(io::Error::other(
            String::from_utf8_lossy(&out.stderr).trim().to_owned(),
        ))
    }
}

/// Atomically deliver a [`MaildirEnvelope`] into `<dir>/new/`.
pub fn deliver_maildir_atomic(dir: &Path, envelope: &MaildirEnvelope) -> io::Result<String> {
    deliver_maildir_raw(dir, &envelope.format())
}

fn deliver_maildir_raw(dir: &Path, encoded: &str) -> io::Result<String> {
    workbench_proto::deliver_maildir_bytes(dir, "msg", encoded.as_bytes())
}

pub fn ensure_maildir(dir: &Path) -> io::Result<()> {
    workbench_proto::ensure_maildir(dir)
}

fn parse_trace_line(worker_id: &str, line: &str) -> Option<WorkerEvent> {
    let env: TraceEnvelope = serde_json::from_str(line).ok()?;
    let wid = worker_id.to_owned();
    let f = &env.fields;
    match env.event_type.as_str() {
        "run_start" => Some(WorkerEvent::RunStart {
            worker_id: wid,
            model: str_field(f.get("model")),
            provider: str_field(f.get("provider")),
            shell: str_field(f.get("shell")),
            leaf_id: f.get("leaf_id").and_then(Value::as_u64),
            session_usage: f
                .get("session_usage")
                .and_then(|v| serde_json::from_value::<TokenUsage>(v.clone()).ok()),
            session_cost_usd: f
                .get("session_usage")
                .and_then(|v| v.get("cost"))
                .and_then(Value::as_f64)
                .filter(|v| v.is_finite() && *v >= 0.0),
            context: f
                .get("context")
                .and_then(|v| serde_json::from_value::<ContextWatermark>(v.clone()).ok()),
            acp_meta: {
                let session_id = f
                    .get("acp_session_id")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .map(ToOwned::to_owned);
                let available_models: Vec<String> = f
                    .get("available_models")
                    .and_then(Value::as_array)
                    .map(|arr| {
                        arr.iter()
                            .filter_map(|v| v.as_str().map(ToOwned::to_owned))
                            .collect()
                    })
                    .unwrap_or_default();
                let model_options: Vec<workbench_proto::ModelOptionInfo> = f
                    .get("model_options")
                    .and_then(|v| serde_json::from_value(v.clone()).ok())
                    .unwrap_or_default();
                let thought_level = f
                    .get("thought_level")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .map(ToOwned::to_owned);
                let thought_config_id = f
                    .get("thought_config_id")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .map(ToOwned::to_owned);
                let available_thought_levels: Vec<String> = f
                    .get("available_thought_levels")
                    .and_then(Value::as_array)
                    .map(|arr| {
                        arr.iter()
                            .filter_map(|v| v.as_str().map(ToOwned::to_owned))
                            .collect()
                    })
                    .unwrap_or_default();
                let mode_config_id = f
                    .get("mode_config_id")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .map(ToOwned::to_owned);
                let active_mode = f
                    .get("active_mode")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .map(ToOwned::to_owned);
                let mode_options: Vec<workbench_proto::ModeOptionInfo> = f
                    .get("mode_options")
                    .and_then(|v| serde_json::from_value(v.clone()).ok())
                    .unwrap_or_default();
                let supports_load_session = f
                    .get("supports_load_session")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let supports_native_steer = f
                    .get("supports_native_steer")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let supports_fork = f
                    .get("supports_fork")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let available_commands: Vec<String> = f
                    .get("available_commands")
                    .and_then(Value::as_array)
                    .map(|arr| {
                        arr.iter()
                            .filter_map(|v| v.as_str().map(ToOwned::to_owned))
                            .collect()
                    })
                    .unwrap_or_default();
                let acp_pid = f.get("acp_pid").and_then(Value::as_u64).map(|p| p as u32);
                if session_id.is_some()
                    || acp_pid.is_some()
                    || !available_models.is_empty()
                    || !model_options.is_empty()
                    || thought_level.is_some()
                    || thought_config_id.is_some()
                    || !available_thought_levels.is_empty()
                    || mode_config_id.is_some()
                    || active_mode.is_some()
                    || !mode_options.is_empty()
                    || supports_load_session
                    || supports_native_steer
                    || supports_fork
                    || !available_commands.is_empty()
                {
                    Some(Box::new(AcpRunStartMeta {
                        session_id,
                        acp_pid,
                        available_models,
                        model_options,
                        thought_level,
                        thought_config_id,
                        available_thought_levels,
                        mode_config_id,
                        active_mode,
                        mode_options,
                        supports_load_session,
                        supports_native_steer,
                        supports_fork,
                        available_commands,
                    }))
                } else {
                    None
                }
            },
        }),
        "cycle_start" => Some(WorkerEvent::CycleStart {
            worker_id: wid,
            cycle_id: f.get("cycle_id").and_then(Value::as_u64).unwrap_or(0),
            source: str_field(f.get("source")),
        }),
        "inbox_steered" => Some(WorkerEvent::InboxSteered {
            worker_id: wid,
            count: f.get("count").and_then(Value::as_u64).unwrap_or(1),
            message_ids: f
                .get("message_ids")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned)
                        .collect()
                })
                .unwrap_or_default(),
        }),
        "llm_request_start" => Some(WorkerEvent::LlmRequestStart { worker_id: wid }),
        "llm_response" => Some(WorkerEvent::LlmResponse {
            worker_id: wid,
            ts: env.ts,
            usage: f
                .get("usage")
                .and_then(|v| serde_json::from_value::<TokenUsage>(v.clone()).ok()),
        }),
        "reasoning_delta" => Some(WorkerEvent::ReasoningDelta {
            worker_id: wid,
            text: str_field(f.get("text")),
        }),
        "text_delta" => Some(WorkerEvent::TextDelta {
            worker_id: wid,
            text: str_field(f.get("text")),
        }),
        "tool_start" => Some(WorkerEvent::ToolStart {
            worker_id: wid,
            tool_call_id: str_field(f.get("tool_call_id")),
            tool_name: str_field(f.get("tool_name")),
            cmd: str_field(f.get("cmd")),
            input: f
                .get("input")
                .and_then(Value::as_str)
                .map(str::to_owned)
                .filter(|s| !s.is_empty()),
            backgrounded: f
                .get("backgrounded")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            cancellable: f
                .get("cancellable")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            terminal_id: f
                .get("terminal_id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned),
        }),
        "tool_input" => Some(WorkerEvent::ToolInput {
            worker_id: wid,
            tool_call_id: str_field(f.get("tool_call_id")),
            cmd: f
                .get("cmd")
                .and_then(Value::as_str)
                .map(str::to_owned)
                .filter(|s| !s.is_empty()),
            input: f
                .get("input")
                .and_then(Value::as_str)
                .map(str::to_owned)
                .filter(|s| !s.is_empty()),
            backgrounded: f
                .get("backgrounded")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            cancellable: f
                .get("cancellable")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            terminal_id: f
                .get("terminal_id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned),
        }),
        "tool_waiting" => Some(WorkerEvent::ToolWaiting {
            worker_id: wid,
            tool_call_id: str_field(f.get("tool_call_id")),
            status: str_field(f.get("status")),
            waiting: f.get("waiting").and_then(Value::as_bool).unwrap_or(true),
        }),
        "wire_shell_output" => Some(WorkerEvent::ToolOutput {
            worker_id: wid,
            tool_call_id: str_field(f.get("tool_call_id")),
            raw_output: str_field(f.get("raw_output")),
        }),
        "tool_end" => Some(WorkerEvent::ToolEnd {
            worker_id: wid,
            tool_call_id: str_field(f.get("tool_call_id")),
            turn_id: f.get("turn_id").and_then(Value::as_u64).unwrap_or(0),
            exit_code: f.get("exit_code").and_then(Value::as_i64).unwrap_or(0) as i32,
            media_count: f.get("media_count").and_then(Value::as_u64).unwrap_or(0),
        }),
        "hold_started" => Some(WorkerEvent::HoldStarted {
            worker_id: wid,
            id: str_field(f.get("id")),
            deadline_sec: f.get("deadline_sec").and_then(Value::as_u64).unwrap_or(600),
            label: f
                .get("label")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned),
        }),
        "hold_released" => Some(WorkerEvent::HoldReleased {
            worker_id: wid,
            id: str_field(f.get("id")),
            reason: str_field(f.get("reason")),
        }),
        "hold_expired" => Some(WorkerEvent::HoldExpired {
            worker_id: wid,
            id: str_field(f.get("id")),
            label: f
                .get("label")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned),
        }),
        "compact_start" => Some(WorkerEvent::CompactStart {
            worker_id: wid,
            reason: str_field(f.get("reason")),
        }),
        "compact" => Some(WorkerEvent::Compact {
            worker_id: wid,
            ts: env.ts,
            reason: str_field(f.get("reason")),
            checkpoint_turn: f
                .get("checkpoint_turn")
                .and_then(Value::as_u64)
                .unwrap_or(0),
            leaf_id: f.get("leaf_id").and_then(Value::as_u64),
            compact_usage: f
                .get("compact_usage")
                .and_then(|v| serde_json::from_value::<TokenUsage>(v.clone()).ok()),
            cumulative_usage: f
                .get("cumulative_usage")
                .and_then(|v| serde_json::from_value::<TokenUsage>(v.clone()).ok()),
            cumulative_cost_usd: f
                .get("cumulative_usage")
                .and_then(|v| v.get("cost"))
                .and_then(Value::as_f64)
                .filter(|v| v.is_finite() && *v >= 0.0),
            context: f
                .get("context")
                .and_then(|v| serde_json::from_value::<ContextWatermark>(v.clone()).ok()),
        }),
        "fold" => Some(WorkerEvent::Fold {
            worker_id: wid,
            from_turn: f.get("from_turn").and_then(Value::as_u64).unwrap_or(0),
            to_turn: f.get("to_turn").and_then(Value::as_u64).unwrap_or(0),
            summary: str_field(f.get("summary")),
        }),
        "plan_update" => {
            let steps = f
                .get("steps")
                .and_then(|v| serde_json::from_value::<Vec<PlanStep>>(v.clone()).ok())
                .unwrap_or_default();
            Some(WorkerEvent::PlanUpdate {
                worker_id: wid,
                steps,
            })
        }
        "subagent_update" => {
            let id = str_field(f.get("id"));
            if id.is_empty() {
                return None;
            }
            let status_str = str_field(f.get("status"));
            let started = !status_str.eq_ignore_ascii_case("finished");
            Some(WorkerEvent::SubagentUpdate {
                worker_id: wid,
                id,
                started,
                pid: f.get("child_pid").and_then(Value::as_u64).map(|p| p as u32),
                agent: str_field(f.get("child_agent")),
                model: str_field(f.get("model")),
                task: str_field(f.get("task")),
                is_async: f.get("is_async").and_then(Value::as_bool).unwrap_or(false),
                exit_code: f.get("exit_code").and_then(Value::as_i64).map(|c| c as i32),
            })
        }
        "background_tasks_update" => {
            let state = f
                .get("state")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
            let tasks = f
                .get("tasks")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(|item| {
                            let id = item.get("id").and_then(Value::as_str)?.trim();
                            if id.is_empty() {
                                return None;
                            }
                            Some(BackgroundTaskEventEntry {
                                id: id.to_owned(),
                                kind: item
                                    .get("kind")
                                    .and_then(Value::as_str)
                                    .unwrap_or("async_task")
                                    .to_owned(),
                                title: item
                                    .get("title")
                                    .and_then(Value::as_str)
                                    .unwrap_or(id)
                                    .to_owned(),
                                cmd: item
                                    .get("cmd")
                                    .and_then(Value::as_str)
                                    .unwrap_or("")
                                    .to_owned(),
                                cwd: item.get("cwd").and_then(Value::as_str).map(str::to_owned),
                                status: item
                                    .get("status")
                                    .and_then(Value::as_str)
                                    .unwrap_or("running")
                                    .to_owned(),
                                cancellable: item
                                    .get("cancellable")
                                    .and_then(Value::as_bool)
                                    .unwrap_or(false),
                            })
                        })
                        .collect()
                })
                .unwrap_or_default();
            Some(WorkerEvent::BackgroundTasksUpdate {
                worker_id: wid,
                state,
                tasks,
            })
        }
        "cycle_end" => Some(WorkerEvent::CycleEnd {
            worker_id: wid,
            cycle_id: f.get("cycle_id").and_then(Value::as_u64).unwrap_or(0),
            source: str_field(f.get("source")),
            reason: str_field(f.get("reason")),
            exit_code: f.get("exit_code").and_then(Value::as_i64).unwrap_or(0) as i32,
            turns: f.get("turns").and_then(Value::as_u64).unwrap_or(0) as u32,
            cycle_usage: f
                .get("cycle_usage")
                .and_then(|v| serde_json::from_value::<TokenUsage>(v.clone()).ok()),
            session_usage: f
                .get("session_usage")
                .and_then(|v| serde_json::from_value::<TokenUsage>(v.clone()).ok()),
            session_cost_usd: f
                .get("session_usage")
                .and_then(|v| v.get("cost"))
                .and_then(Value::as_f64)
                .filter(|v| v.is_finite() && *v >= 0.0),
            context: f
                .get("context")
                .and_then(|v| serde_json::from_value::<ContextWatermark>(v.clone()).ok()),
            leaf_id: f.get("leaf_id").and_then(Value::as_u64),
        }),
        "idle" => Some(WorkerEvent::Idle {
            worker_id: wid,
            active_holds: f.get("active_holds").and_then(Value::as_u64).unwrap_or(0),
            reason: f
                .get("reason")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned),
        }),
        "provider_error" => Some(WorkerEvent::ProviderError {
            worker_id: wid,
            code: str_field(f.get("code")),
            message: str_field(f.get("message")),
        }),
        "warning" => Some(WorkerEvent::Warning {
            worker_id: wid,
            message: str_field(f.get("message")),
        }),
        "context_update" => {
            let context = f
                .get("context")
                .and_then(|v| serde_json::from_value::<ContextWatermark>(v.clone()).ok())?;
            Some(WorkerEvent::ContextUpdate {
                worker_id: wid,
                context,
            })
        }
        "session_replay" => {
            let messages: Vec<(String, String)> = f
                .get("messages")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(|m| {
                            let role = m.get("role")?.as_str()?.to_owned();
                            let text = m.get("text")?.as_str()?.to_owned();
                            Some((role, text))
                        })
                        .collect()
                })
                .unwrap_or_default();
            if messages.is_empty() {
                return None;
            }
            Some(WorkerEvent::SessionReplay {
                worker_id: wid,
                messages,
            })
        }
        "run_end" => Some(WorkerEvent::Exited {
            worker_id: wid,
            exit_code: f.get("exit_code").and_then(Value::as_i64).unwrap_or(0) as i32,
        }),
        _ => None,
    }
}

fn str_field(v: Option<&Value>) -> String {
    v.and_then(Value::as_str).unwrap_or("").to_owned()
}

fn env_self_exe() -> PathBuf {
    std::env::current_exe().unwrap_or_else(|_| PathBuf::from("anix-agent"))
}

fn format_cli_param(key: &str, val: &Value) -> String {
    if let Value::String(s) = val
        && !s.is_empty()
        && !matches!(s.as_str(), "true" | "false" | "null")
        && !s.as_bytes()[0].is_ascii_digit()
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
    {
        return format!("{key}={s}");
    }
    let encoded = serde_json::to_string(val).unwrap_or_else(|_| "null".into());
    format!("{key}={encoded}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_ephemeral_plan_update_trace_event() {
        let raw = r#"{"v":1,"ts":"2026-11-28T00:00:00Z","pid":123,"ppid":100,"agent":"anix-agent","type":"plan_update","steps":[{"title":"Inspect","status":"done"},{"title":"Implement","status":"in_progress"},{"title":"Verify","status":"pending"}]}"#;
        let ev = parse_trace_line("main", raw).expect("parse plan_update");
        match ev {
            WorkerEvent::PlanUpdate { worker_id, steps } => {
                assert_eq!(worker_id, "main");
                assert_eq!(steps.len(), 3);
                assert_eq!(steps[0].status, PlanStepStatus::Done);
                assert_eq!(steps[1].title, "Implement");
                assert_eq!(steps[1].status, PlanStepStatus::InProgress);
                assert_eq!(steps[2].status, PlanStepStatus::Pending);
            }
            other => panic!("unexpected event: {other:?}"),
        }

        let sub_raw = r#"{"v":1,"ts":"2026-11-28T00:00:00Z","pid":123,"ppid":100,"agent":"anix-agent","type":"subagent_update","id":"sub-1a2b","status":"started","child_pid":4242,"child_agent":"default.agent","model":"ds/deepseek-v4.1","task":"check time","is_async":true}"#;
        let sub_ev = parse_trace_line("main", sub_raw).expect("parse subagent_update");
        match sub_ev {
            WorkerEvent::SubagentUpdate {
                worker_id,
                id,
                started,
                pid,
                model,
                task,
                is_async,
                ..
            } => {
                assert_eq!(worker_id, "main");
                assert_eq!(id, "sub-1a2b");
                assert!(started);
                assert_eq!(pid, Some(4242));
                assert_eq!(model, "ds/deepseek-v4.1");
                assert_eq!(task, "check time");
                assert!(is_async);
            }
            other => panic!("unexpected event: {other:?}"),
        }
    }

    #[test]
    fn parses_llm_request_start_and_response_trace_events() {
        let req_raw = r#"{"v":1,"ts":"2026-11-30T03:00:00Z","pid":123,"ppid":100,"agent":"anix","type":"llm_request_start","provider":"openai-responses","model":"deepseek-v4.1-flash","attempt":1,"messages":4}"#;
        match parse_trace_line("main", req_raw).expect("parse llm_request_start") {
            WorkerEvent::LlmRequestStart { worker_id } => assert_eq!(worker_id, "main"),
            other => panic!("unexpected event: {other:?}"),
        }

        let resp_raw = r#"{"v":1,"ts":"2026-11-30T03:00:02Z","pid":123,"ppid":100,"agent":"anix","type":"llm_response","provider":"openai-responses","finish_reason":"tool_calls","tool_calls":1,"usage":{"input_tokens":1200,"output_tokens":180,"cached_input_tokens":800}}"#;
        match parse_trace_line("main", resp_raw).expect("parse llm_response") {
            WorkerEvent::LlmResponse {
                worker_id,
                ts,
                usage,
            } => {
                assert_eq!(worker_id, "main");
                assert_eq!(ts, "2026-11-30T03:00:02Z");
                let u = usage.expect("usage present");
                assert_eq!(u.input_tokens, 1200);
                assert_eq!(u.output_tokens, 180);
            }
            other => panic!("unexpected event: {other:?}"),
        }
    }

    #[test]
    fn parses_acp_session_replay_trace_event() {
        let raw = r#"{"v":1,"ts":"2026-12-06T02:41:10Z","pid":57952,"ppid":57951,"agent":"acp:agy","type":"session_replay","messages":[{"role":"user","text":"hello"},{"role":"assistant","text":"world"}]}"#;
        match parse_trace_line("main", raw).expect("parse session_replay") {
            WorkerEvent::SessionReplay {
                worker_id,
                messages,
            } => {
                assert_eq!(worker_id, "main");
                assert_eq!(
                    messages,
                    vec![
                        ("user".to_owned(), "hello".to_owned()),
                        ("assistant".to_owned(), "world".to_owned()),
                    ]
                );
            }
            other => panic!("unexpected event: {other:?}"),
        }
    }

    #[test]
    fn parses_compact_start_and_idle_reason_trace_events() {
        let start_raw = r#"{"v":1,"ts":"2026-12-13T12:36:32Z","pid":123,"ppid":100,"agent":"anix","type":"compact_start","reason":"Anix-Control: compact","model":"qwen4-oa"}"#;
        match parse_trace_line("main", start_raw).expect("parse compact_start") {
            WorkerEvent::CompactStart { worker_id, reason } => {
                assert_eq!(worker_id, "main");
                assert_eq!(reason, "Anix-Control: compact");
            }
            other => panic!("unexpected event: {other:?}"),
        }

        let idle_raw = r#"{"v":1,"ts":"2026-12-13T12:36:33Z","pid":123,"ppid":100,"agent":"acp:agy","type":"idle","active_holds":0,"reason":"compact_unsupported"}"#;
        match parse_trace_line("main", idle_raw).expect("parse idle") {
            WorkerEvent::Idle {
                worker_id,
                active_holds,
                reason,
            } => {
                assert_eq!(worker_id, "main");
                assert_eq!(active_holds, 0);
                assert_eq!(reason.as_deref(), Some("compact_unsupported"));
            }
            other => panic!("unexpected event: {other:?}"),
        }
    }

    #[test]
    fn session_root_resolves_for_main_and_background_workers() {
        let base_spec = |id: &str, wal: &str, inbox: &str| WorkerSpec {
            id: id.into(),
            session_id: String::new(),
            anix_bin: PathBuf::from("/bin/true"),
            agent_path: PathBuf::from("/tmp/default.agent"),
            wal_path: PathBuf::from(wal),
            inbox_dir: PathBuf::from(inbox),
            cwd: PathBuf::from("/tmp"),
            approve_sock: PathBuf::from("/tmp/ap.sock"),
            self_exe: None,
            config_file: None,
            base_shell: None,
            sandbox: None,
            leaf: None,
            model: None,
            provider: None,
            reasoning_effort: None,
            effort_params: None,
            max_tokens: None,
            max_turns: None,
            notify_dir: None,
            idle_timeout_secs: 0,
            acp_profile: None,
            acp_bin: None,
            acp_resume_session: None,
            acp_log_path: None,
            acp_mode: None,
            acp_mux_sock: None,
            hive_inbox: None,
            host_web_sock: None,
            is_delegated: false,
        };
        let main_spec = base_spec(
            "main",
            "/tmp/sessions/s-deadbeef/main.wal.jsonl",
            "/tmp/sessions/s-deadbeef/inbox",
        );
        assert_eq!(session_id_of(&main_spec), "s-deadbeef");

        let w1_spec = base_spec(
            "w1",
            "/tmp/sessions/s-deadbeef/workers/w1/worker.wal.jsonl",
            "/tmp/sessions/s-deadbeef/workers/w1/inbox",
        );
        assert_eq!(session_id_of(&w1_spec), "s-deadbeef");

        // Forked branch WAL under `<session_root>/branches/` must resolve to `s-deadbeef`, never `"branches"`.
        let forked_spec = base_spec(
            "main",
            "/tmp/sessions/s-deadbeef/branches/b-1234.wal.jsonl",
            "/tmp/sessions/s-deadbeef/inbox",
        );
        assert_eq!(session_id_of(&forked_spec), "s-deadbeef");

        // Explicit `session_id` takes precedence over path derivation.
        let mut explicit_spec = forked_spec;
        explicit_spec.session_id = "s-explicit99".into();
        assert_eq!(session_id_of(&explicit_spec), "s-explicit99");
    }
}
