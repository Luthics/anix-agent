//! Durable `anix-agent wf wait <key> (--for <DUR> | --until <RFC3339>)` timer primitive.
//!
//! Short waits (`<= 60s` without `--suspend`) sleep in-process and commit immediately; longer
//! waits persist `waiting_until_unix` in `meta.json` and signal the runner to terminate the
//! script process tree (zero idle OS processes), allowing the daemon supervisor to wake and
//! resume the run precisely when due.

use std::process::ExitCode;
use std::time::Duration;

use crate::config::parse_duration_secs;
use crate::store::{ControlSignal, JournalEntry, RunStatus, RunStore};
use crate::{
    ENV_WF_ATTEMPT_ID, ENV_WF_RUN_ID, ENV_WF_RUNNER_ACTIVE, ENV_WF_STEP_KEY, validate_step_key,
};

const INLINE_WAIT_MAX_SECS: i64 = 60;

#[derive(Debug, Clone)]
pub struct WaitOptions {
    pub key: String,
    pub duration: Option<String>,
    pub until: Option<String>,
    pub suspend: bool,
}

pub fn run_wait(opts: WaitOptions) -> ExitCode {
    if let Ok(existing_step) = std::env::var(ENV_WF_STEP_KEY)
        && !existing_step.trim().is_empty()
    {
        eprintln!(
            "anix-agent wf wait: nested `wf wait` inside active step `{}` is forbidden",
            existing_step.trim()
        );
        return ExitCode::from(2);
    }
    let run_id = match std::env::var(ENV_WF_RUN_ID) {
        Ok(v) if !v.trim().is_empty() => v.trim().to_owned(),
        _ => {
            eprintln!(
                "anix-agent wf wait: `{ENV_WF_RUN_ID}` is not set (run scripts through `anix-agent wf run <workflow>`)"
            );
            return ExitCode::from(2);
        }
    };
    let attempt_id = std::env::var(ENV_WF_ATTEMPT_ID)
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "att-1".to_owned());

    let step_key = match validate_step_key(&opts.key) {
        Ok(k) => k,
        Err(err) => {
            eprintln!("anix-agent wf wait: {err}");
            return ExitCode::from(2);
        }
    };

    let now_unix = workbench_proto::now_unix_secs();
    let wake_at_unix = match (opts.duration.as_deref(), opts.until.as_deref()) {
        (Some(dur), None) => match parse_duration_secs(dur) {
            Ok(secs) => now_unix.saturating_add(secs as i64),
            Err(err) => {
                eprintln!("anix-agent wf wait: {err}");
                return ExitCode::from(2);
            }
        },
        (None, Some(ts)) => match workbench_proto::parse_rfc3339_unix(ts.trim()) {
            Some(unix) => unix,
            None => {
                eprintln!(
                    "anix-agent wf wait: invalid RFC 3339 timestamp `{ts}` (example: `2026-12-19T09:00:00Z`)"
                );
                return ExitCode::from(2);
            }
        },
        _ => {
            eprintln!(
                "anix-agent wf wait: specify exactly one of `--for <DUR>` or `--until <RFC3339>`"
            );
            return ExitCode::from(2);
        }
    };

    let store = RunStore::open_default();
    let (ordinal, step_id) = {
        let _jlock = match store.lock_journal(&run_id) {
            Ok(l) => l,
            Err(err) => {
                eprintln!("anix-agent wf wait: {err}");
                return ExitCode::FAILURE;
            }
        };
        let (ordinal, step_id, _) =
            match store.allocate_step_ordinal_locked(&run_id, &attempt_id, &step_key) {
                Ok(v) => v,
                Err(err) => {
                    eprintln!("anix-agent wf wait: {err}");
                    return ExitCode::from(2);
                }
            };
        let index = match store.read_journal(&run_id) {
            Ok(i) => i,
            Err(err) => {
                eprintln!("anix-agent wf wait: {err}");
                return ExitCode::FAILURE;
            }
        };
        if index.completed_waits.contains_key(&step_id) {
            let _ = store.mark_step_consumed_locked(&run_id, &attempt_id, &step_id);
            return ExitCode::SUCCESS;
        }
        (ordinal, step_id)
    };

    let remaining = wake_at_unix - workbench_proto::now_unix_secs();
    if !opts.suspend && remaining <= INLINE_WAIT_MAX_SECS {
        if remaining > 0 {
            std::thread::sleep(Duration::from_secs(remaining as u64));
        }
        if let Ok(_jlock) = store.lock_journal(&run_id) {
            let _ = store.append_journal_locked(
                &run_id,
                &JournalEntry::WaitCompleted {
                    step_id: step_id.clone(),
                    step_key,
                    ordinal,
                    wake_at_unix,
                    ts: workbench_proto::now_rfc3339(),
                },
            );
            let _ = store.mark_step_consumed_locked(&run_id, &attempt_id, &step_id);
        }
        return ExitCode::SUCCESS;
    }

    // Long wait or explicit `--suspend`: persist wake deadline and ask runner to reap process tree.
    if let Ok(mut meta) = store.load_meta(&run_id) {
        meta.status = RunStatus::Waiting;
        meta.waiting_until_unix = Some(wake_at_unix);
        meta.waiting_wait_step_id = Some(step_id.clone());
        meta.updated_at = workbench_proto::now_rfc3339();
        let _ = store.save_meta(&meta);
    }
    let _ = store.write_control_signal(
        &run_id,
        &ControlSignal {
            kind: "suspend_wait".to_owned(),
            step_id: Some(step_id),
            reason: Some(format!("wake_at_unix={wake_at_unix}")),
        },
    );
    if std::env::var(ENV_WF_RUNNER_ACTIVE).ok().as_deref() == Some("1") {
        for _ in 0..100 {
            std::thread::sleep(Duration::from_millis(50));
        }
    }
    ExitCode::from(75)
}

/// Complete a due suspended `wf wait` step on `run_id` so the daemon scheduler can resume it.
pub fn complete_due_wait(store: &RunStore, run_id: &str) -> Result<bool, String> {
    let _jlock = store.lock_journal(run_id)?;
    let mut meta = store.load_meta(run_id)?;
    let Some(wake_at) = meta.waiting_until_unix else {
        return Ok(false);
    };
    if workbench_proto::now_unix_secs() < wake_at {
        return Ok(false);
    }
    let step_id = meta
        .waiting_wait_step_id
        .take()
        .unwrap_or_else(|| "wait#1".to_owned());
    let (step_key, ordinal) = step_id
        .rsplit_once('#')
        .and_then(|(k, n)| n.parse::<u64>().ok().map(|o| (k.to_owned(), o)))
        .unwrap_or_else(|| (step_id.clone(), 1));
    store.append_journal_locked(
        run_id,
        &JournalEntry::WaitCompleted {
            step_id,
            step_key,
            ordinal,
            wake_at_unix: wake_at,
            ts: workbench_proto::now_rfc3339(),
        },
    )?;
    meta.waiting_until_unix = None;
    meta.status = RunStatus::Interrupted;
    meta.updated_at = workbench_proto::now_rfc3339();
    store.save_meta(&meta)?;
    Ok(true)
}
