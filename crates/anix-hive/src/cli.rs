use std::fs;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::thread;
use std::time::{Duration, Instant};

use clap::Subcommand;
use uuid::Uuid;

use crate::maildir::MultiDirWatcher;
use crate::{
    AgentSpawner, DaemonConfig, HiveGateway, HiveRouter, HiveStackConfig, LogicalTarget,
    MaildirEnvelope, MaildirHeaders, RouterConfig, RoutingMeta, SpawnerConfig,
    install_shutdown_handler, maildir, registry, resolve_default_config_path, run_stack,
    starter_config_toml, user_config_path,
};

#[derive(Debug, Subcommand)]
pub enum HiveCommand {
    /// Start the unified Hive stack from a single `hive.toml` (daemon + optional spawner, webui, and sidecars).
    Up {
        /// Path to `hive.toml` (defaults to `./hive.toml` or `~/.config/anix-hive/hive.toml`).
        #[arg(short, long, env = "ANIX_HIVE_CONFIG")]
        config: Option<PathBuf>,
        /// Force-enable the in-process Agent Spawner (overrides `[spawner].enabled`).
        #[arg(long, conflicts_with = "no_spawner")]
        spawner: bool,
        /// Force-disable the in-process Agent Spawner (overrides `[spawner].enabled`).
        #[arg(long)]
        no_spawner: bool,
        /// Force-enable `anix-hive-webui` (overrides `[webui].enabled`).
        #[arg(long, conflicts_with = "no_webui")]
        webui: bool,
        /// Force-disable `anix-hive-webui` (overrides `[webui].enabled`).
        #[arg(long)]
        no_webui: bool,
        /// Enable verbose routing/spawner logs (overrides `verbose` in config).
        #[arg(short, long)]
        verbose: bool,
    },
    /// Generate a starter `hive.toml` configuration file for `anix-hive up`.
    Init {
        /// Destination file path (defaults to `~/.config/anix-hive/hive.toml`).
        #[arg(short, long)]
        output: Option<PathBuf>,
        /// Node ID written into the starter config.
        #[arg(long, default_value = "local-hive")]
        node_id: String,
        /// Overwrite an existing file if present.
        #[arg(long)]
        force: bool,
    },
    /// Run a local Hive gateway Maildir daemon (with optional HTTP Mesh listener & gossip).
    Daemon {
        /// Unique logical node ID of this gateway (recorded in Anix-X-Route-Path).
        #[arg(long, default_value = "local-hive")]
        node_id: String,
        /// Gateway Maildir path monitored for inbound routed envelopes.
        #[arg(long, env = "ANIX_HIVE")]
        inbox: PathBuf,
        /// Static peers TOML registry (`[[peer]]`).
        #[arg(long)]
        peers: Option<PathBuf>,
        /// Optional directory of `*.toml` peer capability cards (hot-reloaded).
        #[arg(long)]
        peers_dir: Option<PathBuf>,
        /// Optional directory containing `anix-hive-transport-<scheme>` executable plugins.
        #[arg(long)]
        plugins_dir: Option<PathBuf>,
        /// Optional TCP bind address for cross-machine Mesh HTTP server (e.g. `0.0.0.0:19001`).
        #[arg(long)]
        listen: Option<String>,
        /// Advertised `host:port` reachable by remote gateways (e.g. `100.64.0.1:19001`).
        #[arg(long)]
        advertise: Option<String>,
        /// Optional LAN `host:port` fallback hint displayed in `/join.md`.
        #[arg(long)]
        lan_hint: Option<String>,
        /// Optional shared Mesh auth token (`ANIX_HIVE_TOKEN`).
        #[arg(long, env = "ANIX_HIVE_TOKEN")]
        token: Option<String>,
        /// Seed gateway URI (`hive://host:port`, repeatable) for automatic bidirectional gossip.
        #[arg(long = "seed")]
        seeds: Vec<String>,
        /// Optional custom Markdown file served at `GET /join.md`.
        #[arg(long)]
        join_md: Option<PathBuf>,
        /// Maildir poll interval in milliseconds.
        #[arg(long, default_value_t = 50)]
        poll_ms: u64,
        /// Maximum failover attempts per inbound request.
        #[arg(long, default_value_t = 3)]
        max_attempts: u8,
        /// Default per-hop reply timeout in milliseconds.
        #[arg(long, default_value_t = 60_000)]
        default_timeout_ms: u64,
        /// Print live routing, gossip, and failover logs to stderr.
        #[arg(short, long)]
        verbose: bool,
    },
    /// Run an opt-in Agent Spawner Peer advertising `cap://spawn.<node_id>` & `cap://spawn.agent`.
    Spawner {
        /// Host gateway node ID (advertises `spawn.<node_id>` and `spawn.agent`).
        #[arg(long, default_value = "local-hive")]
        node_id: String,
        /// State directory holding spawner inbox and spawned agent WAL/inboxes.
        #[arg(long, default_value = "/tmp/anix-hive/spawner")]
        state_dir: PathBuf,
        /// Local `anix-hive` `--peers-dir` where peer cards are hot-registered.
        #[arg(long, default_value = "/tmp/anix-hive/peers")]
        peers_dir: PathBuf,
        /// Directory containing `*.agent` files (defaults to `~/.config/anix/agents`).
        #[arg(long)]
        agents_dir: Option<PathBuf>,
        /// Maximum concurrent resident agents allowed on this host.
        #[arg(long, default_value_t = 8)]
        max_agents: usize,
        /// Maildir poll interval in milliseconds.
        #[arg(long, default_value_t = 50)]
        poll_ms: u64,
        /// Verbose lifecycle logs to stderr.
        #[arg(short, long)]
        verbose: bool,
    },
    /// Send a logically addressed message through a Hive gateway Maildir (`Anix-X-To`).
    Send {
        /// Gateway Maildir path (defaults to `$ANIX_HIVE`).
        #[arg(long, env = "ANIX_HIVE")]
        gateway: PathBuf,
        /// Logical target URI (`peer://...`, `cap://...`, or `swarm://...`).
        target: String,
        /// Wait synchronously for the routed reply and print it to stdout.
        #[arg(long)]
        wait: bool,
        /// Max seconds to wait when `--wait` is enabled (exit 124 on timeout).
        #[arg(long)]
        timeout: Option<u64>,
        /// Remaining max hops (`Anix-X-Hop-Limit`).
        #[arg(long, default_value_t = 4)]
        hop_limit: u8,
        /// Optional budget propagated in `Anix-X-Budget`.
        #[arg(long)]
        budget: Option<u64>,
        /// Optional sender label (`Anix-From`).
        #[arg(long)]
        from: Option<String>,
        /// Optional comma-separated peer IDs to exclude (`Anix-X-Exclude`).
        #[arg(long)]
        exclude: Option<String>,
        /// Message body (reads stdin if omitted).
        message: Vec<String>,
    },
    /// Dry-run candidate ranking for a logical target URI.
    Resolve {
        /// Static peers TOML registry (`[[peer]]`).
        #[arg(long)]
        peers: Option<PathBuf>,
        /// Optional directory of `*.toml` peer capability cards.
        #[arg(long)]
        peers_dir: Option<PathBuf>,
        /// Local gateway node ID (excluded from candidates to prevent self-loops).
        #[arg(long, default_value = "local-hive")]
        node_id: String,
        /// Optional comma-separated peer IDs to exclude.
        #[arg(long)]
        exclude: Option<String>,
        /// Logical target URI (`peer://...`, `cap://...`, or `swarm://...`).
        target: String,
    },
    /// List registered peers and their advertised capabilities.
    Peers {
        /// Static peers TOML registry (`[[peer]]`).
        #[arg(long)]
        peers: Option<PathBuf>,
        /// Optional directory of `*.toml` peer capability cards.
        #[arg(long)]
        peers_dir: Option<PathBuf>,
    },
}

pub fn run(command: HiveCommand) -> ExitCode {
    match command {
        HiveCommand::Up {
            config,
            spawner,
            no_spawner,
            webui,
            no_webui,
            verbose,
        } => {
            let cfg_path = config.unwrap_or_else(resolve_default_config_path);
            let mut cfg = match HiveStackConfig::load(&cfg_path) {
                Ok(c) => c,
                Err(err) => {
                    eprintln!(
                        "anix-hive up: {err}\n  tip: run `anix-hive init` to generate a starter `{}`",
                        user_config_path().display()
                    );
                    return ExitCode::FAILURE;
                }
            };
            if spawner {
                cfg.spawner.enabled = true;
            } else if no_spawner {
                cfg.spawner.enabled = false;
            }
            if webui {
                cfg.webui.enabled = true;
            } else if no_webui {
                cfg.webui.enabled = false;
            }
            if verbose {
                cfg.verbose = true;
            }
            let shutdown = install_shutdown_handler();
            match run_stack(cfg, shutdown) {
                Ok(()) => ExitCode::SUCCESS,
                Err(err) => {
                    eprintln!("anix-hive up: {err}");
                    ExitCode::FAILURE
                }
            }
        }
        HiveCommand::Init {
            output,
            node_id,
            force,
        } => {
            let path = output.unwrap_or_else(user_config_path);
            if path.exists() && !force {
                eprintln!(
                    "anix-hive init: `{}` already exists (pass `--force` to overwrite)",
                    path.display()
                );
                return ExitCode::FAILURE;
            }
            if let Some(parent) = path.parent()
                && !parent.as_os_str().is_empty()
                && let Err(err) = fs::create_dir_all(parent)
            {
                eprintln!(
                    "anix-hive init: failed creating `{}`: {err}",
                    parent.display()
                );
                return ExitCode::FAILURE;
            }
            if let Err(err) = fs::write(&path, starter_config_toml(&node_id)) {
                eprintln!("anix-hive init: failed writing `{}`: {err}", path.display());
                return ExitCode::FAILURE;
            }
            println!("wrote starter config to {}", path.display());
            ExitCode::SUCCESS
        }
        HiveCommand::Daemon {
            node_id,
            inbox,
            peers,
            peers_dir,
            plugins_dir,
            listen,
            advertise,
            lan_hint,
            token,
            seeds,
            join_md,
            poll_ms,
            max_attempts,
            default_timeout_ms,
            verbose,
        } => {
            let cfg = DaemonConfig {
                node_id,
                inbox_dir: inbox,
                peers_file: peers,
                peers_dir,
                plugins_dir,
                listen_addr: listen,
                advertise_addr: advertise,
                lan_hint,
                token,
                seeds,
                join_md_path: join_md,
                poll_interval_ms: poll_ms,
                reload_interval_ms: 2_000,
                gossip_interval_ms: 30_000,
                peer_lease_timeout_ms: 90_000,
                max_attempts,
                default_timeout_ms,
                verbose,
            };
            match HiveGateway::open(cfg) {
                Ok(mut gw) => {
                    if let Some(addr) = gw.mesh_local_addr() {
                        eprintln!(
                            "anix-hive daemon ready (node={}, peers={}, listen={}, advertise={})",
                            gw.router().node_id(),
                            gw.router().peer_states().len(),
                            addr,
                            gw.mesh_advertise().unwrap_or_default()
                        );
                    } else {
                        eprintln!(
                            "anix-hive daemon ready (node={}, peers={})",
                            gw.router().node_id(),
                            gw.router().peer_states().len()
                        );
                    }
                    let shutdown = install_shutdown_handler();
                    gw.run_until(shutdown);
                    ExitCode::SUCCESS
                }
                Err(err) => {
                    eprintln!("anix-hive daemon: {err}");
                    ExitCode::FAILURE
                }
            }
        }
        HiveCommand::Spawner {
            node_id,
            state_dir,
            peers_dir,
            agents_dir,
            max_agents,
            poll_ms,
            verbose,
        } => {
            let mut cfg = SpawnerConfig {
                node_id,
                state_dir,
                peers_dir,
                max_agents,
                poll_interval_ms: poll_ms,
                verbose,
                ..Default::default()
            };
            if agents_dir.is_some() {
                cfg.agents_dir = agents_dir;
            }
            match AgentSpawner::open(cfg) {
                Ok(mut sp) => {
                    eprintln!(
                        "anix-hive spawner ready (inbox={}, peer_card={})",
                        sp.inbox_dir().display(),
                        sp.peer_card_path().display()
                    );
                    let shutdown = install_shutdown_handler();
                    sp.run_until(shutdown);
                    ExitCode::SUCCESS
                }
                Err(err) => {
                    eprintln!("anix-hive spawner: {err}");
                    ExitCode::FAILURE
                }
            }
        }
        HiveCommand::Send {
            gateway,
            target,
            wait,
            timeout,
            hop_limit,
            budget,
            from,
            exclude,
            message,
        } => run_send(
            gateway, target, wait, timeout, hop_limit, budget, from, exclude, message,
        ),
        HiveCommand::Resolve {
            peers,
            peers_dir,
            node_id,
            exclude,
            target,
        } => run_resolve(peers, peers_dir, node_id, exclude, target),
        HiveCommand::Peers { peers, peers_dir } => run_peers(peers, peers_dir),
    }
}

#[allow(clippy::too_many_arguments)]
fn run_send(
    gateway: PathBuf,
    target: String,
    wait: bool,
    timeout: Option<u64>,
    hop_limit: u8,
    budget: Option<u64>,
    from: Option<String>,
    exclude: Option<String>,
    message: Vec<String>,
) -> ExitCode {
    let parsed_target = match LogicalTarget::parse(&target) {
        Ok(t) => t,
        Err(err) => {
            eprintln!("anix-hive send: {err}");
            return ExitCode::from(2);
        }
    };

    let body = if !message.is_empty() {
        message.join(" ")
    } else {
        let mut buf = String::new();
        if let Err(err) = io::stdin().read_to_string(&mut buf) {
            eprintln!("anix-hive send: failed reading stdin: {err}");
            return ExitCode::FAILURE;
        }
        buf
    };

    let reply_dir = if wait {
        match maildir::create_temp_reply_maildir() {
            Ok(d) => Some(d),
            Err(err) => {
                eprintln!("anix-hive send: failed creating temp reply maildir: {err}");
                return ExitCode::FAILURE;
            }
        }
    } else {
        None
    };

    let mut headers = MaildirHeaders {
        message_id: Some(format!("hive_{}", Uuid::new_v4().simple())),
        reply_to: reply_dir.as_ref().map(|d| d.display().to_string()),
        from,
        ..Default::default()
    };
    let meta = RoutingMeta {
        target: parsed_target,
        hop_limit,
        route_path: Vec::new(),
        budget,
        trace_id: Some(format!("tr_{}", Uuid::new_v4().simple())),
        attempt: 0,
        exclude: exclude
            .map(|s| {
                s.split(',')
                    .map(str::trim)
                    .filter(|p| !p.is_empty())
                    .map(ToOwned::to_owned)
                    .collect()
            })
            .unwrap_or_default(),
    };
    meta.write_to_headers(&mut headers);

    let env = MaildirEnvelope { headers, body };
    if let Err(err) = maildir::deliver_maildir(&gateway, &env) {
        if let Some(ref d) = reply_dir {
            let _ = fs::remove_dir_all(d);
        }
        eprintln!(
            "anix-hive send: failed delivering to gateway `{}`: {err}",
            gateway.display()
        );
        return ExitCode::FAILURE;
    }

    let Some(ref rdir) = reply_dir else {
        return ExitCode::SUCCESS;
    };

    let reply_new = rdir.join("new");
    let watcher = MultiDirWatcher::watch(&[&reply_new]).ok();
    let deadline = timeout.map(|s| Instant::now() + Duration::from_secs(s));
    let exit_code = loop {
        if let Ok(mut msgs) = maildir::claim_new(rdir)
            && !msgs.is_empty()
        {
            let reply = msgs.remove(0).envelope;
            let mut stdout = io::stdout().lock();
            let _ = stdout.write_all(reply.body.as_bytes());
            let _ = stdout.flush();
            let code = reply.headers.exit_code.unwrap_or(0);
            break ExitCode::from(code.clamp(0, 255) as u8);
        }
        if let Some(dl) = deadline
            && Instant::now() >= dl
        {
            eprintln!("anix-hive send: timed out waiting for reply");
            break ExitCode::from(124);
        }
        let wait_dur = match deadline {
            Some(dl) => dl
                .saturating_duration_since(Instant::now())
                .min(Duration::from_millis(250)),
            None => Duration::from_millis(250),
        };
        if let Some(ref w) = watcher {
            w.wait(wait_dur);
        } else {
            thread::sleep(wait_dur.min(Duration::from_millis(10)));
        }
    };

    let _ = fs::remove_dir_all(rdir);
    exit_code
}

/// Reusable in-process synchronous Hive send + optional wait (used by TUI `/hive send` and WebUI).
pub fn send_via_gateway(
    gateway: &Path,
    target: &str,
    body: &str,
    wait: bool,
    timeout_sec: u64,
    from: Option<&str>,
) -> Result<(i32, String), String> {
    let parsed_target = LogicalTarget::parse(target).map_err(|e| e.to_string())?;
    let reply_dir = if wait {
        Some(
            maildir::create_temp_reply_maildir()
                .map_err(|e| format!("failed creating temp reply maildir: {e}"))?,
        )
    } else {
        None
    };

    let msg_id = format!("hive_{}", Uuid::new_v4().simple());
    let mut headers = MaildirHeaders {
        message_id: Some(msg_id),
        reply_to: reply_dir.as_ref().map(|d| d.display().to_string()),
        in_reply_to: None,
        from: from.map(ToOwned::to_owned),
        control: None,
        exit_code: None,
        media: Vec::new(),
        extra: Default::default(),
    };
    let meta = RoutingMeta {
        target: parsed_target,
        hop_limit: 4,
        route_path: Vec::new(),
        budget: None,
        trace_id: Some(format!("tr_{}", Uuid::new_v4().simple())),
        attempt: 0,
        exclude: Vec::new(),
    };
    meta.write_to_headers(&mut headers);
    let env = MaildirEnvelope {
        headers,
        body: body.to_owned(),
    };
    if let Err(err) = maildir::deliver_maildir(gateway, &env) {
        if let Some(ref d) = reply_dir {
            let _ = fs::remove_dir_all(d);
        }
        return Err(format!(
            "failed delivering to gateway `{}`: {err}",
            gateway.display()
        ));
    }

    let Some(ref rdir) = reply_dir else {
        return Ok((0, "delivered".to_owned()));
    };

    let reply_new = rdir.join("new");
    let watcher = MultiDirWatcher::watch(&[&reply_new]).ok();
    let deadline = Instant::now() + Duration::from_secs(timeout_sec.max(1));
    let res = loop {
        if let Ok(mut msgs) = maildir::claim_new(rdir)
            && !msgs.is_empty()
        {
            let reply = msgs.remove(0).envelope;
            let code = reply.headers.exit_code.unwrap_or(0);
            break Ok((code, reply.body));
        }
        if Instant::now() >= deadline {
            break Err(format!("timed out after {timeout_sec}s waiting for reply"));
        }
        let wait_dur = deadline
            .saturating_duration_since(Instant::now())
            .min(Duration::from_millis(250));
        if let Some(ref w) = watcher {
            w.wait(wait_dur);
        } else {
            thread::sleep(wait_dur.min(Duration::from_millis(10)));
        }
    };
    let _ = fs::remove_dir_all(rdir);
    res
}

fn run_resolve(
    peers: Option<PathBuf>,
    peers_dir: Option<PathBuf>,
    node_id: String,
    exclude: Option<String>,
    target: String,
) -> ExitCode {
    let parsed_target = match LogicalTarget::parse(&target) {
        Ok(t) => t,
        Err(err) => {
            eprintln!("anix-hive resolve: {err}");
            return ExitCode::from(2);
        }
    };
    let cards = match registry::load_peers(peers.as_deref(), peers_dir.as_deref()) {
        Ok(c) => c,
        Err(err) => {
            eprintln!("anix-hive resolve: {err}");
            return ExitCode::FAILURE;
        }
    };
    let mut router = HiveRouter::new(node_id, RouterConfig::default());
    for card in cards {
        router.register_peer(card);
    }
    let meta = RoutingMeta {
        target: parsed_target.clone(),
        hop_limit: 4,
        route_path: Vec::new(),
        budget: None,
        trace_id: None,
        attempt: 0,
        exclude: exclude
            .map(|s| {
                s.split(',')
                    .map(str::trim)
                    .filter(|p| !p.is_empty())
                    .map(ToOwned::to_owned)
                    .collect()
            })
            .unwrap_or_default(),
    };
    let ranked = router.rank_candidates(&parsed_target, &meta, &[]);
    match serde_json::to_string_pretty(&ranked) {
        Ok(json) => {
            println!("{json}");
            ExitCode::SUCCESS
        }
        Err(err) => {
            eprintln!("anix-hive resolve: failed formatting JSON: {err}");
            ExitCode::FAILURE
        }
    }
}

fn run_peers(peers: Option<PathBuf>, peers_dir: Option<PathBuf>) -> ExitCode {
    match registry::load_peers(peers.as_deref(), peers_dir.as_deref()) {
        Ok(cards) => match serde_json::to_string_pretty(&cards) {
            Ok(json) => {
                println!("{json}");
                ExitCode::SUCCESS
            }
            Err(err) => {
                eprintln!("anix-hive peers: {err}");
                ExitCode::FAILURE
            }
        },
        Err(err) => {
            eprintln!("anix-hive peers: {err}");
            ExitCode::FAILURE
        }
    }
}
