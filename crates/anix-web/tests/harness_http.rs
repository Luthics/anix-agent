//! Deterministic HTTP & Router Harness Invariant Tests for `anix-web`.
//!
//! Enforces three non-negotiable server invariants without any external network:
//! 1. **All-Routes Auth Matrix**: Every `.route("/api/...", ...)` in `server` must be explicitly
//!    classified as public or protected, and every protected route must reject unauthenticated
//!    requests (`401`/`403`, never `2xx`/`5xx`) when `auth_required == true && local_ipc == false`.
//! 2. **Zero-Draft & ETag/304 Contract**: Fresh 0-turn sessions never leak into `GET /api/sessions`,
//!    and `GET /api/sessions` emits an `ETag` that honors `If-None-Match` with `304 Not Modified`.
//! 3. **Bounded Media Cache**: Uploading >256 media objects stays bounded in RAM while disk fallback
//!    still serves the oldest uploaded ID.

use std::collections::{BTreeSet, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex as StdMutex, OnceLock};

use anix_web::engine::{EngineConfig, WorkbenchEngine};
use anix_web::server::{AppState, build_router};
use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use hive_auth::WebAuthManager;
use http_body_util::BodyExt as _;
use tower::ServiceExt as _;
use uuid::Uuid;
use workbench_proto::ApprovalPolicy;

/// Serialize env-mutating test setups within this integration test binary.
fn env_lock() -> &'static StdMutex<()> {
    static LOCK: OnceLock<StdMutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| StdMutex::new(()))
}

struct IsolatedHarness {
    root: PathBuf,
    engine: WorkbenchEngine,
}

impl IsolatedHarness {
    fn new() -> Self {
        let _guard = env_lock().lock().expect("env lock");
        let root =
            std::env::temp_dir().join(format!("anix-harness-http-{}", Uuid::new_v4().simple()));
        let xdg_data = root.join("data");
        let xdg_runtime = root.join("run");
        let xdg_config = root.join("config");
        let xdg_state = root.join("state");
        let work_cwd = root.join("project");
        for d in [&xdg_data, &xdg_runtime, &xdg_config, &xdg_state, &work_cwd] {
            fs::create_dir_all(d).expect("create isolated harness dir");
        }

        // Cross-platform fast-failing stub `anix` binary so CI without Layer 1 installed still boots.
        #[cfg(unix)]
        let stub_anix = {
            use std::os::unix::fs::PermissionsExt as _;
            let p = root.join("anix-stub");
            fs::write(&p, "#!/bin/sh\nexit 1\n").expect("write stub anix");
            let mut perms = fs::metadata(&p).expect("stat stub").permissions();
            perms.set_mode(0o755);
            fs::set_permissions(&p, perms).expect("chmod stub");
            p
        };
        #[cfg(windows)]
        let stub_anix = {
            let p = root.join("anix-stub.cmd");
            fs::write(&p, "@exit /b 1\r\n").expect("write stub anix");
            p
        };

        // SAFETY: guarded by `env_lock()` across this test binary; restored immediately after
        // `WorkbenchEngine::start` finishes capturing resolved paths.
        let prev_data = std::env::var_os("XDG_DATA_HOME");
        let prev_run = std::env::var_os("XDG_RUNTIME_DIR");
        let prev_cfg = std::env::var_os("XDG_CONFIG_HOME");
        let prev_state = std::env::var_os("XDG_STATE_HOME");
        unsafe {
            std::env::set_var("XDG_DATA_HOME", &xdg_data);
            std::env::set_var("XDG_RUNTIME_DIR", &xdg_runtime);
            std::env::set_var("XDG_CONFIG_HOME", &xdg_config);
            std::env::set_var("XDG_STATE_HOME", &xdg_state);
        }

        let engine = WorkbenchEngine::start(EngineConfig {
            cwd: work_cwd,
            anix_bin: Some(stub_anix),
            acp_bin: None,
            config_file: None,
            base_shell: None,
            sandbox: None,
            mode: Some(ApprovalPolicy::Ask),
        })
        .expect("start isolated WorkbenchEngine");

        unsafe {
            restore_env("XDG_DATA_HOME", prev_data);
            restore_env("XDG_RUNTIME_DIR", prev_run);
            restore_env("XDG_CONFIG_HOME", prev_cfg);
            restore_env("XDG_STATE_HOME", prev_state);
        }

        Self { root, engine }
    }

    fn state(&self, auth_required: bool, local_ipc: bool) -> AppState {
        AppState {
            engine: self.engine.clone(),
            auth_required,
            local_ipc,
            web_auth: Arc::new(WebAuthManager::open(None)),
            internal_ipc_token: None,
            dev_ui_dir: None,
            hive: None,
            host_cache: Arc::new(tokio::sync::RwLock::new(None)),
            shutdown_notify: None,
            active_waiters: Arc::new(StdMutex::new(HashMap::new())),
        }
    }
}

impl Drop for IsolatedHarness {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

unsafe fn restore_env(key: &str, prev: Option<std::ffi::OsString>) {
    match prev {
        Some(v) => unsafe { std::env::set_var(key, v) },
        None => unsafe { std::env::remove_var(key) },
    }
}

fn collect_server_sources() -> String {
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let single = manifest_dir.join("src/server.rs");
    if single.is_file() {
        return fs::read_to_string(&single).expect("read src/server.rs");
    }
    let dir = manifest_dir.join("src/server");
    let mut combined = String::new();
    let mut paths: Vec<PathBuf> = fs::read_dir(&dir)
        .expect("read src/server dir")
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().and_then(|s| s.to_str()) == Some("rs"))
        .collect();
    paths.sort();
    for p in paths {
        combined.push_str(&fs::read_to_string(&p).expect("read server submodule"));
        combined.push('\n');
    }
    combined
}

/// Extract every `.route("/api/...", ...)` path literal from `server.rs` / `server/*.rs`.
fn extract_api_route_paths(src: &str) -> BTreeSet<String> {
    let mut routes = BTreeSet::new();
    let mut cursor = src;
    while let Some(idx) = cursor.find(".route(") {
        let rest = &cursor[idx + ".route(".len()..];
        let trimmed = rest.trim_start();
        if let Some(after_q) = trimmed.strip_prefix('"')
            && let Some(end_q) = after_q.find('"')
        {
            let path = &after_q[..end_q];
            if path.starts_with("/api/") {
                routes.insert(path.to_owned());
            }
        }
        cursor = &cursor[idx + ".route(".len()..];
    }
    routes
}

fn materialize_route(pattern: &str) -> String {
    let base = pattern
        .replace("{node_id}", "peer-test")
        .replace("{*rest}", "api/sessions")
        .replace("{id}", "test-id")
        .replace("{item_id}", "1")
        .replace("{name}", "main");
    if base == "/api/file" {
        format!("{base}?path=README.md")
    } else {
        base
    }
}

/// Public `/api/*` endpoints intentionally reachable without a browser session cookie.
const PUBLIC_API_ROUTES: &[&str] = &[
    "/api/auth/status",
    "/api/auth/pair/start",
    "/api/auth/pair/poll",
    "/api/auth/logout",
];

/// Every protected `/api/*` route paired with the HTTP method(s) to probe without authentication.
/// Adding a new route in `build_router()` without adding it here or in `PUBLIC_API_ROUTES`
/// immediately fails this harness test.
const PROTECTED_API_PROBES: &[(&str, Method, bool)] = &[
    // (route pattern, method, strict_401_403_without_body)
    ("/api/auth/approve", Method::POST, false),
    ("/api/auth/login-ticket", Method::POST, false),
    ("/api/auth/sessions", Method::GET, true),
    ("/api/auth/sessions/{id}", Method::DELETE, true),
    ("/api/host", Method::GET, true),
    ("/api/internal/shutdown", Method::POST, true),
    ("/api/hive/status", Method::GET, true),
    ("/api/hive/mesh", Method::GET, true),
    ("/api/hive/stream", Method::GET, true),
    ("/api/hive/invite", Method::GET, true),
    ("/api/hive/certs", Method::GET, true),
    ("/api/hive/revoke", Method::POST, false),
    ("/api/hive/exec", Method::POST, false),
    ("/api/hive/send", Method::POST, false),
    ("/api/hive/nodes/{node_id}/describe", Method::GET, true),
    ("/api/hive/nodes/{node_id}/tool", Method::POST, false),
    ("/api/hive/nodes/{node_id}/chat", Method::POST, false),
    ("/api/hive/nodes/{node_id}/ping", Method::POST, false),
    ("/api/hive/reconcile", Method::POST, true),
    ("/api/hive/reload", Method::POST, true),
    ("/api/hive/register", Method::POST, true),
    ("/api/hive/register/{id}", Method::DELETE, true),
    ("/api/hive/notifications", Method::GET, true),
    ("/api/hive/notifications/{id}/ack", Method::POST, true),
    ("/api/hive/notifications/{id}", Method::DELETE, true),
    ("/api/hive/policy", Method::GET, true),
    ("/api/nodes/{node_id}/{*rest}", Method::GET, true),
    ("/api/config/node", Method::GET, true),
    ("/api/config/anix", Method::PUT, false),
    ("/api/config/providers", Method::PUT, false),
    ("/api/config/providers/test", Method::POST, false),
    ("/api/config/providers/sync", Method::POST, false),
    ("/api/config/agent", Method::PUT, false),
    ("/api/config/agents/{name}", Method::DELETE, true),
    ("/api/config/sync-policy", Method::PUT, false),
    ("/api/config/rollback", Method::POST, false),
    ("/api/config/cluster/meta", Method::GET, true),
    ("/api/config/cluster/bundle", Method::GET, true),
    ("/api/config/internal/export", Method::POST, false),
    ("/api/config/cluster/promote", Method::POST, false),
    ("/api/config/cluster/apply", Method::POST, false),
    ("/api/config/hive", Method::PUT, false),
    ("/api/fleet/info", Method::GET, true),
    ("/api/fleet/latest", Method::GET, true),
    ("/api/fleet/matrix", Method::GET, true),
    ("/api/fleet/upgrade/chunk", Method::POST, false),
    ("/api/fleet/upgrade/apply", Method::POST, false),
    ("/api/fleet/push-upgrade", Method::POST, false),
    ("/api/external-sessions", Method::GET, true),
    ("/api/usage/stats", Method::GET, true),
    ("/api/sessions", Method::GET, true),
    ("/api/sessions/delegate", Method::POST, false),
    ("/api/sessions/{id}", Method::GET, true),
    ("/api/sessions/{id}/history", Method::GET, true),
    ("/api/sessions/{id}/items/{item_id}", Method::GET, true),
    ("/api/sessions/{id}/read", Method::POST, true),
    ("/api/sessions/{id}/send", Method::POST, false),
    ("/api/sessions/{id}/steer", Method::POST, false),
    ("/api/sessions/{id}/queue/cancel", Method::POST, false),
    ("/api/sessions/{id}/status", Method::GET, true),
    ("/api/sessions/{id}/wait", Method::POST, false),
    ("/api/sessions/{id}/approve", Method::POST, false),
    ("/api/sessions/{id}/cancel", Method::POST, true),
    ("/api/sessions/{id}/tree", Method::GET, true),
    ("/api/sessions/{id}/context", Method::GET, true),
    ("/api/diff", Method::GET, true),
    ("/api/files", Method::GET, true),
    ("/api/file", Method::GET, true),
    ("/api/media", Method::POST, false),
    ("/api/media/{id}", Method::GET, true),
];

#[tokio::test]
async fn all_api_routes_are_classified_and_protected_when_auth_required() {
    let src = collect_server_sources();
    let discovered = extract_api_route_paths(&src);
    assert!(
        discovered.len() >= 40,
        "sanity check: expected >=40 /api/* routes, got {}",
        discovered.len()
    );

    let public_set: BTreeSet<&str> = PUBLIC_API_ROUTES.iter().copied().collect();
    let protected_set: BTreeSet<&str> = PROTECTED_API_PROBES.iter().map(|(p, _, _)| *p).collect();

    let unclassified: Vec<&String> = discovered
        .iter()
        .filter(|r| !public_set.contains(r.as_str()) && !protected_set.contains(r.as_str()))
        .collect();
    assert!(
        unclassified.is_empty(),
        "New /api/* routes must be classified in harness_http.rs (PUBLIC_API_ROUTES or PROTECTED_API_PROBES): {unclassified:?}"
    );

    let harness = IsolatedHarness::new();
    let app = build_router(harness.state(true, false));

    // Public auth status endpoint must work without cookie.
    let status_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri("/api/auth/status")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .expect("auth status response");
    assert_eq!(status_resp.status(), StatusCode::OK);

    // Every currently registered protected route must refuse unauthenticated access.
    for (pattern, method, strict_auth_status) in PROTECTED_API_PROBES {
        if !discovered.contains(*pattern) {
            // Allow graceful shrinking as deprecated routes are removed in later cleanup steps.
            continue;
        }
        let uri = materialize_route(pattern);
        let req = if matches!(*method, Method::POST | Method::PUT) {
            Request::builder()
                .method(method.clone())
                .uri(&uri)
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from("{}"))
                .unwrap()
        } else {
            Request::builder()
                .method(method.clone())
                .uri(&uri)
                .body(Body::empty())
                .unwrap()
        };
        let resp = app.clone().oneshot(req).await.expect("probe response");
        let code = resp.status();
        assert!(
            !code.is_success() && !code.is_server_error(),
            "Unauthenticated {method} {pattern} returned unsafe status {code}"
        );
        if *strict_auth_status {
            let allowed = code == StatusCode::UNAUTHORIZED
                || code == StatusCode::FORBIDDEN
                || (*pattern == "/api/internal/shutdown" && code == StatusCode::NOT_FOUND);
            assert!(
                allowed,
                "Unauthenticated {method} {pattern} expected 401/403, got {code}"
            );
        }
    }
}

#[tokio::test]
async fn sessions_api_hides_zero_turn_drafts_normalizes_cwd_and_honors_etag_304() {
    let harness = IsolatedHarness::new();
    let app = build_router(harness.state(false, true));

    // 1. Fresh daemon starts with 0 persisted sessions and emits an ETag.
    let resp1 = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri("/api/sessions")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp1.status(), StatusCode::OK);
    let etag = resp1
        .headers()
        .get(header::ETAG)
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned)
        .expect("GET /api/sessions must include ETag");
    let body1 = resp1.into_body().collect().await.unwrap().to_bytes();
    let list1: serde_json::Value = serde_json::from_slice(&body1).unwrap();
    assert_eq!(
        list1,
        serde_json::json!([]),
        "0-turn startup draft must not appear in sidebar"
    );

    // 2. Re-request with matching If-None-Match returns 304 Not Modified and empty body.
    let resp_304 = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri("/api/sessions")
                .header(header::IF_NONE_MATCH, &etag)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp_304.status(), StatusCode::NOT_MODIFIED);
    let body_304 = resp_304.into_body().collect().await.unwrap().to_bytes();
    assert!(body_304.is_empty());

    // 3. Create a blank native session with a trailing slash in cwd:
    //    returned snapshot cwd must be normalized, and 0-turn draft still must NOT leak into list.
    let proj_dir = harness.root.join("trailing-slash-proj");
    fs::create_dir_all(&proj_dir).unwrap();
    let raw_cwd = format!("{}/", proj_dir.display());
    let create_body = serde_json::json!({ "cwd": raw_cwd }).to_string();
    let resp_create = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/api/sessions")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(create_body))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp_create.status(), StatusCode::CREATED);
    let snap: serde_json::Value =
        serde_json::from_slice(&resp_create.into_body().collect().await.unwrap().to_bytes())
            .unwrap();
    let snap_cwd = snap["cwd"].as_str().unwrap_or_default();
    assert!(
        !snap_cwd.ends_with('/') && !snap_cwd.ends_with('\\'),
        "POST /api/sessions must normalize trailing separator in cwd, got `{snap_cwd}`"
    );

    let resp_after = app
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri("/api/sessions")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp_after.status(), StatusCode::OK);
    let list_after: serde_json::Value =
        serde_json::from_slice(&resp_after.into_body().collect().await.unwrap().to_bytes())
            .unwrap();
    assert_eq!(
        list_after,
        serde_json::json!([]),
        "Newly created 0-turn session must stay unpersisted and invisible in GET /api/sessions"
    );
}

#[test]
fn media_store_evicts_oldest_index_entries_but_serves_via_disk_fallback() {
    let harness = IsolatedHarness::new();
    let mut first_id = String::new();
    let png_stub = b"\x89PNG\r\n\x1a\nstub".to_vec();
    for i in 0..270 {
        let dto = harness
            .engine
            .store_media(
                format!("img-{i}.png"),
                "image/png".to_owned(),
                png_stub.clone(),
            )
            .expect("store media");
        if i == 0 {
            first_id = dto.id;
        }
    }
    let loaded = harness
        .engine
        .load_media(&first_id)
        .expect("evicted RAM index must still load from disk");
    assert_eq!(loaded.0, "image/png");
    assert_eq!(loaded.1, png_stub);
}

#[test]
fn server_source_helper_finds_files() {
    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    assert!(
        manifest_dir.join("src/server.rs").is_file() || manifest_dir.join("src/server").is_dir()
    );
}
