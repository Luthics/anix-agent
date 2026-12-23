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
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::http::{HeaderMap, HeaderName, HeaderValue, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use workbench_core::plugins::{InstalledPlugin, resolve_contained_plugin_exe};

use super::is_hop_by_hop_hdr;

const STARTUP_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_PLUGIN_REQ_BODY_BYTES: usize = 8 * 1024 * 1024;

#[derive(Debug)]
struct RunningPluginService {
    child: Child,
    port: u16,
    token: String,
    bin_path: PathBuf,
    idle_timeout: Duration,
    last_active: Instant,
}

impl RunningPluginService {
    fn is_alive(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(None))
    }

    fn terminate(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Drop for RunningPluginService {
    fn drop(&mut self) {
        self.terminate();
    }
}

/// Manages lazily spawned plugin loopback HTTP services for one `anix-web` / `daemon` instance.
#[derive(Debug, Default)]
pub struct PluginServiceManager {
    running: Mutex<HashMap<String, RunningPluginService>>,
}

impl PluginServiceManager {
    pub fn new() -> Self {
        Self::default()
    }

    /// Stop a single running plugin service (e.g. when permissions are fully revoked).
    pub fn stop_plugin(&self, plugin_id: &str) {
        if let Ok(mut map) = self.running.lock()
            && let Some(mut svc) = map.remove(plugin_id)
        {
            svc.terminate();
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
        let idle_timeout = Duration::from_secs(svc_spec.idle_timeout_secs);

        // Fast path: already running with the same binary path.
        {
            let mut map = self
                .running
                .lock()
                .map_err(|_| "plugin service lock poisoned".to_owned())?;
            if let Some(existing) = map.get_mut(&plugin.manifest.id) {
                if existing.bin_path == bin_path && existing.is_alive() {
                    existing.last_active = Instant::now();
                    existing.idle_timeout = idle_timeout;
                    return Ok((existing.port, existing.token.clone()));
                }
                if let Some(mut old) = map.remove(&plugin.manifest.id) {
                    old.terminate();
                }
            }
        }

        let spawned = spawn_plugin_service_process(plugin, &bin_path, &svc_spec.args, idle_timeout)?;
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

    Ok(RunningPluginService {
        child,
        port,
        token,
        bin_path: bin_path.to_path_buf(),
        idle_timeout,
        last_active: Instant::now(),
    })
}

pub(super) struct PluginProxyTarget<'a> {
    pub port: u16,
    pub secret_token: &'a str,
    pub granted_scopes: &'a [String],
    pub caller_id: &'a str,
}

/// Forward an authenticated HTTP request to a running local plugin service over loopback HTTP/1.1.
pub(super) async fn proxy_http_to_plugin_service(
    target: PluginProxyTarget<'_>,
    method: hyper::Method,
    subpath: &str,
    query: Option<&str>,
    src_headers: &HeaderMap,
    body: Body,
) -> Response {
    let PluginProxyTarget {
        port,
        secret_token,
        granted_scopes,
        caller_id,
    } = target;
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

    let addr = format!("127.0.0.1:{port}");
    let tcp = match tokio::time::timeout(
        Duration::from_secs(5),
        tokio::net::TcpStream::connect(&addr),
    )
    .await
    {
        Ok(Ok(s)) => s,
        Ok(Err(e)) => {
            return (
                StatusCode::BAD_GATEWAY,
                format!("plugin service loopback connect failed: {e}"),
            )
                .into_response();
        }
        Err(_) => {
            return (
                StatusCode::GATEWAY_TIMEOUT,
                "timed out connecting to plugin service",
            )
                .into_response();
        }
    };
    let _ = tcp.set_nodelay(true);
    let io = hyper_util::rt::TokioIo::new(tcp);
    let (mut sender, conn) = match hyper::client::conn::http1::handshake(io).await {
        Ok(pair) => pair,
        Err(e) => {
            return (
                StatusCode::BAD_GATEWAY,
                format!("plugin service HTTP handshake failed: {e}"),
            )
                .into_response();
        }
    };
    tokio::spawn(async move {
        let _ = conn.await;
    });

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
        if let Ok(hv) = HeaderValue::from_str(secret_token) {
            hdrs.insert(HeaderName::from_static("x-anix-plugin-token"), hv);
        }
        if let Ok(hv) = HeaderValue::from_str(&granted_scopes.join(",")) {
            hdrs.insert(HeaderName::from_static("x-anix-plugin-scopes"), hv);
        }
        if let Ok(hv) = HeaderValue::from_str(caller_id) {
            hdrs.insert(HeaderName::from_static("x-anix-caller"), hv);
        }
        hdrs.insert(header::CONNECTION, HeaderValue::from_static("close"));
    }

    let Ok(out_req) = req_builder.body(Body::from(body_bytes)) else {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            "failed building plugin service request",
        )
            .into_response();
    };

    match tokio::time::timeout(Duration::from_secs(20), sender.send_request(out_req)).await {
        Ok(Ok(resp)) => {
            let (mut resp_parts, resp_body) = resp.into_parts();
            resp_parts
                .headers
                .retain(|name, _| !is_hop_by_hop_hdr(name));
            Response::from_parts(resp_parts, Body::new(resp_body))
        }
        Ok(Err(e)) => (
            StatusCode::BAD_GATEWAY,
            format!("plugin service request failed: {e}"),
        )
            .into_response(),
        Err(_) => (
            StatusCode::GATEWAY_TIMEOUT,
            "plugin service request timed out",
        )
            .into_response(),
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

        mgr.stop_plugin("echo-svc");
        let _ = std::fs::remove_dir_all(&root);
    }
}
