//! Local host socket: **one** `anix-agent` process owns every worker, and any number of
//! frontends (TUI, WebUI, mobile) attach to send commands and mirror the identical live stream.
//!
//! Protocol: newline-delimited JSON.
//! * client -> host: [`ClientCommand`]
//! * host -> client: [`HostFrame`] (`hello` handshake, workbench `event`s, raw `trace` lines)

use std::io;
#[cfg(unix)]
use std::io::{BufRead, BufReader, Write};
#[cfg(unix)]
use std::net::Shutdown;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
#[cfg(unix)]
use std::sync::{Mutex, mpsc};
#[cfg(unix)]
use std::thread;
#[cfg(unix)]
use std::time::Duration;

use serde_json::Value;
#[cfg(unix)]
use workbench_core::hostclient::HostClient;
use workbench_core::lockfile::HostLock;
#[cfg(unix)]
use workbench_proto::{ClientCommand, HOST_CAPABILITIES, HostFrame, PROTOCOL_VERSION, ServerEvent};

use crate::engine::WorkbenchEngine;

/// A running host socket listener. Holds the exclusive host lock for its lifetime.
#[derive(Debug)]
pub struct HostSocket {
    path: PathBuf,
    stop: Arc<AtomicBool>,
    #[cfg(unix)]
    active_streams: Arc<Mutex<Vec<std::os::unix::net::UnixStream>>>,
    _lock: HostLock,
}

impl HostSocket {
    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for HostSocket {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        #[cfg(unix)]
        if let Ok(mut streams) = self.active_streams.lock() {
            for s in streams.drain(..) {
                let _ = s.shutdown(Shutdown::Both);
            }
        }
        let _ = std::fs::remove_file(&self.path);
    }
}

#[cfg(unix)]
fn write_frame(
    writer: &Arc<Mutex<io::BufWriter<std::os::unix::net::UnixStream>>>,
    frame: &HostFrame,
) -> bool {
    let Ok(mut w) = writer.lock() else {
        return false;
    };
    serde_json::to_writer(&mut *w, frame).is_ok() && w.write_all(b"\n").is_ok() && w.flush().is_ok()
}

/// Bind `path` and serve attached frontends on background threads.
#[cfg(unix)]
pub fn serve(engine: WorkbenchEngine, path: &Path) -> io::Result<HostSocket> {
    use std::os::unix::net::UnixListener;

    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    // Guard against concurrent daemon/web startups unlinking a live host's socket.
    let lock = HostLock::acquire(&HostClient::lock_path(path), "host")?;
    // A stale socket from a crashed host must not block a restart.
    let _ = std::fs::remove_file(path);
    let listener = UnixListener::bind(path)?;
    listener.set_nonblocking(true)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
    }

    let stop = Arc::new(AtomicBool::new(false));
    let active_streams: Arc<Mutex<Vec<std::os::unix::net::UnixStream>>> =
        Arc::new(Mutex::new(Vec::new()));
    let stop_accept = Arc::clone(&stop);
    let streams_accept = Arc::clone(&active_streams);
    let socket_path = path.to_path_buf();
    let accept_engine = engine;
    thread::Builder::new()
        .name("anix-agent-host-accept".into())
        .spawn(move || {
            while !stop_accept.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        if let Ok(cloned) = stream.try_clone()
                            && let Ok(mut list) = streams_accept.lock()
                        {
                            list.push(cloned);
                        }
                        let engine = accept_engine.clone();
                        let sp = socket_path.clone();
                        let _ = thread::Builder::new()
                            .name("anix-agent-host-conn".into())
                            .spawn(move || {
                                if let Err(err) = handle_conn(engine, stream, &sp) {
                                    let _ = err;
                                }
                            });
                    }
                    Err(err) if err.kind() == io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(20));
                    }
                    Err(_) => {
                        thread::sleep(Duration::from_millis(20));
                    }
                }
            }
        })?;

    Ok(HostSocket {
        path: path.to_path_buf(),
        stop,
        active_streams,
        _lock: lock,
    })
}

#[cfg(not(unix))]
pub fn serve(_engine: WorkbenchEngine, _path: &Path) -> io::Result<HostSocket> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "host attach socket is only supported on Unix",
    ))
}

#[cfg(unix)]
fn handle_conn(
    engine: WorkbenchEngine,
    stream: std::os::unix::net::UnixStream,
    socket_path: &Path,
) -> io::Result<()> {
    let reader = stream.try_clone()?;
    let writer = Arc::new(Mutex::new(io::BufWriter::new(stream)));

    write_frame(
        &writer,
        &HostFrame::Hello {
            pid: std::process::id(),
            version: workbench_proto::APP_VERSION.to_owned(),
            protocol_version: PROTOCOL_VERSION,
            build_id: format!("v{}-p{}", workbench_proto::APP_VERSION, PROTOCOL_VERSION),
            capabilities: HOST_CAPABILITIES.iter().map(|c| (*c).to_owned()).collect(),
            socket: socket_path.display().to_string(),
            hostname: hostname(),
        },
    );

    // Forward authoritative sequenced workbench events onto this connection's writer.
    // `None` is a clean shutdown sentinel sent as soon as the client closes its socket.
    let (out_tx, out_rx) = mpsc::channel::<Option<HostFrame>>();
    let events = engine.subscribe_events_std();
    let ev_tx = out_tx.clone();
    thread::spawn(move || {
        while let Ok((seq, event)) = events.recv() {
            if ev_tx.send(Some(HostFrame::Event { seq, event })).is_err() {
                break;
            }
        }
    });

    let writer_out = Arc::clone(&writer);
    let writer_thread = thread::spawn(move || {
        for maybe_frame in out_rx {
            let Some(frame) = maybe_frame else {
                break;
            };
            if !write_frame(&writer_out, &frame) {
                break;
            }
        }
    });

    // Commands from this client. Track any dynamically registered Hive peers so disconnect
    // or `kill -9` immediately unregisters them with zero stale config files.
    let mut registered_peers: Vec<String> = Vec::new();
    for line in BufReader::new(reader).lines() {
        let Ok(line) = line else { break };
        if line.trim().is_empty() {
            continue;
        }
        let cmd = match serde_json::from_str::<ClientCommand>(&line) {
            Ok(cmd) => cmd,
            Err(err) => {
                let _ = write_frame(
                    &writer,
                    &HostFrame::Event {
                        seq: engine.current_seq(),
                        event: ServerEvent::Error {
                            session_id: None,
                            message: format!("bad ClientCommand: {err}"),
                        },
                    },
                );
                continue;
            }
        };
        match &cmd {
            ClientCommand::RegisterPeer { id, .. } => {
                if !registered_peers.iter().any(|p| p == id) {
                    registered_peers.push(id.clone());
                }
            }
            ClientCommand::UnregisterPeer { id } => {
                registered_peers.retain(|p| p != id);
            }
            _ => {}
        }
        if let ClientCommand::Subscribe {
            session_id,
            since_seq,
            limit_turns,
        } = cmd
        {
            match engine.subscribe_session(&session_id, since_seq, limit_turns) {
                Ok(frames) => {
                    for (seq, event) in frames {
                        let _ = write_frame(&writer, &HostFrame::Event { seq, event });
                    }
                }
                Err(err) => {
                    let _ = write_frame(
                        &writer,
                        &HostFrame::Event {
                            seq: engine.current_seq(),
                            event: ServerEvent::Error {
                                session_id: Some(session_id),
                                message: err,
                            },
                        },
                    );
                }
            }
            continue;
        }
        match engine.execute_command(cmd) {
            Ok(Some(event)) => {
                let _ = write_frame(
                    &writer,
                    &HostFrame::Event {
                        seq: engine.current_seq(),
                        event,
                    },
                );
            }
            Ok(None) => {}
            Err(err) => {
                let _ = write_frame(
                    &writer,
                    &HostFrame::Event {
                        seq: engine.current_seq(),
                        event: ServerEvent::Error {
                            session_id: None,
                            message: err,
                        },
                    },
                );
            }
        }
    }

    for peer_id in registered_peers {
        let _ = engine.execute_command(ClientCommand::UnregisterPeer { id: peer_id });
    }

    let _ = out_tx.send(None);
    drop(out_tx);
    let _ = writer_thread.join();
    Ok(())
}

#[cfg(unix)]
fn hostname() -> String {
    std::env::var("HOSTNAME")
        .or_else(|_| std::env::var("COMPUTERNAME"))
        .ok()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| {
            std::process::Command::new("hostname")
                .output()
                .ok()
                .filter(|o| o.status.success())
                .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_owned())
        })
        .unwrap_or_else(|| "localhost".to_owned())
}

/// Pretty-print a JSON value (diagnostics helper shared with the CLI).
pub fn value_preview(v: &Value) -> String {
    v.to_string()
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::time::Duration;
    use workbench_core::hostclient::HostClient;
    use workbench_proto::ApprovalPolicy;

    use crate::engine::EngineConfig;

    #[test]
    fn host_socket_negotiates_hello_syncs_events_and_replays_since_seq() {
        let short = &uuid::Uuid::new_v4().simple().to_string()[..8];
        let tmp = PathBuf::from(format!("/tmp/ax-att-{short}"));
        std::fs::create_dir_all(&tmp).unwrap();
        let sock = tmp.join("h.sock");

        let fake_anix = tmp.join("fake-anix");
        std::fs::write(&fake_anix, "#!/bin/sh\nexit 0\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&fake_anix, std::fs::Permissions::from_mode(0o755)).unwrap();
        }

        let engine = WorkbenchEngine::start(EngineConfig {
            cwd: tmp.clone(),
            anix_bin: Some(fake_anix.clone()),
            acp_bin: None,
            config_file: None,
            base_shell: None,
            sandbox: None,
            mode: Some(ApprovalPolicy::Ask),
        })
        .expect("start engine");

        let _host_socket = serve(engine.clone(), &sock).expect("serve host socket");
        let active_sid = engine.host_info().active_session_id;

        // Connect two independent attached frontends (simulating TUI #1 + TUI #2 / WebUI).
        let c1 = HostClient::connect(&sock).expect("connect c1");
        let c2 = HostClient::connect(&sock).expect("connect c2");
        let rx1 = c1.subscribe();
        let rx2 = c2.subscribe();

        // Client 1 changes approval policy -> Client 2 must observe sequenced WorkersUpdated(Auto).
        c1.send(&ClientCommand::SetPolicy {
            session_id: active_sid.clone(),
            policy: ApprovalPolicy::Auto,
        })
        .expect("send SetPolicy");

        let mut seq_after_auto = 0u64;
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        while std::time::Instant::now() < deadline {
            if let Ok(frame) = rx2.recv_timeout(Duration::from_millis(200))
                && let HostFrame::Event {
                    seq,
                    event:
                        ServerEvent::WorkersUpdated {
                            session_id, policy, ..
                        },
                } = frame
                && session_id == active_sid
                && policy == ApprovalPolicy::Auto
            {
                seq_after_auto = seq;
                break;
            }
        }
        assert!(
            seq_after_auto > 0,
            "client 2 did not receive sequenced SetPolicy event"
        );

        // Emit another policy change while a reconnecting client replays from `since_seq`.
        c1.send(&ClientCommand::SetPolicy {
            session_id: active_sid.clone(),
            policy: ApprovalPolicy::Plan,
        })
        .expect("send SetPolicy Plan");
        std::thread::sleep(Duration::from_millis(100));

        // Client 3 reconnects with `since_seq = Some(seq_after_auto)` and must receive ONLY the missed Plan update!
        let c3 = HostClient::connect(&sock).expect("connect c3");
        let rx3 = c3.subscribe();
        c3.send(&ClientCommand::Subscribe {
            session_id: active_sid.clone(),
            since_seq: Some(seq_after_auto),
            limit_turns: Some(30),
        })
        .expect("send Subscribe since_seq");

        let mut replayed_plan = false;
        let deadline2 = std::time::Instant::now() + Duration::from_secs(3);
        while std::time::Instant::now() < deadline2 {
            if let Ok(frame) = rx3.recv_timeout(Duration::from_millis(200))
                && let HostFrame::Event {
                    seq,
                    event: ServerEvent::WorkersUpdated { policy, .. },
                } = frame
                && seq > seq_after_auto
                && policy == ApprovalPolicy::Plan
            {
                replayed_plan = true;
                break;
            }
        }
        assert!(
            replayed_plan,
            "reconnecting client with since_seq must receive missed Plan update incrementally"
        );

        drop(rx1);
        drop(rx2);
        drop(rx3);
        drop(c1);
        drop(c2);
        drop(c3);
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn reconnect_client_auto_reconnects_after_daemon_restart() {
        use workbench_core::hostclient::{ClientEvent, ClientLinkState, ReconnectClient};

        let short = &uuid::Uuid::new_v4().simple().to_string()[..8];
        let tmp = PathBuf::from(format!("/tmp/ax-rc-{short}"));
        std::fs::create_dir_all(&tmp).unwrap();
        let sock = tmp.join("h.sock");

        let fake_anix = tmp.join("fake-anix");
        std::fs::write(&fake_anix, "#!/bin/sh\nexit 0\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&fake_anix, std::fs::Permissions::from_mode(0o755)).unwrap();
        }

        let engine1 = WorkbenchEngine::start(EngineConfig {
            cwd: tmp.clone(),
            anix_bin: Some(fake_anix.clone()),
            acp_bin: None,
            config_file: None,
            base_shell: None,
            sandbox: None,
            mode: Some(ApprovalPolicy::Ask),
        })
        .expect("start engine1");
        let host_socket1 = serve(engine1.clone(), &sock).expect("serve host socket 1");

        let initial_conn = HostClient::connect(&sock).expect("initial connect");
        let mut rc = ReconnectClient::from_connected(initial_conn, false, None);

        // 1. Verify initial Connected handshake with PROTOCOL_VERSION.
        let mut got_hello = false;
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while std::time::Instant::now() < deadline && !got_hello {
            for ev in rc.poll(|_, _| Err(io::Error::other("no auto-spawn"))) {
                if let ClientEvent::Connected {
                    info, reconnected, ..
                } = ev
                {
                    assert!(!reconnected);
                    assert_eq!(info.protocol_version, PROTOCOL_VERSION);
                    assert!(info.has_capability("elicitation"));
                    assert!(!info.is_outdated());
                    got_hello = true;
                }
            }
            std::thread::sleep(Duration::from_millis(15));
        }
        assert!(got_hello, "initial Hello handshake must succeed");

        // 2. Drop daemon 1 -> ReconnectClient must transition cleanly to Reconnecting.
        drop(host_socket1);
        engine1.shutdown();
        let mut saw_disconnect = false;
        let deadline2 = std::time::Instant::now() + Duration::from_secs(2);
        while std::time::Instant::now() < deadline2 && !saw_disconnect {
            for ev in rc.poll(|_, _| Err(io::Error::other("no auto-spawn"))) {
                if matches!(ev, ClientEvent::Disconnected) {
                    saw_disconnect = true;
                }
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(saw_disconnect, "must emit ClientEvent::Disconnected");
        assert!(matches!(rc.state(), ClientLinkState::Reconnecting { .. }));

        // 3. Start daemon 2 on the same socket -> ReconnectClient must auto-reconnect!
        let engine2 = WorkbenchEngine::start(EngineConfig {
            cwd: tmp.clone(),
            anix_bin: Some(fake_anix),
            acp_bin: None,
            config_file: None,
            base_shell: None,
            sandbox: None,
            mode: Some(ApprovalPolicy::Ask),
        })
        .expect("start engine2");
        let _host_socket2 = serve(engine2.clone(), &sock).expect("serve host socket 2");

        let mut saw_reconnect = false;
        let deadline3 = std::time::Instant::now() + Duration::from_secs(3);
        while std::time::Instant::now() < deadline3 && !saw_reconnect {
            for ev in rc.poll(|_, _| Err(io::Error::other("no auto-spawn"))) {
                if let ClientEvent::Connected {
                    info, reconnected, ..
                } = ev
                {
                    assert!(reconnected);
                    assert_eq!(info.protocol_version, PROTOCOL_VERSION);
                    saw_reconnect = true;
                }
            }
            std::thread::sleep(Duration::from_millis(30));
        }
        assert!(saw_reconnect, "must auto-reconnect after daemon restart");

        engine2.shutdown();
        let _ = std::fs::remove_dir_all(&tmp);
    }
}
