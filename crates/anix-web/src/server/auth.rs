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
    let cookie_ok = headers
        .get(header::COOKIE)
        .and_then(|v| v.to_str().ok())
        .and_then(|c| state.web_auth.verify_cookie_header(c))
        .is_some();
    let authenticated = !state.auth_required || cookie_ok;
    (
        [
            (header::CONTENT_TYPE, "application/json"),
            (header::CACHE_CONTROL, "no-store, no-cache, must-revalidate"),
        ],
        serde_json::to_vec(&serde_json::json!({
            "ok": true,
            "auth_required": state.auth_required,
            "authenticated": authenticated,
            "pairing_enabled": true,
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

pub(super) async fn api_auth_logout() -> Response {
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
    if !state.local_ipc {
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
    if !state.local_ipc {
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
    if let Err(resp) = check_auth(&state, &headers, q.token.as_deref()) {
        return resp;
    }
    let sessions = state.web_auth.list_sessions();
    let pending = if state.local_ipc {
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
    if let Err(resp) = check_auth(&state, &headers, q.token.as_deref()) {
        return resp;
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

/// True when the incoming HTTP/WS request originated from an authenticated human WebUI surface
/// (`!state.local_ipc` standalone WebUI, `proxy.rs` stamping `x-anix-ingress: human`, or an
/// authenticated cluster `Admin` forwarding a remote WebUI session).
pub(super) fn is_trusted_human_ingress(state: &AppState, headers: &HeaderMap) -> bool {
    if !state.local_ipc {
        return true;
    }
    headers
        .get("x-anix-ingress")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.trim().eq_ignore_ascii_case("human"))
}

/// Derive an authoritative [`workbench_proto::PromptOrigin`] for `POST /api/sessions/{id}/send`.
///
/// Never allows untrusted callers (MCP, CLI, remote non-human peers, or requests with explicit
/// `from_session` / `hop > 0`) to claim `Human` provenance, and binds remote `node_id` strictly to
/// the cryptographically verified Hive caller rather than self-reported `from_session` prefixes.
pub(super) fn resolve_send_prompt_origin(
    state: &AppState,
    headers: &HeaderMap,
    from_session: Option<&str>,
    hop: u8,
) -> workbench_proto::PromptOrigin {
    let (verified_caller, is_remote) = verified_audit_caller(state, headers);
    let clean_from = from_session.map(str::trim).filter(|s| !s.is_empty());
    if clean_from.is_none() && hop == 0 && is_trusted_human_ingress(state, headers) {
        return workbench_proto::PromptOrigin::Human;
    }
    let (node_id, session_id) = if is_remote {
        let bare_sid = clean_from.map(|raw| {
            raw.rsplit_once(':')
                .map(|(_, sid)| sid.trim())
                .filter(|s| !s.is_empty())
                .unwrap_or(raw)
                .to_owned()
        });
        (Some(verified_caller), bare_sid)
    } else {
        match clean_from {
            Some(raw) => match raw.split_once(':') {
                Some((n, sid)) if !n.trim().is_empty() && !sid.trim().is_empty() => {
                    (Some(n.trim().to_owned()), Some(sid.trim().to_owned()))
                }
                _ => (None, Some(raw.to_owned())),
            },
            None => (None, None),
        }
    };
    workbench_proto::PromptOrigin::Agent {
        node_id,
        session_id,
        hop: hop.saturating_add(1),
    }
}
