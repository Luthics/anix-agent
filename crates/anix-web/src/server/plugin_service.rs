//! Generic POSIX Plugin Service Lifecycle Manager & Loopback HTTP Reverse Proxy.
//!
//! Any installed plugin declaring `"service": { "bin": "bin/...", "args": [...] }` in
//! `manifest.json` is spawned lazily on the first authorized request to
//! `/api/plugins/{id}/service/*`, bound to `127.0.0.1:0` with an ephemeral per-launch secret
//! (`ANIX_PLUGIN_TOKEN`), and automatically reaped after `idle_timeout_secs` of inactivity.
//!
//! Handshake contract (stdout first line):
//!   `{"port": 54321}\n`
//!
//! Security boundary:
//! - Only `anix-web` knows `ANIX_PLUGIN_TOKEN` and injects trusted `X-Anix-Plugin-Token`,
//!   `X-Anix-Plugin-Scopes`, and `X-Anix-Caller` headers after verifying auth, Hive ACL, and
//!   host-local `PluginPermissionStore` grants.
//! - Zero plugin-specific code runs inside `anix-agent`.

use std::collections::HashMap;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex, OnceLock};
use std::task::{Context, Poll};
use std::time::{Duration, Instant, SystemTime};

use axum::body::{Body, Bytes, HttpBody as _};
use axum::extract::ws::{Message as AxumWsMsg, WebSocket};
use axum::http::{HeaderMap, HeaderName, HeaderValue, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use futures_util::{SinkExt, StreamExt};
use tokio::sync::watch;
use workbench_core::plugins::{InstalledPlugin, resolve_contained_plugin_exe};

use super::is_hop_by_hop_hdr;

const STARTUP_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_PLUGIN_REQ_BODY_BYTES: usize = 8 * 1024 * 1024;
const PLUGIN_HTTP_POOL_IDLE_TTL: Duration = Duration::from_secs(45);
const PLUGIN_HTTP_POOL_MAX_PER_PORT: usize = 4;

type PluginHttpSender = hyper::client::conn::http1::SendRequest<Body>;

struct PluginHttpPool {
    idle: Mutex<HashMap<u16, Vec<(Instant, PluginHttpSender)>>>,
}

impl PluginHttpPool {
    fn new() -> Self {
        Self {
            idle: Mutex::new(HashMap::new()),
        }
    }

    async fn checkout(&self, port: u16) -> Option<PluginHttpSender> {
        let now = Instant::now();
        loop {
            let candidate = {
                let mut map = self.idle.lock().ok()?;
                let list = map.get_mut(&port)?;
                list.retain(|(ts, s)| {
                    now.saturating_duration_since(*ts) < PLUGIN_HTTP_POOL_IDLE_TTL && !s.is_closed()
                });
                let popped = list.pop().map(|(_, s)| s);
                if list.is_empty() {
                    map.remove(&port);
                }
                popped
            };
            let mut sender = candidate?;
            if sender.ready().await.is_ok() && !sender.is_closed() {
                return Some(sender);
            }
        }
    }

    fn checkin(&self, port: u16, sender: PluginHttpSender) {
        if sender.is_closed() {
            return;
        }
        if let Ok(mut map) = self.idle.lock() {
            let now = Instant::now();
            let list = map.entry(port).or_default();
            list.retain(|(ts, s)| {
                now.saturating_duration_since(*ts) < PLUGIN_HTTP_POOL_IDLE_TTL && !s.is_closed()
            });
            if list.len() < PLUGIN_HTTP_POOL_MAX_PER_PORT {
                list.push((now, sender));
            }
        }
    }

    fn evict(&self, port: u16) {
        if let Ok(mut map) = self.idle.lock() {
            map.remove(&port);
        }
    }
}

fn plugin_http_pool() -> &'static Arc<PluginHttpPool> {
    static POOL: OnceLock<Arc<PluginHttpPool>> = OnceLock::new();
    POOL.get_or_init(|| Arc::new(PluginHttpPool::new()))
}

struct PooledPluginBody {
    inner: hyper::body::Incoming,
    pool: Arc<PluginHttpPool>,
    port: u16,
    sender: Option<PluginHttpSender>,
    eof: bool,
}

impl PooledPluginBody {
    fn maybe_return(&mut self) {
        if self.eof
            && let Some(sender) = self.sender.take()
        {
            self.pool.checkin(self.port, sender);
        }
    }
}

impl Drop for PooledPluginBody {
    fn drop(&mut self) {
        self.maybe_return();
    }
}

impl hyper::body::Body for PooledPluginBody {
    type Data = Bytes;
    type Error = hyper::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<hyper::body::Frame<Self::Data>, Self::Error>>> {
        let res = Pin::new(&mut self.inner).poll_frame(cx);
        match &res {
            Poll::Ready(None) => {
                self.eof = true;
                self.maybe_return();
            }
            Poll::Ready(Some(Ok(_))) if self.inner.is_end_stream() => {
                self.eof = true;
                self.maybe_return();
            }
            Poll::Ready(Some(Err(_))) => {
                self.sender = None;
            }
            _ => {}
        }
        res
    }

    fn is_end_stream(&self) -> bool {
        self.inner.is_end_stream()
    }

    fn size_hint(&self) -> hyper::body::SizeHint {
        self.inner.size_hint()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ServiceBinFingerprint {
    mtime: Option<SystemTime>,
    len: Option<u64>,
}

fn read_bin_fingerprint(path: &Path) -> ServiceBinFingerprint {
    match std::fs::metadata(path) {
        Ok(meta) => ServiceBinFingerprint {
            mtime: meta.modified().ok(),
            len: Some(meta.len()),
        },
        Err(_) => ServiceBinFingerprint {
            mtime: None,
            len: None,
        },
    }
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct RunningPluginServiceSnapshot {
    pub plugin_id: String,
    pub pid: u32,
    pub port: u16,
    pub manifest_version: String,
    pub uptime_secs: u64,
    pub idle_secs: u64,
    pub active_ws: usize,
}

#[derive(Debug)]
struct RunningPluginService {
    child: Child,
    port: u16,
    token: String,
    bin_path: PathBuf,
    bin_fingerprint: ServiceBinFingerprint,
    manifest_version: String,
    args: Vec<String>,
    idle_timeout: Duration,
    started_at: Instant,
    last_active: Instant,
    active_ws: usize,
}

impl RunningPluginService {
    fn is_alive(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(None))
    }

    fn terminate(&mut self) {
        plugin_http_pool().evict(self.port);
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Drop for RunningPluginService {
    fn drop(&mut self) {
        self.terminate();
    }
}

/// RAII guard keeping a plugin service alive while a WebSocket tunnel is active.
#[derive(Debug)]
pub(super) struct PluginWsGuard {
    manager: Arc<PluginServiceManager>,
    plugin_id: String,
}

impl Drop for PluginWsGuard {
    fn drop(&mut self) {
        if let Ok(mut map) = self.manager.running.lock()
            && let Some(svc) = map.get_mut(&self.plugin_id)
        {
            svc.active_ws = svc.active_ws.saturating_sub(1);
            svc.last_active = Instant::now();
        }
    }
}

/// Manages lazily spawned plugin loopback HTTP/WS services for one `anix-web` / `daemon` instance.
#[derive(Debug, Default)]
pub struct PluginServiceManager {
    running: Mutex<HashMap<String, RunningPluginService>>,
    perm_watchers: Mutex<HashMap<String, watch::Sender<u64>>>,
}

impl PluginServiceManager {
    pub fn new() -> Self {
        Self::default()
    }

    /// Subscribe to host permission changes for `plugin_id` so open WS tunnels drop immediately
    /// when permissions are changed or revoked.
    pub(super) fn subscribe_permissions(&self, plugin_id: &str) -> watch::Receiver<u64> {
        let mut map = self.perm_watchers.lock().unwrap_or_else(|e| e.into_inner());
        let tx = map
            .entry(plugin_id.to_owned())
            .or_insert_with(|| watch::channel(0u64).0);
        tx.subscribe()
    }

    /// Notify active plugin WebSocket tunnels that host permissions changed for `plugin_id`.
    pub fn notify_permissions_changed(&self, plugin_id: &str) {
        if let Ok(map) = self.perm_watchers.lock()
            && let Some(tx) = map.get(plugin_id)
        {
            tx.send_modify(|v| *v = v.wrapping_add(1));
        }
    }

    /// Track an active WebSocket connection so the idle reaper does not kill a running service.
    pub(super) fn acquire_ws_guard(self: &Arc<Self>, plugin_id: &str) -> PluginWsGuard {
        if let Ok(mut map) = self.running.lock()
            && let Some(svc) = map.get_mut(plugin_id)
        {
            svc.active_ws = svc.active_ws.saturating_add(1);
            svc.last_active = Instant::now();
        }
        PluginWsGuard {
            manager: Arc::clone(self),
            plugin_id: plugin_id.to_owned(),
        }
    }

    /// Snapshot all currently alive managed plugin services (on-demand; zero background polling).
    pub fn list_running(&self) -> Vec<RunningPluginServiceSnapshot> {
        let Ok(mut map) = self.running.lock() else {
            return Vec::new();
        };
        let now = Instant::now();
        let mut out = Vec::new();
        let mut dead = Vec::new();
        for (id, svc) in map.iter_mut() {
            if !svc.is_alive() {
                dead.push(id.clone());
                continue;
            }
            out.push(RunningPluginServiceSnapshot {
                plugin_id: id.clone(),
                pid: svc.child.id(),
                port: svc.port,
                manifest_version: svc.manifest_version.clone(),
                uptime_secs: now.saturating_duration_since(svc.started_at).as_secs(),
                idle_secs: now.saturating_duration_since(svc.last_active).as_secs(),
                active_ws: svc.active_ws,
            });
        }
        for id in dead {
            if let Some(mut svc) = map.remove(&id) {
                svc.terminate();
            }
        }
        out.sort_by(|a, b| a.plugin_id.cmp(&b.plugin_id));
        out
    }

    /// Stop a single running plugin service (e.g. when permissions are revoked or binary is upgraded).
    pub fn stop_plugin(&self, plugin_id: &str) {
        self.notify_permissions_changed(plugin_id);
        if let Ok(mut map) = self.running.lock()
            && let Some(mut svc) = map.remove(plugin_id)
        {
            svc.terminate();
        }
    }

    /// Stop all running plugin services (used for global plugin reload).
    pub fn stop_all(&self) {
        let ids: Vec<String> = if let Ok(map) = self.running.lock() {
            map.keys().cloned().collect()
        } else {
            Vec::new()
        };
        for id in ids {
            self.stop_plugin(&id);
        }
    }

    /// Reap any plugin services that have exceeded their declared `idle_timeout_secs`.
    pub fn reap_idle(&self) {
        let Ok(mut map) = self.running.lock() else {
            return;
        };
        let now = Instant::now();
        let expired: Vec<String> = map
            .iter_mut()
            .filter_map(|(id, svc)| {
                if !svc.is_alive() {
                    return Some(id.clone());
                }
                if svc.active_ws > 0 {
                    return None;
                }
                if !svc.idle_timeout.is_zero()
                    && now.saturating_duration_since(svc.last_active) >= svc.idle_timeout
                {
                    return Some(id.clone());
                }
                None
            })
            .collect();
        for id in expired {
            if let Some(mut svc) = map.remove(&id) {
                svc.terminate();
            }
        }
    }

    /// Ensure the plugin's declared service binary is running and return `(port, secret_token)`.
    pub fn ensure_running(&self, plugin: &InstalledPlugin) -> Result<(u16, String), String> {
        let Some(ref svc_spec) = plugin.manifest.service else {
            return Err(format!(
                "plugin `{}` does not declare a `service` in manifest.json",
                plugin.manifest.id
            ));
        };
        let bin_path = resolve_contained_plugin_exe(&plugin.dir, &svc_spec.bin)?;
        let bin_fingerprint = read_bin_fingerprint(&bin_path);
        let idle_timeout = Duration::from_secs(svc_spec.idle_timeout_secs);

        // Fast path: already running with the exact same binary fingerprint, manifest version, and args.
        // If the binary was replaced on disk (mtime/size changed) or manifest updated, gracefully
        // drop open WS tunnels, terminate the stale process, and hot-spawn the new binary.
        let mut restart_needed = false;
        {
            let mut map = self
                .running
                .lock()
                .map_err(|_| "plugin service lock poisoned".to_owned())?;
            if let Some(existing) = map.get_mut(&plugin.manifest.id) {
                let same_spec = existing.bin_path == bin_path
                    && existing.bin_fingerprint == bin_fingerprint
                    && existing.manifest_version == plugin.manifest.version
                    && existing.args == svc_spec.args;
                if same_spec && existing.is_alive() {
                    existing.last_active = Instant::now();
                    existing.idle_timeout = idle_timeout;
                    return Ok((existing.port, existing.token.clone()));
                }
                restart_needed = true;
                if let Some(mut old) = map.remove(&plugin.manifest.id) {
                    old.terminate();
                }
            }
        }
        if restart_needed {
            self.notify_permissions_changed(&plugin.manifest.id);
        }

        let spawned = spawn_plugin_service_process(
            plugin,
            &bin_path,
            bin_fingerprint,
            &svc_spec.args,
            idle_timeout,
        )?;
        let port = spawned.port;
        let token = spawned.token.clone();

        let mut map = self
            .running
            .lock()
            .map_err(|_| "plugin service lock poisoned".to_owned())?;
        if let Some(mut old) = map.insert(plugin.manifest.id.clone(), spawned) {
            old.terminate();
        }
        Ok((port, token))
    }
}

fn generate_ephemeral_token() -> String {
    format!(
        "{}{}",
        uuid::Uuid::new_v4().simple(),
        uuid::Uuid::new_v4().simple()
    )
}

fn spawn_plugin_service_process(
    plugin: &InstalledPlugin,
    bin_path: &Path,
    bin_fingerprint: ServiceBinFingerprint,
    args: &[String],
    idle_timeout: Duration,
) -> Result<RunningPluginService, String> {
    let token = generate_ephemeral_token();
    let mut cmd = Command::new(bin_path);
    cmd.args(args)
        .current_dir(&plugin.dir)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .env("ANIX_PLUGIN_ID", &plugin.manifest.id)
        .env("ANIX_PLUGIN_DIR", &plugin.dir)
        .env("ANIX_PLUGIN_TOKEN", &token)
        .env("ANIX_PLUGIN_HOST", "127.0.0.1")
        .env("ANIX_PLUGIN_PORT", "0");

    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }

    let mut child = cmd.spawn().map_err(|e| {
        format!(
            "failed spawning plugin `{}` service `{}`: {e}",
            plugin.manifest.id,
            bin_path.display()
        )
    })?;

    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| "plugin service stdout pipe unavailable".to_owned())?;
    let stderr = child.stderr.take();

    // Drain stderr into a small bounded tail buffer for actionable startup error messages.
    let stderr_tail = Arc::new(Mutex::new(String::new()));
    if let Some(err_pipe) = stderr {
        let tail_ref = Arc::clone(&stderr_tail);
        std::thread::spawn(move || {
            let reader = BufReader::new(err_pipe);
            for line in reader.lines().map_while(Result::ok) {
                if let Ok(mut buf) = tail_ref.lock() {
                    if buf.len() > 2048 {
                        let cut = buf.len() - 1024;
                        buf.drain(..cut);
                    }
                    if !buf.is_empty() {
                        buf.push('\n');
                    }
                    buf.push_str(&line);
                }
            }
        });
    }

    // Read the first JSON readiness line (`{"port": 54321}`) with bounded timeout, then keep
    // draining stdout in the background so the plugin never stalls on a full pipe.
    let (tx, rx) = std::sync::mpsc::channel::<Result<u16, String>>();
    std::thread::spawn(move || {
        let mut reader = BufReader::new(stdout);
        let mut line = String::new();
        let ready = match reader.read_line(&mut line) {
            Ok(0) => Err("plugin service exited before reporting listening port".to_owned()),
            Ok(_) => {
                let parsed: Result<serde_json::Value, _> = serde_json::from_str(line.trim());
                match parsed
                    .ok()
                    .and_then(|v| v.get("port").and_then(|p| p.as_u64()))
                    .and_then(|p| u16::try_from(p).ok())
                    .filter(|&p| p > 0)
                {
                    Some(port) => Ok(port),
                    None => Err(format!(
                        "plugin service wrote invalid readiness line: `{}`",
                        line.trim()
                    )),
                }
            }
            Err(e) => Err(format!("read plugin service readiness stdout: {e}")),
        };
        let _ = tx.send(ready);
        // Drain remaining stdout so the child never blocks on SIGPIPE/full buffer.
        loop {
            line.clear();
            match reader.read_line(&mut line) {
                Ok(0) | Err(_) => break,
                Ok(_) => {}
            }
        }
    });

    let port = match rx.recv_timeout(STARTUP_TIMEOUT) {
        Ok(Ok(port)) => port,
        Ok(Err(msg)) => {
            let _ = child.kill();
            let _ = child.wait();
            let err_hint = stderr_tail
                .lock()
                .map(|s| s.trim().to_owned())
                .unwrap_or_default();
            if err_hint.is_empty() {
                return Err(msg);
            }
            return Err(format!("{msg} (stderr: {err_hint})"));
        }
        Err(_) => {
            let _ = child.kill();
            let _ = child.wait();
            return Err(format!(
                "timed out waiting for plugin `{}` service readiness line",
                plugin.manifest.id
            ));
        }
    };

    let now = Instant::now();
    Ok(RunningPluginService {
        child,
        port,
        token,
        bin_path: bin_path.to_path_buf(),
        bin_fingerprint,
        manifest_version: plugin.manifest.version.clone(),
        args: args.to_vec(),
        idle_timeout,
        started_at: now,
        last_active: now,
        active_ws: 0,
    })
}

pub(super) struct PluginProxyTarget<'a> {
    pub port: u16,
    pub secret_token: &'a str,
    pub granted_scopes: &'a [String],
    pub caller_id: &'a str,
}

async fn connect_plugin_http_sender(port: u16) -> Result<PluginHttpSender, Response> {
    let addr = format!("127.0.0.1:{port}");
    let tcp = match tokio::time::timeout(
        Duration::from_secs(5),
        tokio::net::TcpStream::connect(&addr),
    )
    .await
    {
        Ok(Ok(s)) => s,
        Ok(Err(e)) => {
            return Err((
                StatusCode::BAD_GATEWAY,
                format!("plugin service loopback connect failed: {e}"),
            )
                .into_response());
        }
        Err(_) => {
            return Err((
                StatusCode::GATEWAY_TIMEOUT,
                "timed out connecting to plugin service",
            )
                .into_response());
        }
    };
    let _ = tcp.set_nodelay(true);
    let io = hyper_util::rt::TokioIo::new(tcp);
    match hyper::client::conn::http1::handshake(io).await {
        Ok((sender, conn)) => {
            tokio::spawn(async move {
                let _ = conn.await;
            });
            Ok(sender)
        }
        Err(e) => Err((
            StatusCode::BAD_GATEWAY,
            format!("plugin service HTTP handshake failed: {e}"),
        )
            .into_response()),
    }
}

fn build_plugin_http_request(
    target: &PluginProxyTarget<'_>,
    method: hyper::Method,
    upstream_uri: Uri,
    src_headers: &HeaderMap,
    body_bytes: Bytes,
) -> Option<hyper::Request<Body>> {
    let addr = format!("127.0.0.1:{}", target.port);
    let mut req_builder = hyper::Request::builder().method(method).uri(upstream_uri);
    if let Some(hdrs) = req_builder.headers_mut() {
        for (name, val) in src_headers {
            let lower = name.as_str().to_ascii_lowercase();
            if is_hop_by_hop_hdr(name)
                || name == header::HOST
                || name == header::AUTHORIZATION
                || name == header::COOKIE
                || lower == "x-hive-token"
                || lower.starts_with("x-anix-")
            {
                continue;
            }
            hdrs.append(name.clone(), val.clone());
        }
        if let Ok(hv) = HeaderValue::from_str(&addr) {
            hdrs.insert(header::HOST, hv);
        }
        if let Ok(hv) = HeaderValue::from_str(target.secret_token) {
            hdrs.insert(HeaderName::from_static("x-anix-plugin-token"), hv);
        }
        if let Ok(hv) = HeaderValue::from_str(&target.granted_scopes.join(",")) {
            hdrs.insert(HeaderName::from_static("x-anix-plugin-scopes"), hv);
        }
        if let Ok(hv) = HeaderValue::from_str(target.caller_id) {
            hdrs.insert(HeaderName::from_static("x-anix-caller"), hv);
        }
        hdrs.insert(header::CONNECTION, HeaderValue::from_static("keep-alive"));
    }
    req_builder.body(Body::from(body_bytes)).ok()
}

/// Forward an authenticated HTTP request to a running local plugin service over pooled loopback
/// HTTP/1.1 keep-alive connections.
pub(super) async fn proxy_http_to_plugin_service(
    target: PluginProxyTarget<'_>,
    method: hyper::Method,
    subpath: &str,
    query: Option<&str>,
    src_headers: &HeaderMap,
    body: Body,
) -> Response {
    let body_bytes = match axum::body::to_bytes(body, MAX_PLUGIN_REQ_BODY_BYTES).await {
        Ok(b) => b,
        Err(err) => {
            return (
                StatusCode::PAYLOAD_TOO_LARGE,
                format!("plugin service request body too large: {err}"),
            )
                .into_response();
        }
    };

    let clean_sub = subpath.trim_start_matches('/');
    let upstream_pq = match query {
        Some(q) if !q.is_empty() => format!("/{clean_sub}?{q}"),
        _ => format!("/{clean_sub}"),
    };
    let Ok(upstream_uri) = upstream_pq.parse::<Uri>() else {
        return (StatusCode::BAD_REQUEST, "invalid plugin service path").into_response();
    };

    let pool = plugin_http_pool();
    let is_idempotent = method == hyper::Method::GET || method == hyper::Method::HEAD;
    let pooled = pool.checkout(target.port).await;
    let used_pooled = pooled.is_some();
    let mut sender = match pooled {
        Some(s) => s,
        None => match connect_plugin_http_sender(target.port).await {
            Ok(s) => s,
            Err(resp) => return resp,
        },
    };

    let Some(out_req) = build_plugin_http_request(
        &target,
        method.clone(),
        upstream_uri.clone(),
        src_headers,
        body_bytes.clone(),
    ) else {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            "failed building plugin service request",
        )
            .into_response();
    };

    let first_res =
        tokio::time::timeout(Duration::from_secs(20), sender.send_request(out_req)).await;
    let (active_sender, resp_res) = match first_res {
        Ok(Ok(resp)) => (sender, Ok(resp)),
        Ok(Err(_)) if used_pooled && is_idempotent => {
            let mut fresh = match connect_plugin_http_sender(target.port).await {
                Ok(s) => s,
                Err(resp) => return resp,
            };
            let Some(retry_req) =
                build_plugin_http_request(&target, method, upstream_uri, src_headers, body_bytes)
            else {
                return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "failed building plugin service request",
                )
                    .into_response();
            };
            let retry_res =
                tokio::time::timeout(Duration::from_secs(20), fresh.send_request(retry_req)).await;
            match retry_res {
                Ok(r) => (fresh, r),
                Err(_) => {
                    return (
                        StatusCode::GATEWAY_TIMEOUT,
                        "plugin service request timed out",
                    )
                        .into_response();
                }
            }
        }
        Ok(Err(e)) => (sender, Err(e)),
        Err(_) => {
            return (
                StatusCode::GATEWAY_TIMEOUT,
                "plugin service request timed out",
            )
                .into_response();
        }
    };

    match resp_res {
        Ok(resp) => {
            let (mut resp_parts, resp_body) = resp.into_parts();
            let server_wants_close = resp_parts
                .headers
                .get(header::CONNECTION)
                .and_then(|v| v.to_str().ok())
                .is_some_and(|v| v.to_ascii_lowercase().contains("close"));
            resp_parts
                .headers
                .retain(|name, _| !is_hop_by_hop_hdr(name));
            if server_wants_close || active_sender.is_closed() {
                return Response::from_parts(resp_parts, Body::new(resp_body));
            }
            if resp_body.is_end_stream() {
                pool.checkin(target.port, active_sender);
                return Response::from_parts(resp_parts, Body::new(resp_body));
            }
            let wrapped = PooledPluginBody {
                inner: resp_body,
                pool: Arc::clone(pool),
                port: target.port,
                sender: Some(active_sender),
                eof: false,
            };
            Response::from_parts(resp_parts, Body::new(wrapped))
        }
        Err(e) => (
            StatusCode::BAD_GATEWAY,
            format!("plugin service request failed: {e}"),
        )
            .into_response(),
    }
}

/// Establish an authenticated WebSocket connection to a running local plugin service over loopback.
pub(super) async fn connect_ws_to_plugin_service(
    target: PluginProxyTarget<'_>,
    subpath: &str,
    query: Option<&str>,
) -> Result<tokio_tungstenite::WebSocketStream<tokio::net::TcpStream>, Response> {
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;

    let clean_sub = subpath.trim_start_matches('/');
    let upstream_pq = match query {
        Some(q) if !q.is_empty() => format!("/{clean_sub}?{q}"),
        _ => format!("/{clean_sub}"),
    };
    let addr = format!("127.0.0.1:{}", target.port);
    let ws_url = format!("ws://{addr}{upstream_pq}");
    let mut ws_req = ws_url.into_client_request().map_err(|err| {
        (
            StatusCode::BAD_REQUEST,
            format!("invalid plugin service websocket uri: {err}"),
        )
            .into_response()
    })?;
    if let Ok(hv) = HeaderValue::from_str(target.secret_token) {
        ws_req
            .headers_mut()
            .insert(HeaderName::from_static("x-anix-plugin-token"), hv);
    }
    if let Ok(hv) = HeaderValue::from_str(&target.granted_scopes.join(",")) {
        ws_req
            .headers_mut()
            .insert(HeaderName::from_static("x-anix-plugin-scopes"), hv);
    }
    if let Ok(hv) = HeaderValue::from_str(target.caller_id) {
        ws_req
            .headers_mut()
            .insert(HeaderName::from_static("x-anix-caller"), hv);
    }

    let tcp = match tokio::time::timeout(
        Duration::from_secs(5),
        tokio::net::TcpStream::connect(&addr),
    )
    .await
    {
        Ok(Ok(s)) => s,
        Ok(Err(e)) => {
            return Err((
                StatusCode::BAD_GATEWAY,
                format!("plugin service loopback connect failed: {e}"),
            )
                .into_response());
        }
        Err(_) => {
            return Err((
                StatusCode::GATEWAY_TIMEOUT,
                "timed out connecting to plugin service",
            )
                .into_response());
        }
    };
    let _ = tcp.set_nodelay(true);

    match tokio::time::timeout(
        Duration::from_secs(8),
        tokio_tungstenite::client_async(ws_req, tcp),
    )
    .await
    {
        Ok(Ok((ws_stream, _))) => Ok(ws_stream),
        Ok(Err(tokio_tungstenite::tungstenite::Error::Http(resp))) => {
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
            Err(builder
                .body(Body::from(body))
                .unwrap_or_else(|_| status.into_response()))
        }
        Ok(Err(e)) => Err((
            StatusCode::BAD_GATEWAY,
            format!("plugin service websocket handshake failed: {e}"),
        )
            .into_response()),
        Err(_) => Err((
            StatusCode::GATEWAY_TIMEOUT,
            "plugin service websocket handshake timed out",
        )
            .into_response()),
    }
}

/// Bidirectionally pump frames between an authenticated client WS and the local plugin service WS.
/// Closes immediately if host permissions change (`perm_rx`).
pub(super) async fn pump_plugin_ws(
    client_ws: WebSocket,
    upstream_ws: tokio_tungstenite::WebSocketStream<tokio::net::TcpStream>,
    mut perm_rx: watch::Receiver<u64>,
    _ws_guard: PluginWsGuard,
) {
    use tokio_tungstenite::tungstenite::Message as TungMsg;

    let (mut client_tx, mut client_rx) = client_ws.split();
    let (mut up_tx, mut up_rx) = upstream_ws.split();

    let c2u = async {
        while let Some(Ok(msg)) = client_rx.next().await {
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
                TungMsg::Text(t) => AxumWsMsg::Text(t.as_str().into()),
                TungMsg::Binary(b) => AxumWsMsg::Binary(b),
                TungMsg::Ping(p) => AxumWsMsg::Ping(p),
                TungMsg::Pong(p) => AxumWsMsg::Pong(p),
                TungMsg::Close(_) => {
                    let _ = client_tx.send(AxumWsMsg::Close(None)).await;
                    break;
                }
                TungMsg::Frame(_) => continue,
            };
            if client_tx.send(mapped).await.is_err() {
                break;
            }
        }
    };

    tokio::select! {
        _ = c2u => {}
        _ = u2c => {}
        _ = perm_rx.changed() => {}
    }
}

/// Background reaper loop shutting down idle plugin service subprocesses cleanly.
pub async fn run_plugin_service_reaper_loop(
    manager: Arc<PluginServiceManager>,
    stop: Arc<std::sync::atomic::AtomicBool>,
) {
    let mut interval = tokio::time::interval(Duration::from_secs(30));
    while !stop.load(std::sync::atomic::Ordering::Relaxed) {
        interval.tick().await;
        if stop.load(std::sync::atomic::Ordering::Relaxed) {
            break;
        }
        let mgr = Arc::clone(&manager);
        let _ = tokio::task::spawn_blocking(move || mgr.reap_idle()).await;
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use workbench_core::plugins::{install_plugin_dir, load_plugin};

    #[tokio::test]
    async fn plugin_service_lazy_spawns_verifies_token_and_forwards_scopes() {
        let root = std::env::temp_dir().join(format!(
            "anix-plugin-svc-test-{}",
            uuid::Uuid::new_v4().simple()
        ));
        let src = root.join("src-echo");
        let plugins_dir = root.join("plugins");
        std::fs::create_dir_all(src.join("bin")).unwrap();
        std::fs::write(
            src.join("manifest.json"),
            r#"{
              "id": "echo-svc",
              "name": "Echo Service",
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
import http.server, json, os, sys
TOKEN = os.environ["ANIX_PLUGIN_TOKEN"]
class H(http.server.BaseHTTPRequestHandler):
    def log_message(self, *args): pass
    def do_GET(self):
        if self.headers.get("X-Anix-Plugin-Token") != TOKEN:
            self.send_response(401); self.end_headers(); return
        payload = json.dumps({
            "path": self.path,
            "scopes": self.headers.get("X-Anix-Plugin-Scopes", ""),
            "caller": self.headers.get("X-Anix-Caller", ""),
        }).encode()
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(payload)))
        self.end_headers()
        self.wfile.write(payload)
srv = http.server.ThreadingHTTPServer(("127.0.0.1", 0), H)
print(json.dumps({"port": srv.server_address[1]}), flush=True)
srv.serve_forever()
"#;
        let script_path = src.join("bin/svc.py");
        std::fs::write(&script_path, script).unwrap();
        std::fs::set_permissions(&script_path, std::fs::Permissions::from_mode(0o755)).unwrap();

        install_plugin_dir(&src, &plugins_dir, None).unwrap();
        let plugin = load_plugin(&plugins_dir, "echo-svc").unwrap();

        let mgr = PluginServiceManager::new();
        let (port, token) = mgr.ensure_running(&plugin).expect("spawn echo service");
        assert!(port > 0);
        // Second call reuses the exact same process & port.
        let (port2, token2) = mgr.ensure_running(&plugin).expect("reuse echo service");
        assert_eq!(port, port2);
        assert_eq!(token, token2);

        let resp = proxy_http_to_plugin_service(
            PluginProxyTarget {
                port,
                secret_token: &token,
                granted_scopes: &["view".to_owned()],
                caller_id: "node:mac-1",
            },
            hyper::Method::GET,
            "info",
            Some("display=0"),
            &HeaderMap::new(),
            Body::empty(),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(resp.into_body(), 1024 * 64)
            .await
            .unwrap();
        let val: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(val["path"], "/info?display=0");
        assert_eq!(val["scopes"], "view");
        assert_eq!(val["caller"], "node:mac-1");

        // Second HTTP request succeeds cleanly (reusing pool or seamlessly retrying closed conn).
        let resp2 = proxy_http_to_plugin_service(
            PluginProxyTarget {
                port,
                secret_token: &token,
                granted_scopes: &["view".to_owned(), "control".to_owned()],
                caller_id: "local",
            },
            hyper::Method::GET,
            "info",
            None,
            &HeaderMap::new(),
            Body::empty(),
        )
        .await;
        assert_eq!(resp2.status(), StatusCode::OK);

        mgr.stop_plugin("echo-svc");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn plugin_service_ws_forwards_binary_text_scopes_and_closes_on_permission_change() {
        use axum::Router;
        use axum::extract::ws::WebSocketUpgrade;
        use axum::routing::get;
        use tokio_tungstenite::tungstenite::Message as TungMsg;

        // 1. Mock loopback plugin WS service verifying token + echoing scopes/caller + binary frames.
        let expected_tok = "ephemeral-ws-secret";
        let mock_app = Router::new().route(
            "/ws",
            get(move |headers: HeaderMap, ws: WebSocketUpgrade| async move {
                let tok = headers
                    .get("x-anix-plugin-token")
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("");
                if tok != expected_tok {
                    return (StatusCode::UNAUTHORIZED, "bad plugin token").into_response();
                }
                let scopes = headers
                    .get("x-anix-plugin-scopes")
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("")
                    .to_owned();
                let caller = headers
                    .get("x-anix-caller")
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("")
                    .to_owned();
                ws.on_upgrade(move |mut sock| async move {
                    let hello = serde_json::json!({
                        "scopes": scopes,
                        "caller": caller,
                    })
                    .to_string();
                    let _ = sock.send(AxumWsMsg::Text(hello.into())).await;
                    while let Some(Ok(msg)) = sock.next().await {
                        match msg {
                            AxumWsMsg::Binary(b) => {
                                let _ = sock.send(AxumWsMsg::Binary(b)).await;
                            }
                            AxumWsMsg::Text(t) => {
                                let _ = sock.send(AxumWsMsg::Text(t)).await;
                            }
                            AxumWsMsg::Close(_) => break,
                            _ => {}
                        }
                    }
                })
            }),
        );
        let mock_listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let mock_port = mock_listener.local_addr().unwrap().port();
        let mock_task = tokio::spawn(async move {
            let _ = axum::serve(mock_listener, mock_app).await;
        });

        // 2. Bad token is rejected before upgrade with HTTP 401.
        let bad_res = connect_ws_to_plugin_service(
            PluginProxyTarget {
                port: mock_port,
                secret_token: "wrong-token",
                granted_scopes: &["view".to_owned()],
                caller_id: "remote-ro",
            },
            "ws",
            None,
        )
        .await;
        let bad_resp = bad_res.expect_err("bad token must fail before upgrade");
        assert_eq!(bad_resp.status(), StatusCode::UNAUTHORIZED);

        // 3. Frontend WS server pumping through `pump_plugin_ws` with permission watcher.
        let mgr = Arc::new(PluginServiceManager::new());
        let mgr_route = Arc::clone(&mgr);
        let front_app = Router::new().route(
            "/ws/plugins/demo/service/ws",
            get(move |ws: WebSocketUpgrade| {
                let mgr = Arc::clone(&mgr_route);
                async move {
                    let perm_rx = mgr.subscribe_permissions("demo");
                    let guard = mgr.acquire_ws_guard("demo");
                    let up = connect_ws_to_plugin_service(
                        PluginProxyTarget {
                            port: mock_port,
                            secret_token: expected_tok,
                            granted_scopes: &["view".to_owned()],
                            caller_id: "ipad-ro",
                        },
                        "ws",
                        None,
                    )
                    .await
                    .expect("upstream ws connect");
                    ws.on_upgrade(move |client_ws| pump_plugin_ws(client_ws, up, perm_rx, guard))
                }
            }),
        );
        let front_listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let front_addr = front_listener.local_addr().unwrap();
        let front_task = tokio::spawn(async move {
            let _ = axum::serve(front_listener, front_app).await;
        });

        let (mut client_ws, _) = tokio_tungstenite::connect_async(format!(
            "ws://{front_addr}/ws/plugins/demo/service/ws"
        ))
        .await
        .expect("connect front ws");

        // Hello JSON verifies scopes & caller headers reached the plugin service.
        let first = client_ws.next().await.unwrap().unwrap();
        let TungMsg::Text(hello_txt) = first else {
            panic!("expected text hello, got {first:?}");
        };
        let hello: serde_json::Value = serde_json::from_str(&hello_txt).unwrap();
        assert_eq!(hello["scopes"], "view");
        assert_eq!(hello["caller"], "ipad-ro");

        // Binary frame round-trips untouched (zero base64/gzip mangling).
        let payload = vec![0x41, 0x4e, 0x58, 0x56, 1, 2, 3, 255];
        client_ws
            .send(TungMsg::Binary(payload.clone().into()))
            .await
            .unwrap();
        let echoed = client_ws.next().await.unwrap().unwrap();
        assert_eq!(echoed, TungMsg::Binary(payload.into()));

        // Permission change immediately disconnects the active WS tunnel.
        mgr.notify_permissions_changed("demo");
        let closed = tokio::time::timeout(Duration::from_secs(2), client_ws.next()).await;
        match closed {
            Ok(None) | Ok(Some(Ok(TungMsg::Close(_)))) | Ok(Some(Err(_))) => {}
            other => panic!("expected WS close after permission change, got {other:?}"),
        }

        front_task.abort();
        mock_task.abort();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn plugin_service_hot_reloads_when_binary_changes_on_disk() {
        use std::os::unix::fs::PermissionsExt;
        use workbench_core::plugins::{install_plugin_dir, load_plugin};

        let tmp = std::env::temp_dir().join(format!(
            "anix-plugin-hot-reload-{}",
            uuid::Uuid::new_v4().simple()
        ));
        let src = tmp.join("src");
        let plugins_dir = tmp.join("plugins");
        std::fs::create_dir_all(src.join("bin")).unwrap();
        std::fs::write(
            src.join("manifest.json"),
            r#"{
                "id": "ver-svc",
                "name": "Versioned Service",
                "version": "0.1.0",
                "permissions": [
                    { "scope": "view", "label": "View", "access": "read" }
                ],
                "service": { "bin": "bin/svc.py", "default_scopes": ["view"], "idle_timeout_secs": 300 }
            }"#,
        )
        .unwrap();

        let make_script = |tag: &str| {
            format!(
                r#"#!/usr/bin/env python3
import http.server, json, os, socketserver, sys
TOKEN = os.environ["ANIX_PLUGIN_TOKEN"]
class H(http.server.BaseHTTPRequestHandler):
    def log_message(self, *args): pass
    def do_GET(self):
        if self.headers.get("X-Anix-Plugin-Token") != TOKEN:
            self.send_response(401); self.end_headers(); return
        body = json.dumps({{"ver": "{tag}", "pid": os.getpid()}}).encode()
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)
class S(socketserver.TCPServer):
    allow_reuse_address = True
srv = S(("127.0.0.1", 0), H)
sys.stdout.write(json.dumps({{"port": srv.server_address[1]}}) + "\n")
sys.stdout.flush()
srv.serve_forever()
"#
            )
        };

        let script_path = src.join("bin/svc.py");
        std::fs::write(&script_path, make_script("v1")).unwrap();
        std::fs::set_permissions(&script_path, std::fs::Permissions::from_mode(0o755)).unwrap();

        install_plugin_dir(&src, &plugins_dir, None).unwrap();
        let plugin_v1 = load_plugin(&plugins_dir, "ver-svc").unwrap();
        let mgr = PluginServiceManager::new();
        let (port1, tok1) = mgr.ensure_running(&plugin_v1).expect("spawn v1");

        let resp1 = proxy_http_to_plugin_service(
            PluginProxyTarget {
                port: port1,
                secret_token: &tok1,
                granted_scopes: &["view".to_owned()],
                caller_id: "local",
            },
            hyper::Method::GET,
            "ver",
            None,
            &HeaderMap::new(),
            Body::empty(),
        )
        .await;
        let v1_json: serde_json::Value = serde_json::from_slice(
            &axum::body::to_bytes(resp1.into_body(), 65536)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(v1_json["ver"], "v1");

        // Overwrite installed binary with a different length/content (simulating hot upgrade without daemon restart).
        let installed_bin = plugins_dir.join("ver-svc/bin/svc.py");
        std::fs::write(&installed_bin, make_script("v2-upgraded-hot")).unwrap();
        std::fs::set_permissions(&installed_bin, std::fs::Permissions::from_mode(0o755)).unwrap();

        let (port2, tok2) = mgr.ensure_running(&plugin_v1).expect("hot respawn v2");
        assert_ne!(
            tok1, tok2,
            "fresh process must receive a new ephemeral token"
        );

        let resp2 = proxy_http_to_plugin_service(
            PluginProxyTarget {
                port: port2,
                secret_token: &tok2,
                granted_scopes: &["view".to_owned()],
                caller_id: "local",
            },
            hyper::Method::GET,
            "ver",
            None,
            &HeaderMap::new(),
            Body::empty(),
        )
        .await;
        let v2_json: serde_json::Value = serde_json::from_slice(
            &axum::body::to_bytes(resp2.into_body(), 65536)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(v2_json["ver"], "v2-upgraded-hot");
        assert_ne!(v1_json["pid"], v2_json["pid"]);

        mgr.stop_all();
        let _ = std::fs::remove_dir_all(&tmp);
    }
}
