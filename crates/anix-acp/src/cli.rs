use std::path::PathBuf;
use std::process::ExitCode;

use clap::{Args, Subcommand};

use crate::bridge::{BridgeOptions, run_bridge};
use crate::client::PermissionPolicy;
use crate::mcp::run_mcp_stdio;
use crate::probe::{ProbeOptions, run_probe};
use crate::profiles::load_profile;
use crate::supervisor::{DelegateRequest, discover_agents, run_once};

#[derive(Debug, Subcommand)]
pub enum AcpCommand {
    /// List available heterogeneous coding agents (`agy`, `codex`, `claude`, `dsh`, `anix`).
    List {
        /// Output machine-readable JSON.
        #[arg(long = "json")]
        json_out: bool,
    },
    /// Run a one-shot delegated sub-task on any ACP profile or native `anix`.
    Run {
        /// Target backend (`codex`, `agy`, `claude`, `dsh`, `anix`, or `.toml` path).
        #[arg(long = "profile")]
        profile: String,
        /// Workspace isolation mode (`direct` | `worktree`).
        #[arg(long = "workspace", default_value = "direct")]
        workspace: String,
        /// Permission policy (`plan` | `ask` | `auto`, defaults to `plan`).
        #[arg(long = "policy", default_value = "plan")]
        policy: String,
        /// Optional target model ID.
        #[arg(long = "model")]
        model: Option<String>,
        /// Optional reasoning effort level.
        #[arg(long = "effort")]
        effort: Option<String>,
        /// Working directory (defaults to current directory).
        #[arg(long = "cwd")]
        cwd: Option<PathBuf>,
        /// Optional relevant file paths to hint to the subagent.
        #[arg(long = "context-file")]
        context_files: Vec<String>,
        /// Inactivity timeout in seconds (`0` = unlimited; defaults to `0` for `--effort persistent`, otherwise `300`).
        #[arg(long = "timeout-sec")]
        timeout_sec: Option<u64>,
        /// Print full JSON snapshot instead of plain text summary.
        #[arg(long = "json")]
        json_out: bool,
        /// Task prompt words (reads stdin if omitted).
        task: Vec<String>,
    },
    /// Run the stateless stdio MCP orchestrator proxy (internal plumbing auto-injected by `acp bridge`).
    #[command(hide = true)]
    Mcp,
    /// Probe an ACP server's negotiated capabilities, commands, and mediation behavior.
    Probe {
        /// Load command/args from a profile (`agy`, `codex`, `claude`, `dsh`, or path to `.toml`).
        #[arg(long = "profile")]
        profile: Option<String>,
        /// Working directory passed to `session/new` (defaults to current directory).
        #[arg(long = "cwd")]
        cwd: Option<PathBuf>,
        /// Optional probe prompt to run after `session/new` (omit to only probe initialize + session/new).
        #[arg(long = "prompt")]
        prompt: Option<String>,
        /// Permission policy for `session/request_permission` (`readonly` | `allow` | `deny`).
        #[arg(long = "permission", default_value = "readonly")]
        permission: String,
        /// Per-step timeout in seconds.
        #[arg(long = "timeout-sec", default_value_t = 90)]
        timeout_sec: u64,
        /// Forward ACP server stderr lines.
        #[arg(long = "show-stderr")]
        show_stderr: bool,
        /// Print raw JSON-RPC wire frames to stderr.
        #[arg(long = "raw")]
        raw_trace: bool,
        /// Explicit ACP server command (`-- <CMD> [ARGS...]`).
        #[arg(last = true)]
        cmd: Vec<String>,
    },
    /// Run a resident Maildir Peer Bridge backed by an ACP server (internal plumbing).
    #[command(hide = true)]
    Bridge(Box<BridgeCliArgs>),
}

#[derive(Debug, Args)]
pub struct BridgeCliArgs {
    /// Maildir inbox directory watched for incoming `Anix-*` envelopes.
    #[arg(long = "inbox")]
    inbox: PathBuf,
    /// Load command/args from a profile (`agy`, `codex`, `claude`, `dsh`, or path to `.toml`).
    #[arg(long = "profile")]
    profile: Option<String>,
    /// Peer display name used in `Anix-From: anix-acp:<name>` and logs.
    #[arg(long = "name")]
    name: Option<String>,
    /// Working directory passed to `session/new` (defaults to current directory).
    #[arg(long = "cwd")]
    cwd: Option<PathBuf>,
    /// Optional Maildir directory to notify when each turn completes.
    #[arg(long = "notify")]
    notify: Option<PathBuf>,
    /// Optional JSONL observation log file path.
    #[arg(long = "log")]
    log_path: Option<PathBuf>,
    /// Optional inherited writable FD (e.g. `9`) for streaming `TraceEnvelope` JSONL to `anix-agent`.
    #[arg(long = "trace-fd")]
    trace_fd: Option<i32>,
    /// Optional Unix domain socket path for live approval brokering (compatible with `anix-agent`).
    #[arg(long = "approve-ipc")]
    approve_ipc: Option<PathBuf>,
    /// Worker ID tag sent in approval IPC requests (defaults to `main`).
    #[arg(long = "worker-id", default_value = "main")]
    worker_id: String,
    /// Optional ACP model ID requested via `session/set_config_option` / `session/set_model`.
    #[arg(long = "model")]
    model: Option<String>,
    /// Optional ACP thought/reasoning level requested via `session/set_config_option` (`thought_level`).
    #[arg(long = "effort")]
    effort: Option<String>,
    /// Optional ACP mode ID requested via `session/set_config_option` (`mode`).
    #[arg(long = "mode")]
    mode: Option<String>,
    /// Optional existing ACP session ID to resume via `session/load` if supported.
    #[arg(long = "resume-session")]
    resume_session: Option<String>,
    /// Permission policy for `session/request_permission` (`readonly` | `allow` | `deny`).
    #[arg(long = "permission")]
    permission: Option<String>,
    /// Advertise `fs/read_text_file` (and `fs/write_text_file` under `--permission allow`).
    #[arg(long = "mediate-fs")]
    mediate_fs: bool,
    /// Advertise `terminal/*` client callbacks (only active under `--permission allow`).
    #[arg(long = "mediate-terminal")]
    mediate_terminal: bool,
    /// Per-turn inactivity timeout in seconds (`0` = no turn timeout; >0 resets on every live ACP event).
    #[arg(
        long = "timeout-sec",
        env = "ANIX_ACP_TIMEOUT_SEC",
        default_value_t = 0
    )]
    timeout_sec: u64,
    /// Inbox poll interval in milliseconds.
    #[arg(long = "poll-ms", default_value_t = 100)]
    poll_ms: u64,
    /// Optional maximum number of Maildir turn cycles before clean exit (useful for tests).
    #[arg(long = "max-cycles")]
    max_cycles: Option<usize>,
    /// Forward ACP server stderr lines.
    #[arg(long = "show-stderr")]
    show_stderr: bool,
    /// Disable automatic injection of the built-in `anix` orchestrator MCP server.
    #[arg(long = "no-mcp")]
    no_mcp: bool,
    /// Disable interactive human `elicitation/create` capability (used for delegated subagents so
    /// clarifying questions return to the orchestrator agent instead of blocking on human UI).
    #[arg(long = "no-elicitation")]
    no_elicitation: bool,
    /// Optional shared ACP multiplexer socket hosted by `anix-agent daemon`.
    #[arg(long = "mux-sock", env = "ANIX_ACP_MUX_SOCK", hide = true)]
    mux_sock: Option<PathBuf>,
    /// Print raw JSON-RPC wire frames to stderr.
    #[arg(long = "raw")]
    raw_trace: bool,
    /// Explicit ACP server command (`-- <CMD> [ARGS...]`).
    #[arg(last = true)]
    cmd: Vec<String>,
}

struct ResolvedCommand {
    name: String,
    command: String,
    args: Vec<String>,
    default_permission: Option<String>,
    install_hint: Option<String>,
}

fn resolve_command(profile: Option<&str>, cmd: &[String]) -> Result<ResolvedCommand, String> {
    if !cmd.is_empty() {
        let name = PathBuf::from(&cmd[0])
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("acp")
            .to_owned();
        return Ok(ResolvedCommand {
            name,
            command: cmd[0].clone(),
            args: cmd[1..].to_vec(),
            default_permission: None,
            install_hint: None,
        });
    }
    if let Some(spec) = profile {
        let p = load_profile(spec)?;
        return Ok(ResolvedCommand {
            name: p.name,
            command: p.command,
            args: p.args,
            default_permission: p.default_permission,
            install_hint: p.install_hint,
        });
    }
    Err("missing ACP server command: pass `--profile <name>` or `-- <CMD> [ARGS...]`".to_owned())
}

pub fn run(command: AcpCommand) -> ExitCode {
    match command {
        AcpCommand::List { json_out } => {
            let agents = discover_agents();
            if json_out {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&agents).unwrap_or_else(|_| "[]".into())
                );
            } else {
                for a in &agents {
                    let status = if a.installed { "ok" } else { "missing" };
                    let loc = a.resolved_path.as_deref().unwrap_or("-");
                    println!("{:<8} {:<11} {:<7} {}", a.profile, a.kind, status, loc);
                }
            }
            ExitCode::SUCCESS
        }
        AcpCommand::Run {
            profile,
            workspace,
            policy,
            model,
            effort,
            cwd,
            context_files,
            timeout_sec,
            json_out,
            task,
        } => {
            let task_text = if !task.is_empty() {
                task.join(" ")
            } else {
                use std::io::Read;
                let mut buf = String::new();
                let _ = std::io::stdin().read_to_string(&mut buf);
                buf
            };
            if task_text.trim().is_empty() {
                eprintln!("anix-agent acp run: task prompt is required (pass as args or stdin)");
                return ExitCode::from(2);
            }
            let cwd = cwd
                .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));
            let req = DelegateRequest {
                profile,
                task: task_text,
                workspace: Some(workspace),
                policy: Some(policy),
                model,
                effort,
                context_files,
                wait_s: None,
                timeout_s: timeout_sec,
            };
            match run_once(req, &cwd, None) {
                Ok(snap) => {
                    if json_out {
                        println!(
                            "{}",
                            serde_json::to_string_pretty(&snap).unwrap_or_else(|_| "{}".into())
                        );
                    } else if let Some(ref s) = snap.summary {
                        println!("{s}");
                    }
                    ExitCode::SUCCESS
                }
                Err(err) => {
                    eprintln!("anix-agent acp run: {err}");
                    ExitCode::FAILURE
                }
            }
        }
        AcpCommand::Mcp => match run_mcp_stdio() {
            Ok(()) => ExitCode::SUCCESS,
            Err(err) => {
                eprintln!("anix-agent acp mcp: {err}");
                ExitCode::FAILURE
            }
        },
        AcpCommand::Probe {
            profile,
            cwd,
            prompt,
            permission,
            timeout_sec,
            show_stderr,
            raw_trace,
            cmd,
        } => {
            let ResolvedCommand {
                command,
                args,
                default_permission: default_perm,
                ..
            } = match resolve_command(profile.as_deref(), &cmd) {
                Ok(v) => v,
                Err(err) => {
                    eprintln!("anix-agent acp probe: {err}");
                    return ExitCode::from(2);
                }
            };
            let perm_str = if permission.is_empty() {
                default_perm.unwrap_or_else(|| "readonly".into())
            } else {
                permission
            };
            let perm = match PermissionPolicy::parse_str(&perm_str) {
                Ok(p) => p,
                Err(err) => {
                    eprintln!("anix-agent acp probe: {err}");
                    return ExitCode::from(2);
                }
            };
            let cwd = cwd
                .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));
            match run_probe(&ProbeOptions {
                command,
                args,
                cwd,
                prompt,
                permission: perm,
                timeout_sec,
                show_stderr,
                raw_trace,
            }) {
                Ok(report) => {
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&report).unwrap_or_else(|_| "{}".into())
                    );
                    ExitCode::SUCCESS
                }
                Err(err) => {
                    eprintln!("anix-agent acp probe: {err}");
                    ExitCode::FAILURE
                }
            }
        }
        AcpCommand::Bridge(args_box) => {
            let BridgeCliArgs {
                inbox,
                profile,
                name,
                cwd,
                notify,
                log_path,
                trace_fd,
                approve_ipc,
                worker_id,
                model,
                effort,
                mode,
                resume_session,
                permission,
                mediate_fs,
                mediate_terminal,
                timeout_sec,
                poll_ms,
                max_cycles,
                show_stderr,
                no_mcp,
                no_elicitation,
                mux_sock,
                raw_trace,
                cmd,
            } = *args_box;
            let ResolvedCommand {
                name: default_name,
                command,
                mut args,
                default_permission: default_perm,
                install_hint,
            } = match resolve_command(profile.as_deref(), &cmd) {
                Ok(v) => v,
                Err(err) => {
                    eprintln!("anix-agent acp bridge: {err}");
                    return ExitCode::from(2);
                }
            };
            let resolved_name = name.unwrap_or(default_name);
            let mut agy_skip_permissions =
                args.iter().any(|a| a == "--dangerously-skip-permissions");
            if let Some(prof) = profile.as_deref()
                && workbench_proto::is_agy_bypass_mode(prof, mode.as_deref())
            {
                agy_skip_permissions = true;
                // Always populate dedicated-process args even when `mux_sock` is set so a
                // runtime Mux connection fallback preserves `--dangerously-skip-permissions`.
                if !args.iter().any(|a| a == "--dangerously-skip-permissions") {
                    args.push("--dangerously-skip-permissions".to_owned());
                }
            }
            if let Some(prof) = profile.as_deref()
                && let Some(app_dir) = crate::profiles::detect_agy_app_data_dir_override(
                    prof,
                    resume_session.as_deref(),
                )
                && !args
                    .iter()
                    .any(|a| a == "--app-data-dir" || a == "--app_data_dir")
            {
                // Preserve Desktop app-data-dir override on dedicated spawn AND Mux fallback.
                args.push("--app-data-dir".to_owned());
                args.push(app_dir.to_owned());
            }
            let perm_raw = permission
                .or(default_perm)
                .unwrap_or_else(|| "readonly".into());
            let perm = match PermissionPolicy::parse_str(&perm_raw) {
                Ok(p) => p,
                Err(err) => {
                    eprintln!("anix-agent acp bridge: {err}");
                    return ExitCode::from(2);
                }
            };
            let cwd = cwd
                .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));
            match run_bridge(&BridgeOptions {
                name: resolved_name,
                command,
                args,
                inbox,
                cwd,
                notify,
                log_path,
                trace_fd,
                approve_ipc,
                worker_id,
                model,
                effort,
                mode,
                agy_skip_permissions,
                resume_session,
                permission: perm,
                advertise_fs: mediate_fs,
                advertise_terminal: mediate_terminal,
                mcp_servers: Vec::new(),
                enable_orchestrator_mcp: !no_mcp,
                disable_elicitation: no_elicitation,
                turn_timeout_sec: timeout_sec,
                poll_interval_ms: poll_ms,
                max_cycles,
                show_stderr,
                raw_trace,
                install_hint,
                mux_sock,
            }) {
                Ok(()) => ExitCode::SUCCESS,
                Err(err) => {
                    eprintln!("anix-agent acp bridge: {err}");
                    ExitCode::FAILURE
                }
            }
        }
    }
}
