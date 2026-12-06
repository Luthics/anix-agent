//! CLI parsing for `anix-tui` interactive workbench and internal `approve-wrap` subcommand.

use std::path::PathBuf;

use clap::{Parser, Subcommand, ValueEnum};

/// Live approval policy enforced by `anix-tui`'s Layer 3 `approve-wrap` + UDS server.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Default, ValueEnum, serde::Serialize, serde::Deserialize,
)]
#[serde(rename_all = "lowercase")]
pub enum ApprovalPolicy {
    /// Auto-allow safe read-only pipelines & session `always` commands; prompt inline for others.
    #[default]
    Ask,
    /// Automatically approve all shell commands without prompting.
    Auto,
    /// Read-only planning mode: auto-allow safe read-only commands, deny mutating commands to model.
    Plan,
}

impl ApprovalPolicy {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Ask => "ask",
            Self::Auto => "auto",
            Self::Plan => "plan",
        }
    }

    pub const fn cycle_next(self) -> Self {
        match self {
            Self::Ask => Self::Auto,
            Self::Auto => Self::Plan,
            Self::Plan => Self::Ask,
        }
    }

    pub fn parse_str(raw: &str) -> Result<Self, String> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "ask" => Ok(Self::Ask),
            "auto" => Ok(Self::Auto),
            "plan" => Ok(Self::Plan),
            other => Err(format!("invalid mode `{other}` (expected ask|auto|plan)")),
        }
    }
}

#[derive(Debug, Parser)]
#[command(
    name = "anix-tui",
    version,
    about = "Lightweight POSIX-native interactive terminal workbench (Layer 3) for Anix",
    args_conflicts_with_subcommands = true
)]
pub struct Cli {
    /// Path to a `*.agent` script or named agent under `~/.config/anix/agents/`.
    pub agent: Option<String>,

    /// Resume the most recent session for this working directory (or a specific session ID).
    #[arg(short = 'r', long = "resume", num_args = 0..=1, default_missing_value = "latest")]
    pub resume: Option<String>,

    /// Explicit `config.toml` forwarded to `anix --config`.
    #[arg(long = "config", value_name = "FILE")]
    pub config: Option<PathBuf>,

    /// Override LLM provider name (combined into `anix --model <provider>/<model>`).
    #[arg(long = "provider")]
    pub provider: Option<String>,

    /// Override LLM model (`<provider>/<model>`, `[routes]` alias, or bare model ID) forwarded to `anix`.
    #[arg(long = "model")]
    pub model: Option<String>,

    /// Underlying shell binary wrapped by `approve-wrap` (default: `msh`; pass `none` for pure-text).
    #[arg(long = "shell")]
    pub shell: Option<String>,

    /// Initial approval policy (`ask`, `auto`, or `plan`). Defaults to `~/.config/anix-tui/config.json`.
    #[arg(long = "mode", value_enum)]
    pub mode: Option<ApprovalPolicy>,

    /// Explicit path to the Layer 1 `anix` executable (defaults to `$ANIX_BIN` / `$PATH` / `~/.local/bin/anix`).
    #[arg(long = "anix-bin", value_name = "PATH")]
    pub anix_bin: Option<PathBuf>,

    /// Drive an ACP coding agent via `anix-acp bridge` (e.g. `agy`, `claude`, `codex`, `gemini`, or `.toml` path).
    #[arg(long = "acp", value_name = "PROFILE")]
    pub acp: Option<String>,

    /// Explicit path to the Layer 4 `anix-acp` executable (defaults to `$ANIX_ACP_BIN` / `$PATH` / `~/.local/bin/anix-acp`).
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
    /// Update `anix-tui` (and the underlying `anix` runtime) from GitHub Releases.
    #[command(name = "update")]
    Update {
        /// Check for available updates without downloading or installing anything.
        #[arg(long = "check")]
        check: bool,
        /// Pin a specific `anix-tui` release tag (e.g. `v0.0.5`). Defaults to latest release.
        #[arg(long = "version", value_name = "TAG")]
        version: Option<String>,
        /// Pin a specific `anix` kernel release tag (e.g. `v0.0.14`). Defaults to latest release.
        #[arg(long = "anix-version", value_name = "TAG")]
        anix_version: Option<String>,
        /// Only update `anix-tui` (skip updating the `anix` kernel/tools).
        #[arg(long = "tui-only", conflicts_with = "anix_only")]
        tui_only: bool,
        /// Only update the `anix` kernel/tools (skip updating `anix-tui`).
        #[arg(long = "anix-only", conflicts_with = "tui_only")]
        anix_only: bool,
        /// Install prefix (defaults to parent of current `anix-tui` binary, or `~/.local`).
        #[arg(long = "prefix", value_name = "DIR")]
        prefix: Option<PathBuf>,
        /// Reinstall even if the installed version already matches the target release.
        #[arg(long = "force")]
        force: bool,
    },
    /// Internal Layer 3 shell wrapper invoked by `anix` via `--shell "anix-tui approve-wrap --ipc <SOCK> -- <SHELL>"`.
    #[command(name = "approve-wrap")]
    ApproveWrap {
        /// Path to the parent `anix-tui` Unix domain socket.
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
