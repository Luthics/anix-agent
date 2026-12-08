//! Axum HTTP + WebSocket server exposing `WorkbenchEngine` and the embedded WebUI frontend.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anix_hive::{MeshSharedState, build_mesh_router};
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Multipart, Path, Query, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use futures_util::{SinkExt, StreamExt};
use rust_embed::Embed;
use serde::Deserialize;
use workbench_proto::{ClientCommand, CreateSessionRequest, HostInfo, ServerEvent};

use crate::engine::WorkbenchEngine;

const HOST_CACHE_TTL: Duration = Duration::from_secs(3);

#[derive(Embed)]
#[folder = "web/dist"]
struct WebAssets;

#[derive(Clone, Debug)]
pub struct HiveWebState {
    pub mesh_shared: Arc<MeshSharedState>,
    pub gateway_inbox: PathBuf,
    /// Optional channel to trigger immediate `anix-agent hive apply` reconciliation on the daemon.
    pub reconcile_tx: Option<std::sync::mpsc::Sender<Option<PathBuf>>>,
}

#[derive(Clone, Debug)]
pub struct AppState {
    pub engine: WorkbenchEngine,
    pub auth_token: Option<Arc<String>>,
    pub dev_ui_dir: Option<PathBuf>,
    pub hive: Option<HiveWebState>,
    pub host_cache: Arc<tokio::sync::RwLock<Option<(Instant, HostInfo)>>>,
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
struct FilesQuery {
    session_id: Option<String>,
    q: Option<String>,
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
    let mesh_router = state
        .hive
        .as_ref()
        .map(|h| build_mesh_router(Arc::clone(&h.mesh_shared)));

    let base = Router::new()
        .route("/", get(serve_index))
        .route("/assets/{*path}", get(serve_asset))
        .route("/api/host", get(api_host))
        .route("/api/hive/status", get(api_hive_status))
        .route("/api/hive/send", post(api_hive_send))
        .route("/api/hive/reconcile", post(api_hive_reconcile))
        .route("/api/hive/reload", post(api_hive_reconcile))
        .route("/api/hive/register", post(api_hive_register))
        .route("/api/hive/register/{id}", delete(api_hive_unregister))
        .route("/api/external-sessions", get(api_external_sessions))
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
        .route("/api/files", get(api_files))
        .route("/api/media", post(api_upload_media))
        .route("/api/media/{id}", get(api_get_media))
        .route("/ws", get(ws_handler))
        .fallback(get(serve_spa_fallback))
        .with_state(state);

    match mesh_router {
        Some(mesh) => base.merge(mesh),
        None => base,
    }
}

fn serve_embedded_file(path: &str, immutable: bool) -> Option<Response> {
    let file = WebAssets::get(path)?;
    let mime = mime_guess::from_path(path).first_or_octet_stream();
    let cache = if immutable {
        "public, max-age=31536000, immutable"
    } else {
        "no-cache"
    };
    Some(
        (
            [
                (header::CONTENT_TYPE, mime.as_ref().to_owned()),
                (header::CACHE_CONTROL, cache.to_owned()),
            ],
            file.data.into_owned(),
        )
            .into_response(),
    )
}

async fn serve_index(State(state): State<AppState>) -> Response {
    if let Some(ref dir) = state.dev_ui_dir
        && let Ok(bytes) = std::fs::read(dir.join("index.html"))
    {
        return (
            [
                (header::CONTENT_TYPE, "text/html; charset=utf-8"),
                (header::CACHE_CONTROL, "no-cache"),
            ],
            bytes,
        )
            .into_response();
    }
    serve_embedded_file("index.html", false)
        .unwrap_or_else(|| (StatusCode::NOT_FOUND, "missing web/dist/index.html").into_response())
}

async fn serve_asset(State(state): State<AppState>, Path(path): Path<String>) -> Response {
    if path.contains("..") {
        return (StatusCode::BAD_REQUEST, "invalid path").into_response();
    }
    let rel = format!("assets/{path}");
    if let Some(ref dir) = state.dev_ui_dir
        && let Ok(bytes) = std::fs::read(dir.join(&rel))
    {
        let mime = mime_guess::from_path(&rel).first_or_octet_stream();
        return ([(header::CONTENT_TYPE, mime.as_ref().to_owned())], bytes).into_response();
    }
    serve_embedded_file(&rel, true)
        .unwrap_or_else(|| (StatusCode::NOT_FOUND, "asset not found").into_response())
}

async fn serve_spa_fallback(State(state): State<AppState>) -> Response {
    serve_index(State(state)).await
}

async fn api_host(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<TokenQuery>,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers, q.token.as_deref()) {
        return resp;
    }
    {
        let guard = state.host_cache.read().await;
        if let Some((ts, ref cached)) = *guard
            && ts.elapsed() < HOST_CACHE_TTL
        {
            return Json(cached.clone()).into_response();
        }
    }
    let engine = state.engine.clone();
    match tokio::task::spawn_blocking(move || engine.host_info()).await {
        Ok(info) => {
            let mut guard = state.host_cache.write().await;
            *guard = Some((Instant::now(), info.clone()));
            Json(info).into_response()
        }
        Err(err) => (StatusCode::INTERNAL_SERVER_ERROR, err.to_string()).into_response(),
    }
}

#[derive(Debug, Deserialize)]
pub(crate) struct HiveSendRequest {
    target: String,
    message: String,
    #[serde(default = "default_true")]
    wait: bool,
    #[serde(default = "default_hive_timeout")]
    timeout_sec: u64,
}

const fn default_true() -> bool {
    true
}

const fn default_hive_timeout() -> u64 {
    15
}

pub(crate) fn hive_status_response(hive: Option<&HiveWebState>) -> Response {
    let Some(hive) = hive else {
        return Json(serde_json::json!({
            "enabled": false,
            "hint": "Run `anix-agent hive invite` (or `anix-agent daemon restart`) to enable embedded Hive Mesh routing."
        }))
        .into_response();
    };
    let topology = hive.mesh_shared.topology_snapshot();
    Json(serde_json::json!({
        "enabled": true,
        "node_id": hive.mesh_shared.node_id,
        "advertise": hive.mesh_shared.advertise(),
        "gateway_inbox": hive.gateway_inbox.display().to_string(),
        "dlq_dir": hive.gateway_inbox.join("dead_letter").display().to_string(),
        "topology": topology,
    }))
    .into_response()
}

pub(crate) async fn hive_send_response(
    hive: Option<&HiveWebState>,
    req: HiveSendRequest,
) -> Response {
    let Some(hive) = hive else {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({
                "ok": false,
                "error": "Hive Mesh is not enabled on this server (run `anix-agent hive invite` or `anix-agent daemon restart`)."
            })),
        )
            .into_response();
    };
    let gateway = hive.gateway_inbox.clone();
    let target = req.target;
    let message = req.message;
    let wait = req.wait;
    let timeout_sec = req.timeout_sec.clamp(1, 120);
    match tokio::task::spawn_blocking(move || {
        anix_hive::cli::send_via_gateway(
            &gateway,
            &target,
            &message,
            wait,
            timeout_sec,
            Some("anix-web"),
        )
    })
    .await
    {
        Ok(Ok((exit_code, reply))) => Json(serde_json::json!({
            "ok": exit_code == 0,
            "exit_code": exit_code,
            "reply": reply,
        }))
        .into_response(),
        Ok(Err(err)) => (
            StatusCode::BAD_GATEWAY,
            Json(serde_json::json!({ "ok": false, "error": err })),
        )
            .into_response(),
        Err(err) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({ "ok": false, "error": err.to_string() })),
        )
            .into_response(),
    }
}

#[derive(Debug, Default, Deserialize)]
struct HiveReconcileRequest {
    #[serde(default)]
    config_path: Option<PathBuf>,
}

async fn api_hive_reconcile(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<TokenQuery>,
    body: axum::body::Bytes,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers, q.token.as_deref()) {
        return resp;
    }
    let Some(ref hive) = state.hive else {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({
                "ok": false,
                "error": "embedded Hive is not active on this server"
            })),
        )
            .into_response();
    };
    let req: HiveReconcileRequest = if body.is_empty() {
        HiveReconcileRequest::default()
    } else {
        serde_json::from_slice(&body).unwrap_or_default()
    };
    let cfg_path = req
        .config_path
        .unwrap_or_else(anix_hive::resolve_default_config_path);
    let cfg = match anix_hive::HiveStackConfig::load(&cfg_path) {
        Ok(c) => c,
        Err(err) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({ "ok": false, "error": err })),
            )
                .into_response();
        }
    };
    let live_topo = hive.mesh_shared.topology_snapshot();
    let plan = anix_hive::compute_deployment_plan(&cfg.deployments, &live_topo.peers);
    if let Some(ref tx) = hive.reconcile_tx {
        let _ = tx.send(Some(cfg_path.clone()));
    }
    Json(serde_json::json!({
        "ok": true,
        "config": cfg_path.display().to_string(),
        "deployments": cfg.deployments.len(),
        "plan": plan,
    }))
    .into_response()
}

async fn api_hive_register(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<TokenQuery>,
    body: axum::body::Bytes,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers, q.token.as_deref()) {
        return resp;
    }
    let Some(ref hive) = state.hive else {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({
                "ok": false,
                "error": "embedded Hive is not active on this server"
            })),
        )
            .into_response();
    };
    match serde_json::from_slice::<anix_hive::RegisterPeerPayload>(&body) {
        Ok(payload) => {
            let id = payload.card.id.clone();
            let ttl_secs = payload.ttl_secs.filter(|&s| s > 0);
            hive.mesh_shared
                .register_local_peer_with_ttl(payload.card, ttl_secs);
            Json(serde_json::json!({
                "ok": true,
                "id": id,
                "ttl_secs": ttl_secs,
            }))
            .into_response()
        }
        Err(err) => (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({
                "ok": false,
                "error": format!("invalid registration payload: {err}")
            })),
        )
            .into_response(),
    }
}

async fn api_hive_unregister(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<TokenQuery>,
    Path(id): Path<String>,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers, q.token.as_deref()) {
        return resp;
    }
    let Some(ref hive) = state.hive else {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({
                "ok": false,
                "error": "embedded Hive is not active on this server"
            })),
        )
            .into_response();
    };
    hive.mesh_shared.unregister_local_peer(id.clone());
    Json(serde_json::json!({ "ok": true, "id": id })).into_response()
}

async fn api_hive_status(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<TokenQuery>,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers, q.token.as_deref()) {
        return resp;
    }
    hive_status_response(state.hive.as_ref())
}

async fn api_hive_send(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<TokenQuery>,
    Json(req): Json<HiveSendRequest>,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers, q.token.as_deref()) {
        return resp;
    }
    hive_send_response(state.hive.as_ref(), req).await
}

async fn api_external_sessions(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<TokenQuery>,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers, q.token.as_deref()) {
        return resp;
    }
    let engine = state.engine.clone();
    match tokio::task::spawn_blocking(move || engine.list_external_sessions()).await {
        Ok(list) => Json(list).into_response(),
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

async fn api_files(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<FilesQuery>,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers, q.token.as_deref()) {
        return resp;
    }
    let engine = state.engine.clone();
    let sid = q.session_id;
    let query = q.q;
    match tokio::task::spawn_blocking(move || {
        engine.list_workspace_files(sid.as_deref(), query.as_deref())
    })
    .await
    {
        Ok(files) => Json(files).into_response(),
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

fn serialize_ws_event(ev: &ServerEvent, seq: u64) -> Option<String> {
    let mut val = serde_json::to_value(ev).ok()?;
    if let Some(obj) = val.as_object_mut() {
        obj.insert("_seq".to_owned(), serde_json::json!(seq));
    }
    serde_json::to_string(&val).ok()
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
        if let Some(json) = serialize_ws_event(&ev, engine.current_seq()) {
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
                            | ServerEvent::ElicitationRequested { .. }
                            | ServerEvent::ElicitationResolved { .. }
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
                            && let Some(json) = serialize_ws_event(&ev, engine.current_seq())
                            && ws_tx.send(Message::Text(json.into())).await.is_err()
                        {
                            break;
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                        // Resync cleanly via full snapshot if this slow client lagged.
                        if let Some(ref sid) = subscribed_session
                            && let Ok(snap) = engine.open_or_get_session(sid)
                            && let Some(json) = serialize_ws_event(
                                &ServerEvent::Snapshot {
                                    snapshot: Box::new(snap),
                                },
                                engine.current_seq(),
                            )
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
                            Ok(ClientCommand::Subscribe {
                                session_id,
                                since_seq,
                                limit_turns,
                            }) => {
                                subscribed_session = Some(session_id.clone());
                                let eng_cmd = engine.clone();
                                let res = tokio::task::spawn_blocking(move || {
                                    eng_cmd.subscribe_session(&session_id, since_seq, limit_turns)
                                })
                                .await;
                                match res {
                                    Ok(Ok(frames)) => {
                                        let mut failed = false;
                                        for (seq, ev) in frames {
                                            if let Some(json) = serialize_ws_event(&ev, seq)
                                                && ws_tx.send(Message::Text(json.into())).await.is_err()
                                            {
                                                failed = true;
                                                break;
                                            }
                                        }
                                        if failed {
                                            break;
                                        }
                                    }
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
                            Ok(cmd) => {
                                let eng_cmd = engine.clone();
                                let res = tokio::task::spawn_blocking(move || {
                                    eng_cmd.execute_command(cmd)
                                })
                                .await;
                                match res {
                                    Ok(Ok(Some(direct_ev))) => {
                                        if let Some(json) = serialize_ws_event(&direct_ev, engine.current_seq())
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
