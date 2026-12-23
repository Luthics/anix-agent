//! Standalone POSIX Plugin Service for `desktop-view` (v0.0.1).
//!
//! Architecture:
//! - Binds `127.0.0.1:0` (or `ANIX_PLUGIN_HOST:ANIX_PLUGIN_PORT`), emits `{"port": N}` on stdout
//!   as its first line, and serves HTTP discovery (`/info`, `/health`) + multiplexed binary
//!   WebSocket streaming & WebRTC UDP signaling (`/ws` and root `/`) behind `anix-web`'s generic
//!   Core Plugin Proxy.
//! - 1-Hop Direct WebRTC UDP (`str0m` pure Rust) signaled over `/ws`, with seamless automatic
//!   fallback to WebCodecs-over-WS when UDP is blocked.
//! - Zero idle burn: capture + hardware video encoder + WebRTC UDP sockets NEVER run when 0
//!   viewers are connected, and tear down immediately when `/ws` disconnects or permissions revoke.
//! - Strict security boundary: constant-time verification of `X-Anix-Plugin-Token` on every HTTP
//!   and WS upgrade, plus strict `X-Anix-Plugin-Scopes` enforcement (`view` required for
//!   info/stream; `control` required for any pointer/keyboard input on BOTH WS and WebRTC DC).

mod capture;
mod input;
mod protocol;
mod rtc;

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
use crate::rtc::RtcSessionHandle;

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
        "Grant BOTH Screen Recording (for live video) and Accessibility (for mouse/keyboard control) to anix-agent / Terminal in System Settings → Privacy & Security, then relaunch."
    } else if cfg!(target_os = "windows") {
        "Ensure an active graphical desktop session is unlocked on this Windows host."
    } else {
        "Ensure an active graphical desktop session (X11/Wayland) is available on this host."
    }
}

fn structured_capture_error_body(
    err: &str,
    granted: &[String],
    codec: &'static str,
    encoder: &'static str,
) -> serde_json::Value {
    let lower = err.to_ascii_lowercase();
    let is_tcc = cfg!(target_os = "macos")
        && (lower.contains("declined")
            || lower.contains("permission")
            || lower.contains("tcc")
            || lower.contains("screen")
            || lower.contains("authorized")
            || lower.contains("shareable"));
    let code = if is_tcc {
        "tcc_denied"
    } else {
        "capture_unavailable"
    };
    let mut body = serde_json::json!({
        "ok": false,
        "code": code,
        "version": SERVICE_VERSION,
        "os": std::env::consts::OS,
        "arch": std::env::consts::ARCH,
        "codec": codec,
        "encoder": encoder,
        "granted_scopes": granted,
        "can_control": granted.iter().any(|s| s == "control"),
        "error": err,
        "hint": permission_hint(),
    });
    if cfg!(target_os = "macos") {
        body["tcc"] = serde_json::json!({
            "screen_recording": "System Settings → Privacy & Security → Screen & System Audio Recording → enable anix-agent / Terminal",
            "accessibility": "System Settings → Privacy & Security → Accessibility → enable anix-agent / Terminal (required for remote mouse/keyboard control)",
        });
    }
    body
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
    let mut granted: Vec<String> = scopes.into_iter().collect();
    granted.sort();
    match targets_res {
        Ok(targets) => Json(serde_json::json!({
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
        .into_response(),
        Err(err) => {
            // Return clean structured JSON (200 with ok=false) so reverse proxies preserve
            // actionable macOS TCC (Screen Recording + Accessibility) guidance without 500 wrapping.
            Json(structured_capture_error_body(
                &err, &granted, codec, encoder,
            ))
            .into_response()
        }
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
    let mut active_rtc: Option<RtcSessionHandle> = None;
    let mut active_target = StreamTarget::default();
    let mut announced_dims: (u16, u16) = (0, 0);
    let mut announced_avc: Option<String> = None;
    let mut announced_codec: Option<CodecChoice> = None;
    let mut announced_encoder: &'static str = default_encoder;
    let mut waiting_for_keyframe = false;
    let mut frame_seq: u32 = 0;

    // Receive WebRTC signaling / state messages and rate-limited OS input worker errors.
    let (rtc_sig_tx, mut rtc_sig_rx) = mpsc::unbounded_channel::<ServerMessage>();
    let mut input_err_rx = state.input.subscribe_errors();

    loop {
        tokio::select! {
            biased;

            // 1. Always prioritize incoming control / signaling / input / ping messages.
            maybe_msg = ws_rx.next() => {
                let Some(Ok(msg)) = maybe_msg else {
                    break;
                };
                match msg {
                    WsMsg::Text(text) => {
                        let parsed: Result<ClientMessage, _> = serde_json::from_str(&text);
                        match parsed {
                            Ok(ClientMessage::Ping { t }) => {
                                let encode_us = active_sub
                                    .as_ref()
                                    .map(StreamSubscription::last_encode_us)
                                    .or_else(|| active_rtc.as_ref().and_then(RtcSessionHandle::last_encode_us));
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
                                if let Some(ref rtc) = active_rtc {
                                    rtc.request_keyframe();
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
                                // Dropping `active_sub` immediately stops WS video path (zero duplicate
                                // bandwidth when WebRTC is active, zero idle burn when paused!).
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
                            Ok(ClientMessage::RtcOffer { sdp, target, max_w, fps, bitrate_kbps }) => {
                                // Tear down any previous RTC session cleanly before negotiating a new one.
                                active_rtc = None;
                                active_target = target.clone();
                                let cfg = CaptureConfig::normalized(
                                    target,
                                    max_w,
                                    fps,
                                    bitrate_kbps,
                                    CodecChoice::H264,
                                );
                                match rtc::start_rtc_session(
                                    sdp,
                                    cfg,
                                    Arc::clone(&state.hub),
                                    state.input.clone(),
                                    can_control,
                                    cached_targets.clone(),
                                    rtc_sig_tx.clone(),
                                    None,
                                )
                                .await
                                {
                                    Ok((answer_sdp, handle)) => {
                                        active_rtc = Some(handle);
                                        let answer_msg = ServerMessage::RtcAnswer { sdp: answer_sdp };
                                        if !send_json(&mut ws_tx, &answer_msg).await {
                                            break;
                                        }
                                    }
                                    Err(err) => {
                                        eprintln!("[anix-desktop-view] rtc_offer fallback to WS: {err}");
                                        // Clean seamless fallback to WS WebCodecs/JPEG without scary toast.
                                        let state_msg = ServerMessage::RtcState {
                                            connected: false,
                                            mode: "ws_webcodecs",
                                        };
                                        if !send_json(&mut ws_tx, &state_msg).await {
                                            break;
                                        }
                                    }
                                }
                            }
                            Ok(ClientMessage::RtcCandidate { candidate, .. }) => {
                                if let Some(ref rtc) = active_rtc {
                                    rtc.add_remote_candidate(candidate);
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

            // 2. Forward video frames & cursor events from the active WS subscription.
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
                    Ok(StreamEvent::Cursor(cursor)) => {
                        let msg = ServerMessage::Cursor {
                            visible: cursor.visible,
                            x: cursor.x,
                            y: cursor.y,
                            shape: cursor.shape,
                        };
                        if !send_json(&mut ws_tx, &msg).await {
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

            // 3. Forward WebRTC session state / stream metadata notices over WS.
            Some(sig_msg) = rtc_sig_rx.recv() => {
                if !send_json(&mut ws_tx, &sig_msg).await {
                    break;
                }
            }

            // 4. Surface rate-limited OS input execution errors (never silent!).
            err_res = input_err_rx.recv() => {
                match err_res {
                    Ok(err_msg) => {
                        let notice = ServerMessage::Error {
                            code: "input_error".to_owned(),
                            message: err_msg,
                        };
                        if !send_json(&mut ws_tx, &notice).await {
                            break;
                        }
                    }
                    Err(RecvError::Lagged(_)) => {}
                    Err(RecvError::Closed) => {}
                }
            }
        }
    }

    // Explicit drop guarantees WebRTC UDP sockets & capture stop IMMEDIATELY on disconnect!
    drop(active_rtc);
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
    // Enable Windows Per-Monitor DPI Awareness V2 BEFORE any DXGI / DWM / SendInput call.
    input::init_dpi_awareness();
    // Initialize pure-Rust WebRTC crypto provider once at startup.
    rtc::ensure_crypto_init();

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
        input: InputWorker::spawn(),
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
            input: InputWorker::spawn(),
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

    /// Live hardware benchmark against the compiled release binary (`target/release/anix-desktop-view`).
    /// Run manually on a graphical desktop host:
    /// `cargo test live_release_binary_benchmark -- --ignored --nocapture`
    #[tokio::test]
    #[ignore = "live GPU + WebRTC benchmark against compiled release binary"]
    async fn live_release_binary_benchmark() {
        use std::io::{BufRead, BufReader};
        use std::net::{IpAddr, Ipv4Addr, SocketAddr};
        use std::process::{Command, Stdio};
        use std::time::{Duration, Instant};

        use str0m::change::SdpAnswer;
        use str0m::channel::{ChannelConfig, Reliability};
        use str0m::format::Codec;
        use str0m::media::{Direction, MediaKind};
        use str0m::net::{DatagramRecv, Protocol, Receive};
        use str0m::{Candidate, Event, Input, Output, Rtc};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::UdpSocket;

        rtc::ensure_crypto_init();

        let bin_name = if cfg!(windows) {
            "anix-desktop-view.exe"
        } else {
            "anix-desktop-view"
        };
        let bin_path = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("target")
            .join("release")
            .join(bin_name);
        assert!(
            bin_path.exists(),
            "release binary missing at {} (run `cargo build --release` first)",
            bin_path.display()
        );

        let token = "bench-token-v030";
        let mut child = Command::new(&bin_path)
            .env("ANIX_PLUGIN_TOKEN", token)
            .env("ANIX_PLUGIN_HOST", "127.0.0.1")
            .env("ANIX_PLUGIN_PORT", "0")
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .expect("spawn release anix-desktop-view");

        let stdout = child.stdout.take().unwrap();
        let mut line = String::new();
        BufReader::new(stdout).read_line(&mut line).unwrap();
        let ready: serde_json::Value = serde_json::from_str(line.trim()).expect("ready json");
        let port = ready["port"].as_u64().expect("bound port") as u16;
        eprintln!("[BENCH] spawned release binary on 127.0.0.1:{port}");

        // Helper to query /health over raw TCP HTTP/1.1.
        async fn fetch_health(port: u16, token: &str) -> serde_json::Value {
            let mut s = tokio::net::TcpStream::connect(("127.0.0.1", port))
                .await
                .unwrap();
            let req = format!(
                "GET /health HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nX-Anix-Plugin-Token: {token}\r\nConnection: close\r\n\r\n"
            );
            s.write_all(req.as_bytes()).await.unwrap();
            let mut resp = Vec::new();
            s.read_to_end(&mut resp).await.unwrap();
            let text = String::from_utf8_lossy(&resp);
            let body = text.split("\r\n\r\n").nth(1).unwrap_or("{}");
            serde_json::from_str(body).expect("parse /health json")
        }

        // Phase 1: WS H.264 GPU zero-copy throughput, encode_us latency, and cursor event check.
        let (mut ws, _) =
            tokio_tungstenite::connect_async(ws_req(port, "/ws", token, "view,control"))
                .await
                .expect("connect benchmark ws");

        let _hello = ws.next().await.unwrap().unwrap();
        ws.send(TungMsg::Text(
            r#"{"type":"subscribe","target":{"kind":"display","index":0},"max_w":1920,"fps":60,"bitrate_kbps":6000,"codec":"h264"}"#
                .into(),
        ))
        .await
        .unwrap();

        let mut encoder_seen = String::new();
        let mut ws_frames = 0u64;
        let mut ws_bytes = 0u64;
        let mut ws_cursors = 0u64;
        let mut encode_samples_us: Vec<u64> = Vec::new();
        let mut ws_first_frame_at: Option<Instant> = None;
        let mut ws_last_frame_at: Option<Instant> = None;

        let bench_start = Instant::now();
        let mut last_ping = Instant::now();
        let mut move_step = 0u32;
        let bench_dur = Duration::from_secs(3);

        while bench_start.elapsed() < bench_dur {
            if last_ping.elapsed() >= Duration::from_millis(80) {
                last_ping = Instant::now();
                let _ = ws
                    .send(TungMsg::Text(
                        format!(r#"{{"type":"ping","t":{}}}"#, now_epoch_ms()).into(),
                    ))
                    .await;
                // Gentle synthetic cursor oscillation inside [0.45, 0.55] to trigger DXGI cursor events.
                let nx = 0.45 + ((move_step % 20) as f64) * 0.005;
                let ny = 0.45 + (((move_step + 7) % 20) as f64) * 0.005;
                move_step += 1;
                let _ = ws
                    .send(TungMsg::Text(
                        format!(r#"{{"type":"input","kind":"move","x":{nx:.4},"y":{ny:.4}}}"#)
                            .into(),
                    ))
                    .await;
            }
            match tokio::time::timeout(Duration::from_millis(25), ws.next()).await {
                Ok(Some(Ok(TungMsg::Binary(bin)))) => {
                    let now = Instant::now();
                    if ws_first_frame_at.is_none() {
                        ws_first_frame_at = Some(now);
                    }
                    ws_last_frame_at = Some(now);
                    ws_frames += 1;
                    ws_bytes += bin.len() as u64;
                }
                Ok(Some(Ok(TungMsg::Text(txt)))) => {
                    if let Ok(v) = serde_json::from_str::<serde_json::Value>(&txt) {
                        match v["type"].as_str().unwrap_or("") {
                            "stream" => {
                                if let Some(enc) = v["encoder"].as_str() {
                                    encoder_seen = enc.to_owned();
                                }
                            }
                            "pong" => {
                                if let Some(us) = v["encode_us"].as_u64()
                                    && us > 0
                                {
                                    encode_samples_us.push(us);
                                }
                            }
                            "cursor" => {
                                ws_cursors += 1;
                            }
                            _ => {}
                        }
                    }
                }
                _ => {}
            }
        }
        let ws_span = match (ws_first_frame_at, ws_last_frame_at) {
            (Some(a), Some(b)) if b > a => b.duration_since(a).as_secs_f64(),
            _ => bench_start.elapsed().as_secs_f64(),
        };
        let ws_fps = ws_frames.saturating_sub(1) as f64 / ws_span.max(0.1);
        let avg_enc_ms = if encode_samples_us.is_empty() {
            0.0
        } else {
            encode_samples_us.iter().sum::<u64>() as f64 / encode_samples_us.len() as f64 / 1000.0
        };
        let min_enc_ms = encode_samples_us.iter().copied().min().unwrap_or(0) as f64 / 1000.0;
        let max_enc_ms = encode_samples_us.iter().copied().max().unwrap_or(0) as f64 / 1000.0;
        eprintln!(
            "[BENCH-WS] encoder={encoder_seen} frames={ws_frames} ({ws_fps:.1} steady fps over {ws_span:.2}s) bytes={ws_bytes} avg_encode={avg_enc_ms:.2}ms (min={min_enc_ms:.2}ms max={max_enc_ms:.2}ms n={}) cursors={ws_cursors}",
            encode_samples_us.len()
        );

        // Unsubscribe WS video path, then run Phase 2: Real Loopback WebRTC UDP + DataChannel!
        ws.send(TungMsg::Text(r#"{"type":"unsubscribe"}"#.into()))
            .await
            .unwrap();

        let client_sock = Arc::new(
            UdpSocket::bind(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0))
                .await
                .unwrap(),
        );
        let client_addr = client_sock.local_addr().unwrap();
        let mut client_rtc = Rtc::builder()
            .set_ice_lite(false)
            .clear_codecs()
            .enable_h264(true)
            .build(Instant::now());
        client_rtc.add_local_candidate(Candidate::host(client_addr, "udp").unwrap());

        let mut offer_api = client_rtc.sdp_api();
        let _vid_mid = offer_api.add_media(MediaKind::Video, Direction::RecvOnly, None, None, None);
        let ctrl_cid = offer_api.add_channel("anix-ctrl".to_owned());
        let hover_cid = offer_api.add_channel_with_config(ChannelConfig {
            label: "anix-hover".to_owned(),
            ordered: false,
            reliability: Reliability::MaxRetransmits { retransmits: 0 },
            ..Default::default()
        });
        let (offer, pending) = offer_api.apply().unwrap();

        let offer_msg = serde_json::json!({
            "type": "rtc_offer",
            "sdp": offer.to_sdp_string(),
            "target": { "kind": "display", "index": 0 },
            "max_w": 1920,
            "fps": 60,
            "bitrate_kbps": 6000
        });
        ws.send(TungMsg::Text(offer_msg.to_string().into()))
            .await
            .unwrap();

        // Wait for rtc_answer over WS (draining any trailing Phase-1 binary frames cleanly!).
        let mut answer_sdp = None;
        let ans_deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < ans_deadline && answer_sdp.is_none() {
            match tokio::time::timeout(Duration::from_millis(100), ws.next()).await {
                Ok(Some(Ok(TungMsg::Text(txt)))) => {
                    if let Ok(v) = serde_json::from_str::<serde_json::Value>(&txt) {
                        if v["type"] == "rtc_answer" {
                            answer_sdp = v["sdp"].as_str().map(str::to_owned);
                        } else if v["type"] == "rtc_state" || v["type"] == "error" {
                            eprintln!("[BENCH-RTC-WS] {txt}");
                        }
                    }
                }
                Ok(Some(Ok(TungMsg::Binary(_)))) => {}
                _ => {}
            }
        }
        let answer_sdp = answer_sdp.expect("must receive rtc_answer over WS");
        let answer = SdpAnswer::from_sdp_string(&answer_sdp).expect("parse rtc_answer");
        client_rtc.sdp_api().accept_answer(pending, answer).unwrap();

        let mut rtc_frames = 0u64;
        let mut rtc_bytes = 0u64;
        let mut rtc_cursors = 0u64;
        let mut rtc_pong_ok = false;
        let mut rtc_ping_sent = false;
        let mut dc_ctrl_open = false;
        let mut dc_hover_open = false;
        let mut dc_move_sent = 0u32;
        let mut udp_buf = vec![0u8; 2048];

        let rtc_start = Instant::now();
        let mut rtc_media_start: Option<Instant> = None;
        let mut rtc_media_last: Option<Instant> = None;
        let mut last_dc_move = Instant::now();
        let rtc_dur = Duration::from_secs(4);

        while rtc_start.elapsed() < rtc_dur {
            loop {
                match client_rtc.poll_output().unwrap() {
                    Output::Timeout(_) => break,
                    Output::Transmit(tx) => {
                        let _ = client_sock.send_to(&tx.contents, tx.destination).await;
                    }
                    Output::Event(Event::Connected) => {
                        eprintln!(
                            "[BENCH-CLIENT] Connected at +{}ms",
                            rtc_start.elapsed().as_millis()
                        );
                    }
                    Output::Event(Event::ChannelOpen(cid, lbl)) => {
                        eprintln!(
                            "[BENCH-CLIENT] ChannelOpen {cid:?} ({lbl}) at +{}ms",
                            rtc_start.elapsed().as_millis()
                        );
                        if cid == ctrl_cid {
                            dc_ctrl_open = true;
                        } else if cid == hover_cid {
                            dc_hover_open = true;
                        }
                    }
                    Output::Event(Event::MediaAdded(ma)) => {
                        eprintln!(
                            "[BENCH-CLIENT] MediaAdded {:?} {:?} {:?}",
                            ma.mid, ma.kind, ma.direction
                        );
                    }
                    Output::Event(Event::MediaData(md)) => {
                        if md.params.spec().codec == Codec::H264 && !md.data.is_empty() {
                            let now = Instant::now();
                            if rtc_media_start.is_none() {
                                rtc_media_start = Some(now);
                                eprintln!(
                                    "[BENCH-CLIENT] First H.264 MediaData ({}B) at +{}ms",
                                    md.data.len(),
                                    rtc_start.elapsed().as_millis()
                                );
                            }
                            rtc_media_last = Some(now);
                            rtc_frames += 1;
                            rtc_bytes += md.data.len() as u64;
                        }
                    }
                    Output::Event(Event::ChannelData(cd)) => {
                        if let Ok(v) = serde_json::from_slice::<serde_json::Value>(&cd.data) {
                            match v["type"].as_str().unwrap_or("") {
                                "cursor" => rtc_cursors += 1,
                                "pong" => rtc_pong_ok = true,
                                _ => {}
                            }
                        }
                    }
                    Output::Event(_) => {}
                }
            }

            if dc_ctrl_open
                && !rtc_ping_sent
                && let Some(mut ch) = client_rtc.channel(ctrl_cid)
            {
                let _ = ch.write(
                    false,
                    format!(r#"{{"type":"ping","t":{}}}"#, now_epoch_ms()).as_bytes(),
                );
                rtc_ping_sent = true;
                continue;
            }

            if dc_hover_open
                && last_dc_move.elapsed() >= Duration::from_millis(50)
                && let Some(mut ch) = client_rtc.channel(hover_cid)
            {
                last_dc_move = Instant::now();
                let nx = 0.46 + ((dc_move_sent % 16) as f64) * 0.005;
                let ny = 0.46 + (((dc_move_sent + 5) % 16) as f64) * 0.005;
                dc_move_sent += 1;
                let _ = ch.write(
                    false,
                    format!(r#"{{"type":"input","kind":"move","x":{nx:.4},"y":{ny:.4}}}"#)
                        .as_bytes(),
                );
                continue;
            }

            tokio::select! {
                res = client_sock.recv_from(&mut udp_buf) => {
                    if let Ok((n, src)) = res
                        && let Ok(contents) = DatagramRecv::try_from(&udp_buf[..n])
                    {
                        client_rtc.handle_input(Input::Receive(
                            Instant::now(),
                            Receive {
                                proto: Protocol::Udp,
                                source: src,
                                destination: client_addr,
                                contents,
                            },
                        )).unwrap();
                    }
                }
                () = tokio::time::sleep(Duration::from_millis(8)) => {
                    client_rtc.handle_input(Input::Timeout(Instant::now())).unwrap();
                }
            }
        }

        let rtc_media_secs = match (rtc_media_start, rtc_media_last) {
            (Some(a), Some(b)) if b > a => b.duration_since(a).as_secs_f64(),
            _ => 1.0,
        };
        let rtc_fps = rtc_frames.saturating_sub(1) as f64 / rtc_media_secs.max(0.1);
        eprintln!(
            "[BENCH-RTC] connected={} frames={rtc_frames} ({rtc_fps:.1} steady fps over {rtc_media_secs:.2}s) bytes={rtc_bytes} dc_pong={rtc_pong_ok} dc_moves_sent={dc_move_sent} dc_cursors={rtc_cursors}",
            client_rtc.is_connected()
        );

        let health_active = fetch_health(port, token).await;
        eprintln!("[BENCH-HEALTH-ACTIVE] {health_active}");

        // Close WS -> verify ZERO idle burn immediately (`active_streams == 0`)!
        let _ = ws.close(None).await;
        drop(ws);
        let mut active_after = u64::MAX;
        for _ in 0..40 {
            tokio::time::sleep(Duration::from_millis(50)).await;
            let h = fetch_health(port, token).await;
            active_after = h["active_streams"].as_u64().unwrap_or(99);
            if active_after == 0 {
                break;
            }
        }
        eprintln!("[BENCH-HEALTH-AFTER-CLOSE] active_streams={active_after}");

        let _ = child.kill();
        let _ = child.wait();

        #[cfg(target_os = "windows")]
        assert_eq!(
            encoder_seen, "mf_h264_d3d11",
            "expected Windows GPU zero-copy encoder mf_h264_d3d11"
        );
        assert!(ws_frames >= 10, "expected live H.264 frames over WS");
        assert!(
            ws_cursors + rtc_cursors > 0,
            "expected real DXGI cursor events"
        );
        assert!(
            client_rtc.is_connected(),
            "expected WebRTC UDP connection on loopback"
        );
        assert!(
            rtc_frames >= 10,
            "expected live H.264 video frames over WebRTC SRTP UDP"
        );
        assert!(rtc_pong_ok, "expected WebRTC DataChannel pong");
        assert_eq!(
            active_after, 0,
            "active_streams MUST return to 0 immediately after WS close"
        );
    }
}
