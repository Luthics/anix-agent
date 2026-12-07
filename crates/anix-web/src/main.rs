//! `anix-web` — Single-binary Layer 3 WebUI workbench server for Anix.

mod engine;
mod server;

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;

use clap::{Parser, Subcommand};
use uuid::Uuid;
use workbench_proto::ApprovalPolicy;

use crate::engine::{EngineConfig, WorkbenchEngine};
use crate::server::{AppState, build_router};

#[derive(Debug, Parser)]
#[command(
    name = "anix-web",
    version,
    about = "Single-binary Layer 3 WebUI workbench server for Anix",
    args_conflicts_with_subcommands = true
)]
struct Cli {
    /// Listen address (`127.0.0.1:3777` by default; pass `0.0.0.0:3777` for LAN/Tailscale access).
    #[arg(long = "bind", default_value = "127.0.0.1:3777")]
    bind: SocketAddr,

    /// Workspace directory (defaults to current directory).
    #[arg(long = "cwd", value_name = "DIR")]
    cwd: Option<PathBuf>,

    /// Explicit `config.toml` forwarded to `anix --config`.
    #[arg(long = "config", value_name = "FILE")]
    config: Option<PathBuf>,

    /// Underlying shell binary wrapped by `approve-wrap` (default: `msh`; pass `none` for pure-text).
    #[arg(long = "shell")]
    shell: Option<String>,

    /// Initial approval policy (`ask`, `auto`, or `plan`).
    #[arg(long = "mode", value_enum)]
    mode: Option<ApprovalPolicy>,

    /// Explicit path to the Layer 1 `anix` executable.
    #[arg(long = "anix-bin", value_name = "PATH")]
    anix_bin: Option<PathBuf>,

    /// Explicit path to the Layer 4 `anix-acp` executable.
    #[arg(long = "acp-bin", value_name = "PATH")]
    acp_bin: Option<PathBuf>,

    /// Enable Linux Landlock sandbox forwarded to `anix --sandbox`.
    #[arg(
        long = "sandbox",
        num_args = 0..=1,
        require_equals = true,
        default_missing_value = "best-effort"
    )]
    sandbox: Option<String>,

    /// Optional Bearer / `?token=` auth secret (auto-generated when binding non-loopback).
    #[arg(long = "token", env = "ANIX_WEB_TOKEN")]
    token: Option<String>,

    /// Disable token auth even on non-loopback addresses (not recommended on untrusted networks).
    #[arg(long = "no-auth")]
    no_auth: bool,

    /// Serve UI assets directly from a local directory instead of embedded assets (live dev mode).
    #[arg(long = "dev-ui", value_name = "DIR")]
    dev_ui: Option<PathBuf>,

    #[command(subcommand)]
    command: Option<SubCommand>,
}

#[derive(Debug, Subcommand)]
enum SubCommand {
    /// Internal Layer 3 shell wrapper invoked by `anix` via `--shell "anix-web approve-wrap --ipc <SOCK> -- <SHELL>"`.
    #[command(name = "approve-wrap")]
    ApproveWrap {
        #[arg(long = "ipc", value_name = "SOCK")]
        ipc: PathBuf,
        #[arg(long = "worker-id", default_value = "main")]
        worker_id: String,
        #[arg(last = true, required = true)]
        wrapped: Vec<String>,
    },
}

fn main() -> std::process::ExitCode {
    let cli = Cli::parse();

    if let Some(SubCommand::ApproveWrap {
        ipc,
        worker_id,
        wrapped,
    }) = cli.command
    {
        return workbench_core::approve::run_approve_wrap(&ipc, &worker_id, &wrapped);
    }

    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("failed to build tokio runtime");

    if let Err(err) = rt.block_on(run_server(cli)) {
        eprintln!("anix-web: {err}");
        return std::process::ExitCode::FAILURE;
    }
    std::process::ExitCode::SUCCESS
}

async fn run_server(cli: Cli) -> Result<(), Box<dyn std::error::Error>> {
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

    let state = AppState {
        engine: engine.clone(),
        auth_token: auth_token.clone(),
        dev_ui_dir: cli.dev_ui.clone(),
    };
    let app = build_router(state);

    let listener = tokio::net::TcpListener::bind(cli.bind).await?;
    let local_addr = listener.local_addr()?;

    let display_host = if local_addr.ip().is_unspecified() {
        "127.0.0.1".to_owned()
    } else {
        local_addr.ip().to_string()
    };
    let url = match auth_token.as_deref() {
        Some(tok) => format!("http://{display_host}:{}/?token={tok}", local_addr.port()),
        None => format!("http://{display_host}:{}/", local_addr.port()),
    };

    eprintln!("◈ anix-web v{}", env!("CARGO_PKG_VERSION"));
    eprintln!("  url:  {url}");
    eprintln!("  cwd:  {}", cwd.display());
    if let Some(ref dev_dir) = cli.dev_ui {
        eprintln!("  ui:   dev ({})", dev_dir.display());
    }
    eprintln!("  press Ctrl+C to stop");

    let shutdown_engine = engine.clone();
    axum::serve(listener, app)
        .with_graceful_shutdown(async move {
            shutdown_signal().await;
            eprintln!("\n◈ anix-web shutting down workers...");
            shutdown_engine.shutdown();
        })
        .await?;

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
