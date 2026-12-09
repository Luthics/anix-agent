//! Offline end-to-end integration tests for `anix-acp probe` and `anix-acp bridge`
//! using a self-contained local mock ACP server (zero network, zero real LLMs).

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::thread;
use std::time::{Duration, Instant};

use anix_proto::maildir::{MaildirEnvelope, MaildirHeaders};
use serde_json::Value;
use uuid::Uuid;

const MOCK_ACP_SERVER_PY: &str = r#"
import json
import sys

def send(obj):
    sys.stdout.write(json.dumps(obj, ensure_ascii=False) + "\n")
    sys.stdout.flush()

def read_msg():
    line = sys.stdin.readline()
    if not line:
        return None
    return json.loads(line)

next_cb_id = 100

def call_client(method, params):
    global next_cb_id
    cid = f"cb-{next_cb_id}"
    next_cb_id += 1
    send({"jsonrpc": "2.0", "id": cid, "method": method, "params": params})
    while True:
        msg = read_msg()
        if msg is None:
            raise RuntimeError("EOF waiting for client response")
        if msg.get("id") == cid:
            return msg

session_id = "mock-sess-1"
resumed_tag = ""

while True:
    msg = read_msg()
    if msg is None:
        break
    method = msg.get("method")
    req_id = msg.get("id")
    params = msg.get("params") or {}

    if method == "initialize":
        send({
            "jsonrpc": "2.0",
            "id": req_id,
            "result": {
                "protocolVersion": 1,
                "agentInfo": {"name": "mock-acp-server", "version": "0.1.0"},
                "agentCapabilities": {
                    "loadSession": True,
                    "promptCapabilities": {"image": False, "embeddedContext": True},
                },
                "authMethods": [],
            },
        })
    elif method == "session/new":
        send({
            "jsonrpc": "2.0",
            "id": req_id,
            "result": {"sessionId": session_id},
        })
        send({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": session_id,
                "update": {
                    "sessionUpdate": "available_commands_update",
                    "availableCommands": [{"name": "compact", "description": "Compact context"}],
                },
            },
        })
    elif method == "session/load":
        session_id = params.get("sessionId") or session_id
        resumed_tag = f"RESUMED:{session_id}|"
        send({
            "jsonrpc": "2.0",
            "id": req_id,
            "result": {"sessionId": session_id},
        })
    elif method == "session/prompt":
        blocks = params.get("prompt") or []
        text = "\n".join(b.get("text", "") for b in blocks if b.get("type") == "text")

        send({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": session_id,
                "update": {"sessionUpdate": "session_info_update", "title": "Mock Turn"},
            },
        })

        if text.strip() == "/compact":
            send({
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": {
                    "sessionId": session_id,
                    "update": {
                        "sessionUpdate": "agent_message_chunk",
                        "content": {"type": "text", "text": "COMPACTED-OK"},
                    },
                },
            })
            send({
                "jsonrpc": "2.0",
                "id": req_id,
                "result": {"stopReason": "end_turn", "usage": {"totalTokens": 12}},
            })
            continue

        if "EXERCISE-MEDIATION" in text:
            send({
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": {
                    "sessionId": session_id,
                    "update": {
                        "sessionUpdate": "tool_call",
                        "toolCallId": "tc-read",
                        "title": "Read note.txt",
                        "kind": "read",
                        "status": "in_progress",
                    },
                },
            })
            fs_resp = call_client("fs/read_text_file", {
                "sessionId": session_id,
                "path": "note.txt",
                "line": 1,
                "limit": 10,
            })
            file_text = (fs_resp.get("result") or {}).get("content", "").strip()

            perm_resp = call_client("session/request_permission", {
                "sessionId": session_id,
                "toolCall": {"toolCallId": "tc-exec", "kind": "execute", "title": "echo hi"},
                "options": [
                    {"optionId": "allow", "name": "Allow", "kind": "allow_once"},
                    {"optionId": "deny", "name": "Deny", "kind": "reject_once"},
                ],
            })
            chosen = ((perm_resp.get("result") or {}).get("outcome") or {}).get("optionId", "none")

            term_out = "skipped"
            if chosen == "allow":
                t_create = call_client("terminal/create", {
                    "sessionId": session_id,
                    "command": "python3",
                    "args": ["-c", "print('TERM-OK')"],
                })
                tid = (t_create.get("result") or {}).get("terminalId")
                if tid:
                    call_client("terminal/wait_for_exit", {"sessionId": session_id, "terminalId": tid})
                    t_out = call_client("terminal/output", {"sessionId": session_id, "terminalId": tid})
                    term_out = ((t_out.get("result") or {}).get("output") or "").strip()
                    call_client("terminal/release", {"sessionId": session_id, "terminalId": tid})

            reply = f"FILE={file_text}|PERM={chosen}|TERM={term_out}"
        elif "TERMINAL-TOOL-CALL" in text:
            send({
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": {
                    "sessionId": session_id,
                    "update": {
                        "sessionUpdate": "tool_call",
                        "toolCallId": "tc-ok",
                        "name": "read_file",
                        "title": "Read a.txt",
                        "kind": "read",
                        "status": "completed",
                        "content": [{"type": "content", "content": {"type": "text", "text": "inline-ok"}}],
                    },
                },
            })
            send({
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": {
                    "sessionId": session_id,
                    "update": {
                        "sessionUpdate": "tool_call",
                        "toolCallId": "tc-fail",
                        "name": "read_file",
                        "title": "Read missing.txt",
                        "kind": "read",
                        "status": "failed",
                        "rawOutput": "boom",
                    },
                },
            })
            reply = "AFTER-TOOLS"
        else:
            send({
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": {
                    "sessionId": session_id,
                    "update": {
                        "sessionUpdate": "tool_call",
                        "toolCallId": "tc-echo",
                        "title": "Echo",
                        "kind": "read",
                        "status": "completed",
                    },
                },
            })
            reply = f"{resumed_tag}ECHO:{text.strip()}"

        send({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": session_id,
                "update": {
                    "sessionUpdate": "agent_message_chunk",
                    "content": {"type": "text", "text": reply},
                },
            },
        })
        send({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": session_id,
                "update": {"sessionUpdate": "usage_update", "used": 42, "size": 1000},
            },
        })
        send({
            "jsonrpc": "2.0",
            "id": req_id,
            "result": {"stopReason": "end_turn", "usage": {"inputTokens": 20, "outputTokens": 22, "totalTokens": 42}},
        })
    elif method == "session/cancel":
        pass
"#;

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(label: &str) -> Self {
        let path = std::env::temp_dir().join(format!("anix-acp-test-{label}-{}", Uuid::new_v4()));
        fs::create_dir_all(&path).expect("create temp dir");
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn write_mock_server(dir: &Path) -> PathBuf {
    let script = dir.join("mock_acp.py");
    fs::write(&script, MOCK_ACP_SERVER_PY).expect("write mock server");
    script
}

fn deliver_maildir(dir: &Path, env: &MaildirEnvelope) {
    anix_acp::maildir::deliver(dir, env).expect("deliver maildir");
}

fn wait_for_maildir_envelope(dir: &Path, timeout: Duration) -> MaildirEnvelope {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if let Ok(mut items) = anix_acp::maildir::drain_new(dir)
            && !items.is_empty()
        {
            return items.remove(0);
        }
        thread::sleep(Duration::from_millis(30));
    }
    panic!(
        "timed out waiting for maildir envelope in {}",
        dir.display()
    );
}

#[test]
fn probe_exercises_mediation_allow_and_readonly_policies() {
    let tmp = TempDir::new("probe");
    let script = write_mock_server(tmp.path());
    fs::write(tmp.path().join("note.txt"), "hello-from-workspace\n").expect("write note");

    let bin = env!("CARGO_BIN_EXE_anix-agent");

    // 1. With --permission allow: fs read + permission allow + terminal create/wait/output/release.
    let out_allow = Command::new(bin)
        .args([
            "acp",
            "probe",
            "--cwd",
            &tmp.path().display().to_string(),
            "--permission",
            "allow",
            "--prompt",
            "EXERCISE-MEDIATION",
            "--",
            "python3",
            "-u",
            &script.display().to_string(),
        ])
        .output()
        .expect("run probe allow");
    assert!(
        out_allow.status.success(),
        "probe allow failed: {}",
        String::from_utf8_lossy(&out_allow.stderr)
    );
    let report: Value = serde_json::from_slice(&out_allow.stdout).expect("valid probe json");
    assert_eq!(report["initialize"]["protocol_version"], 1);
    assert_eq!(report["session"]["session_id"], "mock-sess-1");
    assert_eq!(report["stop_reason"], "end_turn");
    assert_eq!(
        report["reply_preview"],
        "FILE=hello-from-workspace|PERM=allow|TERM=TERM-OK"
    );
    assert_eq!(report["mediation"]["fs_read_calls"], 1);
    assert_eq!(report["mediation"]["permission_requests"], 1);
    assert_eq!(report["mediation"]["terminal_creates"], 1);
    assert_eq!(report["mediation"]["usage_updates"], 1);
    assert_eq!(report["prompt_usage"]["totalTokens"], 42);

    // 2. With --permission readonly: fs read still allowed, execute permission denied, no terminal spawned.
    let out_ro = Command::new(bin)
        .args([
            "acp",
            "probe",
            "--cwd",
            &tmp.path().display().to_string(),
            "--permission",
            "readonly",
            "--prompt",
            "EXERCISE-MEDIATION",
            "--",
            "python3",
            "-u",
            &script.display().to_string(),
        ])
        .output()
        .expect("run probe readonly");
    assert!(
        out_ro.status.success(),
        "probe readonly failed: {}",
        String::from_utf8_lossy(&out_ro.stderr)
    );
    let report_ro: Value = serde_json::from_slice(&out_ro.stdout).expect("valid readonly json");
    assert_eq!(
        report_ro["reply_preview"],
        "FILE=hello-from-workspace|PERM=deny|TERM=skipped"
    );
    assert_eq!(report_ro["mediation"]["fs_read_calls"], 1);
    assert_eq!(report_ro["mediation"]["permission_requests"], 1);
    assert_eq!(report_ro["mediation"]["terminal_creates"], 0);
}

#[test]
fn bridge_handles_maildir_roundtrip_notify_compact_and_jsonl_log() {
    let tmp = TempDir::new("bridge");
    let script = write_mock_server(tmp.path());
    let inbox = tmp.path().join("peer-inbox");
    let reply_box = tmp.path().join("caller-reply");
    let notify_box = tmp.path().join("supervisor-notify");
    let log_path = tmp.path().join("logs/bridge.jsonl");

    let bin = env!("CARGO_BIN_EXE_anix-agent");
    let mut child = Command::new(bin)
        .args([
            "acp",
            "bridge",
            "--name",
            "mock-peer",
            "--inbox",
            &inbox.display().to_string(),
            "--cwd",
            &tmp.path().display().to_string(),
            "--notify",
            &notify_box.display().to_string(),
            "--log",
            &log_path.display().to_string(),
            "--poll-ms",
            "30",
            "--max-cycles",
            "2",
            "--",
            "python3",
            "-u",
            &script.display().to_string(),
        ])
        .spawn()
        .expect("spawn bridge");

    // Cycle 1: standard user prompt with Anix-Reply-To + Anix-From.
    deliver_maildir(
        &inbox,
        &MaildirEnvelope {
            headers: MaildirHeaders {
                message_id: Some("msg-1".into()),
                reply_to: Some(reply_box.display().to_string()),
                in_reply_to: None,
                from: Some("orchestrator".into()),
                control: None,
                exit_code: None,
                media: Vec::new(),
                ..Default::default()
            },
            body: "Review module alpha".into(),
        },
    );

    let reply1 = wait_for_maildir_envelope(&reply_box, Duration::from_secs(10));
    assert_eq!(reply1.headers.in_reply_to.as_deref(), Some("msg-1"));
    assert_eq!(reply1.headers.from.as_deref(), Some("anix-acp:mock-peer"));
    assert_eq!(reply1.headers.exit_code, Some(0));
    assert_eq!(
        reply1.body,
        "ECHO:[from: orchestrator]\nReview module alpha"
    );

    let notify1 = wait_for_maildir_envelope(&notify_box, Duration::from_secs(10));
    assert_eq!(notify1.headers.in_reply_to.as_deref(), Some("msg-1"));
    assert_eq!(notify1.body, reply1.body);

    // Cycle 2: Anix-Control: compact (translated to `/compact` because server advertised it).
    deliver_maildir(
        &inbox,
        &MaildirEnvelope {
            headers: MaildirHeaders {
                message_id: Some("msg-2".into()),
                reply_to: Some(reply_box.display().to_string()),
                in_reply_to: None,
                from: Some("orchestrator".into()),
                control: Some("compact".into()),
                exit_code: None,
                media: Vec::new(),
                ..Default::default()
            },
            body: String::new(),
        },
    );

    let reply2 = wait_for_maildir_envelope(&reply_box, Duration::from_secs(10));
    assert_eq!(reply2.headers.in_reply_to.as_deref(), Some("msg-2"));
    assert_eq!(reply2.headers.exit_code, Some(0));
    assert_eq!(reply2.body, "COMPACTED-OK");

    let status = child.wait().expect("wait bridge exit");
    assert!(status.success(), "bridge exited non-zero: {status}");

    // Verify inbox/new is empty and inbox/cur has both claimed messages.
    let new_count = fs::read_dir(inbox.join("new")).expect("read new").count();
    let cur_count = fs::read_dir(inbox.join("cur")).expect("read cur").count();
    assert_eq!(new_count, 0);
    assert_eq!(cur_count, 2);

    // Verify structured JSONL observation log.
    let log_text = fs::read_to_string(&log_path).expect("read jsonl log");
    let entries: Vec<Value> = log_text
        .lines()
        .map(|l| serde_json::from_str(l).expect("valid jsonl line"))
        .collect();
    let event_names: Vec<&str> = entries
        .iter()
        .filter_map(|v| v.get("event").and_then(Value::as_str))
        .collect();
    assert!(event_names.contains(&"bridge_started"));
    assert!(event_names.contains(&"prompt_submitted"));
    assert!(event_names.contains(&"tool_call"));
    assert!(event_names.contains(&"usage_update"));
    assert!(event_names.contains(&"prompt_done"));

    let done_entry = entries
        .iter()
        .find(|v| v.get("event").and_then(Value::as_str) == Some("prompt_done"))
        .expect("prompt_done entry");
    assert_eq!(done_entry["usage"]["totalTokens"], 42);
}

#[cfg(unix)]
#[test]
fn bridge_streams_trace_fd_and_delegates_approvals_over_uds() {
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::io::FromRawFd;
    use std::os::unix::net::UnixListener;
    use std::os::unix::process::CommandExt;

    let tmp = TempDir::new("trace-approve");
    let script = write_mock_server(tmp.path());
    fs::write(tmp.path().join("note.txt"), "trace-check\n").expect("write note");
    let inbox = tmp.path().join("inbox");
    let sock_path = PathBuf::from(format!(
        "/tmp/acp-{}.sock",
        &Uuid::new_v4().simple().to_string()[..8]
    ));
    let _ = fs::remove_file(&sock_path);

    // Start a mock approval UDS broker mimicking `anix-agent`'s ApprovalServer.
    let listener = UnixListener::bind(&sock_path).expect("bind uds");
    let approve_handle = thread::spawn(move || {
        let (stream, _) = listener.accept().expect("accept approval conn");
        let mut reader = BufReader::new(stream.try_clone().expect("clone stream"));
        let mut line = String::new();
        reader.read_line(&mut line).expect("read approval req");
        let req: Value = serde_json::from_str(line.trim()).expect("valid approval req json");
        assert_eq!(req["worker_id"], "main");
        assert!(req["cmd"].as_str().is_some_and(|c| c.contains("echo hi")));
        let mut writer = stream;
        writer
            .write_all(b"{\"decision\":\"allow\",\"cmd\":\"echo hi\"}\n")
            .expect("write allow");
        writer.flush().expect("flush");
    });

    // Create pipe and wire write end onto child FD 9 (identical to `anix-agent`'s PreparedTrace).
    let mut fds = [0 as libc::c_int; 2];
    assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
    let (read_fd, write_fd) = (fds[0], fds[1]);

    let bin = env!("CARGO_BIN_EXE_anix-agent");
    let mut cmd = Command::new(bin);
    cmd.args([
        "acp",
        "bridge",
        "--name",
        "mock-tui",
        "--inbox",
        &inbox.display().to_string(),
        "--cwd",
        &tmp.path().display().to_string(),
        "--trace-fd",
        "9",
        "--approve-ipc",
        &sock_path.display().to_string(),
        "--worker-id",
        "main",
        "--permission",
        "allow",
        "--mediate-fs",
        "--mediate-terminal",
        "--poll-ms",
        "30",
        "--max-cycles",
        "1",
        "--",
        "python3",
        "-u",
        &script.display().to_string(),
    ]);
    unsafe {
        cmd.pre_exec(move || {
            if write_fd != 9 {
                if libc::dup2(write_fd, 9) < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                libc::close(write_fd);
            }
            if read_fd != 9 {
                libc::close(read_fd);
            }
            Ok(())
        });
    }
    let mut child = cmd.spawn().expect("spawn bridge with trace-fd");
    unsafe {
        libc::close(write_fd);
    }

    let trace_file = unsafe { fs::File::from_raw_fd(read_fd) };
    let trace_reader = thread::spawn(move || {
        let mut events = Vec::new();
        for line in BufReader::new(trace_file).lines().map_while(Result::ok) {
            if let Ok(v) = serde_json::from_str::<Value>(&line) {
                events.push(v);
            }
        }
        events
    });

    deliver_maildir(
        &inbox,
        &MaildirEnvelope {
            headers: MaildirHeaders {
                message_id: Some("ui_1".into()),
                reply_to: None,
                in_reply_to: None,
                from: Some("user".into()),
                control: None,
                exit_code: None,
                media: Vec::new(),
                ..Default::default()
            },
            body: "EXERCISE-MEDIATION".into(),
        },
    );

    let status = child.wait().expect("wait bridge");
    let _ = fs::remove_file(&sock_path);
    assert!(status.success(), "bridge exited non-zero: {status}");
    approve_handle.join().expect("approval thread ok");
    let trace_events = trace_reader.join().expect("trace reader ok");

    let types: Vec<&str> = trace_events
        .iter()
        .filter_map(|e| e.get("type").and_then(Value::as_str))
        .collect();
    assert!(types.contains(&"run_start"), "types: {types:?}");
    assert!(types.contains(&"cycle_start"), "types: {types:?}");
    assert!(types.contains(&"llm_request_start"), "types: {types:?}");
    assert!(types.contains(&"tool_start"), "types: {types:?}");
    assert!(types.contains(&"tool_end"), "types: {types:?}");
    assert!(types.contains(&"text_delta"), "types: {types:?}");
    assert!(types.contains(&"llm_response"), "types: {types:?}");
    assert!(types.contains(&"cycle_end"), "types: {types:?}");
    assert!(types.contains(&"idle"), "types: {types:?}");
    assert!(types.contains(&"run_end"), "types: {types:?}");

    let delta = trace_events
        .iter()
        .find(|e| e.get("type").and_then(Value::as_str) == Some("text_delta"))
        .expect("text_delta");
    assert_eq!(delta["text"], "FILE=trace-check|PERM=allow|TERM=TERM-OK");
}

#[cfg(unix)]
#[test]
fn mcp_thin_proxy_delegates_through_supervisor_uds_and_emits_subagent_trace() {
    use std::io::{BufRead, BufReader, Write};
    use std::process::Stdio;
    use std::sync::{Arc, Mutex};

    use anix_acp::supervisor::{Supervisor, SupervisorConfig};

    let tmp = TempDir::new("mcp-sup");
    let script = write_mock_server(tmp.path());
    let profile_path = tmp.path().join("mock-child.toml");
    fs::write(
        &profile_path,
        format!(
            "name = \"mock-child\"\ncommand = \"python3\"\nargs = [\"-u\", \"{}\"]\n",
            script.display()
        ),
    )
    .expect("write mock child profile");

    let trace_events: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let trace_capture = Arc::clone(&trace_events);
    let sup = Supervisor::start(SupervisorConfig {
        root_worker_id: "main".into(),
        cwd: tmp.path().to_path_buf(),
        approve_ipc: None,
        depth: 0,
        max_depth: 1,
        max_concurrency: 3,
        max_spawns: 4,
        on_trace: Some(Arc::new(move |ev| {
            trace_capture.lock().unwrap().push(ev);
        })),
    })
    .expect("start supervisor");

    let bin = env!("CARGO_BIN_EXE_anix-agent");
    let mut mcp = Command::new(bin)
        .args([
            "acp",
            "mcp",
            "--ctl",
            &sup.ctl_socket_path().display().to_string(),
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn anix-acp mcp");

    let mut stdin = mcp.stdin.take().expect("stdin");
    let mut stdout = BufReader::new(mcp.stdout.take().expect("stdout"));

    let mut call_mcp = |obj: Value| -> Value {
        let line = serde_json::to_string(&obj).unwrap();
        writeln!(stdin, "{line}").unwrap();
        stdin.flush().unwrap();
        let mut resp = String::new();
        stdout.read_line(&mut resp).unwrap();
        serde_json::from_str(resp.trim()).expect("valid mcp json response")
    };

    let init = call_mcp(serde_json::json!({
        "jsonrpc": "2.0", "id": 1, "method": "initialize",
        "params": { "protocolVersion": "2024-11-05" }
    }));
    assert_eq!(init["result"]["serverInfo"]["name"], "anix");

    let tools = call_mcp(serde_json::json!({
        "jsonrpc": "2.0", "id": 2, "method": "tools/list", "params": {}
    }));
    let names: Vec<&str> = tools["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|t| t.get("name").and_then(Value::as_str))
        .collect();
    assert_eq!(
        names,
        vec!["list_agents", "delegate", "send", "wait", "cancel"]
    );

    let listed = call_mcp(serde_json::json!({
        "jsonrpc": "2.0", "id": 3, "method": "tools/call",
        "params": { "name": "list_agents", "arguments": {} }
    }));
    assert_eq!(listed["result"]["isError"], false);

    let delegated = call_mcp(serde_json::json!({
        "jsonrpc": "2.0", "id": 4, "method": "tools/call",
        "params": {
            "name": "delegate",
            "arguments": {
                "profile": profile_path.display().to_string(),
                "task": "hello from parent",
                "workspace": "readonly",
                "wait_s": 15
            }
        }
    }));
    assert_eq!(delegated["result"]["isError"], false, "resp: {delegated}");
    let text = delegated["result"]["content"][0]["text"].as_str().unwrap();
    let snap: Value = serde_json::from_str(text).expect("valid delegate snapshot");
    assert_eq!(snap["id"], "main.1");
    assert_eq!(snap["status"], "done");
    assert_eq!(snap["turns"], 1);
    assert_eq!(snap["resumable"], true);
    assert!(
        snap["summary"]
            .as_str()
            .is_some_and(|s| s.contains("hello from parent"))
    );

    // Turn 2: follow up on the exact same `main.1` subagent conversation via `send`.
    let followed = call_mcp(serde_json::json!({
        "jsonrpc": "2.0", "id": 5, "method": "tools/call",
        "params": {
            "name": "send",
            "arguments": {
                "id": "main.1",
                "message": "follow-up turn 2",
                "wait_s": 15
            }
        }
    }));
    assert_eq!(followed["result"]["isError"], false, "resp: {followed}");
    let text2 = followed["result"]["content"][0]["text"].as_str().unwrap();
    let snap2: Value = serde_json::from_str(text2).expect("valid send snapshot");
    assert_eq!(snap2["id"], "main.1");
    assert_eq!(snap2["status"], "done");
    assert_eq!(snap2["turns"], 2);
    assert_eq!(
        snap2["summary"],
        "RESUMED:mock-sess-1|ECHO:follow-up turn 2"
    );

    drop(stdin);
    let st = mcp.wait().expect("wait mcp exit");
    assert!(st.success());

    let captured = trace_events.lock().unwrap();
    assert!(
        captured
            .iter()
            .any(|e| e["status"] == "started" && e["id"] == "main.1")
    );
    assert!(
        captured
            .iter()
            .any(|e| e["status"] == "finished" && e["id"] == "main.1")
    );
    sup.shutdown();
}

#[cfg(unix)]
#[test]
fn bridge_closes_single_frame_terminal_tool_call_immediately() {
    use std::io::{BufRead, BufReader};
    use std::os::unix::io::FromRawFd;
    use std::os::unix::process::CommandExt;

    let tmp = TempDir::new("terminal-tc");
    let script = write_mock_server(tmp.path());
    let inbox = tmp.path().join("inbox");

    let mut fds = [0i32; 2];
    assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
    let (read_fd, write_fd) = (fds[0], fds[1]);

    let bin = env!("CARGO_BIN_EXE_anix-agent");
    let mut cmd = Command::new(bin);
    cmd.args([
        "acp",
        "bridge",
        "--name",
        "mock-term-tc",
        "--inbox",
        &inbox.display().to_string(),
        "--cwd",
        &tmp.path().display().to_string(),
        "--trace-fd",
        "9",
        "--permission",
        "readonly",
        "--poll-ms",
        "30",
        "--max-cycles",
        "1",
        "--",
        "python3",
        "-u",
        &script.display().to_string(),
    ]);
    unsafe {
        cmd.pre_exec(move || {
            if write_fd != 9 {
                if libc::dup2(write_fd, 9) < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                libc::close(write_fd);
            }
            if read_fd != 9 {
                libc::close(read_fd);
            }
            Ok(())
        });
    }
    let mut child = cmd.spawn().expect("spawn bridge");
    unsafe {
        libc::close(write_fd);
    }

    let trace_file = unsafe { fs::File::from_raw_fd(read_fd) };
    let trace_reader = thread::spawn(move || {
        let mut events = Vec::new();
        for line in BufReader::new(trace_file).lines().map_while(Result::ok) {
            if let Ok(v) = serde_json::from_str::<Value>(&line) {
                events.push(v);
            }
        }
        events
    });

    deliver_maildir(
        &inbox,
        &MaildirEnvelope {
            headers: MaildirHeaders {
                message_id: Some("term_1".into()),
                reply_to: None,
                in_reply_to: None,
                from: Some("user".into()),
                control: None,
                exit_code: None,
                media: Vec::new(),
                ..Default::default()
            },
            body: "TERMINAL-TOOL-CALL".into(),
        },
    );

    let status = child.wait().expect("wait bridge");
    assert!(status.success(), "bridge exited non-zero: {status}");
    let events = trace_reader.join().expect("trace reader ok");

    let idx_of = |ev_type: &str, tcid: Option<&str>| -> usize {
        events
            .iter()
            .position(|e| {
                e.get("type").and_then(Value::as_str) == Some(ev_type)
                    && tcid
                        .is_none_or(|id| e.get("tool_call_id").and_then(Value::as_str) == Some(id))
            })
            .unwrap_or_else(|| panic!("missing event ({ev_type}, {tcid:?}) in {events:?}"))
    };

    let text_idx = idx_of("text_delta", None);
    let ok_start = idx_of("tool_start", Some("tc-ok"));
    let ok_out = idx_of("wire_shell_output", Some("tc-ok"));
    let ok_end = idx_of("tool_end", Some("tc-ok"));
    assert!(ok_start < ok_out && ok_out < ok_end && ok_end < text_idx);
    assert_eq!(events[ok_out]["raw_output"], "inline-ok");
    assert_eq!(events[ok_end]["exit_code"], 0);

    let fail_start = idx_of("tool_start", Some("tc-fail"));
    let fail_out = idx_of("wire_shell_output", Some("tc-fail"));
    let fail_end = idx_of("tool_end", Some("tc-fail"));
    assert!(fail_start < fail_out && fail_out < fail_end && fail_end < text_idx);
    assert_eq!(events[fail_out]["raw_output"], "boom");
    assert_eq!(events[fail_end]["exit_code"], 1);

    let ok_end_count = events
        .iter()
        .filter(|e| {
            e.get("type").and_then(Value::as_str) == Some("tool_end")
                && e.get("tool_call_id").and_then(Value::as_str) == Some("tc-ok")
        })
        .count();
    assert_eq!(ok_end_count, 1, "tc-ok should not emit duplicate tool_end");
}

#[test]
fn run_prompt_timeout_sends_cancel_and_unblocks_next_prompt() {
    use acp_codec::{ClientCapabilities, ContentBlock};
    use anix_acp::client::{AcpProcess, PermissionPolicy};

    let tmp = TempDir::new("timeout-cancel");
    let script = tmp.path().join("stall_acp.py");
    fs::write(
        &script,
        r#"import json, sys

def send(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()

session_id = "sess-timeout-1"
in_flight = False

for raw in sys.stdin:
    raw = raw.strip()
    if not raw:
        continue
    msg = json.loads(raw)
    method = msg.get("method")
    req_id = msg.get("id")
    if method == "initialize":
        send({"jsonrpc": "2.0", "id": req_id, "result": {"protocolVersion": 1, "agentCapabilities": {}}})
    elif method == "session/new":
        send({"jsonrpc": "2.0", "id": req_id, "result": {"sessionId": session_id}})
    elif method == "session/prompt":
        if in_flight:
            send({"jsonrpc": "2.0", "id": req_id, "error": {"code": -32603, "message": "already running"}})
            continue
        blocks = (msg.get("params") or {}).get("prompt") or []
        text = "\n".join(b.get("text", "") for b in blocks if b.get("type") == "text")
        if "STALL" in text:
            in_flight = True
            # Wait for client to time out and send session/cancel.
            while True:
                line = sys.stdin.readline()
                if not line:
                    sys.exit(0)
                sub = json.loads(line)
                if sub.get("method") == "session/cancel":
                    # Simulate a pending permission request racing with cancel.
                    send({
                        "jsonrpc": "2.0",
                        "id": "perm-race",
                        "method": "session/request_permission",
                        "params": {
                            "sessionId": session_id,
                            "toolCall": {"toolCallId": "tc-race", "kind": "edit", "title": "write foo.rs"},
                            "options": [{"optionId": "allow", "name": "Allow", "kind": "allow_once"}],
                        },
                    })
                    perm_line = sys.stdin.readline()
                    perm_resp = json.loads(perm_line)
                    outcome = ((perm_resp.get("result") or {}).get("outcome") or {}).get("outcome")
                    in_flight = False
                    if outcome != "cancelled":
                        send({"jsonrpc": "2.0", "id": req_id, "error": {"code": -32000, "message": f"expected cancelled, got {outcome}"}})
                    else:
                        send({"jsonrpc": "2.0", "id": req_id, "result": {"stopReason": "cancelled"}})
                    break
                elif sub.get("method") == "session/prompt":
                    send({"jsonrpc": "2.0", "id": sub.get("id"), "error": {"code": -32603, "message": "busy"}})
        else:
            send({
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": {
                    "sessionId": session_id,
                    "update": {
                        "sessionUpdate": "agent_message_chunk",
                        "content": {"type": "text", "text": "RECOVERED-OK"},
                    },
                },
            })
            send({"jsonrpc": "2.0", "id": req_id, "result": {"stopReason": "end_turn"}})
"#,
    )
    .expect("write stall mock");

    let mut proc = AcpProcess::spawn(
        "python3",
        &["-u".to_owned(), script.display().to_string()],
        tmp.path(),
        PermissionPolicy::AllowAll,
        false,
        false,
        false,
    )
    .expect("spawn stall mock");

    proc.initialize(ClientCapabilities::default(), Duration::from_secs(15))
        .expect("init");
    let sess = proc
        .new_session(&[], Duration::from_secs(15))
        .expect("new_session");

    let err = proc
        .run_prompt(
            &sess.session_id,
            &[ContentBlock::Text {
                text: "STALL".into(),
            }],
            Duration::from_millis(250),
            |_| {},
        )
        .expect_err("first turn should time out");
    assert!(
        err.contains("timed out waiting for ACP server response"),
        "unexpected err: {err}"
    );

    // Subsequent prompt on the exact same session must succeed cleanly (no -32603).
    let turn2 = proc
        .run_prompt(
            &sess.session_id,
            &[ContentBlock::Text {
                text: "RECOVER".into(),
            }],
            Duration::from_secs(15),
            |_| {},
        )
        .expect("second turn should recover cleanly");
    assert_eq!(turn2.stop_reason, "end_turn");
    assert_eq!(turn2.text, "RECOVERED-OK");

    proc.shutdown();
}

#[test]
fn elicitation_end_to_end_same_turn_cancel_and_headless_gating() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::mpsc;

    use acp_codec::{ClientCapabilities, ContentBlock, ElicitationCapabilities};
    use anix_acp::client::{AcpProcess, ApprovalBroker, PermissionPolicy};
    use workbench_core::approve::ApprovalServer;
    use workbench_proto::ElicitationDecision;

    let tmp = TempDir::new("elicit");
    let script = tmp.path().join("mock_elicit_acp.py");
    fs::write(
        &script,
        r#"#!/usr/bin/env python3
import json, sys

def send(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()

client_has_elicit = False
session_id = "elicit-sess-1"

for raw in sys.stdin:
    raw = raw.strip()
    if not raw:
        continue
    msg = json.loads(raw)
    method = msg.get("method")
    req_id = msg.get("id")
    params = msg.get("params") or {}

    if method == "initialize":
        caps = params.get("clientCapabilities") or {}
        client_has_elicit = bool(caps.get("elicitation"))
        send({
            "jsonrpc": "2.0",
            "id": req_id,
            "result": {
                "protocolVersion": 1,
                "agentCapabilities": {"loadSession": False},
            },
        })
    elif method == "session/new":
        send({"jsonrpc": "2.0", "id": req_id, "result": {"sessionId": session_id}})
    elif method == "session/prompt":
        prompt_text = ""
        for blk in params.get("prompt") or []:
            if isinstance(blk, dict) and blk.get("type") == "text":
                prompt_text += blk.get("text", "")

        if "CHECK-CAPS" in prompt_text:
            reply = f"HAS_ELICIT={client_has_elicit}"
            send({
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": {
                    "sessionId": session_id,
                    "update": {
                        "sessionUpdate": "agent_message_chunk",
                        "content": {"type": "text", "text": reply},
                    },
                },
            })
            send({"jsonrpc": "2.0", "id": req_id, "result": {"stopReason": "end_turn"}})
            continue

        # Standard ACP elicitation/create request inside the SAME session/prompt turn!
        send({
            "jsonrpc": "2.0",
            "id": "elicit-req-1",
            "method": "elicitation/create",
            "params": {
                "sessionId": session_id,
                "toolCallId": "ask-1",
                "mode": "form",
                "message": "Please clarify:",
                "requestedSchema": {
                    "type": "object",
                    "properties": {
                        "q1": {
                            "type": "string",
                            "title": "1. Language?",
                            "oneOf": [
                                {"const": "1", "title": "Rust"},
                                {"const": "2", "title": "Go"},
                            ],
                        },
                        "q1_other": {"type": "string", "title": "Other"},
                        "q2": {
                            "type": "string",
                            "title": "2. Format?",
                            "oneOf": [
                                {"const": "1", "title": "JSON"},
                                {"const": "2", "title": "Markdown"},
                            ],
                        },
                    },
                    "required": ["q1", "q2"],
                },
            },
        })
        # Wait for the client's elicitation response.
        elicit_resp = None
        for sub_raw in sys.stdin:
            sub_raw = sub_raw.strip()
            if not sub_raw:
                continue
            sub = json.loads(sub_raw)
            if sub.get("id") == "elicit-req-1":
                elicit_resp = sub.get("result") or {}
                break
        action = elicit_resp.get("action") if elicit_resp else "none"
        content = elicit_resp.get("content") if elicit_resp else {}
        if action == "accept":
            reply = f"ANSWERED:q1={content.get('q1')},q2={content.get('q2')}"
            stop = "end_turn"
        else:
            reply = f"ELICIT_ACTION={action}"
            stop = "cancelled" if action == "cancel" else "end_turn"
        send({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": session_id,
                "update": {
                    "sessionUpdate": "agent_message_chunk",
                    "content": {"type": "text", "text": reply},
                },
            },
        })
        send({"jsonrpc": "2.0", "id": req_id, "result": {"stopReason": stop}})
"#,
    )
    .expect("write elicit mock");

    // 1. Start real UDS broker supporting both approvals and elicitations.
    let (elc_tx, elc_rx) = mpsc::channel();
    let broker_server = ApprovalServer::start_with_elicitation(
        tmp.path(),
        |apr| apr.deny("unexpected approval"),
        move |pending| {
            let _ = elc_tx.send(pending);
        },
    )
    .expect("start UDS broker");

    let mut proc = AcpProcess::spawn(
        "python3",
        &["-u".to_owned(), script.display().to_string()],
        tmp.path(),
        PermissionPolicy::ReadOnly,
        false,
        false,
        false,
    )
    .expect("spawn elicit mock");
    proc.set_approval_broker(Some(ApprovalBroker {
        ipc_path: broker_server.socket_path().to_path_buf(),
        worker_id: "main".into(),
    }));

    proc.initialize(
        ClientCapabilities {
            elicitation: Some(ElicitationCapabilities::form_and_url()),
            ..ClientCapabilities::default()
        },
        Duration::from_secs(15),
    )
    .expect("init with elicitation");
    let sess = proc
        .new_session(&[], Duration::from_secs(15))
        .expect("new_session");

    // 1a. Verify server observed `clientCapabilities.elicitation`.
    let cap_turn = proc
        .run_prompt(
            &sess.session_id,
            &[ContentBlock::Text {
                text: "CHECK-CAPS".into(),
            }],
            Duration::from_secs(15),
            |_| {},
        )
        .expect("cap check");
    assert_eq!(cap_turn.text, "HAS_ELICIT=True");

    // 1b. Same-turn interactive elicitation roundtrip!
    let responder = thread::spawn(move || {
        let pending = elc_rx
            .recv_timeout(Duration::from_secs(15))
            .expect("broker must receive elicitation");
        assert_eq!(pending.message, "Please clarify:");
        let mut content = serde_json::Map::new();
        content.insert("q1".into(), serde_json::json!("1"));
        content.insert("q2".into(), serde_json::json!("2"));
        pending.resolve(ElicitationDecision::Accept { content });
        elc_rx
    });

    let turn = proc
        .run_prompt(
            &sess.session_id,
            &[ContentBlock::Text {
                text: "ASK-ME".into(),
            }],
            Duration::from_secs(15),
            |_| {},
        )
        .expect("elicit turn");
    let elc_rx = responder.join().expect("responder join");
    assert_eq!(turn.stop_reason, "end_turn");
    assert_eq!(turn.text, "ANSWERED:q1=1,q2=2");
    assert_eq!(proc.metrics.elicitation_requests, 1);

    // 2. Q7 Cancel wakeup test: flip cancel_flag while broker holds elicitation open -> must NOT deadlock!
    let cancel_flag = Arc::new(AtomicBool::new(false));
    let cancel_trigger = Arc::clone(&cancel_flag);
    let _holder = thread::spawn(move || {
        let _held = elc_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("broker receives second elicitation");
        thread::sleep(Duration::from_millis(120));
        cancel_trigger.store(true, Ordering::Release);
        thread::sleep(Duration::from_millis(400));
    });

    let cancelled_turn = proc
        .run_prompt_cancellable(
            &sess.session_id,
            &[ContentBlock::Text {
                text: "ASK-AND-CANCEL".into(),
            }],
            Duration::from_secs(5),
            Some(&cancel_flag),
            |_| {},
        )
        .expect("cancelled elicitation turn must complete without deadlock");
    assert_eq!(cancelled_turn.text, "ELICIT_ACTION=cancel");
    assert_eq!(cancelled_turn.stop_reason, "cancelled");
    proc.shutdown();

    // 3. Q6 Headless gating test: `anix-agent acp bridge` without `--approve-ipc` / `--trace-fd`
    // MUST NOT advertise `clientCapabilities.elicitation`.
    let inbox = tmp.path().join("headless-inbox");
    let reply_box = tmp.path().join("headless-reply");
    let bin = env!("CARGO_BIN_EXE_anix-agent");
    let mut bridge = Command::new(bin)
        .args([
            "acp",
            "bridge",
            "--name",
            "headless-peer",
            "--inbox",
            &inbox.display().to_string(),
            "--cwd",
            &tmp.path().display().to_string(),
            "--poll-ms",
            "30",
            "--max-cycles",
            "1",
            "--",
            "python3",
            "-u",
            &script.display().to_string(),
        ])
        .spawn()
        .expect("spawn headless bridge");

    deliver_maildir(
        &inbox,
        &MaildirEnvelope {
            headers: MaildirHeaders {
                message_id: Some("h-1".into()),
                reply_to: Some(reply_box.display().to_string()),
                ..Default::default()
            },
            body: "CHECK-CAPS".into(),
        },
    );
    let reply = wait_for_maildir_envelope(&reply_box, Duration::from_secs(10));
    assert_eq!(
        reply.body, "HAS_ELICIT=False",
        "headless bridge must NOT advertise interactive elicitation"
    );
    let st = bridge.wait().expect("headless bridge exit");
    assert!(st.success());
}

#[test]
fn mux_pool_shares_single_acp_server_across_concurrent_bridges() {
    use anix_acp::mux::AcpMuxPool;
    use workbench_core::approve::ApprovalServer;

    const MULTI_SESSION_MOCK_PY: &str = r#"
import json
import os
import sys
import threading
import time

write_lock = threading.Lock()
pending_lock = threading.Lock()
pending_callbacks = {}
sessions = {}
next_sess = 1
next_cb = 1

def send(obj):
    with write_lock:
        sys.stdout.write(json.dumps(obj, ensure_ascii=False) + "\n")
        sys.stdout.flush()

def call_client(method, params):
    global next_cb
    ev = threading.Event()
    box = {}
    with pending_lock:
        cid = f"srv-cb-{next_cb}"
        next_cb += 1
        pending_callbacks[cid] = (ev, box)
    send({"jsonrpc": "2.0", "id": cid, "method": method, "params": params})
    if not ev.wait(10):
        raise RuntimeError(f"timeout waiting for client callback {cid}")
    return box["msg"]

def handle_prompt(req_id, sid, text):
    cwd = sessions.get(sid, {}).get("cwd", "unknown")
    perm_resp = call_client("session/request_permission", {
        "sessionId": sid,
        "toolCall": {"toolCallId": f"tc-{sid}", "kind": "execute", "title": f"run {text}"},
        "options": [
            {"optionId": "allow", "name": "Allow", "kind": "allow_once"},
            {"optionId": "deny", "name": "Deny", "kind": "reject_once"},
        ],
    })
    chosen = ((perm_resp.get("result") or {}).get("outcome") or {}).get("optionId", "none")
    time.sleep(0.15)
    reply = f"PID={os.getpid()}|SID={sid}|CWD={os.path.basename(cwd)}|PERM={chosen}|ECHO={text}"
    send({
        "jsonrpc": "2.0",
        "method": "session/update",
        "params": {
            "sessionId": sid,
            "update": {
                "sessionUpdate": "agent_message_chunk",
                "content": {"type": "text", "text": reply},
            },
        },
    })
    send({
        "jsonrpc": "2.0",
        "id": req_id,
        "result": {"stopReason": "end_turn"},
    })

for raw in sys.stdin:
    raw = raw.strip()
    if not raw:
        continue
    msg = json.loads(raw)
    if "method" not in msg and "id" in msg:
        cid = msg["id"]
        with pending_lock:
            entry = pending_callbacks.pop(cid, None)
        if entry:
            ev, box = entry
            box["msg"] = msg
            ev.set()
        continue

    method = msg.get("method")
    req_id = msg.get("id")
    params = msg.get("params") or {}

    if method == "initialize":
        send({
            "jsonrpc": "2.0",
            "id": req_id,
            "result": {
                "protocolVersion": 1,
                "agentInfo": {"name": "multi-mock-acp", "version": "0.1.0"},
                "agentCapabilities": {"loadSession": True},
                "authMethods": [],
            },
        })
    elif method == "session/new":
        sid = f"mux-s-{next_sess}"
        next_sess += 1
        sessions[sid] = {"cwd": params.get("cwd", "")}
        send({"jsonrpc": "2.0", "id": req_id, "result": {"sessionId": sid}})
    elif method == "session/load":
        sid = params.get("sessionId")
        sessions.setdefault(sid, {"cwd": params.get("cwd", "")})
        send({"jsonrpc": "2.0", "id": req_id, "result": {"sessionId": sid}})
    elif method == "session/prompt":
        sid = params.get("sessionId")
        blocks = params.get("prompt") or []
        text = "\n".join(b.get("text", "") for b in blocks if b.get("type") == "text")
        threading.Thread(target=handle_prompt, args=(req_id, sid, text), daemon=True).start()
"#;

    let tmp = TempDir::new("mux-pool-e2e");
    let script = tmp.path().join("multi_mock_acp.py");
    fs::write(&script, MULTI_SESSION_MOCK_PY).expect("write multi mock");

    let dir_a = tmp.path().join("proj-alpha");
    let dir_b = tmp.path().join("proj-beta");
    fs::create_dir_all(&dir_a).unwrap();
    fs::create_dir_all(&dir_b).unwrap();

    let inbox_a = tmp.path().join("inbox-a");
    let reply_a = tmp.path().join("reply-a");
    let inbox_b = tmp.path().join("inbox-b");
    let reply_b = tmp.path().join("reply-b");

    // Two independent approval servers: session A approves, session B denies.
    let rt_a = tmp.path().join("rt-a");
    let rt_b = tmp.path().join("rt-b");
    fs::create_dir_all(&rt_a).unwrap();
    fs::create_dir_all(&rt_b).unwrap();
    let approve_a = ApprovalServer::start(&rt_a, |req| {
        let cmd = req.cmd.clone();
        req.allow(cmd);
    })
    .expect("start approve_a");
    let approve_b = ApprovalServer::start(&rt_b, |req| {
        req.deny("denied by test");
    })
    .expect("start approve_b");

    // Start shared AcpMuxPool hosting 1 upstream mock process.
    let pool = AcpMuxPool::new(tmp.path().join("mux-rt"), tmp.path().to_path_buf());
    let mux_sock = pool
        .ensure_mux_for_command(
            "mock-multi",
            "python3",
            vec!["-u".into(), script.display().to_string()],
            tmp.path(),
            None,
        )
        .expect("start mux server");

    let bin = env!("CARGO_BIN_EXE_anix-agent");
    let mut bridge_a = Command::new(bin)
        .args([
            "acp",
            "bridge",
            "--name",
            "mock-multi",
            "--mux-sock",
            &mux_sock.display().to_string(),
            "--inbox",
            &inbox_a.display().to_string(),
            "--cwd",
            &dir_a.display().to_string(),
            "--approve-ipc",
            &approve_a.socket_path().display().to_string(),
            "--worker-id",
            "w-a",
            "--permission",
            "readonly",
            "--no-mcp",
            "--poll-ms",
            "25",
            "--max-cycles",
            "1",
            "--",
            "python3",
            "-u",
            &script.display().to_string(),
        ])
        .spawn()
        .expect("spawn bridge_a");

    let mut bridge_b = Command::new(bin)
        .args([
            "acp",
            "bridge",
            "--name",
            "mock-multi",
            "--mux-sock",
            &mux_sock.display().to_string(),
            "--inbox",
            &inbox_b.display().to_string(),
            "--cwd",
            &dir_b.display().to_string(),
            "--approve-ipc",
            &approve_b.socket_path().display().to_string(),
            "--worker-id",
            "w-b",
            "--permission",
            "readonly",
            "--no-mcp",
            "--poll-ms",
            "25",
            "--max-cycles",
            "1",
            "--",
            "python3",
            "-u",
            &script.display().to_string(),
        ])
        .spawn()
        .expect("spawn bridge_b");

    // Fire prompts concurrently to both bridges!
    deliver_maildir(
        &inbox_a,
        &MaildirEnvelope {
            headers: MaildirHeaders {
                message_id: Some("ma-1".into()),
                reply_to: Some(reply_a.display().to_string()),
                ..Default::default()
            },
            body: "ALPHA_MSG".into(),
        },
    );
    deliver_maildir(
        &inbox_b,
        &MaildirEnvelope {
            headers: MaildirHeaders {
                message_id: Some("mb-1".into()),
                reply_to: Some(reply_b.display().to_string()),
                ..Default::default()
            },
            body: "BETA_MSG".into(),
        },
    );

    let ra = wait_for_maildir_envelope(&reply_a, Duration::from_secs(15));
    let rb = wait_for_maildir_envelope(&reply_b, Duration::from_secs(15));
    assert!(bridge_a.wait().expect("wait a").success());
    assert!(bridge_b.wait().expect("wait b").success());

    let shared_pid = pool
        .upstream_pid("mock-multi")
        .expect("shared upstream process must still be alive");
    let pid_tag = format!("PID={shared_pid}|");
    assert!(
        ra.body.starts_with(&pid_tag),
        "bridge A must share upstream PID {shared_pid}, got: {}",
        ra.body
    );
    assert!(
        rb.body.starts_with(&pid_tag),
        "bridge B must share upstream PID {shared_pid}, got: {}",
        rb.body
    );
    assert!(
        ra.body.contains("CWD=proj-alpha|PERM=allow|ECHO=ALPHA_MSG"),
        "unexpected reply A: {}",
        ra.body
    );
    assert!(
        rb.body.contains("CWD=proj-beta|PERM=deny|ECHO=BETA_MSG"),
        "unexpected reply B: {}",
        rb.body
    );

    pool.shutdown();
    assert!(
        pool.upstream_pid("mock-multi").is_none(),
        "pool.shutdown() must terminate shared upstream process"
    );
}

#[cfg(unix)]
#[test]
fn mux_pool_handles_disconnect_cancel_resume_and_upstream_crash() {
    use anix_acp::mux::AcpMuxPool;

    const LIFECYCLE_MOCK_PY: &str = r#"
import json
import os
import sys
import threading
import time

write_lock = threading.Lock()
cancel_events = {}
cancelled_sids = []
sessions = {}
next_sess = 1

def send(obj):
    with write_lock:
        sys.stdout.write(json.dumps(obj, ensure_ascii=False) + "\n")
        sys.stdout.flush()

def handle_prompt(req_id, sid, text):
    ev = cancel_events.setdefault(sid, threading.Event())
    ev.clear()
    if "SLOW" in text:
        for _ in range(50):
            if ev.wait(0.1):
                cancelled_sids.append(sid)
                send({"jsonrpc": "2.0", "id": req_id, "result": {"stopReason": "cancelled"}})
                return
        send({"jsonrpc": "2.0", "id": req_id, "result": {"stopReason": "end_turn"}})
        return
    if "CHECK_CANCELLED" in text:
        time.sleep(0.2)
        reply = f"PID={os.getpid()}|SID={sid}|CANCELLED={','.join(cancelled_sids)}"
    else:
        reply = f"PID={os.getpid()}|SID={sid}|TEXT={text}"
    send({
        "jsonrpc": "2.0",
        "method": "session/update",
        "params": {
            "sessionId": sid,
            "update": {
                "sessionUpdate": "agent_message_chunk",
                "content": {"type": "text", "text": reply},
            },
        },
    })
    send({"jsonrpc": "2.0", "id": req_id, "result": {"stopReason": "end_turn"}})

for raw in sys.stdin:
    raw = raw.strip()
    if not raw:
        continue
    msg = json.loads(raw)
    method = msg.get("method")
    req_id = msg.get("id")
    params = msg.get("params") or {}

    if method == "initialize":
        send({
            "jsonrpc": "2.0",
            "id": req_id,
            "result": {
                "protocolVersion": 1,
                "agentInfo": {"name": "lifecycle-mock", "version": "0.1.0"},
                "agentCapabilities": {"loadSession": True},
                "authMethods": [],
            },
        })
    elif method == "session/new":
        sid = f"lc-{next_sess}"
        next_sess += 1
        sessions[sid] = True
        send({"jsonrpc": "2.0", "id": req_id, "result": {"sessionId": sid}})
    elif method == "session/load":
        sid = params.get("sessionId")
        sessions[sid] = True
        send({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": sid,
                "update": {
                    "sessionUpdate": "agent_message_chunk",
                    "content": {"type": "text", "text": "REPLAYED_HISTORY"},
                },
            },
        })
        send({"jsonrpc": "2.0", "id": req_id, "result": {"sessionId": sid}})
    elif method == "session/cancel":
        sid = params.get("sessionId")
        if sid in cancel_events:
            cancel_events[sid].set()
    elif method == "session/prompt":
        sid = params.get("sessionId")
        blocks = params.get("prompt") or []
        text = "\n".join(b.get("text", "") for b in blocks if b.get("type") == "text")
        threading.Thread(target=handle_prompt, args=(req_id, sid, text), daemon=True).start()
"#;

    let tmp = TempDir::new("mux-lifecycle");
    let script = tmp.path().join("lifecycle_mock.py");
    fs::write(&script, LIFECYCLE_MOCK_PY).expect("write lifecycle mock");

    let pool = AcpMuxPool::new(tmp.path().join("mux-rt"), tmp.path().to_path_buf());
    let mux_sock = pool
        .ensure_mux_for_command(
            "lifecycle",
            "python3",
            vec!["-u".into(), script.display().to_string()],
            tmp.path(),
            None,
        )
        .expect("start mux");

    let bin = env!("CARGO_BIN_EXE_anix-agent");

    // 1. Start slow bridge A and kill it mid-prompt -> mux must send session/cancel ONLY for A,
    //    while bridge B completes cleanly on the exact same upstream PID.
    let inbox_a = tmp.path().join("inbox-a");
    let inbox_b = tmp.path().join("inbox-b");
    let reply_b = tmp.path().join("reply-b");
    let mut bridge_a = Command::new(bin)
        .args([
            "acp",
            "bridge",
            "--name",
            "lifecycle",
            "--mux-sock",
            &mux_sock.display().to_string(),
            "--inbox",
            &inbox_a.display().to_string(),
            "--cwd",
            &tmp.path().display().to_string(),
            "--no-mcp",
            "--poll-ms",
            "25",
            "--max-cycles",
            "1",
            "--",
            "python3",
            "-u",
            &script.display().to_string(),
        ])
        .spawn()
        .expect("spawn bridge_a");

    deliver_maildir(
        &inbox_a,
        &MaildirEnvelope {
            headers: MaildirHeaders {
                message_id: Some("slow-1".into()),
                ..Default::default()
            },
            body: "SLOW_TASK".into(),
        },
    );

    // Wait until bridge_a initialized upstream & claimed its slow prompt.
    let wait_deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < wait_deadline {
        let cur_count = fs::read_dir(inbox_a.join("cur"))
            .map(|rd| rd.count())
            .unwrap_or(0);
        if pool.upstream_pid("lifecycle").is_some() && cur_count > 0 {
            break;
        }
        thread::sleep(Duration::from_millis(30));
    }
    let pid_before_crash = pool.upstream_pid("lifecycle").expect("upstream running");
    thread::sleep(Duration::from_millis(120));
    let _ = bridge_a.kill();
    let _ = bridge_a.wait();

    // Bridge B verifies upstream survived AND cancelled bridge_a's session.
    let mut bridge_b = Command::new(bin)
        .args([
            "acp",
            "bridge",
            "--name",
            "lifecycle",
            "--mux-sock",
            &mux_sock.display().to_string(),
            "--inbox",
            &inbox_b.display().to_string(),
            "--cwd",
            &tmp.path().display().to_string(),
            "--no-mcp",
            "--poll-ms",
            "25",
            "--max-cycles",
            "1",
            "--",
            "python3",
            "-u",
            &script.display().to_string(),
        ])
        .spawn()
        .expect("spawn bridge_b");
    deliver_maildir(
        &inbox_b,
        &MaildirEnvelope {
            headers: MaildirHeaders {
                message_id: Some("chk-1".into()),
                reply_to: Some(reply_b.display().to_string()),
                ..Default::default()
            },
            body: "CHECK_CANCELLED".into(),
        },
    );
    let rb = wait_for_maildir_envelope(&reply_b, Duration::from_secs(10));
    assert!(bridge_b.wait().expect("wait b").success());
    assert!(
        rb.body.contains(&format!("PID={pid_before_crash}|")),
        "bridge B must stay on same upstream PID, got: {}",
        rb.body
    );
    assert!(
        rb.body.contains("CANCELLED=lc-1"),
        "disconnecting bridge A must auto-cancel lc-1, got: {}",
        rb.body
    );

    // 2. Resume `lc-1` via `--resume-session` through the same mux.
    let inbox_r = tmp.path().join("inbox-resume");
    let reply_r = tmp.path().join("reply-resume");
    let mut bridge_r = Command::new(bin)
        .args([
            "acp",
            "bridge",
            "--name",
            "lifecycle",
            "--mux-sock",
            &mux_sock.display().to_string(),
            "--resume-session",
            "lc-1",
            "--inbox",
            &inbox_r.display().to_string(),
            "--cwd",
            &tmp.path().display().to_string(),
            "--no-mcp",
            "--poll-ms",
            "25",
            "--max-cycles",
            "1",
            "--",
            "python3",
            "-u",
            &script.display().to_string(),
        ])
        .spawn()
        .expect("spawn bridge_r");
    deliver_maildir(
        &inbox_r,
        &MaildirEnvelope {
            headers: MaildirHeaders {
                message_id: Some("res-1".into()),
                reply_to: Some(reply_r.display().to_string()),
                ..Default::default()
            },
            body: "AFTER_RESUME".into(),
        },
    );
    let rr = wait_for_maildir_envelope(&reply_r, Duration::from_secs(10));
    assert!(bridge_r.wait().expect("wait r").success());
    assert_eq!(
        rr.body,
        format!("PID={pid_before_crash}|SID=lc-1|TEXT=AFTER_RESUME")
    );

    // 3. Crash the shared upstream process (`SIGKILL`) -> next bridge must auto-respawn a fresh PID.
    unsafe {
        libc::kill(pid_before_crash as libc::pid_t, libc::SIGKILL);
    }
    let crash_deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < crash_deadline && pool.upstream_pid("lifecycle").is_some() {
        thread::sleep(Duration::from_millis(25));
    }
    assert!(
        pool.upstream_pid("lifecycle").is_none(),
        "mux must detect dead upstream after SIGKILL"
    );

    let inbox_c = tmp.path().join("inbox-recover");
    let reply_c = tmp.path().join("reply-recover");
    let mut bridge_c = Command::new(bin)
        .args([
            "acp",
            "bridge",
            "--name",
            "lifecycle",
            "--mux-sock",
            &mux_sock.display().to_string(),
            "--inbox",
            &inbox_c.display().to_string(),
            "--cwd",
            &tmp.path().display().to_string(),
            "--no-mcp",
            "--poll-ms",
            "25",
            "--max-cycles",
            "1",
            "--",
            "python3",
            "-u",
            &script.display().to_string(),
        ])
        .spawn()
        .expect("spawn bridge_c");
    deliver_maildir(
        &inbox_c,
        &MaildirEnvelope {
            headers: MaildirHeaders {
                message_id: Some("rec-1".into()),
                reply_to: Some(reply_c.display().to_string()),
                ..Default::default()
            },
            body: "RECOVERED".into(),
        },
    );
    let rc = wait_for_maildir_envelope(&reply_c, Duration::from_secs(10));
    assert!(bridge_c.wait().expect("wait c").success());
    let pid_after_crash = pool.upstream_pid("lifecycle").expect("respawned upstream");
    assert_ne!(pid_after_crash, pid_before_crash);
    assert_eq!(
        rc.body,
        format!("PID={pid_after_crash}|SID=lc-1|TEXT=RECOVERED")
    );

    pool.shutdown();
}

/// Live end-to-end smoke test against real local `agy` and `codex` CLIs via `AcpMuxPool`.
/// Run manually with:
/// `cargo test --test acp_e2e live_mux_pool_real_agy_and_codex -- --ignored --nocapture`
#[cfg(unix)]
#[ignore]
#[test]
fn live_mux_pool_real_agy_and_codex() {
    use anix_acp::mux::AcpMuxPool;

    fn run_live_profile(profile: &str) {
        let tmp = TempDir::new(&format!("live-mux-{profile}"));
        let dir_a = tmp.path().join("ws-a");
        let dir_b = tmp.path().join("ws-b");
        fs::create_dir_all(&dir_a).unwrap();
        fs::create_dir_all(&dir_b).unwrap();
        fs::write(dir_a.join("marker.txt"), "MARKER_ALPHA_111\n").unwrap();
        fs::write(dir_b.join("marker.txt"), "MARKER_BETA_222\n").unwrap();

        let inbox_a = tmp.path().join("inbox-a");
        let reply_a = tmp.path().join("reply-a");
        let log_a = tmp.path().join("log-a.jsonl");
        let inbox_b = tmp.path().join("inbox-b");
        let reply_b = tmp.path().join("reply-b");
        let log_b = tmp.path().join("log-b.jsonl");

        let pool = AcpMuxPool::new(tmp.path().join("mux-rt"), tmp.path().to_path_buf());
        let mux_sock = pool
            .ensure_mux_socket(profile)
            .expect("ensure_mux_socket")
            .expect("profile must have multiplex = true");

        let bin = env!("CARGO_BIN_EXE_anix-agent");
        let t0 = Instant::now();
        let mut bridge_a = Command::new(bin)
            .args([
                "acp",
                "bridge",
                "--profile",
                profile,
                "--mux-sock",
                &mux_sock.display().to_string(),
                "--inbox",
                &inbox_a.display().to_string(),
                "--cwd",
                &dir_a.display().to_string(),
                "--log",
                &log_a.display().to_string(),
                "--permission",
                "readonly",
                "--no-mcp",
                "--poll-ms",
                "30",
                "--max-cycles",
                "1",
            ])
            .spawn()
            .expect("spawn bridge_a");

        let mut bridge_b = Command::new(bin)
            .args([
                "acp",
                "bridge",
                "--profile",
                profile,
                "--mux-sock",
                &mux_sock.display().to_string(),
                "--inbox",
                &inbox_b.display().to_string(),
                "--cwd",
                &dir_b.display().to_string(),
                "--log",
                &log_b.display().to_string(),
                "--permission",
                "readonly",
                "--no-mcp",
                "--poll-ms",
                "30",
                "--max-cycles",
                "1",
            ])
            .spawn()
            .expect("spawn bridge_b");

        deliver_maildir(
            &inbox_a,
            &MaildirEnvelope {
                headers: MaildirHeaders {
                    message_id: Some("live-a1".into()),
                    reply_to: Some(reply_a.display().to_string()),
                    ..Default::default()
                },
                body: "Reply with ONLY the exact token LIVE_ALPHA_42 and nothing else.".into(),
            },
        );
        deliver_maildir(
            &inbox_b,
            &MaildirEnvelope {
                headers: MaildirHeaders {
                    message_id: Some("live-b1".into()),
                    reply_to: Some(reply_b.display().to_string()),
                    ..Default::default()
                },
                body: "Reply with ONLY the exact token LIVE_BETA_99 and nothing else.".into(),
            },
        );

        let ra = wait_for_maildir_envelope(&reply_a, Duration::from_secs(90));
        let rb = wait_for_maildir_envelope(&reply_b, Duration::from_secs(90));
        let elapsed_pair = t0.elapsed();
        assert!(bridge_a.wait().unwrap().success());
        assert!(bridge_b.wait().unwrap().success());

        let pid1 = pool
            .upstream_pid(profile)
            .expect("shared upstream PID must be running");
        eprintln!(
            "[{profile}] pair finished in {:.2}s on single shared PID={pid1}: A={:?}, B={:?}",
            elapsed_pair.as_secs_f64(),
            ra.body.trim(),
            rb.body.trim()
        );
        assert!(
            ra.body.contains("LIVE_ALPHA_42"),
            "[{profile}] unexpected A reply: {}",
            ra.body
        );
        assert!(
            !ra.body.contains("LIVE_BETA_99"),
            "[{profile}] cross-talk in A reply: {}",
            ra.body
        );
        assert!(
            rb.body.contains("LIVE_BETA_99"),
            "[{profile}] unexpected B reply: {}",
            rb.body
        );
        assert!(
            !rb.body.contains("LIVE_ALPHA_42"),
            "[{profile}] cross-talk in B reply: {}",
            rb.body
        );

        // Extract session_id from log_a and test `--resume-session` through the SAME shared PID.
        let sid_a = fs::read_to_string(&log_a)
            .unwrap()
            .lines()
            .filter_map(|l| serde_json::from_str::<Value>(l).ok())
            .find_map(|v| {
                v.get("session_id")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
            })
            .expect("session_id in log_a");

        let inbox_r = tmp.path().join("inbox-r");
        let reply_r = tmp.path().join("reply-r");
        let mut bridge_r = Command::new(bin)
            .args([
                "acp",
                "bridge",
                "--profile",
                profile,
                "--mux-sock",
                &mux_sock.display().to_string(),
                "--resume-session",
                &sid_a,
                "--inbox",
                &inbox_r.display().to_string(),
                "--cwd",
                &dir_a.display().to_string(),
                "--permission",
                "readonly",
                "--no-mcp",
                "--poll-ms",
                "30",
                "--max-cycles",
                "1",
            ])
            .spawn()
            .expect("spawn bridge_r");
        deliver_maildir(
            &inbox_r,
            &MaildirEnvelope {
                headers: MaildirHeaders {
                    message_id: Some("live-r1".into()),
                    reply_to: Some(reply_r.display().to_string()),
                    ..Default::default()
                },
                body: "Reply with ONLY the exact token RESUME_OK_77 and nothing else.".into(),
            },
        );
        let rr = wait_for_maildir_envelope(&reply_r, Duration::from_secs(90));
        assert!(bridge_r.wait().unwrap().success());
        let pid2 = pool
            .upstream_pid(profile)
            .expect("shared upstream PID must remain alive after resume");
        assert_eq!(
            pid1, pid2,
            "[{profile}] resume must reuse same upstream PID"
        );
        eprintln!(
            "[{profile}] resume sid={sid_a} succeeded on SAME PID={pid2}: {:?}",
            rr.body.trim()
        );
        assert!(
            rr.body.contains("RESUME_OK_77"),
            "[{profile}] unexpected resume reply: {}",
            rr.body
        );

        pool.shutdown();
        assert!(pool.upstream_pid(profile).is_none());
    }

    run_live_profile("agy");
    run_live_profile("codex");
}
