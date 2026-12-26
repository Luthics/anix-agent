//! CLI surface for `anix-agent wf` (`ls`, `run`, `resume`, `status`, `logs`, `answer`,
//! `cancel`, `gc`, `step`, `ask`, `stop`).

use std::fs;
use std::path::PathBuf;
use std::process::ExitCode;

use clap::{Args, Subcommand};

use crate::ask::{AskOptions, answer_waiting_ask, run_ask, run_stop};
use crate::config::{
    ConcurrencyPolicy, CronExpr, HiveTriggerSpec, StoreTriggerSpec, WebhookTriggerSpec,
    WorkflowTriggerEntry, default_workflows_config_path, ensure_local_human_admin_cli,
    generate_webhook_secret, load_workflows_config, parse_store_trigger_arg, save_workflows_config,
    validate_webhook_slug,
};
use crate::runner::{
    ResumeOptions, RunOptions, cancel_workflow, resume_workflow, run_internal_attempt,
    run_new_workflow,
};
use crate::spec::{discover_workflows, resolve_workflow_target};
use crate::step::{StepOptions, run_step};
use crate::store::{AskAssurance, RunStore};
use crate::wait::{WaitOptions, run_wait};

#[derive(Debug, Args)]
pub struct WfCliArgs {
    #[command(subcommand)]
    pub action: WfCommand,
}

#[derive(Debug, Subcommand)]
pub enum WfCommand {
    /// List discovered workflows (`./.anix/workflows/` & `~/.config/anix/workflows/`) and recent runs.
    #[command(alias = "list")]
    Ls {
        /// Show all stored runs (default caps to 20 most recent).
        #[arg(long = "all")]
        all: bool,
        /// Emit machine-readable JSON.
        #[arg(long = "json")]
        json: bool,
    },
    /// Execute a workflow script (by name or path) with best-effort durable step checkpointing.
    Run {
        /// Workflow name or script path (e.g. `goal-loop` or `./scripts/release.sh`).
        target: String,
        /// Input parameter (`KEY=VALUE`, repeatable).
        #[arg(long = "input", value_name = "KEY=VALUE")]
        inputs: Vec<String>,
        /// Working directory for the workflow (defaults to current directory).
        #[arg(long = "cwd")]
        cwd: Option<PathBuf>,
        /// Launch the workflow runner detached in the background and return `run_id` immediately.
        #[arg(long = "detached", short = 'd')]
        detached: bool,
        /// Emit machine-readable JSON summary.
        #[arg(long = "json")]
        json: bool,
    },
    /// Resume a paused, interrupted, failed, or drifted workflow run from its durable journal.
    Resume {
        /// Workflow run ID or unique prefix (e.g. `wfr-3a9b`).
        run_id: String,
        /// Invalidate cached steps from the first drifted step onward and continue executing.
        #[arg(long = "from-drift")]
        from_drift: bool,
        /// Preview steps that `--from-drift` would invalidate without mutating the journal.
        #[arg(long = "dry-run")]
        dry_run: bool,
        /// Confirm re-executing high-risk steps (LLM turns, Hive/IoT actions, or `unknown` outcomes).
        #[arg(long = "yes", short = 'y')]
        yes: bool,
        /// Reload `script.snapshot` from the workflow's source path on disk before resuming.
        #[arg(long = "reload")]
        reload: bool,
        /// Resume detached in the background.
        #[arg(long = "detached", short = 'd')]
        detached: bool,
        /// Emit machine-readable JSON summary.
        #[arg(long = "json")]
        json: bool,
    },
    /// Inspect status, steps, waiting ask, and drift diagnostics of a workflow run.
    Status {
        /// Workflow run ID or unique prefix.
        run_id: String,
        /// Emit machine-readable JSON.
        #[arg(long = "json")]
        json: bool,
    },
    /// View a workflow run's live stderr log or a specific step's cached stdout output.
    Logs {
        /// Workflow run ID or unique prefix.
        run_id: String,
        /// Optional committed step ID (e.g. `verify#1`) to print cached stdout.
        #[arg(long = "step")]
        step: Option<String>,
    },
    /// Answer a paused `wf ask` gate on a waiting workflow run.
    Answer {
        /// Workflow run ID or unique prefix.
        run_id: String,
        /// Decision value (`allow`/`deny` for approve, choice label/index, or JSON for schema).
        value: String,
        /// Immediately resume the workflow run after recording the answer.
        #[arg(long = "resume")]
        resume: bool,
        /// Resume detached when combined with `--resume`.
        #[arg(long = "detached", short = 'd')]
        detached: bool,
        /// Emit machine-readable JSON.
        #[arg(long = "json")]
        json: bool,
    },
    /// Cancel a running workflow and terminate its entire process tree.
    Cancel {
        /// Workflow run ID or unique prefix.
        run_id: String,
        /// Emit machine-readable JSON.
        #[arg(long = "json")]
        json: bool,
    },
    /// Garbage-collect old terminal workflow runs (`completed` / `failed` / `cancelled`).
    Gc {
        /// Keep terminal runs newer than N days (default 30).
        #[arg(long = "keep-days", default_value_t = 30)]
        keep_days: u64,
        /// Keep at most N most recent terminal runs (default 200).
        #[arg(long = "keep-max", default_value_t = 200)]
        keep_max: usize,
        /// Print runs that would be deleted without removing anything.
        #[arg(long = "dry-run")]
        dry_run: bool,
    },
    /// [Inside workflow script] Execute and memoize a direct-exec step under `(key, ordinal)`.
    Step {
        /// Stable step key (`[A-Za-z0-9._-]`, max 64 chars, no `#`).
        key: String,
        /// Cache non-zero exit codes as deterministic observations (for `until` verification loops).
        #[arg(long = "keep-exit")]
        keep_exit: bool,
        /// Read stdin, include its SHA-256 in the replay hash, and pass it to the child command.
        #[arg(long = "stdin")]
        read_stdin: bool,
        /// Number of retries on non-zero exit or timeout (mutually exclusive with `--keep-exit`).
        #[arg(long = "retry", default_value_t = 0)]
        retry: u32,
        /// Per-attempt execution timeout in seconds (kills child tree and exits 124).
        #[arg(long = "timeout")]
        timeout: Option<u64>,
        /// Omit caching stdout bytes in the journal (for secrets or sensitive tokens).
        #[arg(long = "no-cache-output")]
        no_cache_output: bool,
        /// Direct command and arguments (`-- prog arg1 arg2`, executed without an implicit shell).
        #[arg(last = true, required = true)]
        argv: Vec<String>,
    },
    /// [Inside workflow script] Pause for human approval, multiple-choice selection, or JSON input.
    Ask {
        /// Stable step key (`[A-Za-z0-9._-]`, max 64 chars, no `#`).
        key: String,
        /// Binary approval gate (`allow` / `deny`).
        #[arg(long = "approve")]
        approve: bool,
        /// Comma-separated options (e.g. `--choices Ship,Hold`).
        #[arg(long = "choices")]
        choices: Option<String>,
        /// Path to a JSON Schema file for structured input.
        #[arg(long = "schema")]
        schema: Option<PathBuf>,
        /// Allow a parent orchestrating agent to resolve this gate (disabled by default).
        #[arg(long = "allow-agent")]
        allow_agent: bool,
        /// Minimum assurance tier required (`signed` | `session` | `any`, default `session`).
        #[arg(long = "assurance", default_value = "session")]
        assurance: String,
        /// Force process-tree suspend immediately instead of prompting on local TTY.
        #[arg(long = "suspend")]
        suspend: bool,
        /// Human-facing question text.
        #[arg(required = true, num_args = 1..)]
        prompt: Vec<String>,
    },
    /// [Inside workflow script] Durable wait for a timer (`--for`/`--until`) or long-running session turn (`--session`).
    Wait {
        /// Stable step key (`[A-Za-z0-9._-]`, max 64 chars, no `#`).
        key: String,
        /// Relative timer wait duration (e.g. `30s`, `15m`, `2h`, `1d`).
        #[arg(long = "for")]
        duration: Option<String>,
        /// Absolute RFC 3339 UTC timestamp (e.g. `2026-12-19T09:00:00Z`).
        #[arg(long = "until")]
        until: Option<String>,
        /// Wait durably for a Workbench session ID (or unique prefix) to finish its active turn.
        #[arg(long = "session", value_name = "SESSION_ID")]
        session: Option<String>,
        /// Optional remote Hive node hosting `--session` (defaults to `$ANIX_NODE`, e.g. `--node luthics-yii`).
        #[arg(long = "node", value_name = "NODE")]
        node: Option<String>,
        /// Maximum duration to wait for `--session` before waking with exit code 124 (default `12h`).
        #[arg(long = "max", value_name = "DUR")]
        max_duration: Option<String>,
        /// Force immediate process-tree suspend even for short waits or already-idle sessions.
        #[arg(long = "suspend")]
        suspend: bool,
    },
    /// [LocalAdmin only] Enable/configure cron, webhook, Hive, or PeerStore triggers in `~/.config/anix/workflows.toml`.
    Enable {
        /// Workflow name or script path to register.
        target: String,
        /// Override registered trigger name (defaults to workflow name).
        #[arg(long = "name")]
        name: Option<String>,
        /// 5-field UTC cron schedule (e.g. `"0 9 * * 1-5"`).
        #[arg(long = "schedule")]
        schedule: Option<String>,
        /// Register an inbound HTTP webhook slug (`/api/workflows/hooks/<slug>`).
        #[arg(long = "webhook")]
        webhook: Option<String>,
        /// Optional explicit webhook secret (auto-generated `whsec_...` when omitted).
        #[arg(long = "webhook-secret")]
        webhook_secret: Option<String>,
        /// Allow remote Hive callers (`node:<id>`, `tag:<tag>`, `role:<role>`, repeatable).
        #[arg(long = "hive-allow")]
        hive_allow: Vec<String>,
        /// Trigger automatically when matching PeerStore records change (`<ns>` or `<ns>:<key_prefix>`).
        #[arg(long = "on-store", value_name = "NS[:PREFIX]")]
        on_store: Option<String>,
        /// Also fire `--on-store` on LWW record tombstones/deletions (default false).
        #[arg(long = "store-include-deletes")]
        store_include_deletes: bool,
        /// Allow writes made by this same workflow (`ANIX_WF_NAME`) to re-trigger `--on-store` (default false).
        #[arg(long = "store-allow-self")]
        store_allow_self: bool,
        /// Quiet-window debounce in seconds for `--on-store` bursts (0 = immediate dispatch).
        #[arg(long = "store-debounce", default_value_t = 0)]
        store_debounce_secs: u64,
        /// Optional maximum wait ceiling in seconds during sustained `--on-store` bursts.
        #[arg(long = "store-max-wait", default_value_t = 0)]
        store_max_wait_secs: u64,
        /// Maximum agent approval policy permitted when triggered (`plan` | `ask` | `auto`).
        #[arg(long = "max-policy")]
        max_policy: Option<String>,
        /// Concurrency overlap policy (`skip` | `queue` | `replace`, default `skip`).
        #[arg(long = "concurrency", default_value = "skip")]
        concurrency: String,
        /// Explicit working directory when triggered automatically.
        #[arg(long = "cwd")]
        cwd: Option<PathBuf>,
        /// Emit machine-readable JSON.
        #[arg(long = "json")]
        json: bool,
    },
    /// [LocalAdmin only] Disable or remove a workflow trigger in `~/.config/anix/workflows.toml`.
    Disable {
        /// Registered workflow trigger name.
        name: String,
        /// Permanently remove the entry instead of marking `enabled = false`.
        #[arg(long = "remove")]
        remove: bool,
        /// Emit machine-readable JSON.
        #[arg(long = "json")]
        json: bool,
    },
    /// List centralized workflow triggers configured in `~/.config/anix/workflows.toml`.
    Triggers {
        /// Emit machine-readable JSON (webhook secrets are redacted).
        #[arg(long = "json")]
        json: bool,
    },
    /// [Inside workflow script] Halt the workflow cleanly as completed, failed (`--fail`), or silently discarded (`--discard`).
    Stop {
        /// Mark the workflow run as `failed` instead of `completed`.
        #[arg(long = "fail", conflicts_with = "discard")]
        fail: bool,
        /// Silently discard this no-op run directory (zero history noise, keeps dedup tombstone).
        #[arg(long = "discard", conflicts_with = "fail")]
        discard: bool,
        /// Optional human-readable reason.
        reason: Vec<String>,
    },
    /// Internal detached runner entry point.
    #[command(name = "run-internal", hide = true)]
    RunInternal {
        run_id: String,
        #[arg(long = "from-drift")]
        from_drift: bool,
    },
}

pub fn run(args: WfCliArgs) -> ExitCode {
    match args.action {
        WfCommand::Ls { all, json } => run_ls(all, json),
        WfCommand::Run {
            target,
            inputs,
            cwd,
            detached,
            json,
        } => run_new_workflow(RunOptions {
            target,
            inputs,
            cwd,
            detached,
            json,
        }),
        WfCommand::Resume {
            run_id,
            from_drift,
            dry_run,
            yes,
            reload,
            detached,
            json,
        } => resume_workflow(ResumeOptions {
            run_id,
            from_drift,
            dry_run,
            yes,
            reload,
            detached,
            json,
        }),
        WfCommand::Status { run_id, json } => run_status(&run_id, json),
        WfCommand::Logs { run_id, step } => run_logs(&run_id, step.as_deref()),
        WfCommand::Answer {
            run_id,
            value,
            resume,
            detached,
            json,
        } => run_answer(&run_id, &value, resume, detached, json),
        WfCommand::Cancel { run_id, json } => cancel_workflow(&run_id, json),
        WfCommand::Gc {
            keep_days,
            keep_max,
            dry_run,
        } => run_gc(keep_days, keep_max, dry_run),
        WfCommand::Step {
            key,
            keep_exit,
            read_stdin,
            retry,
            timeout,
            no_cache_output,
            argv,
        } => run_step(StepOptions {
            key,
            keep_exit,
            read_stdin,
            retry,
            timeout_sec: timeout,
            no_cache_output,
            argv,
        }),
        WfCommand::Ask {
            key,
            approve,
            choices,
            schema,
            allow_agent,
            assurance,
            suspend,
            prompt,
        } => {
            let assurance = match AskAssurance::parse_str(&assurance) {
                Ok(a) => a,
                Err(err) => {
                    eprintln!("anix-agent wf ask: {err}");
                    return ExitCode::from(2);
                }
            };
            run_ask(AskOptions {
                key,
                approve,
                choices,
                schema_file: schema,
                allow_agent,
                assurance,
                suspend,
                prompt: prompt.join(" "),
            })
        }
        WfCommand::Wait {
            key,
            duration,
            until,
            session,
            node,
            max_duration,
            suspend,
        } => run_wait(WaitOptions {
            key,
            duration,
            until,
            session,
            node,
            max_duration,
            suspend,
        }),
        WfCommand::Enable {
            target,
            name,
            schedule,
            webhook,
            webhook_secret,
            hive_allow,
            on_store,
            store_include_deletes,
            store_allow_self,
            store_debounce_secs,
            store_max_wait_secs,
            max_policy,
            concurrency,
            cwd,
            json,
        } => run_enable(
            &target,
            name,
            schedule,
            webhook,
            webhook_secret,
            hive_allow,
            on_store,
            store_include_deletes,
            store_allow_self,
            store_debounce_secs,
            store_max_wait_secs,
            max_policy,
            &concurrency,
            cwd,
            json,
        ),
        WfCommand::Disable { name, remove, json } => run_disable(&name, remove, json),
        WfCommand::Triggers { json } => run_triggers(json),
        WfCommand::Stop {
            fail,
            discard,
            reason,
        } => {
            let text = reason.join(" ");
            run_stop(fail, discard, (!text.trim().is_empty()).then_some(text))
        }
        WfCommand::RunInternal { run_id, from_drift } => run_internal_attempt(&run_id, from_drift),
    }
}

fn run_ls(all: bool, as_json: bool) -> ExitCode {
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let workflows = discover_workflows(&cwd);
    let store = RunStore::open_default();
    let mut runs = store.list_runs();
    if !all && runs.len() > 20 {
        runs.truncate(20);
    }
    if as_json {
        let out = serde_json::json!({
            "workflows": workflows,
            "runs": runs,
        });
        println!("{}", serde_json::to_string_pretty(&out).unwrap_or_default());
        return ExitCode::SUCCESS;
    }
    println!("◈ workflows ({}):", workflows.len());
    if workflows.is_empty() {
        println!(
            "  (none — place executable scripts in `./.anix/workflows/` or `~/.config/anix/workflows/`)"
        );
    } else {
        for w in &workflows {
            let desc = w
                .metadata
                .description
                .as_deref()
                .map(|d| format!(" — {d}"))
                .unwrap_or_default();
            println!(
                "  {:<24} [{:?}]  {}{}",
                w.name,
                w.scope,
                w.path.display(),
                desc
            );
        }
    }
    println!("\n◈ recent runs ({}):", runs.len());
    if runs.is_empty() {
        println!("  (none)");
    } else {
        for r in &runs {
            let extra = if let Some(ref ask) = r.waiting_ask {
                format!("  [waiting ask: {}]", ask.step_id)
            } else if let Some(due) = r.waiting_until_unix {
                format!("  [waiting timer: unix={due}]")
            } else if r.queued {
                "  [queued]".to_owned()
            } else if let Some(ref drift) = r.drift {
                format!("  [drift: {}]", drift.step_id)
            } else {
                String::new()
            };
            println!(
                "  {:<16} {:<14} {:<20} {}{}",
                r.run_id,
                r.status.as_str(),
                r.name,
                r.updated_at,
                extra
            );
        }
    }
    ExitCode::SUCCESS
}

fn run_status(raw_run_id: &str, as_json: bool) -> ExitCode {
    let store = RunStore::open_default();
    let run_id = match store.resolve_run_id(raw_run_id) {
        Ok(id) => id,
        Err(err) => {
            eprintln!("anix-agent wf status: {err}");
            return ExitCode::from(2);
        }
    };
    let meta = match store.load_meta(&run_id) {
        Ok(m) => m,
        Err(err) => {
            eprintln!("anix-agent wf status: {err}");
            return ExitCode::FAILURE;
        }
    };
    let index = match store.read_journal(&run_id) {
        Ok(i) => i,
        Err(err) => {
            eprintln!("anix-agent wf status: {err}");
            return ExitCode::FAILURE;
        }
    };
    if as_json {
        let steps: Vec<serde_json::Value> = index
            .step_order
            .iter()
            .filter_map(|sid| {
                if let Some(s) = index.finished_steps.get(sid) {
                    Some(serde_json::json!({
                        "step_id": s.step_id,
                        "kind": "step",
                        "exit_code": s.exit_code,
                        "keep_exit": s.keep_exit,
                        "duration_ms": s.duration_ms,
                        "argv": s.argv,
                    }))
                } else if let Some(a) = index.resolved_asks.get(sid) {
                    Some(serde_json::json!({
                        "step_id": a.step_id,
                        "kind": "ask",
                        "answer": a.answer,
                    }))
                } else {
                    index.completed_waits.get(sid).map(|w| {
                        serde_json::json!({
                            "step_id": sid,
                            "kind": "wait",
                            "wake_at_unix": w.wake_at_unix,
                            "session_id": w.session_id,
                            "session_status": w.session_status,
                            "exit_code": w.exit_code,
                        })
                    })
                }
            })
            .collect();
        let out = serde_json::json!({
            "meta": meta,
            "steps": steps,
            "incomplete_steps": index.incomplete_steps.keys().collect::<Vec<_>>(),
        });
        println!("{}", serde_json::to_string_pretty(&out).unwrap_or_default());
        return ExitCode::SUCCESS;
    }

    println!(
        "◈ workflow run `{}` — {} (status={}, attempts={})",
        meta.run_id,
        meta.name,
        meta.status.as_str(),
        meta.attempt_seq
    );
    println!("  script: {}", meta.script_path.display());
    println!("  cwd:    {}", meta.cwd.display());
    if let Some(ref reason) = meta.stop_reason {
        println!("  reason: {reason}");
    }
    if let Some(ref ask) = meta.waiting_ask {
        println!(
            "  waiting ask `{}` (assurance={}): {}",
            ask.step_id,
            ask.assurance.as_str(),
            ask.prompt
        );
        println!(
            "  tip: anix-agent wf answer {} <value> --resume",
            meta.run_id
        );
    }
    if let Some(due) = meta.waiting_until_unix {
        println!(
            "  waiting timer `{}` until unix={due}",
            meta.waiting_wait_step_id.as_deref().unwrap_or("wait")
        );
    }
    if let Some(ref ws) = meta.waiting_session {
        let node_tag = ws
            .node
            .as_deref()
            .map(|n| format!("@{n}"))
            .unwrap_or_default();
        println!(
            "  waiting session `{}` on `{}{node_tag}` (deadline unix={})",
            ws.step_id, ws.session_id, ws.deadline_unix
        );
    }
    if !meta.linked_sessions.is_empty() {
        println!("  linked sessions: {}", meta.linked_sessions.join(", "));
    }
    if let Some(ref drift) = meta.drift {
        println!("  drift at `{}`:", drift.step_id);
        println!("    cached:  {:?}", drift.old_argv);
        println!("    current: {:?}", drift.new_argv);
        if let Some(ref hint) = drift.hint {
            println!("    hint:    {hint}");
        }
    }
    if !index.step_order.is_empty() {
        println!("  steps ({}):", index.step_order.len());
        for sid in &index.step_order {
            if let Some(s) = index.finished_steps.get(sid) {
                println!(
                    "    [✓] {:<20} exit={} ({}ms)  {}",
                    s.step_id,
                    s.exit_code,
                    s.duration_ms,
                    format_argv_compact(&s.argv)
                );
            } else if let Some(a) = index.resolved_asks.get(sid) {
                println!("    [?] {:<20} answer={}", a.step_id, a.answer);
            } else if let Some(w) = index.completed_waits.get(sid) {
                if let Some(ref s_id) = w.session_id {
                    println!(
                        "    [◷] {:<20} session={s_id} status={} exit={}",
                        sid,
                        w.session_status.as_deref().unwrap_or("idle"),
                        w.exit_code
                    );
                } else {
                    println!("    [◷] {:<20} woke_at={}", sid, w.wake_at_unix);
                }
            }
        }
    }
    if !index.incomplete_steps.is_empty() {
        let is_running = meta.status == crate::store::RunStatus::Running;
        let glyph = if is_running { "…" } else { "~" };
        let label = if is_running { "running" } else { "interrupted" };
        for (sid, argv) in &index.incomplete_steps {
            println!(
                "    [{glyph}] {:<20} {label:<11}  {}",
                sid,
                format_argv_compact(argv)
            );
        }
    }
    ExitCode::SUCCESS
}

/// Render an argv list on a single readable line for `wf status`, truncating multiline or long
/// arguments (e.g. full agent prompts) to a first-line preview plus byte length.
fn format_argv_compact(argv: &[String]) -> String {
    const MAX_ARG_CHARS: usize = 64;
    const MAX_TOTAL_CHARS: usize = 220;

    let parts: Vec<String> = argv
        .iter()
        .map(|arg| {
            let has_newline = arg.contains('\n') || arg.contains('\r');
            let first_line = arg.lines().next().unwrap_or("").trim();
            let char_count = first_line.chars().count();
            if has_newline || char_count > MAX_ARG_CHARS {
                let preview: String = first_line.chars().take(MAX_ARG_CHARS).collect();
                format!("\"{preview}…\" ({}B)", arg.len())
            } else if arg.is_empty() || arg.chars().any(char::is_whitespace) {
                format!("{arg:?}")
            } else {
                arg.clone()
            }
        })
        .collect();

    let joined = parts.join(" ");
    let total_chars = joined.chars().count();
    if total_chars > MAX_TOTAL_CHARS {
        let clipped: String = joined.chars().take(MAX_TOTAL_CHARS).collect();
        format!("{clipped}… (+{} chars)", total_chars - MAX_TOTAL_CHARS)
    } else {
        joined
    }
}

fn run_logs(raw_run_id: &str, step_id: Option<&str>) -> ExitCode {
    let store = RunStore::open_default();
    let run_id = match store.resolve_run_id(raw_run_id) {
        Ok(id) => id,
        Err(err) => {
            eprintln!("anix-agent wf logs: {err}");
            return ExitCode::from(2);
        }
    };
    if let Some(sid) = step_id {
        let index = match store.read_journal(&run_id) {
            Ok(i) => i,
            Err(err) => {
                eprintln!("anix-agent wf logs: {err}");
                return ExitCode::FAILURE;
            }
        };
        let Some(step) = index.finished_steps.get(sid) else {
            eprintln!("anix-agent wf logs: step `{sid}` not found in run `{run_id}`");
            return ExitCode::from(2);
        };
        match store.load_step_stdout(&run_id, step) {
            Ok(bytes) => {
                use std::io::Write as _;
                let mut out = std::io::stdout().lock();
                let _ = out.write_all(&bytes);
                let _ = out.flush();
                ExitCode::SUCCESS
            }
            Err(err) => {
                eprintln!("anix-agent wf logs: {err}");
                ExitCode::FAILURE
            }
        }
    } else {
        let path = store.stderr_log_path(&run_id);
        match fs::read(&path) {
            Ok(bytes) => {
                print!("{}", String::from_utf8_lossy(&bytes));
                ExitCode::SUCCESS
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                println!("(no stderr log for `{run_id}`)");
                ExitCode::SUCCESS
            }
            Err(err) => {
                eprintln!(
                    "anix-agent wf logs: failed reading {}: {err}",
                    path.display()
                );
                ExitCode::FAILURE
            }
        }
    }
}

fn run_answer(
    raw_run_id: &str,
    value: &str,
    resume: bool,
    detached: bool,
    as_json: bool,
) -> ExitCode {
    let store = RunStore::open_default();
    match answer_waiting_ask(&store, raw_run_id, value) {
        Ok((run_id, step_id, answer)) => {
            if !resume {
                if as_json {
                    println!(
                        "{}",
                        serde_json::json!({
                            "ok": true,
                            "run_id": run_id,
                            "step_id": step_id,
                            "answer": answer,
                        })
                    );
                } else {
                    println!(
                        "◈ recorded answer `{answer}` for `{run_id}` ({step_id}); resume with `anix-agent wf resume {run_id}`"
                    );
                }
                return ExitCode::SUCCESS;
            }
            resume_workflow(ResumeOptions {
                run_id,
                from_drift: false,
                dry_run: false,
                yes: false,
                reload: false,
                detached,
                json: as_json,
            })
        }
        Err(err) => {
            if as_json {
                println!("{}", serde_json::json!({ "ok": false, "error": err }));
            } else {
                eprintln!("anix-agent wf answer: {err}");
            }
            ExitCode::from(2)
        }
    }
}

fn run_gc(keep_days: u64, keep_max: usize, dry_run: bool) -> ExitCode {
    let store = RunStore::open_default();
    let removed = store.gc_runs(keep_days, keep_max, dry_run);
    if dry_run {
        println!(
            "◈ dry-run gc: {} terminal run(s) eligible for removal: {}",
            removed.len(),
            removed.join(", ")
        );
    } else {
        println!("◈ gc removed {} terminal run(s)", removed.len());
    }
    ExitCode::SUCCESS
}

#[allow(clippy::too_many_arguments)]
fn run_enable(
    target: &str,
    name_override: Option<String>,
    schedule: Option<String>,
    webhook: Option<String>,
    webhook_secret: Option<String>,
    hive_allow: Vec<String>,
    on_store: Option<String>,
    store_include_deletes: bool,
    store_allow_self: bool,
    store_debounce_secs: u64,
    store_max_wait_secs: u64,
    max_policy: Option<String>,
    concurrency_raw: &str,
    cwd_override: Option<PathBuf>,
    as_json: bool,
) -> ExitCode {
    if let Err(err) = ensure_local_human_admin_cli() {
        eprintln!("anix-agent wf enable: {err}");
        return ExitCode::from(77);
    }
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let discovered = match resolve_workflow_target(target, &cwd) {
        Ok(d) => d,
        Err(err) => {
            eprintln!("anix-agent wf enable: {err}");
            return ExitCode::from(2);
        }
    };
    let concurrency = match ConcurrencyPolicy::parse_str(concurrency_raw) {
        Ok(c) => c,
        Err(err) => {
            eprintln!("anix-agent wf enable: {err}");
            return ExitCode::from(2);
        }
    };
    if let Some(ref cron) = schedule
        && let Err(err) = CronExpr::parse(cron)
    {
        eprintln!("anix-agent wf enable: {err}");
        return ExitCode::from(2);
    }
    if let Some(ref mp) = max_policy {
        let low = mp.trim().to_ascii_lowercase();
        if !matches!(low.as_str(), "plan" | "ask" | "auto") {
            eprintln!("anix-agent wf enable: invalid `--max-policy {mp}` (expected plan|ask|auto)");
            return ExitCode::from(2);
        }
    }

    let cfg_path = default_workflows_config_path();
    let mut cfg = match load_workflows_config(&cfg_path) {
        Ok(c) => c,
        Err(err) => {
            eprintln!("anix-agent wf enable: {err}");
            return ExitCode::FAILURE;
        }
    };
    let reg_name = name_override.unwrap_or_else(|| discovered.name.clone());
    let existing = cfg.workflows.get(&reg_name).cloned();

    let webhook_spec = match webhook {
        Some(raw_slug) => {
            let slug = match validate_webhook_slug(&raw_slug) {
                Ok(s) => s,
                Err(err) => {
                    eprintln!("anix-agent wf enable: {err}");
                    return ExitCode::from(2);
                }
            };
            let secret = webhook_secret
                .filter(|s| !s.trim().is_empty())
                .or_else(|| {
                    existing
                        .as_ref()
                        .and_then(|e| e.webhook.as_ref())
                        .filter(|w| w.slug == slug)
                        .map(|w| w.secret.clone())
                })
                .unwrap_or_else(generate_webhook_secret);
            Some(WebhookTriggerSpec { slug, secret })
        }
        None => existing.as_ref().and_then(|e| e.webhook.clone()),
    };

    let hive_spec = if !hive_allow.is_empty() {
        Some(HiveTriggerSpec {
            allow: hive_allow,
            max_policy: max_policy.clone().or_else(|| Some("ask".to_owned())),
        })
    } else {
        existing.as_ref().and_then(|e| e.hive.clone())
    };

    let store_spec: Option<StoreTriggerSpec> = match on_store {
        Some(ref raw) => {
            match parse_store_trigger_arg(raw, store_include_deletes, store_allow_self)
                .and_then(|s| s.with_debounce(store_debounce_secs, store_max_wait_secs))
            {
                Ok(spec) => Some(spec),
                Err(err) => {
                    eprintln!("anix-agent wf enable: {err}");
                    return ExitCode::from(2);
                }
            }
        }
        None => existing.as_ref().and_then(|e| e.store.clone()),
    };

    let canonical_script = fs::canonicalize(&discovered.path).unwrap_or(discovered.path);
    let entry = WorkflowTriggerEntry {
        path: canonical_script,
        cwd: cwd_override
            .or_else(|| existing.as_ref().and_then(|e| e.cwd.clone()))
            .or(Some(cwd)),
        target: None,
        enabled: true,
        schedule: schedule.or_else(|| existing.as_ref().and_then(|e| e.schedule.clone())),
        fire_at_unix: existing.as_ref().and_then(|e| e.fire_at_unix),
        fired_at_unix: existing.as_ref().and_then(|e| e.fired_at_unix),
        concurrency,
        missed_trigger: existing
            .as_ref()
            .map(|e| e.missed_trigger)
            .unwrap_or_default(),
        webhook: webhook_spec.clone(),
        hive: hive_spec,
        store: store_spec,
        default_inputs: existing
            .as_ref()
            .map(|e| e.default_inputs.clone())
            .unwrap_or_default(),
        max_policy: max_policy.or_else(|| existing.as_ref().and_then(|e| e.max_policy.clone())),
    };
    cfg.workflows.insert(reg_name.clone(), entry.clone());
    if let Err(err) = save_workflows_config(&cfg_path, &cfg) {
        eprintln!("anix-agent wf enable: {err}");
        return ExitCode::FAILURE;
    }

    if as_json {
        println!(
            "{}",
            serde_json::json!({
                "ok": true,
                "name": reg_name,
                "config_path": cfg_path,
                "entry": entry,
            })
        );
    } else {
        println!(
            "◈ enabled workflow trigger `{reg_name}` in {}",
            cfg_path.display()
        );
        if let Some(ref cron) = entry.schedule {
            println!(
                "  schedule (UTC): {cron} (concurrency={})",
                entry.concurrency.as_str()
            );
        }
        if let Some(ref wh) = webhook_spec {
            println!("  webhook path:   POST /api/workflows/hooks/{}", wh.slug);
            println!("  webhook secret: {}", wh.secret);
        }
        if let Some(ref hv) = entry.hive {
            println!(
                "  hive trigger:   cap://wf.<node> allow=[{}] max_policy={}",
                hv.allow.join(", "),
                hv.max_policy.as_deref().unwrap_or("ask")
            );
        }
        if let Some(ref st) = entry.store {
            let filter = match st.key_prefix.as_deref() {
                Some(p) => format!("{}:{p}*", st.namespace),
                None => st.namespace.clone(),
            };
            println!(
                "  store trigger:  {filter} (concurrency={}, include_deletes={}, allow_self={}, debounce={}s{})",
                entry.concurrency.as_str(),
                st.include_deletes,
                st.allow_self_trigger,
                st.debounce_secs,
                if st.max_wait_secs > 0 {
                    format!(", max_wait={}s", st.max_wait_secs)
                } else {
                    String::new()
                }
            );
        }
    }
    ExitCode::SUCCESS
}

fn run_disable(name: &str, remove: bool, as_json: bool) -> ExitCode {
    if let Err(err) = ensure_local_human_admin_cli() {
        eprintln!("anix-agent wf disable: {err}");
        return ExitCode::from(77);
    }
    let cfg_path = default_workflows_config_path();
    let mut cfg = match load_workflows_config(&cfg_path) {
        Ok(c) => c,
        Err(err) => {
            eprintln!("anix-agent wf disable: {err}");
            return ExitCode::FAILURE;
        }
    };
    let found = if remove {
        cfg.workflows.remove(name).is_some()
    } else if let Some(entry) = cfg.workflows.get_mut(name) {
        entry.enabled = false;
        true
    } else {
        false
    };
    if !found {
        eprintln!(
            "anix-agent wf disable: trigger `{name}` not found in {}",
            cfg_path.display()
        );
        return ExitCode::from(2);
    }
    if let Err(err) = save_workflows_config(&cfg_path, &cfg) {
        eprintln!("anix-agent wf disable: {err}");
        return ExitCode::FAILURE;
    }
    if as_json {
        println!(
            "{}",
            serde_json::json!({ "ok": true, "name": name, "removed": remove, "enabled": false })
        );
    } else if remove {
        println!(
            "◈ removed workflow trigger `{name}` from {}",
            cfg_path.display()
        );
    } else {
        println!(
            "◈ disabled workflow trigger `{name}` in {}",
            cfg_path.display()
        );
    }
    ExitCode::SUCCESS
}

fn run_triggers(as_json: bool) -> ExitCode {
    let cfg_path = default_workflows_config_path();
    let cfg = match load_workflows_config(&cfg_path) {
        Ok(c) => c,
        Err(err) => {
            eprintln!("anix-agent wf triggers: {err}");
            return ExitCode::FAILURE;
        }
    };
    if as_json {
        let items: Vec<serde_json::Value> = cfg
            .workflows
            .iter()
            .map(|(name, e)| {
                serde_json::json!({
                    "name": name,
                    "path": e.path,
                    "cwd": e.cwd,
                    "enabled": e.enabled,
                    "schedule": e.schedule,
                    "concurrency": e.concurrency,
                    "missed_trigger": e.missed_trigger,
                    "webhook_slug": e.webhook.as_ref().map(|w| &w.slug),
                    "hive": e.hive,
                    "store": e.store,
                    "max_policy": e.max_policy,
                })
            })
            .collect();
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "config_path": cfg_path,
                "triggers": items,
            }))
            .unwrap_or_default()
        );
        return ExitCode::SUCCESS;
    }
    println!(
        "◈ centralized workflow triggers ({}, {}):",
        cfg.workflows.len(),
        cfg_path.display()
    );
    if cfg.workflows.is_empty() {
        println!(
            "  (none — register with `anix-agent wf enable <workflow> --schedule ... --webhook ...`)"
        );
        return ExitCode::SUCCESS;
    }
    for (name, e) in &cfg.workflows {
        let state = if e.enabled { "enabled" } else { "disabled" };
        let mut modes = Vec::new();
        if let Some(ref cron) = e.schedule {
            modes.push(format!("cron=`{cron}`"));
        }
        if let Some(ref wh) = e.webhook {
            modes.push(format!("webhook=/api/workflows/hooks/{}", wh.slug));
        }
        if let Some(ref hv) = e.hive {
            modes.push(format!("hive=[{}]", hv.allow.join(",")));
        }
        if let Some(ref st) = e.store {
            match st.key_prefix.as_deref() {
                Some(p) => modes.push(format!("store={}:{p}*", st.namespace)),
                None => modes.push(format!("store={}", st.namespace)),
            }
        }
        println!(
            "  {:<22} [{:<8}]  {}  {}",
            name,
            state,
            e.path.display(),
            modes.join("  ")
        );
    }
    ExitCode::SUCCESS
}

#[cfg(test)]
mod tests {
    use super::format_argv_compact;

    #[test]
    fn format_argv_compact_truncates_multiline_prompts_to_single_line() {
        let big_prompt =
            "Independent read-only audit (round 1/3).\nLine 2 with lots of details\nLine 3";
        let argv = vec![
            "anix-agent".to_owned(),
            "session".to_owned(),
            "create".to_owned(),
            "--policy".to_owned(),
            "plan".to_owned(),
            big_prompt.to_owned(),
        ];
        let rendered = format_argv_compact(&argv);
        assert!(
            !rendered.contains('\n'),
            "must stay single-line: {rendered}"
        );
        assert!(rendered.contains("Independent read-only audit (round 1/3)."));
        assert!(rendered.contains(&format!("({}B)", big_prompt.len())));
    }
}
