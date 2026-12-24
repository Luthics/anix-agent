//! Durable Workflow HTTP/Webhook API, Daemon Background Supervisor (Cron + `wf wait` timers +
//! Queue Drainer + Parent Wakeups + HITL P-256 Bridge), `cap://wf.<node>` 3-layer Confused-Deputy
//! Hive Trigger Handler, and `max_policy` Enforcement.

use std::collections::{BTreeMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anix_hive::{NotificationRecord, NotifyPayload, WorkflowTriggerRequest};
use anix_workflow::ask::{AnswerCallerKind, answer_waiting_ask_checked};
use anix_workflow::config::{
    ConcurrencyPolicy, CronExpr, HiveTriggerSpec, MissedTriggerPolicy, StoreTriggerSpec,
    WebhookTriggerSpec, WorkflowTriggerEntry, default_workflows_config_path,
    generate_webhook_secret, load_workflows_config, matches_hive_allowlist, save_workflows_config,
    validate_store_key_prefix, validate_store_namespace, validate_webhook_slug,
    verify_webhook_auth,
};
use anix_workflow::proc_tree::{is_pid_alive, kill_pid_tree};
use anix_workflow::runner::{spawn_detached_run_process, trigger_workflow_run};
use anix_workflow::spec::{
    OnInterruptPolicy, discover_workflows, resolve_inputs, resolve_workflow_target,
};
use anix_workflow::step::is_risky_step_argv;
use anix_workflow::store::{
    AskKind, CreateRunOptions, RunMeta, RunStatus, RunStore, WaitingSessionState,
};
use anix_workflow::wait::{
    SessionWaitObservation, classify_session_snapshot_json, complete_due_wait,
    complete_session_wait,
};
use axum::Json;
use axum::body::Bytes;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use hive_auth::VerifiedCaller;
use serde::Deserialize;
use workbench_proto::{
    ApprovalDecision, ApprovalPolicy, ApprovalSummary, PlanStep, PlanStepStatus, PromptOrigin,
    ServerEvent, SubagentEvent,
};

use super::wakeup::deliver_local_parent_wakeup;
use super::{AppState, TokenQuery, check_auth, json_err, verified_audit_caller};
use crate::engine::WorkbenchEngine;

fn policy_rank(policy: ApprovalPolicy) -> u8 {
    match policy {
        ApprovalPolicy::Plan => 0,
        ApprovalPolicy::Ask => 1,
        ApprovalPolicy::Auto => 2,
    }
}

fn parse_policy_cap(raw: &str) -> Option<ApprovalPolicy> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "plan" => Some(ApprovalPolicy::Plan),
        "ask" => Some(ApprovalPolicy::Ask),
        "auto" => Some(ApprovalPolicy::Auto),
        _ => None,
    }
}

/// Clamp `(policy, acp_mode)` against a workflow run's `max_policy` (if any).
/// Ensures remote/automated workflows can NEVER escalate a delegated session beyond `max_policy`,
/// including via backend-native ACP mode strings (evaluated through `policy_for_acp_mode`).
pub(super) fn clamp_workflow_policy(
    workflow_run_id: Option<&str>,
    requested_policy: ApprovalPolicy,
    requested_acp_mode: Option<String>,
) -> (ApprovalPolicy, Option<String>) {
    let Some(run_id) = workflow_run_id.map(str::trim).filter(|s| !s.is_empty()) else {
        return (requested_policy, requested_acp_mode);
    };
    let store = RunStore::open_default();
    let Some(cap) = store
        .load_meta(run_id)
        .ok()
        .and_then(|m| m.max_policy)
        .and_then(|s| parse_policy_cap(&s))
    else {
        return (requested_policy, requested_acp_mode);
    };

    let effective_requested = requested_acp_mode
        .as_deref()
        .map(workbench_proto::policy_for_acp_mode)
        .unwrap_or(requested_policy);
    let clamped_policy = if policy_rank(requested_policy) > policy_rank(cap) {
        cap
    } else {
        requested_policy
    };
    let clamped_acp_mode = if policy_rank(effective_requested) > policy_rank(cap) {
        // Drop overly permissive native ACP mode so backend honors the clamped `ApprovalPolicy`.
        None
    } else {
        requested_acp_mode
    };
    (clamped_policy, clamped_acp_mode)
}

/// Record a session ID on a workflow run's `linked_sessions` for WebUI deep-linking & approval bubble-up.
pub(super) fn link_workflow_session(workflow_run_id: Option<&str>, session_id: &str) {
    let Some(run_id) = workflow_run_id.map(str::trim).filter(|s| !s.is_empty()) else {
        return;
    };
    let store = RunStore::open_default();
    let _ = store.link_session(run_id, session_id);
}

fn sanitize_hitl_field(raw: &str) -> String {
    anix_workflow::sanitize_display_text(raw)
        .chars()
        .filter(|c| *c != '\r')
        .take(512)
        .collect()
}

/// Register the daemon P-256 HITL callback for `wf:<run_id>:<step_id>:<epoch>` approvals.
/// Invoked strictly by `HitlApprovalBridge::verify_and_consume` (never by unsigned WebUI/WS callers).
pub fn install_workflow_hitl_resolver(engine: &WorkbenchEngine) {
    engine.set_hitl_workflow_resolver(|session_id, approval_id, decision| {
        let Some(run_id) = session_id.strip_prefix("wf:") else {
            return Err("not a workflow HITL session".to_owned());
        };
        let parts: Vec<&str> = approval_id.splitn(4, ':').collect();
        if parts.len() != 4 || parts[0] != "wf" || parts[1] != run_id {
            return Err(format!("malformed workflow HITL approval_id `{approval_id}`"));
        }
        let expected_step = parts[2];
        let expected_epoch: u64 = parts[3]
            .parse()
            .map_err(|_| format!("invalid workflow HITL epoch in `{approval_id}`"))?;

        let answer_val = match decision {
            ApprovalDecision::AllowOnce => "allow",
            ApprovalDecision::Deny { .. } => "deny",
            _ => {
                return Err(
                    "workflow HITL approvals only permit AllowOnce or Deny (Edit/AllowAlways rejected)"
                        .to_owned(),
                );
            }
        };

        let store = RunStore::open_default();
        let meta = store.load_meta(run_id)?;
        let Some(ref waiting) = meta.waiting_ask else {
            return Err(format!("workflow `{run_id}` is no longer waiting on an ask"));
        };
        if waiting.step_id != expected_step || waiting.epoch != expected_epoch {
            return Err(format!(
                "stale workflow HITL receipt for `{approval_id}` (current={}:{})",
                waiting.step_id, waiting.epoch
            ));
        }

        answer_waiting_ask_checked(&store, run_id, answer_val, AnswerCallerKind::SignedHitl)?;
        let refreshed = store.load_meta(run_id)?;
        let _ = spawn_detached_run_process(&store, &refreshed, false);
        Ok(())
    });
}

#[derive(Debug, Deserialize)]
struct HiveWorkflowTriggerPayload {
    name: String,
    #[serde(default)]
    inputs: serde_json::Value,
    #[serde(default)]
    idempotency_key: Option<String>,
}

/// 3-layer Confused Deputy handler for `cap://wf.<node>`:
/// - Layer 1: Hive PQ mAuth + ACL (`cap:wf.<node>`) already verified by `HiveGateway`.
/// - Layer 2: Explicit `workflows.toml` `hive.allow` allowlist (empty = deny even Admin!).
/// - Layer 3: Untrusted payload isolated in `$ANIX_WF_INPUT_FILE` + `max_policy` default `"ask"`
///   + persistent `runs/by-key/` dedup + immediate async `run_id` receipt.
pub fn handle_hive_workflow_trigger(req: WorkflowTriggerRequest) -> (i32, String) {
    let payload: HiveWorkflowTriggerPayload = match serde_json::from_str(&req.body) {
        Ok(p) => p,
        Err(err) => {
            return (
                2,
                serde_json::json!({
                    "ok": false,
                    "error": format!("invalid workflow trigger JSON body: {err}"),
                })
                .to_string(),
            );
        }
    };
    let name = payload.name.trim();
    if name.is_empty() {
        return (
            2,
            serde_json::json!({ "ok": false, "error": "missing `name` in workflow trigger body" })
                .to_string(),
        );
    }

    let cfg_path = default_workflows_config_path();
    let cfg = match load_workflows_config(&cfg_path) {
        Ok(c) => c,
        Err(err) => {
            return (
                1,
                serde_json::json!({ "ok": false, "error": err }).to_string(),
            );
        }
    };
    let Some(entry) = cfg.workflows.get(name) else {
        return (
            77,
            serde_json::json!({
                "ok": false,
                "error": format!("workflow `{name}` is not registered in workflows.toml"),
            })
            .to_string(),
        );
    };
    if !entry.enabled {
        return (
            77,
            serde_json::json!({
                "ok": false,
                "error": format!("workflow `{name}` trigger is disabled"),
            })
            .to_string(),
        );
    }
    let Some(ref hive_spec) = entry.hive else {
        return (
            77,
            serde_json::json!({
                "ok": false,
                "error": format!("workflow `{name}` does not allow Hive triggers"),
            })
            .to_string(),
        );
    };

    let (caller_node, caller_fp) = match &req.caller {
        VerifiedCaller::LocalAdmin => ("local".to_owned(), "local-admin".to_owned()),
        VerifiedCaller::RemoteNode {
            node_id,
            key_fp,
            role,
            tags,
            ..
        } => {
            let role_str = match role {
                hive_auth::NodeRole::Admin => "admin",
                hive_auth::NodeRole::Worker => "worker",
                hive_auth::NodeRole::Readonly => "readonly",
            };
            if !matches_hive_allowlist(&hive_spec.allow, node_id, role_str, tags) {
                return (
                    77,
                    serde_json::json!({
                        "ok": false,
                        "error": format!(
                            "caller `{node_id}` (role={role_str}) is not permitted by workflow `{name}` hive.allow"
                        ),
                    })
                    .to_string(),
                );
            }
            (node_id.clone(), key_fp.clone())
        }
    };

    let idem_raw = payload
        .idempotency_key
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or(req.envelope_idempotency_key.as_deref());
    let dedup_key = idem_raw.map(|k| format!("hive:{caller_fp}:{name}:{k}"));

    // Isolate all untrusted remote inputs inside `$ANIX_WF_INPUT_FILE` (never shell argv!).
    let wrapped_payload = serde_json::json!({
        "trigger": "hive",
        "workflow": name,
        "caller_node": caller_node,
        "trace_id": req.trace_id,
        "inputs": payload.inputs,
    });
    let raw_bytes = serde_json::to_vec_pretty(&wrapped_payload).ok();
    let max_policy = hive_spec
        .max_policy
        .clone()
        .or_else(|| entry.max_policy.clone())
        .or_else(|| Some("ask".to_owned()));

    let store = RunStore::open_default();
    match trigger_workflow_run(
        &store,
        name,
        entry,
        "hive",
        BTreeMap::new(),
        raw_bytes,
        Some(caller_node),
        dedup_key.as_deref(),
        max_policy,
    ) {
        Ok(outcome) => (
            0,
            serde_json::json!({
                "ok": true,
                "workflow": name,
                "run_id": outcome.run_id,
                "status": outcome.status,
                "deduplicated": outcome.deduplicated,
                "queued": outcome.queued,
                "skipped_reason": outcome.skipped_reason,
                "trace_id": req.trace_id,
            })
            .to_string(),
        ),
        Err(err) => (
            1,
            serde_json::json!({ "ok": false, "error": err }).to_string(),
        ),
    }
}

fn notify_waiting_session_approval(state: &AppState, meta: &RunMeta, ws: &WaitingSessionState) {
    let Some(ref hs) = state.hive else {
        return;
    };
    let node_tag = ws
        .node
        .as_deref()
        .map(|n| format!("@{n}"))
        .unwrap_or_default();
    let rec = NotificationRecord::from_caller(
        &VerifiedCaller::LocalAdmin,
        NotifyPayload {
            title: format!(
                "Workflow `{}` awaiting approval in session {}{node_tag}",
                meta.name, ws.session_id
            ),
            body: format!(
                "Step `{}` is paused waiting for session `{}{node_tag}` to finish, which currently has a pending human approval or elicitation.\n\nOpen: /workflows?run={}",
                ws.step_id, ws.session_id, meta.run_id
            ),
            severity: "warning".to_owned(),
        },
    );
    let stored = hs.mesh_shared.notifications().push(rec);
    if let Ok(ev) = serde_json::to_string(&serde_json::json!({
        "event": "notification",
        "notification": stored,
    })) {
        hs.mesh_shared.broadcast_sse_json(ev);
    }
}

/// Daemon background workflow supervisor:
/// - Re-issues waiting ask epochs on startup (invalidating stale HITL receipts) and auto-resumes
///   interrupted runs with `on_interrupt = resume`.
/// - Evaluates centralized UTC Cron schedules from `~/.config/anix/workflows.toml`.
/// - Wakes due `wf wait` timers and drains queued runs (`ConcurrencyPolicy::Queue` cap 1).
/// - Emits `ApprovalRequested` (for Android HITL P-256) + Hive notification inbox deep-links.
/// - Sends reactive `SubagentEvent::Workflow{Paused,Finished,Failed}` wakeups to `parent_session_id`.
pub async fn run_workflow_supervisor_loop(state: AppState, shutdown: Arc<AtomicBool>) {
    let store = RunStore::open_default();
    // Startup recovery: bump waiting ask epochs so pre-restart HITL receipts fail closed, and
    // auto-resume interrupted runs whose metadata opted into `on_interrupt: resume`.
    for meta in store.list_runs() {
        if meta.status == RunStatus::Waiting && meta.waiting_ask.is_some() {
            let _ = store.bump_ask_epoch(&meta.run_id);
        } else if meta.status == RunStatus::Interrupted
            && meta.on_interrupt == OnInterruptPolicy::Resume
            && meta.waiting_ask.is_none()
            && meta.waiting_until_unix.is_none()
            && meta.waiting_session.is_none()
        {
            let _ = spawn_detached_run_process(&store, &meta, false);
        }
    }

    let mut emitted_asks: HashSet<(String, String, u64)> = HashSet::new();
    let mut notified_session_approvals: HashSet<(String, String)> = HashSet::new();
    let mut last_cron_minute: i64 = -1;

    while !shutdown.load(Ordering::Acquire) {
        tokio::time::sleep(Duration::from_secs(2)).await;
        if shutdown.load(Ordering::Acquire) {
            break;
        }

        let now_unix = workbench_proto::now_unix_secs();
        let cur_minute = now_unix.div_euclid(60);

        // 1. Evaluate centralized Cron triggers once per UTC minute (missed_trigger=skip default).
        if cur_minute != last_cron_minute {
            last_cron_minute = cur_minute;
            let cfg_path = default_workflows_config_path();
            if let Ok(cfg) = load_workflows_config(&cfg_path) {
                let minute_ts = cur_minute * 60;
                for (name, entry) in &cfg.workflows {
                    if !entry.enabled {
                        continue;
                    }
                    let Some(ref cron_str) = entry.schedule else {
                        continue;
                    };
                    if let Ok(expr) = CronExpr::parse(cron_str)
                        && expr.matches_unix_utc(minute_ts)
                    {
                        let dedup = format!("cron:{name}:{cur_minute}");
                        let _ = trigger_workflow_run(
                            &store,
                            name,
                            entry,
                            "cron",
                            BTreeMap::new(),
                            None,
                            None,
                            Some(&dedup),
                            entry.max_policy.clone(),
                        );
                    }
                }
            }
        }

        let runs = store.list_runs();
        let active_names: HashSet<String> = runs
            .iter()
            .filter(|m| {
                m.status == RunStatus::Running || (m.status == RunStatus::Waiting && !m.queued)
            })
            .map(|m| m.name.clone())
            .collect();

        for meta in &runs {
            // 2. Wake due `wf wait` timers.
            if meta.status == RunStatus::Waiting
                && meta.waiting_ask.is_none()
                && let Some(due) = meta.waiting_until_unix
                && now_unix >= due
                && complete_due_wait(&store, &meta.run_id).unwrap_or(false)
                && let Ok(refreshed) = store.load_meta(&meta.run_id)
            {
                let _ = spawn_detached_run_process(&store, &refreshed, false);
                continue;
            }

            // 2b. Wake `wf wait --session` runs once the awaited session settles (or hits `--max`).
            if meta.status == RunStatus::Waiting
                && meta.waiting_ask.is_none()
                && let Some(ref ws) = meta.waiting_session
            {
                let outcome: Option<(&str, i32)> = if now_unix >= ws.deadline_unix {
                    Some(("timeout", 124))
                } else if let Some(ref remote_node) = ws.node {
                    if let Some(ref hive) = state.hive {
                        let path = format!("api/sessions/{}?limit_turns=1", ws.session_id);
                        match super::config::call_internal_json_on_remote_node(
                            hive,
                            remote_node,
                            "GET",
                            &path,
                            b"",
                        )
                        .await
                        {
                            Ok(bytes) => serde_json::from_slice::<serde_json::Value>(&bytes)
                                .ok()
                                .and_then(|v| match classify_session_snapshot_json(&v) {
                                    SessionWaitObservation::Idle => Some(("idle", 0)),
                                    SessionWaitObservation::Error(code) => Some(("error", code)),
                                    SessionWaitObservation::Busy { waiting_approval } => {
                                        if waiting_approval
                                            && notified_session_approvals
                                                .insert((meta.run_id.clone(), ws.step_id.clone()))
                                        {
                                            notify_waiting_session_approval(&state, meta, ws);
                                        }
                                        None
                                    }
                                }),
                            Err(err) if err.starts_with("HTTP 404") => Some(("not_found", 1)),
                            Err(_) => None,
                        }
                    } else {
                        None
                    }
                } else {
                    let eng = state.engine.clone();
                    let sid = ws.session_id.clone();
                    let status_res =
                        tokio::task::spawn_blocking(move || eng.session_delegation_status(&sid))
                            .await;
                    match status_res {
                        Ok(Ok(v)) => match classify_session_snapshot_json(&v) {
                            SessionWaitObservation::Idle => Some(("idle", 0)),
                            SessionWaitObservation::Error(code) => Some(("error", code)),
                            SessionWaitObservation::Busy { waiting_approval } => {
                                if waiting_approval
                                    && notified_session_approvals
                                        .insert((meta.run_id.clone(), ws.step_id.clone()))
                                {
                                    notify_waiting_session_approval(&state, meta, ws);
                                }
                                None
                            }
                        },
                        Ok(Err(_)) => Some(("not_found", 1)),
                        Err(_) => None,
                    }
                };

                if let Some((status_label, exit_code)) = outcome
                    && complete_session_wait(&store, &meta.run_id, status_label, exit_code)
                        .unwrap_or(false)
                    && let Ok(refreshed) = store.load_meta(&meta.run_id)
                {
                    notified_session_approvals.remove(&(meta.run_id.clone(), ws.step_id.clone()));
                    let _ = spawn_detached_run_process(&store, &refreshed, false);
                    continue;
                }
            }

            // 3. Drain queued runs (`ConcurrencyPolicy::Queue`) when slot becomes free.
            if meta.status == RunStatus::Waiting
                && meta.queued
                && !active_names.contains(&meta.name)
            {
                let _ = spawn_detached_run_process(&store, meta, false);
                continue;
            }

            // 4. Emit HITL `ApprovalRequested` + passive notification inbox deep-link for waiting asks.
            if meta.status == RunStatus::Waiting
                && let Some(ref ask) = meta.waiting_ask
            {
                let key = (meta.run_id.clone(), ask.step_id.clone(), ask.epoch);
                if emitted_asks.insert(key) {
                    if matches!(ask.ask, AskKind::Approve) {
                        let approval_id =
                            format!("wf:{}:{}:{}", meta.run_id, ask.step_id, ask.epoch);
                        let wf_sid = format!("wf:{}", meta.run_id);
                        let cmd_text = sanitize_hitl_field(&format!(
                            "workflow={} step={} prompt={}",
                            meta.name, ask.step_id, ask.prompt
                        ));
                        let cwd_text = sanitize_hitl_field(&meta.cwd.display().to_string());
                        let summary = ApprovalSummary {
                            approval_id,
                            session_id: wf_sid.clone(),
                            worker_id: "workflow".to_owned(),
                            cmd: cmd_text,
                            cwd: cwd_text,
                            always_allow_bin: None,
                            editable: false,
                            remote: false,
                        };
                        state
                            .engine
                            .emit_external_event(ServerEvent::ApprovalRequested {
                                session_id: wf_sid,
                                approval: summary,
                                pending_count: 1,
                            });
                    }
                    // Post notification with deep-link to WebUI (`/workflows?run=<id>`).
                    if let Some(ref hs) = state.hive {
                        let rec = NotificationRecord::from_caller(
                            &VerifiedCaller::LocalAdmin,
                            NotifyPayload {
                                title: format!(
                                    "Workflow `{}` waiting on {}",
                                    meta.name, ask.step_id
                                ),
                                body: format!(
                                    "{}\n\nOpen: /workflows?run={} (assurance={})",
                                    ask.prompt,
                                    meta.run_id,
                                    ask.assurance.as_str()
                                ),
                                severity: "warning".to_owned(),
                            },
                        );
                        let stored = hs.mesh_shared.notifications().push(rec);
                        if let Ok(ev) = serde_json::to_string(&serde_json::json!({
                            "event": "notification",
                            "notification": stored,
                        })) {
                            hs.mesh_shared.broadcast_sse_json(ev);
                        }
                    }
                }
            }

            // 5. Reactive parent-session wakeup on workflow pause / finish / failure.
            if let Some(ref parent_sid) = meta.parent_session_id {
                let maybe_ev: Option<(String, SubagentEvent, String)> = match meta.status {
                    RunStatus::Waiting => meta.waiting_ask.as_ref().map(|ask| {
                        (
                            format!("paused:{}:{}", ask.step_id, ask.epoch),
                            SubagentEvent::WorkflowPaused,
                            format!(
                                "[Workflow Paused for Human Gate]\n- run_id: {}\n- workflow: {}\n- step: {}\n- assurance: {}\n- prompt: {}\n\n(Human action required at /workflows?run={} or `anix-agent wf answer {} <value> --resume`.)",
                                meta.run_id,
                                meta.name,
                                ask.step_id,
                                ask.assurance.as_str(),
                                ask.prompt,
                                meta.run_id,
                                meta.run_id
                            ),
                        )
                    }),
                    RunStatus::Completed => Some((
                        "completed".to_owned(),
                        SubagentEvent::WorkflowFinished,
                        format!(
                            "[Workflow Completed]\n- run_id: {}\n- workflow: {}\n- attempts: {}\n\nInspect steps via `anix-agent wf status {}`.",
                            meta.run_id, meta.name, meta.attempt_seq, meta.run_id
                        ),
                    )),
                    RunStatus::Failed | RunStatus::DriftDetected => Some((
                        format!("failed:{}", meta.status.as_str()),
                        SubagentEvent::WorkflowFailed,
                        format!(
                            "[Workflow {}]\n- run_id: {}\n- workflow: {}\n- exit_code: {:?}\n- reason: {}\n\nInspect via `anix-agent wf status {}` or `anix-agent wf logs {}`.",
                            meta.status.as_str(),
                            meta.run_id,
                            meta.name,
                            meta.exit_code,
                            meta.stop_reason.as_deref().unwrap_or("(none)"),
                            meta.run_id,
                            meta.run_id
                        ),
                    )),
                    _ => None,
                };
                if let Some((marker, ev, msg)) = maybe_ev
                    && meta.parent_notified_status.as_deref() != Some(marker.as_str())
                {
                    let _ = store.record_parent_notified(&meta.run_id, &marker);
                    let origin = PromptOrigin::Subagent {
                        node_id: None,
                        session_id: meta.run_id.clone(),
                        event: ev,
                    };
                    let _ =
                        deliver_local_parent_wakeup(state.clone(), parent_sid.clone(), origin, msg)
                            .await;
                }
            }
        }
    }
}

fn collect_linked_session_approvals(
    engine: &WorkbenchEngine,
    meta: &RunMeta,
) -> Vec<serde_json::Value> {
    if meta.linked_sessions.is_empty() {
        return Vec::new();
    }
    let sessions = engine.list_sessions();
    let mut out = Vec::new();
    for sid in &meta.linked_sessions {
        if let Some(s) = sessions.iter().find(|item| item.id == *sid)
            && (s.has_pending_approval || s.has_pending_elicitation)
        {
            out.push(serde_json::json!({
                "session_id": s.id,
                "title": s.title,
                "has_pending_approval": s.has_pending_approval,
                "has_pending_elicitation": s.has_pending_elicitation,
                "is_busy": s.is_busy,
            }));
        }
    }
    out
}

pub(super) async fn api_list_workflows(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<TokenQuery>,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers, q.token.as_deref()) {
        return resp;
    }
    let cwd = PathBuf::from(state.engine.host_info().cwd);
    let workflows = discover_workflows(&cwd);
    let cfg_path = default_workflows_config_path();
    let cfg = load_workflows_config(&cfg_path).unwrap_or_default();
    let triggers: Vec<serde_json::Value> = cfg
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
                "webhook": e.webhook.as_ref().map(|w| serde_json::json!({
                    "slug": w.slug,
                    "path": format!("/api/workflows/hooks/{}", w.slug),
                    "configured": true,
                })),
                "hive": e.hive,
                "max_policy": e.max_policy,
            })
        })
        .collect();
    Json(serde_json::json!({
        "workflows": workflows,
        "triggers": triggers,
        "config_path": cfg_path,
    }))
    .into_response()
}

pub(super) async fn api_list_workflow_runs(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<TokenQuery>,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers, q.token.as_deref()) {
        return resp;
    }
    let store = RunStore::open_default();
    let runs = store.list_runs();
    let items: Vec<serde_json::Value> = runs
        .iter()
        .take(50)
        .map(|m| {
            let step_count = store
                .read_journal(&m.run_id)
                .map(|idx| idx.step_order.len())
                .unwrap_or(0);
            let linked_approvals = collect_linked_session_approvals(&state.engine, m);
            serde_json::json!({
                "meta": m,
                "step_count": step_count,
                "linked_session_approvals": linked_approvals,
            })
        })
        .collect();
    Json(serde_json::json!({ "runs": items })).into_response()
}

#[derive(Debug, Deserialize)]
pub(super) struct RunWorkflowApiRequest {
    target: String,
    #[serde(default)]
    inputs: BTreeMap<String, String>,
    #[serde(default)]
    cwd: Option<String>,
}

pub(super) async fn api_run_workflow(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<TokenQuery>,
    Json(req): Json<RunWorkflowApiRequest>,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers, q.token.as_deref()) {
        return resp;
    }
    let cwd = req
        .cwd
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(state.engine.host_info().cwd));
    let discovered = match resolve_workflow_target(&req.target, &cwd) {
        Ok(d) => d,
        Err(err) => return json_err(StatusCode::BAD_REQUEST, err),
    };
    let kv_args: Vec<String> = req.inputs.iter().map(|(k, v)| format!("{k}={v}")).collect();
    let resolved_inputs = match resolve_inputs(&discovered.metadata, &kv_args) {
        Ok(i) => i,
        Err(err) => return json_err(StatusCode::BAD_REQUEST, err),
    };
    let store = RunStore::open_default();
    let meta = match store.create_run_with_options(
        &discovered.name,
        &discovered.path,
        &cwd,
        discovered.scope,
        "manual",
        resolved_inputs,
        discovered.metadata,
        CreateRunOptions::default(),
    ) {
        Ok(m) => m,
        Err(err) => return json_err(StatusCode::INTERNAL_SERVER_ERROR, err),
    };
    match spawn_detached_run_process(&store, &meta, false) {
        Ok(pid) => Json(serde_json::json!({
            "ok": true,
            "run_id": meta.run_id,
            "name": meta.name,
            "status": "running",
            "runner_pid": pid,
        }))
        .into_response(),
        Err(err) => json_err(StatusCode::INTERNAL_SERVER_ERROR, err),
    }
}

pub(super) async fn api_get_workflow_run(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(raw_id): Path<String>,
    Query(q): Query<TokenQuery>,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers, q.token.as_deref()) {
        return resp;
    }
    let store = RunStore::open_default();
    let run_id = match store.resolve_run_id(&raw_id) {
        Ok(id) => id,
        Err(err) => return json_err(StatusCode::NOT_FOUND, err),
    };
    let meta = match store.load_meta(&run_id) {
        Ok(m) => m,
        Err(err) => return json_err(StatusCode::NOT_FOUND, err),
    };
    let index = match store.read_journal(&run_id) {
        Ok(i) => i,
        Err(err) => return json_err(StatusCode::INTERNAL_SERVER_ERROR, err),
    };

    let mut steps = Vec::new();
    let mut plan_steps: Vec<PlanStep> = Vec::new();
    for sid in &index.step_order {
        if let Some(s) = index.finished_steps.get(sid) {
            let has_stdout =
                !s.output_omitted && (s.stdout_b64.is_some() || s.stdout_artifact.is_some());
            steps.push(serde_json::json!({
                "step_id": s.step_id,
                "kind": "step",
                "status": "completed",
                "exit_code": s.exit_code,
                "keep_exit": s.keep_exit,
                "duration_ms": s.duration_ms,
                "argv": s.argv,
                "output_omitted": s.output_omitted,
                "has_stdout": has_stdout,
            }));
            plan_steps.push(PlanStep {
                title: format!("{} (exit {}, {}ms)", s.step_id, s.exit_code, s.duration_ms),
                status: if s.exit_code == 0 || s.keep_exit {
                    PlanStepStatus::Done
                } else {
                    PlanStepStatus::Failed
                },
            });
        } else if let Some(a) = index.resolved_asks.get(sid) {
            steps.push(serde_json::json!({
                "step_id": a.step_id,
                "kind": "ask",
                "status": "completed",
                "answer": a.answer,
            }));
            plan_steps.push(PlanStep {
                title: format!("{} -> {}", a.step_id, a.answer),
                status: PlanStepStatus::Done,
            });
        } else if let Some(w) = index.completed_waits.get(sid) {
            steps.push(serde_json::json!({
                "step_id": sid,
                "kind": "wait",
                "status": "completed",
                "wake_at_unix": w.wake_at_unix,
                "session_id": w.session_id,
                "session_status": w.session_status,
                "exit_code": w.exit_code,
            }));
            let title = if let Some(ref s_id) = w.session_id {
                format!(
                    "{sid} (session {s_id}: {}, exit {})",
                    w.session_status.as_deref().unwrap_or("idle"),
                    w.exit_code
                )
            } else {
                format!("{sid} (timer elapsed)")
            };
            plan_steps.push(PlanStep {
                title,
                status: if w.exit_code == 0 {
                    PlanStepStatus::Done
                } else {
                    PlanStepStatus::Failed
                },
            });
        }
    }
    for (sid, argv) in &index.incomplete_steps {
        plan_steps.push(PlanStep {
            title: format!("{sid} ({})", argv.join(" ")),
            status: PlanStepStatus::InProgress,
        });
    }
    if let Some(ref ask) = meta.waiting_ask {
        plan_steps.push(PlanStep {
            title: format!("{} — {}", ask.step_id, ask.prompt),
            status: PlanStepStatus::InProgress,
        });
    }
    if let Some(ref ws) = meta.waiting_session {
        let node_tag = ws
            .node
            .as_deref()
            .map(|n| format!("@{n}"))
            .unwrap_or_default();
        plan_steps.push(PlanStep {
            title: format!(
                "{} — waiting for session {}{node_tag}",
                ws.step_id, ws.session_id
            ),
            status: PlanStepStatus::InProgress,
        });
    }

    let stderr_tail = std::fs::read(store.stderr_log_path(&run_id))
        .ok()
        .map(|bytes| {
            let max_bytes = 32 * 1024;
            let tail = if bytes.len() > max_bytes {
                let mut start = bytes.len() - max_bytes;
                let limit = (start + 3).min(bytes.len());
                while start < limit && (bytes[start] & 0b1100_0000) == 0b1000_0000 {
                    start += 1;
                }
                &bytes[start..]
            } else {
                &bytes[..]
            };
            String::from_utf8_lossy(tail).into_owned()
        })
        .unwrap_or_default();

    let drift_preview = if meta.status == RunStatus::DriftDetected {
        let drift_anchor = meta.drift.as_ref().map(|d| d.step_id.as_str());
        let mut started = false;
        let mut affected = Vec::new();
        if let Some(anchor) = drift_anchor {
            for sid in &index.step_order {
                if sid == anchor {
                    started = true;
                }
                if started && let Some(s) = index.finished_steps.get(sid) {
                    affected.push(serde_json::json!({
                        "step_id": s.step_id,
                        "argv": s.argv,
                        "exit_code": s.exit_code,
                        "risk": is_risky_step_argv(&s.argv, s.exit_code),
                    }));
                }
            }
        }
        Some(serde_json::json!({
            "drift_step": drift_anchor,
            "affected_steps": affected,
        }))
    } else {
        None
    };

    let linked_approvals = collect_linked_session_approvals(&state.engine, &meta);
    Json(serde_json::json!({
        "meta": meta,
        "steps": steps,
        "plan_steps": plan_steps,
        "incomplete_steps": index.incomplete_steps,
        "stderr_tail": stderr_tail,
        "linked_session_approvals": linked_approvals,
        "drift_preview": drift_preview,
    }))
    .into_response()
}

#[derive(Debug, Deserialize)]
pub(super) struct WorkflowStepOutputQuery {
    step: String,
    #[serde(default)]
    token: Option<String>,
}

/// Inspect cached stdout for a single committed step (`wf logs --step <step_id>`).
/// Passes `step` via query string (`?step=prep%231`) so `#` in step IDs never collides with
/// URL fragments across older Hive/HTTP proxies.
pub(super) async fn api_get_workflow_step_output(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(raw_id): Path<String>,
    Query(q): Query<WorkflowStepOutputQuery>,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers, q.token.as_deref()) {
        return resp;
    }
    let step_id = q.step.trim();
    if step_id.is_empty() {
        return json_err(StatusCode::BAD_REQUEST, "missing `step` query parameter");
    }
    let store = RunStore::open_default();
    let run_id = match store.resolve_run_id(&raw_id) {
        Ok(id) => id,
        Err(err) => return json_err(StatusCode::NOT_FOUND, err),
    };
    let index = match store.read_journal(&run_id) {
        Ok(i) => i,
        Err(err) => return json_err(StatusCode::INTERNAL_SERVER_ERROR, err),
    };
    let Some(step) = index.finished_steps.get(step_id) else {
        return json_err(
            StatusCode::NOT_FOUND,
            format!("step `{step_id}` not found in workflow run `{run_id}`"),
        );
    };
    if step.output_omitted {
        return Json(serde_json::json!({
            "ok": true,
            "run_id": run_id,
            "step_id": step.step_id,
            "output_omitted": true,
            "stdout": "",
            "total_bytes": 0,
            "truncated": false,
        }))
        .into_response();
    }
    match store.load_step_stdout(&run_id, step) {
        Ok(bytes) => {
            const MAX_PREVIEW_BYTES: usize = 256 * 1024;
            let total_bytes = bytes.len();
            let truncated = total_bytes > MAX_PREVIEW_BYTES;
            let slice = if truncated {
                &bytes[..MAX_PREVIEW_BYTES]
            } else {
                &bytes[..]
            };
            let stdout = String::from_utf8_lossy(slice).into_owned();
            Json(serde_json::json!({
                "ok": true,
                "run_id": run_id,
                "step_id": step.step_id,
                "output_omitted": false,
                "stdout": stdout,
                "total_bytes": total_bytes,
                "truncated": truncated,
            }))
            .into_response()
        }
        Err(err) => json_err(StatusCode::INTERNAL_SERVER_ERROR, err),
    }
}

#[derive(Debug, Deserialize)]
pub(super) struct AnswerWorkflowApiRequest {
    value: String,
    #[serde(default = "default_resume_true")]
    resume: bool,
    #[serde(default)]
    from_agent: bool,
}

fn default_resume_true() -> bool {
    true
}

pub(super) async fn api_answer_workflow_run(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(raw_id): Path<String>,
    Query(q): Query<TokenQuery>,
    Json(req): Json<AnswerWorkflowApiRequest>,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers, q.token.as_deref()) {
        return resp;
    }
    let caller = if req.from_agent || headers.contains_key("x-anix-agent-caller") {
        AnswerCallerKind::Agent
    } else if headers
        .get("x-anix-channel-caller")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|s| !s.trim().is_empty())
    {
        AnswerCallerKind::Channel
    } else {
        AnswerCallerKind::WebUi
    };

    let store = RunStore::open_default();
    let prior_epoch = store
        .resolve_run_id(&raw_id)
        .ok()
        .and_then(|rid| store.load_meta(&rid).ok())
        .and_then(|m| m.waiting_ask.map(|w| (m.run_id, w.step_id, w.epoch)));

    let (run_id, step_id, answer) =
        match answer_waiting_ask_checked(&store, &raw_id, &req.value, caller) {
            Ok(v) => v,
            Err(err) => {
                let status = if err.contains("assurance=") || err.contains("may not self-approve") {
                    StatusCode::FORBIDDEN
                } else {
                    StatusCode::BAD_REQUEST
                };
                return json_err(status, err);
            }
        };

    if let Some((rid, sid, ep)) = prior_epoch {
        state
            .engine
            .emit_external_event(ServerEvent::ApprovalResolved {
                session_id: format!("wf:{rid}"),
                approval_id: format!("wf:{rid}:{sid}:{ep}"),
                remaining_count: 0,
            });
    }

    let mut runner_pid = None;
    if req.resume
        && let Ok(meta) = store.load_meta(&run_id)
        && let Ok(pid) = spawn_detached_run_process(&store, &meta, false)
    {
        runner_pid = Some(pid);
    }

    Json(serde_json::json!({
        "ok": true,
        "run_id": run_id,
        "step_id": step_id,
        "answer": answer,
        "resumed": req.resume,
        "runner_pid": runner_pid,
    }))
    .into_response()
}

#[derive(Debug, Default, Deserialize)]
pub(super) struct ResumeWorkflowApiRequest {
    #[serde(default)]
    from_drift: bool,
    #[serde(default)]
    reload: bool,
}

pub(super) async fn api_resume_workflow_run(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(raw_id): Path<String>,
    Query(q): Query<TokenQuery>,
    body: Option<Json<ResumeWorkflowApiRequest>>,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers, q.token.as_deref()) {
        return resp;
    }
    let req = body.map(|Json(b)| b).unwrap_or_default();
    let store = RunStore::open_default();
    let run_id = match store.resolve_run_id(&raw_id) {
        Ok(id) => id,
        Err(err) => return json_err(StatusCode::NOT_FOUND, err),
    };
    let mut meta = match store.load_meta(&run_id) {
        Ok(m) => m,
        Err(err) => return json_err(StatusCode::NOT_FOUND, err),
    };
    if meta.status == RunStatus::Running && meta.runner_pid.is_some_and(is_pid_alive) {
        return json_err(
            StatusCode::CONFLICT,
            format!("run `{run_id}` is already running"),
        );
    }
    if meta.waiting_ask.is_some() {
        return json_err(
            StatusCode::CONFLICT,
            format!("run `{run_id}` is waiting on a human ask; answer it first"),
        );
    }
    if req.reload {
        if let Err(err) = store.reload_snapshot(&meta) {
            return json_err(StatusCode::BAD_REQUEST, err);
        }
        if let Ok(raw) = std::fs::read_to_string(&meta.script_path) {
            meta.metadata = anix_workflow::spec::parse_workflow_metadata(&raw);
            let _ = store.save_meta(&meta);
        }
    }
    match spawn_detached_run_process(&store, &meta, req.from_drift) {
        Ok(pid) => Json(serde_json::json!({
            "ok": true,
            "run_id": run_id,
            "status": "running",
            "runner_pid": pid,
        }))
        .into_response(),
        Err(err) => json_err(StatusCode::INTERNAL_SERVER_ERROR, err),
    }
}

pub(super) async fn api_cancel_workflow_run(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(raw_id): Path<String>,
    Query(q): Query<TokenQuery>,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers, q.token.as_deref()) {
        return resp;
    }
    let store = RunStore::open_default();
    let run_id = match store.resolve_run_id(&raw_id) {
        Ok(id) => id,
        Err(err) => return json_err(StatusCode::NOT_FOUND, err),
    };
    let mut meta = match store.load_meta(&run_id) {
        Ok(m) => m,
        Err(err) => return json_err(StatusCode::NOT_FOUND, err),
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
    Json(serde_json::json!({
        "ok": true,
        "run_id": run_id,
        "status": "cancelled",
    }))
    .into_response()
}

#[derive(Debug, Deserialize)]
pub(super) struct ToggleWorkflowTriggerRequest {
    name: String,
    enabled: bool,
}

/// Local human administrator trigger toggle (`enabled` flag in `~/.config/anix/workflows.toml`).
/// Explicitly rejects remote mesh callers and agent callers.
pub(super) async fn api_toggle_workflow_trigger(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<TokenQuery>,
    Json(req): Json<ToggleWorkflowTriggerRequest>,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers, q.token.as_deref()) {
        return resp;
    }
    let (_, is_remote) = verified_audit_caller(&state, &headers);
    if is_remote || headers.contains_key("x-anix-agent-caller") {
        return json_err(
            StatusCode::FORBIDDEN,
            "workflow triggers may only be toggled by the local human administrator",
        );
    }
    let cfg_path = default_workflows_config_path();
    let mut cfg = match load_workflows_config(&cfg_path) {
        Ok(c) => c,
        Err(err) => return json_err(StatusCode::INTERNAL_SERVER_ERROR, err),
    };
    let Some(entry) = cfg.workflows.get_mut(req.name.trim()) else {
        return json_err(
            StatusCode::NOT_FOUND,
            format!("workflow trigger `{}` not found", req.name.trim()),
        );
    };
    entry.enabled = req.enabled;
    if let Err(err) = save_workflows_config(&cfg_path, &cfg) {
        return json_err(StatusCode::INTERNAL_SERVER_ERROR, err);
    }
    Json(serde_json::json!({
        "ok": true,
        "name": req.name.trim(),
        "enabled": req.enabled,
    }))
    .into_response()
}

/// Fire any enabled `store` triggers configured in `~/.config/anix/workflows.toml` whose
/// `(namespace, key_prefix, include_deletes)` filter matches one or more newly persisted
/// `PeerStore` records.
///
/// Loop & storm guards:
/// - Skips triggers belonging to `source_workflow` unless `allow_self_trigger == true`.
/// - Uses a deterministic versioned dedup key (`ns + key + updated_at_ms + origin + deleted`)
///   so repeated anti-entropy syncs of the same LWW record never re-fire.
/// - Respects each trigger's `ConcurrencyPolicy` (`skip` / `queue` / `replace`) and `max_policy`.
pub(super) fn trigger_store_workflows_for_records(
    records: &[workbench_core::peer_store::StoreRecord],
    source: &str,
    source_workflow: Option<&str>,
) {
    if records.is_empty() {
        return;
    }
    let cfg_path = default_workflows_config_path();
    let Ok(cfg) = load_workflows_config(&cfg_path) else {
        return;
    };
    let has_any = cfg
        .workflows
        .values()
        .any(|e| e.enabled && e.store.is_some());
    if !has_any {
        return;
    }

    let run_store = RunStore::open_default();
    for (wf_name, entry) in &cfg.workflows {
        if !entry.enabled {
            continue;
        }
        let Some(ref store_spec) = entry.store else {
            continue;
        };
        if !store_spec.allow_self_trigger
            && source_workflow.is_some_and(|src| src.eq_ignore_ascii_case(wf_name))
        {
            continue;
        }
        let mut matched: Vec<&workbench_core::peer_store::StoreRecord> = records
            .iter()
            .filter(|r| store_spec.matches(&r.ns, &r.key, r.deleted))
            .collect();
        if matched.is_empty() {
            continue;
        }
        matched.sort_by(|a, b| {
            a.ts_ms
                .cmp(&b.ts_ms)
                .then_with(|| a.key.cmp(&b.key))
                .then_with(|| a.origin_node.cmp(&b.origin_node))
        });

        let mut dedup_sig = format!("store:{wf_name}");
        for r in &matched {
            dedup_sig.push('|');
            dedup_sig.push_str(&r.ns);
            dedup_sig.push(':');
            dedup_sig.push_str(&r.key);
            dedup_sig.push('@');
            dedup_sig.push_str(&r.ts_ms.to_string());
            dedup_sig.push('#');
            dedup_sig.push_str(&r.origin_node);
            if r.deleted {
                dedup_sig.push_str("!del");
            }
        }
        let dedup_key = format!(
            "store:{wf_name}:{}",
            anix_workflow::sha256_hex(dedup_sig.as_bytes())
        );
        let primary = matched[matched.len() - 1];

        let payload = serde_json::json!({
            "trigger": "store",
            "workflow": wf_name,
            "source": source,
            "namespace": primary.ns,
            "key": primary.key,
            "origin_node": primary.origin_node,
            "ts_ms": primary.ts_ms,
            "deleted": primary.deleted,
            "value": primary.value,
            "records": matched,
        });
        let raw_bytes = serde_json::to_vec_pretty(&payload).ok();
        let _ = trigger_workflow_run(
            &run_store,
            wf_name,
            entry,
            "store",
            BTreeMap::new(),
            raw_bytes,
            Some(primary.origin_node.clone()),
            Some(&dedup_key),
            entry.max_policy.clone(),
        );
    }
}

fn format_trigger_redacted(name: &str, e: &WorkflowTriggerEntry) -> serde_json::Value {
    serde_json::json!({
        "name": name,
        "path": e.path,
        "cwd": e.cwd,
        "enabled": e.enabled,
        "schedule": e.schedule,
        "concurrency": e.concurrency,
        "missed_trigger": e.missed_trigger,
        "webhook": e.webhook.as_ref().map(|w| serde_json::json!({
            "slug": w.slug,
            "path": format!("/api/workflows/hooks/{}", w.slug),
            "configured": true,
        })),
        "hive": e.hive,
        "store": e.store,
        "max_policy": e.max_policy,
    })
}

#[derive(Debug, Deserialize)]
pub(super) struct UpsertWorkflowTriggerRequest {
    path: String,
    #[serde(default)]
    cwd: Option<String>,
    #[serde(default = "default_resume_true")]
    enabled: bool,
    #[serde(default)]
    schedule: Option<String>,
    #[serde(default)]
    concurrency: Option<String>,
    #[serde(default)]
    missed_trigger: Option<String>,
    #[serde(default)]
    webhook_slug: Option<String>,
    #[serde(default)]
    webhook_secret: Option<String>,
    #[serde(default)]
    rotate_webhook_secret: bool,
    #[serde(default)]
    clear_webhook: bool,
    #[serde(default)]
    hive_allow: Vec<String>,
    #[serde(default)]
    store_namespace: Option<String>,
    #[serde(default)]
    store_key_prefix: Option<String>,
    #[serde(default)]
    store_include_deletes: bool,
    #[serde(default)]
    store_allow_self: bool,
    #[serde(default)]
    max_policy: Option<String>,
}

/// Local human administrator trigger create/update (`PUT /api/workflows/triggers/{name}`).
/// Rejects remote mesh callers and agent callers; returns plaintext `webhook_secret` ONLY when
/// freshly generated or explicitly rotated (never exposed by `GET /api/workflows`).
pub(super) async fn api_put_workflow_trigger(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(raw_name): Path<String>,
    Query(q): Query<TokenQuery>,
    Json(req): Json<UpsertWorkflowTriggerRequest>,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers, q.token.as_deref()) {
        return resp;
    }
    let (_, is_remote) = verified_audit_caller(&state, &headers);
    if is_remote || headers.contains_key("x-anix-agent-caller") {
        return json_err(
            StatusCode::FORBIDDEN,
            "workflow triggers may only be configured by the local human administrator",
        );
    }

    let name = match anix_workflow::validate_step_key(&raw_name) {
        Ok(n) => n,
        Err(err) => {
            return json_err(
                StatusCode::BAD_REQUEST,
                format!("invalid trigger name: {err}"),
            );
        }
    };

    let default_cwd = PathBuf::from(state.engine.host_info().cwd);
    let resolved_path = match resolve_workflow_target(req.path.trim(), &default_cwd) {
        Ok(d) => std::fs::canonicalize(&d.path).unwrap_or(d.path),
        Err(err) => return json_err(StatusCode::BAD_REQUEST, err),
    };

    let schedule = req
        .schedule
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    if let Some(ref cron) = schedule
        && let Err(err) = CronExpr::parse(cron)
    {
        return json_err(StatusCode::BAD_REQUEST, err);
    }

    let concurrency = match req.concurrency.as_deref() {
        Some(raw) if !raw.trim().is_empty() => match ConcurrencyPolicy::parse_str(raw) {
            Ok(c) => c,
            Err(err) => return json_err(StatusCode::BAD_REQUEST, err),
        },
        _ => ConcurrencyPolicy::Skip,
    };

    let missed_trigger = match req
        .missed_trigger
        .as_deref()
        .map(|s| s.trim().to_ascii_lowercase())
        .as_deref()
    {
        None | Some("") | Some("skip") => MissedTriggerPolicy::Skip,
        Some("catch_up_once") => MissedTriggerPolicy::CatchUpOnce,
        Some(other) => {
            return json_err(
                StatusCode::BAD_REQUEST,
                format!("invalid missed_trigger `{other}` (expected `skip` or `catch_up_once`)"),
            );
        }
    };

    let max_policy = match req
        .max_policy
        .as_deref()
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty())
    {
        None => None,
        Some(ref mp) if matches!(mp.as_str(), "plan" | "ask" | "auto") => Some(mp.clone()),
        Some(other) => {
            return json_err(
                StatusCode::BAD_REQUEST,
                format!("invalid max_policy `{other}` (expected `plan`, `ask`, or `auto`)"),
            );
        }
    };

    let cfg_path = default_workflows_config_path();
    let mut cfg = match load_workflows_config(&cfg_path) {
        Ok(c) => c,
        Err(err) => return json_err(StatusCode::INTERNAL_SERVER_ERROR, err),
    };
    let existing = cfg.workflows.get(&name).cloned();

    let mut returned_secret: Option<String> = None;
    let webhook = if req.clear_webhook {
        None
    } else if let Some(raw_slug) = req
        .webhook_slug
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let slug = match validate_webhook_slug(raw_slug) {
            Ok(s) => s,
            Err(err) => return json_err(StatusCode::BAD_REQUEST, err),
        };
        let slug_taken = cfg.workflows.iter().any(|(other_name, other_entry)| {
            other_name != &name
                && other_entry
                    .webhook
                    .as_ref()
                    .is_some_and(|w| w.slug.eq_ignore_ascii_case(&slug))
        });
        if slug_taken {
            return json_err(
                StatusCode::CONFLICT,
                format!("webhook slug `{slug}` is already used by another trigger"),
            );
        }
        let secret = if req.rotate_webhook_secret {
            let s = generate_webhook_secret();
            returned_secret = Some(s.clone());
            s
        } else if let Some(explicit) = req
            .webhook_secret
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            returned_secret = Some(explicit.to_owned());
            explicit.to_owned()
        } else if let Some(prev) = existing.as_ref().and_then(|e| e.webhook.as_ref()) {
            prev.secret.clone()
        } else {
            let s = generate_webhook_secret();
            returned_secret = Some(s.clone());
            s
        };
        Some(WebhookTriggerSpec { slug, secret })
    } else {
        None
    };

    let clean_hive_allow: Vec<String> = req
        .hive_allow
        .into_iter()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .collect();
    let hive = if !clean_hive_allow.is_empty() {
        Some(HiveTriggerSpec {
            allow: clean_hive_allow,
            max_policy: max_policy.clone().or_else(|| Some("ask".to_owned())),
        })
    } else {
        None
    };

    let store_trigger = match req
        .store_namespace
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(raw_ns) => {
            let namespace = match validate_store_namespace(raw_ns) {
                Ok(n) => n,
                Err(err) => return json_err(StatusCode::BAD_REQUEST, err),
            };
            let key_prefix = match req.store_key_prefix.as_deref() {
                Some(raw_pfx) => match validate_store_key_prefix(raw_pfx) {
                    Ok(p) => p,
                    Err(err) => return json_err(StatusCode::BAD_REQUEST, err),
                },
                None => None,
            };
            Some(StoreTriggerSpec {
                namespace,
                key_prefix,
                include_deletes: req.store_include_deletes,
                allow_self_trigger: req.store_allow_self,
            })
        }
        None => None,
    };

    let cwd = req
        .cwd
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .or_else(|| existing.as_ref().and_then(|e| e.cwd.clone()))
        .or(Some(default_cwd));

    let entry = WorkflowTriggerEntry {
        path: resolved_path,
        cwd,
        enabled: req.enabled,
        schedule,
        concurrency,
        missed_trigger,
        webhook,
        hive,
        store: store_trigger,
        default_inputs: existing
            .as_ref()
            .map(|e| e.default_inputs.clone())
            .unwrap_or_default(),
        max_policy,
    };
    cfg.workflows.insert(name.clone(), entry.clone());
    if let Err(err) = save_workflows_config(&cfg_path, &cfg) {
        return json_err(StatusCode::INTERNAL_SERVER_ERROR, err);
    }

    Json(serde_json::json!({
        "ok": true,
        "name": name,
        "trigger": format_trigger_redacted(&name, &entry),
        "webhook_secret": returned_secret,
    }))
    .into_response()
}

/// Local human administrator trigger delete (`DELETE /api/workflows/triggers/{name}`).
pub(super) async fn api_delete_workflow_trigger(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(raw_name): Path<String>,
    Query(q): Query<TokenQuery>,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers, q.token.as_deref()) {
        return resp;
    }
    let (_, is_remote) = verified_audit_caller(&state, &headers);
    if is_remote || headers.contains_key("x-anix-agent-caller") {
        return json_err(
            StatusCode::FORBIDDEN,
            "workflow triggers may only be removed by the local human administrator",
        );
    }
    let name = raw_name.trim();
    let cfg_path = default_workflows_config_path();
    let mut cfg = match load_workflows_config(&cfg_path) {
        Ok(c) => c,
        Err(err) => return json_err(StatusCode::INTERNAL_SERVER_ERROR, err),
    };
    if cfg.workflows.remove(name).is_none() {
        return json_err(
            StatusCode::NOT_FOUND,
            format!("workflow trigger `{name}` not found"),
        );
    }
    if let Err(err) = save_workflows_config(&cfg_path, &cfg) {
        return json_err(StatusCode::INTERNAL_SERVER_ERROR, err);
    }
    Json(serde_json::json!({
        "ok": true,
        "name": name,
        "removed": true,
    }))
    .into_response()
}

#[derive(Debug, Default, Deserialize)]
pub(super) struct GcWorkflowRunsRequest {
    #[serde(default)]
    keep_days: Option<u64>,
    #[serde(default)]
    keep_max: Option<usize>,
    #[serde(default)]
    dry_run: bool,
}

/// Prune old terminal workflow runs (`POST /api/workflows/gc`).
pub(super) async fn api_gc_workflow_runs(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<TokenQuery>,
    body: Option<Json<GcWorkflowRunsRequest>>,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers, q.token.as_deref()) {
        return resp;
    }
    if headers.contains_key("x-anix-agent-caller") {
        return json_err(
            StatusCode::FORBIDDEN,
            "agent callers may not invoke workflow GC",
        );
    }
    let req = body.map(|Json(b)| b).unwrap_or_default();
    let keep_days = req.keep_days.unwrap_or(30);
    let keep_max = req.keep_max.unwrap_or(200);
    let store = RunStore::open_default();
    let removed = store.gc_runs(keep_days, keep_max, req.dry_run);
    Json(serde_json::json!({
        "ok": true,
        "dry_run": req.dry_run,
        "count": removed.len(),
        "removed": removed,
    }))
    .into_response()
}

/// Public-with-secret inbound Webhook trigger (`POST /api/workflows/hooks/{slug}`).
/// Enforces constant-time shared-secret or `X-Hub-Signature-256` HMAC verification, 1 MiB body
/// limit (applied via `DefaultBodyLimit`), delivery-ID deduplication via `runs/by-key/`, and
/// passes untrusted body strictly through `$ANIX_WF_INPUT_FILE` (never interpolated into argv).
pub(super) async fn api_workflow_webhook(
    Path(raw_slug): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let slug = raw_slug.trim().to_ascii_lowercase();
    let cfg_path = default_workflows_config_path();
    let cfg = match load_workflows_config(&cfg_path) {
        Ok(c) => c,
        Err(err) => return json_err(StatusCode::INTERNAL_SERVER_ERROR, err),
    };

    let matched = cfg.workflows.iter().find(|(_, entry)| {
        entry.enabled
            && entry
                .webhook
                .as_ref()
                .is_some_and(|w| w.slug.eq_ignore_ascii_case(&slug))
    });
    let Some((wf_name, entry)) = matched else {
        return json_err(StatusCode::NOT_FOUND, "webhook not found");
    };
    let Some(ref wh) = entry.webhook else {
        return json_err(StatusCode::NOT_FOUND, "webhook not found");
    };

    let bearer_or_hdr = headers
        .get("x-anix-webhook-secret")
        .and_then(|v| v.to_str().ok())
        .or_else(|| {
            headers
                .get(header::AUTHORIZATION)
                .and_then(|v| v.to_str().ok())
                .and_then(|raw| {
                    raw.strip_prefix("Bearer ")
                        .or_else(|| raw.strip_prefix("bearer "))
                })
        });
    let hub_sig = headers
        .get("x-hub-signature-256")
        .and_then(|v| v.to_str().ok());

    if !verify_webhook_auth(&wh.secret, bearer_or_hdr, hub_sig, &body) {
        return json_err(
            StatusCode::UNAUTHORIZED,
            "invalid webhook secret or signature",
        );
    }

    let delivery_id = [
        "x-anix-delivery",
        "x-github-delivery",
        "x-gitea-delivery",
        "idempotency-key",
    ]
    .iter()
    .find_map(|h| {
        headers
            .get(*h)
            .and_then(|v| v.to_str().ok())
            .map(str::trim)
            .filter(|s| !s.is_empty())
    });
    let dedup_key = delivery_id.map(|d| format!("webhook:{slug}:{d}"));

    let store = RunStore::open_default();
    match trigger_workflow_run(
        &store,
        wf_name,
        entry,
        "webhook",
        BTreeMap::new(),
        Some(body.to_vec()),
        None,
        dedup_key.as_deref(),
        entry.max_policy.clone(),
    ) {
        Ok(outcome) => {
            let status = if outcome.deduplicated || outcome.run_id.is_none() {
                StatusCode::OK
            } else {
                StatusCode::ACCEPTED
            };
            (
                status,
                Json(serde_json::json!({
                    "ok": true,
                    "workflow": wf_name,
                    "run_id": outcome.run_id,
                    "status": outcome.status,
                    "deduplicated": outcome.deduplicated,
                    "queued": outcome.queued,
                    "skipped_reason": outcome.skipped_reason,
                })),
            )
                .into_response()
        }
        Err(err) => json_err(StatusCode::INTERNAL_SERVER_ERROR, err),
    }
}
