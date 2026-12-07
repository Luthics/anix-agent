//! Client for the `anix-agent` **host daemon**: a single process owns every worker, and any
//! number of frontends (TUI, WebUI, mobile) attach to it to send commands and mirror live events.
//!
//! Wire format: newline-delimited JSON. Clients send [`ClientCommand`]; the host streams
//! [`HostFrame`] (workbench events + raw `--trace-fd` lines) back.

use std::io::{self, BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;

use workbench_proto::{ClientCommand, HostFrame};

/// Environment variable overriding the default host socket path.
pub const ENV_HOST_SOCKET: &str = "ANIX_AGENT_SOCKET";

#[derive(Debug)]
struct ClientInner {
    writer: Mutex<std::os::unix::net::UnixStream>,
    subs: Mutex<Vec<mpsc::Sender<HostFrame>>>,
    alive: AtomicBool,
    path: PathBuf,
}

/// Shared handle to one live host-daemon connection.
#[derive(Debug, Clone)]
pub struct HostClient {
    inner: Arc<ClientInner>,
}

impl HostClient {
    /// Default socket path: `$ANIX_AGENT_SOCKET` or `<data dir>/anix-agent/host.sock`.
    pub fn default_socket_path() -> PathBuf {
        if let Some(p) = std::env::var_os(ENV_HOST_SOCKET).filter(|v| !v.is_empty()) {
            return PathBuf::from(p);
        }
        crate::models::xdg_state_dir()
            .unwrap_or_else(|_| std::env::temp_dir())
            .join("host.sock")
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

    /// Connect to a running host daemon and start the background frame reader.
    pub fn connect(path: &Path) -> io::Result<Self> {
        use std::os::unix::net::UnixStream;
        let stream = UnixStream::connect(path)?;
        let reader = stream.try_clone()?;
        let inner = Arc::new(ClientInner {
            writer: Mutex::new(stream),
            subs: Mutex::new(Vec::new()),
            alive: AtomicBool::new(true),
            path: path.to_path_buf(),
        });

        let reader_inner = Arc::clone(&inner);
        thread::Builder::new()
            .name("anix-agent-host-client".into())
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
                    let Ok(mut subs) = reader_inner.subs.lock() else {
                        break;
                    };
                    subs.retain(|tx| tx.send(frame.clone()).is_ok());
                }
                reader_inner.alive.store(false, Ordering::Release);
            })?;

        Ok(Self { inner })
    }

    /// Try to connect, returning `None` when no host daemon is listening.
    pub fn try_connect(path: &Path) -> Option<Self> {
        Self::connect(path).ok()
    }

    /// Socket path this client is bound to.
    pub fn socket_path(&self) -> &Path {
        &self.inner.path
    }

    /// Whether the underlying socket is still readable/writable.
    pub fn is_alive(&self) -> bool {
        self.inner.alive.load(Ordering::Acquire)
    }

    /// Subscribe to the shared frame fan-out.
    pub fn subscribe(&self) -> mpsc::Receiver<HostFrame> {
        let (tx, rx) = mpsc::channel();
        if let Ok(mut subs) = self.inner.subs.lock() {
            subs.push(tx);
        }
        rx
    }

    /// Send one command to the host daemon.
    pub fn send(&self, cmd: &ClientCommand) -> io::Result<()> {
        let mut line = serde_json::to_string(cmd).map_err(io::Error::other)?;
        line.push('\n');
        let mut writer = self
            .inner
            .writer
            .lock()
            .map_err(|_| io::Error::other("host client writer poisoned"))?;
        writer.write_all(line.as_bytes())?;
        writer.flush()
    }
}
