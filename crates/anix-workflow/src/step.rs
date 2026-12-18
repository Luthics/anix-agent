//! `anix-agent wf step`: memoized, flock-guarded, direct-exec workflow step primitive with
//! `(step_key, per_key_ordinal)` keying, explicit `--stdin` hashing, fail-fast drift detection,
//! `--keep-exit`, `--retry`, `--timeout`, and `--no-cache-output`.

use std::io::{self, Read as _, Write as _};
use std::process::{Command, ExitCode, Stdio};
use std::time::{Duration, Instant};

use crate::proc_tree::ManagedChild;
use crate::store::{ControlSignal, DriftInfo, JournalEntry, RunStatus, RunStore};
use crate::{
    ENV_WF_ATTEMPT_ID, ENV_WF_FROM_DRIFT, ENV_WF_RUN_ID, ENV_WF_STEP_KEY, sha256_hex,
    validate_step_key,
};

#[derive(Debug, Clone)]
pub struct StepOptions {
    pub key: String,
    pub keep_exit: bool,
    pub read_stdin: bool,
    pub retry: u32,
    pub timeout_sec: Option<u64>,
    pub no_cache_output: bool,
    pub argv: Vec<String>,
}

/// Compute a deterministic SHA-256 digest over `(argv, stdin_bytes, keep_exit)`.
pub fn compute_argv_hash(argv: &[String], stdin_bytes: Option<&[u8]>, keep_exit: bool) -> String {
    let argv_json = serde_json::to_string(argv).unwrap_or_default();
    let stdin_hash = stdin_bytes.map(sha256_hex).unwrap_or_default();
    let raw = format!("{argv_json}\0{stdin_hash}\0{}", u8::from(keep_exit));
    sha256_hex(raw.as_bytes())
}

/// Inspect differing tokens between `old_argv` and `new_argv` to provide an actionable hint when
/// a script accidentally embeds volatile values (timestamps, git SHAs, UUIDs) outside `wf step`.
pub fn drift_prescription_hint(old_argv: &[String], new_argv: &[String]) -> Option<String> {
    let looks_volatile = |s: &str| {
        // 40-char hex git SHA, 32-char UUID hex, or 10+ digit unix timestamp token.
        let is_hex_hash = (s.len() == 40 || s.len() == 32 || s.len() == 64)
            && s.bytes().all(|b| b.is_ascii_hexdigit());
        let has_epoch_digits = s
            .split(|c: char| !c.is_ascii_digit())
            .any(|tok| tok.len() >= 10 && tok.len() <= 13);
        let has_iso_ts = s.contains("202") && s.contains('T') && s.contains(':');
        is_hex_hash || has_epoch_digits || has_iso_ts
    };
    let volatile_diff = old_argv
        .iter()
        .zip(new_argv.iter())
        .any(|(a, b)| a != b && (looks_volatile(a) || looks_volatile(b)));
    if volatile_diff {
        Some(
            "Diff contains volatile timestamp/SHA/ID tokens — capture volatile values inside an earlier `wf step` (e.g. `ts=$(anix-agent wf step ts -- date +%s)`) so replay stays stable.".to_owned(),
        )
    } else {
        None
    }
}

/// Check whether a committed step argv represents a high-risk external side effect or LLM turn
/// (highlighted during `wf resume --from-drift --dry-run` and gated behind `--yes`).
pub fn is_risky_step_argv(argv: &[String], exit_code: i32) -> Option<&'static str> {
    if exit_code == 124 {
        return Some("unknown/timed-out outcome (may have side effects)");
    }
    let joined = argv.join(" ").to_ascii_lowercase();
    if joined.contains("session send")
        || joined.contains("session create")
        || joined.contains("acp run")
    {
        return Some("LLM agent session turn");
    }
    if joined.contains("hive call")
        || joined.contains("hive exec")
        || joined.contains("hive notify")
    {
        return Some("remote Hive / IoT device action");
    }
    None
}

pub fn run_step(opts: StepOptions) -> ExitCode {
    // Hard nesting guard: refuse nested `wf step` inside an active step!
    if let Ok(existing_step) = std::env::var(ENV_WF_STEP_KEY)
        && !existing_step.trim().is_empty()
    {
        eprintln!(
            "anix-agent wf step: nested `wf step` inside active step `{}` is forbidden",
            existing_step.trim()
        );
        return ExitCode::from(2);
    }

    let run_id = match std::env::var(ENV_WF_RUN_ID) {
        Ok(v) if !v.trim().is_empty() => v.trim().to_owned(),
        _ => {
            eprintln!(
                "anix-agent wf step: `{ENV_WF_RUN_ID}` is not set (run scripts through `anix-agent wf run <workflow>`)"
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
            eprintln!("anix-agent wf step: {err}");
            return ExitCode::from(2);
        }
    };
    if opts.keep_exit && opts.retry > 0 {
        eprintln!(
            "anix-agent wf step: `--keep-exit` and `--retry` are mutually exclusive (`--keep-exit` caches non-zero exit codes as deterministic observations)"
        );
        return ExitCode::from(2);
    }
    if opts.argv.is_empty() {
        eprintln!("anix-agent wf step: missing command after `--`");
        return ExitCode::from(2);
    }

    let stdin_bytes = if opts.read_stdin {
        let mut buf = Vec::new();
        if let Err(err) = io::stdin().read_to_end(&mut buf) {
            eprintln!("anix-agent wf step: failed reading `--stdin`: {err}");
            return ExitCode::FAILURE;
        }
        Some(buf)
    } else {
        None
    };

    let argv_hash = compute_argv_hash(&opts.argv, stdin_bytes.as_deref(), opts.keep_exit);
    let store = RunStore::open_default();

    // Phase 1: Atomically allocate `(step_key, ordinal)` and inspect journal under `steps.lock`.
    let (ordinal, step_id, step_lock) = {
        let _jlock = match store.lock_journal(&run_id) {
            Ok(l) => l,
            Err(err) => {
                eprintln!("anix-agent wf step: {err}");
                return ExitCode::FAILURE;
            }
        };
        let (ordinal, step_id, mut attempt_state) =
            match store.allocate_step_ordinal_locked(&run_id, &attempt_id, &step_key) {
                Ok(v) => v,
                Err(err) => {
                    eprintln!("anix-agent wf step: {err}");
                    return ExitCode::from(2);
                }
            };
        let index = match store.read_journal(&run_id) {
            Ok(i) => i,
            Err(err) => {
                eprintln!("anix-agent wf step: {err}");
                return ExitCode::FAILURE;
            }
        };

        if let Some(committed) = index.finished_steps.get(&step_id) {
            if committed.argv_hash == argv_hash {
                // Exact replay hit!
                match store.load_step_stdout(&run_id, committed) {
                    Ok(bytes) => {
                        if !bytes.is_empty() {
                            let mut out = io::stdout().lock();
                            let _ = out.write_all(&bytes);
                            let _ = out.flush();
                        }
                        let _ = store.mark_step_consumed_locked(&run_id, &attempt_id, &step_id);
                        return ExitCode::from(u8::try_from(committed.exit_code).unwrap_or(1));
                    }
                    Err(err) => {
                        eprintln!("anix-agent wf step: {err}");
                        return ExitCode::FAILURE;
                    }
                }
            }

            // Drift detected!
            let allow_from_drift = std::env::var(ENV_WF_FROM_DRIFT)
                .ok()
                .is_some_and(|v| v == "1" || v.eq_ignore_ascii_case("true"));
            if allow_from_drift && !attempt_state.drift_truncated {
                if let Err(err) = store.truncate_journal_from_step_locked(&run_id, &step_id) {
                    eprintln!("anix-agent wf step: failed truncating journal on drift: {err}");
                    return ExitCode::FAILURE;
                }
                attempt_state.drift_truncated = true;
                let _ = store.save_attempt_state(&run_id, &attempt_id, &attempt_state);
            } else if !allow_from_drift {
                let hint = drift_prescription_hint(&committed.argv, &opts.argv);
                let drift = DriftInfo {
                    step_id: step_id.clone(),
                    old_argv: committed.argv.clone(),
                    new_argv: opts.argv.clone(),
                    old_hash: committed.argv_hash.clone(),
                    new_hash: argv_hash.clone(),
                    hint: hint.clone(),
                };
                if let Ok(mut meta) = store.load_meta(&run_id) {
                    meta.status = RunStatus::DriftDetected;
                    meta.drift = Some(drift);
                    meta.updated_at = workbench_proto::now_rfc3339();
                    let _ = store.save_meta(&meta);
                }
                let _ = store.write_control_signal(
                    &run_id,
                    &ControlSignal {
                        kind: "drift_detected".to_owned(),
                        step_id: Some(step_id.clone()),
                        reason: hint.clone(),
                    },
                );
                eprintln!(
                    "anix-agent wf step: replay drift detected at `{step_id}`!\n  cached argv: {:?}\n  current argv: {:?}",
                    committed.argv, opts.argv
                );
                if let Some(h) = hint {
                    eprintln!("  hint: {h}");
                }
                eprintln!(
                    "  action: inspect with `anix-agent wf resume {run_id} --from-drift --dry-run`"
                );
                // Give the runner a moment to reap the process tree cleanly.
                std::thread::sleep(Duration::from_millis(250));
                return ExitCode::from(2);
            }
        }

        let step_lock = match store.try_acquire_step_lock(&run_id, &step_id) {
            Ok(l) => l,
            Err(err) => {
                eprintln!("anix-agent wf step: {err}");
                return ExitCode::from(2);
            }
        };
        if let Err(err) = store.append_journal_locked(
            &run_id,
            &JournalEntry::StepStarted {
                step_id: step_id.clone(),
                step_key: step_key.clone(),
                ordinal,
                argv: opts.argv.clone(),
                argv_hash: argv_hash.clone(),
                keep_exit: opts.keep_exit,
                ts: workbench_proto::now_rfc3339(),
            },
        ) {
            eprintln!("anix-agent wf step: {err}");
            return ExitCode::FAILURE;
        }
        (ordinal, step_id, step_lock)
    };

    // Phase 2: Execute `argv` directly (no implicit shell!) with optional retry and timeout.
    let max_tries = opts.retry.saturating_add(1);
    let mut final_exit: i32 = 1;
    let mut final_stdout: Vec<u8> = Vec::new();
    let started_all = Instant::now();

    for try_idx in 0..max_tries {
        if try_idx > 0 {
            let backoff_ms = 250u64.saturating_mul(1u64 << try_idx.min(4));
            std::thread::sleep(Duration::from_millis(backoff_ms));
        }
        let (code, stdout_bytes) = execute_argv_direct(
            &opts.argv,
            &step_id,
            stdin_bytes.as_deref(),
            opts.timeout_sec,
        );
        final_exit = code;
        final_stdout = stdout_bytes;
        if code == 0 || opts.keep_exit {
            break;
        }
    }

    let duration_ms = started_all.elapsed().as_millis() as u64;

    // Emit captured stdout verbatim to parent stdout.
    if !final_stdout.is_empty() {
        let mut out = io::stdout().lock();
        let _ = out.write_all(&final_stdout);
        let _ = out.flush();
    }

    // Phase 3: Commit result to journal under `steps.lock`, then release `step_lock`.
    {
        let _jlock = match store.lock_journal(&run_id) {
            Ok(l) => l,
            Err(err) => {
                eprintln!("anix-agent wf step: {err}");
                drop(step_lock);
                return ExitCode::FAILURE;
            }
        };
        if final_exit == 0 || opts.keep_exit {
            let (stdout_b64, stdout_artifact) = match store.store_step_stdout(
                &run_id,
                &step_id,
                &final_stdout,
                opts.no_cache_output,
            ) {
                Ok(pair) => pair,
                Err(err) => {
                    eprintln!("anix-agent wf step: {err}");
                    drop(step_lock);
                    return ExitCode::FAILURE;
                }
            };
            let _ = store.append_journal_locked(
                &run_id,
                &JournalEntry::StepFinished {
                    step_id: step_id.clone(),
                    step_key,
                    ordinal,
                    argv: opts.argv,
                    argv_hash,
                    keep_exit: opts.keep_exit,
                    exit_code: final_exit,
                    duration_ms,
                    stdout_b64,
                    stdout_artifact,
                    output_omitted: opts.no_cache_output,
                    ts: workbench_proto::now_rfc3339(),
                },
            );
            let _ = store.mark_step_consumed_locked(&run_id, &attempt_id, &step_id);
        } else {
            let _ = store.append_journal_locked(
                &run_id,
                &JournalEntry::StepFailed {
                    step_id,
                    step_key,
                    ordinal,
                    argv: opts.argv,
                    argv_hash,
                    exit_code: final_exit,
                    duration_ms,
                    ts: workbench_proto::now_rfc3339(),
                },
            );
        }
    }
    drop(step_lock);

    if final_exit == 0 {
        ExitCode::SUCCESS
    } else {
        ExitCode::from(u8::try_from(final_exit).unwrap_or(1).max(1))
    }
}

fn execute_argv_direct(
    argv: &[String],
    step_id: &str,
    stdin_bytes: Option<&[u8]>,
    timeout_sec: Option<u64>,
) -> (i32, Vec<u8>) {
    let mut cmd = Command::new(&argv[0]);
    if argv.len() > 1 {
        cmd.args(&argv[1..]);
    }
    cmd.env(ENV_WF_STEP_KEY, step_id)
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit());
    if stdin_bytes.is_some() {
        cmd.stdin(Stdio::piped());
    } else {
        cmd.stdin(Stdio::null());
    }

    let mut managed = match ManagedChild::spawn(cmd) {
        Ok(c) => c,
        Err(err) => {
            eprintln!("anix-agent wf step: failed spawning `{}`: {err}", argv[0]);
            return (127, Vec::new());
        }
    };

    if let Some(bytes) = stdin_bytes
        && let Some(mut stdin_pipe) = managed.child.stdin.take()
    {
        let owned = bytes.to_vec();
        std::thread::spawn(move || {
            let _ = stdin_pipe.write_all(&owned);
        });
    }

    let stdout_pipe = managed.child.stdout.take();
    let out_reader = std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(mut p) = stdout_pipe {
            let _ = p.read_to_end(&mut buf);
        }
        buf
    });

    let deadline = timeout_sec.map(|s| Instant::now() + Duration::from_secs(s.max(1)));
    let exit_code = loop {
        match managed.try_wait() {
            Ok(Some(status)) => break status.code().unwrap_or(1),
            Ok(None) => {
                if let Some(dl) = deadline
                    && Instant::now() >= dl
                {
                    managed.kill_tree();
                    eprintln!(
                        "anix-agent wf step: `{step_id}` timed out after {}s",
                        timeout_sec.unwrap_or(0)
                    );
                    break 124;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(_) => break 1,
        }
    };

    let stdout_bytes = out_reader.join().unwrap_or_default();
    (exit_code, stdout_bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn drift_prescription_detects_timestamp_and_sha_diffs() {
        let old = vec!["git".into(), "show".into(), "a".repeat(40)];
        let new = vec!["git".into(), "show".into(), "b".repeat(40)];
        assert!(drift_prescription_hint(&old, &new).is_some());

        let old_ts = vec!["echo".into(), "goal-1760000001.wal".into()];
        let new_ts = vec!["echo".into(), "goal-1760000099.wal".into()];
        assert!(drift_prescription_hint(&old_ts, &new_ts).is_some());

        let plain_a = vec!["cargo".into(), "test".into()];
        let plain_b = vec!["cargo".into(), "check".into()];
        assert!(drift_prescription_hint(&plain_a, &plain_b).is_none());
    }

    #[test]
    fn argv_hash_incorporates_stdin_and_keep_exit() {
        let argv = vec!["cat".into()];
        let h_none = compute_argv_hash(&argv, None, false);
        let h_a = compute_argv_hash(&argv, Some(b"alpha"), false);
        let h_b = compute_argv_hash(&argv, Some(b"beta"), false);
        let h_keep = compute_argv_hash(&argv, Some(b"alpha"), true);
        assert_ne!(h_none, h_a);
        assert_ne!(h_a, h_b);
        assert_ne!(h_a, h_keep);
    }
}
