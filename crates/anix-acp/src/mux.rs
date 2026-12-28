//! Shared per-profile ACP process multiplexer (`AcpMuxPool`).
//!
//! Instead of spawning a separate 250–350 MB external CLI process (`agy acp --stdio`,
//! `codex-acp` + `codex app-server`) for every open session, `anix-agent daemon` hosts one
//! [`AcpMuxPool`]. Each multiplexed profile (e.g. `agy`, `codex`) runs at most ONE shared
//! upstream ACP server process and exposes a local IPC socket (`acp-mux-<profile>.sock` on Unix;
//! authenticated loopback TCP descriptor on Windows).
//!
//! Each session's lightweight `anix-acp bridge --mux-sock <path>` connects to that socket and
//! speaks standard ACP JSON-RPC 2.0 NDJSON transparently:
//! - `initialize` is answered instantly from the cached upstream `initialize` result.
//! - Client requests (`session/new`, `session/load`, `session/prompt`, `session/set_*`) have
//!   their JSON-RPC `id` rewritten onto the shared upstream and responses routed back solely to
//!   the originating client.
//! - `session/update` notifications and server->client requests (`session/request_permission`,
//!   `elicitation/create`, `fs/*`, `terminal/*`) are routed strictly by `params.sessionId` to the
//!   owning client.
//! - Client disconnect cancels only that client's in-flight prompts without disturbing sibling
//!   sessions; when all clients disconnect for the idle sleep timeout, the shared upstream child
//!   is terminated cleanly to reclaim memory.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{self, BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use uuid::Uuid;

use crate::profiles;

const INIT_TIMEOUT: Duration = Duration::from_secs(30);
const SESSION_CLOSE_TIMEOUT: Duration = Duration::from_secs(2);
const REAPER_INTERVAL: Duration = Duration::from_secs(5);

#[cfg(unix)]
pub(crate) type MuxStream = std::os::unix::net::UnixStream;
#[cfg(not(unix))]
pub(crate) type MuxStream = std::net::TcpStream;

#[cfg(unix)]
enum MuxListener {
    Unix(std::os::unix::net::UnixListener),
}

#[cfg(not(unix))]
enum MuxListener {
    Tcp(std::net::TcpListener, String),
}

/// Connect an `anix-acp bridge` client to a running [`AcpMuxPool`] endpoint.
pub(crate) fn connect_mux_stream(ipc_path: &Path) -> io::Result<MuxStream> {
    workbench_proto::connect_authenticated_local_stream(ipc_path)
}

/// Protocol-level control method sent over a mux IPC socket to force-kill and evict a
/// poisoned shared upstream ACP process so the next connection starts fresh.
pub const MUX_RECYCLE_UPSTREAM_METHOD: &str = "_anix/recycle_upstream";

/// Send a one-shot `_anix/recycle_upstream` control request to a running [`AcpMuxPool`]
/// endpoint, returning `Ok(true)` if an active upstream process was killed & evicted.
pub fn request_mux_recycle(ipc_path: &Path, timeout: Duration) -> Result<bool, String> {
    let mut stream = connect_mux_stream(ipc_path)
        .map_err(|e| format!("failed connecting to ACP mux `{}`: {e}", ipc_path.display()))?;
    let _ = stream.set_read_timeout(Some(timeout));
    let _ = stream.set_write_timeout(Some(timeout));
    let req = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": MUX_RECYCLE_UPSTREAM_METHOD,
        "params": {},
    });
    let line = format!("{req}\n");
    stream
        .write_all(line.as_bytes())
        .and_then(|()| stream.flush())
        .map_err(|e| format!("failed sending {MUX_RECYCLE_UPSTREAM_METHOD}: {e}"))?;
    let mut reader = BufReader::new(stream);
    let mut resp_line = String::new();
    let n = reader
        .read_line(&mut resp_line)
        .map_err(|e| format!("failed reading {MUX_RECYCLE_UPSTREAM_METHOD} response: {e}"))?;
    if n == 0 {
        return Err(format!(
            "ACP mux closed connection before answering {MUX_RECYCLE_UPSTREAM_METHOD}"
        ));
    }
    let val: Value = serde_json::from_str(resp_line.trim())
        .map_err(|e| format!("invalid {MUX_RECYCLE_UPSTREAM_METHOD} JSON response: {e}"))?;
    if let Some(err) = val.get("error") {
        return Err(format!("{MUX_RECYCLE_UPSTREAM_METHOD} error: {err}"));
    }
    Ok(val
        .get("result")
        .and_then(|r| r.get("recycled"))
        .and_then(Value::as_bool)
        .unwrap_or(false))
}

fn bind_mux_listener(endpoint: &Path) -> io::Result<MuxListener> {
    if let Some(parent) = endpoint.parent() {
        fs::create_dir_all(parent)?;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::remove_file(endpoint);
        let listener = std::os::unix::net::UnixListener::bind(endpoint)?;
        let _ = fs::set_permissions(endpoint, fs::Permissions::from_mode(0o600));
        listener.set_nonblocking(true)?;
        Ok(MuxListener::Unix(listener))
    }
    #[cfg(not(unix))]
    {
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0))?;
        let addr = listener.local_addr()?;
        listener.set_nonblocking(true)?;
        let token = Uuid::new_v4().simple().to_string();
        let tmp = endpoint.with_extension(format!("mux.tmp.{}", std::process::id()));
        fs::write(&tmp, format!("{addr} {token}\n"))?;
        let _ = fs::remove_file(endpoint);
        fs::rename(&tmp, endpoint)?;
        Ok(MuxListener::Tcp(listener, token))
    }
}

fn accept_mux_stream(listener: &MuxListener) -> io::Result<Option<MuxStream>> {
    #[cfg(unix)]
    {
        let MuxListener::Unix(l) = listener;
        match l.accept() {
            Ok((stream, _)) => {
                stream.set_nonblocking(false)?;
                Ok(Some(stream))
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => Ok(None),
            Err(e) => Err(e),
        }
    }
    #[cfg(not(unix))]
    {
        let MuxListener::Tcp(l, expected_token) = listener;
        match l.accept() {
            Ok((mut stream, _)) => {
                stream.set_nonblocking(false)?;
                let _ = stream.set_nodelay(true);
                let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                if !workbench_proto::verify_loopback_auth_line(&mut stream, expected_token) {
                    return Ok(None);
                }
                let _ = stream.set_read_timeout(None);
                Ok(Some(stream))
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => Ok(None),
            Err(e) => Err(e),
        }
    }
}

/// Global opt-out knob (`ANIX_ACP_MULTIPLEX=0` forces isolated per-session ACP processes).
pub fn is_multiplex_env_enabled() -> bool {
    !matches!(
        std::env::var("ANIX_ACP_MULTIPLEX")
            .ok()
            .as_deref()
            .map(str::trim),
        Some("0" | "false" | "off" | "no")
    )
}

fn default_idle_sleep() -> Option<Duration> {
    let secs = std::env::var("ANIX_ACP_IDLE_SLEEP_SECS")
        .ok()
        .and_then(|s| s.trim().parse::<u64>().ok())
        .unwrap_or(600);
    (secs > 0).then(|| Duration::from_secs(secs))
}

struct UpstreamSpec {
    profile: String,
    command: String,
    args: Vec<String>,
    cwd: PathBuf,
    idle_sleep: Option<Duration>,
}

struct UpstreamHandle {
    child: Child,
    stdin_tx: mpsc::Sender<String>,
    generation: u64,
}

enum PendingTarget {
    Client {
        client_id: u64,
        orig_id: Value,
        method: String,
        session_id: Option<String>,
        prev_owner: Option<u64>,
        was_loaded: bool,
    },
    InternalInit {
        tx: mpsc::SyncSender<Value>,
    },
    InternalClose {
        session_id: String,
        tx: Option<mpsc::SyncSender<Value>>,
    },
    InternalFork {
        tx: mpsc::SyncSender<Value>,
    },
}

struct MuxState {
    upstream: Option<UpstreamHandle>,
    upstream_gen: u64,
    init_result: Option<Value>,
    clients: HashMap<u64, mpsc::Sender<String>>,
    session_owner: HashMap<String, u64>,
    loaded_sessions: HashSet<String>,
    pending_c2u: HashMap<u64, PendingTarget>,
    pending_u2c: HashMap<(u64, u64), Value>,
    next_client_id: u64,
    next_upstream_id: u64,
    next_local_id: u64,
    last_zero_clients_at: Option<Instant>,
}

impl MuxState {
    fn new() -> Self {
        Self {
            upstream: None,
            upstream_gen: 0,
            init_result: None,
            clients: HashMap::new(),
            session_owner: HashMap::new(),
            loaded_sessions: HashSet::new(),
            pending_c2u: HashMap::new(),
            pending_u2c: HashMap::new(),
            next_client_id: 1,
            next_upstream_id: 1,
            next_local_id: 1,
            last_zero_clients_at: None,
        }
    }

    fn kill_upstream(&mut self) {
        if let Some(mut up) = self.upstream.take() {
            drop(up.stdin_tx);
            let deadline = Instant::now() + Duration::from_secs(2);
            let mut exited = false;
            while Instant::now() < deadline {
                if let Ok(Some(_)) = up.child.try_wait() {
                    exited = true;
                    break;
                }
                thread::sleep(Duration::from_millis(25));
            }
            if exited {
                #[cfg(unix)]
                {
                    let pgid = up.child.id() as libc::pid_t;
                    if pgid > 0 {
                        // Ensure any straggler grandchildren (e.g. MCP servers / app-servers) exit.
                        unsafe {
                            libc::killpg(pgid, libc::SIGKILL);
                        }
                    }
                }
            } else {
                crate::client::kill_child_tree(&mut up.child);
            }
        }
        self.init_result = None;
        self.session_owner.clear();
        self.loaded_sessions.clear();
        self.pending_c2u.clear();
        self.pending_u2c.clear();
        self.last_zero_clients_at = None;
    }
}

struct MuxServer {
    endpoint: PathBuf,
    spec: Arc<UpstreamSpec>,
    init_lock: Arc<Mutex<()>>,
    state: Arc<Mutex<MuxState>>,
    shutdown: Arc<AtomicBool>,
}

impl MuxServer {
    fn start(endpoint: PathBuf, spec: UpstreamSpec) -> Result<Arc<Self>, String> {
        let listener = bind_mux_listener(&endpoint)
            .map_err(|e| format!("failed binding ACP mux `{}`: {e}", endpoint.display()))?;
        let server = Arc::new(Self {
            endpoint,
            spec: Arc::new(spec),
            init_lock: Arc::new(Mutex::new(())),
            state: Arc::new(Mutex::new(MuxState::new())),
            shutdown: Arc::new(AtomicBool::new(false)),
        });

        // Accept loop
        let srv_accept = Arc::clone(&server);
        thread::Builder::new()
            .name(format!("acp-mux-{}", srv_accept.spec.profile))
            .spawn(move || {
                while !srv_accept.shutdown.load(Ordering::Acquire) {
                    match accept_mux_stream(&listener) {
                        Ok(Some(stream)) => {
                            let srv = Arc::clone(&srv_accept);
                            thread::spawn(move || srv.handle_client(stream));
                        }
                        Ok(None) => thread::sleep(Duration::from_millis(15)),
                        Err(_) => thread::sleep(Duration::from_millis(50)),
                    }
                }
            })
            .map_err(|e| format!("failed spawning ACP mux accept thread: {e}"))?;

        // Idle upstream reaper
        let srv_reap = Arc::clone(&server);
        thread::Builder::new()
            .name(format!("acp-mux-reap-{}", srv_reap.spec.profile))
            .spawn(move || {
                while !srv_reap.shutdown.load(Ordering::Acquire) {
                    thread::sleep(REAPER_INTERVAL);
                    if srv_reap.shutdown.load(Ordering::Acquire) {
                        break;
                    }
                    let Some(max_idle) = srv_reap.spec.idle_sleep else {
                        continue;
                    };
                    let mut st = srv_reap.state.lock().unwrap();
                    if st.clients.is_empty()
                        && st.upstream.is_some()
                        && let Some(since) = st.last_zero_clients_at
                        && since.elapsed() >= max_idle
                    {
                        st.kill_upstream();
                    }
                }
            })
            .map_err(|e| format!("failed spawning ACP mux reaper thread: {e}"))?;

        Ok(server)
    }

    fn ensure_upstream_initialized(&self, init_params: &Value) -> Result<Value, String> {
        let _guard = self.init_lock.lock().unwrap();

        // Fast path: already initialized and upstream alive.
        {
            let mut st = self.state.lock().unwrap();
            let alive = st
                .upstream
                .as_mut()
                .is_some_and(|u| matches!(u.child.try_wait(), Ok(None)));
            if alive && let Some(ref cached) = st.init_result {
                return Ok(cached.clone());
            }
            if !alive && st.upstream.is_some() {
                st.kill_upstream();
            }
        }

        // Spawn shared upstream ACP server process (resolve via `$PATH`/`PATHEXT` so Windows
        // `.cmd`/`.bat` shims like `codex-acp.cmd` execute cleanly instead of failing `NotFound`).
        let canonical_cwd =
            fs::canonicalize(&self.spec.cwd).unwrap_or_else(|_| self.spec.cwd.clone());
        let resolved_program = crate::profiles::resolve_command_on_path(&self.spec.command);
        let mut cmd = match resolved_program {
            Some(ref path) => Command::new(path),
            None => Command::new(&self.spec.command),
        };
        cmd.args(&self.spec.args)
            .current_dir(&canonical_cwd)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        crate::client::configure_child_process_group(&mut cmd);
        let mut child = cmd
            .spawn()
            .map_err(|e| format!("failed spawning shared ACP `{}`: {e}", self.spec.command))?;

        let mut child_stdin = child
            .stdin
            .take()
            .ok_or_else(|| "shared ACP stdin unavailable".to_owned())?;
        let child_stdout = child
            .stdout
            .take()
            .ok_or_else(|| "shared ACP stdout unavailable".to_owned())?;
        if let Some(stderr) = child.stderr.take() {
            thread::spawn(move || {
                let reader = BufReader::new(stderr);
                for _ in reader.lines() {}
            });
        }

        let (stdin_tx, stdin_rx) = mpsc::channel::<String>();
        thread::Builder::new()
            .name(format!("acp-mux-in-{}", self.spec.profile))
            .spawn(move || {
                while let Ok(line) = stdin_rx.recv() {
                    if child_stdin.write_all(line.as_bytes()).is_err()
                        || child_stdin.flush().is_err()
                    {
                        break;
                    }
                }
            })
            .map_err(|e| format!("failed spawning shared ACP stdin writer: {e}"))?;

        let (init_tx, init_rx) = mpsc::sync_channel::<Value>(1);
        let (init_req_id, generation) = {
            let mut st = self.state.lock().unwrap();
            st.upstream_gen += 1;
            let current_gen = st.upstream_gen;
            st.upstream = Some(UpstreamHandle {
                child,
                stdin_tx: stdin_tx.clone(),
                generation: current_gen,
            });
            let rid = st.next_upstream_id;
            st.next_upstream_id += 1;
            st.pending_c2u
                .insert(rid, PendingTarget::InternalInit { tx: init_tx });
            (rid, current_gen)
        };

        // Start upstream stdout router thread.
        let state_reader = Arc::clone(&self.state);
        let prof_name = self.spec.profile.clone();
        thread::Builder::new()
            .name(format!("acp-mux-out-{prof_name}"))
            .spawn(move || {
                let reader = BufReader::new(child_stdout);
                for raw in reader.lines() {
                    let Ok(line) = raw else {
                        break;
                    };
                    let trimmed = line.trim();
                    if trimmed.is_empty() {
                        continue;
                    }
                    let Ok(msg) = serde_json::from_str::<Value>(trimmed) else {
                        continue;
                    };
                    route_upstream_message(&state_reader, msg);
                }
                handle_upstream_eof(&state_reader, generation);
            })
            .map_err(|e| format!("failed spawning shared ACP stdout reader: {e}"))?;

        // Send `initialize` request to upstream. Always advertise interactive `elicitation` on
        // the shared upstream so a delegated subagent connecting first (`--no-elicitation`) never
        // disables elicitation for human sessions sharing the pool; subagents cancel elicitation
        // locally inside `AcpProcess::set_disable_elicitation(true)`.
        let mut effective_init_params = init_params.clone();
        if let Some(obj) = effective_init_params.as_object_mut() {
            let caps = obj.entry("clientCapabilities").or_insert_with(|| json!({}));
            if let Some(caps_obj) = caps.as_object_mut() {
                caps_obj
                    .entry("elicitation")
                    .or_insert_with(|| json!({ "form": {}, "url": {} }));
            }
        }
        let init_frame = json!({
            "jsonrpc": "2.0",
            "id": init_req_id,
            "method": "initialize",
            "params": effective_init_params,
        });
        let encoded = format!("{init_frame}\n");
        if stdin_tx.send(encoded).is_err() {
            let mut st = self.state.lock().unwrap();
            st.kill_upstream();
            return Err("failed writing initialize to shared ACP process".to_owned());
        }

        match init_rx.recv_timeout(INIT_TIMEOUT) {
            Ok(resp) => {
                if let Some(result) = resp.get("result").cloned() {
                    let mut st = self.state.lock().unwrap();
                    st.init_result = Some(result.clone());
                    Ok(result)
                } else {
                    let err_msg = resp
                        .get("error")
                        .map(|e| e.to_string())
                        .unwrap_or_else(|| "shared ACP initialize failed".to_owned());
                    let mut st = self.state.lock().unwrap();
                    st.kill_upstream();
                    Err(err_msg)
                }
            }
            Err(_) => {
                let mut st = self.state.lock().unwrap();
                st.kill_upstream();
                Err(format!(
                    "shared ACP `{}` timed out during initialize ({}s)",
                    self.spec.command,
                    INIT_TIMEOUT.as_secs()
                ))
            }
        }
    }

    fn handle_client(&self, stream: MuxStream) {
        let Ok(mut writer_stream) = stream.try_clone() else {
            return;
        };
        let (client_tx, client_rx) = mpsc::channel::<String>();
        let client_id = {
            let mut st = self.state.lock().unwrap();
            let id = st.next_client_id;
            st.next_client_id += 1;
            st.clients.insert(id, client_tx.clone());
            st.last_zero_clients_at = None;
            id
        };

        // Per-client writer thread.
        thread::spawn(move || {
            while let Ok(line) = client_rx.recv() {
                if line.is_empty()
                    || writer_stream.write_all(line.as_bytes()).is_err()
                    || writer_stream.flush().is_err()
                {
                    break;
                }
            }
            let _ = writer_stream.shutdown(std::net::Shutdown::Both);
        });

        let reader = BufReader::new(stream);
        for raw in reader.lines() {
            let Ok(line) = raw else {
                break;
            };
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let Ok(mut msg) = serde_json::from_str::<Value>(trimmed) else {
                continue;
            };
            if !self.handle_client_message(client_id, &client_tx, &mut msg) {
                break;
            }
        }

        self.cleanup_client(client_id);
    }

    fn handle_client_message(
        &self,
        client_id: u64,
        client_tx: &mpsc::Sender<String>,
        msg: &mut Value,
    ) -> bool {
        let method = msg.get("method").and_then(Value::as_str).map(str::to_owned);
        let id = msg.get("id").cloned();

        // 1. Intercept `initialize` — served from cached result or spawns shared upstream once.
        if method.as_deref() == Some("initialize") {
            let orig_id = id.unwrap_or(Value::Null);
            let params = msg.get("params").cloned().unwrap_or_else(|| json!({}));
            let reply = match self.ensure_upstream_initialized(&params) {
                Ok(result) => json!({
                    "jsonrpc": "2.0",
                    "id": orig_id,
                    "result": result,
                }),
                Err(err) => json!({
                    "jsonrpc": "2.0",
                    "id": orig_id,
                    "error": { "code": -32000, "message": err },
                }),
            };
            return client_tx.send(format!("{reply}\n")).is_ok();
        }

        // 1b. Intercept `_anix/recycle_upstream` — immediately terminate & evict a poisoned
        //     shared upstream ACP process so the next `initialize` spawns a fresh clean one.
        if method.as_deref() == Some(MUX_RECYCLE_UPSTREAM_METHOD) {
            let orig_id = id.unwrap_or(Value::Null);
            let (recycled, prev_pid) = self.recycle_upstream_except(Some(client_id));
            let reply = json!({
                "jsonrpc": "2.0",
                "id": orig_id,
                "result": {
                    "recycled": recycled,
                    "previous_pid": prev_pid,
                },
            });
            return client_tx.send(format!("{reply}\n")).is_ok();
        }

        // 2. Client -> Upstream JSON-RPC request (has `method` and `id`).
        if let (Some(method_name), Some(orig_id)) = (method.clone(), id.clone()) {
            let req_sid = extract_session_id(msg);
            let mut st = self.state.lock().unwrap();
            let Some(ref up) = st.upstream else {
                let reply = json!({
                    "jsonrpc": "2.0",
                    "id": orig_id,
                    "error": { "code": -32000, "message": "shared ACP upstream not initialized" },
                });
                return client_tx.send(format!("{reply}\n")).is_ok();
            };
            let stdin_tx = up.stdin_tx.clone();
            let is_attach_op = method_name == "session/load" || method_name == "session/resume";
            if is_attach_op
                && let Some(ref sid) = req_sid
                && let Some(&existing_owner) = st.session_owner.get(sid)
                && existing_owner != client_id
                && st.clients.contains_key(&existing_owner)
            {
                drop(st);
                let reply = json!({
                    "jsonrpc": "2.0",
                    "id": orig_id,
                    "error": {
                        "code": -32000,
                        "message": format!("ACP session `{sid}` is already owned by another active client")
                    },
                });
                return client_tx.send(format!("{reply}\n")).is_ok();
            }
            // Pre-register ownership on `session/load` / `session/prompt` so replay updates and
            // side-channel callbacks arriving before the RPC response route to this client.
            // Preserve prior ownership so a failed load/resume rolls back cleanly.
            let (prev_owner, was_loaded) = if let Some(ref sid) = req_sid {
                let prev = st.session_owner.insert(sid.clone(), client_id);
                let loaded_before = st.loaded_sessions.contains(sid);
                if is_attach_op {
                    st.loaded_sessions.insert(sid.clone());
                }
                (prev, loaded_before)
            } else {
                (None, false)
            };
            let upstream_id = st.next_upstream_id;
            st.next_upstream_id += 1;
            st.pending_c2u.insert(
                upstream_id,
                PendingTarget::Client {
                    client_id,
                    orig_id,
                    method: method_name,
                    session_id: req_sid,
                    prev_owner,
                    was_loaded,
                },
            );
            drop(st);

            if let Some(obj) = msg.as_object_mut() {
                obj.insert("id".to_owned(), Value::from(upstream_id));
            }
            return stdin_tx.send(format!("{msg}\n")).is_ok();
        }

        // 3. Client -> Upstream notification (has `method`, no `id`, e.g. `session/cancel`).
        if method.is_some() {
            let stdin_tx = {
                let st = self.state.lock().unwrap();
                st.upstream.as_ref().map(|u| u.stdin_tx.clone())
            };
            if let Some(tx) = stdin_tx {
                let _ = tx.send(format!("{msg}\n"));
            }
            return true;
        }

        // 4. Client -> Upstream response (has `id`, no `method`, replying to a server->client RPC).
        if let Some(local_id_val) = id
            && let Some(local_id) = local_id_val.as_u64()
        {
            let (orig_server_id, stdin_tx) = {
                let mut st = self.state.lock().unwrap();
                let orig = st.pending_u2c.remove(&(client_id, local_id));
                let tx = st.upstream.as_ref().map(|u| u.stdin_tx.clone());
                (orig, tx)
            };
            if let (Some(orig_sid), Some(tx)) = (orig_server_id, stdin_tx) {
                if let Some(obj) = msg.as_object_mut() {
                    obj.insert("id".to_owned(), orig_sid);
                }
                let _ = tx.send(format!("{msg}\n"));
            }
        }

        true
    }

    fn cleanup_client(&self, client_id: u64) {
        let (stdin_tx, cancel_sids, close_reqs, abort_server_ids) = {
            let mut st = self.state.lock().unwrap();
            st.clients.remove(&client_id);
            let owned_sids: Vec<String> = st
                .session_owner
                .iter()
                .filter(|(_, owner)| **owner == client_id)
                .map(|(sid, _)| sid.clone())
                .collect();
            st.session_owner.retain(|_, owner| *owner != client_id);

            let mut cancel_sids = Vec::new();
            st.pending_c2u.retain(|_, target| match target {
                PendingTarget::Client {
                    client_id: cid,
                    method,
                    session_id,
                    ..
                } if *cid == client_id => {
                    if method == "session/prompt"
                        && let Some(sid) = session_id
                    {
                        cancel_sids.push(sid.clone());
                    }
                    false
                }
                _ => true,
            });

            let mut abort_server_ids = Vec::new();
            st.pending_u2c.retain(|(cid, _), orig_id| {
                if *cid == client_id {
                    abort_server_ids.push(orig_id.clone());
                    false
                } else {
                    true
                }
            });

            if st.clients.is_empty() {
                st.last_zero_clients_at = Some(Instant::now());
            }
            let supports_close = upstream_supports_session_close(st.init_result.as_ref());
            let tx = st.upstream.as_ref().map(|u| u.stdin_tx.clone());
            let mut close_reqs = Vec::new();
            if tx.is_some() && supports_close {
                for sid in owned_sids {
                    if st.loaded_sessions.contains(&sid) {
                        let req_id = st.next_upstream_id;
                        st.next_upstream_id += 1;
                        st.pending_c2u.insert(
                            req_id,
                            PendingTarget::InternalClose {
                                session_id: sid.clone(),
                                tx: None,
                            },
                        );
                        close_reqs.push((req_id, sid));
                    }
                }
            }
            (tx, cancel_sids, close_reqs, abort_server_ids)
        };

        if let Some(tx) = stdin_tx {
            for orig_id in abort_server_ids {
                let err_resp = json!({
                    "jsonrpc": "2.0",
                    "id": orig_id,
                    "error": { "code": -32000, "message": "ACP session client disconnected" },
                });
                let _ = tx.send(format!("{err_resp}\n"));
            }
            for sid in cancel_sids {
                let cancel_notif = json!({
                    "jsonrpc": "2.0",
                    "method": "session/cancel",
                    "params": { "sessionId": sid },
                });
                let _ = tx.send(format!("{cancel_notif}\n"));
            }
            for (req_id, sid) in close_reqs {
                let close_req = json!({
                    "jsonrpc": "2.0",
                    "id": req_id,
                    "method": "session/close",
                    "params": { "sessionId": sid },
                });
                let _ = tx.send(format!("{close_req}\n"));
            }
        }
    }

    /// Synchronously send `session/close` for `session_id` if this mux's upstream currently holds
    /// it loaded and advertises `sessionCapabilities.close`, ensuring cross-pool handoffs (e.g.
    /// `agy` <-> `agy-yolo`) never race against an active write handle lock.
    fn close_session_sync(&self, session_id: &str, timeout: Duration) {
        let pending = {
            let mut st = self.state.lock().unwrap();
            let has_session = st.loaded_sessions.contains(session_id)
                || st.session_owner.contains_key(session_id);
            if !has_session || !upstream_supports_session_close(st.init_result.as_ref()) {
                return;
            }
            let Some(stdin_tx) = st.upstream.as_ref().map(|u| u.stdin_tx.clone()) else {
                return;
            };
            st.session_owner.remove(session_id);
            let req_id = st.next_upstream_id;
            st.next_upstream_id += 1;
            let (tx, rx) = mpsc::sync_channel::<Value>(1);
            st.pending_c2u.insert(
                req_id,
                PendingTarget::InternalClose {
                    session_id: session_id.to_owned(),
                    tx: Some(tx),
                },
            );
            (stdin_tx, req_id, rx)
        };

        let (stdin_tx, req_id, rx) = pending;
        let close_req = json!({
            "jsonrpc": "2.0",
            "id": req_id,
            "method": "session/close",
            "params": { "sessionId": session_id },
        });
        if stdin_tx.send(format!("{close_req}\n")).is_ok() {
            let _ = rx.recv_timeout(timeout);
        }
        let mut st = self.state.lock().unwrap();
        st.loaded_sessions.remove(session_id);
    }

    /// Synchronously invoke `session/fork` on the shared upstream without disturbing ownership
    /// of the source session, returning the newly forked ACP session ID.
    fn fork_session_sync(
        &self,
        source_session_id: &str,
        cwd: &Path,
        timeout: Duration,
    ) -> Result<String, String> {
        let default_init_params = json!({
            "protocolVersion": 1,
            "clientCapabilities": {
                "fs": { "readTextFile": true, "writeTextFile": false },
                "terminal": false,
            },
            "clientInfo": {
                "name": "anix-acp-mux",
                "title": "Anix ACP Multiplexer",
                "version": env!("CARGO_PKG_VERSION"),
            },
        });
        let init_result = self.ensure_upstream_initialized(&default_init_params)?;
        if !upstream_supports_session_fork(Some(&init_result)) {
            return Err(format!(
                "ACP backend `{}` does not advertise `sessionCapabilities.fork`",
                self.spec.profile
            ));
        }
        let canonical_cwd = fs::canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf());
        let (stdin_tx, req_id, rx) = {
            let mut st = self.state.lock().unwrap();
            let Some(stdin_tx) = st.upstream.as_ref().map(|u| u.stdin_tx.clone()) else {
                return Err("shared ACP upstream is not running".to_owned());
            };
            let req_id = st.next_upstream_id;
            st.next_upstream_id += 1;
            let (tx, rx) = mpsc::sync_channel::<Value>(1);
            st.pending_c2u
                .insert(req_id, PendingTarget::InternalFork { tx });
            (stdin_tx, req_id, rx)
        };

        let fork_req = json!({
            "jsonrpc": "2.0",
            "id": req_id,
            "method": "session/fork",
            "params": {
                "sessionId": source_session_id,
                "cwd": canonical_cwd.display().to_string(),
                "mcpServers": [],
            },
        });
        stdin_tx
            .send(format!("{fork_req}\n"))
            .map_err(|_| "failed sending session/fork to shared ACP upstream".to_owned())?;
        let resp = rx.recv_timeout(timeout).map_err(|_| {
            let mut st = self.state.lock().unwrap();
            st.pending_c2u.remove(&req_id);
            "timed out waiting for ACP session/fork response".to_owned()
        })?;
        if let Some(err) = resp.get("error") {
            let msg = err
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("ACP session/fork failed");
            return Err(format!("ACP session/fork error: {msg}"));
        }
        let new_sid = resp
            .get("result")
            .and_then(|r| r.get("sessionId").or_else(|| r.get("session_id")))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| "ACP session/fork returned empty sessionId".to_owned())?
            .to_owned();
        // Release the newly created handle if supported so the forked session's bridge attaches cleanly.
        self.close_session_sync(&new_sid, SESSION_CLOSE_TIMEOUT);
        Ok(new_sid)
    }

    /// Kill and evict the shared upstream process, clearing `init_result`, `loaded_sessions`,
    /// and `session_owner`, and disconnecting sibling clients (keeping `keep_client_id` alive
    /// if provided so it receives its JSON-RPC reply cleanly).
    fn recycle_upstream_except(&self, keep_client_id: Option<u64>) -> (bool, Option<u32>) {
        let _guard = self.init_lock.lock().unwrap_or_else(|e| e.into_inner());
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let prev_pid = st.upstream.as_ref().map(|u| u.child.id());
        let had_upstream = prev_pid.is_some();
        st.kill_upstream();
        let mut drop_txs = Vec::new();
        st.clients.retain(|&cid, tx| {
            if Some(cid) == keep_client_id {
                true
            } else {
                drop_txs.push(tx.clone());
                false
            }
        });
        drop(st);
        for tx in drop_txs {
            let _ = tx.send(String::new());
        }
        (had_upstream, prev_pid)
    }

    fn shutdown(&self) {
        self.shutdown.store(true, Ordering::Release);
        {
            let mut st = self.state.lock().unwrap();
            for (_, tx) in st.clients.drain() {
                let _ = tx.send(String::new());
            }
            st.kill_upstream();
        }
        let _ = fs::remove_file(&self.endpoint);
    }
}

fn upstream_supports_session_close(init_result: Option<&Value>) -> bool {
    upstream_has_session_capability(init_result, "close")
}

fn upstream_supports_session_fork(init_result: Option<&Value>) -> bool {
    upstream_has_session_capability(init_result, "fork")
}

fn upstream_has_session_capability(init_result: Option<&Value>, cap: &str) -> bool {
    let Some(res) = init_result else {
        return false;
    };
    let Some(caps) = res
        .get("agentCapabilities")
        .or_else(|| res.get("agent_capabilities"))
    else {
        return false;
    };
    caps.get("sessionCapabilities")
        .or_else(|| caps.get("session_capabilities"))
        .and_then(|sc| sc.get(cap))
        .is_some_and(|v| !v.is_null() && v.as_bool() != Some(false))
}

fn extract_session_id(msg: &Value) -> Option<String> {
    msg.get("params")
        .and_then(|p| p.get("sessionId").or_else(|| p.get("session_id")))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

fn route_upstream_message(state: &Arc<Mutex<MuxState>>, mut msg: Value) {
    let has_method = msg.get("method").and_then(Value::as_str).is_some();
    let has_id = msg.get("id").is_some();

    // 1. Upstream -> Client response (has `id`, no `method`).
    if has_id && !has_method {
        let Some(up_id) = msg.get("id").and_then(Value::as_u64) else {
            return;
        };
        let target = {
            let mut st = state.lock().unwrap();
            st.pending_c2u.remove(&up_id)
        };
        match target {
            Some(PendingTarget::InternalInit { tx }) => {
                let _ = tx.try_send(msg);
            }
            Some(PendingTarget::InternalClose { session_id, tx }) => {
                {
                    let mut st = state.lock().unwrap();
                    if !st.session_owner.contains_key(&session_id) {
                        st.loaded_sessions.remove(&session_id);
                    }
                }
                if let Some(tx) = tx {
                    let _ = tx.try_send(msg);
                }
            }
            Some(PendingTarget::InternalFork { tx }) => {
                let _ = tx.try_send(msg);
            }
            Some(PendingTarget::Client {
                client_id,
                orig_id,
                method,
                session_id,
                prev_owner,
                was_loaded,
            }) => {
                let client_tx = {
                    let mut st = state.lock().unwrap();
                    if method == "session/new"
                        || method == "session/load"
                        || method == "session/resume"
                    {
                        let resp_sid = msg
                            .get("result")
                            .and_then(|r| r.get("sessionId").or_else(|| r.get("session_id")))
                            .and_then(Value::as_str)
                            .map(str::to_owned)
                            .or_else(|| session_id.clone());
                        if let Some(sid) = resp_sid
                            && msg.get("result").is_some()
                        {
                            st.session_owner.insert(sid.clone(), client_id);
                            st.loaded_sessions.insert(sid);
                        } else if let Some(ref sid) = session_id {
                            // Roll back speculative ownership when load/resume failed.
                            if st.session_owner.get(sid).copied() == Some(client_id) {
                                if let Some(prev) = prev_owner {
                                    st.session_owner.insert(sid.clone(), prev);
                                } else {
                                    st.session_owner.remove(sid);
                                }
                            }
                            if !was_loaded {
                                st.loaded_sessions.remove(sid);
                            }
                        }
                    } else if method == "session/close"
                        && let Some(sid) = session_id
                    {
                        st.session_owner.remove(&sid);
                        st.loaded_sessions.remove(&sid);
                    }
                    st.clients.get(&client_id).cloned()
                };
                if let Some(tx) = client_tx {
                    if let Some(obj) = msg.as_object_mut() {
                        obj.insert("id".to_owned(), orig_id);
                    }
                    let _ = tx.send(format!("{msg}\n"));
                }
            }
            None => {}
        }
        return;
    }

    // 2. Upstream -> Client server request (has both `id` and `method`, e.g. `session/request_permission`).
    if has_id && has_method {
        let orig_server_id = msg.get("id").cloned().unwrap_or(Value::Null);
        let sid = extract_session_id(&msg);
        let (target_tx, local_id, fallback_stdin_tx) = {
            let mut st = state.lock().unwrap();
            let owner = sid
                .as_deref()
                .and_then(|s| st.session_owner.get(s).copied());
            if let Some(cid) = owner
                && let Some(tx) = st.clients.get(&cid).cloned()
            {
                let lid = st.next_local_id;
                st.next_local_id += 1;
                st.pending_u2c.insert((cid, lid), orig_server_id.clone());
                (Some(tx), lid, None)
            } else {
                (None, 0, st.upstream.as_ref().map(|u| u.stdin_tx.clone()))
            }
        };
        if let Some(tx) = target_tx {
            if let Some(obj) = msg.as_object_mut() {
                obj.insert("id".to_owned(), Value::from(local_id));
            }
            let _ = tx.send(format!("{msg}\n"));
        } else if let Some(stdin_tx) = fallback_stdin_tx {
            let err_resp = json!({
                "jsonrpc": "2.0",
                "id": orig_server_id,
                "error": { "code": -32000, "message": "no active ACP client owns this session" },
            });
            let _ = stdin_tx.send(format!("{err_resp}\n"));
        }
        return;
    }

    // 3. Upstream -> Client notification (has `method`, no `id`, e.g. `session/update`).
    if has_method {
        let sid = extract_session_id(&msg);
        let encoded = format!("{msg}\n");
        let targets: Vec<mpsc::Sender<String>> = {
            let st = state.lock().unwrap();
            if let Some(ref s) = sid {
                st.session_owner
                    .get(s)
                    .and_then(|cid| st.clients.get(cid).cloned())
                    .into_iter()
                    .collect()
            } else {
                st.clients.values().cloned().collect()
            }
        };
        for tx in targets {
            let _ = tx.send(encoded.clone());
        }
    }
}

fn handle_upstream_eof(state: &Arc<Mutex<MuxState>>, generation: u64) {
    let mut st = state.lock().unwrap();
    let matches_gen = st
        .upstream
        .as_ref()
        .is_some_and(|u| u.generation == generation);
    if !matches_gen {
        return;
    }
    st.kill_upstream();
    // Disconnect all attached bridges cleanly so Host reconciles state and respawns on demand.
    for (_, tx) in st.clients.drain() {
        let _ = tx.send(String::new());
    }
}

/// Live snapshot of one running shared ACP multiplexer upstream process.
#[derive(Debug, Clone)]
pub struct MuxServerProcessInfo {
    pub pool_key: String,
    pub profile: String,
    pub command: String,
    pub pid: u32,
    pub cwd: PathBuf,
    pub session_ids: Vec<String>,
    pub client_count: usize,
}

/// Multi-profile pool owned by `anix-agent daemon` (`WorkbenchEngine`).
#[derive(Debug)]
pub struct AcpMuxPool {
    runtime_dir: PathBuf,
    default_cwd: PathBuf,
    servers: Mutex<HashMap<String, Arc<MuxServer>>>,
}

impl std::fmt::Debug for MuxServer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MuxServer")
            .field("profile", &self.spec.profile)
            .field("endpoint", &self.endpoint)
            .finish()
    }
}

impl AcpMuxPool {
    pub fn new(runtime_dir: PathBuf, default_cwd: PathBuf) -> Self {
        Self {
            runtime_dir,
            default_cwd,
            servers: Mutex::new(HashMap::new()),
        }
    }

    /// Snapshot every live shared ACP upstream process currently owned by this pool, including its
    /// OS PID, profile, working directory, and attached ACP session IDs.
    pub fn active_servers_snapshot(&self) -> Vec<MuxServerProcessInfo> {
        let servers: Vec<(String, Arc<MuxServer>)> = {
            let guard = self.servers.lock().unwrap_or_else(|e| e.into_inner());
            guard
                .iter()
                .map(|(k, v)| (k.clone(), Arc::clone(v)))
                .collect()
        };
        let mut out = Vec::new();
        for (pool_key, srv) in servers {
            let st = srv.state.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(ref up) = st.upstream {
                let mut session_ids: Vec<String> = st.session_owner.keys().cloned().collect();
                session_ids.sort();
                out.push(MuxServerProcessInfo {
                    pool_key,
                    profile: srv.spec.profile.clone(),
                    command: srv.spec.command.clone(),
                    pid: up.child.id(),
                    cwd: srv.spec.cwd.clone(),
                    session_ids,
                    client_count: st.clients.len(),
                });
            }
        }
        out.sort_by(|a, b| a.pool_key.cmp(&b.pool_key));
        out
    }

    /// Return the local IPC endpoint for a multiplexed ACP profile, starting its listener lazily
    /// on first use. Returns `Ok(None)` when multiplexing is disabled for this profile (so the
    /// caller falls back to dedicated per-session spawning).
    pub fn ensure_mux_socket(&self, profile: &str) -> Result<Option<PathBuf>, String> {
        self.ensure_mux_socket_for_session(profile, None, None, None)
    }

    /// Resolve the mux pool key, effective launch profile, and optional per-pool upstream `cwd`
    /// override for a session.
    ///
    /// - When resuming an Antigravity Desktop conversation (`~/.gemini/antigravity`), routes to
    ///   `agy-antigravity` with `--app-data-dir antigravity`.
    /// - When an Antigravity (`agy`) session selects `bypassPermissions` (Turbo / no-review),
    ///   routes to a dedicated `*-yolo` mux pool launched with `--dangerously-skip-permissions` so
    ///   normal `Ask`/`Auto`/`Plan` sessions stay isolated on the standard `agy` mux.
    /// - Antigravity (`agy acp --stdio`) tracks `Active Workspaces` and `<user_rules>` (`AGENTS.md`)
    ///   process-globally across all sessions on the same server, so `agy` mux pools are further
    ///   partitioned by canonical `session_cwd` and spawned with that directory as `current_dir`.
    ///   Sibling sessions in the same project still share one `agy` process while cross-project
    ///   sessions never leak workspaces or rules into each other.
    pub fn resolve_mux_launch(
        profile: &str,
        resume_session: Option<&str>,
        mode: Option<&str>,
        session_cwd: Option<&Path>,
    ) -> Result<Option<(String, profiles::AgentProfile, Option<PathBuf>)>, String> {
        let mut spec = profiles::load_profile(profile)?;
        if !spec.multiplex {
            return Ok(None);
        }
        let mut mux_key = spec.name.clone();
        if let Some(app_dir) = profiles::detect_agy_app_data_dir_override(profile, resume_session) {
            if !spec
                .args
                .iter()
                .any(|a| a == "--app-data-dir" || a == "--app_data_dir")
            {
                spec.args.push("--app-data-dir".to_owned());
                spec.args.push(app_dir.to_owned());
            }
            mux_key = format!("{mux_key}-{app_dir}");
        }
        if workbench_proto::is_agy_bypass_mode(profile, mode) {
            if !spec
                .args
                .iter()
                .any(|a| a == "--dangerously-skip-permissions")
            {
                spec.args.push("--dangerously-skip-permissions".to_owned());
            }
            mux_key = format!("{mux_key}-yolo");
        }
        let mut upstream_cwd = None;
        if mux_profile_isolates_cwd(&spec)
            && let Some(cwd) = session_cwd.filter(|p| !p.as_os_str().is_empty())
        {
            let resolved = fs::canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf());
            let cwd_hash = fnv1a_64_hex12(&normalize_mux_cwd_key(&resolved));
            mux_key = format!("{mux_key}-{cwd_hash}");
            upstream_cwd = Some(resolved);
        }
        Ok(Some((mux_key, spec, upstream_cwd)))
    }

    /// Session-aware variant of [`Self::ensure_mux_socket`] supporting per-session mux pool routing
    /// (Antigravity Desktop data dir, per-session `agy` `--dangerously-skip-permissions` pool, and
    /// per-project `cwd` isolation for `agy`).
    pub fn ensure_mux_socket_for_session(
        &self,
        profile: &str,
        resume_session: Option<&str>,
        mode: Option<&str>,
        session_cwd: Option<&Path>,
    ) -> Result<Option<PathBuf>, String> {
        if !is_multiplex_env_enabled() {
            return Ok(None);
        }
        let effective_session_cwd = session_cwd
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(&self.default_cwd);
        let Some((mux_key, spec, upstream_cwd)) =
            Self::resolve_mux_launch(profile, resume_session, mode, Some(effective_session_cwd))?
        else {
            return Ok(None);
        };
        let spawn_cwd = upstream_cwd.as_deref().unwrap_or(&self.default_cwd);
        self.ensure_mux_for_command(
            &mux_key,
            &spec.command,
            spec.args,
            spawn_cwd,
            default_idle_sleep(),
        )
        .map(Some)
    }

    /// Release an ACP session handle across any active shared mux server that supports
    /// `session/close` (used before switching a session between `agy` and `agy-yolo` pools).
    pub fn release_session(&self, session_id: &str) {
        let sid = session_id.trim();
        if sid.is_empty() {
            return;
        }
        let servers: Vec<Arc<MuxServer>> = {
            let guard = self.servers.lock().unwrap();
            guard.values().cloned().collect()
        };
        for srv in servers {
            srv.close_session_sync(sid, SESSION_CLOSE_TIMEOUT);
        }
    }

    /// Force-kill and evict the shared upstream ACP process bound to `endpoint`, keeping the
    /// mux listener alive so the next bridge connection lazily spawns a fresh clean process.
    pub fn recycle_endpoint(&self, endpoint: &Path) -> bool {
        let srv = {
            let guard = self.servers.lock().unwrap_or_else(|e| e.into_inner());
            guard
                .values()
                .find(|s| s.endpoint == endpoint)
                .cloned()
        };
        let Some(srv) = srv else {
            return false;
        };
        let (recycled, _) = srv.recycle_upstream_except(None);
        recycled
    }

    /// Force-kill and evict the shared upstream ACP process for a session's mux pool (matching
    /// both its resolved profile/mode/cwd pool key and any mux server currently tracking
    /// `resume_session`). Returns `true` if at least one upstream process was terminated.
    pub fn recycle_for_session(
        &self,
        profile: &str,
        resume_session: Option<&str>,
        mode: Option<&str>,
        session_cwd: Option<&Path>,
    ) -> bool {
        let mut target_keys: HashSet<String> = HashSet::new();
        let effective_cwd = session_cwd
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(&self.default_cwd);
        if let Ok(Some((mux_key, _, _))) =
            Self::resolve_mux_launch(profile, resume_session, mode, Some(effective_cwd))
        {
            let safe_key: String = mux_key
                .chars()
                .map(|c| {
                    if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                        c.to_ascii_lowercase()
                    } else {
                        '_'
                    }
                })
                .collect();
            target_keys.insert(safe_key);
        }

        let clean_sid = resume_session.map(str::trim).filter(|s| !s.is_empty());
        let servers: Vec<(String, Arc<MuxServer>)> = {
            let guard = self.servers.lock().unwrap_or_else(|e| e.into_inner());
            guard
                .iter()
                .map(|(k, v)| (k.clone(), Arc::clone(v)))
                .collect()
        };

        let mut recycled_any = false;
        for (key, srv) in servers {
            let owns_sid = clean_sid.is_some_and(|sid| {
                let st = srv.state.lock().unwrap_or_else(|e| e.into_inner());
                st.loaded_sessions.contains(sid) || st.session_owner.contains_key(sid)
            });
            if target_keys.contains(&key) || owns_sid {
                let (recycled, _) = srv.recycle_upstream_except(None);
                recycled_any |= recycled;
            }
        }
        recycled_any
    }

    /// Fork an existing ACP session via `session/fork` (ACP `sessionCapabilities.fork`), using
    /// the shared mux pool when multiplexed or a short-lived dedicated ACP process otherwise.
    pub fn fork_session(
        &self,
        profile: &str,
        source_acp_session_id: &str,
        mode: Option<&str>,
        session_cwd: &Path,
        timeout: Duration,
    ) -> Result<String, String> {
        let src_sid = source_acp_session_id.trim();
        if src_sid.is_empty() {
            return Err("cannot fork ACP session without an external session ID".to_owned());
        }
        if is_multiplex_env_enabled()
            && let Some((mux_key, spec, upstream_cwd)) =
                Self::resolve_mux_launch(profile, Some(src_sid), mode, Some(session_cwd))?
        {
            let spawn_cwd = upstream_cwd.as_deref().unwrap_or(&self.default_cwd);
            let _ = self.ensure_mux_for_command(
                &mux_key,
                &spec.command,
                spec.args,
                spawn_cwd,
                default_idle_sleep(),
            )?;
            let safe_key: String = mux_key
                .chars()
                .map(|c| {
                    if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                        c.to_ascii_lowercase()
                    } else {
                        '_'
                    }
                })
                .collect();
            let srv = {
                let guard = self.servers.lock().unwrap();
                guard.get(&safe_key).cloned()
            }
            .ok_or_else(|| format!("ACP mux `{safe_key}` unavailable"))?;
            return srv.fork_session_sync(src_sid, session_cwd, timeout);
        }

        // Non-multiplexed profile (e.g. `claude`) or multiplexing disabled: run a one-shot ACP process.
        let mut spec = profiles::load_profile(profile)?;
        if let Some(app_dir) = profiles::detect_agy_app_data_dir_override(profile, Some(src_sid))
            && !spec
                .args
                .iter()
                .any(|a| a == "--app-data-dir" || a == "--app_data_dir")
        {
            spec.args.push("--app-data-dir".to_owned());
            spec.args.push(app_dir.to_owned());
        }
        let mut proc = crate::client::AcpProcess::spawn(
            &spec.command,
            &spec.args,
            session_cwd,
            crate::client::PermissionPolicy::ReadOnly,
            false,
            false,
            false,
        )?;
        let caps = acp_codec::ClientCapabilities {
            fs: acp_codec::FsCapabilities {
                read_text_file: true,
                write_text_file: false,
            },
            terminal: false,
            elicitation: None,
        };
        let init = proc.initialize(caps, timeout)?;
        let supports_fork = init
            .agent_capabilities
            .get("sessionCapabilities")
            .or_else(|| init.agent_capabilities.get("session_capabilities"))
            .and_then(|sc| sc.get("fork"))
            .is_some_and(|v| !v.is_null() && v.as_bool() != Some(false));
        if !supports_fork {
            proc.shutdown();
            return Err(format!(
                "ACP backend `{}` does not advertise `sessionCapabilities.fork`",
                spec.name
            ));
        }
        let forked = proc.fork_session(src_sid, &[], timeout);
        proc.shutdown();
        forked.map(|r| r.session_id)
    }

    /// Low-level helper to ensure a shared mux listener for an arbitrary command (used both by
    /// [`Self::ensure_mux_socket`] and automated E2E tests).
    pub fn ensure_mux_for_command(
        &self,
        key: &str,
        command: &str,
        args: Vec<String>,
        cwd: &Path,
        idle_sleep: Option<Duration>,
    ) -> Result<PathBuf, String> {
        let safe_key: String = key
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                    c.to_ascii_lowercase()
                } else {
                    '_'
                }
            })
            .collect();
        let mut guard = self.servers.lock().unwrap();
        if let Some(existing) = guard.get(&safe_key)
            && !existing.shutdown.load(Ordering::Acquire)
        {
            return Ok(existing.endpoint.clone());
        }

        let candidate = self
            .runtime_dir
            .join(format!("mux-{}-{safe_key}.sock", std::process::id()));
        #[cfg(unix)]
        let endpoint = if candidate.as_os_str().len() < 96 {
            candidate
        } else {
            PathBuf::from(format!(
                "/tmp/anix-mux-{}-{}-{safe_key}.sock",
                std::process::id(),
                &Uuid::new_v4().simple().to_string()[..6]
            ))
        };
        #[cfg(not(unix))]
        let endpoint = candidate;

        let server = MuxServer::start(
            endpoint.clone(),
            UpstreamSpec {
                profile: safe_key.clone(),
                command: command.to_owned(),
                args,
                cwd: cwd.to_path_buf(),
                idle_sleep,
            },
        )?;
        guard.insert(safe_key, server);
        Ok(endpoint)
    }

    /// Return the current upstream PID for `key` if a shared process is currently running (useful
    /// for telemetry and tests proving multiple sessions share one PID).
    pub fn upstream_pid(&self, key: &str) -> Option<u32> {
        let safe_key = key.to_ascii_lowercase();
        let guard = self.servers.lock().unwrap();
        let srv = guard.get(&safe_key)?;
        let st = srv.state.lock().unwrap();
        st.upstream.as_ref().map(|u| u.child.id())
    }

    /// Cleanly terminate all shared upstream ACP processes and remove IPC endpoints.
    pub fn shutdown(&self) {
        let servers: Vec<Arc<MuxServer>> = {
            let mut guard = self.servers.lock().unwrap();
            guard.drain().map(|(_, s)| s).collect()
        };
        for srv in servers {
            srv.shutdown();
        }
    }
}

impl Drop for AcpMuxPool {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn mux_profile_isolates_cwd(spec: &profiles::AgentProfile) -> bool {
    spec.name.eq_ignore_ascii_case("agy")
}

fn normalize_mux_cwd_key(path: &Path) -> String {
    let raw = path.to_string_lossy();
    let stripped = raw
        .strip_prefix(r"\\?\UNC\")
        .map(|rest| format!(r"\\{rest}"))
        .or_else(|| raw.strip_prefix(r"\\?\").map(str::to_owned))
        .unwrap_or_else(|| raw.into_owned());
    let mut normalized = stripped.replace('\\', "/");
    while normalized.len() > 1 && normalized.ends_with('/') {
        if normalized.len() == 3 && normalized.as_bytes()[1] == b':' {
            break;
        }
        normalized.pop();
    }
    if cfg!(windows) {
        normalized.to_ascii_lowercase()
    } else {
        normalized
    }
}

fn fnv1a_64_hex12(input: &str) -> String {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for b in input.as_bytes() {
        hash ^= u64::from(*b);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    format!("{:012x}", hash & 0x0000_ffff_ffff_ffff)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolve_mux_launch_splits_agy_bypass_and_isolates_agy_cwd() {
        let dir_a = Path::new("/tmp/anix-mux-test-alpha");
        let dir_a_slash = Path::new("/tmp/anix-mux-test-alpha/");
        let dir_b = Path::new("/tmp/anix-mux-test-beta");

        let (std_a_key, std_a_spec, std_a_cwd) =
            AcpMuxPool::resolve_mux_launch("agy", None, Some("auto"), Some(dir_a))
                .expect("resolve standard agy alpha")
                .expect("agy multiplexes");
        let (std_a_slash_key, _, _) =
            AcpMuxPool::resolve_mux_launch("agy", None, Some("auto"), Some(dir_a_slash))
                .expect("resolve standard agy alpha with slash")
                .expect("agy multiplexes");
        let (std_b_key, _, std_b_cwd) =
            AcpMuxPool::resolve_mux_launch("agy", None, Some("auto"), Some(dir_b))
                .expect("resolve standard agy beta")
                .expect("agy multiplexes");

        assert!(std_a_key.starts_with("agy-"));
        assert!(!std_a_key.starts_with("agy-yolo-"));
        assert_eq!(std_a_key, std_a_slash_key);
        assert_ne!(std_a_key, std_b_key);
        assert_eq!(std_a_cwd.as_deref(), Some(dir_a));
        assert_eq!(std_b_cwd.as_deref(), Some(dir_b));
        assert!(
            !std_a_spec
                .args
                .iter()
                .any(|a| a == "--dangerously-skip-permissions")
        );

        let (yolo_a_key, yolo_a_spec, yolo_a_cwd) = AcpMuxPool::resolve_mux_launch(
            "agy",
            None,
            Some(workbench_proto::AGY_BYPASS_MODE_ID),
            Some(dir_a),
        )
        .expect("resolve bypass agy alpha")
        .expect("agy multiplexes");
        let (yolo_b_key, _, _) = AcpMuxPool::resolve_mux_launch(
            "agy",
            None,
            Some(workbench_proto::AGY_BYPASS_MODE_ID),
            Some(dir_b),
        )
        .expect("resolve bypass agy beta")
        .expect("agy multiplexes");

        assert!(yolo_a_key.starts_with("agy-yolo-"));
        assert_ne!(yolo_a_key, yolo_b_key);
        assert_ne!(yolo_a_key, std_a_key);
        assert_eq!(yolo_a_cwd.as_deref(), Some(dir_a));
        assert!(
            yolo_a_spec
                .args
                .iter()
                .any(|a| a == "--dangerously-skip-permissions")
        );

        // Non-agy profiles stay shared across workspaces and unaffected by agy bypass routing.
        let (codex_a_key, codex_a_spec, codex_a_cwd) = AcpMuxPool::resolve_mux_launch(
            "codex",
            None,
            Some(workbench_proto::AGY_BYPASS_MODE_ID),
            Some(dir_a),
        )
        .expect("resolve codex alpha")
        .expect("codex multiplexes");
        let (codex_b_key, _, codex_b_cwd) =
            AcpMuxPool::resolve_mux_launch("codex", None, Some("auto"), Some(dir_b))
                .expect("resolve codex beta")
                .expect("codex multiplexes");
        assert_eq!(codex_a_key, "codex");
        assert_eq!(codex_b_key, "codex");
        assert!(codex_a_cwd.is_none());
        assert!(codex_b_cwd.is_none());
        assert!(
            !codex_a_spec
                .args
                .iter()
                .any(|a| a == "--dangerously-skip-permissions")
        );
    }

    #[test]
    fn detects_upstream_session_close_capability() {
        let agy_init = json!({
            "protocolVersion": 1,
            "agentCapabilities": {
                "loadSession": true,
                "sessionCapabilities": { "load": {}, "close": {} }
            }
        });
        assert!(upstream_supports_session_close(Some(&agy_init)));

        let no_close = json!({
            "protocolVersion": 1,
            "agentCapabilities": { "loadSession": true }
        });
        assert!(!upstream_supports_session_close(Some(&no_close)));
        assert!(!upstream_supports_session_close(None));
    }
}
