//! Shared Axum <-> `tokio-tungstenite` WebSocket bidirectional frame pump and HTTP upgrade
//! error mapper reused across `anix-hive` and `anix-web`.

use axum::body::Body;
use axum::extract::ws::{Message as AxumWsMsg, WebSocket};
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use futures_util::{SinkExt, StreamExt};

/// Per-frame policy hook for [`pump_axum_tungstenite_ws`] client-to-upstream messages.
#[derive(Debug)]
pub enum WsForwardDecision {
    Forward,
    ReplyToClient(AxumWsMsg),
    Abort,
}

/// Convert a `tokio-tungstenite` handshake error into an Axum HTTP response, preserving
/// upstream HTTP rejection status, `Content-Type`, and body when available.
pub fn map_tungstenite_http_err(
    err: tokio_tungstenite::tungstenite::Error,
    bad_gateway_prefix: &str,
) -> Response {
    match err {
        tokio_tungstenite::tungstenite::Error::Http(resp) => {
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
            builder
                .body(Body::from(body))
                .unwrap_or_else(|_| status.into_response())
        }
        other => (
            StatusCode::BAD_GATEWAY,
            format!("{bad_gateway_prefix}: {other}"),
        )
            .into_response(),
    }
}

/// Shared bidirectional WebSocket bridge between an Axum client socket and a `tokio-tungstenite`
/// upstream socket, with optional per-frame client policy (`on_c2u`), outgoing text transform
/// (`map_u2c_text`, e.g. gzip framing), and external cancellation future (`cancel`).
pub async fn pump_axum_tungstenite_ws<S, FC2U, FU2C, FCancel>(
    client_ws: WebSocket,
    upstream_ws: tokio_tungstenite::WebSocketStream<S>,
    mut on_c2u: FC2U,
    mut map_u2c_text: FU2C,
    cancel: FCancel,
) where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
    FC2U: FnMut(&AxumWsMsg) -> WsForwardDecision,
    FU2C: FnMut(String) -> AxumWsMsg,
    FCancel: std::future::Future<Output = ()>,
{
    use tokio_tungstenite::tungstenite::Message as TungMsg;

    let (mut client_tx, mut client_rx) = client_ws.split();
    let (mut up_tx, mut up_rx) = upstream_ws.split();
    let (to_client_tx, mut to_client_rx) = tokio::sync::mpsc::unbounded_channel::<AxumWsMsg>();

    let writer_task = tokio::spawn(async move {
        while let Some(msg) = to_client_rx.recv().await {
            if client_tx.send(msg).await.is_err() {
                break;
            }
        }
    });

    let err_tx = to_client_tx.clone();
    let c2u = async {
        while let Some(Ok(msg)) = client_rx.next().await {
            match on_c2u(&msg) {
                WsForwardDecision::Forward => {}
                WsForwardDecision::ReplyToClient(reply) => {
                    let _ = err_tx.send(reply);
                    continue;
                }
                WsForwardDecision::Abort => {
                    let _ = up_tx.send(TungMsg::Close(None)).await;
                    break;
                }
            }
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
                TungMsg::Text(t) => map_u2c_text(t.to_string()),
                TungMsg::Binary(b) => AxumWsMsg::Binary(b),
                TungMsg::Ping(p) => AxumWsMsg::Ping(p),
                TungMsg::Pong(p) => AxumWsMsg::Pong(p),
                TungMsg::Close(_) => {
                    let _ = to_client_tx.send(AxumWsMsg::Close(None));
                    break;
                }
                TungMsg::Frame(_) => continue,
            };
            if to_client_tx.send(mapped).is_err() {
                break;
            }
        }
    };

    tokio::select! {
        _ = c2u => {}
        _ = u2c => {}
        _ = cancel => {}
    }
    writer_task.abort();
}
