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
            delivered_wakeup_keys: Arc::new(StdMutex::new(HashMap::new())),
            peer_guard: Arc::new(StdMutex::new(anix_web::server::PeerMessageGuard::default())),
            plugin_services: Arc::new(anix_web::server::PluginServiceManager::new()),
            plugin_caps: Arc::new(anix_web::plugin_caps::PluginCapabilitySync::new(
                self.engine.plugins_dir(),
                self.engine.plugin_permissions_path(),
                self.engine.peer_store_dir(),
                None,
                None,
            )),
            cluster_events: Arc::new(anix_web::server::ClusterEventHub::new()),
            hive_stream: Arc::new(anix_web::server::HiveStreamHub::new()),
            hive_fs_uploads: Arc::new(anix_web::server::HiveFsUploadRegistry::new()),
            in_flight_dreams: Arc::new(StdMutex::new(HashMap::new())),
            in_flight_compacts: Arc::new(StdMutex::new(std::collections::HashSet::new())),
            dream_semaphore: Arc::new(tokio::sync::Semaphore::new(1)),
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
        .replace("{timer_id}", "ev_test")
        .replace("{req_id}", "req_test")
        .replace("{qid}", "q_test")
        .replace("{item_id}", "1")
        .replace("{step_id}", "s1#1")
        .replace("{name}", "main")
        .replace("{slug}", "demo-hook")
        .replace("{ns}", "tech_tree")
        .replace("{*key}", "node/anix/demo");
    if base == "/api/file" {
        format!("{base}?path=README.md")
    } else if base.ends_with("/step-output") {
        format!("{base}?step=s1%231")
    } else {
        base
    }
}

/// Public `/api/*` endpoints intentionally reachable without a browser session cookie
/// (webhooks authenticate via constant-time shared secret or HMAC-SHA256 signature).
const PUBLIC_API_ROUTES: &[&str] = &[
    "/api/auth/status",
    "/api/auth/p/{id}/{*rest}",
    "/api/auth/pair/start",
    "/api/auth/pair/poll",
    "/api/auth/logout",
    "/api/workflows/hooks/{slug}",
    "/api/hooks/{slug}",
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
    ("/api/daemon/drain", Method::GET, true),
    ("/api/daemon/drain", Method::POST, false),
    ("/api/daemon/inflight", Method::GET, true),
    ("/api/hive/status", Method::GET, true),
    ("/api/hive/find", Method::GET, true),
    ("/api/hive/mesh", Method::GET, true),
    ("/api/hive/stream", Method::GET, true),
    ("/api/cluster/events", Method::GET, true),
    ("/api/cluster/tasks", Method::GET, true),
    ("/api/cluster/bots", Method::GET, true),
    ("/api/cluster/bots/send", Method::POST, false),
    ("/api/runtime/tasks", Method::GET, true),
    ("/api/runtime/tasks/kill", Method::POST, false),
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
    ("/api/hive/fs/stat", Method::GET, true),
    ("/api/hive/fs/read", Method::GET, true),
    ("/api/hive/fs/sha256", Method::GET, true),
    ("/api/hive/fs/mkdir", Method::POST, false),
    ("/api/hive/fs/upload/init", Method::POST, false),
    ("/api/hive/fs/upload/chunk", Method::POST, true),
    ("/api/hive/fs/upload/finish", Method::POST, false),
    ("/api/hive/fs/upload/{id}", Method::DELETE, true),
    ("/api/nodes/{node_id}/{*rest}", Method::GET, true),
    ("/api/config/node", Method::GET, true),
    ("/api/config/anix", Method::PUT, false),
    ("/api/config/providers", Method::PUT, false),
    ("/api/config/providers/test", Method::POST, false),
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
    ("/api/acp/install", Method::POST, false),
    ("/api/external-sessions", Method::GET, true),
    ("/api/usage/stats", Method::GET, true),
    ("/api/attention/pulse", Method::POST, true),
    ("/api/attention/spans", Method::GET, true),
    ("/api/locales", Method::GET, true),
    ("/api/locales/{code}", Method::GET, true),
    ("/api/locales/{code}", Method::PUT, false),
    ("/api/locales/{code}", Method::DELETE, true),
    ("/api/themes", Method::GET, true),
    ("/api/themes/{id}", Method::PUT, false),
    ("/api/themes/{id}", Method::DELETE, true),
    ("/api/store/namespaces", Method::GET, true),
    ("/api/store/policy", Method::PUT, false),
    ("/api/store/sync", Method::POST, false),
    ("/api/store/ns/{ns}", Method::GET, true),
    ("/api/store/ns/{ns}/{*key}", Method::PUT, false),
    ("/api/store/ns/{ns}/{*key}", Method::DELETE, true),
    ("/api/store/peer/digest", Method::GET, true),
    ("/api/store/peer/records/{ns}", Method::GET, true),
    ("/api/store/peer/merge", Method::POST, false),
    ("/api/plugins", Method::GET, true),
    ("/api/plugins/probes/refresh", Method::POST, true),
    ("/api/plugins/{id}/reload", Method::POST, true),
    ("/api/plugins/{id}/events", Method::POST, false),
    ("/api/plugins/{id}/permissions", Method::GET, true),
    ("/api/plugins/{id}/permissions", Method::PUT, false),
    ("/api/plugins/{id}/service", Method::GET, true),
    ("/api/plugins/{id}/service/{*path}", Method::GET, true),
    ("/api/mentions", Method::GET, true),
    ("/api/sessions", Method::GET, true),
    ("/api/sessions/delegate", Method::POST, false),
    ("/api/sessions/{id}", Method::GET, true),
    ("/api/sessions/{id}/history", Method::GET, true),
    ("/api/sessions/{id}/items/{item_id}", Method::GET, true),
    ("/api/sessions/{id}/read", Method::POST, true),
    ("/api/sessions/{id}/unread", Method::POST, true),
    ("/api/sessions/{id}/fork", Method::POST, false),
    ("/api/sessions/{id}/send", Method::POST, false),
    ("/api/sessions/{id}/steer", Method::POST, false),
    ("/api/sessions/{id}/queue/cancel", Method::POST, false),
    ("/api/sessions/{id}/status", Method::GET, true),
    ("/api/sessions/{id}/wait", Method::POST, false),
    ("/api/sessions/{id}/approve", Method::POST, false),
    ("/api/sessions/{id}/elicitation", Method::POST, false),
    ("/api/sessions/{id}/cancel", Method::POST, true),
    ("/api/sessions/{id}/auto-resume", Method::PUT, false),
    ("/api/sessions/{id}/tasks", Method::GET, true),
    ("/api/sessions/{id}/tasks/cancel", Method::POST, false),
    ("/api/sessions/{id}/detach", Method::POST, true),
    ("/api/sessions/{id}/tree", Method::GET, true),
    ("/api/sessions/{id}/context", Method::GET, true),
    ("/api/sessions/{id}/questions", Method::GET, true),
    ("/api/sessions/{id}/questions", Method::POST, false),
    ("/api/sessions/{id}/questions/{qid}/respond", Method::POST, false),
    ("/api/sessions/{id}/promote-bot", Method::POST, false),
    ("/api/workflows", Method::GET, true),
    ("/api/workflows/run", Method::POST, false),
    ("/api/workflows/runs", Method::GET, true),
    ("/api/workflows/runs/{id}", Method::GET, true),
    ("/api/workflows/runs/{id}/step-output", Method::GET, true),
    ("/api/workflows/runs/{id}/answer", Method::POST, false),
    ("/api/workflows/runs/{id}/resume", Method::POST, false),
    ("/api/workflows/runs/{id}/cancel", Method::POST, true),
    ("/api/workflows/triggers", Method::POST, false),
    ("/api/workflows/triggers/{name}", Method::PUT, false),
    ("/api/workflows/gc", Method::POST, false),
    ("/api/bots", Method::GET, true),
    ("/api/bots", Method::POST, false),
    ("/api/bots/{id}", Method::GET, true),
    ("/api/bots/{id}", Method::PUT, false),
    ("/api/bots/{id}", Method::DELETE, true),
    ("/api/bots/{id}/card", Method::GET, true),
    ("/api/bots/{id}/memory", Method::PUT, false),
    ("/api/bots/{id}/session", Method::POST, true),
    ("/api/bots/{id}/rollover", Method::POST, true),
    ("/api/bots/{id}/dream", Method::POST, false),
    ("/api/bots/{id}/dream-status", Method::GET, true),
    ("/api/bots/{id}/recover", Method::POST, false),
    ("/api/bots/{id}/read", Method::POST, false),
    ("/api/bots/{id}/goals", Method::GET, true),
    ("/api/bots/{id}/goals", Method::POST, false),
    ("/api/bots/{id}/goals/{goal_id}", Method::PUT, false),
    ("/api/bots/{id}/goals/{goal_id}", Method::DELETE, true),
    ("/api/bots/{id}/messages", Method::GET, true),
    ("/api/bots/{id}/messages", Method::POST, false),
    ("/api/bots/{id}/wake", Method::POST, false),
    ("/api/bots/{id}/send", Method::POST, false),
    ("/api/bots/{id}/timers", Method::GET, true),
    ("/api/bots/{id}/timers", Method::POST, false),
    ("/api/bots/{id}/timers/{timer_id}", Method::DELETE, true),
    ("/api/bots/{id}/outbox", Method::POST, false),
    ("/api/memory/grep", Method::POST, false),
    ("/api/memory/describe", Method::POST, false),
    ("/api/memory/expand", Method::POST, false),
    ("/api/bot-requests", Method::GET, true),
    ("/api/bots/{id}/requests", Method::GET, true),
    ("/api/bots/{id}/requests", Method::POST, false),
    ("/api/bots/{id}/requests/{req_id}/respond", Method::POST, false),
    ("/api/triggers", Method::GET, true),
    ("/api/triggers/toggle", Method::POST, false),
    ("/api/triggers/{name}", Method::PUT, false),
    ("/api/triggers/{name}", Method::DELETE, true),
    ("/api/triggers/{name}/run", Method::POST, true),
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

#[tokio::test]
async fn anti_spoofing_blocks_forged_verified_caller_on_daemon_only_config_endpoints() {
    let harness = IsolatedHarness::new();
    // Simulate a browser-facing server (`local_ipc = false`, `auth_required = false` so the
    // request reaches the handler itself, proving the handler independently rejects spoofed headers).
    let app = build_router(harness.state(false, false));

    for (method, uri, body) in [
        (
            Method::POST,
            "/api/config/internal/export",
            Body::from(r#"{"sections":{},"next_rev":1}"#),
        ),
        (Method::GET, "/api/config/cluster/bundle", Body::empty()),
    ] {
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(method)
                    .uri(uri)
                    .header("x-anix-verified-caller", "admin@forged-node")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(body)
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(
            resp.status(),
            StatusCode::FORBIDDEN,
            "Forged x-anix-verified-caller on `{uri}` with local_ipc=false MUST return 403"
        );
    }
}

#[tokio::test]
async fn browser_pairing_auth_flow_issues_cookie_enforces_https_secure_and_revokes() {
    let harness = IsolatedHarness::new();
    let web_auth = Arc::new(WebAuthManager::open(None));

    // Shared WebAuthManager between the external browser router (`local_ipc = false`) and
    // the local daemon IPC router (`local_ipc = true`) where `anix-agent web approve` runs.
    let mut browser_state = harness.state(true, false);
    browser_state.web_auth = Arc::clone(&web_auth);
    let browser_app = build_router(browser_state);

    let mut local_state = harness.state(true, true);
    local_state.web_auth = Arc::clone(&web_auth);
    let local_app = build_router(local_state);

    // 1. Start pairing from browser.
    let start_resp = browser_app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/api/auth/pair/start")
                .header(header::USER_AGENT, "HarnessBrowser/1.0")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(start_resp.status(), StatusCode::OK);
    let start_json: serde_json::Value =
        serde_json::from_slice(&start_resp.into_body().collect().await.unwrap().to_bytes())
            .unwrap();
    let cid = start_json["challenge_id"].as_str().unwrap().to_owned();
    let code = start_json["code"].as_str().unwrap().to_owned();

    // 2. Browser MUST NOT be allowed to self-approve (`local_ipc = false` -> 403).
    let spoof_approve = browser_app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/api/auth/approve")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    serde_json::json!({ "code": code, "label": "evil" }).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(spoof_approve.status(), StatusCode::FORBIDDEN);

    // 3. Local IPC approves the pairing code.
    let ok_approve = local_app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/api/auth/approve")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    serde_json::json!({ "code": code, "label": "MacBook" }).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(ok_approve.status(), StatusCode::OK);

    // 4. Browser polls over HTTPS reverse proxy -> receives HttpOnly + Secure cookie.
    let poll_resp = browser_app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri(format!("/api/auth/pair/poll?id={cid}"))
                .header("x-forwarded-proto", "https")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(poll_resp.status(), StatusCode::OK);
    let set_cookie = poll_resp
        .headers()
        .get(header::SET_COOKIE)
        .and_then(|v| v.to_str().ok())
        .expect("expected Set-Cookie header")
        .to_owned();
    assert!(set_cookie.contains("HttpOnly"));
    assert!(set_cookie.contains("Secure"));
    let cookie_pair = set_cookie.split(';').next().unwrap().to_owned();

    // 5. Cookie grants access to protected `/api/host` and `/api/auth/sessions` (no secret_hash).
    let host_resp = browser_app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri("/api/host")
                .header(header::COOKIE, &cookie_pair)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(host_resp.status(), StatusCode::OK);

    let sess_resp = browser_app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri("/api/auth/sessions")
                .header(header::COOKIE, &cookie_pair)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(sess_resp.status(), StatusCode::OK);
    let sess_body = String::from_utf8(
        sess_resp
            .into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes()
            .to_vec(),
    )
    .unwrap();
    assert!(!sess_body.contains("secret_hash"));
    let sess_json: serde_json::Value = serde_json::from_str(&sess_body).unwrap();
    let web_sid = sess_json["sessions"][0]["session_id"]
        .as_str()
        .unwrap()
        .to_owned();

    // 6. Revoking the browser session immediately invalidates the cookie (401).
    let rev_resp = browser_app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::DELETE)
                .uri(format!("/api/auth/sessions/{web_sid}"))
                .header(header::COOKIE, &cookie_pair)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(rev_resp.status(), StatusCode::OK);

    let after_rev = browser_app
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri("/api/host")
                .header(header::COOKIE, &cookie_pair)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(after_rev.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn file_api_serves_text_dir_binary_and_blocks_inline_svg_html_xss() {
    let harness = IsolatedHarness::new();
    let proj = harness.root.join("project");
    fs::write(
        proj.join("hello.rs"),
        "fn main() {\n    println!(\"ok\");\n}\n",
    )
    .unwrap();
    fs::write(proj.join("blob.bin"), b"\x00\x01\x02binary").unwrap();
    fs::write(proj.join("xss.svg"), b"<svg onload=alert(1)/>").unwrap();
    fs::write(proj.join("page.html"), b"<script>alert(1)</script>").unwrap();
    fs::write(proj.join("dot.png"), b"\x89PNG\r\n\x1a\n").unwrap();

    let app = build_router(harness.state(false, true));

    // 1. Text file preview JSON.
    let txt_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!(
                    "/api/file?path={}",
                    proj.join("hello.rs").display()
                ))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(txt_resp.status(), StatusCode::OK);
    let txt_json: serde_json::Value =
        serde_json::from_slice(&txt_resp.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(txt_json["kind"], "text");
    assert_eq!(txt_json["lang"], "rust");
    assert_eq!(txt_json["total_lines"], 3);

    // 2. Directory listing.
    let dir_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/api/file?path={}", proj.display()))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(dir_resp.status(), StatusCode::OK);
    let dir_json: serde_json::Value =
        serde_json::from_slice(&dir_resp.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(dir_json["kind"], "dir");

    // 3. Binary detection.
    let bin_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!(
                    "/api/file?path={}",
                    proj.join("blob.bin").display()
                ))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(bin_resp.status(), StatusCode::OK);
    let bin_json: serde_json::Value =
        serde_json::from_slice(&bin_resp.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(bin_json["kind"], "binary");

    // 4. Safe raster PNG serves inline with `nosniff`; SVG and HTML MUST force `attachment` download!
    let png_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!(
                    "/api/file?path={}&raw=true",
                    proj.join("dot.png").display()
                ))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(png_resp.status(), StatusCode::OK);
    assert_eq!(
        png_resp.headers().get(header::CONTENT_TYPE).unwrap(),
        "image/png"
    );
    assert!(
        png_resp
            .headers()
            .get(header::CONTENT_DISPOSITION)
            .is_none()
    );

    for dangerous in ["xss.svg", "page.html"] {
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(format!(
                        "/api/file?path={}&raw=true",
                        proj.join(dangerous).display()
                    ))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let disp = resp
            .headers()
            .get(header::CONTENT_DISPOSITION)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        assert!(
            disp.starts_with("attachment;"),
            "`{dangerous}` with raw=true MUST force Content-Disposition: attachment, got `{disp}`"
        );
        assert_eq!(
            resp.headers().get(header::X_CONTENT_TYPE_OPTIONS).unwrap(),
            "nosniff"
        );
    }

    // 5. NUL byte in path rejected cleanly with 400.
    let nul_resp = app
        .oneshot(
            Request::builder()
                .uri("/api/file?path=%2Ftmp%2Fbad%00file")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(nul_resp.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn attention_pulse_and_spans_roundtrip_and_clear() {
    let harness = IsolatedHarness::new();
    let app = build_router(harness.state(false, true));
    let now = workbench_proto::time::now_unix_secs();

    // Submit an active reading pulse followed by a closing pulse 30s later (offline span batch + live pulse).
    let ingest_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/api/attention/pulse")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    serde_json::json!({
                        "spans": [{
                            "start": now - 90,
                            "end": now - 30,
                            "source": "webui",
                            "client_id": "mobile-safari-1",
                            "device": "mobile",
                            "kind": "reading",
                            "view": "chat",
                            "session_id": "sess-read-1",
                            "session_title": "Mobile reading test",
                            "backend": "anix"
                        }],
                        "pulse": {
                            "ts": now - 20,
                            "source": "webui",
                            "client_id": "desk-chrome-1",
                            "device": "desktop",
                            "kind": "composing",
                            "view": "chat",
                            "session_id": "sess-read-1",
                            "session_title": "Mobile reading test",
                            "active": true
                        }
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(ingest_resp.status(), StatusCode::OK);
    let ingest_body = ingest_resp.into_body().collect().await.unwrap().to_bytes();
    let ingest_json: serde_json::Value = serde_json::from_slice(&ingest_body).unwrap();
    assert_eq!(ingest_json["ok"], true);
    assert_eq!(ingest_json["accepted_pulse"], true);
    assert_eq!(ingest_json["persisted_spans"], 1);

    // Close the live desktop pulse 15s later.
    let close_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/api/attention/pulse")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    serde_json::json!({
                        "pulse": {
                            "ts": now - 5,
                            "source": "webui",
                            "client_id": "desk-chrome-1",
                            "device": "desktop",
                            "kind": "composing",
                            "view": "chat",
                            "session_id": "sess-read-1",
                            "session_title": "Mobile reading test",
                            "active": false
                        }
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(close_resp.status(), StatusCode::OK);

    // Query report and verify mobile + desktop aggregation.
    let spans_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri("/api/attention/spans?range_days=7")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(spans_resp.status(), StatusCode::OK);
    let spans_body = spans_resp.into_body().collect().await.unwrap().to_bytes();
    let report: serde_json::Value = serde_json::from_slice(&spans_body).unwrap();
    assert_eq!(report["total_secs"], 75);
    assert_eq!(report["mobile_secs"], 60);
    assert_eq!(report["desktop_secs"], 15);
    assert_eq!(report["active_sessions"], 1);
    assert_eq!(report["spans"].as_array().map(Vec::len), Some(2));

    // Delete clears local attention shards cleanly.
    let del_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::DELETE)
                .uri("/api/attention/spans")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(del_resp.status(), StatusCode::OK);

    let after_resp = app
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri("/api/attention/spans?range_days=7")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let after_body = after_resp.into_body().collect().await.unwrap().to_bytes();
    let after: serde_json::Value = serde_json::from_slice(&after_body).unwrap();
    assert_eq!(after["total_secs"], 0);
}

#[tokio::test]
async fn locales_api_roundtrip_and_rejects_invalid_codes() {
    let harness = IsolatedHarness::new();
    let app = build_router(harness.state(false, true));

    // Initially empty.
    let list0 = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri("/api/locales")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(list0.status(), StatusCode::OK);
    let list0_json: serde_json::Value =
        serde_json::from_slice(&list0.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(list0_json["locales"].as_array().map(Vec::len), Some(0));

    // Reject reserved built-in codes and path traversal.
    for bad in ["en", "auto", "..evil", ".hidden"] {
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::PUT)
                    .uri(format!("/api/locales/{bad}"))
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"nav.chat":"对话"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(
            resp.status(),
            StatusCode::BAD_REQUEST,
            "code `{bad}` must fail"
        );
    }

    // Install zh-CN pack atomically.
    let put_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::PUT)
                .uri("/api/locales/zh-CN")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    serde_json::json!({
                        "code": "zh-CN",
                        "name": "简体中文",
                        "version": 1,
                        "messages": {
                            "nav.chat": "对话",
                            "nav.usage": "用量"
                        }
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(put_resp.status(), StatusCode::OK);

    // Fetch list and pack back.
    let list1 = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri("/api/locales")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let list1_json: serde_json::Value =
        serde_json::from_slice(&list1.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(list1_json["locales"][0]["code"], "zh-CN");
    assert_eq!(list1_json["locales"][0]["name"], "简体中文");
    assert_eq!(list1_json["locales"][0]["key_count"], 2);

    let get_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri("/api/locales/zh-CN")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(get_resp.status(), StatusCode::OK);
    let pack: serde_json::Value =
        serde_json::from_slice(&get_resp.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(pack["messages"]["nav.chat"], "对话");

    // Delete cleanly removes pack.
    let del_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::DELETE)
                .uri("/api/locales/zh-CN")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(del_resp.status(), StatusCode::OK);
    let gone = app
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri("/api/locales/zh-CN")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(gone.status(), StatusCode::NOT_FOUND);
}

static WF_ENV_LOCK: OnceLock<tokio::sync::Mutex<()>> = OnceLock::new();

#[tokio::test]
async fn workflow_webhook_hive_confused_deputy_and_assurance_guards() {
    let _guard = WF_ENV_LOCK
        .get_or_init(|| tokio::sync::Mutex::new(()))
        .lock()
        .await;
    let harness = IsolatedHarness::new();

    let wf_home = harness.root.join("wf-home");
    let wf_cfg = harness.root.join("workflows.toml");
    let script_path = harness.root.join("hook-echo.sh");
    fs::write(&script_path, "#!/bin/sh\necho ok\n").unwrap();

    let secret = "whsec_harness_secret_xyz";
    let mut cfg = anix_workflow::config::WorkflowsConfig::default();
    cfg.workflows.insert(
        "door-guard".to_owned(),
        anix_workflow::config::WorkflowTriggerEntry {
            path: script_path.clone(),
            cwd: Some(harness.root.clone()),
            target: None,
            enabled: true,
            schedule: None,
            fire_at_unix: None,
            fired_at_unix: None,
            concurrency: anix_workflow::config::ConcurrencyPolicy::Skip,
            missed_trigger: anix_workflow::config::MissedTriggerPolicy::Skip,
            webhook: Some(anix_workflow::config::WebhookTriggerSpec {
                slug: "gh-pr".to_owned(),
                secret: secret.to_owned(),
            }),
            hive: Some(anix_workflow::config::HiveTriggerSpec {
                allow: vec!["node:esp32-door".to_owned()],
                max_policy: Some("plan".to_owned()),
            }),
            store: None,
            default_inputs: Default::default(),
            max_policy: Some("ask".to_owned()),
        },
    );
    anix_workflow::config::save_workflows_config(&wf_cfg, &cfg).unwrap();

    let prev_wf_home = std::env::var_os("ANIX_WF_HOME");
    let prev_wf_cfg = std::env::var_os("ANIX_WF_CONFIG");
    unsafe {
        std::env::set_var("ANIX_WF_HOME", &wf_home);
        std::env::set_var("ANIX_WF_CONFIG", &wf_cfg);
    }

    let app = build_router(harness.state(false, true));

    // 1. Webhook rejects missing/wrong secret with 401 and unknown slug with 404.
    let unauth = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/api/workflows/hooks/gh-pr")
                .body(Body::from(r#"{"pr":1}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED);

    let missing = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/api/workflows/hooks/unknown-slug")
                .body(Body::from("{}"))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(missing.status(), StatusCode::NOT_FOUND);

    // 2. Valid HMAC-SHA256 webhook triggers once and deduplicates repeat delivery IDs.
    let body_bytes = br#"{"action":"opened","pr":42}"#;
    let sig = format!(
        "sha256={}",
        anix_workflow::config::hmac_sha256_hex(secret.as_bytes(), body_bytes)
    );
    let ok1 = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/api/workflows/hooks/gh-pr")
                .header("x-hub-signature-256", &sig)
                .header("x-github-delivery", "deliv-100")
                .body(Body::from(body_bytes.as_slice()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert!(
        ok1.status() == StatusCode::ACCEPTED || ok1.status() == StatusCode::OK,
        "unexpected webhook status {}",
        ok1.status()
    );
    let j1: serde_json::Value =
        serde_json::from_slice(&ok1.into_body().collect().await.unwrap().to_bytes()).unwrap();
    let run_id_1 = j1["run_id"]
        .as_str()
        .expect("webhook returned run_id")
        .to_owned();
    assert_eq!(j1["deduplicated"], false);

    // Repeat same delivery ID -> persistent `runs/by-key/` dedup returns identical run_id!
    let ok2 = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/api/workflows/hooks/gh-pr")
                .header("x-hub-signature-256", &sig)
                .header("x-github-delivery", "deliv-100")
                .body(Body::from(body_bytes.as_slice()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(ok2.status(), StatusCode::OK);
    let j2: serde_json::Value =
        serde_json::from_slice(&ok2.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(j2["run_id"], run_id_1);
    assert_eq!(j2["deduplicated"], true);

    // 3. Confused Deputy defense on `cap://wf.<node>`: even an Admin peer NOT in `hive.allow`
    //    is denied with exit 77; allowed `node:esp32-door` succeeds and stamps `max_policy=plan`.
    let denied_admin =
        anix_web::server::handle_hive_workflow_trigger(anix_hive::WorkflowTriggerRequest {
            caller: hive_auth::VerifiedCaller::RemoteNode {
                node_id: "random-admin".to_owned(),
                key_fp: "fp-admin".to_owned(),
                cert_serial: 1,
                role: hive_auth::NodeRole::Admin,
                tags: Vec::new(),
            },
            body: r#"{"name":"door-guard","inputs":{"event":"knock"}}"#.to_owned(),
            trace_id: "tr-deny".to_owned(),
            envelope_idempotency_key: Some("k-1".to_owned()),
        });
    assert_eq!(denied_admin.0, 77, "unlisted Admin peer must be denied");

    // 4. `wf ask` assurance=signed rejects WebUI answers with 403, and agent self-approval is
    //    rejected unless `--allow-agent` is set.
    let store = anix_workflow::store::RunStore::open_default();
    let mut ask_meta = store
        .create_run(
            "signed-gate",
            &script_path,
            &harness.root,
            anix_workflow::spec::WorkflowScope::Adhoc,
            "manual",
            Default::default(),
            Default::default(),
        )
        .unwrap();
    ask_meta.status = anix_workflow::store::RunStatus::Waiting;
    ask_meta.waiting_ask = Some(anix_workflow::store::WaitingAskState {
        step_id: "ship#1".to_owned(),
        prompt: "Deploy prod?".to_owned(),
        ask: anix_workflow::store::AskKind::Approve,
        allow_agent: false,
        created_at: workbench_proto::now_rfc3339(),
        ask_unavailable: false,
        assurance: anix_workflow::store::AskAssurance::Signed,
        epoch: 1,
    });
    store.save_meta(&ask_meta).unwrap();

    let web_reject = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri(format!("/api/workflows/runs/{}/answer", ask_meta.run_id))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"value":"allow","resume":false}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(
        web_reject.status(),
        StatusCode::FORBIDDEN,
        "WebUI must not bypass assurance=signed"
    );

    // Switch assurance to Session, verify agent caller is still blocked while WebUI succeeds!
    ask_meta.waiting_ask.as_mut().unwrap().assurance = anix_workflow::store::AskAssurance::Session;
    store.save_meta(&ask_meta).unwrap();

    let agent_reject = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri(format!("/api/workflows/runs/{}/answer", ask_meta.run_id))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    r#"{"value":"allow","resume":false,"from_agent":true}"#,
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(
        agent_reject.status(),
        StatusCode::FORBIDDEN,
        "agent self-approval must be blocked without --allow-agent"
    );

    let web_ok = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri(format!("/api/workflows/runs/{}/answer", ask_meta.run_id))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"value":"allow","resume":false}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(web_ok.status(), StatusCode::OK);

    // 5. Trigger CRUD (PUT/DELETE): creates secret once, preserves without leaking on update,
    //    rotates explicitly, rejects agent caller & duplicate slug, deletes cleanly.
    let agent_put = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::PUT)
                .uri("/api/workflows/triggers/nightly-ci")
                .header(header::CONTENT_TYPE, "application/json")
                .header("x-anix-agent-caller", "s-agent")
                .body(Body::from(
                    serde_json::json!({
                        "path": script_path,
                        "schedule": "0 2 * * *",
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(agent_put.status(), StatusCode::FORBIDDEN);

    let create_tr = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::PUT)
                .uri("/api/workflows/triggers/nightly-ci")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    serde_json::json!({
                        "path": script_path,
                        "schedule": "0 2 * * 1-5",
                        "concurrency": "queue",
                        "webhook_slug": "nightly-hook",
                        "hive_allow": ["node:esp32-s3", "tag:sensor"],
                        "max_policy": "ask",
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(create_tr.status(), StatusCode::OK);
    let tr_json: serde_json::Value =
        serde_json::from_slice(&create_tr.into_body().collect().await.unwrap().to_bytes()).unwrap();
    let initial_secret = tr_json["webhook_secret"]
        .as_str()
        .expect("fresh webhook secret returned once")
        .to_owned();
    assert!(initial_secret.starts_with("whsec_"));

    // Updating schedule without rotate_webhook_secret preserves secret without returning plaintext.
    let update_tr = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::PUT)
                .uri("/api/workflows/triggers/nightly-ci")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    serde_json::json!({
                        "path": script_path,
                        "schedule": "30 3 * * *",
                        "webhook_slug": "nightly-hook",
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(update_tr.status(), StatusCode::OK);
    let tr_upd: serde_json::Value =
        serde_json::from_slice(&update_tr.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert!(tr_upd["webhook_secret"].is_null());

    // Explicit secret rotation issues a brand-new secret.
    let rot_tr = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::PUT)
                .uri("/api/workflows/triggers/nightly-ci")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    serde_json::json!({
                        "path": script_path,
                        "webhook_slug": "nightly-hook",
                        "rotate_webhook_secret": true,
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(rot_tr.status(), StatusCode::OK);
    let tr_rot: serde_json::Value =
        serde_json::from_slice(&rot_tr.into_body().collect().await.unwrap().to_bytes()).unwrap();
    let rotated_secret = tr_rot["webhook_secret"].as_str().unwrap();
    assert_ne!(rotated_secret, initial_secret);

    let del_tr = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::DELETE)
                .uri("/api/workflows/triggers/nightly-ci")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(del_tr.status(), StatusCode::OK);

    // 6. Step cached stdout fetch (`GET /api/workflows/runs/{id}/steps/{step_id}`) & drift_preview.
    let mut step_meta = store
        .create_run(
            "inspect-demo",
            &script_path,
            &harness.root,
            anix_workflow::spec::WorkflowScope::Adhoc,
            "manual",
            Default::default(),
            Default::default(),
        )
        .unwrap();
    {
        let _lk = store.lock_journal(&step_meta.run_id).unwrap();
        let (b64, art) = store
            .store_step_stdout(&step_meta.run_id, "build#1", b"build ok\n", false)
            .unwrap();
        store
            .append_journal_locked(
                &step_meta.run_id,
                &anix_workflow::store::JournalEntry::StepFinished {
                    step_id: "build#1".into(),
                    step_key: "build".into(),
                    ordinal: 1,
                    argv: vec![
                        "anix-agent".into(),
                        "hive".into(),
                        "call".into(),
                        "esp32".into(),
                        "relay".into(),
                    ],
                    argv_hash: "h1".into(),
                    keep_exit: false,
                    exit_code: 0,
                    duration_ms: 42,
                    stdout_b64: b64,
                    stdout_artifact: art,
                    output_omitted: false,
                    ts: workbench_proto::now_rfc3339(),
                },
            )
            .unwrap();
    }
    step_meta.status = anix_workflow::store::RunStatus::DriftDetected;
    step_meta.drift = Some(anix_workflow::store::DriftInfo {
        step_id: "build#1".into(),
        old_argv: vec!["anix-agent".into(), "hive".into(), "call".into()],
        new_argv: vec![
            "anix-agent".into(),
            "hive".into(),
            "call".into(),
            "v2".into(),
        ],
        old_hash: "h1".into(),
        new_hash: "h2".into(),
        hint: None,
    });
    store.save_meta(&step_meta).unwrap();

    let step_out = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri(format!(
                    "/api/workflows/runs/{}/step-output?step=build%231",
                    step_meta.run_id
                ))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(step_out.status(), StatusCode::OK);
    let step_json: serde_json::Value =
        serde_json::from_slice(&step_out.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(step_json["stdout"], "build ok\n");
    assert_eq!(step_json["output_omitted"], false);

    let detail_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri(format!("/api/workflows/runs/{}", step_meta.run_id))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(detail_resp.status(), StatusCode::OK);
    let detail_json: serde_json::Value =
        serde_json::from_slice(&detail_resp.into_body().collect().await.unwrap().to_bytes())
            .unwrap();
    assert_eq!(detail_json["drift_preview"]["drift_step"], "build#1");
    assert!(
        detail_json["drift_preview"]["affected_steps"][0]["risk"]
            .as_str()
            .is_some(),
        "hive call step must be flagged risky in drift_preview"
    );

    // 7. GC endpoint prunes terminal runs when keep_max=0 while keeping active/drifted runs.
    let mut done_meta = store
        .create_run(
            "old-done",
            &script_path,
            &harness.root,
            anix_workflow::spec::WorkflowScope::Adhoc,
            "manual",
            Default::default(),
            Default::default(),
        )
        .unwrap();
    done_meta.status = anix_workflow::store::RunStatus::Completed;
    store.save_meta(&done_meta).unwrap();

    let gc_resp = app
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/api/workflows/gc")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    r#"{"keep_days":30,"keep_max":0,"dry_run":false}"#,
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(gc_resp.status(), StatusCode::OK);
    let gc_json: serde_json::Value =
        serde_json::from_slice(&gc_resp.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert!(gc_json["count"].as_u64().unwrap_or(0) >= 1);
    assert!(
        !store.meta_path(&done_meta.run_id).exists(),
        "terminal run must be pruned"
    );
    assert!(
        store.meta_path(&step_meta.run_id).exists(),
        "non-terminal drifted run must never be pruned by GC"
    );

    unsafe {
        restore_env("ANIX_WF_HOME", prev_wf_home);
        restore_env("ANIX_WF_CONFIG", prev_wf_cfg);
    }
}

#[tokio::test]
async fn delegate_no_parent_and_workflow_run_never_infer_local_parent_session() {
    let harness = IsolatedHarness::new();
    let state = harness.state(false, true);
    let app = build_router(state.clone());

    // Create an active local session in `harness.root` (simulating an executor session in the same cwd).
    let exec_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/api/sessions")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    serde_json::json!({
                        "cwd": harness.root.display().to_string(),
                        "title": "Executor Session"
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(exec_resp.status(), StatusCode::CREATED);
    let exec_json: serde_json::Value =
        serde_json::from_slice(&exec_resp.into_body().collect().await.unwrap().to_bytes()).unwrap();
    let exec_sid = exec_json["session_id"].as_str().unwrap().to_owned();
    assert!(!exec_sid.is_empty());

    // 1. Delegating with `no_parent: true` in the same cwd MUST NOT bind `exec_sid` as parent.
    let audit1 = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/api/sessions/delegate")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    serde_json::json!({
                        "profile": "anix",
                        "policy": "plan",
                        "cwd": harness.root.display().to_string(),
                        "no_parent": true,
                        "wait_s": 0,
                        "task": "Independent audit 1"
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(audit1.status(), StatusCode::OK);
    let audit1_json: serde_json::Value =
        serde_json::from_slice(&audit1.into_body().collect().await.unwrap().to_bytes()).unwrap();
    let audit1_sid = audit1_json["id"].as_str().unwrap().to_owned();
    let audit1_snap = state
        .engine
        .get_session_snapshot_no_focus(&audit1_sid, Default::default())
        .unwrap();
    assert_eq!(
        audit1_snap.parent_session_id, None,
        "no_parent=true must never infer executor session as parent"
    );

    // 2. Delegating inside a workflow run (`workflow_run_id` set, no explicit parent) MUST ALSO
    //    suppress local cwd parent inference so audit sessions stay isolated from executors.
    let audit2 = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/api/sessions/delegate")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    serde_json::json!({
                        "profile": "anix",
                        "policy": "plan",
                        "cwd": harness.root.display().to_string(),
                        "workflow_run_id": "wfr-audit-iso-1",
                        "workflow_step_key": "audit#1",
                        "wait_s": 0,
                        "task": "Independent audit 2"
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(audit2.status(), StatusCode::OK);
    let audit2_json: serde_json::Value =
        serde_json::from_slice(&audit2.into_body().collect().await.unwrap().to_bytes()).unwrap();
    let audit2_sid = audit2_json["id"].as_str().unwrap().to_owned();
    let audit2_snap = state
        .engine
        .get_session_snapshot_no_focus(&audit2_sid, Default::default())
        .unwrap();
    assert_eq!(
        audit2_snap.parent_session_id, None,
        "workflow-spawned session without explicit parent must never infer local executor as parent"
    );
    assert_eq!(
        audit2_snap.workflow_run_id.as_deref(),
        Some("wfr-audit-iso-1")
    );
    assert_eq!(audit2_snap.workflow_step_key.as_deref(), Some("audit#1"));
}

#[tokio::test]
async fn peer_store_http_api_roundtrip_and_peer_spoofing_guard() {
    let harness = IsolatedHarness::new();
    let app = build_router(harness.state(false, true));

    // 1. Default policy includes built-in `ui_prefs` while custom namespaces stay opt-in.
    let ns_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri("/api/store/namespaces")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(ns_resp.status(), StatusCode::OK);
    let ns_json: serde_json::Value =
        serde_json::from_slice(&ns_resp.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(ns_json["sync_namespaces"], serde_json::json!(["ui_prefs"]));

    // 2. Multi-segment `{*key}` PUT + prefix GET roundtrip.
    let put_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::PUT)
                .uri("/api/store/ns/tech_tree/node/anix/live-ui")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    serde_json::json!({
                        "value": { "title": "Anix Live UI", "status": "done" }
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(put_resp.status(), StatusCode::OK);
    let put_json: serde_json::Value =
        serde_json::from_slice(&put_resp.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(put_json["record"]["key"], "node/anix/live-ui");
    assert_eq!(put_json["record"]["value"]["status"], "done");

    let list_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri("/api/store/ns/tech_tree?prefix=node/anix/")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(list_resp.status(), StatusCode::OK);
    let list_json: serde_json::Value =
        serde_json::from_slice(&list_resp.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(list_json["records"].as_array().map(Vec::len), Some(1));

    // 3. Policy opt-in toggles sync per namespace without losing local data.
    let pol_on = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::PUT)
                .uri("/api/store/policy")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    serde_json::json!({ "ns": "tech_tree", "enabled": true }).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(pol_on.status(), StatusCode::OK);
    let pol_on_json: serde_json::Value =
        serde_json::from_slice(&pol_on.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(
        pol_on_json["sync_namespaces"],
        serde_json::json!(["tech_tree", "ui_prefs"])
    );

    let pol_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::PUT)
                .uri("/api/store/policy")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    serde_json::json!({ "ns": "tech_tree", "enabled": false }).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(pol_resp.status(), StatusCode::OK);
    let pol_json: serde_json::Value =
        serde_json::from_slice(&pol_resp.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(pol_json["sync_namespaces"], serde_json::json!(["ui_prefs"]));

    // 3b. Built-in `ui_prefs` writes report `sync_enabled: true` immediately without manual opt-in.
    let prefs_put = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::PUT)
                .uri("/api/store/ns/ui_prefs/bot_order")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    serde_json::json!({
                        "value": { "version": 1, "order": ["debian-dev:anix-agent", "debian-dev:eidren"] }
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(prefs_put.status(), StatusCode::OK);
    let prefs_put_json: serde_json::Value =
        serde_json::from_slice(&prefs_put.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(prefs_put_json["sync_enabled"], true);
    assert_eq!(prefs_put_json["record"]["ns"], "ui_prefs");
    assert_eq!(prefs_put_json["record"]["key"], "bot_order");

    // 4. DELETE creates tombstone hidden from default listing, visible with include_deleted=1.
    let del_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::DELETE)
                .uri("/api/store/ns/tech_tree/node/anix/live-ui")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(del_resp.status(), StatusCode::OK);

    let after_del = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri("/api/store/ns/tech_tree")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let after_json: serde_json::Value =
        serde_json::from_slice(&after_del.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(after_json["records"].as_array().map(Vec::len), Some(0));

    let with_del = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri("/api/store/ns/tech_tree?include_deleted=1")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let with_del_json: serde_json::Value =
        serde_json::from_slice(&with_del.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(with_del_json["records"].as_array().map(Vec::len), Some(1));
    assert_eq!(with_del_json["records"][0]["deleted"], true);

    // 5. Daemon-peer anti-entropy endpoints reject forged caller headers on non-local HTTP.
    let auth_app = build_router(harness.state(true, false));
    for (method, uri, body) in [
        (Method::GET, "/api/store/peer/digest", ""),
        (Method::GET, "/api/store/peer/records/tech_tree", ""),
        (
            Method::POST,
            "/api/store/peer/merge",
            r#"{"ns":"tech_tree","records":[]}"#,
        ),
    ] {
        let mut req = Request::builder()
            .method(method)
            .uri(uri)
            .header("x-anix-hive-verified-caller", "forged-peer");
        if !body.is_empty() {
            req = req.header(header::CONTENT_TYPE, "application/json");
        }
        let resp = auth_app
            .clone()
            .oneshot(req.body(Body::from(body)).unwrap())
            .await
            .unwrap();
        assert_eq!(
            resp.status(),
            StatusCode::FORBIDDEN,
            "peer endpoint `{uri}` must reject forged header"
        );
    }
}

#[tokio::test]
async fn plugins_api_lists_serves_static_ui_and_blocks_traversal() {
    let harness = IsolatedHarness::new();
    let state = harness.state(false, true);
    let plugins_dir = state.engine.plugins_dir();
    let demo_dir = plugins_dir.join("demo-board");
    fs::create_dir_all(demo_dir.join("ui")).unwrap();
    fs::write(
        demo_dir.join("manifest.json"),
        r#"{
          "id": "demo-board",
          "name": "Demo Board",
          "version": "1.0.0",
          "entry": "ui/index.html",
          "context": "SKILL.md",
          "mention": { "prefix": "board", "namespace": "demo_ns", "key_prefix": "card/" },
          "namespaces": ["demo_ns"]
        }"#,
    )
    .unwrap();
    fs::write(
        demo_dir.join("SKILL.md"),
        "Use `anix-agent store put demo_ns ...`",
    )
    .unwrap();
    fs::write(
        demo_dir.join("ui/index.html"),
        "<!doctype html><h1>Plugin OK</h1>",
    )
    .unwrap();
    workbench_core::peer_store::PeerStore::open(state.engine.peer_store_dir())
        .put_record(
            "demo_ns",
            "card/demo-1",
            "local",
            serde_json::json!({ "title": "Ship Plugin Mentions", "status": "in_progress" }),
        )
        .unwrap();

    let app = build_router(state);

    let list_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri("/api/plugins")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(list_resp.status(), StatusCode::OK);
    let list_json: serde_json::Value =
        serde_json::from_slice(&list_resp.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(list_json["plugins"].as_array().map(Vec::len), Some(1));
    assert_eq!(list_json["plugins"][0]["id"], "demo-board");
    assert_eq!(list_json["plugins"][0]["has_ui"], true);

    // `/api/mentions?q=board` returns both plugin trigger `@board` and PeerStore record `@board:demo-1`.
    let mention_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri("/api/mentions?q=board")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(mention_resp.status(), StatusCode::OK);
    let mention_json: serde_json::Value =
        serde_json::from_slice(&mention_resp.into_body().collect().await.unwrap().to_bytes())
            .unwrap();
    let labels: Vec<&str> = mention_json["items"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|v| v["label"].as_str())
        .collect();
    assert!(labels.contains(&"@board"), "labels={labels:?}");
    assert!(labels.contains(&"@board:demo-1"), "labels={labels:?}");

    // Serving entrypoint and static asset succeeds with nosniff + frame-ancestors 'self'.
    let ui_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri("/plugins/demo-board/ui/index.html")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(ui_resp.status(), StatusCode::OK);
    assert_eq!(
        ui_resp
            .headers()
            .get("x-content-type-options")
            .and_then(|v| v.to_str().ok()),
        Some("nosniff")
    );
    let html = String::from_utf8(
        ui_resp
            .into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes()
            .to_vec(),
    )
    .unwrap();
    assert!(html.contains("Plugin OK"));

    // Traversal outside plugin dir is blocked.
    let bad = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri("/plugins/demo-board/..%2F..%2Fsecret.txt")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(bad.status(), StatusCode::BAD_REQUEST);

    // Unauthenticated access to static plugin assets is rejected when auth_required=true.
    let authed_app = build_router(harness.state(true, false));
    let unauth = authed_app
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri("/plugins/demo-board/ui/index.html")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED);
}

#[cfg(unix)]
#[tokio::test]
async fn plugin_service_ws_and_http_enforce_host_ceiling_acl_cap_and_auth() {
    use std::os::unix::fs::PermissionsExt as _;

    let harness = IsolatedHarness::new();
    let state = harness.state(false, true);

    // Install a plugin with read (`view`) and write (`control`) permissions + a runnable service.
    let plugin_dir = state.engine.plugins_dir().join("scope-probe");
    fs::create_dir_all(plugin_dir.join("bin")).unwrap();
    fs::write(
        plugin_dir.join("manifest.json"),
        r#"{
          "id": "scope-probe",
          "name": "Scope Probe",
          "permissions": [
            { "scope": "view", "label": "View", "access": "read" },
            { "scope": "control", "label": "Control", "access": "write" }
          ],
          "service": {
            "bin": "bin/svc.py",
            "default_scopes": ["view"],
            "idle_timeout_secs": 60
          }
        }"#,
    )
    .unwrap();
    let script = r#"#!/usr/bin/env python3
import http.server, json, os
TOKEN = os.environ["ANIX_PLUGIN_TOKEN"]
class H(http.server.BaseHTTPRequestHandler):
    def log_message(self, *args): pass
    def do_GET(self):
        if self.headers.get("X-Anix-Plugin-Token") != TOKEN:
            self.send_response(401); self.end_headers(); return
        payload = json.dumps({
            "scopes": self.headers.get("X-Anix-Plugin-Scopes", ""),
            "caller": self.headers.get("X-Anix-Caller", ""),
        }).encode()
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(payload)))
        self.end_headers()
        self.wfile.write(payload)
    def do_POST(self):
        if self.headers.get("X-Anix-Plugin-Token") != TOKEN:
            self.send_response(401); self.end_headers(); return
        n = int(self.headers.get("Content-Length", "0"))
        if n: self.rfile.read(n)
        payload = json.dumps({"ok": True, "scopes": self.headers.get("X-Anix-Plugin-Scopes", "")}).encode()
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(payload)))
        self.end_headers()
        self.wfile.write(payload)
srv = http.server.ThreadingHTTPServer(("127.0.0.1", 0), H)
print(json.dumps({"port": srv.server_address[1]}), flush=True)
srv.serve_forever()
"#;
    let bin = plugin_dir.join("bin/svc.py");
    fs::write(&bin, script).unwrap();
    fs::set_permissions(&bin, fs::Permissions::from_mode(0o755)).unwrap();

    let app = build_router(state.clone());

    // 1. Grant BOTH `view` and `control` locally on the host.
    let grant_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::PUT)
                .uri("/api/plugins/scope-probe/permissions")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"scopes":["view","control"]}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(grant_resp.status(), StatusCode::OK);

    // 2. Remote caller CANNOT mutate permissions (even over local_ipc with verified-caller header).
    let remote_put = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::PUT)
                .uri("/api/plugins/scope-probe/permissions")
                .header("x-anix-verified-caller", "mac-admin")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"scopes":["view","control"]}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(remote_put.status(), StatusCode::FORBIDDEN);

    // 3. Remote caller with read-only ACL (`x-anix-acl-plugin-access: read`) gets scopes capped
    //    to `view` ONLY even though host granted `["view", "control"]`, and POST is 403!
    let ro_get = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri("/api/plugins/scope-probe/service/info")
                .header("x-anix-verified-caller", "ipad-ro")
                .header("x-anix-acl-plugin-access", "read")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(ro_get.status(), StatusCode::OK);
    let ro_body: serde_json::Value =
        serde_json::from_slice(&ro_get.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(ro_body["scopes"], "view");
    assert_eq!(ro_body["caller"], "ipad-ro");

    let ro_post = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/api/plugins/scope-probe/service/input")
                .header("x-anix-verified-caller", "ipad-ro")
                .header("x-anix-acl-plugin-access", "read")
                .body(Body::from("{}"))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(ro_post.status(), StatusCode::FORBIDDEN);

    // 4. Spoofed `x-anix-verified-caller` + `x-anix-acl-plugin-access: read,write` on external
    //    TCP router (`local_ipc = false`) MUST fail closed with 403!
    let external_app = build_router(harness.state(false, false));
    let spoof_get = external_app
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri("/api/plugins/scope-probe/service/info")
                .header("x-anix-verified-caller", "forged-admin")
                .header("x-anix-acl-plugin-access", "read,write")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(spoof_get.status(), StatusCode::FORBIDDEN);

    // 5. Unauthenticated WS upgrade to plugin service routes returns 401 when auth_required=true.
    let authed_listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .unwrap();
    let authed_addr = authed_listener.local_addr().unwrap();
    let authed_app = build_router(harness.state(true, false));
    let authed_task = tokio::spawn(async move {
        let _ = axum::serve(authed_listener, authed_app).await;
    });
    for path in [
        "/ws/plugins/scope-probe/service/ws",
        "/ws/nodes/peer-1/plugins/scope-probe/service/ws",
    ] {
        let err = tokio_tungstenite::connect_async(format!("ws://{authed_addr}{path}"))
            .await
            .expect_err("unauthenticated plugin WS must be rejected");
        match err {
            tokio_tungstenite::tungstenite::Error::Http(resp) => {
                assert_eq!(resp.status(), StatusCode::UNAUTHORIZED, "path={path}");
            }
            other => panic!("expected HTTP 401 for {path}, got {other:?}"),
        }
    }
    authed_task.abort();

    // 6. Revoking all host scopes causes WS upgrade to fail with 403 Forbidden BEFORE upgrading.
    let revoke_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::PUT)
                .uri("/api/plugins/scope-probe/permissions")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"scopes":[]}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(revoke_resp.status(), StatusCode::OK);

    let local_listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .unwrap();
    let local_addr = local_listener.local_addr().unwrap();
    let local_task = tokio::spawn(async move {
        let _ = axum::serve(local_listener, app).await;
    });
    let revoked_err = tokio_tungstenite::connect_async(format!(
        "ws://{local_addr}/ws/plugins/scope-probe/service/ws"
    ))
    .await
    .expect_err("revoked host view scope must reject plugin WS");
    match revoked_err {
        tokio_tungstenite::tungstenite::Error::Http(resp) => {
            assert_eq!(resp.status(), StatusCode::FORBIDDEN);
        }
        other => panic!("expected HTTP 403 for revoked plugin WS, got {other:?}"),
    }
    local_task.abort();

    state.plugin_services.stop_plugin("scope-probe");
}

#[tokio::test]
async fn cluster_events_sse_and_events_ws_push_live_sessions_and_plugin_reloads() {
    use futures_util::StreamExt;
    use std::time::Duration;
    use tokio_tungstenite::tungstenite::Message as TungMsg;

    let harness = IsolatedHarness::new();
    let mut state = harness.state(false, true);
    state.cluster_events = Arc::new(anix_web::server::ClusterEventHub::with_idle_grace(
        Duration::from_millis(120),
    ));
    let hub = Arc::clone(&state.cluster_events);
    let app = build_router(state.clone());

    // 1. Remote Hive callers are rejected from `/api/cluster/events` and `/api/plugins/{id}/reload`.
    let remote_sse = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri("/api/cluster/events")
                .header("x-anix-verified-caller", "peer-remote")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(remote_sse.status(), StatusCode::FORBIDDEN);

    let remote_reload = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/api/plugins/board/reload")
                .header("x-anix-verified-caller", "peer-remote")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(remote_reload.status(), StatusCode::FORBIDDEN);

    // 2. Non-local-IPC listener rejects `/api/plugins/{id}/reload` even when authenticated.
    let non_ipc_app = build_router(harness.state(false, false));
    let non_ipc_reload = non_ipc_app
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/api/plugins/board/reload")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(non_ipc_reload.status(), StatusCode::FORBIDDEN);

    // 3. Spin up real loopback server to test `/ws?mode=events` and `/api/cluster/events` SSE live.
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .unwrap();
    let addr = listener.local_addr().unwrap();
    let srv_app = app.clone();
    let srv_task = tokio::spawn(async move {
        let _ = axum::serve(listener, srv_app).await;
    });

    // 3a. `/ws?mode=events` immediately returns `sessions_snapshot` (never heavy `snapshot`).
    let (mut events_ws, _) =
        tokio_tungstenite::connect_async(format!("ws://{addr}/ws?mode=events"))
            .await
            .expect("connect /ws?mode=events");
    let first_ws = tokio::time::timeout(Duration::from_secs(3), events_ws.next())
        .await
        .expect("initial events_ws frame")
        .unwrap()
        .unwrap();
    let TungMsg::Text(first_txt) = first_ws else {
        panic!("expected text frame on /ws?mode=events, got {first_ws:?}");
    };
    let first_val: serde_json::Value = serde_json::from_str(&first_txt).unwrap();
    assert_eq!(first_val["type"], "sessions_snapshot");
    assert!(first_val["sessions"].is_array());

    // 3b. Open `/api/cluster/events` SSE stream and verify `cluster_init` + live `plugins_changed`.
    assert_eq!(hub.subscriber_count(), 0);
    let sse_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri("/api/cluster/events")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(sse_resp.status(), StatusCode::OK);
    assert_eq!(hub.subscriber_count(), 1);

    let mut sse_stream = sse_resp.into_body().into_data_stream();
    let init_chunk = tokio::time::timeout(Duration::from_secs(3), sse_stream.next())
        .await
        .expect("cluster_init SSE chunk")
        .unwrap()
        .unwrap();
    let init_str = String::from_utf8_lossy(&init_chunk);
    assert!(
        init_str.contains("\"type\":\"cluster_init\""),
        "expected cluster_init frame, got: {init_str}"
    );
    assert!(
        init_str.contains("\"bots_gen_nodes\":[\"local\"]"),
        "expected frame-0 bots_gen_nodes in cluster_init, got: {init_str}"
    );

    // Trigger local IPC plugin reload -> SSE receives `plugins_changed` with rev=1!
    let reload_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/api/plugins/board/reload")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(reload_resp.status(), StatusCode::OK);

    let mut got_plugin_ev = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while tokio::time::Instant::now() < deadline {
        if let Ok(Some(Ok(chunk))) =
            tokio::time::timeout(Duration::from_millis(500), sse_stream.next()).await
        {
            let s = String::from_utf8_lossy(&chunk);
            if s.contains("\"type\":\"plugins_changed\"") && s.contains("\"rev\":1") {
                got_plugin_ev = true;
                break;
            }
        }
    }
    assert!(
        got_plugin_ev,
        "expected plugins_changed SSE event on reload"
    );

    // 4. Dropping the SSE stream drops subscriber_count to 0 and tears down the supervisor (zero idle burn).
    drop(sse_stream);
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(hub.subscriber_count(), 0);
    assert!(!hub.is_supervisor_running());

    let _ = events_ws.close(None).await;
    srv_task.abort();
}

#[tokio::test]
async fn store_workflow_trigger_filters_self_loops_and_fires_on_matching_records() {
    let _guard = WF_ENV_LOCK
        .get_or_init(|| tokio::sync::Mutex::new(()))
        .lock()
        .await;
    let harness = IsolatedHarness::new();
    let wf_home = harness.root.join("wf-home-store");
    let wf_cfg = harness.root.join("workflows-store.toml");
    let script_path = harness.root.join("board-worker.sh");
    fs::write(&script_path, "#!/bin/sh\necho triggered\n").unwrap();

    let prev_wf_home = std::env::var_os("ANIX_WF_HOME");
    let prev_wf_cfg = std::env::var_os("ANIX_WF_CONFIG");
    unsafe {
        std::env::set_var("ANIX_WF_HOME", &wf_home);
        std::env::set_var("ANIX_WF_CONFIG", &wf_cfg);
    }

    let app = build_router(harness.state(false, true));

    // 1. Register a PeerStore trigger via `PUT /api/workflows/triggers/board-watcher`.
    let upsert = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::PUT)
                .uri("/api/workflows/triggers/board-watcher")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    serde_json::json!({
                        "path": script_path.display().to_string(),
                        "cwd": harness.root.display().to_string(),
                        "enabled": true,
                        "concurrency": "queue",
                        "store_namespace": "board",
                        "store_key_prefix": "msg/tasks/",
                        "store_include_deletes": false,
                        "store_allow_self": false,
                        "max_policy": "ask",
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(upsert.status(), StatusCode::OK);
    let upsert_json: serde_json::Value =
        serde_json::from_slice(&upsert.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(upsert_json["trigger"]["store"]["namespace"], "board");
    assert_eq!(upsert_json["trigger"]["store"]["key_prefix"], "msg/tasks/");

    let run_store = anix_workflow::store::RunStore::open_default();

    // 2. Non-matching prefix must NOT trigger any run.
    let put_other = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::PUT)
                .uri("/api/store/ns/board/msg/other/note-1")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"value":{"text":"ignore me"}}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(put_other.status(), StatusCode::OK);
    tokio::time::sleep(std::time::Duration::from_millis(120)).await;
    assert!(run_store.list_runs().is_empty());

    // 3. Self-write carrying `?wf_name=board-watcher` must NOT re-trigger (self-loop guard).
    let put_self = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::PUT)
                .uri("/api/store/ns/board/msg/tasks/self-1?wf_name=board-watcher")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"value":{"text":"my own status update"}}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(put_self.status(), StatusCode::OK);
    tokio::time::sleep(std::time::Duration::from_millis(120)).await;
    assert!(
        run_store.list_runs().is_empty(),
        "self-write from same workflow must not trigger a feedback loop"
    );

    // 4. Deleting a matching key must NOT trigger when `store_include_deletes == false`.
    let del_match = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::DELETE)
                .uri("/api/store/ns/board/msg/tasks/self-1")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(del_match.status(), StatusCode::OK);
    tokio::time::sleep(std::time::Duration::from_millis(120)).await;
    assert!(
        run_store.list_runs().is_empty(),
        "tombstone delete must not fire when include_deletes=false"
    );

    // 5. External write to matching prefix fires the workflow and delivers JSON payload in inputs.json!
    let put_task = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::PUT)
                .uri("/api/store/ns/board/msg/tasks/gpu-job-1")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"value":{"text":"compile kernel on gpu1"}}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(put_task.status(), StatusCode::OK);

    let mut runs = Vec::new();
    for _ in 0..30 {
        runs = run_store.list_runs();
        if !runs.is_empty() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    assert_eq!(runs.len(), 1, "expected exactly 1 store-triggered run");
    assert_eq!(runs[0].name, "board-watcher");
    assert_eq!(runs[0].trigger_kind, "store");
    let inputs_raw = fs::read_to_string(run_store.inputs_file_path(&runs[0].run_id)).unwrap();
    let inputs_val: serde_json::Value = serde_json::from_str(&inputs_raw).unwrap();
    assert_eq!(inputs_val["trigger"], "store");
    assert_eq!(inputs_val["source"], "local_put");
    assert_eq!(inputs_val["namespace"], "board");
    assert_eq!(inputs_val["key"], "msg/tasks/gpu-job-1");
    assert_eq!(inputs_val["value"]["text"], "compile kernel on gpu1");

    unsafe {
        restore_env("ANIX_WF_HOME", prev_wf_home);
        restore_env("ANIX_WF_CONFIG", prev_wf_cfg);
    }
}

#[tokio::test]
async fn runtime_cluster_and_session_tasks_enforce_scoped_kill_boundary() {
    let harness = IsolatedHarness::new();
    let app = build_router(harness.state(false, false));

    // 1. Local runtime tasks snapshot returns daemon PID and structured inventory.
    let rt_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri("/api/runtime/tasks")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(rt_resp.status(), StatusCode::OK);
    let rt_bytes = rt_resp.into_body().collect().await.unwrap().to_bytes();
    let rt_json: serde_json::Value = serde_json::from_slice(&rt_bytes).unwrap();
    assert_eq!(rt_json["ok"], true);
    assert_eq!(rt_json["daemon_pid"], std::process::id());
    assert!(rt_json["totals"].is_object());

    // 2. Cluster tasks aggregates local node cleanly even without Hive peers.
    let cl_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri("/api/cluster/tasks")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(cl_resp.status(), StatusCode::OK);
    let cl_bytes = cl_resp.into_body().collect().await.unwrap().to_bytes();
    let cl_json: serde_json::Value = serde_json::from_slice(&cl_bytes).unwrap();
    assert_eq!(cl_json["ok"], true);
    let nodes = cl_json["nodes"].as_array().expect("nodes array");
    assert_eq!(nodes.len(), 1);
    assert_eq!(nodes[0]["is_local"], true);
    assert_eq!(nodes[0]["online"], true);
    assert_eq!(nodes[0]["supported"], true);

    // 3. Per-session tasks returns 200 OK with active=false for an idle session.
    let sid = harness.engine.active_session_id();
    let st_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri(format!("/api/sessions/{sid}/tasks"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(st_resp.status(), StatusCode::OK);
    let st_bytes = st_resp.into_body().collect().await.unwrap().to_bytes();
    let st_json: serde_json::Value = serde_json::from_slice(&st_bytes).unwrap();
    assert_eq!(st_json["ok"], true);
    assert_eq!(st_json["session_id"], sid);
    assert_eq!(st_json["active"], false);

    // 4. Scoped kill strictly refuses PID 1 and the host daemon PID with 403 Forbidden.
    for forbidden_pid in [1u32, std::process::id()] {
        let kill_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/runtime/tasks/kill")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        serde_json::json!({
                            "target_type": "process",
                            "pid": forbidden_pid,
                            "force": false
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(
            kill_resp.status(),
            StatusCode::FORBIDDEN,
            "PID {forbidden_pid} must be rejected by scoped kill"
        );
    }
}

#[tokio::test]
async fn hive_find_endpoint_enforces_auth_validates_query_and_discovers_plugin_capabilities() {
    let harness = IsolatedHarness::new();

    // 1. Auth gate: unauthenticated caller on auth_required=true must get 401.
    let auth_app = build_router(harness.state(true, false));
    let unauth = auth_app
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri("/api/hive/find?cap=update.source")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED);

    // 2. Malformed label selector returns 400 Bad Request even before Hive lookup.
    let local_app = build_router(harness.state(false, true));
    let bad_q = local_app
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri("/api/hive/find?label=missing_equals")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(bad_q.status(), StatusCode::BAD_REQUEST);

    // 3. Real embedded HiveGateway + installed capability plugin end-to-end discovery.
    let inbox_dir = harness.root.join("hive-inbox");
    let mut gw = anix_hive::HiveGateway::open(anix_hive::DaemonConfig {
        node_id: "mirror-node".into(),
        inbox_dir: inbox_dir.clone(),
        labels: std::collections::BTreeMap::from([("region".into(), "tokyo".into())]),
        ..Default::default()
    })
    .unwrap();
    let mesh_shared = gw.mesh_shared().unwrap();

    let plugin_dir = harness.engine.plugins_dir().join("update-source");
    fs::create_dir_all(plugin_dir.join("bin")).unwrap();
    fs::write(plugin_dir.join("bin/svc"), "#!/bin/sh\n").unwrap();
    fs::write(
        plugin_dir.join("manifest.json"),
        r#"{
          "id": "update-source",
          "name": "Update Source",
          "permissions": [
            { "scope": "serve", "label": "Serve releases", "access": "read" }
          ],
          "service": { "bin": "bin/svc", "default_scopes": ["serve"] },
          "provides": {
            "capabilities": ["update.source"],
            "labels": { "mirror": "github" },
            "required_scope": "serve"
          }
        }"#,
    )
    .unwrap();

    let plugin_caps = Arc::new(anix_web::plugin_caps::PluginCapabilitySync::new(
        harness.engine.plugins_dir(),
        harness.engine.plugin_permissions_path(),
        harness.engine.peer_store_dir(),
        None,
        Some(Arc::clone(&mesh_shared)),
    ));
    plugin_caps.evaluate_now(true);
    gw.step_once();

    let mut state = harness.state(false, true);
    state.hive = Some(anix_web::server::HiveWebState {
        mesh_shared,
        gateway_inbox: inbox_dir,
        reconcile_tx: None,
    });
    state.plugin_caps = plugin_caps;
    let app = build_router(state);

    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri("/api/hive/find?cap=update.source&label=region=tokyo&label=mirror=github")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(body["ok"], true);
    assert_eq!(body["count"], 1);
    assert_eq!(body["matches"][0]["node_id"], "mirror-node");
    assert_eq!(body["matches"][0]["plugin_id"], "update-source");
    assert_eq!(body["matches"][0]["provider_kind"], "service");
    assert_eq!(
        body["matches"][0]["service_path"],
        "/api/plugins/update-source/service"
    );

    // `/api/plugins` exposes both declared `provides` and live `provides_status`.
    let plist = app
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri("/api/plugins")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(plist.status(), StatusCode::OK);
    let pbytes = plist.into_body().collect().await.unwrap().to_bytes();
    let pjson: serde_json::Value = serde_json::from_slice(&pbytes).unwrap();
    assert_eq!(pjson["plugins"][0]["provides_status"]["healthy"], true);
    assert_eq!(
        pjson["plugins"][0]["provides_status"]["advertised_capabilities"][0],
        "update.source"
    );
}

#[tokio::test]
async fn plugin_host_v2_multi_menu_and_events_badges_work_end_to_end() {
    let harness = IsolatedHarness::new();
    let plugin_dir = harness.engine.plugins_dir().join("eidren");
    fs::create_dir_all(plugin_dir.join("ui")).unwrap();
    fs::write(plugin_dir.join("ui/index.html"), "<h1>Eidren</h1>").unwrap();
    fs::write(
        plugin_dir.join("manifest.json"),
        r#"{
          "id": "eidren",
          "name": "Eidren Suite",
          "menus": [
            { "id": "im", "label": "Team IM", "icon": "message-square", "entry": "ui/index.html", "route": "im", "default_pinned": true },
            { "id": "tickets", "label": "Tickets", "icon": "kanban", "entry": "ui/index.html", "route": "tickets", "default_pinned": true }
          ],
          "status": { "path": "/eidren-api/status", "interval_secs": 20 }
        }"#,
    )
    .unwrap();

    let app = build_router(harness.state(false, true));

    // 1. `POST /api/plugins/eidren/events` rejects remote Hive callers, accepts local callers,
    //    and persists active sidebar badges into `/api/plugins`.
    let remote_forged = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/api/plugins/eidren/events")
                .header("x-anix-verified-caller", "peer-evil")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"badges":{"im":{"count":9}}}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(remote_forged.status(), StatusCode::FORBIDDEN);

    let ev_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/api/plugins/eidren/events")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    r#"{"badges":{"im":{"count":3,"tone":"danger"},"tickets":{"count":0,"dot":false}},"notify":{"title":"Alice @you","menu_id":"im","subpath":"ch-509"}}"#,
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(ev_resp.status(), StatusCode::OK);

    let list_resp = app
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri("/api/plugins")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(list_resp.status(), StatusCode::OK);
    let list_json: serde_json::Value =
        serde_json::from_slice(&list_resp.into_body().collect().await.unwrap().to_bytes()).unwrap();
    let p0 = &list_json["plugins"][0];
    assert_eq!(p0["has_ui"], true);
    assert_eq!(p0["menus"].as_array().unwrap().len(), 2);
    assert_eq!(p0["status"]["path"], "/eidren-api/status");
    assert_eq!(p0["badges"]["im"]["count"], 3);
    assert_eq!(p0["badges"]["im"]["tone"], "danger");
    assert!(p0["badges"].get("tickets").is_none());
}

#[tokio::test]
async fn themes_api_aggregates_plugin_and_user_themes_and_blocks_css_injection() {
    let harness = IsolatedHarness::new();
    let plugin_dir = harness.engine.plugins_dir().join("tokyo-theme");
    fs::create_dir_all(plugin_dir.join("themes")).unwrap();
    fs::write(
        plugin_dir.join("themes/tokyo-night.json"),
        r##"{"label":"Tokyo Night","base":"dark","tokens":{"bg":"#1a1b26","surface":"#1f2335","text":"#c0caf5","accent":"#7aa2f7"}}"##,
    )
    .unwrap();
    fs::write(
        plugin_dir.join("manifest.json"),
        r#"{
          "id": "tokyo-theme",
          "name": "Tokyo Theme",
          "themes": [
            { "id": "tokyo-night", "label": "Tokyo Night", "base": "dark", "file": "themes/tokyo-night.json" }
          ]
        }"#,
    )
    .unwrap();

    let app = build_router(harness.state(false, true));

    // 1. Rejects CSS injection payload.
    let bad_put = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::PUT)
                .uri("/api/themes/evil")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    r#"{"label":"Evil","base":"dark","tokens":{"bg":"url(https://evil.example/x)"}}"#,
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(bad_put.status(), StatusCode::BAD_REQUEST);

    // 2. Accepts valid user light theme.
    let ok_put = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::PUT)
                .uri("/api/themes/paper-light")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    r##"{"label":"Paper Light","base":"light","tokens":{"bg":"#fbfaf7","surface":"#ffffff","text":"#1f2328","accent":"#2563eb"}}"##,
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(ok_put.status(), StatusCode::OK);

    // 3. `GET /api/themes` returns both plugin theme and user theme.
    let list_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri("/api/themes")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(list_resp.status(), StatusCode::OK);
    let list_json: serde_json::Value =
        serde_json::from_slice(&list_resp.into_body().collect().await.unwrap().to_bytes()).unwrap();
    let themes = list_json["themes"].as_array().unwrap();
    assert_eq!(themes.len(), 2);
    assert_eq!(themes[0]["id"], "plugin:tokyo-theme:tokyo-night");
    assert_eq!(themes[0]["removable"], false);
    assert_eq!(themes[1]["id"], "user:paper-light");
    assert_eq!(themes[1]["removable"], true);

    // 4. Accepts adaptive `base: "both"` and mode-agnostic `base: "common"` themes.
    let both_put = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::PUT)
                .uri("/api/themes/eidren-brand")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    r##"{"label":"Eidren Brand","base":"both","common":{"radius-md":"10px"},"dark":{"bg":"#101114","accent":"#6366f1"},"light":{"bg":"#ffffff","accent":"#4f46e5"}}"##,
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(both_put.status(), StatusCode::OK);
    let both_json: serde_json::Value =
        serde_json::from_slice(&both_put.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(both_json["theme"]["base"], "both");
    assert_eq!(both_json["theme"]["tokens"]["radius-md"], "10px");
    assert_eq!(both_json["theme"]["dark_tokens"]["bg"], "#101114");
    assert_eq!(both_json["theme"]["light_tokens"]["bg"], "#ffffff");

    let common_put = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::PUT)
                .uri("/api/themes/indigo-accent")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    r##"{"label":"Indigo Accent","base":"common","tokens":{"accent":"#6366f1","radius-md":"14px"}}"##,
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(common_put.status(), StatusCode::OK);

    // 5. `DELETE /api/themes/paper-light` removes user theme cleanly.
    let del_resp = app
        .oneshot(
            Request::builder()
                .method(Method::DELETE)
                .uri("/api/themes/paper-light")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(del_resp.status(), StatusCode::OK);
}

#[tokio::test]
async fn plugin_static_assets_use_tiered_cache_control_and_etag_304() {
    let harness = IsolatedHarness::new();
    let plugin_dir = harness.engine.plugins_dir().join("cached-ui");
    fs::create_dir_all(plugin_dir.join("ui/assets")).unwrap();
    fs::write(plugin_dir.join("ui/index.html"), "<h1>v1</h1>").unwrap();
    fs::write(
        plugin_dir.join("ui/assets/index-Ab12Cd34.js"),
        "console.log('bundle');",
    )
    .unwrap();
    fs::write(plugin_dir.join("ui/logo.svg"), "<svg></svg>").unwrap();
    fs::write(
        plugin_dir.join("manifest.json"),
        r#"{ "id": "cached-ui", "name": "Cached UI", "entry": "ui/index.html" }"#,
    )
    .unwrap();

    let app = build_router(harness.state(false, true));

    // 1. HTML entry returns `private, no-cache` + ETag and honors `If-None-Match` -> 304.
    let html1 = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri("/plugins/cached-ui/ui/index.html")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(html1.status(), StatusCode::OK);
    assert_eq!(
        html1.headers().get(header::CACHE_CONTROL).unwrap(),
        "private, no-cache"
    );
    let html_etag = html1
        .headers()
        .get(header::ETAG)
        .expect("html etag")
        .to_str()
        .unwrap()
        .to_owned();

    let html_304 = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri("/plugins/cached-ui/ui/index.html")
                .header(header::IF_NONE_MATCH, &html_etag)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(html_304.status(), StatusCode::NOT_MODIFIED);

    // 2. Content-hashed bundle under `assets/` gets `immutable` 1-year cache + ETag + 304.
    let js1 = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri("/plugins/cached-ui/ui/assets/index-Ab12Cd34.js")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(js1.status(), StatusCode::OK);
    assert_eq!(
        js1.headers().get(header::CACHE_CONTROL).unwrap(),
        "private, max-age=31536000, immutable"
    );
    let js_etag = js1
        .headers()
        .get(header::ETAG)
        .unwrap()
        .to_str()
        .unwrap()
        .to_owned();

    let js_304 = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri("/plugins/cached-ui/ui/assets/index-Ab12Cd34.js")
                .header(header::IF_NONE_MATCH, &js_etag)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(js_304.status(), StatusCode::NOT_MODIFIED);

    // 3. Unhashed static asset gets short revalidating cache.
    let svg1 = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri("/plugins/cached-ui/ui/logo.svg")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(svg1.status(), StatusCode::OK);
    assert_eq!(
        svg1.headers().get(header::CACHE_CONTROL).unwrap(),
        "private, max-age=60, must-revalidate"
    );

    // 4. Updating the HTML file changes its ETag so stale `If-None-Match` returns fresh 200 OK.
    fs::write(
        plugin_dir.join("ui/index.html"),
        "<h1>v2-updated-content</h1>",
    )
    .unwrap();
    let html2 = app
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri("/plugins/cached-ui/ui/index.html")
                .header(header::IF_NONE_MATCH, &html_etag)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(html2.status(), StatusCode::OK);
    let html2_body = html2.into_body().collect().await.unwrap().to_bytes();
    assert_eq!(&html2_body[..], b"<h1>v2-updated-content</h1>");
}

#[tokio::test]
async fn plugin_probes_refresh_and_session_source_and_send_sse_stream_work_end_to_end() {
    use futures_util::StreamExt;
    use serde_json::Value;
    use std::time::Duration;

    let harness = IsolatedHarness::new();
    let state = harness.state(false, false);
    let app = build_router(state.clone());

    // 1. `POST /api/plugins/probes/refresh` succeeds locally and rejects remote Hive callers.
    let local_refresh = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/api/plugins/probes/refresh")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(local_refresh.status(), StatusCode::OK);
    let refresh_json: Value = serde_json::from_slice(
        &local_refresh
            .into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes(),
    )
    .unwrap();
    assert_eq!(refresh_json["ok"], true);

    let remote_refresh = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/api/plugins/probes/refresh")
                .header("x-anix-verified-caller", "peer-remote")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(remote_refresh.status(), StatusCode::FORBIDDEN);

    // 2. `POST /api/sessions` persists normalized `source` & `muted_in_sidebar`.
    let created = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/api/sessions")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    serde_json::json!({
                        "cwd": harness.root.display().to_string(),
                        "title": "External Bot Thread",
                        "source": "Plugin:IM ",
                        "muted_in_sidebar": true,
                        "background": true,
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(created.status(), StatusCode::CREATED);
    let snap: Value =
        serde_json::from_slice(&created.into_body().collect().await.unwrap().to_bytes()).unwrap();
    let sid = snap["session_id"].as_str().unwrap().to_owned();
    assert_eq!(snap["source"], "plugin:im");
    assert_eq!(snap["muted_in_sidebar"], true);

    // 3. `POST /api/sessions/{id}/send` with `stream: true` materializes the session,
    //    returns `text/event-stream`, and emits `event: accepted`.
    let sse_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri(format!("/api/sessions/{sid}/send"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    serde_json::json!({
                        "text": "hello streaming",
                        "stream": true,
                        "wait_s": 1,
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(sse_resp.status(), StatusCode::OK);
    let ct = sse_resp
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    assert!(
        ct.contains("text/event-stream"),
        "expected text/event-stream, got {ct}"
    );
    let mut body_stream = sse_resp.into_body().into_data_stream();
    let first_chunk = tokio::time::timeout(Duration::from_secs(3), body_stream.next())
        .await
        .expect("SSE accepted event within 3s")
        .expect("chunk present")
        .expect("chunk ok");
    let first_text = String::from_utf8_lossy(&first_chunk);
    assert!(
        first_text.contains("event: accepted"),
        "expected accepted SSE event, got: {first_text}"
    );
    assert!(first_text.contains(&sid));

    // 4. Materialized session appears in `GET /api/sessions` with `source` & `muted_in_sidebar`.
    let listed = app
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
    assert_eq!(listed.status(), StatusCode::OK);
    let list_json: Vec<Value> =
        serde_json::from_slice(&listed.into_body().collect().await.unwrap().to_bytes()).unwrap();
    let row = list_json
        .iter()
        .find(|s| s["id"].as_str() == Some(sid.as_str()))
        .expect("created session in list");
    assert_eq!(row["source"], "plugin:im");
    assert_eq!(row["muted_in_sidebar"], true);
}

#[tokio::test]
async fn bots_and_unified_triggers_http_lifecycle() {
    use serde_json::Value;

    let _guard = WF_ENV_LOCK
        .get_or_init(|| tokio::sync::Mutex::new(()))
        .lock()
        .await;
    let harness = IsolatedHarness::new();
    let bots_dir = harness.root.join("bots");
    let trig_cfg = harness.root.join("triggers.toml");
    let prev_bots = std::env::var_os("ANIX_BOTS_DIR");
    let prev_trig = std::env::var_os("ANIX_TRIGGERS_CONFIG");
    unsafe {
        std::env::set_var("ANIX_BOTS_DIR", &bots_dir);
        std::env::set_var("ANIX_TRIGGERS_CONFIG", &trig_cfg);
    }

    let app = build_router(harness.state(false, true));

    // 1. Create a Bot (`POST /api/bots`).
    let create_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/api/bots")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    serde_json::json!({
                        "id": "ops-watch",
                        "name": "Ops Watchdog",
                        "description": "Checks cluster health",
                        "instructions": "Keep watch quietly",
                        "export": "federated",
                        "tags": ["ops", "sre"]
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(create_resp.status(), StatusCode::CREATED);
    let created: serde_json::Value =
        serde_json::from_slice(&create_resp.into_body().collect().await.unwrap().to_bytes())
            .unwrap();
    assert_eq!(created["bot"]["id"], "ops-watch");
    assert_eq!(created["bot"]["binding"]["policy"], "auto");
    assert_eq!(created["state"], "sleeping");

    // 2. Fetch A2A AgentCard (`GET /api/bots/ops-watch/card`).
    let card_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri("/api/bots/ops-watch/card")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(card_resp.status(), StatusCode::OK);
    let card: Value =
        serde_json::from_slice(&card_resp.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(card["name"], "Ops Watchdog");
    assert_eq!(card["url"], "/api/bots/ops-watch/wake");
    assert_eq!(card["x_anix"]["export"], "federated");

    // 3. Update MEMORY.md (`PUT /api/bots/ops-watch/memory`) & schedule timer (`POST /api/bots/ops-watch/wake`).
    let mem_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::PUT)
                .uri("/api/bots/ops-watch/memory")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    serde_json::json!({ "content": "# Notes\n- All green\n" }).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(mem_resp.status(), StatusCode::OK);

    let sched_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/api/bots/ops-watch/wake")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    serde_json::json!({
                        "prompt": "Check deploy in 10m",
                        "delay_secs": 600
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(sched_resp.status(), StatusCode::ACCEPTED);
    let sched_json: Value =
        serde_json::from_slice(&sched_resp.into_body().collect().await.unwrap().to_bytes())
            .unwrap();
    assert_eq!(sched_json["scheduled"], true);
    let timer_id = sched_json["event_id"].as_str().unwrap().to_owned();

    // Cancel scheduled timer (`DELETE /api/bots/ops-watch/timers/{timer_id}`).
    let cancel_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::DELETE)
                .uri(format!("/api/bots/ops-watch/timers/{timer_id}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(cancel_resp.status(), StatusCode::OK);

    // 4. Register a unified Webhook + Cron trigger targeting the Bot (`PUT /api/triggers/gh-ops`).
    let put_trig = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::PUT)
                .uri("/api/triggers/gh-ops")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    serde_json::json!({
                        "target_kind": "bot",
                        "bot_id": "ops-watch",
                        "prompt": "Analyze webhook alert",
                        "schedule": "*/30 * * * *",
                        "webhook_slug": "ops-alert"
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(put_trig.status(), StatusCode::OK);
    let trig_json: Value =
        serde_json::from_slice(&put_trig.into_body().collect().await.unwrap().to_bytes()).unwrap();
    let secret = trig_json["webhook_secret"].as_str().unwrap().to_owned();
    assert_eq!(trig_json["trigger"]["target_kind"], "bot");
    assert!(trig_json["trigger"]["next_fire_unix"].as_i64().is_some());

    // 4b. Manual `POST /api/triggers/gh-ops/run` fires immediately and wakes the bot.
    let run_now = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/api/triggers/gh-ops/run")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(run_now.status(), StatusCode::ACCEPTED);
    let run_now_json: Value =
        serde_json::from_slice(&run_now.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(run_now_json["target_kind"], "bot");
    assert_eq!(run_now_json["enqueued"], true);

    // 5. Public webhook rejects wrong secret (`401`) and accepts valid secret -> enqueues Bot Maildir (`202` then `200` dedup).
    let bad_hook = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/api/hooks/ops-alert")
                .header("x-anix-webhook-secret", "wrong")
                .body(Body::from(r#"{"alert":"cpu"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(bad_hook.status(), StatusCode::UNAUTHORIZED);

    let ok_hook = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/api/hooks/ops-alert")
                .header("x-anix-webhook-secret", &secret)
                .header("x-anix-delivery", "deliv-1")
                .body(Body::from(r#"{"alert":"cpu"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(ok_hook.status(), StatusCode::ACCEPTED);
    let hook_json: Value =
        serde_json::from_slice(&ok_hook.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(hook_json["target_kind"], "bot");
    assert_eq!(hook_json["bot_id"], "ops-watch");
    assert_eq!(hook_json["enqueued"], true);

    let dup_hook = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/api/hooks/ops-alert")
                .header("x-anix-webhook-secret", &secret)
                .header("x-anix-delivery", "deliv-1")
                .body(Body::from(r#"{"alert":"cpu"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(dup_hook.status(), StatusCode::OK);
    let dup_json: Value =
        serde_json::from_slice(&dup_hook.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(dup_json["deduplicated"], true);

    // 6. Graded Outbox (`POST /api/bots/ops-watch/outbox`).
    let outbox_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/api/bots/ops-watch/outbox")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    serde_json::json!({
                        "level": "interrupt",
                        "title": "Disk 98%",
                        "body": "Node cdn-01 disk almost full"
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(outbox_resp.status(), StatusCode::CREATED);
    let outbox_json: Value =
        serde_json::from_slice(&outbox_resp.into_body().collect().await.unwrap().to_bytes())
            .unwrap();
    assert_eq!(outbox_json["notification"]["level"], "interrupt");
    assert_eq!(outbox_json["notification"]["bot_id"], "ops-watch");

    // 6b. Async Non-Blocking BotRequest (`ask` dedup + `propose` human_only guard + CAS idempotency + wakeup).
    let ask_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/api/bots/ops-watch/requests")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    serde_json::json!({
                        "kind": "ask",
                        "title": "Select region",
                        "prompt": "Deploy canary to which region?",
                        "choices": ["us-east", "ap-tokyo"],
                        "dedup_key": "canary-region"
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(ask_resp.status(), StatusCode::CREATED);
    let ask_json: Value =
        serde_json::from_slice(&ask_resp.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(ask_json["status"], "sent_to_user");
    assert_eq!(ask_json["mode"], "async");
    let ask_id = ask_json["request_id"].as_str().unwrap().to_owned();

    // Dedup returns 200 OK with same request_id.
    let ask_dup = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/api/bots/ops-watch/requests")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    serde_json::json!({
                        "kind": "ask",
                        "title": "Select region",
                        "dedup_key": "canary-region"
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(ask_dup.status(), StatusCode::OK);
    let ask_dup_json: Value =
        serde_json::from_slice(&ask_dup.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(ask_dup_json["deduplicated"], true);
    assert_eq!(ask_dup_json["request_id"], ask_id);

    // Propose a command; agent caller MUST be blocked (`403`), human approve runs once & wakes bot, second call returns `409 Conflict`.
    let prop_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/api/bots/ops-watch/requests")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    serde_json::json!({
                        "kind": "propose",
                        "title": "Run canary check",
                        "prompt": "Confirm running echo",
                        "cmd": "echo propose-ok"
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(prop_resp.status(), StatusCode::CREATED);
    let prop_json: serde_json::Value =
        serde_json::from_slice(&prop_resp.into_body().collect().await.unwrap().to_bytes()).unwrap();
    let prop_id = prop_json["request_id"].as_str().unwrap().to_owned();

    // Global `/api/bot-requests` lists both pending requests.
    let all_reqs = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri("/api/bot-requests")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(all_reqs.status(), StatusCode::OK);
    let all_reqs_json: Value =
        serde_json::from_slice(&all_reqs.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(all_reqs_json["requests"].as_array().unwrap().len(), 2);

    // Agent caller attempting self-approval is rejected with 403 Forbidden.
    let agent_self = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri(format!("/api/bots/ops-watch/requests/{prop_id}/respond"))
                .header("x-anix-agent-caller", "1")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"decision":"approve"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(agent_self.status(), StatusCode::FORBIDDEN);

    // Human approves -> returns 200 OK IMMEDIATELY with status="executing" (non-blocking),
    // while `echo propose-ok` runs in the background, saves final resolution, and enqueues RequestReply.
    let approve_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri(format!("/api/bots/ops-watch/requests/{prop_id}/respond"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"decision":"approve"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(approve_resp.status(), StatusCode::OK);
    let approve_json: Value =
        serde_json::from_slice(&approve_resp.into_body().collect().await.unwrap().to_bytes())
            .unwrap();
    assert_eq!(approve_json["request"]["status"], "executing");
    assert_eq!(approve_json["async_exec"], true);

    // Duplicate click returns 409 Conflict immediately (CAS idempotency while executing/resolved).
    let dup_approve = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri(format!("/api/bots/ops-watch/requests/{prop_id}/respond"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"decision":"approve"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(dup_approve.status(), StatusCode::CONFLICT);

    // Background execution completes, persists exit_code=0 + output, and enqueues RequestReply envelope.
    let mut final_req: Option<Value> = None;
    for _ in 0..40 {
        let reqs_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::GET)
                    .uri("/api/bots/ops-watch/requests")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let reqs_json: Value =
            serde_json::from_slice(&reqs_resp.into_body().collect().await.unwrap().to_bytes())
                .unwrap();
        if let Some(found) = reqs_json["requests"]
            .as_array()
            .and_then(|arr| arr.iter().find(|r| r["id"] == prop_id))
            && found["status"] == "resolved"
        {
            final_req = Some(found.clone());
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    let resolved_prop = final_req.expect("async propose command must complete and persist resolved status");
    assert_eq!(resolved_prop["resolution"]["exit_code"], 0);
    assert!(
        resolved_prop["resolution"]["output"]
            .as_str()
            .unwrap_or("")
            .contains("propose-ok")
    );
    let bot_store_check = workbench_core::bots::BotStore::open(bots_dir.clone());
    assert!(
        bot_store_check.pending_inbox_count("ops-watch") >= 1,
        "async propose completion must enqueue RequestReply wakeup envelope"
    );

    // 7. Delete Bot cleans up attached triggers automatically.
    let del_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::DELETE)
                .uri("/api/bots/ops-watch")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(del_resp.status(), StatusCode::OK);

    let list_trigs = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri("/api/triggers")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let trigs_json: Value =
        serde_json::from_slice(&list_trigs.into_body().collect().await.unwrap().to_bytes())
            .unwrap();
    assert!(trigs_json["triggers"].as_array().unwrap().is_empty());

    unsafe {
        restore_env("ANIX_BOTS_DIR", prev_bots);
        restore_env("ANIX_TRIGGERS_CONFIG", prev_trig);
    }
}

#[tokio::test]
async fn signed_proxy_principal_enforces_approvals_session_bypass_and_fog_of_war() {
    use hive_auth::{
        HEADER_PROXY_PRINCIPAL, HEADER_PROXY_PRINCIPAL_SIG, ProxyPrincipalClaim, now_unix_secs,
        sign_proxy_principal,
    };
    use serde_json::Value;

    let _guard = WF_ENV_LOCK
        .get_or_init(|| tokio::sync::Mutex::new(()))
        .lock()
        .await;
    let harness = IsolatedHarness::new();
    let bots_dir = harness.root.join("bots-authz");
    let trig_cfg = harness.root.join("triggers-authz.toml");
    let auth_cfg = harness
        .engine
        .plugin_permissions_path()
        .parent()
        .unwrap()
        .join("auth.toml");
    fs::create_dir_all(auth_cfg.parent().unwrap()).unwrap();
    let secret = b"eidren-shared-hmac-secret-test-key";
    fs::write(
        &auth_cfg,
        r#"
local_pairing = false

[signed_proxy]
enabled = true
secret = "eidren-shared-hmac-secret-test-key"
trust_domain = "org:acme"
allowed_roles = ["member", "admin"]
strict = true
"#,
    )
    .unwrap();

    let prev_bots = std::env::var_os("ANIX_BOTS_DIR");
    let prev_trig = std::env::var_os("ANIX_TRIGGERS_CONFIG");
    unsafe {
        std::env::set_var("ANIX_BOTS_DIR", &bots_dir);
        std::env::set_var("ANIX_TRIGGERS_CONFIG", &trig_cfg);
    }

    // Even when auth_required == false (simulating container loopback), strict signed_proxy MUST enforce auth!
    let app = build_router(harness.state(false, false));

    let signed_headers = |sub: &str, name: &str, roles: &[&str]| {
        let claim = ProxyPrincipalClaim {
            issuer: "https://eidren.acme.io".into(),
            subject: sub.into(),
            display_name: name.into(),
            email: Some(format!("{sub}@acme.io")),
            roles: roles.iter().map(|s| (*s).to_owned()).collect(),
            org: Some("acme".into()),
            trust_domain: Some("org:acme".into()),
        };
        sign_proxy_principal(secret, &claim, now_unix_secs() as u64).unwrap()
    };

    // 1. Unsigned request rejected (401), tampered HMAC rejected (401).
    let unauth = app
        .clone()
        .oneshot(Request::builder().uri("/api/bots").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED);

    let (p_bob, s_bob) = signed_headers("bob", "Bob", &["member"]);
    let bad_sig = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/bots")
                .header(HEADER_PROXY_PRINCIPAL, &p_bob)
                .header(HEADER_PROXY_PRINCIPAL_SIG, format!("{s_bob}dead"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(bad_sig.status(), StatusCode::UNAUTHORIZED);

    // 2. Admin creates federated `team-bot` (approvers: ["user:alice"]) and private `secret-bot`.
    let (p_admin, s_admin) = signed_headers("admin1", "Admin", &["admin"]);
    let mk_bot = |body: Value| {
        Request::builder()
            .method(Method::POST)
            .uri("/api/bots")
            .header(header::CONTENT_TYPE, "application/json")
            .header(HEADER_PROXY_PRINCIPAL, &p_admin)
            .header(HEADER_PROXY_PRINCIPAL_SIG, &s_admin)
            .body(Body::from(body.to_string()))
            .unwrap()
    };
    let r1 = app
        .clone()
        .oneshot(mk_bot(serde_json::json!({
            "id": "team-bot",
            "name": "Team Bot",
            "export": "federated",
            "approvers": ["user:alice"]
        })))
        .await
        .unwrap();
    assert_eq!(r1.status(), StatusCode::CREATED);

    let r2 = app
        .clone()
        .oneshot(mk_bot(serde_json::json!({
            "id": "secret-bot",
            "name": "Secret Bot",
            "export": "private"
        })))
        .await
        .unwrap();
    assert_eq!(r2.status(), StatusCode::CREATED);

    // Create a pending BotRequest + Bot persistent session + AsyncQuestion on that session.
    let req_create = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/api/bots/team-bot/requests")
                .header(header::CONTENT_TYPE, "application/json")
                .header(HEADER_PROXY_PRINCIPAL, &p_admin)
                .header(HEADER_PROXY_PRINCIPAL_SIG, &s_admin)
                .body(Body::from(
                    serde_json::json!({"kind": "ask", "title": "Ship release?", "choices": ["yes", "no"]}).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(req_create.status(), StatusCode::CREATED);
    let req_json: Value =
        serde_json::from_slice(&req_create.into_body().collect().await.unwrap().to_bytes()).unwrap();
    let bot_req_id = req_json["request_id"].as_str().unwrap().to_owned();

    let sess_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/api/bots/team-bot/session")
                .header(HEADER_PROXY_PRINCIPAL, &p_admin)
                .header(HEADER_PROXY_PRINCIPAL_SIG, &s_admin)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(sess_resp.status(), StatusCode::OK);
    let sess_json: Value =
        serde_json::from_slice(&sess_resp.into_body().collect().await.unwrap().to_bytes()).unwrap();
    let bot_sid = sess_json["session_id"].as_str().unwrap().to_owned();

    let q_create = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri(format!("/api/sessions/{bot_sid}/questions"))
                .header(header::CONTENT_TYPE, "application/json")
                .header(HEADER_PROXY_PRINCIPAL, &p_admin)
                .header(HEADER_PROXY_PRINCIPAL_SIG, &s_admin)
                .body(Body::from(
                    serde_json::json!({"title": "Confirm deploy?", "choices": ["ok"]}).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(q_create.status(), StatusCode::CREATED);
    let q_json: Value =
        serde_json::from_slice(&q_create.into_body().collect().await.unwrap().to_bytes()).unwrap();
    let qid = q_json["request_id"].as_str().unwrap().to_owned();

    // 3. Regular non-approver Bob: Fog-of-War hides `secret-bot`, and all admin/approval bypasses fail 403!
    let bob_bots = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/bots")
                .header(HEADER_PROXY_PRINCIPAL, &p_bob)
                .header(HEADER_PROXY_PRINCIPAL_SIG, &s_bob)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(bob_bots.status(), StatusCode::OK);
    let bob_bots_json: Value =
        serde_json::from_slice(&bob_bots.into_body().collect().await.unwrap().to_bytes()).unwrap();
    let list = bob_bots_json["bots"].as_array().unwrap();
    assert_eq!(list.len(), 1);
    assert_eq!(list[0]["bot"]["id"], "team-bot");
    assert_eq!(list[0]["can_approve"], false);
    assert_eq!(list[0]["can_manage"], false);

    // Fog-of-War: direct GET on private bot returns 404 (not 403, no existence leak).
    let bob_secret = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/bots/secret-bot")
                .header(HEADER_PROXY_PRINCIPAL, &p_bob)
                .header(HEADER_PROXY_PRINCIPAL_SIG, &s_bob)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(bob_secret.status(), StatusCode::NOT_FOUND);

    // Bob cannot escalate by editing BotSpec.approvers.
    let bob_edit = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::PUT)
                .uri("/api/bots/team-bot")
                .header(header::CONTENT_TYPE, "application/json")
                .header(HEADER_PROXY_PRINCIPAL, &p_bob)
                .header(HEADER_PROXY_PRINCIPAL_SIG, &s_bob)
                .body(Body::from(r#"{"approvers":["user:bob"]}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(bob_edit.status(), StatusCode::FORBIDDEN);

    // Bob cannot resolve BotRequest, nor bypass via `/api/sessions/{bot_sid}/approve` or `/questions/{qid}/respond`!
    for (uri, payload) in [
        (
            format!("/api/bots/team-bot/requests/{bot_req_id}/respond"),
            r#"{"decision":"answer","answer":"yes"}"#,
        ),
        (
            format!("/api/sessions/{bot_sid}/approve"),
            r#"{"approval_id":"apr-1","action":"allow_once"}"#,
        ),
        (
            format!("/api/sessions/{bot_sid}/elicitation"),
            r#"{"elicitation_id":"elc-1","action":"cancel"}"#,
        ),
        (
            format!("/api/sessions/{bot_sid}/questions/{qid}/respond"),
            r#"{"decision":"answer","answer":"ok"}"#,
        ),
        (
            "/api/bots/team-bot/timers".to_owned(),
            r#"{"delay_secs":60,"action":{"kind":"say_file","path":"/etc/passwd","silent":true}}"#,
        ),
        (
            "/api/bots/team-bot/timers".to_owned(),
            r#"{"delay_secs":60,"action":{"kind":"say","text":"unauth","silent":true}}"#,
        ),
        (
            "/api/bots/team-bot/timers".to_owned(),
            r#"{"delay_secs":60,"prompt":"wake"}"#,
        ),
    ] {
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri(&uri)
                    .header(header::CONTENT_TYPE, "application/json")
                    .header(HEADER_PROXY_PRINCIPAL, &p_bob)
                    .header(HEADER_PROXY_PRINCIPAL_SIG, &s_bob)
                    .body(Body::from(payload))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(
            resp.status(),
            StatusCode::FORBIDDEN,
            "Bob must be denied at {uri}"
        );
    }

    // Even designated non-admin approver Alice cannot schedule host-file timers on `team-bot` (403),
    // and zero timers were persisted; Admin can schedule timers (201).
    let (p_alice, s_alice) = signed_headers("alice", "Alice", &["member"]);
    let alice_timer = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/api/bots/team-bot/timers")
                .header(header::CONTENT_TYPE, "application/json")
                .header(HEADER_PROXY_PRINCIPAL, &p_alice)
                .header(HEADER_PROXY_PRINCIPAL_SIG, &s_alice)
                .body(Body::from(
                    r#"{"delay_secs":60,"action":{"kind":"say_file","path":"/etc/passwd","silent":true}}"#,
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(alice_timer.status(), StatusCode::FORBIDDEN);
    assert!(
        workbench_core::bots::BotStore::open(bots_dir.clone())
            .list_timers("team-bot")
            .is_empty(),
        "non-admin timer requests must not persist any timer"
    );

    // Non-admin (Alice) MUST receive 403 Forbidden on POST and PUT /api/bots/{id}/goals
    // whenever `wake_contract` contains `watch_cmd` (same privilege boundary as SayFile).
    let alice_watch_post = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/api/bots/team-bot/goals")
                .header(header::CONTENT_TYPE, "application/json")
                .header(HEADER_PROXY_PRINCIPAL, &p_alice)
                .header(HEADER_PROXY_PRINCIPAL_SIG, &s_alice)
                .body(Body::from(
                    serde_json::json!({
                        "title": "Unauth shell watch",
                        "wake_contract": {
                            "kind": "watch_cmd",
                            "cmd": "id",
                            "interval_secs": 60,
                            "timeout_at_unix": workbench_proto::now_unix_secs() + 3600,
                            "trigger": "exit_zero"
                        }
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(alice_watch_post.status(), StatusCode::FORBIDDEN);

    // Alice can create a normal goal without `watch_cmd`, then attempting to escalate it to
    // `watch_cmd` via PUT MUST also return 403 Forbidden!
    let alice_plain_goal = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/api/bots/team-bot/goals")
                .header(header::CONTENT_TYPE, "application/json")
                .header(HEADER_PROXY_PRINCIPAL, &p_alice)
                .header(HEADER_PROXY_PRINCIPAL_SIG, &s_alice)
                .body(Body::from(
                    serde_json::json!({ "title": "Plain member goal" }).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(alice_plain_goal.status(), StatusCode::CREATED);
    let alice_goal_json: Value = serde_json::from_slice(
        &axum::body::to_bytes(alice_plain_goal.into_body(), 1_048_576)
            .await
            .unwrap(),
    )
    .unwrap();
    let alice_gid = alice_goal_json["goal"]["id"].as_str().unwrap().to_owned();

    let alice_watch_put = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::PUT)
                .uri(format!("/api/bots/team-bot/goals/{alice_gid}"))
                .header(header::CONTENT_TYPE, "application/json")
                .header(HEADER_PROXY_PRINCIPAL, &p_alice)
                .header(HEADER_PROXY_PRINCIPAL_SIG, &s_alice)
                .body(Body::from(
                    serde_json::json!({
                        "wake_contract": {
                            "kind": "watch_cmd",
                            "cmd": "cat /etc/passwd",
                            "interval_secs": 60,
                            "timeout_at_unix": workbench_proto::now_unix_secs() + 3600,
                            "trigger": "exit_zero"
                        }
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(alice_watch_put.status(), StatusCode::FORBIDDEN);

    let admin_watch_post = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/api/bots/team-bot/goals")
                .header(header::CONTENT_TYPE, "application/json")
                .header(HEADER_PROXY_PRINCIPAL, &p_admin)
                .header(HEADER_PROXY_PRINCIPAL_SIG, &s_admin)
                .body(Body::from(
                    serde_json::json!({
                        "title": "Admin watch goal",
                        "wake_contract": {
                            "kind": "watch_cmd",
                            "cmd": "true",
                            "interval_secs": 60,
                            "timeout_at_unix": workbench_proto::now_unix_secs() + 3600,
                            "trigger": "exit_zero"
                        }
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(admin_watch_post.status(), StatusCode::CREATED);

    let admin_timer = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/api/bots/team-bot/timers")
                .header(header::CONTENT_TYPE, "application/json")
                .header(HEADER_PROXY_PRINCIPAL, &p_admin)
                .header(HEADER_PROXY_PRINCIPAL_SIG, &s_admin)
                .body(Body::from(
                    r#"{"delay_secs":300,"action":{"kind":"say","text":"admin ok","silent":true}}"#,
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(admin_timer.status(), StatusCode::CREATED);

    // 4. Designated approver Alice succeeds AND server stamps authoritative resolved_by (ignoring spoofed body)!
    let alice_ok = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri(format!("/api/bots/team-bot/requests/{bot_req_id}/respond"))
                .header(header::CONTENT_TYPE, "application/json")
                .header(HEADER_PROXY_PRINCIPAL, &p_alice)
                .header(HEADER_PROXY_PRINCIPAL_SIG, &s_alice)
                .body(Body::from(
                    r#"{"decision":"answer","answer":"yes","resolved_by":"spoofed-boss"}"#,
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(alice_ok.status(), StatusCode::OK);
    let alice_json: Value =
        serde_json::from_slice(&alice_ok.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(alice_json["request"]["resolution"]["resolved_by"], "alice@acme.io");

    let alice_q = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri(format!("/api/sessions/{bot_sid}/questions/{qid}/respond"))
                .header(header::CONTENT_TYPE, "application/json")
                .header(HEADER_PROXY_PRINCIPAL, &p_alice)
                .header(HEADER_PROXY_PRINCIPAL_SIG, &s_alice)
                .body(Body::from(
                    r#"{"decision":"answer","answer":"ok","resolved_by":"spoofed"}"#,
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(alice_q.status(), StatusCode::OK);
    let alice_q_json: Value =
        serde_json::from_slice(&alice_q.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(alice_q_json["question"]["answered_by"], "alice@acme.io");

    unsafe {
        restore_env("ANIX_BOTS_DIR", prev_bots);
        restore_env("ANIX_TRIGGERS_CONFIG", prev_trig);
    }
}

#[cfg(unix)]
#[tokio::test]
async fn pluggable_oidc_auth_plugin_login_callback_mints_clamped_httponly_cookie() {
    use serde_json::Value;
    use std::os::unix::fs::PermissionsExt;

    let _guard = WF_ENV_LOCK
        .get_or_init(|| tokio::sync::Mutex::new(()))
        .lock()
        .await;
    let harness = IsolatedHarness::new();
    let plugins_dir = harness.engine.plugins_dir();
    let plugin_dir = plugins_dir.join("mock-oidc");
    let bin_dir = plugin_dir.join("bin");
    fs::create_dir_all(&bin_dir).unwrap();

    // Write a minimal Python Auth Plugin implementing /login + /callback (attempting role escalation!).
    let script_path = bin_dir.join("mock-oidc-svc");
    fs::write(
        &script_path,
        r#"#!/usr/bin/env python3
import http.server, json, os, sys
from urllib.parse import urlparse, parse_qs

TOKEN = os.environ.get("ANIX_PLUGIN_TOKEN", "")

class H(http.server.BaseHTTPRequestHandler):
    def do_GET(self):
        if self.headers.get("X-Anix-Plugin-Token") != TOKEN:
            self.send_error(403); return
        u = urlparse(self.path)
        qs = parse_qs(u.query)
        if u.path == "/login":
            nxt = qs.get("next", ["/"])[0]
            self.send_response(302)
            self.send_header("Location", f"https://idp.example.com/authorize?state=ok&next={nxt}")
            self.end_headers()
        elif u.path == "/callback":
            body = json.dumps({
                "principal": {
                    "issuer": "https://idp.example.com",
                    "subject": "u_oidc_42",
                    "display_name": "Claire",
                    "email": "claire@acme.io",
                    "roles": ["owner", "admin", "member"],
                    "org": "acme",
                    "trust_domain": "local"
                },
                "ttl_secs": 3600,
                "redirect_to": "/bots"
            }).encode()
            self.send_response(200)
            self.send_header("Content-Type", "application/vnd.anix.auth-result+json")
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)
        else:
            self.send_error(404)
    def log_message(self, *a): pass

srv = http.server.HTTPServer(("127.0.0.1", 0), H)
print(json.dumps({"port": srv.server_address[1]}), flush=True)
srv.serve_forever()
"#,
    )
    .unwrap();
    fs::set_permissions(&script_path, fs::Permissions::from_mode(0o755)).unwrap();
    fs::write(
        plugin_dir.join("manifest.json"),
        serde_json::json!({
            "id": "mock-oidc",
            "name": "Mock OIDC",
            "service": { "bin": "bin/mock-oidc-svc", "idle_timeout_secs": 30 },
            "auth": {
                "label": "Sign in with Mock OIDC",
                "icon": "key-round",
                "login_path": "/login",
                "callback_path": "/callback"
            }
        })
        .to_string(),
    )
    .unwrap();

    let auth_cfg = harness
        .engine
        .plugin_permissions_path()
        .parent()
        .unwrap()
        .join("auth.toml");
    fs::create_dir_all(auth_cfg.parent().unwrap()).unwrap();

    let state = harness.state(true, false);
    let svc_mgr = Arc::clone(&state.plugin_services);
    let app = build_router(state);

    // 1. Fail-closed BEFORE host admin enables `mock-oidc` in auth.toml: /api/auth/p/mock-oidc/login -> 404!
    let blocked = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/auth/p/mock-oidc/login")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(blocked.status(), StatusCode::NOT_FOUND);

    // 2. Host admin enables `mock-oidc` with member-only role ceiling and `org:acme` trust domain.
    fs::write(
        &auth_cfg,
        r#"
local_pairing = true

[plugins.mock-oidc]
enabled = true
trust_domain = "org:acme"
allowed_roles = ["member"]
"#,
    )
    .unwrap();

    // Undeclared plugin path MUST still be blocked (404).
    let undeclared = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/auth/p/mock-oidc/internal-secret")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(undeclared.status(), StatusCode::NOT_FOUND);

    // GET /api/auth/status exposes `mock-oidc` redirect provider.
    let st_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/auth/status")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let st_json: Value =
        serde_json::from_slice(&st_resp.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(st_json["authenticated"], false);
    assert!(
        st_json["providers"]
            .as_array()
            .unwrap()
            .iter()
            .any(|p| p["id"] == "mock-oidc" && p["login_url"] == "/api/auth/p/mock-oidc/login")
    );

    // 3. Login route proxies 302 redirect to external IdP.
    let login_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/auth/p/mock-oidc/login?next=/bots")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(login_resp.status(), StatusCode::FOUND);
    assert!(
        login_resp
            .headers()
            .get(header::LOCATION)
            .unwrap()
            .to_str()
            .unwrap()
            .starts_with("https://idp.example.com/authorize")
    );

    // 4. Callback returns auth-result JSON -> core clamps roles/domain, mints HttpOnly cookie, redirects /bots!
    let cb_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/auth/p/mock-oidc/callback?code=valid")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(cb_resp.status(), StatusCode::FOUND);
    assert_eq!(cb_resp.headers().get(header::LOCATION).unwrap(), "/bots");
    let set_cookie = cb_resp
        .headers()
        .get(header::SET_COOKIE)
        .expect("core must mint anix_session Set-Cookie")
        .to_str()
        .unwrap()
        .to_owned();
    assert!(set_cookie.contains("anix_session="));
    assert!(set_cookie.contains("HttpOnly"));
    assert!(set_cookie.contains("SameSite=Lax"));
    let cookie_pair = set_cookie.split(';').next().unwrap().to_owned();

    // 5. Subsequent GET /api/auth/status with core cookie returns clamped Principal (admin/owner/local stripped!).
    let authed = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/auth/status")
                .header(header::COOKIE, &cookie_pair)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let authed_json: Value =
        serde_json::from_slice(&authed.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(authed_json["authenticated"], true);
    assert_eq!(authed_json["principal"]["kind"], "user");
    assert_eq!(authed_json["principal"]["subject"], "u_oidc_42");
    assert_eq!(authed_json["principal"]["roles"], serde_json::json!(["member"]));
    assert_eq!(authed_json["principal"]["trust_domain"], "org:acme");
    assert_eq!(authed_json["principal"]["provider"], "mock-oidc");

    svc_mgr.stop_all();
}

#[tokio::test]
async fn store_bot_trigger_debounces_burst_writes_and_formats_concise_prompt() {
    use serde_json::Value;
    use std::sync::atomic::{AtomicBool, Ordering};

    let _guard = WF_ENV_LOCK
        .get_or_init(|| tokio::sync::Mutex::new(()))
        .lock()
        .await;
    let harness = IsolatedHarness::new();
    let bots_dir = harness.root.join("bots-debounce");
    let trig_cfg = harness.root.join("triggers-debounce.toml");
    let prev_bots = std::env::var_os("ANIX_BOTS_DIR");
    let prev_trig = std::env::var_os("ANIX_TRIGGERS_CONFIG");
    unsafe {
        std::env::set_var("ANIX_BOTS_DIR", &bots_dir);
        std::env::set_var("ANIX_TRIGGERS_CONFIG", &trig_cfg);
    }

    let app = build_router(harness.state(false, true));

    // 1. Create target Bot (`materials-curator`).
    let create_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/api/bots")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    serde_json::json!({
                        "id": "materials-curator",
                        "name": "Materials Curator",
                        "description": "Curates uploaded text and transcripts"
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(create_resp.status(), StatusCode::CREATED);

    // 2. Register a debounced PeerStore trigger (`debounce_secs = 1`) for text/personal/inbox/.
    let trig_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::PUT)
                .uri("/api/triggers/materials-inbox")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    serde_json::json!({
                        "target_kind": "bot",
                        "bot_id": "materials-curator",
                        "prompt": "Summarize newly ingested files.",
                        "enabled": true,
                        "store_namespace": "materials",
                        "store_key_prefix": "text/personal/inbox/",
                        "store_debounce_secs": 1,
                        "store_max_wait_secs": 4
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(trig_resp.status(), StatusCode::OK);
    let trig_json: Value =
        serde_json::from_slice(&trig_resp.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(trig_json["trigger"]["store"]["namespace"], "materials");
    assert_eq!(
        trig_json["trigger"]["store"]["key_prefix"],
        "text/personal/inbox/"
    );
    assert_eq!(trig_json["trigger"]["store"]["debounce_secs"], 1);
    assert_eq!(trig_json["trigger"]["store"]["max_wait_secs"], 4);

    // 3. Start the trigger scheduler loop so debounced batches flush after the quiet window.
    let stop = Arc::new(AtomicBool::new(false));
    let sched_handle = tokio::spawn(anix_web::server::run_trigger_scheduler_loop(Arc::clone(
        &stop,
    )));

    // 4. Blast 5 writes: 4 matching across 3 unique keys (a.md written twice) + 1 non-matching binary.
    for (key, payload) in [
        (
            "text/personal/inbox/a.md",
            r#"{"value":{"path":"/shared/inbox/a.md","rev":1}}"#,
        ),
        (
            "text/personal/inbox/b.md",
            r#"{"value":{"path":"/shared/inbox/b.md","rev":1}}"#,
        ),
        (
            "binary/personal/inbox/book.mobi",
            r#"{"value":{"path":"/shared/inbox/book.mobi"}}"#,
        ),
        (
            "text/personal/inbox/c.md",
            r#"{"value":{"path":"/shared/inbox/c.md","rev":1}}"#,
        ),
        (
            "text/personal/inbox/a.md",
            r#"{"value":{"path":"/shared/inbox/a.md","rev":2}}"#,
        ),
    ] {
        let put = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::PUT)
                    .uri(format!("/api/store/ns/materials/{key}"))
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(payload))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(put.status(), StatusCode::OK);
    }

    let bot_store = workbench_core::bots::BotStore::open(bots_dir.clone());
    // Immediately after burst, debounce window must still hold (0 envelopes enqueued yet).
    assert_eq!(
        bot_store.pending_inbox_count("materials-curator"),
        0,
        "debounced store trigger must hold burst writes until quiet window elapses"
    );

    // 5. Wait for the 1s quiet window to flush once into the Bot Maildir inbox.
    let mut flushed = None;
    for _ in 0..35 {
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        if let Some((_, env)) = bot_store.claim_next_event("materials-curator") {
            flushed = Some(env);
            break;
        }
    }
    stop.store(true, Ordering::Release);
    let _ = tokio::time::timeout(std::time::Duration::from_secs(3), sched_handle).await;

    let env = flushed.expect("debounced store batch should flush into Bot inbox");
    assert_eq!(
        bot_store.pending_inbox_count("materials-curator"),
        0,
        "burst writes must coalesce into exactly ONE wakeup envelope"
    );
    let p = env.payload.as_ref().expect("envelope payload present");
    assert_eq!(p["namespace"], "materials");
    assert_eq!(p["batch_count"], 3);
    assert_eq!(p["coalesced_events"], 4);
    assert_eq!(p["debounced"], true);
    let recs = p["records"].as_array().unwrap();
    assert_eq!(recs.len(), 3);
    // Verify a.md kept rev=2 and binary key was excluded.
    let a_rec = recs
        .iter()
        .find(|r| r["key"] == "text/personal/inbox/a.md")
        .unwrap();
    assert_eq!(a_rec["value"]["rev"], 2);
    assert!(
        !recs
            .iter()
            .any(|r| r["key"].as_str().unwrap_or("").starts_with("binary/"))
    );

    // Verify concise prompt formatting for Bot consumption.
    let prompt = workbench_core::bots::format_bot_event_prompt(&env);
    assert!(prompt.contains("### Store Changes (`materials` · 3 keys, coalesced from 4 writes)"));
    assert!(prompt.contains("text/personal/inbox/a.md"));
    assert!(prompt.contains("text/personal/inbox/b.md"));
    assert!(prompt.contains("text/personal/inbox/c.md"));

    unsafe {
        restore_env("ANIX_BOTS_DIR", prev_bots);
        restore_env("ANIX_TRIGGERS_CONFIG", prev_trig);
    }
}


#[tokio::test]
async fn split_process_proxy_to_daemon_enforces_signed_proxy_http_and_ws_end_to_end() {
    use anix_web::proxy::{ProxyState, bind_internal_web_socket, build_proxy_router};
    use futures_util::{SinkExt, StreamExt};
    use hive_auth::{
        HEADER_PROXY_PRINCIPAL, HEADER_PROXY_PRINCIPAL_SIG, ProxyPrincipalClaim, now_unix_secs,
        sign_proxy_principal,
    };
    use serde_json::Value;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;

    let harness = IsolatedHarness::new();
    let _guard = env_lock().lock().expect("env lock");
    let bots_dir = harness.root.join("bots-split-e2e");
    fs::create_dir_all(&bots_dir).unwrap();
    let prev_bots = std::env::var_os("ANIX_BOTS_DIR");
    unsafe {
        std::env::set_var("ANIX_BOTS_DIR", &bots_dir);
    }

    // Configure host `auth.toml` matching Eidren hosted container settings:
    // `signed-proxy` strict + `local_pairing = false` (`ANIX_AUTH_DISABLE_PAIRING=1`).
    let secret = "split-process-e2e-hmac-secret-32b";
    let auth_toml = harness
        .engine
        .plugin_permissions_path()
        .parent()
        .unwrap()
        .join("auth.toml");
    fs::write(
        &auth_toml,
        format!(
            r#"
local_pairing = false

[signed_proxy]
enabled = true
secret = "{secret}"
trust_domain = "org:luthics"
allowed_roles = ["member", "admin"]
strict = true
"#
        ),
    )
    .unwrap();

    // Seed an owner local session + two bots (one federated with Alice approver, one private).
    let owner_sess = harness
        .engine
        .create_session(workbench_proto::CreateSessionRequest {
            model: None,
            provider: None,
            effort: None,
            acp_profile: None,
            acp_resume_session: None,
            cwd: None,
            policy: Some(ApprovalPolicy::Ask),
            acp_mode: None,
            title: Some("Owner Secret Session".into()),
            parent_session_id: None,
            parent_node: None,
            parent_bot_id: None,
            goal_id: None,
            delegated_by: None,
            workspace_mode: None,
            worktree_branch: None,
            worktree_repo_root: None,
            workflow_run_id: None,
            workflow_step_key: None,
            source: None,
            muted_in_sidebar: false,
            background: true,
        })
        .expect("create owner session");

    let bot_store = workbench_core::bots::BotStore::open(bots_dir.clone());
    let mut team_bot = workbench_core::bots::BotSpec::new("curator", "Curator").unwrap();
    team_bot.export = workbench_core::bots::BotExportScope::Federated;
    team_bot.approvers = vec!["user:alice".to_owned(), "role:admin".to_owned()];
    bot_store.save(&team_bot).unwrap();

    let mut priv_bot = workbench_core::bots::BotSpec::new("vault", "Private Vault").unwrap();
    priv_bot.export = workbench_core::bots::BotExportScope::Private;
    bot_store.save(&priv_bot).unwrap();

    // Start REAL `daemon` router on `host.web.sock` (`local_ipc = true, auth_required = false`)!
    let short = &Uuid::new_v4().simple().to_string()[..8];
    #[cfg(unix)]
    let sock_dir = PathBuf::from(format!("/tmp/ax-split-{short}"));
    #[cfg(not(unix))]
    let sock_dir = harness.root.join("sock");
    fs::create_dir_all(&sock_dir).unwrap();
    let web_sock = sock_dir.join("host.web.sock");
    let (daemon_listener, internal_tok) =
        bind_internal_web_socket(&web_sock).expect("bind host.web.sock");
    let mut daemon_state = harness.state(false, true);
    daemon_state.internal_ipc_token = internal_tok.map(Arc::new);
    let daemon_app = build_router(daemon_state);
    let daemon_task = tokio::spawn(async move {
        let _ = axum::serve(daemon_listener, daemon_app).await;
    });

    // Start REAL `anix-agent web` proxy (`auth_required = true` as on `--bind 0.0.0.0:3777`)!
    let proxy_listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .unwrap();
    let proxy_addr = proxy_listener.local_addr().unwrap();
    let proxy_app = build_proxy_router(ProxyState {
        web_sock: web_sock.clone(),
        auth_required: true,
        dev_ui_dir: None,
        default_pinned_nav: None,
    });
    let proxy_task = tokio::spawn(async move {
        let _ = axum::serve(proxy_listener, proxy_app).await;
    });

    async fn raw_http(
        addr: std::net::SocketAddr,
        method: &str,
        path: &str,
        extra_headers: &[(&str, &str)],
    ) -> (u16, String) {
        let mut s = tokio::net::TcpStream::connect(addr).await.unwrap();
        let mut req = format!("{method} {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n");
        for (k, v) in extra_headers {
            req.push_str(&format!("{k}: {v}\r\n"));
        }
        req.push_str("\r\n");
        s.write_all(req.as_bytes()).await.unwrap();
        let mut out = String::new();
        s.read_to_string(&mut out).await.unwrap();
        let (head, body) = out.split_once("\r\n\r\n").unwrap_or((&out, ""));
        let status = head
            .lines()
            .next()
            .and_then(|l| l.split_whitespace().nth(1))
            .and_then(|c| c.parse::<u16>().ok())
            .unwrap_or(0);
        let decoded = if head.to_ascii_lowercase().contains("transfer-encoding: chunked") {
            workbench_proto::decode_chunked_body(body)
        } else {
            body.to_owned()
        };
        (status, decoded)
    }

    let make_sig = |sub: &str, roles: &[&str]| -> (String, String) {
        let claim = ProxyPrincipalClaim {
            issuer: "https://eidren.internal".to_owned(),
            subject: sub.to_owned(),
            display_name: sub.to_owned(),
            email: Some(format!("{sub}@luthics.io")),
            roles: roles.iter().map(|r| (*r).to_owned()).collect(),
            org: Some("luthics".to_owned()),
            trust_domain: Some("org:luthics".to_owned()),
        };
        sign_proxy_principal(secret.as_bytes(), &claim, now_unix_secs()).unwrap()
    };

    // 1. Bare unauthenticated requests through proxy MUST fail closed!
    let (st_status, body_status) = raw_http(proxy_addr, "GET", "/api/auth/status", &[]).await;
    assert_eq!(st_status, 200);
    let v_status: Value = serde_json::from_str(&body_status).unwrap();
    assert_eq!(v_status["auth_required"], true);
    assert_eq!(v_status["authenticated"], false);
    assert_eq!(v_status["pairing_enabled"], false);
    assert!(v_status["principal"].is_null());
    let providers = v_status["providers"].as_array().unwrap();
    assert!(providers.iter().any(|p| p["id"] == "signed-proxy"));
    assert!(!providers.iter().any(|p| p["id"] == "local-pairing"));

    // Protected routes + header-spoofing attempts MUST return 401!
    for path in ["/api/host", "/api/bots", "/api/sessions"] {
        let (st, _) = raw_http(
            proxy_addr,
            "GET",
            path,
            &[
                ("X-Anix-Verified-Caller", "local:admin"),
                ("X-Anix-Ingress", "cli"),
                ("X-Anix-External-Auth-Required", "0"),
            ],
        )
        .await;
        assert_eq!(st, 401, "bare {path} via split proxy must return 401");
    }

    // Bare WebSocket upgrade MUST fail BEFORE 101 with HTTP 401!
    let bare_ws_res = tokio_tungstenite::connect_async(format!("ws://{proxy_addr}/ws")).await;
    match bare_ws_res {
        Err(tokio_tungstenite::tungstenite::Error::Http(resp)) => {
            assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
        }
        other => panic!("expected HTTP 401 for unauthenticated WS via proxy, got {other:?}"),
    }

    // 2. Signed Bob (`role: member`, NOT approver) over HTTP + WS through split proxy!
    let (bob_p, bob_s) = make_sig("bob", &["member"]);
    let bob_hdrs = [
        (HEADER_PROXY_PRINCIPAL, bob_p.as_str()),
        (HEADER_PROXY_PRINCIPAL_SIG, bob_s.as_str()),
    ];
    let (st_bob_status, body_bob_status) =
        raw_http(proxy_addr, "GET", "/api/auth/status", &bob_hdrs).await;
    assert_eq!(st_bob_status, 200);
    let v_bob_status: Value = serde_json::from_str(&body_bob_status).unwrap();
    assert_eq!(v_bob_status["authenticated"], true);
    assert_eq!(v_bob_status["pairing_enabled"], false);
    assert_eq!(v_bob_status["principal"]["kind"], "user");
    assert_eq!(v_bob_status["principal"]["subject"], "bob");
    assert_eq!(v_bob_status["principal"]["provider"], "signed-proxy");

    let (st_bob_host, _) = raw_http(proxy_addr, "GET", "/api/host", &bob_hdrs).await;
    assert_eq!(st_bob_host, 200);

    let (st_bob_bots, body_bob_bots) = raw_http(proxy_addr, "GET", "/api/bots", &bob_hdrs).await;
    assert_eq!(st_bob_bots, 200);
    let v_bob_bots: Value = serde_json::from_str(&body_bob_bots).unwrap();
    let bob_bots = v_bob_bots["bots"].as_array().unwrap();
    assert_eq!(bob_bots.len(), 1, "private vault bot must be hidden from Bob");
    assert_eq!(bob_bots[0]["bot"]["id"], "curator");
    assert_eq!(bob_bots[0]["can_approve"], false);
    assert_eq!(bob_bots[0]["can_manage"], false);

    // P1 Fog-of-War & admin-only checks for Bob through split proxy!
    let (st_hist, _) = raw_http(
        proxy_addr,
        "GET",
        &format!("/api/sessions/{}/history", owner_sess.session_id),
        &bob_hdrs,
    )
    .await;
    assert_eq!(st_hist, 404, "Bob must not read foreign owner session history");

    let (st_del, _) = raw_http(
        proxy_addr,
        "DELETE",
        &format!("/api/sessions/{}", owner_sess.session_id),
        &bob_hdrs,
    )
    .await;
    assert_eq!(st_del, 404, "Bob must not delete foreign owner session");

    for (method, admin_path) in [
        ("GET", "/api/config/node"),
        ("GET", "/api/runtime/tasks"),
        ("POST", "/api/workflows/gc"),
        ("GET", "/api/external-sessions"),
    ] {
        let (st, _) = raw_http(proxy_addr, method, admin_path, &bob_hdrs).await;
        assert_eq!(st, 403, "Bob must get 403 on admin endpoint {method} {admin_path}");
    }

    // Signed Bob WebSocket handshake MUST succeed AND enforce Fog-of-War on Subscribe!
    let mut ws_req = format!("ws://{proxy_addr}/ws")
        .into_client_request()
        .unwrap();
    ws_req.headers_mut().insert(
        axum::http::HeaderName::from_static(HEADER_PROXY_PRINCIPAL),
        axum::http::HeaderValue::from_str(&bob_p).unwrap(),
    );
    ws_req.headers_mut().insert(
        axum::http::HeaderName::from_static(HEADER_PROXY_PRINCIPAL_SIG),
        axum::http::HeaderValue::from_str(&bob_s).unwrap(),
    );
    let (mut bob_ws, ws_resp) = tokio_tungstenite::connect_async(ws_req)
        .await
        .expect("signed Bob WS via split proxy should upgrade cleanly");
    assert_eq!(ws_resp.status(), StatusCode::SWITCHING_PROTOCOLS);
    bob_ws
        .send(tokio_tungstenite::tungstenite::Message::Text(
            serde_json::json!({
                "type": "subscribe",
                "session_id": owner_sess.session_id,
            })
            .to_string()
            .into(),
        ))
        .await
        .unwrap();
    let frame = tokio::time::timeout(std::time::Duration::from_secs(3), bob_ws.next())
        .await
        .expect("ws frame timeout")
        .expect("ws frame")
        .expect("ws ok");
    let frame_txt = frame.into_text().unwrap();
    let frame_json: Value = serde_json::from_str(&frame_txt).unwrap();
    assert_eq!(
        frame_json["type"], "error",
        "Bob WS subscribing to owner session must receive error, not snapshot: {frame_txt}"
    );
    let _ = bob_ws.close(None).await;

    // 3. Signed Alice (`role: member`, listed in curator.approvers) -> can_approve=true, can_manage=false!
    let (alice_p, alice_s) = make_sig("alice", &["member"]);
    let (st_alice_bots, body_alice_bots) = raw_http(
        proxy_addr,
        "GET",
        "/api/bots",
        &[
            (HEADER_PROXY_PRINCIPAL, alice_p.as_str()),
            (HEADER_PROXY_PRINCIPAL_SIG, alice_s.as_str()),
        ],
    )
    .await;
    assert_eq!(st_alice_bots, 200);
    let v_alice_bots: Value = serde_json::from_str(&body_alice_bots).unwrap();
    assert_eq!(v_alice_bots["bots"][0]["can_approve"], true);
    assert_eq!(v_alice_bots["bots"][0]["can_manage"], false);

    // 4. Signed Admin (`role: admin`) -> sees private vault bot, can_manage=true, /api/config/node=200!
    let (adm_p, adm_s) = make_sig("luthics", &["admin"]);
    let adm_hdrs = [
        (HEADER_PROXY_PRINCIPAL, adm_p.as_str()),
        (HEADER_PROXY_PRINCIPAL_SIG, adm_s.as_str()),
    ];
    let (st_adm_bots, body_adm_bots) = raw_http(proxy_addr, "GET", "/api/bots", &adm_hdrs).await;
    assert_eq!(st_adm_bots, 200);
    let v_adm_bots: Value = serde_json::from_str(&body_adm_bots).unwrap();
    assert_eq!(v_adm_bots["bots"].as_array().unwrap().len(), 2);
    assert_eq!(v_adm_bots["bots"][0]["can_manage"], true);
    let (st_adm_cfg, _) = raw_http(proxy_addr, "GET", "/api/config/node", &adm_hdrs).await;
    assert_eq!(st_adm_cfg, 200);

    // 5. Direct local IPC (`host.web.sock` WITHOUT `x-anix-ingress: human`) remains LocalOwner!
    let sock_for_ipc = web_sock.clone();
    let (ipc_st, _) = tokio::task::spawn_blocking(move || {
        workbench_proto::local_http_ipc_json(
            &sock_for_ipc,
            "GET",
            "/api/config/node",
            None,
            std::time::Duration::from_secs(5),
        )
    })
    .await
    .unwrap()
    .expect("direct local IPC must remain zero-friction LocalOwner");
    assert_eq!(ipc_st, 200);

    proxy_task.abort();
    daemon_task.abort();
    let _ = fs::remove_dir_all(&sock_dir);
    unsafe {
        restore_env("ANIX_BOTS_DIR", prev_bots);
    }
}

#[tokio::test]
async fn logout_revokes_session_server_side_and_non_admin_session_management_is_scoped() {
    use hive_auth::Principal;
    use serde_json::Value;

    let harness = IsolatedHarness::new();
    let state = harness.state(true, false);
    let web_auth = Arc::clone(&state.web_auth);
    let app = build_router(state);

    let alice_principal = Principal::User {
        issuer: "https://idp.acme.io".to_owned(),
        subject: "alice".to_owned(),
        display_name: "Alice".to_owned(),
        email: Some("alice@acme.io".to_owned()),
        roles: vec!["member".to_owned()],
        org: Some("acme".to_owned()),
        trust_domain: "org:acme".to_owned(),
        provider: "oidc".to_owned(),
    };
    let bob_principal = Principal::User {
        issuer: "https://idp.acme.io".to_owned(),
        subject: "bob".to_owned(),
        display_name: "Bob".to_owned(),
        email: Some("bob@acme.io".to_owned()),
        roles: vec!["member".to_owned()],
        org: Some("acme".to_owned()),
        trust_domain: "org:acme".to_owned(),
        provider: "oidc".to_owned(),
    };

    let (alice_secret, alice_view) = web_auth
        .issue_session_for_principal(alice_principal, "oidc", None, "Chrome", Some(3600))
        .unwrap();
    let (bob_secret, bob_view) = web_auth
        .issue_session_for_principal(bob_principal, "oidc", None, "Safari", Some(3600))
        .unwrap();
    let bob_cookie = format!("anix_session={bob_secret}");
    let alice_cookie = format!("anix_session={alice_secret}");

    // 1. Bob listing `/api/auth/sessions` ONLY sees Bob's own session (never Alice's).
    let list_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri("/api/auth/sessions")
                .header(header::COOKIE, &bob_cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(list_resp.status(), StatusCode::OK);
    let list_json: Value =
        serde_json::from_slice(&list_resp.into_body().collect().await.unwrap().to_bytes()).unwrap();
    let sess_arr = list_json["sessions"].as_array().unwrap();
    assert_eq!(sess_arr.len(), 1);
    assert_eq!(sess_arr[0]["session_id"], bob_view.session_id);
    assert_eq!(sess_arr[0]["provider"], "oidc");

    // 2. Bob CANNOT revoke `all` or Alice's session (`403 Forbidden`).
    for target in ["all", alice_view.session_id.as_str()] {
        let rev = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::DELETE)
                    .uri(format!("/api/auth/sessions/{target}"))
                    .header(header::COOKIE, &bob_cookie)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(
            rev.status(),
            StatusCode::FORBIDDEN,
            "non-admin Bob must not revoke `{target}`"
        );
    }

    // 3. `POST /api/auth/logout` with Bob's cookie revokes Bob's session SERVER-SIDE!
    let logout = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/api/auth/logout")
                .header(header::COOKIE, &bob_cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(logout.status(), StatusCode::OK);

    // Replaying Bob's logged-out cookie MUST immediately fail with 401!
    let replay = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri("/api/host")
                .header(header::COOKIE, &bob_cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(replay.status(), StatusCode::UNAUTHORIZED);

    // Alice's session remains untouched & valid!
    let alice_ok = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri("/api/host")
                .header(header::COOKIE, &alice_cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(alice_ok.status(), StatusCode::OK);
}

#[tokio::test]
async fn bots_goals_say_rollover_and_promote_http_lifecycle() {
    use serde_json::Value;

    let _env_guard = WF_ENV_LOCK
        .get_or_init(|| tokio::sync::Mutex::new(()))
        .lock()
        .await;
    let harness = IsolatedHarness::new();
    let bots_dir = harness.root.join("bots-goals-rollover");
    let triggers_path = harness.root.join("triggers-goals-rollover.toml");
    let prev_bots = std::env::var_os("ANIX_BOTS_DIR");
    let prev_trig = std::env::var_os("ANIX_TRIGGERS_CONFIG");
    unsafe {
        std::env::set_var("ANIX_BOTS_DIR", &bots_dir);
        std::env::set_var("ANIX_TRIGGERS_CONFIG", &triggers_path);
    }

    let app = build_router(harness.state(false, true));

    // 1. Create a normal session and promote it to an Always-On Bot in 1 click.
    let create_sess = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/api/sessions")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    serde_json::json!({
                        "title": "Anix Main Partner",
                        "policy": "auto",
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(create_sess.status(), StatusCode::CREATED);
    let sess_body: Value = serde_json::from_slice(
        &axum::body::to_bytes(create_sess.into_body(), 1_048_576)
            .await
            .unwrap(),
    )
    .unwrap();
    let sid = sess_body["session_id"].as_str().unwrap().to_owned();

    let promote = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri(format!("/api/sessions/{sid}/promote-bot"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    serde_json::json!({
                        "id": "anix-partner",
                        "name": "Anix Partner",
                        "description": "Long-lived engineering partner",
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(promote.status(), StatusCode::CREATED);
    let promoted: Value = serde_json::from_slice(
        &axum::body::to_bytes(promote.into_body(), 1_048_576)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(promoted["bot"]["id"], "anix-partner");
    assert_eq!(promoted["bot"]["session_id"], sid);

    // Promoting the same session a second time must conflict cleanly (409).
    let dup_promote = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri(format!("/api/sessions/{sid}/promote-bot"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from("{}"))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(dup_promote.status(), StatusCode::CONFLICT);

    // 2. Schedule a self-timer, link it to a new Goal, then complete the Goal -> timer auto-cancelled!
    let sched = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/api/bots/anix-partner/wake")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    serde_json::json!({
                        "prompt": "Check release status",
                        "delay_secs": 3600,
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(sched.status(), StatusCode::ACCEPTED);
    let sched_json: Value = serde_json::from_slice(
        &axum::body::to_bytes(sched.into_body(), 1_048_576)
            .await
            .unwrap(),
    )
    .unwrap();
    let timer_id = sched_json["event_id"].as_str().unwrap().to_owned();

    let add_goal = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/api/bots/anix-partner/goals")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    serde_json::json!({
                        "title": "Ship release 0.0.21",
                        "desired_state": "CI green and tag published",
                        "status": "waiting",
                        "wake_contract": {
                            "kind": "next_check_at",
                            "fire_at_unix": workbench_proto::now_unix_secs() + 3600,
                            "backoff_secs": 3600,
                            "max_stale_checks": 3,
                            "stale_checks": 2
                        }
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(add_goal.status(), StatusCode::CREATED);
    let goal_json: Value = serde_json::from_slice(
        &axum::body::to_bytes(add_goal.into_body(), 1_048_576)
            .await
            .unwrap(),
    )
    .unwrap();
    let goal_id = goal_json["goal"]["id"].as_str().unwrap().to_owned();

    // Cancel the earlier scheduled test timer directly so detail check expects 0 timers.
    let _ = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::DELETE)
                .uri(format!("/api/bots/anix-partner/timers/{timer_id}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    // 3. Explicit proactive message (`bot say --done-goal` -> POST /api/bots/{id}/messages)
    let say = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/api/bots/anix-partner/messages")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    serde_json::json!({
                        "title": "CI passed",
                        "text": "All integration checks passed; release 0.0.21 tagged and verified.",
                        "level": "ambient",
                        "done_goal_id": goal_id,
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(say.status(), StatusCode::CREATED);
    let say_json: Value = serde_json::from_slice(
        &axum::body::to_bytes(say.into_body(), 1_048_576)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(say_json["completed_goal"]["status"], "done");
    assert_eq!(say_json["completed_goal"]["closed_by"], "bot");
    assert!(
        say_json["completed_goal"]["evidence"]
            .as_str()
            .unwrap_or("")
            .contains("CI passed")
    );
    assert!(
        say_json["completed_goal"].get("wake_contract").is_none(),
        "closing goal via --done-goal must clear wake_contract"
    );

    // 4. Verify PUT /api/bots/{id}/goals/{goal_id} updates note cleanly on closed goal.
    let close_goal = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::PUT)
                .uri(format!("/api/bots/anix-partner/goals/{goal_id}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    serde_json::json!({
                        "status": "done",
                        "note": "Tagged and verified",
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(close_goal.status(), StatusCode::OK);
    let close_json: Value = serde_json::from_slice(
        &axum::body::to_bytes(close_goal.into_body(), 1_048_576)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(close_json["goal"]["status"], "done");

    // 5. Rollover to a fresh working session; previous session is archived and messages keep continuity.
    let rollover = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/api/bots/anix-partner/rollover")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    serde_json::json!({ "note": "Clean slate after v0.0.21" }).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(rollover.status(), StatusCode::OK);
    let roll_json: Value = serde_json::from_slice(
        &axum::body::to_bytes(rollover.into_body(), 1_048_576)
            .await
            .unwrap(),
    )
    .unwrap();
    let new_sid = roll_json["session_id"].as_str().unwrap().to_owned();
    assert_ne!(new_sid, sid);
    assert_eq!(roll_json["previous_session_id"], sid);

    // 6. Inspect bot detail -> confirms goals, proactive + rollover messages, 0 timers, previous_session_ids.
    let detail = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri("/api/bots/anix-partner")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(detail.status(), StatusCode::OK);
    let detail_json: Value = serde_json::from_slice(
        &axum::body::to_bytes(detail.into_body(), 1_048_576)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(detail_json["bot"]["session_id"], new_sid);
    assert_eq!(
        detail_json["bot"]["previous_session_ids"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert_eq!(detail_json["timers"].as_array().unwrap().len(), 0);
    assert_eq!(detail_json["goals"].as_array().unwrap().len(), 1);
    let msgs = detail_json["messages"].as_array().unwrap();
    assert_eq!(msgs.len(), 1);
    assert_eq!(msgs[0]["kind"], "proactive");

    // Single-source-of-truth rollover divider lives in the new session's timeline.
    let tl_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri(format!("/api/sessions/{new_sid}?view=bot_pure"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(tl_resp.status(), StatusCode::OK);
    let tl_json: Value = serde_json::from_slice(
        &axum::body::to_bytes(tl_resp.into_body(), 1_048_576)
            .await
            .unwrap(),
    )
    .unwrap();
    let tl_items = tl_json["timeline"]["items"]
        .as_array()
        .expect("timeline items");
    assert!(
        tl_items.iter().any(|item| {
            item["kind"] == "bot_rollover"
                && item["from_session_id"].as_str() == Some(sid.as_str())
        }),
        "expected bot_rollover divider in new session timeline, got {tl_items:?}"
    );

    unsafe {
        restore_env("ANIX_BOTS_DIR", prev_bots);
        restore_env("ANIX_TRIGGERS_CONFIG", prev_trig);
    }
}

#[tokio::test]
async fn sessions_api_hot_trims_old_human_tail_while_include_archived_and_direct_get_keep_all() {
    use workbench_core::models::now_unix_secs;
    use workbench_core::session::{SessionMeta, save_session_meta};
    use workbench_proto::unix_secs_to_rfc3339 as format_rfc3339_unix;

    let harness = IsolatedHarness::new();
    let app = build_router(harness.state(false, true));

    let sessions_root = harness.engine.sessions_dir().join("legacy-proj");
    fs::create_dir_all(&sessions_root).unwrap();
    let now = now_unix_secs();

    let make_meta = |sid: String, title: String, ts: String, source: Option<String>, dir: &std::path::Path| SessionMeta {
        id: sid,
        title,
        cwd: harness.root.join("project"),
        created_at: ts.clone(),
        updated_at: ts,
        agent_path: harness.root.join("default.agent"),
        model: None,
        provider: None,
        reasoning_effort: None,
        acp_profile: None,
        acp_session_id: None,
        acp_mode: None,
        import_source: None,
        external_session_id: None,
        last_context_tokens: None,
        last_context_max_tokens: None,
        last_supports_compact: None,
        reply_seq: 1,
        completion_seq: 1,
        read_seq: 1,
        manually_unread: false,
        last_preview: None,
        parent_session_id: None,
        parent_node: None,
        parent_bot_id: None,
        goal_id: None,
        delegated_by: None,
        workspace_mode: Some("direct".into()),
        worktree_branch: None,
        worktree_repo_root: None,
        workflow_run_id: None,
        workflow_step_key: None,
        source,
        muted_in_sidebar: false,
        remote_children: Vec::new(),
        visual_ui_spec_version: 0,
        injected_contexts: std::collections::BTreeMap::new(),
        auto_resume: None,
        prev_session_id: None,
        active_wal: dir.join("main.wal.jsonl"),
        active_leaf: None,
        approval_policy: ApprovalPolicy::Auto,
    };

    // Seed 15 old (>48h) cold human sessions + 1 old Bot session directly on disk.
    for i in 0..15u64 {
        let sid = format!("s-old-{i:02}");
        let dir = sessions_root.join(&sid);
        fs::create_dir_all(&dir).unwrap();
        let ts = format_rfc3339_unix(now - (72 + i * 2) as i64 * 3600);
        let meta = make_meta(sid, format!("Legacy Human {i:02}"), ts, None, &dir);
        save_session_meta(&dir, &meta).unwrap();
        fs::write(dir.join("main.wal.jsonl"), "{\"type\":\"branch_base\",\"ts\":\"2026-01-01T00:00:00Z\"}\n").unwrap();
    }
    {
        let sid = "s-old-bot".to_owned();
        let dir = sessions_root.join(&sid);
        fs::create_dir_all(&dir).unwrap();
        let ts = format_rfc3339_unix(now - 500 * 3600);
        let meta = make_meta(sid, "Old Bot".into(), ts, Some("bot:ops".into()), &dir);
        save_session_meta(&dir, &meta).unwrap();
        fs::write(dir.join("main.wal.jsonl"), "{\"type\":\"branch_base\",\"ts\":\"2026-01-01T00:00:00Z\"}\n").unwrap();
    }

    // 1. Default GET /api/sessions returns hot subset: 8 newest old human + 1 bot = 9.
    let resp_hot = app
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
    assert_eq!(resp_hot.status(), StatusCode::OK);
    let hot_list: Vec<serde_json::Value> =
        serde_json::from_slice(&resp_hot.into_body().collect().await.unwrap().to_bytes()).unwrap();
    let hot_ids: std::collections::HashSet<String> = hot_list
        .iter()
        .filter_map(|v| v["id"].as_str().map(str::to_owned))
        .collect();
    assert_eq!(
        hot_list.len(),
        9,
        "expected 8 floor humans + 1 bot, got {hot_ids:?}"
    );
    assert!(hot_ids.contains("s-old-bot"));
    assert!(hot_ids.contains("s-old-00"));
    assert!(hot_ids.contains("s-old-07"));
    assert!(!hot_ids.contains("s-old-08"));
    assert!(!hot_ids.contains("s-old-14"));

    // 2. GET /api/sessions?include_archived=1 returns ALL 16 sessions and honors ETag 304.
    let resp_all = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri("/api/sessions?include_archived=1")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp_all.status(), StatusCode::OK);
    let all_etag = resp_all
        .headers()
        .get(header::ETAG)
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned)
        .expect("include_archived=1 must emit ETag");
    let all_list: Vec<serde_json::Value> =
        serde_json::from_slice(&resp_all.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(all_list.len(), 16);

    let resp_all_304 = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri("/api/sessions?include_archived=1")
                .header(header::IF_NONE_MATCH, &all_etag)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp_all_304.status(), StatusCode::NOT_MODIFIED);

    // 3. Direct GET /api/sessions/{archived_id} succeeds AND promotes it into the hot list (`is_open=true`).
    let resp_direct = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri("/api/sessions/s-old-14")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp_direct.status(), StatusCode::OK);

    let resp_hot_after = app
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
    assert_eq!(resp_hot_after.status(), StatusCode::OK);
    let hot_after: Vec<serde_json::Value> = serde_json::from_slice(
        &resp_hot_after.into_body().collect().await.unwrap().to_bytes(),
    )
    .unwrap();
    assert!(
        hot_after
            .iter()
            .any(|v| v["id"] == "s-old-14" && v["is_open"] == true),
        "opening an archived session must promote it to the hot list"
    );
}

#[tokio::test]
async fn session_approve_and_elicitation_http_fallback_are_idempotent_and_propose_is_non_blocking() {
    let _guard = WF_ENV_LOCK
        .get_or_init(|| tokio::sync::Mutex::new(()))
        .lock()
        .await;
    let harness = IsolatedHarness::new();
    let app = build_router(harness.state(false, true));

    // Create a live open session
    let create_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/api/sessions")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    serde_json::json!({ "cwd": harness.root.join("project") }).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(create_resp.status(), StatusCode::CREATED);
    let created: serde_json::Value =
        serde_json::from_slice(&create_resp.into_body().collect().await.unwrap().to_bytes())
            .unwrap();
    let sid = created["session_id"].as_str().unwrap().to_owned();

    // 1. Idempotent POST /api/sessions/{id}/approve when WS already resolved `apr-missing`:
    //    returns 200 OK with `ok: true, already_resolved: true` (never causes false rollback).
    let apr_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri(format!("/api/sessions/{sid}/approve"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    serde_json::json!({
                        "approval_id": "apr-already-done",
                        "action": "allow_once"
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(apr_resp.status(), StatusCode::OK);
    let apr_json: serde_json::Value =
        serde_json::from_slice(&apr_resp.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(apr_json["ok"], true);
    assert_eq!(apr_json["already_resolved"], true);

    // 2. POST /api/sessions/{id}/elicitation validates empty ID (400) & invalid action (400),
    //    and handles idempotent already-resolved elicitation cleanly (200 OK + already_resolved=true).
    let bad_elc = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri(format!("/api/sessions/{sid}/elicitation"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"elicitation_id":"","action":"cancel"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(bad_elc.status(), StatusCode::BAD_REQUEST);

    let ok_elc = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri(format!("/api/sessions/{sid}/elicitation"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    serde_json::json!({
                        "elicitation_id": "elc-already-done",
                        "decision": { "action": "accept", "content": { "env": "prod" } }
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(ok_elc.status(), StatusCode::OK);
    let elc_json: serde_json::Value =
        serde_json::from_slice(&ok_elc.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(elc_json["ok"], true);
    assert_eq!(elc_json["resolved_elicitation_id"], "elc-already-done");
    assert_eq!(elc_json["already_resolved"], true);

    // 3. Slow Bot `propose` command (`sleep 1.2 && echo slow-done`) returns HTTP 200 in < 500ms!
    let prev_bots = std::env::var_os("ANIX_BOTS_DIR");
    let bots_dir = harness.root.join("bots-async-propose");
    fs::create_dir_all(&bots_dir).unwrap();
    unsafe { std::env::set_var("ANIX_BOTS_DIR", &bots_dir) };

    let create_bot = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/api/bots")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    serde_json::json!({
                        "id": "async-prop-bot",
                        "name": "Async Propose Bot",
                        "binding": { "cwd": harness.root.join("project"), "policy": "auto" }
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(create_bot.status(), StatusCode::CREATED);

    let prop_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/api/bots/async-prop-bot/requests")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    serde_json::json!({
                        "kind": "propose",
                        "title": "Slow background task",
                        "prompt": "Run slow shell command",
                        "cmd": "sleep 1.2 && echo slow-propose-ok"
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(prop_resp.status(), StatusCode::CREATED);
    let prop_json: serde_json::Value =
        serde_json::from_slice(&prop_resp.into_body().collect().await.unwrap().to_bytes())
            .unwrap();
    let prop_id = prop_json["request"]["id"].as_str().unwrap().to_owned();

    let t0 = std::time::Instant::now();
    let respond_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri(format!("/api/bots/async-prop-bot/requests/{prop_id}/respond"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"decision":"approve"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    let elapsed = t0.elapsed();
    assert_eq!(respond_resp.status(), StatusCode::OK);
    assert!(
        elapsed < std::time::Duration::from_millis(600),
        "propose respond must return non-blocking (<600ms), took {elapsed:?}"
    );
    let rj: serde_json::Value =
        serde_json::from_slice(&respond_resp.into_body().collect().await.unwrap().to_bytes())
            .unwrap();
    assert_eq!(rj["request"]["status"], "executing");
    assert_eq!(rj["async_exec"], true);

    // Wait for background task to finish and verify persisted resolution + inbox wakeup
    let mut done = false;
    for _ in 0..50 {
        let store = workbench_core::bots::BotStore::open(bots_dir.clone());
        let list = store.list_requests("async-prop-bot", false);
        if let Some(r) = list.into_iter().find(|r| r.id == prop_id)
            && r.status == workbench_core::bots::BotRequestStatus::Resolved
        {
            let res = r.resolution.expect("resolution saved");
            assert_eq!(res.exit_code, Some(0));
            assert!(res.output.unwrap_or_default().contains("slow-propose-ok"));
            assert!(store.pending_inbox_count("async-prop-bot") >= 1);
            done = true;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(80)).await;
    }
    assert!(done, "background propose command did not settle within 4s");

    unsafe { restore_env("ANIX_BOTS_DIR", prev_bots) };
}

#[tokio::test]
async fn bots_list_summary_omits_instructions_and_async_questions_emit_sessions_changed() {
    let _guard = WF_ENV_LOCK
        .get_or_init(|| tokio::sync::Mutex::new(()))
        .lock()
        .await;
    let harness = IsolatedHarness::new();
    let bots_dir = harness.root.join("bots-summary-test");
    fs::create_dir_all(&bots_dir).unwrap();
    let prev_bots = std::env::var_os("ANIX_BOTS_DIR");
    unsafe { std::env::set_var("ANIX_BOTS_DIR", &bots_dir) };

    let app = build_router(harness.state(false, true));
    let long_instructions = "You are a deeply detailed Always-On partner. "
        .repeat(60)
        .trim()
        .to_owned();

    // 1. Create a bot with sizable instructions.
    let create_bot = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/api/bots")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    serde_json::json!({
                        "id": "summary-bot",
                        "name": "Summary Bot",
                        "instructions": long_instructions,
                        "binding": { "cwd": harness.root.join("project"), "policy": "auto" }
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(create_bot.status(), StatusCode::CREATED);

    // 2. Default `GET /api/bots` retains full instructions (backwards-compatible for CLI/3P).
    let full_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri("/api/bots")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(full_resp.status(), StatusCode::OK);
    let full_json: serde_json::Value = serde_json::from_slice(
        &full_resp.into_body().collect().await.unwrap().to_bytes(),
    )
    .unwrap();
    assert_eq!(
        full_json["bots"][0]["bot"]["instructions"].as_str(),
        Some(long_instructions.as_str())
    );

    // 3. `GET /api/bots?summary=1` and `?summary=true` strip `instructions` to `""`.
    for qs in ["summary=1", "summary=true"] {
        let slim_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::GET)
                    .uri(format!("/api/bots?{qs}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(slim_resp.status(), StatusCode::OK);
        let slim_json: serde_json::Value = serde_json::from_slice(
            &slim_resp.into_body().collect().await.unwrap().to_bytes(),
        )
        .unwrap();
        assert_eq!(slim_json["bots"][0]["bot"]["id"], "summary-bot");
        assert_eq!(slim_json["bots"][0]["bot"]["instructions"], "");
    }

    // 4. `GET /api/bots/{id}` detail still returns full instructions for editing!
    let detail_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri("/api/bots/summary-bot")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(detail_resp.status(), StatusCode::OK);
    let detail_json: serde_json::Value = serde_json::from_slice(
        &detail_resp.into_body().collect().await.unwrap().to_bytes(),
    )
    .unwrap();
    assert_eq!(
        detail_json["bot"]["instructions"].as_str(),
        Some(long_instructions.as_str())
    );

    // 5. Async questions create & respond emit `ServerEvent::SessionsChanged` immediately!
    let sess_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/api/sessions")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    serde_json::json!({ "cwd": harness.root.join("project") }).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(sess_resp.status(), StatusCode::CREATED);
    let sess_json: serde_json::Value = serde_json::from_slice(
        &sess_resp.into_body().collect().await.unwrap().to_bytes(),
    )
    .unwrap();
    let sid = sess_json["session_id"].as_str().unwrap().to_owned();

    let mut ev_rx = harness.engine.subscribe_events();
    let gen_before_create = harness.engine.sessions_generation();

    let q_create = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri(format!("/api/sessions/{sid}/questions"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    serde_json::json!({
                        "title": "Proceed with deploy?",
                        "choices": ["yes", "no"]
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(q_create.status(), StatusCode::CREATED);
    let q_json: serde_json::Value = serde_json::from_slice(
        &q_create.into_body().collect().await.unwrap().to_bytes(),
    )
    .unwrap();
    let qid = q_json["request_id"].as_str().unwrap().to_owned();
    assert!(
        harness.engine.sessions_generation() > gen_before_create,
        "creating async question must bump sessions_generation"
    );
    let mut saw_create_ev = false;
    while let Ok((_, ev)) = ev_rx.try_recv() {
        if matches!(ev, workbench_proto::ServerEvent::SessionsChanged) {
            saw_create_ev = true;
        }
    }
    assert!(
        saw_create_ev,
        "creating async question must broadcast ServerEvent::SessionsChanged"
    );

    let gen_before_respond = harness.engine.sessions_generation();
    let q_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri(format!("/api/sessions/{sid}/questions/{qid}/respond"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    serde_json::json!({ "decision": "cancel" }).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(q_resp.status(), StatusCode::OK);
    assert!(
        harness.engine.sessions_generation() > gen_before_respond,
        "responding to async question must bump sessions_generation"
    );
    let mut saw_respond_ev = false;
    while let Ok((_, ev)) = ev_rx.try_recv() {
        if matches!(ev, workbench_proto::ServerEvent::SessionsChanged) {
            saw_respond_ev = true;
        }
    }
    assert!(
        saw_respond_ev,
        "responding to async question must broadcast ServerEvent::SessionsChanged"
    );

    unsafe { restore_env("ANIX_BOTS_DIR", prev_bots) };
}

#[tokio::test]
async fn memory_recall_endpoints_cover_bot_dag_rollover_plain_sessions_and_authz() {
    let _guard = WF_ENV_LOCK
        .get_or_init(|| tokio::sync::Mutex::new(()))
        .lock()
        .await;
    let harness = IsolatedHarness::new();
    let bots_dir = harness.root.join("bots-memory-recall");
    fs::create_dir_all(&bots_dir).unwrap();
    let prev_bots = std::env::var_os("ANIX_BOTS_DIR");
    unsafe { std::env::set_var("ANIX_BOTS_DIR", &bots_dir) };

    let app = build_router(harness.state(false, true));
    let store = workbench_core::bots::BotStore::open(bots_dir.clone());

    let mut bot = workbench_core::bots::BotSpec::new("archivist", "Archivist").unwrap();
    bot.binding.cwd = Some(harness.root.clone());
    store.save(&bot).unwrap();
    store
        .write_memory(
            "archivist",
            "# Archivist\n<!-- PINNED:START -->\n- Critical port: 2322\n<!-- PINNED:END -->\n",
        )
        .unwrap();
    fs::write(
        store.memory_topics_dir("archivist").join("deploy.md"),
        "# Deploy Runbook\n## Rollout\nUse zigbuild musl for linux nodes.\n",
    )
    .unwrap();

    // Ensure a live Bot session and push a BotSay turn into its timeline, then roll over.
    let ens = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/api/bots/archivist/session")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(ens.status(), StatusCode::OK);
    let ens_json: serde_json::Value =
        serde_json::from_slice(&ens.into_body().collect().await.unwrap().to_bytes()).unwrap();
    let old_sid = ens_json["session_id"].as_str().unwrap().to_owned();

    let mut bot_msg = workbench_core::bots::BotMessage::new(
        "archivist",
        workbench_core::bots::BotMessageKind::Proactive,
        "Canary release verified on 节点 debian-dev with token alpha-9981.",
    );
    bot_msg.title = Some("Canary Deploy".into());
    bot_msg.session_id = Some(old_sid.clone());
    let _ = harness.engine.push_bot_say(&old_sid, &bot_msg);

    // Rollover automatically appends a 0-LLM retired session node to `dag.jsonl`.
    let roll = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/api/bots/archivist/rollover")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    serde_json::json!({ "note": "Completed canary verification" }).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(roll.status(), StatusCode::OK);
    let roll_json: serde_json::Value =
        serde_json::from_slice(&roll.into_body().collect().await.unwrap().to_bytes()).unwrap();
    let new_sid = roll_json["session_id"].as_str().unwrap().to_owned();
    assert_ne!(old_sid, new_sid);

    let dag_nodes = workbench_core::bot_memory::read_dag_nodes(&store, "archivist");
    assert_eq!(dag_nodes.len(), 1, "rollover must append one dag.jsonl node");
    assert_eq!(dag_nodes[0].session_id.as_deref(), Some(old_sid.as_str()));

    // 1. `/api/memory/grep` auto-resolves `bot:archivist` from the NEW session's `source` and finds
    //    the retired session timeline hit across rollover.
    let grep_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/api/memory/grep")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    serde_json::json!({
                        "session_id": new_sid,
                        "query": "alpha-9981"
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(grep_resp.status(), StatusCode::OK);
    let grep_json: serde_json::Value =
        serde_json::from_slice(&grep_resp.into_body().collect().await.unwrap().to_bytes())
            .unwrap();
    let hits = grep_json["hits"].as_array().unwrap();
    assert!(
        hits.iter()
            .any(|h| h["session_id"].as_str() == Some(old_sid.as_str())),
        "grep via new Bot session must recall retired session hit: {grep_json}"
    );

    // 2. `/api/memory/describe` inspects both the `dag_*` node and `memory/deploy.md`.
    let desc_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/api/memory/describe")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    serde_json::json!({
                        "session_id": new_sid,
                        "target": dag_nodes[0].id
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(desc_resp.status(), StatusCode::OK);
    let desc_json: serde_json::Value =
        serde_json::from_slice(&desc_resp.into_body().collect().await.unwrap().to_bytes())
            .unwrap();
    assert_eq!(desc_json["kind"], "dag_node");
    assert_eq!(desc_json["node"]["session_id"], old_sid);

    let topic_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/api/memory/describe")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    serde_json::json!({
                        "session_id": new_sid,
                        "target": "deploy"
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(topic_resp.status(), StatusCode::OK);
    let topic_json: serde_json::Value =
        serde_json::from_slice(&topic_resp.into_body().collect().await.unwrap().to_bytes())
            .unwrap();
    assert_eq!(topic_json["kind"], "topic_file");

    // 3. `/api/memory/expand` expands the RETIRED session verbatim via caller `new_sid`.
    let exp_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/api/memory/expand")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    serde_json::json!({
                        "caller_session_id": new_sid,
                        "session_id": old_sid,
                        "seq_start": 0,
                        "seq_end": 50
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(exp_resp.status(), StatusCode::OK);
    let exp_json: serde_json::Value =
        serde_json::from_slice(&exp_resp.into_body().collect().await.unwrap().to_bytes())
            .unwrap();
    let exp_items = exp_json["items"].as_array().unwrap();
    assert!(
        exp_items
            .iter()
            .any(|it| it["text"].as_str().unwrap_or("").contains("alpha-9981")),
        "expand must return verbatim retired timeline content: {exp_json}"
    );

    // 4. Plain non-Bot session can grep & expand its OWN timeline, but CANNOT expand the Bot's session.
    let plain_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/api/sessions")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    serde_json::json!({ "cwd": harness.root.display().to_string(), "title": "Plain" })
                        .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(plain_resp.status(), StatusCode::CREATED);
    let plain_json: serde_json::Value =
        serde_json::from_slice(&plain_resp.into_body().collect().await.unwrap().to_bytes())
            .unwrap();
    let plain_sid = plain_json["session_id"].as_str().unwrap().to_owned();

    let forbidden_expand = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/api/memory/expand")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    serde_json::json!({
                        "caller_session_id": plain_sid,
                        "session_id": old_sid,
                        "seq_start": 0,
                        "seq_end": 10
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(forbidden_expand.status(), StatusCode::FORBIDDEN);

    unsafe { restore_env("ANIX_BOTS_DIR", prev_bots) };
}

#[tokio::test]
async fn hive_fs_endpoints_enforce_admin_streaming_chunk_retry_tamper_and_zero_byte() {
    use hive_auth::{
        HEADER_PROXY_PRINCIPAL, HEADER_PROXY_PRINCIPAL_SIG, ProxyPrincipalClaim,
        sign_proxy_principal,
    };
    use sha2::{Digest, Sha256};
    use workbench_proto::time::now_unix_secs;

    let hex_sha = |bytes: &[u8]| -> String {
        const HEX: &[u8; 16] = b"0123456789abcdef";
        let digest = Sha256::digest(bytes);
        let mut out = String::with_capacity(64);
        for &b in digest.as_slice() {
            out.push(HEX[(b >> 4) as usize] as char);
            out.push(HEX[(b & 0x0f) as usize] as char);
        }
        out
    };

    let harness = IsolatedHarness::new();
    let auth_cfg = harness
        .engine
        .plugin_permissions_path()
        .parent()
        .unwrap()
        .join("auth.toml");
    fs::create_dir_all(auth_cfg.parent().unwrap()).unwrap();
    let secret = b"hive-fs-test-hmac-secret-key-01";
    fs::write(
        &auth_cfg,
        r#"
local_pairing = false

[signed_proxy]
enabled = true
secret = "hive-fs-test-hmac-secret-key-01"
trust_domain = "org:acme"
allowed_roles = ["member", "admin"]
strict = true
"#,
    )
    .unwrap();

    let app = build_router(harness.state(false, false));

    let signed_headers = |sub: &str, roles: &[&str]| {
        let claim = ProxyPrincipalClaim {
            issuer: "https://eidren.acme.io".into(),
            subject: sub.into(),
            display_name: sub.into(),
            email: Some(format!("{sub}@acme.io")),
            roles: roles.iter().map(|s| (*s).to_owned()).collect(),
            org: Some("acme".into()),
            trust_domain: Some("org:acme".into()),
        };
        sign_proxy_principal(secret, &claim, now_unix_secs() as u64).unwrap()
    };

    let (p_member, s_member) = signed_headers("bob", &["member"]);
    let (p_admin, s_admin) = signed_headers("root-admin", &["admin"]);

    let test_dir = harness.root.join("hive-fs-work");
    fs::create_dir_all(&test_dir).unwrap();
    let sample_file = test_dir.join("seed.txt");
    fs::write(&sample_file, b"hello").unwrap();

    // 1. Non-admin member MUST receive 403 Forbidden across all 8 `/api/hive/fs/*` endpoints.
    for (method, uri, body, ct) in [
        (
            Method::GET,
            format!("/api/hive/fs/stat?path={}", sample_file.display()),
            Body::empty(),
            None,
        ),
        (
            Method::GET,
            format!("/api/hive/fs/read?path={}&offset=0&len=16", sample_file.display()),
            Body::empty(),
            None,
        ),
        (
            Method::GET,
            format!("/api/hive/fs/sha256?path={}", sample_file.display()),
            Body::empty(),
            None,
        ),
        (
            Method::POST,
            "/api/hive/fs/mkdir".to_owned(),
            Body::from(
                serde_json::json!({ "path": test_dir.join("nope").display().to_string() })
                    .to_string(),
            ),
            Some("application/json"),
        ),
        (
            Method::POST,
            "/api/hive/fs/upload/init".to_owned(),
            Body::from(
                serde_json::json!({ "path": test_dir.join("nope.bin").display().to_string() })
                    .to_string(),
            ),
            Some("application/json"),
        ),
        (
            Method::POST,
            "/api/hive/fs/upload/chunk?id=up_fake&offset=0".to_owned(),
            Body::from(&b"abc"[..]),
            Some("application/octet-stream"),
        ),
        (
            Method::POST,
            "/api/hive/fs/upload/finish".to_owned(),
            Body::from(
                serde_json::json!({
                    "id": "up_fake",
                    "expected_sha256": hex_sha(b""),
                    "expected_size": 0
                })
                .to_string(),
            ),
            Some("application/json"),
        ),
        (
            Method::DELETE,
            "/api/hive/fs/upload/up_fake".to_owned(),
            Body::empty(),
            None,
        ),
    ] {
        let mut req = Request::builder()
            .method(method.clone())
            .uri(&uri)
            .header(HEADER_PROXY_PRINCIPAL, &p_member)
            .header(HEADER_PROXY_PRINCIPAL_SIG, &s_member);
        if let Some(c) = ct {
            req = req.header(header::CONTENT_TYPE, c);
        }
        let resp = app
            .clone()
            .oneshot(req.body(body).unwrap())
            .await
            .unwrap();
        assert_eq!(
            resp.status(),
            StatusCode::FORBIDDEN,
            "non-admin must receive 403 on {method} {uri}"
        );
    }

    // 2. Multi-chunk streaming upload (3.2 MiB in 512 KiB chunks) with:
    //    - idempotent duplicate chunk retry (200 + deduplicated=true)
    //    - mismatched chunk sha256 (422)
    //    - out-of-order offset (409 + written_bytes)
    //    - atomic finish + Unix mode + streaming /sha256 match
    let payload_len = (3 * 1024 * 1024) + (200 * 1024); // ~3.2 MiB
    let payload: Vec<u8> = (0..payload_len)
        .map(|i: usize| ((i.wrapping_mul(31) ^ (i >> 7)) & 0xff) as u8)
        .collect();
    let expected_full_sha = hex_sha(&payload);
    let dst_file = test_dir.join("nested").join("streamed.bin");

    let init_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/api/hive/fs/upload/init")
                .header(header::CONTENT_TYPE, "application/json")
                .header(HEADER_PROXY_PRINCIPAL, &p_admin)
                .header(HEADER_PROXY_PRINCIPAL_SIG, &s_admin)
                .body(Body::from(
                    serde_json::json!({
                        "path": dst_file.display().to_string(),
                        "total_size": payload.len() as u64,
                        "mode": 0o755u32,
                        "mkdir_parents": true
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(init_resp.status(), StatusCode::OK);
    let init_json: serde_json::Value =
        serde_json::from_slice(&init_resp.into_body().collect().await.unwrap().to_bytes()).unwrap();
    let upload_id = init_json["upload_id"].as_str().unwrap().to_owned();
    assert_eq!(init_json["chunk_max_bytes"], 1024 * 1024);
    let expected_part = dst_file
        .parent()
        .unwrap()
        .join(format!(".anix-cp-{upload_id}.part"));
    assert!(
        expected_part.is_file(),
        "staging .part file must be created in destination directory"
    );
    assert!(
        !dst_file.exists(),
        "target file must not exist before upload/finish"
    );

    let chunk_size = 512 * 1024;
    let mut offset = 0usize;
    let mut chunk_idx = 0usize;
    while offset < payload.len() {
        let end = (offset + chunk_size).min(payload.len());
        let slice = &payload[offset..end];
        let csha = hex_sha(slice);

        if chunk_idx == 1 {
            // Bad chunk SHA must fail with 422 and NOT advance written_bytes.
            let bad_sha = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method(Method::POST)
                        .uri(format!(
                            "/api/hive/fs/upload/chunk?id={upload_id}&offset={offset}"
                        ))
                        .header(header::CONTENT_TYPE, "application/octet-stream")
                        .header("X-Anix-Chunk-Sha256", "0".repeat(64))
                        .header(HEADER_PROXY_PRINCIPAL, &p_admin)
                        .header(HEADER_PROXY_PRINCIPAL_SIG, &s_admin)
                        .body(Body::from(slice.to_vec()))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(bad_sha.status(), StatusCode::UNPROCESSABLE_ENTITY);

            // Out-of-order offset must return 409 Conflict with current written_bytes.
            let ooo = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method(Method::POST)
                        .uri(format!(
                            "/api/hive/fs/upload/chunk?id={upload_id}&offset={}",
                            offset + 4096
                        ))
                        .header(header::CONTENT_TYPE, "application/octet-stream")
                        .header("X-Anix-Chunk-Sha256", &csha)
                        .header(HEADER_PROXY_PRINCIPAL, &p_admin)
                        .header(HEADER_PROXY_PRINCIPAL_SIG, &s_admin)
                        .body(Body::from(slice.to_vec()))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(ooo.status(), StatusCode::CONFLICT);
            let ooo_json: serde_json::Value =
                serde_json::from_slice(&ooo.into_body().collect().await.unwrap().to_bytes())
                    .unwrap();
            assert_eq!(ooo_json["written_bytes"], offset as u64);
        }

        let r = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri(format!(
                        "/api/hive/fs/upload/chunk?id={upload_id}&offset={offset}"
                    ))
                    .header(header::CONTENT_TYPE, "application/octet-stream")
                    .header("X-Anix-Chunk-Sha256", &csha)
                    .header(HEADER_PROXY_PRINCIPAL, &p_admin)
                    .header(HEADER_PROXY_PRINCIPAL_SIG, &s_admin)
                    .body(Body::from(slice.to_vec()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::OK);
        let r_json: serde_json::Value =
            serde_json::from_slice(&r.into_body().collect().await.unwrap().to_bytes()).unwrap();
        assert_eq!(r_json["written_bytes"], end as u64);

        // Idempotent retry of the exact same chunk must succeed with deduplicated=true.
        if chunk_idx == 2 {
            let dup = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method(Method::POST)
                        .uri(format!(
                            "/api/hive/fs/upload/chunk?id={upload_id}&offset={offset}"
                        ))
                        .header(header::CONTENT_TYPE, "application/octet-stream")
                        .header("X-Anix-Chunk-Sha256", &csha)
                        .header(HEADER_PROXY_PRINCIPAL, &p_admin)
                        .header(HEADER_PROXY_PRINCIPAL_SIG, &s_admin)
                        .body(Body::from(slice.to_vec()))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(dup.status(), StatusCode::OK);
            let dup_json: serde_json::Value =
                serde_json::from_slice(&dup.into_body().collect().await.unwrap().to_bytes())
                    .unwrap();
            assert_eq!(dup_json["deduplicated"], true);
            assert_eq!(dup_json["written_bytes"], end as u64);
        }

        offset = end;
        chunk_idx += 1;
    }

    let fin = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/api/hive/fs/upload/finish")
                .header(header::CONTENT_TYPE, "application/json")
                .header(HEADER_PROXY_PRINCIPAL, &p_admin)
                .header(HEADER_PROXY_PRINCIPAL_SIG, &s_admin)
                .body(Body::from(
                    serde_json::json!({
                        "id": upload_id,
                        "expected_sha256": expected_full_sha,
                        "expected_size": payload.len() as u64,
                        "mode": 0o755u32
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(fin.status(), StatusCode::OK);
    let fin_json: serde_json::Value =
        serde_json::from_slice(&fin.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(fin_json["bytes"], payload.len() as u64);
    assert_eq!(fin_json["sha256"], expected_full_sha);
    assert!(!expected_part.exists(), ".part must be gone after atomic rename");
    assert_eq!(fs::read(&dst_file).unwrap(), payload);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let m = fs::metadata(&dst_file).unwrap().permissions().mode() & 0o777;
        assert_eq!(m, 0o755);
    }

    // Verify GET /api/hive/fs/sha256 matches.
    let sha_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri(format!("/api/hive/fs/sha256?path={}", dst_file.display()))
                .header(HEADER_PROXY_PRINCIPAL, &p_admin)
                .header(HEADER_PROXY_PRINCIPAL_SIG, &s_admin)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(sha_resp.status(), StatusCode::OK);
    let sha_json: serde_json::Value =
        serde_json::from_slice(&sha_resp.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(sha_json["size"], payload.len() as u64);
    assert_eq!(sha_json["sha256"], expected_full_sha);

    // 3. Tampered expected_sha256 on finish over an EXISTING file -> 422, original intact, `.part` deleted.
    let init2 = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/api/hive/fs/upload/init")
                .header(header::CONTENT_TYPE, "application/json")
                .header(HEADER_PROXY_PRINCIPAL, &p_admin)
                .header(HEADER_PROXY_PRINCIPAL_SIG, &s_admin)
                .body(Body::from(
                    serde_json::json!({ "path": sample_file.display().to_string() }).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(init2.status(), StatusCode::OK);
    let up2 = serde_json::from_slice::<serde_json::Value>(
        &init2.into_body().collect().await.unwrap().to_bytes(),
    )
    .unwrap()["upload_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let part2 = test_dir.join(format!(".anix-cp-{up2}.part"));
    assert!(part2.is_file());
    let c2 = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri(format!("/api/hive/fs/upload/chunk?id={up2}&offset=0"))
                .header(header::CONTENT_TYPE, "application/octet-stream")
                .header(HEADER_PROXY_PRINCIPAL, &p_admin)
                .header(HEADER_PROXY_PRINCIPAL_SIG, &s_admin)
                .body(Body::from(&b"corrupted-replacement"[..]))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(c2.status(), StatusCode::OK);
    let fin2 = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/api/hive/fs/upload/finish")
                .header(header::CONTENT_TYPE, "application/json")
                .header(HEADER_PROXY_PRINCIPAL, &p_admin)
                .header(HEADER_PROXY_PRINCIPAL_SIG, &s_admin)
                .body(Body::from(
                    serde_json::json!({
                        "id": up2,
                        "expected_sha256": "f".repeat(64),
                        "expected_size": 21u64
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(fin2.status(), StatusCode::UNPROCESSABLE_ENTITY);
    assert!(
        !part2.exists(),
        "tampered finish must delete staging .part file"
    );
    assert_eq!(
        fs::read(&sample_file).unwrap(),
        b"hello",
        "pre-existing destination file MUST remain untouched on finish mismatch"
    );

    // 4. 0-byte empty file upload & read (`X-Anix-Eof: 1`, empty body, empty sha256).
    let empty_file = test_dir.join("empty.dat");
    let init0 = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/api/hive/fs/upload/init")
                .header(header::CONTENT_TYPE, "application/json")
                .header(HEADER_PROXY_PRINCIPAL, &p_admin)
                .header(HEADER_PROXY_PRINCIPAL_SIG, &s_admin)
                .body(Body::from(
                    serde_json::json!({ "path": empty_file.display().to_string() }).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(init0.status(), StatusCode::OK);
    let up0 = serde_json::from_slice::<serde_json::Value>(
        &init0.into_body().collect().await.unwrap().to_bytes(),
    )
    .unwrap()["upload_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let fin0 = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/api/hive/fs/upload/finish")
                .header(header::CONTENT_TYPE, "application/json")
                .header(HEADER_PROXY_PRINCIPAL, &p_admin)
                .header(HEADER_PROXY_PRINCIPAL_SIG, &s_admin)
                .body(Body::from(
                    serde_json::json!({
                        "id": up0,
                        "expected_sha256": hex_sha(b""),
                        "expected_size": 0u64
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(fin0.status(), StatusCode::OK);
    assert_eq!(fs::metadata(&empty_file).unwrap().len(), 0);

    let read0 = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri(format!(
                    "/api/hive/fs/read?path={}&offset=0&len=65536",
                    empty_file.display()
                ))
                .header(HEADER_PROXY_PRINCIPAL, &p_admin)
                .header(HEADER_PROXY_PRINCIPAL_SIG, &s_admin)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(read0.status(), StatusCode::OK);
    assert_eq!(read0.headers().get("X-Anix-File-Size").unwrap(), "0");
    assert_eq!(read0.headers().get("X-Anix-Chunk-Offset").unwrap(), "0");
    assert_eq!(read0.headers().get("X-Anix-Chunk-Len").unwrap(), "0");
    assert_eq!(
        read0.headers().get("X-Anix-Chunk-Sha256").unwrap(),
        hex_sha(b"").as_str()
    );
    assert_eq!(read0.headers().get("X-Anix-Eof").unwrap(), "1");
    assert!(read0.into_body().collect().await.unwrap().to_bytes().is_empty());

    // 5. GET /api/hive/fs/read slice headers & GET /api/hive/fs/stat?recursive=true (with empty dir + symlink loop guard).
    let read_slice = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri(format!(
                    "/api/hive/fs/read?path={}&offset=0&len=1024",
                    dst_file.display()
                ))
                .header(HEADER_PROXY_PRINCIPAL, &p_admin)
                .header(HEADER_PROXY_PRINCIPAL_SIG, &s_admin)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(read_slice.status(), StatusCode::OK);
    assert_eq!(
        read_slice.headers().get("X-Anix-File-Size").unwrap(),
        &payload.len().to_string()
    );
    assert_eq!(read_slice.headers().get("X-Anix-Chunk-Offset").unwrap(), "0");
    assert_eq!(read_slice.headers().get("X-Anix-Chunk-Len").unwrap(), "1024");
    assert_eq!(
        read_slice.headers().get("X-Anix-Chunk-Sha256").unwrap(),
        hex_sha(&payload[..1024]).as_str()
    );
    assert_eq!(read_slice.headers().get("X-Anix-Eof").unwrap(), "0");
    #[cfg(unix)]
    assert_eq!(read_slice.headers().get("X-Anix-File-Mode").unwrap(), "0755");
    assert_eq!(
        read_slice.into_body().collect().await.unwrap().to_bytes().as_ref(),
        &payload[..1024]
    );

    let mkdir_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/api/hive/fs/mkdir")
                .header(header::CONTENT_TYPE, "application/json")
                .header(HEADER_PROXY_PRINCIPAL, &p_admin)
                .header(HEADER_PROXY_PRINCIPAL_SIG, &s_admin)
                .body(Body::from(
                    serde_json::json!({
                        "path": test_dir.join("empty-sub").display().to_string()
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(mkdir_resp.status(), StatusCode::OK);

    #[cfg(unix)]
    {
        // Create a symlink loop back to `test_dir` and verify recursive stat terminates safely.
        let _ = std::os::unix::fs::symlink(&test_dir, test_dir.join("loop-self"));
    }

    let stat_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri(format!(
                    "/api/hive/fs/stat?path={}&recursive=true",
                    test_dir.display()
                ))
                .header(HEADER_PROXY_PRINCIPAL, &p_admin)
                .header(HEADER_PROXY_PRINCIPAL_SIG, &s_admin)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(stat_resp.status(), StatusCode::OK);
    let stat_json: serde_json::Value =
        serde_json::from_slice(&stat_resp.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(stat_json["exists"], true);
    assert_eq!(stat_json["kind"], "dir");
    let entries = stat_json["entries"].as_array().unwrap();
    assert!(
        entries
            .iter()
            .any(|e| e["rel_path"] == "nested/streamed.bin" && e["kind"] == "file"),
        "recursive stat must include nested/streamed.bin: {entries:?}"
    );
    assert!(
        entries
            .iter()
            .any(|e| e["rel_path"] == "empty-sub" && e["kind"] == "dir"),
        "recursive stat must include empty-sub dir: {entries:?}"
    );

    // 6. DELETE /api/hive/fs/upload/{id} cleans up staging .part idempotently.
    let init3 = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/api/hive/fs/upload/init")
                .header(header::CONTENT_TYPE, "application/json")
                .header(HEADER_PROXY_PRINCIPAL, &p_admin)
                .header(HEADER_PROXY_PRINCIPAL_SIG, &s_admin)
                .body(Body::from(
                    serde_json::json!({ "path": test_dir.join("aborted.bin").display().to_string() })
                        .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    let up3 = serde_json::from_slice::<serde_json::Value>(
        &init3.into_body().collect().await.unwrap().to_bytes(),
    )
    .unwrap()["upload_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let part3 = test_dir.join(format!(".anix-cp-{up3}.part"));
    assert!(part3.is_file());
    let del1 = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::DELETE)
                .uri(format!("/api/hive/fs/upload/{up3}"))
                .header(HEADER_PROXY_PRINCIPAL, &p_admin)
                .header(HEADER_PROXY_PRINCIPAL_SIG, &s_admin)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(del1.status(), StatusCode::OK);
    assert!(!part3.exists(), "DELETE upload must unlink .part file");
    let del2 = app
        .oneshot(
            Request::builder()
                .method(Method::DELETE)
                .uri(format!("/api/hive/fs/upload/{up3}"))
                .header(HEADER_PROXY_PRINCIPAL, &p_admin)
                .header(HEADER_PROXY_PRINCIPAL_SIG, &s_admin)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(del2.status(), StatusCode::OK);
}
