//! Pluggable Auth Provider Runtime (`/api/auth/p/{id}/{*rest}` + `verify_path` forward-auth).
//!
//! Any POSIX Anix Plugin declaring both `"service"` and `"auth"` in `manifest.json` can act as
//! an interactive SSO/OIDC/Feishu/GitHub Auth Provider OR a stateless forward-auth verifier once
//! explicitly enabled in `~/.config/anix-agent/auth.toml` (or `ANIX_AUTH_PLUGINS`).
//!
//! Security boundary:
//! - Only host-enabled plugins are reachable on `/api/auth/p/{id}/{*rest}`.
//! - Only paths explicitly listed in `manifest.auth` (`login_path`, `callback_path`, `logout_path`)
//!   are exposed without an existing session cookie; every other route returns `404`.
//! - External plugins NEVER mint `LocalOwner` or roles outside their host-configured trust ceiling.

use std::collections::HashMap;
use std::sync::{Mutex as StdMutex, OnceLock};
use std::time::{Duration, Instant};

use axum::body::{Body, to_bytes};
use axum::extract::{Path, Request, State};
use axum::http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode, Uri, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use hive_auth::{Principal, ProxyPrincipalClaim, WebAuthManager, sha256_hex};
use hyper_util::rt::TokioIo;
use serde::{Deserialize, Serialize};
use tokio::net::TcpStream;
use workbench_core::auth_config::{
    ENV_AUTH_CONFIG, HostAuthConfig, default_auth_config_path, load_host_auth_config_from,
};
use workbench_core::plugins::{discover_plugins, load_plugin};

use super::auth::is_https_request;
use super::{AppState, json_err};

/// Load effective [`HostAuthConfig`] scoped to this `AppState`'s config directory (or `$ANIX_AUTH_CONFIG`).
pub(super) fn load_host_auth_config_for_state(state: &AppState) -> HostAuthConfig {
    let path = if let Ok(raw) = std::env::var(ENV_AUTH_CONFIG)
        && !raw.trim().is_empty()
    {
        std::path::PathBuf::from(raw.trim())
    } else if let Some(parent) = state.engine.plugin_permissions_path().parent() {
        parent.join("auth.toml")
    } else {
        default_auth_config_path()
    };
    load_host_auth_config_from(&path)
}

/// Special `Content-Type` returned by an Auth Plugin callback to instruct `anix-web` to clamp the
/// returned [`Principal`], mint a revocable `HttpOnly` cookie session, and redirect the browser.
pub const ANIX_AUTH_RESULT_CONTENT_TYPE: &str = "application/vnd.anix.auth-result+json";

const AUTH_PLUGIN_TIMEOUT: Duration = Duration::from_secs(15);
const AUTH_PLUGIN_MAX_REQ_BODY: usize = 64 * 1024;
const AUTH_PLUGIN_MAX_RESP_BODY: usize = 256 * 1024;
const VERIFY_CACHE_MAX_ENTRIES: usize = 512;

/// Public Auth Provider descriptor returned by `GET /api/auth/status` so WebUI renders dynamic
/// Sign-In options without hardcoding any specific IdP.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AuthProviderDescriptor {
    pub id: String,
    /// `"pairing"` | `"redirect"` | `"proxy"` | `"forward"`
    pub kind: String,
    pub label: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub icon: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub login_url: Option<String>,
}

#[derive(Debug, Deserialize)]
struct AuthPluginCallbackResult {
    principal: ProxyPrincipalClaim,
    #[serde(default)]
    ttl_secs: Option<u64>,
    #[serde(default)]
    label: Option<String>,
    #[serde(default)]
    redirect_to: Option<String>,
}

#[derive(Debug, Deserialize)]
struct AuthPluginVerifyResult {
    principal: ProxyPrincipalClaim,
}

#[derive(Debug, Clone)]
struct CachedVerifyEntry {
    principal: Principal,
    expires_at: Instant,
}

fn verify_cache() -> &'static StdMutex<HashMap<String, CachedVerifyEntry>> {
    static CACHE: OnceLock<StdMutex<HashMap<String, CachedVerifyEntry>>> = OnceLock::new();
    CACHE.get_or_init(|| StdMutex::new(HashMap::new()))
}

/// Build the ordered list of active Sign-In providers exposed on `GET /api/auth/status`.
pub(super) fn list_active_auth_providers(
    state: &AppState,
    cfg: &HostAuthConfig,
) -> Vec<AuthProviderDescriptor> {
    let mut out = Vec::new();
    if cfg.has_enabled_plugins() {
        let plugins_dir = state.engine.plugins_dir();
        for plugin in discover_plugins(&plugins_dir) {
            let Some(auth) = plugin.manifest.auth.as_ref() else {
                continue;
            };
            if cfg.enabled_plugin(&plugin.manifest.id).is_none() {
                continue;
            }
            if let Some(ref login_path) = auth.login_path {
                out.push(AuthProviderDescriptor {
                    id: plugin.manifest.id.clone(),
                    kind: "redirect".to_owned(),
                    label: auth.label.clone(),
                    icon: auth.icon.clone(),
                    login_url: Some(format!("/api/auth/p/{}{}", plugin.manifest.id, login_path)),
                });
            } else if auth.verify_path.is_some() {
                out.push(AuthProviderDescriptor {
                    id: plugin.manifest.id.clone(),
                    kind: "forward".to_owned(),
                    label: auth.label.clone(),
                    icon: auth.icon.clone(),
                    login_url: None,
                });
            }
        }
    }
    if cfg.signed_proxy.resolved_secret().is_some() {
        out.push(AuthProviderDescriptor {
            id: "signed-proxy".to_owned(),
            kind: "proxy".to_owned(),
            label: "Reverse Proxy SSO".to_owned(),
            icon: Some("shield-check".to_owned()),
            login_url: None,
        });
    }
    if cfg.local_pairing {
        out.push(AuthProviderDescriptor {
            id: "local-pairing".to_owned(),
            kind: "pairing".to_owned(),
            label: "Terminal Pairing Code".to_owned(),
            icon: Some("key-round".to_owned()),
            login_url: None,
        });
    }
    out
}

fn external_origin_from_headers(headers: &HeaderMap) -> Option<String> {
    let host = headers
        .get("x-forwarded-host")
        .or_else(|| headers.get(header::HOST))
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.chars().any(char::is_control))?;
    let proto = if is_https_request(headers) {
        "https"
    } else {
        "http"
    };
    Some(format!("{proto}://{host}"))
}

fn sanitize_redirect_target(raw: Option<&str>) -> String {
    let Some(s) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return "/".to_owned();
    };
    if s.starts_with('/') && !s.starts_with("//") && !s.contains('\\') && !s.chars().any(char::is_control) {
        s.to_owned()
    } else {
        "/".to_owned()
    }
}

/// Call a local Auth Plugin HTTP endpoint over loopback `127.0.0.1:<port>`.
async fn call_auth_plugin_http(
    port: u16,
    token: &str,
    method: Method,
    path_and_query: &str,
    src_headers: &HeaderMap,
    body_bytes: Vec<u8>,
) -> Result<(StatusCode, HeaderMap, Vec<u8>), String> {
    let stream = tokio::time::timeout(
        Duration::from_secs(5),
        TcpStream::connect(("127.0.0.1", port)),
    )
    .await
    .map_err(|_| "timed out connecting to auth plugin service".to_owned())?
    .map_err(|e| format!("connect auth plugin service: {e}"))?;

    let (mut sender, conn) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
        .await
        .map_err(|e| format!("auth plugin http1 handshake: {e}"))?;
    tokio::spawn(async move {
        let _ = conn.await;
    });

    let uri: Uri = path_and_query
        .parse()
        .map_err(|e| format!("invalid auth plugin path `{path_and_query}`: {e}"))?;
    let mut req_builder = hyper::Request::builder()
        .method(method)
        .uri(uri)
        .header(header::HOST, format!("127.0.0.1:{port}"))
        .header("x-anix-plugin-token", token);

    if let Some(origin) = external_origin_from_headers(src_headers) {
        req_builder = req_builder.header("x-anix-external-origin", origin);
    }

    for hdr_name in [
        header::COOKIE,
        header::AUTHORIZATION,
        header::USER_AGENT,
        header::CONTENT_TYPE,
        header::ACCEPT,
        HeaderName::from_static("x-forwarded-proto"),
        HeaderName::from_static("x-forwarded-host"),
        HeaderName::from_static("x-forwarded-for"),
        HeaderName::from_static("x-forwarded-user"),
        HeaderName::from_static("tailscale-user-login"),
        HeaderName::from_static("tailscale-user-name"),
    ] {
        for val in src_headers.get_all(&hdr_name) {
            req_builder = req_builder.header(&hdr_name, val.clone());
        }
    }

    let req = req_builder
        .body(Body::from(body_bytes))
        .map_err(|e| format!("build auth plugin request: {e}"))?;
    let resp = tokio::time::timeout(AUTH_PLUGIN_TIMEOUT, sender.send_request(req))
        .await
        .map_err(|_| "auth plugin request timed out".to_owned())?
        .map_err(|e| format!("auth plugin request failed: {e}"))?;

    let status = resp.status();
    let resp_headers = resp.headers().clone();
    let bytes = to_bytes(Body::new(resp.into_body()), AUTH_PLUGIN_MAX_RESP_BODY)
        .await
        .map_err(|e| format!("read auth plugin response: {e}"))?;
    Ok((status, resp_headers, bytes.to_vec()))
}

/// Public Auth Plugin endpoint (`ANY /api/auth/p/{id}/{*rest}`).
///
/// Only enabled Auth Plugins' explicitly declared `login_path`, `callback_path`, and `logout_path`
/// are accessible here; when a callback responds with `application/vnd.anix.auth-result+json`,
/// `anix-web` enforces host trust ceilings and mints a revocable `HttpOnly` session cookie.
pub(super) async fn api_auth_plugin_dispatch(
    State(state): State<AppState>,
    Path((plugin_id, rest)): Path<(String, String)>,
    req: Request,
) -> Response {
    let cfg = load_host_auth_config_for_state(&state);
    let Some(policy) = cfg.enabled_plugin(&plugin_id) else {
        return json_err(StatusCode::NOT_FOUND, "auth provider not enabled");
    };

    let plugins_dir = state.engine.plugins_dir();
    let plugin = match load_plugin(&plugins_dir, &plugin_id) {
        Ok(p) => p,
        Err(_) => return json_err(StatusCode::NOT_FOUND, "auth plugin not installed"),
    };
    let Some(ref auth_spec) = plugin.manifest.auth else {
        return json_err(StatusCode::NOT_FOUND, "plugin does not declare auth capability");
    };

    let rel_path = format!("/{}", rest.trim_start_matches('/'));
    if !auth_spec.is_public_route(&rel_path) {
        return json_err(StatusCode::NOT_FOUND, "auth plugin route not declared");
    }

    let (port, token) = match state.plugin_services.ensure_running(&plugin) {
        Ok(v) => v,
        Err(err) => {
            return json_err(
                StatusCode::BAD_GATEWAY,
                format!("failed starting auth plugin `{plugin_id}`: {err}"),
            );
        }
    };

    let method = req.method().clone();
    let query = req.uri().query().map(str::to_owned);
    let headers = req.headers().clone();
    let body_bytes = match to_bytes(req.into_body(), AUTH_PLUGIN_MAX_REQ_BODY).await {
        Ok(b) => b.to_vec(),
        Err(_) => return json_err(StatusCode::PAYLOAD_TOO_LARGE, "auth request body too large"),
    };

    let pq = match query.as_deref().filter(|q| !q.is_empty()) {
        Some(q) => format!("{rel_path}?{q}"),
        None => rel_path.clone(),
    };

    let (status, resp_headers, resp_bytes) =
        match call_auth_plugin_http(port, &token, method, &pq, &headers, body_bytes).await {
            Ok(v) => v,
            Err(err) => return json_err(StatusCode::BAD_GATEWAY, err),
        };

    // Intercept trusted Auth Plugin completion payload and mint a core-owned revocable cookie!
    let is_auth_result = status == StatusCode::OK
        && resp_headers
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|ct| ct.to_ascii_lowercase().starts_with(ANIX_AUTH_RESULT_CONTENT_TYPE));

    if is_auth_result {
        let parsed: AuthPluginCallbackResult = match serde_json::from_slice(&resp_bytes) {
            Ok(v) => v,
            Err(err) => {
                return json_err(
                    StatusCode::BAD_GATEWAY,
                    format!("invalid auth-result JSON from plugin `{plugin_id}`: {err}"),
                );
            }
        };
        let principal = match parsed.principal.into_clamped_principal(
            &plugin_id,
            policy.trust_domain.as_deref(),
            &policy.allowed_roles,
        ) {
            Ok(p) => p,
            Err(err) => {
                return json_err(
                    StatusCode::FORBIDDEN,
                    format!("auth plugin `{plugin_id}` principal rejected: {err}"),
                );
            }
        };
        let ua = headers
            .get(header::USER_AGENT)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("Browser");
        let ttl = parsed.ttl_secs.or(policy.default_ttl_secs);
        let (secret, view) = match state.web_auth.issue_session_for_principal(
            principal,
            plugin_id.clone(),
            parsed.label,
            ua,
            ttl,
        ) {
            Ok(v) => v,
            Err(err) => {
                return json_err(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    format!("failed issuing session: {err}"),
                );
            }
        };
        let max_age = view.expires_at.saturating_sub(view.created_at);
        let cookie = WebAuthManager::build_set_cookie_header_with_options(
            &secret,
            is_https_request(&headers),
            max_age,
            true, // SameSite=Lax so top-level cross-site OIDC redirects land smoothly!
        );
        let redirect_to = sanitize_redirect_target(parsed.redirect_to.as_deref());
        let mut resp = (StatusCode::FOUND, [(header::LOCATION, redirect_to)]).into_response();
        // Forward any cookie-clearing headers emitted by the plugin (e.g. clearing transient OIDC state cookie).
        for sc in resp_headers.get_all(header::SET_COOKIE) {
            resp.headers_mut().append(header::SET_COOKIE, sc.clone());
        }
        if let Ok(hv) = HeaderValue::from_str(&cookie) {
            resp.headers_mut().append(header::SET_COOKIE, hv);
        }
        return resp;
    }

    // Standard pass-through (e.g. 302 redirect to external OIDC IdP + transient PKCE/state cookie).
    let mut out_resp = (status, resp_bytes).into_response();
    for hdr_name in [
        header::LOCATION,
        header::CONTENT_TYPE,
        header::CACHE_CONTROL,
        header::SET_COOKIE,
    ] {
        for val in resp_headers.get_all(&hdr_name) {
            out_resp.headers_mut().append(&hdr_name, val.clone());
        }
    }
    out_resp
}

fn verify_cache_key(
    plugin_id: &str,
    policy: &workbench_core::auth_config::AuthPluginHostPolicy,
    headers: &HeaderMap,
) -> Option<String> {
    let mut material = String::new();
    let mut has_any = false;
    for name in [
        header::COOKIE,
        header::AUTHORIZATION,
        HeaderName::from_static("x-forwarded-user"),
        HeaderName::from_static("tailscale-user-login"),
    ] {
        if let Some(val) = headers.get(&name).and_then(|v| v.to_str().ok())
            && !val.trim().is_empty()
        {
            has_any = true;
            material.push_str(name.as_str());
            material.push('=');
            material.push_str(val.trim());
            material.push('\n');
        }
    }
    if !has_any {
        return None;
    }
    material.push_str("td=");
    material.push_str(policy.trust_domain.as_deref().unwrap_or(""));
    material.push('\n');
    material.push_str("roles=");
    material.push_str(&policy.allowed_roles.join(","));
    material.push('\n');
    Some(format!("{plugin_id}:{}", sha256_hex(material.as_bytes())))
}

/// Synchronous cache lookup used by `authz::resolve_principal` after `forward_auth_middleware`
/// has evaluated any enabled `verify_path` forward-auth plugins for this request.
pub(super) fn lookup_cached_verify_principal(
    cfg: &HostAuthConfig,
    headers: &HeaderMap,
) -> Option<Principal> {
    if !cfg.has_enabled_plugins() {
        return None;
    }
    let now = Instant::now();
    let cache = verify_cache().lock().ok()?;
    for (plugin_id, policy) in &cfg.plugins {
        if !policy.enabled {
            continue;
        }
        let Some(key) = verify_cache_key(plugin_id, policy, headers) else {
            continue;
        };
        if let Some(entry) = cache.get(&key)
            && entry.expires_at > now
        {
            return Some(entry.principal.clone());
        }
    }
    None
}

/// Lightweight Axum middleware that populates `verify_cache` for enabled forward-auth plugins
/// (`manifest.auth.verify_path`). O(1) instant no-op when no `verify_path` plugins are enabled.
pub(super) async fn forward_auth_middleware(
    State(state): State<AppState>,
    req: Request,
    next: Next,
) -> Response {
    if state.local_ipc && !super::authz::is_proxied_human_ingress(&state, req.headers()) {
        return next.run(req).await;
    }
    let cfg = load_host_auth_config_for_state(&state);
    if !cfg.has_enabled_plugins() {
        return next.run(req).await;
    }
    // Fast path: already authenticated via core `anix_session` cookie or already cached.
    if let Some(cookie) = req.headers().get(header::COOKIE).and_then(|v| v.to_str().ok())
        && state.web_auth.verify_cookie_header_principal(cookie).is_some()
    {
        return next.run(req).await;
    }
    if lookup_cached_verify_principal(&cfg, req.headers()).is_some() {
        return next.run(req).await;
    }

    let plugins_dir = state.engine.plugins_dir();
    for (plugin_id, policy) in &cfg.plugins {
        if !policy.enabled {
            continue;
        }
        let Ok(plugin) = load_plugin(&plugins_dir, plugin_id) else {
            continue;
        };
        let Some(ref auth_spec) = plugin.manifest.auth else {
            continue;
        };
        let Some(ref verify_path) = auth_spec.verify_path else {
            continue;
        };
        let Some(cache_key) = verify_cache_key(plugin_id, policy, req.headers()) else {
            continue;
        };
        let Ok((port, token)) = state.plugin_services.ensure_running(&plugin) else {
            continue;
        };
        if let Ok((StatusCode::OK, _, bytes)) = call_auth_plugin_http(
            port,
            &token,
            Method::GET,
            verify_path,
            req.headers(),
            Vec::new(),
        )
        .await
            && let Ok(parsed) = serde_json::from_slice::<AuthPluginVerifyResult>(&bytes)
            && let Ok(principal) = parsed.principal.into_clamped_principal(
                plugin_id,
                policy.trust_domain.as_deref(),
                &policy.allowed_roles,
            )
        {
            let ttl = Duration::from_secs(auth_spec.verify_cache_secs.max(2));
            if let Ok(mut cache) = verify_cache().lock() {
                if cache.len() >= VERIFY_CACHE_MAX_ENTRIES {
                    let now = Instant::now();
                    cache.retain(|_, v| v.expires_at > now);
                    if cache.len() >= VERIFY_CACHE_MAX_ENTRIES {
                        cache.clear();
                    }
                }
                cache.insert(
                    cache_key,
                    CachedVerifyEntry {
                        principal,
                        expires_at: Instant::now() + ttl,
                    },
                );
            }
            break;
        }
    }

    next.run(req).await
}
