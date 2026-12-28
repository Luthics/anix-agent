//! Daemon restart auto-resume recovery (Bot + regular sessions with 3 safety guardrails)
//! and `--drain` graceful upgrade control API.

use std::collections::HashMap;

use anix_hive::notifications::NotifyPayload;
use axum::Json;
use axum::body::Bytes;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use serde::{Deserialize, Serialize};
use workbench_core::bots::{BotEnvelope, BotEventKind, BotEventTrust, BotSpec, BotStore};
use workbench_core::inflight::{
    InflightRecoveryDecision, InflightRecoveryPolicy, InflightResumeCarry, InflightTurnRecord,
    clear_inflight_turn, evaluate_inflight_recovery, format_bot_crash_resume_prompt,
    format_elapsed_compact, format_session_crash_resume_prompt, save_inflight_turn,
};
use workbench_core::workbench::NoticeSeverity;
use workbench_host::PromptSubmission;
use workbench_proto::{
    PromptDelivery, PromptOrigin, TimelineItem, TimelineItemKind, parse_rfc3339_unix,
};

use super::authz::{can_view_session, require_admin, resolve_principal};
use super::bots::{bot_supervisor_notify, push_bot_notification};
use super::{AppState, TokenQuery, json_err};

/// Structured summary returned by [`recover_inflight_turns_once`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct InflightRecoveryReport {
    pub resumed_bots: usize,
    pub resumed_sessions: usize,
    pub skipped_user_cancelled: usize,
    pub skipped_disabled: usize,
    pub skipped_already_queued: usize,
    #[serde(default)]
    pub skipped_already_delivered: usize,
    pub circuit_broken: usize,
    pub stale_expired: usize,
    pub orphaned_cleared: usize,
    pub errors: Vec<String>,
}

impl InflightRecoveryReport {
    pub fn total_actions(&self) -> usize {
        self.resumed_bots
            + self.resumed_sessions
            + self.skipped_user_cancelled
            + self.skipped_disabled
            + self.skipped_already_queued
            + self.skipped_already_delivered
            + self.circuit_broken
            + self.stale_expired
            + self.orphaned_cleared
            + self.errors.len()
    }
}

/// False-positive guard before recovery acts on a leftover `inflight.json`:
/// - For Bot sessions: if a `BotSay` was already emitted at or after `started_at_unix` and no
///   subsequent human `UserMessage` arrived after it, the turn already delivered its answer.
/// - For regular sessions: if a completed (`streaming == false`) non-empty `AssistantMessage` was
///   already emitted at or after `started_at_unix` and no subsequent `UserMessage` arrived after
///   it, the turn already completed cleanly.
pub(super) fn is_inflight_turn_already_delivered(
    items: &[TimelineItem],
    is_bot: bool,
    started_at_unix: i64,
) -> bool {
    if is_bot {
        let Some(say_idx) = items.iter().rposition(|it| {
            matches!(&it.kind, TimelineItemKind::BotSay { .. })
                && parse_rfc3339_unix(&it.ts).is_some_and(|ts| ts >= started_at_unix)
        }) else {
            return false;
        };
        let has_newer_human = items[say_idx + 1..].iter().any(|it| {
            matches!(
                &it.kind,
                TimelineItemKind::UserMessage { origin, text, media, .. }
                    if origin.as_ref().is_none_or(|o| o.is_human())
                        && (!text.trim().is_empty() || !media.is_empty())
            )
        });
        !has_newer_human
    } else {
        let Some(asst_idx) = items.iter().rposition(|it| {
            matches!(
                &it.kind,
                TimelineItemKind::AssistantMessage { streaming: false, text, .. }
                    if !text.trim().is_empty()
            ) && parse_rfc3339_unix(&it.ts).is_some_and(|ts| ts >= started_at_unix)
        }) else {
            return false;
        };
        let has_newer_user = items[asst_idx + 1..].iter().any(|it| {
            matches!(
                &it.kind,
                TimelineItemKind::UserMessage { text, media, .. }
                    if !text.trim().is_empty() || !media.is_empty()
            )
        });
        !has_newer_user
    }
}

/// Extract [`InflightResumeCarry`] embedded in a `BotEventKind::CrashResume` envelope payload
/// so `submit_prompt_with_resume_carry` preserves the original `turn_id` and `resume_attempts`.
pub(super) fn extract_resume_carry_from_envelope(env: &BotEnvelope) -> Option<InflightResumeCarry> {
    if env.kind != BotEventKind::CrashResume {
        return None;
    }
    let payload = env.payload.as_ref()?;
    let turn_id = payload.get("turn_id")?.as_str()?.trim();
    if turn_id.is_empty() {
        return None;
    }
    let resume_attempts = payload
        .get("resume_attempts")
        .and_then(|v| v.as_u64())
        .map(|n| n as u32)
        .unwrap_or(1);
    let started_at_unix = payload
        .get("started_at_unix")
        .and_then(|v| v.as_i64())
        .unwrap_or(env.created_at_unix);
    let started_at = payload
        .get("started_at")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_owned();
    let prompt_summary = payload
        .get("prompt_summary")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_owned();
    let bot_id = payload
        .get("bot_id")
        .and_then(|v| v.as_str())
        .map(ToOwned::to_owned)
        .or_else(|| Some(env.bot_id.clone()));
    Some(InflightResumeCarry {
        turn_id: turn_id.to_owned(),
        resume_attempts,
        prompt_summary,
        started_at_unix,
        started_at,
        bot_id,
    })
}

/// Scan all persisted session directories for unclosed `inflight.json` checkpoints and apply the
/// 3 safety guardrails for both Always-On Bot sessions and regular non-Bot sessions.
pub(super) fn recover_inflight_turns_once(
    state: &AppState,
    bot_store: &BotStore,
    policy: &InflightRecoveryPolicy,
    now_unix: i64,
) -> InflightRecoveryReport {
    let scanned = state.engine.scan_inflight_turns();
    recover_inflight_turns_from_entries(state, bot_store, policy, now_unix, scanned)
}

#[cfg(test)]
pub(super) fn recover_inflight_turns_in_root(
    state: &AppState,
    bot_store: &BotStore,
    scan_root: &std::path::Path,
    policy: &InflightRecoveryPolicy,
    now_unix: i64,
) -> InflightRecoveryReport {
    let scanned = workbench_core::inflight::scan_inflight_turns(scan_root);
    recover_inflight_turns_from_entries(state, bot_store, policy, now_unix, scanned)
}

fn recover_inflight_turns_from_entries(
    state: &AppState,
    bot_store: &BotStore,
    policy: &InflightRecoveryPolicy,
    now_unix: i64,
    scanned: Vec<(std::path::PathBuf, InflightTurnRecord)>,
) -> InflightRecoveryReport {
    let mut report = InflightRecoveryReport::default();
    if scanned.is_empty() {
        return report;
    }

    let bots = bot_store.list();
    let mut bots_by_id: HashMap<String, BotSpec> = HashMap::new();
    let mut bots_by_session: HashMap<String, BotSpec> = HashMap::new();
    for b in bots {
        if let Some(ref sid) = b.session_id
            && !sid.trim().is_empty()
        {
            bots_by_session.insert(sid.clone(), b.clone());
        }
        bots_by_id.insert(b.id.clone(), b);
    }

    for (session_dir, mut rec) in scanned {
        // Skip sessions that are already live & busy (e.g. if a user manually sent a new prompt
        // during the startup settle window before recovery ran).
        if state.engine.session_live_state(&rec.session_id).1 {
            continue;
        }

        // Verify the session still exists on disk; clean up orphaned checkpoints safely.
        let Some((_, meta)) = state.engine.session_meta_on_disk_or_open(&rec.session_id) else {
            let _ = clear_inflight_turn(&session_dir);
            report.orphaned_cleared += 1;
            continue;
        };

        let matched_bot: Option<&BotSpec> = rec
            .bot_id
            .as_deref()
            .and_then(|bid| bots_by_id.get(bid))
            .or_else(|| bots_by_session.get(&rec.session_id));
        let is_bot = matched_bot.is_some();
        let per_target_auto_resume = match matched_bot {
            Some(bot) => bot.binding.auto_resume.or(meta.auto_resume),
            None => meta.auto_resume,
        };

        // If a Bot already has its pending CrashResume envelope queued in `inbox/new/` (daemon
        // died between enqueue and claim), avoid double-incrementing `resume_attempts`.
        if let Some(bot) = matched_bot
            && let Some(ref pending_eid) = rec.pending_resume_event_id
            && bot_store.has_pending_event_id(&bot.id, pending_eid)
        {
            report.skipped_already_queued += 1;
            bot_supervisor_notify().notify_one();
            continue;
        }

        // Pre-recovery false-positive guard: if the session timeline already recorded a final
        // delivered reply (`BotSay` for Bots, completed `AssistantMessage` for regular sessions)
        // at/after `started_at_unix` with no subsequent unanswered user prompt, silently clear the
        // stale `inflight.json` without alerting or re-running the turn.
        let timeline_items = state
            .engine
            .session_timeline_items_for_recovery(&rec.session_id);
        if is_inflight_turn_already_delivered(&timeline_items, is_bot, rec.started_at_unix) {
            let _ = clear_inflight_turn(&session_dir);
            report.skipped_already_delivered += 1;
            continue;
        }

        match evaluate_inflight_recovery(&rec, is_bot, per_target_auto_resume, policy, now_unix) {
            InflightRecoveryDecision::SkipUserCancelled => {
                let _ = clear_inflight_turn(&session_dir);
                report.skipped_user_cancelled += 1;
            }
            InflightRecoveryDecision::SkipAlreadyExhausted => {
                let _ = clear_inflight_turn(&session_dir);
            }
            InflightRecoveryDecision::SkipDisabled => {
                let _ = clear_inflight_turn(&session_dir);
                report.skipped_disabled += 1;
            }
            InflightRecoveryDecision::CircuitBreakerTripped {
                attempts,
                max_attempts,
            } => {
                rec.recovery_exhausted = true;
                let _ = save_inflight_turn(&session_dir, &rec);
                let _ = clear_inflight_turn(&session_dir);
                report.circuit_broken += 1;

                let alert_title = "Auto-resume halted (crash-loop guard)".to_owned();
                let alert_body = format!(
                    "Turn `{}` was interrupted after {attempts}/{max_attempts} automatic resume attempt(s); auto-resume was stopped to avoid a crash loop.\nOriginal task: {}",
                    rec.turn_id, rec.prompt_summary
                );
                // Unified path for both Bots and regular sessions: write `NoticeSeverity::Error`
                // directly to `timeline.jsonl` (surfaced cleanly in `bot_pure` via the structured
                // error recovery card with 1-click Restart & Retry — never fake English `bot_say`).
                state.engine.append_session_notice(
                    &rec.session_id,
                    NoticeSeverity::Error,
                    alert_body.clone(),
                );
                let notify_title = match matched_bot {
                    Some(bot) => format!("[{}] {alert_title}", bot.name),
                    None => format!("{} — {alert_title}", meta.title),
                };
                push_bot_notification(
                    state,
                    NotifyPayload {
                        title: notify_title,
                        body: alert_body,
                        severity: "warning".to_owned(),
                        level: "interrupt".to_owned(),
                        bot_id: matched_bot.map(|b| b.id.clone()),
                        request_id: None,
                    },
                );
            }
            InflightRecoveryDecision::StaleExpired {
                elapsed_secs,
                stale_after_secs,
            } => {
                rec.recovery_exhausted = true;
                let _ = save_inflight_turn(&session_dir, &rec);
                let _ = clear_inflight_turn(&session_dir);
                report.stale_expired += 1;

                let notice_body = format!(
                    "Previous turn (`{}`) was interrupted {} ago (exceeding {} auto-resume window), so it was not resumed automatically.\nOriginal task: {}",
                    rec.turn_id,
                    format_elapsed_compact(elapsed_secs),
                    format_elapsed_compact(stale_after_secs),
                    rec.prompt_summary,
                );
                // Unified silent cleanup for both Bots and regular sessions: log `Info` into the
                // process timeline only (kept hidden from `bot_pure` and never written to
                // `messages.jsonl`).
                state.engine.append_session_notice(
                    &rec.session_id,
                    NoticeSeverity::Info,
                    notice_body,
                );
            }
            InflightRecoveryDecision::AutoResume {
                next_attempt,
                reason,
                elapsed_secs,
            } => {
                if let Some(bot) = matched_bot {
                    if !bot.enabled {
                        let _ = clear_inflight_turn(&session_dir);
                        report.skipped_disabled += 1;
                        continue;
                    }
                    rec.bot_id = Some(bot.id.clone());
                    let prompt = format_bot_crash_resume_prompt(
                        &rec,
                        next_attempt,
                        policy.max_resume_attempts,
                        reason,
                        elapsed_secs,
                    );
                    let mut env = BotEnvelope::new(
                        bot.id.clone(),
                        BotEventKind::CrashResume,
                        BotEventTrust::System,
                        "system:inflight_resume",
                        prompt,
                    );
                    env.dedup_key = Some(format!("inflight-resume:{}:{}", rec.turn_id, next_attempt));
                    env.payload = Some(serde_json::json!({
                        "turn_id": rec.turn_id,
                        "resume_attempts": next_attempt,
                        "max_resume_attempts": policy.max_resume_attempts,
                        "shutdown_reason": reason.as_str(),
                        "started_at_unix": rec.started_at_unix,
                        "started_at": rec.started_at,
                        "prompt_summary": rec.prompt_summary,
                        "bot_id": bot.id,
                    }));

                    // Persist incremented attempt & pending event ID BEFORE enqueueing so a
                    // secondary crash before claim never double-increments or loops.
                    rec.resume_attempts = next_attempt;
                    rec.shutdown_reason = None;
                    rec.interrupted_at_unix = None;
                    rec.pending_resume_event_id = Some(env.id.clone());
                    if let Err(err) = save_inflight_turn(&session_dir, &rec) {
                        report
                            .errors
                            .push(format!("bot {}: failed saving inflight: {err}", bot.id));
                        continue;
                    }
                    match bot_store.enqueue_event(&env) {
                        Ok(_) => {
                            bot_supervisor_notify().notify_one();
                            report.resumed_bots += 1;
                        }
                        Err(err) => {
                            report
                                .errors
                                .push(format!("bot {}: failed enqueueing resume: {err}", bot.id));
                        }
                    }
                } else {
                    let prompt = format_session_crash_resume_prompt(
                        &rec,
                        next_attempt,
                        policy.max_resume_attempts,
                        reason,
                        elapsed_secs,
                    );
                    let carry = rec.to_resume_carry(next_attempt);
                    rec.resume_attempts = next_attempt;
                    rec.shutdown_reason = None;
                    rec.interrupted_at_unix = None;
                    rec.pending_resume_event_id = None;
                    if let Err(err) = save_inflight_turn(&session_dir, &rec) {
                        report.errors.push(format!(
                            "session {}: failed saving inflight: {err}",
                            rec.session_id
                        ));
                        continue;
                    }
                    let origin = PromptOrigin::Workflow {
                        run_id: "system:inflight_resume".to_owned(),
                        step: format!("{}:{next_attempt}", rec.turn_id),
                    };
                    let submission = PromptSubmission {
                        session_id: rec.session_id.clone(),
                        worker_id: Some(rec.worker_id.clone()),
                        text: prompt,
                        media_ids: Vec::new(),
                        local_media: Vec::new(),
                        delivery: PromptDelivery::Queue,
                        message_id: Some(format!("resume_{}_{}", rec.turn_id, next_attempt)),
                        visual_ui: None,
                    };
                    match state
                        .engine
                        .submit_prompt_with_resume_carry(submission, origin, Some(carry))
                    {
                        Ok(_) => {
                            report.resumed_sessions += 1;
                        }
                        Err(err) => {
                            report.errors.push(format!(
                                "session {}: failed auto-resume submit: {err}",
                                rec.session_id
                            ));
                        }
                    }
                }
            }
        }
    }

    report
}

/// Inspect live drain state and busy sessions (`GET /api/daemon/drain`).
pub(super) async fn api_daemon_drain_status(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<TokenQuery>,
) -> Response {
    let principal = match resolve_principal(&state, &headers, q.token.as_deref()) {
        Ok(p) => p,
        Err(resp) => return resp,
    };
    if let Err(resp) = require_admin(&principal, "daemon drain status") {
        return resp;
    }
    let eng = state.engine.clone();
    match tokio::task::spawn_blocking(move || eng.drain_status()).await {
        Ok(status) => Json(status).into_response(),
        Err(err) => json_err(StatusCode::INTERNAL_SERVER_ERROR, err.to_string()),
    }
}

#[derive(Debug, Default, Deserialize)]
struct DrainSetRequest {
    #[serde(default)]
    draining: Option<bool>,
}

/// Enter or cancel graceful daemon drain mode (`POST /api/daemon/drain`).
///
/// Body is optional: omitting it or sending `{}` enters drain mode (`draining = true`).
/// Sending `{"draining": false}` cancels drain mode and immediately wakes the Bot supervisor.
pub(super) async fn api_daemon_drain_set(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<TokenQuery>,
    body: Bytes,
) -> Response {
    let principal = match resolve_principal(&state, &headers, q.token.as_deref()) {
        Ok(p) => p,
        Err(resp) => return resp,
    };
    if let Err(resp) = require_admin(&principal, "daemon drain control") {
        return resp;
    }
    let draining = if body.is_empty() {
        true
    } else {
        match serde_json::from_slice::<DrainSetRequest>(&body) {
            Ok(req) => req.draining.unwrap_or(true),
            Err(err) => {
                return json_err(
                    StatusCode::BAD_REQUEST,
                    format!("invalid drain request JSON: {err}"),
                );
            }
        }
    };
    let eng = state.engine.clone();
    match tokio::task::spawn_blocking(move || eng.set_draining(draining)).await {
        Ok(status) => {
            if !draining {
                bot_supervisor_notify().notify_one();
            }
            Json(status).into_response()
        }
        Err(err) => json_err(StatusCode::INTERNAL_SERVER_ERROR, err.to_string()),
    }
}

/// Inspect on-disk `inflight.json` checkpoints and active recovery policy (`GET /api/daemon/inflight`).
pub(super) async fn api_daemon_inflight(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<TokenQuery>,
) -> Response {
    let principal = match resolve_principal(&state, &headers, q.token.as_deref()) {
        Ok(p) => p,
        Err(resp) => return resp,
    };
    if let Err(resp) = require_admin(&principal, "daemon inflight inspection") {
        return resp;
    }
    let eng = state.engine.clone();
    match tokio::task::spawn_blocking(move || {
        let policy = eng.inflight_recovery_policy();
        let checkpoints: Vec<InflightTurnRecord> = eng
            .scan_inflight_turns()
            .into_iter()
            .map(|(_, rec)| rec)
            .collect();
        serde_json::json!({
            "ok": true,
            "draining": eng.is_draining(),
            "policy": policy,
            "count": checkpoints.len(),
            "checkpoints": checkpoints,
        })
    })
    .await
    {
        Ok(val) => Json(val).into_response(),
        Err(err) => json_err(StatusCode::INTERNAL_SERVER_ERROR, err.to_string()),
    }
}

#[derive(Debug, Deserialize)]
pub(super) struct SessionAutoResumeRequest {
    /// `true` forces auto-resume on, `false` opts out, `null` inherits global `auto_resume_sessions`.
    #[serde(default)]
    auto_resume: Option<bool>,
}

/// Configure per-session restart auto-resume override (`PUT /api/sessions/{id}/auto-resume`).
pub(super) async fn api_set_session_auto_resume(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Query(q): Query<TokenQuery>,
    Json(req): Json<SessionAutoResumeRequest>,
) -> Response {
    let principal = match resolve_principal(&state, &headers, q.token.as_deref()) {
        Ok(p) => p,
        Err(resp) => return resp,
    };
    let eng_check = state.engine.clone();
    let sid_check = id.clone();
    let meta = tokio::task::spawn_blocking(move || {
        eng_check
            .session_meta_on_disk_or_open(&sid_check)
            .map(|(_, m)| m)
    })
    .await
    .ok()
    .flatten();
    let Some(meta) = meta else {
        return json_err(StatusCode::NOT_FOUND, format!("session `{id}` not found"));
    };
    if !can_view_session(&principal, meta.source.as_deref(), &BotStore::open_default()) {
        return json_err(StatusCode::NOT_FOUND, format!("session `{id}` not found"));
    }
    let eng = state.engine.clone();
    let sid = id.clone();
    match tokio::task::spawn_blocking(move || eng.set_session_auto_resume(&sid, req.auto_resume))
        .await
    {
        Ok(Ok(val)) => Json(serde_json::json!({
            "ok": true,
            "session_id": id,
            "auto_resume": val,
        }))
        .into_response(),
        Ok(Err(err)) => json_err(StatusCode::NOT_FOUND, err),
        Err(err) => json_err(StatusCode::INTERNAL_SERVER_ERROR, err.to_string()),
    }
}
