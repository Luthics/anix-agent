//! CLI surface for `anix-agent wf` (`ls`, `run`, `resume`, `status`, `logs`, `answer`,
//! `cancel`, `gc`, `step`, `ask`, `stop`).

use std::fs;
use std::path::PathBuf;
use std::process::ExitCode;

use clap::{Args, Subcommand};

use crate::ask::{AskOptions, answer_waiting_ask, run_ask, run_stop};
use crate::runner::{
    ResumeOptions, RunOptions, cancel_workflow, resume_workflow, run_internal_attempt,
    run_new_workflow,
};
use crate::spec::discover_workflows;
use crate::step::{StepOptions, run_step};
use crate::store::RunStore;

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
        /// Force process-tree suspend immediately instead of prompting on local TTY.
        #[arg(long = "suspend")]
        suspend: bool,
        /// Human-facing question text.
        #[arg(required = true, num_args = 1..)]
        prompt: Vec<String>,
    },
    /// [Inside workflow script] Halt the workflow cleanly as completed or failed (`--fail`).
    Stop {
        /// Mark the workflow run as `failed` instead of `completed`.
        #[arg(long = "fail")]
        fail: bool,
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
            suspend,
            prompt,
        } => run_ask(AskOptions {
            key,
            approve,
            choices,
            schema_file: schema,
            allow_agent,
            suspend,
            prompt: prompt.join(" "),
        }),
        WfCommand::Stop { fail, reason } => {
            let text = reason.join(" ");
            run_stop(fail, (!text.trim().is_empty()).then_some(text))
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
                format!("  [waiting: {}]", ask.step_id)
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
                } else {
                    index.resolved_asks.get(sid).map(|a| {
                        serde_json::json!({
                            "step_id": a.step_id,
                            "kind": "ask",
                            "answer": a.answer,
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
        println!("  waiting ask `{}`: {}", ask.step_id, ask.prompt);
        println!(
            "  tip: anix-agent wf answer {} <value> --resume",
            meta.run_id
        );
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
                    "    [✓] {:<20} exit={} ({}ms)  {:?}",
                    s.step_id, s.exit_code, s.duration_ms, s.argv
                );
            } else if let Some(a) = index.resolved_asks.get(sid) {
                println!("    [?] {:<20} answer={}", a.step_id, a.answer);
            }
        }
    }
    if !index.incomplete_steps.is_empty() {
        for (sid, argv) in &index.incomplete_steps {
            println!("    [~] {:<20} interrupted  {:?}", sid, argv);
        }
    }
    ExitCode::SUCCESS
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
        match fs::read_to_string(&path) {
            Ok(raw) => {
                print!("{raw}");
                ExitCode::SUCCESS
            }
            Err(_) => {
                println!("(no stderr log for `{run_id}`)");
                ExitCode::SUCCESS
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
