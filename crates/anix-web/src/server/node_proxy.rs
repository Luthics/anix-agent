use super::*;

pub(super) fn is_hop_by_hop_hdr(name: &HeaderName) -> bool {
    anix_hive::is_hop_by_hop_header(name)
}

pub(super) fn query_token_str(query: Option<&str>) -> Option<&str> {
    let q = query?;
    for pair in q.split('&') {
        if let Some((k, v)) = pair.split_once('=')
            && k == "token"
        {
            return Some(v);
        }
    }
    None
}

pub(super) async fn api_node_http_proxy(
    State(state): State<AppState>,
    Path((node_id, rest)): Path<(String, String)>,
    req: Request,
) -> Response {
    let principal = match resolve_principal(&state, req.headers(), query_token_str(req.uri().query())) {
        Ok(p) => p,
        Err(resp) => return resp,
    };
    if let Err(resp) = require_admin(&principal, "proxy requests to remote Hive nodes") {
        return resp;
    }
    let Some(ref hive) = state.hive else {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({
                "ok": false,
                "error": "Hive Mesh is not enabled on this host"
            })),
        )
            .into_response();
    };

    let clean_rest_peek = rest.trim_start_matches('/');
    if req.method() == hyper::Method::POST && clean_rest_peek == "api/sessions/delegate" {
        return handle_proxied_remote_delegate(&state, hive, &node_id, req.into_body()).await;
    }

    let lifecycle_op = parse_remote_session_lifecycle_op(req.method(), clean_rest_peek)
        .map(|(sid, op)| (sid.to_owned(), op));
    let _remote_waiter = lifecycle_op.as_ref().and_then(|(sid, op)| {
        matches!(
            op,
            RemoteSessionLifecycleOp::Send | RemoteSessionLifecycleOp::Wait
        )
        .then(|| WaiterGuard::enter(&state.active_waiters, &format!("{node_id}:{sid}")))
    });

    let is_remote_session_send = matches!(
        lifecycle_op.as_ref().map(|(_, op)| op),
        Some(RemoteSessionLifecycleOp::Send)
    );
    let is_remote_bot_send = req.method() == hyper::Method::POST && {
        let mut segs = clean_rest_peek.split('/');
        matches!(
            (segs.next(), segs.next(), segs.next(), segs.next()),
            (Some("api"), Some("bots"), Some(bid), Some("send")) if !bid.is_empty()
        )
    };

    let resp = if is_remote_session_send || is_remote_bot_send {
        proxy_remote_send_with_outbox(&state, hive, &node_id, &rest, is_remote_bot_send, req).await
    } else {
        api_node_http_proxy_inner(&state, hive, &node_id, &rest, req).await
    };
    if let Some((child_sid, op)) = lifecycle_op {
        apply_remote_session_lifecycle_after_response(&state, &node_id, &child_sid, op, resp).await
    } else {
        resp
    }
}

async fn proxy_remote_send_with_outbox(
    state: &AppState,
    hive: &HiveWebState,
    node_id: &str,
    rest: &str,
    is_bot_send: bool,
    req: Request,
) -> Response {
    let query_wants_stream = req.uri().query().is_some_and(|q| {
        q.split('&')
            .any(|p| p == "stream=1" || p == "stream=true")
    });
    let accepts_sse = req
        .headers()
        .get(header::ACCEPT)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.to_ascii_lowercase().contains("text/event-stream"));
    if query_wants_stream || accepts_sse {
        return api_node_http_proxy_inner(state, hive, node_id, rest, req).await;
    }

    let (parts, body) = req.into_parts();
    let raw_bytes = match axum::body::to_bytes(body, 4 * 1024 * 1024).await {
        Ok(b) => b.to_vec(),
        Err(err) => {
            return (
                StatusCode::PAYLOAD_TOO_LARGE,
                format!("request body too large: {err}"),
            )
                .into_response();
        }
    };

    let Some((message_id, idempotent_body)) =
        ensure_payload_idempotency_key(&raw_bytes, is_bot_send)
    else {
        // Synchronous (`wait_s > 0`) or streaming send: pass straight through unchanged.
        let rebuilt = Request::from_parts(parts, Body::from(raw_bytes));
        return api_node_http_proxy_inner(state, hive, node_id, rest, rebuilt).await;
    };

    let human_ingress = is_trusted_human_ingress(state, &parts.headers);
    let raw_rest = parts
        .uri
        .path()
        .strip_prefix("/api/nodes/")
        .and_then(|after_nodes| after_nodes.split_once('/').map(|(_, tail)| tail))
        .unwrap_or(rest)
        .trim_start_matches('/');
    let api_path = match parts.uri.query() {
        Some(q) if !q.is_empty() => format!("{raw_rest}?{q}"),
        _ => raw_rest.to_owned(),
    };
    let safe_hdrs = extract_safe_forward_headers(&parts.headers);
    let hdr_map = build_header_map(&safe_hdrs);

    match call_remote_node_http(
        hive,
        node_id,
        "POST",
        &api_path,
        &hdr_map,
        &idempotent_body,
        human_ingress,
        Duration::from_secs(30),
        4 * 1024 * 1024,
    )
    .await
    {
        Ok((status, resp_hdrs, resp_body)) => {
            if classify_remote_send_status(status, &resp_body)
                == RemoteSendOutcome::TransientFailure
            {
                let err_reason = format!("HTTP {}", status.as_u16());
                return enqueue_remote_send_outbox(
                    state,
                    node_id,
                    &api_path,
                    &message_id,
                    idempotent_body,
                    safe_hdrs,
                    human_ingress,
                    err_reason,
                    None,
                );
            }
            let mut builder = Response::builder().status(status);
            if let Some(hdrs) = builder.headers_mut() {
                for (k, v) in resp_hdrs {
                    if let Some(name) = k
                        && !is_hop_by_hop_hdr(&name)
                    {
                        hdrs.append(name, v);
                    }
                }
            }
            builder.body(Body::from(resp_body)).unwrap_or_else(|_| {
                (StatusCode::BAD_GATEWAY, "proxy response build failed").into_response()
            })
        }
        Err(err) if is_transient_remote_send_error(&err) => enqueue_remote_send_outbox(
            state,
            node_id,
            &api_path,
            &message_id,
            idempotent_body,
            safe_hdrs,
            human_ingress,
            err,
            None,
        ),
        Err(err) => (
            StatusCode::BAD_GATEWAY,
            Json(serde_json::json!({
                "ok": false,
                "error": format!("remote node `{node_id}` request failed: {err}")
            })),
        )
            .into_response(),
    }
}

async fn api_node_http_proxy_inner(
    state: &AppState,
    hive: &HiveWebState,
    node_id: &str,
    rest: &str,
    req: Request,
) -> Response {
    let shared = Arc::clone(&hive.mesh_shared);
    let target_node = node_id.to_owned();
    let direct_addr = tokio::task::spawn_blocking(move || {
        anix_hive::resolve_node_http_addr(&shared, &target_node)
    })
    .await
    .ok()
    .flatten();
    let relay_fallback = hive
        .mesh_shared
        .relay_client()
        .filter(|r| r.has_peer(node_id));

    if direct_addr.is_none() && relay_fallback.is_none() {
        return (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({
                "ok": false,
                "error": format!("remote node `{node_id}` not found or unreachable in Hive mesh")
            })),
        )
            .into_response();
    }

    let (parts, body) = req.into_parts();
    let human_ingress = is_trusted_human_ingress(state, &parts.headers);
    // Preserve raw percent-encoding (e.g. `%23` for `#`) from the incoming URI path so `#` is
    // never decoded and truncated as a URL fragment on the forwarded upstream request.
    let raw_rest = parts
        .uri
        .path()
        .strip_prefix("/api/nodes/")
        .and_then(|after_nodes| after_nodes.split_once('/').map(|(_, tail)| tail))
        .unwrap_or(rest)
        .trim_start_matches('/');
    let clean_rest = raw_rest;
    let query_str = parts.uri.query().map(ToOwned::to_owned);

    // 1. Try direct TCP (+ APQT/1) with HTTP/1.1 keep-alive pooling when a direct address is known
    //    and not in short direct-path cooldown; fall back cleanly to Relay on connect/handshake
    //    failure so mixed Tailscale/NAT topologies never stall.
    let has_relay = relay_fallback.is_some();
    let cooldown = direct_path_cooldown();
    let mut direct_err: Option<(StatusCode, String)> = None;
    if let Some(ref addr) = direct_addr
        && cooldown.should_try_direct(addr, has_relay)
    {
        let path_and_query = match query_str.as_deref() {
            Some(q) if !q.is_empty() => format!("/v1/workbench/{clean_rest}?{q}"),
            _ => format!("/v1/workbench/{clean_rest}"),
        };
        let Ok(upstream_uri) = path_and_query.parse::<Uri>() else {
            return (StatusCode::BAD_REQUEST, "invalid proxy path").into_response();
        };
        let (connect_timeout, pq_timeout) = direct_timeouts(has_relay);
        let pq_cfg = hive.mesh_shared.pq_config();
        let hive_token = hive.mesh_shared.token();
        let pool = direct_http_pool();
        let pool_key = format!("{}|{}", addr, if pq_cfg.is_some() { "pq" } else { "plain" });
        let is_idempotent_empty =
            parts.method == hyper::Method::GET || parts.method == hyper::Method::HEAD;

        let pooled_sender = pool.checkout(&pool_key).await;
        let used_pooled = pooled_sender.is_some();
        let sender_res = match pooled_sender {
            Some(s) => Ok(s),
            None => match connect_direct_http_sender(
                node_id,
                addr,
                connect_timeout,
                pq_timeout,
                pq_cfg.clone(),
            )
            .await
            {
                Ok(s) => {
                    cooldown.record_direct_success(addr);
                    Ok(s)
                }
                Err(e) => {
                    cooldown.record_direct_failure(addr);
                    pool.evict(&pool_key);
                    Err(e)
                }
            },
        };

        match sender_res {
            Ok(mut sender) => {
                let Some(out_req) = build_proxy_upstream_request(
                    &parts.method,
                    &upstream_uri,
                    &parts.headers,
                    addr,
                    hive_token.as_deref(),
                    human_ingress,
                    body,
                ) else {
                    return (StatusCode::INTERNAL_SERVER_ERROR, "proxy build failed")
                        .into_response();
                };
                let first_resp = sender.send_request(out_req).await;
                let (active_sender, upstream_resp) = match first_resp {
                    Ok(r) => (sender, Ok(r)),
                    Err(_err) if used_pooled && is_idempotent_empty => {
                        // Pooled keep-alive connection was closed remotely; retry once on a fresh socket.
                        match connect_direct_http_sender(
                            node_id,
                            addr,
                            connect_timeout,
                            pq_timeout,
                            pq_cfg.clone(),
                        )
                        .await
                        {
                            Ok(mut fresh) => {
                                cooldown.record_direct_success(addr);
                                let Some(retry_req) = build_proxy_upstream_request(
                                    &parts.method,
                                    &upstream_uri,
                                    &parts.headers,
                                    addr,
                                    hive_token.as_deref(),
                                    human_ingress,
                                    Body::empty(),
                                ) else {
                                    return (
                                        StatusCode::INTERNAL_SERVER_ERROR,
                                        "proxy build failed",
                                    )
                                        .into_response();
                                };
                                let retry_res = fresh.send_request(retry_req).await;
                                (fresh, retry_res)
                            }
                            Err(e) => {
                                cooldown.record_direct_failure(addr);
                                pool.evict(&pool_key);
                                if let Some(relay) = relay_fallback {
                                    // Body was empty for GET/HEAD; fall back to relay directly.
                                    return relay_http_fallback(
                                        relay,
                                        node_id,
                                        &parts,
                                        clean_rest,
                                        query_str.as_deref(),
                                        human_ingress,
                                        Vec::new(),
                                    )
                                    .await;
                                }
                                return e.into_response();
                            }
                        }
                    }
                    Err(err) => (sender, Err(err)),
                };
                match upstream_resp {
                    Ok(r) => {
                        return wrap_pooled_http_response(r, pool, pool_key, active_sender);
                    }
                    Err(err) => {
                        drop(active_sender);
                        return (
                            StatusCode::BAD_GATEWAY,
                            format!("remote node `{node_id}` request failed: {err}"),
                        )
                            .into_response();
                    }
                }
            }
            Err(e) => direct_err = Some(e),
        }
    }

    // 2. Blind-E2E Relay Tunnel fallback (handles one-way NAT nodes with zero inbound ports).
    if let Some(relay) = relay_fallback {
        let body_bytes = match axum::body::to_bytes(body, 26 * 1024 * 1024).await {
            Ok(b) => b.to_vec(),
            Err(err) => {
                return (
                    StatusCode::PAYLOAD_TOO_LARGE,
                    format!("request body too large for relay tunnel: {err}"),
                )
                    .into_response();
            }
        };
        return relay_http_fallback(
            relay,
            node_id,
            &parts,
            clean_rest,
            query_str.as_deref(),
            human_ingress,
            body_bytes,
        )
        .await;
    }

    match direct_err {
        Some((code, msg)) => (code, msg).into_response(),
        None => (
            StatusCode::NOT_FOUND,
            format!("remote node `{node_id}` not found in Hive mesh"),
        )
            .into_response(),
    }
}

pub(super) async fn relay_http_fallback(
    relay: anix_hive::RelayClientHandle,
    node_id: &str,
    parts: &axum::http::request::Parts,
    clean_rest: &str,
    query_str: Option<&str>,
    human_ingress: bool,
    body_bytes: Vec<u8>,
) -> Response {
    let mut fwd_headers: Vec<(String, String)> = parts
        .headers
        .iter()
        .filter(|(name, _)| {
            let lower = name.as_str().to_ascii_lowercase();
            !is_hop_by_hop_hdr(name)
                && *name != header::HOST
                && *name != header::AUTHORIZATION
                && lower != "x-hive-token"
                && lower != "x-anix-verified-caller"
                && lower != "x-anix-verified-role"
                && lower != "x-anix-ingress"
                && lower != "x-anix-acl-plugin-access"
                && !lower.starts_with("x-anix-plugin-")
                && lower != "x-anix-caller"
        })
        .filter_map(|(k, v)| {
            v.to_str()
                .ok()
                .map(|vs| (k.as_str().to_owned(), vs.to_owned()))
        })
        .collect();
    if human_ingress {
        fwd_headers.push(("x-anix-ingress".to_owned(), "human".to_owned()));
    }
    let path_and_query = match query_str {
        Some(q) if !q.is_empty() => format!("/{clean_rest}?{q}"),
        _ => format!("/{clean_rest}"),
    };
    let relay_timeout = if clean_rest == "api/sessions/delegate"
        || clean_rest == "api/acp/install"
        || clean_rest.ends_with("/wait")
        || clean_rest.ends_with("/send")
    {
        Duration::from_secs(145)
    } else if clean_rest == "api/hive/fs/sha256" || clean_rest == "api/hive/fs/upload/finish" {
        Duration::from_secs(60)
    } else {
        Duration::from_secs(30)
    };
    match relay
        .tunnel_http(
            node_id,
            parts.method.as_str().to_owned(),
            path_and_query,
            fwd_headers,
            body_bytes,
            relay_timeout,
        )
        .await
    {
        Ok(resp) => {
            let status = StatusCode::from_u16(resp.status).unwrap_or(StatusCode::BAD_GATEWAY);
            let mut builder = Response::builder().status(status);
            if let Some(hdrs) = builder.headers_mut() {
                for (k, v) in resp.headers {
                    if let (Ok(hn), Ok(hv)) = (
                        HeaderName::from_bytes(k.as_bytes()),
                        HeaderValue::from_str(&v),
                    ) && !is_hop_by_hop_hdr(&hn)
                    {
                        hdrs.append(hn, hv);
                    }
                }
            }
            builder.body(Body::from(resp.body)).unwrap_or_else(|_| {
                (StatusCode::BAD_GATEWAY, "relay response build failed").into_response()
            })
        }
        Err(err) => (
            StatusCode::BAD_GATEWAY,
            Json(serde_json::json!({
                "ok": false,
                "error": format!("relay tunnel to `{node_id}` failed: {err}")
            })),
        )
            .into_response(),
    }
}

pub(super) async fn ws_node_proxy_handler(
    State(state): State<AppState>,
    Path(node_id): Path<String>,
    headers: HeaderMap,
    uri: Uri,
    ws: WebSocketUpgrade,
) -> Response {
    let principal = match resolve_principal(&state, &headers, query_token_str(uri.query())) {
        Ok(p) => p,
        Err(resp) => return resp,
    };
    if let Err(resp) = require_admin(&principal, "open remote Hive node websockets") {
        return resp;
    }
    let Some(ref hive) = state.hive else {
        return (
            StatusCode::BAD_REQUEST,
            "Hive Mesh is not enabled on this host",
        )
            .into_response();
    };
    let shared = Arc::clone(&hive.mesh_shared);
    let target_node = node_id.clone();
    let direct_addr = tokio::task::spawn_blocking(move || {
        anix_hive::resolve_node_http_addr(&shared, &target_node)
    })
    .await
    .ok()
    .flatten();
    let relay_fallback = hive
        .mesh_shared
        .relay_client()
        .filter(|r| r.has_peer(&node_id));

    if direct_addr.is_none() && relay_fallback.is_none() {
        return (
            StatusCode::NOT_FOUND,
            format!("remote node `{node_id}` not found in Hive mesh"),
        )
            .into_response();
    }
    let hive_token = hive.mesh_shared.token();
    let pq_cfg = hive.mesh_shared.pq_config();
    let client_gz = uri
        .query()
        .is_some_and(|q| q.split('&').any(|pair| pair == "gz=1" || pair == "gz=true"));
    let forward_query = uri
        .query()
        .map(|q| {
            q.split('&')
                .filter(|pair| !pair.starts_with("token="))
                .collect::<Vec<_>>()
                .join("&")
        })
        .filter(|q| !q.is_empty());
    let human_ingress = !state.local_ipc
        || headers
            .get("x-anix-ingress")
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| v.trim().eq_ignore_ascii_case("human"));
    ws.on_upgrade(move |client_ws| {
        bridge_remote_node_ws(
            client_ws,
            node_id,
            direct_addr,
            forward_query,
            client_gz,
            human_ingress,
            hive_token,
            pq_cfg,
            relay_fallback,
        )
    })
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn bridge_remote_node_ws(
    client_ws: WebSocket,
    node_id: String,
    direct_addr: Option<String>,
    forward_query: Option<String>,
    client_gz: bool,
    human_ingress: bool,
    hive_token: Option<String>,
    pq_cfg: Option<Arc<hive_auth::PqServerConfig>>,
    relay_fallback: Option<anix_hive::RelayClientHandle>,
) {
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;

    let has_relay = relay_fallback.is_some();
    let cooldown = direct_path_cooldown();
    if let Some(addr) = direct_addr
        && cooldown.should_try_direct(&addr, has_relay)
    {
        let ws_url = match forward_query.as_deref() {
            Some(q) => format!("ws://{addr}/v1/workbench/ws?{q}"),
            None => format!("ws://{addr}/v1/workbench/ws"),
        };
        if let Ok(mut req) = ws_url.into_client_request() {
            if human_ingress {
                req.headers_mut().insert(
                    HeaderName::from_static("x-anix-ingress"),
                    HeaderValue::from_static("human"),
                );
            }
            if pq_cfg.is_none()
                && let Some(ref tok) = hive_token
            {
                if let Ok(hv) = HeaderValue::from_str(tok) {
                    req.headers_mut()
                        .insert(HeaderName::from_static("x-hive-token"), hv);
                }
                if let Ok(hv) = HeaderValue::from_str(&format!("Bearer {tok}")) {
                    req.headers_mut().insert(header::AUTHORIZATION, hv);
                }
            }
            let (connect_timeout, pq_timeout) = direct_timeouts(has_relay);
            if let Some(ref cfg) = pq_cfg {
                if let Ok(Ok(tcp)) =
                    tokio::time::timeout(connect_timeout, tokio::net::TcpStream::connect(&addr))
                        .await
                {
                    let _ = tcp.set_nodelay(true);
                    if let Ok(Ok(pq_stream)) =
                        tokio::time::timeout(pq_timeout, connect_pq_async(tcp, cfg)).await
                        && let Ok(Ok((upstream_ws, _))) = tokio::time::timeout(
                            pq_timeout,
                            tokio_tungstenite::client_async(req, pq_stream),
                        )
                        .await
                    {
                        cooldown.record_direct_success(&addr);
                        pump_remote_ws(client_ws, upstream_ws, client_gz).await;
                        return;
                    }
                }
                cooldown.record_direct_failure(&addr);
            } else if let Ok(Ok((upstream_ws, _))) =
                tokio::time::timeout(connect_timeout, tokio_tungstenite::connect_async(req)).await
            {
                cooldown.record_direct_success(&addr);
                pump_remote_ws(client_ws, upstream_ws, client_gz).await;
                return;
            } else {
                cooldown.record_direct_failure(&addr);
            }
        }
    }

    if let Some(relay) = relay_fallback {
        // Relay WS tunnel carries UTF-8 text frames; strip `gz=` upstream so remote emits text,
        // and gzip large frames here before sending over public internet to the browser.
        let query = forward_query
            .as_deref()
            .map(|q| {
                q.split('&')
                    .filter(|pair| !pair.starts_with("gz="))
                    .collect::<Vec<_>>()
                    .join("&")
            })
            .unwrap_or_default();
        if let Ok(mut tunnel) = relay
            .open_ws_tunnel(&node_id, query, human_ingress, Duration::from_secs(12))
            .await
        {
            let (mut client_tx, mut client_rx) = client_ws.split();
            loop {
                tokio::select! {
                    maybe_client = client_rx.next() => {
                        let Some(Ok(msg)) = maybe_client else { break };
                        match msg {
                            Message::Text(t) => {
                                if tunnel.send_text(t.to_string()).is_err() {
                                    break;
                                }
                            }
                            Message::Close(_) => break,
                            _ => {}
                        }
                    }
                    maybe_up = tunnel.recv_text() => {
                        let Some(text) = maybe_up else { break };
                        if client_tx.send(encode_ws_outgoing(text, client_gz)).await.is_err() {
                            break;
                        }
                    }
                }
            }
            tunnel.close();
        }
    }
}

pub(super) async fn pump_remote_ws<S>(
    client_ws: WebSocket,
    upstream_ws: tokio_tungstenite::WebSocketStream<S>,
    client_gz: bool,
) where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    anix_hive::pump_axum_tungstenite_ws(
        client_ws,
        upstream_ws,
        |_| anix_hive::WsForwardDecision::Forward,
        move |t| encode_ws_outgoing(t, client_gz),
        std::future::pending::<()>(),
    )
    .await;
}

fn map_remote_plugin_ws_err(node_id: &str, err: tokio_tungstenite::tungstenite::Error) -> Response {
    anix_hive::map_tungstenite_http_err(
        err,
        &format!("remote node `{node_id}` plugin websocket handshake failed"),
    )
}

pub(super) async fn ws_node_plugin_service_proxy_root(
    State(state): State<AppState>,
    Path((node_id, plugin_id)): Path<(String, String)>,
    headers: HeaderMap,
    uri: Uri,
    ws: WebSocketUpgrade,
) -> Response {
    ws_node_plugin_service_proxy_inner(state, node_id, plugin_id, String::new(), headers, uri, ws)
        .await
}

pub(super) async fn ws_node_plugin_service_proxy(
    State(state): State<AppState>,
    Path((node_id, plugin_id, subpath)): Path<(String, String, String)>,
    headers: HeaderMap,
    uri: Uri,
    ws: WebSocketUpgrade,
) -> Response {
    ws_node_plugin_service_proxy_inner(state, node_id, plugin_id, subpath, headers, uri, ws).await
}

async fn ws_node_plugin_service_proxy_inner(
    state: AppState,
    node_id: String,
    plugin_id: String,
    subpath: String,
    headers: HeaderMap,
    uri: Uri,
    ws: WebSocketUpgrade,
) -> Response {
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;

    let principal = match resolve_principal(&state, &headers, query_token_str(uri.query())) {
        Ok(p) => p,
        Err(resp) => return resp,
    };
    if let Err(resp) = require_admin(&principal, "open remote Hive plugin websockets") {
        return resp;
    }
    let clean_plugin_id = match workbench_core::plugins::validate_plugin_id(&plugin_id) {
        Ok(id) => id,
        Err(err) => return json_err(StatusCode::BAD_REQUEST, err),
    };
    let Some(ref hive) = state.hive else {
        return (
            StatusCode::BAD_REQUEST,
            "Hive Mesh is not enabled on this host",
        )
            .into_response();
    };
    let shared = Arc::clone(&hive.mesh_shared);
    let target_node = node_id.clone();
    let direct_addr = tokio::task::spawn_blocking(move || {
        anix_hive::resolve_node_http_addr(&shared, &target_node)
    })
    .await
    .ok()
    .flatten();
    let has_relay = hive
        .mesh_shared
        .relay_client()
        .is_some_and(|r| r.has_peer(&node_id));

    let Some(addr) = direct_addr else {
        if has_relay {
            return (
                StatusCode::BAD_GATEWAY,
                format!(
                    "remote node `{node_id}` is reachable only via Relay; use HTTP fallback for plugin service"
                ),
            )
                .into_response();
        }
        return (
            StatusCode::NOT_FOUND,
            format!("remote node `{node_id}` not found in Hive mesh"),
        )
            .into_response();
    };

    let forward_query = uri
        .query()
        .map(|q| {
            q.split('&')
                .filter(|pair| !pair.starts_with("token="))
                .collect::<Vec<_>>()
                .join("&")
        })
        .filter(|q| !q.is_empty());

    let clean_sub = subpath.trim_start_matches('/');
    let base_path = if clean_sub.is_empty() {
        format!("/v1/workbench/ws/plugins/{clean_plugin_id}/service")
    } else {
        format!("/v1/workbench/ws/plugins/{clean_plugin_id}/service/{clean_sub}")
    };
    let ws_url = match forward_query.as_deref() {
        Some(q) => format!("ws://{addr}{base_path}?{q}"),
        None => format!("ws://{addr}{base_path}"),
    };
    let mut req = match ws_url.into_client_request() {
        Ok(r) => r,
        Err(err) => {
            return (
                StatusCode::BAD_REQUEST,
                format!("invalid remote plugin websocket uri: {err}"),
            )
                .into_response();
        }
    };
    let human_ingress = is_trusted_human_ingress(&state, &headers);
    if human_ingress {
        req.headers_mut().insert(
            HeaderName::from_static("x-anix-ingress"),
            HeaderValue::from_static("human"),
        );
    }

    let pq_cfg = hive.mesh_shared.pq_config();
    let hive_token = hive.mesh_shared.token();
    if pq_cfg.is_none()
        && let Some(ref tok) = hive_token
    {
        if let Ok(hv) = HeaderValue::from_str(tok) {
            req.headers_mut()
                .insert(HeaderName::from_static("x-hive-token"), hv);
        }
        if let Ok(hv) = HeaderValue::from_str(&format!("Bearer {tok}")) {
            req.headers_mut().insert(header::AUTHORIZATION, hv);
        }
    }

    let connect_timeout = if has_relay {
        Duration::from_secs(3)
    } else {
        Duration::from_secs(6)
    };

    let tcp =
        match tokio::time::timeout(connect_timeout, tokio::net::TcpStream::connect(&addr)).await {
            Ok(Ok(s)) => s,
            Ok(Err(err)) => {
                return (
                    StatusCode::BAD_GATEWAY,
                    format!("cannot connect to node `{node_id}` ({addr}): {err}"),
                )
                    .into_response();
            }
            Err(_) => {
                return (
                    StatusCode::GATEWAY_TIMEOUT,
                    format!("timed out connecting to node `{node_id}` ({addr})"),
                )
                    .into_response();
            }
        };
    let _ = tcp.set_nodelay(true);

    if let Some(ref cfg) = pq_cfg {
        let pq_stream =
            match tokio::time::timeout(Duration::from_secs(8), connect_pq_async(tcp, cfg)).await {
                Ok(Ok(s)) => s,
                Ok(Err(err)) => {
                    return (
                        StatusCode::BAD_GATEWAY,
                        format!("APQT/1 PQ handshake with node `{node_id}` failed: {err}"),
                    )
                        .into_response();
                }
                Err(_) => {
                    return (
                        StatusCode::GATEWAY_TIMEOUT,
                        format!("APQT/1 PQ handshake with node `{node_id}` timed out"),
                    )
                        .into_response();
                }
            };
        match tokio::time::timeout(
            Duration::from_secs(8),
            tokio_tungstenite::client_async(req, pq_stream),
        )
        .await
        {
            Ok(Ok((upstream_ws, _))) => {
                ws.on_upgrade(move |client_ws| pump_remote_ws(client_ws, upstream_ws, false))
            }
            Ok(Err(err)) => map_remote_plugin_ws_err(&node_id, err),
            Err(_) => (
                StatusCode::GATEWAY_TIMEOUT,
                format!("remote node `{node_id}` plugin websocket handshake timed out"),
            )
                .into_response(),
        }
    } else {
        match tokio::time::timeout(
            Duration::from_secs(8),
            tokio_tungstenite::client_async(req, tcp),
        )
        .await
        {
            Ok(Ok((upstream_ws, _))) => {
                ws.on_upgrade(move |client_ws| pump_remote_ws(client_ws, upstream_ws, false))
            }
            Ok(Err(err)) => map_remote_plugin_ws_err(&node_id, err),
            Err(_) => (
                StatusCode::GATEWAY_TIMEOUT,
                format!("remote node `{node_id}` plugin websocket handshake timed out"),
            )
                .into_response(),
        }
    }
}
