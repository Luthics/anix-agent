//! `workbench-client` — Pure stdlib + serde thin-client SDK shared by `anix-agent` and future
//! native Desktop clients (GPUI / Slint / Tauri).
//!
//! Zero Tokio / Axum / Hyper dependencies. Implements the RFC Section 5 reconnect state machine:
//! `Connecting -> Synced(pid, build_id) -> Reconnecting(attempt) -> Synced`.

use std::io::{self, BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use workbench_proto::{ClientCommand, HostFrame, PROTOCOL_VERSION, ServerEvent};

#[cfg(unix)]
type AttachStream = std::os::unix::net::UnixStream;
#[cfg(not(unix))]
type AttachStream = std::net::TcpStream;

/// Parse a Windows loopback descriptor file (`"<ip>:<port> <token>"`).
pub fn read_loopback_descriptor(path: &Path) -> io::Result<(String, String)> {
    let raw = std::fs::read_to_string(path)?;
    let mut parts = raw.split_whitespace();
    let addr = parts.next().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "missing address in loopback descriptor",
        )
    })?;
    let token = parts.next().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "missing token in loopback descriptor",
        )
    })?;
    Ok((addr.to_owned(), token.to_owned()))
}

#[cfg(unix)]
fn connect_attach_stream(path: &Path) -> io::Result<AttachStream> {
    std::os::unix::net::UnixStream::connect(path)
}

#[cfg(not(unix))]
fn connect_attach_stream(path: &Path) -> io::Result<AttachStream> {
    let (addr, token) = read_loopback_descriptor(path)?;
    let mut stream = std::net::TcpStream::connect(&addr)?;
    let _ = stream.set_nodelay(true);
    writeln!(stream, "AUTH {token}")?;
    stream.flush()?;
    Ok(stream)
}

/// Environment variable overriding the default host socket path.
pub const ENV_HOST_SOCKET: &str = "ANIX_AGENT_SOCKET";

/// Optional wakeup callback invoked from the background socket reader thread whenever a frame
/// arrives or the socket closes, allowing event loops (TUI / Desktop) to wake with zero latency.
pub type WakeCallback = Arc<dyn Fn() + Send + Sync>;

/// Handshake metadata negotiated with the connected host daemon.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConnectedHostInfo {
    pub pid: u32,
    pub version: String,
    pub protocol_version: u32,
    pub build_id: String,
    pub capabilities: Vec<String>,
    pub socket: String,
    pub hostname: String,
}

impl ConnectedHostInfo {
    /// Returns `true` if the connected daemon speaks an older protocol than this client expects.
    pub fn is_outdated(&self) -> bool {
        self.protocol_version < PROTOCOL_VERSION
    }

    /// Check whether the connected daemon advertises a specific capability flag.
    pub fn has_capability(&self, cap: &str) -> bool {
        self.capabilities.iter().any(|c| c == cap)
    }
}

/// Connection lifecycle state exposed to UI status bars (TUI / Desktop).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClientLinkState {
    Connecting,
    Synced(ConnectedHostInfo),
    Reconnecting {
        attempt: u32,
        next_retry_at: Instant,
    },
}

/// Events produced by [`ReconnectClient::poll`] for the UI loop.
#[derive(Debug, Clone)]
pub enum ClientEvent {
    /// Connected (or reconnected) and received the host's `Hello` handshake.
    Connected {
        info: ConnectedHostInfo,
        reconnected: bool,
        pid_changed: bool,
    },
    /// Socket EOF / error; client has entered `Reconnecting` state (never spawns local workers).
    Disconnected,
    /// Sequenced workbench event from the authoritative `workbench-host`.
    Server { seq: u64, event: ServerEvent },
}

struct ClientInner {
    writer: Mutex<AttachStream>,
    subs: Mutex<Vec<mpsc::Sender<HostFrame>>>,
    hello_frame: Mutex<Option<HostFrame>>,
    wake: Option<WakeCallback>,
    alive: AtomicBool,
    path: PathBuf,
}

impl std::fmt::Debug for ClientInner {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ClientInner")
            .field("alive", &self.alive.load(Ordering::Relaxed))
            .field("path", &self.path)
            .finish()
    }
}

/// Low-level shared handle to one live host-daemon socket connection.
#[derive(Debug, Clone)]
pub struct ThinHostClient {
    inner: Arc<ClientInner>,
}

impl ThinHostClient {
    /// Default socket path: `$ANIX_AGENT_SOCKET`, else `$XDG_STATE_HOME/anix-agent/host.sock`
    /// (or `~/.local/state/anix-agent/host.sock`).
    pub fn default_socket_path() -> PathBuf {
        if let Some(p) = std::env::var_os(ENV_HOST_SOCKET).filter(|v| !v.is_empty()) {
            return PathBuf::from(p);
        }
        let state_root = match std::env::var_os("XDG_STATE_HOME").filter(|v| !v.is_empty()) {
            Some(dir) => PathBuf::from(dir),
            None => std::env::var_os("HOME")
                .or_else(|| std::env::var_os("USERPROFILE"))
                .map(|h| PathBuf::from(h).join(".local").join("state"))
                .unwrap_or_else(std::env::temp_dir),
        };
        state_root.join("anix-agent").join("host.sock")
    }

    /// Companion internal HTTP/WS Unix socket path served by the host daemon beside `host_sock`.
    pub fn web_socket_path(host_sock: &Path) -> PathBuf {
        if host_sock.extension().and_then(|s| s.to_str()) == Some("sock") {
            host_sock.with_extension("web.sock")
        } else {
            let mut s = host_sock.as_os_str().to_os_string();
            s.push(".web.sock");
            PathBuf::from(s)
        }
    }

    /// Exclusive advisory lockfile guarding `host_sock` and its companion `web.sock`.
    pub fn lock_path(host_sock: &Path) -> PathBuf {
        if host_sock.extension().and_then(|s| s.to_str()) == Some("sock") {
            host_sock.with_extension("lock")
        } else {
            let mut s = host_sock.as_os_str().to_os_string();
            s.push(".lock");
            PathBuf::from(s)
        }
    }

    /// Connect to a running host daemon over UDS and start the background frame reader.
    pub fn connect(path: &Path) -> io::Result<Self> {
        Self::connect_with_wake(path, None)
    }

    /// Connect to a running host daemon (UDS on Unix, authenticated loopback TCP on Windows)
    /// with an optional zero-latency wakeup callback.
    pub fn connect_with_wake(path: &Path, wake: Option<WakeCallback>) -> io::Result<Self> {
        let stream = connect_attach_stream(path)?;
        let reader = stream.try_clone()?;
        let inner = Arc::new(ClientInner {
            writer: Mutex::new(stream),
            subs: Mutex::new(Vec::new()),
            hello_frame: Mutex::new(None),
            wake,
            alive: AtomicBool::new(true),
            path: path.to_path_buf(),
        });

        let reader_inner = Arc::clone(&inner);
        thread::Builder::new()
            .name("workbench-client-rx".into())
            .spawn(move || {
                let lines = BufReader::new(reader);
                for line in lines.lines() {
                    let Ok(line) = line else { break };
                    if line.trim().is_empty() {
                        continue;
                    }
                    let Ok(frame) = serde_json::from_str::<HostFrame>(&line) else {
                        continue;
                    };
                    if matches!(frame, HostFrame::Hello { .. })
                        && let Ok(mut hello) = reader_inner.hello_frame.lock()
                    {
                        *hello = Some(frame.clone());
                    }
                    let Ok(mut subs) = reader_inner.subs.lock() else {
                        break;
                    };
                    subs.retain(|tx| tx.send(frame.clone()).is_ok());
                    drop(subs);
                    if let Some(ref w) = reader_inner.wake {
                        w();
                    }
                }
                reader_inner.alive.store(false, Ordering::Release);
                if let Some(ref w) = reader_inner.wake {
                    w();
                }
            })?;

        Ok(Self { inner })
    }

    pub fn try_connect(path: &Path) -> Option<Self> {
        Self::connect(path).ok()
    }

    pub fn try_connect_with_wake(path: &Path, wake: Option<WakeCallback>) -> Option<Self> {
        Self::connect_with_wake(path, wake).ok()
    }

    pub fn socket_path(&self) -> &Path {
        &self.inner.path
    }

    pub fn is_alive(&self) -> bool {
        self.inner.alive.load(Ordering::Acquire)
    }

    /// Subscribe to the frame fan-out. Any already-received `HostFrame::Hello` is replayed
    /// immediately to the new subscriber so late subscribers never miss handshake metadata.
    pub fn subscribe(&self) -> mpsc::Receiver<HostFrame> {
        let (tx, rx) = mpsc::channel();
        if let Ok(mut subs) = self.inner.subs.lock() {
            if let Ok(hello) = self.inner.hello_frame.lock()
                && let Some(ref frame) = *hello
            {
                let _ = tx.send(frame.clone());
            }
            subs.push(tx);
        }
        rx
    }

    pub fn send(&self, cmd: &ClientCommand) -> io::Result<()> {
        let mut line = serde_json::to_string(cmd).map_err(io::Error::other)?;
        line.push('\n');
        let mut writer = self
            .inner
            .writer
            .lock()
            .map_err(|_| io::Error::other("workbench client writer poisoned"))?;
        writer.write_all(line.as_bytes())?;
        writer.flush()
    }
}

/// Auto-reconnecting thin-client state machine (`Connecting -> Synced -> Reconnecting -> Synced`).
///
/// Tracks `last_seq` and `last_host_pid` across reconnects so:
/// - Same-PID transient reconnects request only missed events via `since_seq`.
/// - Daemon restarts (PID changed) reset `last_seq` and request a clean `Snapshot`.
/// - In default local mode (`allow_auto_spawn = true`), after 2 failed probes the caller's
///   `auto_spawn` callback can launch a fresh daemon (guarded by exclusive `HostLock`).
pub struct ReconnectClient {
    socket_path: PathBuf,
    allow_auto_spawn: bool,
    wake: Option<WakeCallback>,
    state: ClientLinkState,
    client: Option<ThinHostClient>,
    rx: Option<mpsc::Receiver<HostFrame>>,
    last_host_pid: Option<u32>,
    last_seq: u64,
    ever_connected: bool,
    auto_spawn_attempted_in_cycle: bool,
}

impl std::fmt::Debug for ReconnectClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ReconnectClient")
            .field("socket_path", &self.socket_path)
            .field("allow_auto_spawn", &self.allow_auto_spawn)
            .field("state", &self.state)
            .field("last_host_pid", &self.last_host_pid)
            .field("last_seq", &self.last_seq)
            .finish()
    }
}

impl ReconnectClient {
    /// Wrap an already-established [`ThinHostClient`] connection.
    pub fn from_connected(
        client: ThinHostClient,
        allow_auto_spawn: bool,
        wake: Option<WakeCallback>,
    ) -> Self {
        let socket_path = client.socket_path().to_path_buf();
        let rx = client.subscribe();
        Self {
            socket_path,
            allow_auto_spawn,
            wake,
            state: ClientLinkState::Connecting,
            client: Some(client),
            rx: Some(rx),
            last_host_pid: None,
            last_seq: 0,
            ever_connected: false,
            auto_spawn_attempted_in_cycle: false,
        }
    }

    /// Create a client starting in `Reconnecting` state targeting `socket_path`.
    pub fn new(socket_path: PathBuf, allow_auto_spawn: bool, wake: Option<WakeCallback>) -> Self {
        Self {
            socket_path,
            allow_auto_spawn,
            wake,
            state: ClientLinkState::Reconnecting {
                attempt: 0,
                next_retry_at: Instant::now(),
            },
            client: None,
            rx: None,
            last_host_pid: None,
            last_seq: 0,
            ever_connected: false,
            auto_spawn_attempted_in_cycle: false,
        }
    }

    /// Clone the configured wakeup callback (useful when spawning a new daemon).
    pub fn wake_callback(&self) -> Option<WakeCallback> {
        self.wake.clone()
    }

    pub fn socket_path(&self) -> &Path {
        &self.socket_path
    }

    pub fn state(&self) -> &ClientLinkState {
        &self.state
    }

    pub fn host_info(&self) -> Option<&ConnectedHostInfo> {
        match &self.state {
            ClientLinkState::Synced(info) => Some(info),
            _ => None,
        }
    }

    pub fn is_connected(&self) -> bool {
        self.client.as_ref().is_some_and(ThinHostClient::is_alive)
    }

    pub fn last_seq(&self) -> u64 {
        self.last_seq
    }

    pub fn raw_client(&self) -> Option<ThinHostClient> {
        self.client.as_ref().filter(|c| c.is_alive()).cloned()
    }

    /// Send a [`ClientCommand`] to the host daemon; returns error if currently disconnected.
    pub fn send(&mut self, cmd: &ClientCommand) -> io::Result<()> {
        let Some(ref client) = self.client else {
            return Err(io::Error::new(
                io::ErrorKind::NotConnected,
                "not connected to host daemon (reconnecting…)",
            ));
        };
        if !client.is_alive() {
            return Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "host daemon connection lost (reconnecting…)",
            ));
        }
        client.send(cmd)
    }

    /// Subscribe to `session_id`, passing `since_seq` if still on the same daemon PID.
    pub fn send_subscribe(
        &mut self,
        session_id: String,
        use_since_seq: bool,
        limit_turns: Option<usize>,
    ) -> io::Result<()> {
        let since_seq = if use_since_seq && self.last_seq > 0 {
            Some(self.last_seq)
        } else {
            None
        };
        self.send(&ClientCommand::Subscribe {
            session_id,
            since_seq,
            limit_turns,
            limit_items: None,
            slim: false,
        })
    }

    /// Trigger an immediate reconnect probe (used by `/reconnect`).
    pub fn trigger_reconnect_now(&mut self) {
        self.client = None;
        self.rx = None;
        self.auto_spawn_attempted_in_cycle = false;
        self.state = ClientLinkState::Reconnecting {
            attempt: 0,
            next_retry_at: Instant::now(),
        };
    }

    /// Poll incoming frames and advance the exponential-backoff reconnect timer.
    ///
    /// Pass `auto_spawn` to lazily spawn a fresh local daemon after 2 failed probes when
    /// `allow_auto_spawn` is `true` (default local mode; `false` for explicit `--attach <path>`).
    pub fn poll<F>(&mut self, mut auto_spawn: F) -> Vec<ClientEvent>
    where
        F: FnMut(&Path, Option<WakeCallback>) -> io::Result<ThinHostClient>,
    {
        let mut out = Vec::new();

        // 1. Drain buffered frames from an active connection.
        if let Some(ref rx) = self.rx {
            while let Ok(frame) = rx.try_recv() {
                match frame {
                    HostFrame::Hello {
                        pid,
                        version,
                        protocol_version,
                        build_id,
                        capabilities,
                        socket,
                        hostname,
                    } => {
                        let pid_changed = self.last_host_pid.is_some_and(|prev| prev != pid);
                        if pid_changed {
                            self.last_seq = 0;
                        }
                        let reconnected = self.ever_connected;
                        self.last_host_pid = Some(pid);
                        self.ever_connected = true;
                        self.auto_spawn_attempted_in_cycle = false;
                        let info = ConnectedHostInfo {
                            pid,
                            version,
                            protocol_version,
                            build_id,
                            capabilities,
                            socket,
                            hostname,
                        };
                        self.state = ClientLinkState::Synced(info.clone());
                        out.push(ClientEvent::Connected {
                            info,
                            reconnected,
                            pid_changed,
                        });
                    }
                    HostFrame::Event { seq, event } => {
                        if seq > self.last_seq {
                            self.last_seq = seq;
                        }
                        out.push(ClientEvent::Server { seq, event });
                    }
                }
            }
        }

        // 2. Detect socket EOF/drop and enter `Reconnecting` state cleanly.
        if let Some(ref client) = self.client
            && !client.is_alive()
        {
            self.client = None;
            self.rx = None;
            self.auto_spawn_attempted_in_cycle = false;
            self.state = ClientLinkState::Reconnecting {
                attempt: 1,
                next_retry_at: Instant::now() + backoff_for_attempt(1),
            };
            out.push(ClientEvent::Disconnected);
        }

        // 3. Advance backoff probe when in `Reconnecting` state.
        if let ClientLinkState::Reconnecting {
            attempt,
            next_retry_at,
        } = self.state
            && Instant::now() >= next_retry_at
        {
            if let Some(conn) =
                ThinHostClient::try_connect_with_wake(&self.socket_path, self.wake.clone())
            {
                let rx = conn.subscribe();
                self.client = Some(conn);
                self.rx = Some(rx);
                self.state = ClientLinkState::Connecting;
            } else if self.allow_auto_spawn && attempt >= 2 && !self.auto_spawn_attempted_in_cycle {
                self.auto_spawn_attempted_in_cycle = true;
                match auto_spawn(&self.socket_path, self.wake.clone()) {
                    Ok(conn) => {
                        let rx = conn.subscribe();
                        self.client = Some(conn);
                        self.rx = Some(rx);
                        self.state = ClientLinkState::Connecting;
                    }
                    Err(_) => {
                        let next = attempt.saturating_add(1);
                        self.state = ClientLinkState::Reconnecting {
                            attempt: next,
                            next_retry_at: Instant::now() + backoff_for_attempt(next),
                        };
                    }
                }
            } else {
                let next = attempt.saturating_add(1);
                self.state = ClientLinkState::Reconnecting {
                    attempt: next,
                    next_retry_at: Instant::now() + backoff_for_attempt(next),
                };
            }
        }

        out
    }
}

/// Exponential reconnect backoff: `200ms -> 500ms -> 1s -> 2s`.
pub fn backoff_for_attempt(attempt: u32) -> Duration {
    match attempt {
        0 => Duration::ZERO,
        1 => Duration::from_millis(200),
        2 => Duration::from_millis(500),
        3 => Duration::from_secs(1),
        _ => Duration::from_secs(2),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backoff_schedule_matches_rfc_curve() {
        assert_eq!(backoff_for_attempt(1), Duration::from_millis(200));
        assert_eq!(backoff_for_attempt(2), Duration::from_millis(500));
        assert_eq!(backoff_for_attempt(3), Duration::from_secs(1));
        assert_eq!(backoff_for_attempt(4), Duration::from_secs(2));
        assert_eq!(backoff_for_attempt(10), Duration::from_secs(2));
    }

    #[test]
    fn outdated_host_detection_flags_older_protocol() {
        let old = ConnectedHostInfo {
            pid: 100,
            version: "0.0.5".into(),
            protocol_version: 0,
            build_id: String::new(),
            capabilities: Vec::new(),
            socket: "/tmp/h.sock".into(),
            hostname: "mac".into(),
        };
        assert!(old.is_outdated());

        let cur = ConnectedHostInfo {
            protocol_version: PROTOCOL_VERSION,
            capabilities: vec!["local_media".into(), "elicitation".into()],
            ..old
        };
        assert!(!cur.is_outdated());
        assert!(cur.has_capability("elicitation"));
    }
}
