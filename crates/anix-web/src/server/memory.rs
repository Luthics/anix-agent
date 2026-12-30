//! Pure-Rust lossless memory recall HTTP endpoints (`POST /api/memory/{grep,describe,expand}`).
//!
//! Serves both the built-in `anix` MCP tools (`memory_grep` / `memory_describe` / `memory_expand`)
//! and local CLI (`anix-agent bot recall`), enforcing strict session & Bot fog-of-war authorization.

use axum::Json;
use axum::extract::{Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use serde::Deserialize;
use workbench_core::bot_memory::{
    MemoryTarget, memory_describe, memory_expand, memory_grep,
};
use workbench_core::bots::{BotStore, validate_bot_id};

use super::authz::{can_access_bot_session, can_view_bot, can_view_session, resolve_principal};
use super::{AppState, TokenQuery, json_err};

#[derive(Debug, Deserialize)]
pub(super) struct MemoryGrepApiRequest {
    query: String,
    #[serde(default)]
    scope: Option<String>,
    #[serde(default)]
    days: Option<u64>,
    #[serde(default)]
    limit: Option<usize>,
    #[serde(default)]
    bot_id: Option<String>,
    #[serde(default)]
    session_id: Option<String>,
}

#[derive(Debug, Deserialize)]
pub(super) struct MemoryDescribeApiRequest {
    target: String,
    #[serde(default)]
    bot_id: Option<String>,
    #[serde(default)]
    session_id: Option<String>,
}

#[derive(Debug, Deserialize)]
pub(super) struct MemoryExpandApiRequest {
    session_id: String,
    seq_start: u64,
    seq_end: u64,
    #[serde(default)]
    max_chars: Option<usize>,
    #[serde(default)]
    bot_id: Option<String>,
    #[serde(default)]
    caller_session_id: Option<String>,
}

enum ResolvedMemoryScope {
    Bot(String),
    SessionOnly(String),
}

fn resolve_authorized_memory_scope(
    state: &AppState,
    store: &BotStore,
    principal: &hive_auth::Principal,
    explicit_bot_id: Option<&str>,
    caller_session_id: Option<&str>,
) -> Result<ResolvedMemoryScope, Response> {
    if let Some(raw_bot) = explicit_bot_id.map(str::trim).filter(|s| !s.is_empty()) {
        let clean = validate_bot_id(raw_bot)
            .map_err(|err| json_err(StatusCode::BAD_REQUEST, err))?;
        let bot = store
            .load(&clean)
            .map_err(|_| json_err(StatusCode::NOT_FOUND, format!("bot `{clean}` not found")))?;
        if !can_view_bot(principal, &bot) {
            return Err(json_err(StatusCode::NOT_FOUND, format!("bot `{clean}` not found")));
        }
        if !can_access_bot_session(principal, &bot) {
            return Err(json_err(
                StatusCode::FORBIDDEN,
                format!("access denied to bot `{clean}` memory"),
            ));
        }
        return Ok(ResolvedMemoryScope::Bot(clean));
    }

    let Some(sid) = caller_session_id
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return Err(json_err(
            StatusCode::BAD_REQUEST,
            "either `bot_id` or `session_id` is required for memory recall",
        ));
    };

    let Some((_, meta)) = state.engine.session_meta_on_disk_or_open(sid) else {
        return Err(json_err(
            StatusCode::NOT_FOUND,
            format!("session `{sid}` not found"),
        ));
    };
    if !can_view_session(principal, meta.source.as_deref(), store) {
        return Err(json_err(
            StatusCode::FORBIDDEN,
            format!("access denied to session `{sid}`"),
        ));
    }
    if let Some(bot_id) = meta
        .source
        .as_deref()
        .and_then(|src| src.trim().strip_prefix("bot:"))
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let bot = store
            .load(bot_id)
            .map_err(|_| json_err(StatusCode::NOT_FOUND, format!("bot `{bot_id}` not found")))?;
        if !can_access_bot_session(principal, &bot) {
            return Err(json_err(
                StatusCode::FORBIDDEN,
                format!("access denied to bot `{bot_id}` memory"),
            ));
        }
        return Ok(ResolvedMemoryScope::Bot(bot.id));
    }

    Ok(ResolvedMemoryScope::SessionOnly(sid.to_owned()))
}

pub(super) async fn api_memory_grep(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<TokenQuery>,
    Json(body): Json<MemoryGrepApiRequest>,
) -> Response {
    let principal = match resolve_principal(&state, &headers, q.token.as_deref()) {
        Ok(p) => p,
        Err(resp) => return resp,
    };
    let store = BotStore::open_default();
    let scope_res = resolve_authorized_memory_scope(
        &state,
        &store,
        &principal,
        body.bot_id.as_deref(),
        body.session_id.as_deref(),
    );
    let resolved = match scope_res {
        Ok(r) => r,
        Err(resp) => return resp,
    };
    let sessions_dir = state.engine.sessions_dir();
    let engine_flush = state.engine.clone();
    let res = tokio::task::spawn_blocking(move || {
        engine_flush.flush_timeline_journals();
        let target = match &resolved {
            ResolvedMemoryScope::Bot(bid) => MemoryTarget::Bot { bot_id: bid },
            ResolvedMemoryScope::SessionOnly(sid) => {
                MemoryTarget::SessionOnly { session_id: sid }
            }
        };
        memory_grep(
            &store,
            &sessions_dir,
            target,
            &body.query,
            body.scope.as_deref(),
            body.days,
            body.limit,
        )
    })
    .await;

    match res {
        Ok(Ok(payload)) => Json(payload).into_response(),
        Ok(Err(err)) => json_err(StatusCode::BAD_REQUEST, err),
        Err(err) => json_err(StatusCode::INTERNAL_SERVER_ERROR, err.to_string()),
    }
}

pub(super) async fn api_memory_describe(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<TokenQuery>,
    Json(body): Json<MemoryDescribeApiRequest>,
) -> Response {
    let principal = match resolve_principal(&state, &headers, q.token.as_deref()) {
        Ok(p) => p,
        Err(resp) => return resp,
    };
    let store = BotStore::open_default();
    let resolved = match resolve_authorized_memory_scope(
        &state,
        &store,
        &principal,
        body.bot_id.as_deref(),
        body.session_id.as_deref(),
    ) {
        Ok(r) => r,
        Err(resp) => return resp,
    };

    let bot_id = match resolved {
        ResolvedMemoryScope::Bot(bid) => bid,
        ResolvedMemoryScope::SessionOnly(sid) => {
            return json_err(
                StatusCode::BAD_REQUEST,
                format!(
                    "session `{sid}` is not attached to a Bot; use `memory_grep` or `memory_expand` for plain sessions"
                ),
            );
        }
    };

    let res = tokio::task::spawn_blocking(move || memory_describe(&store, &bot_id, &body.target))
        .await;

    match res {
        Ok(Ok(payload)) => Json(payload).into_response(),
        Ok(Err(err)) => {
            let status = if err.contains("not found") {
                StatusCode::NOT_FOUND
            } else {
                StatusCode::BAD_REQUEST
            };
            json_err(status, err)
        }
        Err(err) => json_err(StatusCode::INTERNAL_SERVER_ERROR, err.to_string()),
    }
}

pub(super) async fn api_memory_expand(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<TokenQuery>,
    Json(body): Json<MemoryExpandApiRequest>,
) -> Response {
    let principal = match resolve_principal(&state, &headers, q.token.as_deref()) {
        Ok(p) => p,
        Err(resp) => return resp,
    };
    let store = BotStore::open_default();
    let scope_caller = body
        .caller_session_id
        .as_deref()
        .or(Some(body.session_id.as_str()));
    let resolved = match resolve_authorized_memory_scope(
        &state,
        &store,
        &principal,
        body.bot_id.as_deref(),
        scope_caller,
    ) {
        Ok(r) => r,
        Err(resp) => return resp,
    };

    // Additional defense-in-depth: if target session metadata exists on disk, ensure principal
    // is permitted to read that session too.
    if let Some((_, target_meta)) = state.engine.session_meta_on_disk_or_open(&body.session_id)
        && !can_view_session(&principal, target_meta.source.as_deref(), &store)
    {
        return json_err(
            StatusCode::FORBIDDEN,
            format!("access denied to session `{}`", body.session_id),
        );
    }

    let sessions_dir = state.engine.sessions_dir();
    let engine_flush = state.engine.clone();
    let res = tokio::task::spawn_blocking(move || {
        engine_flush.flush_timeline_journals();
        let target = match &resolved {
            ResolvedMemoryScope::Bot(bid) => MemoryTarget::Bot { bot_id: bid },
            ResolvedMemoryScope::SessionOnly(sid) => {
                MemoryTarget::SessionOnly { session_id: sid }
            }
        };
        memory_expand(
            &store,
            &sessions_dir,
            target,
            &body.session_id,
            body.seq_start,
            body.seq_end,
            body.max_chars,
        )
    })
    .await;

    match res {
        Ok(Ok(payload)) => Json(payload).into_response(),
        Ok(Err(err)) => {
            let status = if err.contains("does not belong") || err.contains("outside the authorized")
            {
                StatusCode::FORBIDDEN
            } else if err.contains("not found") {
                StatusCode::NOT_FOUND
            } else {
                StatusCode::BAD_REQUEST
            };
            json_err(status, err)
        }
        Err(err) => json_err(StatusCode::INTERNAL_SERVER_ERROR, err.to_string()),
    }
}
