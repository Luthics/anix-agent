//! `anix-web` — Unified Layer 3 WebUI + optional embedded Layer 4 Hive Mesh Axum server.

pub mod engine;
pub mod server;

use std::net::SocketAddr;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;

use anix_hive::{AgentSpawner, DaemonConfig, HiveGateway, SpawnerConfig};
use clap::Args;
use uuid::Uuid;
use workbench_proto::ApprovalPolicy;

use crate::engine::{EngineConfig, WorkbenchEngine};
use crate::server::{AppState, HiveWebState, build_router};

#[derive(Debug, Args)]
pub struct WebCliArgs {
    /// Listen address (`127.0.0.1:3777` by default; pass `0.0.0.0:3777` for LAN/Tailscale access).
    #[arg(long = "bind", default_value = "127.0.0.1:3777")]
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
    #[arg(long = "token", env = "ANIX_WEB_TOKEN")]
    pub token: Option<String>,

    /// Disable token auth even on non-loopback addresses (not recommended on untrusted networks).
    #[arg(long = "no-auth")]
    pub no_auth: bool,

    /// Serve UI assets directly from a local directory instead of embedded assets (live dev mode).
    #[arg(long = "dev-ui", value_name = "DIR")]
    pub dev_ui: Option<PathBuf>,

    /// Enable embedded Hive Mesh router mounted on the same HTTP server (`/v1/*`, `/join.md`, `/api/hive/*`).
    #[arg(long = "hive")]
    pub hive: bool,

    /// Logical Hive node ID when `--hive` is active.
    #[arg(long = "hive-node-id", default_value = "local-hive")]
    pub hive_node_id: String,

    /// Gateway Maildir inbox path for embedded Hive router.
    #[arg(
        long = "hive-inbox",
        env = "ANIX_HIVE",
        default_value = "/tmp/anix-hive/gateway"
    )]
    pub hive_inbox: PathBuf,

    /// Optional static peers TOML registry for embedded Hive router.
    #[arg(long = "hive-peers")]
    pub hive_peers: Option<PathBuf>,

    /// Optional hot-reloaded `*.toml` peer cards directory for embedded Hive router.
    #[arg(long = "hive-peers-dir")]
    pub hive_peers_dir: Option<PathBuf>,

    /// Public/Tailscale `host:port` advertised to remote Hive peers (defaults to `--bind`).
    #[arg(long = "hive-advertise")]
    pub hive_advertise: Option<String>,

    /// Seed gateway URI (`hive://host:port`, repeatable) for bidirectional Gossip.
    #[arg(long = "hive-seed")]
    pub hive_seeds: Vec<String>,

    /// Optional shared Mesh auth token for `/v1/*` Hive endpoints.
    #[arg(long = "hive-token", env = "ANIX_HIVE_TOKEN")]
    pub hive_token: Option<String>,

    /// Also run the in-process Hive Agent Spawner peer when `--hive` is enabled.
    #[arg(long = "hive-spawner")]
    pub hive_spawner: bool,
}

pub fn run(args: WebCliArgs) -> ExitCode {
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

async fn run_server(cli: WebCliArgs) -> Result<(), Box<dyn std::error::Error>> {
    let cwd = match cli.cwd {
        Some(dir) => dir,
        None => std::env::current_dir()?,
    };

    let engine = WorkbenchEngine::start(EngineConfig {
        cwd: cwd.clone(),
        anix_bin: cli.anix_bin,
        acp_bin: cli.acp_bin,
        config_file: cli.config,
        base_shell: cli.shell,
        sandbox: cli.sandbox,
        mode: cli.mode,
    })?;

    let is_loopback = cli.bind.ip().is_loopback();
    let auth_token = if cli.no_auth {
        None
    } else if let Some(t) = cli.token.filter(|s| !s.trim().is_empty()) {
        Some(Arc::new(t))
    } else if !is_loopback {
        Some(Arc::new(Uuid::new_v4().simple().to_string()))
    } else {
        None
    };

    let listener = tokio::net::TcpListener::bind(cli.bind).await?;
    let local_addr = listener.local_addr()?;

    let hive_enabled = cli.hive
        || cli.hive_spawner
        || !cli.hive_seeds.is_empty()
        || cli.hive_peers.is_some()
        || cli.hive_peers_dir.is_some();

    let hive_shutdown = Arc::new(AtomicBool::new(false));
    let mut hive_threads: Vec<thread::JoinHandle<()>> = Vec::new();
    let hive_state = if hive_enabled {
        let advertise = cli
            .hive_advertise
            .clone()
            .unwrap_or_else(|| local_addr.to_string());
        let peers_dir = cli.hive_peers_dir.clone().or_else(|| {
            cli.hive_spawner.then(|| {
                cli.hive_inbox
                    .parent()
                    .unwrap_or(&cli.hive_inbox)
                    .join("peers")
            })
        });

        let daemon_cfg = DaemonConfig {
            node_id: cli.hive_node_id.clone(),
            inbox_dir: cli.hive_inbox.clone(),
            peers_file: cli.hive_peers.clone(),
            peers_dir: peers_dir.clone(),
            advertise_addr: Some(advertise.clone()),
            token: cli.hive_token.clone(),
            seeds: cli.hive_seeds.clone(),
            ..Default::default()
        };
        let mut gw = HiveGateway::open_embedded(daemon_cfg, advertise.clone())
            .map_err(|e| format!("failed starting embedded Hive gateway: {e}"))?;
        let mesh_shared = gw
            .mesh_shared()
            .ok_or("embedded Hive gateway missing shared mesh state")?;

        if cli.hive_spawner {
            let state_dir = cli
                .hive_inbox
                .parent()
                .unwrap_or(&cli.hive_inbox)
                .join("spawner");
            let sp_cfg = SpawnerConfig {
                node_id: cli.hive_node_id.clone(),
                state_dir,
                peers_dir: peers_dir.unwrap_or_else(|| PathBuf::from("/tmp/anix-hive/peers")),
                ..Default::default()
            };
            let mut sp = AgentSpawner::open(sp_cfg)
                .map_err(|e| format!("failed starting embedded Hive spawner: {e}"))?;
            let stop_sp = Arc::clone(&hive_shutdown);
            hive_threads.push(thread::spawn(move || sp.run_until(stop_sp)));
        }

        let stop_gw = Arc::clone(&hive_shutdown);
        hive_threads.push(thread::spawn(move || gw.run_until(stop_gw)));

        Some(HiveWebState {
            mesh_shared,
            gateway_inbox: cli.hive_inbox.clone(),
        })
    } else {
        None
    };

    let state = AppState {
        engine: engine.clone(),
        auth_token: auth_token.clone(),
        dev_ui_dir: cli.dev_ui.clone(),
        hive: hive_state.clone(),
        host_cache: Arc::new(tokio::sync::RwLock::new(None)),
    };
    let app = build_router(state);

    let display_host = if local_addr.ip().is_unspecified() {
        "127.0.0.1".to_owned()
    } else {
        local_addr.ip().to_string()
    };
    let url = match auth_token.as_deref() {
        Some(tok) => format!("http://{display_host}:{}/?token={tok}", local_addr.port()),
        None => format!("http://{display_host}:{}/", local_addr.port()),
    };

    eprintln!("◈ anix-agent web v{}", env!("CARGO_PKG_VERSION"));
    eprintln!("  url:  {url}");
    eprintln!("  cwd:  {}", cwd.display());
    if let Some(ref hs) = hive_state {
        eprintln!(
            "  hive: node={} advertise={} inbox={}",
            hs.mesh_shared.node_id,
            hs.mesh_shared.advertise,
            hs.gateway_inbox.display()
        );
    }
    if let Some(ref dev_dir) = cli.dev_ui {
        eprintln!("  ui:   dev ({})", dev_dir.display());
    }
    eprintln!("  press Ctrl+C to stop");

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

    hive_shutdown.store(true, Ordering::SeqCst);
    for h in hive_threads {
        let _ = h.join();
    }

    Ok(())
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
