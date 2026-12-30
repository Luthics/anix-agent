//! `anix-web` — Unified Layer 3 WebUI + optional embedded Layer 4 Hive Mesh Axum server.

pub mod bot_cli;
pub mod session_cli;
pub mod plugin_caps;
pub mod proxy;
pub mod server;
pub mod service;
pub(crate) mod service_launcher;
pub mod store_cli;
pub use bot_cli::{BotCliArgs, TriggerCliArgs, run_bot, run_trigger};
pub use session_cli::{SessionAction, SessionCliArgs, run_session};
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
    Restart {
        /// Enter drain mode before restarting: pause new Bot wakeups, wait for currently busy
        /// sessions to finish up to `--drain-timeout`, force-stop if still busy on timeout, and
        /// let `inflight` auto-resume recover any interrupted turns after restart.
        #[arg(long)]
        drain: bool,
        /// Maximum seconds to wait for busy sessions to finish when `--drain` is set.
        #[arg(long = "drain-timeout", default_value_t = 120, value_name = "SECS")]
        drain_timeout: u64,
    },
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

pub(crate) fn local_web_ipc_json(
    web_sock: &Path,
    method: &str,
    path: &str,
    body: Option<&str>,
) -> Result<(u16, String), String> {
    local_web_ipc_json_timeout(web_sock, method, path, body, 15)
}

pub(crate) fn local_web_ipc_json_timeout(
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

    run_web_proxy(&spec, &host_sock_path, &web_sock, auth_required).await
}

async fn run_web_proxy(
    spec: &service::WebServiceSpec,
    host_sock: &Path,
    web_sock: &Path,
    auth_required: bool,
) -> Result<(), Box<dyn std::error::Error>> {
    let listener = tokio::net::TcpListener::bind(spec.bind).await?;
    let local_addr = listener.local_addr()?;

    let default_pinned_nav = std::env::var(workbench_core::config::ENV_WEB_DEFAULT_PINNED_NAV)
        .ok()
        .map(|raw| workbench_core::config::parse_default_pinned_nav_csv(&raw));
    let app = build_proxy_router(ProxyState {
        web_sock: web_sock.to_path_buf(),
        auth_required,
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
        Some(DaemonAction::Restart {
            drain,
            drain_timeout,
        }) => return run_daemon_restart(&path, args.cwd.as_deref(), drain, drain_timeout),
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
                hive_stream: Arc::new(crate::server::HiveStreamHub::new()),
                in_flight_dreams: Arc::new(std::sync::Mutex::new(std::collections::HashMap::new())),
                in_flight_compacts: Arc::new(std::sync::Mutex::new(std::collections::HashSet::new())),
                dream_semaphore: Arc::new(tokio::sync::Semaphore::new(1)),
                hive_fs_uploads: Arc::new(crate::server::HiveFsUploadRegistry::new()),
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
                let trig_state = internal_state.clone();
                let trig_stop = Arc::clone(&hive_shutdown_for_sync);
                tokio::spawn(async move {
                    crate::server::run_trigger_scheduler_loop_with_state(
                        Some(trig_state),
                        trig_stop,
                    )
                    .await;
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
                let outbox_state = internal_state.clone();
                let outbox_stop = Arc::clone(&hive_shutdown_for_sync);
                tokio::spawn(async move {
                    crate::server::run_send_outbox_loop(outbox_state, outbox_stop).await;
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
        if web_ready
            && let Some(drain_st) = query_daemon_drain(&web_sock)
            && (drain_st.draining || drain_st.busy_count > 0)
        {
            println!(
                "  drain:   {} ({} busy session(s))",
                if drain_st.draining { "draining" } else { "active" },
                drain_st.busy_count
            );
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

fn query_daemon_drain(web_sock: &Path) -> Option<workbench_host::DrainStatus> {
    let (200, body) = workbench_proto::local_http_ipc_json(
        web_sock,
        "GET",
        "/api/daemon/drain",
        None,
        Duration::from_secs(2),
    )
    .ok()?
    else {
        return None;
    };
    serde_json::from_str(&body).ok()
}

/// Request daemon drain mode and wait up to `timeout_secs` for all currently busy sessions
/// to finish naturally. Returns `true` if timed out with remaining busy sessions (caller should
/// force-stop cleanly if needed and let `inflight` auto-resume take over after restart).
fn drain_running_daemon(web_sock: &Path, timeout_secs: u64) -> bool {
    let initial = match workbench_proto::local_http_ipc_json(
        web_sock,
        "POST",
        "/api/daemon/drain",
        Some("{\"draining\":true}"),
        Duration::from_secs(3),
    ) {
        Ok((200, body)) => match serde_json::from_str::<workbench_host::DrainStatus>(&body) {
            Ok(st) => st,
            Err(err) => {
                eprintln!("warning: unexpected /api/daemon/drain payload ({err}); continuing restart");
                return false;
            }
        },
        Ok((404, _)) => {
            eprintln!(
                "warning: running daemon does not support `/api/daemon/drain` yet; proceeding with standard restart"
            );
            return false;
        }
        Ok((code, body)) => {
            eprintln!("warning: /api/daemon/drain returned HTTP {code}: {body}; proceeding");
            return false;
        }
        Err(err) => {
            eprintln!("warning: cannot reach /api/daemon/drain ({err}); proceeding");
            return false;
        }
    };

    if initial.busy_count == 0 {
        println!("◈ drain complete: 0 busy session(s); restarting now...");
        return false;
    }

    println!(
        "◈ draining daemon (timeout={}s): waiting for {} busy session(s) to finish...",
        timeout_secs, initial.busy_count
    );
    print_busy_sessions(&initial.busy_sessions);

    let deadline = std::time::Instant::now() + Duration::from_secs(timeout_secs);
    let mut last_busy_count = initial.busy_count;
    let mut last_status = initial;

    while std::time::Instant::now() < deadline {
        thread::sleep(Duration::from_millis(500));
        let Some(st) = query_daemon_drain(web_sock) else {
            // Daemon already exited or socket closed.
            return false;
        };
        if st.busy_count == 0 {
            println!("◈ drain complete: all busy sessions finished cleanly; restarting now...");
            return false;
        }
        if st.busy_count != last_busy_count {
            println!(
                "◈ draining: {} busy session(s) remaining...",
                st.busy_count
            );
            print_busy_sessions(&st.busy_sessions);
            last_busy_count = st.busy_count;
        }
        last_status = st;
    }

    eprintln!(
        "⚠ drain timed out after {}s with {} session(s) still busy; forcing restart (inflight auto-resume will recover them):",
        timeout_secs, last_status.busy_count
    );
    print_busy_sessions(&last_status.busy_sessions);
    true
}

fn print_busy_sessions(sessions: &[workbench_host::BusySessionInfo]) {
    for s in sessions {
        let tag = s
            .bot_id
            .as_deref()
            .map(|b| format!("bot:{b}"))
            .or_else(|| s.acp_profile.as_deref().map(|p| format!("acp:{p}")))
            .unwrap_or_else(|| "session".to_owned());
        let summary = s
            .prompt_summary
            .as_deref()
            .filter(|p| !p.is_empty())
            .map(|p| format!(" · {p}"))
            .unwrap_or_default();
        println!(
            "  - {} [{} · {}s] {}{}",
            s.session_id, tag, s.busy_secs, s.title, summary
        );
    }
}

fn stop_process_by_socket(path: &Path) -> Result<Option<u32>, String> {
    stop_process_by_socket_with_force(path, false)
}

fn stop_process_by_socket_with_force(
    path: &Path,
    force_kill_after_grace: bool,
) -> Result<Option<u32>, String> {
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
    let term_wait = if force_kill_after_grace { 3 } else { 5 };
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(term_wait);
    while std::time::Instant::now() < deadline {
        if HostClient::try_connect(path).is_none() {
            return Ok(Some(pid));
        }
        thread::sleep(std::time::Duration::from_millis(50));
    }
    if force_kill_after_grace {
        eprintln!("⚠ daemon pid={pid} did not exit after SIGTERM; sending SIGKILL...");
        signal_pid(pid, StopSignal::Kill);
        let kill_deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while std::time::Instant::now() < kill_deadline {
            if HostClient::try_connect(path).is_none() {
                let _ = std::fs::remove_file(path);
                let _ = std::fs::remove_file(&web_sock);
                return Ok(Some(pid));
            }
            thread::sleep(std::time::Duration::from_millis(40));
        }
        let _ = std::fs::remove_file(path);
        let _ = std::fs::remove_file(&web_sock);
        return Ok(Some(pid));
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

fn run_daemon_restart(
    path: &Path,
    explicit_cwd: Option<&Path>,
    drain: bool,
    drain_timeout: u64,
) -> ExitCode {
    let web_sock = HostClient::web_socket_path(path);
    let drain_timed_out = if drain && probe_host_hello(path).is_some() {
        drain_running_daemon(&web_sock, drain_timeout)
    } else {
        false
    };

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
            let _ = stop_process_by_socket_with_force(path, drain_timed_out);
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

    if let Err(err) = stop_process_by_socket_with_force(path, drain_timed_out) {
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
        assert_eq!(session_cli::truncate_display(cjk, 4), "你好世界… (+4 chars)");
        assert_eq!(session_cli::truncate_display("short", 10), "short");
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

        // `daemon restart --drain [--drain-timeout <secs>]` parses with default 120s timeout.
        let r_plain = TestCli::try_parse_from(["anix-agent", "daemon", "restart"])
            .expect("daemon restart parses");
        match r_plain.cmd {
            TestCmd::Daemon(d) => assert!(matches!(
                d.action,
                Some(DaemonAction::Restart {
                    drain: false,
                    drain_timeout: 120
                })
            )),
            _ => panic!("expected daemon"),
        }
        let r_drain = TestCli::try_parse_from([
            "anix-agent",
            "daemon",
            "restart",
            "--drain",
            "--drain-timeout",
            "45",
        ])
        .expect("daemon restart --drain parses");
        match r_drain.cmd {
            TestCmd::Daemon(d) => assert!(matches!(
                d.action,
                Some(DaemonAction::Restart {
                    drain: true,
                    drain_timeout: 45
                })
            )),
            _ => panic!("expected daemon"),
        }
    }

}
