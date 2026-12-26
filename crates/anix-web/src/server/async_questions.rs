//! HTTP endpoints for durable session-level asynchronous user questions (`request_user_input_async`).
//!
//! - `GET  /api/sessions/{id}/questions`                 — list pending & recent questions for a session
//! - `POST /api/sessions/{id}/questions`                 — create a non-blocking persistent `ask_user` card
//! - `POST /api/sessions/{id}/questions/{qid}/respond`   — submit user reply/cancel and wake/steer session

use std::sync::{Mutex, OnceLock};

use anix_hive::notifications::NotifyPayload;
use axum::Json;
use axum::extract::{Path as AxumPath, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use serde::Deserialize;
use workbench_core::async_questions::{AsyncQuestionStatus, AsyncQuestionStore};
use workbench_core::bots::BotStore;
use workbench_host::engine::PromptSubmission;
use workbench_proto::{PromptDelivery, PromptOrigin};

use super::authz::{
    authoritative_resolved_by, can_approve_session, can_view_session, resolve_principal,
};
use super::bots::push_bot_notification;
use super::{AppState, TokenQuery, check_auth, json_err};

static QUESTION_CAS_LOCK: OnceLock<Mutex<()>> = OnceLock::new();

fn question_cas_lock() -> &'static Mutex<()> {
    QUESTION_CAS_LOCK.get_or_init(|| Mutex::new(()))
}

#[derive(Debug, Deserialize)]
pub(super) struct CreateAsyncQuestionBody {
    title: String,
    #[serde(default)]
    prompt: String,
    #[serde(default)]
    choices: Vec<String>,
    #[serde(default)]
    timeout_secs: Option<u64>,
    #[serde(default)]
    timeout_s: Option<u64>,
}

#[derive(Debug, Deserialize)]
pub(super) struct RespondAsyncQuestionBody {
    #[serde(default = "default_decision")]
    decision: String,
    #[serde(default)]
    answer: Option<String>,
    #[serde(default)]
    resolved_by: Option<String>,
}

fn default_decision() -> String {
    "answer".to_owned()
}

fn find_owning_bot_id(session_id: &str) -> Option<String> {
    let store = BotStore::open_default();
    store
        .list()
        .into_iter()
        .find(|b| b.session_id.as_deref() == Some(session_id))
        .map(|b| b.id)
}

fn resolve_session_source(state: &AppState, session_id: &str) -> Option<String> {
    if let Some(bot_id) = find_owning_bot_id(session_id) {
        return Some(format!("bot:{bot_id}"));
    }
    state
        .engine
        .list_sessions_filtered(true)
        .into_iter()
        .find(|s| s.id == session_id)
        .and_then(|s| s.source)
}

pub(super) async fn api_list_session_questions(
    State(state): State<AppState>,
    headers: HeaderMap,
    AxumPath(session_id): AxumPath<String>,
    Query(q): Query<TokenQuery>,
) -> Response {
    let principal = match resolve_principal(&state, &headers, q.token.as_deref()) {
        Ok(p) => p,
        Err(resp) => return resp,
    };
    let bot_store = BotStore::open_default();
    let source = resolve_session_source(&state, &session_id);
    if !can_view_session(&principal, source.as_deref(), &bot_store) {
        return json_err(StatusCode::NOT_FOUND, format!("session `{session_id}` not found"));
    }
    let can_approve = can_approve_session(&principal, source.as_deref(), &bot_store);
    let store = AsyncQuestionStore::open_default();
    match store.list(&session_id) {
        Ok(questions) => {
            let items: Vec<serde_json::Value> = questions
                .into_iter()
                .map(|q| {
                    let mut val = serde_json::to_value(q).unwrap_or(serde_json::Value::Null);
                    if let Some(obj) = val.as_object_mut() {
                        obj.insert("can_approve".to_owned(), serde_json::json!(can_approve));
                    }
                    val
                })
                .collect();
            Json(serde_json::json!({
                "can_approve": can_approve,
                "questions": items,
            }))
            .into_response()
        }
        Err(err) => json_err(StatusCode::BAD_REQUEST, err),
    }
}

pub(super) async fn api_create_session_question(
    State(state): State<AppState>,
    headers: HeaderMap,
    AxumPath(session_id): AxumPath<String>,
    Query(q): Query<TokenQuery>,
    Json(body): Json<CreateAsyncQuestionBody>,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers, q.token.as_deref()) {
        return resp;
    }
    if state.engine.ensure_session_loaded(&session_id).is_err() {
        return json_err(
            StatusCode::NOT_FOUND,
            format!("session `{session_id}` not found"),
        );
    }
    let bot_id = find_owning_bot_id(&session_id);
    let timeout = body.timeout_secs.or(body.timeout_s);
    let rec = {
        let _guard = question_cas_lock().lock().ok();
        let store = AsyncQuestionStore::open_default();
        store.create(
            &session_id,
            bot_id.clone(),
            body.title,
            body.prompt,
            body.choices,
            timeout,
        )
    };
    let rec = match rec {
        Ok(r) => r,
        Err(err) => return json_err(StatusCode::BAD_REQUEST, err),
    };

    // Also notify the passive Outbox when a bot/background session asks the user.
    if let Some(ref bid) = bot_id {
        let mut notif_body = if rec.prompt.is_empty() {
            rec.title.clone()
        } else {
            rec.prompt.clone()
        };
        if !rec.choices.is_empty() {
            notif_body.push_str(&format!("\nChoices: {}", rec.choices.join(" | ")));
        }
        let _ = push_bot_notification(
            &state,
            NotifyPayload {
                title: rec.title.clone(),
                body: notif_body,
                severity: "info".to_owned(),
                level: "ambient".to_owned(),
                bot_id: Some(bid.clone()),
                request_id: Some(rec.id.clone()),
            },
        );
    }

    (
        StatusCode::CREATED,
        Json(serde_json::json!({
            "ok": true,
            "accepted": true,
            "request_id": rec.id,
            "session_id": rec.session_id,
            "status": rec.status.as_str(),
            "delivery": "async",
            "question": rec,
            "note": "Persistent ask_user card displayed in chat without blocking your turn. Continue independent work or finish normally; the user's answer will arrive asynchronously."
        })),
    )
        .into_response()
}

pub(super) async fn api_respond_session_question(
    State(state): State<AppState>,
    headers: HeaderMap,
    AxumPath((session_id, qid)): AxumPath<(String, String)>,
    Query(q): Query<TokenQuery>,
    Json(body): Json<RespondAsyncQuestionBody>,
) -> Response {
    let principal = match resolve_principal(&state, &headers, q.token.as_deref()) {
        Ok(p) => p,
        Err(resp) => return resp,
    };
    let bot_store = BotStore::open_default();
    let source = resolve_session_source(&state, &session_id);
    if !can_approve_session(&principal, source.as_deref(), &bot_store) {
        return json_err(
            StatusCode::FORBIDDEN,
            format!(
                "principal `{}` is not authorized to respond to questions on session `{session_id}`",
                principal.canonical_id()
            ),
        );
    }
    let cancel = matches!(
        body.decision.trim().to_ascii_lowercase().as_str(),
        "cancel" | "dismiss"
    );
    let resolved_by = authoritative_resolved_by(&principal, body.resolved_by.as_deref());

    let resolved = {
        let _guard = question_cas_lock().lock().ok();
        let store = AsyncQuestionStore::open_default();
        store.resolve(&session_id, &qid, cancel, body.answer, &resolved_by)
    };
    let rec = match resolved {
        Ok(r) => r,
        Err(err) => {
            let status = if err.starts_with("NOT_FOUND:") {
                StatusCode::NOT_FOUND
            } else if err.starts_with("CONFLICT:") {
                StatusCode::CONFLICT
            } else {
                StatusCode::BAD_REQUEST
            };
            return json_err(status, err);
        }
    };

    // Auto-ack matching Outbox notification if one was posted.
    if let Some(ref hs) = state.hive {
        let _ = hs.mesh_shared.notifications().ack_by_request_id(&rec.id);
    }

    // Deliver the user's answer asynchronously back into the session (steer if busy, wake if idle).
    let mut delivered = false;
    if rec.status == AsyncQuestionStatus::Answered
        && let Some(ref ans) = rec.answer
    {
        let reply_text = format!(
            "[Async Answer · {}]\n{}",
            rec.title, ans
        );
        let eng = state.engine.clone();
        let sid = session_id.clone();
        let msg_id = format!("ans-{}", rec.id);
        let res = tokio::task::spawn_blocking(move || {
            eng.ensure_session_loaded(&sid)?;
            eng.submit_prompt(
                PromptSubmission {
                    session_id: sid,
                    worker_id: None,
                    text: reply_text,
                    media_ids: Vec::new(),
                    local_media: Vec::new(),
                    delivery: PromptDelivery::Steer,
                    message_id: Some(msg_id),
                    visual_ui: None,
                },
                PromptOrigin::Human,
            )
        })
        .await;
        if let Ok(Ok(_)) = res {
            delivered = true;
        }
    }

    Json(serde_json::json!({
        "ok": true,
        "delivered": delivered,
        "question": rec,
    }))
    .into_response()
}
