//! `anix-web` — Unified Layer 3 WebUI + optional embedded Layer 4 Hive Mesh Axum server.

pub mod bot_cli;
pub mod plugin_caps;
pub mod proxy;
pub mod server;
pub mod service;
pub(crate) mod service_launcher;
pub mod store_cli;
pub use bot_cli::{BotCliArgs, TriggerCliArgs, run_bot, run_trigger};
pub use store_cli::{PluginCliArgs, StoreCliArgs, run_plugin, run_store};
pub use workbench_host::{attach, engine};

use std::io;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::Duration;

use anix_hive::{
    DaemonConfig, HiveGateway, HiveStackConfig, NetworkReloadConfig, SpawnerConfig,
    resolve_default_config_path,
};
use clap::{Args, Subcommand};
use hive_auth::WebAuthManager;
use workbench_core::hostclient::HostClient;
use workbench_core::platform::{StopSignal, signal_pid};
use workbench_proto::{ApprovalPolicy, HostFrame};

use crate::engine::{EngineConfig, WorkbenchEngine};
use crate::proxy::{ProxyState, bind_internal_web_socket, build_proxy_router, is_web_socket_alive};
use crate::server::{AppState, HiveWebState, build_router};

#[derive(Debug, Args)]
pub struct WebCliArgs {
    /// Optional lifecycle action (`status`, `start`, `stop`, `restart`, `install`, `uninstall`).
    /// Omit to run the WebUI proxy in the foreground (auto-starts `anix-agent daemon` if needed).
    #[command(subcommand)]
    pub action: Option<WebAction>,

    /// Listen address (`127.0.0.1:3777` by default; pass `0.0.0.0:3777` for LAN/Tailscale access).
    /// Omit on `web restart` / `web start` to preserve the existing configured address.
    #[arg(long = "bind", global = true)]
    pub bind: Option<SocketAddr>,

    /// Disable browser pairing auth even on non-loopback addresses (not recommended on untrusted networks).
    #[arg(long = "no-auth", global = true)]
    pub no_auth: bool,

    /// Serve UI assets directly from a local directory instead of embedded assets (live dev mode).
    #[arg(long = "dev-ui", value_name = "DIR", global = true)]
    pub dev_ui: Option<PathBuf>,

    /// Path of the upstream `anix-agent daemon` host socket.
    #[arg(
        long = "socket",
        env = "ANIX_AGENT_SOCKET",
        value_name = "PATH",
        global = true
    )]
    pub socket: Option<PathBuf>,

    /// Internal service-launcher mode: load runtime options from `<state_dir>/web-service.json`.
    #[arg(long = "service", hide = true)]
    pub service: bool,

    /// Override default pinned WebUI sidebar nav IDs (comma-separated, e.g. `plugin:eidren:im,core:workflows`, or `none`).
    /// Unlisted core views stay accessible inside "More", Command Palette, and direct URLs.
    #[arg(
        long = "default-pinned-nav",
        env = "ANIX_WEB_DEFAULT_PINNED_NAV",
        value_name = "IDS",
        global = true
    )]
    pub default_pinned_nav: Option<String>,
}

/// Lifecycle subcommands for `anix-agent web`.
#[derive(Debug, Subcommand)]
pub enum WebAction {
    /// Show live WebUI status, PID, URL, OS login service state, and upstream daemon status.
    Status,
    /// Start `anix-agent web` in the background (uses installed OS service if present, else detached).
    Start,
    /// Gracefully stop `anix-agent web` (never stops `anix-agent daemon` or running workers).
    Stop,
    /// Cleanly restart (or upgrade) `anix-agent web` without interrupting `anix-agent daemon`.
    Restart,
    /// Register `anix-agent web` as a user-level OS login service (launchd / systemd --user / Task Scheduler; no sudo).
    Install,
    /// Stop and remove the `anix-agent web` user-level OS login service.
    Uninstall,
    /// Approve a browser's 6-digit pairing code (e.g. `anix-agent web approve 482-917`) over local IPC.
    Approve {
        /// 6-digit pairing code displayed in the browser.
        code: String,
        /// Optional friendly label for this browser session (e.g. `MacBook Chrome`).
        #[arg(long)]
        label: Option<String>,
    },
    /// Generate a single-use browser login link (`HttpOnly` session cookie; no `?token=` leak).
    Login {
        /// Optional friendly label for this browser session.
        #[arg(long)]
        label: Option<String>,
    },
    /// List or revoke active WebUI browser sessions (`anix-agent web sessions [revoke <id|all>]`).
    Sessions {
        /// Optional action (`revoke`) + session ID or `all`.
        #[command(subcommand)]
        action: Option<WebSessionsAction>,
    },
}

#[derive(Debug, Subcommand)]
pub enum WebSessionsAction {
    /// Revoke a specific browser session ID, or `all` to sign out every browser immediately.
    Revoke {
        /// Session ID (e.g. `ws_...`) or `all`.
        session_id: String,
    },
}

/// Arguments for `anix-agent daemon` (headless host: owns all workers, no HTTP server).
#[derive(Debug, Args)]
pub struct DaemonCliArgs {
    /// Optional lifecycle action (`status` or `stop`). Omit to run the host daemon in foreground.
    #[command(subcommand)]
    pub action: Option<DaemonAction>,

    /// Workspace directory (defaults to current directory).
    #[arg(long = "cwd", value_name = "DIR", global = true)]
    pub cwd: Option<PathBuf>,

    /// Local host socket path (defaults to `<state dir>/anix-agent/host.sock`).
    #[arg(
        long = "socket",
        env = "ANIX_AGENT_SOCKET",
        value_name = "PATH",
        global = true
    )]
    pub socket: Option<PathBuf>,

    /// Internal service-launcher mode: load runtime options from `<state_dir>/daemon-service.json`.
    #[arg(long = "service", hide = true)]
    pub service: bool,

    /// Override default pinned WebUI sidebar nav IDs (comma-separated, or `none` to fold all into "More").
    #[arg(
        long = "default-pinned-nav",
        env = "ANIX_WEB_DEFAULT_PINNED_NAV",
        value_name = "IDS",
        global = true
    )]
    pub default_pinned_nav: Option<String>,

    /// Explicit `config.toml` forwarded to `anix --config`.
    #[arg(long = "config", value_name = "FILE")]
    pub config: Option<PathBuf>,

    /// Underlying shell binary wrapped by `approve-wrap`.
    #[arg(long = "shell")]
    pub shell: Option<String>,

    /// Initial approval policy (`ask`, `auto`, or `plan`).
    #[arg(long = "mode", value_enum)]
    pub mode: Option<ApprovalPolicy>,

    /// Explicit path to the Layer 1 `anix` executable.
    #[arg(long = "anix-bin", value_name = "PATH")]
    pub anix_bin: Option<PathBuf>,

    /// Explicit path to the ACP bridge executable.
    #[arg(long = "acp-bin", value_name = "PATH")]
    pub acp_bin: Option<PathBuf>,

    /// Enable Linux Landlock sandbox forwarded to `anix --sandbox`.
    #[arg(
        long = "sandbox",
        num_args = 0..=1,
        require_equals = true,
        default_missing_value = "best-effort"
    )]
    pub sandbox: Option<String>,
}

/// Lifecycle subcommands for `anix-agent daemon`.
#[derive(Debug, Subcommand)]
pub enum DaemonAction {
    /// Show live daemon status, PID, OS login service state, sockets, and embedded Hive summary.
    Status,
    /// Start the host daemon in the background (uses installed OS service if present, else detached).
    Start,
    /// Gracefully stop the running host daemon (pauses OS service if installed to prevent respawn).
    Stop,
    /// Cleanly restart (or upgrade) the running host daemon.
    Restart,
    /// Register `anix-agent daemon` as a user-level OS login service (launchd / systemd --user / Task Scheduler; no sudo).
    Install,
    /// Stop and remove the user-level OS login service.
    Uninstall,
}

pub fn run(args: WebCliArgs) -> ExitCode {
    if let Some(ref pinned) = args.default_pinned_nav {
        // SAFETY: invoked at single-threaded CLI entrypoint before spawning worker threads.
        unsafe {
            std::env::set_var(workbench_core::config::ENV_WEB_DEFAULT_PINNED_NAV, pinned);
        }
    }
    if let Some(ref action) = args.action {
        return run_web_action(action, &args);
    }

    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("failed to build tokio runtime");

    if let Err(err) = rt.block_on(run_server(args)) {
        eprintln!("anix-agent web: {err}");
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}

fn default_web_bind_addr() -> SocketAddr {
    "127.0.0.1:3777".parse().expect("valid default bind addr")
}

fn build_web_install_spec(cli: &WebCliArgs) -> service::WebServiceSpec {
    resolve_web_action_spec(cli)
}

fn resolve_web_action_spec(cli: &WebCliArgs) -> service::WebServiceSpec {
    let default_sock = HostClient::default_socket_path();
    let sock_path = cli
        .socket
        .clone()
        .unwrap_or_else(|| service::resolve_installed_web_socket(&default_sock));
    service::resolve_effective_web_spec(&sock_path, cli.bind, cli.no_auth, cli.dev_ui.clone())
}

fn web_sessions_path(sock_path: &Path) -> PathBuf {
    let state_dir = sock_path
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(std::env::temp_dir);
    state_dir.join("web_sessions.json")
}

fn run_web_action(action: &WebAction, cli: &WebCliArgs) -> ExitCode {
    let default_sock = HostClient::default_socket_path();
    let sock_path = cli
        .socket
        .clone()
        .unwrap_or_else(|| service::resolve_installed_web_socket(&default_sock));
    match action {
        WebAction::Status => {
            let svc = service::web_service_info();
            let svc_desc = if svc.installed {
                match svc.path {
                    Some(ref p) => format!("installed ({} · {})", svc.backend, p.display()),
                    None => format!("installed ({})", svc.backend),
                }
            } else {
                format!(
                    "not installed (run `anix-agent web install --bind {}` for {} autostart)",
                    cli.bind.unwrap_or_else(default_web_bind_addr),
                    svc.backend
                )
            };
            let daemon_live = HostClient::try_connect(&sock_path).is_some();
            if let Some(st) = service::read_live_web_state(&sock_path) {
                println!("◈ anix-agent web: running");
                println!("  pid:     {}", st.pid);
                println!("  url:     {}", st.url);
                println!("  bind:    {}", st.bind);
                if !st.siblings.is_empty() {
                    let list = st
                        .siblings
                        .iter()
                        .map(|s| format!("pid={} ({})", s.pid, s.bind))
                        .collect::<Vec<_>>()
                        .join(", ");
                    println!("  siblings: {list}");
                }
                println!(
                    "  auth:    {}",
                    if st.auth_enabled {
                        "pairing + HttpOnly cookie"
                    } else {
                        "disabled (loopback / --no-auth)"
                    }
                );
                println!("  service: {svc_desc}");
                println!(
                    "  daemon:  {} ({})",
                    if daemon_live { "connected" } else { "offline" },
                    sock_path.display()
                );
                println!("  log:     {}", service::web_log_path(&sock_path).display());
                ExitCode::SUCCESS
            } else {
                println!("◈ anix-agent web: not running");
                println!("  service: {svc_desc}");
                println!(
                    "  daemon:  {} ({})",
                    if daemon_live {
                        "running"
                    } else {
                        "not running"
                    },
                    sock_path.display()
                );
                println!("  log:     {}", service::web_log_path(&sock_path).display());
                ExitCode::from(1)
            }
        }
        WebAction::Start => {
            let spec = resolve_web_action_spec(cli);
            match service::start_web(&spec) {
                Ok(("already running", st)) => {
                    println!(
                        "◈ anix-agent web already running (pid={} · {})",
                        st.pid, st.url
                    );
                    ExitCode::SUCCESS
                }
                Ok((mode, st)) => {
                    println!(
                        "◈ started anix-agent web ({mode} · pid={} · {})",
                        st.pid, st.url
                    );
                    ExitCode::SUCCESS
                }
                Err(err) => {
                    eprintln!("anix-agent web start: {err}");
                    ExitCode::FAILURE
                }
            }
        }
        WebAction::Stop => match service::stop_web(&sock_path) {
            Ok(Some(pid)) => {
                println!("◈ stopped anix-agent web (pid={pid}; daemon & workers untouched)");
                ExitCode::SUCCESS
            }
            Ok(None) => {
                println!("◈ anix-agent web is not running");
                ExitCode::SUCCESS
            }
            Err(err) => {
                eprintln!("anix-agent web stop: {err}");
                ExitCode::FAILURE
            }
        },
        WebAction::Restart => {
            let spec = resolve_web_action_spec(cli);
            let config_overridden = cli.bind.is_some() || cli.no_auth || cli.dev_ui.is_some();
            match service::restart_web(&spec, config_overridden) {
                Ok((mode, st)) => {
                    println!(
                        "◈ restarted anix-agent web ({mode} · pid={} · {}; daemon untouched)",
                        st.pid, st.url
                    );
                    ExitCode::SUCCESS
                }
                Err(err) => {
                    eprintln!("anix-agent web restart: {err}");
                    ExitCode::FAILURE
                }
            }
        }
        WebAction::Install => {
            let spec = build_web_install_spec(cli);
            match service::install_web_os_service(&spec) {
                Ok((svc, st)) => {
                    println!(
                        "◈ installed & started anix-agent web OS login service ({})",
                        svc.backend
                    );
                    if let Some(p) = svc.path {
                        println!("  unit:   {}", p.display());
                    }
                    println!("  pid:    {}", st.pid);
                    println!("  url:    {}", st.url);
                    println!("  bind:   {}", st.bind);
                    println!("  log:    {}", service::web_log_path(&sock_path).display());
                    ExitCode::SUCCESS
                }
                Err(err) => {
                    eprintln!("anix-agent web install: {err}");
                    ExitCode::FAILURE
                }
            }
        }
        WebAction::Uninstall => match service::uninstall_web_os_service(&sock_path) {
            Ok(true) => {
                println!("◈ uninstalled anix-agent web OS login service");
                ExitCode::SUCCESS
            }
            Ok(false) => {
                println!("◈ anix-agent web OS login service is not installed");
                ExitCode::SUCCESS
            }
            Err(err) => {
                eprintln!("anix-agent web uninstall: {err}");
                ExitCode::FAILURE
            }
        },
        WebAction::Approve { code, label } => run_web_approve(&sock_path, code, label.as_deref()),
        WebAction::Login { label } => run_web_login(&sock_path, label.as_deref()),
        WebAction::Sessions { action } => run_web_sessions(&sock_path, action.as_ref()),
    }
}

/// CLI arguments for `anix-agent session` (inspect & message local or remote workbench sessions).
#[derive(Debug, Clone, Args)]
pub struct SessionCliArgs {
    /// Target a remote Hive node instead of the local daemon (e.g. `--node luthics-yii` or `ANIX_NODE`).
    #[arg(long = "node", value_name = "NODE", global = true, env = "ANIX_NODE")]
    pub node: Option<String>,

    /// Custom host daemon attach socket path (defaults to `~/.local/state/anix-agent/host.sock`).
    #[arg(long = "socket", value_name = "PATH", global = true)]
    pub socket: Option<PathBuf>,

    #[command(subcommand)]
    pub action: SessionAction,
}

#[derive(Debug, Clone, Subcommand)]
pub enum SessionAction {
    /// List active and recent sessions managed by the local or remote (`--node`) daemon.
    List {
        /// Maximum sessions to display (0 = all).
        #[arg(long = "limit", default_value_t = 30)]
        limit: usize,
        /// Output raw JSON array.
        #[arg(long = "json")]
        json: bool,
    },
    /// Read the recent timeline of a session (read-only; does not interrupt running workers).
    Read {
        /// Session ID or unique prefix (e.g. `s-7130`).
        id: String,
        /// Number of recent user turns to include (0 = full retained history).
        #[arg(long = "tail", default_value_t = 10)]
        tail: usize,
        /// Print only the untruncated plain text of the last assistant reply (exits 1 if none).
        #[arg(long = "last-assistant")]
        last_assistant: bool,
        /// Output only objective `tool_call` records (name, cmd, exit_code, timestamps), stripping all assistant narration and reasoning.
        #[arg(long = "tools-only")]
        tools_only: bool,
        /// Output raw JSON snapshot (or filtered JSON when combined with `--last-assistant` / `--tools-only`).
        #[arg(long = "json")]
        json: bool,
    },
    /// Send a prompt or passive notification to a local or remote (`--node`) session.
    Send {
        /// Target session ID or unique prefix (e.g. `s-7130`).
        id: String,
        /// Deliver passively into the WebUI notification inbox instead of interrupting the target session.
        #[arg(long = "notify")]
        notify: bool,
        /// Optional title when using `--notify`.
        #[arg(long = "title")]
        title: Option<String>,
        /// Optional sender label (defaults to `$ANIX_SESSION_ID`).
        #[arg(long = "from")]
        from: Option<String>,
        /// Cross-session hop depth (auto-enforced max 2 to prevent infinite agent loops).
        #[arg(long = "hop", default_value_t = 0)]
        hop: u8,
        /// Deliver immediately mid-turn via native lossless steering when the target session is busy (no cancellation).
        #[arg(long = "steer")]
        steer: bool,
        /// Wait synchronously for the turn to complete (optional seconds, default 300, max 1800).
        #[arg(long = "wait", num_args = 0..=1, default_missing_value = "300", value_name = "SECS")]
        wait: Option<u64>,
        /// Caller-supplied idempotency key preventing duplicate turns across retries and restarts.
        #[arg(long = "message-id", value_name = "ID")]
        message_id: Option<String>,
        /// Read additional or full prompt text from stdin.
        #[arg(long = "stdin")]
        stdin: bool,
        /// Optional workflow run ID tag (defaults to `$ANIX_WF_RUN_ID`).
        #[arg(long = "run-id", value_name = "RUN_ID")]
        run_id: Option<String>,
        /// Optional workflow step key tag (defaults to `$ANIX_WF_STEP_KEY`).
        #[arg(long = "step-key", value_name = "STEP_KEY")]
        step_key: Option<String>,
        /// Validate final reply as JSON against a JSON Schema file (implies `--wait`, with 1 automatic repair turn).
        #[arg(long = "output-schema", value_name = "FILE")]
        output_schema: Option<PathBuf>,
        /// Wait for turn completion and print only the final assistant reply text to stdout.
        #[arg(long = "print-final")]
        print_final: bool,
        /// Emit structured machine-readable JSON (`status`, `exit`, `final_text`, `leaf_id_before`, `leaf_id_after`, `usage`).
        #[arg(long = "json")]
        json: bool,
        /// Message body to deliver (optional when `--stdin` is set).
        #[arg(num_args = 0..)]
        message: Vec<String>,
    },
    /// Create and delegate a new first-class Workbench session (local or `--node <peer>`).
    Create {
        /// Target agent backend (`agy`, `codex`, `claude`, `dsh`, or `anix`).
        #[arg(long = "profile", default_value = "anix")]
        profile: String,
        /// Target working directory (defaults to current working directory locally; REQUIRED with `--node` when `--policy` allows writes).
        #[arg(long = "cwd")]
        cwd: Option<String>,
        /// Workspace isolation mode (`direct` or `worktree`).
        #[arg(long = "workspace", default_value = "direct")]
        workspace: String,
        /// Permission policy (`plan`, `ask`, `auto`, or backend-native ACP mode ID; defaults to `plan`).
        #[arg(long = "policy", default_value = "plan")]
        policy: String,
        /// Optional model override.
        #[arg(long = "model")]
        model: Option<String>,
        /// Optional reasoning effort override.
        #[arg(long = "effort")]
        effort: Option<String>,
        /// Optional parent session ID (defaults to `$ANIX_SESSION_ID` outside workflows; pass `none` or `--no-parent` for an isolated root session).
        #[arg(long = "parent")]
        parent: Option<String>,
        /// Create an isolated root session without inheriting `$ANIX_SESSION_ID` or inferring any local parent session.
        #[arg(long = "no-parent")]
        no_parent: bool,
        /// Optional short title shown in WebUI sidebar tree.
        #[arg(long = "title")]
        title: Option<String>,
        /// Seconds to wait synchronously for the first turn (`0` = async return; defaults to 45, or 300 with `--output-schema`/`--print-final`; max 1800).
        #[arg(long = "wait", value_name = "SECS")]
        wait: Option<u64>,
        /// Optional caller-supplied idempotency key for the initial prompt.
        #[arg(long = "message-id", value_name = "ID")]
        message_id: Option<String>,
        /// Read additional or full initial task prompt from stdin.
        #[arg(long = "stdin")]
        stdin: bool,
        /// Optional workflow run ID tag (defaults to `$ANIX_WF_RUN_ID`).
        #[arg(long = "run-id", value_name = "RUN_ID")]
        run_id: Option<String>,
        /// Optional workflow step key tag (defaults to `$ANIX_WF_STEP_KEY`).
        #[arg(long = "step-key", value_name = "STEP_KEY")]
        step_key: Option<String>,
        /// Validate final reply as JSON against a JSON Schema file (with up to 1 automatic repair turn).
        #[arg(long = "output-schema", value_name = "FILE")]
        output_schema: Option<PathBuf>,
        /// Wait for the first turn to finish and print only the final assistant reply text (or validated JSON) to stdout.
        #[arg(long = "print-final")]
        print_final: bool,
        /// Output raw JSON response.
        #[arg(long = "json")]
        json: bool,
        /// Initial task prompt (optional when `--stdin` is set).
        #[arg(num_args = 0..)]
        task: Vec<String>,
    },
    /// Wait for a running session to complete its current turn.
    Wait {
        /// Target session ID or unique prefix (e.g. `s-7130`).
        id: String,
        /// Max seconds to wait (default 45, max 1800).
        #[arg(long = "timeout", default_value_t = 45)]
        timeout: u64,
        /// Output raw JSON response.
        #[arg(long = "json")]
        json: bool,
    },
    /// Cancel/interrupt a running session turn.
    Cancel {
        /// Target session ID or unique prefix (e.g. `s-7130`).
        id: String,
        /// Output raw JSON response.
        #[arg(long = "json")]
        json: bool,
    },
    /// Fork a session cleanly from the current or specified WAL leaf (for isolated workflow retries/branches).
    Fork {
        /// Source session ID or unique prefix (e.g. `s-7130`).
        id: String,
        /// Optional WAL leaf node ID to branch from (defaults to current head leaf).
        #[arg(long = "leaf")]
        leaf: Option<u64>,
        /// Optional title for the forked session.
        #[arg(long = "title")]
        title: Option<String>,
        /// Output raw JSON snapshot.
        #[arg(long = "json")]
        json: bool,
    },
    /// Ask the human user a non-blocking persistent question (`request_user_input_async`) pinned above the session chat composer.
    Ask {
        /// Short heading displayed on the persistent ask_user card.
        #[arg(long = "title")]
        title: String,
        /// Optional quick-reply choices (repeatable: `--choice "A" --choice "B"`).
        #[arg(long = "choice")]
        choice: Vec<String>,
        /// Optional target session ID (defaults to `$ANIX_SESSION_ID`).
        #[arg(long = "session")]
        session: Option<String>,
        /// Optional expiry in seconds (`0` = never expires).
        #[arg(long = "timeout", default_value_t = 0)]
        timeout: u64,
        /// Output raw JSON response.
        #[arg(long = "json")]
        json: bool,
        /// Detailed question or context prompt text.
        prompt: Vec<String>,
    },
}

/// Entry point for `anix-agent session`.
pub fn run_session(args: SessionCliArgs) -> ExitCode {
    let sock_path = args.socket.unwrap_or_else(HostClient::default_socket_path);
    let web_sock = HostClient::web_socket_path(&sock_path);
    let node = args
        .node
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    match args.action {
        SessionAction::List { limit, json } => run_session_list(&web_sock, node, limit, json),
        SessionAction::Read {
            id,
            tail,
            last_assistant,
            tools_only,
            json,
        } => run_session_read(&web_sock, node, &id, tail, last_assistant, tools_only, json),
        SessionAction::Send {
            id,
            notify,
            title,
            from,
            hop,
            steer,
            wait,
            message_id,
            stdin,
            run_id,
            step_key,
            output_schema,
            print_final,
            json,
            message,
        } => {
            let text = match read_cli_prompt_text(&message, stdin) {
                Ok(t) => t,
                Err(err) => {
                    eprintln!("anix-agent session send: {err}");
                    return ExitCode::from(2);
                }
            };
            run_session_send(
                &web_sock,
                node,
                &id,
                notify,
                title.as_deref(),
                from.as_deref(),
                hop,
                steer,
                wait,
                message_id.as_deref(),
                run_id.as_deref(),
                step_key.as_deref(),
                output_schema.as_deref(),
                print_final,
                json,
                &text,
            )
        }
        SessionAction::Create {
            profile,
            cwd,
            workspace,
            policy,
            model,
            effort,
            parent,
            no_parent,
            title,
            wait,
            message_id,
            stdin,
            run_id,
            step_key,
            output_schema,
            print_final,
            json,
            task,
        } => {
            let text = match read_cli_prompt_text(&task, stdin) {
                Ok(t) => t,
                Err(err) => {
                    eprintln!("anix-agent session create: {err}");
                    return ExitCode::from(2);
                }
            };
            run_session_create(
                &web_sock,
                node,
                &profile,
                cwd.as_deref(),
                &workspace,
                &policy,
                model.as_deref(),
                effort.as_deref(),
                parent.as_deref(),
                no_parent,
                title.as_deref(),
                wait,
                message_id.as_deref(),
                run_id.as_deref(),
                step_key.as_deref(),
                output_schema.as_deref(),
                print_final,
                json,
                &text,
            )
        }
        SessionAction::Wait { id, timeout, json } => {
            run_session_wait(&web_sock, node, &id, timeout, json)
        }
        SessionAction::Cancel { id, json } => run_session_cancel(&web_sock, node, &id, json),
        SessionAction::Fork {
            id,
            leaf,
            title,
            json,
        } => run_session_fork(&web_sock, node, &id, leaf, title.as_deref(), json),
        SessionAction::Ask {
            title,
            choice,
            session,
            timeout,
            json,
            prompt,
        } => run_session_ask(
            &web_sock,
            node,
            SessionAskOpts {
                explicit_sid: session.as_deref(),
                title: &title,
                choices: &choice,
                timeout_s: timeout,
                json_out: json,
                prompt: &prompt.join(" "),
            },
        ),
    }
}

struct SessionAskOpts<'a> {
    explicit_sid: Option<&'a str>,
    title: &'a str,
    choices: &'a [String],
    timeout_s: u64,
    json_out: bool,
    prompt: &'a str,
}

fn run_session_ask(web_sock: &Path, node: Option<&str>, opts: SessionAskOpts<'_>) -> ExitCode {
    let raw_sid = opts
        .explicit_sid
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .or_else(|| {
            std::env::var("ANIX_SESSION_ID")
                .ok()
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty())
        });
    let Some(raw_sid) = raw_sid else {
        eprintln!("anix-agent session ask: target session required (pass --session <id> or run inside an Anix session)");
        return ExitCode::from(2);
    };
    let sid = match resolve_session_id_prefix(web_sock, node, &raw_sid) {
        Ok(s) => s,
        Err(err) => {
            eprintln!("anix-agent session ask: {err}");
            return ExitCode::from(1);
        }
    };
    let path = format!("{}/api/sessions/{sid}/questions", session_api_prefix(node));
    let mut payload = serde_json::json!({
        "title": opts.title,
        "prompt": opts.prompt,
        "choices": opts.choices,
    });
    if opts.timeout_s > 0
        && let Some(obj) = payload.as_object_mut()
    {
        obj.insert("timeout_s".to_owned(), serde_json::json!(opts.timeout_s));
    }
    match local_web_ipc_json(web_sock, "POST", &path, Some(&payload.to_string())) {
        Ok((status, body)) if status < 300 => {
            if opts.json_out {
                println!("{body}");
            } else {
                let qid = serde_json::from_str::<serde_json::Value>(&body)
                    .ok()
                    .and_then(|v| v.get("request_id").and_then(|x| x.as_str()).map(str::to_owned))
                    .unwrap_or_else(|| "ok".into());
                println!("{{\"accepted\":true,\"request_id\":\"{qid}\",\"session_id\":\"{sid}\"}}");
            }
            ExitCode::SUCCESS
        }
        Ok((status, body)) => {
            eprintln!("anix-agent session ask: HTTP {status}: {body}");
            ExitCode::from(1)
        }
        Err(err) => {
            eprintln!("anix-agent session ask: {err}");
            ExitCode::from(1)
        }
    }
}

fn session_api_prefix(node: Option<&str>) -> String {
    match node {
        Some(n) if !n.trim().is_empty() => format!("/api/nodes/{}", n.trim()),
        _ => String::new(),
    }
}

fn resolve_session_id_prefix(
    web_sock: &Path,
    node: Option<&str>,
    raw_id: &str,
) -> Result<String, String> {
    let needle = raw_id.trim();
    if needle.is_empty() {
        return Err("session ID must not be empty".to_owned());
    }
    let path = format!("{}/api/sessions", session_api_prefix(node));
    let (status, body) = local_web_ipc_json(web_sock, "GET", &path, None)?;
    if status != 200 {
        return Err(format!("GET {path} failed (HTTP {status}): {body}"));
    }
    let list: Vec<serde_json::Value> =
        serde_json::from_str(&body).map_err(|e| format!("invalid sessions JSON: {e}"))?;
    if let Some(exact) = list
        .iter()
        .find(|s| s.get("id").and_then(|v| v.as_str()) == Some(needle))
        .and_then(|s| s.get("id").and_then(|v| v.as_str()))
    {
        return Ok(exact.to_owned());
    }
    let matches: Vec<String> = list
        .iter()
        .filter_map(|s| s.get("id").and_then(|v| v.as_str()))
        .filter(|id| id.starts_with(needle))
        .map(str::to_owned)
        .collect();
    match matches.len() {
        1 => Ok(matches[0].clone()),
        0 => Err(format!("session `{needle}` not found")),
        _ => Err(format!(
            "ambiguous session prefix `{needle}` matches: {}",
            matches.join(", ")
        )),
    }
}

fn run_session_list(web_sock: &Path, node: Option<&str>, limit: usize, as_json: bool) -> ExitCode {
    let path = format!("{}/api/sessions", session_api_prefix(node));
    match local_web_ipc_json(web_sock, "GET", &path, None) {
        Ok((200, body)) => {
            let Ok(list) = serde_json::from_str::<Vec<serde_json::Value>>(&body) else {
                eprintln!("anix-agent session list: invalid JSON");
                return ExitCode::FAILURE;
            };
            let shown = if limit > 0 && list.len() > limit {
                &list[..limit]
            } else {
                &list[..]
            };
            if as_json {
                println!("{}", serde_json::to_string_pretty(shown).unwrap_or(body));
                return ExitCode::SUCCESS;
            }
            let current_sid = if node.is_none() {
                std::env::var("ANIX_SESSION_ID").ok()
            } else {
                None
            };
            let node_tag = node.map(|n| format!(" on {n}")).unwrap_or_default();
            println!(
                "◈ sessions{node_tag} ({} shown / {} total):",
                shown.len(),
                list.len()
            );
            for s in shown {
                let id = s.get("id").and_then(|v| v.as_str()).unwrap_or("?");
                let is_self = current_sid.as_deref() == Some(id);
                let marker = if is_self { "*" } else { " " };
                let busy = s.get("is_busy").and_then(|v| v.as_bool()).unwrap_or(false);
                let open = s.get("is_open").and_then(|v| v.as_bool()).unwrap_or(false);
                let state = if busy {
                    "busy"
                } else if open {
                    "open"
                } else {
                    "idle"
                };
                let backend = s
                    .get("acp_profile")
                    .and_then(|v| v.as_str())
                    .map(|p| format!("acp:{p}"))
                    .unwrap_or_else(|| "native".to_owned());
                let turns = s.get("turn_count").and_then(|v| v.as_u64()).unwrap_or(0);
                let title = s.get("title").and_then(|v| v.as_str()).unwrap_or("");
                let cwd = s.get("cwd").and_then(|v| v.as_str()).unwrap_or("");
                println!(
                    "{marker} {id:<14} {state:<5} {backend:<10} {turns:>4}t  {title}  ({cwd})"
                );
            }
            ExitCode::SUCCESS
        }
        Ok((status, body)) => {
            eprintln!("anix-agent session list failed (HTTP {status}): {body}");
            ExitCode::FAILURE
        }
        Err(err) => {
            eprintln!("anix-agent session list: {err}");
            ExitCode::FAILURE
        }
    }
}

fn truncate_display(s: &str, max_chars: usize) -> String {
    let count = s.chars().count();
    if count <= max_chars {
        return s.to_owned();
    }
    let prefix: String = s.chars().take(max_chars).collect();
    format!("{prefix}… (+{} chars)", count - max_chars)
}

fn extract_last_assistant_text(snap: &serde_json::Value) -> Option<&str> {
    let items = snap
        .get("timeline")
        .and_then(|t| t.get("items"))
        .and_then(|a| a.as_array())?;
    items.iter().rev().find_map(|item| {
        if item.get("kind").and_then(|v| v.as_str()) == Some("assistant_message") {
            item.get("text")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
        } else {
            None
        }
    })
}

fn extract_tools_only_records(snap: &serde_json::Value) -> Vec<serde_json::Value> {
    let Some(items) = snap
        .get("timeline")
        .and_then(|t| t.get("items"))
        .and_then(|a| a.as_array())
    else {
        return Vec::new();
    };
    items
        .iter()
        .filter(|item| item.get("kind").and_then(|v| v.as_str()) == Some("tool_call"))
        .map(|item| {
            let mut obj = serde_json::Map::new();
            for key in [
                "seq",
                "id",
                "ts",
                "tool_call_id",
                "worker_id",
                "name",
                "cmd",
                "exit_code",
                "duration_ms",
                "running",
                "waiting",
                "output",
            ] {
                if let Some(val) = item.get(key)
                    && !val.is_null()
                {
                    obj.insert(key.to_owned(), val.clone());
                }
            }
            serde_json::Value::Object(obj)
        })
        .collect()
}

fn run_session_read(
    web_sock: &Path,
    node: Option<&str>,
    raw_id: &str,
    tail: usize,
    last_assistant: bool,
    tools_only: bool,
    as_json: bool,
) -> ExitCode {
    if last_assistant && tools_only {
        eprintln!(
            "anix-agent session read: `--last-assistant` and `--tools-only` cannot be combined"
        );
        return ExitCode::from(2);
    }
    let sid = match resolve_session_id_prefix(web_sock, node, raw_id) {
        Ok(id) => id,
        Err(err) => {
            eprintln!("anix-agent session read: {err}");
            return ExitCode::FAILURE;
        }
    };
    let prefix = session_api_prefix(node);
    let path = if tail > 0 {
        format!("{prefix}/api/sessions/{sid}?limit_turns={tail}")
    } else {
        format!("{prefix}/api/sessions/{sid}")
    };
    match local_web_ipc_json(web_sock, "GET", &path, None) {
        Ok((200, body)) => {
            if as_json && !last_assistant && !tools_only {
                println!("{body}");
                return ExitCode::SUCCESS;
            }
            let Ok(snap) = serde_json::from_str::<serde_json::Value>(&body) else {
                eprintln!("anix-agent session read: invalid JSON");
                return ExitCode::FAILURE;
            };
            if tools_only {
                let tools = extract_tools_only_records(&snap);
                if as_json {
                    println!(
                        "{}",
                        serde_json::json!({
                            "session_id": sid,
                            "tools": tools,
                        })
                    );
                } else {
                    for t in &tools {
                        let ts = t.get("ts").and_then(|v| v.as_str()).unwrap_or("-");
                        let name = t.get("name").and_then(|v| v.as_str()).unwrap_or("tool");
                        let cmd = t.get("cmd").and_then(|v| v.as_str()).unwrap_or("");
                        let exit_str = if t.get("running").and_then(|v| v.as_bool()) == Some(true) {
                            "running".to_owned()
                        } else if let Some(c) = t.get("exit_code").and_then(|v| v.as_i64()) {
                            format!("exit={c}")
                        } else {
                            "exit=?".to_owned()
                        };
                        let dur = t
                            .get("duration_ms")
                            .and_then(|v| v.as_u64())
                            .map(|ms| format!(" ({ms}ms)"))
                            .unwrap_or_default();
                        println!("[{ts}] {name} {exit_str}{dur}  {}", cmd.trim());
                    }
                }
                return ExitCode::SUCCESS;
            }
            if last_assistant {
                let Some(text) = extract_last_assistant_text(&snap) else {
                    eprintln!(
                        "anix-agent session read: no assistant message found in session `{sid}`"
                    );
                    return ExitCode::FAILURE;
                };
                if as_json {
                    println!("{}", serde_json::json!({ "id": sid, "text": text }));
                } else {
                    println!("{text}");
                }
                return ExitCode::SUCCESS;
            }
            let title = snap.get("title").and_then(|v| v.as_str()).unwrap_or("");
            let cwd = snap.get("cwd").and_then(|v| v.as_str()).unwrap_or("");
            let items = snap
                .get("timeline")
                .and_then(|t| t.get("items"))
                .and_then(|a| a.as_array())
                .cloned()
                .unwrap_or_default();
            let total = snap
                .get("timeline")
                .and_then(|t| t.get("total_items"))
                .and_then(|v| v.as_u64())
                .unwrap_or(items.len() as u64);
            let node_tag = node.map(|n| format!("@{n}")).unwrap_or_default();
            println!(
                "◈ session {sid}{node_tag} — {title} ({cwd}) [{}/{} items]",
                items.len(),
                total
            );
            for item in &items {
                let kind = item.get("kind").and_then(|v| v.as_str()).unwrap_or("?");
                match kind {
                    "user_message" => {
                        let text = item.get("text").and_then(|v| v.as_str()).unwrap_or("");
                        println!("\n[user] {}", truncate_display(text.trim(), 600));
                    }
                    "assistant_message" => {
                        let text = item.get("text").and_then(|v| v.as_str()).unwrap_or("");
                        println!("\n[assistant] {}", truncate_display(text.trim(), 1200));
                    }
                    "tool_call" => {
                        let name = item.get("name").and_then(|v| v.as_str()).unwrap_or("tool");
                        let cmd = item.get("cmd").and_then(|v| v.as_str()).unwrap_or("");
                        let exit = item
                            .get("exit_code")
                            .and_then(|v| v.as_i64())
                            .map(|c| format!(" exit={c}"))
                            .unwrap_or_default();
                        println!(
                            "  [tool:{name}{exit}] {}",
                            truncate_display(cmd.trim(), 160)
                        );
                    }
                    "reasoning" => {
                        let text = item.get("text").and_then(|v| v.as_str()).unwrap_or("");
                        println!("  [reasoning] {}", truncate_display(text.trim(), 200));
                    }
                    "notice" => {
                        let text = item.get("text").and_then(|v| v.as_str()).unwrap_or("");
                        println!("  [notice] {}", truncate_display(text.trim(), 240));
                    }
                    _ => {}
                }
            }
            ExitCode::SUCCESS
        }
        Ok((status, body)) => {
            eprintln!("anix-agent session read failed (HTTP {status}): {body}");
            ExitCode::FAILURE
        }
        Err(err) => {
            eprintln!("anix-agent session read: {err}");
            ExitCode::FAILURE
        }
    }
}

fn read_cli_prompt_text(parts: &[String], read_stdin: bool) -> Result<String, String> {
    let mut arg_text = parts.join(" ");
    if read_stdin {
        use std::io::Read as _;
        let mut buf = String::new();
        std::io::stdin()
            .read_to_string(&mut buf)
            .map_err(|e| format!("failed reading --stdin: {e}"))?;
        let trimmed_stdin = buf.trim_end_matches('\n');
        if !trimmed_stdin.trim().is_empty() {
            if arg_text.trim().is_empty() {
                arg_text = trimmed_stdin.to_owned();
            } else {
                arg_text.push_str("\n\n");
                arg_text.push_str(trimmed_stdin);
            }
        }
    }
    if arg_text.trim().is_empty() {
        return Err("prompt text must not be empty (pass message arguments or `--stdin`)".into());
    }
    Ok(arg_text)
}

fn resolve_wf_tag(explicit: Option<&str>, env_key: &str) -> Option<String> {
    explicit
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .or_else(|| {
            std::env::var(env_key)
                .ok()
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty())
        })
}

fn exit_code_for_waited_turn(v: &serde_json::Value) -> ExitCode {
    if v.get("has_pending_approval")
        .and_then(serde_json::Value::as_bool)
        == Some(true)
        || v.get("has_pending_elicitation")
            .and_then(serde_json::Value::as_bool)
            == Some(true)
    {
        return ExitCode::from(75);
    }
    match v.get("status").and_then(serde_json::Value::as_str) {
        Some("running") => ExitCode::from(124),
        Some("error") => {
            let code = v
                .get("exit")
                .or_else(|| v.get("last_exit_code"))
                .and_then(serde_json::Value::as_i64)
                .unwrap_or(1);
            ExitCode::from(u8::try_from(code).unwrap_or(1).max(1))
        }
        _ => ExitCode::SUCCESS,
    }
}

fn load_output_schema_file(
    cmd_label: &str,
    path: Option<&Path>,
) -> Result<Option<serde_json::Value>, ExitCode> {
    let Some(path) = path else {
        return Ok(None);
    };
    let raw = match std::fs::read_to_string(path) {
        Ok(r) => r,
        Err(err) => {
            eprintln!(
                "{cmd_label}: failed reading `--output-schema` `{}`: {err}",
                path.display()
            );
            return Err(ExitCode::from(2));
        }
    };
    match serde_json::from_str::<serde_json::Value>(&raw) {
        Ok(val) => Ok(Some(val)),
        Err(err) => {
            eprintln!(
                "{cmd_label}: invalid JSON Schema in `{}`: {err}",
                path.display()
            );
            Err(ExitCode::from(2))
        }
    }
}

fn append_output_schema_contract(message: &str, schema: Option<&serde_json::Value>) -> String {
    let Some(schema) = schema else {
        return message.to_owned();
    };
    let compact = serde_json::to_string(schema).unwrap_or_default();
    format!(
        "{message}\n\n[Output Schema Contract]\nReturn ONLY a single valid JSON value matching this JSON Schema (no prose or markdown outside the JSON):\n{compact}"
    )
}

fn enforce_output_schema_with_repair<F>(
    cmd_label: &str,
    schema: &serde_json::Value,
    mut body: String,
    mut parsed_resp: serde_json::Value,
    as_json: bool,
    clean_mid: Option<&str>,
    send_repair: F,
) -> ExitCode
where
    F: FnOnce(&str, Option<&str>) -> Result<(u16, String), String>,
{
    let initial_exit = exit_code_for_waited_turn(&parsed_resp);
    if initial_exit != ExitCode::SUCCESS {
        if as_json {
            println!("{body}");
        } else {
            eprintln!("{cmd_label}: turn did not complete cleanly before schema validation");
        }
        return initial_exit;
    }

    let validate_reply = |resp: &serde_json::Value| -> Result<serde_json::Value, String> {
        let reply = resp
            .get("final_text")
            .or_else(|| resp.get("summary"))
            .and_then(serde_json::Value::as_str)
            .unwrap_or("");
        let json_val = extract_json_from_reply(reply)?;
        validate_json_against_schema(&json_val, schema, "$")?;
        Ok(json_val)
    };

    let validated = match validate_reply(&parsed_resp) {
        Ok(val) => Ok(val),
        Err(first_err) => {
            let repair_prompt = format!(
                "Your previous response did not satisfy the required JSON Schema: {first_err}\n\
                 Reply ONLY with a corrected valid JSON value matching the schema (no markdown fences or commentary)."
            );
            let repair_mid = clean_mid.map(|m| format!("{m}:schema-repair-1"));
            match send_repair(&repair_prompt, repair_mid.as_deref()) {
                Ok((200, repair_body)) => {
                    body = repair_body;
                    if let Ok(v) = serde_json::from_str::<serde_json::Value>(&body) {
                        parsed_resp = v;
                        let r_exit = exit_code_for_waited_turn(&parsed_resp);
                        if r_exit != ExitCode::SUCCESS {
                            if as_json {
                                println!("{body}");
                            }
                            return r_exit;
                        }
                        validate_reply(&parsed_resp)
                    } else {
                        Err("repair turn returned non-JSON response envelope".to_owned())
                    }
                }
                Ok((st, err_body)) => Err(format!("repair turn HTTP {st}: {err_body}")),
                Err(err) => Err(format!("repair turn failed: {err}")),
            }
        }
    };

    match validated {
        Ok(structured) => {
            if as_json {
                if let Some(obj) = parsed_resp.as_object_mut() {
                    obj.insert("structured_output".to_owned(), structured);
                }
                println!("{}", serde_json::to_string(&parsed_resp).unwrap_or(body));
            } else {
                println!("{}", serde_json::to_string(&structured).unwrap_or_default());
            }
            ExitCode::SUCCESS
        }
        Err(err) => {
            if as_json {
                if let Some(obj) = parsed_resp.as_object_mut() {
                    obj.insert("schema_error".to_owned(), serde_json::json!(err));
                }
                println!("{}", serde_json::to_string(&parsed_resp).unwrap_or(body));
            } else {
                eprintln!("{cmd_label}: --output-schema validation failed: {err}");
            }
            ExitCode::from(2)
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn run_session_send(
    web_sock: &Path,
    node: Option<&str>,
    raw_id: &str,
    notify: bool,
    title: Option<&str>,
    from_override: Option<&str>,
    hop: u8,
    steer: bool,
    wait: Option<u64>,
    message_id: Option<&str>,
    run_id: Option<&str>,
    step_key: Option<&str>,
    output_schema_path: Option<&Path>,
    print_final: bool,
    as_json: bool,
    message: &str,
) -> ExitCode {
    let parsed_schema = match load_output_schema_file("anix-agent session send", output_schema_path)
    {
        Ok(s) => s,
        Err(code) => return code,
    };

    let sid = match resolve_session_id_prefix(web_sock, node, raw_id) {
        Ok(id) => id,
        Err(err) => {
            eprintln!("anix-agent session send: {err}");
            return ExitCode::FAILURE;
        }
    };
    let env_self = std::env::var("ANIX_SESSION_ID")
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty());
    if node.is_none() && !notify && env_self.as_deref() == Some(sid.as_str()) {
        eprintln!(
            "anix-agent session send: refusing to send a prompt to own session `{sid}` (use `--notify` to post a notification)"
        );
        return ExitCode::FAILURE;
    }
    let from_session = from_override
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .or(env_self);
    // `--output-schema` and `--print-final` always require waiting for the final reply.
    let needs_wait = parsed_schema.is_some() || print_final;
    if needs_wait && wait == Some(0) {
        eprintln!(
            "anix-agent session send: `--wait 0` cannot be combined with `--output-schema` or `--print-final`"
        );
        return ExitCode::from(2);
    }
    let wait_s = wait
        .or_else(|| needs_wait.then_some(300))
        .filter(|&s| s > 0)
        .map(|s| s.clamp(1, 1800));
    let wf_run_id = resolve_wf_tag(run_id, "ANIX_WF_RUN_ID");
    let wf_step_key = resolve_wf_tag(step_key, "ANIX_WF_STEP_KEY");
    let clean_mid = message_id
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);

    let effective_message = append_output_schema_contract(message, parsed_schema.as_ref());

    let send_turn = |text: &str, mid: Option<&str>| -> Result<(u16, String), String> {
        let payload = serde_json::json!({
            "text": text,
            "from_session": from_session,
            "title": title,
            "notify": notify,
            "hop": hop,
            "delivery": if steer { "steer" } else { "queue" },
            "wait_s": wait_s,
            "message_id": mid,
            "workflow_run_id": wf_run_id,
            "workflow_step_key": wf_step_key,
        })
        .to_string();
        let path = format!("{}/api/sessions/{sid}/send", session_api_prefix(node));
        let ipc_timeout = wait_s.map_or(15, |s| s.saturating_add(30));
        local_web_ipc_json_timeout(web_sock, "POST", &path, Some(&payload), ipc_timeout)
    };

    let (status, body) = match send_turn(&effective_message, clean_mid.as_deref()) {
        Ok(r) => r,
        Err(err) => {
            eprintln!("anix-agent session send: {err}");
            return ExitCode::FAILURE;
        }
    };
    if status != 200 {
        if as_json {
            println!("{body}");
        } else {
            eprintln!("anix-agent session send failed (HTTP {status}): {body}");
        }
        return if status == 409 {
            ExitCode::from(2)
        } else {
            ExitCode::FAILURE
        };
    }

    if wait_s.is_none() {
        println!("{body}");
        return ExitCode::SUCCESS;
    }

    let parsed_resp = match serde_json::from_str::<serde_json::Value>(&body) {
        Ok(v) => v,
        Err(_) => {
            println!("{body}");
            return ExitCode::SUCCESS;
        }
    };

    // Enforce `--output-schema` when the turn finished cleanly, with up to 1 automatic repair turn.
    if let Some(ref schema) = parsed_schema {
        return enforce_output_schema_with_repair(
            "anix-agent session send",
            schema,
            body,
            parsed_resp,
            as_json,
            clean_mid.as_deref(),
            send_turn,
        );
    }

    if as_json {
        println!("{body}");
        return exit_code_for_waited_turn(&parsed_resp);
    }
    if let Some(reply) = parsed_resp
        .get("final_text")
        .or_else(|| parsed_resp.get("summary"))
        .and_then(serde_json::Value::as_str)
        && !reply.is_empty()
    {
        println!("{reply}");
    } else if parsed_resp
        .get("status")
        .and_then(serde_json::Value::as_str)
        == Some("running")
    {
        eprintln!("anix-agent session send: timed out waiting for session `{sid}`");
    } else if parsed_resp
        .get("has_pending_approval")
        .and_then(serde_json::Value::as_bool)
        == Some(true)
    {
        eprintln!("anix-agent session send: session `{sid}` is waiting for human approval");
    }
    exit_code_for_waited_turn(&parsed_resp)
}

/// Extract a JSON value from an assistant reply (accepting bare JSON or a fenced ```json block).
fn extract_json_from_reply(raw: &str) -> Result<serde_json::Value, String> {
    let trimmed = raw.trim();
    if let Ok(val) = serde_json::from_str::<serde_json::Value>(trimmed) {
        return Ok(val);
    }
    if let Some(start) = trimmed.find("```") {
        let after = &trimmed[start + 3..];
        let body_start = after.find('\n').map(|i| i + 1).unwrap_or(0);
        let rest = &after[body_start..];
        if let Some(end) = rest.find("```") {
            let candidate = rest[..end].trim();
            if let Ok(val) = serde_json::from_str::<serde_json::Value>(candidate) {
                return Ok(val);
            }
        }
    }
    // Fallback: locate outermost `{...}` or `[...]`.
    if let (Some(a), Some(b)) = (trimmed.find('{'), trimmed.rfind('}'))
        && a < b
        && let Ok(val) = serde_json::from_str::<serde_json::Value>(&trimmed[a..=b])
    {
        return Ok(val);
    }
    if let (Some(a), Some(b)) = (trimmed.find('['), trimmed.rfind(']'))
        && a < b
        && let Ok(val) = serde_json::from_str::<serde_json::Value>(&trimmed[a..=b])
    {
        return Ok(val);
    }
    Err("reply did not contain valid JSON".to_owned())
}

/// Pure-Rust JSON Schema validator covering `type`, `required`, `properties`, `items`, `enum`,
/// `const`, `minLength`/`maxLength`, and `minimum`/`maximum` (zero extra crates).
fn validate_json_against_schema(
    value: &serde_json::Value,
    schema: &serde_json::Value,
    path: &str,
) -> Result<(), String> {
    let Some(obj) = schema.as_object() else {
        return Ok(());
    };
    if let Some(expected_const) = obj.get("const")
        && value != expected_const
    {
        return Err(format!("{path}: expected constant {expected_const}"));
    }
    if let Some(allowed) = obj.get("enum").and_then(serde_json::Value::as_array)
        && !allowed.iter().any(|v| v == value)
    {
        return Err(format!("{path}: value {value} is not in allowed enum"));
    }
    if let Some(ty) = obj.get("type") {
        let types: Vec<&str> = match ty {
            serde_json::Value::String(s) => vec![s.as_str()],
            serde_json::Value::Array(arr) => arr.iter().filter_map(|v| v.as_str()).collect(),
            _ => Vec::new(),
        };
        if !types.is_empty() && !types.iter().any(|t| json_matches_type(value, t)) {
            return Err(format!(
                "{path}: expected type {:?}, got {}",
                types,
                json_type_name(value)
            ));
        }
    }
    if let Some(s) = value.as_str() {
        let len = s.chars().count();
        if let Some(min_l) = obj.get("minLength").and_then(serde_json::Value::as_u64)
            && (len as u64) < min_l
        {
            return Err(format!("{path}: string length {len} < minLength {min_l}"));
        }
        if let Some(max_l) = obj.get("maxLength").and_then(serde_json::Value::as_u64)
            && (len as u64) > max_l
        {
            return Err(format!("{path}: string length {len} > maxLength {max_l}"));
        }
    }
    if let Some(num) = value.as_f64() {
        if let Some(min_v) = obj.get("minimum").and_then(serde_json::Value::as_f64)
            && num < min_v
        {
            return Err(format!("{path}: number {num} < minimum {min_v}"));
        }
        if let Some(max_v) = obj.get("maximum").and_then(serde_json::Value::as_f64)
            && num > max_v
        {
            return Err(format!("{path}: number {num} > maximum {max_v}"));
        }
    }
    if let Some(map) = value.as_object() {
        if let Some(req) = obj.get("required").and_then(serde_json::Value::as_array) {
            for r in req.iter().filter_map(|v| v.as_str()) {
                if !map.contains_key(r) {
                    return Err(format!("{path}: missing required property `{r}`"));
                }
            }
        }
        if let Some(props) = obj.get("properties").and_then(serde_json::Value::as_object) {
            for (k, prop_schema) in props {
                if let Some(child_val) = map.get(k) {
                    validate_json_against_schema(child_val, prop_schema, &format!("{path}.{k}"))?;
                }
            }
        }
    }
    if let Some(arr) = value.as_array()
        && let Some(item_schema) = obj.get("items")
    {
        for (i, item) in arr.iter().enumerate() {
            validate_json_against_schema(item, item_schema, &format!("{path}[{i}]"))?;
        }
    }
    Ok(())
}

fn json_matches_type(value: &serde_json::Value, ty: &str) -> bool {
    match ty {
        "null" => value.is_null(),
        "boolean" => value.is_boolean(),
        "string" => value.is_string(),
        "array" => value.is_array(),
        "object" => value.is_object(),
        "number" => value.is_number(),
        "integer" => {
            value.as_i64().is_some()
                || value.as_u64().is_some()
                || value.as_f64().is_some_and(|f| f.fract() == 0.0)
        }
        _ => true,
    }
}

fn json_type_name(value: &serde_json::Value) -> &'static str {
    match value {
        serde_json::Value::Null => "null",
        serde_json::Value::Bool(_) => "boolean",
        serde_json::Value::Number(_) => "number",
        serde_json::Value::String(_) => "string",
        serde_json::Value::Array(_) => "array",
        serde_json::Value::Object(_) => "object",
    }
}

#[allow(clippy::too_many_arguments)]
fn run_session_create(
    web_sock: &Path,
    node: Option<&str>,
    profile: &str,
    cwd: Option<&str>,
    workspace: &str,
    policy: &str,
    model: Option<&str>,
    effort: Option<&str>,
    parent: Option<&str>,
    no_parent: bool,
    title: Option<&str>,
    wait: Option<u64>,
    message_id: Option<&str>,
    run_id: Option<&str>,
    step_key: Option<&str>,
    output_schema_path: Option<&Path>,
    print_final: bool,
    as_json: bool,
    task: &str,
) -> ExitCode {
    let parsed_schema =
        match load_output_schema_file("anix-agent session create", output_schema_path) {
            Ok(s) => s,
            Err(code) => return code,
        };
    let needs_wait = parsed_schema.is_some() || print_final;
    if needs_wait && wait == Some(0) {
        eprintln!(
            "anix-agent session create: `--wait 0` cannot be combined with `--output-schema` or `--print-final`"
        );
        return ExitCode::from(2);
    }
    let wait_s = match wait {
        Some(0) => 0,
        Some(s) => s.clamp(1, 1800),
        None if needs_wait => 300,
        None => 45,
    };

    let resolved_cwd = cwd
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .or_else(|| {
            node.is_none()
                .then(|| {
                    std::env::current_dir()
                        .ok()
                        .map(|p| p.display().to_string())
                })
                .flatten()
        });
    if node.is_some()
        && resolved_cwd.is_none()
        && workbench_proto::policy_for_acp_mode(policy) != workbench_proto::ApprovalPolicy::Plan
    {
        eprintln!(
            "anix-agent session create: remote writable session (`--node` with `--policy {policy}`) requires explicit `--cwd <path>` on the target machine"
        );
        return ExitCode::FAILURE;
    }
    let wf_run_id = resolve_wf_tag(run_id, "ANIX_WF_RUN_ID");
    let wf_step_key = resolve_wf_tag(step_key, "ANIX_WF_STEP_KEY");
    let explicit_parent = parent.map(str::trim);
    let explicit_none =
        explicit_parent.is_some_and(|p| p.is_empty() || p.eq_ignore_ascii_case("none"));
    let effective_no_parent =
        no_parent || explicit_none || (wf_run_id.is_some() && explicit_parent.is_none());
    let resolved_parent = if effective_no_parent {
        None
    } else {
        explicit_parent
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .or_else(|| {
                std::env::var("ANIX_SESSION_ID")
                    .ok()
                    .map(|s| s.trim().to_owned())
                    .filter(|s| !s.is_empty())
            })
    };
    let clean_mid = message_id
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let effective_task = append_output_schema_contract(task, parsed_schema.as_ref());
    let payload = serde_json::json!({
        "profile": profile,
        "task": effective_task,
        "cwd": resolved_cwd,
        "workspace": workspace,
        "policy": policy,
        "model": model,
        "effort": effort,
        "parent_session_id": resolved_parent,
        "no_parent": effective_no_parent,
        "delegated_by": "cli:session",
        "title": title,
        "wait_s": wait_s,
        "message_id": clean_mid,
        "workflow_run_id": wf_run_id,
        "workflow_step_key": wf_step_key,
    })
    .to_string();
    let path = format!("{}/api/sessions/delegate", session_api_prefix(node));
    match local_web_ipc_json_timeout(web_sock, "POST", &path, Some(&payload), wait_s + 30) {
        Ok((status, body)) if status < 300 => {
            let parsed = serde_json::from_str::<serde_json::Value>(&body).ok();
            if let (Some(schema), Some(parsed_resp)) = (parsed_schema.as_ref(), parsed.clone()) {
                let created_sid = parsed_resp
                    .get("id")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                return enforce_output_schema_with_repair(
                    "anix-agent session create",
                    schema,
                    body,
                    parsed_resp,
                    as_json,
                    clean_mid.as_deref(),
                    |repair_prompt, repair_mid| {
                        if created_sid.is_empty() {
                            return Err("created response missing session `id`".to_owned());
                        }
                        let repair_payload = serde_json::json!({
                            "text": repair_prompt,
                            "delivery": "queue",
                            "wait_s": wait_s.max(1),
                            "message_id": repair_mid,
                            "workflow_run_id": wf_run_id,
                            "workflow_step_key": wf_step_key,
                        })
                        .to_string();
                        let send_path = format!(
                            "{}/api/sessions/{created_sid}/send",
                            session_api_prefix(node)
                        );
                        local_web_ipc_json_timeout(
                            web_sock,
                            "POST",
                            &send_path,
                            Some(&repair_payload),
                            wait_s.saturating_add(30),
                        )
                    },
                );
            }

            if print_final && !as_json {
                let Some(v) = parsed else {
                    eprintln!("anix-agent session create: invalid JSON response");
                    return ExitCode::FAILURE;
                };
                let turn_exit = exit_code_for_waited_turn(&v);
                if turn_exit != ExitCode::SUCCESS {
                    let id = v.get("id").and_then(|x| x.as_str()).unwrap_or("?");
                    let st = v.get("status").and_then(|x| x.as_str()).unwrap_or("?");
                    eprintln!(
                        "anix-agent session create: session `{id}` did not finish cleanly (status={st})"
                    );
                    return turn_exit;
                }
                if let Some(reply) = v
                    .get("final_text")
                    .or_else(|| v.get("summary"))
                    .and_then(serde_json::Value::as_str)
                    && !reply.is_empty()
                {
                    println!("{reply}");
                    return ExitCode::SUCCESS;
                }
                eprintln!("anix-agent session create: session finished with empty assistant reply");
                return ExitCode::FAILURE;
            }

            if as_json {
                println!("{body}");
            } else if let Some(ref v) = parsed {
                let id = v.get("id").and_then(|x| x.as_str()).unwrap_or("?");
                let st = v.get("status").and_then(|x| x.as_str()).unwrap_or("?");
                println!("◈ session {id} ({profile}, status={st})");
                if let Some(summary) = v
                    .get("final_text")
                    .or_else(|| v.get("summary"))
                    .and_then(|x| x.as_str())
                {
                    println!("\n{summary}");
                }
            } else {
                println!("{body}");
            }
            if wait_s > 0
                && let Some(ref v) = parsed
            {
                return exit_code_for_waited_turn(v);
            }
            ExitCode::SUCCESS
        }
        Ok((status, body)) => {
            eprintln!("anix-agent session create: HTTP {status}: {}", body.trim());
            ExitCode::FAILURE
        }
        Err(err) => {
            eprintln!("anix-agent session create: {err}");
            ExitCode::FAILURE
        }
    }
}

fn run_session_wait(
    web_sock: &Path,
    node: Option<&str>,
    raw_id: &str,
    timeout: u64,
    as_json: bool,
) -> ExitCode {
    let sid = match resolve_session_id_prefix(web_sock, node, raw_id) {
        Ok(id) => id,
        Err(err) => {
            eprintln!("anix-agent session wait: {err}");
            return ExitCode::FAILURE;
        }
    };
    let timeout_s = timeout.clamp(1, 1800);
    let payload = serde_json::json!({ "timeout_s": timeout_s }).to_string();
    let path = format!("{}/api/sessions/{sid}/wait", session_api_prefix(node));
    match local_web_ipc_json_timeout(web_sock, "POST", &path, Some(&payload), timeout_s + 25) {
        Ok((status, body)) if status < 300 => {
            if as_json {
                println!("{body}");
            } else if let Ok(v) = serde_json::from_str::<serde_json::Value>(&body) {
                let st = v.get("status").and_then(|x| x.as_str()).unwrap_or("?");
                println!("◈ session {sid} (status={st})");
                if let Some(summary) = v.get("summary").and_then(|x| x.as_str()) {
                    println!("\n{summary}");
                }
            } else {
                println!("{body}");
            }
            if let Ok(v) = serde_json::from_str::<serde_json::Value>(&body) {
                return exit_code_for_waited_turn(&v);
            }
            ExitCode::SUCCESS
        }
        Ok((status, body)) => {
            eprintln!("anix-agent session wait: HTTP {status}: {}", body.trim());
            ExitCode::FAILURE
        }
        Err(err) => {
            eprintln!("anix-agent session wait: {err}");
            ExitCode::FAILURE
        }
    }
}

fn run_session_cancel(
    web_sock: &Path,
    node: Option<&str>,
    raw_id: &str,
    as_json: bool,
) -> ExitCode {
    let sid = match resolve_session_id_prefix(web_sock, node, raw_id) {
        Ok(id) => id,
        Err(err) => {
            eprintln!("anix-agent session cancel: {err}");
            return ExitCode::FAILURE;
        }
    };
    let path = format!("{}/api/sessions/{sid}/cancel", session_api_prefix(node));
    match local_web_ipc_json(web_sock, "POST", &path, None) {
        Ok((status, body)) if status < 300 => {
            if as_json {
                println!("{body}");
            } else {
                println!("◈ cancelled session {sid}");
            }
            ExitCode::SUCCESS
        }
        Ok((status, body)) => {
            eprintln!("anix-agent session cancel: HTTP {status}: {}", body.trim());
            ExitCode::FAILURE
        }
        Err(err) => {
            eprintln!("anix-agent session cancel: {err}");
            ExitCode::FAILURE
        }
    }
}

fn run_session_fork(
    web_sock: &Path,
    node: Option<&str>,
    raw_id: &str,
    leaf_id: Option<u64>,
    title: Option<&str>,
    as_json: bool,
) -> ExitCode {
    let sid = match resolve_session_id_prefix(web_sock, node, raw_id) {
        Ok(id) => id,
        Err(err) => {
            eprintln!("anix-agent session fork: {err}");
            return ExitCode::FAILURE;
        }
    };
    let payload = serde_json::json!({
        "leaf_id": leaf_id,
        "title": title,
    })
    .to_string();
    let path = format!("{}/api/sessions/{sid}/fork", session_api_prefix(node));
    match local_web_ipc_json(web_sock, "POST", &path, Some(&payload)) {
        Ok((status, body)) if status < 300 => {
            if as_json {
                println!("{body}");
            } else if let Ok(v) = serde_json::from_str::<serde_json::Value>(&body)
                && let Some(new_id) = v.get("id").and_then(serde_json::Value::as_str)
            {
                println!("{new_id}");
            } else {
                println!("{body}");
            }
            ExitCode::SUCCESS
        }
        Ok((status, body)) => {
            eprintln!("anix-agent session fork: HTTP {status}: {}", body.trim());
            ExitCode::FAILURE
        }
        Err(err) => {
            eprintln!("anix-agent session fork: {err}");
            ExitCode::FAILURE
        }
    }
}

pub(crate) fn local_web_ipc_json(
    web_sock: &Path,
    method: &str,
    path: &str,
    body: Option<&str>,
) -> Result<(u16, String), String> {
    local_web_ipc_json_timeout(web_sock, method, path, body, 15)
}

fn local_web_ipc_json_timeout(
    web_sock: &Path,
    method: &str,
    path: &str,
    body: Option<&str>,
    timeout_secs: u64,
) -> Result<(u16, String), String> {
    workbench_proto::local_http_ipc_json(
        web_sock,
        method,
        path,
        body,
        Duration::from_secs(timeout_secs),
    )
    .map_err(|err| match err {
        workbench_proto::LocalIpcError::Connect(msg) => {
            format!("{msg}; is `anix-agent daemon` or `anix-agent web` running?")
        }
        other => other.to_string(),
    })
}

fn run_web_approve(host_sock: &Path, code: &str, label: Option<&str>) -> ExitCode {
    let web_sock = HostClient::web_socket_path(host_sock);
    let payload = serde_json::json!({ "code": code, "label": label }).to_string();
    match local_web_ipc_json(&web_sock, "POST", "/api/auth/approve", Some(&payload)) {
        Ok((200, body)) => {
            if let Ok(v) = serde_json::from_str::<serde_json::Value>(&body)
                && let Some(sess) = v.get("session")
            {
                let sid = sess
                    .get("session_id")
                    .and_then(|s| s.as_str())
                    .unwrap_or("?");
                let lbl = sess
                    .get("label")
                    .and_then(|s| s.as_str())
                    .unwrap_or("Browser");
                println!("◈ approved browser pairing code `{code}`");
                println!("  session: {sid} ({lbl})");
                println!("  cookie:  HttpOnly; SameSite=Strict (auto-signed in on browser)");
                return ExitCode::SUCCESS;
            }
            println!("◈ approved browser pairing code `{code}`");
            ExitCode::SUCCESS
        }
        Ok((status, body)) => {
            eprintln!("anix-agent web approve failed (HTTP {status}): {body}");
            ExitCode::FAILURE
        }
        Err(err) => {
            eprintln!("anix-agent web approve: {err}");
            ExitCode::FAILURE
        }
    }
}

fn run_web_login(host_sock: &Path, label: Option<&str>) -> ExitCode {
    let web_sock = HostClient::web_socket_path(host_sock);
    let payload = serde_json::json!({ "label": label }).to_string();
    match local_web_ipc_json(&web_sock, "POST", "/api/auth/login-ticket", Some(&payload)) {
        Ok((200, body)) => {
            let Ok(v) = serde_json::from_str::<serde_json::Value>(&body) else {
                eprintln!("anix-agent web login: invalid response JSON");
                return ExitCode::FAILURE;
            };
            let Some(code) = v.get("code").and_then(|s| s.as_str()) else {
                eprintln!("anix-agent web login: missing code in response");
                return ExitCode::FAILURE;
            };
            let base_url = service::read_live_web_state(host_sock)
                .map(|st| st.url.trim_end_matches('/').to_owned())
                .unwrap_or_else(|| "http://127.0.0.1:3777".to_owned());
            let clean_base = base_url
                .split('?')
                .next()
                .unwrap_or(&base_url)
                .trim_end_matches('/');
            println!("◈ one-time browser login link (valid 2m, single-use, sets HttpOnly cookie):");
            println!("  {clean_base}/auth/redeem?code={code}");
            ExitCode::SUCCESS
        }
        Ok((status, body)) => {
            eprintln!("anix-agent web login failed (HTTP {status}): {body}");
            ExitCode::FAILURE
        }
        Err(err) => {
            eprintln!("anix-agent web login: {err}");
            ExitCode::FAILURE
        }
    }
}

fn run_web_sessions(host_sock: &Path, action: Option<&WebSessionsAction>) -> ExitCode {
    let web_sock = HostClient::web_socket_path(host_sock);
    if let Some(WebSessionsAction::Revoke { session_id }) = action {
        let path = format!("/api/auth/sessions/{session_id}");
        return match local_web_ipc_json(&web_sock, "DELETE", &path, None) {
            Ok((200, body)) => {
                let removed = serde_json::from_str::<serde_json::Value>(&body)
                    .ok()
                    .and_then(|v| v.get("removed").and_then(|n| n.as_u64()))
                    .unwrap_or(0);
                println!("◈ revoked {removed} browser session(s) (`{session_id}`)");
                ExitCode::SUCCESS
            }
            Ok((status, body)) => {
                eprintln!("anix-agent web sessions revoke failed (HTTP {status}): {body}");
                ExitCode::FAILURE
            }
            Err(err) => {
                eprintln!("anix-agent web sessions revoke: {err}");
                ExitCode::FAILURE
            }
        };
    }

    match local_web_ipc_json(&web_sock, "GET", "/api/auth/sessions", None) {
        Ok((200, body)) => {
            let Ok(v) = serde_json::from_str::<serde_json::Value>(&body) else {
                eprintln!("anix-agent web sessions: invalid JSON");
                return ExitCode::FAILURE;
            };
            let sessions = v
                .get("sessions")
                .and_then(|a| a.as_array())
                .cloned()
                .unwrap_or_default();
            let pending = v
                .get("pending_pairings")
                .and_then(|a| a.as_array())
                .cloned()
                .unwrap_or_default();
            println!("◈ active WebUI browser sessions ({}):", sessions.len());
            for s in &sessions {
                let id = s.get("session_id").and_then(|x| x.as_str()).unwrap_or("?");
                let lbl = s.get("label").and_then(|x| x.as_str()).unwrap_or("Browser");
                println!("  - {id:<22} {lbl}");
            }
            if !pending.is_empty() {
                println!();
                println!("  pending pairing codes ({}):", pending.len());
                for p in &pending {
                    let code = p.get("code").and_then(|x| x.as_str()).unwrap_or("?");
                    println!("  - {code}   (approve with: `anix-agent web approve {code}`)");
                }
            }
            if !sessions.is_empty() {
                println!();
                println!(
                    "  tip: revoke a browser with `anix-agent web sessions revoke <session_id|all>`"
                );
            }
            ExitCode::SUCCESS
        }
        Ok((status, body)) => {
            eprintln!("anix-agent web sessions failed (HTTP {status}): {body}");
            ExitCode::FAILURE
        }
        Err(err) => {
            eprintln!("anix-agent web sessions: {err}");
            ExitCode::FAILURE
        }
    }
}

fn format_web_url(local_addr: SocketAddr) -> String {
    let display_host = if local_addr.ip().is_unspecified() {
        "127.0.0.1".to_owned()
    } else {
        local_addr.ip().to_string()
    };
    // Never embed secrets in `?token=` URLs!
    format!("http://{display_host}:{}/", local_addr.port())
}

const GRACEFUL_SHUTDOWN_DRAIN_TIMEOUT: Duration = Duration::from_millis(1200);

/// Run `axum::serve` until `shutdown` fires, then allow up to `drain_timeout` for in-flight
/// HTTP requests to finish before dropping long-lived SSE/WebSocket connections so
/// `daemon stop/restart` and `web stop/restart` never hang indefinitely.
async fn serve_with_bounded_shutdown<L>(
    listener: L,
    app: axum::Router,
    shutdown: impl std::future::Future<Output = ()> + Send + 'static,
    drain_timeout: Duration,
) -> io::Result<()>
where
    L: axum::serve::Listener + Send + 'static,
    L::Addr: std::fmt::Debug + Send,
{
    let trigger = Arc::new(tokio::sync::Notify::new());
    let wait_trigger = Arc::clone(&trigger);
    let mut server_handle = tokio::spawn(async move {
        axum::serve(listener, app)
            .with_graceful_shutdown(async move {
                wait_trigger.notified().await;
            })
            .await
    });

    tokio::select! {
        res = &mut server_handle => {
            return match res {
                Ok(inner) => inner,
                Err(_) => Ok(()),
            };
        }
        () = shutdown => {
            trigger.notify_waiters();
        }
    }

    match tokio::time::timeout(drain_timeout, &mut server_handle).await {
        Ok(Ok(inner)) => inner,
        Ok(Err(_)) => Ok(()),
        Err(_) => {
            server_handle.abort();
            Ok(())
        }
    }
}

async fn run_server(cli: WebCliArgs) -> Result<(), Box<dyn std::error::Error>> {
    let host_sock_path = cli
        .socket
        .clone()
        .unwrap_or_else(HostClient::default_socket_path);

    let spec = if cli.service {
        service::redirect_service_stdio_to_log(&service::web_log_path(&host_sock_path));
        service::resolve_effective_web_spec(
            &host_sock_path,
            cli.bind,
            cli.no_auth,
            cli.dev_ui.clone(),
        )
    } else {
        service::WebServiceSpec {
            bind: cli.bind.unwrap_or_else(default_web_bind_addr),
            sock_path: host_sock_path.clone(),
            no_auth: cli.no_auth,
            dev_ui: cli.dev_ui.clone(),
        }
    };

    let is_loopback = spec.bind.ip().is_loopback();
    let auth_required = !spec.no_auth && !is_loopback;
    let web_auth = Arc::new(WebAuthManager::open(Some(web_sessions_path(
        &host_sock_path,
    ))));

    // `anix-agent web` is always a stateless HTTP/WS gateway backed by `anix-agent daemon`
    // (which owns `host.sock`, `host.web.sock`, workers, and the Hive gateway).
    // Auto-start the daemon transparently if it is not running yet.
    let web_sock = HostClient::web_socket_path(&host_sock_path);
    if !is_web_socket_alive(&web_sock).await {
        let hp = host_sock_path.clone();
        let start_res = tokio::task::spawn_blocking(move || service::start_daemon(&hp)).await?;
        if let Err(err) = start_res {
            return Err(format!("failed starting upstream host daemon: {err}").into());
        }
        if !is_web_socket_alive(&web_sock).await {
            return Err(format!(
                "upstream host daemon did not expose web IPC socket at {}",
                web_sock.display()
            )
            .into());
        }
    }

    run_web_proxy(&spec, &host_sock_path, &web_sock, auth_required, web_auth).await
}

async fn run_web_proxy(
    spec: &service::WebServiceSpec,
    host_sock: &Path,
    web_sock: &Path,
    auth_required: bool,
    web_auth: Arc<WebAuthManager>,
) -> Result<(), Box<dyn std::error::Error>> {
    let listener = tokio::net::TcpListener::bind(spec.bind).await?;
    let local_addr = listener.local_addr()?;

    let default_pinned_nav = std::env::var(workbench_core::config::ENV_WEB_DEFAULT_PINNED_NAV)
        .ok()
        .map(|raw| workbench_core::config::parse_default_pinned_nav_csv(&raw));
    let app = build_proxy_router(ProxyState {
        web_sock: web_sock.to_path_buf(),
        auth_required,
        web_auth,
        dev_ui_dir: spec.dev_ui.clone(),
        default_pinned_nav,
    });

    print_web_banner(local_addr, auth_required, host_sock, spec.dev_ui.as_deref());

    let same_port_siblings = service::write_web_runtime_state(
        host_sock,
        &service::WebRuntimeState {
            pid: std::process::id(),
            bind: local_addr.to_string(),
            url: format_web_url(local_addr),
            auth_enabled: auth_required,
            socket: Some(host_sock.display().to_string()),
            siblings: Vec::new(),
        },
    );
    for sib in same_port_siblings {
        eprintln!(
            "  warning: sibling `anix-agent web` pid={} is also listening on {} (same port {}); \
             run `anix-agent web restart` to avoid LAN/localhost clients hitting a stale UI",
            sib.pid,
            sib.bind,
            local_addr.port()
        );
    }

    serve_with_bounded_shutdown(
        listener,
        app,
        async move {
            shutdown_signal().await;
            eprintln!("\n◈ anix-agent web detaching from host daemon...");
        },
        GRACEFUL_SHUTDOWN_DRAIN_TIMEOUT,
    )
    .await?;

    service::clear_web_runtime_state_if_owned(host_sock);
    Ok(())
}

/// Start the embedded node-local Hive gateway + declarative `HiveReconciler` inside `anix-agent daemon`.
///
/// - When no `hive.toml` exists, runs in zero-port local-only mode (`<state_dir>/hive/inbox`).
/// - When `hive.toml` exists, loads `relay`, `token`, `listen`, `advertise`, `seeds`, `labels`,
///   `taints`, and continuously reconciles `[[deployment]]` specs (including Scale-to-Zero).
fn start_embedded_daemon_hive(
    engine: &WorkbenchEngine,
    state_dir: &Path,
    shutdown: &Arc<AtomicBool>,
) -> Option<(HiveWebState, Vec<thread::JoinHandle<()>>)> {
    let default_cfg_path = resolve_default_config_path();
    let loaded_cfg = if default_cfg_path.is_file() {
        match HiveStackConfig::load(&default_cfg_path) {
            Ok(cfg) => Some(cfg),
            Err(err) => {
                eprintln!(
                    "  warn: failed loading `{}` ({err}); falling back to local-only Hive",
                    default_cfg_path.display()
                );
                None
            }
        }
    } else {
        None
    };

    let (daemon_cfg, hive_state_root) = if let Some(ref cfg) = loaded_cfg {
        (cfg.to_daemon_config(), cfg.resolved_state_dir())
    } else {
        let hive_root = state_dir.join("hive");
        let inbox_dir = hive_root.join("inbox");
        let node_id = std::env::var("HOSTNAME")
            .or_else(|_| std::env::var("COMPUTERNAME"))
            .ok()
            .filter(|s| !s.trim().is_empty())
            .or_else(|| {
                std::process::Command::new("hostname")
                    .output()
                    .ok()
                    .filter(|o| o.status.success())
                    .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_owned())
            })
            .map(|s| s.split('.').next().unwrap_or(&s).to_ascii_lowercase())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "local-hive".to_owned());
        (
            DaemonConfig {
                node_id,
                inbox_dir,
                ..Default::default()
            },
            hive_root,
        )
    };

    let gateway_inbox = daemon_cfg.inbox_dir.clone();
    let gw_node_id = daemon_cfg.node_id.clone();
    let mut gw = match HiveGateway::open(daemon_cfg) {
        Ok(gw) => gw,
        Err(err) => {
            eprintln!("  warn: embedded Hive unavailable ({err})");
            return None;
        }
    };
    let mesh_shared = gw.mesh_shared()?;
    engine.attach_hive(Arc::clone(&mesh_shared), gateway_inbox.clone());

    // Builtin spawner capability (`cap://spawn.<node_id>` / `cap://spawn.agent`) is enabled by
    // default inside `anix-agent daemon` even without `hive.toml` (disable via `[spawner] enabled = false`).
    let spawner_enabled = loaded_cfg.as_ref().is_none_or(|c| c.spawner.enabled);
    if spawner_enabled {
        let sp_cfg = SpawnerConfig {
            node_id: gw_node_id,
            state_dir: hive_state_root.join("spawner"),
            peers_dir: hive_state_root.join("peers"),
            agents_dir: loaded_cfg
                .as_ref()
                .and_then(|c| c.spawner.agents_dir.clone()),
            anix_bin: Some(engine.anix_bin()),
            acp_bin: std::env::current_exe().ok(),
            max_agents: loaded_cfg
                .as_ref()
                .map_or(8, |c| c.spawner.max_agents.max(1)),
            ..Default::default()
        };
        if let Err(err) = gw.attach_spawner(sp_cfg) {
            eprintln!("  warn: builtin Hive spawner unavailable ({err})");
        }
    }
    gw.attach_workflow_trigger(crate::server::handle_hive_workflow_trigger);

    let mut threads = Vec::new();
    let stop_gw = Arc::clone(shutdown);
    threads.push(thread::spawn(move || gw.run_until(stop_gw)));

    // Live Network / Labels / ACL Hot-Reload loop (`hive deploy apply` / `hive join` / Settings).
    let (reconcile_tx, reconcile_rx) = std::sync::mpsc::channel::<Option<PathBuf>>();
    let reload_mesh = Arc::clone(&mesh_shared);
    let stop_rec = Arc::clone(shutdown);
    threads.push(thread::spawn(move || {
        let mut active_cfg_path = default_cfg_path;
        while !stop_rec.load(Ordering::Acquire) {
            match reconcile_rx.recv_timeout(std::time::Duration::from_millis(500)) {
                Ok(maybe_path) => {
                    if let Some(p) = maybe_path {
                        active_cfg_path = p;
                    }
                    if active_cfg_path.is_file()
                        && let Ok(cfg) = HiveStackConfig::load(&active_cfg_path)
                    {
                        reload_mesh.reload_network(NetworkReloadConfig {
                            listen_addr: cfg.listen.clone(),
                            advertise_addr: cfg.advertise.clone(),
                            token: cfg.token.clone(),
                            seeds: cfg.seeds.clone(),
                            relay_url: cfg.relay.clone(),
                            extra_relays: cfg.relays.clone(),
                            direct_reachable: cfg
                                .direct_reachable
                                .unwrap_or(cfg.advertise.is_some()),
                            labels: cfg.labels.clone(),
                            taints: cfg.taints.clone(),
                            identity_dir: cfg.identity_dir.clone(),
                            acl_rules: cfg.acl.clone(),
                        });
                    }
                }
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
            }
        }
    }));

    Some((
        HiveWebState {
            mesh_shared,
            gateway_inbox,
            reconcile_tx: Some(reconcile_tx),
        },
        threads,
    ))
}

fn print_web_banner(
    local_addr: SocketAddr,
    auth_enabled: bool,
    host_sock: &Path,
    dev_ui: Option<&Path>,
) {
    let display_host = if local_addr.ip().is_unspecified() {
        "127.0.0.1".to_owned()
    } else {
        local_addr.ip().to_string()
    };
    let url = format!("http://{display_host}:{}/", local_addr.port());

    eprintln!("◈ anix-agent web v{}", workbench_proto::APP_VERSION);
    eprintln!("  url:  {url}");
    if auth_enabled {
        eprintln!(
            "  auth: device pairing + HttpOnly cookie (`anix-agent web approve <code>` or `anix-agent web login`)"
        );
    }
    eprintln!("  host: attached to daemon ({})", host_sock.display());
    if let Some(dev_dir) = dev_ui {
        eprintln!("  ui:   dev ({})", dev_dir.display());
    }
    eprintln!("  press Ctrl+C to stop");
}

async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    let terminate = async {
        if let Ok(mut sig) =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        {
            sig.recv().await;
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => {}
        _ = terminate => {}
    }
}

/// Run a headless host daemon: owns every worker and serves both the local TUI attach socket
/// (`host.sock`) and the companion internal HTTP/WS socket (`host.web.sock`) for `anix-agent web`.
pub fn run_daemon(args: DaemonCliArgs) -> ExitCode {
    if let Some(ref pinned) = args.default_pinned_nav {
        // SAFETY: invoked at single-threaded CLI entrypoint before starting engine threads.
        unsafe {
            std::env::set_var(workbench_core::config::ENV_WEB_DEFAULT_PINNED_NAV, pinned);
        }
    }
    let path = args
        .socket
        .clone()
        .unwrap_or_else(HostClient::default_socket_path);
    match args.action {
        Some(DaemonAction::Status) => return run_daemon_status(&path),
        Some(DaemonAction::Start) => return run_daemon_start(&path, args.cwd.as_deref()),
        Some(DaemonAction::Stop) => return run_daemon_stop(&path),
        Some(DaemonAction::Restart) => return run_daemon_restart(&path, args.cwd.as_deref()),
        Some(DaemonAction::Install) => return run_daemon_install(&path, args.cwd.as_deref()),
        Some(DaemonAction::Uninstall) => return run_daemon_uninstall(&path),
        None => {}
    }

    let configured_cwd = if args.service {
        service::redirect_service_stdio_to_log(&service::daemon_log_path(&path));
        service::resolve_effective_daemon_cwd(&path, args.cwd.as_deref())
    } else {
        args.cwd.clone()
    };
    let cwd = match configured_cwd {
        Some(dir) => dir,
        None => match std::env::current_dir() {
            Ok(dir) => dir,
            Err(err) => {
                eprintln!("anix-agent daemon: {err}");
                return ExitCode::FAILURE;
            }
        },
    };
    let web_sock = HostClient::web_socket_path(&path);

    // Quick pre-check before spinning up engine: if a live host already owns this socket, exit 0.
    if HostClient::try_connect(&path).is_some() {
        eprintln!("◈ anix-agent daemon already running ({})", path.display());
        return ExitCode::SUCCESS;
    }

    let engine = match WorkbenchEngine::start(EngineConfig {
        cwd: cwd.clone(),
        anix_bin: args.anix_bin,
        acp_bin: args.acp_bin,
        config_file: args.config,
        base_shell: args.shell,
        sandbox: args.sandbox,
        mode: args.mode,
    }) {
        Ok(engine) => engine,
        Err(err) => {
            eprintln!("anix-agent daemon: {err}");
            return ExitCode::FAILURE;
        }
    };
    // Warm up `/models` catalog asynchronously so fresh installations populate known_models
    // without blocking daemon startup.
    engine.spawn_models_refresh();
    // Run daily throttled retention sweep (clean worktrees, regenerable caches, stale debug logs).
    engine.spawn_retention_sweep(false);

    let sock = match attach::serve(engine.clone(), &path) {
        Ok(sock) => sock,
        Err(err) if err.kind() == io::ErrorKind::WouldBlock => {
            eprintln!("◈ anix-agent daemon already running ({err})");
            engine.shutdown();
            return ExitCode::SUCCESS;
        }
        Err(err) => {
            eprintln!(
                "anix-agent daemon: cannot bind host socket `{}`: {err}",
                path.display()
            );
            engine.shutdown();
            return ExitCode::FAILURE;
        }
    };

    let hive_shutdown = Arc::new(AtomicBool::new(false));
    let state_dir = path
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(std::env::temp_dir);
    let embedded_hive = start_embedded_daemon_hive(&engine, &state_dir, &hive_shutdown);
    let (daemon_hive_state, hive_threads) = match embedded_hive {
        Some((hs, threads)) => (Some(hs), threads),
        None => (None, Vec::new()),
    };

    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("failed to build tokio runtime");

    let web_engine = engine.clone();
    let web_sock_run = web_sock.clone();
    let host_sock_display = sock.path().to_path_buf();
    let daemon_hive_for_web = daemon_hive_state.clone();
    let hive_shutdown_for_sync = Arc::clone(&hive_shutdown);
    rt.block_on(async move {
        let bound_internal = match bind_internal_web_socket(&web_sock_run) {
            Ok(pair) => Some(pair),
            Err(err) => {
                eprintln!(
                    "  warn: internal web socket `{}` unavailable ({err})",
                    web_sock_run.display()
                );
                None
            }
        };

        eprintln!("◈ anix-agent daemon v{}", workbench_proto::APP_VERSION);
        eprintln!("  socket: {}", host_sock_display.display());
        if bound_internal.is_some() {
            eprintln!("  web:    {}", web_sock_run.display());
        }
        if let Some(ref hs) = daemon_hive_for_web {
            let topo = hs.mesh_shared.topology_snapshot();
            eprintln!(
                "  hive:   node={} inbox={}{}",
                topo.node_id,
                hs.gateway_inbox.display(),
                topo.relay_url
                    .as_deref()
                    .map(|r| format!(" relay={r}"))
                    .unwrap_or_else(|| " (local-only)".to_owned())
            );
        }
        eprintln!("  cwd:    {}", cwd.display());
        eprintln!("  attach: anix-agent  (or: anix-agent web)");
        eprintln!("  press Ctrl+C to stop");

        if let Some((listener, internal_token)) = bound_internal {
            web_engine.set_host_web_sock(web_sock_run.clone());
            if let Some(ref hs) = daemon_hive_for_web {
                hs.mesh_shared.set_workbench_web_sock(web_sock_run.clone());
            }
            let daemon_web_auth = Arc::new(WebAuthManager::open(Some(web_sessions_path(
                &host_sock_display,
            ))));
            let internal_shutdown = Arc::new(tokio::sync::Notify::new());
            let wait_shutdown = Arc::clone(&internal_shutdown);
            let plugin_caps = Arc::new(crate::plugin_caps::PluginCapabilitySync::new(
                web_engine.plugins_dir(),
                web_engine.plugin_permissions_path(),
                web_engine.peer_store_dir(),
                Some(host_sock_display.clone()),
                daemon_hive_for_web
                    .as_ref()
                    .map(|h| Arc::clone(&h.mesh_shared)),
            ));
            let _plugin_caps_thread =
                plugin_caps.spawn_background(Arc::clone(&hive_shutdown_for_sync));
            let internal_state = AppState {
                engine: web_engine,
                auth_required: false,
                local_ipc: true,
                web_auth: daemon_web_auth,
                internal_ipc_token: internal_token.map(Arc::new),
                dev_ui_dir: None,
                hive: daemon_hive_for_web,
                host_cache: Arc::new(tokio::sync::RwLock::new(None)),
                shutdown_notify: Some(internal_shutdown),
                active_waiters: Arc::new(std::sync::Mutex::new(std::collections::HashMap::new())),
                delivered_wakeup_keys: Arc::new(std::sync::Mutex::new(
                    std::collections::HashMap::new(),
                )),
                peer_guard: Arc::new(std::sync::Mutex::new(
                    crate::server::PeerMessageGuard::default(),
                )),
                plugin_services: Arc::new(crate::server::PluginServiceManager::new()),
                plugin_caps,
                cluster_events: Arc::new(crate::server::ClusterEventHub::new()),
            };
            {
                let wakeup_state = internal_state.clone();
                let wakeup_stop = Arc::clone(&hive_shutdown_for_sync);
                tokio::spawn(async move {
                    crate::server::run_delegated_parent_wakeup_loop(wakeup_state, wakeup_stop)
                        .await;
                });
                let wf_state = internal_state.clone();
                let wf_stop = Arc::clone(&hive_shutdown_for_sync);
                tokio::spawn(async move {
                    crate::server::run_workflow_supervisor_loop(wf_state, wf_stop).await;
                });
                let trig_stop = Arc::clone(&hive_shutdown_for_sync);
                tokio::spawn(async move {
                    crate::server::run_trigger_scheduler_loop(trig_stop).await;
                });
                let bot_state = internal_state.clone();
                let bot_stop = Arc::clone(&hive_shutdown_for_sync);
                tokio::spawn(async move {
                    crate::server::run_bot_supervisor_loop(bot_state, bot_stop).await;
                });
                let ps_mgr = Arc::clone(&internal_state.plugin_services);
                let ps_stop = Arc::clone(&hive_shutdown_for_sync);
                tokio::spawn(async move {
                    crate::server::run_plugin_service_reaper_loop(ps_mgr, ps_stop).await;
                });
                let auto_mgr = Arc::clone(&internal_state.plugin_services);
                let auto_plugins_dir = internal_state.engine.plugins_dir();
                let auto_perms_path = internal_state.engine.plugin_permissions_path();
                tokio::task::spawn_blocking(move || {
                    auto_mgr.start_autostart_plugins(&auto_plugins_dir, &auto_perms_path);
                });
            }
            if internal_state.hive.is_some() {
                let sync_state = internal_state.clone();
                let sync_stop = Arc::clone(&hive_shutdown_for_sync);
                tokio::spawn(async move {
                    crate::server::run_cluster_config_autosync_loop(sync_state, sync_stop).await;
                });
                let store_state = internal_state.clone();
                let store_stop = Arc::clone(&hive_shutdown_for_sync);
                tokio::spawn(async move {
                    crate::server::run_peer_store_autosync_loop(store_state, store_stop).await;
                });
                let pull_state = internal_state.clone();
                let pull_stop = Arc::clone(&hive_shutdown_for_sync);
                tokio::spawn(async move {
                    crate::server::run_remote_subagent_pull_loop(pull_state, pull_stop).await;
                });
            }
            let internal_app = build_router(internal_state);
            let _ = serve_with_bounded_shutdown(
                listener,
                internal_app,
                async move {
                    tokio::select! {
                        _ = shutdown_signal() => {}
                        _ = wait_shutdown.notified() => {}
                    }
                },
                GRACEFUL_SHUTDOWN_DRAIN_TIMEOUT,
            )
            .await;
        } else {
            shutdown_signal().await;
        }
    });

    eprintln!("\n◈ anix-agent daemon shutting down...");
    hive_shutdown.store(true, Ordering::SeqCst);
    if let Some(ref hs) = daemon_hive_state {
        hs.mesh_shared.wakeup.notify();
    }
    // Bounded exit watchdog: ensure a stuck background thread (e.g. blocked TCP connect on
    // Windows) can NEVER leave a zombie daemon process holding `host.lock` indefinitely.
    let watchdog_sock = sock.path().to_path_buf();
    let watchdog_web_sock = web_sock.clone();
    std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_secs(4));
        let _ = std::fs::remove_file(&watchdog_sock);
        let _ = std::fs::remove_file(&watchdog_web_sock);
        std::process::exit(0);
    });
    engine.shutdown();
    rt.shutdown_timeout(std::time::Duration::from_millis(500));
    for h in hive_threads {
        let _ = h.join();
    }
    let _ = std::fs::remove_file(sock.path());
    let _ = std::fs::remove_file(&web_sock);
    ExitCode::SUCCESS
}

fn probe_host_hello(path: &Path) -> Option<(u32, String, String)> {
    let client = HostClient::try_connect(path)?;
    let rx = client.subscribe();
    let frame = rx.recv_timeout(std::time::Duration::from_secs(2)).ok()?;
    match frame {
        HostFrame::Hello {
            pid,
            version,
            hostname,
            ..
        } => Some((pid, version, hostname)),
        _ => None,
    }
}

fn read_lock_pid(path: &Path) -> Option<u32> {
    let raw = std::fs::read_to_string(HostClient::lock_path(path)).ok()?;
    for tok in raw.split_whitespace() {
        if let Some(pid_str) = tok.strip_prefix("pid=")
            && let Ok(pid) = pid_str.parse::<u32>()
            && pid > 0
        {
            return Some(pid);
        }
    }
    None
}

fn probe_daemon_hive_summary(web_sock: &Path) -> Option<String> {
    let (200, body) = workbench_proto::local_http_ipc_json(
        web_sock,
        "GET",
        "/api/hive/status",
        None,
        Duration::from_secs(2),
    )
    .ok()?
    else {
        return None;
    };
    let v: serde_json::Value = serde_json::from_str(&body).ok()?;
    if !v.get("enabled").and_then(|b| b.as_bool()).unwrap_or(false) {
        return Some("disabled (outdated daemon — run `anix-agent daemon restart`)".into());
    }
    let topo = v.get("topology")?;
    let node = topo.get("node_id").and_then(|s| s.as_str()).unwrap_or("?");
    let peers = topo
        .get("peers")
        .and_then(|a| a.as_array())
        .map(Vec::len)
        .unwrap_or(0);
    let listen = topo.get("listen").and_then(|s| s.as_str());
    let relay = topo.get("relay_url").and_then(|s| s.as_str());
    let mode = match (listen, relay) {
        (Some(l), Some(r)) => format!("direct={l} + relay={r}"),
        (Some(l), None) => format!("direct={l}"),
        (None, Some(r)) => format!("relay={r}"),
        (None, None) => "local-only".into(),
    };
    Some(format!("node={node} · {mode} · peers={peers}"))
}

fn run_daemon_status(path: &Path) -> ExitCode {
    let web_sock = HostClient::web_socket_path(path);
    let svc = service::service_info();
    let svc_line = if svc.installed {
        match svc.path {
            Some(ref p) => format!("installed ({} · {})", svc.backend, p.display()),
            None => format!("installed ({})", svc.backend),
        }
    } else {
        format!(
            "not installed (run `anix-agent daemon install` for {} autostart)",
            svc.backend
        )
    };

    if let Some((pid, version, hostname)) = probe_host_hello(path) {
        let web_ready = crate::proxy::is_web_socket_alive_blocking(&web_sock);
        println!("◈ anix-agent daemon: running");
        println!("  pid:     {pid} ({hostname}, v{version})");
        println!("  service: {svc_line}");
        println!("  socket:  {}", path.display());
        println!(
            "  web:     {} ({})",
            web_sock.display(),
            if web_ready { "ready" } else { "disabled" }
        );
        if web_ready && let Some(hive_line) = probe_daemon_hive_summary(&web_sock) {
            println!("  hive:    {hive_line}");
        }
        ExitCode::SUCCESS
    } else {
        println!("◈ anix-agent daemon: stopped ({})", path.display());
        println!("  service: {svc_line}");
        ExitCode::FAILURE
    }
}

fn run_daemon_start(path: &Path, explicit_cwd: Option<&Path>) -> ExitCode {
    match service::start_daemon_with_cwd(path, explicit_cwd) {
        Ok("already running") => {
            println!(
                "◈ anix-agent daemon is already running ({})",
                path.display()
            );
            ExitCode::SUCCESS
        }
        Ok(mode) => {
            let pid_str = probe_host_hello(path)
                .map(|(pid, _, _)| format!(" (pid={pid})"))
                .unwrap_or_default();
            println!(
                "◈ started anix-agent daemon via {mode}{pid_str} ({})",
                path.display()
            );
            ExitCode::SUCCESS
        }
        Err(err) => {
            eprintln!("anix-agent daemon start: {err}");
            ExitCode::FAILURE
        }
    }
}

/// Request graceful shutdown via the daemon's authenticated internal `host.web.sock` endpoint.
/// Ensures Windows runs `engine.shutdown()`, worker cleanup, and socket removal cleanly instead
/// of jumping straight to `TerminateProcess`.
fn request_graceful_daemon_shutdown(web_sock: &Path) -> bool {
    matches!(
        workbench_proto::local_http_ipc_json(
            web_sock,
            "POST",
            "/api/internal/shutdown",
            None,
            Duration::from_secs(2),
        ),
        Ok((200, _))
    )
}

fn stop_process_by_socket(path: &Path) -> Result<Option<u32>, String> {
    let pid = probe_host_hello(path)
        .map(|(pid, _, _)| pid)
        .or_else(|| HostClient::try_connect(path).and_then(|_| read_lock_pid(path)));
    let Some(pid) = pid else {
        return Ok(None);
    };
    let web_sock = HostClient::web_socket_path(path);
    if request_graceful_daemon_shutdown(&web_sock) {
        let graceful_deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        while std::time::Instant::now() < graceful_deadline {
            if HostClient::try_connect(path).is_none() {
                return Ok(Some(pid));
            }
            thread::sleep(std::time::Duration::from_millis(40));
        }
    }
    signal_pid(pid, StopSignal::Terminate);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while std::time::Instant::now() < deadline {
        if HostClient::try_connect(path).is_none() {
            return Ok(Some(pid));
        }
        thread::sleep(std::time::Duration::from_millis(50));
    }
    Err(format!("timed out waiting for pid={pid} to exit"))
}

fn run_daemon_stop(path: &Path) -> ExitCode {
    match service::stop_os_service_if_installed() {
        Ok(true) => {
            // Wait briefly for the OS-managed process to release the socket; if a manually
            // started process still holds it, stop it too.
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(4);
            while std::time::Instant::now() < deadline && HostClient::try_connect(path).is_some() {
                thread::sleep(std::time::Duration::from_millis(50));
            }
            if HostClient::try_connect(path).is_some()
                && let Err(err) = stop_process_by_socket(path)
            {
                eprintln!("anix-agent daemon stop: {err}");
                return ExitCode::FAILURE;
            }
            println!(
                "◈ stopped anix-agent daemon ({} service paused)",
                service::service_info().backend
            );
            return ExitCode::SUCCESS;
        }
        Ok(false) => {}
        Err(err) => {
            eprintln!("anix-agent daemon stop: {err}");
            return ExitCode::FAILURE;
        }
    }

    match stop_process_by_socket(path) {
        Ok(Some(pid)) => {
            println!("◈ stopped anix-agent daemon (pid={pid})");
            ExitCode::SUCCESS
        }
        Ok(None) => {
            println!("◈ anix-agent daemon is not running ({})", path.display());
            ExitCode::SUCCESS
        }
        Err(err) => {
            eprintln!("anix-agent daemon stop: {err}");
            ExitCode::FAILURE
        }
    }
}

fn run_daemon_restart(path: &Path, explicit_cwd: Option<&Path>) -> ExitCode {
    let info = service::service_info();
    if info.installed {
        let effective_cwd = service::resolve_effective_daemon_cwd(path, explicit_cwd);
        let needs_refresh =
            explicit_cwd.is_some() || service::daemon_os_service_needs_refresh(path);
        // For both system and user systemd services, prefer an atomic `systemctl [--user] restart`
        // whenever the unit file does not need rewriting. A separate `stop` then `start` gets
        // killed by systemd mid-restart when invoked from inside the dying service's own cgroup
        // (e.g. during Fleet remote self-upgrade).
        if info.backend == "systemd (system)"
            || (info.backend == "systemd --user" && !needs_refresh)
        {
            match service::restart_os_service_if_installed(path) {
                Ok(_) => {
                    let pid_str = probe_host_hello(path)
                        .map(|(pid, _, _)| format!(" (pid={pid})"))
                        .unwrap_or_default();
                    println!(
                        "◈ restarted anix-agent daemon via {}{pid_str}",
                        info.backend
                    );
                    return ExitCode::SUCCESS;
                }
                Err(err)
                    if info.backend == "systemd --user"
                        && service::is_systemd_user_bus_error(&err) =>
                {
                    eprintln!("warning: {err}; falling back to detached `anix-agent daemon`");
                }
                Err(err) => {
                    eprintln!("anix-agent daemon restart: {err}");
                    return ExitCode::FAILURE;
                }
            }
        } else {
            // If an older manually spawned daemon was holding the lock, stop it first.
            let _ = service::stop_os_service_if_installed();
            let _ = stop_process_by_socket(path);
            let start_res = if needs_refresh {
                service::install_os_service(path, effective_cwd.as_deref()).map(|info| info.backend)
            } else {
                service::start_daemon(path)
            };
            match start_res {
                Ok(mode) => {
                    let pid_str = probe_host_hello(path)
                        .map(|(pid, _, _)| format!(" (pid={pid})"))
                        .unwrap_or_default();
                    println!("◈ restarted anix-agent daemon via {mode}{pid_str}");
                    return ExitCode::SUCCESS;
                }
                Err(err)
                    if info.backend == "systemd --user"
                        && service::is_systemd_user_bus_error(&err) =>
                {
                    eprintln!("warning: {err}; falling back to detached `anix-agent daemon`");
                }
                Err(err) => {
                    eprintln!("anix-agent daemon restart: {err}");
                    return ExitCode::FAILURE;
                }
            }
        }
    }

    if let Err(err) = stop_process_by_socket(path) {
        eprintln!("anix-agent daemon restart: {err}");
        return ExitCode::FAILURE;
    }
    match service::spawn_detached_daemon_with_cwd(path, explicit_cwd) {
        Ok(()) => {
            let pid_str = probe_host_hello(path)
                .map(|(pid, _, _)| format!(" (pid={pid})"))
                .unwrap_or_default();
            println!("◈ restarted anix-agent daemon{pid_str}");
            ExitCode::SUCCESS
        }
        Err(err) => {
            eprintln!("anix-agent daemon restart: {err}");
            ExitCode::FAILURE
        }
    }
}

fn run_daemon_install(path: &Path, cwd: Option<&Path>) -> ExitCode {
    // Gracefully hand off any manually-spawned daemon so the OS service owns `host.lock`.
    let _ = stop_process_by_socket(path);
    match service::install_os_service(path, cwd) {
        Ok(info) => {
            let pid_str = probe_host_hello(path)
                .map(|(pid, _, _)| format!(" (pid={pid})"))
                .unwrap_or_default();
            println!(
                "◈ installed & started anix-agent daemon login service ({}){pid_str}",
                info.backend
            );
            if let Some(ref p) = info.path {
                println!("  unit:   {}", p.display());
            }
            println!("  socket: {}", path.display());
            if let Some(dir) = cwd {
                println!("  cwd:    {}", dir.display());
            }
            #[cfg(target_os = "linux")]
            println!(
                "  tip:    for headless servers, run `loginctl enable-linger $USER` so it stays up after logout"
            );
            ExitCode::SUCCESS
        }
        Err(err) => {
            eprintln!("anix-agent daemon install: {err}");
            ExitCode::FAILURE
        }
    }
}

fn run_daemon_uninstall(path: &Path) -> ExitCode {
    match service::uninstall_os_service() {
        Ok(true) => {
            let _ = stop_process_by_socket(path);
            println!(
                "◈ uninstalled anix-agent daemon login service ({})",
                service::service_info().backend
            );
            ExitCode::SUCCESS
        }
        Ok(false) => {
            println!("◈ no OS login service installed; nothing to remove");
            ExitCode::SUCCESS
        }
        Err(err) => {
            eprintln!("anix-agent daemon uninstall: {err}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod web_auth_tests {
    use super::*;

    #[test]
    fn web_sessions_persisted_and_reloaded_across_proxy_and_daemon() {
        let dir = std::env::temp_dir().join(format!("anix-web-sess-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let sess_path = dir.join("web_sessions.json");

        // Daemon creates manager, starts pairing, approves code -> writes `web_sessions.json`
        let daemon_mgr = WebAuthManager::open(Some(sess_path.clone()));
        let proxy_mgr = WebAuthManager::open(Some(sess_path.clone()));

        let challenge = daemon_mgr.start_pairing("Chrome/130");
        let view = daemon_mgr
            .approve_pairing_code(&challenge.code, Some("Test Mac".into()))
            .unwrap();
        let (_, secret) = daemon_mgr.poll_pairing(&challenge.challenge_id);
        let secret = secret.expect("secret issued");

        // Proxy automatically sees the newly persisted session without restart!
        let cookie = format!("anix_session={secret}");
        assert_eq!(
            proxy_mgr.verify_cookie_header(&cookie).as_deref(),
            Some(view.session_id.as_str())
        );

        // Revoking on daemon immediately invalidates on proxy!
        assert_eq!(daemon_mgr.revoke_session(&view.session_id).unwrap(), 1);
        assert!(proxy_mgr.verify_cookie_header(&cookie).is_none());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn bounded_shutdown_does_not_hang_on_long_lived_connections() {
        use axum::routing::get;
        use tokio::io::AsyncWriteExt;

        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let addr = listener.local_addr().unwrap();
        let app = axum::Router::new().route(
            "/hang",
            get(|| async {
                tokio::time::sleep(Duration::from_secs(60)).await;
                "never"
            }),
        );

        let notify = Arc::new(tokio::sync::Notify::new());
        let wait = Arc::clone(&notify);
        let srv = tokio::spawn(async move {
            serve_with_bounded_shutdown(
                listener,
                app,
                async move { wait.notified().await },
                Duration::from_millis(150),
            )
            .await
        });

        // Open a long-lived request that never completes (simulates SSE / WebSocket).
        let mut client = tokio::net::TcpStream::connect(addr).await.unwrap();
        client
            .write_all(b"GET /hang HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(30)).await;

        let t0 = std::time::Instant::now();
        notify.notify_waiters();
        let res = tokio::time::timeout(Duration::from_secs(2), srv)
            .await
            .expect("server must shut down within bounded drain timeout")
            .expect("task join");
        assert!(res.is_ok());
        assert!(
            t0.elapsed() < Duration::from_secs(1),
            "shutdown took too long: {:?}",
            t0.elapsed()
        );
        drop(client);
    }

    #[test]
    fn decode_chunked_body_and_truncate_display_handle_utf8_cleanly() {
        let chunked = "5\r\nhello\r\n6\r\n world\r\n0\r\n\r\n";
        assert_eq!(workbench_proto::decode_chunked_body(chunked), "hello world");

        let cjk = "你好世界测试消息";
        assert_eq!(truncate_display(cjk, 4), "你好世界… (+4 chars)");
        assert_eq!(truncate_display("short", 10), "short");
    }

    #[test]
    fn cli_parses_service_mode_and_global_daemon_cwd() {
        use clap::Parser;

        #[derive(Parser)]
        struct TestCli {
            #[command(subcommand)]
            cmd: TestCmd,
        }
        #[derive(Subcommand)]
        enum TestCmd {
            Web(WebCliArgs),
            Daemon(DaemonCliArgs),
        }

        // `web restart` without `--bind` keeps `bind: None` so saved config is preserved.
        let restart =
            TestCli::try_parse_from(["anix-agent", "web", "restart"]).expect("web restart parses");
        match restart.cmd {
            TestCmd::Web(w) => {
                assert!(matches!(w.action, Some(WebAction::Restart)));
                assert!(w.bind.is_none());
            }
            _ => panic!("expected web"),
        }

        // Decoupled `--service` launcher invocation.
        let svc = TestCli::try_parse_from([
            "anix-agent",
            "web",
            "--service",
            "--socket",
            "/tmp/host.sock",
        ])
        .expect("web --service parses");
        match svc.cmd {
            TestCmd::Web(w) => assert!(w.service),
            _ => panic!("expected web"),
        }

        // Both `daemon install --cwd ...` and `daemon --cwd ... install` work.
        let d1 = TestCli::try_parse_from(["anix-agent", "daemon", "install", "--cwd", "/tmp/ws"])
            .expect("daemon install --cwd parses");
        let d2 = TestCli::try_parse_from(["anix-agent", "daemon", "--cwd", "/tmp/ws", "install"])
            .expect("daemon --cwd install parses");
        match (d1.cmd, d2.cmd) {
            (TestCmd::Daemon(a), TestCmd::Daemon(b)) => {
                assert_eq!(a.cwd, Some(PathBuf::from("/tmp/ws")));
                assert_eq!(b.cwd, Some(PathBuf::from("/tmp/ws")));
            }
            _ => panic!("expected daemon"),
        }
    }

    #[test]
    fn output_schema_extraction_and_validation_work_cleanly() {
        let schema = serde_json::json!({
            "type": "object",
            "required": ["verdict", "score"],
            "properties": {
                "verdict": { "type": "string", "enum": ["ship", "hold"] },
                "score": { "type": "integer", "minimum": 0, "maximum": 100 },
                "issues": { "type": "array", "items": { "type": "string" } }
            }
        });
        let fenced =
            "Here is the verdict:\n```json\n{\"verdict\":\"ship\",\"score\":95,\"issues\":[]}\n```";
        let extracted = extract_json_from_reply(fenced).expect("extracts fenced JSON");
        assert!(validate_json_against_schema(&extracted, &schema, "$").is_ok());

        let bad_enum = serde_json::json!({"verdict": "maybe", "score": 95});
        assert!(validate_json_against_schema(&bad_enum, &schema, "$").is_err());

        let missing_req = serde_json::json!({"verdict": "ship"});
        assert!(validate_json_against_schema(&missing_req, &schema, "$").is_err());
    }

    #[test]
    fn extract_last_assistant_text_returns_untruncated_final_reply() {
        let long_reply = "a".repeat(2500);
        let snap = serde_json::json!({
            "session_id": "s-1",
            "timeline": {
                "items": [
                    { "kind": "user_message", "text": "hello" },
                    { "kind": "assistant_message", "text": "first reply" },
                    { "kind": "tool_call", "name": "shell", "cmd": "ls" },
                    { "kind": "assistant_message", "text": long_reply },
                    { "kind": "notice", "text": "done" }
                ]
            }
        });
        assert_eq!(
            extract_last_assistant_text(&snap),
            Some(long_reply.as_str())
        );

        let empty_snap = serde_json::json!({
            "session_id": "s-2",
            "timeline": { "items": [{ "kind": "user_message", "text": "hi" }] }
        });
        assert_eq!(extract_last_assistant_text(&empty_snap), None);
    }

    #[test]
    fn extract_tools_only_records_strips_assistant_and_reasoning() {
        let snap = serde_json::json!({
            "session_id": "s-exec",
            "timeline": {
                "items": [
                    { "seq": 1, "id": "i1", "ts": "2026-12-19T00:00:01Z", "kind": "user_message", "text": "task" },
                    { "seq": 2, "id": "i2", "ts": "2026-12-19T00:00:02Z", "kind": "reasoning", "text": "secret thought" },
                    {
                        "seq": 3, "id": "i3", "ts": "2026-12-19T00:00:03Z",
                        "kind": "tool_call", "tool_call_id": "tc-1", "worker_id": "main",
                        "name": "run_command", "cmd": "sleep 20 && printf hi > hello.txt",
                        "exit_code": 0, "duration_ms": 20015, "running": false
                    },
                    { "seq": 4, "id": "i4", "ts": "2026-12-19T00:00:24Z", "kind": "assistant_message", "text": "I did everything perfectly!" }
                ]
            }
        });
        let tools = extract_tools_only_records(&snap);
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0]["name"], "run_command");
        assert_eq!(tools[0]["cmd"], "sleep 20 && printf hi > hello.txt");
        assert_eq!(tools[0]["exit_code"], 0);
        assert_eq!(tools[0]["duration_ms"], 20015);
        assert_eq!(tools[0]["ts"], "2026-12-19T00:00:03Z");
        let dumped = serde_json::to_string(&tools).unwrap();
        assert!(!dumped.contains("secret thought"));
        assert!(!dumped.contains("I did everything perfectly"));
    }

    #[test]
    fn session_cli_parses_audit_and_structured_output_flags() {
        use clap::Parser;

        #[derive(Parser)]
        struct TestCli {
            #[command(subcommand)]
            cmd: TestCmd,
        }
        #[derive(Subcommand)]
        enum TestCmd {
            Session(SessionCliArgs),
        }

        let read =
            TestCli::try_parse_from(["anix-agent", "session", "read", "s-123", "--last-assistant"])
                .expect("session read --last-assistant parses");
        match read.cmd {
            TestCmd::Session(s) => match s.action {
                SessionAction::Read {
                    id, last_assistant, ..
                } => {
                    assert_eq!(id, "s-123");
                    assert!(last_assistant);
                }
                _ => panic!("expected read"),
            },
        }

        let create = TestCli::try_parse_from([
            "anix-agent",
            "session",
            "create",
            "--no-parent",
            "--policy",
            "plan",
            "--output-schema",
            "/tmp/audit.json",
            "--print-final",
            "audit this",
        ])
        .expect("session create audit flags parse");
        match create.cmd {
            TestCmd::Session(s) => match s.action {
                SessionAction::Create {
                    no_parent,
                    policy,
                    output_schema,
                    print_final,
                    wait,
                    ..
                } => {
                    assert!(no_parent);
                    assert_eq!(policy, "plan");
                    assert_eq!(output_schema, Some(PathBuf::from("/tmp/audit.json")));
                    assert!(print_final);
                    assert!(wait.is_none());
                }
                _ => panic!("expected create"),
            },
        }
    }
}
