//! Durable `anix-agent wf wait <key>` primitive for timers and long-running sessions.
//!
//! - Timer mode (`--for <DUR>` | `--until <RFC3339>`): short waits (`<= 60s` without `--suspend`)
//!   sleep in-process and commit immediately; longer waits persist `waiting_until_unix` in
//!   `meta.json` and signal the runner to terminate the script process tree (zero idle OS
//!   processes) so the daemon supervisor resumes the run when due.
//! - Session mode (`--session <SID> [--node <NODE>] [--max <DUR>]`): probes the session once via
//!   local IPC (unless `--suspend` is set); if already settled (`idle` / `error`), commits
//!   immediately and returns; otherwise persists `waiting_session` in `meta.json` and suspends
//!   with zero idle OS processes until the daemon supervisor observes the turn finish (or `--max`
//!   elapses with exit code `124`).

use std::process::ExitCode;
use std::time::Duration;

use crate::config::parse_duration_secs;
use crate::store::{ControlSignal, JournalEntry, RunStatus, RunStore, WaitingSessionState};
use crate::{
    ENV_WF_ATTEMPT_ID, ENV_WF_RUN_ID, ENV_WF_RUNNER_ACTIVE, ENV_WF_STEP_KEY, validate_step_key,
};

const INLINE_WAIT_MAX_SECS: i64 = 60;
const DEFAULT_SESSION_WAIT_MAX_SECS: u64 = 12 * 3600;
const MAX_SESSION_WAIT_SECS: u64 = 7 * 86_400;

#[derive(Debug, Clone)]
pub struct WaitOptions {
    pub key: String,
    pub duration: Option<String>,
    pub until: Option<String>,
    pub session: Option<String>,
    pub node: Option<String>,
    pub max_duration: Option<String>,
    pub suspend: bool,
}

/// Classification of a live Workbench session payload for `wf wait --session`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionWaitObservation {
    /// Session still has an active worker, queued prompts, or pending human approval/elicitation.
    Busy { waiting_approval: bool },
    /// Session turn finished cleanly and is idle.
    Idle,
    /// Session settled with a non-zero exit code.
    Error(i32),
}

/// Classify either a `SessionSnapshot` (`GET /api/sessions/{id}`) or a
/// `session_delegation_status` JSON object into a deterministic wait observation.
pub fn classify_session_snapshot_json(v: &serde_json::Value) -> SessionWaitObservation {
    let has_pending_approval = v
        .get("has_pending_approval")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false)
        || v.get("pending_approvals")
            .and_then(serde_json::Value::as_array)
            .is_some_and(|a| !a.is_empty());
    let has_pending_elicitation = v
        .get("has_pending_elicitation")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false)
        || v.get("pending_elicitations")
            .and_then(serde_json::Value::as_array)
            .is_some_and(|a| !a.is_empty());
    if has_pending_approval || has_pending_elicitation {
        return SessionWaitObservation::Busy {
            waiting_approval: true,
        };
    }

    if let Some(workers) = v.get("workers").and_then(serde_json::Value::as_array) {
        let any_busy = workers.iter().any(|w| {
            w.get("busy")
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(false)
                || w.get("queued_prompts")
                    .and_then(serde_json::Value::as_array)
                    .is_some_and(|q| !q.is_empty())
        });
        if any_busy {
            return SessionWaitObservation::Busy {
                waiting_approval: false,
            };
        }
        let main_w = workers
            .iter()
            .find(|w| w.get("worker_id").and_then(serde_json::Value::as_str) == Some("main"))
            .or_else(|| workers.first());
        if let Some(code) = main_w
            .and_then(|w| w.get("last_exit_code"))
            .and_then(serde_json::Value::as_i64)
            && code != 0
        {
            return SessionWaitObservation::Error(i32::try_from(code).unwrap_or(1));
        }
        return SessionWaitObservation::Idle;
    }

    let status = v
        .get("status")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("idle");
    let queued = v
        .get("queued_count")
        .and_then(serde_json::Value::as_u64)
        .unwrap_or(0);
    if status == "running" || queued > 0 {
        return SessionWaitObservation::Busy {
            waiting_approval: false,
        };
    }
    if status == "error" {
        let code = v
            .get("exit")
            .or_else(|| v.get("last_exit_code"))
            .and_then(serde_json::Value::as_i64)
            .unwrap_or(1);
        return SessionWaitObservation::Error(i32::try_from(code).unwrap_or(1).max(1));
    }
    SessionWaitObservation::Idle
}

fn validate_safe_token(raw: &str, label: &str) -> Result<String, String> {
    let s = raw.trim();
    if s.is_empty() || s.len() > 128 {
        return Err(format!("{label} must be 1..=128 characters"));
    }
    if s.contains('/') || s.contains('\\') || s.contains("..") || s.chars().any(char::is_whitespace)
    {
        return Err(format!("invalid {label} `{s}`"));
    }
    Ok(s.to_owned())
}

fn probe_session_via_local_ipc(
    raw_sid: &str,
    node: Option<&str>,
) -> Option<(String, Result<SessionWaitObservation, u16>)> {
    let host_sock = workbench_proto::default_host_socket_path();
    let web_sock = workbench_proto::host_web_socket_path(&host_sock);
    let prefix = match node {
        Some(n) => format!("/api/nodes/{n}"),
        None => String::new(),
    };
    let path = format!("{prefix}/api/sessions/{raw_sid}?limit_turns=1");
    let timeout = Duration::from_secs(5);
    match workbench_proto::local_http_ipc_json(&web_sock, "GET", &path, None, timeout) {
        Ok((200, body)) => {
            let v: serde_json::Value = serde_json::from_str(&body).ok()?;
            let canonical = v
                .get("session_id")
                .and_then(serde_json::Value::as_str)
                .unwrap_or(raw_sid)
                .to_owned();
            Some((canonical, Ok(classify_session_snapshot_json(&v))))
        }
        Ok((404, _)) => {
            // Try unique prefix resolution against `/api/sessions`.
            let list_path = format!("{prefix}/api/sessions");
            if let Ok((200, list_body)) =
                workbench_proto::local_http_ipc_json(&web_sock, "GET", &list_path, None, timeout)
                && let Ok(list_v) = serde_json::from_str::<serde_json::Value>(&list_body)
                && let Some(arr) = list_v
                    .as_array()
                    .or_else(|| list_v.get("sessions").and_then(serde_json::Value::as_array))
            {
                let matches: Vec<&str> = arr
                    .iter()
                    .filter_map(|s| s.get("id").and_then(serde_json::Value::as_str))
                    .filter(|id| id.starts_with(raw_sid))
                    .collect();
                if matches.len() == 1 {
                    let resolved = matches[0];
                    let resolved_path = format!("{prefix}/api/sessions/{resolved}?limit_turns=1");
                    if let Ok((200, body)) = workbench_proto::local_http_ipc_json(
                        &web_sock,
                        "GET",
                        &resolved_path,
                        None,
                        timeout,
                    ) && let Ok(v) = serde_json::from_str::<serde_json::Value>(&body)
                    {
                        return Some((resolved.to_owned(), Ok(classify_session_snapshot_json(&v))));
                    }
                }
            }
            Some((raw_sid.to_owned(), Err(404)))
        }
        _ => None,
    }
}

fn exit_code_from_i32(code: i32) -> ExitCode {
    if code == 0 {
        ExitCode::SUCCESS
    } else {
        ExitCode::from(u8::try_from(code).unwrap_or(1).max(1))
    }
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

    enum WaitTarget {
        Timer {
            wake_at_unix: i64,
        },
        Session {
            session_id: String,
            node: Option<String>,
            deadline_unix: i64,
        },
    }

    let now_unix = workbench_proto::now_unix_secs();
    let target = if let Some(ref raw_sid) = opts.session {
        if opts.duration.is_some() || opts.until.is_some() {
            eprintln!(
                "anix-agent wf wait: `--session` cannot be combined with `--for` or `--until` (use `--max <DUR>` for timeout)"
            );
            return ExitCode::from(2);
        }
        let sid = match validate_safe_token(raw_sid, "session ID") {
            Ok(s) => s,
            Err(err) => {
                eprintln!("anix-agent wf wait: {err}");
                return ExitCode::from(2);
            }
        };
        let env_node = std::env::var("ANIX_NODE")
            .ok()
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty());
        let raw_node = opts
            .node
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .or(env_node);
        let node = match raw_node.as_deref() {
            Some(raw_n) => match validate_safe_token(raw_n, "node ID") {
                Ok(n) => Some(n),
                Err(err) => {
                    eprintln!("anix-agent wf wait: {err}");
                    return ExitCode::from(2);
                }
            },
            None => None,
        };
        let max_secs = match opts.max_duration.as_deref() {
            Some(dur) => match parse_duration_secs(dur) {
                Ok(secs) => secs.clamp(1, MAX_SESSION_WAIT_SECS),
                Err(err) => {
                    eprintln!("anix-agent wf wait: invalid `--max`: {err}");
                    return ExitCode::from(2);
                }
            },
            None => DEFAULT_SESSION_WAIT_MAX_SECS,
        };
        WaitTarget::Session {
            session_id: sid,
            node,
            deadline_unix: now_unix.saturating_add(max_secs as i64),
        }
    } else {
        if opts.node.is_some() || opts.max_duration.is_some() {
            eprintln!(
                "anix-agent wf wait: `--node` and `--max` are only valid together with `--session`"
            );
            return ExitCode::from(2);
        }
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
                    "anix-agent wf wait: specify `--for <DUR>`, `--until <RFC3339>`, or `--session <ID>`"
                );
                return ExitCode::from(2);
            }
        };
        WaitTarget::Timer { wake_at_unix }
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
        if let Some(done) = index.completed_waits.get(&step_id) {
            let _ = store.mark_step_consumed_locked(&run_id, &attempt_id, &step_id);
            return exit_code_from_i32(done.exit_code);
        }
        (ordinal, step_id)
    };

    match target {
        WaitTarget::Timer { wake_at_unix } => {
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
                            session_id: None,
                            session_status: None,
                            exit_code: Some(0),
                            ts: workbench_proto::now_rfc3339(),
                        },
                    );
                    let _ = store.mark_step_consumed_locked(&run_id, &attempt_id, &step_id);
                }
                return ExitCode::SUCCESS;
            }

            if let Ok(mut meta) = store.load_meta(&run_id) {
                meta.status = RunStatus::Waiting;
                meta.waiting_until_unix = Some(wake_at_unix);
                meta.waiting_wait_step_id = Some(step_id.clone());
                meta.waiting_session = None;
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
        WaitTarget::Session {
            mut session_id,
            node,
            deadline_unix,
        } => {
            // Fast-path probe when daemon IPC is reachable and `--suspend` is not forced.
            if !opts.suspend
                && let Some((canonical_sid, obs)) =
                    probe_session_via_local_ipc(&session_id, node.as_deref())
            {
                session_id = canonical_sid;
                match obs {
                    Ok(SessionWaitObservation::Idle) => {
                        if node.is_none() {
                            let _ = store.link_session(&run_id, &session_id);
                        }
                        if let Ok(_jlock) = store.lock_journal(&run_id) {
                            let _ = store.append_journal_locked(
                                &run_id,
                                &JournalEntry::WaitCompleted {
                                    step_id: step_id.clone(),
                                    step_key,
                                    ordinal,
                                    wake_at_unix: workbench_proto::now_unix_secs(),
                                    session_id: Some(session_id),
                                    session_status: Some("idle".to_owned()),
                                    exit_code: Some(0),
                                    ts: workbench_proto::now_rfc3339(),
                                },
                            );
                            let _ = store.mark_step_consumed_locked(&run_id, &attempt_id, &step_id);
                        }
                        return ExitCode::SUCCESS;
                    }
                    Ok(SessionWaitObservation::Error(code)) => {
                        if node.is_none() {
                            let _ = store.link_session(&run_id, &session_id);
                        }
                        if let Ok(_jlock) = store.lock_journal(&run_id) {
                            let _ = store.append_journal_locked(
                                &run_id,
                                &JournalEntry::WaitCompleted {
                                    step_id: step_id.clone(),
                                    step_key,
                                    ordinal,
                                    wake_at_unix: workbench_proto::now_unix_secs(),
                                    session_id: Some(session_id),
                                    session_status: Some("error".to_owned()),
                                    exit_code: Some(code),
                                    ts: workbench_proto::now_rfc3339(),
                                },
                            );
                            let _ = store.mark_step_consumed_locked(&run_id, &attempt_id, &step_id);
                        }
                        return exit_code_from_i32(code);
                    }
                    Err(404) => {
                        eprintln!("anix-agent wf wait: session `{session_id}` not found");
                        return ExitCode::from(2);
                    }
                    Ok(SessionWaitObservation::Busy { .. }) | Err(_) => {}
                }
            }

            if node.is_none() {
                let _ = store.link_session(&run_id, &session_id);
            }
            if let Ok(mut meta) = store.load_meta(&run_id) {
                meta.status = RunStatus::Waiting;
                meta.waiting_until_unix = None;
                meta.waiting_wait_step_id = None;
                meta.waiting_session = Some(WaitingSessionState {
                    step_id: step_id.clone(),
                    session_id: session_id.clone(),
                    node: node.clone(),
                    deadline_unix,
                    created_at: workbench_proto::now_rfc3339(),
                });
                meta.updated_at = workbench_proto::now_rfc3339();
                let _ = store.save_meta(&meta);
            }
            let _ = store.write_control_signal(
                &run_id,
                &ControlSignal {
                    kind: "suspend_wait".to_owned(),
                    step_id: Some(step_id),
                    reason: Some(format!(
                        "session={session_id} deadline_unix={deadline_unix}"
                    )),
                },
            );
            if std::env::var(ENV_WF_RUNNER_ACTIVE).ok().as_deref() == Some("1") {
                for _ in 0..100 {
                    std::thread::sleep(Duration::from_millis(50));
                }
            }
            ExitCode::from(75)
        }
    }
}

/// Complete a due suspended timer `wf wait` step on `run_id` so the daemon scheduler can resume it.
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
            session_id: None,
            session_status: None,
            exit_code: Some(0),
            ts: workbench_proto::now_rfc3339(),
        },
    )?;
    meta.waiting_until_unix = None;
    meta.status = RunStatus::Interrupted;
    meta.updated_at = workbench_proto::now_rfc3339();
    store.save_meta(&meta)?;
    Ok(true)
}

/// Complete a suspended `wf wait --session` step on `run_id` once the awaited session settles
/// (or its `--max` deadline elapses), marking the run ready for detached supervisor resume.
pub fn complete_session_wait(
    store: &RunStore,
    run_id: &str,
    session_status: &str,
    exit_code: i32,
) -> Result<bool, String> {
    let _jlock = store.lock_journal(run_id)?;
    let mut meta = store.load_meta(run_id)?;
    let Some(ws) = meta.waiting_session.take() else {
        return Ok(false);
    };
    let step_id = ws.step_id;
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
            wake_at_unix: workbench_proto::now_unix_secs(),
            session_id: Some(ws.session_id),
            session_status: Some(session_status.to_owned()),
            exit_code: Some(exit_code),
            ts: workbench_proto::now_rfc3339(),
        },
    )?;
    meta.status = RunStatus::Interrupted;
    meta.updated_at = workbench_proto::now_rfc3339();
    store.save_meta(&meta)?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classify_session_snapshot_handles_snapshot_and_delegation_shapes() {
        assert_eq!(
            classify_session_snapshot_json(&serde_json::json!({
                "session_id": "s-1",
                "workers": [{ "worker_id": "main", "busy": true, "queued_prompts": [] }],
                "pending_approvals": [],
                "pending_elicitations": []
            })),
            SessionWaitObservation::Busy {
                waiting_approval: false
            }
        );
        assert_eq!(
            classify_session_snapshot_json(&serde_json::json!({
                "session_id": "s-1",
                "workers": [{ "worker_id": "main", "busy": false, "queued_prompts": [{"id": "q1"}] }],
                "pending_approvals": []
            })),
            SessionWaitObservation::Busy {
                waiting_approval: false
            }
        );
        assert_eq!(
            classify_session_snapshot_json(&serde_json::json!({
                "session_id": "s-1",
                "workers": [{ "worker_id": "main", "busy": false, "queued_prompts": [] }],
                "pending_approvals": [{"approval_id": "a1"}]
            })),
            SessionWaitObservation::Busy {
                waiting_approval: true
            }
        );
        assert_eq!(
            classify_session_snapshot_json(&serde_json::json!({
                "session_id": "s-1",
                "workers": [{ "worker_id": "main", "busy": false, "queued_prompts": [], "last_exit_code": 0 }],
                "pending_approvals": []
            })),
            SessionWaitObservation::Idle
        );
        assert_eq!(
            classify_session_snapshot_json(&serde_json::json!({
                "session_id": "s-1",
                "workers": [{ "worker_id": "main", "busy": false, "queued_prompts": [], "last_exit_code": 7 }],
                "pending_approvals": []
            })),
            SessionWaitObservation::Error(7)
        );
        assert_eq!(
            classify_session_snapshot_json(&serde_json::json!({
                "status": "idle",
                "queued_count": 0,
                "has_pending_approval": false
            })),
            SessionWaitObservation::Idle
        );
        assert_eq!(
            classify_session_snapshot_json(&serde_json::json!({
                "status": "error",
                "last_exit_code": 3
            })),
            SessionWaitObservation::Error(3)
        );
    }
}
