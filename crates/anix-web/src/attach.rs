//! Local host socket: **one** `anix-agent` process owns every worker, and any number of
//! frontends (TUI, WebUI, mobile) attach to send commands and mirror the identical live stream.
//!
//! Protocol: newline-delimited JSON.
//! * client -> host: [`ClientCommand`]
//! * host -> client: [`HostFrame`] (`hello` handshake, workbench `event`s, raw `trace` lines)

use std::io::{self, BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;

use serde_json::Value;
use workbench_core::hostclient::HostClient;
use workbench_core::lockfile::HostLock;
use workbench_core::mirror;
use workbench_proto::{ClientCommand, HostFrame, ServerEvent};

use crate::engine::WorkbenchEngine;

/// A running host socket listener. Holds the exclusive host lock for its lifetime.
#[derive(Debug)]
pub struct HostSocket {
    path: PathBuf,
    _lock: HostLock,
}

impl HostSocket {
    pub fn path(&self) -> &Path {
        &self.path
    }
}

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
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
    }

    let socket_path = path.to_path_buf();
    let accept_engine = engine;
    thread::Builder::new()
        .name("anix-agent-host-accept".into())
        .spawn(move || {
            for stream in listener.incoming() {
                let Ok(stream) = stream else { continue };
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
        })?;

    Ok(HostSocket {
        path: path.to_path_buf(),
        _lock: lock,
    })
}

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
            version: env!("CARGO_PKG_VERSION").to_owned(),
            socket: socket_path.display().to_string(),
            hostname: hostname(),
        },
    );

    // Merge workbench events + raw trace lines onto this connection's writer.
    // `None` is a clean shutdown sentinel sent as soon as the client closes its socket.
    let (out_tx, out_rx) = mpsc::channel::<Option<HostFrame>>();
    let events = engine.subscribe_events_std();
    let ev_tx = out_tx.clone();
    thread::spawn(move || {
        while let Ok(event) = events.recv() {
            if ev_tx.send(Some(HostFrame::Event { event })).is_err() {
                break;
            }
        }
    });
    let traces = mirror::global().subscribe();
    let tr_tx = out_tx.clone();
    thread::spawn(move || {
        for frame in traces {
            let host_frame = HostFrame::Trace {
                session_id: frame.session_id,
                worker_id: frame.worker_id,
                instance_id: frame.instance_id,
                line: frame.line,
            };
            if tr_tx.send(Some(host_frame)).is_err() {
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
        match engine.execute_command(cmd) {
            Ok(Some(event)) => {
                let _ = write_frame(&writer, &HostFrame::Event { event });
            }
            Ok(None) => {}
            Err(err) => {
                let _ = write_frame(
                    &writer,
                    &HostFrame::Event {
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;
    use workbench_core::hostclient::HostClient;
    use workbench_core::platform::StopSignal;
    use workbench_core::worker::{WorkerEvent, WorkerHandle, WorkerMessage, WorkerSpec};
    use workbench_proto::ApprovalPolicy;

    use crate::engine::EngineConfig;

    #[test]
    fn host_socket_syncs_events_and_trace_mirror_with_local_instance_id() {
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

        // Client 1 changes approval policy -> Client 2 must observe WorkersUpdated(Auto).
        c1.send(&ClientCommand::SetPolicy {
            session_id: active_sid.clone(),
            policy: ApprovalPolicy::Auto,
        })
        .expect("send SetPolicy");

        let mut saw_auto = false;
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        while std::time::Instant::now() < deadline {
            if let Ok(frame) = rx2.recv_timeout(Duration::from_millis(200))
                && let HostFrame::Event {
                    event:
                        ServerEvent::WorkersUpdated {
                            session_id, policy, ..
                        },
                } = frame
                && session_id == active_sid
                && policy == ApprovalPolicy::Auto
            {
                saw_auto = true;
                break;
            }
        }
        assert!(saw_auto, "client 2 did not receive synced SetPolicy event");

        // Attach a remote WorkerHandle on client 1 and publish a raw trace line via mirror::global().
        let (wtx, wrx) = mpsc::channel::<WorkerMessage>();
        let sess_dir = tmp.join(&active_sid);
        let spec = WorkerSpec {
            id: "main".into(),
            anix_bin: PathBuf::from("/bin/true"),
            agent_path: tmp.join("default.agent"),
            wal_path: sess_dir.join("main.wal.jsonl"),
            inbox_dir: sess_dir.join("inbox"),
            cwd: tmp.clone(),
            approve_sock: tmp.join("ap.sock"),
            self_exe: None,
            config_file: None,
            base_shell: None,
            sandbox: None,
            leaf: None,
            model: None,
            provider: None,
            reasoning_effort: None,
            effort_params: None,
            max_tokens: None,
            max_turns: None,
            notify_dir: None,
            idle_timeout_secs: 0,
            acp_profile: None,
            acp_bin: None,
            acp_resume_session: None,
            acp_log_path: None,
            hive_inbox: None,
        };
        let mut handle = WorkerHandle::attach(spec, wtx, c1.clone()).expect("attach handle");
        assert!(handle.is_remote());
        let local_instance_id = handle.instance_id;

        // Host publishes a trace line with a completely different host instance_id (999999).
        let trace_line = r#"{"v":1,"ts":"2026-12-07T00:00:00Z","pid":1,"ppid":1,"agent":"anix","type":"text_delta","text":"hello from host"}"#;
        let publish_trace = || {
            mirror::global().publish(mirror::MirrorFrame {
                session_id: active_sid.clone(),
                worker_id: "main".into(),
                instance_id: 999_999,
                line: trace_line.into(),
            });
        };
        publish_trace();

        let msg = wrx
            .recv_timeout(Duration::from_secs(3))
            .expect("attached worker must receive mirrored trace");
        assert_eq!(
            msg.instance_id, local_instance_id,
            "attached worker must remap trace instance_id to its own local instance_id"
        );
        assert!(matches!(
            msg.event,
            WorkerEvent::TextDelta { ref text, .. } if text == "hello from host"
        ));

        // Stopping a remote handle detaches locally (silences further mirrored traces).
        handle.stop(StopSignal::Terminate);
        assert!(!handle.alive);
        publish_trace();
        assert!(
            wrx.recv_timeout(Duration::from_millis(150)).is_err(),
            "silenced remote worker must stop forwarding trace events"
        );

        drop(rx1);
        drop(rx2);
        drop(c1);
        drop(c2);
        let _ = std::fs::remove_dir_all(&tmp);
    }
}
