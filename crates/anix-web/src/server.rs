//! Axum HTTP + WebSocket server exposing `WorkbenchEngine` and the embedded WebUI frontend.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Multipart, Path, Query, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use futures_util::{SinkExt, StreamExt};
use serde::Deserialize;
use workbench_proto::{ClientCommand, CreateSessionRequest, ServerEvent};

use crate::engine::WorkbenchEngine;

const EMBED_INDEX_HTML: &str = include_str!("../ui/index.html");
const EMBED_STYLES_CSS: &str = include_str!("../ui/styles.css");
const EMBED_APP_JS: &str = include_str!("../ui/app.js");
const EMBED_MARKDOWN_JS: &str = include_str!("../ui/markdown.js");
const EMBED_DAG_JS: &str = include_str!("../ui/dag.js");
const EMBED_DIFF_JS: &str = include_str!("../ui/diff.js");

#[derive(Clone, Debug)]
pub struct AppState {
    pub engine: WorkbenchEngine,
    pub auth_token: Option<Arc<String>>,
    pub dev_ui_dir: Option<PathBuf>,
}

#[derive(Debug, Deserialize)]
struct TokenQuery {
    token: Option<String>,
}

#[derive(Debug, Deserialize)]
struct DiffQuery {
    session_id: Option<String>,
    token: Option<String>,
}

#[derive(Debug, Deserialize)]
struct TreeQuery {
    limit: Option<usize>,
    token: Option<String>,
}

fn check_auth(
    state: &AppState,
    headers: &HeaderMap,
    query_token: Option<&str>,
) -> Result<(), Response> {
    let Some(expected) = state.auth_token.as_deref() else {
        return Ok(());
    };
    if let Some(auth) = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.strip_prefix("Bearer "))
        && auth == expected.as_str()
    {
        return Ok(());
    }
    if query_token == Some(expected.as_str()) {
        return Ok(());
    }
    Err((
        StatusCode::UNAUTHORIZED,
        "unauthorized: missing or invalid token",
    )
        .into_response())
}

pub fn build_router(state: AppState) -> Router {
    Router::new()
        .route("/", get(serve_index))
        .route("/assets/{file}", get(serve_asset))
        .route("/api/host", get(api_host))
        .route(
            "/api/sessions",
            get(api_list_sessions).post(api_create_session),
        )
        .route(
            "/api/sessions/{id}",
            get(api_get_session).delete(api_delete_session),
        )
        .route("/api/sessions/{id}/tree", get(api_session_tree))
        .route("/api/sessions/{id}/context", get(api_session_context))
        .route("/api/diff", get(api_diff))
        .route("/api/media", post(api_upload_media))
        .route("/api/media/{id}", get(api_get_media))
        .route("/ws", get(ws_handler))
        .with_state(state)
}

async fn serve_index(State(state): State<AppState>) -> Response {
    if let Some(ref dir) = state.dev_ui_dir
        && let Ok(content) = std::fs::read_to_string(dir.join("index.html"))
    {
        return Html(content).into_response();
    }
    Html(EMBED_INDEX_HTML).into_response()
}

async fn serve_asset(State(state): State<AppState>, Path(file): Path<String>) -> Response {
    let (content_type, embedded) = match file.as_str() {
        "styles.css" => ("text/css; charset=utf-8", EMBED_STYLES_CSS),
        "app.js" => ("application/javascript; charset=utf-8", EMBED_APP_JS),
        "markdown.js" => ("application/javascript; charset=utf-8", EMBED_MARKDOWN_JS),
        "dag.js" => ("application/javascript; charset=utf-8", EMBED_DAG_JS),
        "diff.js" => ("application/javascript; charset=utf-8", EMBED_DIFF_JS),
        _ => return (StatusCode::NOT_FOUND, "asset not found").into_response(),
    };
    if let Some(ref dir) = state.dev_ui_dir
        && let Ok(content) = std::fs::read_to_string(dir.join(&file))
    {
        return ([(header::CONTENT_TYPE, content_type)], content).into_response();
    }
    ([(header::CONTENT_TYPE, content_type)], embedded).into_response()
}

async fn api_host(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<TokenQuery>,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers, q.token.as_deref()) {
        return resp;
    }
    let engine = state.engine.clone();
    match tokio::task::spawn_blocking(move || engine.host_info()).await {
        Ok(info) => Json(info).into_response(),
        Err(err) => (StatusCode::INTERNAL_SERVER_ERROR, err.to_string()).into_response(),
    }
}

async fn api_list_sessions(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<TokenQuery>,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers, q.token.as_deref()) {
        return resp;
    }
    let engine = state.engine.clone();
    match tokio::task::spawn_blocking(move || engine.list_sessions()).await {
        Ok(list) => Json(list).into_response(),
        Err(err) => (StatusCode::INTERNAL_SERVER_ERROR, err.to_string()).into_response(),
    }
}

async fn api_create_session(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<TokenQuery>,
    Json(req): Json<CreateSessionRequest>,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers, q.token.as_deref()) {
        return resp;
    }
    match state.engine.create_session(req) {
        Ok(snap) => (StatusCode::CREATED, Json(snap)).into_response(),
        Err(msg) => (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "error": msg })),
        )
            .into_response(),
    }
}

async fn api_get_session(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Query(q): Query<TokenQuery>,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers, q.token.as_deref()) {
        return resp;
    }
    match state.engine.open_or_get_session(&id) {
        Ok(snap) => Json(snap).into_response(),
        Err(msg) => (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({ "error": msg })),
        )
            .into_response(),
    }
}

async fn api_delete_session(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Query(q): Query<TokenQuery>,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers, q.token.as_deref()) {
        return resp;
    }
    match state.engine.delete_session(&id) {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(msg) => (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "error": msg })),
        )
            .into_response(),
    }
}

async fn api_session_tree(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Query(q): Query<TreeQuery>,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers, q.token.as_deref()) {
        return resp;
    }
    let limit = Some(q.limit.unwrap_or(120));
    let engine = state.engine.clone();
    match tokio::task::spawn_blocking(move || engine.get_wal_tree(&id, limit)).await {
        Ok(Ok(tree)) => Json(tree).into_response(),
        Ok(Err(msg)) => (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({ "error": msg })),
        )
            .into_response(),
        Err(err) => (StatusCode::INTERNAL_SERVER_ERROR, err.to_string()).into_response(),
    }
}

async fn api_session_context(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Query(q): Query<TokenQuery>,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers, q.token.as_deref()) {
        return resp;
    }
    let engine = state.engine.clone();
    match tokio::task::spawn_blocking(move || engine.get_context_breakdown(&id)).await {
        Ok(Ok(bd)) => Json(bd).into_response(),
        Ok(Err(msg)) => (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({ "error": msg })),
        )
            .into_response(),
        Err(err) => (StatusCode::INTERNAL_SERVER_ERROR, err.to_string()).into_response(),
    }
}

async fn api_diff(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<DiffQuery>,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers, q.token.as_deref()) {
        return resp;
    }
    let engine = state.engine.clone();
    let sid = q.session_id;
    match tokio::task::spawn_blocking(move || engine.get_diff(sid.as_deref())).await {
        Ok(diff) => Json(diff).into_response(),
        Err(err) => (StatusCode::INTERNAL_SERVER_ERROR, err.to_string()).into_response(),
    }
}

async fn api_upload_media(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<TokenQuery>,
    mut multipart: Multipart,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers, q.token.as_deref()) {
        return resp;
    }
    while let Ok(Some(field)) = multipart.next_field().await {
        let filename = field.file_name().unwrap_or("attachment.png").to_owned();
        let mime = field
            .content_type()
            .unwrap_or("application/octet-stream")
            .to_owned();
        match field.bytes().await {
            Ok(data) if !data.is_empty() => {
                return match state.engine.store_media(filename, mime, data.to_vec()) {
                    Ok(dto) => (StatusCode::CREATED, Json(dto)).into_response(),
                    Err(msg) => (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        Json(serde_json::json!({ "error": msg })),
                    )
                        .into_response(),
                };
            }
            Ok(_) => {}
            Err(err) => {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(serde_json::json!({ "error": err.to_string() })),
                )
                    .into_response();
            }
        }
    }
    (
        StatusCode::BAD_REQUEST,
        Json(serde_json::json!({ "error": "missing file upload field" })),
    )
        .into_response()
}

async fn api_get_media(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Query(q): Query<TokenQuery>,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers, q.token.as_deref()) {
        return resp;
    }
    match state.engine.load_media(&id) {
        Some((mime, bytes)) => ([(header::CONTENT_TYPE, mime)], bytes).into_response(),
        None => (StatusCode::NOT_FOUND, "media not found").into_response(),
    }
}

async fn ws_handler(
    ws: WebSocketUpgrade,
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    let q_tok = params.get("token").map(String::as_str);
    if let Err(resp) = check_auth(&state, &headers, q_tok) {
        return resp;
    }
    let initial_session = params.get("session_id").cloned();
    ws.on_upgrade(move |socket| handle_ws_client(socket, state.engine, initial_session))
}

async fn handle_ws_client(
    socket: WebSocket,
    engine: WorkbenchEngine,
    initial_session: Option<String>,
) {
    let (mut ws_tx, mut ws_rx) = socket.split();
    let mut rx = engine.subscribe_events();
    let mut subscribed_session: Option<String> = initial_session;

    // Immediately push snapshot for initial or active session (without blocking Tokio workers).
    let init_sid = subscribed_session
        .clone()
        .unwrap_or_else(|| engine.active_session_id());
    let eng_init = engine.clone();
    if let Ok(Ok(snap)) =
        tokio::task::spawn_blocking(move || eng_init.open_or_get_session(&init_sid)).await
    {
        subscribed_session = Some(snap.session_id.clone());
        let ev = ServerEvent::Snapshot {
            snapshot: Box::new(snap),
        };
        if let Ok(json) = serde_json::to_string(&ev) {
            let _ = ws_tx.send(Message::Text(json.into())).await;
        }
    }

    loop {
        tokio::select! {
            broadcast_res = rx.recv() => {
                match broadcast_res {
                    Ok(ev) => {
                        let should_send = match &ev {
                            ServerEvent::SessionsChanged
                            | ServerEvent::ApprovalRequested { .. }
                            | ServerEvent::ApprovalResolved { .. }
                            | ServerEvent::Error { .. } => true,
                            ServerEvent::Snapshot { snapshot } => {
                                subscribed_session.as_deref() == Some(snapshot.session_id.as_str())
                            }
                            ServerEvent::TimelinePatches { session_id, .. }
                            | ServerEvent::WorkersUpdated { session_id, .. } => {
                                subscribed_session.as_deref() == Some(session_id.as_str())
                            }
                        };
                        if should_send
                            && let Ok(json) = serde_json::to_string(&ev)
                            && ws_tx.send(Message::Text(json.into())).await.is_err()
                        {
                            break;
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                        // Resync cleanly via full snapshot if this slow client lagged.
                        if let Some(ref sid) = subscribed_session
                            && let Ok(snap) = engine.open_or_get_session(sid)
                            && let Ok(json) = serde_json::to_string(&ServerEvent::Snapshot {
                                snapshot: Box::new(snap),
                            })
                        {
                            let _ = ws_tx.send(Message::Text(json.into())).await;
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                }
            }
            incoming = ws_rx.next() => {
                match incoming {
                    Some(Ok(Message::Text(txt))) => {
                        match serde_json::from_str::<ClientCommand>(&txt) {
                            Ok(cmd) => {
                                if let ClientCommand::Subscribe { ref session_id } = cmd {
                                    subscribed_session = Some(session_id.clone());
                                }
                                let eng_cmd = engine.clone();
                                let res = tokio::task::spawn_blocking(move || {
                                    eng_cmd.execute_command(cmd)
                                })
                                .await;
                                match res {
                                    Ok(Ok(Some(direct_ev))) => {
                                        if let Ok(json) = serde_json::to_string(&direct_ev)
                                            && ws_tx.send(Message::Text(json.into())).await.is_err()
                                        {
                                            break;
                                        }
                                    }
                                    Ok(Ok(None)) => {}
                                    Ok(Err(message)) => {
                                        let err_ev = ServerEvent::Error {
                                            session_id: subscribed_session.clone(),
                                            message,
                                        };
                                        if let Ok(json) = serde_json::to_string(&err_ev) {
                                            let _ = ws_tx.send(Message::Text(json.into())).await;
                                        }
                                    }
                                    Err(err) => {
                                        let err_ev = ServerEvent::Error {
                                            session_id: subscribed_session.clone(),
                                            message: err.to_string(),
                                        };
                                        if let Ok(json) = serde_json::to_string(&err_ev) {
                                            let _ = ws_tx.send(Message::Text(json.into())).await;
                                        }
                                    }
                                }
                            }
                            Err(err) => {
                                let err_ev = ServerEvent::Error {
                                    session_id: subscribed_session.clone(),
                                    message: format!("invalid command JSON: {err}"),
                                };
                                if let Ok(json) = serde_json::to_string(&err_ev) {
                                    let _ = ws_tx.send(Message::Text(json.into())).await;
                                }
                            }
                        }
                    }
                    Some(Ok(Message::Close(_))) | None => break,
                    Some(Ok(_)) => {}
                    Some(Err(_)) => break,
                }
            }
        }
    }
}
