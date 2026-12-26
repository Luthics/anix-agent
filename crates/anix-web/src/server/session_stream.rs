//! Queue-aware turn tracking and native SSE streaming for `POST /api/sessions/{id}/send`.
//!
//! External integrations (IM bots, webhooks, plugins, CLI automation) can pass `stream: true`
//! (or `Accept: text/event-stream`) to receive real-time `accepted` / `started` / `delta` / `tool`
//! / `approval_required` / `done` SSE events for the exact submitted turn without polling or
//! correlating raw WebSocket frames.

use std::collections::HashSet;
use std::convert::Infallible;
use std::time::{Duration, Instant};

use axum::http::{HeaderMap, HeaderValue, header};
use axum::response::sse::{Event as SseEvent, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use futures_util::stream;
use tokio::sync::{broadcast, mpsc};
use workbench_host::{SessionDeliveryProbe, WorkbenchEngine};
use workbench_proto::{DeltaField, ServerEvent, TimelineItemKind, TimelinePatch};

use super::session_delegate::WaiterGuard;
use super::sessions::{
    SendDeliveryReport, build_send_delivery_report, strip_stale_summary_if_not_fresh,
};
use super::{AppState, record_delivered_completion_wakeup};

const CANCELLED_DEQUEUE_GRACE: Duration = Duration::from_millis(1_500);
const DEFAULT_SSE_WAIT_SECS: u64 = 300;
const MAX_SSE_WAIT_SECS: u64 = 1_800;

/// Returns `true` when the caller requested SSE streaming via JSON `stream: true` or HTTP
/// `Accept: text/event-stream`.
pub(super) fn wants_sse_stream(req_stream: Option<bool>, headers: &HeaderMap) -> bool {
    if let Some(explicit) = req_stream {
        return explicit;
    }
    headers
        .get(header::ACCEPT)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|accept| {
            accept.split(',').any(|part| {
                part.trim()
                    .to_ascii_lowercase()
                    .starts_with("text/event-stream")
            })
        })
}

pub(super) fn resolve_sse_timeout(wait_s: Option<u64>) -> Duration {
    let secs = wait_s
        .filter(|&s| s > 0)
        .unwrap_or(DEFAULT_SSE_WAIT_SECS)
        .clamp(1, MAX_SSE_WAIT_SECS);
    Duration::from_secs(secs)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum TurnStepOutcome {
    /// Our message is still sitting behind earlier turn(s) in `queued_prompts`.
    WaitingInQueue,
    /// Our turn is active (or just transitioned out of the queue).
    Running { just_dequeued: bool },
    /// Session is blocked awaiting human/orchestrator approval during our turn.
    PendingApproval,
    /// Our turn completed (or was cancelled after leaving the queue).
    Completed,
}

/// Deterministic state machine tracking one submitted prompt (immediate or queued) through to its
/// own terminal completion without ever being fooled by an earlier queued turn finishing first.
#[derive(Debug, Clone)]
pub(super) struct TrackedTurnState {
    tracked_message_id: Option<String>,
    pending_in_queue: bool,
    initially_queued: bool,
    require_busy_or_turn_advance: bool,
    initial_turns: u64,
    baseline_completion_seq: u64,
    saw_busy: bool,
    dequeued_at: Option<Instant>,
}

impl TrackedTurnState {
    pub(super) fn new(
        tracked_message_id: Option<String>,
        initially_queued: bool,
        require_busy_or_turn_advance: bool,
        initial_turns: u64,
        initial_completion_seq: u64,
    ) -> Self {
        Self {
            tracked_message_id,
            pending_in_queue: initially_queued,
            initially_queued,
            require_busy_or_turn_advance,
            initial_turns,
            baseline_completion_seq: initial_completion_seq,
            saw_busy: false,
            dequeued_at: None,
        }
    }

    pub(super) fn baseline_completion_seq(&self) -> u64 {
        self.baseline_completion_seq
    }

    pub(super) fn is_active_turn(&self) -> bool {
        !self.pending_in_queue
    }

    pub(super) fn step(&mut self, probe: &SessionDeliveryProbe, now: Instant) -> TurnStepOutcome {
        if self.pending_in_queue {
            let still_queued = match self.tracked_message_id.as_deref() {
                Some(mid) => probe.queued_message_ids.iter().any(|q| q == mid),
                None => probe.queued_count > 0,
            };
            if still_queued {
                // Any earlier turn finishing while our prompt is still queued advances the
                // baseline so we never treat an earlier turn's completion as ours.
                self.baseline_completion_seq =
                    self.baseline_completion_seq.max(probe.completion_seq);
                return TurnStepOutcome::WaitingInQueue;
            }
            self.pending_in_queue = false;
            self.dequeued_at = Some(now);
            if probe.has_pending_approval {
                return TurnStepOutcome::PendingApproval;
            }
            if probe.is_busy {
                self.saw_busy = true;
                return TurnStepOutcome::Running {
                    just_dequeued: true,
                };
            }
            if probe.completion_seq > self.baseline_completion_seq {
                return TurnStepOutcome::Completed;
            }
            return TurnStepOutcome::Running {
                just_dequeued: true,
            };
        }

        if probe.has_pending_approval {
            return TurnStepOutcome::PendingApproval;
        }
        if probe.is_busy {
            self.saw_busy = true;
            return TurnStepOutcome::Running {
                just_dequeued: false,
            };
        }

        // Fast-path completion: our turn advanced `completion_seq` after our baseline.
        if probe.completion_seq > self.baseline_completion_seq {
            return TurnStepOutcome::Completed;
        }

        if self.initially_queued {
            // If our queued prompt was cancelled before running, `completion_seq` never advances;
            // allow a short grace window for the worker to start our turn after dequeue.
            if self.saw_busy {
                return TurnStepOutcome::Completed;
            }
            if probe.queued_count == 0
                && self
                    .dequeued_at
                    .is_some_and(|t| now.duration_since(t) >= CANCELLED_DEQUEUE_GRACE)
            {
                return TurnStepOutcome::Completed;
            }
            return TurnStepOutcome::Running {
                just_dequeued: false,
            };
        }

        if !self.require_busy_or_turn_advance || self.saw_busy || probe.turns > self.initial_turns {
            TurnStepOutcome::Completed
        } else {
            TurnStepOutcome::Running {
                just_dequeued: false,
            }
        }
    }
}

pub(super) struct TrackedTurnWaitResult {
    pub(super) snap: serde_json::Value,
    pub(super) baseline_completion_seq: u64,
}

/// Queue-aware synchronous waiter for `POST /api/sessions/{id}/send` with `wait_s > 0`.
#[allow(clippy::too_many_arguments)]
pub(super) async fn wait_for_tracked_turn_end(
    engine: &WorkbenchEngine,
    session_id: &str,
    worker_id: &str,
    rx: &mut broadcast::Receiver<(u64, ServerEvent)>,
    tracked_message_id: Option<String>,
    initially_queued: bool,
    require_busy_or_turn_advance: bool,
    initial_turns: u64,
    initial_completion_seq: u64,
    timeout: Duration,
) -> Result<TrackedTurnWaitResult, String> {
    let deadline = Instant::now() + timeout;
    let mut tracker = TrackedTurnState::new(
        tracked_message_id,
        initially_queued,
        require_busy_or_turn_advance,
        initial_turns,
        initial_completion_seq,
    );

    loop {
        let eng = engine.clone();
        let sid = session_id.to_owned();
        let wid = worker_id.to_owned();
        let probe =
            tokio::task::spawn_blocking(move || eng.session_delivery_state(&sid, Some(&wid)))
                .await
                .map_err(|e| e.to_string())?
                .ok_or_else(|| format!("session `{session_id}` not found"))?;

        let now = Instant::now();
        match tracker.step(&probe, now) {
            TurnStepOutcome::PendingApproval | TurnStepOutcome::Completed => {
                let eng2 = engine.clone();
                let sid2 = session_id.to_owned();
                let snap =
                    tokio::task::spawn_blocking(move || eng2.session_delegation_status(&sid2))
                        .await
                        .map_err(|e| e.to_string())??;
                return Ok(TrackedTurnWaitResult {
                    snap,
                    baseline_completion_seq: tracker.baseline_completion_seq(),
                });
            }
            TurnStepOutcome::WaitingInQueue | TurnStepOutcome::Running { .. } => {}
        }

        if now >= deadline {
            let eng2 = engine.clone();
            let sid2 = session_id.to_owned();
            let snap = tokio::task::spawn_blocking(move || eng2.session_delegation_status(&sid2))
                .await
                .map_err(|e| e.to_string())??;
            return Ok(TrackedTurnWaitResult {
                snap,
                baseline_completion_seq: tracker.baseline_completion_seq(),
            });
        }

        let step = (deadline - now).min(Duration::from_millis(300));
        let _ = tokio::time::timeout(step, rx.recv()).await;
    }
}

pub(super) struct SendSseParams {
    pub(super) state: AppState,
    pub(super) session_id: String,
    pub(super) worker_id: String,
    pub(super) tracked_message_id: String,
    pub(super) issued_message_id: Option<String>,
    pub(super) initially_queued: bool,
    pub(super) target_was_busy: bool,
    pub(super) requested_delivery: workbench_proto::PromptDelivery,
    pub(super) effective_intent: Option<workbench_proto::AgentMessageIntent>,
    pub(super) next_hop: u8,
    pub(super) pre: SessionDeliveryProbe,
    pub(super) active_dedup_rec: Option<workbench_core::session::MessageDedupRecord>,
    pub(super) caller_is_parent: bool,
    pub(super) timeout: Duration,
    pub(super) event_rx: broadcast::Receiver<(u64, ServerEvent)>,
    pub(super) idempotent_attached: bool,
}

fn sse_json_event(event: &str, data: &serde_json::Value) -> SseEvent {
    let payload = serde_json::to_string(data).unwrap_or_else(|_| "{}".to_owned());
    SseEvent::default().event(event).data(payload)
}

fn wrap_sse_response(rx: mpsc::Receiver<Result<SseEvent, Infallible>>) -> Response {
    let body_stream = stream::unfold(
        rx,
        |mut r| async move { r.recv().await.map(|item| (item, r)) },
    );
    let mut resp = Sse::new(body_stream)
        .keep_alive(
            KeepAlive::new()
                .interval(Duration::from_secs(15))
                .text("keepalive"),
        )
        .into_response();
    resp.headers_mut()
        .insert("x-accel-buffering", HeaderValue::from_static("no"));
    resp.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    resp
}

/// Emit a single terminal SSE event (e.g. instant `idempotent_replay`) and close cleanly.
pub(super) fn build_single_sse_event_response(
    event_name: &'static str,
    payload: serde_json::Value,
) -> Response {
    let (tx, rx) = mpsc::channel(2);
    let _ = tx.try_send(Ok(sse_json_event(event_name, &payload)));
    wrap_sse_response(rx)
}

fn finalize_turn_snapshot(
    snap: &mut serde_json::Value,
    params: &SendSseParams,
    baseline_completion_seq: u64,
    timed_out: bool,
) -> SendDeliveryReport {
    let mut effective_pre = params.pre.clone();
    effective_pre.completion_seq = effective_pre.completion_seq.max(baseline_completion_seq);
    strip_stale_summary_if_not_fresh(snap, &effective_pre);

    let remaining_queued = snap
        .get("queued_count")
        .and_then(serde_json::Value::as_u64)
        .unwrap_or(0) as usize;
    let supports_native_steer = snap
        .get("supports_native_steer")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(params.pre.supports_native_steer);
    let report = build_send_delivery_report(
        params.requested_delivery,
        params.target_was_busy,
        supports_native_steer,
        true,
        remaining_queued,
    );
    let leaf_after = snap.get("leaf_id").and_then(serde_json::Value::as_u64);
    let exit = snap
        .get("last_exit_code")
        .and_then(serde_json::Value::as_i64)
        .unwrap_or_else(|| {
            if snap.get("status").and_then(serde_json::Value::as_str) == Some("error") {
                1
            } else {
                0
            }
        });
    let final_text = snap
        .get("summary")
        .cloned()
        .unwrap_or(serde_json::Value::Null);
    if let Some(obj) = snap.as_object_mut() {
        obj.insert("ok".to_owned(), serde_json::json!(true));
        obj.insert("mode".to_owned(), serde_json::json!("prompt"));
        obj.insert("hop".to_owned(), serde_json::json!(params.next_hop));
        obj.insert("exit".to_owned(), serde_json::json!(exit));
        obj.insert("final_text".to_owned(), final_text);
        obj.insert(
            "leaf_id_before".to_owned(),
            serde_json::json!(params.pre.leaf_id),
        );
        obj.insert("leaf_id_after".to_owned(), serde_json::json!(leaf_after));
        if timed_out {
            obj.insert("timed_out".to_owned(), serde_json::json!(true));
        }
        if let Some(ref mid) = params.issued_message_id {
            obj.insert("message_id".to_owned(), serde_json::json!(mid));
        }
        if params.idempotent_attached {
            obj.insert("idempotent_attached".to_owned(), serde_json::json!(true));
            obj.insert("idempotent_replay".to_owned(), serde_json::json!(false));
        } else if params.active_dedup_rec.is_some() {
            obj.insert("idempotent_replay".to_owned(), serde_json::json!(false));
        }
        if let Some(it) = params.effective_intent {
            obj.insert("intent".to_owned(), serde_json::json!(it.as_str()));
        }
        report.apply_to_json(obj);
    }
    report
}

/// Stream live turn execution for `POST /api/sessions/{id}/send` over Server-Sent Events.
pub(super) fn build_send_sse_response(params: SendSseParams) -> Response {
    let (tx, rx) = mpsc::channel::<Result<SseEvent, Infallible>>(64);

    tokio::spawn(async move {
        let mut params = params;
        let _waiter = params
            .caller_is_parent
            .then(|| WaiterGuard::enter(&params.state.active_waiters, &params.session_id));

        let initial_probe = {
            let eng = params.state.engine.clone();
            let sid = params.session_id.clone();
            let wid = params.worker_id.clone();
            tokio::task::spawn_blocking(move || eng.session_delivery_state(&sid, Some(&wid)))
                .await
                .ok()
                .flatten()
        };
        let post_queued = initial_probe
            .as_ref()
            .map(|p| p.queued_count)
            .unwrap_or(usize::from(params.initially_queued));
        let post_steer = initial_probe
            .as_ref()
            .map(|p| p.supports_native_steer)
            .unwrap_or(params.pre.supports_native_steer);
        let accepted_report = build_send_delivery_report(
            params.requested_delivery,
            params.target_was_busy,
            post_steer,
            false,
            post_queued,
        );
        let mut accepted_obj = serde_json::Map::new();
        accepted_obj.insert("ok".to_owned(), serde_json::json!(true));
        accepted_obj.insert(
            "session_id".to_owned(),
            serde_json::json!(params.session_id),
        );
        accepted_obj.insert("worker_id".to_owned(), serde_json::json!(params.worker_id));
        accepted_obj.insert(
            "message_id".to_owned(),
            serde_json::json!(
                params
                    .issued_message_id
                    .as_deref()
                    .unwrap_or(&params.tracked_message_id)
            ),
        );
        accepted_obj.insert(
            "leaf_id_before".to_owned(),
            serde_json::json!(params.pre.leaf_id),
        );
        accepted_report.apply_to_json(&mut accepted_obj);
        if tx
            .send(Ok(sse_json_event(
                "accepted",
                &serde_json::Value::Object(accepted_obj),
            )))
            .await
            .is_err()
        {
            return;
        }

        let deadline = Instant::now() + params.timeout;
        let mut tracker = TrackedTurnState::new(
            Some(params.tracked_message_id.clone()),
            params.initially_queued,
            !params.idempotent_attached,
            params.pre.turns,
            params.pre.completion_seq,
        );
        let mut seen_tool_starts: HashSet<String> = HashSet::new();

        loop {
            let eng = params.state.engine.clone();
            let sid = params.session_id.clone();
            let wid = params.worker_id.clone();
            let probe = match tokio::task::spawn_blocking(move || {
                eng.session_delivery_state(&sid, Some(&wid))
            })
            .await
            {
                Ok(Some(p)) => p,
                Ok(None) => {
                    let _ = tx
                        .send(Ok(sse_json_event(
                            "error",
                            &serde_json::json!({
                                "ok": false,
                                "session_id": params.session_id,
                                "error": format!("session `{}` not found", params.session_id),
                            }),
                        )))
                        .await;
                    return;
                }
                Err(err) => {
                    let _ = tx
                        .send(Ok(sse_json_event(
                            "error",
                            &serde_json::json!({
                                "ok": false,
                                "session_id": params.session_id,
                                "error": err.to_string(),
                            }),
                        )))
                        .await;
                    return;
                }
            };

            let now = Instant::now();
            match tracker.step(&probe, now) {
                TurnStepOutcome::Running { just_dequeued } if just_dequeued => {
                    if tx
                        .send(Ok(sse_json_event(
                            "started",
                            &serde_json::json!({
                                "session_id": params.session_id,
                                "worker_id": params.worker_id,
                                "message_id": params.issued_message_id.as_deref().unwrap_or(&params.tracked_message_id),
                            }),
                        )))
                        .await
                        .is_err()
                    {
                        return;
                    }
                }
                TurnStepOutcome::PendingApproval | TurnStepOutcome::Completed => {
                    let eng2 = params.state.engine.clone();
                    let sid2 = params.session_id.clone();
                    match tokio::task::spawn_blocking(move || eng2.session_delegation_status(&sid2))
                        .await
                    {
                        Ok(Ok(mut snap)) => {
                            if params.caller_is_parent {
                                record_delivered_completion_wakeup(
                                    &params.state.delivered_wakeup_keys,
                                    &params.session_id,
                                    &snap,
                                );
                            }
                            if snap
                                .get("has_pending_approval")
                                .and_then(serde_json::Value::as_bool)
                                == Some(true)
                            {
                                let _ = tx
                                    .send(Ok(sse_json_event(
                                        "approval_required",
                                        &serde_json::json!({
                                            "session_id": params.session_id,
                                            "pending_approvals": snap.get("pending_approvals").cloned().unwrap_or_else(|| serde_json::json!([])),
                                        }),
                                    )))
                                    .await;
                            }
                            finalize_turn_snapshot(
                                &mut snap,
                                &params,
                                tracker.baseline_completion_seq(),
                                false,
                            );
                            if let Some(ref rec) = params.active_dedup_rec {
                                let eng_fin = params.state.engine.clone();
                                let sid_fin = params.session_id.clone();
                                let mid_fin = rec.message_id.clone();
                                let snap_fin = snap.clone();
                                let _ = tokio::task::spawn_blocking(move || {
                                    eng_fin.finish_idempotent_message(&sid_fin, &mid_fin, &snap_fin)
                                })
                                .await;
                            }
                            let _ = tx.send(Ok(sse_json_event("done", &snap))).await;
                        }
                        Ok(Err(err)) => {
                            let _ = tx
                                .send(Ok(sse_json_event(
                                    "error",
                                    &serde_json::json!({ "ok": false, "error": err }),
                                )))
                                .await;
                        }
                        Err(err) => {
                            let _ = tx
                                .send(Ok(sse_json_event(
                                    "error",
                                    &serde_json::json!({ "ok": false, "error": err.to_string() }),
                                )))
                                .await;
                        }
                    }
                    return;
                }
                TurnStepOutcome::WaitingInQueue | TurnStepOutcome::Running { .. } => {}
            }

            if now >= deadline {
                let eng2 = params.state.engine.clone();
                let sid2 = params.session_id.clone();
                let mut snap =
                    tokio::task::spawn_blocking(move || eng2.session_delegation_status(&sid2))
                        .await
                        .ok()
                        .and_then(Result::ok)
                        .unwrap_or_else(|| {
                            serde_json::json!({
                                "session_id": params.session_id,
                                "status": "running",
                            })
                        });
                finalize_turn_snapshot(&mut snap, &params, tracker.baseline_completion_seq(), true);
                let _ = tx.send(Ok(sse_json_event("timeout", &snap))).await;
                return;
            }

            // Wait for the next engine event (up to 250ms) and forward timeline deltas/tools once
            // our turn is active.
            let step = (deadline - now).min(Duration::from_millis(250));
            match tokio::time::timeout(step, params.event_rx.recv()).await {
                Ok(Ok((_, ev))) => {
                    if !tracker.is_active_turn() {
                        continue;
                    }
                    match ev {
                        ServerEvent::TimelinePatches {
                            session_id,
                            patches,
                        } if session_id == params.session_id => {
                            for patch in patches {
                                if !forward_timeline_patch(
                                    &tx,
                                    &params.session_id,
                                    &params.worker_id,
                                    &mut seen_tool_starts,
                                    patch,
                                )
                                .await
                                {
                                    return;
                                }
                            }
                        }
                        ServerEvent::ApprovalRequested {
                            session_id,
                            approval,
                            ..
                        } if session_id == params.session_id => {
                            let ev = sse_json_event(
                                "approval_required",
                                &serde_json::json!({
                                    "session_id": params.session_id,
                                    "approval": approval,
                                }),
                            );
                            if tx.send(Ok(ev)).await.is_err() {
                                return;
                            }
                        }
                        _ => {}
                    }
                }
                Ok(Err(broadcast::error::RecvError::Lagged(_))) => {}
                Ok(Err(broadcast::error::RecvError::Closed)) => return,
                Err(_) => {}
            }
        }
    });

    wrap_sse_response(rx)
}

async fn forward_timeline_patch(
    tx: &mpsc::Sender<Result<SseEvent, Infallible>>,
    session_id: &str,
    target_worker_id: &str,
    seen_tool_starts: &mut HashSet<String>,
    patch: TimelinePatch,
) -> bool {
    match patch {
        TimelinePatch::AppendDelta {
            id, field, delta, ..
        } => {
            if delta.is_empty() {
                return true;
            }
            let field_str = match field {
                DeltaField::AssistantText => "assistant_text",
                DeltaField::Reasoning => "reasoning",
            };
            tx.send(Ok(sse_json_event(
                "delta",
                &serde_json::json!({
                    "session_id": session_id,
                    "item_id": id,
                    "field": field_str,
                    "delta": delta,
                }),
            )))
            .await
            .is_ok()
        }
        TimelinePatch::Append { item } => match item.kind {
            TimelineItemKind::AssistantMessage {
                worker_id, text, ..
            } if worker_id == target_worker_id && !text.is_empty() => tx
                .send(Ok(sse_json_event(
                    "delta",
                    &serde_json::json!({
                        "session_id": session_id,
                        "item_id": item.id,
                        "worker_id": worker_id,
                        "field": "assistant_text",
                        "delta": text,
                    }),
                )))
                .await
                .is_ok(),
            TimelineItemKind::Reasoning {
                worker_id, text, ..
            } if worker_id == target_worker_id && !text.is_empty() => tx
                .send(Ok(sse_json_event(
                    "delta",
                    &serde_json::json!({
                        "session_id": session_id,
                        "item_id": item.id,
                        "worker_id": worker_id,
                        "field": "reasoning",
                        "delta": text,
                    }),
                )))
                .await
                .is_ok(),
            TimelineItemKind::ToolCall {
                worker_id,
                name,
                cmd,
                running,
                exit_code,
                duration_ms,
                ..
            } if worker_id == target_worker_id => {
                seen_tool_starts.insert(item.id.clone());
                tx.send(Ok(sse_json_event(
                    "tool",
                    &serde_json::json!({
                        "session_id": session_id,
                        "item_id": item.id,
                        "worker_id": worker_id,
                        "name": name,
                        "cmd": cmd,
                        "status": if running { "running" } else { "done" },
                        "exit_code": exit_code,
                        "duration_ms": duration_ms,
                    }),
                )))
                .await
                .is_ok()
            }
            _ => true,
        },
        TimelinePatch::FinishTool {
            id,
            exit_code,
            duration_ms,
            ..
        } => {
            if !seen_tool_starts.contains(&id) {
                return true;
            }
            tx.send(Ok(sse_json_event(
                "tool",
                &serde_json::json!({
                    "session_id": session_id,
                    "item_id": id,
                    "status": "done",
                    "exit_code": exit_code,
                    "duration_ms": duration_ms,
                }),
            )))
            .await
            .is_ok()
        }
        _ => true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn probe(
        is_busy: bool,
        queued_ids: &[&str],
        completion_seq: u64,
        turns: u64,
    ) -> SessionDeliveryProbe {
        SessionDeliveryProbe {
            is_busy,
            queued_count: queued_ids.len(),
            queued_message_ids: queued_ids.iter().map(|s| (*s).to_owned()).collect(),
            completion_seq,
            turns,
            ..Default::default()
        }
    }

    #[test]
    fn queued_turn_ignores_earlier_turn_completion_and_waits_for_its_own() {
        let now = Instant::now();
        let mut st = TrackedTurnState::new(Some("msg-2".into()), true, true, 1, 1);

        // Turn 1 is still running while msg-2 sits in queue.
        assert_eq!(
            st.step(&probe(true, &["msg-2"], 1, 1), now),
            TurnStepOutcome::WaitingInQueue
        );

        // Turn 1 finishes (completion_seq 1 -> 2), brief idle moment before msg-2 drains!
        // Must NOT falsely report Completed with Turn 1's reply.
        assert_eq!(
            st.step(&probe(false, &["msg-2"], 2, 2), now),
            TurnStepOutcome::WaitingInQueue
        );
        assert_eq!(st.baseline_completion_seq(), 2);

        // msg-2 is dequeued and begins running.
        assert_eq!(
            st.step(&probe(true, &[], 2, 2), now),
            TurnStepOutcome::Running {
                just_dequeued: true
            }
        );

        // Turn 2 finishes (completion_seq 2 -> 3).
        assert_eq!(
            st.step(&probe(false, &[], 3, 3), now),
            TurnStepOutcome::Completed
        );
    }

    #[test]
    fn cancelled_queued_turn_finishes_after_grace_without_hanging() {
        let t0 = Instant::now();
        let mut st = TrackedTurnState::new(Some("msg-cancel".into()), true, true, 1, 1);

        // Removed from queue while idle (cancelled via CancelQueued).
        assert_eq!(
            st.step(&probe(false, &[], 1, 1), t0),
            TurnStepOutcome::Running {
                just_dequeued: true
            }
        );
        // Before grace window expires: still waiting.
        assert_eq!(
            st.step(&probe(false, &[], 1, 1), t0 + Duration::from_millis(500)),
            TurnStepOutcome::Running {
                just_dequeued: false
            }
        );
        // After grace window expires with empty queue: resolves cleanly.
        assert_eq!(
            st.step(&probe(false, &[], 1, 1), t0 + Duration::from_millis(1600)),
            TurnStepOutcome::Completed
        );
    }

    #[test]
    fn sse_header_and_flag_negotiation() {
        let mut h = HeaderMap::new();
        assert!(!wants_sse_stream(None, &h));
        assert!(wants_sse_stream(Some(true), &h));
        h.insert(
            header::ACCEPT,
            HeaderValue::from_static("text/event-stream, application/json"),
        );
        assert!(wants_sse_stream(None, &h));
        assert!(!wants_sse_stream(Some(false), &h));
    }
}
