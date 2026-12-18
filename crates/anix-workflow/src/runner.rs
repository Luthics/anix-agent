//! Workflow runner (`wf run`, `wf resume`, `wf cancel`) with process-tree suspension,
//! detached background execution, drift dry-run inspection, and unused-cache warnings.

use std::io::{self, Read as _, Write as _};
use std::path::PathBuf;
use std::process::{Command, ExitCode, Stdio};
use std::time::Duration;

use crate::proc_tree::{ManagedChild, is_pid_alive, kill_pid_tree, open_append_0600};
use crate::spec::{resolve_inputs, resolve_script_invocation, resolve_workflow_target};
use crate::step::is_risky_step_argv;
use crate::store::{RunMeta, RunStatus, RunStore};
use crate::{
    ENV_WF_ATTEMPT_ID, ENV_WF_DEPTH, ENV_WF_DIR, ENV_WF_FROM_DRIFT, ENV_WF_HOME, ENV_WF_INPUT_FILE,
    ENV_WF_RUN_ID, ENV_WF_RUNNER_ACTIVE, ENV_WF_TRIGGER_KIND, MAX_WF_DEPTH,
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
    let meta = match store.create_run(
        &discovered.name,
        &discovered.path,
        &cwd,
        discovered.scope,
        "manual",
        resolved_inputs,
        discovered.metadata,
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

fn spawn_detached_runner(
    store: &RunStore,
    meta: &RunMeta,
    from_drift: bool,
    as_json: bool,
) -> ExitCode {
    let exe = match std::env::current_exe() {
        Ok(p) => p,
        Err(err) => {
            eprintln!("anix-agent wf: failed resolving current executable: {err}");
            return ExitCode::FAILURE;
        }
    };
    let mut cmd = Command::new(exe);
    cmd.arg("wf").arg("run-internal").arg(&meta.run_id);
    if from_drift {
        cmd.arg("--from-drift");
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
    match cmd.spawn() {
        Ok(child) => {
            if as_json {
                println!(
                    "{}",
                    serde_json::json!({
                        "ok": true,
                        "run_id": meta.run_id,
                        "name": meta.name,
                        "status": "running",
                        "detached": true,
                        "runner_pid": child.id(),
                    })
                );
            } else {
                println!(
                    "◈ started detached workflow `{}` (run_id={}, pid={})",
                    meta.name,
                    meta.run_id,
                    child.id()
                );
            }
            ExitCode::SUCCESS
        }
        Err(err) => {
            eprintln!("anix-agent wf: failed launching detached runner: {err}");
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
        .env(ENV_WF_ATTEMPT_ID, &attempt_id)
        .env(ENV_WF_DIR, store.artifacts_dir(&meta.run_id))
        .env(ENV_WF_INPUT_FILE, store.inputs_file_path(&meta.run_id))
        .env(ENV_WF_DEPTH, cur_depth.saturating_add(1).to_string())
        .env(ENV_WF_TRIGGER_KIND, &meta.trigger_kind)
        .env(ENV_WF_RUNNER_ACTIVE, "1")
        .env_remove(crate::ENV_WF_STEP_KEY)
        .stdin(Stdio::null())
        .stdout(script_stdout)
        .stderr(Stdio::piped());

    if let Ok(home) = std::env::var(ENV_WF_HOME)
        && !home.trim().is_empty()
    {
        cmd.env(ENV_WF_HOME, home);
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
                "drift": final_meta.drift,
                "stop_reason": final_meta.stop_reason,
            })
        );
    }
    exit_code
}
