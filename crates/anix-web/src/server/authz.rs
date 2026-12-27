//! Single-Source Principal Resolution, Authorization Policy, and Fog-of-War Visibility Filters.
//!
//! All HTTP & WebSocket endpoints derive the caller's authoritative [`Principal`] through
//! [`resolve_principal`] and evaluate management, approval, and visibility permissions here
//! so native WebUI routes (`/bots`, `/s/<sid>`, `/api/sessions/*/approve`, `/ws`) and external
//! plugins (e.g. Eidren IM approval cards) enforce the exact same security boundary.

use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use hive_auth::{
    HEADER_PROXY_PRINCIPAL, HEADER_PROXY_PRINCIPAL_SIG, NodeRole, Principal, ct_eq, now_unix_secs,
    verify_proxy_principal,
};
use workbench_core::bots::{BotExportScope, BotSpec, BotStore};

use super::auth_providers::{
    list_active_auth_providers, load_host_auth_config_for_state, lookup_cached_verify_principal,
};
use super::{AppState, json_err, verified_audit_caller};

/// True when a request arriving on `host.web.sock` (`state.local_ipc`) was proxied by
/// `anix-agent web` (`proxy.rs`) on behalf of an external browser/reverse-proxy, rather than a
/// direct local CLI/TUI/MCP process on the `0600` Unix socket.
pub(super) fn is_proxied_human_ingress(state: &AppState, headers: &HeaderMap) -> bool {
    state.local_ipc
        && headers
            .get("x-anix-ingress")
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| v.trim().eq_ignore_ascii_case("human"))
}

/// Effective `auth_required` flag for this request, honoring `anix-agent web`'s bind policy
/// (`x-anix-external-auth-required: 1`) in split-process `daemon + web` deployments.
pub(super) fn effective_auth_required(state: &AppState, headers: &HeaderMap) -> bool {
    state.auth_required
        || (is_proxied_human_ingress(state, headers)
            && headers
                .get("x-anix-external-auth-required")
                .and_then(|v| v.to_str().ok())
                .is_some_and(|v| {
                    let t = v.trim();
                    t == "1" || t.eq_ignore_ascii_case("true")
                }))
}

/// Resolve the authoritative [`Principal`] for an incoming HTTP or WebSocket request.
///
/// Resolution order (fail-closed):
/// 1. Local IPC (`host.web.sock`): validates `internal_ipc_token` if set; resolves as
///    `Principal::Node` when `x-anix-verified-caller` was stamped by `anix-hive`. Direct local
///    CLI/TUI/MCP IPC (without `x-anix-ingress: human`) resolves to `LocalOwner`. Requests proxied
///    by `anix-agent web` (`x-anix-ingress: human`) fall through to steps 2-6 identically to
///    single-process mode.
/// 2. Built-in `signed-proxy` (`X-Anix-Principal` + HMAC `X-Anix-Principal-Sig`): when configured
///    and header present, verifies signature & timestamp skew and clamps to host trust ceiling.
///    An invalid/tampered signature ALWAYS fails closed with `401`.
/// 3. Browser `anix_session` `HttpOnly` cookie (either `local-pairing` `LocalOwner` or a
///    clamped `Principal::User` minted by an enabled Auth Plugin callback).
/// 4. Enabled forward-auth plugin `verify_path` result cached by `forward_auth_middleware`.
/// 5. Zero-friction loopback dev fallback (`!effective_auth_required && !cfg.enforces_strict_auth()`)
///    -> `LocalOwner`.
/// 6. Otherwise `401 Unauthorized` including active `providers` descriptors.
pub(super) fn resolve_principal(
    state: &AppState,
    headers: &HeaderMap,
    query_token: Option<&str>,
) -> Result<Principal, Response> {
    if state.local_ipc {
        if let Some(expected) = state.internal_ipc_token.as_deref() {
            let bearer_ok = headers
                .get(header::AUTHORIZATION)
                .and_then(|v| v.to_str().ok())
                .and_then(|s| s.strip_prefix("Bearer "))
                .is_some_and(|auth| ct_eq(auth.as_bytes(), expected.as_bytes()));
            let hdr_ok = headers
                .get("x-anix-internal-ipc-token")
                .and_then(|v| v.to_str().ok())
                .is_some_and(|auth| ct_eq(auth.as_bytes(), expected.as_bytes()));
            let query_ok =
                query_token.is_some_and(|qt| ct_eq(qt.as_bytes(), expected.as_bytes()));
            if !bearer_ok && !hdr_ok && !query_ok {
                return Err((
                    StatusCode::UNAUTHORIZED,
                    [(header::CONTENT_TYPE, "application/json")],
                    r#"{"ok":false,"error":"internal IPC authentication required"}"#,
                )
                    .into_response());
            }
        }
        if let Some(remote_id) = headers
            .get("x-anix-verified-caller")
            .and_then(|v| v.to_str().ok())
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let role = headers
                .get("x-anix-verified-role")
                .and_then(|v| v.to_str().ok())
                .and_then(|r| NodeRole::parse(r).ok())
                .unwrap_or(NodeRole::Worker);
            return Ok(Principal::Node {
                node_id: remote_id.to_owned(),
                role,
                tags: Vec::new(),
                trust_domain: hive_auth::TRUST_DOMAIN_LOCAL.to_owned(),
            });
        }
        if !is_proxied_human_ingress(state, headers) {
            return Ok(Principal::LocalOwner);
        }
    }

    let cfg = load_host_auth_config_for_state(state);

    // 1. HMAC-signed reverse-proxy Principal headers (`signed-proxy`).
    if let Some(secret) = cfg.signed_proxy.resolved_secret() {
        let raw_payload = headers
            .get(HEADER_PROXY_PRINCIPAL)
            .and_then(|v| v.to_str().ok());
        let raw_sig = headers
            .get(HEADER_PROXY_PRINCIPAL_SIG)
            .and_then(|v| v.to_str().ok());
        if raw_payload.is_some() || raw_sig.is_some() {
            let (Some(p), Some(s)) = (raw_payload, raw_sig) else {
                return Err(unauthorized_response(
                    state,
                    &cfg,
                    "incomplete signed-proxy principal headers",
                ));
            };
            let claim = verify_proxy_principal(
                &secret,
                p,
                s,
                now_unix_secs(),
                cfg.signed_proxy.max_skew_secs,
            )
            .map_err(|err| unauthorized_response(state, &cfg, &err))?;
            let principal = claim
                .into_clamped_principal(
                    "signed-proxy",
                    Some(cfg.signed_proxy.trust_domain.as_str()),
                    &cfg.signed_proxy.allowed_roles,
                )
                .map_err(|err| unauthorized_response(state, &cfg, &err))?;
            return Ok(principal);
        }
    }

    // 2. Core-owned revocable `HttpOnly` session cookie (local-pairing OR Auth Plugin SSO).
    if let Some(cookie_hdr) = headers.get(header::COOKIE).and_then(|v| v.to_str().ok())
        && let Some((_sid, principal)) = state.web_auth.verify_cookie_header_principal(cookie_hdr)
    {
        return Ok(principal);
    }

    // 3. Enabled forward-auth plugin `verify_path` cache.
    if let Some(principal) = lookup_cached_verify_principal(&cfg, headers) {
        return Ok(principal);
    }

    // 4. Loopback dev fallback when neither `--auth` nor strict external auth is configured.
    if !effective_auth_required(state, headers) && !cfg.enforces_strict_auth() {
        return Ok(Principal::LocalOwner);
    }

    Err(unauthorized_response(
        state,
        &cfg,
        "authentication required",
    ))
}

fn unauthorized_response(
    state: &AppState,
    cfg: &workbench_core::auth_config::HostAuthConfig,
    message: &str,
) -> Response {
    let providers = list_active_auth_providers(state, cfg);
    let auth_mode = providers
        .first()
        .map(|p| p.kind.as_str())
        .unwrap_or("pairing");
    let body = serde_json::json!({
        "ok": false,
        "error": message,
        "auth_mode": auth_mode,
        "providers": providers,
    });
    (
        StatusCode::UNAUTHORIZED,
        [(header::CONTENT_TYPE, "application/json")],
        serde_json::to_vec(&body).unwrap_or_default(),
    )
        .into_response()
}

/// Enforce administrative privileges (`LocalOwner`, `Node(Admin)`, or `User(role: admin)`).
pub(super) fn require_admin(principal: &Principal, action: &str) -> Result<(), Response> {
    if principal.is_admin() {
        Ok(())
    } else {
        Err(json_err(
            StatusCode::FORBIDDEN,
            format!("administrator permission required to {action}"),
        ))
    }
}

/// Fog-of-War visibility check: may `principal` discover/view `bot` metadata & card?
pub(super) fn can_view_bot(principal: &Principal, bot: &BotSpec) -> bool {
    if principal.is_admin() {
        return true;
    }
    if bot.approvers.iter().any(|r| principal.matches_rule(r)) {
        return true;
    }
    if !bot.allowed_members.is_empty() {
        return bot.allowed_members.iter().any(|r| principal.matches_rule(r));
    }
    match bot.export {
        BotExportScope::Private => false,
        BotExportScope::Federated => !principal.trust_domain().eq_ignore_ascii_case("public"),
        BotExportScope::Public => true,
    }
}

/// Fog-of-War chat/session boundary: visible public card != readable private bot session!
pub(super) fn can_access_bot_session(principal: &Principal, bot: &BotSpec) -> bool {
    if principal.is_admin() {
        return true;
    }
    if bot.approvers.iter().any(|r| principal.matches_rule(r)) {
        return true;
    }
    if !bot.allowed_members.is_empty() {
        return bot.allowed_members.iter().any(|r| principal.matches_rule(r));
    }
    match bot.export {
        BotExportScope::Private => false,
        BotExportScope::Federated | BotExportScope::Public => {
            !principal.trust_domain().eq_ignore_ascii_case("public")
        }
    }
}

/// Authoritative approval permission check for a Bot's HITL requests, tool approvals, and async questions.
///
/// Fail-closed default: when `bot.approvers` is empty, only `LocalOwner` and `role:admin` may approve.
pub(super) fn can_approve_bot(principal: &Principal, bot: &BotSpec) -> bool {
    if principal.is_local_owner() {
        return true;
    }
    if bot.approvers.is_empty() {
        return principal.is_admin();
    }
    bot.approvers.iter().any(|rule| principal.matches_rule(rule))
}

/// Fog-of-War visibility check for a Workbench session based on `SessionMeta.source`.
pub(super) fn can_view_session(
    principal: &Principal,
    session_source: Option<&str>,
    bot_store: &BotStore,
) -> bool {
    if principal.is_admin() {
        return true;
    }
    let Some(src) = session_source.map(str::trim).filter(|s| !s.is_empty()) else {
        // Legacy/local owner sessions without explicit user ownership are hidden from non-admins.
        return false;
    };
    if let Some(bot_id) = src.strip_prefix("bot:") {
        return bot_store
            .load(bot_id)
            .is_ok_and(|bot| can_access_bot_session(principal, &bot));
    }
    if let Some(owner_id) = src.strip_prefix("principal:") {
        return owner_id == principal.canonical_id();
    }
    false
}

/// Authoritative approval permission check for session-level tool approvals & async questions.
///
/// Automatically resolves `source == "bot:<id>"` back to `BotSpec.approvers` so members cannot
/// bypass Bot approval policies by calling `/api/sessions/{sid}/approve` or WebSocket directly!
pub(super) fn can_approve_session(
    principal: &Principal,
    session_source: Option<&str>,
    bot_store: &BotStore,
) -> bool {
    if principal.is_local_owner() {
        return true;
    }
    if let Some(bot_id) = session_source.and_then(|s| s.trim().strip_prefix("bot:")) {
        return match bot_store.load(bot_id) {
            Ok(bot) => can_approve_bot(principal, &bot),
            Err(_) => principal.is_admin(),
        };
    }
    if let Some(owner_id) = session_source.and_then(|s| s.trim().strip_prefix("principal:")) {
        if owner_id == principal.canonical_id() {
            return true;
        }
    }
    principal.is_admin()
}

/// Resolve a session's ownership source (`"bot:<id>"` or `"principal:<canonical>"`) for
/// single-source Fog-of-War & approval enforcement across HTTP and WebSocket handlers.
pub(super) fn resolve_session_source(
    engine: &crate::engine::WorkbenchEngine,
    session_id: &str,
    bot_store: &BotStore,
) -> Option<String> {
    if let Some(bot) = bot_store
        .list()
        .into_iter()
        .find(|b| b.session_id.as_deref() == Some(session_id))
    {
        return Some(format!("bot:{}", bot.id));
    }
    engine
        .list_sessions_filtered(true)
        .into_iter()
        .find(|s| s.id == session_id)
        .and_then(|s| s.source)
}

/// Enforce Fog-of-War visibility on a session ID for non-admin principals (`404 Not Found` on deny
/// so foreign session IDs cannot be probed across users).
pub(super) fn ensure_session_view(
    engine: &crate::engine::WorkbenchEngine,
    principal: &Principal,
    session_id: &str,
) -> Result<(), Response> {
    if principal.is_admin() {
        return Ok(());
    }
    let bot_store = BotStore::open_default();
    let source = resolve_session_source(engine, session_id, &bot_store);
    if can_view_session(principal, source.as_deref(), &bot_store) {
        Ok(())
    } else {
        Err(json_err(StatusCode::NOT_FOUND, "session not found"))
    }
}

/// Derive authoritative `resolved_by` audit identity (prevents non-owner users from spoofing).
pub(super) fn authoritative_resolved_by(
    principal: &Principal,
    requested: Option<&str>,
) -> String {
    if principal.is_local_owner()
        && let Some(clean) = requested.map(str::trim).filter(|s| !s.is_empty())
    {
        return clean.to_owned();
    }
    principal.audit_label()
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
    intent: Option<workbench_proto::AgentMessageIntent>,
    message_id: Option<String>,
    in_reply_to: Option<String>,
) -> workbench_proto::PromptOrigin {
    let (verified_caller, is_remote) = verified_audit_caller(state, headers);
    let clean_from = from_session.map(str::trim).filter(|s| !s.is_empty());
    if clean_from.is_none()
        && hop == 0
        && intent.is_none()
        && in_reply_to.is_none()
        && is_trusted_human_ingress(state, headers)
    {
        return workbench_proto::PromptOrigin::Human;
    }
    let (node_id, session_id) = if is_remote {
        let bare_sid = clean_from.map(|raw| {
            if let Ok(workbench_proto::ParsedSendTarget::Bot { bot_id, .. }) =
                workbench_proto::parse_send_target(raw)
            {
                return format!("bot:{bot_id}");
            }
            raw.rsplit_once(':')
                .map(|(_, sid)| sid.trim())
                .filter(|s| !s.is_empty())
                .unwrap_or(raw)
                .to_owned()
        });
        (Some(verified_caller), bare_sid)
    } else {
        match clean_from {
            Some(raw) => {
                if let Ok(workbench_proto::ParsedSendTarget::Bot { node, bot_id }) =
                    workbench_proto::parse_send_target(raw)
                {
                    (node, Some(format!("bot:{bot_id}")))
                } else {
                    match raw.split_once(':') {
                        Some((n, sid)) if !n.trim().is_empty() && !sid.trim().is_empty() => {
                            (Some(n.trim().to_owned()), Some(sid.trim().to_owned()))
                        }
                        _ => (None, Some(raw.to_owned())),
                    }
                }
            }
            None => (None, None),
        }
    };
    workbench_proto::PromptOrigin::Agent {
        node_id,
        session_id,
        hop: hop.saturating_add(1),
        intent,
        message_id,
        in_reply_to,
    }
}

/// Returns `true` only when the HTTP caller matches the target delegated child's true owning
/// parent session so third-party peer `send`/`wait` calls cannot suppress the real parent's
/// automatic wakeup or mark its completion as consumed.
pub(super) fn is_true_parent_owner(
    state: &AppState,
    headers: &HeaderMap,
    from_session: Option<&str>,
    parent_node: Option<&str>,
    parent_session_id: Option<&str>,
) -> bool {
    let Some(expected_parent_sid) = parent_session_id.map(str::trim).filter(|s| !s.is_empty())
    else {
        return false;
    };
    let (verified_caller, is_remote) = verified_audit_caller(state, headers);
    let clean_from = from_session.map(str::trim).filter(|s| !s.is_empty());
    let local_node = state.hive.as_ref().map(|h| h.mesh_shared.node_id.as_str());
    let expected_remote_node = parent_node
        .map(str::trim)
        .filter(|n| !n.is_empty() && !n.eq_ignore_ascii_case("local") && local_node != Some(*n));

    if let Some(exp_node) = expected_remote_node {
        if !is_remote || !verified_caller.eq_ignore_ascii_case(exp_node) {
            return false;
        }
        let caller_sid = clean_from.map(|raw| {
            raw.rsplit_once(':')
                .map(|(_, s)| s.trim())
                .filter(|s| !s.is_empty())
                .unwrap_or(raw)
        });
        caller_sid.is_none_or(|sid| sid == expected_parent_sid)
    } else {
        if is_remote {
            return false;
        }
        let Some(raw) = clean_from else {
            return false;
        };
        let caller_sid = raw
            .rsplit_once(':')
            .map(|(_, s)| s.trim())
            .filter(|s| !s.is_empty())
            .unwrap_or(raw);
        caller_sid == expected_parent_sid
    }
}
