//! Standalone POSIX Plugin Service for `desktop-view` (v0.2.0).
//!
//! Architecture:
//! - Binds `127.0.0.1:0` (or `ANIX_PLUGIN_HOST:ANIX_PLUGIN_PORT`), emits `{"port": N}` on stdout
//!   as its first line, and serves HTTP discovery (`/info`, `/health`) + multiplexed binary
//!   WebSocket streaming (`/ws` and root `/`) behind `anix-web`'s generic Core Plugin Proxy.
//! - Zero idle burn: capture + hardware video encoder NEVER run when 0 viewers are subscribed,
//!   and stop immediately when the last viewer unsubscribes or disconnects.
//! - Strict security boundary: constant-time verification of `X-Anix-Plugin-Token` on every HTTP
//!   and WS upgrade, plus strict `X-Anix-Plugin-Scopes` enforcement (`view` required for
//!   info/stream; `control` required for any pointer/keyboard input).

mod capture;
mod input;
mod protocol;

use std::collections::HashSet;
use std::io::Write as _;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use axum::Router;
use axum::extract::State;
use axum::extract::ws::{Message as WsMsg, WebSocket, WebSocketUpgrade};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Json, Response};
use axum::routing::get;
use futures_util::{SinkExt, StreamExt};
use tokio::sync::broadcast::error::RecvError;
use tokio::sync::mpsc;

use crate::capture::{CaptureConfig, StreamEvent, StreamHub, StreamSubscription, TargetList};
use crate::input::InputWorker;
use crate::protocol::{
    ClientMessage, CodecChoice, FrameHeader, ServerMessage, StreamTarget, TargetBounds,
    encode_frame_packet,
};

const SERVICE_VERSION: &str = env!("CARGO_PKG_VERSION");

#[derive(Clone)]
struct AppState {
    expected_token: Arc<String>,
    hub: Arc<StreamHub>,
    input: InputWorker,
    skip_initial_enum_for_tests: bool,
}

fn ct_eq(a: &str, b: &str) -> bool {
    let ab = a.as_bytes();
    let bb = b.as_bytes();
    if ab.len() != bb.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in ab.iter().zip(bb.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn verify_token(headers: &HeaderMap, expected: &str) -> Result<(), Response> {
    if expected.is_empty() {
        return Ok(());
    }
    let provided = headers
        .get("x-anix-plugin-token")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    if !ct_eq(provided, expected) {
        return Err((
            StatusCode::UNAUTHORIZED,
            Json(serde_json::json!({
                "ok": false,
                "error": "unauthorized plugin token",
            })),
        )
            .into_response());
    }
    Ok(())
}

fn parse_scopes(headers: &HeaderMap) -> HashSet<String> {
    headers
        .get("x-anix-plugin-scopes")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .split(',')
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty())
        .collect()
}

fn now_epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn permission_hint() -> &'static str {
    if cfg!(target_os = "macos") {
        "Grant Screen Recording permission to anix-agent / Terminal in System Settings → Privacy & Security → Screen Recording."
    } else if cfg!(target_os = "windows") {
        "Ensure an active graphical desktop session is unlocked on this Windows host."
    } else {
        "Ensure an active graphical desktop session (X11/Wayland) is available on this host."
    }
}

async fn handle_root(
    State(state): State<AppState>,
    headers: HeaderMap,
    ws: Result<WebSocketUpgrade, axum::extract::ws::rejection::WebSocketUpgradeRejection>,
) -> Response {
    if let Err(resp) = verify_token(&headers, &state.expected_token) {
        return resp;
    }
    if let Ok(ws) = ws {
        return upgrade_ws_with_scopes(state, headers, ws);
    }
    handle_health_inner(&state)
}

async fn handle_health(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if let Err(resp) = verify_token(&headers, &state.expected_token) {
        return resp;
    }
    handle_health_inner(&state)
}

fn handle_health_inner(state: &AppState) -> Response {
    let (codec, encoder) = capture::default_capabilities();
    Json(serde_json::json!({
        "ok": true,
        "service": "anix-desktop-view",
        "version": SERVICE_VERSION,
        "os": std::env::consts::OS,
        "arch": std::env::consts::ARCH,
        "codec": codec,
        "encoder": encoder,
        "active_streams": state.hub.active_stream_count(),
    }))
    .into_response()
}

async fn handle_info(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if let Err(resp) = verify_token(&headers, &state.expected_token) {
        return resp;
    }
    let scopes = parse_scopes(&headers);
    if !scopes.contains("view") {
        return (
            StatusCode::FORBIDDEN,
            Json(serde_json::json!({
                "ok": false,
                "error": "missing `view` permission scope on host",
            })),
        )
            .into_response();
    }

    let targets_res = if state.skip_initial_enum_for_tests {
        Ok(TargetList {
            displays: Vec::new(),
            windows: Vec::new(),
        })
    } else {
        tokio::task::spawn_blocking(capture::enumerate_targets)
            .await
            .unwrap_or_else(|e| Err(format!("enumeration task failed: {e}")))
    };

    let (codec, encoder) = capture::default_capabilities();
    match targets_res {
        Ok(targets) => {
            let mut granted: Vec<String> = scopes.into_iter().collect();
            granted.sort();
            Json(serde_json::json!({
                "ok": true,
                "version": SERVICE_VERSION,
                "os": std::env::consts::OS,
                "arch": std::env::consts::ARCH,
                "codec": codec,
                "encoder": encoder,
                "granted_scopes": granted,
                "can_control": granted.iter().any(|s| s == "control"),
                "displays": targets.displays,
                "windows": targets.windows,
            }))
            .into_response()
        }
        Err(err) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({
                "ok": false,
                "error": err,
                "hint": permission_hint(),
            })),
        )
            .into_response(),
    }
}

async fn handle_ws(
    State(state): State<AppState>,
    headers: HeaderMap,
    ws: WebSocketUpgrade,
) -> Response {
    if let Err(resp) = verify_token(&headers, &state.expected_token) {
        return resp;
    }
    upgrade_ws_with_scopes(state, headers, ws)
}

fn upgrade_ws_with_scopes(state: AppState, headers: HeaderMap, ws: WebSocketUpgrade) -> Response {
    let scopes = parse_scopes(&headers);
    if !scopes.contains("view") {
        return (
            StatusCode::FORBIDDEN,
            Json(serde_json::json!({
                "ok": false,
                "error": "missing `view` permission scope on host",
            })),
        )
            .into_response();
    }
    let mut granted: Vec<String> = scopes.into_iter().collect();
    granted.sort();
    let can_control = granted.iter().any(|s| s == "control");

    ws.on_upgrade(move |socket| run_ws_session(socket, state, granted, can_control))
}

async fn send_json(
    tx: &mut futures_util::stream::SplitSink<WebSocket, WsMsg>,
    msg: &ServerMessage,
) -> bool {
    match serde_json::to_string(msg) {
        Ok(text) => tx.send(WsMsg::Text(text.into())).await.is_ok(),
        Err(_) => true,
    }
}

async fn run_ws_session(
    socket: WebSocket,
    state: AppState,
    granted_scopes: Vec<String>,
    can_control: bool,
) {
    let (mut ws_tx, mut ws_rx) = socket.split();

    let (default_codec, default_encoder) = capture::default_capabilities();
    let initial_targets = if state.skip_initial_enum_for_tests {
        TargetList {
            displays: Vec::new(),
            windows: Vec::new(),
        }
    } else {
        tokio::task::spawn_blocking(capture::enumerate_targets)
            .await
            .ok()
            .and_then(Result::ok)
            .unwrap_or(TargetList {
                displays: Vec::new(),
                windows: Vec::new(),
            })
    };

    let hello = ServerMessage::Hello {
        version: SERVICE_VERSION,
        os: std::env::consts::OS,
        arch: std::env::consts::ARCH,
        can_control,
        granted_scopes,
        codec: default_codec,
        encoder: default_encoder,
        displays: initial_targets.displays.clone(),
        windows: initial_targets.windows.clone(),
    };
    if !send_json(&mut ws_tx, &hello).await {
        return;
    }

    let mut cached_targets = initial_targets;
    let mut active_sub: Option<StreamSubscription> = None;
    let mut active_target = StreamTarget::default();
    let mut announced_dims: (u16, u16) = (0, 0);
    let mut announced_avc: Option<String> = None;
    let mut announced_codec: Option<CodecChoice> = None;
    let mut announced_encoder: &'static str = default_encoder;
    let mut waiting_for_keyframe = false;
    let mut frame_seq: u32 = 0;

    // Receive input-worker runtime errors without blocking anything.
    let (input_err_tx, mut input_err_rx) = mpsc::unbounded_channel::<String>();
    let _session_err_tx = input_err_tx; // reserved if per-session input feedback is wired

    loop {
        tokio::select! {
            biased;

            // 1. Always prioritize incoming control / input / ping messages over video frames.
            maybe_msg = ws_rx.next() => {
                let Some(Ok(msg)) = maybe_msg else {
                    break;
                };
                match msg {
                    WsMsg::Text(text) => {
                        let parsed: Result<ClientMessage, _> = serde_json::from_str(&text);
                        match parsed {
                            Ok(ClientMessage::Ping { t }) => {
                                let encode_us = active_sub.as_ref().map(StreamSubscription::last_encode_us);
                                let pong = ServerMessage::Pong {
                                    t,
                                    server_ms: now_epoch_ms(),
                                    encode_us,
                                };
                                if !send_json(&mut ws_tx, &pong).await {
                                    break;
                                }
                            }
                            Ok(ClientMessage::Keyframe) => {
                                if let Some(ref sub) = active_sub {
                                    sub.request_keyframe();
                                }
                            }
                            Ok(ClientMessage::RefreshTargets) => {
                                match tokio::task::spawn_blocking(capture::enumerate_targets).await {
                                    Ok(Ok(list)) => {
                                        cached_targets = list.clone();
                                        let resp = ServerMessage::Targets {
                                            displays: list.displays,
                                            windows: list.windows,
                                        };
                                        if !send_json(&mut ws_tx, &resp).await {
                                            break;
                                        }
                                    }
                                    Ok(Err(err)) => {
                                        let notice = ServerMessage::Error {
                                            code: "enumerate_failed".to_owned(),
                                            message: err,
                                        };
                                        if !send_json(&mut ws_tx, &notice).await {
                                            break;
                                        }
                                    }
                                    Err(err) => {
                                        let notice = ServerMessage::Error {
                                            code: "enumerate_failed".to_owned(),
                                            message: err.to_string(),
                                        };
                                        if !send_json(&mut ws_tx, &notice).await {
                                            break;
                                        }
                                    }
                                }
                            }
                            Ok(ClientMessage::Unsubscribe) => {
                                // Dropping `active_sub` immediately stops capture if 0 viewers remain.
                                active_sub = None;
                                waiting_for_keyframe = false;
                            }
                            Ok(ClientMessage::Subscribe { target, max_w, fps, bitrate_kbps, codec }) => {
                                // Drop previous subscription first so target switches tear down cleanly.
                                active_sub = None;

                                if !state.skip_initial_enum_for_tests
                                    && let Ok(Ok(fresh)) = tokio::task::spawn_blocking(capture::enumerate_targets).await
                                {
                                    cached_targets = fresh;
                                }

                                let cfg = CaptureConfig::normalized(
                                    target.clone(),
                                    max_w,
                                    fps,
                                    bitrate_kbps,
                                    codec,
                                );
                                let hub = Arc::clone(&state.hub);
                                let sub_res = tokio::task::spawn_blocking(move || hub.subscribe(cfg)).await;
                                match sub_res {
                                    Ok(Ok(sub)) => {
                                        let actual_codec = sub.codec();
                                        let actual_encoder = sub.encoder_name();
                                        let dims = sub.initial_dimensions();
                                        let bounds = sub.current_bounds();
                                        let avc_codec = sub.last_avc_codec();

                                        active_target = target.clone();
                                        announced_dims = dims;
                                        announced_avc = avc_codec.clone();
                                        announced_codec = Some(actual_codec);
                                        announced_encoder = actual_encoder;
                                        waiting_for_keyframe = actual_codec == CodecChoice::H264;
                                        active_sub = Some(sub);

                                        let meta = ServerMessage::Stream {
                                            codec: actual_codec.as_str(),
                                            encoder: actual_encoder,
                                            avc_codec,
                                            width: dims.0,
                                            height: dims.1,
                                            target,
                                            target_bounds: bounds,
                                            can_control,
                                            displays: cached_targets.displays.clone(),
                                            windows: cached_targets.windows.clone(),
                                        };
                                        if !send_json(&mut ws_tx, &meta).await {
                                            break;
                                        }
                                    }
                                    Ok(Err(err)) => {
                                        let notice = ServerMessage::Error {
                                            code: "subscribe_failed".to_owned(),
                                            message: err,
                                        };
                                        if !send_json(&mut ws_tx, &notice).await {
                                            break;
                                        }
                                    }
                                    Err(err) => {
                                        let notice = ServerMessage::Error {
                                            code: "subscribe_failed".to_owned(),
                                            message: err.to_string(),
                                        };
                                        if !send_json(&mut ws_tx, &notice).await {
                                            break;
                                        }
                                    }
                                }
                            }
                            Ok(ClientMessage::Input(payload)) => {
                                if !can_control {
                                    let notice = ServerMessage::Error {
                                        code: "forbidden".to_owned(),
                                        message: "host has not granted `control` scope for desktop-view (currently view-only)".to_owned(),
                                    };
                                    if !send_json(&mut ws_tx, &notice).await {
                                        break;
                                    }
                                    continue;
                                }
                                let bounds = resolve_active_bounds(
                                    active_sub.as_ref(),
                                    &active_target,
                                    &cached_targets,
                                );
                                if let Err(err) = state.input.submit(bounds, payload) {
                                    let notice = ServerMessage::Error {
                                        code: "invalid_input".to_owned(),
                                        message: err,
                                    };
                                    if !send_json(&mut ws_tx, &notice).await {
                                        break;
                                    }
                                }
                            }
                            Err(err) => {
                                let notice = ServerMessage::Error {
                                    code: "bad_message".to_owned(),
                                    message: format!("invalid control JSON: {err}"),
                                };
                                if !send_json(&mut ws_tx, &notice).await {
                                    break;
                                }
                            }
                        }
                    }
                    WsMsg::Ping(data) => {
                        if ws_tx.send(WsMsg::Pong(data)).await.is_err() {
                            break;
                        }
                    }
                    WsMsg::Close(_) => break,
                    WsMsg::Binary(_) | WsMsg::Pong(_) => {}
                }
            }

            // 2. Forward video frames from the active subscription (only active when subscribed!).
            ev = async {
                match active_sub.as_mut() {
                    Some(sub) => Some(sub.rx.recv().await),
                    None => std::future::pending().await,
                }
            } => {
                let Some(recv_res) = ev else { continue; };
                match recv_res {
                    Ok(StreamEvent::Frame(frame)) => {
                        let is_h264 = frame.codec == CodecChoice::H264;
                        if is_h264 && waiting_for_keyframe && !frame.is_keyframe {
                            // Drop delta frames until the next clean IDR arrives.
                            continue;
                        }
                        if frame.is_keyframe {
                            waiting_for_keyframe = false;
                        }

                        // Announce updated stream metadata whenever resolution, codec, encoder,
                        // or parsed SPS avc1 string changes (e.g. first IDR or window resize).
                        let dims = (frame.width, frame.height);
                        let avc_changed = frame.avc_codec.is_some() && frame.avc_codec != announced_avc;
                        let codec_changed = announced_codec != Some(frame.codec) || announced_encoder != frame.encoder;
                        if dims != announced_dims || avc_changed || codec_changed {
                            announced_dims = dims;
                            if frame.avc_codec.is_some() {
                                announced_avc = frame.avc_codec.clone();
                            }
                            announced_codec = Some(frame.codec);
                            announced_encoder = frame.encoder;

                            let meta = ServerMessage::Stream {
                                codec: frame.codec.as_str(),
                                encoder: frame.encoder,
                                avc_codec: announced_avc.clone(),
                                width: frame.width,
                                height: frame.height,
                                target: active_target.clone(),
                                target_bounds: frame.target_bounds,
                                can_control,
                                displays: cached_targets.displays.clone(),
                                windows: cached_targets.windows.clone(),
                            };
                            if !send_json(&mut ws_tx, &meta).await {
                                break;
                            }
                        }

                        frame_seq = frame_seq.wrapping_add(1);
                        let hdr = FrameHeader::new(
                            frame.is_keyframe,
                            is_h264,
                            frame_seq,
                            frame.timestamp_us,
                            frame.width,
                            frame.height,
                        );
                        let pkt = encode_frame_packet(&hdr, &frame.data);
                        if ws_tx.send(WsMsg::Binary(pkt)).await.is_err() {
                            break;
                        }
                    }
                    Ok(StreamEvent::Error(err_msg)) => {
                        let notice = ServerMessage::Error {
                            code: "stream_error".to_owned(),
                            message: err_msg,
                        };
                        if !send_json(&mut ws_tx, &notice).await {
                            break;
                        }
                    }
                    Err(RecvError::Lagged(_)) => {
                        // Slow client congestion recovery: discard stale delta backlog and request
                        // a fresh IDR keyframe so latency stays bounded near zero.
                        if announced_codec == Some(CodecChoice::H264) {
                            waiting_for_keyframe = true;
                            if let Some(ref sub) = active_sub {
                                sub.request_keyframe();
                            }
                        }
                    }
                    Err(RecvError::Closed) => {
                        active_sub = None;
                    }
                }
            }

            Some(err_msg) = input_err_rx.recv() => {
                let notice = ServerMessage::Error {
                    code: "input_error".to_owned(),
                    message: err_msg,
                };
                if !send_json(&mut ws_tx, &notice).await {
                    break;
                }
            }
        }
    }

    // Explicit drop guarantees capture stops immediately on disconnect if last viewer.
    drop(active_sub);
}

fn resolve_active_bounds(
    sub: Option<&StreamSubscription>,
    target: &StreamTarget,
    cached: &TargetList,
) -> Option<TargetBounds> {
    if let Some(s) = sub {
        let b = s.current_bounds();
        if b.width > 0 && b.height > 0 {
            return Some(b);
        }
    }
    match target {
        StreamTarget::Display { index } => cached
            .displays
            .get(*index)
            .or_else(|| cached.displays.first())
            .map(|d| d.bounds()),
        StreamTarget::Window { id } => cached
            .windows
            .iter()
            .find(|w| w.id == *id)
            .map(|w| w.bounds()),
    }
}

fn build_router(state: AppState) -> Router {
    Router::new()
        .route("/", get(handle_root))
        .route("/health", get(handle_health))
        .route("/info", get(handle_info))
        .route("/ws", get(handle_ws))
        .with_state(state)
}

#[tokio::main]
async fn main() {
    let host = std::env::var("ANIX_PLUGIN_HOST").unwrap_or_else(|_| "127.0.0.1".to_owned());
    let port = std::env::var("ANIX_PLUGIN_PORT").unwrap_or_else(|_| "0".to_owned());
    let token = std::env::var("ANIX_PLUGIN_TOKEN").unwrap_or_default();

    let bind_addr = format!("{host}:{port}");
    let listener = match tokio::net::TcpListener::bind(&bind_addr).await {
        Ok(l) => l,
        Err(err) => {
            eprintln!("anix-desktop-view: bind `{bind_addr}` failed: {err}");
            std::process::exit(1);
        }
    };
    let bound_port = match listener.local_addr() {
        Ok(addr) => addr.port(),
        Err(err) => {
            eprintln!("anix-desktop-view: failed reading bound port: {err}");
            std::process::exit(1);
        }
    };

    let state = AppState {
        expected_token: Arc::new(token),
        hub: StreamHub::new(),
        input: InputWorker::spawn(None),
        skip_initial_enum_for_tests: false,
    };
    let app = build_router(state);

    // Emit readiness handshake on stdout (first line) for `anix-web` PluginServiceManager.
    println!("{}", serde_json::json!({ "port": bound_port }));
    let _ = std::io::stdout().flush();

    if let Err(err) = axum::serve(listener, app).await {
        eprintln!("anix-desktop-view: server error: {err}");
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio_tungstenite::tungstenite::Message as TungMsg;
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;
    use tokio_tungstenite::tungstenite::http::{HeaderName, HeaderValue};

    async fn spawn_test_server(token: &str) -> (u16, Arc<StreamHub>, tokio::task::JoinHandle<()>) {
        let hub = StreamHub::new();
        let state = AppState {
            expected_token: Arc::new(token.to_owned()),
            hub: Arc::clone(&hub),
            input: InputWorker::spawn(None),
            skip_initial_enum_for_tests: true,
        };
        let app = build_router(state);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let task = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        (port, hub, task)
    }

    fn ws_req(
        port: u16,
        path: &str,
        token: &str,
        scopes: &str,
    ) -> tokio_tungstenite::tungstenite::http::Request<()> {
        let mut req = format!("ws://127.0.0.1:{port}{path}")
            .into_client_request()
            .unwrap();
        req.headers_mut().insert(
            HeaderName::from_static("x-anix-plugin-token"),
            HeaderValue::from_str(token).unwrap(),
        );
        req.headers_mut().insert(
            HeaderName::from_static("x-anix-plugin-scopes"),
            HeaderValue::from_str(scopes).unwrap(),
        );
        req
    }

    #[tokio::test]
    async fn ws_rejects_bad_token_and_missing_view_scope() {
        let (port, _hub, task) = spawn_test_server("secret-xyz").await;

        // Wrong token -> 401
        let err = tokio_tungstenite::connect_async(ws_req(port, "/ws", "wrong", "view"))
            .await
            .expect_err("wrong token must be rejected");
        match err {
            tokio_tungstenite::tungstenite::Error::Http(resp) => {
                assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
            }
            other => panic!("expected HTTP 401, got {other:?}"),
        }

        // Valid token, missing `view` scope -> 403
        let err = tokio_tungstenite::connect_async(ws_req(port, "/ws", "secret-xyz", "control"))
            .await
            .expect_err("missing view scope must be rejected");
        match err {
            tokio_tungstenite::tungstenite::Error::Http(resp) => {
                assert_eq!(resp.status(), StatusCode::FORBIDDEN);
            }
            other => panic!("expected HTTP 403, got {other:?}"),
        }

        task.abort();
    }

    #[tokio::test]
    async fn view_only_ws_rejects_all_input_and_preserves_zero_idle_burn() {
        let (port, hub, task) = spawn_test_server("secret-view-only").await;

        // Connect to root `/` WS upgrade path (verifies both `/` and `/ws` work).
        let (mut ws, _) =
            tokio_tungstenite::connect_async(ws_req(port, "/", "secret-view-only", "view"))
                .await
                .expect("view-only ws connect");

        // 1. Hello reports can_control=false and zero active capture streams.
        let first = ws.next().await.unwrap().unwrap();
        let TungMsg::Text(hello_txt) = first else {
            panic!("expected hello JSON, got {first:?}");
        };
        let hello: serde_json::Value = serde_json::from_str(&hello_txt).unwrap();
        assert_eq!(hello["type"], "hello");
        assert_eq!(hello["can_control"], false);
        assert_eq!(hub.active_stream_count(), 0);

        // 2. Ping/pong works cleanly.
        ws.send(TungMsg::Text(r#"{"type":"ping","t":123456}"#.into()))
            .await
            .unwrap();
        let pong_msg = ws.next().await.unwrap().unwrap();
        let TungMsg::Text(pong_txt) = pong_msg else {
            panic!("expected pong JSON, got {pong_msg:?}");
        };
        let pong: serde_json::Value = serde_json::from_str(&pong_txt).unwrap();
        assert_eq!(pong["type"], "pong");
        assert_eq!(pong["t"], 123456);
        assert!(pong["server_ms"].as_u64().unwrap_or(0) > 0);

        // 3. Every input kind is strictly rejected on a view-only socket!
        for input_json in [
            r#"{"type":"input","kind":"move","x":0.5,"y":0.5}"#,
            r#"{"type":"input","kind":"click","x":0.5,"y":0.5,"button":"left"}"#,
            r#"{"type":"input","kind":"wheel","x":0.5,"y":0.5,"dy":2}"#,
            r#"{"type":"input","kind":"key","key":"Enter"}"#,
            r#"{"type":"input","kind":"text","text":"hello"}"#,
        ] {
            ws.send(TungMsg::Text(input_json.into())).await.unwrap();
            let resp = ws.next().await.unwrap().unwrap();
            let TungMsg::Text(err_txt) = resp else {
                panic!("expected forbidden error JSON, got {resp:?}");
            };
            let err_val: serde_json::Value = serde_json::from_str(&err_txt).unwrap();
            assert_eq!(err_val["type"], "error");
            assert_eq!(err_val["code"], "forbidden");
        }

        assert_eq!(hub.active_stream_count(), 0);
        let _ = ws.close(None).await;
        task.abort();
    }
}
