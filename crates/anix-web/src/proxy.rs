//! Transparent HTTP/1.1 + WebSocket reverse proxy to an already-running `anix-agent` host daemon's
//! internal `web.sock` Unix domain socket.
//!
//! This allows starting bare `anix-agent` (which auto-spawns `anix-agent daemon`) first and
//! starting `anix-agent web` later — both frontends share the exact same host engine and live
//! worker sessions without lock conflicts or duplicated worker processes.

use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anix_hive::build_mesh_router;
use axum::body::Body;
use axum::extract::ws::{Message as AxumWsMsg, WebSocket, WebSocketUpgrade};
use axum::extract::{Path as AxumPath, Query, Request, State};
use axum::http::{HeaderMap, HeaderName, HeaderValue, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use futures_util::{SinkExt, StreamExt};
use hyper_util::rt::TokioIo;
use serde::Deserialize;
use tokio::net::{UnixListener, UnixStream};
use tokio_tungstenite::tungstenite::Message as TungMsg;

use crate::server::{HiveSendRequest, HiveWebState, hive_send_response, hive_status_response};

#[derive(Clone, Debug)]
pub struct ProxyState {
    pub web_sock: PathBuf,
    pub auth_token: Option<Arc<String>>,
    pub dev_ui_dir: Option<PathBuf>,
    pub hive: Option<HiveWebState>,
}

#[derive(Debug, Deserialize)]
struct TokenQuery {
    token: Option<String>,
}

/// Bind a `0600` internal HTTP/WS Unix domain socket for attached `anix-agent web` proxies.
pub fn bind_internal_web_socket(path: &Path) -> io::Result<UnixListener> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let _ = std::fs::remove_file(path);
    let listener = UnixListener::bind(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
    }
    Ok(listener)
}

/// Probe whether an internal `web.sock` is actively listening.
pub async fn is_web_socket_alive(path: &Path) -> bool {
    UnixStream::connect(path).await.is_ok()
}

fn query_token_from_uri(uri: &Uri) -> Option<&str> {
    let query = uri.query()?;
    for pair in query.split('&') {
        if let Some((k, v)) = pair.split_once('=')
            && k == "token"
        {
            return Some(v);
        }
    }
    None
}

fn check_proxy_auth(
    auth_token: Option<&String>,
    headers: &HeaderMap,
    query_token: Option<&str>,
) -> Result<(), Response> {
    let Some(expected) = auth_token.map(String::as_str) else {
        return Ok(());
    };
    if let Some(auth) = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.strip_prefix("Bearer "))
        && auth == expected
    {
        return Ok(());
    }
    if query_token == Some(expected) {
        return Ok(());
    }
    Err((
        StatusCode::UNAUTHORIZED,
        "unauthorized: missing or invalid token",
    )
        .into_response())
}

fn is_hop_by_hop(name: &HeaderName) -> bool {
    matches!(
        name.as_str(),
        "connection"
            | "keep-alive"
            | "proxy-authenticate"
            | "proxy-authorization"
            | "te"
            | "trailers"
            | "transfer-encoding"
            | "upgrade"
    )
}

pub fn build_proxy_router(state: ProxyState) -> Router {
    let mesh_router = state
        .hive
        .as_ref()
        .map(|h| build_mesh_router(Arc::clone(&h.mesh_shared)));

    let mut base = Router::new()
        .route("/ws", get(ws_proxy_handler))
        .route("/ws/nodes/{node_id}", get(ws_proxy_handler));
    if state.hive.is_some() {
        base = base
            .route("/api/hive/status", get(proxy_hive_status))
            .route("/api/hive/send", post(proxy_hive_send));
    }

    if state.dev_ui_dir.is_some() {
        base = base
            .route("/", get(proxy_dev_index))
            .route("/assets/{*path}", get(proxy_dev_asset));
    }

    let app = base.fallback(http_proxy_handler).with_state(state);

    match mesh_router {
        Some(mesh) => app.merge(mesh),
        None => app,
    }
}

async fn proxy_hive_status(
    State(state): State<ProxyState>,
    headers: HeaderMap,
    Query(q): Query<TokenQuery>,
) -> Response {
    if let Err(resp) = check_proxy_auth(state.auth_token.as_deref(), &headers, q.token.as_deref()) {
        return resp;
    }
    hive_status_response(state.hive.as_ref())
}

async fn proxy_hive_send(
    State(state): State<ProxyState>,
    headers: HeaderMap,
    Query(q): Query<TokenQuery>,
    Json(req): Json<HiveSendRequest>,
) -> Response {
    if let Err(resp) = check_proxy_auth(state.auth_token.as_deref(), &headers, q.token.as_deref()) {
        return resp;
    }
    hive_send_response(state.hive.as_ref(), req).await
}

async fn proxy_dev_index(State(state): State<ProxyState>) -> Response {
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
    (StatusCode::NOT_FOUND, "missing dev-ui index.html").into_response()
}

async fn proxy_dev_asset(
    State(state): State<ProxyState>,
    AxumPath(path): AxumPath<String>,
) -> Response {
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
    (StatusCode::NOT_FOUND, "asset not found").into_response()
}

async fn ws_proxy_handler(
    State(state): State<ProxyState>,
    headers: HeaderMap,
    uri: Uri,
    Query(q): Query<TokenQuery>,
    ws: WebSocketUpgrade,
) -> Response {
    if let Err(resp) = check_proxy_auth(state.auth_token.as_deref(), &headers, q.token.as_deref()) {
        return resp;
    }
    let upstream_stream = match UnixStream::connect(&state.web_sock).await {
        Ok(s) => s,
        Err(err) => {
            return (
                StatusCode::BAD_GATEWAY,
                format!("host daemon unavailable: {err}"),
            )
                .into_response();
        }
    };
    let path_and_query = uri
        .path_and_query()
        .map(|pq| pq.as_str().to_owned())
        .unwrap_or_else(|| "/ws".to_owned());
    let target_uri = format!("ws://localhost{path_and_query}");
    ws.on_upgrade(move |client_ws| bridge_websocket(client_ws, upstream_stream, target_uri))
}

async fn bridge_websocket(client_ws: WebSocket, upstream_stream: UnixStream, target_uri: String) {
    let Ok((upstream_ws, _)) = tokio_tungstenite::client_async(&target_uri, upstream_stream).await
    else {
        return;
    };

    let (mut client_tx, mut client_rx) = client_ws.split();
    let (mut up_tx, mut up_rx) = upstream_ws.split();

    let c2u = async {
        while let Some(Ok(msg)) = client_rx.next().await {
            let mapped = match msg {
                AxumWsMsg::Text(t) => TungMsg::Text(t.as_str().into()),
                AxumWsMsg::Binary(b) => TungMsg::Binary(b),
                AxumWsMsg::Ping(p) => TungMsg::Ping(p),
                AxumWsMsg::Pong(p) => TungMsg::Pong(p),
                AxumWsMsg::Close(_) => {
                    let _ = up_tx.send(TungMsg::Close(None)).await;
                    break;
                }
            };
            if up_tx.send(mapped).await.is_err() {
                break;
            }
        }
    };

    let u2c = async {
        while let Some(Ok(msg)) = up_rx.next().await {
            let mapped = match msg {
                TungMsg::Text(t) => AxumWsMsg::Text(t.as_str().into()),
                TungMsg::Binary(b) => AxumWsMsg::Binary(b),
                TungMsg::Ping(p) => AxumWsMsg::Ping(p),
                TungMsg::Pong(p) => AxumWsMsg::Pong(p),
                TungMsg::Close(_) => {
                    let _ = client_tx.send(AxumWsMsg::Close(None)).await;
                    break;
                }
                TungMsg::Frame(_) => continue,
            };
            if client_tx.send(mapped).await.is_err() {
                break;
            }
        }
    };

    tokio::select! {
        _ = c2u => {}
        _ = u2c => {}
    }
}

async fn http_proxy_handler(State(state): State<ProxyState>, req: Request) -> Response {
    let path = req.uri().path();
    if path.starts_with("/api/")
        && let Err(resp) = check_proxy_auth(
            state.auth_token.as_deref(),
            req.headers(),
            query_token_from_uri(req.uri()),
        )
    {
        return resp;
    }

    let stream = match UnixStream::connect(&state.web_sock).await {
        Ok(s) => s,
        Err(err) => {
            return (
                StatusCode::BAD_GATEWAY,
                format!("host daemon unavailable: {err}"),
            )
                .into_response();
        }
    };

    let io = TokioIo::new(stream);
    let (mut sender, conn) = match hyper::client::conn::http1::handshake(io).await {
        Ok(pair) => pair,
        Err(err) => {
            return (
                StatusCode::BAD_GATEWAY,
                format!("host daemon handshake failed: {err}"),
            )
                .into_response();
        }
    };
    tokio::spawn(async move {
        let _ = conn.await;
    });

    let (parts, body) = req.into_parts();
    let path_and_query = parts
        .uri
        .path_and_query()
        .map(|pq| pq.as_str())
        .unwrap_or("/");
    let Ok(upstream_uri) = path_and_query.parse::<Uri>() else {
        return (StatusCode::BAD_REQUEST, "invalid request uri").into_response();
    };

    let mut out_req = hyper::Request::builder()
        .method(parts.method)
        .uri(upstream_uri);

    if let Some(hdrs) = out_req.headers_mut() {
        for (name, val) in &parts.headers {
            if !is_hop_by_hop(name) && name != header::HOST {
                hdrs.append(name.clone(), val.clone());
            }
        }
        hdrs.insert(header::HOST, HeaderValue::from_static("localhost"));
        hdrs.insert(header::CONNECTION, HeaderValue::from_static("close"));
    }

    let Ok(out_req) = out_req.body(body) else {
        return (StatusCode::INTERNAL_SERVER_ERROR, "proxy build failed").into_response();
    };

    let upstream_resp = match sender.send_request(out_req).await {
        Ok(r) => r,
        Err(err) => {
            return (
                StatusCode::BAD_GATEWAY,
                format!("host daemon request failed: {err}"),
            )
                .into_response();
        }
    };

    let (mut resp_parts, resp_body) = upstream_resp.into_parts();
    resp_parts.headers.retain(|name, _| !is_hop_by_hop(name));
    Response::from_parts(resp_parts, Body::new(resp_body))
}
