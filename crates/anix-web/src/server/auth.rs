use super::*;

// ─────────────────────────────── Human WebUI Pairing & Session Auth ───────────────────────────────

#[derive(Debug, Deserialize)]
pub(super) struct PairPollQuery {
    id: String,
}

#[derive(Debug, Deserialize)]
pub(super) struct RedeemQuery {
    code: String,
}

#[derive(Debug, Deserialize)]
pub(super) struct ApprovePairingRequest {
    code: String,
    #[serde(default)]
    label: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
pub(super) struct LoginTicketRequest {
    #[serde(default)]
    label: Option<String>,
}

pub(super) fn is_https_request(headers: &HeaderMap) -> bool {
    headers
        .get("x-forwarded-proto")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|p| p.eq_ignore_ascii_case("https"))
}

pub(super) async fn api_auth_status(State(state): State<AppState>, headers: HeaderMap) -> Response {
    let cfg = load_host_auth_config_for_state(&state);
    let providers = list_active_auth_providers(&state, &cfg);
    let resolved = resolve_principal(&state, &headers, None).ok();
    let authenticated = resolved.is_some();
    (
        [
            (header::CONTENT_TYPE, "application/json"),
            (header::CACHE_CONTROL, "no-store, no-cache, must-revalidate"),
        ],
        serde_json::to_vec(&serde_json::json!({
            "ok": true,
            "auth_required": effective_auth_required(&state, &headers) || cfg.enforces_strict_auth(),
            "authenticated": authenticated,
            "principal": resolved,
            "pairing_enabled": cfg.local_pairing,
            "providers": providers,
            "ui_build": embedded_ui_build_id(),
        }))
        .unwrap_or_default(),
    )
        .into_response()
}

pub(super) async fn api_auth_pair_start(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Response {
    let cfg = load_host_auth_config_for_state(&state);
    if !cfg.local_pairing {
        return json_err(
            StatusCode::FORBIDDEN,
            "local browser pairing is disabled on this host",
        );
    }
    let ua = headers
        .get(header::USER_AGENT)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("Browser");
    let view = state.web_auth.start_pairing(ua);
    Json(serde_json::json!({
        "ok": true,
        "challenge_id": view.challenge_id,
        "code": view.code,
        "expires_at": view.expires_at,
        "status": view.status,
    }))
    .into_response()
}

pub(super) async fn api_auth_pair_poll(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<PairPollQuery>,
) -> Response {
    let (status, secret) = state.web_auth.poll_pairing(&q.id);
    if status == PairingStatus::Approved
        && let Some(sec) = secret
    {
        let cookie = WebAuthManager::build_set_cookie_header(&sec, is_https_request(&headers));
        let mut resp = Json(serde_json::json!({
            "ok": true,
            "status": "approved",
        }))
        .into_response();
        if let Ok(hv) = HeaderValue::from_str(&cookie) {
            resp.headers_mut().append(header::SET_COOKIE, hv);
        }
        return resp;
    }
    Json(serde_json::json!({
        "ok": true,
        "status": status,
    }))
    .into_response()
}

pub(super) async fn auth_redeem_one_time(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<RedeemQuery>,
) -> Response {
    let ua = headers
        .get(header::USER_AGENT)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("Browser");
    match state.web_auth.redeem_one_time_login(&q.code, ua) {
        Ok((secret, _view)) => {
            let cookie =
                WebAuthManager::build_set_cookie_header(&secret, is_https_request(&headers));
            let mut resp = (StatusCode::FOUND, [(header::LOCATION, "/")]).into_response();
            if let Ok(hv) = HeaderValue::from_str(&cookie) {
                resp.headers_mut().append(header::SET_COOKIE, hv);
            }
            resp
        }
        Err(err) => (
            StatusCode::UNAUTHORIZED,
            format!("One-time login link invalid or expired: {err}"),
        )
            .into_response(),
    }
}

pub(super) async fn api_auth_logout(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Response {
    if let Some(cookie_hdr) = headers.get(header::COOKIE).and_then(|v| v.to_str().ok())
        && let Some((sid, _)) = state.web_auth.verify_cookie_header_principal(cookie_hdr)
    {
        let _ = state.web_auth.revoke_session(&sid);
    }
    let clear = WebAuthManager::build_clear_cookie_header();
    let mut resp = Json(serde_json::json!({ "ok": true })).into_response();
    if let Ok(hv) = HeaderValue::from_str(&clear) {
        resp.headers_mut().append(header::SET_COOKIE, hv);
    }
    resp
}

pub(super) async fn api_auth_approve(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<TokenQuery>,
    Json(req): Json<ApprovePairingRequest>,
) -> Response {
    if !state.local_ipc || is_proxied_human_ingress(&state, &headers) {
        return (
            StatusCode::FORBIDDEN,
            Json(serde_json::json!({
                "ok": false,
                "error": "pairing approval is strictly restricted to local IPC (`anix-agent web approve`)"
            })),
        )
            .into_response();
    }
    if let Err(resp) = check_auth(&state, &headers, q.token.as_deref()) {
        return resp;
    }
    match state.web_auth.approve_pairing_code(&req.code, req.label) {
        Ok(session) => Json(serde_json::json!({
            "ok": true,
            "session": session,
        }))
        .into_response(),
        Err(err) => (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({
                "ok": false,
                "error": err.to_string(),
            })),
        )
            .into_response(),
    }
}

pub(super) async fn api_auth_login_ticket(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<TokenQuery>,
    body: axum::body::Bytes,
) -> Response {
    if !state.local_ipc || is_proxied_human_ingress(&state, &headers) {
        return (
            StatusCode::FORBIDDEN,
            Json(serde_json::json!({
                "ok": false,
                "error": "login ticket minting is strictly restricted to local IPC (`anix-agent web login`)"
            })),
        )
            .into_response();
    }
    if let Err(resp) = check_auth(&state, &headers, q.token.as_deref()) {
        return resp;
    }
    let req: LoginTicketRequest = if body.is_empty() {
        LoginTicketRequest::default()
    } else {
        serde_json::from_slice(&body).unwrap_or_default()
    };
    let ticket = state.web_auth.create_one_time_login(req.label);
    Json(serde_json::json!({
        "ok": true,
        "code": ticket.code,
        "expires_at": ticket.expires_at,
    }))
    .into_response()
}

pub(super) async fn api_auth_list_sessions(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<TokenQuery>,
) -> Response {
    let principal = match resolve_principal(&state, &headers, q.token.as_deref()) {
        Ok(p) => p,
        Err(resp) => return resp,
    };
    let mut sessions = state.web_auth.list_sessions();
    if !principal.is_admin() {
        let my_id = principal.canonical_id();
        sessions.retain(|s| s.principal.canonical_id() == my_id);
    }
    let pending = if state.local_ipc && !is_proxied_human_ingress(&state, &headers) {
        state.web_auth.list_pending_pairings()
    } else {
        Vec::new()
    };
    Json(serde_json::json!({
        "ok": true,
        "sessions": sessions,
        "pending_pairings": pending,
    }))
    .into_response()
}

pub(super) async fn api_auth_revoke_session(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<TokenQuery>,
    Path(id): Path<String>,
) -> Response {
    let principal = match resolve_principal(&state, &headers, q.token.as_deref()) {
        Ok(p) => p,
        Err(resp) => return resp,
    };
    if !principal.is_admin() {
        let my_id = principal.canonical_id();
        let owns_target = id != "all"
            && state
                .web_auth
                .list_sessions()
                .into_iter()
                .any(|s| s.session_id == id && s.principal.canonical_id() == my_id);
        if !owns_target {
            return json_err(
                StatusCode::FORBIDDEN,
                "non-admin users may only revoke their own browser sessions",
            );
        }
    }
    match state.web_auth.revoke_session(&id) {
        Ok(removed) => Json(serde_json::json!({
            "ok": true,
            "removed": removed,
        }))
        .into_response(),
        Err(err) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({
                "ok": false,
                "error": err.to_string(),
            })),
        )
            .into_response(),
    }
}
