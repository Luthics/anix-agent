//! Workflow runner (`wf run`, `wf resume`, `wf cancel`) with process-tree suspension,
//! detached background execution, drift dry-run inspection, and unused-cache warnings.

use std::collections::BTreeMap;
use std::io::{self, Read as _, Write as _};
use std::path::PathBuf;
use std::process::{Command, ExitCode, Stdio};
use std::time::Duration;

use serde::Serialize;

use crate::config::{ConcurrencyPolicy, WorkflowTriggerEntry};
use crate::proc_tree::{ManagedChild, is_pid_alive, kill_pid_tree, open_append_0600};
use crate::spec::{
    WorkflowScope, parse_workflow_metadata, resolve_inputs, resolve_script_invocation,
    resolve_workflow_target,
};
use crate::step::is_risky_step_argv;
use crate::store::{CreateRunOptions, RunMeta, RunStatus, RunStore};
use crate::{
    ENV_WF_ATTEMPT_ID, ENV_WF_DEPTH, ENV_WF_DIR, ENV_WF_FROM_DRIFT, ENV_WF_HOME, ENV_WF_INPUT_FILE,
    ENV_WF_MAX_POLICY, ENV_WF_RUN_ID, ENV_WF_RUNNER_ACTIVE, ENV_WF_TRIGGER_KIND, MAX_WF_DEPTH,
};

#[derive(Debug, Clone)]
pub struct RunOptions {
    pub target: String,
    pub inputs: Vec<String>,
    pub cwd: Option<PathBuf>,
    pub detached: bool,
    pub json: bool,
}

#[derive(Debug, Clone)]
pub struct ResumeOptions {
    pub run_id: String,
    pub from_drift: bool,
    pub dry_run: bool,
    pub yes: bool,
    pub reload: bool,
    pub detached: bool,
    pub json: bool,
}

pub fn run_new_workflow(opts: RunOptions) -> ExitCode {
    let cur_depth: u32 = std::env::var(ENV_WF_DEPTH)
        .ok()
        .and_then(|s| s.trim().parse().ok())
        .unwrap_or(0);
    if cur_depth >= MAX_WF_DEPTH {
        eprintln!(
            "anix-agent wf run: max workflow recursion depth ({MAX_WF_DEPTH}) reached; refusing to spawn nested workflow"
        );
        return ExitCode::from(2);
    }

    let cwd = match opts.cwd {
        Some(p) => p,
        None => match std::env::current_dir() {
            Ok(p) => p,
            Err(err) => {
                eprintln!("anix-agent wf run: failed determining cwd: {err}");
                return ExitCode::FAILURE;
            }
        },
    };
    let discovered = match resolve_workflow_target(&opts.target, &cwd) {
        Ok(d) => d,
        Err(err) => {
            eprintln!("anix-agent wf run: {err}");
            return ExitCode::from(2);
        }
    };
    for warn in &discovered.metadata.ignored_trigger_warnings {
        eprintln!("warning: {warn}");
    }
    let resolved_inputs = match resolve_inputs(&discovered.metadata, &opts.inputs) {
        Ok(v) => v,
        Err(err) => {
            eprintln!("anix-agent wf run: {err}");
            return ExitCode::from(2);
        }
    };

    let store = RunStore::open_default();
    let parent_session_id = std::env::var("ANIX_SESSION_ID")
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty());
    let inherited_max_policy = std::env::var(ENV_WF_MAX_POLICY)
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty());
    let meta = match store.create_run_with_options(
        &discovered.name,
        &discovered.path,
        &cwd,
        discovered.scope,
        "manual",
        resolved_inputs,
        discovered.metadata,
        CreateRunOptions {
            parent_session_id,
            max_policy: inherited_max_policy,
            caller_node: None,
            raw_input_payload: None,
            dedup_key: None,
            queued: false,
        },
    ) {
        Ok(m) => m,
        Err(err) => {
            eprintln!("anix-agent wf run: {err}");
            return ExitCode::FAILURE;
        }
    };

    if opts.detached {
        return spawn_detached_runner(&store, &meta, false, opts.json);
    }
    execute_run_attempt(&store, meta, false, opts.json)
}

pub fn resume_workflow(opts: ResumeOptions) -> ExitCode {
    let store = RunStore::open_default();
    let run_id = match store.resolve_run_id(&opts.run_id) {
        Ok(id) => id,
        Err(err) => {
            eprintln!("anix-agent wf resume: {err}");
            return ExitCode::from(2);
        }
    };
    let mut meta = match store.load_meta(&run_id) {
        Ok(m) => m,
        Err(err) => {
            eprintln!("anix-agent wf resume: {err}");
            return ExitCode::FAILURE;
        }
    };
    if meta.status == RunStatus::Running && meta.runner_pid.is_some_and(is_pid_alive) {
        eprintln!(
            "anix-agent wf resume: run `{run_id}` is already running (pid={})",
            meta.runner_pid.unwrap_or(0)
        );
        return ExitCode::from(2);
    }
    if meta.status == RunStatus::Completed {
        eprintln!("anix-agent wf resume: run `{run_id}` already completed");
        return ExitCode::SUCCESS;
    }
    if meta.status == RunStatus::Waiting
        && let Some(ref ask) = meta.waiting_ask
    {
        eprintln!(
            "anix-agent wf resume: run `{run_id}` is still waiting on ask `{}` (`{}`)\n  answer first with: anix-agent wf answer {run_id} <value> --resume",
            ask.step_id, ask.prompt
        );
        return ExitCode::from(75);
    }
    if meta.status == RunStatus::Waiting
        && let Some(ref ws) = meta.waiting_session
    {
        let node_suffix = ws
            .node
            .as_deref()
            .map(|n| format!("@{n}"))
            .unwrap_or_default();
        eprintln!(
            "anix-agent wf resume: run `{run_id}` is still waiting for session `{}{node_suffix}` on `{}` (deadline unix={}); daemon supervisor will resume automatically when idle",
            ws.session_id, ws.step_id, ws.deadline_unix
        );
        return ExitCode::from(75);
    }

    if opts.from_drift {
        let index = match store.read_journal(&run_id) {
            Ok(i) => i,
            Err(err) => {
                eprintln!("anix-agent wf resume: {err}");
                return ExitCode::FAILURE;
            }
        };
        let drift_step = meta.drift.as_ref().map(|d| d.step_id.as_str());
        let affected: Vec<&crate::store::CommittedStep> = if let Some(ds) = drift_step {
            let mut started = false;
            index
                .step_order
                .iter()
                .filter_map(|sid| {
                    if sid == ds {
                        started = true;
                    }
                    if started {
                        index.finished_steps.get(sid)
                    } else {
                        None
                    }
                })
                .collect()
        } else {
            Vec::new()
        };
        let risky: Vec<(&str, &str)> = affected
            .iter()
            .filter_map(|s| {
                is_risky_step_argv(&s.argv, s.exit_code).map(|r| (s.step_id.as_str(), r))
            })
            .collect();

        if opts.dry_run {
            if opts.json {
                let out = serde_json::json!({
                    "run_id": run_id,
                    "drift_step": drift_step,
                    "affected_steps": affected.iter().map(|s| &s.step_id).collect::<Vec<_>>(),
                    "risky_steps": risky.iter().map(|(id, r)| serde_json::json!({"step_id": id, "risk": r})).collect::<Vec<_>>(),
                });
                println!("{}", serde_json::to_string_pretty(&out).unwrap_or_default());
            } else {
                println!(
                    "◈ dry-run `--from-drift` for `{run_id}` (first drift: {}):",
                    drift_step.unwrap_or("detected dynamically on replay")
                );
                if affected.is_empty() {
                    println!(
                        "  (no previously recorded drift anchor; drift will be evaluated during replay)"
                    );
                } else {
                    for s in &affected {
                        if let Some(risk) = is_risky_step_argv(&s.argv, s.exit_code) {
                            println!("  [RISKY: {risk}] {} -> {:?}", s.step_id, s.argv);
                        } else {
                            println!("  [invalidate] {} -> {:?}", s.step_id, s.argv);
                        }
                    }
                }
            }
            return ExitCode::SUCCESS;
        }

        if !risky.is_empty() && !opts.yes {
            eprintln!(
                "anix-agent wf resume: `--from-drift` would re-execute {} high-risk step(s):",
                risky.len()
            );
            for (sid, reason) in &risky {
                eprintln!("  - {sid}: {reason}");
            }
            eprintln!("  pass `--yes` after reviewing `--dry-run` to proceed.");
            return ExitCode::from(2);
        }
    }

    if opts.reload {
        if let Err(err) = store.reload_snapshot(&meta) {
            eprintln!("anix-agent wf resume: {err}");
            return ExitCode::FAILURE;
        }
        if let Ok(raw) = std::fs::read_to_string(&meta.script_path) {
            meta.metadata = crate::spec::parse_workflow_metadata(&raw);
            let _ = store.save_meta(&meta);
        }
    }

    if opts.detached {
        return spawn_detached_runner(&store, &meta, opts.from_drift, opts.json);
    }
    execute_run_attempt(&store, meta, opts.from_drift, opts.json)
}

pub fn run_internal_attempt(run_id: &str, from_drift: bool) -> ExitCode {
    let store = RunStore::open_default();
    let meta = match store.load_meta(run_id) {
        Ok(m) => m,
        Err(err) => {
            eprintln!("anix-agent wf: {err}");
            return ExitCode::FAILURE;
        }
    };
    execute_run_attempt(&store, meta, from_drift, false)
}

pub fn cancel_workflow(raw_run_id: &str, as_json: bool) -> ExitCode {
    let store = RunStore::open_default();
    let run_id = match store.resolve_run_id(raw_run_id) {
        Ok(id) => id,
        Err(err) => {
            eprintln!("anix-agent wf cancel: {err}");
            return ExitCode::from(2);
        }
    };
    let mut meta = match store.load_meta(&run_id) {
        Ok(m) => m,
        Err(err) => {
            eprintln!("anix-agent wf cancel: {err}");
            return ExitCode::FAILURE;
        }
    };
    if let Some(pid) = meta.runner_pid.take()
        && is_pid_alive(pid)
    {
        kill_pid_tree(pid);
    }
    meta.status = RunStatus::Cancelled;
    meta.waiting_ask = None;
    meta.waiting_until_unix = None;
    meta.waiting_wait_step_id = None;
    meta.queued = false;
    meta.exit_code = Some(130);
    meta.updated_at = workbench_proto::now_rfc3339();
    let _ = store.save_meta(&meta);
    if as_json {
        println!(
            "{}",
            serde_json::json!({ "ok": true, "run_id": run_id, "status": "cancelled" })
        );
    } else {
        println!("◈ cancelled workflow run `{run_id}`");
    }
    ExitCode::SUCCESS
}

/// Outcome of firing an automated or remote trigger (`cron`, `webhook`, `hive`).
#[derive(Debug, Clone, Serialize)]
pub struct TriggerOutcome {
    pub run_id: Option<String>,
    pub status: String,
    pub deduplicated: bool,
    pub queued: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub skipped_reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub runner_pid: Option<u32>,
}

/// Spawn a detached `anix-agent wf run-internal <run_id>` process and return its PID.
pub fn spawn_detached_run_process(
    store: &RunStore,
    meta: &RunMeta,
    from_drift: bool,
) -> Result<u32, String> {
    let exe = std::env::current_exe()
        .map_err(|err| format!("failed resolving current executable: {err}"))?;
    let mut cmd = Command::new(exe);
    cmd.arg("wf").arg("run-internal").arg(&meta.run_id);
    if from_drift {
        cmd.arg("--from-drift");
    }
    // Preserve explicit store root when running in tests or custom `$ANIX_WF_HOME`.
    if let Some(parent) = store.runs_root().parent() {
        cmd.env(ENV_WF_HOME, parent);
    }
    let log_file = open_append_0600(&store.stderr_log_path(&meta.run_id)).ok();
    let err_stdio = log_file
        .as_ref()
        .and_then(|f| f.try_clone().ok())
        .map(Stdio::from)
        .unwrap_or_else(Stdio::null);
    let out_stdio = log_file.map(Stdio::from).unwrap_or_else(Stdio::null);
    cmd.stdin(Stdio::null()).stdout(out_stdio).stderr(err_stdio);
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt as _;
        cmd.process_group(0);
    }
    let child = cmd
        .spawn()
        .map_err(|err| format!("failed launching detached runner: {err}"))?;
    Ok(child.id())
}

/// Shared execution path for cron, webhook, and remote Hive (`cap://wf.<node>`) triggers.
/// Enforces persistent `runs/by-key/` deduplication, `ConcurrencyPolicy` (`skip`/`queue` cap 1/`replace`),
/// untrusted input isolation (`$ANIX_WF_INPUT_FILE`), and `max_policy` clamping metadata.
#[allow(clippy::too_many_arguments)]
pub fn trigger_workflow_run(
    store: &RunStore,
    workflow_name: &str,
    entry: &WorkflowTriggerEntry,
    trigger_kind: &str,
    extra_inputs: BTreeMap<String, String>,
    raw_input_payload: Option<Vec<u8>>,
    caller_node: Option<String>,
    dedup_scope_key: Option<&str>,
    max_policy_override: Option<String>,
) -> Result<TriggerOutcome, String> {
    if let Some(dk) = dedup_scope_key
        && let Some(existing_id) = store.lookup_run_by_key(dk)
    {
        let status = store
            .load_meta(&existing_id)
            .map(|m| m.status.as_str().to_owned())
            .unwrap_or_else(|_| "unknown".to_owned());
        return Ok(TriggerOutcome {
            run_id: Some(existing_id),
            status,
            deduplicated: true,
            queued: false,
            skipped_reason: None,
            runner_pid: None,
        });
    }

    if !entry.path.is_file() {
        return Err(format!(
            "workflow script `{}` not found on disk",
            entry.path.display()
        ));
    }
    let raw_script = std::fs::read_to_string(&entry.path)
        .map_err(|e| format!("failed reading `{}`: {e}", entry.path.display()))?;
    let metadata = parse_workflow_metadata(&raw_script);

    // Check active / already-queued runs for this workflow name.
    let existing = store.list_runs();
    let active: Vec<RunMeta> = existing
        .iter()
        .filter(|m| {
            m.name == workflow_name
                && (m.status == RunStatus::Running || (m.status == RunStatus::Waiting && !m.queued))
        })
        .cloned()
        .collect();
    let already_queued = existing
        .iter()
        .any(|m| m.name == workflow_name && m.status == RunStatus::Waiting && m.queued);

    let mut create_queued = false;
    if !active.is_empty() {
        match entry.concurrency {
            ConcurrencyPolicy::Skip => {
                return Ok(TriggerOutcome {
                    run_id: None,
                    status: "skipped".to_owned(),
                    deduplicated: false,
                    queued: false,
                    skipped_reason: Some("concurrency_skip_active_run".to_owned()),
                    runner_pid: None,
                });
            }
            ConcurrencyPolicy::Queue => {
                if already_queued {
                    return Ok(TriggerOutcome {
                        run_id: None,
                        status: "skipped".to_owned(),
                        deduplicated: false,
                        queued: false,
                        skipped_reason: Some("concurrency_queue_full".to_owned()),
                        runner_pid: None,
                    });
                }
                create_queued = true;
            }
            ConcurrencyPolicy::Replace => {
                for mut prev in active {
                    if let Some(pid) = prev.runner_pid.take()
                        && is_pid_alive(pid)
                    {
                        kill_pid_tree(pid);
                    }
                    prev.status = RunStatus::Cancelled;
                    prev.waiting_ask = None;
                    prev.waiting_until_unix = None;
                    prev.waiting_wait_step_id = None;
                    prev.queued = false;
                    prev.stop_reason = Some(format!("replaced by {trigger_kind} trigger"));
                    prev.exit_code = Some(130);
                    prev.updated_at = workbench_proto::now_rfc3339();
                    let _ = store.save_meta(&prev);
                }
            }
        }
    }

    let mut inputs = entry.default_inputs.clone();
    for (k, v) in extra_inputs {
        inputs.insert(k, v);
    }
    let cwd = entry
        .cwd
        .clone()
        .or_else(|| entry.path.parent().map(|p| p.to_path_buf()))
        .unwrap_or_else(|| PathBuf::from("."));

    // Clamp `max_policy`: remote Hive defaults to `ask` unless explicitly configured.
    let max_policy = max_policy_override
        .or_else(|| entry.max_policy.clone())
        .or_else(|| {
            if trigger_kind == "hive" {
                Some("ask".to_owned())
            } else {
                None
            }
        });

    let meta = store.create_run_with_options(
        workflow_name,
        &entry.path,
        &cwd,
        WorkflowScope::User,
        trigger_kind,
        inputs,
        metadata,
        CreateRunOptions {
            parent_session_id: None,
            max_policy,
            caller_node,
            raw_input_payload,
            dedup_key: dedup_scope_key.map(str::to_owned),
            queued: create_queued,
        },
    )?;

    if let Some(dk) = dedup_scope_key {
        let _ = store.bind_run_by_key(dk, &meta.run_id);
    }

    if create_queued {
        return Ok(TriggerOutcome {
            run_id: Some(meta.run_id),
            status: "queued".to_owned(),
            deduplicated: false,
            queued: true,
            skipped_reason: None,
            runner_pid: None,
        });
    }

    let pid = spawn_detached_run_process(store, &meta, false)?;
    Ok(TriggerOutcome {
        run_id: Some(meta.run_id),
        status: "running".to_owned(),
        deduplicated: false,
        queued: false,
        skipped_reason: None,
        runner_pid: Some(pid),
    })
}

fn spawn_detached_runner(
    store: &RunStore,
    meta: &RunMeta,
    from_drift: bool,
    as_json: bool,
) -> ExitCode {
    match spawn_detached_run_process(store, meta, from_drift) {
        Ok(pid) => {
            if as_json {
                println!(
                    "{}",
                    serde_json::json!({
                        "ok": true,
                        "run_id": meta.run_id,
                        "name": meta.name,
                        "status": "running",
                        "detached": true,
                        "runner_pid": pid,
                    })
                );
            } else {
                println!(
                    "◈ started detached workflow `{}` (run_id={}, pid={})",
                    meta.name, meta.run_id, pid
                );
            }
            ExitCode::SUCCESS
        }
        Err(err) => {
            eprintln!("anix-agent wf: {err}");
            ExitCode::FAILURE
        }
    }
}

fn execute_run_attempt(
    store: &RunStore,
    mut meta: RunMeta,
    from_drift: bool,
    as_json: bool,
) -> ExitCode {
    let snap_path = store.snapshot_path(&meta.run_id);
    let (prog, args) = match resolve_script_invocation(&snap_path, &meta.metadata, cfg!(windows)) {
        Ok(v) => v,
        Err(err) => {
            eprintln!("anix-agent wf: {err}");
            meta.status = RunStatus::Failed;
            meta.stop_reason = Some(err);
            meta.updated_at = workbench_proto::now_rfc3339();
            let _ = store.save_meta(&meta);
            return ExitCode::from(2);
        }
    };

    meta.attempt_seq = meta.attempt_seq.saturating_add(1);
    let attempt_id = format!("att-{}", meta.attempt_seq);
    meta.status = RunStatus::Running;
    meta.queued = false;
    meta.waiting_until_unix = None;
    meta.waiting_wait_step_id = None;
    meta.waiting_session = None;
    meta.runner_pid = Some(std::process::id());
    meta.drift = None;
    meta.stop_reason = None;
    meta.updated_at = workbench_proto::now_rfc3339();
    store.clear_control_signal(&meta.run_id);
    if let Err(err) = store.save_meta(&meta) {
        eprintln!("anix-agent wf: {err}");
        return ExitCode::FAILURE;
    }

    let cur_depth: u32 = std::env::var(ENV_WF_DEPTH)
        .ok()
        .and_then(|s| s.trim().parse().ok())
        .unwrap_or(0);

    let script_stdout = if as_json {
        open_append_0600(&store.artifacts_dir(&meta.run_id).join("stdout.log"))
            .map(Stdio::from)
            .unwrap_or_else(|_| Stdio::null())
    } else {
        Stdio::inherit()
    };

    let mut cmd = Command::new(&prog);
    cmd.args(&args)
        .current_dir(&meta.cwd)
        .env(ENV_WF_RUN_ID, &meta.run_id)
        .env(crate::ENV_WF_NAME, &meta.name)
        .env(ENV_WF_ATTEMPT_ID, &attempt_id)
        .env(ENV_WF_DIR, store.artifacts_dir(&meta.run_id))
        .env(ENV_WF_INPUT_FILE, store.inputs_file_path(&meta.run_id))
        .env(ENV_WF_DEPTH, cur_depth.saturating_add(1).to_string())
        .env(ENV_WF_TRIGGER_KIND, &meta.trigger_kind)
        .env(ENV_WF_RUNNER_ACTIVE, "1")
        .env_remove(crate::ENV_WF_STEP_KEY)
        .env_remove("ANIX_SESSION_ID")
        .stdin(Stdio::null())
        .stdout(script_stdout)
        .stderr(Stdio::piped());

    if let Ok(home) = std::env::var(ENV_WF_HOME)
        && !home.trim().is_empty()
    {
        cmd.env(ENV_WF_HOME, home);
    }
    if let Some(ref max_policy) = meta.max_policy
        && !max_policy.trim().is_empty()
    {
        cmd.env(ENV_WF_MAX_POLICY, max_policy.trim());
    }
    if from_drift {
        cmd.env(ENV_WF_FROM_DRIFT, "1");
    } else {
        cmd.env_remove(ENV_WF_FROM_DRIFT);
    }
    for (k, v) in &meta.inputs {
        let env_name: String = format!(
            "ANIX_INPUT_{}",
            k.chars()
                .map(|c| if c.is_ascii_alphanumeric() {
                    c.to_ascii_uppercase()
                } else {
                    '_'
                })
                .collect::<String>()
        );
        cmd.env(env_name, v);
    }

    let mut managed = match ManagedChild::spawn(cmd) {
        Ok(c) => c,
        Err(err) => {
            eprintln!("anix-agent wf: failed spawning `{prog}`: {err}");
            meta.status = RunStatus::Failed;
            meta.runner_pid = None;
            meta.exit_code = Some(127);
            meta.updated_at = workbench_proto::now_rfc3339();
            let _ = store.save_meta(&meta);
            return ExitCode::from(127);
        }
    };

    // Tee script stderr live both to terminal stderr and `artifacts/stderr.log` (never cached).
    let stderr_pipe = managed.child.stderr.take();
    let stderr_log_path = store.stderr_log_path(&meta.run_id);
    let stderr_thread = std::thread::spawn(move || {
        let Some(mut pipe) = stderr_pipe else {
            return;
        };
        let mut log = open_append_0600(&stderr_log_path).ok();
        let mut buf = [0u8; 4096];
        loop {
            match pipe.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    let slice = &buf[..n];
                    let _ = io::stderr().write_all(slice);
                    let _ = io::stderr().flush();
                    if let Some(ref mut f) = log {
                        let _ = f.write_all(slice);
                    }
                }
                Err(_) => break,
            }
        }
    });

    // Poll child exit alongside `control/signal.json` for process-tree suspend/stop.
    let mut observed_signal = None;
    let raw_exit: i32 = loop {
        if let Some(sig) = store.read_control_signal(&meta.run_id) {
            observed_signal = Some(sig);
            managed.kill_tree();
            store.clear_control_signal(&meta.run_id);
            break 75;
        }
        match managed.try_wait() {
            Ok(Some(status)) => {
                if let Some(sig) = store.read_control_signal(&meta.run_id) {
                    observed_signal = Some(sig);
                    store.clear_control_signal(&meta.run_id);
                }
                break status.code().unwrap_or(1);
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(20)),
            Err(_) => break 1,
        }
    };
    let _ = stderr_thread.join();

    // Reload meta in case `wf ask` / `wf step` enriched `waiting_ask` or `drift`.
    let mut final_meta = store.load_meta(&meta.run_id).unwrap_or(meta);
    final_meta.runner_pid = None;
    final_meta.updated_at = workbench_proto::now_rfc3339();

    let exit_code = if let Some(sig) = observed_signal {
        match sig.kind.as_str() {
            "ask_unavailable" | "suspend_ask" => {
                final_meta.status = RunStatus::Waiting;
                final_meta.exit_code = Some(75);
                let _ = store.save_meta(&final_meta);
                if !as_json {
                    let step_label = sig.step_id.as_deref().unwrap_or("ask");
                    eprintln!(
                        "◈ workflow `{}` paused waiting for `{step_label}` — answer with:\n  anix-agent wf answer {} <value> --resume",
                        final_meta.run_id, final_meta.run_id
                    );
                }
                ExitCode::from(75)
            }
            "suspend_wait" => {
                final_meta.status = RunStatus::Waiting;
                final_meta.exit_code = Some(75);
                let _ = store.save_meta(&final_meta);
                if !as_json {
                    let step_label = sig.step_id.as_deref().unwrap_or("wait");
                    if let Some(ref ws) = final_meta.waiting_session {
                        let node_tag = ws
                            .node
                            .as_deref()
                            .map(|n| format!("@{n}"))
                            .unwrap_or_default();
                        eprintln!(
                            "◈ workflow `{}` suspended waiting for session `{}{node_tag}` on `{step_label}` (deadline unix={}); daemon supervisor will resume automatically when idle",
                            final_meta.run_id, ws.session_id, ws.deadline_unix
                        );
                    } else {
                        let due = final_meta
                            .waiting_until_unix
                            .map(|t| format!("unix={t}"))
                            .unwrap_or_else(|| "scheduled".to_owned());
                        eprintln!(
                            "◈ workflow `{}` suspended on timer `{step_label}` ({due}); daemon supervisor will resume automatically when due",
                            final_meta.run_id
                        );
                    }
                }
                ExitCode::from(75)
            }
            "drift_detected" => {
                final_meta.status = RunStatus::DriftDetected;
                final_meta.exit_code = Some(2);
                let _ = store.save_meta(&final_meta);
                ExitCode::from(2)
            }
            "stop_ok" => {
                final_meta.status = RunStatus::Completed;
                final_meta.stop_reason = sig.reason;
                final_meta.exit_code = Some(0);
                let _ = store.save_meta(&final_meta);
                ExitCode::SUCCESS
            }
            "stop_fail" => {
                final_meta.status = RunStatus::Failed;
                final_meta.stop_reason = sig.reason;
                final_meta.exit_code = Some(1);
                let _ = store.save_meta(&final_meta);
                ExitCode::FAILURE
            }
            "stop_discard" => {
                let run_id = final_meta.run_id.clone();
                let wf_name = final_meta.name.clone();
                let reason = sig.reason.clone();
                let _ = store.discard_run(&run_id, final_meta.dedup_key.as_deref());
                if as_json {
                    println!(
                        "{}",
                        serde_json::json!({
                            "ok": true,
                            "run_id": run_id,
                            "name": wf_name,
                            "status": "discarded",
                            "discarded": true,
                            "exit_code": 0,
                            "stop_reason": reason,
                        })
                    );
                }
                return ExitCode::SUCCESS;
            }
            _ => ExitCode::FAILURE,
        }
    } else if raw_exit == 0 {
        final_meta.status = RunStatus::Completed;
        final_meta.exit_code = Some(0);
        let _ = store.save_meta(&final_meta);

        // Warn when cached steps exist in `steps.jsonl` that were NOT consumed on this replay.
        if let Ok(index) = store.read_journal(&final_meta.run_id) {
            let attempt = store.load_attempt_state(&final_meta.run_id, &attempt_id);
            let unused: Vec<&String> = index
                .step_order
                .iter()
                .filter(|sid| !attempt.consumed.contains(sid))
                .collect();
            if !unused.is_empty() {
                eprintln!(
                    "warning: workflow `{}` completed with {} unconsumed cached step(s) (control flow may have changed): {}",
                    final_meta.run_id,
                    unused.len(),
                    unused
                        .iter()
                        .map(|s| s.as_str())
                        .collect::<Vec<_>>()
                        .join(", ")
                );
            }
        }
        ExitCode::SUCCESS
    } else {
        final_meta.status = RunStatus::Failed;
        final_meta.exit_code = Some(raw_exit);
        let _ = store.save_meta(&final_meta);
        ExitCode::from(u8::try_from(raw_exit).unwrap_or(1).max(1))
    };

    if as_json {
        println!(
            "{}",
            serde_json::json!({
                "ok": final_meta.status == RunStatus::Completed,
                "run_id": final_meta.run_id,
                "name": final_meta.name,
                "status": final_meta.status,
                "exit_code": final_meta.exit_code,
                "waiting_ask": final_meta.waiting_ask,
                "waiting_session": final_meta.waiting_session,
                "drift": final_meta.drift,
                "stop_reason": final_meta.stop_reason,
            })
        );
    }
    exit_code
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::spec::WorkflowScope;
    use crate::store::CreateRunOptions;

    #[test]
    fn stop_discard_signal_deletes_run_dir_and_keeps_dedup_tombstone() {
        let tmp = std::env::temp_dir().join(format!(
            "anix-wf-runner-discard-{}",
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&tmp).unwrap();
        let script = tmp.join("noop-check.sh");
        // Simulate `anix-agent wf stop --discard` by writing the control signal directly using
        // `$ANIX_WF_DIR` (which sits at `<run_dir>/artifacts`) and verifying `$ANIX_WF_NAME` is set.
        std::fs::write(
            &script,
            r#"#!/bin/sh
set -eu
[ "$ANIX_WF_NAME" = "noop-poller" ]
sig_dir="$(dirname "$ANIX_WF_DIR")/control"
printf '{"kind":"stop_discard","reason":"nothing to do"}' > "$sig_dir/signal.json"
sleep 5
"#,
        )
        .unwrap();
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700)).unwrap();
        }

        let store = RunStore::from_root(tmp.join("runs"));
        let dk = "cron:noop-poller:123456";
        let meta = store
            .create_run_with_options(
                "noop-poller",
                &script,
                &tmp,
                WorkflowScope::User,
                "cron",
                BTreeMap::new(),
                crate::spec::WorkflowMetadata::default(),
                CreateRunOptions {
                    dedup_key: Some(dk.to_owned()),
                    ..Default::default()
                },
            )
            .unwrap();
        store.bind_run_by_key(dk, &meta.run_id).unwrap();

        let code = execute_run_attempt(&store, meta.clone(), false, false);
        assert_eq!(code, ExitCode::SUCCESS);
        assert!(!store.run_dir(&meta.run_id).exists());
        assert!(store.list_runs().is_empty());
        assert_eq!(
            store.lookup_run_by_key(dk).as_deref(),
            Some(meta.run_id.as_str())
        );

        let _ = std::fs::remove_dir_all(&tmp);
    }
}
