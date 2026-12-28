//! CLI handlers for `anix-agent bot` and `anix-agent trigger`.
//!
//! Operates cleanly both offline (direct filesystem stores) and online (forwarding `wake` /
//! `notify` to the running local daemon via `host.web.sock` when available so the live
//! supervisor wakes immediately and WebUI SSE receives Outbox notifications in real time).

use std::collections::BTreeMap;
use std::path::PathBuf;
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
    BotSpec, BotStore, validate_bot_id,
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
        /// Target bot ID (`<id>`, `bot:<id>`, `<node>/bot:<id>`, or `bot:<node>/<id>`).
        bot_id: String,
        /// Message text to deliver.
        #[arg(required = true, num_args = 1..)]
        message: Vec<String>,
    },
    /// Schedule a one-shot future wakeup timer in `inbox/scheduled/` (`--in 15m` or `--at <unix>`).
    Schedule {
        id: String,
        /// Relative duration (`30s`, `15m`, `2h`, `1d`).
        #[arg(long = "in", value_name = "DUR")]
        after: Option<String>,
        /// Explicit UTC unix timestamp in seconds.
        #[arg(long = "at", value_name = "UNIX")]
        at: Option<i64>,
        /// Wakeup prompt delivered when the timer fires.
        prompt: String,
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
        message: String,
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
        /// Record in the bot chat stream without pushing a host notification.
        #[arg(long)]
        silent: bool,
        message: String,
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
        #[arg(long)]
        timer: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Update an existing bot goal's status, note, criteria, or linked timer.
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
        #[arg(long)]
        timer: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Mark a bot goal as done (automatically cancels its linked self-timer if any).
    Done {
        id: String,
        goal_id: String,
        #[arg(long)]
        note: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Delete a bot goal (and cancel its linked self-timer if any).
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
    /// Target an Always-On Bot by ID.
    #[arg(long = "bot", conflicts_with = "workflow")]
    pub bot: Option<String>,
    /// Target a durable Workflow script name or path.
    #[arg(long = "workflow", conflicts_with = "bot")]
    pub workflow: Option<String>,
    /// Prompt delivered when a `--bot` trigger fires.
    #[arg(long, default_value = "")]
    pub prompt: String,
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

fn try_local_ipc_post(path: &str, body: &serde_json::Value) -> Option<serde_json::Value> {
    let host_sock = default_host_socket_path();
    let web_sock = host_web_socket_path(&host_sock);
    let payload = serde_json::to_string(body).ok()?;
    let (status, resp_str) = local_http_ipc_json(
        &web_sock,
        "POST",
        path,
        Some(&payload),
        std::time::Duration::from_secs(5),
    )
    .ok()?;
    if (200..300).contains(&status) {
        serde_json::from_str(&resp_str).ok()
    } else {
        None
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
            bot_id,
            message,
        } => {
            let text = message.join(" ");
            let text_trimmed = text.trim();
            if text_trimmed.is_empty() {
                eprintln!("anix-agent bot send: message must not be empty");
                return ExitCode::from(2);
            }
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
            match store.schedule_timer(&clean_id, fire_at, prompt, "bot:schedule".to_owned()) {
                Ok(env) => {
                    if json {
                        println!("{}", serde_json::to_string_pretty(&env).unwrap_or_default());
                    } else {
                        println!(
                            "Scheduled timer `{}` for bot `{clean_id}` at {} (unix={fire_at}).",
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
                    println!(
                        "{}  at={}  {}",
                        t.id,
                        unix_secs_to_rfc3339(ts),
                        t.prompt.lines().next().unwrap_or("")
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
            let norm_level = normalize_outbox_level(&level);
            let body = serde_json::json!({
                "title": title,
                "body": message,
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
            silent,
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
            let norm_level = normalize_outbox_level(&level);
            let body = serde_json::json!({
                "text": message,
                "title": title,
                "level": norm_level,
                "goal_id": goal,
                "silent": silent,
            });
            if let Some(resp) = try_local_ipc_post(&format!("/api/bots/{clean_id}/messages"), &body)
            {
                if json {
                    println!("{}", serde_json::to_string_pretty(&resp).unwrap_or_default());
                } else {
                    println!(
                        "Sent message `{}` to human from bot `{clean_id}` (level={norm_level}).",
                        resp["message"]["id"].as_str().unwrap_or("")
                    );
                }
                return ExitCode::SUCCESS;
            }
            let mut msg = BotMessage::new(clean_id.clone(), BotMessageKind::Proactive, message);
            msg.title = title;
            msg.level = Some(norm_level.to_owned());
            msg.goal_id = goal;
            match store.append_message(&msg) {
                Ok(saved) => {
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
                        let note_part = if g.note.is_empty() {
                            String::new()
                        } else {
                            format!("  — {}", g.note)
                        };
                        println!("{}  [{:<9}] {}{}", g.id, g.status.as_str(), g.title, note_part);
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
                timer,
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
                g.linked_timer_id = timer;
                match store.create_goal(&clean_id, g) {
                    Ok(saved) => {
                        if json {
                            println!("{}", serde_json::to_string_pretty(&saved).unwrap_or_default());
                        } else {
                            println!("Added goal `{}` [{}]: {}", saved.id, saved.status.as_str(), saved.title);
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
                timer,
                json,
            } => {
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
                let patch = BotGoalPatch {
                    title,
                    desired_state: desired,
                    status: parsed_status,
                    note,
                    linked_timer_id: timer.map(Some),
                };
                match store.update_goal(&id, &goal_id, patch) {
                    Ok((updated, cancelled_timer)) => {
                        if json {
                            println!(
                                "{}",
                                serde_json::to_string_pretty(&serde_json::json!({
                                    "goal": updated,
                                    "cancelled_timer_id": cancelled_timer,
                                }))
                                .unwrap_or_default()
                            );
                        } else {
                            println!(
                                "Updated goal `{}` [{}]{}",
                                updated.id,
                                updated.status.as_str(),
                                cancelled_timer
                                    .as_deref()
                                    .map(|t| format!(" (auto-cancelled timer {t})"))
                                    .unwrap_or_default()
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
                    ..Default::default()
                };
                match store.update_goal(&id, &goal_id, patch) {
                    Ok((updated, cancelled_timer)) => {
                        if json {
                            println!(
                                "{}",
                                serde_json::to_string_pretty(&serde_json::json!({
                                    "goal": updated,
                                    "cancelled_timer_id": cancelled_timer,
                                }))
                                .unwrap_or_default()
                            );
                        } else {
                            println!(
                                "Completed goal `{}` ({}){}",
                                updated.id,
                                updated.title,
                                cancelled_timer
                                    .as_deref()
                                    .map(|t| format!(" · cancelled timer {t}"))
                                    .unwrap_or_default()
                            );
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
                Ok((true, cancelled_timer)) => {
                    if json {
                        println!(
                            "{}",
                            serde_json::json!({
                                "ok": true,
                                "goal_id": goal_id,
                                "deleted": true,
                                "cancelled_timer_id": cancelled_timer,
                            })
                        );
                    } else {
                        println!("Deleted goal `{goal_id}`.");
                    }
                    ExitCode::SUCCESS
                }
                Ok((false, _)) => {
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
                workflow,
                prompt,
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
                eprintln!("anix-agent trigger add: specify either `--bot <id>` or `--workflow <path>`");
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
}
