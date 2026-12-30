use std::collections::BTreeMap;
use std::fs;
use std::io::{self, Read, Write};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::thread;
use std::time::{Duration, Instant};

use clap::Subcommand;
use uuid::Uuid;

use crate::maildir::MultiDirWatcher;
use crate::{
    HiveRouter, HiveStackConfig, LogicalTarget, MaildirEnvelope, MaildirHeaders, RouterConfig,
    RoutingMeta, TopologySnapshot, install_shutdown_handler, maildir, mesh_http, net, registry,
    resolve_default_config_path, run_relay_server_with_options, starter_config_toml,
    user_config_path,
};
use hive_router::{Endpoint, KEY_CANCEL_TARGET, KEY_MSG_KIND, MessageKind, PeerCard};
use hive_wire::device::{NodeCapabilityAction, NodeDescribeSchema, ToolInvokeRequest};
use std::io::IsTerminal;

#[derive(Debug, Subcommand)]
pub enum HiveCommand {
    /// Show live Hive cluster topology, online peers, and capabilities.
    Status {
        /// Emit machine-readable JSON topology (includes all peers & capabilities).
        #[arg(long)]
        json: bool,
        /// Override local `anix-agent` host socket path (`ANIX_AGENT_SOCKET`).
        #[arg(long, env = "ANIX_AGENT_SOCKET")]
        socket: Option<PathBuf>,
    },
    /// Discover cluster nodes ranked by capability tag, labels, taints, and latency.
    Find {
        /// Capability tag or prefix wildcard (e.g. `proxy.http`, `update.source`, `proxy.*`).
        #[arg(long = "cap")]
        cap: Option<String>,
        /// Required node label selector (`key=value`, repeatable, e.g. `--label os=linux`).
        #[arg(long = "label")]
        labels: Vec<String>,
        /// Taint toleration (e.g. `--toleration prod:NoSchedule`, repeatable).
        #[arg(long = "toleration")]
        tolerations: Vec<String>,
        /// Exclude the local querying node from returned candidates.
        #[arg(long)]
        exclude_self: bool,
        /// Return at most N ranked candidates.
        #[arg(long)]
        limit: Option<usize>,
        /// Emit machine-readable JSON output.
        #[arg(long)]
        json: bool,
        /// Override local `anix-agent` host socket path (`ANIX_AGENT_SOCKET`).
        #[arg(long, env = "ANIX_AGENT_SOCKET")]
        socket: Option<PathBuf>,
    },
    /// Join this machine to a Hive cluster via a Post-Quantum enrollment ticket (`anixjoin1_...`) or Relay hub (`https://vps:3777`).
    Join {
        /// PQ enrollment ticket (`anixjoin1_...`) or Relay hub URL (`https://vps:3777`).
        target: Option<String>,
        /// Logical node ID for this machine (defaults to hostname).
        #[arg(long)]
        node_id: Option<String>,
        /// Local TCP bind address for inbound P2P connections.
        #[arg(long)]
        listen: Option<String>,
        /// Reachable `host:port` (Tailscale/LAN IP:port) that other machines use to dial this node directly.
        #[arg(long)]
        advertise: Option<String>,
        /// Disable opening a local TCP listener (outbound-only mode).
        #[arg(long)]
        no_listen: bool,
        /// Node scheduling label (`key=value`, repeatable).
        #[arg(long = "label")]
        labels: Vec<String>,
        /// Node scheduling taint (e.g. `prod:NoSchedule`, repeatable).
        #[arg(long = "taint")]
        taints: Vec<String>,
        /// Target `hive.toml` path (defaults to `~/.config/anix-hive/hive.toml`).
        #[arg(short, long, env = "ANIX_HIVE_CONFIG")]
        config: Option<PathBuf>,
        /// Override local `anix-agent` host socket path (`ANIX_AGENT_SOCKET`).
        #[arg(long, env = "ANIX_AGENT_SOCKET")]
        socket: Option<PathBuf>,
    },
    /// Execute a build/test shell command on a remote Hive node over `APQT/1` (`cap://exec.<node>`).
    Exec {
        /// Target peer node ID (e.g. `luthics-yii`).
        target: String,
        /// Remote working directory on the target node.
        #[arg(long)]
        cwd: Option<String>,
        /// Command timeout in seconds (default `300`, max `1800`).
        #[arg(long, default_value_t = 300)]
        timeout: u64,
        /// Optional shell override on the target node (`sh`, `bash`, `powershell`, `cmd`).
        #[arg(long)]
        shell: Option<String>,
        /// Optional idempotency key (`Anix-X-Idempotency-Key`) preventing duplicate execution on retry.
        #[arg(long)]
        idempotency_key: Option<String>,
        /// Emit machine-readable JSON result (recommended for agents).
        #[arg(long)]
        json: bool,
        /// Override local `anix-agent` host socket path (`ANIX_AGENT_SOCKET`).
        #[arg(long, env = "ANIX_AGENT_SOCKET")]
        socket: Option<PathBuf>,
        /// Command and arguments to run on the target node (`-- cargo test --workspace`).
        #[arg(last = true, required = true)]
        cmd: Vec<String>,
    },
    /// Inspect capabilities and tool schemas advertised by an edge/IoT/mobile Hive node (`cap://describe.<node>`).
    Describe {
        /// Target peer node ID (e.g. `esp32-s3` or `pixel-9`).
        target: String,
        /// Probe timeout in seconds (default `15`, max `60`).
        #[arg(long, default_value_t = 15)]
        timeout: u64,
        /// Emit raw JSON `NodeDescribeSchema`.
        #[arg(long)]
        json: bool,
        /// Override local `anix-agent` host socket path (`ANIX_AGENT_SOCKET`).
        #[arg(long, env = "ANIX_AGENT_SOCKET")]
        socket: Option<PathBuf>,
    },
    /// Invoke a tool exposed by an edge/IoT/mobile Hive node (`cap://tool.<node>`) with safety metadata checks and tri-state exit codes.
    Call {
        /// Target peer node ID (e.g. `esp32-s3` or `pixel-9`).
        target: String,
        /// Tool/action name exposed by the target node (see `anix-agent hive describe <node>`).
        tool: String,
        /// JSON object arguments for the tool (defaults to `{}`).
        #[arg(long, default_value = "{}")]
        args: String,
        /// Tool call timeout in seconds (default `15`, max `180`).
        #[arg(long, default_value_t = 15)]
        timeout: u64,
        /// Optional idempotency key (`Anix-X-Idempotency-Key`) for retry deduplication.
        #[arg(long)]
        idempotency_key: Option<String>,
        /// Skip pre-flight `cap://describe.<node>` safety metadata lookup.
        #[arg(long)]
        skip_describe: bool,
        /// Assert that explicit human approval/presence has already been obtained (e.g. via `wf ask`).
        #[arg(long)]
        approved: bool,
        /// Mark this invocation as unattended/background (refuses actions with `background_allowed=false`).
        #[arg(long)]
        background: bool,
        /// Emit structured JSON result including tri-state `outcome` (`ok` | `permanent_error` | `approval_required` | `unknown`).
        #[arg(long)]
        json: bool,
        /// Override local `anix-agent` host socket path (`ANIX_AGENT_SOCKET`).
        #[arg(long, env = "ANIX_AGENT_SOCKET")]
        socket: Option<PathBuf>,
    },
    /// Send a passive report/notification to a remote node's human-controlled inbox (`cap://notify.<node>`).
    Notify {
        /// Target peer node ID (e.g. `luthicszhao-mb3`).
        target: String,
        /// Short title for the notification report.
        #[arg(long)]
        title: Option<String>,
        /// Severity level (`info`, `warn`, `error`).
        #[arg(long, default_value = "info")]
        severity: String,
        /// Delivery timeout in seconds (default `15`).
        #[arg(long, default_value_t = 15)]
        timeout: u64,
        /// Optional idempotency key (`Anix-X-Idempotency-Key`) preventing duplicate notifications on retry.
        #[arg(long)]
        idempotency_key: Option<String>,
        /// Emit machine-readable JSON result.
        #[arg(long)]
        json: bool,
        /// Override local `anix-agent` host socket path (`ANIX_AGENT_SOCKET`).
        #[arg(long, env = "ANIX_AGENT_SOCKET")]
        socket: Option<PathBuf>,
        /// Notification message body (joined with spaces).
        #[arg(required = true)]
        message: Vec<String>,
    },
    /// View or acknowledge notifications received in this host's human-controlled inbox.
    Inbox {
        /// Show only unread notifications.
        #[arg(long)]
        unread: bool,
        /// Mark a notification ID (or `all`) as read.
        #[arg(long)]
        ack: Option<String>,
        /// Delete a notification ID (or `all`).
        #[arg(long)]
        delete: Option<String>,
        /// Emit machine-readable JSON output.
        #[arg(long)]
        json: bool,
        /// Override local `anix-agent` host socket path (`ANIX_AGENT_SOCKET`).
        #[arg(long, env = "ANIX_AGENT_SOCKET")]
        socket: Option<PathBuf>,
    },
    /// Ping a Hive peer to verify live reachability, active path (Direct vs Relay), and RTT latency.
    Ping {
        /// Target peer node ID (e.g. `win-pc` or `peer://win-pc`).
        target: String,
        /// Number of pings to send.
        #[arg(short = 'c', long, default_value_t = 3)]
        count: u32,
        /// Per-ping timeout in seconds.
        #[arg(long, default_value_t = 10)]
        timeout: u64,
        /// Override local `anix-agent` host socket path (`ANIX_AGENT_SOCKET`).
        #[arg(long, env = "ANIX_AGENT_SOCKET")]
        socket: Option<PathBuf>,
    },
    /// Stream files or directories across Hive nodes with SHA-256 verification and atomic commit.
    Cp {
        /// Source path (`<path>` or `<node>:<path>`).
        src: String,
        /// Destination path (`<path>` or `<node>:<path>`).
        dst: String,
        /// Copy directories recursively.
        #[arg(short = 'r', long)]
        recursive: bool,
        /// Streaming chunk size in KiB (64..=1024, default 512).
        #[arg(long, default_value_t = crate::cp::DEFAULT_CHUNK_KB)]
        chunk_kb: usize,
        /// Output structured JSON summary.
        #[arg(long)]
        json: bool,
        /// Suppress progress output on stderr.
        #[arg(short = 'q', long)]
        quiet: bool,
        /// Skip extra post-pull remote full-file SHA-256 verification (per-chunk SHA-256 still enforced).
        #[arg(long = "no-verify")]
        no_verify: bool,
        /// Override local daemon `host.sock` path (`ANIX_AGENT_SOCKET`).
        #[arg(long, env = "ANIX_AGENT_SOCKET")]
        socket: Option<PathBuf>,
    },
    /// Cluster PQ certificates, enrollment tickets, revocation, and CA-signed ACL policies.
    Auth {
        #[command(subcommand)]
        action: HiveAuthAction,
    },
    /// Declarative Hive config, deployment reconciliation, dynamic service registration, and Relay hub.
    Deploy {
        #[command(subcommand)]
        action: HiveDeployAction,
    },
    /// Operational diagnostics, routing dry-run, raw Maildir envelope send, and Dead-Letter Queue.
    Debug {
        #[command(subcommand)]
        action: HiveDebugAction,
    },
}

#[derive(Debug, Subcommand)]
pub enum HiveAuthAction {
    /// Issue a Post-Quantum single-use enrollment ticket (`anixjoin1_...`).
    Invite {
        /// Mesh listen port (defaults to configured port or `19001`).
        #[arg(long)]
        port: Option<u16>,
        /// Role granted to the joining node (`admin`, `worker`, or `readonly`).
        #[arg(long, default_value = "worker")]
        role: String,
        /// Ticket validity duration (e.g. `10m`, `1h`, `600`; default `10m`).
        #[arg(long, default_value = "10m")]
        ttl: String,
        /// Maximum number of devices that may enroll with this ticket (default `1`).
        #[arg(long, default_value_t = 1)]
        uses: u32,
        /// Node ACL tag stamped into the issued NodeCert (repeatable, e.g. `--tag gpu`).
        #[arg(long = "tag")]
        tags: Vec<String>,
        /// Print only raw `anix-agent hive join ...` command (no headers or comments).
        #[arg(long)]
        plain: bool,
        /// Print invite command without modifying `hive.toml` or hot-reloading the daemon.
        #[arg(long)]
        no_save: bool,
        /// Target `hive.toml` path (defaults to `~/.config/anix-hive/hive.toml`).
        #[arg(short, long, env = "ANIX_HIVE_CONFIG")]
        config: Option<PathBuf>,
        /// Override local `anix-agent` host socket path (`ANIX_AGENT_SOCKET`).
        #[arg(long, env = "ANIX_AGENT_SOCKET")]
        socket: Option<PathBuf>,
    },
    /// Revoke a single compromised or lost node's certificate (publishes a signed CRL update across the mesh).
    Revoke {
        /// Logical node ID to revoke (e.g. `win-laptop`).
        node_id: String,
        /// Target `hive.toml` path (defaults to `~/.config/anix-hive/hive.toml`).
        #[arg(short, long, env = "ANIX_HIVE_CONFIG")]
        config: Option<PathBuf>,
        /// Override local `anix-agent` host socket path (`ANIX_AGENT_SOCKET`).
        #[arg(long, env = "ANIX_AGENT_SOCKET")]
        socket: Option<PathBuf>,
    },
    /// Inspect this node's Post-Quantum certificate, Cluster Admin Trust Ring, and issued/revoked devices.
    Certs {
        /// Target `hive.toml` path (defaults to `~/.config/anix-hive/hive.toml`).
        #[arg(short, long, env = "ANIX_HIVE_CONFIG")]
        config: Option<PathBuf>,
    },
    /// Manage admin-signed global ACL policy (`SignedPolicy`) distributed across all nodes.
    Policy {
        #[command(subcommand)]
        action: PolicyAction,
    },
}

#[derive(Debug, Subcommand)]
pub enum HiveDeployAction {
    /// Generate a starter `hive.toml` configuration file for `anix-agent daemon`.
    Init {
        /// Destination file path (defaults to `~/.config/anix-agent/hive.toml`).
        #[arg(short, long)]
        output: Option<PathBuf>,
        /// Node ID written into the starter config.
        #[arg(long, default_value = "local-hive")]
        node_id: String,
        /// Overwrite an existing file if present.
        #[arg(long)]
        force: bool,
    },
    /// Reload `hive.toml` network, label, and ACL settings into the running `anix-agent daemon`.
    Apply {
        /// Path to `hive.toml` (defaults to `./hive.toml` or `~/.config/anix-hive/hive.toml`).
        #[arg(short, long, env = "ANIX_HIVE_CONFIG")]
        config: Option<PathBuf>,
        /// Override local `anix-agent` host socket path (`ANIX_AGENT_SOCKET`).
        #[arg(long, env = "ANIX_AGENT_SOCKET")]
        socket: Option<PathBuf>,
    },
    /// Dynamically register an external service/script into the local Hive daemon with TTL lease & auto-unregister on exit.
    Register {
        /// Unique peer/service ID (e.g. `alpha-backtest`).
        #[arg(long)]
        id: String,
        /// Routable endpoint (`maildir:///path/to/inbox`, `anixh://host:port`, or plugin URI).
        #[arg(long)]
        endpoint: String,
        /// Advertised capability (repeatable, e.g. `--cap alpha.backtest`).
        #[arg(long = "cap", required = true)]
        capabilities: Vec<String>,
        /// Scheduling label (`key=value`, repeatable).
        #[arg(long = "label")]
        labels: Vec<String>,
        /// Scheduling taint (`key:Effect`, repeatable).
        #[arg(long = "taint")]
        taints: Vec<String>,
        /// Lease TTL in seconds (default 30s; renewed automatically while running, or expires if crashed).
        #[arg(long, default_value_t = 30)]
        ttl: u64,
        /// Register once and exit immediately instead of staying alive to renew heartbeats.
        #[arg(long)]
        once: bool,
        /// Override local `anix-agent` host socket path (`ANIX_AGENT_SOCKET`).
        #[arg(long, env = "ANIX_AGENT_SOCKET")]
        socket: Option<PathBuf>,
    },
    /// Run a lightweight public Hive Relay / DERP hub (blind E2E WebSocket forwarding).
    Relay {
        /// TCP listen address (e.g. `0.0.0.0:3777`).
        #[arg(long, default_value = "0.0.0.0:3777")]
        bind: SocketAddr,
        /// Public base URL advertised by the relay (e.g. `https://relay.example.com`).
        #[arg(long)]
        advertise: Option<String>,
        /// Optional shared Mesh token (`ANIX_HIVE_TOKEN`).
        #[arg(long, env = "ANIX_HIVE_TOKEN")]
        token: Option<String>,
        /// Optional identity directory containing `trust_ring.json` + `crl.json` for strict cluster ML-DSA-65 verification.
        #[arg(long)]
        identity_dir: Option<PathBuf>,
        /// Allow any cluster to use this relay as an open multi-tenant blind forwarder (partitioned by `cluster_fp`).
        #[arg(long)]
        open_relay: bool,
    },
}

#[derive(Debug, Subcommand)]
pub enum HiveDebugAction {
    /// Run a comprehensive local & cluster connectivity health check.
    Doctor {
        /// Path to `hive.toml` (defaults to `./hive.toml` or `~/.config/anix-hive/hive.toml`).
        #[arg(short, long, env = "ANIX_HIVE_CONFIG")]
        config: Option<PathBuf>,
        /// Override local `anix-agent` host socket path (`ANIX_AGENT_SOCKET`).
        #[arg(long, env = "ANIX_AGENT_SOCKET")]
        socket: Option<PathBuf>,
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
    /// Send a raw logically addressed envelope through a Hive gateway Maildir (`Anix-X-To`).
    Send {
        /// Gateway Maildir path (defaults to `$ANIX_HIVE` or auto-detected from running daemon).
        #[arg(long, env = "ANIX_HIVE")]
        gateway: Option<PathBuf>,
        /// Logical target URI (`peer://...`, `cap://...`, or `swarm://...`).
        target: String,
        /// Wait synchronously for the routed reply (streams progress to stderr, cancels on timeout/Ctrl-C).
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
        /// Optional idempotency key (`Anix-X-Idempotency-Key`) preventing duplicate execution on retry.
        #[arg(long)]
        idempotency_key: Option<String>,
        /// Optional explicit distributed trace ID (`Anix-X-Trace-Id`).
        #[arg(long)]
        trace_id: Option<String>,
        /// Message body (reads stdin if omitted).
        message: Vec<String>,
    },
    /// Inspect, replay, or purge failed envelopes archived in the Dead-Letter Queue (DLQ).
    Dlq {
        #[command(subcommand)]
        action: DlqAction,
        /// Override local `anix-agent` host socket path (`ANIX_AGENT_SOCKET`).
        #[arg(long, env = "ANIX_AGENT_SOCKET")]
        socket: Option<PathBuf>,
    },
}

#[derive(Debug, Subcommand)]
pub enum PolicyAction {
    /// Inspect the active cluster-wide CA-signed ACL policy (`policy.json`) on this node.
    Show {
        /// Emit machine-readable JSON output.
        #[arg(long)]
        json: bool,
        /// Target `hive.toml` path (defaults to `~/.config/anix-hive/hive.toml`).
        #[arg(short, long, env = "ANIX_HIVE_CONFIG")]
        config: Option<PathBuf>,
    },
    /// Sign `[[acl]]` rules from `hive.toml` with this admin node and push to all online peers over `APQT/1`.
    Apply {
        /// Emit machine-readable JSON output.
        #[arg(long)]
        json: bool,
        /// Source `hive.toml` containing `[[acl]]` rules (defaults to `~/.config/anix-hive/hive.toml`).
        #[arg(short, long, env = "ANIX_HIVE_CONFIG")]
        config: Option<PathBuf>,
        /// Override local `anix-agent` host socket path (`ANIX_AGENT_SOCKET`).
        #[arg(long, env = "ANIX_AGENT_SOCKET")]
        socket: Option<PathBuf>,
    },
}

#[derive(Debug, Subcommand)]
pub enum DlqAction {
    /// List failed envelopes currently stored in the Dead-Letter Queue.
    List,
    /// Re-inject failed envelopes from the DLQ back into the gateway inbox for retry.
    Replay {
        /// Specific message ID to replay (omit with `--all` to replay everything).
        message_id: Option<String>,
        /// Replay every message currently in the DLQ.
        #[arg(long)]
        all: bool,
    },
    /// Permanently delete all messages from the Dead-Letter Queue.
    Purge,
}

pub fn run(command: HiveCommand) -> ExitCode {
    match command {
        HiveCommand::Status { json, socket } => run_status(json, socket),
        HiveCommand::Find {
            cap,
            labels,
            tolerations,
            exclude_self,
            limit,
            json,
            socket,
        } => run_find(cap, labels, tolerations, exclude_self, limit, json, socket),
        HiveCommand::Join {
            target,
            node_id,
            listen,
            advertise,
            no_listen,
            labels,
            taints,
            config,
            socket,
        } => run_join(
            target, node_id, listen, advertise, no_listen, labels, taints, config, socket,
        ),
        HiveCommand::Exec {
            target,
            cwd,
            timeout,
            shell,
            idempotency_key,
            json,
            socket,
            cmd,
        } => run_exec(
            target,
            cwd,
            timeout,
            shell,
            idempotency_key,
            json,
            socket,
            cmd,
        ),
        HiveCommand::Describe {
            target,
            timeout,
            json,
            socket,
        } => run_describe(target, timeout, json, socket),
        HiveCommand::Call {
            target,
            tool,
            args,
            timeout,
            idempotency_key,
            skip_describe,
            approved,
            background,
            json,
            socket,
        } => run_call(
            target,
            tool,
            args,
            timeout,
            idempotency_key,
            skip_describe,
            approved,
            background,
            json,
            socket,
        ),
        HiveCommand::Notify {
            target,
            title,
            severity,
            timeout,
            idempotency_key,
            json,
            socket,
            message,
        } => run_notify(
            target,
            title,
            severity,
            timeout,
            idempotency_key,
            json,
            socket,
            message,
        ),
        HiveCommand::Inbox {
            unread,
            ack,
            delete,
            json,
            socket,
        } => run_inbox(unread, ack, delete, json, socket),
        HiveCommand::Ping {
            target,
            count,
            timeout,
            socket,
        } => run_ping(target, count, timeout, socket),
        HiveCommand::Cp {
            src,
            dst,
            recursive,
            chunk_kb,
            json,
            quiet,
            no_verify,
            socket,
        } => crate::cp::run_hive_cp(crate::cp::CpOptions {
            src,
            dst,
            recursive,
            chunk_kb,
            json,
            quiet,
            no_verify,
            socket,
        }),
        HiveCommand::Auth { action } => match action {
            HiveAuthAction::Invite {
                port,
                role,
                ttl,
                uses,
                tags,
                plain,
                no_save,
                config,
                socket,
            } => run_invite(port, role, ttl, uses, tags, plain, no_save, config, socket),
            HiveAuthAction::Revoke {
                node_id,
                config,
                socket,
            } => run_revoke(node_id, config, socket),
            HiveAuthAction::Certs { config } => run_certs(config),
            HiveAuthAction::Policy { action } => match action {
                PolicyAction::Show { json, config } => run_policy_show(json, config),
                PolicyAction::Apply {
                    json,
                    config,
                    socket,
                } => run_policy_apply(json, config, socket),
            },
        },
        HiveCommand::Deploy { action } => match action {
            HiveDeployAction::Init {
                output,
                node_id,
                force,
            } => {
                let path = output.unwrap_or_else(user_config_path);
                if path.exists() && !force {
                    eprintln!(
                        "anix-agent hive deploy init: `{}` already exists (pass `--force` to overwrite)",
                        path.display()
                    );
                    return ExitCode::FAILURE;
                }
                if let Some(parent) = path.parent()
                    && !parent.as_os_str().is_empty()
                    && let Err(err) = fs::create_dir_all(parent)
                {
                    eprintln!(
                        "anix-agent hive deploy init: failed creating `{}`: {err}",
                        parent.display()
                    );
                    return ExitCode::FAILURE;
                }
                if let Err(err) = fs::write(&path, starter_config_toml(&node_id)) {
                    eprintln!(
                        "anix-agent hive deploy init: failed writing `{}`: {err}",
                        path.display()
                    );
                    return ExitCode::FAILURE;
                }
                println!("wrote starter config to {}", path.display());
                ExitCode::SUCCESS
            }
            HiveDeployAction::Apply { config, socket } => run_apply(config, socket),
            HiveDeployAction::Register {
                id,
                endpoint,
                capabilities,
                labels,
                taints,
                ttl,
                once,
                socket,
            } => run_register(
                id,
                endpoint,
                capabilities,
                labels,
                taints,
                ttl,
                once,
                socket,
            ),
            HiveDeployAction::Relay {
                bind,
                advertise,
                token,
                identity_dir,
                open_relay,
            } => match run_relay_server_with_options(
                bind,
                advertise,
                token,
                identity_dir,
                open_relay,
            ) {
                Ok(()) => ExitCode::SUCCESS,
                Err(err) => {
                    eprintln!("anix-agent hive deploy relay: {err}");
                    ExitCode::FAILURE
                }
            },
        },
        HiveCommand::Debug { action } => match action {
            HiveDebugAction::Doctor { config, socket } => run_doctor(config, socket),
            HiveDebugAction::Resolve {
                peers,
                peers_dir,
                node_id,
                exclude,
                target,
            } => run_resolve(peers, peers_dir, node_id, exclude, target),
            HiveDebugAction::Send {
                gateway,
                target,
                wait,
                timeout,
                hop_limit,
                budget,
                from,
                exclude,
                idempotency_key,
                trace_id,
                message,
            } => run_send(
                gateway,
                target,
                wait,
                timeout,
                hop_limit,
                budget,
                from,
                exclude,
                idempotency_key,
                trace_id,
                message,
            ),
            HiveDebugAction::Dlq { action, socket } => run_dlq(action, socket),
        },
    }
}

#[allow(clippy::too_many_arguments)]
fn run_send(
    gateway: Option<PathBuf>,
    target: String,
    wait: bool,
    timeout: Option<u64>,
    hop_limit: u8,
    budget: Option<u64>,
    from: Option<String>,
    exclude: Option<String>,
    idempotency_key: Option<String>,
    trace_id: Option<String>,
    message: Vec<String>,
) -> ExitCode {
    let gateway = match gateway {
        Some(g) => g,
        None => match fetch_live_daemon_info(None) {
            Ok(info) => info.gateway_inbox,
            Err(err) => {
                eprintln!("anix-agent hive send: --gateway omitted and daemon unreachable: {err}");
                return ExitCode::from(2);
            }
        },
    };
    let parsed_target = match LogicalTarget::parse(&target) {
        Ok(t) => t,
        Err(err) => {
            eprintln!("anix-agent hive send: {err}");
            return ExitCode::from(2);
        }
    };

    let body = if !message.is_empty() {
        message.join(" ")
    } else {
        let mut buf = String::new();
        if let Err(err) = io::stdin().read_to_string(&mut buf) {
            eprintln!("anix-agent hive send: failed reading stdin: {err}");
            return ExitCode::FAILURE;
        }
        buf
    };

    let reply_dir = if wait {
        match maildir::create_temp_reply_maildir() {
            Ok(d) => Some(d),
            Err(err) => {
                eprintln!("anix-agent hive send: failed creating temp reply maildir: {err}");
                return ExitCode::FAILURE;
            }
        }
    } else {
        None
    };

    let msg_id = format!("hive_{}", Uuid::new_v4().simple());
    let mut headers = MaildirHeaders {
        message_id: Some(msg_id.clone()),
        reply_to: reply_dir.as_ref().map(|d| d.display().to_string()),
        from,
        ..Default::default()
    };
    let meta = RoutingMeta {
        target: parsed_target,
        hop_limit,
        route_path: Vec::new(),
        budget,
        trace_id: trace_id.or_else(|| Some(format!("tr_{}", Uuid::new_v4().simple()))),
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
        idempotency_key,
    };
    meta.write_to_headers(&mut headers);

    let env = MaildirEnvelope { headers, body };
    if let Err(err) = maildir::deliver_maildir(&gateway, &env) {
        if let Some(ref d) = reply_dir {
            let _ = fs::remove_dir_all(d);
        }
        eprintln!(
            "anix-agent hive send: failed delivering to gateway `{}`: {err}",
            gateway.display()
        );
        return ExitCode::FAILURE;
    }

    let Some(ref rdir) = reply_dir else {
        return ExitCode::SUCCESS;
    };

    let shutdown = install_shutdown_handler();
    let reply_new = rdir.join("new");
    let watcher = MultiDirWatcher::watch(&[&reply_new]).ok();
    let mut deadline = timeout.map(|s| Instant::now() + Duration::from_secs(s));
    let exit_code = loop {
        if shutdown.load(std::sync::atomic::Ordering::Relaxed) {
            send_cancel_envelope(&gateway, &msg_id);
            eprintln!("anix-agent hive send: canceled (sent cancel to gateway)");
            break ExitCode::from(130);
        }
        if let Ok(msgs) = maildir::claim_new(rdir)
            && !msgs.is_empty()
        {
            let mut finished: Option<ExitCode> = None;
            for claimed in msgs {
                let reply = claimed.envelope;
                if MessageKind::from_headers(&reply.headers) == MessageKind::Progress {
                    eprintln!("[progress] {}", reply.body.trim_end());
                    if let Some(secs) = timeout {
                        deadline = Some(Instant::now() + Duration::from_secs(secs));
                    }
                    continue;
                }
                let mut stdout = io::stdout().lock();
                let _ = stdout.write_all(reply.body.as_bytes());
                let _ = stdout.flush();
                let code = reply.headers.exit_code.unwrap_or(0);
                finished = Some(ExitCode::from(code.clamp(0, 255) as u8));
                break;
            }
            if let Some(code) = finished {
                break code;
            }
        }
        if let Some(dl) = deadline
            && Instant::now() >= dl
        {
            send_cancel_envelope(&gateway, &msg_id);
            eprintln!("anix-agent hive send: timed out waiting for reply");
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

fn send_cancel_envelope(gateway: &Path, target_msg_id: &str) {
    let mut headers = MaildirHeaders {
        message_id: Some(format!("cancel_{}", Uuid::new_v4().simple())),
        in_reply_to: Some(target_msg_id.to_owned()),
        control: Some("cancel".into()),
        ..Default::default()
    };
    headers
        .extra
        .insert(KEY_MSG_KIND.into(), MessageKind::Cancel.as_str().into());
    headers
        .extra
        .insert(KEY_CANCEL_TARGET.into(), target_msg_id.to_owned());
    let env = MaildirEnvelope {
        headers,
        body: "canceled by caller".into(),
    };
    let _ = maildir::deliver_maildir(gateway, &env);
}

/// Options for [`send_via_gateway_with_options`].
#[derive(Debug, Default, Clone)]
pub struct GatewaySendOptions<'a> {
    pub from: Option<&'a str>,
    pub wakeup: Option<&'a crate::WakeSignal>,
    pub idempotency_key: Option<&'a str>,
    pub trace_id: Option<&'a str>,
}

/// Typed failure returned by [`send_via_gateway_with_options`] so callers can distinguish
/// ambiguous timeout (`unknown` / exit `124`) from local delivery/validation errors.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum GatewaySendError {
    #[error("timed out after {timeout_sec}s waiting for reply")]
    Timeout { timeout_sec: u64 },
    #[error("{0}")]
    Other(String),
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
    send_via_gateway_with_options(
        gateway,
        target,
        body,
        wait,
        timeout_sec,
        GatewaySendOptions {
            from,
            ..Default::default()
        },
    )
    .map_err(|e| e.to_string())
}

/// Same as [`send_via_gateway`], but immediately wakes an in-process [`crate::WakeSignal`]
/// after delivering to the gateway Maildir so there is zero poll latency.
pub fn send_via_gateway_with_wakeup(
    gateway: &Path,
    target: &str,
    body: &str,
    wait: bool,
    timeout_sec: u64,
    from: Option<&str>,
    wakeup: Option<&crate::WakeSignal>,
) -> Result<(i32, String), String> {
    send_via_gateway_with_options(
        gateway,
        target,
        body,
        wait,
        timeout_sec,
        GatewaySendOptions {
            from,
            wakeup,
            ..Default::default()
        },
    )
    .map_err(|e| e.to_string())
}

/// Full-featured synchronous Hive send helper supporting idempotency keys, distributed trace IDs,
/// wakeup notifications, and automatic cancel-envelope emission on timeout.
pub fn send_via_gateway_with_options(
    gateway: &Path,
    target: &str,
    body: &str,
    wait: bool,
    timeout_sec: u64,
    opts: GatewaySendOptions<'_>,
) -> Result<(i32, String), GatewaySendError> {
    let parsed_target =
        LogicalTarget::parse(target).map_err(|e| GatewaySendError::Other(e.to_string()))?;
    let reply_dir = if wait {
        Some(maildir::create_temp_reply_maildir().map_err(|e| {
            GatewaySendError::Other(format!("failed creating temp reply maildir: {e}"))
        })?)
    } else {
        None
    };

    let msg_id = format!("hive_{}", Uuid::new_v4().simple());
    let mut headers = MaildirHeaders {
        message_id: Some(msg_id.clone()),
        reply_to: reply_dir.as_ref().map(|d| d.display().to_string()),
        in_reply_to: None,
        from: opts.from.map(ToOwned::to_owned),
        control: None,
        exit_code: None,
        media: Vec::new(),
        extra: Default::default(),
    };
    let trace_id = opts
        .trace_id
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .or_else(|| {
            std::env::var("ANIX_WF_RUN_ID")
                .ok()
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty())
                .map(|r| format!("wf-{r}"))
        })
        .unwrap_or_else(|| format!("tr_{}", Uuid::new_v4().simple()));
    let idempotency_key = opts
        .idempotency_key
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let meta = RoutingMeta {
        target: parsed_target,
        hop_limit: 4,
        route_path: Vec::new(),
        budget: None,
        trace_id: Some(trace_id),
        attempt: 0,
        exclude: Vec::new(),
        idempotency_key,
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
        return Err(GatewaySendError::Other(format!(
            "failed delivering to gateway `{}`: {err}",
            gateway.display()
        )));
    }
    if let Some(w) = opts.wakeup {
        w.notify();
    }

    let Some(ref rdir) = reply_dir else {
        return Ok((0, "delivered".to_owned()));
    };

    let reply_new = rdir.join("new");
    let watcher = MultiDirWatcher::watch(&[&reply_new]).ok();
    let effective_timeout = timeout_sec.max(1);
    let mut deadline = Instant::now() + Duration::from_secs(effective_timeout);
    let res = loop {
        if let Ok(msgs) = maildir::claim_new(rdir)
            && !msgs.is_empty()
        {
            let mut finished = None;
            for claimed in msgs {
                let reply = claimed.envelope;
                if MessageKind::from_headers(&reply.headers) == MessageKind::Progress {
                    deadline = Instant::now() + Duration::from_secs(effective_timeout);
                    continue;
                }
                let code = reply.headers.exit_code.unwrap_or(0);
                finished = Some(Ok((code, reply.body)));
                break;
            }
            if let Some(done) = finished {
                break done;
            }
        }
        if Instant::now() >= deadline {
            send_cancel_envelope(gateway, &msg_id);
            if let Some(w) = opts.wakeup {
                w.notify();
            }
            break Err(GatewaySendError::Timeout {
                timeout_sec: effective_timeout,
            });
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

/// Convert a live [`crate::mesh_http::TopologyPeerView`] snapshot row into a [`PeerCard`]
/// suitable for local dry-run routing (`hive resolve` / TUI `/hive resolve`).
pub fn peer_card_from_topology_view(view: &crate::mesh_http::TopologyPeerView) -> PeerCard {
    PeerCard {
        id: view.id.clone(),
        endpoint: Endpoint::from(view.endpoint.as_str()),
        capabilities: view.capabilities.clone(),
        labels: view.labels.clone(),
        taints: view.taints.clone(),
        is_relay: view.is_relay,
        cost_tier: view.cost_tier,
        max_concurrency: view.max_concurrency,
        timeout_ms: 30_000,
        enabled: view.enabled,
    }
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
            eprintln!("anix-agent hive resolve: {err}");
            return ExitCode::from(2);
        }
    };
    let (resolved_node_id, cards) = if peers.is_none() && peers_dir.is_none() {
        match fetch_live_topology(None) {
            Ok(topo) => (
                topo.node_id,
                topo.peers
                    .iter()
                    .map(peer_card_from_topology_view)
                    .collect(),
            ),
            Err(_) => match registry::load_peers(None, None) {
                Ok(c) => (node_id, c),
                Err(err) => {
                    eprintln!("anix-agent hive resolve: {err}");
                    return ExitCode::FAILURE;
                }
            },
        }
    } else {
        match registry::load_peers(peers.as_deref(), peers_dir.as_deref()) {
            Ok(c) => (node_id, c),
            Err(err) => {
                eprintln!("anix-agent hive resolve: {err}");
                return ExitCode::FAILURE;
            }
        }
    };
    let mut router = HiveRouter::new(resolved_node_id, RouterConfig::default());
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
        idempotency_key: None,
    };
    let ranked = router.rank_candidates(&parsed_target, &meta, &[]);
    match serde_json::to_string_pretty(&ranked) {
        Ok(json) => {
            println!("{json}");
            ExitCode::SUCCESS
        }
        Err(err) => {
            eprintln!("anix-agent hive resolve: failed formatting JSON: {err}");
            ExitCode::FAILURE
        }
    }
}

fn default_host_socket(socket_override: Option<PathBuf>) -> PathBuf {
    socket_override.unwrap_or_else(workbench_proto::default_host_socket_path)
}

fn default_host_web_socket(socket_override: Option<PathBuf>) -> PathBuf {
    workbench_proto::host_web_socket_path(&default_host_socket(socket_override))
}

fn uds_http_json(
    web_sock: &Path,
    method: &str,
    path: &str,
    body: Option<&str>,
) -> Result<(u16, String), String> {
    workbench_proto::local_http_ipc_json(web_sock, method, path, body, Duration::from_secs(5))
        .map_err(|err| match err {
            workbench_proto::LocalIpcError::Connect(_) => format!(
                "cannot reach local `anix-agent daemon` at `{}` ({err}); start `anix-agent` or `anix-agent daemon` first",
                web_sock.display()
            ),
            other => other.to_string(),
        })
}

/// Live Hive topology & paths retrieved from the running `anix-agent daemon`.
#[derive(Debug, Clone)]
pub struct LiveDaemonInfo {
    pub gateway_inbox: PathBuf,
    pub dlq_dir: PathBuf,
    pub topology: TopologySnapshot,
}

pub fn fetch_live_daemon_info(socket_override: Option<PathBuf>) -> Result<LiveDaemonInfo, String> {
    let wsock = default_host_web_socket(socket_override);
    let (status, body) = uds_http_json(&wsock, "GET", "/api/hive/status", None)?;
    if status != 200 {
        return Err(format!("daemon returned HTTP {status}: {body}"));
    }
    let v: serde_json::Value =
        serde_json::from_str(&body).map_err(|e| format!("bad JSON from daemon: {e}"))?;
    if !v.get("enabled").and_then(|b| b.as_bool()).unwrap_or(false) {
        return Err("embedded Hive is not enabled on the running daemon".into());
    }
    let gateway_inbox = v
        .get("gateway_inbox")
        .and_then(|s| s.as_str())
        .map(PathBuf::from)
        .ok_or_else(|| "missing `gateway_inbox` field in /api/hive/status".to_owned())?;
    let dlq_dir = v
        .get("dlq_dir")
        .and_then(|s| s.as_str())
        .map(PathBuf::from)
        .unwrap_or_else(|| gateway_inbox.join("dead_letter"));
    let topo = v
        .get("topology")
        .ok_or_else(|| "missing `topology` field in /api/hive/status".to_owned())?;
    let topology: TopologySnapshot =
        serde_json::from_value(topo.clone()).map_err(|e| format!("invalid topology JSON: {e}"))?;
    Ok(LiveDaemonInfo {
        gateway_inbox,
        dlq_dir,
        topology,
    })
}

fn fetch_live_topology(socket_override: Option<PathBuf>) -> Result<TopologySnapshot, String> {
    fetch_live_daemon_info(socket_override).map(|info| info.topology)
}

fn detect_default_node_id() -> String {
    std::env::var("HOSTNAME")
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
        .map(|s| {
            s.split('.')
                .next()
                .unwrap_or(&s)
                .to_ascii_lowercase()
                .chars()
                .map(|c| {
                    if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                        c
                    } else {
                        '-'
                    }
                })
                .collect()
        })
        .filter(|s: &String| !s.is_empty())
        .unwrap_or_else(|| "local-hive".to_owned())
}

enum DaemonSyncOutcome {
    HotReloaded,
    AutoStarted,
    OutdatedDaemon(u16),
    StartFailed(String),
}

fn auto_start_daemon_via_cli(socket_override: Option<&PathBuf>) -> Result<(), String> {
    let exe =
        std::env::current_exe().map_err(|e| format!("cannot locate current executable: {e}"))?;
    let host_sock = default_host_socket(socket_override.cloned());
    // Do NOT use `.output()` here: on Windows `CreateProcessW` inherits open stdout/stderr
    // pipe handles into the detached `anix-agent daemon` grandchild, blocking `.output()` forever
    // waiting for pipe EOF even after `daemon start` has exited cleanly.
    let status = std::process::Command::new(exe)
        .args(["daemon", "start", "--socket"])
        .arg(&host_sock)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .map_err(|e| format!("failed spawning `anix-agent daemon start`: {e}"))?;
    if status.success() {
        Ok(())
    } else {
        Err(format!(
            "`anix-agent daemon start` exited with status {status}"
        ))
    }
}

fn sync_or_start_daemon(cfg_path: &Path, socket_override: Option<PathBuf>) -> DaemonSyncOutcome {
    let wsock = default_host_web_socket(socket_override.clone());
    let body = serde_json::json!({ "config_path": cfg_path }).to_string();
    match uds_http_json(&wsock, "POST", "/api/hive/reload", Some(&body)) {
        Ok((200, _)) => DaemonSyncOutcome::HotReloaded,
        Ok((code, _)) => DaemonSyncOutcome::OutdatedDaemon(code),
        Err(_) => {
            // If `host.sock` itself is live (e.g. an older daemon without `host.web.sock`), report outdated.
            let hsock = default_host_socket(socket_override.clone());
            #[cfg(unix)]
            let host_live = std::os::unix::net::UnixStream::connect(&hsock).is_ok();
            #[cfg(not(unix))]
            let host_live = fs::read_to_string(&hsock)
                .ok()
                .and_then(|raw| raw.split_whitespace().next().map(str::to_owned))
                .is_some_and(|addr| std::net::TcpStream::connect(&addr).is_ok());
            if host_live {
                return DaemonSyncOutcome::OutdatedDaemon(404);
            }
            match auto_start_daemon_via_cli(socket_override.as_ref()) {
                Ok(()) => DaemonSyncOutcome::AutoStarted,
                Err(err) => DaemonSyncOutcome::StartFailed(err),
            }
        }
    }
}

fn extract_port_from_addr(addr: &str) -> Option<u16> {
    let stripped = addr
        .trim()
        .strip_prefix("anixh://")
        .or_else(|| addr.trim().strip_prefix("http://"))
        .unwrap_or(addr.trim());
    let host_port = stripped.split('/').next().unwrap_or("");
    host_port
        .rsplit_once(':')
        .and_then(|(_, p)| p.parse::<u16>().ok())
}

fn parse_duration_secs(raw: &str) -> Result<u64, String> {
    workbench_proto::parse_duration_secs(raw).map(|n| n.max(30))
}

fn identity_store_for_cfg(cfg: &HiveStackConfig) -> hive_auth::IdentityStore {
    match cfg.identity_dir {
        Some(ref dir) => hive_auth::IdentityStore::new(dir),
        None => hive_auth::IdentityStore::default_store(),
    }
}

#[allow(clippy::too_many_arguments)]
fn run_invite(
    port_override: Option<u16>,
    role_str: String,
    ttl_str: String,
    uses: u32,
    tags: Vec<String>,
    plain: bool,
    no_save: bool,
    config: Option<PathBuf>,
    socket: Option<PathBuf>,
) -> ExitCode {
    let cfg_path = config.unwrap_or_else(user_config_path);
    let cfg_existed = cfg_path.is_file();
    let mut cfg = if cfg_existed {
        match HiveStackConfig::load(&cfg_path) {
            Ok(c) => c,
            Err(err) => {
                eprintln!(
                    "anix-agent hive invite: failed loading `{}`: {err}",
                    cfg_path.display()
                );
                return ExitCode::FAILURE;
            }
        }
    } else {
        let default_id = detect_default_node_id();
        toml::from_str(&starter_config_toml(&default_id)).expect("starter config must parse")
    };

    let mut dirty = !cfg_existed;
    if cfg.node_id == "local-hive" {
        cfg.node_id = detect_default_node_id();
        dirty = true;
    }

    let port = port_override
        .or_else(|| cfg.listen.as_deref().and_then(extract_port_from_addr))
        .or_else(|| cfg.advertise.as_deref().and_then(extract_port_from_addr))
        .unwrap_or(19001);

    let desired_listen = format!("0.0.0.0:{port}");
    if (port_override.is_some() || cfg.listen.is_none())
        && cfg.listen.as_deref() != Some(&desired_listen)
    {
        cfg.listen = Some(desired_listen.clone());
        dirty = true;
    }

    let ifaces = net::enumerate_local_ipv4();
    if cfg.advertise.is_none()
        && let Some(best) = ifaces.first()
    {
        cfg.advertise = Some(format!("{}:{port}", best.ip));
        cfg.direct_reachable = Some(true);
        dirty = true;
    } else if let Some(ref existing_adv) = cfg.advertise
        && port_override.is_some()
        && let Some((host, _)) = existing_adv.rsplit_once(':')
    {
        let updated = format!("{host}:{port}");
        if cfg.advertise.as_deref() != Some(updated.as_str()) {
            cfg.advertise = Some(updated);
            dirty = true;
        }
    }

    // Strip any stale legacy shared token from `hive.toml`.
    if cfg.token.take().is_some() {
        dirty = true;
    }

    // Strict Post-Quantum single-use Enrollment Ticket (ML-DSA-65 + ML-KEM-768).
    let role = match hive_auth::NodeRole::parse(&role_str) {
        Ok(r) => r,
        Err(err) => {
            eprintln!("anix-agent hive invite: {err}");
            return ExitCode::from(2);
        }
    };
    let ttl_secs = match parse_duration_secs(&ttl_str) {
        Ok(s) => s,
        Err(err) => {
            eprintln!("anix-agent hive invite: {err}");
            return ExitCode::from(2);
        }
    };
    let store = identity_store_for_cfg(&cfg);
    let (mut auth, _identity, _cert) = match store.bootstrap_or_load_admin(&cfg.node_id, None) {
        Ok(tuple) => tuple,
        Err(err) => {
            eprintln!("anix-agent hive invite: {err}");
            return ExitCode::FAILURE;
        }
    };
    let seed_addr = cfg
        .advertise
        .clone()
        .or_else(|| ifaces.first().map(|i| format!("{}:{port}", i.ip)))
        .unwrap_or_else(|| format!("127.0.0.1:{port}"));
    let shareable_relay = cfg
        .relay
        .as_deref()
        .filter(|u| {
            let low = u.to_ascii_lowercase();
            !low.contains("127.0.0.1") && !low.contains("localhost") && !low.contains("[::1]")
        })
        .map(ToOwned::to_owned);
    let ticket = match auth.issue_ticket(
        seed_addr.clone(),
        shareable_relay.clone(),
        role,
        tags.clone(),
        ttl_secs,
        uses.max(1),
    ) {
        Ok(t) => t,
        Err(err) => {
            eprintln!("anix-agent hive invite: failed issuing ticket: {err}");
            return ExitCode::FAILURE;
        }
    };
    if !no_save {
        if let Err(err) = store.save_admin_authority(&auth) {
            eprintln!("anix-agent hive invite: failed saving admin authority state: {err}");
            return ExitCode::FAILURE;
        }
        if dirty {
            if let Some(parent) = cfg_path.parent()
                && let Err(err) = fs::create_dir_all(parent)
            {
                eprintln!(
                    "anix-agent hive invite: failed creating `{}`: {err}",
                    parent.display()
                );
                return ExitCode::FAILURE;
            }
            if let Ok(rendered) = toml::to_string_pretty(&cfg)
                && let Err(err) = fs::write(&cfg_path, rendered)
            {
                eprintln!(
                    "anix-agent hive invite: failed writing `{}`: {err}",
                    cfg_path.display()
                );
                return ExitCode::FAILURE;
            }
        }
    }
    let sync_outcome = if !no_save {
        Some(sync_or_start_daemon(&cfg_path, socket))
    } else {
        None
    };
    let ticket_str = match hive_auth::encode_enrollment_ticket(&ticket) {
        Ok(s) => s,
        Err(err) => {
            eprintln!("anix-agent hive invite: failed encoding ticket: {err}");
            return ExitCode::FAILURE;
        }
    };
    let cmd = format!("anix-agent hive join {ticket_str}");
    if plain {
        println!("{cmd}");
        return ExitCode::SUCCESS;
    }
    let listen_disp = cfg.listen.as_deref().unwrap_or(&desired_listen);
    println!(
        "◈ anix-agent hive invite  (node: {} · listen: {listen_disp} · PQ ML-DSA-65 + ML-KEM-768)",
        cfg.node_id
    );
    println!(
        "  cluster: {} ({}) · ring_epoch={} · admins={}",
        auth.cluster_id(),
        hive_auth::short_fp(&auth.cluster_fp()),
        auth.verifier().ring_epoch(),
        auth.verifier().current_ring().payload.admins.len(),
    );
    if let Some(ref relay) = shareable_relay {
        println!("  relay:   {relay} (NAT enrollment fallback enabled)");
    }
    println!(
        "  ticket:  role={} · uses={} · ttl={}s · seed=anixh://{seed_addr}",
        role.as_str(),
        uses.max(1),
        ttl_secs
    );
    if !tags.is_empty() {
        println!("  tags:    {}", tags.join(", "));
    }
    if let Some(outcome) = sync_outcome {
        match outcome {
            DaemonSyncOutcome::HotReloaded => {
                println!("  live:    hot-reloaded running daemon (enrollment endpoint active)");
            }
            DaemonSyncOutcome::AutoStarted => {
                println!("  live:    auto-started background `anix-agent daemon`");
            }
            DaemonSyncOutcome::OutdatedDaemon(code) => {
                println!(
                    "  warn:    running daemon returned HTTP {code}; run `anix-agent daemon restart`"
                );
            }
            DaemonSyncOutcome::StartFailed(err) => {
                println!("  warn:    auto-start failed ({err}); run `anix-agent daemon start`");
            }
        }
    }
    println!();
    println!("  # Paste on the joining Mac / Windows / Linux host (single-use, MITM-pinned):");
    println!("  {cmd}");
    println!();
    println!(
        "  tip: revoke any device individually later via `anix-agent hive auth revoke <node_id>`."
    );
    ExitCode::SUCCESS
}

#[allow(clippy::too_many_arguments)]
fn run_join(
    target: Option<String>,
    node_id: Option<String>,
    listen: Option<String>,
    advertise: Option<String>,
    no_listen: bool,
    labels: Vec<String>,
    taints: Vec<String>,
    config: Option<PathBuf>,
    socket: Option<PathBuf>,
) -> ExitCode {
    if target.is_none() && advertise.is_none() && listen.is_none() {
        eprintln!(
            "anix-agent hive join: provide a PQ enrollment ticket (`anixjoin1_...`) generated via `anix-agent hive auth invite`, or a relay (`https://vps:3777`)"
        );
        return ExitCode::from(2);
    }

    let cfg_path = config.unwrap_or_else(user_config_path);
    let cfg_existed = cfg_path.is_file();
    let mut cfg = if cfg_existed {
        match HiveStackConfig::load(&cfg_path) {
            Ok(c) => c,
            Err(err) => {
                eprintln!(
                    "anix-agent hive join: failed loading `{}`: {err}",
                    cfg_path.display()
                );
                return ExitCode::FAILURE;
            }
        }
    } else {
        let default_id = node_id.clone().unwrap_or_else(detect_default_node_id);
        toml::from_str(&starter_config_toml(&default_id)).expect("starter config must parse")
    };

    if let Some(id) = node_id {
        cfg.node_id = id;
    } else if cfg.node_id == "local-hive" {
        cfg.node_id = detect_default_node_id();
    }

    let mut joined_mode = "p2p-seed";
    let mut p2p_target_hp: Option<String> = None;
    let mut enrolled_summary: Option<(String, String, String, String)> = None;
    if let Some(raw_target) = target {
        let trimmed = raw_target.trim();
        if hive_auth::is_enrollment_ticket(trimmed) {
            joined_mode = "pq-enrolled";
            let ticket = match hive_auth::decode_enrollment_ticket(trimmed) {
                Ok(t) => t,
                Err(err) => {
                    eprintln!("anix-agent hive join: invalid enrollment ticket: {err}");
                    return ExitCode::from(2);
                }
            };
            let store = identity_store_for_cfg(&cfg);
            let identity = match store.load_or_create_node_identity() {
                Ok(id) => id,
                Err(err) => {
                    eprintln!("anix-agent hive join: failed creating local PQ identity: {err}");
                    return ExitCode::FAILURE;
                }
            };
            let req = match hive_auth::cert::build_enroll_request(&ticket, &cfg.node_id, &identity)
            {
                Ok(r) => r,
                Err(err) => {
                    eprintln!("anix-agent hive join: failed preparing enrollment request: {err}");
                    return ExitCode::FAILURE;
                }
            };
            let seed_uri = if ticket.payload.seed_addr.is_empty() {
                String::new()
            } else if ticket.payload.seed_addr.contains("://") {
                ticket.payload.seed_addr.clone()
            } else {
                format!("anixh://{}", ticket.payload.seed_addr)
            };
            let direct_res = if !seed_uri.is_empty() {
                mesh_http::enroll_with_seed(&seed_uri, &req, 10_000)
            } else {
                Err("no direct seed_addr in ticket".into())
            };
            let mut enrolled_via_direct = false;
            let resp = match direct_res {
                Ok(r) => {
                    enrolled_via_direct = true;
                    r
                }
                Err(direct_err) => {
                    if let (Some(relay_url), Some(issuer_node)) = (
                        ticket.payload.relay_url.as_deref(),
                        ticket.payload.issuer_node_id.as_deref(),
                    ) {
                        match mesh_http::enroll_via_relay(relay_url, issuer_node, &req, 15_000) {
                            Ok(r) => {
                                joined_mode = "pq-enrolled (via blind-E2E relay)";
                                r
                            }
                            Err(relay_err) => {
                                eprintln!(
                                    "anix-agent hive join: direct enroll failed ({direct_err}); relay enroll also failed ({relay_err})"
                                );
                                return ExitCode::FAILURE;
                            }
                        }
                    } else {
                        eprintln!("anix-agent hive join: {direct_err}");
                        return ExitCode::FAILURE;
                    }
                }
            };
            let bundle = match hive_auth::cert::open_enroll_response(&resp, &identity, &ticket) {
                Ok(b) => b,
                Err(err) => {
                    eprintln!("anix-agent hive join: enrollment verification failed: {err}");
                    return ExitCode::FAILURE;
                }
            };
            if let Err(err) = store.save_enrolled_bundle(&bundle) {
                eprintln!("anix-agent hive join: failed saving enrolled certificate: {err}");
                return ExitCode::FAILURE;
            }
            if !seed_uri.is_empty() && (enrolled_via_direct || ticket.payload.relay_url.is_none()) {
                if let Ok(hp) = mesh_http::parse_mesh_host_port(&seed_uri) {
                    p2p_target_hp = Some(hp);
                }
                if !cfg.seeds.iter().any(|s| s == &seed_uri) {
                    cfg.seeds.push(seed_uri);
                }
            }
            if let Some(ref relay_url) = ticket.payload.relay_url {
                if cfg.relay.is_none() {
                    cfg.relay = Some(relay_url.clone());
                } else if crate::relay::is_public_relay_url(relay_url)
                    && let Some(norm) = crate::relay::normalize_relay_url(relay_url)
                {
                    let already_primary = cfg
                        .relay
                        .as_deref()
                        .and_then(crate::relay::normalize_relay_url)
                        .is_some_and(|p| p.eq_ignore_ascii_case(&norm));
                    let already_extra = cfg.relays.iter().any(|u| {
                        crate::relay::normalize_relay_url(u)
                            .is_some_and(|n| n.eq_ignore_ascii_case(&norm))
                    });
                    if !already_primary && !already_extra {
                        cfg.relays.push(norm);
                    }
                }
            }
            cfg.token = None;
            enrolled_summary = Some((
                bundle.trust_chain.cluster_id().to_owned(),
                hive_auth::short_fp(bundle.trust_chain.cluster_fp()),
                bundle.node_cert.payload.role.as_str().to_owned(),
                hive_auth::short_fp(identity.signing.public_key().fingerprint_hex()),
            ));
        } else if trimmed.starts_with("anixh://") {
            eprintln!(
                "anix-agent hive join: legacy plaintext/token `anixh://` join has been removed; generate a Post-Quantum enrollment ticket via `anix-agent hive auth invite` on any admin node and run `anix-agent hive join <anixjoin1_...>`"
            );
            return ExitCode::from(2);
        } else {
            joined_mode = "relay";
            cfg.relay = Some(trimmed.to_owned());
        }
    }

    cfg.token = None;

    let mut auto_detected_adv = false;
    if no_listen {
        cfg.listen = None;
        cfg.advertise = None;
        cfg.direct_reachable = Some(false);
    } else if let Some(adv) = advertise {
        let bare_adv = adv
            .trim()
            .strip_prefix("anixh://")
            .unwrap_or(adv.trim())
            .to_owned();
        if listen.is_none()
            && let Some(port) = extract_port_from_addr(&bare_adv)
        {
            cfg.listen = Some(format!("0.0.0.0:{port}"));
        }
        cfg.advertise = Some(bare_adv);
        cfg.direct_reachable = Some(true);
    } else if (joined_mode == "p2p" || joined_mode == "pq-enrolled")
        && let Some(ref target_hp) = p2p_target_hp
        && cfg.advertise.is_none()
        && let Some(local_ip) = net::detect_outbound_ipv4_for(target_hp)
    {
        // Zero-config P2P: auto-select matching outbound local IP via kernel routing table!
        let port = listen
            .as_deref()
            .and_then(extract_port_from_addr)
            .or_else(|| cfg.listen.as_deref().and_then(extract_port_from_addr))
            .or_else(|| extract_port_from_addr(target_hp))
            .unwrap_or(19001);
        cfg.advertise = Some(format!("{local_ip}:{port}"));
        if listen.is_none() {
            cfg.listen = Some(format!("0.0.0.0:{port}"));
        }
        cfg.direct_reachable = Some(true);
        auto_detected_adv = true;
    }

    if !no_listen {
        if let Some(l) = listen {
            cfg.listen = Some(l);
        } else if !cfg_existed && joined_mode == "relay" && cfg.advertise.is_none() {
            cfg.listen = None;
        }
    }

    for raw in labels {
        if let Some((k, v)) = raw.split_once('=') {
            let k = k.trim();
            let v = v.trim();
            if !k.is_empty() && !v.is_empty() {
                cfg.labels.insert(k.to_ascii_lowercase(), v.to_owned());
            }
        }
    }
    for t in taints {
        let t = t.trim();
        if !t.is_empty() && !cfg.taints.iter().any(|x| x == t) {
            cfg.taints.push(t.to_owned());
        }
    }

    if let Some(parent) = cfg_path.parent()
        && let Err(err) = fs::create_dir_all(parent)
    {
        eprintln!(
            "anix-agent hive join: failed creating `{}`: {err}",
            parent.display()
        );
        return ExitCode::FAILURE;
    }
    let rendered = match toml::to_string_pretty(&cfg) {
        Ok(s) => s,
        Err(err) => {
            eprintln!("anix-agent hive join: failed serializing config: {err}");
            return ExitCode::FAILURE;
        }
    };
    if let Err(err) = fs::write(&cfg_path, rendered) {
        eprintln!(
            "anix-agent hive join: failed writing `{}`: {err}",
            cfg_path.display()
        );
        return ExitCode::FAILURE;
    }

    let sync_outcome = sync_or_start_daemon(&cfg_path, socket);

    println!(
        "◈ updated Hive config -> {} ({joined_mode})",
        cfg_path.display()
    );
    println!("  node_id: {}", cfg.node_id);
    if let Some((cluster_id, cluster_fp, role, key_fp)) = enrolled_summary {
        println!("  cluster: {cluster_id} ({cluster_fp})");
        println!("  cert:    role={role} · key={key_fp} · ML-DSA-65 + ML-KEM-768");
        println!("  crypto:  APQT/1 mutual-auth ChaCha20-Poly1305 (zero shared token)");
    }
    if let Some(ref relay) = cfg.relay {
        println!("  relay:   {relay}");
    }
    if !cfg.seeds.is_empty() {
        println!("  peers:   {}", cfg.seeds.join(", "));
    }
    if let Some(ref adv) = cfg.advertise {
        let auto_note = if auto_detected_adv {
            " · auto-detected via route"
        } else {
            ""
        };
        println!(
            "  direct:  anixh://{adv} (listen={}{auto_note})",
            cfg.listen.as_deref().unwrap_or("none")
        );
    } else if cfg.relay.is_some() {
        println!("  direct:  disabled (outbound Relay/DERP WebSocket only)");
    }
    match sync_outcome {
        DaemonSyncOutcome::HotReloaded => {
            println!(
                "  live:    hot-reloaded running daemon immediately (zero downtime — no restart needed)"
            );
        }
        DaemonSyncOutcome::AutoStarted => {
            println!(
                "  live:    auto-started background `anix-agent daemon` (connected immediately!)"
            );
            println!("  tip:     run `anix-agent daemon install` for OS login autostart");
        }
        DaemonSyncOutcome::OutdatedDaemon(code) => {
            println!(
                "  warn:    running daemon returned HTTP {code} (older version without live Hive reload)"
            );
            println!(
                "  next:    run `anix-agent daemon restart` once to upgrade the background daemon"
            );
        }
        DaemonSyncOutcome::StartFailed(err) => {
            println!("  warn:    auto-start failed ({err})");
            println!("  next:    run `anix-agent daemon start` to connect immediately");
        }
    }
    ExitCode::SUCCESS
}

fn run_revoke(node_id: String, config: Option<PathBuf>, socket: Option<PathBuf>) -> ExitCode {
    let cfg_path = config.unwrap_or_else(user_config_path);
    let cfg = if cfg_path.is_file() {
        HiveStackConfig::load(&cfg_path).ok()
    } else {
        None
    };
    let store = cfg
        .as_ref()
        .map(identity_store_for_cfg)
        .unwrap_or_else(hive_auth::IdentityStore::default_store);

    if !store.has_enrolled_identity() {
        eprintln!(
            "anix-agent hive revoke: this node is not enrolled in any cluster (`{}`)",
            store.dir().display()
        );
        return ExitCode::FAILURE;
    }
    let (mut auth, id, cert) = match (
        store.load_or_create_node_identity(),
        store.load_node_cert(),
        store.load_verifier(),
    ) {
        (Ok(id), Ok(cert), Ok(ver)) => {
            let id_arc = std::sync::Arc::new(id);
            let ver_arc = std::sync::Arc::new(ver);
            match store.load_admin_authority(std::sync::Arc::clone(&id_arc), &cert, ver_arc) {
                Ok(Some(a)) => (a, id_arc, cert),
                Ok(None) => {
                    eprintln!(
                        "anix-agent hive revoke: this node (`{}`) is not an active admin in the Cluster Trust Ring; run on any `admin` node",
                        cert.payload.node_id
                    );
                    return ExitCode::FAILURE;
                }
                Err(err) => {
                    eprintln!("anix-agent hive revoke: failed loading admin authority: {err}");
                    return ExitCode::FAILURE;
                }
            }
        }
        (Err(e), _, _) | (_, Err(e), _) | (_, _, Err(e)) => {
            eprintln!("anix-agent hive revoke: failed loading local PQ identity: {e}");
            return ExitCode::FAILURE;
        }
    };
    let outcome = match auth.revoke_node(&node_id) {
        Ok(o) => o,
        Err(err) => {
            eprintln!("anix-agent hive revoke: {err}");
            return ExitCode::FAILURE;
        }
    };
    if let Err(err) = store.save_admin_authority(&auth) {
        eprintln!("anix-agent hive revoke: failed saving updated TrustRing/CRL: {err}");
        return ExitCode::FAILURE;
    }
    // Hot-reload local daemon so it immediately enforces the bumped TrustRing & CRL.
    let _ = sync_or_start_daemon(&cfg_path, socket.clone());

    // Proactively push updated TrustRing + signed CRL to all currently online P2P peers.
    let mut pushed = 0usize;
    if let Ok(info) = fetch_live_daemon_info(socket) {
        let pq_cfg = hive_auth::PqServerConfig::new(
            id,
            std::sync::Arc::new(cert),
            std::sync::Arc::clone(auth.verifier()),
        );
        let ring_updates: Vec<_> = outcome.new_ring.iter().cloned().collect();
        for peer in &info.topology.peers {
            if !peer.id.eq_ignore_ascii_case(&node_id) && peer.endpoint.starts_with("anixh://") {
                if !ring_updates.is_empty() {
                    let _ =
                        mesh_http::push_trust_to_peer(&peer.endpoint, &pq_cfg, None, &ring_updates);
                }
                if mesh_http::push_crl_to_peer(&peer.endpoint, &pq_cfg, None, &outcome.crl).is_ok()
                {
                    pushed += 1;
                }
            }
        }
    }

    println!("◈ revoked node `{node_id}`");
    if let Some(ref ring) = outcome.new_ring {
        println!(
            "  trust:   ring_epoch={} (removed from admin Trust Ring; {} admin(s) remaining)",
            ring.payload.epoch,
            ring.payload.admins.len()
        );
    }
    println!(
        "  crl_rev: {} (revoked_nodes={})",
        outcome.crl.payload.rev,
        outcome.crl.payload.revoked_nodes.len()
    );
    println!(
        "  pushed:  {pushed} online peer(s) updated immediately (remaining peers sync on next handshake)"
    );
    ExitCode::SUCCESS
}

fn run_certs(config: Option<PathBuf>) -> ExitCode {
    let cfg_path = config.unwrap_or_else(user_config_path);
    let store = if cfg_path.is_file() {
        HiveStackConfig::load(&cfg_path)
            .ok()
            .map(|c| identity_store_for_cfg(&c))
            .unwrap_or_else(hive_auth::IdentityStore::default_store)
    } else {
        hive_auth::IdentityStore::default_store()
    };

    println!("◈ anix-agent hive certs  ({})", store.dir().display());
    if !store.has_enrolled_identity() {
        println!(
            "  status: not enrolled (run `anix-agent hive auth invite` on any admin node or `anix-agent hive join <ticket>`)"
        );
        return ExitCode::SUCCESS;
    }
    if let (Ok(chain), Ok(cert), Ok(crl)) = (
        store.load_trust_chain(),
        store.load_node_cert(),
        store.load_crl(),
    ) {
        let latest = chain.latest();
        let key_fp = cert
            .key_fingerprint()
            .map(|f| hive_auth::short_fp(&f))
            .unwrap_or_else(|_| "unknown".into());
        println!(
            "  cluster: {} ({}) · ring_epoch={}",
            chain.cluster_id(),
            hive_auth::short_fp(chain.cluster_fp()),
            chain.epoch()
        );
        println!(
            "  local:   node={} · role={} · serial={} · key={} · alg={}+{}",
            cert.payload.node_id,
            cert.payload.role.as_str(),
            cert.payload.serial,
            key_fp,
            cert.payload.sign_alg.as_str(),
            cert.payload.kem_alg.as_str()
        );
        if !cert.payload.tags.is_empty() {
            println!("  tags:    {}", cert.payload.tags.join(", "));
        }
        println!(
            "  crl:     rev={} · revoked_nodes=[{}]",
            crl.payload.rev,
            crl.payload.revoked_nodes.join(", ")
        );
        println!();
        println!(
            "  Cluster Admin Trust Ring ({} peer-equal admin(s)):",
            latest.payload.admins.len()
        );
        for adm in &latest.payload.admins {
            let marker = if adm.node_id.eq_ignore_ascii_case(&cert.payload.node_id) {
                " (this node)"
            } else {
                ""
            };
            println!(
                "    - {:<20} {}{marker}",
                adm.node_id,
                hive_auth::short_fp(&adm.key_fp)
            );
        }
    }

    if let Ok(ledger) = store.load_admin_ledger()
        && let Ok(crl) = store.load_crl()
        && let Ok(ver) = store.load_verifier()
        && let Ok(id) = store.load_or_create_node_identity()
        && let Ok(cert) = store.load_node_cert()
        && let Ok(Some(auth)) =
            store.load_admin_authority(std::sync::Arc::new(id), &cert, std::sync::Arc::new(ver))
    {
        let _ = ledger;
        if !auth.issued_certs().is_empty() {
            println!();
            println!(
                "  Locally issued certificates ({}):",
                auth.issued_certs().len()
            );
            for rec in auth.issued_certs() {
                let revoked = rec.revoked
                    || crl.payload.revoked_serials.contains(&rec.serial)
                    || crl
                        .payload
                        .revoked_nodes
                        .iter()
                        .any(|n| n.eq_ignore_ascii_case(&rec.node_id));
                let status = if revoked { "REVOKED" } else { "active" };
                let tags_s = if rec.tags.is_empty() {
                    String::new()
                } else {
                    format!(" tags=[{}]", rec.tags.join(","))
                };
                println!(
                    "    #{:<20} {:<18} {:<8} {:<8} {}{tags_s}",
                    rec.serial,
                    rec.node_id,
                    rec.role.as_str(),
                    status,
                    hive_auth::short_fp(&rec.key_fp),
                );
            }
        }
    }
    ExitCode::SUCCESS
}

fn run_status(as_json: bool, socket: Option<PathBuf>) -> ExitCode {
    match fetch_live_topology(socket) {
        Ok(topo) => {
            if as_json {
                match serde_json::to_string_pretty(&topo) {
                    Ok(out) => {
                        println!("{out}");
                        return ExitCode::SUCCESS;
                    }
                    Err(err) => {
                        eprintln!("anix-agent hive status: {err}");
                        return ExitCode::FAILURE;
                    }
                }
            }
            println!("◈ anix-agent hive status");
            println!("  node:    {} ({}/{})", topo.node_id, topo.os, topo.arch);
            if let Some(ref listen) = topo.listen {
                let adv = if topo.advertise.starts_with("local://") {
                    listen.clone()
                } else {
                    topo.advertise.clone()
                };
                println!("  direct:  anixh://{adv} (listen={listen})");
            } else {
                println!("  direct:  none (zero inbound ports)");
            }
            if !topo.seeds.is_empty() {
                println!("  seeds:   {}", topo.seeds.join(", "));
            }
            if !topo.relays.is_empty() {
                if topo.relays.len() == 1 {
                    let r = &topo.relays[0];
                    let adv = r
                        .advertise_url
                        .as_deref()
                        .filter(|a| !a.eq_ignore_ascii_case(&r.url))
                        .map(|a| format!(" (public={a})"))
                        .unwrap_or_default();
                    let state = if r.connected {
                        match r.rtt_ms {
                            Some(ms) => format!("connected · {ms}ms · {} peer(s)", r.peer_count),
                            None => format!("connected · {} peer(s)", r.peer_count),
                        }
                    } else {
                        "reconnecting".to_owned()
                    };
                    println!("  relay:   {}{adv} ({state})", r.url);
                } else {
                    let connected_n = topo.relays.iter().filter(|r| r.connected).count();
                    println!(
                        "  relays:  {connected_n}/{} connected (auto lowest-RTT)",
                        topo.relays.len()
                    );
                    for r in &topo.relays {
                        let adv = r
                            .advertise_url
                            .as_deref()
                            .filter(|a| !a.eq_ignore_ascii_case(&r.url))
                            .map(|a| format!(" -> {a}"))
                            .unwrap_or_default();
                        let state = if r.connected {
                            match r.rtt_ms {
                                Some(ms) => {
                                    format!("connected · {ms}ms · {} peer(s)", r.peer_count)
                                }
                                None => format!("connected · {} peer(s)", r.peer_count),
                            }
                        } else {
                            "reconnecting".to_owned()
                        };
                        println!("    - {}{adv} [{state}]", r.url);
                    }
                }
            } else if let Some(ref relay) = topo.relay_url {
                println!(
                    "  relay:   {relay} ({})",
                    if topo.relay_connected {
                        "connected"
                    } else {
                        "reconnecting"
                    }
                );
            } else if topo.listen.is_none() && topo.peers.is_empty() {
                println!(
                    "  relay:   local-only (run `anix-agent hive auth invite` or `anix-agent hive join <ticket>`)"
                );
            } else {
                println!("  relay:   none (P2P mode)");
            }
            let visible_labels = crate::capabilities::strip_internal_labels(&topo.labels);
            if !visible_labels.is_empty() {
                let lbls: Vec<String> = visible_labels
                    .iter()
                    .map(|(k, v)| format!("{k}={v}"))
                    .collect();
                println!("  labels:  {}", lbls.join(", "));
            }
            if !topo.taints.is_empty() {
                println!("  taints:  {}", topo.taints.join(", "));
            }
            println!("  caps:    {}", topo.capabilities.join(", "));
            if topo.dlq_count > 0 {
                println!(
                    "  dlq:     {} failed message(s) (run `anix-agent hive debug dlq list`)",
                    topo.dlq_count
                );
            }
            println!("  peers:   {}", topo.peers.len());
            for p in &topo.peers {
                let tag = if p.dynamic { "dynamic" } else { "static" };
                let lat = if p.successes > 0 || (p.ewma_latency_ms - 500.0).abs() > 0.01 {
                    format!(" · {:.0}ms", p.ewma_latency_ms)
                } else {
                    String::new()
                };
                println!(
                    "    - {} [{} · {}{lat}] caps=[{}]",
                    p.id,
                    p.endpoint,
                    tag,
                    p.capabilities.join(", ")
                );
            }
            ExitCode::SUCCESS
        }
        Err(err) => {
            eprintln!("anix-agent hive status: {err}");
            ExitCode::FAILURE
        }
    }
}

fn run_find(
    cap: Option<String>,
    raw_labels: Vec<String>,
    tolerations: Vec<String>,
    exclude_self: bool,
    limit: Option<usize>,
    as_json: bool,
    socket: Option<PathBuf>,
) -> ExitCode {
    let mut labels = BTreeMap::new();
    for raw in raw_labels {
        match crate::capabilities::parse_label_selector(&raw) {
            Ok((k, v)) => {
                labels.insert(k, v);
            }
            Err(err) => {
                eprintln!("anix-agent hive find: {err}");
                return ExitCode::FAILURE;
            }
        }
    }
    let topo = match fetch_live_topology(socket) {
        Ok(t) => t,
        Err(err) => {
            eprintln!("anix-agent hive find: {err}");
            return ExitCode::FAILURE;
        }
    };
    let query = crate::capabilities::CapabilityQuery {
        capability: cap.map(|s| s.trim().to_owned()).filter(|s| !s.is_empty()),
        labels,
        tolerations,
        exclude_self,
        limit,
    };
    let matches = crate::capabilities::find_in_topology(&topo, &query);
    if as_json {
        let payload = serde_json::json!({
            "ok": true,
            "node_id": topo.node_id,
            "query": query,
            "count": matches.len(),
            "matches": matches,
        });
        println!(
            "{}",
            serde_json::to_string_pretty(&payload).unwrap_or_default()
        );
        return if matches.is_empty() {
            ExitCode::FAILURE
        } else {
            ExitCode::SUCCESS
        };
    }
    if matches.is_empty() {
        println!("◈ anix-agent hive find: no matching nodes");
        return ExitCode::FAILURE;
    }
    println!("◈ anix-agent hive find ({} match(es))", matches.len());
    for line in crate::capabilities::format_matches_summary(&matches) {
        println!("{line}");
    }
    ExitCode::SUCCESS
}

fn run_ping(target: String, count: u32, timeout: u64, socket: Option<PathBuf>) -> ExitCode {
    let info = match fetch_live_daemon_info(socket) {
        Ok(i) => i,
        Err(err) => {
            eprintln!("anix-agent hive ping: {err}");
            return ExitCode::FAILURE;
        }
    };
    let peer_id = target
        .trim()
        .strip_prefix("peer://")
        .unwrap_or(target.trim())
        .to_string();
    let uri = format!("peer://{peer_id}");
    let path_desc = if peer_id == info.topology.node_id {
        "local-self".to_string()
    } else if let Some(p) = info.topology.peers.iter().find(|p| p.id == peer_id) {
        let mode = if p.endpoint.starts_with("anixh://") {
            "direct"
        } else if p.endpoint.starts_with("anixr://") {
            "relay/DERP"
        } else {
            p.scheme.as_str()
        };
        format!("{mode} · {}", p.endpoint)
    } else {
        "unknown (attempting route)".to_string()
    };

    println!("◈ anix-agent hive ping {peer_id} (path: {path_desc})");
    let total = count.max(1);
    let mut rtts: Vec<f64> = Vec::new();
    for seq in 1..=total {
        let started = Instant::now();
        let payload = format!("ping-{seq}");
        match send_via_gateway(
            &info.gateway_inbox,
            &uri,
            &payload,
            true,
            timeout.max(1),
            Some(&info.topology.node_id),
        ) {
            Ok((0, reply)) => {
                let ms = started.elapsed().as_secs_f64() * 1000.0;
                rtts.push(ms);
                println!("  seq={seq} rtt={ms:.1}ms  {}", reply.trim());
            }
            Ok((code, reply)) => {
                let ms = started.elapsed().as_secs_f64() * 1000.0;
                println!(
                    "  seq={seq} FAILED (exit={code}, {ms:.1}ms): {}",
                    reply.trim()
                );
            }
            Err(err) => {
                println!("  seq={seq} ERROR: {err}");
            }
        }
    }

    if rtts.is_empty() {
        println!("  summary: 0/{total} ok");
        return ExitCode::FAILURE;
    }
    let min = rtts.iter().copied().fold(f64::INFINITY, f64::min);
    let max = rtts.iter().copied().fold(0.0_f64, f64::max);
    let avg = rtts.iter().sum::<f64>() / (rtts.len() as f64);
    println!(
        "  summary: {}/{total} ok · min={min:.1}ms avg={avg:.1}ms max={max:.1}ms",
        rtts.len()
    );
    if rtts.len() == total as usize {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

fn run_doctor(config: Option<PathBuf>, socket: Option<PathBuf>) -> ExitCode {
    println!("◈ anix-agent hive doctor");
    let mut warnings = 0usize;

    // 1. Config check
    let cfg_path = config.unwrap_or_else(resolve_default_config_path);
    if cfg_path.is_file() {
        match HiveStackConfig::load(&cfg_path) {
            Ok(cfg) => {
                println!(
                    "  [ok]   config: {} (node={}, token={})",
                    cfg_path.display(),
                    cfg.node_id,
                    if cfg.token.is_some() { "set" } else { "none" }
                );
                if cfg.listen.is_some() && cfg.token.is_none() {
                    warnings += 1;
                    println!(
                        "  [warn] security: TCP listener `{}` has no token set (run `anix-agent hive auth invite` to generate one)",
                        cfg.listen.as_deref().unwrap_or("")
                    );
                }
            }
            Err(err) => {
                warnings += 1;
                println!(
                    "  [warn] config: failed parsing `{}`: {err}",
                    cfg_path.display()
                );
            }
        }
    } else {
        println!(
            "  [info] config: {} not yet created (local-only mode; run `anix-agent hive auth invite` or `hive join`)",
            cfg_path.display()
        );
    }

    // 2. Local interfaces
    let ifaces = net::enumerate_local_ipv4();
    if ifaces.is_empty() {
        warnings += 1;
        println!("  [warn] network: no non-loopback IPv4 interfaces detected");
    } else {
        let summary: Vec<String> = ifaces
            .iter()
            .map(|i| format!("{}:{}({})", i.kind.label(), i.ip, i.name))
            .collect();
        println!("  [ok]   network: {}", summary.join(", "));
    }

    // 3. Running daemon & live topology
    match fetch_live_daemon_info(socket) {
        Ok(info) => {
            let t = &info.topology;
            println!(
                "  [ok]   daemon: running (node={}, uptime={}s, inbox={})",
                t.node_id,
                t.uptime_ms / 1000,
                info.gateway_inbox.display()
            );
            if let Some(ref listen) = t.listen {
                println!(
                    "  [ok]   p2p: listening on {listen} (advertise={})",
                    t.advertise
                );
            } else {
                println!("  [info] p2p: listener disabled (zero open inbound ports)");
            }
            if !t.relays.is_empty() {
                for r in &t.relays {
                    if r.connected {
                        let rtt = r
                            .rtt_ms
                            .map(|ms| format!(" ({ms}ms, {} peer(s))", r.peer_count))
                            .unwrap_or_else(|| format!(" ({} peer(s))", r.peer_count));
                        println!("  [ok]   relay: connected to {}{rtt}", r.url);
                    } else {
                        warnings += 1;
                        println!("  [warn] relay: NOT connected to {} (reconnecting)", r.url);
                    }
                }
            } else if let Some(ref relay) = t.relay_url {
                if t.relay_connected {
                    println!("  [ok]   relay: connected to {relay}");
                } else {
                    warnings += 1;
                    println!("  [warn] relay: NOT connected to {relay} (reconnecting)");
                }
            }
            let direct_n = t
                .peers
                .iter()
                .filter(|p| p.endpoint.starts_with("anixh://"))
                .count();
            let relay_n = t
                .peers
                .iter()
                .filter(|p| p.endpoint.starts_with("anixr://"))
                .count();
            let local_n = t.peers.len().saturating_sub(direct_n + relay_n);
            println!(
                "  [ok]   peers: {} total ({direct_n} direct P2P, {relay_n} relay, {local_n} local)",
                t.peers.len()
            );
            for p in &t.peers {
                if p.failures > 0 {
                    warnings += 1;
                    println!(
                        "  [warn] peer `{}`: {} failure(s), {} success(es), ewma={:.0}ms",
                        p.id, p.failures, p.successes, p.ewma_latency_ms
                    );
                }
            }
            if t.dlq_count > 0 {
                warnings += 1;
                println!(
                    "  [warn] dlq: {} failed message(s) in `{}` (run `anix-agent hive debug dlq list`)",
                    t.dlq_count,
                    info.dlq_dir.display()
                );
            } else {
                println!("  [ok]   dlq: empty (0 dead letters)");
            }
        }
        Err(err) => {
            warnings += 1;
            println!("  [warn] daemon: {err}");
        }
    }

    if warnings == 0 {
        println!("  result: healthy");
        ExitCode::SUCCESS
    } else {
        println!("  result: {warnings} warning(s)");
        ExitCode::SUCCESS
    }
}

fn run_dlq(action: DlqAction, socket: Option<PathBuf>) -> ExitCode {
    let info = match fetch_live_daemon_info(socket) {
        Ok(i) => i,
        Err(err) => {
            eprintln!("anix-agent hive dlq: {err}");
            return ExitCode::FAILURE;
        }
    };
    let dlq_new = info.dlq_dir.join("new");
    let mut entries: Vec<(String, PathBuf, MaildirEnvelope)> = Vec::new();
    if let Ok(rd) = fs::read_dir(&dlq_new) {
        let mut names: Vec<String> = rd
            .filter_map(Result::ok)
            .filter(|e| e.path().is_file())
            .filter_map(|e| e.file_name().into_string().ok())
            .collect();
        names.sort();
        for name in names {
            let p = dlq_new.join(&name);
            if let Ok(raw) = fs::read_to_string(&p) {
                let env = MaildirEnvelope::parse(&raw, &name);
                entries.push((name, p, env));
            }
        }
    }

    match action {
        DlqAction::List => {
            if entries.is_empty() {
                println!("◈ hive dlq: empty ({})", info.dlq_dir.display());
                return ExitCode::SUCCESS;
            }
            println!(
                "◈ hive dlq: {} failed message(s) ({})",
                entries.len(),
                info.dlq_dir.display()
            );
            for (name, _, env) in &entries {
                let id = env.message_id();
                let target = env
                    .headers
                    .extra
                    .get("to")
                    .map(String::as_str)
                    .unwrap_or("?");
                let trace = env
                    .headers
                    .extra
                    .get("trace-id")
                    .map(String::as_str)
                    .unwrap_or("-");
                let reason = env
                    .headers
                    .extra
                    .get("dlq-reason")
                    .map(String::as_str)
                    .unwrap_or("unknown");
                println!("  - {id}  file={name}  to={target}  trace={trace}");
                println!("    reason: {reason}");
            }
            ExitCode::SUCCESS
        }
        DlqAction::Replay { message_id, all } => {
            if !all && message_id.is_none() {
                eprintln!("anix-agent hive dlq replay: pass a <message_id> or `--all`");
                return ExitCode::from(2);
            }
            let mut replayed = 0usize;
            for (name, path, mut env) in entries {
                if !all
                    && message_id.as_deref() != Some(env.message_id())
                    && message_id.as_deref() != Some(name.as_str())
                {
                    continue;
                }
                env.headers.extra.remove("dlq-reason");
                if let Err(err) = maildir::deliver_maildir(&info.gateway_inbox, &env) {
                    eprintln!("  failed replaying `{}`: {err}", env.message_id());
                    continue;
                }
                let _ = fs::remove_file(&path);
                replayed += 1;
            }
            println!("◈ hive dlq replay: re-queued {replayed} message(s)");
            ExitCode::SUCCESS
        }
        DlqAction::Purge => {
            let mut removed = 0usize;
            for (_, path, _) in entries {
                if fs::remove_file(&path).is_ok() {
                    removed += 1;
                }
            }
            println!("◈ hive dlq purge: removed {removed} message(s)");
            ExitCode::SUCCESS
        }
    }
}

fn run_apply(config: Option<PathBuf>, socket: Option<PathBuf>) -> ExitCode {
    let cfg_path = config.unwrap_or_else(resolve_default_config_path);
    if let Err(err) = HiveStackConfig::load(&cfg_path) {
        eprintln!("anix-agent hive apply: {err}");
        return ExitCode::FAILURE;
    }
    let wsock = default_host_web_socket(socket);
    let body = serde_json::json!({ "config_path": cfg_path }).to_string();
    match uds_http_json(&wsock, "POST", "/api/hive/reconcile", Some(&body)) {
        Ok((200, resp)) => {
            println!(
                "◈ hive apply succeeded ({}): {}",
                cfg_path.display(),
                resp.trim()
            );
            ExitCode::SUCCESS
        }
        Ok((code, resp)) => {
            eprintln!("anix-agent hive apply: daemon returned HTTP {code}: {resp}");
            ExitCode::FAILURE
        }
        Err(err) => {
            eprintln!("anix-agent hive apply: {err}");
            ExitCode::FAILURE
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn run_register(
    id: String,
    endpoint: String,
    capabilities: Vec<String>,
    labels: Vec<String>,
    taints: Vec<String>,
    ttl: u64,
    once: bool,
    socket: Option<PathBuf>,
) -> ExitCode {
    let mut parsed_labels = BTreeMap::new();
    for raw in labels {
        if let Some((k, v)) = raw.split_once('=') {
            let k = k.trim();
            let v = v.trim();
            if !k.is_empty() && !v.is_empty() {
                parsed_labels.insert(k.to_ascii_lowercase(), v.to_owned());
            }
        }
    }
    let caps: Vec<String> = capabilities
        .into_iter()
        .map(|c| c.trim().to_ascii_lowercase())
        .filter(|c| !c.is_empty())
        .collect();
    if caps.is_empty() {
        eprintln!("anix-agent hive register: at least one non-empty `--cap` is required");
        return ExitCode::from(2);
    }

    let card = hive_router::PeerCard {
        id: id.clone(),
        endpoint: hive_router::Endpoint::from(endpoint.clone()),
        capabilities: caps.clone(),
        labels: parsed_labels,
        taints,
        is_relay: false,
        cost_tier: 1,
        max_concurrency: 8,
        timeout_ms: 60_000,
        enabled: true,
    };
    let payload = crate::RegisterPeerPayload {
        card,
        ttl_secs: (ttl > 0).then_some(ttl),
    };
    let body = match serde_json::to_string(&payload) {
        Ok(s) => s,
        Err(err) => {
            eprintln!("anix-agent hive register: failed serializing payload: {err}");
            return ExitCode::FAILURE;
        }
    };

    let wsock = default_host_web_socket(socket.clone());
    // Ensure daemon is live before registering.
    let first_attempt = uds_http_json(&wsock, "POST", "/api/hive/register", Some(&body));
    let reg_res = match first_attempt {
        Ok((200, resp)) => Ok(resp),
        Ok((code, resp)) => Err(format!("daemon returned HTTP {code}: {resp}")),
        Err(_) => match auto_start_daemon_via_cli(socket.as_ref()) {
            Ok(()) => match uds_http_json(&wsock, "POST", "/api/hive/register", Some(&body)) {
                Ok((200, resp)) => Ok(resp),
                Ok((code, resp)) => Err(format!("daemon returned HTTP {code}: {resp}")),
                Err(err) => Err(err),
            },
            Err(err) => Err(format!("daemon offline and auto-start failed: {err}")),
        },
    };
    if let Err(err) = reg_res {
        eprintln!("anix-agent hive register: {err}");
        return ExitCode::FAILURE;
    }

    if once {
        println!(
            "◈ registered `{id}` ({endpoint}) caps=[{}]{}",
            caps.join(", "),
            if ttl > 0 {
                format!(" ttl={ttl}s")
            } else {
                String::new()
            }
        );
        return ExitCode::SUCCESS;
    }

    let renew_secs = if ttl > 0 { (ttl / 3).clamp(2, 30) } else { 15 };
    println!(
        "◈ registered `{id}` ({endpoint}) caps=[{}] (ttl={}s · heartbeat every {renew_secs}s · Ctrl-C to unregister)",
        caps.join(", "),
        ttl
    );
    let shutdown = install_shutdown_handler();
    let mut last_renew = Instant::now();
    while !shutdown.load(std::sync::atomic::Ordering::Relaxed) {
        thread::sleep(Duration::from_millis(200));
        if last_renew.elapsed() >= Duration::from_secs(renew_secs) {
            let _ = uds_http_json(&wsock, "POST", "/api/hive/register", Some(&body));
            last_renew = Instant::now();
        }
    }
    let del_path = format!("/api/hive/register/{id}");
    let _ = uds_http_json(&wsock, "DELETE", &del_path, None);
    println!("\n◈ unregistered `{id}`");
    ExitCode::SUCCESS
}

fn run_policy_show(json: bool, config: Option<PathBuf>) -> ExitCode {
    let cfg_path = config.unwrap_or_else(user_config_path);
    let cfg = if cfg_path.is_file() {
        HiveStackConfig::load(&cfg_path).ok()
    } else {
        None
    };
    let store = cfg
        .as_ref()
        .map(identity_store_for_cfg)
        .unwrap_or_else(hive_auth::IdentityStore::default_store);

    let signed_policy = store.load_policy().ok().flatten();
    let local_rules = cfg.as_ref().map(|c| c.acl.clone()).unwrap_or_default();

    if json {
        let out = serde_json::json!({
            "ok": true,
            "identity_dir": store.dir(),
            "signed_policy": signed_policy,
            "local_acl_rules": local_rules,
        });
        println!("{}", serde_json::to_string_pretty(&out).unwrap_or_default());
        return ExitCode::SUCCESS;
    }

    println!("◈ anix-agent hive policy  ({})", store.dir().display());
    if let Some(pol) = signed_policy {
        println!(
            "  cluster_policy: rev={} · rules={} · updated_at={}",
            pol.payload.rev,
            pol.payload.rules.len(),
            pol.payload.updated_at
        );
        for (i, r) in pol.payload.rules.iter().enumerate() {
            let dst = if r.dst.is_empty() {
                "*".to_owned()
            } else {
                r.dst.join(", ")
            };
            println!(
                "    [{i}] src=[{}] -> dst=[{}] allow=[{}] deny=[{}]",
                r.src.join(", "),
                dst,
                r.allow.join(", "),
                r.deny.join(", ")
            );
        }
    } else {
        println!("  cluster_policy: none (built-in role defaults active)");
    }
    if !local_rules.is_empty() {
        println!("  local hive.toml [[acl]] ({} rule(s)):", local_rules.len());
        for (i, r) in local_rules.iter().enumerate() {
            let dst = if r.dst.is_empty() {
                "*".to_owned()
            } else {
                r.dst.join(", ")
            };
            println!(
                "    [local:{i}] src=[{}] -> dst=[{}] allow=[{}] deny=[{}]",
                r.src.join(", "),
                dst,
                r.allow.join(", "),
                r.deny.join(", ")
            );
        }
    }
    ExitCode::SUCCESS
}

fn run_policy_apply(json: bool, config: Option<PathBuf>, socket: Option<PathBuf>) -> ExitCode {
    let cfg_path = config.unwrap_or_else(user_config_path);
    let cfg = match HiveStackConfig::load(&cfg_path) {
        Ok(c) => c,
        Err(err) => {
            eprintln!(
                "anix-agent hive policy apply: failed loading `{}`: {err}",
                cfg_path.display()
            );
            return ExitCode::FAILURE;
        }
    };
    let store = identity_store_for_cfg(&cfg);
    if !store.has_enrolled_identity() {
        eprintln!(
            "anix-agent hive policy apply: this node is not enrolled in any cluster (`{}`)",
            store.dir().display()
        );
        return ExitCode::FAILURE;
    }
    let (mut auth, id, cert) = match (
        store.load_or_create_node_identity(),
        store.load_node_cert(),
        store.load_verifier(),
    ) {
        (Ok(id), Ok(cert), Ok(ver)) => {
            let id_arc = std::sync::Arc::new(id);
            let ver_arc = std::sync::Arc::new(ver);
            match store.load_admin_authority(std::sync::Arc::clone(&id_arc), &cert, ver_arc) {
                Ok(Some(a)) => (a, id_arc, cert),
                Ok(None) => {
                    eprintln!(
                        "anix-agent hive policy apply: this node (`{}`) is not an active admin in the Cluster Trust Ring; run on any `admin` node",
                        cert.payload.node_id
                    );
                    return ExitCode::FAILURE;
                }
                Err(err) => {
                    eprintln!(
                        "anix-agent hive policy apply: failed loading admin authority: {err}"
                    );
                    return ExitCode::FAILURE;
                }
            }
        }
        (Err(e), _, _) | (_, Err(e), _) | (_, _, Err(e)) => {
            eprintln!("anix-agent hive policy apply: failed loading local PQ identity: {e}");
            return ExitCode::FAILURE;
        }
    };
    let policy = match auth.sign_policy(cfg.acl.clone()) {
        Ok(p) => p,
        Err(err) => {
            eprintln!("anix-agent hive policy apply: failed signing policy: {err}");
            return ExitCode::FAILURE;
        }
    };
    if let Err(err) = store.save_admin_authority(&auth) {
        eprintln!("anix-agent hive policy apply: failed saving policy: {err}");
        return ExitCode::FAILURE;
    }
    // Hot-reload local daemon so it immediately enforces the signed policy.
    let _ = sync_or_start_daemon(&cfg_path, socket.clone());

    // Push SignedPolicy proactively to all online P2P peers over APQT/1.
    let mut pushed = Vec::new();
    let mut failed = Vec::new();
    if let Ok(info) = fetch_live_daemon_info(socket) {
        let pq_cfg = hive_auth::PqServerConfig::new(
            id,
            std::sync::Arc::new(cert),
            std::sync::Arc::clone(auth.verifier()),
        );
        for peer in &info.topology.peers {
            if peer.endpoint.starts_with("anixh://") {
                match mesh_http::push_policy_to_peer(&peer.endpoint, &pq_cfg, None, &policy) {
                    Ok(()) => pushed.push(peer.id.clone()),
                    Err(err) => failed.push(format!("{}: {err}", peer.id)),
                }
            }
        }
    }

    if json {
        let out = serde_json::json!({
            "ok": true,
            "policy_rev": policy.payload.rev,
            "rules_count": policy.payload.rules.len(),
            "pushed_peers": pushed,
            "failed_peers": failed,
        });
        println!("{}", serde_json::to_string_pretty(&out).unwrap_or_default());
    } else {
        println!(
            "◈ signed & applied cluster ACL policy rev={} ({} rule(s))",
            policy.payload.rev,
            policy.payload.rules.len()
        );
        println!(
            "  pushed: {} online peer(s) updated immediately [{}] (offline peers sync automatically on APQT/1 handshake)",
            pushed.len(),
            pushed.join(", ")
        );
        for f in &failed {
            eprintln!("  warn:   {f}");
        }
    }
    ExitCode::SUCCESS
}

#[allow(clippy::too_many_arguments)]
fn run_exec(
    target: String,
    cwd: Option<String>,
    timeout: u64,
    shell: Option<String>,
    idempotency_key: Option<String>,
    json: bool,
    socket: Option<PathBuf>,
    cmd: Vec<String>,
) -> ExitCode {
    let info = match fetch_live_daemon_info(socket) {
        Ok(i) => i,
        Err(err) => {
            eprintln!("anix-agent hive exec: {err}");
            return ExitCode::FAILURE;
        }
    };
    let peer_id = target
        .trim()
        .strip_prefix("peer://")
        .or_else(|| target.trim().strip_prefix("cap://exec."))
        .unwrap_or(target.trim())
        .to_ascii_lowercase();
    let cap_uri = format!("cap://exec.{peer_id}");
    // If the user passed a single command string (e.g. `hive exec node -- "cargo test && ls"`),
    // forward it verbatim to the remote shell; if multiple argv tokens were passed
    // (e.g. `hive exec node -- wc -c 'a b.txt'`), POSIX-quote each token containing whitespace or
    // shell metacharacters so remote `sh -c` preserves exact argument boundaries.
    let command_str = if cmd.len() == 1 {
        cmd[0].clone()
    } else {
        cmd.iter()
            .map(|arg| workbench_proto::shell_quote(arg))
            .collect::<Vec<_>>()
            .join(" ")
    };
    let req_json = serde_json::json!({
        "cmd": command_str,
        "cwd": cwd,
        "timeout_sec": timeout,
        "shell": shell,
    })
    .to_string();

    let wait_timeout = timeout.saturating_add(15);
    match send_via_gateway_with_options(
        &info.gateway_inbox,
        &cap_uri,
        &req_json,
        true,
        wait_timeout,
        GatewaySendOptions {
            from: Some(&info.topology.node_id),
            idempotency_key: idempotency_key.as_deref(),
            ..Default::default()
        },
    ) {
        Ok((code, body)) => {
            if json {
                if let Ok(parsed) = serde_json::from_str::<serde_json::Value>(&body) {
                    println!("{}", serde_json::to_string_pretty(&parsed).unwrap_or(body));
                } else {
                    let out = serde_json::json!({
                        "ok": code == 0,
                        "exit_code": code,
                        "output": body,
                    });
                    println!("{}", serde_json::to_string_pretty(&out).unwrap_or_default());
                }
            } else if let Ok(parsed) = serde_json::from_str::<serde_json::Value>(&body) {
                if let Some(stdout) = parsed.get("stdout").and_then(|v| v.as_str())
                    && !stdout.is_empty()
                {
                    print!("{stdout}");
                    if !stdout.ends_with('\n') {
                        println!();
                    }
                }
                if let Some(stderr) = parsed.get("stderr").and_then(|v| v.as_str())
                    && !stderr.is_empty()
                {
                    eprint!("{stderr}");
                    if !stderr.ends_with('\n') {
                        eprintln!();
                    }
                }
                if parsed.get("timed_out").and_then(|v| v.as_bool()) == Some(true) {
                    eprintln!(
                        "anix-agent hive exec: command timed out after {timeout}s on `{peer_id}`"
                    );
                }
            } else if code == 0 {
                println!("{body}");
            } else {
                eprintln!("{body}");
            }
            if code == 0 {
                ExitCode::SUCCESS
            } else {
                let bounded = u8::try_from(code).unwrap_or(1).max(1);
                ExitCode::from(bounded)
            }
        }
        Err(GatewaySendError::Timeout { timeout_sec }) => {
            if json {
                println!(
                    "{}",
                    serde_json::json!({
                        "ok": false,
                        "outcome": "unknown",
                        "exit_code": 124,
                        "timed_out": true,
                        "error": format!("timed out after {timeout_sec}s waiting for reply"),
                    })
                );
            } else {
                eprintln!(
                    "anix-agent hive exec: timed out after {timeout_sec}s waiting for `{peer_id}` (sent cancel)"
                );
            }
            ExitCode::from(124)
        }
        Err(err) => {
            if json {
                println!(
                    "{}",
                    serde_json::json!({"ok": false, "error": err.to_string()})
                );
            } else {
                eprintln!("anix-agent hive exec: {err}");
            }
            ExitCode::FAILURE
        }
    }
}

/// Merged safety metadata for an edge device tool action (handles both top-level ESP32 fields
/// and nested Android `safety` struct).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct EffectiveActionSafety {
    side_effect: bool,
    requires_presence: bool,
    approval: Option<String>,
    background_allowed: Option<bool>,
    sensitivity: Option<String>,
}

fn effective_action_safety(action: &NodeCapabilityAction) -> EffectiveActionSafety {
    let nested = action.safety.as_ref();
    let side_effect = action
        .side_effect
        .or_else(|| nested.and_then(|s| s.side_effect))
        .unwrap_or(false);
    let requires_presence = action
        .requires_presence
        .or_else(|| nested.and_then(|s| s.requires_presence))
        .unwrap_or(false);
    let approval = action
        .approval
        .clone()
        .or_else(|| nested.and_then(|s| s.approval.clone()))
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty());
    let background_allowed = action
        .background_allowed
        .or_else(|| nested.and_then(|s| s.background_allowed));
    let sensitivity = action
        .sensitivity
        .clone()
        .or_else(|| nested.and_then(|s| s.sensitivity.clone()))
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty());
    EffectiveActionSafety {
        side_effect,
        requires_presence,
        approval,
        background_allowed,
        sensitivity,
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum DeviceSafetyVerdict {
    Allow,
    DenyBackground(String),
    RequireApproval(String),
}

fn evaluate_device_action_safety(
    tool: &str,
    safety: &EffectiveActionSafety,
    is_background: bool,
    approved: bool,
    has_tty: bool,
) -> DeviceSafetyVerdict {
    if is_background && safety.background_allowed == Some(false) {
        return DeviceSafetyVerdict::DenyBackground(format!(
            "device tool `{tool}` forbids unattended/background execution (`background_allowed=false`)"
        ));
    }
    let needs_approval = safety.requires_presence
        || safety
            .approval
            .as_deref()
            .is_some_and(|a| !a.eq_ignore_ascii_case("none") && !a.eq_ignore_ascii_case("auto"));
    if needs_approval && !approved && (is_background || !has_tty) {
        let reason = if safety.requires_presence {
            format!(
                "device tool `{tool}` requires physical presence / explicit human confirmation (run `wf ask` first, then pass `--approved`)"
            )
        } else {
            format!(
                "device tool `{tool}` requires human approval (`approval={}`); run `wf ask` first, then pass `--approved`",
                safety.approval.as_deref().unwrap_or("ask")
            )
        };
        return DeviceSafetyVerdict::RequireApproval(reason);
    }
    DeviceSafetyVerdict::Allow
}

fn classify_call_exit_outcome(code: i32) -> &'static str {
    match code {
        0 => "ok",
        2 | 77 => "permanent_error",
        75 => "approval_required",
        124 => "unknown",
        _ => "error",
    }
}

fn normalize_device_peer_id(target: &str) -> String {
    let trimmed = target.trim();
    trimmed
        .strip_prefix("peer://")
        .or_else(|| trimmed.strip_prefix("cap://describe."))
        .or_else(|| trimmed.strip_prefix("cap://tool."))
        .unwrap_or(trimmed)
        .to_ascii_lowercase()
}

fn run_describe(target: String, timeout: u64, json: bool, socket: Option<PathBuf>) -> ExitCode {
    let info = match fetch_live_daemon_info(socket) {
        Ok(i) => i,
        Err(err) => {
            eprintln!("anix-agent hive describe: {err}");
            return ExitCode::FAILURE;
        }
    };
    let peer_id = normalize_device_peer_id(&target);
    let cap_uri = format!("cap://describe.{peer_id}");
    let effective_timeout = timeout.clamp(1, 60);
    match send_via_gateway_with_options(
        &info.gateway_inbox,
        &cap_uri,
        "",
        true,
        effective_timeout,
        GatewaySendOptions {
            from: Some(&info.topology.node_id),
            ..Default::default()
        },
    ) {
        Ok((0, body)) => match serde_json::from_str::<NodeDescribeSchema>(body.trim()) {
            Ok(schema) => {
                if json {
                    println!("{}", serde_json::to_string_pretty(&schema).unwrap_or(body));
                } else {
                    let nid = if schema.node_id.is_empty() {
                        peer_id.as_str()
                    } else {
                        schema.node_id.as_str()
                    };
                    println!(
                        "◈ device `{nid}` (kind={} · runtime={} · {}/{})",
                        schema.kind,
                        if schema.runtime.is_empty() {
                            "-"
                        } else {
                            schema.runtime.as_str()
                        },
                        if schema.os.is_empty() {
                            "-"
                        } else {
                            schema.os.as_str()
                        },
                        if schema.arch.is_empty() {
                            "-"
                        } else {
                            schema.arch.as_str()
                        }
                    );
                    if !schema.capabilities.is_empty() {
                        println!("  capabilities: {}", schema.capabilities.join(", "));
                    }
                    if schema.actions.is_empty() {
                        println!("  actions: (none)");
                    } else {
                        println!("  actions ({}):", schema.actions.len());
                        for action in &schema.actions {
                            let s = effective_action_safety(action);
                            let mut tags = Vec::new();
                            if s.side_effect {
                                tags.push("side_effect".to_owned());
                            }
                            if s.requires_presence {
                                tags.push("requires_presence".to_owned());
                            }
                            if let Some(ref ap) = s.approval {
                                tags.push(format!("approval={ap}"));
                            }
                            if s.background_allowed == Some(false) {
                                tags.push("background=no".to_owned());
                            }
                            if let Some(ref sens) = s.sensitivity {
                                tags.push(format!("sensitivity={sens}"));
                            }
                            let tag_str = if tags.is_empty() {
                                String::new()
                            } else {
                                format!(" [{}]", tags.join(", "))
                            };
                            let desc = action.description.trim();
                            if desc.is_empty() {
                                println!("    - {}{}", action.name, tag_str);
                            } else {
                                println!("    - {}{} — {}", action.name, tag_str, desc);
                            }
                        }
                    }
                }
                ExitCode::SUCCESS
            }
            Err(err) => {
                if json {
                    println!(
                        "{}",
                        serde_json::json!({
                            "ok": false,
                            "error": format!("invalid describe JSON: {err}"),
                            "raw": body,
                        })
                    );
                } else {
                    eprintln!("anix-agent hive describe: invalid describe JSON: {err}");
                    println!("{body}");
                }
                ExitCode::FAILURE
            }
        },
        Ok((code, body)) => {
            if json {
                println!(
                    "{}",
                    serde_json::json!({
                        "ok": false,
                        "outcome": classify_call_exit_outcome(code),
                        "exit_code": code,
                        "error": body.trim(),
                    })
                );
            } else {
                eprintln!(
                    "anix-agent hive describe: `{peer_id}` failed (exit={code}): {}",
                    body.trim()
                );
            }
            ExitCode::from(u8::try_from(code).unwrap_or(1).max(1))
        }
        Err(GatewaySendError::Timeout { timeout_sec }) => {
            if json {
                println!(
                    "{}",
                    serde_json::json!({
                        "ok": false,
                        "outcome": "unknown",
                        "exit_code": 124,
                        "error": format!("timed out after {timeout_sec}s"),
                    })
                );
            } else {
                eprintln!(
                    "anix-agent hive describe: timed out after {timeout_sec}s waiting for `{peer_id}`"
                );
            }
            ExitCode::from(124)
        }
        Err(err) => {
            if json {
                println!(
                    "{}",
                    serde_json::json!({"ok": false, "error": err.to_string()})
                );
            } else {
                eprintln!("anix-agent hive describe: {err}");
            }
            ExitCode::FAILURE
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn run_call(
    target: String,
    tool: String,
    args_raw: String,
    timeout: u64,
    idempotency_key: Option<String>,
    skip_describe: bool,
    approved: bool,
    background_flag: bool,
    json: bool,
    socket: Option<PathBuf>,
) -> ExitCode {
    let tool_name = tool.trim().to_owned();
    if tool_name.is_empty() {
        eprintln!("anix-agent hive call: tool name must not be empty");
        return ExitCode::from(2);
    }
    let parsed_args: serde_json::Value =
        match serde_json::from_str::<serde_json::Value>(args_raw.trim()) {
            Ok(v) if !v.is_null() => v,
            Ok(_) => serde_json::json!({}),
            Err(err) => {
                if json {
                    println!(
                        "{}",
                        serde_json::json!({
                            "ok": false,
                            "outcome": "permanent_error",
                            "exit_code": 2,
                            "error": format!("invalid --args JSON: {err}"),
                        })
                    );
                } else {
                    eprintln!("anix-agent hive call: invalid --args JSON: {err}");
                }
                return ExitCode::from(2);
            }
        };

    let info = match fetch_live_daemon_info(socket) {
        Ok(i) => i,
        Err(err) => {
            if json {
                println!("{}", serde_json::json!({"ok": false, "error": err}));
            } else {
                eprintln!("anix-agent hive call: {err}");
            }
            return ExitCode::FAILURE;
        }
    };
    let peer_id = normalize_device_peer_id(&target);
    let is_background = background_flag
        || std::env::var("ANIX_WF_TRIGGER_KIND")
            .ok()
            .is_some_and(|k| !k.trim().is_empty() && !k.eq_ignore_ascii_case("manual"));
    let has_tty = io::stdin().is_terminal();

    // Pre-flight safety inspection using `cap://describe.<peer_id>` when advertised by the peer.
    let mut safety = EffectiveActionSafety::default();
    let describe_cap = format!("describe.{peer_id}");
    let advertises_describe = info.topology.peers.iter().any(|p| {
        p.id.eq_ignore_ascii_case(&peer_id)
            && p.capabilities
                .iter()
                .any(|c| c.eq_ignore_ascii_case(&describe_cap))
    });
    if !skip_describe && advertises_describe {
        let desc_uri = format!("cap://describe.{peer_id}");
        if let Ok((0, body)) = send_via_gateway_with_options(
            &info.gateway_inbox,
            &desc_uri,
            "",
            true,
            5,
            GatewaySendOptions {
                from: Some(&info.topology.node_id),
                ..Default::default()
            },
        ) && let Ok(schema) = serde_json::from_str::<NodeDescribeSchema>(body.trim())
            && let Some(action) = schema
                .actions
                .iter()
                .find(|a| a.name.eq_ignore_ascii_case(&tool_name))
        {
            safety = effective_action_safety(action);
        }
    }

    match evaluate_device_action_safety(&tool_name, &safety, is_background, approved, has_tty) {
        DeviceSafetyVerdict::Allow => {}
        DeviceSafetyVerdict::DenyBackground(reason) => {
            if json {
                println!(
                    "{}",
                    serde_json::json!({
                        "ok": false,
                        "outcome": "permanent_error",
                        "exit_code": 77,
                        "side_effect": safety.side_effect,
                        "error": reason,
                    })
                );
            } else {
                eprintln!("anix-agent hive call: {reason}");
            }
            return ExitCode::from(77);
        }
        DeviceSafetyVerdict::RequireApproval(reason) => {
            if json {
                println!(
                    "{}",
                    serde_json::json!({
                        "ok": false,
                        "outcome": "approval_required",
                        "exit_code": 75,
                        "side_effect": safety.side_effect,
                        "error": reason,
                    })
                );
            } else {
                eprintln!("anix-agent hive call: {reason}");
            }
            return ExitCode::from(75);
        }
    }

    let payload = match serde_json::to_string(&ToolInvokeRequest {
        tool: tool_name.clone(),
        args: parsed_args,
        timeout_sec: None,
    }) {
        Ok(s) => s,
        Err(err) => {
            eprintln!("anix-agent hive call: failed encoding tool payload: {err}");
            return ExitCode::from(2);
        }
    };
    let cap_uri = format!("cap://tool.{peer_id}");
    let effective_timeout = timeout.clamp(1, 180);
    let started = Instant::now();
    match send_via_gateway_with_options(
        &info.gateway_inbox,
        &cap_uri,
        &payload,
        true,
        effective_timeout,
        GatewaySendOptions {
            from: Some(&info.topology.node_id),
            idempotency_key: idempotency_key.as_deref(),
            ..Default::default()
        },
    ) {
        Ok((code, reply)) => {
            let latency_ms = started.elapsed().as_millis() as u64;
            let outcome = classify_call_exit_outcome(code);
            let parsed = serde_json::from_str::<serde_json::Value>(reply.trim()).ok();
            if json {
                let out = serde_json::json!({
                    "ok": code == 0,
                    "outcome": outcome,
                    "node_id": peer_id,
                    "tool": tool_name,
                    "exit_code": code,
                    "latency_ms": latency_ms,
                    "side_effect": safety.side_effect,
                    "result": parsed,
                    "raw": reply,
                });
                println!("{}", serde_json::to_string_pretty(&out).unwrap_or_default());
            } else if code == 0 {
                if let Some(ref val) = parsed {
                    println!("{}", serde_json::to_string_pretty(val).unwrap_or(reply));
                } else if !reply.is_empty() {
                    print!("{reply}");
                    if !reply.ends_with('\n') {
                        println!();
                    }
                }
            } else {
                eprintln!(
                    "anix-agent hive call: `{peer_id}.{tool_name}` failed (outcome={outcome}, exit={code}): {}",
                    reply.trim()
                );
            }
            if code == 0 {
                ExitCode::SUCCESS
            } else {
                ExitCode::from(u8::try_from(code).unwrap_or(1).max(1))
            }
        }
        Err(GatewaySendError::Timeout { timeout_sec }) => {
            let latency_ms = started.elapsed().as_millis() as u64;
            let side_effect_warn = if safety.side_effect {
                " (side_effect=true: remote device may have executed action — DO NOT auto-retry)"
            } else {
                ""
            };
            if json {
                let out = serde_json::json!({
                    "ok": false,
                    "outcome": "unknown",
                    "node_id": peer_id,
                    "tool": tool_name,
                    "exit_code": 124,
                    "latency_ms": latency_ms,
                    "side_effect": safety.side_effect,
                    "error": format!("timed out after {timeout_sec}s waiting for `{peer_id}.{tool_name}`{side_effect_warn}"),
                });
                println!("{}", serde_json::to_string_pretty(&out).unwrap_or_default());
            } else {
                eprintln!(
                    "anix-agent hive call: outcome=unknown — timed out after {timeout_sec}s waiting for `{peer_id}.{tool_name}`{side_effect_warn}"
                );
            }
            ExitCode::from(124)
        }
        Err(err) => {
            if json {
                println!(
                    "{}",
                    serde_json::json!({
                        "ok": false,
                        "outcome": "error",
                        "node_id": peer_id,
                        "tool": tool_name,
                        "side_effect": safety.side_effect,
                        "error": err.to_string(),
                    })
                );
            } else {
                eprintln!("anix-agent hive call: {err}");
            }
            ExitCode::FAILURE
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn run_notify(
    target: String,
    title: Option<String>,
    severity: String,
    timeout: u64,
    idempotency_key: Option<String>,
    json: bool,
    socket: Option<PathBuf>,
    message: Vec<String>,
) -> ExitCode {
    let info = match fetch_live_daemon_info(socket) {
        Ok(i) => i,
        Err(err) => {
            eprintln!("anix-agent hive notify: {err}");
            return ExitCode::FAILURE;
        }
    };
    let peer_id = target
        .trim()
        .strip_prefix("peer://")
        .or_else(|| target.trim().strip_prefix("cap://notify."))
        .unwrap_or(target.trim())
        .to_ascii_lowercase();
    let cap_uri = format!("cap://notify.{peer_id}");
    let body_text = message.join(" ");
    let title_text = title.unwrap_or_else(|| {
        body_text
            .lines()
            .next()
            .unwrap_or("Notification")
            .chars()
            .take(80)
            .collect()
    });
    let payload = serde_json::json!({
        "title": title_text,
        "body": body_text,
        "severity": severity,
    })
    .to_string();

    match send_via_gateway_with_options(
        &info.gateway_inbox,
        &cap_uri,
        &payload,
        true,
        timeout.max(1),
        GatewaySendOptions {
            from: Some(&info.topology.node_id),
            idempotency_key: idempotency_key.as_deref(),
            ..Default::default()
        },
    ) {
        Ok((0, resp)) => {
            if json {
                println!("{resp}");
            } else if let Ok(v) = serde_json::from_str::<serde_json::Value>(&resp) {
                let id = v.get("id").and_then(|s| s.as_str()).unwrap_or("ok");
                let trust = v.get("trust").and_then(|s| s.as_str()).unwrap_or("report");
                println!(
                    "◈ notification delivered to `{peer_id}` (id={id} · trust={trust} · queued for human review)"
                );
            } else {
                println!("◈ notification delivered to `{peer_id}`: {}", resp.trim());
            }
            ExitCode::SUCCESS
        }
        Ok((code, resp)) => {
            if json {
                println!(
                    "{}",
                    serde_json::json!({"ok": false, "exit_code": code, "error": resp.trim()})
                );
            } else {
                eprintln!(
                    "anix-agent hive notify: rejected by `{peer_id}` (exit={code}): {}",
                    resp.trim()
                );
            }
            ExitCode::FAILURE
        }
        Err(err) => {
            let err_str = err.to_string();
            if json {
                println!("{}", serde_json::json!({"ok": false, "error": err_str}));
            } else {
                eprintln!("anix-agent hive notify: {err_str}");
            }
            if matches!(err, GatewaySendError::Timeout { .. }) {
                ExitCode::from(124)
            } else {
                ExitCode::FAILURE
            }
        }
    }
}

fn run_inbox(
    unread: bool,
    ack: Option<String>,
    delete: Option<String>,
    json: bool,
    socket: Option<PathBuf>,
) -> ExitCode {
    let wsock = default_host_web_socket(socket);
    if let Some(target_id) = ack {
        let path = format!("/api/hive/notifications/{target_id}/ack");
        match uds_http_json(&wsock, "POST", &path, Some("{}")) {
            Ok((200, resp)) => {
                if json {
                    println!("{resp}");
                } else {
                    println!("◈ acknowledged notification `{target_id}`");
                }
                return ExitCode::SUCCESS;
            }
            Ok((code, resp)) => {
                eprintln!("anix-agent hive inbox: HTTP {code}: {resp}");
                return ExitCode::FAILURE;
            }
            Err(err) => {
                eprintln!("anix-agent hive inbox: {err}");
                return ExitCode::FAILURE;
            }
        }
    }
    if let Some(target_id) = delete {
        let path = format!("/api/hive/notifications/{target_id}");
        match uds_http_json(&wsock, "DELETE", &path, None) {
            Ok((200, resp)) => {
                if json {
                    println!("{resp}");
                } else {
                    println!("◈ deleted notification `{target_id}`");
                }
                return ExitCode::SUCCESS;
            }
            Ok((code, resp)) => {
                eprintln!("anix-agent hive inbox: HTTP {code}: {resp}");
                return ExitCode::FAILURE;
            }
            Err(err) => {
                eprintln!("anix-agent hive inbox: {err}");
                return ExitCode::FAILURE;
            }
        }
    }

    let path = if unread {
        "/api/hive/notifications?unread=true"
    } else {
        "/api/hive/notifications"
    };
    match uds_http_json(&wsock, "GET", path, None) {
        Ok((200, resp)) => {
            if json {
                println!("{resp}");
                return ExitCode::SUCCESS;
            }
            let parsed: serde_json::Value =
                serde_json::from_str(&resp).unwrap_or_else(|_| serde_json::json!({}));
            let list = parsed
                .get("notifications")
                .and_then(|v| v.as_array())
                .cloned()
                .unwrap_or_default();
            if list.is_empty() {
                println!("◈ hive inbox: empty (no notifications)");
                return ExitCode::SUCCESS;
            }
            println!("◈ hive inbox ({} notification(s)):", list.len());
            for item in &list {
                let id = item.get("id").and_then(|v| v.as_str()).unwrap_or("-");
                let from = item
                    .get("from_node")
                    .and_then(|v| v.as_str())
                    .unwrap_or("?");
                let trust = item.get("trust").and_then(|v| v.as_str()).unwrap_or("?");
                let sev = item
                    .get("severity")
                    .and_then(|v| v.as_str())
                    .unwrap_or("info");
                let title = item.get("title").and_then(|v| v.as_str()).unwrap_or("");
                let body = item.get("body").and_then(|v| v.as_str()).unwrap_or("");
                let read = item.get("read").and_then(|v| v.as_bool()).unwrap_or(false);
                let mark = if read { "read" } else { "UNREAD" };
                println!("  [{mark} · {sev} · {trust}] {id}  from={from}  — {title}");
                if !body.is_empty() && body != title {
                    for line in body.lines().take(6) {
                        println!("      {line}");
                    }
                }
            }
            println!("  tip: mark read with `anix-agent hive inbox --ack <id|all>`");
            ExitCode::SUCCESS
        }
        Ok((code, resp)) => {
            eprintln!("anix-agent hive inbox: HTTP {code}: {resp}");
            ExitCode::FAILURE
        }
        Err(err) => {
            eprintln!("anix-agent hive inbox: {err}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hive_wire::device::ToolSafetyMeta;

    #[test]
    fn device_safety_merges_nested_android_safety_and_enforces_background_and_approval() {
        let action = NodeCapabilityAction {
            name: "unlock_door".into(),
            kind: "action".into(),
            description: "Unlock front door relay".into(),
            parameters: serde_json::json!({}),
            ui: None,
            sensitivity: None,
            side_effect: None,
            requires_presence: None,
            auto_query: None,
            background_allowed: None,
            approval: None,
            backend: None,
            safety: Some(ToolSafetyMeta {
                sensitivity: Some("high".into()),
                side_effect: Some(true),
                requires_presence: Some(true),
                auto_query: Some(false),
                background_allowed: Some(false),
                approval: Some("ask".into()),
                backend: Some("android".into()),
            }),
        };
        let eff = effective_action_safety(&action);
        assert!(eff.side_effect);
        assert!(eff.requires_presence);
        assert_eq!(eff.background_allowed, Some(false));
        assert_eq!(eff.approval.as_deref(), Some("ask"));

        assert!(matches!(
            evaluate_device_action_safety("unlock_door", &eff, true, true, false),
            DeviceSafetyVerdict::DenyBackground(_)
        ));
        assert!(matches!(
            evaluate_device_action_safety("unlock_door", &eff, false, false, false),
            DeviceSafetyVerdict::RequireApproval(_)
        ));
        assert_eq!(
            evaluate_device_action_safety("unlock_door", &eff, false, true, false),
            DeviceSafetyVerdict::Allow
        );
    }

    #[test]
    fn classify_call_exit_outcome_handles_tristate_codes() {
        assert_eq!(classify_call_exit_outcome(0), "ok");
        assert_eq!(classify_call_exit_outcome(2), "permanent_error");
        assert_eq!(classify_call_exit_outcome(77), "permanent_error");
        assert_eq!(classify_call_exit_outcome(75), "approval_required");
        assert_eq!(classify_call_exit_outcome(124), "unknown");
        assert_eq!(classify_call_exit_outcome(1), "error");
    }

    #[test]
    fn send_via_gateway_with_options_emits_cancel_on_timeout_and_passes_idem_key() {
        let tmp =
            std::env::temp_dir().join(format!("anix-hive-cli-to-{}", Uuid::new_v4().simple()));
        maildir::ensure_maildir(&tmp).unwrap();
        let err = send_via_gateway_with_options(
            &tmp,
            "cap://tool.esp32-s3",
            r#"{"tool":"rgb_led","args":{}}"#,
            true,
            1,
            GatewaySendOptions {
                from: Some("mac"),
                wakeup: None,
                idempotency_key: Some("wf-k-1"),
                trace_id: Some("wf-run-9"),
            },
        )
        .expect_err("no gateway running must time out");
        assert!(matches!(err, GatewaySendError::Timeout { timeout_sec: 1 }));

        let envs = maildir::claim_new(&tmp).unwrap();
        assert_eq!(
            envs.len(),
            2,
            "must deliver original request + cancel envelope"
        );
        let orig = envs
            .iter()
            .find(|c| MessageKind::from_headers(&c.envelope.headers) != MessageKind::Cancel)
            .expect("original envelope");
        let cancel = envs
            .iter()
            .find(|c| MessageKind::from_headers(&c.envelope.headers) == MessageKind::Cancel)
            .expect("cancel envelope");
        assert_eq!(
            orig.envelope
                .headers
                .extra
                .get("idempotency-key")
                .map(String::as_str),
            Some("wf-k-1")
        );
        assert_eq!(
            orig.envelope
                .headers
                .extra
                .get("trace-id")
                .map(String::as_str),
            Some("wf-run-9")
        );
        assert_eq!(
            cancel.envelope.headers.extra.get(KEY_CANCEL_TARGET),
            orig.envelope.headers.message_id.as_ref()
        );
        let _ = fs::remove_dir_all(&tmp);
    }
}
