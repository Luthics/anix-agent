//! CLI parsing for the unified `anix-agent` platform (TUI + WebUI + Hive Mesh + ACP Bridge).

use std::path::PathBuf;

use anix_acp::cli::AcpCommand;
use anix_hive::cli::HiveCommand;
use anix_web::{
    BotCliArgs, DaemonCliArgs, PluginCliArgs, SessionCliArgs, StoreCliArgs, TriggerCliArgs,
    WebCliArgs,
};
use anix_workflow::cli::WfCliArgs;
use clap::{Parser, Subcommand};
pub use workbench_proto::ApprovalPolicy;

#[derive(Debug, Parser)]
#[command(
    name = "anix-agent",
    version = workbench_proto::APP_VERSION,
    about = "Unified POSIX-native Agent Workbench & Mesh platform (TUI + WebUI + Hive + ACP) for Anix",
    args_conflicts_with_subcommands = true
)]
pub struct Cli {
    /// Path to a `*.agent` script or named agent under `~/.config/anix/agents/`.
    pub agent: Option<String>,

    /// Resume the most recent session for this working directory (or a specific session ID).
    #[arg(short = 'r', long = "resume", num_args = 0..=1, default_missing_value = "latest")]
    pub resume: Option<String>,

    /// Attach to a running `anix-agent` host (no `PATH` means `<state dir>/anix-agent/host.sock`).
    ///
    /// The host owns every worker; this TUI mirrors the identical live stream, so a WebUI,
    /// another TUI, or a phone can drive the same session concurrently.
    #[arg(
        short = 'a',
        long = "attach",
        num_args = 0..=1,
        default_missing_value = "",
        value_name = "PATH"
    )]
    pub attach: Option<PathBuf>,

    /// Explicit `config.toml` forwarded to `anix --config`.
    #[arg(long = "config", value_name = "FILE")]
    pub config: Option<PathBuf>,

    /// Override LLM provider name (combined into `anix --model <provider>/<model>`).
    #[arg(long = "provider")]
    pub provider: Option<String>,

    /// Override LLM model (`<provider>/<model>`, `[routes]` alias, or bare model ID) forwarded to `anix`.
    #[arg(long = "model")]
    pub model: Option<String>,

    /// Optional `--max-turns <N>` override forwarded to native `anix` workers (defaults to `~/.config/anix/config.toml`).
    #[arg(long = "max-turns", value_name = "N")]
    pub max_turns: Option<u32>,

    /// Underlying shell binary wrapped by `approve-wrap` (default: `msh`; pass `none` for pure-text).
    #[arg(long = "shell")]
    pub shell: Option<String>,

    /// Initial approval policy (`ask`, `auto`, or `plan`). Defaults to `~/.config/anix-agent/config.json`.
    #[arg(long = "mode", value_enum)]
    pub mode: Option<ApprovalPolicy>,

    /// Explicit path to the Layer 1 `anix` executable (defaults to `$ANIX_BIN` / `$PATH` / `~/.local/bin/anix`).
    #[arg(long = "anix-bin", value_name = "PATH")]
    pub anix_bin: Option<PathBuf>,

    /// Drive an ACP coding agent via built-in `anix-agent acp bridge` (e.g. `agy`, `claude`, `codex`, `dsh`, or `.toml` path).
    #[arg(long = "acp", value_name = "PROFILE")]
    pub acp: Option<String>,

    /// Explicit path to an external ACP bridge executable (defaults to this `anix-agent` binary).
    #[arg(long = "acp-bin", value_name = "PATH")]
    pub acp_bin: Option<PathBuf>,

    /// Initial prompt to send automatically once the session boots.
    #[arg(short = 'p', long = "prompt")]
    pub prompt: Option<String>,

    /// Enable Linux Landlock sandbox forwarded to `anix --sandbox`.
    #[arg(
        long = "sandbox",
        num_args = 0..=1,
        require_equals = true,
        default_missing_value = "best-effort"
    )]
    pub sandbox: Option<String>,

    #[command(subcommand)]
    pub command: Option<SubCommand>,
}

#[derive(Debug, Subcommand)]
pub enum SubCommand {
    /// Start a headless host daemon: it owns every worker and serves the attach socket (no UI).
    #[command(name = "daemon")]
    Daemon(Box<DaemonCliArgs>),

    /// Start or manage the unified WebUI workbench server (attaches to `anix-agent daemon`).
    #[command(name = "web")]
    Web(Box<WebCliArgs>),

    /// Inspect or message local or remote workbench sessions (`list`, `read`, `send`).
    #[command(name = "session")]
    Session(Box<SessionCliArgs>),

    /// Hive Agent Mesh (status, join, exec, describe, call, notify, inbox, ping, auth, deploy, debug).
    #[command(name = "hive")]
    Hive {
        #[command(subcommand)]
        command: Box<HiveCommand>,
    },

    /// POSIX-native best-effort durable workflows (`ls`, `run`, `resume`, `status`, `logs`, `answer`, `cancel`, `gc`, `step`, `ask`, `stop`).
    #[command(name = "wf")]
    Wf(Box<WfCliArgs>),

    /// Heterogeneous local ACP agents (`list`, `run`, `probe`).
    #[command(name = "acp")]
    Acp {
        #[command(subcommand)]
        command: Box<AcpCommand>,
    },

    /// Peer-equal synced key-value store (`namespaces`, `list`, `get`, `put`, `delete`, `policy`, `sync`).
    #[command(name = "store")]
    Store(Box<StoreCliArgs>),

    /// POSIX directory plugins (`ls`, `install`, `remove`, `run`).
    #[command(name = "plugin")]
    Plugin(Box<PluginCliArgs>),

    /// First-class Always-On bots (`ls`, `create`, `info`, `card`, `rm`, `wake`, `schedule`, `timers`, `notify`).
    #[command(name = "bot")]
    Bot(Box<BotCliArgs>),

    /// Centralized event triggers routing Cron, Once, Webhook, Store, and Hive events to Workflows or Bots.
    #[command(name = "trigger")]
    Trigger(Box<TriggerCliArgs>),

    /// Update `anix-agent` (and the underlying `anix` runtime) from GitHub Releases.
    #[command(name = "update")]
    Update {
        /// Check for available updates without downloading or installing anything.
        #[arg(long = "check")]
        check: bool,
        /// Pin a specific `anix-agent` release tag (e.g. `v0.0.5`). Defaults to latest release.
        #[arg(long = "version", value_name = "TAG")]
        version: Option<String>,
        /// Pin a specific `anix` kernel release tag (e.g. `v0.0.14`). Defaults to latest release.
        #[arg(long = "anix-version", value_name = "TAG")]
        anix_version: Option<String>,
        /// Only update `anix-agent` (skip updating the `anix` kernel/tools).
        #[arg(long = "agent-only", conflicts_with = "anix_only")]
        agent_only: bool,
        /// Only update the `anix` kernel/tools (skip updating `anix-agent`).
        #[arg(long = "anix-only", conflicts_with = "agent_only")]
        anix_only: bool,
        /// Install prefix (defaults to parent of current `anix-agent` binary, or `~/.local`).
        #[arg(long = "prefix", value_name = "DIR")]
        prefix: Option<PathBuf>,
        /// Reinstall even if the installed version already matches the target release.
        #[arg(long = "force")]
        force: bool,
    },

    /// Internal shell approval wrapper invoked by `anix` via `--shell "anix-agent approve-wrap --ipc <SOCK> -- <SHELL>"`.
    #[command(name = "approve-wrap", hide = true)]
    ApproveWrap {
        /// Path to the parent `anix-agent` Unix domain socket.
        #[arg(long = "ipc", value_name = "SOCK")]
        ipc: PathBuf,
        /// Worker identifier shown in approval prompts.
        #[arg(long = "worker-id", default_value = "main")]
        worker_id: String,
        /// Wrapped shell command (`-- <SHELL_BIN> [SHELL_ARGS...] -c <CMD>`).
        #[arg(last = true, required = true)]
        wrapped: Vec<String>,
    },
}
