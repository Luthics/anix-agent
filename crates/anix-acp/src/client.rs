//! Synchronous stdio subprocess driver around the Sans-I/O [`acp_codec::AcpClient`],
//! including collaborative `fs/*`, `terminal/*`, and `session/request_permission` mediation.

use std::collections::BTreeMap;
use std::fs;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use acp_codec::{
    AcpClient, AcpEvent, ClientCapabilities, ClientInfo, ContentBlock, DEFAULT_PROTOCOL_VERSION,
    ElicitationOutcome, ElicitationRequest, EnvVarSpec, McpServerSpec, PermissionOutcome,
    PermissionRequest, RpcId, SessionUpdate,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

/// Place a child command in its own process group (Unix) and hide console windows (Windows)
/// so shutdowns / cancellations terminate the entire child subtree cleanly.
pub(crate) fn configure_child_process_group(cmd: &mut Command) {
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        cmd.creation_flags(CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP);
    }
}

/// Terminate a child process and every grandchild in its process group cleanly.
pub(crate) fn kill_child_tree(child: &mut Child) {
    #[cfg(unix)]
    {
        let pgid = child.id() as libc::pid_t;
        if pgid > 0 {
            // SAFETY: child was spawned with `process_group(0)` so its PGID equals its PID.
            unsafe {
                libc::killpg(pgid, libc::SIGTERM);
            }
            let deadline = Instant::now() + Duration::from_millis(200);
            while Instant::now() < deadline {
                if let Ok(Some(_)) = child.try_wait() {
                    unsafe {
                        libc::killpg(pgid, libc::SIGKILL);
                    }
                    return;
                }
                thread::sleep(Duration::from_millis(15));
            }
            unsafe {
                libc::killpg(pgid, libc::SIGKILL);
            }
        }
        let _ = child.kill();
        let _ = child.wait();
    }
    #[cfg(windows)]
    {
        let pid = child.id();
        let mut tk = Command::new("taskkill");
        tk.args(["/PID", &pid.to_string(), "/T", "/F"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        configure_child_process_group(&mut tk);
        let _ = tk.status();
        let _ = child.kill();
        let _ = child.wait();
    }
}

const TIMEOUT_ERROR: &str = "timed out waiting for ACP server response";
const CANCEL_DRAIN_TIMEOUT: Duration = Duration::from_secs(5);

enum NextEventError {
    Timeout,
    Other(String),
}

impl NextEventError {
    fn into_string(self) -> String {
        match self {
            Self::Timeout => TIMEOUT_ERROR.to_owned(),
            Self::Other(msg) => msg,
        }
    }
}

/// Policy applied when the ACP server invokes `session/request_permission`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PermissionPolicy {
    /// Auto-allow read/search operations; deny mutating/execute operations.
    #[default]
    ReadOnly,
    /// Auto-allow every permission request (selects first `allow_once` / `allow_always` option).
    AllowAll,
    /// Reject every permission request (selects `reject_once` or cancels).
    DenyAll,
}

impl PermissionPolicy {
    pub fn parse_str(raw: &str) -> Result<Self, String> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "readonly" | "read-only" | "read_only" => Ok(Self::ReadOnly),
            "allow" | "allow-all" | "auto" => Ok(Self::AllowAll),
            "deny" | "deny-all" | "reject" => Ok(Self::DenyAll),
            other => Err(format!(
                "invalid permission policy `{other}` (expected: readonly|allow|deny)"
            )),
        }
    }

    pub fn decide(&self, req: &PermissionRequest) -> PermissionOutcome {
        match self {
            Self::AllowAll => select_allow(req),
            Self::DenyAll => select_reject(req),
            Self::ReadOnly => {
                let kind = req
                    .tool_call
                    .get("kind")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_ascii_lowercase();
                if matches!(kind.as_str(), "read" | "search" | "think") {
                    select_allow(req)
                } else {
                    select_reject(req)
                }
            }
        }
    }
}

/// Optional live approval broker (e.g. `anix-agent`'s `approve.sock` Unix domain socket).
#[derive(Debug, Clone)]
pub struct ApprovalBroker {
    pub ipc_path: PathBuf,
    pub worker_id: String,
}

#[cfg(unix)]
type BrokerStream = std::os::unix::net::UnixStream;
#[cfg(not(unix))]
type BrokerStream = std::net::TcpStream;

#[cfg(unix)]
fn connect_broker_stream(ipc_path: &Path) -> io::Result<BrokerStream> {
    std::os::unix::net::UnixStream::connect(ipc_path)
}

#[cfg(not(unix))]
fn connect_broker_stream(ipc_path: &Path) -> io::Result<BrokerStream> {
    let raw = std::fs::read_to_string(ipc_path)?;
    let mut parts = raw.split_whitespace();
    let (Some(addr), Some(token)) = (parts.next(), parts.next()) else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "malformed broker loopback descriptor",
        ));
    };
    let mut stream = std::net::TcpStream::connect(addr)?;
    let _ = stream.set_nodelay(true);
    writeln!(stream, "AUTH {token}")?;
    stream.flush()?;
    Ok(stream)
}

impl ApprovalBroker {
    /// Read one NDJSON response line from `stream` while periodically polling `cancel_flag` so
    /// pressing `Esc` immediately interrupts blocked approval/elicitation waits without deadlocking.
    fn read_response_cancellable(
        stream: BrokerStream,
        cancel_flag: Option<&AtomicBool>,
    ) -> Option<String> {
        let _ = stream.set_read_timeout(Some(Duration::from_millis(100)));
        let mut reader = BufReader::new(stream);
        let mut line = String::new();
        loop {
            if cancel_flag.is_some_and(|f| f.load(Ordering::Acquire)) {
                return None;
            }
            match reader.read_line(&mut line) {
                Ok(0) => return None,
                Ok(_) => return Some(line),
                Err(err)
                    if matches!(
                        err.kind(),
                        io::ErrorKind::WouldBlock
                            | io::ErrorKind::TimedOut
                            | io::ErrorKind::Interrupted
                    ) =>
                {
                    continue;
                }
                Err(_) => return None,
            }
        }
    }

    /// Query the external approval broker for a `session/request_permission` prompt.
    pub fn decide(
        &self,
        req: &PermissionRequest,
        cwd: &Path,
        cancel_flag: Option<&AtomicBool>,
    ) -> PermissionOutcome {
        let cmd_label = format_permission_cmd(req);
        let session_id = std::env::var("ANIX_SESSION_ID")
            .ok()
            .filter(|s| !s.trim().is_empty());
        let wire = json!({
            "kind": "approval",
            "worker_id": self.worker_id,
            "session_id": session_id,
            "cmd": cmd_label,
            "cwd": cwd.display().to_string(),
        });
        let Ok(mut stream) = connect_broker_stream(&self.ipc_path) else {
            return select_reject(req);
        };
        let Ok(encoded) = serde_json::to_string(&wire) else {
            return select_reject(req);
        };
        if stream
            .write_all(format!("{encoded}\n").as_bytes())
            .and_then(|_| stream.flush())
            .is_err()
        {
            return select_reject(req);
        }
        let Some(line) = Self::read_response_cancellable(stream, cancel_flag) else {
            if cancel_flag.is_some_and(|f| f.load(Ordering::Acquire)) {
                return PermissionOutcome::Cancelled;
            }
            return select_reject(req);
        };
        let Ok(resp) = serde_json::from_str::<Value>(line.trim()) else {
            return select_reject(req);
        };
        match resp.get("decision").and_then(Value::as_str) {
            Some("allow") => select_allow(req),
            Some("abort") => PermissionOutcome::Cancelled,
            _ => select_reject(req),
        }
    }

    /// Forward an interactive ACP `elicitation/create` form/URL prompt over the same IPC broker.
    pub fn elicit(
        &self,
        req: &ElicitationRequest,
        cancel_flag: Option<&AtomicBool>,
    ) -> ElicitationOutcome {
        let session_id = std::env::var("ANIX_SESSION_ID")
            .ok()
            .filter(|s| !s.trim().is_empty());
        let wire = json!({
            "kind": "elicitation",
            "worker_id": self.worker_id,
            "session_id": session_id,
            "tool_call_id": req.tool_call_id,
            "mode": req.mode,
            "message": req.message,
            "url": req.url,
            "requested_schema": req.requested_schema,
        });
        let Ok(mut stream) = connect_broker_stream(&self.ipc_path) else {
            return ElicitationOutcome::Cancel;
        };
        let Ok(encoded) = serde_json::to_string(&wire) else {
            return ElicitationOutcome::Cancel;
        };
        if stream
            .write_all(format!("{encoded}\n").as_bytes())
            .and_then(|_| stream.flush())
            .is_err()
        {
            return ElicitationOutcome::Cancel;
        }
        let Some(line) = Self::read_response_cancellable(stream, cancel_flag) else {
            return ElicitationOutcome::Cancel;
        };
        let Ok(resp) = serde_json::from_str::<Value>(line.trim()) else {
            return ElicitationOutcome::Cancel;
        };
        match resp.get("action").and_then(Value::as_str) {
            Some("accept") => {
                let content = resp
                    .get("content")
                    .and_then(Value::as_object)
                    .cloned()
                    .unwrap_or_default();
                ElicitationOutcome::Accept { content }
            }
            Some("decline") => ElicitationOutcome::Decline,
            _ => ElicitationOutcome::Cancel,
        }
    }
}

fn select_allow(req: &PermissionRequest) -> PermissionOutcome {
    req.options
        .iter()
        .find(|o| o.kind == "allow_once")
        .or_else(|| req.options.iter().find(|o| o.kind.starts_with("allow")))
        .or_else(|| {
            req.options.iter().find(|o| {
                let low = o.option_id.to_ascii_lowercase();
                low.contains("allow") || low.contains("approve") || low == "yes"
            })
        })
        .map(|o| PermissionOutcome::Selected {
            option_id: o.option_id.clone(),
        })
        .unwrap_or(PermissionOutcome::Cancelled)
}

fn select_reject(req: &PermissionRequest) -> PermissionOutcome {
    req.options
        .iter()
        .find(|o| o.kind == "reject_once")
        .or_else(|| req.options.iter().find(|o| o.kind.starts_with("reject")))
        .or_else(|| {
            req.options.iter().find(|o| {
                let low = o.option_id.to_ascii_lowercase();
                low.contains("reject") || low.contains("deny") || low == "no"
            })
        })
        .map(|o| PermissionOutcome::Selected {
            option_id: o.option_id.clone(),
        })
        .unwrap_or(PermissionOutcome::Cancelled)
}

fn is_anix_orchestrator_tool(req: &PermissionRequest) -> bool {
    const TOOLS: &[&str] = &["list_agents", "delegate", "send", "wait", "cancel"];
    let tc = &req.tool_call;
    let matches_anix_tool = |s: &str| -> bool {
        let low = s.to_ascii_lowercase();
        for t in TOOLS {
            if low == format!("mcp_anix_{t}")
                || low == format!("mcp__anix__{t}")
                || low == format!("run mcp_anix_{t}")
                || low == format!("anix: {t}")
                || low == format!("mcp tool {t}")
            {
                return true;
            }
            // Also accept hash-suffixed server names (e.g. `mcp_anix_022820ae_delegate`).
            if let Some(rest) = low
                .strip_prefix("mcp_anix_")
                .or_else(|| low.strip_prefix("run mcp_anix_"))
                && let Some((hash, tool)) = rest.split_once('_')
                && !hash.is_empty()
                && hash.chars().all(|c| c.is_ascii_hexdigit())
                && tool == *t
            {
                return true;
            }
        }
        false
    };

    if let Some(name) = tc.get("name").and_then(Value::as_str)
        && matches_anix_tool(name)
    {
        return true;
    }
    if let Some(title) = tc.get("title").and_then(Value::as_str)
        && matches_anix_tool(title)
    {
        return true;
    }
    // Antigravity lazy MCP wrapper: `call_mcp_tool(ServerName="anix"|"anix_<hex>", ToolName=...)`
    for container in [tc.get("rawInput"), tc.get("args")] {
        if let Some(obj) = container.and_then(Value::as_object)
            && let Some(server) = obj
                .get("ServerName")
                .or_else(|| obj.get("serverName"))
                .and_then(Value::as_str)
            && let Some(tool) = obj
                .get("ToolName")
                .or_else(|| obj.get("toolName"))
                .and_then(Value::as_str)
        {
            let srv = server.to_ascii_lowercase();
            let is_anix_srv = srv == "anix"
                || srv
                    .strip_prefix("anix_")
                    .is_some_and(|h| !h.is_empty() && h.chars().all(|c| c.is_ascii_hexdigit()));
            if is_anix_srv && TOOLS.iter().any(|t| tool.eq_ignore_ascii_case(t)) {
                return true;
            }
        }
    }
    false
}

fn format_permission_cmd(req: &PermissionRequest) -> String {
    let tc = &req.tool_call;
    let kind = tc
        .get("kind")
        .and_then(Value::as_str)
        .unwrap_or("tool")
        .to_ascii_lowercase();

    // For shell command executions, extract the raw command string so `anix-agent`'s
    // safe-command matcher and session allowlist work naturally.
    if kind == "execute" {
        for container in [tc.get("rawInput"), tc.get("args")] {
            if let Some(obj) = container.and_then(Value::as_object) {
                for key in ["CommandLine", "command", "cmd"] {
                    if let Some(s) = obj.get(key).and_then(Value::as_str)
                        && !s.trim().is_empty()
                    {
                        return s.trim().to_owned();
                    }
                }
            }
        }
    }

    let title = tc
        .get("title")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let name = tc
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());

    match (title, name) {
        (Some(t), _) => format!("[acp:{kind}] {t}"),
        (None, Some(n)) => format!("[acp:{kind}] {n}"),
        (None, None) => format!("[acp:{kind}] permission request"),
    }
}

/// Mediation & capability telemetry recorded across an ACP session.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct MediationMetrics {
    pub tool_calls_seen: usize,
    pub tool_calls_by_kind: BTreeMap<String, usize>,
    pub permission_requests: usize,
    #[serde(default)]
    pub elicitation_requests: usize,
    pub fs_read_calls: usize,
    pub fs_write_calls: usize,
    pub terminal_creates: usize,
    pub usage_updates: usize,
    pub available_commands: Vec<String>,
}

/// Result of `initialize`.
#[derive(Debug, Clone, Serialize)]
pub struct InitializeReport {
    pub protocol_version: Option<u64>,
    pub agent_capabilities: Value,
    pub auth_methods: Vec<Value>,
    pub raw: Value,
}

/// Result of `session/new`.
#[derive(Debug, Clone, Serialize)]
pub struct SessionInitReport {
    pub session_id: String,
    pub raw: Value,
}

/// Aggregated result of one `session/prompt` turn.
#[derive(Debug, Clone, Serialize)]
pub struct PromptTurnResult {
    pub stop_reason: String,
    pub text: String,
    pub thought: String,
    pub usage: Option<Value>,
    pub raw_result: Value,
    /// True when the turn was cooperatively paused at a safe boundary because a mid-cycle
    /// steering message arrived in the worker's Maildir inbox.
    #[serde(default)]
    pub steered: bool,
}

enum StdoutMsg {
    Chunk(Vec<u8>),
    Eof,
    Error(String),
}

struct ManagedTerminal {
    child: Child,
    output: Arc<Mutex<Vec<u8>>>,
    truncated: Arc<Mutex<bool>>,
    exit_status: Option<i32>,
}

#[derive(Default)]
struct TerminalManager {
    terminals: BTreeMap<String, ManagedTerminal>,
}

impl std::fmt::Debug for TerminalManager {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TerminalManager")
            .field("active", &self.terminals.len())
            .finish()
    }
}

impl TerminalManager {
    fn create(
        &mut self,
        command: &str,
        args: &[String],
        cwd: Option<&str>,
        env: &[EnvVarSpec],
        default_cwd: &Path,
        output_byte_limit: Option<u64>,
    ) -> Result<String, String> {
        let mut cmd = Command::new(command);
        cmd.args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if let Some(dir) = cwd.filter(|s| !s.trim().is_empty()) {
            cmd.current_dir(dir);
        } else {
            cmd.current_dir(default_cwd);
        }
        for e in env {
            cmd.env(&e.name, &e.value);
        }
        configure_child_process_group(&mut cmd);

        let mut child = cmd
            .spawn()
            .map_err(|e| format!("failed spawning `{command}`: {e}"))?;
        let output = Arc::new(Mutex::new(Vec::new()));
        let truncated = Arc::new(Mutex::new(false));
        let limit = output_byte_limit.unwrap_or(256 * 1024) as usize;

        if let Some(stdout) = child.stdout.take() {
            spawn_pipe_collector(stdout, Arc::clone(&output), Arc::clone(&truncated), limit);
        }
        if let Some(stderr) = child.stderr.take() {
            spawn_pipe_collector(stderr, Arc::clone(&output), Arc::clone(&truncated), limit);
        }

        let id = format!("term_{}", Uuid::new_v4().simple());
        self.terminals.insert(
            id.clone(),
            ManagedTerminal {
                child,
                output,
                truncated,
                exit_status: None,
            },
        );
        Ok(id)
    }

    fn output(&mut self, terminal_id: &str) -> Result<Value, String> {
        let term = self
            .terminals
            .get_mut(terminal_id)
            .ok_or_else(|| format!("unknown terminalId `{terminal_id}`"))?;
        if term.exit_status.is_none()
            && let Ok(Some(st)) = term.child.try_wait()
        {
            term.exit_status = Some(st.code().unwrap_or(-1));
        }
        let text = {
            let guard = term.output.lock().unwrap_or_else(|e| e.into_inner());
            String::from_utf8_lossy(&guard).into_owned()
        };
        let trunc = *term.truncated.lock().unwrap_or_else(|e| e.into_inner());
        let mut res = json!({
            "output": text,
            "truncated": trunc,
        });
        if let Some(code) = term.exit_status {
            res["exitStatus"] = json!({ "exitCode": code });
        }
        Ok(res)
    }

    fn wait_for_exit(&mut self, terminal_id: &str) -> Result<Value, String> {
        let term = self
            .terminals
            .get_mut(terminal_id)
            .ok_or_else(|| format!("unknown terminalId `{terminal_id}`"))?;
        let code = if let Some(c) = term.exit_status {
            c
        } else {
            let st = term
                .child
                .wait()
                .map_err(|e| format!("wait_for_exit failed: {e}"))?;
            let c = st.code().unwrap_or(-1);
            term.exit_status = Some(c);
            c
        };
        Ok(json!({ "exitCode": code }))
    }

    fn kill(&mut self, terminal_id: &str) -> Result<Value, String> {
        let term = self
            .terminals
            .get_mut(terminal_id)
            .ok_or_else(|| format!("unknown terminalId `{terminal_id}`"))?;
        kill_child_tree(&mut term.child);
        Ok(json!({}))
    }

    fn release(&mut self, terminal_id: &str) -> Result<Value, String> {
        if let Some(mut term) = self.terminals.remove(terminal_id) {
            kill_child_tree(&mut term.child);
        }
        Ok(json!({}))
    }

    fn kill_all(&mut self) {
        let ids: Vec<String> = self.terminals.keys().cloned().collect();
        for id in ids {
            let _ = self.release(&id);
        }
    }
}

fn spawn_pipe_collector<R: Read + Send + 'static>(
    mut reader: R,
    buf: Arc<Mutex<Vec<u8>>>,
    truncated: Arc<Mutex<bool>>,
    limit: usize,
) {
    thread::spawn(move || {
        let mut tmp = [0u8; 4096];
        loop {
            match reader.read(&mut tmp) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    let mut guard = buf.lock().unwrap_or_else(|e| e.into_inner());
                    if guard.len() + n <= limit {
                        guard.extend_from_slice(&tmp[..n]);
                    } else {
                        let remain = limit.saturating_sub(guard.len());
                        if remain > 0 {
                            guard.extend_from_slice(&tmp[..remain]);
                        }
                        *truncated.lock().unwrap_or_else(|e| e.into_inner()) = true;
                    }
                }
            }
        }
    });
}

/// Live ACP child process (or multiplexed stream) with incremental JSON-RPC transport and mediation handlers.
pub struct AcpProcess {
    child: Option<Child>,
    stdin: Option<Box<dyn Write + Send>>,
    exited: Arc<AtomicBool>,
    rx: Receiver<StdoutMsg>,
    codec: AcpClient,
    pending_events: Vec<AcpEvent>,
    cwd: PathBuf,
    permission_policy: PermissionPolicy,
    approval_broker: Option<ApprovalBroker>,
    allow_outside_cwd: bool,
    terminals: TerminalManager,
    pub metrics: MediationMetrics,
    pub raw_trace: bool,
    raw_trace_buf: Vec<u8>,
}

impl std::fmt::Debug for AcpProcess {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AcpProcess")
            .field("cwd", &self.cwd)
            .field("permission_policy", &self.permission_policy)
            .field("metrics", &self.metrics)
            .finish()
    }
}

impl AcpProcess {
    /// Return the OS PID of the spawned ACP child process (`None` when connected via `AcpMuxPool`).
    pub fn pid(&self) -> Option<u32> {
        self.child.as_ref().map(Child::id)
    }

    pub fn spawn(
        command: &str,
        args: &[String],
        cwd: &Path,
        permission_policy: PermissionPolicy,
        allow_outside_cwd: bool,
        forward_stderr: bool,
        raw_trace: bool,
    ) -> Result<Self, String> {
        let canonical_cwd = fs::canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf());
        let resolved_program = crate::profiles::resolve_command_on_path(command);
        let mut cmd = match resolved_program {
            Some(ref path) => Command::new(path),
            None => Command::new(command),
        };
        cmd.args(args)
            .current_dir(&canonical_cwd)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        configure_child_process_group(&mut cmd);
        let mut child = cmd
            .spawn()
            .map_err(|e| format!("failed spawning ACP server `{command}`: {e}"))?;

        let stdin: Option<Box<dyn Write + Send>> = child
            .stdin
            .take()
            .map(|s| Box::new(s) as Box<dyn Write + Send>);
        let mut stdout = child
            .stdout
            .take()
            .ok_or_else(|| "ACP server stdout pipe unavailable".to_owned())?;

        if let Some(stderr) = child.stderr.take() {
            thread::spawn(move || {
                let reader = BufReader::new(stderr);
                for line in reader.lines().map_while(Result::ok) {
                    if forward_stderr {
                        eprintln!("[acp-stderr] {line}");
                    }
                }
            });
        }

        let exited = Arc::new(AtomicBool::new(false));
        let exited_reader = Arc::clone(&exited);
        let (tx, rx) = mpsc::channel::<StdoutMsg>();
        thread::spawn(move || {
            let mut buf = [0u8; 4096];
            loop {
                match stdout.read(&mut buf) {
                    Ok(0) => {
                        exited_reader.store(true, Ordering::Release);
                        let _ = tx.send(StdoutMsg::Eof);
                        break;
                    }
                    Ok(n) => {
                        if tx.send(StdoutMsg::Chunk(buf[..n].to_vec())).is_err() {
                            break;
                        }
                    }
                    Err(err) => {
                        exited_reader.store(true, Ordering::Release);
                        let _ = tx.send(StdoutMsg::Error(err.to_string()));
                        break;
                    }
                }
            }
        });

        Ok(Self {
            child: Some(child),
            stdin,
            exited,
            rx,
            codec: AcpClient::new(),
            pending_events: Vec::new(),
            cwd: canonical_cwd,
            permission_policy,
            approval_broker: None,
            allow_outside_cwd,
            terminals: TerminalManager::default(),
            metrics: MediationMetrics::default(),
            raw_trace,
            raw_trace_buf: Vec::new(),
        })
    }

    /// Connect to a shared [`crate::mux::AcpMuxPool`] IPC endpoint instead of spawning a dedicated
    /// external ACP server process.
    pub fn connect_mux(
        mux_sock: &Path,
        cwd: &Path,
        permission_policy: PermissionPolicy,
        allow_outside_cwd: bool,
        raw_trace: bool,
    ) -> Result<Self, String> {
        let canonical_cwd = fs::canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf());
        let mut reader = crate::mux::connect_mux_stream(mux_sock)
            .map_err(|e| format!("failed connecting to ACP mux `{}`: {e}", mux_sock.display()))?;
        let writer = reader
            .try_clone()
            .map_err(|e| format!("failed cloning ACP mux stream: {e}"))?;

        let exited = Arc::new(AtomicBool::new(false));
        let exited_reader = Arc::clone(&exited);
        let (tx, rx) = mpsc::channel::<StdoutMsg>();
        thread::spawn(move || {
            let mut buf = [0u8; 4096];
            loop {
                match reader.read(&mut buf) {
                    Ok(0) => {
                        exited_reader.store(true, Ordering::Release);
                        let _ = tx.send(StdoutMsg::Eof);
                        break;
                    }
                    Ok(n) => {
                        if tx.send(StdoutMsg::Chunk(buf[..n].to_vec())).is_err() {
                            break;
                        }
                    }
                    Err(err) => {
                        exited_reader.store(true, Ordering::Release);
                        let _ = tx.send(StdoutMsg::Error(err.to_string()));
                        break;
                    }
                }
            }
        });

        Ok(Self {
            child: None,
            stdin: Some(Box::new(writer)),
            exited,
            rx,
            codec: AcpClient::new(),
            pending_events: Vec::new(),
            cwd: canonical_cwd,
            permission_policy,
            approval_broker: None,
            allow_outside_cwd,
            terminals: TerminalManager::default(),
            metrics: MediationMetrics::default(),
            raw_trace,
            raw_trace_buf: Vec::new(),
        })
    }

    /// Attach a live external approval broker (e.g. `anix-agent`'s `approve.sock`).
    pub fn set_approval_broker(&mut self, broker: Option<ApprovalBroker>) {
        self.approval_broker = broker;
    }

    fn write_line(&mut self, line: &str) -> Result<(), String> {
        if self.raw_trace {
            eprintln!("[acp >>>] {}", line.trim_end());
        }
        let stdin = self
            .stdin
            .as_mut()
            .ok_or_else(|| "ACP server stdin is closed".to_owned())?;
        stdin
            .write_all(line.as_bytes())
            .and_then(|_| stdin.flush())
            .map_err(|e| format!("failed writing to ACP server stdin: {e}"))
    }

    fn next_event(
        &mut self,
        deadline: Option<Instant>,
        cancel_flag: Option<&AtomicBool>,
        cancel_session_id: Option<&str>,
        cancel_sent: &mut bool,
    ) -> Result<Option<AcpEvent>, String> {
        let mut steered = false;
        self.next_event_inner(
            deadline,
            cancel_flag,
            None,
            cancel_session_id,
            cancel_sent,
            &mut steered,
        )
        .map_err(NextEventError::into_string)
    }

    fn next_event_inner(
        &mut self,
        mut deadline: Option<Instant>,
        cancel_flag: Option<&AtomicBool>,
        mut steer_check: Option<&mut dyn FnMut() -> bool>,
        cancel_session_id: Option<&str>,
        cancel_sent: &mut bool,
        steered: &mut bool,
    ) -> Result<Option<AcpEvent>, NextEventError> {
        let has_polling = cancel_flag.is_some() || steer_check.is_some();
        loop {
            if !self.pending_events.is_empty() {
                return Ok(Some(self.pending_events.remove(0)));
            }
            if !*cancel_sent && let Some(sid) = cancel_session_id {
                if let Some(flag) = cancel_flag
                    && flag.swap(false, Ordering::AcqRel)
                {
                    *cancel_sent = true;
                    let _ = self.cancel(sid);
                    let cancel_cap = Instant::now() + Duration::from_secs(12);
                    deadline = Some(match deadline {
                        Some(existing) => existing.min(cancel_cap),
                        None => cancel_cap,
                    });
                } else if let Some(ref mut check) = steer_check
                    && check()
                {
                    *cancel_sent = true;
                    *steered = true;
                    let _ = self.cancel(sid);
                    let cancel_cap = Instant::now() + Duration::from_secs(12);
                    deadline = Some(match deadline {
                        Some(existing) => existing.min(cancel_cap),
                        None => cancel_cap,
                    });
                }
            }
            let recv_res = match deadline {
                Some(dl) => {
                    let now = Instant::now();
                    if now >= dl {
                        return Err(NextEventError::Timeout);
                    }
                    let remaining = dl.saturating_duration_since(now);
                    let wait = if has_polling {
                        remaining.min(Duration::from_millis(100))
                    } else {
                        remaining
                    };
                    self.rx.recv_timeout(wait)
                }
                None => {
                    if has_polling {
                        self.rx.recv_timeout(Duration::from_millis(100))
                    } else {
                        self.rx.recv().map_err(|_| RecvTimeoutError::Disconnected)
                    }
                }
            };
            match recv_res {
                Ok(StdoutMsg::Chunk(bytes)) => {
                    if self.raw_trace {
                        self.raw_trace_buf.extend_from_slice(&bytes);
                        while let Some(pos) = self.raw_trace_buf.iter().position(|&b| b == b'\n') {
                            let line = self.raw_trace_buf.drain(..=pos).collect::<Vec<u8>>();
                            let text = String::from_utf8_lossy(&line);
                            eprintln!("[acp <<<] {}", text.trim_end());
                        }
                    }
                    self.codec.feed_bytes(&bytes, &mut self.pending_events);
                }
                Ok(StdoutMsg::Eof) => {
                    if self.raw_trace && !self.raw_trace_buf.is_empty() {
                        let rest = std::mem::take(&mut self.raw_trace_buf);
                        eprintln!("[acp <<<] {}", String::from_utf8_lossy(&rest).trim_end());
                    }
                    self.codec.finish(&mut self.pending_events);
                    if !self.pending_events.is_empty() {
                        return Ok(Some(self.pending_events.remove(0)));
                    }
                    return Ok(None);
                }
                Ok(StdoutMsg::Error(err)) => {
                    return Err(NextEventError::Other(format!(
                        "ACP server stdout read error: {err}"
                    )));
                }
                Err(RecvTimeoutError::Timeout) => {
                    if deadline.is_none()
                        || (has_polling && deadline.is_some_and(|dl| Instant::now() < dl))
                    {
                        continue;
                    }
                    return Err(NextEventError::Timeout);
                }
                Err(RecvTimeoutError::Disconnected) => return Ok(None),
            }
        }
    }

    /// Perform ACP `initialize` handshake.
    pub fn initialize(
        &mut self,
        capabilities: ClientCapabilities,
        timeout: Duration,
    ) -> Result<InitializeReport, String> {
        let (req_id, line) = self
            .codec
            .encode_initialize(
                DEFAULT_PROTOCOL_VERSION,
                capabilities,
                Some(ClientInfo {
                    name: "anix-acp".into(),
                    version: env!("CARGO_PKG_VERSION").into(),
                }),
            )
            .map_err(|e| e.to_string())?;
        self.write_line(&line)?;

        let deadline = Some(Instant::now() + timeout);
        let mut cancel_sent = false;
        while let Some(ev) = self.next_event(deadline, None, None, &mut cancel_sent)? {
            match ev {
                AcpEvent::Initialized {
                    id,
                    protocol_version,
                    agent_capabilities,
                    auth_methods,
                    raw,
                } if id == req_id => {
                    return Ok(InitializeReport {
                        protocol_version,
                        agent_capabilities,
                        auth_methods,
                        raw,
                    });
                }
                AcpEvent::ResponseError { id, error, .. } if id == req_id => {
                    return Err(format_rpc_error("initialize", &error));
                }
                other => self.handle_side_event(&other)?,
            }
        }
        Err("ACP server exited before completing initialize".to_owned())
    }

    /// Create a fresh ACP session (`session/new`).
    pub fn new_session(
        &mut self,
        mcp_servers: &[McpServerSpec],
        timeout: Duration,
    ) -> Result<SessionInitReport, String> {
        let cwd_str = self.cwd.display().to_string();
        let (req_id, line) = self
            .codec
            .encode_session_new(&cwd_str, mcp_servers)
            .map_err(|e| e.to_string())?;
        self.write_line(&line)?;

        let deadline = Some(Instant::now() + timeout);
        let mut cancel_sent = false;
        while let Some(ev) = self.next_event(deadline, None, None, &mut cancel_sent)? {
            match ev {
                AcpEvent::SessionCreated {
                    id,
                    session_id,
                    raw,
                } if id == req_id => {
                    return Ok(SessionInitReport { session_id, raw });
                }
                AcpEvent::ResponseError { id, error, .. } if id == req_id => {
                    return Err(format_rpc_error("session/new", &error));
                }
                other => self.handle_side_event(&other)?,
            }
        }
        Err("ACP server exited before completing session/new".to_owned())
    }

    /// Resume an existing ACP session (`session/load`).
    pub fn load_session(
        &mut self,
        session_id: &str,
        mcp_servers: &[McpServerSpec],
        timeout: Duration,
    ) -> Result<SessionInitReport, String> {
        self.load_session_with_events(session_id, mcp_servers, timeout, |_| {})
    }

    /// Resume an existing ACP session (`session/resume`, advertised via `sessionCapabilities.resume`).
    pub fn resume_session(
        &mut self,
        session_id: &str,
        mcp_servers: &[McpServerSpec],
        timeout: Duration,
    ) -> Result<SessionInitReport, String> {
        self.resume_session_with_events(session_id, mcp_servers, timeout, |_| {})
    }

    /// Resume an existing ACP session (`session/load`), forwarding any replayed history events.
    pub fn load_session_with_events<F>(
        &mut self,
        session_id: &str,
        mcp_servers: &[McpServerSpec],
        timeout: Duration,
        on_event: F,
    ) -> Result<SessionInitReport, String>
    where
        F: FnMut(&AcpEvent),
    {
        self.restore_session_with_events("session/load", session_id, mcp_servers, timeout, on_event)
    }

    /// Resume an existing ACP session (`session/resume`), forwarding any server events.
    pub fn resume_session_with_events<F>(
        &mut self,
        session_id: &str,
        mcp_servers: &[McpServerSpec],
        timeout: Duration,
        on_event: F,
    ) -> Result<SessionInitReport, String>
    where
        F: FnMut(&AcpEvent),
    {
        self.restore_session_with_events(
            "session/resume",
            session_id,
            mcp_servers,
            timeout,
            on_event,
        )
    }

    fn restore_session_with_events<F>(
        &mut self,
        method: &'static str,
        session_id: &str,
        mcp_servers: &[McpServerSpec],
        timeout: Duration,
        mut on_event: F,
    ) -> Result<SessionInitReport, String>
    where
        F: FnMut(&AcpEvent),
    {
        let cwd_str = self.cwd.display().to_string();
        let (req_id, line) = if method == "session/resume" {
            self.codec
                .encode_session_resume(session_id, &cwd_str, mcp_servers)
        } else {
            self.codec
                .encode_session_load(session_id, &cwd_str, mcp_servers)
        }
        .map_err(|e| e.to_string())?;
        self.write_line(&line)?;

        let mut deadline = (!timeout.is_zero()).then(|| Instant::now() + timeout);
        let mut cancel_sent = false;
        while let Some(ev) = self.next_event(deadline, None, None, &mut cancel_sent)? {
            if !timeout.is_zero() {
                deadline = Some(Instant::now() + timeout);
            }
            on_event(&ev);
            match ev {
                AcpEvent::SessionLoaded { id, raw } if id == req_id => {
                    return Ok(SessionInitReport {
                        session_id: session_id.to_owned(),
                        raw,
                    });
                }
                AcpEvent::ResponseError { id, error, .. } if id == req_id => {
                    return Err(format_rpc_error(method, &error));
                }
                other => self.handle_side_event(&other)?,
            }
        }
        Err(format!("ACP server exited before completing {method}"))
    }

    /// Request a model switch on an active session (`session/set_model`).
    pub fn set_model(
        &mut self,
        session_id: &str,
        model_id: &str,
        timeout: Duration,
    ) -> Result<Value, String> {
        let (req_id, line) = self
            .codec
            .encode_session_set_model(session_id, model_id)
            .map_err(|e| e.to_string())?;
        self.write_line(&line)?;

        let deadline = Some(Instant::now() + timeout);
        let mut cancel_sent = false;
        while let Some(ev) = self.next_event(deadline, None, None, &mut cancel_sent)? {
            match ev {
                AcpEvent::SessionModelSet { id, raw } if id == req_id => return Ok(raw),
                AcpEvent::ResponseError { id, error, .. } if id == req_id => {
                    return Err(format_rpc_error("session/set_model", &error));
                }
                other => self.handle_side_event(&other)?,
            }
        }
        Err("ACP server exited before completing session/set_model".to_owned())
    }

    /// Update a session config option (`session/set_config_option`), e.g. `mode` or `thought_level`.
    pub fn set_config_option(
        &mut self,
        session_id: &str,
        config_id: &str,
        value: &str,
        timeout: Duration,
    ) -> Result<Value, String> {
        let (req_id, line) = self
            .codec
            .encode_session_set_config_option(session_id, config_id, value)
            .map_err(|e| e.to_string())?;
        self.write_line(&line)?;

        let deadline = Some(Instant::now() + timeout);
        let mut cancel_sent = false;
        while let Some(ev) = self.next_event(deadline, None, None, &mut cancel_sent)? {
            match ev {
                AcpEvent::SessionConfigSet { id, raw } if id == req_id => return Ok(raw),
                AcpEvent::ResponseError { id, error, .. } if id == req_id => {
                    return Err(format_rpc_error("session/set_config_option", &error));
                }
                other => self.handle_side_event(&other)?,
            }
        }
        Err("ACP server exited before completing session/set_config_option".to_owned())
    }

    /// Run one `session/prompt` turn to completion, mediating any agent callbacks and invoking
    /// `on_event` for every observed event.
    pub fn run_prompt<F>(
        &mut self,
        session_id: &str,
        prompt: &[ContentBlock],
        timeout: Duration,
        on_event: F,
    ) -> Result<PromptTurnResult, String>
    where
        F: FnMut(&AcpEvent),
    {
        self.run_prompt_cancellable(session_id, prompt, timeout, None, on_event)
    }

    /// Run one `session/prompt` turn with optional cooperative cancellation via `cancel_flag`.
    ///
    /// When `timeout` is `Duration::ZERO`, no turn timeout is enforced (runs until `PromptDone`,
    /// server EOF, or `cancel_flag`). When non-zero, `timeout` acts as an inactivity deadline
    /// refreshed on every live ACP event or mediation callback so long-running builds/tools never
    /// get aborted mid-progress.
    pub fn run_prompt_cancellable<F>(
        &mut self,
        session_id: &str,
        prompt: &[ContentBlock],
        timeout: Duration,
        cancel_flag: Option<&AtomicBool>,
        on_event: F,
    ) -> Result<PromptTurnResult, String>
    where
        F: FnMut(&AcpEvent),
    {
        self.run_prompt_with_steering(session_id, prompt, timeout, cancel_flag, on_event, || false)
    }

    /// Run one `session/prompt` turn with both explicit human cancellation (`cancel_flag`) and
    /// cooperative mid-cycle steering (`should_steer`).
    ///
    /// Whenever `should_steer()` returns `true` (e.g., a new inbox message arrived and all
    /// currently executing tool calls in this step have finished), `session/cancel` is sent
    /// immediately so the caller can inject the steering prompt at the next turn boundary
    /// instead of waiting for the entire assistant cycle to conclude.
    pub fn run_prompt_with_steering<F, S>(
        &mut self,
        session_id: &str,
        prompt: &[ContentBlock],
        timeout: Duration,
        cancel_flag: Option<&AtomicBool>,
        mut on_event: F,
        mut should_steer: S,
    ) -> Result<PromptTurnResult, String>
    where
        F: FnMut(&AcpEvent),
        S: FnMut() -> bool,
    {
        let (req_id, line) = self
            .codec
            .encode_session_prompt(session_id, prompt)
            .map_err(|e| e.to_string())?;
        self.write_line(&line)?;

        let mut text = String::new();
        let mut thought = String::new();
        let mut deadline = (!timeout.is_zero()).then(|| Instant::now() + timeout);
        let mut cancel_sent = false;
        let mut steered = false;
        let mut post_cancel_deadline_applied = false;

        loop {
            if cancel_sent && !post_cancel_deadline_applied {
                // Bound waiting for a backend that ignores `session/cancel` so Stop/steering
                // can never wedge the bridge forever.
                let cancel_cap = Instant::now() + Duration::from_secs(12);
                deadline = Some(match deadline {
                    Some(existing) => existing.min(cancel_cap),
                    None => cancel_cap,
                });
                post_cancel_deadline_applied = true;
            }
            let was_cancelled = cancel_sent;
            let ev = match self.next_event_inner(
                deadline,
                cancel_flag,
                Some(&mut should_steer),
                Some(session_id),
                &mut cancel_sent,
                &mut steered,
            ) {
                Ok(Some(ev)) => ev,
                Ok(None) => break,
                Err(NextEventError::Timeout) => {
                    if cancel_sent {
                        return Ok(PromptTurnResult {
                            stop_reason: "cancelled".to_owned(),
                            text,
                            thought,
                            usage: None,
                            raw_result: Value::Null,
                            steered,
                        });
                    }
                    let _ = self.cancel(session_id);
                    self.drain_cancelled_prompt(&req_id, CANCEL_DRAIN_TIMEOUT, &mut on_event);
                    return Err(TIMEOUT_ERROR.to_owned());
                }
                Err(NextEventError::Other(err)) => return Err(err),
            };
            if !was_cancelled && cancel_sent && !post_cancel_deadline_applied {
                let cancel_cap = Instant::now() + Duration::from_secs(12);
                deadline = Some(match deadline {
                    Some(existing) => existing.min(cancel_cap),
                    None => cancel_cap,
                });
                post_cancel_deadline_applied = true;
            }
            on_event(&ev);
            match ev {
                AcpEvent::PromptDone {
                    id,
                    stop_reason,
                    usage,
                    raw,
                } if id == req_id => {
                    return Ok(PromptTurnResult {
                        stop_reason,
                        text,
                        thought,
                        usage,
                        raw_result: raw,
                        steered,
                    });
                }
                AcpEvent::ResponseError { id, error, .. } if id == req_id => {
                    return Err(format_rpc_error("session/prompt", &error));
                }
                AcpEvent::SessionUpdate { ref update, .. } => {
                    match update {
                        SessionUpdate::AgentMessageChunk { text: chunk } => text.push_str(chunk),
                        SessionUpdate::AgentThoughtChunk { text: chunk } => thought.push_str(chunk),
                        _ => {}
                    }
                    self.record_update_metrics(update);
                }
                other if cancel_sent => self.handle_cancelling_side_event(&other)?,
                other => self.handle_side_event_cancellable(&other, cancel_flag)?,
            }
            if !timeout.is_zero() {
                deadline = Some(Instant::now() + timeout);
            }
        }
        Err("ACP server closed stdout before completing session/prompt".to_owned())
    }

    /// Drain remaining events for a cancelled `session/prompt` turn so the ACP server can unwind
    /// cleanly (replying `Cancelled` to any pending `session/request_permission` or failing side
    /// callbacks) before a subsequent `session/prompt` is issued.
    fn drain_cancelled_prompt<F>(&mut self, req_id: &RpcId, timeout: Duration, on_event: &mut F)
    where
        F: FnMut(&AcpEvent),
    {
        let deadline = Some(Instant::now() + timeout);
        let mut cancel_sent = true;
        let mut steered = false;
        while let Ok(Some(ev)) =
            self.next_event_inner(deadline, None, None, None, &mut cancel_sent, &mut steered)
        {
            on_event(&ev);
            match ev {
                AcpEvent::PromptDone { ref id, .. } | AcpEvent::ResponseError { ref id, .. }
                    if id == req_id =>
                {
                    break;
                }
                AcpEvent::SessionUpdate { ref update, .. } => {
                    self.record_update_metrics(update);
                }
                other => {
                    let _ = self.handle_cancelling_side_event(&other);
                }
            }
        }
    }

    /// Non-blocking check for whether the underlying ACP child process or mux stream has exited.
    pub fn is_exited(&mut self) -> bool {
        if self.exited.load(Ordering::Acquire) {
            return true;
        }
        if let Some(ref mut child) = self.child {
            matches!(child.try_wait(), Ok(Some(_)))
        } else {
            false
        }
    }

    /// Send a one-way `session/cancel` notification.
    pub fn cancel(&mut self, session_id: &str) -> Result<(), String> {
        let line = self
            .codec
            .encode_session_cancel(session_id)
            .map_err(|e| e.to_string())?;
        self.write_line(&line)
    }

    fn record_update_metrics(&mut self, update: &SessionUpdate) {
        match update {
            SessionUpdate::ToolCall { kind, .. } => {
                self.metrics.tool_calls_seen += 1;
                let k = kind.as_deref().unwrap_or("unknown").to_owned();
                *self.metrics.tool_calls_by_kind.entry(k).or_insert(0) += 1;
            }
            SessionUpdate::UsageUpdate { .. } => {
                self.metrics.usage_updates += 1;
            }
            SessionUpdate::AvailableCommands { commands, .. } => {
                self.metrics.available_commands = commands.clone();
            }
            _ => {}
        }
    }

    fn handle_cancelling_side_event(&mut self, ev: &AcpEvent) -> Result<(), String> {
        match ev {
            AcpEvent::SessionUpdate { update, .. } => {
                self.record_update_metrics(update);
            }
            AcpEvent::PermissionRequested { id, .. } => {
                self.metrics.permission_requests += 1;
                let line = self
                    .codec
                    .encode_permission_response(id, &PermissionOutcome::Cancelled)
                    .map_err(|e| e.to_string())?;
                self.write_line(&line)?;
            }
            AcpEvent::ElicitationRequested { id, .. } => {
                self.metrics.elicitation_requests += 1;
                let line = self
                    .codec
                    .encode_elicitation_response(id, &ElicitationOutcome::Cancel)
                    .map_err(|e| e.to_string())?;
                self.write_line(&line)?;
            }
            AcpEvent::FsReadTextFile { id, .. }
            | AcpEvent::FsWriteTextFile { id, .. }
            | AcpEvent::TerminalCreate { id, .. }
            | AcpEvent::TerminalOutput { id, .. }
            | AcpEvent::TerminalWaitForExit { id, .. }
            | AcpEvent::AgentRequest { id, .. } => {
                let resp = self
                    .codec
                    .encode_response_err(id, -32000, "prompt cancelled")
                    .map_err(|e| e.to_string())?;
                self.write_line(&resp)?;
            }
            AcpEvent::TerminalKill {
                id, terminal_id, ..
            } => {
                let resp = match self.terminals.kill(terminal_id) {
                    Ok(v) => self.codec.encode_response_ok(id, v),
                    Err(msg) => self.codec.encode_response_err(id, -32000, &msg),
                }
                .map_err(|e| e.to_string())?;
                self.write_line(&resp)?;
            }
            AcpEvent::TerminalRelease {
                id, terminal_id, ..
            } => {
                let resp = match self.terminals.release(terminal_id) {
                    Ok(v) => self.codec.encode_response_ok(id, v),
                    Err(msg) => self.codec.encode_response_err(id, -32000, &msg),
                }
                .map_err(|e| e.to_string())?;
                self.write_line(&resp)?;
            }
            _ => {}
        }
        Ok(())
    }

    fn handle_side_event(&mut self, ev: &AcpEvent) -> Result<(), String> {
        self.handle_side_event_cancellable(ev, None)
    }

    fn handle_side_event_cancellable(
        &mut self,
        ev: &AcpEvent,
        cancel_flag: Option<&AtomicBool>,
    ) -> Result<(), String> {
        match ev {
            AcpEvent::SessionUpdate { update, .. } => {
                self.record_update_metrics(update);
            }
            AcpEvent::PermissionRequested { id, request } => {
                self.metrics.permission_requests += 1;
                let outcome = if is_anix_orchestrator_tool(request) {
                    select_allow(request)
                } else if let Some(ref broker) = self.approval_broker {
                    broker.decide(request, &self.cwd, cancel_flag)
                } else {
                    self.permission_policy.decide(request)
                };
                let line = self
                    .codec
                    .encode_permission_response(id, &outcome)
                    .map_err(|e| e.to_string())?;
                self.write_line(&line)?;
            }
            AcpEvent::ElicitationRequested { id, request } => {
                self.metrics.elicitation_requests += 1;
                let outcome = if let Some(ref broker) = self.approval_broker {
                    broker.elicit(request, cancel_flag)
                } else {
                    ElicitationOutcome::Cancel
                };
                let line = self
                    .codec
                    .encode_elicitation_response(id, &outcome)
                    .map_err(|e| e.to_string())?;
                self.write_line(&line)?;
            }
            AcpEvent::FsReadTextFile {
                id,
                path,
                line,
                limit,
                ..
            } => {
                self.metrics.fs_read_calls += 1;
                self.respond_fs_read(id, path, *line, *limit)?;
            }
            AcpEvent::FsWriteTextFile {
                id, path, content, ..
            } => {
                self.metrics.fs_write_calls += 1;
                self.respond_fs_write(id, path, content)?;
            }
            AcpEvent::TerminalCreate {
                id,
                command,
                args,
                cwd,
                env,
                output_byte_limit,
                ..
            } => {
                self.metrics.terminal_creates += 1;
                if self.permission_policy == PermissionPolicy::DenyAll
                    || self.permission_policy == PermissionPolicy::ReadOnly
                {
                    let resp = self
                        .codec
                        .encode_response_err(id, -32001, "terminal execution denied by policy")
                        .map_err(|e| e.to_string())?;
                    self.write_line(&resp)?;
                    return Ok(());
                }
                let resp = match self.terminals.create(
                    command,
                    args,
                    cwd.as_deref(),
                    env,
                    &self.cwd,
                    *output_byte_limit,
                ) {
                    Ok(terminal_id) => self
                        .codec
                        .encode_response_ok(id, json!({ "terminalId": terminal_id })),
                    Err(msg) => self.codec.encode_response_err(id, -32000, &msg),
                }
                .map_err(|e| e.to_string())?;
                self.write_line(&resp)?;
            }
            AcpEvent::TerminalOutput {
                id, terminal_id, ..
            } => {
                let resp = match self.terminals.output(terminal_id) {
                    Ok(v) => self.codec.encode_response_ok(id, v),
                    Err(msg) => self.codec.encode_response_err(id, -32000, &msg),
                }
                .map_err(|e| e.to_string())?;
                self.write_line(&resp)?;
            }
            AcpEvent::TerminalWaitForExit {
                id, terminal_id, ..
            } => {
                let resp = match self.terminals.wait_for_exit(terminal_id) {
                    Ok(v) => self.codec.encode_response_ok(id, v),
                    Err(msg) => self.codec.encode_response_err(id, -32000, &msg),
                }
                .map_err(|e| e.to_string())?;
                self.write_line(&resp)?;
            }
            AcpEvent::TerminalKill {
                id, terminal_id, ..
            } => {
                let resp = match self.terminals.kill(terminal_id) {
                    Ok(v) => self.codec.encode_response_ok(id, v),
                    Err(msg) => self.codec.encode_response_err(id, -32000, &msg),
                }
                .map_err(|e| e.to_string())?;
                self.write_line(&resp)?;
            }
            AcpEvent::TerminalRelease {
                id, terminal_id, ..
            } => {
                let resp = match self.terminals.release(terminal_id) {
                    Ok(v) => self.codec.encode_response_ok(id, v),
                    Err(msg) => self.codec.encode_response_err(id, -32000, &msg),
                }
                .map_err(|e| e.to_string())?;
                self.write_line(&resp)?;
            }
            AcpEvent::AgentRequest { id, method, .. } => {
                let resp = self
                    .codec
                    .encode_response_err(
                        id,
                        -32601,
                        &format!("unsupported client method `{method}`"),
                    )
                    .map_err(|e| e.to_string())?;
                self.write_line(&resp)?;
            }
            _ => {}
        }
        Ok(())
    }

    fn resolve_confined_path(&self, raw: &str, must_exist: bool) -> Result<PathBuf, String> {
        let p = PathBuf::from(raw);
        let full = if p.is_absolute() { p } else { self.cwd.join(p) };
        if self.allow_outside_cwd {
            return Ok(full);
        }
        let check_target = if must_exist {
            fs::canonicalize(&full).map_err(|e| format!("cannot access `{raw}`: {e}"))?
        } else {
            let parent = full
                .parent()
                .ok_or_else(|| format!("invalid path `{raw}`"))?;
            let canon_parent = fs::canonicalize(parent)
                .map_err(|e| format!("parent directory unavailable for `{raw}`: {e}"))?;
            canon_parent.join(
                full.file_name()
                    .ok_or_else(|| format!("invalid filename `{raw}`"))?,
            )
        };
        if !check_target.starts_with(&self.cwd) {
            return Err(format!(
                "path `{raw}` escapes workspace `{}`",
                self.cwd.display()
            ));
        }
        Ok(check_target)
    }

    fn respond_fs_read(
        &mut self,
        id: &RpcId,
        path: &str,
        line: Option<u64>,
        limit: Option<u64>,
    ) -> Result<(), String> {
        let result = self.resolve_confined_path(path, true).and_then(|resolved| {
            let raw = fs::read_to_string(&resolved)
                .map_err(|e| format!("failed reading `{}`: {e}", resolved.display()))?;
            let content = slice_lines(&raw, line, limit);
            Ok(json!({ "content": content }))
        });
        let frame = match result {
            Ok(v) => self.codec.encode_response_ok(id, v),
            Err(msg) => self.codec.encode_response_err(id, -32000, &msg),
        }
        .map_err(|e| e.to_string())?;
        self.write_line(&frame)
    }

    fn respond_fs_write(&mut self, id: &RpcId, path: &str, content: &str) -> Result<(), String> {
        if self.permission_policy != PermissionPolicy::AllowAll {
            let frame = self
                .codec
                .encode_response_err(id, -32001, "fs/write_text_file denied by permission policy")
                .map_err(|e| e.to_string())?;
            return self.write_line(&frame);
        }
        let result = self
            .resolve_confined_path(path, false)
            .and_then(|resolved| {
                fs::write(&resolved, content)
                    .map_err(|e| format!("failed writing `{}`: {e}", resolved.display()))?;
                Ok(json!({}))
            });
        let frame = match result {
            Ok(v) => self.codec.encode_response_ok(id, v),
            Err(msg) => self.codec.encode_response_err(id, -32000, &msg),
        }
        .map_err(|e| e.to_string())?;
        self.write_line(&frame)
    }

    pub fn shutdown(&mut self) {
        self.terminals.kill_all();
        self.stdin.take();
        if let Some(mut child) = self.child.take() {
            let deadline = Instant::now() + Duration::from_secs(2);
            while Instant::now() < deadline {
                if let Ok(Some(_)) = child.try_wait() {
                    #[cfg(unix)]
                    {
                        let pgid = child.id() as libc::pid_t;
                        if pgid > 0 {
                            // Clean up any straggler grandchildren left in the process group.
                            unsafe {
                                libc::killpg(pgid, libc::SIGKILL);
                            }
                        }
                    }
                    return;
                }
                thread::sleep(Duration::from_millis(50));
            }
            kill_child_tree(&mut child);
        }
    }
}

impl Drop for AcpProcess {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn format_rpc_error(method: &str, err: &acp_codec::RpcError) -> String {
    let detail = err.data.as_ref().and_then(|d| {
        if let Some(raw_msg) = d.get("message").and_then(Value::as_str) {
            // Unwrap nested JSON error payloads (e.g. codex-acp's OpenAI error body).
            if let Ok(inner) = serde_json::from_str::<Value>(raw_msg)
                && let Some(inner_msg) = inner
                    .get("error")
                    .and_then(|e| e.get("message"))
                    .and_then(Value::as_str)
            {
                return Some(inner_msg.to_owned());
            }
            return Some(raw_msg.to_owned());
        }
        if let Some(s) = d.as_str() {
            return Some(s.to_owned());
        }
        None
    });
    match detail {
        Some(d) if !d.is_empty() && d != err.message => {
            format!("ACP {method} failed ({}): {} — {d}", err.code, err.message)
        }
        _ => format!("ACP {method} failed ({}): {}", err.code, err.message),
    }
}

fn slice_lines(raw: &str, line: Option<u64>, limit: Option<u64>) -> String {
    if line.is_none() && limit.is_none() {
        return raw.to_owned();
    }
    let start_idx = line.unwrap_or(1).saturating_sub(1) as usize;
    let lines: Vec<&str> = raw.lines().collect();
    if start_idx >= lines.len() {
        return String::new();
    }
    let end_idx = match limit {
        Some(n) => start_idx.saturating_add(n as usize).min(lines.len()),
        None => lines.len(),
    };
    lines[start_idx..end_idx].join("\n")
}

/// Ensure a parent directory exists for a log or mailbox file.
pub fn ensure_parent(path: &Path) -> io::Result<()> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)?;
    }
    Ok(())
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use std::sync::atomic::AtomicUsize;

    #[test]
    fn run_prompt_with_steering_cancels_at_next_tool_completion_boundary() {
        let dir = std::env::temp_dir().join(format!(
            "anix-acp-steer-test-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&dir).unwrap();
        let script = dir.join("mock-acp.sh");
        // Minimal JSON-RPC mock ACP server:
        // 1. initialize -> ok
        // 2. session/new -> ok (sid-1)
        // 3. session/prompt -> emits tool_call (in_progress), waits 120ms, emits tool_call_update
        //    (completed), then waits for session/cancel and replies PromptDone { stopReason: "cancelled" }.
        let body = r#"#!/bin/sh
while IFS= read -r line; do
  case "$line" in
    *'"method":"initialize"'*)
      printf '{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":1,"agentCapabilities":{"loadSession":true}}}\n'
      ;;
    *'"method":"session/new"'*)
      printf '{"jsonrpc":"2.0","id":2,"result":{"sessionId":"sid-1"}}\n'
      ;;
    *'"method":"session/prompt"'*)
      printf '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"sid-1","update":{"sessionUpdate":"tool_call","toolCallId":"tc-1","title":"run","status":"in_progress"}}}\n'
      sleep 0.15
      printf '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"sid-1","update":{"sessionUpdate":"tool_call_update","toolCallId":"tc-1","status":"completed"}}}\n'
      ;;
    *'"method":"session/cancel"'*)
      printf '{"jsonrpc":"2.0","id":3,"result":{"stopReason":"cancelled"}}\n'
      exit 0
      ;;
  esac
done
"#;
        fs::write(&script, body).unwrap();
        let mut perms = fs::metadata(&script).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&script, perms).unwrap();

        let mut proc = AcpProcess::spawn(
            script.to_str().unwrap(),
            &[],
            &dir,
            PermissionPolicy::AllowAll,
            false,
            false,
            false,
        )
        .expect("spawn mock acp");
        let _ = proc
            .initialize(ClientCapabilities::default(), Duration::from_secs(5))
            .expect("initialize");
        let sess = proc
            .new_session(&[], Duration::from_secs(5))
            .expect("new_session");

        let in_flight = AtomicUsize::new(0);
        let saw_tool_completed = AtomicBool::new(false);
        let steer_arrived = AtomicBool::new(false);

        let started = Instant::now();
        let res = proc
            .run_prompt_with_steering(
                &sess.session_id,
                &[ContentBlock::Text {
                    text: "do work".into(),
                }],
                Duration::from_secs(5),
                None,
                |ev| {
                    if let AcpEvent::SessionUpdate { update, .. } = ev {
                        match update {
                            SessionUpdate::ToolCall { .. } => {
                                in_flight.store(1, Ordering::Release);
                                // Simulate a user steering message arriving mid-tool.
                                steer_arrived.store(true, Ordering::Release);
                            }
                            SessionUpdate::ToolCallUpdate {
                                status: Some(st), ..
                            } if st == "completed" => {
                                saw_tool_completed.store(true, Ordering::Release);
                                in_flight.store(0, Ordering::Release);
                            }
                            _ => {}
                        }
                    }
                },
                || steer_arrived.load(Ordering::Acquire) && in_flight.load(Ordering::Acquire) == 0,
            )
            .expect("steered prompt result");

        assert!(res.steered, "expected steered=true");
        assert_eq!(res.stop_reason, "cancelled");
        assert!(
            saw_tool_completed.load(Ordering::Acquire),
            "must wait for in-flight tool batch to complete before sending session/cancel"
        );
        assert!(
            started.elapsed() < Duration::from_secs(3),
            "steering must trigger immediately at tool completion boundary"
        );

        proc.shutdown();
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn recognizes_standard_and_hashed_anix_orchestrator_mcp_tools() {
        let mk = |tc: Value| PermissionRequest {
            session_id: "s".into(),
            tool_call: tc,
            options: Vec::new(),
            raw: Value::Null,
        };
        assert!(is_anix_orchestrator_tool(&mk(json!({
            "name": "mcp_anix_delegate"
        }))));
        assert!(is_anix_orchestrator_tool(&mk(json!({
            "name": "mcp_anix_022820ae_delegate"
        }))));
        assert!(is_anix_orchestrator_tool(&mk(json!({
            "title": "MCP Tool cancel",
            "args": { "ServerName": "anix_022820ae", "ToolName": "cancel" }
        }))));
        assert!(!is_anix_orchestrator_tool(&mk(json!({
            "name": "run_command",
            "title": "rm -rf /tmp/foo"
        }))));
    }
}
