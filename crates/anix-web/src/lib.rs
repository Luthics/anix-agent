//! `anix-web` — Unified Layer 3 WebUI + optional embedded Layer 4 Hive Mesh Axum server.

pub mod proxy;
pub mod server;
pub mod service;
pub use workbench_host::{attach, engine};

use std::io;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;

use anix_hive::{
    DaemonConfig, HiveGateway, HiveReconciler, HiveStackConfig, NetworkReloadConfig, SpawnerConfig,
    resolve_default_config_path,
};
use clap::{Args, Subcommand};
use uuid::Uuid;
use workbench_core::hostclient::HostClient;
use workbench_core::platform::{StopSignal, signal_pid};
use workbench_proto::{ApprovalPolicy, HostFrame};

use crate::engine::{EngineConfig, WorkbenchEngine};
use crate::proxy::{ProxyState, bind_internal_web_socket, build_proxy_router, is_web_socket_alive};
use crate::server::{AppState, HiveWebState, build_router};

#[derive(Debug, Args)]
pub struct WebCliArgs {
    /// Optional lifecycle action (`status`, `start`, `stop`, `restart`, `install`, `uninstall`).
    /// Omit to run the WebUI server in the foreground.
    #[command(subcommand)]
    pub action: Option<WebAction>,

    /// Listen address (`127.0.0.1:3777` by default; pass `0.0.0.0:3777` for LAN/Tailscale access).
    #[arg(long = "bind", default_value = "127.0.0.1:3777", global = true)]
    pub bind: SocketAddr,

    /// Workspace directory (defaults to current directory).
    #[arg(long = "cwd", value_name = "DIR")]
    pub cwd: Option<PathBuf>,

    /// Explicit `config.toml` forwarded to `anix --config`.
    #[arg(long = "config", value_name = "FILE")]
    pub config: Option<PathBuf>,

    /// Underlying shell binary wrapped by `approve-wrap` (default: `msh`; pass `none` for pure-text).
    #[arg(long = "shell")]
    pub shell: Option<String>,

    /// Initial approval policy (`ask`, `auto`, or `plan`).
    #[arg(long = "mode", value_enum)]
    pub mode: Option<ApprovalPolicy>,

    /// Explicit path to the Layer 1 `anix` executable.
    #[arg(long = "anix-bin", value_name = "PATH")]
    pub anix_bin: Option<PathBuf>,

    /// Explicit path to the ACP bridge executable (defaults to current `anix-agent`).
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

    /// Optional Bearer / `?token=` auth secret (auto-generated when binding non-loopback).
    #[arg(long = "token", env = "ANIX_WEB_TOKEN", global = true)]
    pub token: Option<String>,

    /// Disable token auth even on non-loopback addresses (not recommended on untrusted networks).
    #[arg(long = "no-auth", global = true)]
    pub no_auth: bool,

    /// Serve UI assets directly from a local directory instead of embedded assets (live dev mode).
    #[arg(long = "dev-ui", value_name = "DIR", global = true)]
    pub dev_ui: Option<PathBuf>,

    /// Path of the local host socket that TUIs (`anix-agent --attach`) can attach to.
    #[arg(
        long = "socket",
        env = "ANIX_AGENT_SOCKET",
        value_name = "PATH",
        global = true
    )]
    pub socket: Option<PathBuf>,

    /// Do not expose the local host socket (web-only mode).
    #[arg(long = "no-socket")]
    pub no_socket: bool,

    /// Internal flag used by `anix-agent web install/start` to always proxy to `anix-agent daemon`
    /// (ensuring the daemon stays the sole owner of `host.sock` and workers across OS reboots).
    #[arg(long = "proxy-only", hide = true)]
    pub proxy_only: bool,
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
}

/// Arguments for `anix-agent daemon` (headless host: owns all workers, no HTTP server).
#[derive(Debug, Args)]
pub struct DaemonCliArgs {
    /// Optional lifecycle action (`status` or `stop`). Omit to run the host daemon in foreground.
    #[command(subcommand)]
    pub action: Option<DaemonAction>,

    /// Workspace directory (defaults to current directory).
    #[arg(long = "cwd", value_name = "DIR")]
    pub cwd: Option<PathBuf>,

    /// Local host socket path (defaults to `<state dir>/anix-agent/host.sock`).
    #[arg(
        long = "socket",
        env = "ANIX_AGENT_SOCKET",
        value_name = "PATH",
        global = true
    )]
    pub socket: Option<PathBuf>,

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

fn build_web_service_spec(
    cli: &WebCliArgs,
    generate_persistent_token: bool,
) -> service::WebServiceSpec {
    let sock_path = cli
        .socket
        .clone()
        .unwrap_or_else(HostClient::default_socket_path);
    let token = if cli.no_auth {
        None
    } else if let Some(t) = cli.token.as_deref().filter(|s| !s.trim().is_empty()) {
        Some(t.to_owned())
    } else if generate_persistent_token && !cli.bind.ip().is_loopback() {
        Some(resolve_default_web_token(&sock_path))
    } else {
        None
    };
    service::WebServiceSpec {
        bind: cli.bind,
        sock_path,
        token,
        no_auth: cli.no_auth,
        dev_ui: cli.dev_ui.clone(),
    }
}

/// Resolve the default auth token for non-loopback `anix-agent web` binds when `--token` /
/// `ANIX_WEB_TOKEN` is not set:
/// 1. Reuse the shared Hive Mesh `token` from `hive.toml` so every node in the same cluster
///    shares one consistent access token across devices and restarts.
/// 2. Otherwise read (or generate once and persist `0600`) `<state_dir>/web.token`.
fn resolve_default_web_token(sock_path: &Path) -> String {
    let hive_token = {
        let cfg_path = resolve_default_config_path();
        if cfg_path.is_file() {
            HiveStackConfig::load(&cfg_path)
                .ok()
                .and_then(|cfg| cfg.token)
                .map(|t| t.trim().to_owned())
                .filter(|t| !t.is_empty())
        } else {
            None
        }
    };
    let state_dir = sock_path
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(std::env::temp_dir);
    resolve_default_web_token_with(hive_token.as_deref(), &state_dir)
}

fn resolve_default_web_token_with(hive_token: Option<&str>, state_dir: &Path) -> String {
    if let Some(tok) = hive_token.map(str::trim).filter(|s| !s.is_empty()) {
        return tok.to_owned();
    }
    let token_path = state_dir.join("web.token");
    if let Ok(existing) = std::fs::read_to_string(&token_path) {
        let trimmed = existing.trim();
        if !trimmed.is_empty() {
            return trimmed.to_owned();
        }
    }
    let generated = Uuid::new_v4().simple().to_string();
    let _ = std::fs::create_dir_all(state_dir);
    let _ = std::fs::write(&token_path, format!("{generated}\n"));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&token_path, std::fs::Permissions::from_mode(0o600));
    }
    generated
}

fn run_web_action(action: &WebAction, cli: &WebCliArgs) -> ExitCode {
    let sock_path = cli
        .socket
        .clone()
        .unwrap_or_else(HostClient::default_socket_path);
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
                    cli.bind, svc.backend
                )
            };
            let daemon_live = HostClient::try_connect(&sock_path).is_some();
            if let Some(st) = service::read_live_web_state(&sock_path) {
                println!("◈ anix-agent web: running");
                println!(
                    "  pid:     {} ({})",
                    st.pid,
                    if st.proxy_mode { "proxy" } else { "standalone" }
                );
                println!("  url:     {}", st.url);
                println!("  bind:    {}", st.bind);
                println!(
                    "  auth:    {}",
                    if st.auth_enabled { "token" } else { "disabled" }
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
            let spec = build_web_service_spec(cli, false);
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
            let spec = build_web_service_spec(cli, false);
            match service::restart_web(&spec) {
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
            let spec = build_web_service_spec(cli, true);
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
    }
}

fn format_web_url(local_addr: SocketAddr, auth_token: Option<&String>) -> String {
    let display_host = if local_addr.ip().is_unspecified() {
        "127.0.0.1".to_owned()
    } else {
        local_addr.ip().to_string()
    };
    match auth_token {
        Some(tok) => format!("http://{display_host}:{}/?token={tok}", local_addr.port()),
        None => format!("http://{display_host}:{}/", local_addr.port()),
    }
}

async fn run_server(cli: WebCliArgs) -> Result<(), Box<dyn std::error::Error>> {
    let cwd = match cli.cwd {
        Some(ref dir) => dir.clone(),
        None => std::env::current_dir()?,
    };

    let host_sock_path = (!cli.no_socket).then(|| {
        cli.socket
            .clone()
            .unwrap_or_else(HostClient::default_socket_path)
    });

    let is_loopback = cli.bind.ip().is_loopback();
    let auth_token = if cli.no_auth {
        None
    } else if let Some(t) = cli.token.as_deref().filter(|s| !s.trim().is_empty()) {
        Some(Arc::new(t.to_owned()))
    } else if !is_loopback {
        let token_sock = host_sock_path
            .clone()
            .unwrap_or_else(HostClient::default_socket_path);
        Some(Arc::new(resolve_default_web_token(&token_sock)))
    } else {
        None
    };

    // If a live `anix-agent daemon` (or primary `anix-agent web`) is already hosting `web.sock`,
    // attach as a lightweight HTTP/WS proxy so TUI and WebUI share the exact same live workers
    // regardless of which was started first.
    // When launched with `--proxy-only` (via `anix-agent web install/start`), ensure the host
    // daemon is running first so `daemon` always remains the sole owner of `host.sock` & workers.
    if let Some(ref host_path) = host_sock_path {
        let web_sock = HostClient::web_socket_path(host_path);
        if is_web_socket_alive(&web_sock).await {
            return run_web_proxy(&cli, &cwd, host_path, &web_sock, auth_token).await;
        }
        if cli.proxy_only {
            let hp = host_path.clone();
            let _ = tokio::task::spawn_blocking(move || service::start_daemon(&hp)).await;
            return run_web_proxy(&cli, &cwd, host_path, &web_sock, auth_token).await;
        }
    }

    let engine = WorkbenchEngine::start(EngineConfig {
        cwd: cwd.clone(),
        anix_bin: cli.anix_bin.clone(),
        acp_bin: cli.acp_bin.clone(),
        config_file: cli.config.clone(),
        base_shell: cli.shell.clone(),
        sandbox: cli.sandbox.clone(),
        mode: cli.mode,
    })?;

    let listener = tokio::net::TcpListener::bind(cli.bind).await?;
    let local_addr = listener.local_addr()?;

    let hive_shutdown = Arc::new(AtomicBool::new(false));
    let state_dir = host_sock_path
        .as_ref()
        .and_then(|p| p.parent())
        .map(Path::to_path_buf)
        .unwrap_or_else(std::env::temp_dir);
    let (hive_state, hive_threads) =
        match start_embedded_daemon_hive(&engine, &state_dir, &hive_shutdown) {
            Some((hs, threads)) => (Some(hs), threads),
            None => (None, Vec::new()),
        };

    let mut internal_web_sock_path: Option<PathBuf> = None;
    let host_socket = if let Some(ref path) = host_sock_path {
        match attach::serve(engine.clone(), path) {
            Ok(sock) => {
                let web_sock = HostClient::web_socket_path(path);
                if let Ok((uds_listener, internal_token)) = bind_internal_web_socket(&web_sock) {
                    if let Some(ref hs) = hive_state {
                        hs.mesh_shared.set_workbench_web_sock(web_sock.clone());
                    }
                    let internal_app = build_router(AppState {
                        engine: engine.clone(),
                        auth_token: internal_token.map(Arc::new),
                        dev_ui_dir: None,
                        hive: hive_state.clone(),
                        host_cache: Arc::new(tokio::sync::RwLock::new(None)),
                        shutdown_notify: None,
                    });
                    tokio::spawn(async move {
                        let _ = axum::serve(uds_listener, internal_app).await;
                    });
                    internal_web_sock_path = Some(web_sock);
                }
                Some(sock)
            }
            Err(err) => {
                eprintln!(
                    "  warn: host socket `{}` unavailable ({err}); TUI attach disabled",
                    path.display()
                );
                None
            }
        }
    } else {
        None
    };

    let state = AppState {
        engine: engine.clone(),
        auth_token: auth_token.clone(),
        dev_ui_dir: cli.dev_ui.clone(),
        hive: hive_state.clone(),
        host_cache: Arc::new(tokio::sync::RwLock::new(None)),
        shutdown_notify: None,
    };
    let app = build_router(state);

    print_web_banner(
        local_addr,
        auth_token.as_deref(),
        &cwd,
        hive_state.as_ref(),
        host_socket.as_ref().map(|s| s.path()),
        false,
        cli.dev_ui.as_deref(),
    );

    let state_sock = host_sock_path
        .clone()
        .unwrap_or_else(HostClient::default_socket_path);
    service::write_web_runtime_state(
        &state_sock,
        &service::WebRuntimeState {
            pid: std::process::id(),
            bind: local_addr.to_string(),
            url: format_web_url(local_addr, auth_token.as_deref()),
            auth_enabled: auth_token.is_some(),
            proxy_mode: false,
            socket: host_socket.as_ref().map(|s| s.path().display().to_string()),
        },
    );

    let shutdown_engine = engine.clone();
    let shutdown_hive = Arc::clone(&hive_shutdown);
    axum::serve(listener, app)
        .with_graceful_shutdown(async move {
            shutdown_signal().await;
            eprintln!("\n◈ anix-agent web shutting down...");
            shutdown_hive.store(true, Ordering::SeqCst);
            shutdown_engine.shutdown();
        })
        .await?;

    service::clear_web_runtime_state_if_owned(&state_sock);

    hive_shutdown.store(true, Ordering::SeqCst);
    for h in hive_threads {
        let _ = h.join();
    }
    if let Some(ref sock) = host_socket {
        let _ = std::fs::remove_file(sock.path());
    }
    if let Some(ref wsock) = internal_web_sock_path {
        let _ = std::fs::remove_file(wsock);
    }

    Ok(())
}

async fn run_web_proxy(
    cli: &WebCliArgs,
    cwd: &Path,
    host_sock: &Path,
    web_sock: &Path,
    auth_token: Option<Arc<String>>,
) -> Result<(), Box<dyn std::error::Error>> {
    let listener = tokio::net::TcpListener::bind(cli.bind).await?;
    let local_addr = listener.local_addr()?;

    let app = build_proxy_router(ProxyState {
        web_sock: web_sock.to_path_buf(),
        auth_token: auth_token.clone(),
        dev_ui_dir: cli.dev_ui.clone(),
    });

    print_web_banner(
        local_addr,
        auth_token.as_deref(),
        cwd,
        None,
        Some(host_sock),
        true,
        cli.dev_ui.as_deref(),
    );

    service::write_web_runtime_state(
        host_sock,
        &service::WebRuntimeState {
            pid: std::process::id(),
            bind: local_addr.to_string(),
            url: format_web_url(local_addr, auth_token.as_deref()),
            auth_enabled: auth_token.is_some(),
            proxy_mode: true,
            socket: Some(host_sock.display().to_string()),
        },
    );

    axum::serve(listener, app)
        .with_graceful_shutdown(async move {
            shutdown_signal().await;
            eprintln!("\n◈ anix-agent web detaching from host daemon...");
        })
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

    let (daemon_cfg, initial_deployments, node_labels, hive_state_root) =
        if let Some(ref cfg) = loaded_cfg {
            (
                cfg.to_daemon_config(),
                cfg.deployments.clone(),
                cfg.labels.clone(),
                cfg.resolved_state_dir(),
            )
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
                Vec::new(),
                Default::default(),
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

    let mut threads = Vec::new();
    let stop_gw = Arc::clone(shutdown);
    threads.push(thread::spawn(move || gw.run_until(stop_gw)));

    // Declarative Reconciler + Live Network Hot-Reload loop (`[[deployment]]` Scale-to-Zero +
    // self-healing + `hive apply` / `hive join` / `hive invite` zero-downtime hot-reload).
    let (reconcile_tx, reconcile_rx) = std::sync::mpsc::channel::<Option<PathBuf>>();
    let rec_mesh = Arc::clone(&mesh_shared);
    let reload_mesh = Arc::clone(&mesh_shared);
    let rec_inbox = gateway_inbox.clone();
    let rec_anix = Some(engine.anix_bin());
    let stop_rec = Arc::clone(shutdown);
    threads.push(thread::spawn(move || {
        let mut reconciler =
            HiveReconciler::new(rec_mesh, hive_state_root, rec_inbox, node_labels, rec_anix);
        let mut active_cfg_path = default_cfg_path;
        let mut desired = initial_deployments;
        reconciler.reconcile(&desired);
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
                            direct_reachable: cfg
                                .direct_reachable
                                .unwrap_or(cfg.advertise.is_some()),
                            labels: cfg.labels.clone(),
                            taints: cfg.taints.clone(),
                        });
                        desired = cfg.deployments;
                    }
                }
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
            }
            reconciler.reconcile(&desired);
        }
        reconciler.shutdown();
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
    auth_token: Option<&String>,
    cwd: &Path,
    hive_state: Option<&HiveWebState>,
    host_sock: Option<&Path>,
    attached_proxy: bool,
    dev_ui: Option<&Path>,
) {
    let display_host = if local_addr.ip().is_unspecified() {
        "127.0.0.1".to_owned()
    } else {
        local_addr.ip().to_string()
    };
    let url = match auth_token {
        Some(tok) => format!("http://{display_host}:{}/?token={tok}", local_addr.port()),
        None => format!("http://{display_host}:{}/", local_addr.port()),
    };

    eprintln!("◈ anix-agent web v{}", workbench_proto::APP_VERSION);
    eprintln!("  url:  {url}");
    eprintln!("  cwd:  {}", cwd.display());
    if let Some(hs) = hive_state {
        eprintln!(
            "  hive: node={} advertise={} inbox={}",
            hs.mesh_shared.node_id,
            hs.mesh_shared.advertise(),
            hs.gateway_inbox.display()
        );
    }
    if let Some(sock) = host_sock {
        if attached_proxy {
            eprintln!("  host: attached to running daemon ({})", sock.display());
        } else {
            eprintln!("  host: {} (attach: anix-agent)", sock.display());
        }
    }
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
    let path = args
        .socket
        .clone()
        .unwrap_or_else(HostClient::default_socket_path);
    match args.action {
        Some(DaemonAction::Status) => return run_daemon_status(&path),
        Some(DaemonAction::Start) => return run_daemon_start(&path),
        Some(DaemonAction::Stop) => return run_daemon_stop(&path),
        Some(DaemonAction::Restart) => return run_daemon_restart(&path),
        Some(DaemonAction::Install) => return run_daemon_install(&path),
        Some(DaemonAction::Uninstall) => return run_daemon_uninstall(&path),
        None => {}
    }

    let cwd = match args.cwd {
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
            if let Some(ref hs) = daemon_hive_for_web {
                hs.mesh_shared.set_workbench_web_sock(web_sock_run.clone());
            }
            let internal_shutdown = Arc::new(tokio::sync::Notify::new());
            let wait_shutdown = Arc::clone(&internal_shutdown);
            let internal_app = build_router(AppState {
                engine: web_engine,
                auth_token: internal_token.map(Arc::new),
                dev_ui_dir: None,
                hive: daemon_hive_for_web,
                host_cache: Arc::new(tokio::sync::RwLock::new(None)),
                shutdown_notify: Some(internal_shutdown),
            });
            let _ = axum::serve(listener, internal_app)
                .with_graceful_shutdown(async move {
                    tokio::select! {
                        _ = shutdown_signal() => {}
                        _ = wait_shutdown.notified() => {}
                    }
                })
                .await;
        } else {
            shutdown_signal().await;
        }
    });

    eprintln!("\n◈ anix-agent daemon shutting down...");
    hive_shutdown.store(true, Ordering::SeqCst);
    engine.shutdown();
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
    use std::io::{Read, Write};

    #[cfg(unix)]
    let (mut stream, auth_header) = {
        let s = std::os::unix::net::UnixStream::connect(web_sock).ok()?;
        let _ = s.set_read_timeout(Some(std::time::Duration::from_secs(2)));
        (s, String::new())
    };
    #[cfg(not(unix))]
    let (mut stream, auth_header) = {
        let (addr, tok) = workbench_core::hostclient::read_loopback_descriptor(web_sock).ok()?;
        let s = std::net::TcpStream::connect(&addr).ok()?;
        let _ = s.set_read_timeout(Some(std::time::Duration::from_secs(2)));
        (s, format!("Authorization: Bearer {tok}\r\n"))
    };

    let req = format!(
        "GET /api/hive/status HTTP/1.1\r\nHost: localhost\r\n{auth_header}Connection: close\r\n\r\n"
    );
    stream.write_all(req.as_bytes()).ok()?;
    let mut raw = String::new();
    stream.read_to_string(&mut raw).ok()?;
    let (_, body) = raw.split_once("\r\n\r\n")?;
    let v: serde_json::Value = serde_json::from_str(body).ok()?;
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

fn run_daemon_start(path: &Path) -> ExitCode {
    match service::start_daemon(path) {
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
    use std::io::{Read, Write};

    #[cfg(unix)]
    let (mut stream, auth_header) = {
        let Ok(s) = std::os::unix::net::UnixStream::connect(web_sock) else {
            return false;
        };
        let _ = s.set_read_timeout(Some(std::time::Duration::from_secs(2)));
        (s, String::new())
    };
    #[cfg(not(unix))]
    let (mut stream, auth_header) = {
        let Ok((addr, tok)) = workbench_core::hostclient::read_loopback_descriptor(web_sock) else {
            return false;
        };
        let Ok(s) = std::net::TcpStream::connect(&addr) else {
            return false;
        };
        let _ = s.set_read_timeout(Some(std::time::Duration::from_secs(2)));
        (s, format!("Authorization: Bearer {tok}\r\n"))
    };

    let req = format!(
        "POST /api/internal/shutdown HTTP/1.1\r\nHost: localhost\r\n{auth_header}Content-Length: 0\r\nConnection: close\r\n\r\n"
    );
    if stream.write_all(req.as_bytes()).is_err() {
        return false;
    }
    let _ = stream.flush();
    let mut raw = String::new();
    let _ = stream.read_to_string(&mut raw);
    raw.starts_with("HTTP/1.1 200")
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

fn run_daemon_restart(path: &Path) -> ExitCode {
    if service::service_info().installed {
        // If an older manually spawned daemon was holding the lock, stop it first.
        let _ = service::stop_os_service_if_installed();
        let _ = stop_process_by_socket(path);
        match service::start_daemon(path) {
            Ok(mode) => {
                let pid_str = probe_host_hello(path)
                    .map(|(pid, _, _)| format!(" (pid={pid})"))
                    .unwrap_or_default();
                println!("◈ restarted anix-agent daemon via {mode}{pid_str}");
                return ExitCode::SUCCESS;
            }
            Err(err) => {
                eprintln!("anix-agent daemon restart: {err}");
                return ExitCode::FAILURE;
            }
        }
    }

    if let Err(err) = stop_process_by_socket(path) {
        eprintln!("anix-agent daemon restart: {err}");
        return ExitCode::FAILURE;
    }
    match service::spawn_detached_daemon(path) {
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

fn run_daemon_install(path: &Path) -> ExitCode {
    // Gracefully hand off any manually-spawned daemon so the OS service owns `host.lock`.
    let _ = stop_process_by_socket(path);
    match service::install_os_service(path) {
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
mod token_tests {
    use super::*;

    #[test]
    fn default_web_token_reuses_hive_token_or_persists_locally() {
        let dir = std::env::temp_dir().join(format!("anix-web-tok-{}", Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();

        // 1. When a Hive cluster token is configured, always reuse it.
        assert_eq!(
            resolve_default_web_token_with(Some("anix_shared_cluster_tok"), &dir),
            "anix_shared_cluster_tok"
        );
        assert!(!dir.join("web.token").exists());

        // 2. Without a Hive token, generate once and persist identically across restarts.
        let first = resolve_default_web_token_with(None, &dir);
        assert!(!first.is_empty());
        assert!(dir.join("web.token").is_file());
        let second = resolve_default_web_token_with(None, &dir);
        assert_eq!(first, second);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
