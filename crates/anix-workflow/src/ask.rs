//! Human-in-the-loop `wf ask`, `wf answer`, and `wf stop` primitives.
//!
//! Suspension never relies on shell exit codes: when a human answer cannot be obtained inline
//! (no TTY / headless / external answer required), `wf ask` persists `WaitingAskState` in
//! `meta.json` and emits `control/signal.json` so the runner cleanly terminates the script
//! process tree and exits `75` (`EX_TEMPFAIL`).

use std::fs::{self, OpenOptions};
use std::io::{self, BufRead as _, BufReader, Write as _};
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;

use crate::store::{
    AskAssurance, AskKind, ControlSignal, JournalEntry, RunStatus, RunStore, WaitingAskState,
};
use crate::{
    ENV_WF_ATTEMPT_ID, ENV_WF_RUN_ID, ENV_WF_RUNNER_ACTIVE, ENV_WF_STEP_KEY, sanitize_display_text,
    sha256_hex, validate_step_key,
};

#[derive(Debug, Clone)]
pub struct AskOptions {
    pub key: String,
    pub approve: bool,
    pub choices: Option<String>,
    pub schema_file: Option<PathBuf>,
    pub allow_agent: bool,
    pub assurance: AskAssurance,
    pub suspend: bool,
    pub prompt: String,
}

/// Caller provenance checked against `WaitingAskState.assurance` and `allow_agent`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AnswerCallerKind {
    LocalCli,
    WebUi,
    SignedHitl,
    Channel,
    Agent,
}

/// Enforce `allow_agent` and `AskAssurance` (`signed` / `session` / `any`).
pub fn validate_answer_authority(
    waiting: &WaitingAskState,
    caller: AnswerCallerKind,
) -> Result<(), String> {
    if caller == AnswerCallerKind::Agent && !waiting.allow_agent {
        return Err(
            "agent/subagent callers may not self-approve `wf ask` gates unless the workflow explicitly passes `--allow-agent`"
                .to_owned(),
        );
    }
    match waiting.assurance {
        AskAssurance::Signed => {
            if caller != AnswerCallerKind::SignedHitl {
                return Err(
                    "this `wf ask` gate requires `assurance=signed` (Android HITL P-256 signed receipt)"
                        .to_owned(),
                );
            }
        }
        AskAssurance::Session => {
            if caller == AnswerCallerKind::Channel {
                return Err(
                    "this `wf ask` gate requires `assurance=session` (WebUI/TUI/CLI/HITL); external chat channels may only notify"
                        .to_owned(),
                );
            }
        }
        AskAssurance::Any => {}
    }
    Ok(())
}

fn build_ask_kind(opts: &AskOptions) -> Result<AskKind, String> {
    let modes = usize::from(opts.approve)
        + usize::from(opts.choices.is_some())
        + usize::from(opts.schema_file.is_some());
    if modes > 1 {
        return Err("specify at most one of `--approve`, `--choices`, or `--schema`".to_owned());
    }
    if opts.approve {
        return Ok(AskKind::Approve);
    }
    if let Some(ref raw) = opts.choices {
        let choices: Vec<String> = raw
            .split(',')
            .map(|s| sanitize_display_text(s).trim().to_owned())
            .filter(|s| !s.is_empty())
            .collect();
        if choices.is_empty() {
            return Err("`--choices` must include at least one non-empty option".to_owned());
        }
        return Ok(AskKind::Choices { choices });
    }
    if let Some(ref path) = opts.schema_file {
        let raw = fs::read_to_string(path)
            .map_err(|e| format!("failed reading --schema `{}`: {e}", path.display()))?;
        let schema: serde_json::Value = serde_json::from_str(&raw)
            .map_err(|e| format!("invalid JSON schema in `{}`: {e}", path.display()))?;
        return Ok(AskKind::Schema { schema });
    }
    // Default to binary approve when no mode flag was specified.
    Ok(AskKind::Approve)
}

/// Validate and normalize a human answer against `AskKind`.
pub fn validate_ask_answer(ask: &AskKind, raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    match ask {
        AskKind::Approve => match trimmed.to_ascii_lowercase().as_str() {
            "y" | "yes" | "allow" | "allow_once" | "approve" | "true" | "1" => {
                Ok("allow".to_owned())
            }
            "n" | "no" | "deny" | "reject" | "false" | "0" => Ok("deny".to_owned()),
            _ => Err(format!(
                "invalid approval decision `{trimmed}`: expected `allow`/`yes` or `deny`/`no`"
            )),
        },
        AskKind::Choices { choices } => {
            if let Ok(idx) = trimmed.parse::<usize>()
                && idx >= 1
                && idx <= choices.len()
            {
                return Ok(choices[idx - 1].clone());
            }
            if let Some(found) = choices.iter().find(|c| c.eq_ignore_ascii_case(trimmed)) {
                return Ok(found.clone());
            }
            Err(format!(
                "invalid choice `{trimmed}`: expected one of [{}] (or 1..={})",
                choices.join(", "),
                choices.len()
            ))
        }
        AskKind::Schema { .. } => {
            if trimmed.is_empty() {
                return Err("schema response must not be empty".to_owned());
            }
            let parsed: serde_json::Value = serde_json::from_str(trimmed)
                .map_err(|e| format!("schema response must be valid JSON: {e}"))?;
            Ok(parsed.to_string())
        }
    }
}

/// Attempt an interactive terminal prompt via `/dev/tty` (Unix) or `CONIN$` / `CONOUT$` (Windows).
/// Returns `Ok(None)` when no interactive controlling terminal is attached.
fn prompt_via_tty(prompt: &str, ask: &AskKind) -> Result<Option<String>, String> {
    #[cfg(unix)]
    let tty_res = OpenOptions::new().read(true).write(true).open("/dev/tty");
    #[cfg(windows)]
    let tty_res = OpenOptions::new().read(true).write(true).open("CONIN$");

    #[cfg(unix)]
    let Ok(mut tty) = tty_res else {
        return Ok(None);
    };
    #[cfg(windows)]
    let Ok(tty) = tty_res else {
        return Ok(None);
    };

    let write_prompt = |text: &str, #[cfg(unix)] tty: &mut fs::File| -> io::Result<()> {
        #[cfg(unix)]
        {
            tty.write_all(text.as_bytes())?;
            tty.flush()
        }
        #[cfg(windows)]
        {
            if let Ok(mut out) = OpenOptions::new().write(true).open("CONOUT$") {
                out.write_all(text.as_bytes())?;
                out.flush()
            } else {
                let mut err = io::stderr().lock();
                err.write_all(text.as_bytes())?;
                err.flush()
            }
        }
    };

    let header = match ask {
        AskKind::Approve => format!("\n◈ [wf ask] {prompt}\n  Approve? [y/N]: "),
        AskKind::Choices { choices } => {
            let mut s = format!("\n◈ [wf ask] {prompt}\n");
            for (i, c) in choices.iter().enumerate() {
                s.push_str(&format!("  {}) {c}\n", i + 1));
            }
            s.push_str("  Select choice (number or label): ");
            s
        }
        AskKind::Schema { .. } => {
            format!("\n◈ [wf ask] {prompt}\n  Enter JSON response: ")
        }
    };
    #[cfg(unix)]
    let write_res = write_prompt(&header, &mut tty);
    #[cfg(windows)]
    let write_res = write_prompt(&header);
    if write_res.is_err() {
        return Ok(None);
    }

    let mut reader = BufReader::new(tty);
    let mut line = String::new();
    match reader.read_line(&mut line) {
        Ok(0) => Ok(None),
        Ok(_) => {
            let raw = line.trim();
            if raw.is_empty() && matches!(ask, AskKind::Approve) {
                return Ok(Some("deny".to_owned()));
            }
            let validated = validate_ask_answer(ask, raw)?;
            Ok(Some(validated))
        }
        Err(err) => Err(format!("failed reading TTY response: {err}")),
    }
}

pub fn run_ask(opts: AskOptions) -> ExitCode {
    if let Ok(existing_step) = std::env::var(ENV_WF_STEP_KEY)
        && !existing_step.trim().is_empty()
    {
        eprintln!(
            "anix-agent wf ask: nested `wf ask` inside active step `{}` is forbidden",
            existing_step.trim()
        );
        return ExitCode::from(2);
    }
    let run_id = match std::env::var(ENV_WF_RUN_ID) {
        Ok(v) if !v.trim().is_empty() => v.trim().to_owned(),
        _ => {
            eprintln!(
                "anix-agent wf ask: `{ENV_WF_RUN_ID}` is not set (run scripts through `anix-agent wf run <workflow>`)"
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
            eprintln!("anix-agent wf ask: {err}");
            return ExitCode::from(2);
        }
    };
    let ask_kind = match build_ask_kind(&opts) {
        Ok(k) => k,
        Err(err) => {
            eprintln!("anix-agent wf ask: {err}");
            return ExitCode::from(2);
        }
    };
    let clean_prompt = sanitize_display_text(opts.prompt.trim());
    if clean_prompt.is_empty() {
        eprintln!("anix-agent wf ask: prompt text must not be empty");
        return ExitCode::from(2);
    }
    let prompt_hash = sha256_hex(
        format!(
            "{clean_prompt}\0{}",
            serde_json::to_string(&ask_kind).unwrap_or_default()
        )
        .as_bytes(),
    );

    let store = RunStore::open_default();
    let (ordinal, step_id) = {
        let _jlock = match store.lock_journal(&run_id) {
            Ok(l) => l,
            Err(err) => {
                eprintln!("anix-agent wf ask: {err}");
                return ExitCode::FAILURE;
            }
        };
        let (ordinal, step_id, _) =
            match store.allocate_step_ordinal_locked(&run_id, &attempt_id, &step_key) {
                Ok(v) => v,
                Err(err) => {
                    eprintln!("anix-agent wf ask: {err}");
                    return ExitCode::from(2);
                }
            };
        let index = match store.read_journal(&run_id) {
            Ok(i) => i,
            Err(err) => {
                eprintln!("anix-agent wf ask: {err}");
                return ExitCode::FAILURE;
            }
        };
        if let Some(committed) = index.resolved_asks.get(&step_id) {
            let _ = store.mark_step_consumed_locked(&run_id, &attempt_id, &step_id);
            println!("{}", committed.answer);
            return ExitCode::SUCCESS;
        }
        (ordinal, step_id)
    };

    // Interactive TTY path (unless `--suspend` explicitly requests immediate process-tree suspend).
    if !opts.suspend {
        match prompt_via_tty(&clean_prompt, &ask_kind) {
            Ok(Some(answer)) => {
                if let Ok(_jlock) = store.lock_journal(&run_id) {
                    let _ = store.append_journal_locked(
                        &run_id,
                        &JournalEntry::AskResolved {
                            step_id: step_id.clone(),
                            step_key,
                            ordinal,
                            prompt_hash,
                            answer: answer.clone(),
                            ts: workbench_proto::now_rfc3339(),
                        },
                    );
                    let _ = store.mark_step_consumed_locked(&run_id, &attempt_id, &step_id);
                }
                println!("{answer}");
                return ExitCode::SUCCESS;
            }
            Ok(None) => {}
            Err(err) => {
                eprintln!("anix-agent wf ask: {err}");
                return ExitCode::from(2);
            }
        }
    }

    // No TTY (or explicit `--suspend`): persist `WaitingAskState` and signal the runner to reap
    // the script process tree cleanly so the script can NEVER continue with an empty answer.
    let now = workbench_proto::now_rfc3339();
    let ask_unavailable = !opts.suspend;
    if let Ok(mut meta) = store.load_meta(&run_id) {
        meta.status = RunStatus::Waiting;
        meta.updated_at = now.clone();
        meta.waiting_ask = Some(WaitingAskState {
            step_id: step_id.clone(),
            prompt: clean_prompt,
            ask: ask_kind,
            allow_agent: opts.allow_agent,
            created_at: now,
            ask_unavailable,
            assurance: opts.assurance,
            epoch: 1,
        });
        let _ = store.save_meta(&meta);
    }

    let sig_kind = if ask_unavailable {
        "ask_unavailable"
    } else {
        "suspend_ask"
    };
    let _ = store.write_control_signal(
        &run_id,
        &ControlSignal {
            kind: sig_kind.to_owned(),
            step_id: Some(step_id.clone()),
            reason: None,
        },
    );

    if std::env::var(ENV_WF_RUNNER_ACTIVE).ok().as_deref() == Some("1") {
        // Hold briefly while the runner terminates our process tree.
        for _ in 0..100 {
            std::thread::sleep(Duration::from_millis(50));
        }
    }
    ExitCode::from(75)
}

/// Resolve a paused `WaitingAskState` on `run_id` and record `AskResolved` in `steps.jsonl`,
/// checking caller assurance and agent self-approval policy.
pub fn answer_waiting_ask_checked(
    store: &RunStore,
    raw_run_id: &str,
    raw_value: &str,
    caller: AnswerCallerKind,
) -> Result<(String, String, String), String> {
    let run_id = store.resolve_run_id(raw_run_id)?;
    let _jlock = store.lock_journal(&run_id)?;
    let mut meta = store.load_meta(&run_id)?;
    let Some(waiting) = meta.waiting_ask.clone() else {
        return Err(format!(
            "workflow run `{run_id}` is not waiting on an ask (status={})",
            meta.status.as_str()
        ));
    };
    validate_answer_authority(&waiting, caller)?;
    let validated = validate_ask_answer(&waiting.ask, raw_value)?;
    let (step_key, ordinal) = waiting
        .step_id
        .rsplit_once('#')
        .and_then(|(k, n)| n.parse::<u64>().ok().map(|ord| (k.to_owned(), ord)))
        .unwrap_or_else(|| (waiting.step_id.clone(), 1));
    let prompt_hash = sha256_hex(
        format!(
            "{}\0{}",
            waiting.prompt,
            serde_json::to_string(&waiting.ask).unwrap_or_default()
        )
        .as_bytes(),
    );
    store.append_journal_locked(
        &run_id,
        &JournalEntry::AskResolved {
            step_id: waiting.step_id.clone(),
            step_key,
            ordinal,
            prompt_hash,
            answer: validated.clone(),
            ts: workbench_proto::now_rfc3339(),
        },
    )?;
    meta.waiting_ask = None;
    meta.status = RunStatus::Interrupted;
    meta.updated_at = workbench_proto::now_rfc3339();
    store.save_meta(&meta)?;
    Ok((run_id, waiting.step_id, validated))
}

/// Resolve a paused `WaitingAskState` from CLI context (automatically classifies agent
/// subprocesses as `AnswerCallerKind::Agent` so agents cannot bypass `--allow-agent`).
pub fn answer_waiting_ask(
    store: &RunStore,
    raw_run_id: &str,
    raw_value: &str,
) -> Result<(String, String, String), String> {
    let is_agent = ["ANIX_SESSION_ID", ENV_WF_RUN_ID, "ANIX_AGENT"]
        .iter()
        .any(|k| std::env::var(k).ok().is_some_and(|v| !v.trim().is_empty()));
    let caller = if is_agent {
        AnswerCallerKind::Agent
    } else {
        AnswerCallerKind::LocalCli
    };
    answer_waiting_ask_checked(store, raw_run_id, raw_value, caller)
}

/// Signal the runner to cleanly halt the workflow as `Completed` (default), `Failed` (`--fail`),
/// or silently discard an ephemeral no-op run (`--discard`).
pub fn run_stop(fail: bool, discard: bool, reason: Option<String>) -> ExitCode {
    let run_id = match std::env::var(ENV_WF_RUN_ID) {
        Ok(v) if !v.trim().is_empty() => v.trim().to_owned(),
        _ => {
            eprintln!("anix-agent wf stop: `{ENV_WF_RUN_ID}` is not set");
            return ExitCode::from(2);
        }
    };
    let store = RunStore::open_default();
    let kind = if discard {
        "stop_discard"
    } else if fail {
        "stop_fail"
    } else {
        "stop_ok"
    };
    let _ = store.write_control_signal(
        &run_id,
        &ControlSignal {
            kind: kind.to_owned(),
            step_id: None,
            reason,
        },
    );
    if std::env::var(ENV_WF_RUNNER_ACTIVE).ok().as_deref() == Some("1") {
        for _ in 0..100 {
            std::thread::sleep(Duration::from_millis(50));
        }
    }
    if fail && !discard {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validate_ask_answer_handles_approve_choices_and_schema() {
        assert_eq!(
            validate_ask_answer(&AskKind::Approve, "yes").unwrap(),
            "allow"
        );
        assert_eq!(validate_ask_answer(&AskKind::Approve, "N").unwrap(), "deny");
        assert!(validate_ask_answer(&AskKind::Approve, "maybe").is_err());

        let choices = AskKind::Choices {
            choices: vec!["Ship".into(), "Hold".into()],
        };
        assert_eq!(validate_ask_answer(&choices, "1").unwrap(), "Ship");
        assert_eq!(validate_ask_answer(&choices, "hold").unwrap(), "Hold");
        assert!(validate_ask_answer(&choices, "3").is_err());

        let schema = AskKind::Schema {
            schema: serde_json::json!({"type": "object"}),
        };
        assert_eq!(
            validate_ask_answer(&schema, r#"{"ok": true}"#).unwrap(),
            r#"{"ok":true}"#
        );
        assert!(validate_ask_answer(&schema, "not-json").is_err());
    }
}
