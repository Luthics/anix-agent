//! Maildir Peer Bridge (`anix-acp bridge`) connecting any ACP-compliant local agent into Anix
//! and Layer 3 frontends (`anix-agent`, `anix-web`).
//!
//! Speaks the external POSIX Anix worker contract:
//! - Polls `<inbox>/new/`, batches concurrent deliveries at turn boundaries, and claims into `cur/`.
//! - Translates `Anix-Control: compact` into `/compact` if advertised by the ACP server.
//! - Optionally streams structured [`TraceEnvelope`] JSONL events to `--trace-fd <N>` for live
//!   TUI/Web rendering (text/thinking deltas, tool cards, plan steps, usage & context watermarks).
//! - Optionally delegates `session/request_permission` live to `--approve-ipc <SOCK>`.
//! - Delivers replies atomically to `Anix-Reply-To` (preserving `Anix-In-Reply-To`, `Anix-From`,
//!   and `Anix-Exit-Code`) and optional `--notify` Maildir.
//! - Appends structured JSONL observation logs (never mutating or forging an `anix` Tree WAL).

use std::collections::{HashMap, HashSet, VecDeque};
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use acp_codec::{
    AcpEvent, BackgroundWorkItem, ClientCapabilities, ContentBlock, ElicitationCapabilities,
    EnvVarSpec, FsCapabilities, McpServerSpec, SessionUpdate,
};
use anix_proto::ir::MediaAttachment;
use anix_proto::maildir::{MaildirEnvelope, MaildirHeaders};
use anix_proto::provider::TokenUsage;
use anix_proto::trace::{ContextWatermark, TraceEnvelope};
use serde_json::{Map, Value, json};
use uuid::Uuid;
use workbench_proto::tool_norm::{
    compact_value_preview, extract_mcp_call, extract_plan_steps_from_tool,
    format_model_display_label, is_interactive_question_tool, is_plan_tool_name,
    normalize_plan_entries, parse_json_model_tuple, strip_shell_wrapper, summarize_mcp_args,
};
use workbench_proto::{ModeOptionInfo, ModelOptionInfo};

use crate::client::{
    AcpProcess, ApprovalBroker, NativeSteeringMode, PermissionPolicy, ensure_parent,
};
use crate::maildir;

static CANCEL_REQUESTED: AtomicBool = AtomicBool::new(false);
static SHUTDOWN_REQUESTED: AtomicBool = AtomicBool::new(false);

#[cfg(unix)]
extern "C" fn handle_sigint(_sig: libc::c_int) {
    CANCEL_REQUESTED.store(true, Ordering::SeqCst);
}

#[cfg(unix)]
extern "C" fn handle_sigterm(_sig: libc::c_int) {
    SHUTDOWN_REQUESTED.store(true, Ordering::SeqCst);
    CANCEL_REQUESTED.store(true, Ordering::SeqCst);
}

#[cfg(unix)]
fn install_signal_handlers() {
    CANCEL_REQUESTED.store(false, Ordering::SeqCst);
    SHUTDOWN_REQUESTED.store(false, Ordering::SeqCst);
    // SAFETY: Standard POSIX async-signal-safe handlers setting only AtomicBool flags.
    unsafe {
        let mut sa_int: libc::sigaction = std::mem::zeroed();
        sa_int.sa_sigaction = handle_sigint as *const () as usize;
        libc::sigemptyset(&mut sa_int.sa_mask);
        sa_int.sa_flags = 0;
        libc::sigaction(libc::SIGINT, &sa_int, std::ptr::null_mut());

        let mut sa_term: libc::sigaction = std::mem::zeroed();
        sa_term.sa_sigaction = handle_sigterm as *const () as usize;
        libc::sigemptyset(&mut sa_term.sa_mask);
        sa_term.sa_flags = 0;
        libc::sigaction(libc::SIGTERM, &sa_term, std::ptr::null_mut());

        // NOTE: Do NOT call `prctl(PR_SET_PDEATHSIG, SIGTERM)` on Linux!
        // Linux binds `PR_SET_PDEATHSIG` to the spawning OS thread (task_struct), NOT the parent
        // TGID — so when a short-lived worker/connection thread (e.g. Tokio `spawn_blocking` after
        // its 10s keep-alive) exits, the kernel falsely sends SIGTERM to a live bridge.
        // Orphan cleanup is already handled at process (TGID) granularity via `--trace-fd`
        // `BrokenPipe` and the `getppid() != initial_ppid` check in the main loop.
    }
}

#[cfg(not(unix))]
fn install_signal_handlers() {
    CANCEL_REQUESTED.store(false, Ordering::SeqCst);
    SHUTDOWN_REQUESTED.store(false, Ordering::SeqCst);
}

#[derive(Debug, Clone)]
pub struct BridgeOptions {
    pub name: String,
    pub command: String,
    pub args: Vec<String>,
    pub inbox: PathBuf,
    pub cwd: PathBuf,
    pub notify: Option<PathBuf>,
    pub log_path: Option<PathBuf>,
    pub trace_fd: Option<i32>,
    pub approve_ipc: Option<PathBuf>,
    pub worker_id: String,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub mode: Option<String>,
    /// True when this bridge targets an Antigravity (`agy`) server launched with
    /// `--dangerously-skip-permissions` (`agy-yolo` mux pool or direct flag).
    pub agy_skip_permissions: bool,
    pub resume_session: Option<String>,
    pub permission: PermissionPolicy,
    pub advertise_fs: bool,
    pub advertise_terminal: bool,
    pub mcp_servers: Vec<McpServerSpec>,
    pub enable_orchestrator_mcp: bool,
    /// Suppress interactive human `elicitation/create` capability (true for delegated subagents).
    pub disable_elicitation: bool,
    pub turn_timeout_sec: u64,
    pub poll_interval_ms: u64,
    pub max_cycles: Option<usize>,
    pub show_stderr: bool,
    pub raw_trace: bool,
    pub install_hint: Option<String>,
    /// Optional shared ACP multiplexer endpoint (`AcpMuxPool`) hosted by `anix-agent daemon`.
    pub mux_sock: Option<PathBuf>,
}

#[derive(Clone)]
struct TraceSink {
    file: Option<Arc<Mutex<File>>>,
    pid: u32,
    ppid: u32,
    agent: String,
}

impl TraceSink {
    fn open(fd: Option<i32>, agent: String) -> Result<Self, String> {
        let file = match fd {
            Some(raw_fd) => Some(Arc::new(Mutex::new(open_trace_fd(raw_fd)?))),
            None => open_trace_pipe_from_env()?.map(|f| Arc::new(Mutex::new(f))),
        };
        #[cfg(unix)]
        let ppid = unsafe { libc::getppid() as u32 };
        #[cfg(not(unix))]
        let ppid = 0;
        Ok(Self {
            file,
            pid: std::process::id(),
            ppid,
            agent,
        })
    }

    fn is_attached(&self) -> bool {
        self.file.is_some()
    }

    fn emit(&self, event_type: &str, fields: Value) {
        let Some(ref f_lock) = self.file else {
            return;
        };
        let map = match fields {
            Value::Object(m) => m,
            _ => Map::new(),
        };
        let env = TraceEnvelope {
            v: 1,
            ts: now_rfc3339(),
            pid: self.pid,
            ppid: self.ppid,
            agent: self.agent.clone(),
            event_type: event_type.to_owned(),
            fields: map,
        };
        if let Ok(line) = serde_json::to_string(&env)
            && let Ok(mut f) = f_lock.lock()
        {
            let write_res = writeln!(f, "{line}").and_then(|()| f.flush());
            if let Err(err) = write_res
                && err.kind() == std::io::ErrorKind::BrokenPipe
            {
                // Parent host closed trace pipe (e.g. crashed/killed) — exit to prevent orphan bridge.
                SHUTDOWN_REQUESTED.store(true, Ordering::SeqCst);
                CANCEL_REQUESTED.store(true, Ordering::SeqCst);
            }
        }
    }
}

#[cfg(unix)]
fn open_trace_fd(fd: i32) -> Result<File, String> {
    use std::os::unix::io::FromRawFd;
    if fd < 3 {
        return Err(format!("invalid --trace-fd `{fd}` (must be >= 3)"));
    }
    // SAFETY: Caller passed an inherited open writable pipe FD (matching `anix --trace-fd`).
    Ok(unsafe { File::from_raw_fd(fd) })
}

#[cfg(not(unix))]
fn open_trace_fd(_fd: i32) -> Result<File, String> {
    Err("--trace-fd is only supported on Unix targets; set ANIX_TRACE_PIPE on Windows".to_owned())
}

fn open_trace_pipe_from_env() -> Result<Option<File>, String> {
    let Ok(pipe_name) = std::env::var("ANIX_TRACE_PIPE") else {
        return Ok(None);
    };
    let trimmed = pipe_name.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    let f = OpenOptions::new()
        .write(true)
        .open(trimmed)
        .map_err(|e| format!("failed opening ANIX_TRACE_PIPE `{trimmed}`: {e}"))?;
    Ok(Some(f))
}

pub fn run_bridge(opts: &BridgeOptions) -> Result<(), String> {
    install_signal_handlers();

    maildir::ensure_maildir(&opts.inbox)
        .map_err(|e| format!("failed preparing inbox `{}`: {e}", opts.inbox.display()))?;

    let trace = TraceSink::open(opts.trace_fd, format!("acp:{}", opts.name))?;

    // Inject the daemon-backed `anix` orchestrator MCP server when running under `anix-agent daemon`
    // (at depth < max_depth, preventing recursive delegation loops).
    let depth = std::env::var("ANIX_ACP_DEPTH")
        .ok()
        .and_then(|s| s.parse::<usize>().ok())
        .unwrap_or(0);
    let max_depth = 1usize;
    let mut effective_mcp_servers = opts.mcp_servers.clone();
    let host_web_sock = std::env::var("ANIX_HOST_WEB_SOCK")
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty());

    if opts.enable_orchestrator_mcp
        && depth < max_depth
        && let Some(web_sock) = host_web_sock
        && let Ok(exe) = std::env::current_exe()
    {
        // Daemon-backed static MCP server: identical command/args/env across EVERY session
        // sharing `AcpMuxPool`, preventing `agy` from hashing duplicate `anix_<hex>` servers
        // and routing all delegations into first-class Workbench sessions visible in WebUI/Hive.
        effective_mcp_servers.push(McpServerSpec {
            name: "anix".to_owned(),
            command: exe.display().to_string(),
            args: vec!["acp".to_owned(), "mcp".to_owned()],
            env: vec![EnvVarSpec {
                name: "ANIX_HOST_WEB_SOCK".to_owned(),
                value: web_sock,
            }],
        });
    }

    let spawn_dedicated = |trace: &TraceSink| -> Result<(AcpProcess, bool), String> {
        let spawn_args = build_dedicated_spawn_args(opts);
        let skip_perms = opts.name.eq_ignore_ascii_case("agy")
            && spawn_args
                .iter()
                .any(|a| a == "--dangerously-skip-permissions");
        match AcpProcess::spawn(
            &opts.command,
            &spawn_args,
            &opts.cwd,
            opts.permission,
            false,
            opts.show_stderr,
            opts.raw_trace,
        ) {
            Ok(p) => Ok((p, skip_perms)),
            Err(err) => {
                let msg = if let Some(ref hint) = opts.install_hint {
                    format!("{err}\nInstall hint: {hint}")
                } else {
                    err
                };
                trace.emit(
                    "provider_error",
                    json!({ "code": "spawn_failed", "message": msg }),
                );
                trace.emit("run_end", json!({ "exit_code": 1 }));
                Err(msg)
            }
        }
    };

    let (mut proc, effective_agy_skip_permissions) = if let Some(ref mux_sock) = opts.mux_sock {
        match AcpProcess::connect_mux(mux_sock, &opts.cwd, opts.permission, false, opts.raw_trace) {
            Ok(p) => (
                p,
                opts.name.eq_ignore_ascii_case("agy") && opts.agy_skip_permissions,
            ),
            Err(mux_err) => {
                trace.emit(
                    "warning",
                    json!({ "message": format!("ACP mux unavailable ({mux_err}); falling back to dedicated process") }),
                );
                spawn_dedicated(&trace)?
            }
        }
    } else {
        spawn_dedicated(&trace)?
    };

    if let Some(ref ipc_path) = opts.approve_ipc {
        proc.set_approval_broker(Some(ApprovalBroker {
            ipc_path: ipc_path.clone(),
            worker_id: opts.worker_id.clone(),
        }));
    }
    proc.set_disable_elicitation(opts.disable_elicitation);

    let boot_timeout = if opts.turn_timeout_sec == 0 {
        Duration::from_secs(60)
    } else {
        Duration::from_secs(opts.turn_timeout_sec.clamp(15, 120))
    };
    let caps = ClientCapabilities {
        fs: FsCapabilities {
            read_text_file: opts.advertise_fs,
            write_text_file: opts.advertise_fs && opts.permission == PermissionPolicy::AllowAll,
        },
        terminal: opts.advertise_terminal && opts.permission == PermissionPolicy::AllowAll,
        // Q6: Only advertise interactive `elicitation/create` when an interactive host UI
        // broker (`approve_ipc` + attached trace fd) is present AND this session is NOT a
        // delegated subagent (`disable_elicitation`). Delegated subagents return questions
        // directly to their orchestrator agent instead of blocking on human form UI.
        elicitation: (!opts.disable_elicitation
            && opts.approve_ipc.is_some()
            && trace.is_attached())
        .then(ElicitationCapabilities::form_and_url),
    };

    let mut init = proc.initialize(caps.clone(), boot_timeout)?;
    let mut supports_load = init
        .agent_capabilities
        .get("loadSession")
        .or_else(|| init.agent_capabilities.get("load_session"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let mut supports_resume = init
        .agent_capabilities
        .get("sessionCapabilities")
        .or_else(|| init.agent_capabilities.get("session_capabilities"))
        .and_then(|sc| sc.get("resume"))
        .is_some_and(|v| !v.is_null() && v.as_bool() != Some(false));
    let mut supports_fork = init
        .agent_capabilities
        .get("sessionCapabilities")
        .or_else(|| init.agent_capabilities.get("session_capabilities"))
        .and_then(|sc| sc.get("fork"))
        .is_some_and(|v| !v.is_null() && v.as_bool() != Some(false));
    let mut supports_restore = supports_load || supports_resume;
    let mut steering_mode = NativeSteeringMode::detect(&init, &opts.name);
    let mut supports_native_steer = steering_mode.supports_native_steer();
    let mut supports_image = init
        .agent_capabilities
        .get("promptCapabilities")
        .or_else(|| init.agent_capabilities.get("prompt_capabilities"))
        .and_then(|pc| pc.get("image"))
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let mut replayed_msgs: Vec<(String, String)> = Vec::new();
    let mut latest_context: Option<ContextWatermark> = None;
    let mut session = if let Some(ref resume_id) = opts.resume_session {
        if !supports_restore {
            let msg = format!(
                "ACP server `{}` supports neither `session/load` nor `session/resume`; refusing to replace bound session `{resume_id}` with a fresh empty session",
                opts.name
            );
            trace.emit(
                "provider_error",
                json!({ "code": "acp_session_load_unsupported", "message": msg }),
            );
            append_log(
                opts.log_path.as_deref(),
                &json!({
                    "ts": now_rfc3339(),
                    "event": "session_load_failed",
                    "peer": opts.name,
                    "session_id": resume_id,
                    "error": msg,
                }),
            );
            return Err(msg);
        }

        let restore_method = if supports_load {
            "session/load"
        } else {
            "session/resume"
        };
        const MAX_LOAD_ATTEMPTS: usize = 3;
        let mut loaded = None;
        let mut last_err = String::new();
        for attempt in 0..MAX_LOAD_ATTEMPTS {
            replayed_msgs.clear();
            latest_context = None;
            // Track whether the previous replayed event can safely coalesce with the next
            // chunk of the same role. Any intermediate tool call or role switch breaks
            // coalescing so interrupted turns never glue consecutive user prompts together.
            let mut can_merge_role: Option<&'static str> = None;
            let on_replay_event = |ev: &AcpEvent| {
                if let AcpEvent::SessionUpdate { update, .. } = ev {
                    match update {
                        SessionUpdate::UserMessageChunk { text } if !text.is_empty() => {
                            if can_merge_role == Some("user")
                                && let Some((_, last_buf)) = replayed_msgs.last_mut()
                            {
                                last_buf.push_str(text);
                            } else {
                                replayed_msgs.push(("user".to_owned(), text.clone()));
                                can_merge_role = Some("user");
                            }
                        }
                        SessionUpdate::AgentMessageChunk { text } if !text.is_empty() => {
                            if can_merge_role == Some("assistant")
                                && let Some((_, last_buf)) = replayed_msgs.last_mut()
                            {
                                last_buf.push_str(text);
                            } else {
                                replayed_msgs.push(("assistant".to_owned(), text.clone()));
                                can_merge_role = Some("assistant");
                            }
                        }
                        SessionUpdate::AgentThoughtChunk { text } if !text.is_empty() => {
                            if can_merge_role == Some("reasoning")
                                && let Some((_, last_buf)) = replayed_msgs.last_mut()
                            {
                                last_buf.push_str(text);
                            } else {
                                replayed_msgs.push(("reasoning".to_owned(), text.clone()));
                                can_merge_role = Some("reasoning");
                            }
                        }
                        SessionUpdate::ToolCall { .. } | SessionUpdate::ToolCallUpdate { .. } => {
                            can_merge_role = None;
                        }
                        SessionUpdate::UsageUpdate {
                            used: Some(u),
                            size: Some(s),
                            ..
                        } if *s > 0 => {
                            latest_context = Some(ContextWatermark {
                                tokens: *u,
                                max_tokens: (*s).min(u32::MAX as u64) as u32,
                            });
                        }
                        _ => {}
                    }
                }
            };
            let restore_res = if supports_load {
                proc.load_session_with_events(
                    resume_id,
                    &effective_mcp_servers,
                    boot_timeout,
                    on_replay_event,
                )
            } else {
                proc.resume_session_with_events(
                    resume_id,
                    &effective_mcp_servers,
                    boot_timeout,
                    on_replay_event,
                )
            };
            match restore_res {
                Ok(s) => {
                    loaded = Some(s);
                    break;
                }
                Err(err) => {
                    replayed_msgs.clear();
                    latest_context = None;
                    let is_lock_conflict = is_session_lock_conflict_error(&err);
                    last_err = err;
                    if is_lock_conflict {
                        break;
                    }
                    if attempt + 1 < MAX_LOAD_ATTEMPTS
                        && !SHUTDOWN_REQUESTED.load(Ordering::Acquire)
                    {
                        trace.emit(
                            "warning",
                            json!({
                                "message": format!(
                                    "ACP {restore_method} `{resume_id}` failed (attempt {}/{MAX_LOAD_ATTEMPTS}: {last_err}); retrying…",
                                    attempt + 1
                                )
                            }),
                        );
                        thread::sleep(Duration::from_secs((attempt + 1) as u64));
                    }
                }
            }
        }
        match loaded {
            Some(s) => s,
            None => {
                let msg = if is_session_lock_conflict_error(&last_err) {
                    format!(
                        "ACP {restore_method} `{resume_id}` blocked ({last_err}); close or switch away from this session in the desktop app / other client before resuming"
                    )
                } else {
                    format!(
                        "ACP {restore_method} `{resume_id}` failed after {MAX_LOAD_ATTEMPTS} attempts ({last_err}); refusing to overwrite session with a fresh empty session"
                    )
                };
                trace.emit(
                    "provider_error",
                    json!({ "code": "acp_session_load_failed", "message": msg }),
                );
                append_log(
                    opts.log_path.as_deref(),
                    &json!({
                        "ts": now_rfc3339(),
                        "event": "session_load_failed",
                        "peer": opts.name,
                        "session_id": resume_id,
                        "error": last_err,
                    }),
                );
                return Err(msg);
            }
        }
    } else {
        proc.new_session(&effective_mcp_servers, boot_timeout)?
    };

    let mut session_opts = extract_session_options(&session.raw, &opts.name);
    reconcile_agy_bypass_mode(
        &opts.name,
        effective_agy_skip_permissions,
        &mut session_opts,
    );

    let mut desired_model = opts.model.clone();
    let mut desired_effort = opts.effort.clone();
    let mut desired_mode = opts.mode.clone();

    let explicit_boot_model = desired_model
        .as_deref()
        .map(str::trim)
        .is_some_and(|m| !m.is_empty() && !m.eq_ignore_ascii_case("default"));
    let suppress_boot_poison_warn = explicit_boot_model && session_opts.available_models.is_empty();

    let boot_cfg = apply_session_config(
        &mut proc,
        &session.session_id,
        &opts.name,
        effective_agy_skip_permissions,
        &mut session_opts,
        desired_model.as_deref(),
        desired_effort.as_deref(),
        desired_mode.as_deref(),
        boot_timeout,
        &trace,
        false,
        suppress_boot_poison_warn,
    );

    // Scenario A (Boot/Config stage self-heal, max 1 attempt):
    // Explicit model requested, ACP process loaded an empty model catalog, and `set_model`
    // failed with a poisoned model error. Recycle the upstream process and re-boot once.
    if explicit_boot_model
        && session_opts.available_models.is_empty()
        && let Some(ref poison_err) = boot_cfg.poisoned_model_error
        && !SHUTDOWN_REQUESTED.load(Ordering::Acquire)
    {
        append_log(
            opts.log_path.as_deref(),
            &json!({
                "ts": now_rfc3339(),
                "event": "bridge_boot_self_heal",
                "peer": opts.name,
                "session_id": session.session_id,
                "error": poison_err,
            }),
        );
        let prev_sid = session.session_id.clone();
        match recycle_and_reconnect_session(
            opts,
            &mut proc,
            &caps,
            &effective_mcp_servers,
            Some(&prev_sid),
            opts.resume_session.is_some(),
            desired_model.as_deref(),
            desired_effort.as_deref(),
            desired_mode.as_deref(),
            boot_timeout,
            &trace,
        ) {
            Ok(reconnected) => {
                proc = reconnected.proc;
                init = reconnected.init;
                session = reconnected.session;
                session_opts = reconnected.session_opts;
                supports_load = reconnected.supports_load;
                supports_resume = reconnected.supports_resume;
                supports_restore = supports_load || supports_resume;
                supports_fork = reconnected.supports_fork;
                steering_mode = reconnected.steering_mode;
                supports_native_steer = steering_mode.supports_native_steer();
                supports_image = reconnected.supports_image;
            }
            Err(heal_err) => {
                trace.emit(
                    "warning",
                    json!({ "message": format!("ACP boot self-heal reconnect failed: {heal_err}") }),
                );
            }
        }
    }

    let provider_label = format!("acp:{}", opts.name);
    let mut last_announced_commands = proc.metrics.available_commands.clone();
    trace.emit(
        "run_start",
        json!({
            "model": session_opts.active_model,
            "provider": provider_label,
            "shell": "acp",
            "acp_session_id": session.session_id,
            "acp_pid": proc.child_pid(),
            "available_models": session_opts.available_models,
            "model_options": session_opts.model_options,
            "thought_level": session_opts.active_thought_level,
            "thought_config_id": session_opts.thought_config_id,
            "available_thought_levels": session_opts.available_thought_levels,
            "mode_config_id": session_opts.mode_config_id,
            "active_mode": session_opts.active_mode,
            "mode_options": session_opts.mode_options,
            "supports_load_session": supports_restore,
            "supports_native_steer": supports_native_steer,
            "supports_fork": supports_fork,
            "available_commands": last_announced_commands,
            "context": latest_context,
        }),
    );
    if !replayed_msgs.is_empty() {
        let msgs_json: Vec<Value> = replayed_msgs
            .into_iter()
            .map(|(role, text)| {
                let clean = if role == "user" {
                    workbench_proto::strip_anix_ui_spec_prefix(&text)
                } else {
                    text
                };
                json!({ "role": role, "text": clean })
            })
            .collect();
        trace.emit("session_replay", json!({ "messages": msgs_json }));
    }
    trace.emit("idle", json!({ "active_holds": 0, "reason": "startup" }));

    append_log(
        opts.log_path.as_deref(),
        &json!({
            "ts": now_rfc3339(),
            "event": "bridge_started",
            "peer": opts.name,
            "session_id": session.session_id,
            "model": session_opts.active_model,
            "protocol_version": init.protocol_version,
            "agent_capabilities": init.agent_capabilities,
        }),
    );

    if !trace.is_attached() {
        eprintln!(
            "anix-acp bridge [{}]: ready (session={}, model={}, inbox={})",
            opts.name,
            session.session_id,
            session_opts.active_model,
            opts.inbox.display()
        );
    }

    let poll = Duration::from_millis(opts.poll_interval_ms.max(25));
    let turn_timeout = if opts.turn_timeout_sec == 0 {
        Duration::ZERO
    } else {
        Duration::from_secs(opts.turn_timeout_sec.max(10))
    };
    let mut cycles_completed = 0usize;
    let mut cycle_id = 0u64;
    let mut pending_deferred_blocks: VecDeque<Vec<ContentBlock>> = VecDeque::new();
    let mut session_usage = TokenUsage::default();
    // Session-scoped tool card tracking prevents duplicate ghost cards across multi-turn
    // interactive tools (e.g. `ask_question` pausing in `pending` across turns).
    let mut started_tools: HashSet<String> = HashSet::new();
    let mut ended_tools: HashSet<String> = HashSet::new();
    let mut pending_tools: HashSet<String> = HashSet::new();
    let mut interactive_tools: HashSet<String> = HashSet::new();
    let mut tool_outputs: HashMap<String, String> = HashMap::new();
    let mut tool_exit_codes: HashMap<String, i32> = HashMap::new();
    let mut bg_state_tasks: Vec<Value> = Vec::new();
    let mut bg_terminals: HashMap<String, Value> = HashMap::new();
    let mut bg_async_tasks: HashMap<String, Value> = HashMap::new();
    let mut tool_seq = 0u64;
    #[cfg(unix)]
    let initial_ppid = trace.ppid;

    loop {
        if SHUTDOWN_REQUESTED.load(Ordering::Acquire) {
            break;
        }
        #[cfg(unix)]
        if initial_ppid > 1 {
            // SAFETY: `getppid()` is always safe on Unix; reparenting indicates parent host died.
            let cur_ppid = unsafe { libc::getppid() as u32 };
            if cur_ppid != initial_ppid {
                break;
            }
        }
        if let Some(limit) = opts.max_cycles
            && cycles_completed >= limit
        {
            break;
        }

        let prompt_blocks: Vec<ContentBlock>;
        let mut reply_targets: Vec<(PathBuf, Option<String>)> = Vec::new();
        let mut envelope_count = 0usize;
        let mut prompt_chars = 0usize;
        let mut image_count = 0usize;
        let mut is_compact_cycle = false;

        if let Some(deferred) = pending_deferred_blocks.pop_front() {
            prompt_blocks = deferred;
            envelope_count = 1;
        } else {
            let batch = maildir::drain_new(&opts.inbox)
                .map_err(|e| format!("failed polling inbox `{}`: {e}", opts.inbox.display()))?;
            if batch.is_empty() {
                if proc.is_exited() {
                    let msg = format!(
                        "upstream ACP process `{}` exited unexpectedly while idle",
                        opts.name
                    );
                    trace.emit("warning", json!({ "message": msg }));
                    trace.emit("run_end", json!({ "exit_code": 1 }));
                    proc.shutdown();
                    return Ok(());
                }
                thread::sleep(poll);
                continue;
            }

            let mut prompt_sections: Vec<String> = Vec::new();
            let mut media_attachments: Vec<MediaAttachment> = Vec::new();
            let mut saw_compact = false;
            let mut applied_live_config = false;

            for env in &batch {
                if env
                    .headers
                    .control
                    .as_deref()
                    .is_some_and(|c| c.eq_ignore_ascii_case("set_config"))
                {
                    if let Ok(cfg) = serde_json::from_str::<Value>(env.body.trim()) {
                        let req_model = cfg.get("model").and_then(Value::as_str);
                        let req_effort = cfg.get("effort").and_then(Value::as_str);
                        let req_mode = cfg.get("mode").and_then(Value::as_str);
                        if let Some(m) = req_model {
                            desired_model = Some(m.to_owned());
                        }
                        if let Some(e) = req_effort {
                            desired_effort = Some(e.to_owned());
                        }
                        if let Some(md) = req_mode {
                            desired_mode = Some(md.to_owned());
                        }
                        let _outcome = apply_session_config(
                            &mut proc,
                            &session.session_id,
                            &opts.name,
                            effective_agy_skip_permissions,
                            &mut session_opts,
                            req_model,
                            req_effort,
                            req_mode,
                            boot_timeout,
                            &trace,
                            true,
                            false,
                        );
                        // Always emit reconciled `run_start` after handling `set_config` (even on
                        // rejection) so Host/UI immediately syncs back to the backend's actual model
                        // and effort instead of displaying a rejected target as active.
                        applied_live_config = true;
                    }
                    continue;
                }
                if env
                    .headers
                    .control
                    .as_deref()
                    .is_some_and(|c| c.eq_ignore_ascii_case("steer_queued"))
                {
                    // Stray `steer_queued` signal arriving after the previous turn already settled.
                    continue;
                }
                if env
                    .headers
                    .control
                    .as_deref()
                    .is_some_and(|c| c.eq_ignore_ascii_case("cancel_task"))
                {
                    if let Some(ctrl) = maildir::parse_cancel_task_control(&env.body) {
                        let res = if ctrl.kind == "terminal" {
                            proc.cancel_terminal(&session.session_id, &ctrl.id)
                        } else {
                            proc.cancel_tool_call(&session.session_id, &ctrl.id)
                        };
                        if let Err(err) = res {
                            trace.emit(
                                "warning",
                                json!({ "message": format!("ACP `{}` cancel failed: {err}", ctrl.kind) }),
                            );
                        }
                    }
                    continue;
                }
                if let Some(ref rt) = env.headers.reply_to
                    && !rt.trim().is_empty()
                {
                    reply_targets.push((PathBuf::from(rt.trim()), env.headers.message_id.clone()));
                }
                if env
                    .headers
                    .control
                    .as_deref()
                    .is_some_and(|c| c.eq_ignore_ascii_case("compact"))
                {
                    saw_compact = true;
                }
                media_attachments.extend(env.headers.media.iter().cloned());
                let body = env.body.trim();
                if !body.is_empty() {
                    let is_daemon_managed = trace.is_attached()
                        && env.headers.from.as_deref().is_some_and(
                            workbench_proto::PromptOrigin::is_daemon_managed_maildir_from,
                        );
                    if let Some(ref from) = env.headers.from
                        && !is_daemon_managed
                    {
                        prompt_sections.push(format!("[from: {from}]\n{body}"));
                    } else {
                        prompt_sections.push(body.to_owned());
                    }
                    envelope_count += 1;
                }
            }

            if applied_live_config || proc.metrics.available_commands != last_announced_commands {
                last_announced_commands = proc.metrics.available_commands.clone();
                trace.emit(
                    "run_start",
                    json!({
                                "model": session_opts.active_model,
                                "provider": provider_label,
                                "shell": "acp",
                                "acp_session_id": session.session_id,
                                "available_models": session_opts.available_models,
                    "model_options": session_opts.model_options,
                                "thought_level": session_opts.active_thought_level,
                                "thought_config_id": session_opts.thought_config_id,
                                "available_thought_levels": session_opts.available_thought_levels,
                                "mode_config_id": session_opts.mode_config_id,
                                "active_mode": session_opts.active_mode,
                                "mode_options": session_opts.mode_options,
                                "supports_load_session": supports_restore,
                                "supports_native_steer": supports_native_steer,
                                "supports_fork": supports_fork,
                                "available_commands": last_announced_commands,
                                "context": latest_context,
                            }),
                );
                append_log(
                    opts.log_path.as_deref(),
                    &json!({
                        "ts": now_rfc3339(),
                        "event": "config_updated",
                        "peer": opts.name,
                        "session_id": session.session_id,
                        "model": session_opts.active_model,
                        "thought_level": session_opts.active_thought_level,
                        "mode": session_opts.active_mode,
                    }),
                );
            }

            if !saw_compact && prompt_sections.is_empty() && media_attachments.is_empty() {
                continue;
            }

            let combined_prompt = if saw_compact && prompt_sections.is_empty() {
                let has_compact_cmd = proc
                    .metrics
                    .available_commands
                    .iter()
                    .any(|c| c.trim_start_matches('/').eq_ignore_ascii_case("compact"));
                if has_compact_cmd {
                    is_compact_cycle = true;
                    "/compact".to_owned()
                } else {
                    append_log(
                        opts.log_path.as_deref(),
                        &json!({
                            "ts": now_rfc3339(),
                            "event": "compact_unsupported",
                            "peer": opts.name,
                            "session_id": session.session_id,
                        }),
                    );
                    trace.emit(
                        "warning",
                        json!({ "message": "ACP server does not advertise `/compact`; ignored." }),
                    );
                    trace.emit(
                        "idle",
                        json!({ "active_holds": 0, "reason": "compact_unsupported" }),
                    );
                    deliver_replies(
                        &opts.name,
                        &reply_targets,
                        opts.notify.as_deref(),
                        "ACP server does not advertise a `/compact` command; ignored.",
                        0,
                    );
                    cycles_completed += 1;
                    continue;
                }
            } else {
                prompt_sections.join("\n\n---\n\n")
            };

            prompt_chars = combined_prompt.len();
            let (blocks, media_warnings, img_cnt) =
                build_prompt_blocks(combined_prompt, &media_attachments, supports_image);
            for warn in media_warnings {
                trace.emit("warning", json!({ "message": warn }));
            }
            image_count = img_cnt;
            prompt_blocks = blocks;
            if envelope_count == 0 {
                envelope_count = 1;
            }
        }

        if prompt_blocks.is_empty() {
            continue;
        }

        // Clear any stale cancel flag before starting a fresh turn.
        CANCEL_REQUESTED.store(false, Ordering::SeqCst);
        cycle_id = cycle_id.saturating_add(1);
        trace.emit(
            "cycle_start",
            json!({
                "cycle_id": cycle_id,
                "source": if is_compact_cycle { "compact" } else { "inbox" },
            }),
        );
        if is_compact_cycle {
            trace.emit(
                "compact_start",
                json!({
                    "reason": "Anix-Control: compact",
                }),
            );
        }
        trace.emit(
            "llm_request_start",
            json!({
                "provider": provider_label,
                "model": session_opts.active_model,
            }),
        );

        append_log(
            opts.log_path.as_deref(),
            &json!({
                "ts": now_rfc3339(),
                "event": "prompt_submitted",
                "peer": opts.name,
                "session_id": session.session_id,
                "envelope_count": envelope_count,
                "prompt_chars": prompt_chars,
                "image_count": image_count,
            }),
        );

        let log_path = opts.log_path.as_deref();
        let peer_name = &opts.name;
        let inbox_for_steer = opts.inbox.clone();
        let inbox_for_cancel_tasks = opts.inbox.clone();
        let trace_attached = trace.is_attached();
        type ReplyTarget = (PathBuf, Option<String>);

        // Scenario B (Turn execution stage self-heal, hard cap: 1 automatic retry per message).
        const MAX_TURN_SELF_HEAL_ATTEMPTS: usize = 1;
        let mut self_heal_attempts = 0usize;

        loop {
        let mut turn_started_tools: HashSet<String> = HashSet::new();
        let mut pending_first_text = String::new();
        let mut text_flushed = false;
        let steered_reply_targets: Arc<Mutex<Vec<ReplyTarget>>> = Arc::new(Mutex::new(Vec::new()));
        let steered_reply_targets_ref = Arc::clone(&steered_reply_targets);

        let mut last_usage_update_cost: Option<f64> = None;
        let turn_res = proc.run_prompt_with_steering_and_controls(
            &session.session_id,
            &prompt_blocks,
            turn_timeout,
            Some(&CANCEL_REQUESTED),
            steering_mode,
            |ev| {
                if let AcpEvent::SessionUpdate { update, .. } = ev {
                    match update {
                        SessionUpdate::AgentMessageChunk { text } => {
                            if !text.is_empty() {
                                if !text_flushed && turn_started_tools.is_empty() {
                                    pending_first_text.push_str(text);
                                    if !looks_like_poisoned_error_prefix(&pending_first_text) {
                                        let to_emit = std::mem::take(&mut pending_first_text);
                                        text_flushed = true;
                                        trace.emit("text_delta", json!({ "text": to_emit }));
                                    }
                                } else {
                                    trace.emit("text_delta", json!({ "text": text }));
                                }
                            }
                        }
                        SessionUpdate::AgentThoughtChunk { text } => {
                            if !text.is_empty() {
                                trace.emit("reasoning_delta", json!({ "text": text }));
                            }
                        }
                        SessionUpdate::ToolCall {
                            tool_call_id,
                            title,
                            kind,
                            status,
                            raw_input,
                            raw,
                        } => {
                            if !text_flushed && !pending_first_text.is_empty() {
                                let to_emit = std::mem::take(&mut pending_first_text);
                                text_flushed = true;
                                trace.emit("text_delta", json!({ "text": to_emit }));
                            }
                            let cmd = extract_tool_cmd(
                                title,
                                raw_input.as_ref(),
                                raw.get("args"),
                                raw.get("locations"),
                            );
                            let input_detail = extract_tool_input_detail(
                                raw_input.as_ref(),
                                raw.get("args"),
                                raw.get("locations"),
                                raw.get("_meta"),
                            );
                            let backgrounded = extract_tool_backgrounded(raw, status.as_deref());
                            let cancellable = extract_tool_cancellable(raw);
                            let terminal_id = extract_tool_terminal_id(raw);
                            let raw_tool_name = raw
                                .get("name")
                                .and_then(Value::as_str)
                                .or(kind.as_deref())
                                .unwrap_or("tool");
                            let plan_steps = extract_plan_steps_from_tool(
                                raw_tool_name,
                                title,
                                raw_input.as_ref(),
                                raw.get("args"),
                            );
                            let tool_name = resolve_effective_tool_name(
                                raw_tool_name,
                                title,
                                raw_input.as_ref(),
                                raw.get("args"),
                                plan_steps.is_some(),
                            );
                            if let Some(steps) = plan_steps {
                                trace.emit("plan_update", json!({ "steps": steps }));
                            }
                            if started_tools.insert(tool_call_id.clone()) {
                                turn_started_tools.insert(tool_call_id.clone());
                                trace.emit(
                                    "tool_start",
                                    json!({
                                        "tool_call_id": tool_call_id,
                                        "tool_name": tool_name,
                                        "cmd": cmd,
                                        "input": input_detail,
                                        "backgrounded": backgrounded,
                                        "cancellable": cancellable,
                                        "terminal_id": terminal_id,
                                    }),
                                );
                            } else if input_detail.is_some()
                                || backgrounded
                                || cancellable
                                || terminal_id.is_some()
                                || (!cmd.is_empty() && !is_generic_tool_title(&cmd))
                            {
                                trace.emit(
                                    "tool_input",
                                    json!({
                                        "tool_call_id": tool_call_id,
                                        "cmd": if cmd.is_empty() || is_generic_tool_title(&cmd) {
                                            Value::Null
                                        } else {
                                            Value::String(cmd)
                                        },
                                        "input": input_detail,
                                        "backgrounded": backgrounded,
                                        "cancellable": cancellable,
                                        "terminal_id": terminal_id,
                                    }),
                                );
                            }
                            emit_acp_tool_output_and_meta(
                                &trace,
                                tool_call_id,
                                raw,
                                raw.get("rawOutput"),
                                raw.get("content"),
                                &mut tool_outputs,
                                &mut tool_exit_codes,
                            );
                            if is_interactive_question_tool(&tool_name, title) {
                                interactive_tools.insert(tool_call_id.clone());
                            }
                            let is_interactive = interactive_tools.contains(tool_call_id);
                            match status.as_deref() {
                                Some(st) if is_waiting_tool_call(st, is_interactive) => {
                                    if pending_tools.insert(tool_call_id.clone()) {
                                        trace.emit(
                                            "tool_waiting",
                                            json!({
                                                "tool_call_id": tool_call_id,
                                                "status": st,
                                                "waiting": true,
                                            }),
                                        );
                                    }
                                }
                                Some(st) if is_terminal_tool_status(st) => {
                                    pending_tools.remove(tool_call_id);
                                    interactive_tools.remove(tool_call_id);
                                    let cached_exit = tool_exit_codes.remove(tool_call_id);
                                    tool_outputs.remove(tool_call_id);
                                    if ended_tools.insert(tool_call_id.clone()) {
                                        tool_seq = tool_seq.saturating_add(1);
                                        let exit_code = resolve_tool_exit_code(
                                            raw,
                                            raw.get("rawOutput"),
                                            cached_exit,
                                            st,
                                        );
                                        trace.emit(
                                            "tool_end",
                                            json!({
                                                "tool_call_id": tool_call_id,
                                                "turn_id": tool_seq,
                                                "exit_code": exit_code,
                                                "media_count": 0,
                                            }),
                                        );
                                    }
                                }
                                Some(st) if pending_tools.remove(tool_call_id) => {
                                    trace.emit(
                                        "tool_waiting",
                                        json!({
                                            "tool_call_id": tool_call_id,
                                            "status": st,
                                            "waiting": false,
                                        }),
                                    );
                                }
                                _ => {}
                            }
                            append_log(
                                log_path,
                                &json!({
                                    "ts": now_rfc3339(),
                                    "event": "tool_call",
                                    "peer": peer_name,
                                    "tool_call_id": tool_call_id,
                                    "title": title,
                                    "kind": kind,
                                }),
                            );
                        }
                        SessionUpdate::ToolCallUpdate {
                            tool_call_id,
                            status,
                            title,
                            content,
                            raw_output,
                            raw,
                        } => {
                            if !text_flushed && !pending_first_text.is_empty() {
                                let to_emit = std::mem::take(&mut pending_first_text);
                                text_flushed = true;
                                trace.emit("text_delta", json!({ "text": to_emit }));
                            }
                            let raw_input = raw.get("rawInput");
                            let args = raw.get("args");
                            let locations = raw.get("locations");
                            let raw_tool_name = raw
                                .get("name")
                                .and_then(Value::as_str)
                                .or_else(|| raw.get("kind").and_then(Value::as_str))
                                .unwrap_or("tool");
                            let title_str = title.as_deref().unwrap_or("");
                            let cmd = extract_tool_cmd(title_str, raw_input, args, locations);
                            let input_detail = extract_tool_input_detail(
                                raw_input,
                                args,
                                locations,
                                raw.get("_meta"),
                            );
                            let backgrounded = extract_tool_backgrounded(raw, status.as_deref());
                            let cancellable = extract_tool_cancellable(raw);
                            let terminal_id = extract_tool_terminal_id(raw);
                            let plan_steps = extract_plan_steps_from_tool(
                                raw_tool_name,
                                title_str,
                                raw_input,
                                args,
                            );
                            let tool_name = resolve_effective_tool_name(
                                raw_tool_name,
                                title_str,
                                raw_input,
                                args,
                                plan_steps.is_some(),
                            );
                            if let Some(steps) = plan_steps {
                                trace.emit("plan_update", json!({ "steps": steps }));
                            }
                            if started_tools.insert(tool_call_id.clone()) {
                                turn_started_tools.insert(tool_call_id.clone());
                                let start_cmd = if cmd.is_empty() {
                                    title.as_deref().unwrap_or(&tool_name).to_owned()
                                } else {
                                    cmd
                                };
                                trace.emit(
                                    "tool_start",
                                    json!({
                                        "tool_call_id": tool_call_id,
                                        "tool_name": tool_name,
                                        "cmd": start_cmd,
                                        "input": input_detail,
                                        "backgrounded": backgrounded,
                                        "cancellable": cancellable,
                                        "terminal_id": terminal_id,
                                    }),
                                );
                            } else if input_detail.is_some()
                                || backgrounded
                                || cancellable
                                || terminal_id.is_some()
                                || (!cmd.is_empty() && !is_generic_tool_title(&cmd))
                            {
                                trace.emit(
                                    "tool_input",
                                    json!({
                                        "tool_call_id": tool_call_id,
                                        "cmd": if cmd.is_empty() || is_generic_tool_title(&cmd) {
                                            Value::Null
                                        } else {
                                            Value::String(cmd)
                                        },
                                        "input": input_detail,
                                        "backgrounded": backgrounded,
                                        "cancellable": cancellable,
                                        "terminal_id": terminal_id,
                                    }),
                                );
                            }
                            emit_acp_tool_output_and_meta(
                                &trace,
                                tool_call_id,
                                raw,
                                raw_output.as_ref(),
                                content.as_ref(),
                                &mut tool_outputs,
                                &mut tool_exit_codes,
                            );
                            if is_interactive_question_tool(&tool_name, title_str) {
                                interactive_tools.insert(tool_call_id.clone());
                            }
                            let is_interactive = interactive_tools.contains(tool_call_id);
                            match status.as_deref() {
                                Some(st) if is_waiting_tool_call(st, is_interactive) => {
                                    if pending_tools.insert(tool_call_id.clone()) {
                                        trace.emit(
                                            "tool_waiting",
                                            json!({
                                                "tool_call_id": tool_call_id,
                                                "status": st,
                                                "waiting": true,
                                            }),
                                        );
                                    }
                                }
                                Some(st) if is_terminal_tool_status(st) => {
                                    pending_tools.remove(tool_call_id);
                                    interactive_tools.remove(tool_call_id);
                                    let cached_exit = tool_exit_codes.remove(tool_call_id);
                                    tool_outputs.remove(tool_call_id);
                                    if ended_tools.insert(tool_call_id.clone()) {
                                        tool_seq = tool_seq.saturating_add(1);
                                        let exit_code = resolve_tool_exit_code(
                                            raw,
                                            raw_output.as_ref(),
                                            cached_exit,
                                            st,
                                        );
                                        trace.emit(
                                            "tool_end",
                                            json!({
                                                "tool_call_id": tool_call_id,
                                                "turn_id": tool_seq,
                                                "exit_code": exit_code,
                                                "media_count": 0,
                                            }),
                                        );
                                    }
                                }
                                Some(st) if pending_tools.remove(tool_call_id) => {
                                    trace.emit(
                                        "tool_waiting",
                                        json!({
                                            "tool_call_id": tool_call_id,
                                            "status": st,
                                            "waiting": false,
                                        }),
                                    );
                                }
                                _ => {}
                            }
                        }
                        SessionUpdate::StateUpdate {
                            state,
                            background: Some(items),
                            ..
                        } => {
                            bg_state_tasks = items
                                .iter()
                                .map(background_work_item_to_json)
                                .collect();
                            emit_merged_background_tasks(
                                &trace,
                                Some(state.as_str()),
                                &bg_state_tasks,
                                &bg_terminals,
                                &bg_async_tasks,
                            );
                        }
                        SessionUpdate::StateUpdate { .. } => {}
                        SessionUpdate::TerminalUpdate {
                            terminal_id,
                            command,
                            cwd,
                            exit_code,
                            signal,
                            cancellable,
                            ..
                        } => {
                            if !terminal_id.is_empty() {
                                if exit_code.is_some() || signal.is_some() {
                                    bg_terminals.remove(terminal_id);
                                } else {
                                    let entry = bg_terminals
                                        .entry(terminal_id.clone())
                                        .or_insert_with(|| {
                                            json!({
                                                "id": terminal_id,
                                                "kind": "terminal",
                                                "title": command.clone().unwrap_or_else(|| format!("Terminal {terminal_id}")),
                                                "cmd": command.clone().unwrap_or_default(),
                                                "cwd": cwd,
                                                "status": "running",
                                                "cancellable": cancellable.unwrap_or(true),
                                            })
                                        });
                                    if let Some(obj) = entry.as_object_mut() {
                                        if let Some(cmd) = command {
                                            obj.insert("cmd".into(), Value::String(cmd.clone()));
                                            obj.insert("title".into(), Value::String(cmd.clone()));
                                        }
                                        if let Some(c) = cwd {
                                            obj.insert("cwd".into(), Value::String(c.clone()));
                                        }
                                        if let Some(can) = cancellable {
                                            obj.insert("cancellable".into(), Value::Bool(*can));
                                        }
                                    }
                                }
                                emit_merged_background_tasks(
                                    &trace,
                                    None,
                                    &bg_state_tasks,
                                    &bg_terminals,
                                    &bg_async_tasks,
                                );
                            }
                        }
                        SessionUpdate::AsyncTaskUpdate {
                            kind,
                            task_id,
                            status,
                            title,
                            ..
                        } => {
                            if !task_id.is_empty() {
                                let is_done = status
                                    .as_deref()
                                    .is_some_and(is_terminal_tool_status);
                                if is_done {
                                    bg_async_tasks.remove(task_id);
                                } else {
                                    let task_kind = if kind.starts_with("subagent") {
                                        "subagent"
                                    } else {
                                        "async_task"
                                    };
                                    let entry = bg_async_tasks
                                        .entry(task_id.clone())
                                        .or_insert_with(|| {
                                            json!({
                                                "id": task_id,
                                                "kind": task_kind,
                                                "title": title.clone().unwrap_or_else(|| task_id.clone()),
                                                "cmd": "",
                                                "status": status.clone().unwrap_or_else(|| "running".to_owned()),
                                                "cancellable": false,
                                            })
                                        });
                                    if let Some(obj) = entry.as_object_mut() {
                                        if let Some(t) = title {
                                            obj.insert("title".into(), Value::String(t.clone()));
                                        }
                                        if let Some(st) = status {
                                            obj.insert("status".into(), Value::String(st.clone()));
                                        }
                                    }
                                }
                                emit_merged_background_tasks(
                                    &trace,
                                    None,
                                    &bg_state_tasks,
                                    &bg_terminals,
                                    &bg_async_tasks,
                                );
                            }
                        }
                        SessionUpdate::Plan { entries } => {
                            let steps = normalize_plan_entries(entries);
                            trace.emit("plan_update", json!({ "steps": steps }));
                        }
                        SessionUpdate::UsageUpdate {
                            used, size, cost, ..
                        } => {
                            if let (Some(u), Some(s)) = (*used, *size)
                                && s > 0
                            {
                                let cw = ContextWatermark {
                                    tokens: u,
                                    max_tokens: s.min(u32::MAX as u64) as u32,
                                };
                                latest_context = Some(cw);
                                trace.emit("context_update", json!({ "context": cw }));
                            }
                            if let Some(c) =
                                cost.as_ref().and_then(workbench_proto::parse_acp_cost_usd)
                            {
                                last_usage_update_cost = Some(c);
                            }
                            append_log(
                                log_path,
                                &json!({
                                    "ts": now_rfc3339(),
                                    "event": "usage_update",
                                    "peer": peer_name,
                                    "used": used,
                                    "size": size,
                                    "cost": cost,
                                }),
                            );
                        }
                        _ => {}
                    }
                }
            },
            || {
                if !maildir::has_immediate_steer_signal(&inbox_for_steer) {
                    return None;
                }
                let Ok(envs) = maildir::drain_immediate_steers(&inbox_for_steer) else {
                    return None;
                };
                if envs.is_empty() {
                    return None;
                }
                let mut sections: Vec<String> = Vec::new();
                let mut media: Vec<MediaAttachment> = Vec::new();
                let mut steered_ids: Vec<String> = Vec::new();
                let mut count = 0usize;
                for env in &envs {
                    if let Some(ref mid) = env.headers.message_id
                        && !mid.trim().is_empty()
                    {
                        steered_ids.push(mid.trim().to_owned());
                    }
                    if let Some(ref rt) = env.headers.reply_to
                        && !rt.trim().is_empty()
                        && let Ok(mut guard) = steered_reply_targets_ref.lock()
                    {
                        guard.push((PathBuf::from(rt.trim()), env.headers.message_id.clone()));
                    }
                    media.extend(env.headers.media.iter().cloned());
                    let body = env.body.trim();
                    if !body.is_empty() {
                        let is_daemon_managed = trace_attached
                            && env.headers.from.as_deref().is_some_and(
                                workbench_proto::PromptOrigin::is_daemon_managed_maildir_from,
                            );
                        if let Some(ref from) = env.headers.from
                            && !is_daemon_managed
                        {
                            sections.push(format!("[from: {from}]\n{body}"));
                        } else {
                            sections.push(body.to_owned());
                        }
                        count += 1;
                    }
                }
                let combined = sections.join("\n\n---\n\n");
                let (blocks, warnings, _) = build_prompt_blocks(combined, &media, supports_image);
                for warn in warnings {
                    trace.emit("warning", json!({ "message": warn }));
                }
                if blocks.is_empty() {
                    None
                } else {
                    Some((blocks, count.max(1), steered_ids))
                }
            },
            |steered_n, steered_ids| {
                trace.emit(
                    "inbox_steered",
                    json!({ "count": steered_n, "message_ids": steered_ids }),
                );
            },
            || {
                if !maildir::has_cancel_task_signal(&inbox_for_cancel_tasks) {
                    return Vec::new();
                }
                maildir::drain_cancel_task_controls(&inbox_for_cancel_tasks)
                    .unwrap_or_default()
                    .into_iter()
                    .map(|c| (c.kind, c.id))
                    .collect()
            },
        );

        if let Ok(mut extra_targets) = steered_reply_targets.lock() {
            reply_targets.extend(extra_targets.drain(..));
        }

        // Close non-pending tool cards started in this turn that didn't emit an explicit terminal update.
        // Tools explicitly paused in `pending` / `waiting_input` remain open until the user answers.
        for tc_id in turn_started_tools.iter() {
            if !ended_tools.contains(tc_id)
                && !pending_tools.contains(tc_id)
                && ended_tools.insert(tc_id.clone())
            {
                tool_seq = tool_seq.saturating_add(1);
                let exit_code = tool_exit_codes.remove(tc_id).unwrap_or(0);
                tool_outputs.remove(tc_id);
                trace.emit(
                    "tool_end",
                    json!({
                        "tool_call_id": tc_id,
                        "turn_id": tool_seq,
                        "exit_code": exit_code,
                        "media_count": 0,
                    }),
                );
            }
        }

        // Detect poisoned ACP model/executor failure before flushing buffered text to Timeline.
        let poisoned_turn_err: Option<String> = if turn_started_tools.is_empty() && !text_flushed {
            match &turn_res {
                Err(err) if is_poisoned_acp_model_error(err) => Some(err.clone()),
                Ok(turn) if is_poisoned_acp_model_error(&pending_first_text) => {
                    Some(pending_first_text.trim().to_owned())
                }
                Ok(turn) if is_poisoned_acp_model_error(&turn.text) => {
                    Some(turn.text.trim().to_owned())
                }
                _ => None,
            }
        } else {
            None
        };

        if let Some(poison_err) = poisoned_turn_err {
            if self_heal_attempts < MAX_TURN_SELF_HEAL_ATTEMPTS
                && !CANCEL_REQUESTED.load(Ordering::Acquire)
                && !SHUTDOWN_REQUESTED.load(Ordering::Acquire)
            {
                self_heal_attempts += 1;
                append_log(
                    opts.log_path.as_deref(),
                    &json!({
                        "ts": now_rfc3339(),
                        "event": "turn_self_heal_attempt",
                        "peer": opts.name,
                        "session_id": session.session_id,
                        "attempt": self_heal_attempts,
                        "error": poison_err,
                    }),
                );
                let prev_sid = session.session_id.clone();
                match recycle_and_reconnect_session(
                    opts,
                    &mut proc,
                    &caps,
                    &effective_mcp_servers,
                    Some(&prev_sid),
                    opts.resume_session.is_some(),
                    desired_model.as_deref(),
                    desired_effort.as_deref(),
                    desired_mode.as_deref(),
                    boot_timeout,
                    &trace,
                ) {
                    Ok(reconnected) => {
                        proc = reconnected.proc;
                        let _ = reconnected.init;
                        session = reconnected.session;
                        session_opts = reconnected.session_opts;
                        supports_load = reconnected.supports_load;
                        supports_resume = reconnected.supports_resume;
                        supports_restore = supports_load || supports_resume;
                        supports_fork = reconnected.supports_fork;
                        steering_mode = reconnected.steering_mode;
                        supports_native_steer = steering_mode.supports_native_steer();
                        supports_image = reconnected.supports_image;
                        last_announced_commands = proc.metrics.available_commands.clone();
                        trace.emit(
                            "run_start",
                            json!({
                                "model": session_opts.active_model,
                                "provider": provider_label,
                                "shell": "acp",
                                "acp_session_id": session.session_id,
                                "acp_pid": proc.child_pid(),
                                "available_models": session_opts.available_models,
                                "model_options": session_opts.model_options,
                                "thought_level": session_opts.active_thought_level,
                                "thought_config_id": session_opts.thought_config_id,
                                "available_thought_levels": session_opts.available_thought_levels,
                                "mode_config_id": session_opts.mode_config_id,
                                "active_mode": session_opts.active_mode,
                                "mode_options": session_opts.mode_options,
                                "supports_load_session": supports_restore,
                                "supports_native_steer": supports_native_steer,
                                "supports_fork": supports_fork,
                                "available_commands": last_announced_commands,
                                "context": latest_context,
                            }),
                        );
                        // Transparently replay the exact same prompt once inside the same cycle!
                        continue;
                    }
                    Err(reconnect_err) => {
                        let final_msg = format!(
                            "ACP model session failed and automatic reconnect recovery failed ({reconnect_err}; original error: {})",
                            compact_poisoned_error_summary(&poison_err)
                        );
                        emit_turn_fatal_error(
                            &trace,
                            opts,
                            &session.session_id,
                            cycle_id,
                            &session_usage,
                            latest_context,
                            &reply_targets,
                            "acp_poisoned_model_unrecoverable",
                            &final_msg,
                        );
                        break;
                    }
                }
            }

            // Hard circuit breaker: already self-healed once for this message and still failed.
            let final_msg = format!(
                "ACP model session still failed after automatic reconnect recovery: {}",
                compact_poisoned_error_summary(&poison_err)
            );
            emit_turn_fatal_error(
                &trace,
                opts,
                &session.session_id,
                cycle_id,
                &session_usage,
                latest_context,
                &reply_targets,
                "acp_poisoned_model_unrecoverable",
                &final_msg,
            );
            break;
        }

        // Flush any short leading text that was held while checking for poisoned error prefixes.
        if !text_flushed && !pending_first_text.is_empty() {
            let to_emit = std::mem::take(&mut pending_first_text);
            trace.emit("text_delta", json!({ "text": to_emit }));
        }

        match turn_res {
            Ok(turn) => {
                let cycle_usage = merge_turn_cycle_usage(
                    &turn.superseded_usages,
                    turn.usage.as_ref(),
                    last_usage_update_cost,
                );
                if let Some(ref u) = cycle_usage {
                    accumulate_usage(&mut session_usage, u);
                }
                trace.emit(
                    "llm_response",
                    json!({
                        "provider": provider_label,
                        "model": session_opts.active_model,
                        "finish_reason": turn.stop_reason,
                        "usage": cycle_usage,
                    }),
                );

                append_log(
                    opts.log_path.as_deref(),
                    &json!({
                        "ts": now_rfc3339(),
                        "event": "prompt_done",
                        "peer": opts.name,
                        "model": session_opts.active_model,
                        "session_id": session.session_id,
                        "stop_reason": turn.stop_reason,
                        "steered_count": turn.steered_count,
                        "reply_chars": turn.text.len(),
                        "thought_chars": turn.thought.len(),
                        "usage": turn.usage,
                        "mediation": proc.metrics,
                    }),
                );

                for deferred in turn.deferred_steers {
                    pending_deferred_blocks.push_back(deferred);
                }

                if proc.metrics.available_commands != last_announced_commands {
                    last_announced_commands = proc.metrics.available_commands.clone();
                    trace.emit(
                        "run_start",
                        json!({
                            "model": session_opts.active_model,
                            "provider": provider_label,
                            "shell": "acp",
                            "acp_session_id": session.session_id,
                            "available_models": session_opts.available_models,
            "model_options": session_opts.model_options,
                            "thought_level": session_opts.active_thought_level,
                            "thought_config_id": session_opts.thought_config_id,
                            "available_thought_levels": session_opts.available_thought_levels,
                            "supports_load_session": supports_restore,
                            "supports_native_steer": supports_native_steer,
                            "supports_fork": supports_fork,
                            "available_commands": last_announced_commands,
                            "context": latest_context,
                        }),
                    );
                }

                trace.emit(
                    "cycle_end",
                    json!({
                        "cycle_id": cycle_id,
                        "source": "inbox",
                        "reason": turn.stop_reason,
                        "exit_code": 0,
                        "turns": (1 + turn.steered_count) as u64,
                        "cycle_usage": cycle_usage,
                        "session_usage": session_usage,
                        "context": latest_context,
                    }),
                );
                trace.emit("idle", json!({ "active_holds": 0 }));
                deliver_replies(
                    &opts.name,
                    &reply_targets,
                    opts.notify.as_deref(),
                    &turn.text,
                    0,
                );
            }
            Err(err) => {
                if !trace.is_attached() {
                    eprintln!("anix-acp bridge [{}]: turn error: {err}", opts.name);
                }
                trace.emit(
                    "provider_error",
                    json!({
                        "code": "acp_error",
                        "message": err,
                    }),
                );
                if proc.metrics.available_commands != last_announced_commands {
                    last_announced_commands = proc.metrics.available_commands.clone();
                    trace.emit(
                        "run_start",
                        json!({
                            "model": session_opts.active_model,
                            "provider": provider_label,
                            "shell": "acp",
                            "acp_session_id": session.session_id,
                            "available_models": session_opts.available_models,
            "model_options": session_opts.model_options,
                            "thought_level": session_opts.active_thought_level,
                            "thought_config_id": session_opts.thought_config_id,
                            "available_thought_levels": session_opts.available_thought_levels,
                            "supports_load_session": supports_restore,
                            "supports_native_steer": supports_native_steer,
                            "supports_fork": supports_fork,
                            "available_commands": last_announced_commands,
                            "context": latest_context,
                        }),
                    );
                }

                trace.emit(
                    "cycle_end",
                    json!({
                        "cycle_id": cycle_id,
                        "source": "inbox",
                        "reason": "error",
                        "exit_code": 1,
                        "turns": 1,
                        "session_usage": session_usage,
                        "context": latest_context,
                    }),
                );
                trace.emit("idle", json!({ "active_holds": 0 }));

                append_log(
                    opts.log_path.as_deref(),
                    &json!({
                        "ts": now_rfc3339(),
                        "event": "prompt_error",
                        "peer": opts.name,
                        "session_id": session.session_id,
                        "error": err,
                    }),
                );
                deliver_replies(
                    &opts.name,
                    &reply_targets,
                    opts.notify.as_deref(),
                    &format!("ACP turn failed: {err}"),
                    1,
                );
            }
        }
        break;
        }

        cycles_completed += 1;
    }

    trace.emit("run_end", json!({ "exit_code": 0 }));
    proc.shutdown();
    Ok(())
}

/// Detect poisoned ACP subprocess states where model catalog / executor failed to initialize
/// (e.g. `agy` cold-start returning empty models, `Unknown model ID: gemini-4-neon`, or
/// `failed to construct executor: unknown model key MODEL_PLACEHOLDER_M535`).
pub fn is_poisoned_acp_model_error(msg: &str) -> bool {
    let low = msg.to_ascii_lowercase();
    low.contains("unknown model id")
        || low.contains("unknown model key")
        || low.contains("failed to construct executor")
        || low.contains("without an active model")
        || low.contains("not available without an active model")
}

fn looks_like_poisoned_error_prefix(buf: &str) -> bool {
    if is_poisoned_acp_model_error(buf) {
        return true;
    }
    if buf.len() > 384 {
        return false;
    }
    let trimmed = buf.trim_start();
    if trimmed.len() < 28 {
        return true;
    }
    let low = trimmed.to_ascii_lowercase();
    low.starts_with('⚠')
        || low.starts_with('✗')
        || low.starts_with("❌")
        || low.starts_with("error")
        || low.starts_with("failed")
        || low.starts_with("unknown")
        || low.starts_with("model")
        || low.starts_with("not available")
        || low.starts_with("without")
        || low.starts_with("rpc")
        || low.starts_with("invalid")
}

fn compact_poisoned_error_summary(raw: &str) -> String {
    let single_line = raw
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    let clean = single_line
        .trim_start_matches('⚠')
        .trim_start_matches('✗')
        .trim();
    if clean.chars().count() <= 240 {
        clean.to_owned()
    } else {
        let truncated: String = clean.chars().take(240).collect();
        format!("{truncated}…")
    }
}

fn self_heal_backoff() -> Duration {
    let ms = std::env::var("ANIX_ACP_SELF_HEAL_BACKOFF_MS")
        .ok()
        .and_then(|s| s.trim().parse::<u64>().ok())
        .unwrap_or(1000)
        .min(10_000);
    Duration::from_millis(ms)
}

#[allow(clippy::too_many_arguments)]
fn emit_turn_fatal_error(
    trace: &TraceSink,
    opts: &BridgeOptions,
    session_id: &str,
    cycle_id: u64,
    session_usage: &TokenUsage,
    latest_context: Option<ContextWatermark>,
    reply_targets: &[(PathBuf, Option<String>)],
    code: &str,
    message: &str,
) {
    if !trace.is_attached() {
        eprintln!("anix-acp bridge [{}]: fatal error ({code}): {message}", opts.name);
    }
    trace.emit(
        "provider_error",
        json!({
            "code": code,
            "message": message,
        }),
    );
    trace.emit(
        "cycle_end",
        json!({
            "cycle_id": cycle_id,
            "source": "inbox",
            "reason": "error",
            "exit_code": 1,
            "turns": 1,
            "session_usage": session_usage,
            "context": latest_context,
        }),
    );
    trace.emit("idle", json!({ "active_holds": 0 }));
    append_log(
        opts.log_path.as_deref(),
        &json!({
            "ts": now_rfc3339(),
            "event": "prompt_error",
            "peer": opts.name,
            "session_id": session_id,
            "code": code,
            "error": message,
        }),
    );
    deliver_replies(
        &opts.name,
        reply_targets,
        opts.notify.as_deref(),
        &format!("ACP turn failed: {message}"),
        1,
    );
}

struct ReconnectedAcpSession {
    proc: AcpProcess,
    init: crate::client::InitializeReport,
    session: crate::client::SessionInitReport,
    session_opts: SessionModelOptions,
    supports_load: bool,
    supports_resume: bool,
    supports_fork: bool,
    steering_mode: NativeSteeringMode,
    supports_image: bool,
}

#[allow(clippy::too_many_arguments)]
fn recycle_and_reconnect_session(
    opts: &BridgeOptions,
    current_proc: &mut AcpProcess,
    caps: &ClientCapabilities,
    effective_mcp_servers: &[McpServerSpec],
    previous_session_id: Option<&str>,
    strict_resume_existing: bool,
    desired_model: Option<&str>,
    desired_effort: Option<&str>,
    desired_mode: Option<&str>,
    boot_timeout: Duration,
    trace: &TraceSink,
) -> Result<ReconnectedAcpSession, String> {
    // 1. Detach/kill current ACP connection first, then recycle shared mux upstream if multiplexed.
    current_proc.shutdown();
    if let Some(ref mux_sock) = opts.mux_sock {
        let _ = crate::mux::request_mux_recycle(mux_sock, Duration::from_secs(5));
    }

    // 2. Bounded backoff before respawning fresh upstream process.
    let backoff = self_heal_backoff();
    if !backoff.is_zero() && !SHUTDOWN_REQUESTED.load(Ordering::Acquire) {
        thread::sleep(backoff);
    }

    // 3. Reconnect to mux (triggers clean lazy respawn) or spawn fresh dedicated subprocess.
    let (mut proc, effective_agy_skip_permissions) = if let Some(ref mux_sock) = opts.mux_sock {
        match AcpProcess::connect_mux(mux_sock, &opts.cwd, opts.permission, false, opts.raw_trace) {
            Ok(p) => (
                p,
                opts.name.eq_ignore_ascii_case("agy") && opts.agy_skip_permissions,
            ),
            Err(_) => {
                let spawn_args = build_dedicated_spawn_args(opts);
                let skip_perms = opts.name.eq_ignore_ascii_case("agy")
                    && spawn_args
                        .iter()
                        .any(|a| a == "--dangerously-skip-permissions");
                let p = AcpProcess::spawn(
                    &opts.command,
                    &spawn_args,
                    &opts.cwd,
                    opts.permission,
                    false,
                    opts.show_stderr,
                    opts.raw_trace,
                )?;
                (p, skip_perms)
            }
        }
    } else {
        let spawn_args = build_dedicated_spawn_args(opts);
        let skip_perms = opts.name.eq_ignore_ascii_case("agy")
            && spawn_args
                .iter()
                .any(|a| a == "--dangerously-skip-permissions");
        let p = AcpProcess::spawn(
            &opts.command,
            &spawn_args,
            &opts.cwd,
            opts.permission,
            false,
            opts.show_stderr,
            opts.raw_trace,
        )?;
        (p, skip_perms)
    };

    if let Some(ref ipc_path) = opts.approve_ipc {
        proc.set_approval_broker(Some(ApprovalBroker {
            ipc_path: ipc_path.clone(),
            worker_id: opts.worker_id.clone(),
        }));
    }
    proc.set_disable_elicitation(opts.disable_elicitation);

    // 4. Re-run initialize + session restore (falling back to new_session for brand-new sessions).
    let init = proc.initialize(caps.clone(), boot_timeout)?;
    let supports_load = init
        .agent_capabilities
        .get("loadSession")
        .or_else(|| init.agent_capabilities.get("load_session"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let supports_resume = init
        .agent_capabilities
        .get("sessionCapabilities")
        .or_else(|| init.agent_capabilities.get("session_capabilities"))
        .and_then(|sc| sc.get("resume"))
        .is_some_and(|v| !v.is_null() && v.as_bool() != Some(false));
    let supports_fork = init
        .agent_capabilities
        .get("sessionCapabilities")
        .or_else(|| init.agent_capabilities.get("session_capabilities"))
        .and_then(|sc| sc.get("fork"))
        .is_some_and(|v| !v.is_null() && v.as_bool() != Some(false));
    let steering_mode = NativeSteeringMode::detect(&init, &opts.name);
    let supports_image = init
        .agent_capabilities
        .get("promptCapabilities")
        .or_else(|| init.agent_capabilities.get("prompt_capabilities"))
        .and_then(|pc| pc.get("image"))
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let restore_target = opts.resume_session.as_deref().or(previous_session_id);
    let session = if let Some(sid) = restore_target.filter(|s| !s.trim().is_empty()) {
        if supports_load {
            match proc.load_session(sid, effective_mcp_servers, boot_timeout) {
                Ok(s) => s,
                Err(err) if !strict_resume_existing => {
                    let _ = err;
                    proc.new_session(effective_mcp_servers, boot_timeout)?
                }
                Err(err) => return Err(err),
            }
        } else if supports_resume {
            match proc.resume_session(sid, effective_mcp_servers, boot_timeout) {
                Ok(s) => s,
                Err(err) if !strict_resume_existing => {
                    let _ = err;
                    proc.new_session(effective_mcp_servers, boot_timeout)?
                }
                Err(err) => return Err(err),
            }
        } else if !strict_resume_existing {
            proc.new_session(effective_mcp_servers, boot_timeout)?
        } else {
            return Err(format!(
                "ACP server `{}` supports neither session/load nor session/resume during self-heal",
                opts.name
            ));
        }
    } else {
        proc.new_session(effective_mcp_servers, boot_timeout)?
    };

    let mut session_opts = extract_session_options(&session.raw, &opts.name);
    reconcile_agy_bypass_mode(&opts.name, effective_agy_skip_permissions, &mut session_opts);

    let _ = apply_session_config(
        &mut proc,
        &session.session_id,
        &opts.name,
        effective_agy_skip_permissions,
        &mut session_opts,
        desired_model,
        desired_effort,
        desired_mode,
        boot_timeout,
        trace,
        false,
        false,
    );

    Ok(ReconnectedAcpSession {
        proc,
        init,
        session,
        session_opts,
        supports_load,
        supports_resume,
        supports_fork,
        steering_mode,
        supports_image,
    })
}

struct ApplyConfigOutcome {
    #[allow(dead_code)]
    changed: bool,
    poisoned_model_error: Option<String>,
}

pub(crate) struct SessionModelOptions {
    pub(crate) model_config_id: Option<String>,
    pub(crate) active_model: String,
    pub(crate) available_models: Vec<String>,
    pub(crate) model_options: Vec<ModelOptionInfo>,
    pub(crate) thought_config_id: Option<String>,
    pub(crate) active_thought_level: Option<String>,
    pub(crate) available_thought_levels: Vec<String>,
    pub(crate) mode_config_id: Option<String>,
    pub(crate) active_mode: Option<String>,
    pub(crate) available_modes: Vec<String>,
    pub(crate) mode_options: Vec<ModeOptionInfo>,
}

/// Apply live or startup model / reasoning-effort / mode updates over ACP JSON-RPC without
/// respawning the underlying ACP process.
#[allow(clippy::too_many_arguments)]
fn apply_session_config(
    proc: &mut AcpProcess,
    session_id: &str,
    peer_name: &str,
    agy_skip_permissions: bool,
    session_opts: &mut SessionModelOptions,
    requested_model: Option<&str>,
    requested_effort: Option<&str>,
    requested_mode: Option<&str>,
    timeout: Duration,
    trace: &TraceSink,
    is_live_update: bool,
    suppress_poisoned_warning: bool,
) -> ApplyConfigOutcome {
    let mut changed = false;
    let mut poisoned_model_error: Option<String> = None;

    if let Some(raw_model) = requested_model
        && !raw_model.trim().is_empty()
        && raw_model.trim() != "default"
    {
        let target = resolve_acp_model_value(
            raw_model.trim(),
            &session_opts.active_model,
            &session_opts.available_models,
        );
        if !target.eq_ignore_ascii_case(&session_opts.active_model) {
            let set_res = if let Some(ref model_cfg_id) = session_opts.model_config_id {
                match proc.set_config_option(session_id, model_cfg_id, &target, timeout) {
                    Ok(v) => Ok(v),
                    Err(cfg_err) if is_method_not_found_error(&cfg_err) => {
                        proc.set_model(session_id, &target, timeout)
                    }
                    Err(cfg_err) => Err(cfg_err),
                }
            } else {
                match proc.set_model(session_id, &target, timeout) {
                    Ok(v) => Ok(v),
                    Err(model_err) if is_method_not_found_error(&model_err) => {
                        proc.set_config_option(session_id, "model", &target, timeout)
                    }
                    Err(model_err) => Err(model_err),
                }
            };
            match set_res {
                Ok(resp_val) => {
                    session_opts.active_model = target.clone();
                    changed = true;
                    if resp_val.get("configOptions").is_some() {
                        let updated = extract_session_options(&resp_val, &target);
                        if !updated.active_model.is_empty() {
                            session_opts.active_model = updated.active_model;
                        }
                        if !updated.available_models.is_empty() {
                            session_opts.available_models = updated.available_models;
                        }
                        if !updated.model_options.is_empty() {
                            session_opts.model_options = updated.model_options;
                        }
                        if !updated.available_thought_levels.is_empty() {
                            session_opts.thought_config_id = updated.thought_config_id;
                            session_opts.active_thought_level = updated.active_thought_level;
                            session_opts.available_thought_levels =
                                updated.available_thought_levels;
                        }
                        if !updated.available_modes.is_empty() {
                            session_opts.mode_config_id = updated.mode_config_id;
                            session_opts.active_mode = updated.active_mode;
                            session_opts.available_modes = updated.available_modes;
                            session_opts.mode_options = updated.mode_options;
                        }
                    }
                }
                Err(err) => {
                    let is_poisoned = is_poisoned_acp_model_error(&err);
                    if is_poisoned {
                        poisoned_model_error = Some(err.clone());
                    }
                    if !(is_poisoned && suppress_poisoned_warning) {
                        trace.emit(
                            "warning",
                            json!({ "message": format!("ACP model `{target}` rejected ({err}); keeping `{}`", session_opts.active_model) }),
                        );
                    }
                }
            }
        }
    }

    if let Some(raw_effort) = requested_effort {
        let trimmed = raw_effort.trim();
        let cfg_id = session_opts
            .thought_config_id
            .as_deref()
            .unwrap_or("thought_level");
        if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("default") {
            if is_live_update {
                let fallback = ["default", "auto", "medium"].iter().find_map(|cand| {
                    session_opts
                        .available_thought_levels
                        .iter()
                        .find(|v| v.eq_ignore_ascii_case(cand))
                        .cloned()
                });
                if let Some(target_effort) = fallback
                    && session_opts
                        .active_thought_level
                        .as_deref()
                        .is_none_or(|cur| !cur.eq_ignore_ascii_case(&target_effort))
                {
                    match proc.set_config_option(session_id, cfg_id, &target_effort, timeout) {
                        Ok(_) => {
                            session_opts.active_thought_level = Some(target_effort);
                            changed = true;
                        }
                        Err(err) => {
                            trace.emit(
                                "warning",
                                json!({ "message": format!("ACP {cfg_id} reset `{target_effort}` rejected ({err})") }),
                            );
                        }
                    }
                }
            }
        } else {
            let target_effort =
                resolve_acp_effort_value(trimmed, &session_opts.available_thought_levels);
            if session_opts
                .active_thought_level
                .as_deref()
                .is_none_or(|cur| !cur.eq_ignore_ascii_case(&target_effort))
            {
                match proc.set_config_option(session_id, cfg_id, &target_effort, timeout) {
                    Ok(_) => {
                        session_opts.active_thought_level = Some(target_effort);
                        changed = true;
                    }
                    Err(err) => {
                        trace.emit(
                            "warning",
                            json!({ "message": format!("ACP {cfg_id} `{target_effort}` rejected ({err})") }),
                        );
                    }
                }
            }
        }
    }

    if let Some(raw_mode) = requested_mode
        && !raw_mode.trim().is_empty()
    {
        let requested = raw_mode.trim();
        let req_agy_bypass = workbench_proto::is_agy_bypass_mode(peer_name, Some(requested));
        if req_agy_bypass {
            if agy_skip_permissions {
                session_opts.active_mode = Some(workbench_proto::AGY_BYPASS_MODE_ID.to_owned());
            } else {
                trace.emit(
                    "warning",
                    json!({ "message": "ACP mode `bypassPermissions` requires switching to the `agy-yolo` pool" }),
                );
            }
        } else if agy_skip_permissions && peer_name.eq_ignore_ascii_case("agy") {
            trace.emit(
                "warning",
                json!({ "message": format!("ACP mode `{requested}` requires returning from `agy-yolo` to the standard `agy` pool") }),
            );
        } else if session_opts.mode_config_id.is_some() || !session_opts.available_modes.is_empty()
        {
            // Only send `session/set_config_option` for mode when the ACP server actually advertises
            // a `mode` config option (`mode_config_id` or `available_modes`).
            let resolved_mode = resolve_acp_mode_value(requested, &session_opts.available_modes);
            if let Some(target) = resolved_mode.or_else(|| {
                session_opts
                    .available_modes
                    .is_empty()
                    .then(|| requested.to_owned())
            }) && session_opts.active_mode.as_deref() != Some(target.as_str())
            {
                let cfg_id = session_opts.mode_config_id.as_deref().unwrap_or("mode");
                match proc.set_config_option(session_id, cfg_id, &target, timeout) {
                    Ok(resp_val) => {
                        session_opts.active_mode = Some(target.clone());
                        changed = true;
                        if resp_val.get("configOptions").is_some() {
                            let updated =
                                extract_session_options(&resp_val, &session_opts.active_model);
                            if !updated.available_modes.is_empty() {
                                session_opts.mode_config_id = updated.mode_config_id;
                                if updated.active_mode.is_some() {
                                    session_opts.active_mode = updated.active_mode;
                                }
                                session_opts.available_modes = updated.available_modes;
                                session_opts.mode_options = updated.mode_options;
                            }
                        }
                    }
                    Err(err) => {
                        trace.emit(
                            "warning",
                            json!({ "message": format!("ACP mode `{target}` not applied ({err})") }),
                        );
                    }
                }
            }
        }
    }

    reconcile_agy_bypass_mode(peer_name, agy_skip_permissions, session_opts);

    ApplyConfigOutcome {
        changed,
        poisoned_model_error,
    }
}

/// Inject Antigravity's synthetic process-level `bypassPermissions` ("Turbo") choice
/// into `mode_options` (without polluting server-side `available_modes`), and lock `active_mode`
/// to `bypassPermissions` whenever this bridge is attached to an `--dangerously-skip-permissions`
/// server process.
fn reconcile_agy_bypass_mode(
    peer_name: &str,
    agy_skip_permissions: bool,
    session_opts: &mut SessionModelOptions,
) {
    if !peer_name.eq_ignore_ascii_case("agy") {
        return;
    }
    if !session_opts.mode_options.is_empty()
        && !session_opts.mode_options.iter().any(|opt| {
            opt.id
                .eq_ignore_ascii_case(workbench_proto::AGY_BYPASS_MODE_ID)
        })
    {
        let insert_idx = session_opts
            .mode_options
            .iter()
            .position(|opt| opt.id.eq_ignore_ascii_case("auto"))
            .map(|i| i + 1)
            .unwrap_or(session_opts.mode_options.len());
        session_opts
            .mode_options
            .insert(insert_idx, workbench_proto::agy_bypass_mode_option());
    }
    if agy_skip_permissions {
        session_opts.active_mode = Some(workbench_proto::AGY_BYPASS_MODE_ID.to_owned());
    }
}

fn is_method_not_found_error(err: &str) -> bool {
    err.contains("-32601") || err.to_ascii_lowercase().contains("method not found")
}

fn model_value_matches_request(candidate: &str, requested: &str) -> bool {
    if candidate.eq_ignore_ascii_case(requested) {
        return true;
    }
    if let Some((group, model)) = parse_json_model_tuple(candidate) {
        return model.eq_ignore_ascii_case(requested)
            || format!("{group}/{model}").eq_ignore_ascii_case(requested);
    }
    false
}

/// Resolve a requested model name (which may be a short name such as `deepseek-flash` from
/// imported session metadata or `provider/model`) to the exact ACP option value advertised in
/// `configOptions`, preferring the currently active account/provider group when ambiguous.
fn resolve_acp_model_value(requested: &str, active: &str, available: &[String]) -> String {
    if !active.is_empty() && model_value_matches_request(active, requested) {
        return active.to_owned();
    }
    if let Some(exact) = available.iter().find(|v| v.eq_ignore_ascii_case(requested)) {
        return exact.clone();
    }
    if let Some(qualified) = available.iter().find(|v| {
        parse_json_model_tuple(v)
            .is_some_and(|(g, m)| format!("{g}/{m}").eq_ignore_ascii_case(requested))
    }) {
        return qualified.clone();
    }
    let active_group = parse_json_model_tuple(active).map(|(g, _)| g);
    let mut first_match: Option<String> = None;
    for cand in available {
        if let Some((g, m)) = parse_json_model_tuple(cand)
            && m.eq_ignore_ascii_case(requested)
        {
            if active_group
                .as_deref()
                .is_some_and(|ag| g.eq_ignore_ascii_case(ag))
            {
                return cand.clone();
            }
            if first_match.is_none() {
                first_match = Some(cand.clone());
            }
        }
    }
    first_match.unwrap_or_else(|| requested.to_owned())
}

fn resolve_acp_effort_value(requested: &str, available: &[String]) -> String {
    if available.is_empty() {
        return requested.to_owned();
    }
    if let Some(exact) = available.iter().find(|v| v.eq_ignore_ascii_case(requested)) {
        return exact.clone();
    }
    let aliases: &[&str] = match requested.to_ascii_lowercase().as_str() {
        "xhigh" => &["xhigh", "max", "high"],
        "max" => &["max", "xhigh", "high"],
        "medium" => &["medium", "med", "high", "low"],
        "none" | "minimal" => &["none", "off", "minimal", "low"],
        "off" => &["off", "none", "low"],
        _ => &[],
    };
    for cand in aliases {
        if let Some(found) = available.iter().find(|v| v.eq_ignore_ascii_case(cand)) {
            return found.clone();
        }
    }
    requested.to_owned()
}

/// Flatten both flat `SessionConfigSelectOption[]` (`{ value }`) and grouped
/// `SessionConfigSelectGroup[]` (`{ group, options: [{ value }] }`) from ACP `configOptions`.
fn collect_config_option_values(choices: &[Value], out: &mut Vec<String>) {
    for choice in choices {
        if let Some(val) = choice.get("value").and_then(Value::as_str) {
            if !out.iter().any(|x| x == val) {
                out.push(val.to_owned());
            }
        } else if let Some(nested) = choice.get("options").and_then(Value::as_array) {
            collect_config_option_values(nested, out);
        }
    }
}

/// Collect model IDs together with their human display label and optional provider group from
/// flat or grouped ACP `configOptions`.
fn collect_model_options(
    choices: &[Value],
    group_label: Option<&str>,
    ids: &mut Vec<String>,
    options: &mut Vec<ModelOptionInfo>,
) {
    for choice in choices {
        if let Some(val) = choice.get("value").and_then(Value::as_str) {
            if !ids.iter().any(|x| x == val) {
                ids.push(val.to_owned());
                let label = choice
                    .get("name")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToOwned::to_owned)
                    .unwrap_or_else(|| format_model_display_label(val));
                options.push(ModelOptionInfo {
                    id: val.to_owned(),
                    label,
                    group: group_label.map(ToOwned::to_owned),
                });
            }
        } else if let Some(nested) = choice.get("options").and_then(Value::as_array) {
            let next_group = choice
                .get("name")
                .or_else(|| choice.get("group"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .or(group_label);
            collect_model_options(nested, next_group, ids, options);
        }
    }
}

/// Collect backend permission / execution mode IDs together with their human display label,
/// optional description, and optional group from flat or grouped ACP `configOptions`.
fn collect_mode_options(
    choices: &[Value],
    group_label: Option<&str>,
    ids: &mut Vec<String>,
    options: &mut Vec<ModeOptionInfo>,
) {
    for choice in choices {
        if let Some(val) = choice
            .get("value")
            .or_else(|| choice.get("id"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            if !ids.iter().any(|x| x == val) {
                ids.push(val.to_owned());
                let label = choice
                    .get("name")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToOwned::to_owned)
                    .unwrap_or_else(|| val.to_owned());
                let description = choice
                    .get("description")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToOwned::to_owned);
                options.push(ModeOptionInfo {
                    id: val.to_owned(),
                    label,
                    description,
                    group: group_label.map(ToOwned::to_owned),
                });
            }
        } else if let Some(nested) = choice.get("options").and_then(Value::as_array) {
            let next_group = choice
                .get("name")
                .or_else(|| choice.get("group"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .or(group_label);
            collect_mode_options(nested, next_group, ids, options);
        }
    }
}

fn resolve_acp_mode_value(requested: &str, available: &[String]) -> Option<String> {
    if available.is_empty() {
        return None;
    }
    if let Some(exact) = available.iter().find(|v| v.eq_ignore_ascii_case(requested)) {
        return Some(exact.clone());
    }
    let candidates: &[&str] = match requested.to_ascii_lowercase().as_str() {
        "plan" => &["plan", "architect", "readonly", "read-only"],
        "auto" => &[
            "auto",
            "agent-full-access",
            "full-access",
            "full_access",
            "danger-full-access",
            "bypassPermissions",
            "dontAsk",
            "yolo",
            "acceptEdits",
            "default",
        ],
        "default" | "ask" => &[
            "default",
            "ask",
            "workspace-write",
            "agent",
            "code",
            "normal",
            "standard",
        ],
        _ => &[],
    };
    for cand in candidates {
        if let Some(found) = available.iter().find(|v| v.eq_ignore_ascii_case(cand)) {
            return Some(found.clone());
        }
    }
    None
}

pub(crate) fn extract_session_options(raw: &Value, fallback_name: &str) -> SessionModelOptions {
    // 1. Prefer structured ACP `configOptions` (`category == "model"` & `category == "thought_level"`),
    // which cleanly separate base model IDs from reasoning effort tiers (avoiding flat `[low]`/`[max]`
    // combinatorial duplication in legacy `models.availableModels`).
    let mut model_config_id = None;
    let mut cfg_current_model = None;
    let mut cfg_models: Vec<String> = Vec::new();
    let mut cfg_model_options: Vec<ModelOptionInfo> = Vec::new();
    let mut thought_config_id = None;
    let mut active_thought_level = None;
    let mut available_thought_levels: Vec<String> = Vec::new();
    let mut mode_config_id = None;
    let mut active_mode = None;
    let mut available_modes: Vec<String> = Vec::new();
    let mut mode_options: Vec<ModeOptionInfo> = Vec::new();

    if let Some(opts) = raw.get("configOptions").and_then(Value::as_array) {
        for opt in opts {
            let cat = opt.get("category").and_then(Value::as_str).unwrap_or("");
            let id = opt.get("id").and_then(Value::as_str).unwrap_or("");

            if cat.eq_ignore_ascii_case("model") || id.eq_ignore_ascii_case("model") {
                if model_config_id.is_none() && !id.is_empty() {
                    model_config_id = Some(id.to_owned());
                }
                if cfg_current_model.is_none() {
                    cfg_current_model = opt
                        .get("currentValue")
                        .and_then(Value::as_str)
                        .map(ToOwned::to_owned);
                }
                if let Some(choices) = opt.get("options").and_then(Value::as_array) {
                    collect_model_options(choices, None, &mut cfg_models, &mut cfg_model_options);
                }
            } else if cat.eq_ignore_ascii_case("thought_level")
                || id.eq_ignore_ascii_case("thought_level")
                || id.eq_ignore_ascii_case("reasoning_effort")
            {
                if thought_config_id.is_none() && !id.is_empty() {
                    thought_config_id = Some(id.to_owned());
                }
                if active_thought_level.is_none() {
                    active_thought_level = opt
                        .get("currentValue")
                        .and_then(Value::as_str)
                        .map(ToOwned::to_owned);
                }
                if let Some(choices) = opt.get("options").and_then(Value::as_array) {
                    collect_config_option_values(choices, &mut available_thought_levels);
                }
            } else if cat.eq_ignore_ascii_case("mode") || id.eq_ignore_ascii_case("mode") {
                if mode_config_id.is_none() && !id.is_empty() {
                    mode_config_id = Some(id.to_owned());
                }
                if active_mode.is_none() {
                    active_mode = opt
                        .get("currentValue")
                        .and_then(Value::as_str)
                        .map(ToOwned::to_owned);
                }
                if let Some(choices) = opt.get("options").and_then(Value::as_array) {
                    collect_mode_options(choices, None, &mut available_modes, &mut mode_options);
                }
            }
        }
    }

    if mode_options.is_empty()
        && let Some(modes_obj) = raw.get("modes").and_then(Value::as_object)
    {
        if active_mode.is_none() {
            active_mode = modes_obj
                .get("currentModeId")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned);
        }
        if let Some(choices) = modes_obj.get("availableModes").and_then(Value::as_array) {
            collect_mode_options(choices, None, &mut available_modes, &mut mode_options);
        }
    }

    // 2. Fall back to legacy top-level `models` object only if `configOptions` has no `model` entry.
    let legacy_current = raw
        .get("models")
        .and_then(|m| m.get("currentModelId"))
        .and_then(Value::as_str)
        .map(ToOwned::to_owned);
    let legacy_model_options: Vec<ModelOptionInfo> = raw
        .get("models")
        .and_then(|m| m.get("availableModels"))
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|v| {
                    let id = v.get("modelId").and_then(Value::as_str)?;
                    let label = v
                        .get("name")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(ToOwned::to_owned)
                        .unwrap_or_else(|| format_model_display_label(id));
                    Some(ModelOptionInfo {
                        id: id.to_owned(),
                        label,
                        group: None,
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    let legacy_models: Vec<String> = legacy_model_options.iter().map(|o| o.id.clone()).collect();

    let (active_model, available_models, model_options) =
        if !cfg_models.is_empty() || cfg_current_model.is_some() {
            (
                cfg_current_model
                    .or(legacy_current)
                    .unwrap_or_else(|| fallback_name.to_owned()),
                if cfg_models.is_empty() {
                    legacy_models
                } else {
                    cfg_models
                },
                if cfg_model_options.is_empty() {
                    legacy_model_options
                } else {
                    cfg_model_options
                },
            )
        } else {
            (
                legacy_current.unwrap_or_else(|| fallback_name.to_owned()),
                legacy_models,
                legacy_model_options,
            )
        };

    SessionModelOptions {
        model_config_id,
        active_model,
        available_models,
        model_options,
        thought_config_id,
        active_thought_level,
        available_thought_levels,
        mode_config_id,
        active_mode,
        available_modes,
        mode_options,
    }
}

fn is_session_lock_conflict_error(err: &str) -> bool {
    let low = err.to_ascii_lowercase();
    low.contains("already owned by an active write handle")
        || low.contains("already locked")
        || low.contains("active write handle")
}

/// Only report `waiting for input` for explicit user-wait statuses, or for ACP's generic
/// `"pending"` status when the tool itself is an interactive user-question tool.
/// Ordinary ACP tools (e.g. `call_mcp_tool` / `anix.wait`, `run_command`) emit `status: "pending"`
/// while queued or awaiting a tool result — they are NOT waiting for human input.
fn is_waiting_tool_call(status: &str, is_interactive_question: bool) -> bool {
    match status.to_ascii_lowercase().as_str() {
        "waiting"
        | "waiting_input"
        | "waiting_for_input"
        | "awaiting_input"
        | "awaiting_confirmation"
        | "requires_action" => true,
        "pending" => is_interactive_question,
        _ => false,
    }
}

fn is_terminal_tool_status(status: &str) -> bool {
    matches!(
        status.to_ascii_lowercase().as_str(),
        "completed" | "failed" | "cancelled" | "canceled" | "error" | "stopped" | "exited"
    )
}

fn extract_tool_backgrounded(raw: &Value, status: Option<&str>) -> bool {
    if status.is_some_and(|s| s.eq_ignore_ascii_case("backgrounded")) {
        return true;
    }
    if raw.get("backgrounded").and_then(Value::as_bool) == Some(true) {
        return true;
    }
    if let Some(meta) = raw.get("_meta") {
        if meta.get("backgrounded").and_then(Value::as_bool) == Some(true) {
            return true;
        }
        if meta
            .get("jetbrains")
            .and_then(|j| j.get("air"))
            .and_then(|a| a.get("backgrounded"))
            .and_then(Value::as_bool)
            == Some(true)
        {
            return true;
        }
    }
    false
}

fn extract_tool_cancellable(raw: &Value) -> bool {
    raw.get("capabilities")
        .and_then(|c| c.get("cancel"))
        .is_some_and(|v| !v.is_null() && v.as_bool() != Some(false))
}

fn extract_tool_terminal_id(raw: &Value) -> Option<String> {
    raw.get("terminalId")
        .or_else(|| raw.get("terminal_id"))
        .or_else(|| {
            raw.get("_meta")
                .and_then(|m| m.get("terminal_info"))
                .and_then(|t| t.get("terminal_id").or_else(|| t.get("terminalId")))
        })
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
}

fn background_work_item_to_json(item: &BackgroundWorkItem) -> Value {
    match item {
        BackgroundWorkItem::ToolCall { tool_call_id, .. } => json!({
            "id": tool_call_id,
            "kind": "tool_call",
            "title": tool_call_id,
            "cmd": "",
            "status": "running",
            "cancellable": true,
        }),
        BackgroundWorkItem::Terminal { terminal_id, .. } => json!({
            "id": terminal_id,
            "kind": "terminal",
            "title": format!("Terminal {terminal_id}"),
            "cmd": "",
            "status": "running",
            "cancellable": true,
        }),
        BackgroundWorkItem::Subagent { session_id, .. } => json!({
            "id": session_id,
            "kind": "subagent",
            "title": format!("Subagent {session_id}"),
            "cmd": "",
            "status": "running",
            "cancellable": false,
        }),
        BackgroundWorkItem::Other { kind, raw } => json!({
            "id": raw.get("id").and_then(Value::as_str).unwrap_or(kind),
            "kind": kind,
            "title": raw.get("title").and_then(Value::as_str).unwrap_or(kind),
            "cmd": "",
            "status": "running",
            "cancellable": false,
        }),
    }
}

fn emit_merged_background_tasks(
    trace: &TraceSink,
    state: Option<&str>,
    state_items: &[Value],
    terminals: &HashMap<String, Value>,
    async_tasks: &HashMap<String, Value>,
) {
    let mut merged: Vec<Value> = Vec::new();
    let mut seen: HashSet<(String, String)> = HashSet::new();
    // Prefer richer terminal/async entries first, then append any additional `state_update.background` items.
    for val in terminals.values().chain(async_tasks.values()) {
        let kind = val
            .get("kind")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        let id = val
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        if !id.is_empty() && seen.insert((kind, id)) {
            merged.push(val.clone());
        }
    }
    for val in state_items {
        let kind = val
            .get("kind")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        let id = val
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        if !id.is_empty() && seen.insert((kind, id)) {
            merged.push(val.clone());
        }
    }
    trace.emit(
        "background_tasks_update",
        json!({
            "state": state,
            "tasks": merged,
        }),
    );
}

fn is_generic_tool_title(s: &str) -> bool {
    let t = s.trim();
    t.is_empty()
        || t.starts_with("Run ")
        || t.eq_ignore_ascii_case("Editing files")
        || t.eq_ignore_ascii_case("Web search")
        || t.eq_ignore_ascii_case("Guardian Review")
}

fn resolve_effective_tool_name(
    raw_tool_name: &str,
    title: &str,
    raw_input: Option<&Value>,
    args: Option<&Value>,
    has_plan_steps: bool,
) -> String {
    if has_plan_steps && matches!(raw_tool_name, "other" | "tool") {
        return if is_plan_tool_name(title) {
            title.to_owned()
        } else {
            "update_steps".to_owned()
        };
    }
    if matches!(
        raw_tool_name.trim().to_ascii_lowercase().as_str(),
        "execute" | "other" | "tool" | "call_mcp_tool"
    ) {
        for container in [raw_input, args] {
            if let Some(obj) = container.and_then(Value::as_object)
                && let Some((srv, tool, _)) = extract_mcp_call(obj)
            {
                return format!("{srv}.{tool}");
            }
        }
    }
    raw_tool_name.to_owned()
}

fn summarize_locations(locations: Option<&Value>) -> Option<String> {
    let arr = locations.and_then(Value::as_array)?;
    let mut parts = Vec::new();
    for loc in arr.iter().take(3) {
        if let Some(p) = loc.get("path").and_then(Value::as_str).map(str::trim)
            && !p.is_empty()
        {
            if let Some(line) = loc.get("line").and_then(Value::as_u64) {
                parts.push(format!("{p}:{line}"));
            } else {
                parts.push(p.to_owned());
            }
        }
    }
    if parts.is_empty() {
        return None;
    }
    if arr.len() > 3 {
        parts.push(format!("+{}", arr.len() - 3));
    }
    Some(parts.join(", "))
}

/// Unwrap an argv shell array (e.g. `["/bin/zsh", "-lc", "git status"]`) into a clean command string.
pub(crate) fn unwrap_shell_argv(strs: &[&str]) -> String {
    if strs.len() == 3 {
        let bin = strs[0].rsplit('/').next().unwrap_or(strs[0]);
        let flag = strs[1];
        let is_c_flag = flag.starts_with('-')
            && flag.len() >= 2
            && flag[1..].chars().all(|c| matches!(c, 'l' | 'c' | 'i'))
            && flag.contains('c');
        if matches!(bin, "bash" | "zsh" | "sh" | "dash" | "fish") && is_c_flag {
            return strs[2].trim().to_owned();
        }
    }
    strip_shell_wrapper(&strs.join(" "))
}

fn extract_tool_cmd(
    title: &str,
    raw_input: Option<&Value>,
    args: Option<&Value>,
    locations: Option<&Value>,
) -> String {
    for container in [raw_input, args] {
        if let Some(obj) = container.and_then(Value::as_object) {
            // 1. Shell / command (supports both string and argv array like `["/bin/zsh", "-lc", ...]`).
            for key in ["CommandLine", "command", "cmd", "script"] {
                if let Some(val) = obj.get(key) {
                    if let Some(s) = val.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                        return strip_shell_wrapper(s);
                    }
                    if let Some(arr) = val.as_array() {
                        let strs: Vec<&str> = arr.iter().filter_map(Value::as_str).collect();
                        if !strs.is_empty() {
                            return unwrap_shell_argv(&strs);
                        }
                    }
                }
            }
            // 2. MCP tool invocation (`{server, tool, arguments}` or `{ServerName, ToolName, Arguments}`).
            if let Some((srv, tool, mcp_args)) = extract_mcp_call(obj) {
                if let Some(arg_preview) = summarize_mcp_args(mcp_args, 96) {
                    return arg_preview;
                }
                return format!("{srv}.{tool}");
            }
            // 3. Subagent delegation (`Role (TypeName)`).
            if let Some(role) = obj.get("Role").and_then(Value::as_str).map(str::trim)
                && !role.is_empty()
            {
                let tn = obj
                    .get("TypeName")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                return match tn {
                    Some(t) => format!("{role} ({t})"),
                    None => role.to_owned(),
                };
            }
            // 4. Checklist steps (`update_steps`).
            if let Some(steps) = obj.get("steps").and_then(Value::as_array)
                && !steps.is_empty()
            {
                let done = steps
                    .iter()
                    .filter(|s| s.get("status").and_then(Value::as_str) == Some("done"))
                    .count();
                let active = steps
                    .iter()
                    .find(|s| s.get("status").and_then(Value::as_str) == Some("in_progress"))
                    .or_else(|| steps.first())
                    .and_then(|s| s.get("title").and_then(Value::as_str))
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                if let Some(cur) = active {
                    return format!("{cur} ({done}/{})", steps.len());
                }
            }
            // 5. File path with optional line range or edit count (`read_file`, `edit_file`, `write_file`).
            for key in ["Path", "path", "file_path", "target_file"] {
                if let Some(p) = obj.get(key).and_then(Value::as_str).map(str::trim)
                    && !p.is_empty()
                {
                    let start = obj.get("StartLine").and_then(Value::as_u64);
                    let end = obj.get("EndLine").and_then(Value::as_u64);
                    if let (Some(s), Some(e)) = (start, end) {
                        return format!("{p} (L{s}-{e})");
                    } else if let Some(s) = start {
                        return format!("{p} (L{s}+)");
                    }
                    if let Some(edits) = obj.get("Edits").and_then(Value::as_array)
                        && !edits.is_empty()
                    {
                        return format!("{p} ({} edits)", edits.len());
                    }
                    return p.to_owned();
                }
            }
            // 6. Task management / scheduling / search / prompts.
            if let Some(action) = obj.get("Action").and_then(Value::as_str).map(str::trim)
                && !action.is_empty()
            {
                if let Some(tid) = obj
                    .get("TaskId")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    let short = tid.rsplit('/').next().unwrap_or(tid);
                    return format!("{action} {short}");
                }
                return action.to_owned();
            }
            if let Some(sec) = obj.get("DurationSeconds").and_then(Value::as_u64) {
                let p = obj
                    .get("Prompt")
                    .and_then(Value::as_str)
                    .and_then(|s| compact_value_preview(&Value::String(s.to_owned()), 72));
                return match p {
                    Some(msg) => format!("in {sec}s: {msg}"),
                    None => format!("in {sec}s"),
                };
            }
            if let Some(cron) = obj
                .get("CronExpression")
                .and_then(Value::as_str)
                .map(str::trim)
                && !cron.is_empty()
            {
                return format!("cron `{cron}`");
            }
            for key in [
                "query", "pattern", "url", "question", "message", "prompt", "Prompt",
            ] {
                if let Some(s) = obj.get(key).and_then(Value::as_str)
                    && !s.trim().is_empty()
                {
                    return s.trim().to_owned();
                }
            }
            if let Some(questions) = obj.get("questions").and_then(Value::as_array)
                && !questions.is_empty()
            {
                let first_q = questions[0]
                    .get("question")
                    .or_else(|| questions[0].get("title"))
                    .or_else(|| questions[0].get("header"))
                    .or_else(|| questions[0].get("prompt"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                if let Some(q) = first_q {
                    if questions.len() > 1 {
                        return format!("{q} (+{} more)", questions.len() - 1);
                    }
                    return q.to_owned();
                }
            }
            // 7. Generic fallback: compact `key=val` pairs from any remaining JSON arguments.
            if !obj.is_empty() {
                let mut kvs = Vec::new();
                for (k, v) in obj {
                    if let Some(val_s) = compact_value_preview(v, 48) {
                        kvs.push(format!("{k}={val_s}"));
                    }
                    if kvs.len() >= 3 {
                        break;
                    }
                }
                if !kvs.is_empty() {
                    return kvs.join(", ");
                }
            }
        }
    }
    if let Some(loc_summary) = summarize_locations(locations) {
        return loc_summary;
    }
    title.trim().to_owned()
}

/// Format structured tool input arguments (bounded to 16 KiB) for expanded tool call inspection,
/// enriching shell inputs with `_meta.terminal_info.cwd` when not already present in `rawInput`.
fn extract_tool_input_detail(
    raw_input: Option<&Value>,
    args: Option<&Value>,
    locations: Option<&Value>,
    meta: Option<&Value>,
) -> Option<String> {
    const MAX_INPUT_BYTES: usize = 16 * 1024;
    let meta_cwd = meta
        .and_then(|m| m.get("terminal_info"))
        .and_then(|ti| ti.get("cwd"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());

    let chosen = [raw_input, args].into_iter().flatten().find(|v| match v {
        Value::Null => false,
        Value::Object(m) => !m.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::String(s) => !s.trim().is_empty(),
        _ => true,
    });
    let mut rendered = match chosen {
        Some(Value::String(s)) => s.trim().to_owned(),
        Some(Value::Object(map)) => {
            if let Some(cwd) = meta_cwd
                && !["cwd", "Cwd", "workdir", "working_directory", "dir_path"]
                    .iter()
                    .any(|k| map.contains_key(*k))
            {
                let mut enriched = map.clone();
                enriched.insert("cwd".to_owned(), Value::String(cwd.to_owned()));
                serde_json::to_string_pretty(&Value::Object(enriched)).ok()?
            } else {
                serde_json::to_string_pretty(map).ok()?
            }
        }
        Some(other) => serde_json::to_string_pretty(other).ok()?,
        None => {
            if let Some(cwd) = meta_cwd {
                serde_json::to_string_pretty(&json!({ "cwd": cwd })).ok()?
            } else {
                summarize_locations(locations)?
            }
        }
    };
    if rendered.is_empty() {
        return None;
    }
    if rendered.len() > MAX_INPUT_BYTES {
        let mut end = MAX_INPUT_BYTES;
        while end > 0 && !rendered.is_char_boundary(end) {
            end -= 1;
        }
        let omitted = rendered.len().saturating_sub(end);
        rendered.truncate(end);
        rendered.push_str(&format!("\n… [truncated {omitted} bytes]"));
    }
    Some(rendered)
}

const MAX_ACCUMULATED_TOOL_OUTPUT_BYTES: usize = 256 * 1024;

fn append_bounded_tool_output(buf: &mut String, chunk: &str) {
    if chunk.is_empty() {
        return;
    }
    buf.push_str(chunk);
    if buf.len() > MAX_ACCUMULATED_TOOL_OUTPUT_BYTES {
        // Keep the most recent tail on a valid UTF-8 boundary so streaming logs stay fresh.
        let mut start = buf.len() - MAX_ACCUMULATED_TOOL_OUTPUT_BYTES;
        while start < buf.len() && !buf.is_char_boundary(start) {
            start += 1;
        }
        buf.drain(..start);
    }
}

/// Process ACP `_meta.terminal_*` streaming chunks/exit metadata and standard `rawOutput`/`content`,
/// emitting `wire_shell_output` whenever new output is available.
fn emit_acp_tool_output_and_meta(
    trace: &TraceSink,
    tool_call_id: &str,
    raw: &Value,
    raw_output: Option<&Value>,
    content: Option<&Value>,
    tool_outputs: &mut HashMap<String, String>,
    tool_exit_codes: &mut HashMap<String, i32>,
) {
    let mut emitted_from_meta = false;
    if let Some(meta) = raw.get("_meta").and_then(Value::as_object) {
        // Streaming or final terminal chunks emitted by `codex-acp` / Zed-convention ACP servers.
        for key in [
            "terminal_output_delta",
            "terminal_output",
            "mcp_output_delta",
        ] {
            if let Some(chunk) = meta
                .get(key)
                .and_then(|v| v.get("data"))
                .and_then(Value::as_str)
                && !chunk.is_empty()
            {
                let acc = tool_outputs.entry(tool_call_id.to_owned()).or_default();
                append_bounded_tool_output(acc, chunk);
                trace.emit(
                    "wire_shell_output",
                    json!({
                        "tool_call_id": tool_call_id,
                        "raw_output": acc.as_str(),
                    }),
                );
                emitted_from_meta = true;
            }
        }
        if let Some(exit_obj) = meta.get("terminal_exit").and_then(Value::as_object) {
            if let Some(code) = exit_obj.get("exit_code").and_then(Value::as_i64) {
                tool_exit_codes.insert(tool_call_id.to_owned(), code as i32);
            } else if let Some(sig) = exit_obj
                .get("signal")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                tool_exit_codes.insert(tool_call_id.to_owned(), 1);
                let acc = tool_outputs.entry(tool_call_id.to_owned()).or_default();
                append_bounded_tool_output(acc, &format!("\n[terminated by {sig}]"));
                trace.emit(
                    "wire_shell_output",
                    json!({
                        "tool_call_id": tool_call_id,
                        "raw_output": acc.as_str(),
                    }),
                );
                emitted_from_meta = true;
            }
        }
    }

    if let Some(out_text) = extract_tool_output(raw_output, content)
        && !out_text.is_empty()
    {
        if emitted_from_meta {
            // Avoid overwriting richer streamed terminal output with a bare `{ "exit_code": 0 }`.
            if raw_output.and_then(Value::as_object).is_some_and(|m| {
                m.len() == 1 && (m.contains_key("exit_code") || m.contains_key("exitCode"))
            }) {
                return;
            }
        }
        trace.emit(
            "wire_shell_output",
            json!({
                "tool_call_id": tool_call_id,
                "raw_output": out_text,
            }),
        );
    }
}

fn resolve_tool_exit_code(
    raw: &Value,
    raw_output: Option<&Value>,
    cached_exit: Option<i32>,
    status: &str,
) -> i32 {
    if let Some(code) = raw
        .get("_meta")
        .and_then(|m| m.get("terminal_exit"))
        .and_then(|e| e.get("exit_code"))
        .and_then(Value::as_i64)
    {
        return code as i32;
    }
    if let Some(code) = cached_exit {
        return code;
    }
    if let Some(code) = raw_output.and_then(|v| {
        v.get("exit_code")
            .or_else(|| v.get("exitCode"))
            .and_then(Value::as_i64)
    }) {
        return code as i32;
    }
    if status.eq_ignore_ascii_case("completed") {
        0
    } else {
        1
    }
}

fn extract_tool_output(raw_output: Option<&Value>, content: Option<&Value>) -> Option<String> {
    if let Some(v) = raw_output {
        if let Some(s) = v.as_str() {
            return Some(s.to_owned());
        }
        if let Some(obj) = v.as_object() {
            // Unwrap structured shell output objects (`{ stdout, stderr, output, aggregatedOutput }`).
            let stdout = obj
                .get("stdout")
                .or_else(|| obj.get("output"))
                .or_else(|| obj.get("aggregatedOutput"))
                .and_then(Value::as_str);
            let stderr = obj.get("stderr").and_then(Value::as_str);
            if stdout.is_some() || stderr.is_some() {
                let mut parts = Vec::new();
                if let Some(s) = stdout.filter(|s| !s.is_empty()) {
                    parts.push(s.to_owned());
                }
                if let Some(e) = stderr.filter(|s| !s.is_empty()) {
                    parts.push(e.to_owned());
                }
                if !parts.is_empty() {
                    return Some(parts.join("\n"));
                }
                return None;
            }
            // Skip bare `{ "exit_code": N }` objects when no actual text output is present.
            if obj.len() == 1 && (obj.contains_key("exit_code") || obj.contains_key("exitCode")) {
                return None;
            }
        }
        if !v.is_null() {
            return serde_json::to_string_pretty(v).ok();
        }
    }
    if let Some(arr) = content.and_then(Value::as_array) {
        let mut parts = Vec::new();
        for item in arr {
            if let Some(t) = item
                .get("content")
                .and_then(|c| c.get("text"))
                .and_then(Value::as_str)
                .or_else(|| item.get("text").and_then(Value::as_str))
            {
                parts.push(t.to_owned());
            } else if item.get("type").and_then(Value::as_str) == Some("diff")
                && let Some(path) = item.get("path").and_then(Value::as_str)
            {
                let old_t = item.get("oldText").and_then(Value::as_str).unwrap_or("");
                let new_t = item.get("newText").and_then(Value::as_str).unwrap_or("");
                let mut diff = format!("--- a/{path}\n+++ b/{path}");
                if !old_t.is_empty() {
                    for l in old_t.lines().take(20) {
                        diff.push_str(&format!("\n-{l}"));
                    }
                }
                if !new_t.is_empty() {
                    for l in new_t.lines().take(20) {
                        diff.push_str(&format!("\n+{l}"));
                    }
                }
                parts.push(diff);
            }
        }
        if !parts.is_empty() {
            return Some(parts.join("\n"));
        }
    }
    None
}

/// Reconstruct dedicated-process launch arguments for direct spawns and Mux fallback so
/// `agy` bypass-permission and Desktop `--app-data-dir` overrides are never dropped when
/// `AcpProcess::connect_mux` fails.
fn build_dedicated_spawn_args(opts: &BridgeOptions) -> Vec<String> {
    let mut args = opts.args.clone();
    if opts.name.eq_ignore_ascii_case("agy") {
        let want_bypass = opts.agy_skip_permissions
            || workbench_proto::is_agy_bypass_mode(&opts.name, opts.mode.as_deref());
        if want_bypass && !args.iter().any(|a| a == "--dangerously-skip-permissions") {
            args.push("--dangerously-skip-permissions".to_owned());
        }
        if let Some(app_dir) = crate::profiles::detect_agy_app_data_dir_override(
            &opts.name,
            opts.resume_session.as_deref(),
        ) && !args
            .iter()
            .any(|a| a == "--app-data-dir" || a == "--app_data_dir")
        {
            args.push("--app-data-dir".to_owned());
            args.push(app_dir.to_owned());
        }
    }
    args
}

/// Combine any superseded concurrent-steer usages (`agy`) with the final `session/prompt`
/// usage and optional fallback cost from `usage_update` into one authoritative cycle total.
fn merge_turn_cycle_usage(
    superseded_usages: &[Value],
    final_usage: Option<&Value>,
    last_usage_update_cost: Option<f64>,
) -> Option<TokenUsage> {
    let mut cycle_usage: Option<TokenUsage> = None;
    for raw_sup in superseded_usages {
        if let Some(u) = workbench_proto::parse_acp_usage_value(raw_sup) {
            match cycle_usage {
                Some(ref mut acc) => accumulate_usage(acc, &u),
                None => cycle_usage = Some(u),
            }
        }
    }
    if let Some(u) = final_usage.and_then(workbench_proto::parse_acp_usage_value) {
        match cycle_usage {
            Some(ref mut acc) => accumulate_usage(acc, &u),
            None => cycle_usage = Some(u),
        }
    }
    if let Some(cost_usd) = last_usage_update_cost {
        if let Some(ref mut u) = cycle_usage {
            if u.cost.is_none() {
                u.cost = Some(cost_usd);
            }
        } else if cost_usd > 0.0 {
            cycle_usage = Some(TokenUsage {
                cost: Some(cost_usd),
                ..TokenUsage::default()
            });
        }
    }
    cycle_usage
}

fn accumulate_usage(acc: &mut TokenUsage, delta: &TokenUsage) {
    acc.input_tokens = acc.input_tokens.saturating_add(delta.input_tokens);
    acc.output_tokens = acc.output_tokens.saturating_add(delta.output_tokens);
    if let Some(c) = delta.cached_tokens {
        acc.cached_tokens = Some(acc.cached_tokens.unwrap_or(0).saturating_add(c));
    }
    if let Some(cw) = delta.cache_write_tokens {
        acc.cache_write_tokens = Some(acc.cache_write_tokens.unwrap_or(0).saturating_add(cw));
    }
    if let Some(r) = delta.reasoning_tokens {
        acc.reasoning_tokens = Some(acc.reasoning_tokens.unwrap_or(0).saturating_add(r));
    }
    if let Some(cost) = delta.cost {
        acc.cost = Some(acc.cost.unwrap_or(0.0) + cost);
    }
}

fn deliver_replies(
    peer_name: &str,
    reply_targets: &[(PathBuf, Option<String>)],
    notify: Option<&Path>,
    body: &str,
    exit_code: i32,
) {
    for (dir, in_reply_to) in reply_targets {
        let env = MaildirEnvelope {
            headers: MaildirHeaders {
                message_id: Some(format!("acp-{}", Uuid::new_v4().simple())),
                reply_to: None,
                in_reply_to: in_reply_to.clone(),
                from: Some(format!("anix-acp:{peer_name}")),
                control: None,
                exit_code: Some(exit_code),
                media: Vec::new(),
                ..Default::default()
            },
            body: body.to_owned(),
        };
        if let Err(err) = maildir::deliver(dir, &env) {
            eprintln!(
                "anix-acp bridge [{peer_name}]: failed delivering reply to `{}`: {err}",
                dir.display()
            );
        }
    }

    if let Some(notify_dir) = notify {
        let env = MaildirEnvelope {
            headers: MaildirHeaders {
                message_id: Some(format!("acp-notify-{}", Uuid::new_v4().simple())),
                reply_to: None,
                in_reply_to: reply_targets.first().and_then(|(_, id)| id.clone()),
                from: Some(format!("anix-acp:{peer_name}")),
                control: None,
                exit_code: Some(exit_code),
                media: Vec::new(),
                ..Default::default()
            },
            body: body.to_owned(),
        };
        if let Err(err) = maildir::deliver(notify_dir, &env) {
            eprintln!(
                "anix-acp bridge [{peer_name}]: failed delivering notify to `{}`: {err}",
                notify_dir.display()
            );
        }
    }
}

const MAX_ACP_LOG_BYTES: u64 = 2 * 1024 * 1024;
const KEEP_ACP_LOG_TAIL_BYTES: usize = 512 * 1024;

fn append_log(path: Option<&Path>, entry: &Value) {
    let Some(p) = path else {
        return;
    };
    if ensure_parent(p).is_err() {
        return;
    }
    if let Ok(md) = fs::metadata(p)
        && md.len() >= MAX_ACP_LOG_BYTES
        && let Ok(bytes) = fs::read(p)
    {
        let start = bytes.len().saturating_sub(KEEP_ACP_LOG_TAIL_BYTES);
        let aligned = bytes[start..]
            .iter()
            .position(|&b| b == b'\n')
            .map(|off| start + off + 1)
            .unwrap_or(start);
        let tmp = p.with_extension("jsonl.rot");
        if fs::write(&tmp, &bytes[aligned..]).is_ok() {
            let _ = fs::rename(&tmp, p);
        } else {
            let _ = fs::remove_file(&tmp);
        }
    }
    if let Ok(mut file) = OpenOptions::new().create(true).append(true).open(p)
        && let Ok(line) = serde_json::to_string(entry)
    {
        let _ = writeln!(file, "{line}");
    }
}

fn now_rfc3339() -> String {
    workbench_proto::now_rfc3339()
}

const MAX_ACP_IMAGE_BYTES: u64 = 20 * 1024 * 1024;

/// Convert combined Maildir prompt text and `Anix-Media: <mime> <path>` attachments into ACP
/// `session/prompt` [`ContentBlock`]s (inline base64 `image` blocks when supported by the ACP
/// server, or clean local-path text fallbacks otherwise).
fn build_prompt_blocks(
    combined_prompt: String,
    media: &[MediaAttachment],
    supports_image: bool,
) -> (Vec<ContentBlock>, Vec<String>, usize) {
    let mut text = combined_prompt;
    let mut images: Vec<ContentBlock> = Vec::new();
    let mut warnings: Vec<String> = Vec::new();

    for att in media {
        let mime = att.mime.trim();
        let path = att.path.trim();
        if mime.is_empty() || path.is_empty() {
            continue;
        }
        let is_image = mime.to_ascii_lowercase().starts_with("image/");
        if is_image && supports_image {
            match fs::metadata(path) {
                Ok(meta) if meta.len() > MAX_ACP_IMAGE_BYTES => {
                    let mb = meta.len() / (1024 * 1024);
                    warnings.push(format!(
                        "skipping oversized image attachment `{path}` ({mb} MiB > 20 MiB limit)"
                    ));
                    append_attachment_note(&mut text, mime, path, "oversized");
                }
                Ok(_) => match fs::read(path) {
                    Ok(bytes) if !bytes.is_empty() => {
                        images.push(ContentBlock::Image {
                            data: base64_encode(&bytes),
                            mime_type: mime.to_owned(),
                        });
                    }
                    Ok(_) => {
                        warnings.push(format!("skipping empty image attachment `{path}`"));
                        append_attachment_note(&mut text, mime, path, "empty");
                    }
                    Err(err) => {
                        warnings.push(format!("failed reading image attachment `{path}`: {err}"));
                        append_attachment_note(&mut text, mime, path, "unreadable");
                    }
                },
                Err(err) => {
                    warnings.push(format!("image attachment not found `{path}`: {err}"));
                    append_attachment_note(&mut text, mime, path, "missing");
                }
            }
        } else {
            append_attachment_note(
                &mut text,
                mime,
                path,
                if is_image {
                    "ACP server does not advertise image prompts"
                } else {
                    "local file"
                },
            );
        }
    }

    let image_count = images.len();
    let mut blocks = Vec::with_capacity(image_count + 1);
    if !text.trim().is_empty() {
        blocks.push(ContentBlock::Text { text });
    }
    blocks.extend(images);
    (blocks, warnings, image_count)
}

fn append_attachment_note(text: &mut String, mime: &str, path: &str, reason: &str) {
    if !text.is_empty() {
        text.push_str("\n\n");
    }
    text.push_str(&format!("[Attached ({mime}; {reason}): {path}]"));
}

fn base64_encode(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0];
        let b1 = *chunk.get(1).unwrap_or(&0);
        let b2 = *chunk.get(2).unwrap_or(&0);
        let triple = (u32::from(b0) << 16) | (u32::from(b1) << 8) | u32::from(b2);
        out.push(TABLE[((triple >> 18) & 0x3f) as usize] as char);
        out.push(TABLE[((triple >> 12) & 0x3f) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[((triple >> 6) & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(TABLE[(triple & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64_encodes_rfc4648_vectors() {
        assert_eq!(base64_encode(b""), "");
        assert_eq!(base64_encode(b"f"), "Zg==");
        assert_eq!(base64_encode(b"fo"), "Zm8=");
        assert_eq!(base64_encode(b"foo"), "Zm9v");
        assert_eq!(base64_encode(b"foobar"), "Zm9vYmFy");
    }

    #[test]
    fn build_prompt_blocks_encodes_images_and_falls_back_cleanly() {
        let tmp =
            std::env::temp_dir().join(format!("anix-acp-img-test-{}.png", std::process::id()));
        let png_stub = b"\x89PNG\r\n\x1a\nhello";
        fs::write(&tmp, png_stub).unwrap();

        let att = MediaAttachment {
            mime: "image/png".into(),
            path: tmp.display().to_string(),
        };

        // When ACP server advertises `promptCapabilities.image = true`, emit `ContentBlock::Image`.
        let (blocks, warns, img_n) =
            build_prompt_blocks("inspect this".into(), std::slice::from_ref(&att), true);
        assert!(warns.is_empty());
        assert_eq!(img_n, 1);
        assert_eq!(blocks.len(), 2);
        assert_eq!(
            blocks[0],
            ContentBlock::Text {
                text: "inspect this".into()
            }
        );
        assert_eq!(
            blocks[1],
            ContentBlock::Image {
                data: base64_encode(png_stub),
                mime_type: "image/png".into()
            }
        );

        // When ACP server does not support images, fall back to a local path note.
        let (fallback, warns2, img_n2) =
            build_prompt_blocks("inspect this".into(), std::slice::from_ref(&att), false);
        assert!(warns2.is_empty());
        assert_eq!(img_n2, 0);
        assert_eq!(fallback.len(), 1);
        match &fallback[0] {
            ContentBlock::Text { text } => {
                assert!(text.contains(&tmp.display().to_string()));
                assert!(text.contains("image/png"));
            }
            other => panic!("expected text fallback, got {other:?}"),
        }

        let _ = fs::remove_file(&tmp);

        // Missing file produces a warning and fallback note without dropping the prompt.
        let (missing_blocks, warns3, img_n3) = build_prompt_blocks("hello".into(), &[att], true);
        assert_eq!(img_n3, 0);
        assert_eq!(warns3.len(), 1);
        assert_eq!(missing_blocks.len(), 1);
    }

    #[test]
    fn parse_acp_usage_normalizes_exclusive_and_inclusive_input_tokens() {
        // 1. Live Antigravity ACP payload: `inputTokens` is uncached-only (`5024 + 486869 + 1312 = 493205`).
        let agy = json!({
            "inputTokens": 5024,
            "cachedReadTokens": 486869,
            "cachedWriteTokens": 0,
            "outputTokens": 1312,
            "thoughtTokens": 424,
            "totalTokens": 493205
        });
        let u = workbench_proto::parse_acp_usage_value(&agy).expect("agy usage parses");
        assert_eq!(u.input_tokens, 491_893);
        assert_eq!(u.cached_tokens, Some(486_869));
        assert_eq!(u.output_tokens, 1312);
        assert_eq!(u.reasoning_tokens, Some(424));

        // 2. Exclusive payload with low cache hit (`raw_input >= cached`, disambiguated via `totalTokens`).
        let low_cache_excl = json!({
            "inputTokens": 9000,
            "cachedReadTokens": 1000,
            "outputTokens": 500,
            "totalTokens": 10500
        });
        let u2 = workbench_proto::parse_acp_usage_value(&low_cache_excl)
            .expect("low-cache exclusive parses");
        assert_eq!(u2.input_tokens, 10_000);
        assert_eq!(u2.cached_tokens, Some(1000));

        // 3. Inclusive OpenAI-style payload (`inputTokens` already includes `cachedReadTokens`).
        let openai_incl = json!({
            "inputTokens": 10000,
            "cachedReadTokens": 8000,
            "outputTokens": 500,
            "totalTokens": 10500
        });
        let u3 = workbench_proto::parse_acp_usage_value(&openai_incl)
            .expect("inclusive usage parses");
        assert_eq!(u3.input_tokens, 10_000);
        assert_eq!(u3.cached_tokens, Some(8000));

        // 4. Anthropic-style payload without `totalTokens` (exclusive cache read/write).
        let anthropic_excl = json!({
            "input_tokens": 5000,
            "cache_read_input_tokens": 1200,
            "cache_creation_input_tokens": 300,
            "output_tokens": 400
        });
        let u4 = workbench_proto::parse_acp_usage_value(&anthropic_excl)
            .expect("anthropic usage parses");
        assert_eq!(u4.input_tokens, 6500);
        assert_eq!(u4.cached_tokens, Some(1200));
        assert_eq!(u4.cache_write_tokens, Some(300));
    }

    #[test]
    fn extract_tool_cmd_summarizes_ask_question_and_waiting_status() {
        let input = json!({
            "questions": [
                { "question": "Keep --no-host flag?" },
                { "question": "Merge host.sock?" }
            ]
        });
        assert_eq!(
            extract_tool_cmd("Run ask_question", Some(&input), None, None),
            "Keep --no-host flag? (+1 more)"
        );
        let steps_input = json!({
            "steps": [
                { "title": "Inspect Codex", "status": "done" },
                { "title": "Fix tool args", "status": "in_progress" }
            ]
        });
        assert_eq!(
            extract_tool_cmd("Run update_steps", Some(&steps_input), None, None),
            "Fix tool args (1/2)"
        );
        let read_input = json!({ "Path": "/tmp/a.rs", "StartLine": 10, "EndLine": 40 });
        assert_eq!(
            extract_tool_cmd("File a.rs", Some(&read_input), None, None),
            "/tmp/a.rs (L10-40)"
        );
        let locs = json!([{ "path": "src/main.rs", "line": 42 }]);
        assert_eq!(
            extract_tool_cmd("Editing files", None, None, Some(&locs)),
            "src/main.rs:42"
        );
        assert!(
            extract_tool_input_detail(Some(&read_input), None, None, None)
                .unwrap()
                .contains("\"StartLine\": 10")
        );
        // Strip `/bin/zsh -lc` wrapper from Codex shell commands and enrich cwd from `_meta.terminal_info`.
        let codex_input = json!({
            "command": "/bin/zsh -lc \"git status -sb && echo \\\"ok\\\"\""
        });
        let codex_meta = json!({
            "terminal_info": { "cwd": "/tmp/worktree-1", "terminal_id": "tc-1" },
            "terminal_exit": { "exit_code": 127, "signal": null, "terminal_id": "tc-1" }
        });
        assert_eq!(
            extract_tool_cmd("exec_command", Some(&codex_input), None, None),
            "git status -sb && echo \"ok\""
        );
        // MCP envelopes (both lowercase Codex and PascalCase AGY) resolve cleanly to server.tool + arg preview.
        let codex_mcp = json!({
            "server": "cua_repl",
            "tool": "js",
            "arguments": {
                "code": "await g.getAXStateAndScreenshot()",
                "title": "确认放大后的画布范围"
            }
        });
        assert_eq!(
            resolve_effective_tool_name("execute", "", Some(&codex_mcp), None, false),
            "cua_repl.js"
        );
        assert_eq!(
            extract_tool_cmd("execute", Some(&codex_mcp), None, None),
            "确认放大后的画布范围"
        );
        let agy_mcp = json!({
            "ServerName": "anix",
            "ToolName": "list_agents",
            "Arguments": {}
        });
        assert_eq!(
            resolve_effective_tool_name("call_mcp_tool", "", Some(&agy_mcp), None, false),
            "anix.list_agents"
        );
        assert_eq!(
            extract_tool_cmd("call_mcp_tool", Some(&agy_mcp), None, None),
            "anix.list_agents"
        );
        let detail = extract_tool_input_detail(Some(&codex_input), None, None, Some(&codex_meta))
            .expect("enriched input detail");
        assert!(detail.contains("/tmp/worktree-1"));
        assert_eq!(
            resolve_tool_exit_code(&json!({ "_meta": codex_meta }), None, None, "completed"),
            127
        );
        assert_eq!(
            unwrap_shell_argv(&["/bin/bash", "-lc", "cargo test"]),
            "cargo test"
        );
        // Structured shell output unwrapping + bare exit_code suppression.
        assert_eq!(
            extract_tool_output(Some(&json!({ "stdout": "hello", "stderr": "warn" })), None)
                .as_deref(),
            Some("hello\nwarn")
        );
        assert_eq!(
            extract_tool_output(Some(&json!({ "exit_code": 0 })), None),
            None
        );
        // Plan checklist extraction across agy `update_steps`, claude `TodoWrite`, and codex `update_plan`.
        let agy_plan = extract_plan_steps_from_tool("update_steps", "", Some(&steps_input), None)
            .expect("agy update_steps extracts plan");
        assert_eq!(agy_plan.len(), 2);
        assert_eq!(agy_plan[0].status, workbench_proto::PlanStepStatus::Done);
        assert_eq!(
            agy_plan[1].status,
            workbench_proto::PlanStepStatus::InProgress
        );

        let claude_todos = json!({
            "todos": [
                { "content": "Read code", "status": "completed" },
                { "content": "Ship fix", "status": "in_progress" },
                { "content": "Dropped", "status": "cancelled" }
            ]
        });
        let claude_plan = extract_plan_steps_from_tool("TodoWrite", "", Some(&claude_todos), None)
            .expect("claude TodoWrite extracts plan");
        assert_eq!(claude_plan.len(), 3);
        assert_eq!(claude_plan[0].status, workbench_proto::PlanStepStatus::Done);
        assert_eq!(
            claude_plan[2].status,
            workbench_proto::PlanStepStatus::Skipped
        );
        assert!(is_interactive_question_tool("ask_question", ""));
        assert!(!is_interactive_question_tool("call_mcp_tool", "anix.wait"));
        assert!(!is_waiting_tool_call("pending", false));
        assert!(is_waiting_tool_call("pending", true));
        assert!(is_waiting_tool_call("waiting_input", false));
        assert!(!is_waiting_tool_call("completed", true));
        assert!(is_session_lock_conflict_error(
            "ACP session/resume failed (-32603): Internal error — session \"s1\" is already owned by an active write handle"
        ));
    }

    #[test]
    fn resolve_acp_mode_value_maps_logical_policies_to_backend_modes() {
        let claude_modes = vec![
            "default".to_owned(),
            "acceptEdits".to_owned(),
            "plan".to_owned(),
            "bypassPermissions".to_owned(),
        ];
        assert_eq!(
            resolve_acp_mode_value("plan", &claude_modes).as_deref(),
            Some("plan")
        );
        assert_eq!(
            resolve_acp_mode_value("auto", &claude_modes).as_deref(),
            Some("bypassPermissions")
        );
        assert_eq!(
            resolve_acp_mode_value("default", &claude_modes).as_deref(),
            Some("default")
        );
        assert_eq!(
            resolve_acp_mode_value("acceptEdits", &claude_modes).as_deref(),
            Some("acceptEdits")
        );

        let codex_modes = vec![
            "read-only".to_owned(),
            "workspace-write".to_owned(),
            "agent".to_owned(),
            "agent-full-access".to_owned(),
        ];
        assert_eq!(
            resolve_acp_mode_value("plan", &codex_modes).as_deref(),
            Some("read-only")
        );
        assert_eq!(
            resolve_acp_mode_value("default", &codex_modes).as_deref(),
            Some("workspace-write")
        );
        assert_eq!(
            resolve_acp_mode_value("auto", &codex_modes).as_deref(),
            Some("agent-full-access")
        );
        assert_eq!(
            resolve_acp_mode_value("agent", &codex_modes).as_deref(),
            Some("agent")
        );
        assert_eq!(resolve_acp_mode_value("plan", &[]), None);

        // Grouped codex-acp configOptions (`Sandbox Modes` + `Permission Profiles`) preserve labels,
        // descriptions, and groups cleanly.
        let codex_resp = json!({
            "configOptions": [{
                "id": "mode",
                "name": "Mode",
                "category": "mode",
                "type": "select",
                "currentValue": "agent",
                "options": [
                    {
                        "group": "sandbox-modes",
                        "name": "Sandbox Modes",
                        "options": [
                            { "value": "read-only", "name": "Read-only", "description": "Requires approval" },
                            { "value": "workspace-write", "name": "Workspace access", "description": "Edit workspace files" },
                            { "value": "agent", "name": "Auto review", "description": "Only ask for unsafe actions" },
                            { "value": "agent-full-access", "name": "Full access", "description": "Unrestricted access" }
                        ]
                    },
                    {
                        "group": "permission-profiles",
                        "name": "Permission Profiles",
                        "options": [
                            { "value": "permission-profile:cua", "name": "cua", "description": "Custom CUA profile" }
                        ]
                    }
                ]
            }]
        });
        let extracted = extract_session_options(&codex_resp, "codex");
        assert_eq!(extracted.mode_config_id.as_deref(), Some("mode"));
        assert_eq!(extracted.active_mode.as_deref(), Some("agent"));
        assert_eq!(extracted.mode_options.len(), 5);
        assert_eq!(extracted.mode_options[3].id, "agent-full-access");
        assert_eq!(extracted.mode_options[3].label, "Full access");
        assert_eq!(
            extracted.mode_options[3].group.as_deref(),
            Some("Sandbox Modes")
        );
        assert_eq!(extracted.mode_options[4].id, "permission-profile:cua");
        assert_eq!(
            extracted.mode_options[4].group.as_deref(),
            Some("Permission Profiles")
        );
    }

    #[test]
    fn reconcile_agy_bypass_mode_injects_turbo_option_and_locks_active_mode() {
        let agy_resp = json!({
            "configOptions": [{
                "id": "mode",
                "name": "Mode",
                "category": "mode",
                "type": "select",
                "currentValue": "auto",
                "options": [
                    { "value": "default", "name": "Default", "description": "Ask before edits" },
                    { "value": "accept-edits", "name": "Accept edits", "description": "Approve edits" },
                    { "value": "auto", "name": "Auto", "description": "Approve safe commands" },
                    { "value": "plan", "name": "Plan", "description": "Plan first" }
                ]
            }]
        });

        let mut std_opts = extract_session_options(&agy_resp, "agy");
        reconcile_agy_bypass_mode("agy", false, &mut std_opts);
        assert_eq!(std_opts.active_mode.as_deref(), Some("auto"));
        let ids: Vec<&str> = std_opts
            .mode_options
            .iter()
            .map(|o| o.id.as_str())
            .collect();
        assert_eq!(
            ids,
            vec![
                "default",
                "accept-edits",
                "auto",
                "bypassPermissions",
                "plan"
            ]
        );
        // Server-side `available_modes` must stay strictly native so `set_config_option` never sends synthetic IDs.
        assert!(
            !std_opts
                .available_modes
                .iter()
                .any(|m| m == "bypassPermissions")
        );

        let mut yolo_opts = extract_session_options(&agy_resp, "agy");
        reconcile_agy_bypass_mode("agy", true, &mut yolo_opts);
        assert_eq!(yolo_opts.active_mode.as_deref(), Some("bypassPermissions"));
        assert_eq!(yolo_opts.mode_options.len(), 5);
    }

    #[test]
    fn extracts_grouped_dsh_config_options_and_resolves_short_model_names() {
        let dsh_resume = json!({
            "configOptions": [
                {
                    "id": "model",
                    "name": "Model",
                    "category": "model",
                    "type": "select",
                    "currentValue": "[\"deepseek-account\",\"deepseek-flash\"]",
                    "options": [
                        {
                            "group": "deepseek-official",
                            "name": "DeepSeek",
                            "options": [
                                { "value": "[\"deepseek-official\",\"deepseek-flash\"]", "name": "DeepSeek-V4.1-Flash" },
                                { "value": "[\"deepseek-official\",\"deepseek-v4-pro\"]", "name": "DeepSeek-V4-Pro" }
                            ]
                        },
                        {
                            "group": "deepseek-account",
                            "name": "DeepSeek Account",
                            "options": [
                                { "value": "[\"deepseek-account\",\"deepseek-flash\"]", "name": "DeepSeek-V4.1-Flash" },
                                { "value": "[\"deepseek-account\",\"deepseek-v4-pro\"]", "name": "DeepSeek-V4-Pro" }
                            ]
                        }
                    ]
                },
                {
                    "id": "reasoning_effort",
                    "category": "thought_level",
                    "type": "select",
                    "currentValue": "max",
                    "options": [
                        { "value": "off", "name": "Off" },
                        { "value": "low", "name": "Low" },
                        { "value": "high", "name": "High" },
                        { "value": "max", "name": "Max" }
                    ]
                }
            ]
        });

        let opts = extract_session_options(&dsh_resume, "dsh");
        assert_eq!(opts.model_config_id.as_deref(), Some("model"));
        assert_eq!(
            opts.active_model,
            "[\"deepseek-account\",\"deepseek-flash\"]"
        );
        assert_eq!(opts.available_models.len(), 4);
        assert_eq!(opts.model_options.len(), 4);
        assert_eq!(opts.model_options[0].label, "DeepSeek-V4.1-Flash");
        assert_eq!(opts.model_options[0].group.as_deref(), Some("DeepSeek"));
        assert_eq!(opts.model_options[2].label, "DeepSeek-V4.1-Flash");
        assert_eq!(
            opts.model_options[2].group.as_deref(),
            Some("DeepSeek Account")
        );
        assert_eq!(opts.thought_config_id.as_deref(), Some("reasoning_effort"));
        assert_eq!(opts.active_thought_level.as_deref(), Some("max"));
        assert_eq!(
            opts.available_thought_levels,
            vec!["off", "low", "high", "max"]
        );

        // Short name matching currently active tuple resolves to active value (no-op, zero warning).
        assert_eq!(
            resolve_acp_model_value("deepseek-flash", &opts.active_model, &opts.available_models),
            "[\"deepseek-account\",\"deepseek-flash\"]"
        );
        // Switching to `deepseek-v4-pro` stays in the active `deepseek-account` group.
        assert_eq!(
            resolve_acp_model_value(
                "deepseek-v4-pro",
                &opts.active_model,
                &opts.available_models
            ),
            "[\"deepseek-account\",\"deepseek-v4-pro\"]"
        );
        // Qualified `provider/model` resolves to the explicit group.
        assert_eq!(
            resolve_acp_model_value(
                "deepseek-official/deepseek-v4-pro",
                &opts.active_model,
                &opts.available_models
            ),
            "[\"deepseek-official\",\"deepseek-v4-pro\"]"
        );
        // Effort alias `xhigh` maps cleanly to `max` on dsh.
        assert_eq!(
            resolve_acp_effort_value("xhigh", &opts.available_thought_levels),
            "max"
        );
    }

    #[test]
    fn build_dedicated_spawn_args_preserves_agy_bypass_on_mux_fallback() {
        let mk_opts = |name: &str, command: &str, args: Vec<&str>| BridgeOptions {
            name: name.to_owned(),
            command: command.to_owned(),
            args: args.into_iter().map(str::to_owned).collect(),
            inbox: PathBuf::from("/tmp/inbox"),
            cwd: PathBuf::from("/tmp"),
            notify: None,
            log_path: None,
            trace_fd: None,
            approve_ipc: None,
            worker_id: "main".to_owned(),
            model: None,
            effort: None,
            mode: None,
            agy_skip_permissions: false,
            resume_session: None,
            permission: PermissionPolicy::ReadOnly,
            advertise_fs: false,
            advertise_terminal: false,
            mcp_servers: Vec::new(),
            enable_orchestrator_mcp: false,
            disable_elicitation: false,
            turn_timeout_sec: 60,
            poll_interval_ms: 50,
            max_cycles: None,
            show_stderr: false,
            raw_trace: false,
            install_hint: None,
            mux_sock: None,
        };

        let mut opts = mk_opts("agy", "agy", vec!["acp", "--stdio"]);
        opts.mux_sock = Some(PathBuf::from("/tmp/missing-mux.sock"));
        opts.mode = Some(workbench_proto::AGY_BYPASS_MODE_ID.to_owned());
        opts.agy_skip_permissions = true;

        let spawn_args = build_dedicated_spawn_args(&opts);
        assert!(
            spawn_args
                .iter()
                .any(|a| a == "--dangerously-skip-permissions"),
            "mux fallback must retain --dangerously-skip-permissions: {spawn_args:?}"
        );
        assert_eq!(
            spawn_args
                .iter()
                .filter(|a| a.as_str() == "--dangerously-skip-permissions")
                .count(),
            1,
            "flag must not be duplicated"
        );

        // Non-agy profiles must never receive agy-only bypass flags.
        let mut codex_opts = mk_opts("codex", "codex-acp", vec![]);
        codex_opts.agy_skip_permissions = true;
        assert!(build_dedicated_spawn_args(&codex_opts).is_empty());
    }

    #[test]
    fn merge_turn_cycle_usage_folds_superseded_steer_usages_and_cost() {
        let superseded = vec![json!({
            "inputTokens": 200,
            "cachedReadTokens": 1000,
            "outputTokens": 450,
            "thoughtTokens": 120,
            "totalTokens": 1650
        })];
        let final_u = json!({
            "inputTokens": 150,
            "cachedReadTokens": 1500,
            "outputTokens": 180,
            "thoughtTokens": 30,
            "totalTokens": 1830
        });
        let merged = merge_turn_cycle_usage(&superseded, Some(&final_u), Some(0.012))
            .expect("merged cycle usage");
        assert_eq!(merged.input_tokens, 2850);
        assert_eq!(merged.cached_tokens, Some(2500));
        assert_eq!(merged.output_tokens, 630);
        assert_eq!(merged.reasoning_tokens, Some(150));
        assert_eq!(merged.cost, Some(0.012));
    }

    #[test]
    fn poisoned_acp_model_error_classifier_matches_and_avoids_false_positives() {
        assert!(is_poisoned_acp_model_error("Unknown model ID: gemini-4-neon"));
        assert!(is_poisoned_acp_model_error(
            "⚠ failed to construct executor: unknown model key MODEL_PLACEHOLDER_M535"
        ));
        assert!(is_poisoned_acp_model_error(
            "RPC error: command not available without an active model"
        ));
        assert!(is_poisoned_acp_model_error(
            "Cannot process turn without an active model configured"
        ));

        // Must NOT false-positive on normal prose, rate limits, or transient network errors.
        assert!(!is_poisoned_acp_model_error("HTTP 429 Too Many Requests"));
        assert!(!is_poisoned_acp_model_error("connection timed out after 30s"));
        assert!(!is_poisoned_acp_model_error(
            "I updated the model selector UI in React."
        ));
        assert!(!is_poisoned_acp_model_error(""));
    }

    #[cfg(unix)]
    fn write_mock_poisonable_acp_script(dir: &Path, fail_generations: usize) -> (PathBuf, PathBuf) {
        let counter_file = dir.join("gen_count.txt");
        let pids_file = dir.join("pids.txt");
        let script = dir.join("mock_acp.py");
        let body = format!(
            r#"#!/usr/bin/env python3
import json, os, sys

counter_path = {counter_path:?}
pids_path = {pids_path:?}
fail_gens = {fail_gens}

try:
    with open(counter_path, "r") as f:
        gen = int(f.read().strip() or "0") + 1
except FileNotFoundError:
    gen = 1
with open(counter_path, "w") as f:
    f.write(str(gen))
with open(pids_path, "a") as f:
    f.write(f"{{gen}}:{{os.getpid()}}\n")

poisoned = gen <= fail_gens

def send(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()

for raw in sys.stdin:
    raw = raw.strip()
    if not raw:
        continue
    msg = json.loads(raw)
    mid = msg.get("id")
    method = msg.get("method")
    params = msg.get("params") or {{}}
    if method == "initialize":
        send({{
            "jsonrpc": "2.0",
            "id": mid,
            "result": {{
                "protocolVersion": 1,
                "agentCapabilities": {{
                    "loadSession": True,
                    "sessionCapabilities": {{"load": {{}}}}
                }}
            }}
        }})
    elif method in ("session/new", "session/load"):
        sid = params.get("sessionId") or "acp-sess-1"
        if poisoned:
            send({{
                "jsonrpc": "2.0",
                "id": mid,
                "result": {{
                    "sessionId": sid,
                    "configOptions": []
                }}
            }})
        else:
            send({{
                "jsonrpc": "2.0",
                "id": mid,
                "result": {{
                    "sessionId": sid,
                    "configOptions": [{{
                        "id": "model",
                        "category": "model",
                        "currentValue": "gemini-4-neon",
                        "options": [{{"value": "gemini-4-neon", "name": "Gemini 4 Neon"}}]
                    }}]
                }}
            }})
    elif method in ("session/set_model", "session/set_config_option"):
        if poisoned:
            send({{
                "jsonrpc": "2.0",
                "id": mid,
                "error": {{"code": -32000, "message": "Unknown model ID: gemini-4-neon"}}
            }})
        else:
            send({{"jsonrpc": "2.0", "id": mid, "result": {{}}}})
    elif method == "session/prompt":
        sid = params.get("sessionId") or "acp-sess-1"
        if poisoned:
            send({{
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": {{
                    "sessionId": sid,
                    "update": {{
                        "sessionUpdate": "agent_message_chunk",
                        "content": {{"type": "text", "text": "⚠ failed to construct executor: unknown model key MODEL_PLACEHOLDER_M535"}}
                    }}
                }}
            }})
            send({{"jsonrpc": "2.0", "id": mid, "result": {{"stopReason": "end_turn"}}}})
        else:
            send({{
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": {{
                    "sessionId": sid,
                    "update": {{
                        "sessionUpdate": "agent_message_chunk",
                        "content": {{"type": "text", "text": "Healthy reply after automatic mux self-heal!"}}
                    }}
                }}
            }})
            send({{"jsonrpc": "2.0", "id": mid, "result": {{"stopReason": "end_turn"}}}})
"#,
            counter_path = counter_file.display().to_string(),
            pids_path = pids_file.display().to_string(),
            fail_gens = fail_generations,
        );
        fs::write(&script, body).expect("write mock_acp.py");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&script, fs::Permissions::from_mode(0o755));
        }
        (script, pids_file)
    }

    #[cfg(unix)]
    #[test]
    fn bridge_auto_heals_poisoned_mux_upstream_once_and_replays_cleanly() {
        let tmp = std::env::temp_dir().join(format!(
            "anix-heal-ok-{}-{}",
            std::process::id(),
            &Uuid::new_v4().simple().to_string()[..6]
        ));
        let inbox = tmp.join("inbox");
        let reply_dir = tmp.join("reply");
        let run_dir = tmp.join("run");
        fs::create_dir_all(&inbox).unwrap();
        fs::create_dir_all(&reply_dir).unwrap();
        fs::create_dir_all(&run_dir).unwrap();
        maildir::ensure_maildir(&reply_dir).unwrap();

        let (script, pids_file) = write_mock_poisonable_acp_script(&tmp, 1);
        let pool = crate::mux::AcpMuxPool::new(run_dir, tmp.clone());
        let mux_sock = pool
            .ensure_mux_for_command(
                "mock-heal-ok",
                "python3",
                vec![script.display().to_string()],
                &tmp,
                None,
            )
            .expect("start mux");

        // Enqueue 1 user prompt before starting bridge (no explicit boot model so Scenario B triggers!).
        maildir::ensure_maildir(&inbox).unwrap();
        maildir::deliver(
            &inbox,
            &MaildirEnvelope {
                headers: MaildirHeaders {
                    message_id: Some("m-heal-1".into()),
                    reply_to: Some(reply_dir.display().to_string()),
                    from: Some("human".into()),
                    ..Default::default()
                },
                body: "Check cluster health".into(),
            },
        )
        .unwrap();

        let trace_log = tmp.join("trace.jsonl");
        let trace_file = File::create(&trace_log).unwrap();
        use std::os::unix::io::IntoRawFd;
        let trace_fd = trace_file.into_raw_fd();

        let opts = BridgeOptions {
            name: "agy".into(),
            command: "python3".into(),
            args: vec![script.display().to_string()],
            inbox: inbox.clone(),
            cwd: tmp.clone(),
            notify: None,
            log_path: None,
            trace_fd: Some(trace_fd),
            approve_ipc: None,
            worker_id: "main".into(),
            model: None,
            effort: None,
            mode: None,
            agy_skip_permissions: false,
            resume_session: None,
            permission: PermissionPolicy::AllowAll,
            advertise_fs: false,
            advertise_terminal: false,
            mcp_servers: Vec::new(),
            enable_orchestrator_mcp: false,
            disable_elicitation: true,
            turn_timeout_sec: 30,
            poll_interval_ms: 25,
            max_cycles: Some(1),
            show_stderr: false,
            raw_trace: false,
            install_hint: None,
            mux_sock: Some(mux_sock),
        };

        run_bridge(&opts).expect("bridge self-heal run");
        pool.shutdown();

        let trace_raw = fs::read_to_string(&trace_log).unwrap();
        let events: Vec<Value> = trace_raw
            .lines()
            .filter(|l| !l.trim().is_empty())
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();

        // Zero provider_error and zero poisoned error text leaked to Timeline!
        assert!(
            !events.iter().any(|e| e["type"] == "provider_error"),
            "self-healed turn must emit 0 provider_error events: {trace_raw}"
        );
        let deltas: Vec<&str> = events
            .iter()
            .filter(|e| e["type"] == "text_delta")
            .filter_map(|e| e["text"].as_str())
            .collect();
        let joined = deltas.join("");
        assert!(
            !joined.contains("failed to construct executor"),
            "poisoned text must be intercepted before Timeline: {joined:?}"
        );
        assert!(
            joined.contains("Healthy reply after automatic mux self-heal!"),
            "expected healthy replayed reply, got {joined:?}"
        );

        // Verify two distinct upstream generations/PIDs ran (gen 1 recycled -> gen 2 healthy).
        let pid_lines: Vec<String> = fs::read_to_string(&pids_file)
            .unwrap()
            .lines()
            .map(str::to_owned)
            .collect();
        assert_eq!(pid_lines.len(), 2, "expected 2 upstream generations: {pid_lines:?}");
        assert_ne!(pid_lines[0], pid_lines[1]);

        let replies = maildir::drain_new(&reply_dir).unwrap();
        assert_eq!(replies.len(), 1);
        assert_eq!(replies[0].headers.exit_code, Some(0));
        assert!(replies[0].body.contains("Healthy reply after automatic mux self-heal!"));

        let _ = fs::remove_dir_all(&tmp);
    }

    #[cfg(unix)]
    #[test]
    fn bridge_circuit_breaker_stops_after_single_heal_and_emits_provider_error() {
        let tmp = std::env::temp_dir().join(format!(
            "anix-heal-cap-{}-{}",
            std::process::id(),
            &Uuid::new_v4().simple().to_string()[..6]
        ));
        let inbox = tmp.join("inbox");
        let reply_dir = tmp.join("reply");
        let run_dir = tmp.join("run");
        fs::create_dir_all(&inbox).unwrap();
        fs::create_dir_all(&reply_dir).unwrap();
        fs::create_dir_all(&run_dir).unwrap();
        maildir::ensure_maildir(&reply_dir).unwrap();

        // Fail EVERY generation (99) so the single-attempt circuit breaker MUST trip.
        let (script, pids_file) = write_mock_poisonable_acp_script(&tmp, 99);
        let pool = crate::mux::AcpMuxPool::new(run_dir, tmp.clone());
        let mux_sock = pool
            .ensure_mux_for_command(
                "mock-heal-cap",
                "python3",
                vec![script.display().to_string()],
                &tmp,
                None,
            )
            .expect("start mux");

        maildir::ensure_maildir(&inbox).unwrap();
        maildir::deliver(
            &inbox,
            &MaildirEnvelope {
                headers: MaildirHeaders {
                    message_id: Some("m-heal-fail".into()),
                    reply_to: Some(reply_dir.display().to_string()),
                    from: Some("human".into()),
                    ..Default::default()
                },
                body: "Trigger persistent poison".into(),
            },
        )
        .unwrap();

        let trace_log = tmp.join("trace.jsonl");
        let trace_file = File::create(&trace_log).unwrap();
        use std::os::unix::io::IntoRawFd;
        let trace_fd = trace_file.into_raw_fd();

        let opts = BridgeOptions {
            name: "agy".into(),
            command: "python3".into(),
            args: vec![script.display().to_string()],
            inbox: inbox.clone(),
            cwd: tmp.clone(),
            notify: None,
            log_path: None,
            trace_fd: Some(trace_fd),
            approve_ipc: None,
            worker_id: "main".into(),
            model: None,
            effort: None,
            mode: None,
            agy_skip_permissions: false,
            resume_session: None,
            permission: PermissionPolicy::AllowAll,
            advertise_fs: false,
            advertise_terminal: false,
            mcp_servers: Vec::new(),
            enable_orchestrator_mcp: false,
            disable_elicitation: true,
            turn_timeout_sec: 30,
            poll_interval_ms: 25,
            max_cycles: Some(1),
            show_stderr: false,
            raw_trace: false,
            install_hint: None,
            mux_sock: Some(mux_sock),
        };

        run_bridge(&opts).expect("bridge circuit-breaker run");
        pool.shutdown();

        let trace_raw = fs::read_to_string(&trace_log).unwrap();
        let events: Vec<Value> = trace_raw
            .lines()
            .filter(|l| !l.trim().is_empty())
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();

        // Exactly 2 upstream generations (initial + 1 heal), NEVER an infinite loop!
        let pid_lines: Vec<String> = fs::read_to_string(&pids_file)
            .unwrap()
            .lines()
            .map(str::to_owned)
            .collect();
        assert_eq!(pid_lines.len(), 2, "must cap at 1 self-heal retry: {pid_lines:?}");

        // Must emit explicit `provider_error` (which becomes NoticeSeverity::Error visible in bot_pure)
        // and zero leaked poisoned `text_delta`.
        let err_ev = events
            .iter()
            .find(|e| e["type"] == "provider_error")
            .expect("must emit provider_error after circuit breaker trips");
        assert_eq!(err_ev["code"], "acp_poisoned_model_unrecoverable");
        assert!(
            err_ev["message"]
                .as_str()
                .unwrap_or("")
                .contains("automatic reconnect recovery"),
            "error should explain automatic recovery was attempted: {err_ev}"
        );
        assert!(
            !events.iter().any(|e| e["type"] == "text_delta"),
            "poisoned output must never leak as assistant text_delta: {trace_raw}"
        );

        let replies = maildir::drain_new(&reply_dir).unwrap();
        assert_eq!(replies.len(), 1);
        assert_eq!(replies[0].headers.exit_code, Some(1));

        let _ = fs::remove_dir_all(&tmp);
    }
}
