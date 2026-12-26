//! Transparent HTTP/1.1 + WebSocket reverse proxy to an already-running `anix-agent` host daemon's
//! internal `web.sock` endpoint (Unix domain socket on Unix; token-authenticated loopback TCP on
//! Windows).
//!
//! This allows starting bare `anix-agent` (which auto-spawns `anix-agent daemon`) first and
//! starting `anix-agent web` later — both frontends share the exact same host engine and live
//! worker sessions without lock conflicts or duplicated worker processes.

use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use axum::Router;
use axum::body::Body;
use axum::extract::ws::{Message as AxumWsMsg, WebSocket, WebSocketUpgrade};
use axum::extract::{Path as AxumPath, Request, State};
use axum::http::{HeaderMap, HeaderName, HeaderValue, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use futures_util::{SinkExt, StreamExt};
use hive_auth::WebAuthManager;
use hyper_util::rt::TokioIo;
use tokio_tungstenite::tungstenite::Message as TungMsg;

#[cfg(unix)]
pub type InternalWebListener = tokio::net::UnixListener;
#[cfg(not(unix))]
pub type InternalWebListener = tokio::net::TcpListener;

#[cfg(unix)]
type UpstreamStream = tokio::net::UnixStream;
#[cfg(not(unix))]
type UpstreamStream = tokio::net::TcpStream;

#[derive(Clone, Debug)]
pub struct ProxyState {
    pub web_sock: PathBuf,
    /// When `true` (non-loopback bind without `--no-auth`), require valid `HttpOnly` session cookie.
    pub auth_required: bool,
    pub web_auth: Arc<WebAuthManager>,
    pub dev_ui_dir: Option<PathBuf>,
}

/// Bind an internal HTTP/WS listener for attached `anix-agent web` proxies.
///
/// - On Unix: binds a `0600` Unix domain socket at `path` and returns `(listener, None)`.
/// - On Windows: binds a loopback TCP listener (`127.0.0.1:0`), writes `"<addr> <token>\n"` to
///   `path` atomically, and returns `(listener, Some(token))` so the internal Axum router enforces
///   token auth on loopback requests.
#[cfg(unix)]
pub fn bind_internal_web_socket(path: &Path) -> io::Result<(InternalWebListener, Option<String>)> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let _ = std::fs::remove_file(path);
    let listener = tokio::net::UnixListener::bind(path)?;
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
    }
    Ok((listener, None))
}

#[cfg(not(unix))]
pub fn bind_internal_web_socket(path: &Path) -> io::Result<(InternalWebListener, Option<String>)> {
    use std::io::Write;

    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let std_listener = std::net::TcpListener::bind(("127.0.0.1", 0))?;
    let addr = std_listener.local_addr()?;
    std_listener.set_nonblocking(true)?;
    let listener = tokio::net::TcpListener::from_std(std_listener)?;

    let token = uuid::Uuid::new_v4().simple().to_string();
    let desc = format!("{addr} {token}\n");
    let tmp = path.with_extension(format!("sock.tmp.{}", std::process::id()));
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    let mut f = workbench_core::platform::open_private_file(&mut opts, &tmp)?;
    f.write_all(desc.as_bytes())?;
    f.flush()?;
    drop(f);
    let _ = std::fs::remove_file(path);
    std::fs::rename(&tmp, path)?;

    Ok((listener, Some(token)))
}

#[cfg(unix)]
async fn connect_internal_web_socket(path: &Path) -> io::Result<(UpstreamStream, Option<String>)> {
    let stream = tokio::net::UnixStream::connect(path).await?;
    Ok((stream, None))
}

#[cfg(not(unix))]
async fn connect_internal_web_socket(path: &Path) -> io::Result<(UpstreamStream, Option<String>)> {
    let (addr, token) = workbench_core::hostclient::read_loopback_descriptor(path)?;
    let stream = tokio::net::TcpStream::connect(&addr).await?;
    let _ = stream.set_nodelay(true);
    Ok((stream, Some(token)))
}

/// Synchronous liveness check for `web.sock` (used by `wait_for_socket_ready`).
pub fn is_web_socket_alive_blocking(path: &Path) -> bool {
    #[cfg(unix)]
    {
        std::os::unix::net::UnixStream::connect(path).is_ok()
    }
    #[cfg(not(unix))]
    {
        let Ok((addr, _)) = workbench_core::hostclient::read_loopback_descriptor(path) else {
            return false;
        };
        std::net::TcpStream::connect(&addr).is_ok()
    }
}

/// Probe whether an internal `web.sock` is actively listening.
pub async fn is_web_socket_alive(path: &Path) -> bool {
    connect_internal_web_socket(path).await.is_ok()
}

fn is_public_auth_path(path: &str) -> bool {
    if let Some(slug) = path.strip_prefix("/api/workflows/hooks/") {
        return !slug.is_empty()
            && slug.len() <= 64
            && !slug.contains('/')
            && !slug.contains("..")
            && slug
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'));
    }
    matches!(
        path,
        "/api/auth/status"
            | "/api/auth/pair/start"
            | "/api/auth/pair/poll"
            | "/api/auth/logout"
            | "/auth/redeem"
    )
}

fn is_local_only_path(path: &str) -> bool {
    path.starts_with("/api/internal/")
        || path == "/api/internal"
        || path == "/api/auth/approve"
        || path == "/api/auth/login-ticket"
        || path.starts_with("/api/hive/register")
        || (path.starts_with("/api/plugins/") && path.ends_with("/reload"))
        // CRITICAL: Never proxy Hive Mesh IPC routes (`/v1/*`, `/join.md`) from public `anix-agent web`
        // onto `host.web.sock` (`LocalIpc` / `VerifiedCaller::LocalAdmin`).
        || path.starts_with("/v1/")
        || path == "/v1"
        || path == "/join.md"
}

fn check_proxy_auth(state: &ProxyState, headers: &HeaderMap) -> Result<(), Response> {
    if !state.auth_required {
        return Ok(());
    }
    // Primary and only human browser auth: `HttpOnly; SameSite=Strict` session cookie.
    if let Some(cookie_hdr) = headers.get(header::COOKIE).and_then(|v| v.to_str().ok())
        && state.web_auth.verify_cookie_header(cookie_hdr).is_some()
    {
        return Ok(());
    }
    let body = serde_json::json!({
        "ok": false,
        "error": "authentication required",
        "auth_mode": "pairing",
    });
    Err((
        StatusCode::UNAUTHORIZED,
        [(header::CONTENT_TYPE, "application/json")],
        serde_json::to_vec(&body).unwrap_or_default(),
    )
        .into_response())
}

fn is_hop_by_hop(name: &HeaderName) -> bool {
    anix_hive::is_hop_by_hop_header(name)
}

pub fn build_proxy_router(state: ProxyState) -> Router {
    Router::new()
        .route("/", get(proxy_ui_index))
        .route("/assets/{*path}", get(proxy_ui_asset))
        .route("/api/auth/status", get(proxy_auth_status))
        .route("/ws", get(ws_proxy_handler))
        .route("/ws/nodes/{node_id}", get(ws_proxy_handler))
        .route("/ws/plugins/{id}/service", get(ws_proxy_handler))
        .route("/ws/plugins/{id}/service/{*path}", get(ws_proxy_handler))
        .route(
            "/ws/nodes/{node_id}/plugins/{id}/service",
            get(ws_proxy_handler),
        )
        .route(
            "/ws/nodes/{node_id}/plugins/{id}/service/{*path}",
            get(ws_proxy_handler),
        )
        .fallback(http_proxy_handler)
        .with_state(state)
        .layer(axum::middleware::from_fn(
            crate::server::gzip_response_middleware,
        ))
}

async fn proxy_auth_status(State(state): State<ProxyState>, headers: HeaderMap) -> Response {
    let auth_required = state.auth_required;
    let authenticated = check_proxy_auth(&state, &headers).is_ok();
    let body = serde_json::json!({
        "ok": true,
        "auth_required": auth_required,
        "authenticated": authenticated,
        "pairing_enabled": true,
        "ui_build": crate::server::embedded_ui_build_id(),
    });
    (
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, "application/json"),
            (header::CACHE_CONTROL, "no-store, no-cache, must-revalidate"),
        ],
        serde_json::to_vec(&body).unwrap_or_default(),
    )
        .into_response()
}

async fn proxy_ui_index(State(state): State<ProxyState>, headers: HeaderMap) -> Response {
    crate::server::serve_ui_index(state.dev_ui_dir.as_deref(), &headers)
}

async fn proxy_ui_asset(
    State(state): State<ProxyState>,
    headers: HeaderMap,
    AxumPath(path): AxumPath<String>,
) -> Response {
    crate::server::serve_ui_asset(state.dev_ui_dir.as_deref(), &path, &headers)
}

fn append_upstream_token_query(path_and_query: &str, upstream_token: Option<&str>) -> String {
    workbench_proto::replace_query_param(path_and_query, "token", upstream_token)
}

async fn ws_proxy_handler(
    State(state): State<ProxyState>,
    headers: HeaderMap,
    uri: Uri,
    ws: WebSocketUpgrade,
) -> Response {
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;

    if let Err(resp) = check_proxy_auth(&state, &headers) {
        return resp;
    }
    let (upstream_stream, upstream_token) = match connect_internal_web_socket(&state.web_sock).await
    {
        Ok(pair) => pair,
        Err(err) => {
            return (
                StatusCode::BAD_GATEWAY,
                format!("host daemon unavailable: {err}"),
            )
                .into_response();
        }
    };
    let is_plugin_ws = uri.path().starts_with("/ws/plugins/") || uri.path().contains("/plugins/");
    let client_gz = !is_plugin_ws
        && uri
            .query()
            .is_some_and(|q| q.split('&').any(|pair| pair == "gz=1" || pair == "gz=true"));
    let path_and_query = uri
        .path_and_query()
        .map(|pq| pq.as_str().to_owned())
        .unwrap_or_else(|| "/ws".to_owned());
    let authed_pq = append_upstream_token_query(&path_and_query, upstream_token.as_deref());
    let target_uri = format!("ws://localhost{authed_pq}");

    if is_plugin_ws {
        let mut ws_req = match target_uri.into_client_request() {
            Ok(r) => r,
            Err(err) => {
                return (
                    StatusCode::BAD_REQUEST,
                    format!("invalid plugin websocket uri: {err}"),
                )
                    .into_response();
            }
        };
        ws_req.headers_mut().insert(
            HeaderName::from_static("x-anix-ingress"),
            HeaderValue::from_static("human"),
        );
        let upstream_ws = match tokio::time::timeout(
            std::time::Duration::from_secs(12),
            tokio_tungstenite::client_async(ws_req, upstream_stream),
        )
        .await
        {
            Ok(Ok((stream, _))) => stream,
            Ok(Err(tokio_tungstenite::tungstenite::Error::Http(resp))) => {
                let status = resp.status();
                let content_type = resp
                    .headers()
                    .get(header::CONTENT_TYPE)
                    .and_then(|v| v.to_str().ok())
                    .map(str::to_owned);
                let body = resp.into_body().unwrap_or_default();
                let mut builder = Response::builder().status(status);
                if let Some(ct) = content_type {
                    builder = builder.header(header::CONTENT_TYPE, ct);
                }
                return builder
                    .body(Body::from(body))
                    .unwrap_or_else(|_| status.into_response());
            }
            Ok(Err(err)) => {
                return (
                    StatusCode::BAD_GATEWAY,
                    format!("plugin websocket handshake failed: {err}"),
                )
                    .into_response();
            }
            Err(_) => {
                return (
                    StatusCode::GATEWAY_TIMEOUT,
                    "plugin websocket handshake timed out",
                )
                    .into_response();
            }
        };
        return ws
            .on_upgrade(move |client_ws| pump_upstream_websocket(client_ws, upstream_ws, false));
    }

    ws.on_upgrade(move |client_ws| {
        bridge_websocket(client_ws, upstream_stream, target_uri, client_gz)
    })
}

async fn bridge_websocket(
    client_ws: WebSocket,
    upstream_stream: UpstreamStream,
    target_uri: String,
    client_gz: bool,
) {
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;

    let Ok(mut ws_req) = target_uri.into_client_request() else {
        return;
    };
    // Authenticated browser WebSocket proxied by `anix-agent web` carries trusted human ingress.
    ws_req.headers_mut().insert(
        HeaderName::from_static("x-anix-ingress"),
        HeaderValue::from_static("human"),
    );
    let Ok((upstream_ws, _)) = tokio_tungstenite::client_async(ws_req, upstream_stream).await
    else {
        return;
    };
    pump_upstream_websocket(client_ws, upstream_ws, client_gz).await;
}

async fn pump_upstream_websocket(
    client_ws: WebSocket,
    upstream_ws: tokio_tungstenite::WebSocketStream<UpstreamStream>,
    client_gz: bool,
) {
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
                TungMsg::Text(t) => crate::server::encode_ws_outgoing(t.to_string(), client_gz),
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
    if path.starts_with("/api/internal/") || path == "/api/internal" {
        return StatusCode::NOT_FOUND.into_response();
    }
    if is_local_only_path(path) {
        return (
            StatusCode::FORBIDDEN,
            [(header::CONTENT_TYPE, "application/json")],
            r#"{"ok":false,"error":"endpoint restricted to local IPC (host.web.sock)"}"#,
        )
            .into_response();
    }
    if req.method() == axum::http::Method::GET
        && !path.starts_with("/api/")
        && !path.starts_with("/plugins/")
        && !path.starts_with("/auth/")
        && !path.starts_with("/v1/")
        && !path.starts_with("/ws")
        && path != "/join.md"
    {
        return crate::server::serve_ui_index(state.dev_ui_dir.as_deref(), req.headers());
    }
    // Default-deny: EVERY non-public path forwarded to `host.web.sock` MUST pass human auth.
    if !is_public_auth_path(path)
        && let Err(resp) = check_proxy_auth(&state, req.headers())
    {
        return resp;
    }

    let (stream, upstream_token) = match connect_internal_web_socket(&state.web_sock).await {
        Ok(pair) => pair,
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
    let authed_pq = append_upstream_token_query(path_and_query, upstream_token.as_deref());
    let Ok(upstream_uri) = authed_pq.parse::<Uri>() else {
        return (StatusCode::BAD_REQUEST, "invalid request uri").into_response();
    };

    let mut out_req = hyper::Request::builder()
        .method(parts.method)
        .uri(upstream_uri);

    if let Some(hdrs) = out_req.headers_mut() {
        for (name, val) in &parts.headers {
            let lower = name.as_str().to_ascii_lowercase();
            if !is_hop_by_hop(name)
                && name != header::HOST
                && name != header::AUTHORIZATION
                && lower != "x-anix-verified-caller"
                && lower != "x-anix-ingress"
                && lower != "x-anix-acl-plugin-access"
                && !lower.starts_with("x-anix-plugin-")
                && lower != "x-anix-caller"
            {
                hdrs.append(name.clone(), val.clone());
            }
        }
        // Browser HTTP requests authenticated by `anix-agent web` carry trusted human ingress.
        hdrs.insert(
            HeaderName::from_static("x-anix-ingress"),
            HeaderValue::from_static("human"),
        );
        if let Some(ref tok) = upstream_token
            && let Ok(val) = HeaderValue::from_str(&format!("Bearer {tok}"))
        {
            hdrs.insert(header::AUTHORIZATION, val);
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

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn internal_web_socket_binds_probes_and_proxies_http_across_platforms() {
        let short = &uuid::Uuid::new_v4().simple().to_string()[..8];
        #[cfg(unix)]
        let dir = PathBuf::from(format!("/tmp/ax-px-{short}"));
        #[cfg(not(unix))]
        let dir = std::env::temp_dir().join(format!("ax-px-{short}"));
        std::fs::create_dir_all(&dir).unwrap();
        let web_sock = dir.join("host.web.sock");

        let (listener, internal_tok) = bind_internal_web_socket(&web_sock).expect("bind internal");
        let expected_tok = internal_tok.clone();
        let upstream = Router::new().route(
            "/api/ping",
            get(move |headers: HeaderMap| {
                let expected = expected_tok.clone();
                async move {
                    if let Some(tok) = expected {
                        let auth = headers
                            .get(header::AUTHORIZATION)
                            .and_then(|v| v.to_str().ok());
                        if auth != Some(&format!("Bearer {tok}")) {
                            return (StatusCode::UNAUTHORIZED, "bad internal token")
                                .into_response();
                        }
                    }
                    (StatusCode::OK, "pong").into_response()
                }
            }),
        );
        let upstream_task = tokio::spawn(async move {
            let _ = axum::serve(listener, upstream).await;
        });

        assert!(is_web_socket_alive(&web_sock).await);
        assert!(is_web_socket_alive_blocking(&web_sock));

        let proxy_listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("bind proxy");
        let proxy_addr = proxy_listener.local_addr().unwrap();
        let proxy_app = build_proxy_router(ProxyState {
            web_sock: web_sock.clone(),
            auth_required: false,
            web_auth: Arc::new(WebAuthManager::open(None)),
            dev_ui_dir: None,
        });
        let proxy_task = tokio::spawn(async move {
            let _ = axum::serve(proxy_listener, proxy_app).await;
        });

        // Hit the proxy over plain HTTP/1.1 and verify it forwards through internal auth cleanly.
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let mut client = tokio::net::TcpStream::connect(proxy_addr)
            .await
            .expect("connect proxy");
        client
            .write_all(b"GET /api/ping HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
            .await
            .unwrap();
        let mut resp = String::new();
        client.read_to_string(&mut resp).await.unwrap();
        assert!(resp.starts_with("HTTP/1.1 200"), "unexpected resp: {resp}");
        assert!(resp.ends_with("pong"), "unexpected body: {resp}");

        // Public proxy must block `/api/internal/*` and Hive Mesh `/v1/*` + `/join.md` endpoints
        // so external HTTP callers can NEVER reach `host.web.sock` (`LocalIpc` / `LocalAdmin`).
        for (req_line, expected_status) in [
            ("POST /api/internal/shutdown HTTP/1.1\r\nHost: localhost\r\nContent-Length: 0\r\nConnection: close\r\n\r\n", "HTTP/1.1 404"),
            ("GET /v1/topology HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n", "HTTP/1.1 403"),
            ("GET /v1/peers HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n", "HTTP/1.1 403"),
            ("POST /v1/envelope HTTP/1.1\r\nHost: localhost\r\nContent-Length: 0\r\nConnection: close\r\n\r\n", "HTTP/1.1 403"),
            ("GET /join.md HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n", "HTTP/1.1 403"),
        ] {
            let mut client2 = tokio::net::TcpStream::connect(proxy_addr)
                .await
                .expect("connect proxy for blocked route");
            client2.write_all(req_line.as_bytes()).await.unwrap();
            let mut resp2 = String::new();
            client2.read_to_string(&mut resp2).await.unwrap();
            assert!(
                resp2.starts_with(expected_status),
                "proxy must reject `{}` with {}, got: {resp2}",
                req_line.lines().next().unwrap_or(""),
                expected_status,
            );
        }

        proxy_task.abort();
        upstream_task.abort();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn proxy_auth_status_reports_unauthenticated_until_paired_cookie_set() {
        let short = &uuid::Uuid::new_v4().simple().to_string()[..8];
        #[cfg(unix)]
        let dir = PathBuf::from(format!("/tmp/ax-pxa-{short}"));
        #[cfg(not(unix))]
        let dir = std::env::temp_dir().join(format!("ax-pxa-{short}"));
        std::fs::create_dir_all(&dir).unwrap();
        let web_sock = dir.join("host.web.sock");
        let sessions_path = dir.join("web_sessions.json");

        let daemon_auth = Arc::new(WebAuthManager::open(Some(sessions_path.clone())));
        let proxy_auth = Arc::new(WebAuthManager::open(Some(sessions_path)));

        // Upstream `host.web.sock` has auth_required=false (just like real `anix-agent daemon`!)
        let (listener, internal_tok) = bind_internal_web_socket(&web_sock).expect("bind web.sock");
        let daemon_auth_start = Arc::clone(&daemon_auth);
        let daemon_auth_poll = Arc::clone(&daemon_auth);
        let tok_ping = internal_tok.clone();
        let upstream = Router::new()
            .route(
                "/api/host",
                get(move |headers: HeaderMap| async move {
                    if let Some(ref expected) = tok_ping {
                        let got = headers
                            .get(header::AUTHORIZATION)
                            .and_then(|v| v.to_str().ok())
                            .and_then(|s| s.strip_prefix("Bearer "));
                        if got != Some(expected.as_str()) {
                            return StatusCode::UNAUTHORIZED.into_response();
                        }
                    }
                    (StatusCode::OK, r#"{"ok":true}"#).into_response()
                }),
            )
            .route(
                "/api/auth/pair/start",
                axum::routing::post(move || {
                    let mgr = Arc::clone(&daemon_auth_start);
                    async move {
                        let ch = mgr.start_pairing("TestBrowser");
                        axum::Json(serde_json::json!({
                            "ok": true,
                            "challenge_id": ch.challenge_id,
                            "code": ch.code,
                        }))
                    }
                }),
            )
            .route(
                "/api/auth/pair/poll",
                get(
                    move |axum::extract::Query(q): axum::extract::Query<
                        std::collections::HashMap<String, String>,
                    >| {
                        let mgr = Arc::clone(&daemon_auth_poll);
                        async move {
                            let id = q.get("id").map(String::as_str).unwrap_or("");
                            let (st, sec) = mgr.poll_pairing(id);
                            let mut resp =
                                axum::Json(serde_json::json!({"ok": true, "status": st}))
                                    .into_response();
                            if let Some(s) = sec {
                                let hdr = WebAuthManager::build_set_cookie_header(&s, false);
                                resp.headers_mut().append(
                                    header::SET_COOKIE,
                                    HeaderValue::from_str(&hdr).unwrap(),
                                );
                            }
                            resp
                        }
                    },
                ),
            );
        let upstream_task = tokio::spawn(async move {
            let _ = axum::serve(listener, upstream).await;
        });

        // Proxy has `auth_required: true` (non-loopback WebUI!)
        let proxy_listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let proxy_addr = proxy_listener.local_addr().unwrap();
        let proxy_app = build_proxy_router(ProxyState {
            web_sock: web_sock.clone(),
            auth_required: true,
            web_auth: proxy_auth,
            dev_ui_dir: None,
        });
        let proxy_task = tokio::spawn(async move {
            let _ = axum::serve(proxy_listener, proxy_app).await;
        });

        async fn http_req(addr: std::net::SocketAddr, raw: &str) -> String {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            let mut s = tokio::net::TcpStream::connect(addr).await.unwrap();
            s.write_all(raw.as_bytes()).await.unwrap();
            let mut out = String::new();
            s.read_to_string(&mut out).await.unwrap();
            out
        }

        // 1. `/api/host` without cookie -> 401; webhook slug path is public-with-secret
        assert!(is_public_auth_path("/api/workflows/hooks/gh-pr"));
        assert!(!is_public_auth_path("/api/workflows/hooks/"));
        assert!(!is_public_auth_path("/api/workflows/hooks/../triggers"));
        assert!(!is_public_auth_path("/api/workflows/hooks/a/b"));
        let r1 = http_req(
            proxy_addr,
            "GET /api/host HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
        )
        .await;
        assert!(r1.starts_with("HTTP/1.1 401"), "got: {r1}");

        // 2. `/api/auth/status` without cookie MUST return authenticated=false (NOT upstream's true!)
        let r2 = http_req(
            proxy_addr,
            "GET /api/auth/status HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
        )
        .await;
        assert!(r2.starts_with("HTTP/1.1 200"), "got: {r2}");
        let body2 = r2.split_once("\r\n\r\n").unwrap().1;
        let v2: serde_json::Value = serde_json::from_str(body2).unwrap();
        assert_eq!(v2["auth_required"], true);
        assert_eq!(v2["authenticated"], false);

        // 3. Start pairing via proxy -> approve locally on daemon -> poll via proxy -> receive Set-Cookie
        let r3 = http_req(
            proxy_addr,
            "POST /api/auth/pair/start HTTP/1.1\r\nHost: localhost\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
        )
        .await;
        let v3: serde_json::Value =
            serde_json::from_str(r3.split_once("\r\n\r\n").unwrap().1).unwrap();
        let ch_id = v3["challenge_id"].as_str().unwrap();
        let code = v3["code"].as_str().unwrap();

        // Approve over TCP proxy MUST be 403 Forbidden!
        let r_forbid = http_req(
            proxy_addr,
            "POST /api/auth/approve HTTP/1.1\r\nHost: localhost\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}",
        )
        .await;
        assert!(r_forbid.starts_with("HTTP/1.1 403"), "got: {r_forbid}");

        // Approve locally on daemon
        daemon_auth.approve_pairing_code(code, None).unwrap();

        // Poll via proxy -> gets Set-Cookie
        let r4 = http_req(
            proxy_addr,
            &format!(
                "GET /api/auth/pair/poll?id={ch_id} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n"
            ),
        )
        .await;
        let cookie_line = r4
            .lines()
            .find(|l| l.to_ascii_lowercase().starts_with("set-cookie:"))
            .expect("missing Set-Cookie header");
        let cookie_pair = cookie_line
            .split_once(':')
            .unwrap()
            .1
            .trim()
            .split(';')
            .next()
            .unwrap();

        // 4. `/api/auth/status` & `/api/host` WITH cookie -> authenticated=true & 200 OK!
        let r5 = http_req(
            proxy_addr,
            &format!(
                "GET /api/auth/status HTTP/1.1\r\nHost: localhost\r\nCookie: {cookie_pair}\r\nConnection: close\r\n\r\n"
            ),
        )
        .await;
        let v5: serde_json::Value =
            serde_json::from_str(r5.split_once("\r\n\r\n").unwrap().1).unwrap();
        assert_eq!(v5["authenticated"], true);

        let r6 = http_req(
            proxy_addr,
            &format!(
                "GET /api/host HTTP/1.1\r\nHost: localhost\r\nCookie: {cookie_pair}\r\nConnection: close\r\n\r\n"
            ),
        )
        .await;
        assert!(r6.starts_with("HTTP/1.1 200"), "got: {r6}");

        proxy_task.abort();
        upstream_task.abort();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
