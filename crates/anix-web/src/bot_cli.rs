//! CLI handlers for `anix-agent bot` and `anix-agent trigger`.
//!
//! Operates cleanly both offline (direct filesystem stores) and online (forwarding `wake` /
//! `notify` to the running local daemon via `host.web.sock` when available so the live
//! supervisor wakes immediately and WebUI SSE receives Outbox notifications in real time).

use std::collections::BTreeMap;
use std::io::{IsTerminal, Read};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use anix_hive::notifications::normalize_outbox_level;
use anix_workflow::config::{
    ConcurrencyPolicy, CronExpr, HiveTriggerSpec, MissedTriggerPolicy, TriggerTarget,
    WebhookTriggerSpec, WorkflowTriggerEntry, default_triggers_config_path,
    ensure_local_human_admin_cli, generate_webhook_secret, load_workflows_config,
    parse_store_trigger_arg, save_workflows_config, validate_webhook_slug,
};
use anix_workflow::spec::resolve_workflow_target;
use clap::{Args, Subcommand};
use workbench_core::bots::{
    BotEnvelope, BotEventKind, BotEventTrust, BotExportScope, BotGoal, BotGoalPatch, BotGoalStatus,
    BotMessage, BotMessageKind, BotRequest, BotRequestAction, BotRequestKind, BotSessionMode,
    BotSpec, BotStore, BotTimerAction, GoalWakeContract, WatchTrigger, validate_bot_id,
};
use workbench_proto::{
    AgentMessageIntent, ApprovalPolicy, default_host_socket_path, host_web_socket_path,
    local_http_ipc_json, now_unix_secs, parse_duration_secs, unix_secs_to_rfc3339,
};

#[derive(Debug, Args)]
pub struct BotCliArgs {
    #[command(subcommand)]
    pub action: BotAction,
}

#[derive(Debug, Subcommand)]
pub enum BotAction {
    /// List registered Always-On bots.
    #[command(alias = "list")]
    Ls {
        #[arg(long)]
        json: bool,
    },
    /// Create a new declarative Always-On bot.
    Create {
        /// Unique bot ID (`[a-z0-9][a-z0-9._-]{0,31}`).
        id: String,
        /// Friendly display name (defaults to `id`).
        #[arg(long)]
        name: Option<String>,
        #[arg(long, default_value = "")]
        description: String,
        #[arg(long, default_value = "")]
        instructions: String,
        /// Optional ACP profile (e.g. `codex`, `claude`, `agy`); omit for native `anix`.
        #[arg(long = "acp")]
        acp_profile: Option<String>,
        #[arg(long)]
        model: Option<String>,
        #[arg(long)]
        provider: Option<String>,
        /// Reasoning effort level (e.g. `low`, `medium`, `high`, `xhigh`, `max`).
        #[arg(long)]
        effort: Option<String>,
        #[arg(long)]
        cwd: Option<PathBuf>,
        /// Approval policy (`auto` default, `ask`, or `plan`).
        #[arg(long, default_value = "auto")]
        policy: String,
        /// Optional ACP permission mode (e.g. `bypassPermissions`, `dontAsk`, `plan`).
        #[arg(long = "acp-mode")]
        acp_mode: Option<String>,
        /// Session mode (`persistent` default or `per_context`).
        #[arg(long = "session-mode", default_value = "persistent")]
        session_mode: String,
        /// Export scope (`private` default, `federated`, or `public`).
        #[arg(long, default_value = "private")]
        export: String,
        /// Idle seconds before sleeping worker process (`300` default; `0` disables).
        #[arg(long = "idle-sleep", default_value_t = 300)]
        idle_sleep_secs: u64,
        #[arg(long)]
        json: bool,
    },
    /// Show detailed bot spec, memory preview, timers, and attached triggers.
    Info {
        id: String,
        #[arg(long)]
        json: bool,
    },
    /// Emit standard A2A `AgentCard` JSON for this bot.
    Card {
        id: String,
        #[arg(long = "base-url")]
        base_url: Option<String>,
    },
    /// Delete a bot (and optionally keep its triggers with `--keep-triggers`).
    #[command(alias = "delete")]
    Rm {
        id: String,
        #[arg(long = "keep-triggers")]
        keep_triggers: bool,
        #[arg(long)]
        json: bool,
    },
    /// Wake a bot immediately with a prompt.
    Wake {
        id: String,
        prompt: String,
        #[arg(long)]
        json: bool,
    },
    /// Send a message to a local or cluster Always-On bot through the Bot Front Door.
    ///
    /// Omit `--node` for local-first + transparent Hive cluster discovery. Supports logical IDs
    /// (`<id>`, `bot:<id>`, `<node>/bot:<id>`, `bot:<node>/<id>`), cold wake, rollover continuity,
    /// mid-turn `--steer`, and synchronous `--wait`.
    Send {
        /// Optional target Hive node (omit for local-first + automatic cluster discovery).
        #[arg(long)]
        node: Option<String>,
        /// Peer protocol intent (`request`, `notice`, or `reply`).
        #[arg(long)]
        intent: Option<String>,
        /// Original `message_id` when replying (`--intent reply`).
        #[arg(long = "in-reply-to")]
        in_reply_to: Option<String>,
        /// Optional explicit sender session override (defaults to `$ANIX_SESSION_ID`).
        #[arg(long)]
        from: Option<String>,
        /// Steer immediately into the active turn when busy (default for `request` / `notice`).
        #[arg(long, conflicts_with = "queue")]
        steer: bool,
        /// Queue behind the active turn when busy.
        #[arg(long, conflicts_with = "steer")]
        queue: bool,
        /// Wait synchronously for the turn to finish (optional seconds, default 120, max 1800).
        #[arg(
            long = "wait",
            num_args = 0..=1,
            default_missing_value = "120",
            value_name = "SECS"
        )]
        wait: Option<u64>,
        /// Output raw JSON response.
        #[arg(long)]
        json: bool,
        /// Read message text from stdin.
        #[arg(long)]
        stdin: bool,
        /// Read message text from a UTF-8 file.
        #[arg(short = 'f', long = "file", value_name = "PATH")]
        file: Option<PathBuf>,
        /// Target bot ID (`<id>`, `bot:<id>`, `<node>/bot:<id>`, or `bot:<node>/<id>`).
        bot_id: String,
        /// Message text to deliver (pass `-` to read stdin, or omit when piping / using `--file`).
        #[arg(num_args = 0..)]
        message: Vec<String>,
    },
    /// Schedule a one-shot future timer in `inbox/scheduled/` (`--in 15m` or `--at <unix>`).
    ///
    /// Defaults to waking the Bot session; pass `--say` or `--say-file <PATH>` for zero-LLM
    /// deterministic on-time delivery directly into the Bot chat stream.
    Schedule {
        id: String,
        /// Relative duration (`30s`, `15m`, `2h`, `1d`).
        #[arg(long = "in", value_name = "DUR")]
        after: Option<String>,
        /// Explicit UTC unix timestamp in seconds.
        #[arg(long = "at", value_name = "UNIX")]
        at: Option<i64>,
        /// Deliver finalized text directly via `bot say` (0 LLM, never blocked by `busy`).
        #[arg(long, conflicts_with = "say_file")]
        say: bool,
        /// Deliver UTF-8 file content directly via `bot say` when due (0 LLM, 256 KiB cap).
        #[arg(long = "say-file", value_name = "PATH", conflicts_with = "say")]
        say_file: Option<PathBuf>,
        /// Optional title for `--say` / `--say-file` delivery.
        #[arg(long)]
        title: Option<String>,
        /// Outbox attention level for `--say` / `--say-file` (`ambient` | `digest` | `interrupt`).
        #[arg(long, default_value = "ambient")]
        level: String,
        /// Optional linked Goal ID for `--say` / `--say-file`.
        #[arg(long)]
        goal: Option<String>,
        /// Record `--say` / `--say-file` in chat stream without pushing a host notification.
        #[arg(long)]
        silent: bool,
        /// Conditional delivery: skip `--say` / `--say-file` if this Goal is no longer open.
        #[arg(long = "if-goal-open", value_name = "GOAL_ID")]
        if_goal_open: Option<String>,
        /// After deterministic `--say` / `--say-file` completes, also enqueue a background wakeup prompt.
        #[arg(long = "also-wake", value_name = "PROMPT")]
        also_wake: Option<String>,
        /// Read prompt or `--say` text from stdin.
        #[arg(long)]
        stdin: bool,
        /// Read prompt or `--say` text from a UTF-8 file.
        #[arg(short = 'f', long = "file", value_name = "PATH")]
        file: Option<PathBuf>,
        /// Wakeup prompt or `--say` text (or `-` / piped stdin / `--file`).
        prompt: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// List pending scheduled timers for a bot.
    Timers {
        id: String,
        #[arg(long)]
        json: bool,
    },
    /// Cancel a pending scheduled timer by ID.
    CancelTimer {
        id: String,
        timer_id: String,
        #[arg(long)]
        json: bool,
    },
    /// Emit an attention-graded Outbox notification (`digest` | `ambient` | `interrupt`).
    Notify {
        id: String,
        #[arg(long, default_value = "ambient")]
        level: String,
        #[arg(long, default_value = "")]
        title: String,
        #[arg(long)]
        severity: Option<String>,
        /// Read notification message from stdin.
        #[arg(long)]
        stdin: bool,
        /// Read notification message from a UTF-8 file.
        #[arg(short = 'f', long = "file", value_name = "PATH")]
        file: Option<PathBuf>,
        /// Notification message (pass `-` to read stdin, or omit when piping / using `--file`).
        message: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Send an explicit user-facing message into the bot's clean daily chat stream (and Outbox).
    Say {
        id: String,
        #[arg(long, default_value = "ambient")]
        level: String,
        #[arg(long)]
        title: Option<String>,
        #[arg(long)]
        goal: Option<String>,
        /// Immediately mark this Goal `done` (`closed_by = "bot"`, `evidence` = summary) after sending.
        #[arg(long = "done-goal", value_name = "GOAL_ID")]
        done_goal: Option<String>,
        /// Record in the bot chat stream without pushing a host notification.
        #[arg(long)]
        silent: bool,
        /// Read message text from stdin.
        #[arg(long)]
        stdin: bool,
        /// Read message text from a UTF-8 file.
        #[arg(short = 'f', long = "file", value_name = "PATH")]
        file: Option<PathBuf>,
        /// Message text (pass `-` to read stdin, or omit when piping / using `--file`).
        message: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Manage lightweight persistent cross-session Goals for a bot.
    Goal {
        #[command(subcommand)]
        action: BotGoalAction,
    },
    /// Seamlessly roll over a bot to a fresh clean working session while preserving Memory & Goals.
    Rollover {
        id: String,
        #[arg(long)]
        note: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Send a non-blocking asynchronous question to the human (returns immediately without blocking sleep).
    Ask {
        id: String,
        #[arg(long)]
        title: String,
        #[arg(long, default_value = "")]
        prompt: String,
        /// Optional quick-pick answer choices (repeatable: `--choice A --choice B`).
        #[arg(long = "choice")]
        choices: Vec<String>,
        /// Optional auto-expiry duration (e.g. `30m`, `6h`, `1d`).
        #[arg(long)]
        timeout: Option<String>,
        #[arg(long = "dedup-key")]
        dedup_key: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Propose a human-only action asynchronously (returns immediately; executed once approved).
    Propose {
        id: String,
        #[arg(long)]
        title: String,
        #[arg(long, default_value = "")]
        prompt: String,
        /// Optional shell command executed idempotently by the daemon upon human approval.
        #[arg(long)]
        cmd: Option<String>,
        #[arg(long)]
        cwd: Option<PathBuf>,
        #[arg(long)]
        timeout: Option<String>,
        #[arg(long = "dedup-key")]
        dedup_key: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// List asynchronous human requests for a bot (defaults to pending only).
    Requests {
        id: String,
        #[arg(long)]
        all: bool,
        #[arg(long)]
        json: bool,
    },
    /// Resolve a pending asynchronous request (local human admin only; wakes the bot with the decision).
    Respond {
        id: String,
        req_id: String,
        #[arg(long, conflicts_with_all = ["reject", "cancel"])]
        approve: bool,
        #[arg(long, conflicts_with_all = ["approve", "cancel"])]
        reject: bool,
        #[arg(long, conflicts_with_all = ["approve", "reject"])]
        cancel: bool,
        #[arg(long)]
        answer: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Recall lossless Bot memory via pure-Rust BM25 grep, DAG/topic describe, or timeline expand.
    Recall {
        /// Target bot ID.
        id: String,
        /// Search query (omit when using `--describe` or `--session ... --around ...`).
        query: Option<String>,
        /// Search scope (`all` | `memory` | `notes` | `dag` | `goals` | `messages` | `timeline`).
        #[arg(long)]
        scope: Option<String>,
        /// Restrict results to the last N days.
        #[arg(long)]
        days: Option<u64>,
        /// Max grep hits (default 8, max 20).
        #[arg(long)]
        limit: Option<usize>,
        /// Inspect a `dag_*` node ID, `"dag"`, or `memory/<topic>.md` outline.
        #[arg(long)]
        describe: Option<String>,
        /// Session ID (`s-...`) for verbatim timeline expansion.
        #[arg(long)]
        session: Option<String>,
        /// Center sequence number to expand verbatim around (`[around-4 ..= around+6]`).
        #[arg(long)]
        around: Option<u64>,
        /// Output raw JSON response.
        #[arg(long)]
        json: bool,
    },
    /// Run or preview idle memory Dreaming for a bot (0-LLM with `--dry-run`).
    Dream {
        id: String,
        /// Dream mode: `auto` (default), `light`, or `deep`.
        #[arg(long, default_value = "auto")]
        mode: String,
        /// Preview 0-LLM signal bundle without invoking an LLM or modifying files.
        #[arg(long = "dry-run")]
        dry_run: bool,
        /// Output structured JSON response.
        #[arg(long)]
        json: bool,
    },
    /// Idempotent one-shot migration of existing Bots to Personal Bot v2 layout, goals, memory, and DAG.
    #[command(name = "migrate-v2")]
    MigrateV2 {
        /// Preview planned migration changes without modifying any files.
        #[arg(long = "dry-run")]
        dry_run: bool,
        /// Migrate only a single bot ID (omit to migrate all local bots).
        #[arg(long)]
        bot: Option<String>,
        /// Output structured JSON migration report.
        #[arg(long)]
        json: bool,
    },
}

#[derive(Debug, Subcommand)]
pub enum BotGoalAction {
    /// List goals for a bot (open only by default; pass `--all` to include done/abandoned).
    #[command(alias = "list")]
    Ls {
        id: String,
        #[arg(long)]
        all: bool,
        #[arg(long)]
        json: bool,
    },
    /// Add a new persistent small goal to a bot.
    Add {
        id: String,
        title: String,
        #[arg(long, default_value = "")]
        desired: String,
        #[arg(long, default_value = "active")]
        status: String,
        #[arg(long, default_value = "")]
        note: String,
        /// Zero-LLM shell watch command (`sh -lc` / `cmd /C`) polled by the supervisor.
        #[arg(long = "watch-cmd", value_name = "CMD", conflicts_with_all = ["next_check", "wait_for"])]
        watch_cmd: Option<String>,
        /// Poll interval for `--watch-cmd` (e.g. `30s`, `60s`, `5m`; default `60s`).
        #[arg(long = "every", default_value = "60s")]
        every: String,
        /// Total timeout duration for `--watch-cmd` (e.g. `30m`, `6h`, `1d`; default `6h`).
        #[arg(long = "timeout", default_value = "6h")]
        timeout: String,
        /// Trigger rule for `--watch-cmd`: `exit0` (default) | `exit_nonzero` | `change` | `match:<str>`.
        #[arg(long = "trigger", default_value = "exit0")]
        trigger: String,
        /// Optional working directory for `--watch-cmd`.
        #[arg(long = "cwd")]
        cwd: Option<PathBuf>,
        /// Periodic check-in duration with exponential backoff (e.g. `30m`, `2h`).
        #[arg(long = "next-check", value_name = "DUR", conflicts_with_all = ["watch_cmd", "wait_for"])]
        next_check: Option<String>,
        /// Max stale checks before `--next-check` auto-parks silently (default `3`).
        #[arg(long = "max-checks", default_value_t = 3)]
        max_checks: u8,
        /// External dependency wait marker (`<kind>[:<ref>]`, e.g. `subagent:s-123` or `human`).
        #[arg(long = "wait-for", value_name = "KIND[:REF]", conflicts_with_all = ["watch_cmd", "next_check"])]
        wait_for: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Update an existing bot goal's status, note, criteria, or wake contract.
    Update {
        id: String,
        goal_id: String,
        #[arg(long)]
        title: Option<String>,
        #[arg(long)]
        desired: Option<String>,
        #[arg(long)]
        status: Option<String>,
        #[arg(long)]
        note: Option<String>,
        /// Zero-LLM shell watch command (`sh -lc` / `cmd /C`) polled by the supervisor.
        #[arg(long = "watch-cmd", value_name = "CMD", conflicts_with_all = ["next_check", "wait_for", "clear_wake"])]
        watch_cmd: Option<String>,
        /// Poll interval for `--watch-cmd` (default `60s`).
        #[arg(long = "every", default_value = "60s")]
        every: String,
        /// Total timeout duration for `--watch-cmd` (default `6h`).
        #[arg(long = "timeout", default_value = "6h")]
        timeout: String,
        /// Trigger rule for `--watch-cmd`: `exit0` | `exit_nonzero` | `change` | `match:<str>`.
        #[arg(long = "trigger", default_value = "exit0")]
        trigger: String,
        /// Optional working directory for `--watch-cmd`.
        #[arg(long = "cwd")]
        cwd: Option<PathBuf>,
        /// Periodic check-in duration with exponential backoff (e.g. `30m`, `2h`).
        #[arg(long = "next-check", value_name = "DUR", conflicts_with_all = ["watch_cmd", "wait_for", "clear_wake"])]
        next_check: Option<String>,
        /// Max stale checks before `--next-check` auto-parks silently (default `3`).
        #[arg(long = "max-checks", default_value_t = 3)]
        max_checks: u8,
        /// External dependency wait marker (`<kind>[:<ref>]`).
        #[arg(long = "wait-for", value_name = "KIND[:REF]", conflicts_with_all = ["watch_cmd", "next_check", "clear_wake"])]
        wait_for: Option<String>,
        /// Clear any attached wake contract (`wake_contract = None`).
        #[arg(long = "clear-wake", conflicts_with_all = ["watch_cmd", "next_check", "wait_for"])]
        clear_wake: bool,
        #[arg(long)]
        json: bool,
    },
    /// Mark a bot goal as done (automatically clears any attached wake contract).
    Done {
        id: String,
        goal_id: String,
        #[arg(long)]
        note: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Delete a bot goal.
    #[command(alias = "delete")]
    Rm {
        id: String,
        goal_id: String,
        #[arg(long)]
        json: bool,
    },
}

#[derive(Debug, Args)]
pub struct TriggerCliArgs {
    #[command(subcommand)]
    pub action: TriggerAction,
}

#[derive(Debug, Args)]
pub struct TriggerAddArgs {
    /// Unique trigger name (`[A-Za-z0-9._-]`).
    pub name: String,
    /// Target an Always-On Bot wakeup by ID.
    #[arg(long = "bot", conflicts_with_all = ["workflow", "bot_say"])]
    pub bot: Option<String>,
    /// Target deterministic zero-LLM `bot say` delivery for a Bot by ID.
    #[arg(long = "bot-say", value_name = "BOT_ID", conflicts_with_all = ["bot", "workflow"])]
    pub bot_say: Option<String>,
    /// Target a durable Workflow script name or path.
    #[arg(long = "workflow", conflicts_with_all = ["bot", "bot_say"])]
    pub workflow: Option<String>,
    /// Prompt delivered when a `--bot` trigger fires.
    #[arg(long, default_value = "")]
    pub prompt: String,
    /// Direct text message delivered when a `--bot-say` trigger fires.
    #[arg(long)]
    pub text: Option<String>,
    /// Optional workspace/absolute UTF-8 file delivered when a `--bot-say` trigger fires.
    #[arg(long = "file", value_name = "PATH")]
    pub file: Option<PathBuf>,
    /// Optional title for `--bot-say` delivery.
    #[arg(long)]
    pub title: Option<String>,
    /// Optional Outbox attention level for `--bot-say` (`ambient` | `digest` | `interrupt`).
    #[arg(long)]
    pub level: Option<String>,
    /// Optional linked Goal ID for `--bot-say`.
    #[arg(long)]
    pub goal: Option<String>,
    /// Record `--bot-say` in chat stream without pushing a host notification.
    #[arg(long)]
    pub silent: bool,
    /// Conditional delivery: skip `--bot-say` if this Goal is no longer open.
    #[arg(long = "if-goal-open", value_name = "GOAL_ID")]
    pub if_goal_open: Option<String>,
    /// Optional 5-field UTC cron expression (`"*/15 * * * *"`).
    #[arg(long)]
    pub cron: Option<String>,
    /// Optional one-shot relative delay (`"30m"`, `"2h"`) or UTC unix timestamp (`--at`).
    #[arg(long = "in", value_name = "DUR")]
    pub after: Option<String>,
    #[arg(long = "at", value_name = "UNIX")]
    pub at: Option<i64>,
    /// Enable inbound webhook ingress at `POST /api/hooks/<slug>`.
    #[arg(long = "webhook")]
    pub webhook_slug: Option<String>,
    /// Watch PeerStore mutations (`<namespace>` or `<namespace>:<key_prefix>`).
    #[arg(long = "store")]
    pub store: Option<String>,
    /// Allow remote Hive callers (`node:<id>`, `tag:<tag>`, `role:admin`, `*`).
    #[arg(long = "hive-allow")]
    pub hive_allow: Vec<String>,
    /// Concurrency policy for workflow targets (`skip` | `queue` | `replace`).
    #[arg(long, default_value = "skip")]
    pub concurrency: String,
    #[arg(long)]
    pub json: bool,
}

#[derive(Debug, Subcommand)]
pub enum TriggerAction {
    /// List all centralized triggers (both Workflow and Bot targets).
    #[command(alias = "list")]
    Ls {
        /// Optional target filter (`bot` or `workflow`).
        #[arg(long)]
        target: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Register or update a centralized trigger targeting a Bot (`--bot`) or Workflow (`--workflow`).
    Add(Box<TriggerAddArgs>),
    /// Remove a centralized trigger.
    #[command(alias = "delete")]
    Rm {
        name: String,
        #[arg(long)]
        json: bool,
    },
    /// Enable an existing trigger.
    Enable { name: String },
    /// Disable an existing trigger.
    Disable { name: String },
    /// Fire an existing trigger immediately via the local daemon.
    Run {
        name: String,
        #[arg(long)]
        json: bool,
    },
}

fn try_local_ipc_request(
    method: &str,
    path: &str,
    body: Option<&serde_json::Value>,
) -> Option<serde_json::Value> {
    let host_sock = default_host_socket_path();
    let web_sock = host_web_socket_path(&host_sock);
    let payload = match body {
        Some(v) => Some(serde_json::to_string(v).ok()?),
        None => None,
    };
    let (status, resp_str) = local_http_ipc_json(
        &web_sock,
        method,
        path,
        payload.as_deref(),
        std::time::Duration::from_secs(5),
    )
    .ok()?;
    if (200..300).contains(&status) {
        serde_json::from_str(&resp_str).ok()
    } else {
        None
    }
}

fn try_local_ipc_post(path: &str, body: &serde_json::Value) -> Option<serde_json::Value> {
    try_local_ipc_request("POST", path, Some(body))
}

#[allow(clippy::too_many_arguments)]
fn build_cli_wake_contract(
    watch_cmd: Option<String>,
    every: &str,
    timeout: &str,
    trigger: &str,
    cwd: Option<PathBuf>,
    next_check: Option<String>,
    max_checks: u8,
    wait_for: Option<String>,
    clear_wake: bool,
) -> Result<Option<GoalWakeContract>, String> {
    if clear_wake {
        return Ok(Some(GoalWakeContract::None));
    }
    if let Some(cmd) = watch_cmd
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
    {
        let interval_secs = parse_duration_secs(every)?.clamp(5, 86_400);
        let timeout_secs = parse_duration_secs(timeout)?.max(interval_secs);
        let parsed_trigger = WatchTrigger::parse_cli(trigger)?;
        let now = now_unix_secs();
        return Ok(Some(GoalWakeContract::WatchCmd {
            cmd,
            cwd: cwd.map(|p| p.display().to_string()),
            interval_secs,
            timeout_at_unix: now.saturating_add(timeout_secs as i64),
            last_checked_unix: 0,
            last_exit_code: None,
            last_output_hash: None,
            trigger: parsed_trigger,
        }));
    }
    if let Some(dur) = next_check
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
    {
        let secs = parse_duration_secs(&dur)?.clamp(60, 86_400);
        let now = now_unix_secs();
        return Ok(Some(GoalWakeContract::NextCheckAt {
            fire_at_unix: now.saturating_add(secs as i64),
            backoff_secs: secs,
            max_stale_checks: max_checks.max(1),
            stale_checks: 0,
        }));
    }
    if let Some(spec) = wait_for
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
    {
        let (wait_kind, ref_id) = match spec.split_once(':') {
            Some((k, r)) if !k.trim().is_empty() => (
                k.trim().to_owned(),
                (!r.trim().is_empty()).then(|| r.trim().to_owned()),
            ),
            _ => (spec, None),
        };
        return Ok(Some(GoalWakeContract::WaitFor {
            wait_kind,
            ref_id,
            summary: String::new(),
        }));
    }
    Ok(None)
}

/// Default upper bound (512 KiB) for CLI piped/file message inputs (`bot say/send/notify/schedule`).
pub const MAX_CLI_MESSAGE_BYTES: usize = 512 * 1024;

fn read_bounded_utf8<R: Read>(reader: R, max_bytes: usize, label: &str) -> Result<String, String> {
    let limit = (max_bytes as u64).saturating_add(1);
    let mut buf = Vec::new();
    reader
        .take(limit)
        .read_to_end(&mut buf)
        .map_err(|err| format!("failed reading {label}: {err}"))?;
    if buf.len() > max_bytes {
        return Err(format!(
            "{label} exceeds maximum allowed size of {max_bytes} bytes"
        ));
    }
    String::from_utf8(buf).map_err(|_| format!("{label} must be valid UTF-8"))
}

fn resolve_cli_message_input_from_reader<R: Read>(
    inline: Option<String>,
    use_stdin: bool,
    file: Option<&Path>,
    max_bytes: usize,
    stdin_is_tty: bool,
    stdin_reader: R,
) -> Result<String, String> {
    let inline_is_dash = inline.as_deref() == Some("-");
    let has_non_dash_inline = inline.is_some() && !inline_is_dash;

    if file.is_some() && (use_stdin || inline.is_some()) {
        return Err(
            "`--file` cannot be combined with `--stdin` or inline message arguments".to_owned(),
        );
    }
    if use_stdin && has_non_dash_inline {
        return Err(
            "`--stdin` cannot be combined with inline message arguments (pass `--stdin` or `-` alone)"
                .to_owned(),
        );
    }

    let raw = if let Some(path) = file {
        let meta = std::fs::metadata(path)
            .map_err(|err| format!("failed reading file `{}`: {err}", path.display()))?;
        if meta.len() > max_bytes as u64 {
            return Err(format!(
                "file `{}` exceeds maximum allowed size of {max_bytes} bytes ({} bytes)",
                path.display(),
                meta.len()
            ));
        }
        let f = std::fs::File::open(path)
            .map_err(|err| format!("failed opening file `{}`: {err}", path.display()))?;
        read_bounded_utf8(f, max_bytes, &format!("file `{}`", path.display()))?
    } else if use_stdin || inline_is_dash {
        read_bounded_utf8(stdin_reader, max_bytes, "stdin")?
    } else if let Some(text) = inline {
        if text.len() > max_bytes {
            return Err(format!(
                "inline message exceeds maximum allowed size of {max_bytes} bytes"
            ));
        }
        text
    } else if !stdin_is_tty {
        read_bounded_utf8(stdin_reader, max_bytes, "stdin")?
    } else {
        return Err(
            "missing message input: pass an inline argument, `--file <path>`, `--stdin` / `-`, or pipe content via stdin"
                .to_owned(),
        );
    };

    // Strip only trailing line endings so leading Markdown indentation (nested lists / code blocks)
    // is preserved verbatim.
    let cleaned = raw.trim_end_matches(['\r', '\n']);
    if cleaned.trim().is_empty() {
        return Err("message must not be empty".to_owned());
    }
    Ok(cleaned.to_owned())
}

/// Resolve CLI message text from inline argument, `-`, `--stdin`, piped/heredoc stdin, or `--file`.
pub fn resolve_cli_message_input(
    inline: Option<String>,
    use_stdin: bool,
    file: Option<&Path>,
    max_bytes: usize,
) -> Result<String, String> {
    let stdin = std::io::stdin();
    let is_tty = stdin.is_terminal();
    resolve_cli_message_input_from_reader(inline, use_stdin, file, max_bytes, is_tty, stdin.lock())
}

fn join_send_inline_args(parts: Vec<String>) -> Option<String> {
    if parts.is_empty() {
        None
    } else if parts.len() == 1 && parts[0] == "-" {
        Some("-".to_owned())
    } else {
        Some(parts.join(" "))
    }
}

fn normalize_opt_str(v: Option<String>) -> Option<String> {
    v.and_then(|s| {
        let t = s.trim();
        (!t.is_empty()).then(|| t.to_owned())
    })
}

struct CreateBotCliParams {
    id: String,
    name: Option<String>,
    description: String,
    instructions: String,
    acp_profile: Option<String>,
    model: Option<String>,
    provider: Option<String>,
    effort: Option<String>,
    cwd: Option<PathBuf>,
    policy: String,
    acp_mode: Option<String>,
    session_mode: String,
    export: String,
    idle_sleep_secs: u64,
}

fn create_bot_in_store(store: &BotStore, p: CreateBotCliParams) -> Result<BotSpec, String> {
    let clean_id = validate_bot_id(&p.id)?;
    if store.spec_path(&clean_id).is_file() {
        return Err(format!("bot `{clean_id}` already exists"));
    }
    let mut spec = BotSpec::new(&clean_id, p.name.unwrap_or_else(|| clean_id.clone()))?;
    spec.description = p.description;
    spec.instructions = p.instructions;
    spec.export = BotExportScope::parse_str(&p.export)?;
    spec.binding.acp_profile = normalize_opt_str(p.acp_profile);
    spec.binding.model = normalize_opt_str(p.model);
    spec.binding.provider = normalize_opt_str(p.provider);
    spec.binding.effort = normalize_opt_str(p.effort);
    spec.binding.cwd = p.cwd;
    spec.binding.policy = ApprovalPolicy::parse_str(&p.policy)?;
    spec.binding.acp_mode = normalize_opt_str(p.acp_mode);
    spec.binding.session_mode = BotSessionMode::parse_str(&p.session_mode)?;
    spec.binding.idle_sleep_secs = p.idle_sleep_secs;
    store.save(&spec)?;
    Ok(spec)
}

pub fn run_bot(args: BotCliArgs) -> ExitCode {
    let store = BotStore::open_default();
    match args.action {
        BotAction::Ls { json } => {
            let (bots, errors) = store.list_with_errors();
            for (bad_id, err) in &errors {
                eprintln!("warning: skipped bot `{bad_id}`: {err}");
            }
            if json {
                let mut payload = serde_json::Map::new();
                payload.insert("bots".to_owned(), serde_json::json!(bots));
                if !errors.is_empty() {
                    let warnings: Vec<serde_json::Value> = errors
                        .into_iter()
                        .map(|(bot_id, error)| {
                            serde_json::json!({ "bot_id": bot_id, "error": error })
                        })
                        .collect();
                    payload.insert("warnings".to_owned(), serde_json::json!(warnings));
                }
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::Value::Object(payload))
                        .unwrap_or_default()
                );
            } else if bots.is_empty() {
                println!("No bots registered. Create one with `anix-agent bot create <id>`.");
            } else {
                for b in bots {
                    let status = if b.enabled { "enabled" } else { "disabled" };
                    let pending = store.pending_inbox_count(&b.id);
                    let timers = store.list_timers(&b.id).len();
                    println!(
                        "{:<20} {:<10} export={:<9} wakes={:<4} inbox={} timers={}  {}",
                        b.id,
                        status,
                        b.export.as_str(),
                        b.wake_count,
                        pending,
                        timers,
                        b.name
                    );
                }
            }
            ExitCode::SUCCESS
        }
        BotAction::Create {
            id,
            name,
            description,
            instructions,
            acp_profile,
            model,
            provider,
            effort,
            cwd,
            policy,
            acp_mode,
            session_mode,
            export,
            idle_sleep_secs,
            json,
        } => {
            let spec = match create_bot_in_store(
                &store,
                CreateBotCliParams {
                    id,
                    name,
                    description,
                    instructions,
                    acp_profile,
                    model,
                    provider,
                    effort,
                    cwd,
                    policy,
                    acp_mode,
                    session_mode,
                    export,
                    idle_sleep_secs,
                },
            ) {
                Ok(s) => s,
                Err(err) => {
                    eprintln!("anix-agent bot create: {err}");
                    return ExitCode::FAILURE;
                }
            };
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&spec).unwrap_or_default()
                );
            } else {
                let mut extras = Vec::new();
                if let Some(ref prof) = spec.binding.acp_profile {
                    extras.push(format!("acp={prof}"));
                }
                if let Some(ref eff) = spec.binding.effort {
                    extras.push(format!("effort={eff}"));
                }
                if let Some(ref mode) = spec.binding.acp_mode {
                    extras.push(format!("acp_mode={mode}"));
                }
                let extra_str = if extras.is_empty() {
                    String::new()
                } else {
                    format!(", {}", extras.join(", "))
                };
                println!(
                    "Created bot `{}` ({}) [policy={}{}, idle_sleep={}s]",
                    spec.id,
                    spec.name,
                    spec.binding.policy.as_str(),
                    extra_str,
                    spec.binding.idle_sleep_secs
                );
            }
            ExitCode::SUCCESS
        }
        BotAction::Info { id, json } => {
            let bot = match store.load(&id) {
                Ok(b) => b,
                Err(err) => {
                    eprintln!("anix-agent bot info: {err}");
                    return ExitCode::FAILURE;
                }
            };
            let timers = store.list_timers(&bot.id);
            let memory = store.read_memory(&bot.id);
            let cfg = load_workflows_config(&default_triggers_config_path()).unwrap_or_default();
            let triggers: Vec<String> = cfg
                .workflows
                .iter()
                .filter(|(_, e)| e.bot_id().is_some_and(|bid| bid == bot.id))
                .map(|(n, _)| n.clone())
                .collect();
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({
                        "bot": bot,
                        "timers": timers,
                        "triggers": triggers,
                        "memory": memory,
                        "pending_inbox": store.pending_inbox_count(&bot.id),
                    }))
                    .unwrap_or_default()
                );
            } else {
                println!("Bot:      {} ({})", bot.name, bot.id);
                println!("Enabled:  {}", bot.enabled);
                println!("Export:   {}", bot.export.as_str());
                println!("Policy:   {}", bot.binding.policy.as_str());
                println!(
                    "Session:  {} (mode={}, idle_sleep={}s)",
                    bot.session_id.as_deref().unwrap_or("(cold / not yet created)"),
                    bot.binding.session_mode.as_str(),
                    bot.binding.idle_sleep_secs
                );
                println!("Triggers: {}", if triggers.is_empty() { "(none)".into() } else { triggers.join(", ") });
                println!("Timers:   {}", timers.len());
                println!("Memory:   {} ({} bytes)", store.memory_path(&bot.id).display(), memory.len());
            }
            ExitCode::SUCCESS
        }
        BotAction::Card { id, base_url } => {
            let bot = match store.load(&id) {
                Ok(b) => b,
                Err(err) => {
                    eprintln!("anix-agent bot card: {err}");
                    return ExitCode::FAILURE;
                }
            };
            let card = bot.to_a2a_agent_card(base_url.as_deref(), None);
            println!(
                "{}",
                serde_json::to_string_pretty(&card).unwrap_or_default()
            );
            ExitCode::SUCCESS
        }
        BotAction::Rm {
            id,
            keep_triggers,
            json,
        } => {
            let clean_id = match validate_bot_id(&id) {
                Ok(v) => v,
                Err(err) => {
                    eprintln!("anix-agent bot rm: {err}");
                    return ExitCode::FAILURE;
                }
            };
            match store.delete(&clean_id) {
                Ok(true) => {
                    if !keep_triggers {
                        let cfg_path = default_triggers_config_path();
                        if let Ok(mut cfg) = load_workflows_config(&cfg_path) {
                            let before = cfg.workflows.len();
                            cfg.workflows
                                .retain(|_, e| e.bot_id().is_none_or(|bid| bid != clean_id));
                            if cfg.workflows.len() != before {
                                let _ = save_workflows_config(&cfg_path, &cfg);
                            }
                        }
                    }
                    if json {
                        println!(
                            "{}",
                            serde_json::json!({ "ok": true, "id": clean_id, "deleted": true })
                        );
                    } else {
                        println!("Deleted bot `{clean_id}`.");
                    }
                    ExitCode::SUCCESS
                }
                Ok(false) => {
                    eprintln!("anix-agent bot rm: bot `{clean_id}` not found");
                    ExitCode::FAILURE
                }
                Err(err) => {
                    eprintln!("anix-agent bot rm: {err}");
                    ExitCode::FAILURE
                }
            }
        }
        BotAction::Wake { id, prompt, json } => {
            let clean_id = match validate_bot_id(&id) {
                Ok(v) => v,
                Err(err) => {
                    eprintln!("anix-agent bot wake: {err}");
                    return ExitCode::FAILURE;
                }
            };
            // Validate `bot.toml` exists and parses cleanly BEFORE attempting IPC or enqueueing,
            // so malformed TOML fails immediately with the exact parse error instead of queueing.
            if let Err(err) = store.load(&clean_id) {
                eprintln!("anix-agent bot wake: {err}");
                return ExitCode::FAILURE;
            }
            if let Some(resp) = try_local_ipc_post(
                &format!("/api/bots/{clean_id}/wake"),
                &serde_json::json!({ "prompt": prompt, "source": "cli:wake" }),
            ) {
                if json {
                    println!("{}", serde_json::to_string_pretty(&resp).unwrap_or_default());
                } else {
                    println!(
                        "Woke bot `{clean_id}` (event_id={}).",
                        resp["event_id"].as_str().unwrap_or("")
                    );
                }
                return ExitCode::SUCCESS;
            }
            let env = BotEnvelope::new(
                clean_id.clone(),
                BotEventKind::Human,
                BotEventTrust::Owner,
                "cli:wake",
                prompt,
            );
            match store.enqueue_event(&env) {
                Ok(_) => {
                    if json {
                        println!(
                            "{}",
                            serde_json::json!({ "ok": true, "bot_id": clean_id, "event_id": env.id })
                        );
                    } else {
                        println!("Queued wakeup event `{}` for bot `{clean_id}`.", env.id);
                    }
                    ExitCode::SUCCESS
                }
                Err(err) => {
                    eprintln!("anix-agent bot wake: {err}");
                    ExitCode::FAILURE
                }
            }
        }
        BotAction::Send {
            node,
            intent,
            in_reply_to,
            from,
            steer,
            queue,
            wait,
            json,
            stdin,
            file,
            bot_id,
            message,
        } => {
            let text_resolved = match resolve_cli_message_input(
                join_send_inline_args(message),
                stdin,
                file.as_deref(),
                MAX_CLI_MESSAGE_BYTES,
            ) {
                Ok(t) => t,
                Err(err) => {
                    eprintln!("anix-agent bot send: {err}");
                    return ExitCode::from(2);
                }
            };
            let text_trimmed = text_resolved.as_str();
            let clean_in_reply_to = in_reply_to
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
            let env_from = std::env::var("ANIX_SESSION_ID")
                .ok()
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty());
            let from_session = from
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .or(env_from);
            let resolved_intent = match intent.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                Some(raw) => match AgentMessageIntent::parse_str(raw) {
                    Some(
                        i @ (AgentMessageIntent::Request
                        | AgentMessageIntent::Notice
                        | AgentMessageIntent::Reply),
                    ) => Some(i),
                    _ => {
                        eprintln!(
                            "anix-agent bot send: invalid `--intent` `{raw}` (expected `request`, `notice`, or `reply`)"
                        );
                        return ExitCode::from(2);
                    }
                },
                None if clean_in_reply_to.is_some() => Some(AgentMessageIntent::Reply),
                None if from_session.is_some() => Some(AgentMessageIntent::Request),
                None => None,
            };
            let delivery = if steer {
                "steer"
            } else if queue {
                "queue"
            } else if resolved_intent == Some(AgentMessageIntent::Reply) {
                "queue"
            } else {
                "steer"
            };
            let wait_s = wait.filter(|&s| s > 0).map(|s| s.clamp(1, 1800));

            let mut payload = serde_json::json!({
                "target": bot_id.trim(),
                "text": text_trimmed,
                "delivery": delivery,
                "source": "cli:bot-send",
            });
            if let Some(obj) = payload.as_object_mut() {
                if let Some(n) = node.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                    obj.insert("node".to_owned(), serde_json::json!(n));
                }
                if let Some(it) = resolved_intent {
                    obj.insert("intent".to_owned(), serde_json::json!(it.as_str()));
                }
                if let Some(ref irt) = clean_in_reply_to {
                    obj.insert("in_reply_to".to_owned(), serde_json::json!(irt));
                }
                if let Some(ref from_s) = from_session {
                    obj.insert("from_session".to_owned(), serde_json::json!(from_s));
                }
                if let Some(w) = wait_s {
                    obj.insert("wait_s".to_owned(), serde_json::json!(w));
                }
            }

            let host_sock = default_host_socket_path();
            let web_sock = host_web_socket_path(&host_sock);
            let timeout = std::time::Duration::from_secs(wait_s.map_or(20, |s| s.saturating_add(40)));
            let body_str = serde_json::to_string(&payload).unwrap_or_default();
            match local_http_ipc_json(&web_sock, "POST", "/api/cluster/bots/send", Some(&body_str), timeout) {
                Ok((status, resp_str)) => {
                    let parsed = serde_json::from_str::<serde_json::Value>(&resp_str).ok();
                    if !(200..300).contains(&status) {
                        if json {
                            println!("{resp_str}");
                        } else {
                            let err = parsed
                                .as_ref()
                                .and_then(|v| v.get("error").and_then(|e| e.as_str()))
                                .unwrap_or(resp_str.trim());
                            eprintln!("anix-agent bot send failed (HTTP {status}): {err}");
                        }
                        return ExitCode::FAILURE;
                    }
                    if json {
                        if let Some(v) = parsed {
                            println!(
                                "{}",
                                serde_json::to_string_pretty(&v).unwrap_or(resp_str)
                            );
                        } else {
                            println!("{resp_str}");
                        }
                    } else if let Some(v) = parsed {
                        let id_disp = v
                            .get("id")
                            .and_then(|x| x.as_str())
                            .unwrap_or(bot_id.trim());
                        let host_disp = v
                            .get("host_node")
                            .and_then(|x| x.as_str())
                            .unwrap_or("local");
                        let delivery_disp = v
                            .get("delivery")
                            .and_then(|x| x.as_str())
                            .or_else(|| v.get("status").and_then(|x| x.as_str()))
                            .unwrap_or("accepted");
                        let msg_id = v
                            .get("message_id")
                            .or_else(|| v.get("event_id"))
                            .and_then(|x| x.as_str())
                            .unwrap_or("");
                        if wait_s.is_some()
                            && let Some(final_text) = v
                                .get("final_text")
                                .or_else(|| v.get("summary"))
                                .and_then(|x| x.as_str())
                                .filter(|s| !s.trim().is_empty())
                        {
                            println!("{final_text}");
                        } else {
                            println!(
                                "Delivered to `{id_disp}` on `{host_disp}` ({delivery_disp}{}).",
                                if msg_id.is_empty() {
                                    String::new()
                                } else {
                                    format!(", id={msg_id}")
                                }
                            );
                        }
                    } else {
                        println!("{resp_str}");
                    }
                    ExitCode::SUCCESS
                }
                Err(err) => {
                    eprintln!("anix-agent bot send: local daemon unreachable ({err})");
                    ExitCode::FAILURE
                }
            }
        }
        BotAction::Schedule {
            id,
            after,
            at,
            say,
            say_file,
            title,
            level,
            goal,
            silent,
            if_goal_open,
            also_wake,
            stdin,
            file,
            prompt,
            json,
        } => {
            let clean_id = match validate_bot_id(&id) {
                Ok(v) => v,
                Err(err) => {
                    eprintln!("anix-agent bot schedule: {err}");
                    return ExitCode::FAILURE;
                }
            };
            let now = now_unix_secs();
            let fire_at = match (after, at) {
                (Some(dur), _) => match parse_duration_secs(&dur) {
                    Ok(secs) => now.saturating_add(secs as i64),
                    Err(err) => {
                        eprintln!("anix-agent bot schedule: {err}");
                        return ExitCode::FAILURE;
                    }
                },
                (None, Some(ts)) => ts,
                (None, None) => {
                    eprintln!("anix-agent bot schedule: specify `--in <dur>` (e.g. 15m) or `--at <unix>`");
                    return ExitCode::FAILURE;
                }
            };
            let norm_level = normalize_outbox_level(&level).to_owned();
            let norm_title = normalize_opt_str(title);
            let norm_goal = normalize_opt_str(goal);
            let norm_if_goal = normalize_opt_str(if_goal_open);
            let norm_also_wake = normalize_opt_str(also_wake);

            let wake_goal_id = norm_goal.clone();
            let (resolved_prompt, action) = if let Some(sf_path) = say_file {
                if stdin || file.is_some() || prompt.is_some() {
                    eprintln!(
                        "anix-agent bot schedule: `--say-file` cannot be combined with inline text, `--stdin`, or `--file`"
                    );
                    return ExitCode::FAILURE;
                }
                let path_str = sf_path.display().to_string();
                let summary = format!("[say-file] {path_str}");
                (
                    summary,
                    BotTimerAction::SayFile {
                        path: path_str,
                        title: norm_title,
                        level: Some(norm_level),
                        goal_id: norm_goal,
                        silent,
                        if_goal_open: norm_if_goal,
                        also_wake_prompt: norm_also_wake,
                    },
                )
            } else if say {
                let text = match resolve_cli_message_input(
                    prompt,
                    stdin,
                    file.as_deref(),
                    MAX_CLI_MESSAGE_BYTES,
                ) {
                    Ok(p) => p,
                    Err(err) => {
                        eprintln!("anix-agent bot schedule: {err}");
                        return ExitCode::FAILURE;
                    }
                };
                (
                    text.clone(),
                    BotTimerAction::Say {
                        text,
                        title: norm_title,
                        level: Some(norm_level),
                        goal_id: norm_goal,
                        silent,
                        if_goal_open: norm_if_goal,
                        also_wake_prompt: norm_also_wake,
                    },
                )
            } else {
                let wake_prompt = match resolve_cli_message_input(
                    prompt,
                    stdin,
                    file.as_deref(),
                    MAX_CLI_MESSAGE_BYTES,
                ) {
                    Ok(p) => p,
                    Err(err) => {
                        eprintln!("anix-agent bot schedule: {err}");
                        return ExitCode::FAILURE;
                    }
                };
                (wake_prompt, BotTimerAction::Wake)
            };

            let action_tag = match &action {
                BotTimerAction::Wake => "wake",
                BotTimerAction::Say { .. } => "say",
                BotTimerAction::SayFile { .. } => "say-file",
            };

            // Prefer local IPC `POST /api/bots/{id}/timers` so the running supervisor wakes
            // immediately and arms `<100ms` precision sleep; gracefully fall back offline to `BotStore`.
            let ipc_body = serde_json::json!({
                "fire_at_unix": fire_at,
                "prompt": resolved_prompt,
                "source": "bot:schedule",
                "action": action,
                "goal_id": wake_goal_id,
            });
            if let Some(resp) =
                try_local_ipc_post(&format!("/api/bots/{clean_id}/timers"), &ipc_body)
            {
                if json {
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&resp["timer"]).unwrap_or_default()
                    );
                } else {
                    println!(
                        "Scheduled [{action_tag}] timer `{}` for bot `{clean_id}` at {} (unix={fire_at}).",
                        resp["timer"]["id"].as_str().unwrap_or(""),
                        unix_secs_to_rfc3339(fire_at)
                    );
                }
                return ExitCode::SUCCESS;
            }

            match store.schedule_timer_with_action_and_goal(
                &clean_id,
                fire_at,
                resolved_prompt,
                "bot:schedule".to_owned(),
                action,
                wake_goal_id,
            ) {
                Ok(env) => {
                    if json {
                        println!("{}", serde_json::to_string_pretty(&env).unwrap_or_default());
                    } else {
                        println!(
                            "Scheduled [{action_tag}] timer `{}` for bot `{clean_id}` at {} (unix={fire_at}).",
                            env.id,
                            unix_secs_to_rfc3339(fire_at)
                        );
                    }
                    ExitCode::SUCCESS
                }
                Err(err) => {
                    eprintln!("anix-agent bot schedule: {err}");
                    ExitCode::FAILURE
                }
            }
        }
        BotAction::Timers { id, json } => {
            let timers = store.list_timers(&id);
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({ "timers": timers }))
                        .unwrap_or_default()
                );
            } else if timers.is_empty() {
                println!("No scheduled timers for bot `{id}`.");
            } else {
                for t in timers {
                    let ts = t.fire_at_unix.unwrap_or(0);
                    let tag = match &t.action {
                        BotTimerAction::Wake => "[wake]",
                        BotTimerAction::Say { .. } => "[say]",
                        BotTimerAction::SayFile { .. } => "[say-file]",
                    };
                    let preview = t.action.summary_text(&t.prompt);
                    println!(
                        "{}  {:<10} at={}  {}",
                        t.id,
                        tag,
                        unix_secs_to_rfc3339(ts),
                        preview.lines().next().unwrap_or("")
                    );
                }
            }
            ExitCode::SUCCESS
        }
        BotAction::CancelTimer { id, timer_id, json } => match store.cancel_timer(&id, &timer_id) {
            Ok(true) => {
                if json {
                    println!(
                        "{}",
                        serde_json::json!({ "ok": true, "bot_id": id, "timer_id": timer_id, "cancelled": true })
                    );
                } else {
                    println!("Cancelled timer `{timer_id}` for bot `{id}`.");
                }
                ExitCode::SUCCESS
            }
            Ok(false) => {
                eprintln!("anix-agent bot cancel-timer: timer `{timer_id}` not found");
                ExitCode::FAILURE
            }
            Err(err) => {
                eprintln!("anix-agent bot cancel-timer: {err}");
                ExitCode::FAILURE
            }
        },
        BotAction::Notify {
            id,
            level,
            title,
            severity,
            stdin,
            file,
            message,
            json,
        } => {
            let clean_id = match validate_bot_id(&id) {
                Ok(v) => v,
                Err(err) => {
                    eprintln!("anix-agent bot notify: {err}");
                    return ExitCode::FAILURE;
                }
            };
            let resolved_message = match resolve_cli_message_input(
                message,
                stdin,
                file.as_deref(),
                MAX_CLI_MESSAGE_BYTES,
            ) {
                Ok(m) => m,
                Err(err) => {
                    eprintln!("anix-agent bot notify: {err}");
                    return ExitCode::FAILURE;
                }
            };
            let norm_level = normalize_outbox_level(&level);
            let body = serde_json::json!({
                "title": title,
                "body": resolved_message,
                "level": norm_level,
                "severity": severity,
            });
            if let Some(resp) = try_local_ipc_post(&format!("/api/bots/{clean_id}/outbox"), &body) {
                if json {
                    println!("{}", serde_json::to_string_pretty(&resp).unwrap_or_default());
                } else {
                    println!(
                        "Delivered `{norm_level}` outbox notification from bot `{clean_id}`."
                    );
                }
                return ExitCode::SUCCESS;
            }
            eprintln!(
                "anix-agent bot notify: local anix-agent daemon is not reachable on host.web.sock"
            );
            ExitCode::FAILURE
        }
        BotAction::Say {
            id,
            level,
            title,
            goal,
            done_goal,
            silent,
            stdin,
            file,
            message,
            json,
        } => {
            let clean_id = match validate_bot_id(&id) {
                Ok(v) => v,
                Err(err) => {
                    eprintln!("anix-agent bot say: {err}");
                    return ExitCode::FAILURE;
                }
            };
            let resolved_message = match resolve_cli_message_input(
                message,
                stdin,
                file.as_deref(),
                MAX_CLI_MESSAGE_BYTES,
            ) {
                Ok(m) => m,
                Err(err) => {
                    eprintln!("anix-agent bot say: {err}");
                    return ExitCode::FAILURE;
                }
            };
            let norm_level = normalize_outbox_level(&level);
            let done_goal_norm = normalize_opt_str(done_goal);
            let effective_goal = normalize_opt_str(goal).or_else(|| done_goal_norm.clone());
            let body = serde_json::json!({
                "text": resolved_message,
                "title": title,
                "level": norm_level,
                "goal_id": effective_goal,
                "done_goal_id": done_goal_norm,
                "silent": silent,
            });
            if let Some(resp) = try_local_ipc_post(&format!("/api/bots/{clean_id}/messages"), &body)
            {
                if json {
                    println!("{}", serde_json::to_string_pretty(&resp).unwrap_or_default());
                } else {
                    let done_suffix = done_goal_norm
                        .as_deref()
                        .map(|g| format!(" · marked goal `{g}` done"))
                        .unwrap_or_default();
                    println!(
                        "Sent message `{}` to human from bot `{clean_id}` (level={norm_level}){done_suffix}.",
                        resp["message"]["id"].as_str().unwrap_or("")
                    );
                }
                return ExitCode::SUCCESS;
            }
            let mut msg = BotMessage::new(
                clean_id.clone(),
                BotMessageKind::Proactive,
                resolved_message.clone(),
            );
            msg.title = title.clone();
            msg.level = Some(norm_level.to_owned());
            msg.goal_id = effective_goal.clone();
            match store.append_message(&msg) {
                Ok(saved) => {
                    let now = now_unix_secs();
                    if let Some(ref dgid) = done_goal_norm {
                        let summary = title
                            .as_deref()
                            .filter(|t| !t.trim().is_empty())
                            .map(|t| format!("{t}: {}", resolved_message.lines().next().unwrap_or("")))
                            .unwrap_or_else(|| resolved_message.lines().next().unwrap_or("").to_owned());
                        let _ = store.complete_goal_from_say(&clean_id, dgid, &summary, now);
                    } else if let Some(ref gid) = effective_goal {
                        let _ = store.touch_goal_progress(&clean_id, gid, now);
                    }
                    if json {
                        println!("{}", serde_json::to_string_pretty(&saved).unwrap_or_default());
                    } else {
                        println!("Recorded message `{}` for bot `{clean_id}`.", saved.id);
                    }
                    ExitCode::SUCCESS
                }
                Err(err) => {
                    eprintln!("anix-agent bot say: {err}");
                    ExitCode::FAILURE
                }
            }
        }
        BotAction::Goal { action } => match action {
            BotGoalAction::Ls { id, all, json } => {
                let goals = store.list_goals(&id, !all);
                if json {
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&serde_json::json!({ "goals": goals }))
                            .unwrap_or_default()
                    );
                } else if goals.is_empty() {
                    println!("No {}goals for bot `{id}`.", if all { "" } else { "open " });
                } else {
                    for g in goals {
                        let wake_part = g
                            .wake_contract
                            .compact_label()
                            .map(|w| format!("  [{w}]"))
                            .unwrap_or_default();
                        let note_part = if g.note.is_empty() {
                            String::new()
                        } else {
                            format!("  — {}", g.note)
                        };
                        println!(
                            "{}  [{:<9}] {}{}{}",
                            g.id,
                            g.status.as_str(),
                            g.title,
                            wake_part,
                            note_part
                        );
                    }
                }
                ExitCode::SUCCESS
            }
            BotGoalAction::Add {
                id,
                title,
                desired,
                status,
                note,
                watch_cmd,
                every,
                timeout,
                trigger,
                cwd,
                next_check,
                max_checks,
                wait_for,
                json,
            } => {
                let clean_id = match validate_bot_id(&id) {
                    Ok(v) => v,
                    Err(err) => {
                        eprintln!("anix-agent bot goal add: {err}");
                        return ExitCode::FAILURE;
                    }
                };
                let parsed_status = match BotGoalStatus::parse_str(&status) {
                    Ok(s) => s,
                    Err(err) => {
                        eprintln!("anix-agent bot goal add: {err}");
                        return ExitCode::FAILURE;
                    }
                };
                let wake_contract = match build_cli_wake_contract(
                    watch_cmd,
                    &every,
                    &timeout,
                    &trigger,
                    cwd,
                    next_check,
                    max_checks,
                    wait_for,
                    false,
                ) {
                    Ok(Some(wc)) => wc,
                    Ok(None) => GoalWakeContract::None,
                    Err(err) => {
                        eprintln!("anix-agent bot goal add: {err}");
                        return ExitCode::FAILURE;
                    }
                };
                let ipc_body = serde_json::json!({
                    "title": title,
                    "desired_state": desired,
                    "status": parsed_status.as_str(),
                    "note": note,
                    "wake_contract": wake_contract,
                });
                if let Some(resp) = try_local_ipc_post(&format!("/api/bots/{clean_id}/goals"), &ipc_body) {
                    if json {
                        println!("{}", serde_json::to_string_pretty(&resp["goal"]).unwrap_or_default());
                    } else {
                        println!(
                            "Added goal `{}` [{}]: {}",
                            resp["goal"]["id"].as_str().unwrap_or(""),
                            resp["goal"]["status"].as_str().unwrap_or(""),
                            resp["goal"]["title"].as_str().unwrap_or("")
                        );
                    }
                    return ExitCode::SUCCESS;
                }
                let mut g = match BotGoal::new(title) {
                    Ok(v) => v,
                    Err(err) => {
                        eprintln!("anix-agent bot goal add: {err}");
                        return ExitCode::FAILURE;
                    }
                };
                g.desired_state = desired;
                g.status = parsed_status;
                g.note = note;
                g.wake_contract = wake_contract;
                match store.create_goal(&clean_id, g) {
                    Ok(saved) => {
                        if json {
                            println!("{}", serde_json::to_string_pretty(&saved).unwrap_or_default());
                        } else {
                            println!(
                                "Added goal `{}` [{}]: {}",
                                saved.id,
                                saved.status.as_str(),
                                saved.title
                            );
                        }
                        ExitCode::SUCCESS
                    }
                    Err(err) => {
                        eprintln!("anix-agent bot goal add: {err}");
                        ExitCode::FAILURE
                    }
                }
            }
            BotGoalAction::Update {
                id,
                goal_id,
                title,
                desired,
                status,
                note,
                watch_cmd,
                every,
                timeout,
                trigger,
                cwd,
                next_check,
                max_checks,
                wait_for,
                clear_wake,
                json,
            } => {
                let clean_id = match validate_bot_id(&id) {
                    Ok(v) => v,
                    Err(err) => {
                        eprintln!("anix-agent bot goal update: {err}");
                        return ExitCode::FAILURE;
                    }
                };
                let parsed_status = match status {
                    Some(ref s) => match BotGoalStatus::parse_str(s) {
                        Ok(v) => Some(v),
                        Err(err) => {
                            eprintln!("anix-agent bot goal update: {err}");
                            return ExitCode::FAILURE;
                        }
                    },
                    None => None,
                };
                let wake_contract = match build_cli_wake_contract(
                    watch_cmd,
                    &every,
                    &timeout,
                    &trigger,
                    cwd,
                    next_check,
                    max_checks,
                    wait_for,
                    clear_wake,
                ) {
                    Ok(wc) => wc,
                    Err(err) => {
                        eprintln!("anix-agent bot goal update: {err}");
                        return ExitCode::FAILURE;
                    }
                };
                let ipc_body = serde_json::json!({
                    "title": title,
                    "desired_state": desired,
                    "status": parsed_status.map(|s| s.as_str()),
                    "note": note,
                    "wake_contract": wake_contract,
                    "clear_wake": clear_wake,
                });
                if let Some(resp) = try_local_ipc_request(
                    "PUT",
                    &format!("/api/bots/{clean_id}/goals/{goal_id}"),
                    Some(&ipc_body),
                ) {
                    if json {
                        println!("{}", serde_json::to_string_pretty(&resp).unwrap_or_default());
                    } else {
                        println!(
                            "Updated goal `{}` [{}]",
                            resp["goal"]["id"].as_str().unwrap_or(&goal_id),
                            resp["goal"]["status"].as_str().unwrap_or("")
                        );
                    }
                    return ExitCode::SUCCESS;
                }
                let patch = BotGoalPatch {
                    title,
                    desired_state: desired,
                    status: parsed_status,
                    note,
                    wake_contract,
                    ..Default::default()
                };
                match store.update_goal(&clean_id, &goal_id, patch) {
                    Ok(updated) => {
                        if json {
                            println!(
                                "{}",
                                serde_json::to_string_pretty(&serde_json::json!({
                                    "goal": updated,
                                }))
                                .unwrap_or_default()
                            );
                        } else {
                            println!(
                                "Updated goal `{}` [{}]",
                                updated.id,
                                updated.status.as_str()
                            );
                        }
                        ExitCode::SUCCESS
                    }
                    Err(err) => {
                        eprintln!("anix-agent bot goal update: {err}");
                        ExitCode::FAILURE
                    }
                }
            }
            BotGoalAction::Done {
                id,
                goal_id,
                note,
                json,
            } => {
                let patch = BotGoalPatch {
                    status: Some(BotGoalStatus::Done),
                    note,
                    closed_by: Some(Some("bot".to_owned())),
                    ..Default::default()
                };
                match store.update_goal(&id, &goal_id, patch) {
                    Ok(updated) => {
                        if json {
                            println!(
                                "{}",
                                serde_json::to_string_pretty(&serde_json::json!({
                                    "goal": updated,
                                }))
                                .unwrap_or_default()
                            );
                        } else {
                            println!("Completed goal `{}` ({})", updated.id, updated.title);
                        }
                        ExitCode::SUCCESS
                    }
                    Err(err) => {
                        eprintln!("anix-agent bot goal done: {err}");
                        ExitCode::FAILURE
                    }
                }
            }
            BotGoalAction::Rm { id, goal_id, json } => match store.delete_goal(&id, &goal_id) {
                Ok(true) => {
                    if json {
                        println!(
                            "{}",
                            serde_json::json!({
                                "ok": true,
                                "goal_id": goal_id,
                                "deleted": true,
                            })
                        );
                    } else {
                        println!("Deleted goal `{goal_id}`.");
                    }
                    ExitCode::SUCCESS
                }
                Ok(false) => {
                    eprintln!("anix-agent bot goal rm: goal `{goal_id}` not found");
                    ExitCode::FAILURE
                }
                Err(err) => {
                    eprintln!("anix-agent bot goal rm: {err}");
                    ExitCode::FAILURE
                }
            },
        },
        BotAction::Rollover { id, note, json } => {
            let clean_id = match validate_bot_id(&id) {
                Ok(v) => v,
                Err(err) => {
                    eprintln!("anix-agent bot rollover: {err}");
                    return ExitCode::FAILURE;
                }
            };
            let body = serde_json::json!({ "note": note });
            if let Some(resp) = try_local_ipc_post(&format!("/api/bots/{clean_id}/rollover"), &body)
            {
                if json {
                    println!("{}", serde_json::to_string_pretty(&resp).unwrap_or_default());
                } else {
                    println!(
                        "Rolled over bot `{clean_id}` to fresh session `{}` (archived {} messages).",
                        resp["session_id"].as_str().unwrap_or(""),
                        resp["archived_messages"].as_u64().unwrap_or(0)
                    );
                }
                return ExitCode::SUCCESS;
            }
            eprintln!(
                "anix-agent bot rollover: local anix-agent daemon is not reachable on host.web.sock"
            );
            ExitCode::FAILURE
        }
        BotAction::Ask {
            id,
            title,
            prompt,
            choices,
            timeout,
            dedup_key,
            json,
        } => {
            let clean_id = match validate_bot_id(&id) {
                Ok(v) => v,
                Err(err) => {
                    eprintln!("anix-agent bot ask: {err}");
                    return ExitCode::FAILURE;
                }
            };
            let timeout_secs = match timeout {
                Some(ref raw) => match parse_duration_secs(raw) {
                    Ok(s) => Some(s),
                    Err(err) => {
                        eprintln!("anix-agent bot ask: {err}");
                        return ExitCode::FAILURE;
                    }
                },
                None => None,
            };
            let body = serde_json::json!({
                "kind": "ask",
                "title": title,
                "prompt": prompt,
                "choices": choices,
                "timeout_secs": timeout_secs,
                "dedup_key": dedup_key,
                "human_only": true,
            });
            if let Some(resp) = try_local_ipc_post(&format!("/api/bots/{clean_id}/requests"), &body)
            {
                if json {
                    println!("{}", serde_json::to_string_pretty(&resp).unwrap_or_default());
                } else {
                    println!(
                        "{{\"ok\":true,\"status\":\"sent_to_user\",\"mode\":\"async\",\"request_id\":\"{}\"}}",
                        resp["request_id"].as_str().unwrap_or("")
                    );
                }
                return ExitCode::SUCCESS;
            }
            let mut req = BotRequest::new(clean_id, BotRequestKind::Ask, title, prompt);
            req.choices = choices;
            req.dedup_key = dedup_key;
            if let Some(secs) = timeout_secs {
                req.expires_at_unix = Some(now_unix_secs().saturating_add(secs as i64));
            }
            match store.create_request(req) {
                Ok((saved, created)) => {
                    println!(
                        "{}",
                        serde_json::json!({
                            "ok": true,
                            "status": "sent_to_user",
                            "mode": "async",
                            "request_id": saved.id,
                            "deduplicated": !created,
                        })
                    );
                    ExitCode::SUCCESS
                }
                Err(err) => {
                    eprintln!("anix-agent bot ask: {err}");
                    ExitCode::FAILURE
                }
            }
        }
        BotAction::Propose {
            id,
            title,
            prompt,
            cmd,
            cwd,
            timeout,
            dedup_key,
            json,
        } => {
            let clean_id = match validate_bot_id(&id) {
                Ok(v) => v,
                Err(err) => {
                    eprintln!("anix-agent bot propose: {err}");
                    return ExitCode::FAILURE;
                }
            };
            let timeout_secs = match timeout {
                Some(ref raw) => match parse_duration_secs(raw) {
                    Ok(s) => Some(s),
                    Err(err) => {
                        eprintln!("anix-agent bot propose: {err}");
                        return ExitCode::FAILURE;
                    }
                },
                None => None,
            };
            let body = serde_json::json!({
                "kind": "propose",
                "title": title,
                "prompt": prompt,
                "cmd": cmd,
                "cwd": cwd.as_ref().map(|p| p.display().to_string()),
                "timeout_secs": timeout_secs,
                "dedup_key": dedup_key,
                "human_only": true,
            });
            if let Some(resp) = try_local_ipc_post(&format!("/api/bots/{clean_id}/requests"), &body)
            {
                if json {
                    println!("{}", serde_json::to_string_pretty(&resp).unwrap_or_default());
                } else {
                    println!(
                        "{{\"ok\":true,\"status\":\"sent_to_user\",\"mode\":\"async\",\"request_id\":\"{}\"}}",
                        resp["request_id"].as_str().unwrap_or("")
                    );
                }
                return ExitCode::SUCCESS;
            }
            let mut req = BotRequest::new(clean_id, BotRequestKind::Propose, title, prompt);
            if let Some(cmd_str) = cmd.filter(|s| !s.trim().is_empty()) {
                req.action = Some(BotRequestAction { cmd: cmd_str, cwd });
            }
            req.dedup_key = dedup_key;
            if let Some(secs) = timeout_secs {
                req.expires_at_unix = Some(now_unix_secs().saturating_add(secs as i64));
            }
            match store.create_request(req) {
                Ok((saved, created)) => {
                    println!(
                        "{}",
                        serde_json::json!({
                            "ok": true,
                            "status": "sent_to_user",
                            "mode": "async",
                            "request_id": saved.id,
                            "deduplicated": !created,
                        })
                    );
                    ExitCode::SUCCESS
                }
                Err(err) => {
                    eprintln!("anix-agent bot propose: {err}");
                    ExitCode::FAILURE
                }
            }
        }
        BotAction::Requests { id, all, json } => {
            let list = store.list_requests(&id, !all);
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({ "requests": list }))
                        .unwrap_or_default()
                );
            } else if list.is_empty() {
                println!("No {}requests for bot `{id}`.", if all { "" } else { "pending " });
            } else {
                for r in list {
                    println!(
                        "{}  [{:<7}] {:<9} {}",
                        r.id,
                        r.kind.as_str(),
                        r.status.as_str(),
                        r.title
                    );
                }
            }
            ExitCode::SUCCESS
        }
        BotAction::Respond {
            id,
            req_id,
            approve,
            reject,
            cancel,
            answer,
            json,
        } => {
            if let Err(err) = ensure_local_human_admin_cli() {
                eprintln!("anix-agent bot respond: {err}");
                return ExitCode::FAILURE;
            }
            let clean_id = match validate_bot_id(&id) {
                Ok(v) => v,
                Err(err) => {
                    eprintln!("anix-agent bot respond: {err}");
                    return ExitCode::FAILURE;
                }
            };
            let decision = if reject {
                "reject"
            } else if cancel {
                "cancel"
            } else if approve {
                "approve"
            } else {
                "answer"
            };
            let body = serde_json::json!({
                "decision": decision,
                "answer": answer,
                "resolved_by": "human:cli",
            });
            if let Some(resp) = try_local_ipc_post(
                &format!("/api/bots/{clean_id}/requests/{req_id}/respond"),
                &body,
            ) {
                if json {
                    println!("{}", serde_json::to_string_pretty(&resp).unwrap_or_default());
                } else {
                    println!("Resolved request `{req_id}` ({decision}) for bot `{clean_id}`.");
                }
                return ExitCode::SUCCESS;
            }
            eprintln!(
                "anix-agent bot respond: local anix-agent daemon is not reachable on host.web.sock"
            );
            ExitCode::FAILURE
        }
        BotAction::Recall {
            id,
            query,
            scope,
            days,
            limit,
            describe,
            session,
            around,
            json,
        } => {
            let clean_id = match validate_bot_id(&id) {
                Ok(v) => v,
                Err(err) => {
                    eprintln!("anix-agent bot recall: {err}");
                    return ExitCode::FAILURE;
                }
            };
            let sessions_dir = workbench_core::bot_memory::default_sessions_dir();

            // Mode 1: `--describe <target>`
            if let Some(target) = describe
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty())
            {
                let ipc_body = serde_json::json!({
                    "bot_id": clean_id,
                    "target": target,
                });
                if let Some(resp) = try_local_ipc_post("/api/memory/describe", &ipc_body) {
                    if json {
                        println!("{}", serde_json::to_string_pretty(&resp).unwrap_or_default());
                    } else {
                        print_memory_describe_human(&resp);
                    }
                    return ExitCode::SUCCESS;
                }
                match workbench_core::bot_memory::memory_describe(&store, &clean_id, &target) {
                    Ok(res) => {
                        let val = serde_json::to_value(&res).unwrap_or_default();
                        if json {
                            println!("{}", serde_json::to_string_pretty(&val).unwrap_or_default());
                        } else {
                            print_memory_describe_human(&val);
                        }
                        return ExitCode::SUCCESS;
                    }
                    Err(err) => {
                        eprintln!("anix-agent bot recall: {err}");
                        return ExitCode::FAILURE;
                    }
                }
            }

            // Mode 2: `--session <sid> --around <seq>`
            if let Some(sid) = session
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty())
            {
                let center = around.unwrap_or(1);
                let seq_start = center.saturating_sub(4);
                let seq_end = center.saturating_add(6);
                let ipc_body = serde_json::json!({
                    "bot_id": clean_id,
                    "session_id": sid,
                    "seq_start": seq_start,
                    "seq_end": seq_end,
                });
                if let Some(resp) = try_local_ipc_post("/api/memory/expand", &ipc_body) {
                    if json {
                        println!("{}", serde_json::to_string_pretty(&resp).unwrap_or_default());
                    } else {
                        print_memory_expand_human(&resp);
                    }
                    return ExitCode::SUCCESS;
                }
                match workbench_core::bot_memory::memory_expand(
                    &store,
                    &sessions_dir,
                    workbench_core::bot_memory::MemoryTarget::Bot { bot_id: &clean_id },
                    &sid,
                    seq_start,
                    seq_end,
                    None,
                ) {
                    Ok(res) => {
                        let val = serde_json::to_value(&res).unwrap_or_default();
                        if json {
                            println!("{}", serde_json::to_string_pretty(&val).unwrap_or_default());
                        } else {
                            print_memory_expand_human(&val);
                        }
                        return ExitCode::SUCCESS;
                    }
                    Err(err) => {
                        eprintln!("anix-agent bot recall: {err}");
                        return ExitCode::FAILURE;
                    }
                }
            }

            // Mode 3: BM25-lite `memory_grep`
            let Some(q) = query
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty())
            else {
                eprintln!(
                    "anix-agent bot recall: provide <query>, `--describe <target>`, or `--session <sid> --around <seq>`"
                );
                return ExitCode::FAILURE;
            };
            let mut ipc_body = serde_json::json!({
                "bot_id": clean_id,
                "query": q,
            });
            if let Some(ref sc) = scope {
                ipc_body["scope"] = serde_json::json!(sc);
            }
            if let Some(d) = days {
                ipc_body["days"] = serde_json::json!(d);
            }
            if let Some(l) = limit {
                ipc_body["limit"] = serde_json::json!(l);
            }
            if let Some(resp) = try_local_ipc_post("/api/memory/grep", &ipc_body) {
                if json {
                    println!("{}", serde_json::to_string_pretty(&resp).unwrap_or_default());
                } else {
                    print_memory_grep_human(&resp);
                }
                return ExitCode::SUCCESS;
            }
            match workbench_core::bot_memory::memory_grep(
                &store,
                &sessions_dir,
                workbench_core::bot_memory::MemoryTarget::Bot { bot_id: &clean_id },
                &q,
                scope.as_deref(),
                days,
                limit,
            ) {
                Ok(res) => {
                    let val = serde_json::to_value(&res).unwrap_or_default();
                    if json {
                        println!("{}", serde_json::to_string_pretty(&val).unwrap_or_default());
                    } else {
                        print_memory_grep_human(&val);
                    }
                    ExitCode::SUCCESS
                }
                Err(err) => {
                    eprintln!("anix-agent bot recall: {err}");
                    ExitCode::FAILURE
                }
            }
        }
        BotAction::Dream {
            id,
            mode,
            dry_run,
            json,
        } => {
            let clean_id = match validate_bot_id(&id) {
                Ok(v) => v,
                Err(err) => {
                    eprintln!("anix-agent bot dream: {err}");
                    return ExitCode::FAILURE;
                }
            };
            let norm_mode = mode.trim().to_ascii_lowercase();
            let parsed_mode = match norm_mode.as_str() {
                "" | "auto" => None,
                other => match workbench_core::bot_dream::BotDreamMode::parse_str(other) {
                    Ok(m) => Some(m),
                    Err(err) => {
                        eprintln!("anix-agent bot dream: {err}");
                        return ExitCode::FAILURE;
                    }
                },
            };

            if dry_run {
                let store = BotStore::open_default();
                let bot = match store.load(&clean_id) {
                    Ok(b) => b,
                    Err(err) => {
                        eprintln!("anix-agent bot dream: {err}");
                        return ExitCode::FAILURE;
                    }
                };
                let dream_state = workbench_core::bot_dream::load_dream_state(&store, &clean_id);
                let sid = bot.session_id.as_deref().unwrap_or("");
                let eff_mode = parsed_mode.unwrap_or(workbench_core::bot_dream::BotDreamMode::Light);
                let sessions_dir = workbench_core::bot_memory::default_sessions_dir();
                let now = now_unix_secs();
                match workbench_core::bot_dream::extract_dream_signal_bundle(
                    &store,
                    &sessions_dir,
                    &clean_id,
                    sid,
                    &dream_state,
                    eff_mode,
                    now,
                ) {
                    Ok(bundle) => {
                        if json {
                            println!(
                                "{}",
                                serde_json::to_string_pretty(&serde_json::json!({
                                    "ok": true,
                                    "bot_id": clean_id,
                                    "mode": eff_mode.as_str(),
                                    "status": "dry_run",
                                    "dry_run": true,
                                    "signal": bundle,
                                    "dream_state": dream_state,
                                }))
                                .unwrap_or_default()
                            );
                        } else {
                            println!(
                                "[dry-run] bot `{clean_id}` ({}): payload={} B (truncated={}) new_events={} (timeline={}, messages={}, notes={}) memory={} B open_goals={} (stale={}) actionable={}",
                                eff_mode.as_str(),
                                bundle.payload_bytes,
                                bundle.truncated,
                                bundle.new_events,
                                bundle.new_timeline_events,
                                bundle.new_bot_messages,
                                bundle.new_notes_count,
                                bundle.memory_bytes,
                                bundle.open_goals_count,
                                bundle.stale_open_goals,
                                bundle.has_actionable_signal,
                            );
                        }
                        return ExitCode::SUCCESS;
                    }
                    Err(err) => {
                        eprintln!("anix-agent bot dream: {err}");
                        return ExitCode::FAILURE;
                    }
                }
            }

            let body = serde_json::json!({
                "mode": if norm_mode.is_empty() { "auto" } else { norm_mode.as_str() },
                "dry_run": false,
            });
            if let Some(resp) = try_local_ipc_post(&format!("/api/bots/{clean_id}/dream"), &body) {
                if json {
                    println!("{}", serde_json::to_string_pretty(&resp).unwrap_or_default());
                } else {
                    let status = resp["status"].as_str().unwrap_or("unknown");
                    let mode_s = resp["mode"].as_str().unwrap_or("light");
                    let summary = resp["report"]["summary"]
                        .as_str()
                        .or_else(|| resp["error"].as_str())
                        .unwrap_or("");
                    let rejected = resp["report"]["rejected_reasons"]
                        .as_array()
                        .map(|a| a.len())
                        .unwrap_or(0);
                    println!(
                        "bot `{clean_id}` dream ({mode_s}): status={status} rejected={rejected}{}",
                        if summary.is_empty() {
                            String::new()
                        } else {
                            format!(" — {summary}")
                        }
                    );
                }
                return if resp["ok"].as_bool().unwrap_or(false) {
                    ExitCode::SUCCESS
                } else {
                    ExitCode::FAILURE
                };
            }
            eprintln!(
                "anix-agent bot dream: local anix-agent daemon is not reachable on host.web.sock"
            );
            ExitCode::FAILURE
        }
        BotAction::MigrateV2 { dry_run, bot, json } => {
            let sessions_dir = workbench_core::bot_memory::default_sessions_dir();
            let target_ids: Vec<String> = match bot {
                Some(ref raw) => match validate_bot_id(raw) {
                    Ok(clean) => {
                        if !store.spec_path(&clean).is_file() {
                            eprintln!("anix-agent bot migrate-v2: bot `{clean}` not found");
                            return ExitCode::FAILURE;
                        }
                        vec![clean]
                    }
                    Err(err) => {
                        eprintln!("anix-agent bot migrate-v2: {err}");
                        return ExitCode::FAILURE;
                    }
                },
                None => store.list().into_iter().map(|b| b.id).collect(),
            };

            let now = now_unix_secs();
            let mut reports = Vec::with_capacity(target_ids.len());
            let mut had_error = false;
            for bid in target_ids {
                match migrate_single_bot_v2(&store, &sessions_dir, &bid, dry_run, now) {
                    Ok(rep) => reports.push(rep),
                    Err(err) => {
                        had_error = true;
                        eprintln!("anix-agent bot migrate-v2 (`{bid}`): {err}");
                    }
                }
            }

            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({
                        "ok": !had_error,
                        "dry_run": dry_run,
                        "bots": reports,
                    }))
                    .unwrap_or_default()
                );
            } else if reports.is_empty() {
                println!("No bots found to migrate.");
            } else {
                let prefix = if dry_run { "[dry-run] " } else { "" };
                for r in &reports {
                    println!(
                        "{prefix}bot `{}`: changed={} dirs_init={} goals_migrated={} (dropped_timers={}, preserved_timers={}) memory={}B->{}B split={} dag_added={}{}",
                        r.bot_id,
                        r.changed,
                        r.dirs_initialized,
                        r.goals_migrated,
                        r.dropped_legacy_timers,
                        r.preserved_legacy_timers,
                        r.memory_bytes_before,
                        r.memory_bytes_after,
                        r.memory_split_to_legacy,
                        r.dag_nodes_added,
                        r.snapshot_dir
                            .as_deref()
                            .map(|s| format!(" snapshot={s}"))
                            .unwrap_or_default()
                    );
                }
            }
            if had_error {
                ExitCode::FAILURE
            } else {
                ExitCode::SUCCESS
            }
        }
    }
}

#[derive(Debug, Clone, serde::Serialize)]
pub(crate) struct MigrateV2BotReport {
    pub bot_id: String,
    pub dry_run: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub snapshot_dir: Option<String>,
    pub dirs_initialized: bool,
    pub goals_migrated: usize,
    pub dropped_legacy_timers: usize,
    pub preserved_legacy_timers: usize,
    pub memory_bytes_before: usize,
    pub memory_bytes_after: usize,
    pub memory_split_to_legacy: bool,
    pub dag_nodes_added: usize,
    pub changed: bool,
}

/// Split an oversized `MEMORY.md` (`> 8 KB`) losslessly at Markdown `## ` section boundaries
/// (falling back to line boundaries if a single section exceeds the budget). Preserves the
/// document header and any `<!-- PINNED:START -->...<!-- PINNED:END -->` block in `MEMORY.md`
/// (`<= 8 KB`), moving all overflow content with zero bytes lost to `memory/legacy-migrated.md`
/// and appending a clear topic index block.
fn split_memory_md_losslessly(raw: &str) -> Option<(String, String)> {
    use workbench_core::bot_memory::{
        MEMORY_SOFT_BUDGET_BYTES, PINNED_END_MARKER, PINNED_START_MARKER,
    };

    if raw.len() <= MEMORY_SOFT_BUDGET_BYTES {
        return None;
    }

    let index_footer = "\n\n## Topic Index\n- `memory/legacy-migrated.md` — Lossless overflow sections migrated during Personal Bot v2 upgrade (recall via `memory_grep` / `memory_describe`).\n";
    let target_body_budget =
        (7 * 1024usize).min(MEMORY_SOFT_BUDGET_BYTES.saturating_sub(index_footer.len() + 256));

    // 1. Extract optional `<!-- PINNED:START -->...<!-- PINNED:END -->` block verbatim.
    let (pinned_block, rest_without_pinned) =
        if let Some(p_start) = raw.find(PINNED_START_MARKER) {
            let after_start = p_start + PINNED_START_MARKER.len();
            if let Some(rel_end) = raw[after_start..].find(PINNED_END_MARKER) {
                let p_end = after_start + rel_end + PINNED_END_MARKER.len();
                let pinned = raw[p_start..p_end].trim().to_owned();
                let mut rest = String::with_capacity(raw.len() - (p_end - p_start) + 2);
                rest.push_str(raw[..p_start].trim_end());
                let after = raw[p_end..].trim_start_matches('\n');
                if !rest.is_empty() && !after.is_empty() {
                    rest.push_str("\n\n");
                }
                rest.push_str(after);
                (Some(pinned), rest)
            } else {
                (None, raw.to_owned())
            }
        } else {
            (None, raw.to_owned())
        };

    // 2. Partition remaining content into preamble + `## ` Markdown sections.
    let mut preamble = String::new();
    let mut sections: Vec<String> = Vec::new();
    let mut current: Option<String> = None;
    for line in rest_without_pinned.split_inclusive('\n') {
        if line.starts_with("## ") {
            if let Some(sec) = current.take() {
                sections.push(sec);
            }
            current = Some(line.to_owned());
        } else if let Some(ref mut sec) = current {
            sec.push_str(line);
        } else {
            preamble.push_str(line);
        }
    }
    if let Some(sec) = current.take() {
        sections.push(sec);
    }

    // 3. Assemble kept head (title/preamble + pinned anchor block).
    let mut kept_head = String::new();
    let mut overflow_parts: Vec<String> = Vec::new();

    let preamble_trimmed = preamble.trim();
    if !preamble_trimmed.is_empty() {
        let head_budget = target_body_budget / 2;
        if preamble_trimmed.len() <= head_budget {
            kept_head.push_str(preamble_trimmed);
            kept_head.push('\n');
        } else {
            // Keep first `# ` title line in MEMORY.md and move excess preamble lines losslessly.
            let mut lines = preamble_trimmed.lines();
            if let Some(first) = lines.next() {
                kept_head.push_str(first);
                kept_head.push('\n');
            }
            let tail: Vec<&str> = lines.collect();
            if !tail.is_empty() {
                overflow_parts.push(tail.join("\n"));
            }
        }
    }

    if let Some(ref pinned) = pinned_block {
        if !kept_head.is_empty() {
            kept_head.push('\n');
        }
        kept_head.push_str(pinned);
        kept_head.push('\n');
    }

    // 4. Keep as many newest `## ` sections as fit comfortably in `target_body_budget`, moving all
    //    older/overflow `## ` sections (in original order) losslessly into `legacy-migrated.md`.
    let remaining_budget = target_body_budget.saturating_sub(kept_head.len());
    let mut kept_section_flags = vec![false; sections.len()];
    let mut used_for_sections = 0usize;
    for idx in (0..sections.len()).rev() {
        let sec_len = sections[idx].len() + 2;
        if used_for_sections + sec_len <= remaining_budget {
            kept_section_flags[idx] = true;
            used_for_sections += sec_len;
        }
    }

    let mut kept_sections = Vec::new();
    for (idx, sec) in sections.into_iter().enumerate() {
        if kept_section_flags[idx] {
            kept_sections.push(sec.trim().to_owned());
        } else {
            overflow_parts.push(sec.trim().to_owned());
        }
    }

    if overflow_parts.is_empty() {
        return None;
    }

    let mut new_memory = kept_head.trim_end().to_owned();
    for sec in kept_sections {
        if !new_memory.is_empty() {
            new_memory.push_str("\n\n");
        }
        new_memory.push_str(&sec);
    }
    new_memory.push_str(index_footer);

    let mut migrated = String::from("# Legacy Migrated Memory Archive\n\n");
    migrated.push_str(&overflow_parts.join("\n\n"));
    migrated.push('\n');

    Some((new_memory, migrated))
}

pub(crate) fn migrate_single_bot_v2(
    store: &BotStore,
    sessions_dir: &Path,
    bot_id: &str,
    dry_run: bool,
    now_unix: i64,
) -> Result<MigrateV2BotReport, String> {
    let clean_id = validate_bot_id(bot_id)?;
    let spec = store.load(&clean_id)?;

    // 1. Check whether v2 directories (`notes/`, `memory/`, `snapshots/`) need creation.
    let dirs_missing = !store.notes_dir(&clean_id).is_dir()
        || !store.memory_topics_dir(&clean_id).is_dir()
        || !store.snapshots_dir(&clean_id).is_dir();

    // 2. Inspect legacy `goals.json` raw JSON Value for deprecated `linked_timer_id` fields
    //    (strictly isolated inside this migration tool; core `BotGoal` has zero compat crust).
    let goals_path = store.goals_path(&clean_id);
    let mut goals_migrated = 0usize;
    let mut dropped_legacy_timers = 0usize;
    let mut preserved_legacy_timers = 0usize;
    let mut timers_to_cancel: Vec<String> = Vec::new();
    let mut migrated_goals_payload: Option<Vec<BotGoal>> = None;

    if goals_path.is_file()
        && let Ok(raw_goals) = std::fs::read_to_string(&goals_path)
        && let Ok(mut arr) = serde_json::from_str::<Vec<serde_json::Value>>(&raw_goals)
    {
        let pending_timers = store.list_timers(&clean_id);
        let mut any_legacy_field = false;
        let mut converted: Vec<BotGoal> = Vec::with_capacity(arr.len());

        for val in &mut arr {
            if let Some(obj) = val.as_object_mut()
                && let Some(raw_tid_val) = obj.remove("linked_timer_id")
            {
                any_legacy_field = true;
                goals_migrated += 1;
                if let Some(tid) = raw_tid_val
                    .as_str()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    match pending_timers.iter().find(|t| t.id == tid) {
                        Some(t) if t.fire_at_unix.unwrap_or(0) > now_unix => {
                            preserved_legacy_timers += 1;
                            let marker = format!(
                                "[migrated timer {tid} @ {}]",
                                unix_secs_to_rfc3339(t.fire_at_unix.unwrap_or(0))
                            );
                            let existing_note = obj
                                .get("note")
                                .and_then(|v| v.as_str())
                                .unwrap_or("")
                                .trim()
                                .to_owned();
                            if !existing_note.contains(&marker) {
                                let merged = if existing_note.is_empty() {
                                    marker
                                } else {
                                    format!("{existing_note} {marker}")
                                };
                                obj.insert("note".to_owned(), serde_json::Value::String(merged));
                            }
                        }
                        Some(_) => {
                            // Expired legacy timer: cancel & drop.
                            dropped_legacy_timers += 1;
                            timers_to_cancel.push(tid.to_owned());
                        }
                        None => {
                            // Dangling legacy timer ID no longer in scheduled/.
                            dropped_legacy_timers += 1;
                        }
                    }
                }
            }
            if let Ok(goal) = serde_json::from_value::<BotGoal>(val.clone()) {
                converted.push(goal);
            }
        }
        if any_legacy_field {
            migrated_goals_payload = Some(converted);
        }
    }

    // 3. Check `MEMORY.md > 8 KB` lossless split.
    let raw_memory = store.read_memory(&clean_id);
    let memory_bytes_before = raw_memory.len();
    let split_plan = split_memory_md_losslessly(&raw_memory);
    let memory_bytes_after = split_plan
        .as_ref()
        .map(|(kept, _)| kept.len())
        .unwrap_or(memory_bytes_before);
    let memory_split_to_legacy = split_plan.is_some();

    // 4. Plan idempotent `dag.jsonl` backfill across retired `previous_session_ids` ONLY
    //    (never prematurely seal the currently active `spec.session_id`, which `memory_grep`
    //    already searches directly and which gets its final complete DAG node on `rollover`).
    let existing_dag_sids: std::collections::HashSet<String> =
        workbench_core::bot_memory::read_dag_nodes(store, &clean_id)
            .into_iter()
            .filter(|n| n.level == 0)
            .filter_map(|n| n.session_id)
            .collect();
    let active_sid = spec
        .session_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let mut candidate_sids: Vec<String> = Vec::new();
    let mut seen_sids: std::collections::HashSet<String> = std::collections::HashSet::new();
    for prev in &spec.previous_session_ids {
        let p = prev.trim();
        if !p.is_empty() && active_sid != Some(p) && seen_sids.insert(p.to_owned()) {
            candidate_sids.push(p.to_owned());
        }
    }

    let messages = store.list_messages(&clean_id, 500);
    let pending_dag_sids: Vec<String> = candidate_sids
        .into_iter()
        .filter(|sid| {
            if existing_dag_sids.contains(sid) {
                return false;
            }
            let has_tl = workbench_core::bot_memory::locate_session_timeline_path(sessions_dir, sid)
                .map(|p| !workbench_core::workbench::timeline::read_timeline_journal_readonly(&p).is_empty())
                .unwrap_or(false);
            let has_msg = messages
                .iter()
                .any(|m| m.session_id.as_deref() == Some(sid.as_str()));
            has_tl || has_msg
        })
        .collect();

    let needs_file_mutation =
        migrated_goals_payload.is_some() || split_plan.is_some();
    let changed = dirs_missing || needs_file_mutation || !pending_dag_sids.is_empty();

    let mut snapshot_dir_str = None;
    let mut dag_nodes_added = 0usize;

    if dry_run {
        dag_nodes_added = pending_dag_sids.len();
    } else if changed {
        // Ensure 4-tier directories exist.
        store.ensure_bot_layout(&clean_id)?;

        // Back up original `goals.json` & `MEMORY.md` before mutating them.
        if needs_file_mutation {
            let snap_dir = store
                .snapshots_dir(&clean_id)
                .join(format!("pre-v2-{now_unix}"));
            workbench_proto::ensure_dir_0700(&snap_dir)
                .map_err(|e| format!("failed creating pre-v2 snapshot dir: {e}"))?;
            if goals_path.is_file() {
                let _ = std::fs::copy(&goals_path, snap_dir.join("goals.json"));
            }
            let mem_path = store.memory_path(&clean_id);
            if mem_path.is_file() {
                let _ = std::fs::copy(&mem_path, snap_dir.join("MEMORY.md"));
            }
            snapshot_dir_str = Some(snap_dir.display().to_string());
        }

        // Write cleaned v2 `goals.json` & cancel expired legacy timers.
        if let Some(clean_goals) = migrated_goals_payload {
            for tid in timers_to_cancel {
                let _ = store.cancel_timer(&clean_id, &tid);
            }
            let bytes = serde_json::to_vec_pretty(&clean_goals)
                .map_err(|e| format!("failed encoding migrated goals.json: {e}"))?;
            workbench_proto::write_file_atomic_0600(&goals_path, &bytes)
                .map_err(|e| format!("failed saving migrated goals.json: {e}"))?;
        }

        // Losslessly split oversized `MEMORY.md` into `memory/legacy-migrated.md` + slim `MEMORY.md`.
        if let Some((slim_memory, legacy_content)) = split_plan {
            let legacy_path = store
                .memory_topics_dir(&clean_id)
                .join("legacy-migrated.md");
            let final_legacy = if legacy_path.is_file() {
                let existing = std::fs::read_to_string(&legacy_path).unwrap_or_default();
                format!(
                    "{}\n\n---\n\n{}",
                    existing.trim_end(),
                    legacy_content.trim_start()
                )
            } else {
                legacy_content
            };
            workbench_proto::write_file_atomic_0600(&legacy_path, final_legacy.as_bytes())
                .map_err(|e| format!("failed writing memory/legacy-migrated.md: {e}"))?;
            store.write_memory(&clean_id, &slim_memory)?;
        }

        // Populate initial `dag.jsonl` nodes idempotently.
        for sid in pending_dag_sids {
            if let Ok(Some(_)) = workbench_core::bot_memory::record_retired_session_dag_node(
                store,
                sessions_dir,
                &clean_id,
                &sid,
                None,
            ) {
                dag_nodes_added += 1;
            }
        }
    }

    Ok(MigrateV2BotReport {
        bot_id: clean_id,
        dry_run,
        snapshot_dir: snapshot_dir_str,
        dirs_initialized: dirs_missing,
        goals_migrated,
        dropped_legacy_timers,
        preserved_legacy_timers,
        memory_bytes_before,
        memory_bytes_after,
        memory_split_to_legacy,
        dag_nodes_added,
        changed,
    })
}

fn print_memory_grep_human(val: &serde_json::Value) {
    let Some(hits) = val.get("hits").and_then(|v| v.as_array()) else {
        println!("No recall hits.");
        return;
    };
    if hits.is_empty() {
        println!("No recall hits.");
        return;
    }
    for (idx, h) in hits.iter().enumerate() {
        let src = h.get("source").and_then(|v| v.as_str()).unwrap_or("?");
        let score = h.get("score").and_then(|v| v.as_f64()).unwrap_or(0.0);
        let sid = h.get("session_id").and_then(|v| v.as_str());
        let seq = h.get("seq").and_then(|v| v.as_u64());
        let nid = h.get("node_id").and_then(|v| v.as_str());
        let mut loc = src.to_owned();
        if let Some(s) = sid {
            loc.push_str(&format!(" {s}"));
            if let Some(sq) = seq {
                loc.push_str(&format!("#{sq}"));
            }
        } else if let Some(n) = nid {
            loc.push_str(&format!(" ({n})"));
        }
        let snippet = h
            .get("snippet")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .replace('\n', " ");
        println!("{}. [{loc}] (score={score:.2}) {snippet}", idx + 1);
    }
}

fn print_memory_describe_human(val: &serde_json::Value) {
    let kind = val.get("kind").and_then(|v| v.as_str()).unwrap_or("unknown");
    let target = val.get("target").and_then(|v| v.as_str()).unwrap_or("");
    println!("[{kind}] {target}");
    if let Some(node) = val.get("node").filter(|v| !v.is_null()) {
        println!(
            "  title: {}",
            node.get("title").and_then(|v| v.as_str()).unwrap_or("")
        );
        println!(
            "  summary: {}",
            node.get("summary").and_then(|v| v.as_str()).unwrap_or("")
        );
        if let Some(sid) = node.get("session_id").and_then(|v| v.as_str()) {
            let s0 = node.get("seq_start").and_then(|v| v.as_u64()).unwrap_or(0);
            let s1 = node.get("seq_end").and_then(|v| v.as_u64()).unwrap_or(0);
            println!("  session: {sid} (seq {s0}..={s1})");
        }
    }
    if let Some(headings) = val.get("headings").and_then(|v| v.as_array())
        && !headings.is_empty()
    {
        println!("  headings:");
        for h in headings {
            if let Some(s) = h.as_str() {
                println!("    {s}");
            }
        }
    }
    if let Some(preview) = val.get("preview").and_then(|v| v.as_str()) {
        println!("\n{preview}");
    }
}

fn print_memory_expand_human(val: &serde_json::Value) {
    let sid = val.get("session_id").and_then(|v| v.as_str()).unwrap_or("");
    println!("=== Timeline {sid} ===");
    if let Some(items) = val.get("items").and_then(|v| v.as_array()) {
        for it in items {
            let seq = it.get("seq").and_then(|v| v.as_u64()).unwrap_or(0);
            let kind = it.get("kind").and_then(|v| v.as_str()).unwrap_or("");
            let ts = it.get("ts").and_then(|v| v.as_str()).unwrap_or("");
            let text = it.get("text").and_then(|v| v.as_str()).unwrap_or("");
            println!("#{seq} [{kind}] {ts}\n{text}\n");
        }
    }
    if let Some(next_seq) = val.get("next_seq").and_then(|v| v.as_u64()) {
        println!("(truncated; next_seq={next_seq})");
    }
}

pub fn run_trigger(args: TriggerCliArgs) -> ExitCode {
    let cfg_path = default_triggers_config_path();
    match args.action {
        TriggerAction::Ls { target, json } => {
            let cfg = load_workflows_config(&cfg_path).unwrap_or_default();
            let filter = target.as_deref().map(|s| s.trim().to_ascii_lowercase());
            let entries: Vec<(&String, &WorkflowTriggerEntry)> = cfg
                .workflows
                .iter()
                .filter(|(_, e)| match filter.as_deref() {
                    Some("bot") => e.is_bot_target(),
                    Some("workflow") => !e.is_bot_target(),
                    _ => true,
                })
                .collect();
            if json {
                let items: Vec<serde_json::Value> = entries
                    .iter()
                    .map(|(n, e)| serde_json::json!({ "name": n, "entry": e }))
                    .collect();
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({
                        "config_path": cfg_path,
                        "triggers": items,
                    }))
                    .unwrap_or_default()
                );
            } else if entries.is_empty() {
                println!("No centralized triggers configured ({}).", cfg_path.display());
            } else {
                for (name, e) in entries {
                    let target_desc = match e.effective_target() {
                        Ok(TriggerTarget::Bot { bot_id, .. }) => format!("bot:{bot_id}"),
                        Ok(TriggerTarget::BotSay { bot_id, .. }) => format!("bot-say:{bot_id}"),
                        Ok(TriggerTarget::Workflow { path, .. }) => {
                            format!("wf:{}", path.display())
                        }
                        Err(_) => "invalid".to_owned(),
                    };
                    let mut sources = Vec::new();
                    if let Some(ref c) = e.schedule {
                        sources.push(format!("cron({c})"));
                    }
                    if let Some(ts) = e.fire_at_unix {
                        sources.push(format!("once({})", unix_secs_to_rfc3339(ts)));
                    }
                    if let Some(ref w) = e.webhook {
                        sources.push(format!("webhook(/api/hooks/{})", w.slug));
                    }
                    if let Some(ref s) = e.store {
                        sources.push(format!(
                            "store({}{})",
                            s.namespace,
                            s.key_prefix
                                .as_deref()
                                .map(|p| format!(":{p}"))
                                .unwrap_or_default()
                        ));
                    }
                    if e.hive.is_some() {
                        sources.push("hive".to_owned());
                    }
                    println!(
                        "{:<20} {:<8} -> {:<24} [{}]",
                        name,
                        if e.enabled { "enabled" } else { "disabled" },
                        target_desc,
                        sources.join(", ")
                    );
                }
            }
            ExitCode::SUCCESS
        }
        TriggerAction::Add(add_args) => {
            let TriggerAddArgs {
                name,
                bot,
                bot_say,
                workflow,
                prompt,
                text,
                file,
                title,
                level,
                goal,
                silent,
                if_goal_open,
                cron,
                after,
                at,
                webhook_slug,
                store,
                hive_allow,
                concurrency,
                json,
            } = *add_args;
            if let Err(err) = ensure_local_human_admin_cli() {
                eprintln!("anix-agent trigger add: {err}");
                return ExitCode::FAILURE;
            }
            let clean_name = match anix_workflow::validate_step_key(&name) {
                Ok(n) => n,
                Err(err) => {
                    eprintln!("anix-agent trigger add: invalid name: {err}");
                    return ExitCode::FAILURE;
                }
            };
            if let Some(ref c) = cron
                && let Err(err) = CronExpr::parse(c)
            {
                eprintln!("anix-agent trigger add: {err}");
                return ExitCode::FAILURE;
            }
            let fire_at_unix = match (after, at) {
                (Some(dur), _) => match parse_duration_secs(&dur) {
                    Ok(s) => Some(now_unix_secs().saturating_add(s as i64)),
                    Err(err) => {
                        eprintln!("anix-agent trigger add: {err}");
                        return ExitCode::FAILURE;
                    }
                },
                (None, Some(ts)) => Some(ts),
                (None, None) => None,
            };
            let conc = match ConcurrencyPolicy::parse_str(&concurrency) {
                Ok(c) => c,
                Err(err) => {
                    eprintln!("anix-agent trigger add: {err}");
                    return ExitCode::FAILURE;
                }
            };
            let (wf_path, wf_cwd, target) = if let Some(raw_bot) = bot {
                let bot_id = match validate_bot_id(&raw_bot) {
                    Ok(v) => v,
                    Err(err) => {
                        eprintln!("anix-agent trigger add: {err}");
                        return ExitCode::FAILURE;
                    }
                };
                if BotStore::open_default().load(&bot_id).is_err() {
                    eprintln!("anix-agent trigger add: bot `{bot_id}` does not exist");
                    return ExitCode::FAILURE;
                }
                (
                    PathBuf::new(),
                    None,
                    Some(TriggerTarget::Bot { bot_id, prompt }),
                )
            } else if let Some(raw_bot_say) = bot_say {
                let bot_id = match validate_bot_id(&raw_bot_say) {
                    Ok(v) => v,
                    Err(err) => {
                        eprintln!("anix-agent trigger add: {err}");
                        return ExitCode::FAILURE;
                    }
                };
                if BotStore::open_default().load(&bot_id).is_err() {
                    eprintln!("anix-agent trigger add: bot `{bot_id}` does not exist");
                    return ExitCode::FAILURE;
                }
                let say_text = text
                    .unwrap_or(prompt)
                    .trim_end_matches(['\r', '\n'])
                    .to_owned();
                if say_text.trim().is_empty() && file.is_none() {
                    eprintln!(
                        "anix-agent trigger add: `--bot-say` requires `--text <msg>` or `--file <path>`"
                    );
                    return ExitCode::FAILURE;
                }
                (
                    PathBuf::new(),
                    None,
                    Some(TriggerTarget::BotSay {
                        bot_id,
                        text: say_text,
                        file,
                        title: normalize_opt_str(title),
                        level: normalize_opt_str(level).map(|l| normalize_outbox_level(&l).to_owned()),
                        goal_id: normalize_opt_str(goal),
                        silent,
                        if_goal_open: normalize_opt_str(if_goal_open),
                    }),
                )
            } else if let Some(raw_wf) = workflow {
                let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
                let discovered = match resolve_workflow_target(&raw_wf, &cwd) {
                    Ok(d) => d,
                    Err(err) => {
                        eprintln!("anix-agent trigger add: {err}");
                        return ExitCode::FAILURE;
                    }
                };
                let canonical = std::fs::canonicalize(&discovered.path).unwrap_or(discovered.path);
                (
                    canonical.clone(),
                    Some(cwd.clone()),
                    Some(TriggerTarget::Workflow {
                        path: canonical,
                        cwd: Some(cwd),
                    }),
                )
            } else {
                eprintln!("anix-agent trigger add: specify `--bot <id>`, `--bot-say <id>`, or `--workflow <path>`");
                return ExitCode::FAILURE;
            };

            let mut generated_secret = None;
            let webhook = match webhook_slug {
                Some(raw_slug) => match validate_webhook_slug(&raw_slug) {
                    Ok(slug) => {
                        let secret = generate_webhook_secret();
                        generated_secret = Some(secret.clone());
                        Some(WebhookTriggerSpec { slug, secret })
                    }
                    Err(err) => {
                        eprintln!("anix-agent trigger add: {err}");
                        return ExitCode::FAILURE;
                    }
                },
                None => None,
            };
            let store_spec = match store {
                Some(raw) => match parse_store_trigger_arg(&raw, false, false) {
                    Ok(s) => Some(s),
                    Err(err) => {
                        eprintln!("anix-agent trigger add: {err}");
                        return ExitCode::FAILURE;
                    }
                },
                None => None,
            };
            let hive = if hive_allow.is_empty() {
                None
            } else {
                Some(HiveTriggerSpec {
                    allow: hive_allow,
                    max_policy: None,
                })
            };

            let mut cfg = load_workflows_config(&cfg_path).unwrap_or_default();
            let entry = WorkflowTriggerEntry {
                path: wf_path,
                cwd: wf_cwd,
                target,
                enabled: true,
                schedule: cron,
                fire_at_unix,
                fired_at_unix: None,
                concurrency: conc,
                missed_trigger: MissedTriggerPolicy::Skip,
                webhook,
                hive,
                store: store_spec,
                default_inputs: BTreeMap::new(),
                max_policy: None,
            };
            cfg.workflows.insert(clean_name.clone(), entry.clone());
            if let Err(err) = save_workflows_config(&cfg_path, &cfg) {
                eprintln!("anix-agent trigger add: {err}");
                return ExitCode::FAILURE;
            }
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({
                        "ok": true,
                        "name": clean_name,
                        "entry": entry,
                        "webhook_secret": generated_secret,
                    }))
                    .unwrap_or_default()
                );
            } else {
                println!("Saved trigger `{clean_name}` in {}.", cfg_path.display());
                if let Some(sec) = generated_secret {
                    println!("Webhook secret (save once): {sec}");
                }
            }
            ExitCode::SUCCESS
        }
        TriggerAction::Rm { name, json } => {
            if let Err(err) = ensure_local_human_admin_cli() {
                eprintln!("anix-agent trigger rm: {err}");
                return ExitCode::FAILURE;
            }
            let mut cfg = load_workflows_config(&cfg_path).unwrap_or_default();
            if cfg.workflows.remove(name.trim()).is_none() {
                eprintln!("anix-agent trigger rm: trigger `{name}` not found");
                return ExitCode::FAILURE;
            }
            if let Err(err) = save_workflows_config(&cfg_path, &cfg) {
                eprintln!("anix-agent trigger rm: {err}");
                return ExitCode::FAILURE;
            }
            if json {
                println!("{}", serde_json::json!({ "ok": true, "name": name, "removed": true }));
            } else {
                println!("Removed trigger `{name}`.");
            }
            ExitCode::SUCCESS
        }
        TriggerAction::Enable { ref name } | TriggerAction::Disable { ref name } => {
            if let Err(err) = ensure_local_human_admin_cli() {
                eprintln!("anix-agent trigger: {err}");
                return ExitCode::FAILURE;
            }
            let enable = matches!(args.action, TriggerAction::Enable { .. });
            let mut cfg = load_workflows_config(&cfg_path).unwrap_or_default();
            let Some(entry) = cfg.workflows.get_mut(name.trim()) else {
                eprintln!("anix-agent trigger: `{name}` not found");
                return ExitCode::FAILURE;
            };
            entry.enabled = enable;
            if enable && entry.fire_at_unix.is_some() {
                entry.fired_at_unix = None;
            }
            if let Err(err) = save_workflows_config(&cfg_path, &cfg) {
                eprintln!("anix-agent trigger: {err}");
                return ExitCode::FAILURE;
            }
            println!(
                "{} trigger `{name}`.",
                if enable { "Enabled" } else { "Disabled" }
            );
            ExitCode::SUCCESS
        }
        TriggerAction::Run { name, json } => {
            if let Err(err) = ensure_local_human_admin_cli() {
                eprintln!("anix-agent trigger run: {err}");
                return ExitCode::FAILURE;
            }
            let clean = name.trim();
            if let Some(resp) = try_local_ipc_post(
                &format!("/api/triggers/{clean}/run"),
                &serde_json::json!({}),
            ) {
                if json {
                    println!("{}", serde_json::to_string_pretty(&resp).unwrap_or_default());
                } else {
                    println!(
                        "Triggered `{clean}` (target={}, status={}).",
                        resp["target_kind"].as_str().unwrap_or("unknown"),
                        resp["status"].as_str().unwrap_or("ok")
                    );
                }
                return ExitCode::SUCCESS;
            }
            eprintln!(
                "anix-agent trigger run: local anix-agent daemon is not reachable on host.web.sock"
            );
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[derive(Debug, Parser)]
    struct TestBotCli {
        #[command(flatten)]
        bot: BotCliArgs,
    }

    #[test]
    fn bot_send_cli_parses_all_routing_intent_delivery_and_wait_flags() {
        let parsed = TestBotCli::try_parse_from([
            "bot",
            "send",
            "--node",
            "debian-dev",
            "--intent",
            "request",
            "--steer",
            "--wait",
            "45",
            "--json",
            "anix-agent",
            "run",
            "status",
            "check",
        ])
        .expect("parse full bot send");
        match parsed.bot.action {
            BotAction::Send {
                node,
                intent,
                in_reply_to,
                steer,
                queue,
                wait,
                json,
                bot_id,
                message,
                ..
            } => {
                assert_eq!(node.as_deref(), Some("debian-dev"));
                assert_eq!(intent.as_deref(), Some("request"));
                assert!(in_reply_to.is_none());
                assert!(steer);
                assert!(!queue);
                assert_eq!(wait, Some(45));
                assert!(json);
                assert_eq!(bot_id, "anix-agent");
                assert_eq!(message, vec!["run", "status", "check"]);
            }
            other => panic!("unexpected action: {other:?}"),
        }

        // Bare `--wait` after positional args defaults to 120s; `--queue` & `--in-reply-to` parse cleanly.
        let reply = TestBotCli::try_parse_from([
            "bot",
            "send",
            "--intent",
            "reply",
            "--in-reply-to",
            "pm_abc123",
            "--queue",
            "debian-dev/bot:ops",
            "all green",
            "--wait",
        ])
        .expect("parse reply bot send");
        match reply.bot.action {
            BotAction::Send {
                intent,
                in_reply_to,
                steer,
                queue,
                wait,
                bot_id,
                message,
                ..
            } => {
                assert_eq!(intent.as_deref(), Some("reply"));
                assert_eq!(in_reply_to.as_deref(), Some("pm_abc123"));
                assert!(!steer);
                assert!(queue);
                assert_eq!(wait, Some(120));
                assert_eq!(bot_id, "debian-dev/bot:ops");
                assert_eq!(message, vec!["all green"]);
            }
            other => panic!("unexpected action: {other:?}"),
        }

        // `--steer` and `--queue` are mutually exclusive.
        assert!(
            TestBotCli::try_parse_from([
                "bot",
                "send",
                "--steer",
                "--queue",
                "anix-agent",
                "hi",
            ])
            .is_err()
        );
    }

    #[test]
    fn bot_create_cli_persists_effort_and_acp_mode_and_roundtrips_via_store_load() {
        let parsed = TestBotCli::try_parse_from([
            "bot",
            "create",
            "h100",
            "--name",
            "H100 Trainer",
            "--acp",
            "agy",
            "--effort",
            "xhigh",
            "--acp-mode",
            "bypassPermissions",
            "--policy",
            "auto",
        ])
        .expect("parse bot create with effort and acp-mode");

        let dir = std::env::temp_dir().join(format!(
            "anix-bot-cli-create-{}",
            uuid::Uuid::new_v4().simple()
        ));
        let store = BotStore::open(dir.clone());

        match parsed.bot.action {
            BotAction::Create {
                id,
                name,
                description,
                instructions,
                acp_profile,
                model,
                provider,
                effort,
                cwd,
                policy,
                acp_mode,
                session_mode,
                export,
                idle_sleep_secs,
                ..
            } => {
                let saved = create_bot_in_store(
                    &store,
                    CreateBotCliParams {
                        id,
                        name,
                        description,
                        instructions,
                        acp_profile,
                        model,
                        provider,
                        effort,
                        cwd,
                        policy,
                        acp_mode,
                        session_mode,
                        export,
                        idle_sleep_secs,
                    },
                )
                .expect("create_bot_in_store");
                assert_eq!(saved.id, "h100");
                assert_eq!(saved.binding.acp_profile.as_deref(), Some("agy"));
                assert_eq!(saved.binding.effort.as_deref(), Some("xhigh"));
                assert_eq!(
                    saved.binding.acp_mode.as_deref(),
                    Some("bypassPermissions")
                );

                // Reload directly from serialized `bot.toml` on disk and confirm 100% parity.
                let reloaded = store.load("h100").expect("reload bot.toml");
                assert_eq!(reloaded.binding.acp_profile.as_deref(), Some("agy"));
                assert_eq!(reloaded.binding.effort.as_deref(), Some("xhigh"));
                assert_eq!(
                    reloaded.binding.acp_mode.as_deref(),
                    Some("bypassPermissions")
                );
                assert!(store.scan_invalid_configs().is_empty());
            }
            other => panic!("unexpected action: {other:?}"),
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn resolve_cli_message_input_covers_inline_pipe_stdin_file_guards_and_markdown_indent() {
        // 1. Positional inline text (preserves leading Markdown indentation, strips trailing CRLF)
        let inline = resolve_cli_message_input_from_reader(
            Some("  - nested item\n    code line\r\n\n".to_owned()),
            false,
            None,
            1024,
            true,
            std::io::empty(),
        )
        .expect("inline markdown");
        assert_eq!(inline, "  - nested item\n    code line");

        // 2. Explicit `-` positional sentinel reads from stdin even when TTY is true
        let dash = resolve_cli_message_input_from_reader(
            Some("-".to_owned()),
            false,
            None,
            1024,
            true,
            "    indented block\nline 2\r\n".as_bytes(),
        )
        .expect("dash stdin");
        assert_eq!(dash, "    indented block\nline 2");

        // 3. Explicit `--stdin` reads from stdin (and `--stdin` + `-` is allowed cleanly)
        let flag_stdin = resolve_cli_message_input_from_reader(
            None,
            true,
            None,
            1024,
            true,
            "hello via --stdin\n".as_bytes(),
        )
        .expect("--stdin");
        assert_eq!(flag_stdin, "hello via --stdin");

        let flag_and_dash = resolve_cli_message_input_from_reader(
            Some("-".to_owned()),
            true,
            None,
            1024,
            true,
            "both --stdin and -\n".as_bytes(),
        )
        .expect("--stdin + -");
        assert_eq!(flag_and_dash, "both --stdin and -");

        // 4. Non-TTY piped stdin automatically reads when inline argument is omitted
        let piped = resolve_cli_message_input_from_reader(
            None,
            false,
            None,
            1024,
            false,
            "  Summary:\n  - A\n  - B\n".as_bytes(),
        )
        .expect("piped stdin");
        assert_eq!(piped, "  Summary:\n  - A\n  - B");

        // 5. Interactive TTY with no input fails with helpful usage guidance
        let tty_missing = resolve_cli_message_input_from_reader(
            None,
            false,
            None,
            1024,
            true,
            std::io::empty(),
        )
        .expect_err("tty missing input");
        assert!(tty_missing.contains("--file") && tty_missing.contains("--stdin"));

        // 6. `--file` reads UTF-8 file, preserves leading indentation, enforces max_bytes
        let tmp_dir = std::env::temp_dir().join(format!(
            "anix-cli-pipe-test-{}",
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&tmp_dir).unwrap();
        let ok_file = tmp_dir.join("card.md");
        std::fs::write(&ok_file, "  # Header\n\n    indented()\r\n").unwrap();
        let from_file = resolve_cli_message_input_from_reader(
            None,
            false,
            Some(&ok_file),
            1024,
            true,
            std::io::empty(),
        )
        .expect("--file read");
        assert_eq!(from_file, "  # Header\n\n    indented()");

        let huge_file = tmp_dir.join("huge.txt");
        std::fs::write(&huge_file, "x".repeat(200)).unwrap();
        let too_big_file = resolve_cli_message_input_from_reader(
            None,
            false,
            Some(&huge_file),
            128,
            true,
            std::io::empty(),
        )
        .expect_err("oversized file");
        assert!(too_big_file.contains("exceeds maximum"));

        let too_big_pipe = resolve_cli_message_input_from_reader(
            None,
            false,
            None,
            64,
            false,
            "a".repeat(65).as_bytes(),
        )
        .expect_err("oversized pipe");
        assert!(too_big_pipe.contains("exceeds maximum"));

        // 7. Mutual exclusion guards
        assert!(
            resolve_cli_message_input_from_reader(
                Some("inline".to_owned()),
                false,
                Some(&ok_file),
                1024,
                true,
                std::io::empty(),
            )
            .is_err()
        );
        assert!(
            resolve_cli_message_input_from_reader(
                None,
                true,
                Some(&ok_file),
                1024,
                true,
                std::io::empty(),
            )
            .is_err()
        );
        assert!(
            resolve_cli_message_input_from_reader(
                Some("-".to_owned()),
                false,
                Some(&ok_file),
                1024,
                true,
                std::io::empty(),
            )
            .is_err()
        );
        assert!(
            resolve_cli_message_input_from_reader(
                Some("inline".to_owned()),
                true,
                None,
                1024,
                true,
                std::io::empty(),
            )
            .is_err()
        );

        // 8. Empty / whitespace-only input is rejected
        assert!(
            resolve_cli_message_input_from_reader(
                None,
                false,
                None,
                1024,
                false,
                "   \r\n\t\n".as_bytes(),
            )
            .is_err()
        );
        assert!(
            resolve_cli_message_input_from_reader(
                Some("   \n".to_owned()),
                false,
                None,
                1024,
                true,
                std::io::empty(),
            )
            .is_err()
        );

        let _ = std::fs::remove_dir_all(&tmp_dir);
    }

    #[test]
    fn bot_cli_pipe_flags_parse_across_say_send_notify_and_schedule() {
        // `bot say`: pipe (no positional), `-`, `--stdin`, `-f`
        let say_pipe = TestBotCli::try_parse_from(["bot", "say", "biz"]).expect("say pipe");
        assert!(matches!(
            say_pipe.bot.action,
            BotAction::Say {
                ref id,
                stdin: false,
                file: None,
                message: None,
                ..
            } if id == "biz"
        ));
        let say_dash = TestBotCli::try_parse_from(["bot", "say", "biz", "-"]).expect("say dash");
        assert!(matches!(
            say_dash.bot.action,
            BotAction::Say { ref message, .. } if message.as_deref() == Some("-")
        ));
        let say_file = TestBotCli::try_parse_from(["bot", "say", "biz", "-f", "/tmp/report.md"])
            .expect("say -f");
        assert!(matches!(
            say_file.bot.action,
            BotAction::Say { ref file, .. } if file.as_deref() == Some(Path::new("/tmp/report.md"))
        ));

        // `bot send`: pipe (0 positional), `-`, `--file`, `--stdin`
        let send_pipe = TestBotCli::try_parse_from(["bot", "send", "biz"]).expect("send pipe");
        assert!(matches!(
            send_pipe.bot.action,
            BotAction::Send { ref bot_id, ref message, .. } if bot_id == "biz" && message.is_empty()
        ));
        let send_dash =
            TestBotCli::try_parse_from(["bot", "send", "biz", "-"]).expect("send dash");
        assert!(matches!(
            send_dash.bot.action,
            BotAction::Send { ref message, .. } if join_send_inline_args(message.clone()).as_deref() == Some("-")
        ));
        let send_file = TestBotCli::try_parse_from([
            "bot",
            "send",
            "biz",
            "--file",
            "/tmp/msg.md",
            "--wait",
        ])
        .expect("send --file");
        assert!(matches!(
            send_file.bot.action,
            BotAction::Send { ref file, wait: Some(120), ref bot_id, .. }
                if file.as_deref() == Some(Path::new("/tmp/msg.md")) && bot_id == "biz"
        ));

        // `bot notify`: pipe & `--stdin`
        let notify_stdin =
            TestBotCli::try_parse_from(["bot", "notify", "biz", "--stdin", "--title", "Alert"])
                .expect("notify --stdin");
        assert!(matches!(
            notify_stdin.bot.action,
            BotAction::Notify { stdin: true, message: None, .. }
        ));

        // `bot schedule`: pipe & `--file`
        let sched_pipe =
            TestBotCli::try_parse_from(["bot", "schedule", "biz", "--in", "15m"])
                .expect("schedule pipe");
        assert!(matches!(
            sched_pipe.bot.action,
            BotAction::Schedule { prompt: None, file: None, stdin: false, .. }
        ));
        let sched_file = TestBotCli::try_parse_from([
            "bot",
            "schedule",
            "biz",
            "--at",
            "1800000000",
            "-f",
            "/tmp/p.md",
        ])
        .expect("schedule -f");
        assert!(matches!(
            sched_file.bot.action,
            BotAction::Schedule { ref file, at: Some(1800000000), .. }
                if file.as_deref() == Some(Path::new("/tmp/p.md"))
        ));

        // `bot schedule --say` & `--say-file` deterministic flags
        let sched_say = TestBotCli::try_parse_from([
            "bot",
            "schedule",
            "biz",
            "--in",
            "10m",
            "--say",
            "--title",
            "Reminder",
            "--level",
            "interrupt",
            "--goal",
            "g_1",
            "--if-goal-open",
            "g_1",
            "--also-wake",
            "Check follow-up",
            "Standup starts now!",
        ])
        .expect("schedule --say");
        assert!(matches!(
            sched_say.bot.action,
            BotAction::Schedule {
                say: true,
                say_file: None,
                ref title,
                ref level,
                ref goal,
                ref if_goal_open,
                ref also_wake,
                ref prompt,
                ..
            } if title.as_deref() == Some("Reminder")
                && level == "interrupt"
                && goal.as_deref() == Some("g_1")
                && if_goal_open.as_deref() == Some("g_1")
                && also_wake.as_deref() == Some("Check follow-up")
                && prompt.as_deref() == Some("Standup starts now!")
        ));

        let sched_say_file = TestBotCli::try_parse_from([
            "bot",
            "schedule",
            "biz",
            "--in",
            "5m",
            "--say-file",
            "reports/brief.md",
            "--silent",
        ])
        .expect("schedule --say-file");
        assert!(matches!(
            sched_say_file.bot.action,
            BotAction::Schedule {
                say: false,
                ref say_file,
                silent: true,
                ..
            } if say_file.as_deref() == Some(Path::new("reports/brief.md"))
        ));

        // `--say` and `--say-file` are mutually exclusive
        assert!(
            TestBotCli::try_parse_from([
                "bot",
                "schedule",
                "biz",
                "--in",
                "5m",
                "--say",
                "--say-file",
                "a.md",
                "hi",
            ])
            .is_err()
        );

        // `trigger add --bot-say` flags
        #[derive(Debug, Parser)]
        struct TestTriggerCli {
            #[command(flatten)]
            trig: TriggerCliArgs,
        }
        let trig_say = TestTriggerCli::try_parse_from([
            "trigger",
            "add",
            "morning-card",
            "--bot-say",
            "biz",
            "--cron",
            "0 9 * * *",
            "--text",
            "Good morning!",
            "--title",
            "Daily",
            "--level",
            "ambient",
            "--if-goal-open",
            "g_daily",
        ])
        .expect("trigger add --bot-say");
        match trig_say.trig.action {
            TriggerAction::Add(a) => {
                assert_eq!(a.name, "morning-card");
                assert_eq!(a.bot_say.as_deref(), Some("biz"));
                assert_eq!(a.text.as_deref(), Some("Good morning!"));
                assert_eq!(a.title.as_deref(), Some("Daily"));
                assert_eq!(a.level.as_deref(), Some("ambient"));
                assert_eq!(a.if_goal_open.as_deref(), Some("g_daily"));
            }
            other => panic!("unexpected trigger action: {other:?}"),
        }
        assert!(
            TestTriggerCli::try_parse_from([
                "trigger",
                "add",
                "conflict",
                "--bot",
                "biz",
                "--bot-say",
                "biz",
            ])
            .is_err()
        );
    }

    #[test]
    fn bot_v2_goal_say_and_recall_cli_flags_parse_cleanly() {
        use clap::Parser;
        #[derive(Debug, Parser)]
        struct TestBotCli {
            #[command(flatten)]
            bot: BotCliArgs,
        }

        let say_done = TestBotCli::try_parse_from([
            "bot",
            "say",
            "chief",
            "--done-goal",
            "g_abc123",
            "Shipped v2!",
        ])
        .expect("say --done-goal");
        assert!(matches!(
            say_done.bot.action,
            BotAction::Say {
                ref done_goal,
                ref message,
                ..
            } if done_goal.as_deref() == Some("g_abc123") && message.as_deref() == Some("Shipped v2!")
        ));

        let g_watch = TestBotCli::try_parse_from([
            "bot",
            "goal",
            "add",
            "chief",
            "Watch CI",
            "--watch-cmd",
            "gh run view 1",
            "--every",
            "30s",
            "--timeout",
            "2h",
            "--trigger",
            "match:PASS",
        ])
        .expect("goal add --watch-cmd");
        match g_watch.bot.action {
            BotAction::Goal {
                action:
                    BotGoalAction::Add {
                        watch_cmd,
                        every,
                        timeout,
                        trigger,
                        ..
                    },
            } => {
                assert_eq!(watch_cmd.as_deref(), Some("gh run view 1"));
                assert_eq!(every, "30s");
                assert_eq!(timeout, "2h");
                assert_eq!(trigger, "match:PASS");
            }
            other => panic!("unexpected action: {other:?}"),
        }

        let g_upd = TestBotCli::try_parse_from([
            "bot",
            "goal",
            "update",
            "chief",
            "g_abc123",
            "--clear-wake",
            "--status",
            "parked",
        ])
        .expect("goal update --clear-wake --status parked");
        assert!(matches!(
            g_upd.bot.action,
            BotAction::Goal {
                action: BotGoalAction::Update {
                    clear_wake: true,
                    ref status,
                    ..
                }
            } if status.as_deref() == Some("parked")
        ));

        let recall = TestBotCli::try_parse_from([
            "bot",
            "recall",
            "chief",
            "feishu key",
            "--scope",
            "timeline",
            "--days",
            "7",
        ])
        .expect("bot recall");
        assert!(matches!(
            recall.bot.action,
            BotAction::Recall {
                ref query,
                ref scope,
                days: Some(7),
                ..
            } if query.as_deref() == Some("feishu key") && scope.as_deref() == Some("timeline")
        ));

        let drm = TestBotCli::try_parse_from([
            "bot",
            "dream",
            "chief",
            "--mode",
            "deep",
            "--dry-run",
            "--json",
        ])
        .expect("bot dream");
        assert!(matches!(
            drm.bot.action,
            BotAction::Dream {
                ref id,
                ref mode,
                dry_run: true,
                json: true,
            } if id == "chief" && mode == "deep"
        ));

        let mig = TestBotCli::try_parse_from([
            "bot",
            "migrate-v2",
            "--dry-run",
            "--bot",
            "chief",
            "--json",
        ])
        .expect("bot migrate-v2");
        assert!(matches!(
            mig.bot.action,
            BotAction::MigrateV2 {
                dry_run: true,
                ref bot,
                json: true,
            } if bot.as_deref() == Some("chief")
        ));
    }

    #[test]
    fn bot_migrate_v2_splits_18kb_memory_losslessly_cleans_legacy_goals_and_is_idempotent() {
        let tmp = std::env::temp_dir().join(format!(
            "anix-migrate-v2-test-{}",
            uuid::Uuid::new_v4().simple()
        ));
        let bots_dir = tmp.join("bots");
        let sessions_dir = tmp.join("sessions");
        std::fs::create_dir_all(&bots_dir).unwrap();
        std::fs::create_dir_all(&sessions_dir).unwrap();
        let store = BotStore::open(bots_dir.clone());

        let mut bot = BotSpec::new("legacy-chief", "Legacy Chief").unwrap();
        bot.previous_session_ids = vec!["s-old-1".to_owned()];
        bot.session_id = Some("s-cur-2".to_owned());
        store.save(&bot).unwrap();

        let now = now_unix_secs();
        let expired_timer = store
            .schedule_timer("legacy-chief", now + 30, "old check".into(), "bot".into())
            .unwrap();
        let future_timer = store
            .schedule_timer(
                "legacy-chief",
                now + 7200,
                "valid future check".into(),
                "bot".into(),
            )
            .unwrap();
        // Evaluate migration at `eval_now = now + 60` so `expired_timer` (+30s) is expired
        // while `future_timer` (+7200s) is still pending in the future!
        let eval_now = now + 60;

        // Write legacy goals.json containing raw `linked_timer_id` fields (dangling, expired, valid).
        let legacy_goals = serde_json::json!([
            {
                "id": "g_dangling",
                "title": "Dangling timer goal",
                "desired_state": "",
                "status": "active",
                "note": "Initial",
                "linked_timer_id": "ev_missing_999",
                "created_at_unix": now - 1000,
                "updated_at_unix": now - 500
            },
            {
                "id": "g_expired",
                "title": "Expired timer goal",
                "desired_state": "",
                "status": "waiting",
                "note": "",
                "linked_timer_id": expired_timer.id,
                "created_at_unix": now - 2000,
                "updated_at_unix": now - 1000
            },
            {
                "id": "g_future",
                "title": "Valid future timer goal",
                "desired_state": "",
                "status": "waiting",
                "note": "Waiting on finance",
                "linked_timer_id": future_timer.id,
                "created_at_unix": now - 300,
                "updated_at_unix": now - 100
            }
        ]);
        std::fs::write(
            store.goals_path("legacy-chief"),
            serde_json::to_vec_pretty(&legacy_goals).unwrap(),
        )
        .unwrap();

        // Build an ~18 KB MEMORY.md with PINNED anchors + 12 distinct `## Section N` blocks.
        let mut big_mem = String::from(
            "# Legacy Chief Memory\n\n<!-- PINNED:START -->\n- Golden Rule: never restart PID 7006\n<!-- PINNED:END -->\n\n",
        );
        for i in 1..=12 {
            big_mem.push_str(&format!(
                "## Section {i:02}\nUnique marker SEC_TOKEN_{i:02}: {}\n\n",
                "Historical engineering detail for lossless migration verification. ".repeat(22)
            ));
        }
        assert!(
            big_mem.len() > 17_000,
            "fixture MEMORY.md should be ~18 KB, got {}",
            big_mem.len()
        );
        store.write_memory("legacy-chief", &big_mem).unwrap();

        // Seed two session timelines (`s-old-1` and `s-cur-2`).
        for (sid, msg) in [
            ("s-old-1", "Migrated old session discussion about proxy pool."),
            ("s-cur-2", "Current session discussion about Goal Engine v2."),
        ] {
            let sdir = sessions_dir.join("proj").join(sid);
            std::fs::create_dir_all(&sdir).unwrap();
            let item = workbench_proto::TimelineItem {
                id: format!("it-{sid}"),
                seq: 1,
                ts: "2026-12-29T10:00:00Z".to_owned(),
                kind: workbench_proto::TimelineItemKind::UserMessage {
                    worker_id: "main".to_owned(),
                    text: msg.to_owned(),
                    origin: None,
                    steering: false,
                    media: Vec::new(),
                    sender: None,
                },
            };
            let patch = workbench_proto::TimelinePatch::Append { item };
            std::fs::write(
                sdir.join("timeline.jsonl"),
                format!("{}\n", serde_json::to_string(&patch).unwrap()),
            )
            .unwrap();
        }

        // Simulate pre-v2 layout without notes/memory/snapshots directories (after legacy fixture writes).
        let _ = std::fs::remove_dir_all(store.notes_dir("legacy-chief"));
        let _ = std::fs::remove_dir_all(store.memory_topics_dir("legacy-chief"));
        let _ = std::fs::remove_dir_all(store.snapshots_dir("legacy-chief"));

        // Pass 1: `--dry-run` MUST preview everything without mutating disk!
        let dry =
            migrate_single_bot_v2(&store, &sessions_dir, "legacy-chief", true, eval_now).unwrap();
        assert!(dry.dry_run);
        assert!(dry.changed);
        assert!(dry.dirs_initialized);
        assert_eq!(dry.goals_migrated, 3);
        assert_eq!(dry.dropped_legacy_timers, 2);
        assert_eq!(dry.preserved_legacy_timers, 1);
        assert!(dry.memory_split_to_legacy);
        assert!(dry.memory_bytes_after <= 8 * 1024);
        assert_eq!(
            dry.dag_nodes_added, 1,
            "migrate-v2 must only backfill retired previous_session_ids, not active session_id"
        );
        assert!(dry.snapshot_dir.is_none());
        assert!(!store.memory_topics_dir("legacy-chief").is_dir());
        assert_eq!(store.read_memory("legacy-chief").len(), big_mem.len());
        assert!(workbench_core::bot_memory::read_dag_nodes(&store, "legacy-chief").is_empty());

        // Pass 2: real migration!
        let rep =
            migrate_single_bot_v2(&store, &sessions_dir, "legacy-chief", false, eval_now).unwrap();
        assert!(!rep.dry_run);
        assert!(rep.changed);
        assert_eq!(rep.goals_migrated, 3);
        assert_eq!(rep.dropped_legacy_timers, 2);
        assert_eq!(rep.preserved_legacy_timers, 1);
        assert!(rep.memory_split_to_legacy);
        assert!(rep.memory_bytes_after <= 8 * 1024);
        assert_eq!(rep.dag_nodes_added, 1);

        // Snapshot backup contains exact pre-migration MEMORY.md and goals.json.
        let snap_path = PathBuf::from(rep.snapshot_dir.expect("snapshot dir"));
        assert_eq!(
            std::fs::read_to_string(snap_path.join("MEMORY.md")).unwrap(),
            big_mem
        );
        assert!(snap_path.join("goals.json").is_file());

        // Layout directories created.
        assert!(store.notes_dir("legacy-chief").is_dir());
        assert!(store.memory_topics_dir("legacy-chief").is_dir());
        assert!(store.snapshots_dir("legacy-chief").is_dir());

        // Goals cleaned of `linked_timer_id`, expired timer cancelled, future timer preserved in note.
        let raw_goals_after = std::fs::read_to_string(store.goals_path("legacy-chief")).unwrap();
        assert!(!raw_goals_after.contains("linked_timer_id"));
        let goals_after = store.list_goals("legacy-chief", false);
        assert_eq!(goals_after.len(), 3);
        let gf = goals_after.iter().find(|g| g.id == "g_future").unwrap();
        assert!(gf.note.contains(&future_timer.id));
        let remaining_timers = store.list_timers("legacy-chief");
        assert_eq!(remaining_timers.len(), 1);
        assert_eq!(remaining_timers[0].id, future_timer.id);

        // MEMORY.md <= 8 KB, preserves PINNED block & index link, and ZERO sections lost across
        // MEMORY.md + memory/legacy-migrated.md!
        let mem_after = store.read_memory("legacy-chief");
        let legacy_path = store
            .memory_topics_dir("legacy-chief")
            .join("legacy-migrated.md");
        let legacy_after = std::fs::read_to_string(&legacy_path).unwrap();
        assert!(mem_after.len() <= 8 * 1024);
        assert!(mem_after.contains("never restart PID 7006"));
        assert!(mem_after.contains("memory/legacy-migrated.md"));
        let combined_after = format!("{mem_after}\n{legacy_after}");
        for i in 1..=12 {
            let tok = format!("SEC_TOKEN_{i:02}");
            assert!(
                combined_after.contains(&tok),
                "lossless migration must preserve {tok}"
            );
        }

        // DAG populated ONLY with truly retired session (`s-old-1`), never prematurely sealing
        // the active session (`s-cur-2`).
        let dag_after = workbench_core::bot_memory::read_dag_nodes(&store, "legacy-chief");
        assert_eq!(dag_after.len(), 1);
        assert_eq!(dag_after[0].session_id.as_deref(), Some("s-old-1"));

        let meta_idx = workbench_core::bot_memory::build_meta_memory_index(&store, "legacy-chief");
        assert!(meta_idx.contains("s-old-1"));
        assert!(
            !meta_idx.contains("s-cur-2"),
            "active session must never appear under Retired sessions"
        );

        // Pass 3: second run is 100% idempotent (zero changes, zero duplicates)!
        let rep2 =
            migrate_single_bot_v2(&store, &sessions_dir, "legacy-chief", false, eval_now + 10)
                .unwrap();
        assert!(!rep2.changed);
        assert!(!rep2.dirs_initialized);
        assert_eq!(rep2.goals_migrated, 0);
        assert!(!rep2.memory_split_to_legacy);
        assert_eq!(rep2.dag_nodes_added, 0);
        assert!(rep2.snapshot_dir.is_none());
        assert_eq!(store.read_memory("legacy-chief"), mem_after);
        assert_eq!(std::fs::read_to_string(&legacy_path).unwrap(), legacy_after);
        assert_eq!(
            workbench_core::bot_memory::read_dag_nodes(&store, "legacy-chief").len(),
            1
        );

        // Pass 4: when `s-cur-2` later rolls over, its final complete DAG node is appended cleanly!
        let mut rolled_bot = store.load("legacy-chief").unwrap();
        BotStore::record_retired_session(&mut rolled_bot, "s-cur-2".to_owned());
        rolled_bot.session_id = Some("s-new-3".to_owned());
        store.save(&rolled_bot).unwrap();
        let rolled_node = workbench_core::bot_memory::record_retired_session_dag_node(
            &store,
            &sessions_dir,
            "legacy-chief",
            "s-cur-2",
            Some("Final rollover handoff"),
        )
        .unwrap();
        assert!(
            rolled_node.is_some(),
            "active session must be able to write its final DAG node upon rollover"
        );
        assert_eq!(
            workbench_core::bot_memory::read_dag_nodes(&store, "legacy-chief").len(),
            2
        );
        let meta_idx_after =
            workbench_core::bot_memory::build_meta_memory_index(&store, "legacy-chief");
        assert!(meta_idx_after.contains("s-cur-2"));
        assert!(!meta_idx_after.contains("s-new-3"));

        let _ = std::fs::remove_dir_all(&tmp);
    }
}
