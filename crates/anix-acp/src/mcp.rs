//! Stateless stdio MCP Server (`anix-acp mcp`) injected into ACP sessions via `session/new` /
//! `session/load` (`mcpServers`).
//!
//! Acts purely as a thin JSON-RPC 2.0 stdio <-> `ANIX_ACP_CTL` UDS proxy to the parent
//! `anix-acp bridge` Supervisor. Never writes diagnostics to `stdout` (JSON-RPC only).

use std::io::{self, BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::supervisor::{DelegateRequest, discover_agents, run_once};

const MCP_PROTOCOL_FALLBACK: &str = "2024-11-05";

/// Run the stdio MCP server loop until EOF on stdin.
pub fn run_mcp_stdio(ctl_sock_override: Option<PathBuf>) -> Result<(), String> {
    let ctl_sock = ctl_sock_override.or_else(|| {
        std::env::var("ANIX_ACP_CTL")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .map(PathBuf::from)
    });
    let host_web_sock = if ctl_sock.is_none() {
        resolve_host_web_sock()
    } else {
        None
    };

    let stdin = io::stdin();
    let stdout = io::stdout();
    let mut out = stdout.lock();

    for line_res in BufReader::new(stdin.lock()).lines() {
        let line = match line_res {
            Ok(l) => l,
            Err(_) => break,
        };
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(msg) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };
        let id = msg.get("id").cloned();
        let method = msg.get("method").and_then(Value::as_str).unwrap_or("");
        let params = msg.get("params").cloned().unwrap_or_else(|| json!({}));

        let resp = match method {
            "initialize" => {
                let ver = params
                    .get("protocolVersion")
                    .and_then(Value::as_str)
                    .unwrap_or(MCP_PROTOCOL_FALLBACK);
                Some(json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": {
                        "protocolVersion": ver,
                        "capabilities": { "tools": {} },
                        "serverInfo": {
                            "name": "anix",
                            "version": env!("CARGO_PKG_VERSION"),
                        },
                        "instructions": build_mcp_instructions(),
                    }
                }))
            }
            "notifications/initialized" | "notifications/cancelled" => None,
            "ping" => id.map(|req_id| json!({ "jsonrpc": "2.0", "id": req_id, "result": {} })),
            "tools/list" => id.map(|req_id| {
                json!({
                    "jsonrpc": "2.0",
                    "id": req_id,
                    "result": { "tools": tool_definitions() }
                })
            }),
            "tools/call" => id.map(|req_id| {
                let name = params.get("name").and_then(Value::as_str).unwrap_or("");
                let args = params
                    .get("arguments")
                    .cloned()
                    .unwrap_or_else(|| json!({}));
                let (text, is_error) =
                    handle_tool_call(host_web_sock.as_deref(), ctl_sock.as_deref(), name, args);
                json!({
                    "jsonrpc": "2.0",
                    "id": req_id,
                    "result": {
                        "content": [{ "type": "text", "text": text }],
                        "isError": is_error,
                    }
                })
            }),
            _ => id.map(|req_id| {
                json!({
                    "jsonrpc": "2.0",
                    "id": req_id,
                    "error": { "code": -32601, "message": format!("method `{method}` not supported") }
                })
            }),
        };

        if let Some(frame) = resp
            && let Ok(encoded) = serde_json::to_string(&frame)
            && (writeln!(out, "{encoded}").is_err() || out.flush().is_err())
        {
            break;
        }
    }

    Ok(())
}

fn build_mcp_instructions() -> String {
    let sid_hint = std::env::var("ANIX_SESSION_ID")
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .map(|s| format!(" (current session: `{s}`)"))
        .unwrap_or_default();
    format!(
        "Running inside Anix Workbench (`anix-agent`){sid_hint}:\n\
         - Delegated subagents (local or remote Hive node): use `anix` MCP tools (`list_agents`, `delegate`, `send`, `wait`, `approve`, `cancel`). Delegated agents run as first-class Workbench sessions visible in WebUI/Hive; pass `cwd` explicitly when working in a specific repo, and optional `node` for cross-machine delegation.\n\
         - Reactive ownership (whoever spawns a subagent owns it): delegated subagents automatically wake you up when they finish, ask a clarifying question, or request command approval — after delegating long-running work, end your turn to wait for automatic wakeup instead of polling `wait` in a loop. Answer subagent questions via `send`; review and resolve subagent approval requests via `approve` (or ask the user in your own reply if human judgment is required).\n\
         - Multi-machine Hive cluster (PQ ACL-enforced CLI): `anix-agent hive status --json`, `anix-agent hive exec <node> -- <cmd>`, `anix-agent hive notify <node> --title <t> \"<body>\"`, `anix-agent hive inbox`.\n\
         - Local or remote sibling sessions (CLI): `anix-agent session [--node <peer>] list`, `anix-agent session [--node <peer>] read <id> --tail 10`, `anix-agent session [--node <peer>] send <id> \"<msg>\"` (use `--notify` to report passively without interrupting), `anix-agent session [--node <peer>] create|wait|cancel`."
    )
}

fn tool_definitions() -> Value {
    json!([
        {
            "name": "list_agents",
            "description": "List available coding agents (`codex`, `agy`, `claude`, `gemini`, native `anix`) and online Hive cluster nodes that accept cross-machine delegation via `delegate(node=...)`.",
            "inputSchema": {
                "type": "object",
                "properties": {},
                "required": []
            }
        },
        {
            "name": "delegate",
            "description": "Start a delegated subagent (`codex`, `agy`, `claude`, `gemini`, or native `anix`) as an independent Anix Workbench daemon session visible in WebUI, CLI, and Hive topology. Delegated sessions run independently and are NOT paused or cancelled by user chat or parent turn handoffs. Supports local or remote Hive `node`. Waits up to `wait_s` seconds (default 45s) and returns `{id, status, turns, resumable, summary, ...}` (remote IDs are prefixed `<node>:<session_id>`). Continue the same conversation via `send(id, message)`.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "profile": {
                        "type": "string",
                        "description": "Target agent backend: `codex`, `agy`, `claude`, `gemini`, or `anix`."
                    },
                    "task": {
                        "type": "string",
                        "description": "Self-contained task instructions (goal, constraints, expected output)."
                    },
                    "cwd": {
                        "type": "string",
                        "description": "Target working directory path (recommended: pass the repository/project root explicitly)."
                    },
                    "node": {
                        "type": "string",
                        "description": "Optional remote Hive node ID (from `list_agents`) to run this subagent on another machine."
                    },
                    "parent_session_id": {
                        "type": "string",
                        "description": "Optional parent Workbench session ID (auto-inferred when omitted)."
                    },
                    "title": {
                        "type": "string",
                        "description": "Optional short title shown in WebUI sidebar tree."
                    },
                    "workspace": {
                        "type": "string",
                        "enum": ["readonly", "worktree"],
                        "description": "`readonly` (default, safe inspection) or `worktree` (isolated git worktree branch; never auto-merged)."
                    },
                    "policy": {
                        "type": "string",
                        "description": "Optional permission policy (`auto`, `ask`, `plan`) or backend-native ACP mode ID (e.g. Codex `agent-full-access`, `workspace-write`, `agent`, `read-only`; Claude `acceptEdits`, `bypassPermissions`). When omitted: `readonly` defaults to `plan`; `worktree` inherits the parent session's policy (or target node default_mode)."
                    },
                    "model": {
                        "type": "string",
                        "description": "Optional target model ID (e.g. `gpt-6.2-sol`, `claude-opus-5-5`, or `provider/model` for `anix`)."
                    },
                    "effort": {
                        "type": "string",
                        "description": "Optional reasoning effort level (e.g. `low`, `medium`, `high`, `xhigh`, `max`)."
                    },
                    "context_files": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "Optional relevant file paths for the subagent to inspect."
                    },
                    "wait_s": {
                        "type": "integer",
                        "description": "Max seconds to wait synchronously before returning a handle (default 45, max 120)."
                    }
                },
                "required": ["profile", "task"]
            }
        },
        {
            "name": "send",
            "description": "Send a follow-up message to an existing delegated subagent (`id`, e.g. `s-abc123` or `luthics-yii:s-abc123`), resuming its exact conversation history and workspace. If the subagent is still running, messages safely queue for its next turn without cancelling it (or pass `steer: true` to use native non-cancelling mid-turn steering when supported). Waits up to `wait_s` seconds (default 45s).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "id": {
                        "type": "string",
                        "description": "Existing subagent ID returned by `delegate` (local `s-...` or remote `<node>:s-...`)."
                    },
                    "message": {
                        "type": "string",
                        "description": "Follow-up instruction or question for the subagent."
                    },
                    "steer": {
                        "type": "boolean",
                        "description": "Optional: when true and the subagent is busy, deliver immediately via native lossless mid-turn steering instead of queuing for the next turn (default false)."
                    },
                    "wait_s": {
                        "type": "integer",
                        "description": "Max seconds to wait synchronously before returning a handle (default 45, max 120)."
                    }
                },
                "required": ["id", "message"]
            }
        },
        {
            "name": "wait",
            "description": "Wait for one or more delegated Anix subagents to finish (supports both local `s-...` and remote `<node>:s-...` IDs).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "ids": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "Subagent IDs returned by `delegate` (omit or pass [] to wait on any active delegated session)."
                    },
                    "timeout_s": {
                        "type": "integer",
                        "description": "Max seconds to wait (default 45, max 120)."
                    }
                },
                "required": []
            }
        },
        {
            "name": "approve",
            "description": "Resolve a pending command/tool approval requested by a delegated Anix subagent (`id`, local `s-...` or remote `<node>:s-...`).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "id": {
                        "type": "string",
                        "description": "Subagent ID returned by `delegate` (local `s-...` or remote `<node>:s-...`)."
                    },
                    "approval_id": {
                        "type": "string",
                        "description": "Exact `approval_id` from the subagent approval wakeup or `wait` snapshot."
                    },
                    "action": {
                        "type": "string",
                        "enum": ["allow_once", "allow_always_session", "allow_always_persistent", "deny", "abort"],
                        "description": "Decision for the pending approval."
                    },
                    "reason": {
                        "type": "string",
                        "description": "Optional reason when denying or aborting."
                    }
                },
                "required": ["id", "approval_id", "action"]
            }
        },
        {
            "name": "cancel",
            "description": "Cancel/interrupt a running delegated Anix subagent by ID (local `s-...` or remote `<node>:s-...`).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "id": {
                        "type": "string",
                        "description": "Subagent ID returned by `delegate`."
                    }
                },
                "required": ["id"]
            }
        }
    ])
}

fn resolve_host_web_sock() -> Option<PathBuf> {
    if let Ok(raw) = std::env::var("ANIX_HOST_WEB_SOCK") {
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            return Some(PathBuf::from(trimmed));
        }
    }
    let state_home = std::env::var_os("XDG_STATE_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| workbench_proto::discover_home_dir().map(|h| h.join(".local").join("state")))?;
    let default_sock = state_home.join("anix-agent").join("host.web.sock");
    default_sock.exists().then_some(default_sock)
}

fn parse_node_target(raw_id: &str) -> (Option<&str>, &str) {
    let trimmed = raw_id.trim();
    if let Some((node, sid)) = trimmed.split_once(':')
        && node.len() >= 2
        && !sid.is_empty()
        && !node.contains('/')
        && !node.contains('\\')
        && !node.chars().any(char::is_whitespace)
    {
        return (Some(node), sid);
    }
    (None, trimmed)
}

fn daemon_node_prefix(node: Option<&str>) -> String {
    match node
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("local"))
    {
        Some(n) => format!("/api/nodes/{n}"),
        None => String::new(),
    }
}

fn decorate_remote_snapshot(val: &mut Value, node: Option<&str>) {
    let Some(n) = node
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("local"))
    else {
        return;
    };
    if let Some(obj) = val.as_object_mut() {
        if let Some(sid) = obj.get("id").and_then(Value::as_str).map(str::to_owned)
            && !sid.contains(':')
        {
            obj.insert("id".to_owned(), json!(format!("{n}:{sid}")));
        }
        obj.insert("node".to_owned(), json!(n));
    }
}

fn handle_tool_call(
    host_web_sock: Option<&Path>,
    ctl_sock: Option<&Path>,
    name: &str,
    args: Value,
) -> (String, bool) {
    // 1. Preferred: daemon-backed Workbench delegation (first-class sessions + cross-node Hive).
    if let Some(web_sock) = host_web_sock {
        match handle_daemon_tool_call(web_sock, name, args.clone()) {
            Ok(val) => {
                return (
                    serde_json::to_string_pretty(&val).unwrap_or_else(|_| "{}".into()),
                    false,
                );
            }
            Err(err) => {
                // Only fall back when the local daemon socket itself is unreachable.
                if !err.starts_with("IPC_CONNECT:") {
                    return (err, true);
                }
            }
        }
    }

    // 2. Legacy per-bridge Supervisor UDS (used by standalone `anix-acp bridge` & tests).
    if let Some(sock) = ctl_sock {
        match query_supervisor_uds(sock, name, args.clone()) {
            Ok(val) => {
                let ok = val.get("ok").and_then(Value::as_bool).unwrap_or(false);
                if ok {
                    let result = val.get("result").cloned().unwrap_or(Value::Null);
                    return (
                        serde_json::to_string_pretty(&result).unwrap_or_else(|_| "{}".into()),
                        false,
                    );
                }
                let err = val
                    .get("error")
                    .and_then(Value::as_str)
                    .unwrap_or("supervisor error");
                return (err.to_owned(), true);
            }
            Err(err) => {
                // Only fall back to standalone `run_once` if `delegate` or `list_agents` was called.
                if name == "list_agents" {
                    let fallback = json!({
                        "agents": discover_agents(),
                        "note": format!("supervisor UDS unavailable ({err}); standalone fallback"),
                    });
                    return (
                        serde_json::to_string_pretty(&fallback).unwrap_or_else(|_| "{}".into()),
                        false,
                    );
                }
                if name != "delegate" {
                    return (
                        format!("failed connecting to Anix supervisor UDS: {err}"),
                        true,
                    );
                }
            }
        }
    }

    // Standalone fallback when `ANIX_ACP_CTL` is not set or unreachable.
    match name {
        "list_agents" => {
            let out = json!({ "agents": discover_agents() });
            (
                serde_json::to_string_pretty(&out).unwrap_or_else(|_| "{}".into()),
                false,
            )
        }
        "delegate" => match serde_json::from_value::<DelegateRequest>(args) {
            Ok(dreq) => {
                let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
                match run_once(dreq, &cwd, None) {
                    Ok(snap) => (
                        serde_json::to_string_pretty(&snap).unwrap_or_else(|_| "{}".into()),
                        false,
                    ),
                    Err(err) => (err, true),
                }
            }
            Err(err) => (format!("invalid delegate arguments: {err}"), true),
        },
        _ => (
            format!("tool `{name}` requires an active Anix supervisor (`ANIX_ACP_CTL`)"),
            true,
        ),
    }
}

fn query_supervisor_uds(sock: &Path, op: &str, params: Value) -> Result<Value, String> {
    #[cfg(unix)]
    let mut stream = std::os::unix::net::UnixStream::connect(sock)
        .map_err(|e| format!("connect `{}` failed: {e}", sock.display()))?;
    #[cfg(not(unix))]
    let mut stream = {
        let raw = std::fs::read_to_string(sock)
            .map_err(|e| format!("read `{}` failed: {e}", sock.display()))?;
        let mut parts = raw.split_whitespace();
        let (Some(addr), Some(token)) = (parts.next(), parts.next()) else {
            return Err(format!(
                "malformed supervisor descriptor `{}`",
                sock.display()
            ));
        };
        let mut s = std::net::TcpStream::connect(addr)
            .map_err(|e| format!("connect `{addr}` failed: {e}"))?;
        let _ = s.set_nodelay(true);
        writeln!(s, "AUTH {token}")
            .and_then(|_| s.flush())
            .map_err(|e| format!("supervisor auth handshake failed: {e}"))?;
        s
    };

    let payload = json!({ "op": op, "params": params });
    let encoded = serde_json::to_string(&payload).map_err(|e| e.to_string())?;
    stream
        .write_all(format!("{encoded}\n").as_bytes())
        .and_then(|_| stream.flush())
        .map_err(|e| format!("write to supervisor failed: {e}"))?;

    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    let n = reader
        .read_line(&mut line)
        .map_err(|e| format!("read from supervisor failed: {e}"))?;
    if n == 0 {
        return Err("supervisor closed connection".to_owned());
    }
    serde_json::from_str(line.trim()).map_err(|e| format!("invalid supervisor response: {e}"))
}

fn handle_daemon_tool_call(web_sock: &Path, name: &str, args: Value) -> Result<Value, String> {
    match name {
        "list_agents" => {
            let mut nodes = Vec::new();
            if let Ok((200, body)) = daemon_ipc_json(web_sock, "GET", "/api/hive/status", None, 5)
                && let Ok(status) = serde_json::from_str::<Value>(&body)
            {
                nodes = extract_delegatable_nodes_from_hive_status(&status);
            }
            Ok(json!({
                "mode": "workbench_daemon",
                "agents": discover_agents(),
                "nodes": nodes,
                "workspace_modes": ["readonly", "worktree"],
            }))
        }
        "delegate" => {
            let node = args
                .get("node")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("local"));
            let wait_s = args
                .get("wait_s")
                .and_then(Value::as_u64)
                .unwrap_or(45)
                .clamp(1, 120);
            let mut payload = args.clone();
            let env_parent_sid = std::env::var("ANIX_SESSION_ID")
                .ok()
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty());
            let explicit_parent = args
                .get("parent_session_id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .or(env_parent_sid);
            let has_explicit_policy = args
                .get("policy")
                .and_then(Value::as_str)
                .map(str::trim)
                .is_some_and(|s| !s.is_empty());
            let is_worktree = args
                .get("workspace")
                .and_then(Value::as_str)
                .map(str::trim)
                .is_some_and(|w| {
                    w.eq_ignore_ascii_case("worktree") || w.eq_ignore_ascii_case("wt")
                });
            let cwd_hint = args
                .get("cwd")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let (resolved_parent_sid, inferred_parent_policy) =
                infer_local_parent_context(web_sock, explicit_parent.as_deref(), cwd_hint);
            if let Some(obj) = payload.as_object_mut() {
                obj.insert("delegated_by".to_owned(), json!("mcp:anix"));
                if !obj.contains_key("parent_session_id")
                    && let Some(ref pid) = resolved_parent_sid
                {
                    obj.insert("parent_session_id".to_owned(), json!(pid));
                }
                if node.is_some() {
                    if !obj.contains_key("parent_node")
                        && let Some(local_node) = fetch_local_hive_node_id(web_sock)
                    {
                        obj.insert("parent_node".to_owned(), json!(local_node));
                    }
                    if !has_explicit_policy
                        && is_worktree
                        && let Some(parent_pol) = inferred_parent_policy
                    {
                        obj.insert("policy".to_owned(), json!(parent_pol));
                    }
                }
            }
            let prefix = daemon_node_prefix(node);
            let path = format!("{prefix}/api/sessions/delegate");
            let body_str = serde_json::to_string(&payload).map_err(|e| e.to_string())?;
            let (status, resp_body) =
                daemon_ipc_json(web_sock, "POST", &path, Some(&body_str), wait_s + 25)?;
            let mut parsed: Value = serde_json::from_str(&resp_body)
                .unwrap_or_else(|_| json!({ "ok": status < 300, "raw": resp_body }));
            if status >= 400 || parsed.get("ok").and_then(Value::as_bool) == Some(false) {
                let err = parsed
                    .get("error")
                    .and_then(Value::as_str)
                    .unwrap_or(resp_body.trim())
                    .to_owned();
                return Err(err);
            }
            decorate_remote_snapshot(&mut parsed, node);
            Ok(parsed)
        }
        "send" => {
            let raw_id = args
                .get("id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| "`id` is required".to_owned())?;
            let message = args
                .get("message")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| "`message` must not be empty".to_owned())?;
            let wait_s = args
                .get("wait_s")
                .and_then(Value::as_u64)
                .unwrap_or(45)
                .clamp(1, 120);
            let steer = args.get("steer").and_then(Value::as_bool).unwrap_or(false);
            let (node, sid) = parse_node_target(raw_id);
            let prefix = daemon_node_prefix(node);
            let path = format!("{prefix}/api/sessions/{sid}/send");
            let payload = json!({
                "text": message,
                "wait_s": wait_s,
                "delivery": if steer { "steer" } else { "queue" },
            })
            .to_string();
            let (status, resp_body) =
                daemon_ipc_json(web_sock, "POST", &path, Some(&payload), wait_s + 25)?;
            let mut parsed: Value = serde_json::from_str(&resp_body)
                .unwrap_or_else(|_| json!({ "ok": status < 300, "raw": resp_body }));
            if status >= 400 || parsed.get("ok").and_then(Value::as_bool) == Some(false) {
                let err = parsed
                    .get("error")
                    .and_then(Value::as_str)
                    .unwrap_or(resp_body.trim())
                    .to_owned();
                return Err(err);
            }
            decorate_remote_snapshot(&mut parsed, node);
            Ok(parsed)
        }
        "wait" => {
            let timeout_s = args
                .get("timeout_s")
                .and_then(Value::as_u64)
                .unwrap_or(45)
                .clamp(1, 120);
            let mut ids: Vec<String> = args
                .get("ids")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned)
                        .collect()
                })
                .unwrap_or_default();
            if ids.is_empty()
                && let Ok((200, body)) = daemon_ipc_json(web_sock, "GET", "/api/sessions", None, 10)
                && let Ok(arr) = serde_json::from_str::<Vec<Value>>(&body)
            {
                for item in arr {
                    let is_busy = item
                        .get("is_busy")
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                    let is_del = item.get("delegated_by").is_some_and(|v| !v.is_null())
                        || item.get("parent_session_id").is_some_and(|v| !v.is_null());
                    if is_busy
                        && is_del
                        && let Some(sid) = item.get("id").and_then(Value::as_str)
                    {
                        ids.push(sid.to_owned());
                    }
                }
            }
            if ids.is_empty() {
                return Ok(json!({ "children": [], "note": "no active delegated sessions" }));
            }
            let deadline = Instant::now() + Duration::from_secs(timeout_s);
            let mut children = Vec::with_capacity(ids.len());
            for raw_id in ids {
                let rem = deadline
                    .saturating_duration_since(Instant::now())
                    .as_secs()
                    .max(1);
                let (node, sid) = parse_node_target(&raw_id);
                let prefix = daemon_node_prefix(node);
                let path = format!("{prefix}/api/sessions/{sid}/wait");
                let payload = json!({ "timeout_s": rem }).to_string();
                let (status, resp_body) =
                    daemon_ipc_json(web_sock, "POST", &path, Some(&payload), rem + 20)?;
                let mut parsed: Value = serde_json::from_str(&resp_body).unwrap_or_else(
                    |_| json!({ "ok": status < 300, "id": raw_id, "raw": resp_body }),
                );
                decorate_remote_snapshot(&mut parsed, node);
                children.push(parsed);
            }
            Ok(json!({ "children": children }))
        }
        "approve" => {
            let raw_id = args
                .get("id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| "`id` is required".to_owned())?;
            let approval_id = args
                .get("approval_id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| "`approval_id` is required".to_owned())?;
            let action = args
                .get("action")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| "`action` is required".to_owned())?;
            let reason = args
                .get("reason")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let (node, sid) = parse_node_target(raw_id);
            let prefix = daemon_node_prefix(node);
            let path = format!("{prefix}/api/sessions/{sid}/approve");
            let mut body = json!({
                "approval_id": approval_id,
                "action": action,
            });
            if let Some(r) = reason
                && let Some(obj) = body.as_object_mut()
            {
                obj.insert("reason".to_owned(), json!(r));
            }
            let payload = body.to_string();
            let (status, resp_body) = daemon_ipc_json(web_sock, "POST", &path, Some(&payload), 20)?;
            let mut parsed: Value = serde_json::from_str(&resp_body)
                .unwrap_or_else(|_| json!({ "ok": status < 300, "raw": resp_body }));
            if status >= 400 || parsed.get("ok").and_then(Value::as_bool) == Some(false) {
                let err = parsed
                    .get("error")
                    .and_then(Value::as_str)
                    .unwrap_or(resp_body.trim())
                    .to_owned();
                return Err(err);
            }
            decorate_remote_snapshot(&mut parsed, node);
            Ok(parsed)
        }
        "cancel" => {
            let raw_id = args
                .get("id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| "`id` is required".to_owned())?;
            let (node, sid) = parse_node_target(raw_id);
            let prefix = daemon_node_prefix(node);
            let path = format!("{prefix}/api/sessions/{sid}/cancel");
            let (status, resp_body) = daemon_ipc_json(web_sock, "POST", &path, None, 20)?;
            let mut parsed: Value = serde_json::from_str(&resp_body)
                .unwrap_or_else(|_| json!({ "ok": status < 300, "raw": resp_body }));
            if status >= 400 || parsed.get("ok").and_then(Value::as_bool) == Some(false) {
                let err = parsed
                    .get("error")
                    .and_then(Value::as_str)
                    .unwrap_or(resp_body.trim())
                    .to_owned();
                return Err(err);
            }
            decorate_remote_snapshot(&mut parsed, node);
            Ok(parsed)
        }
        other => Err(format!("unknown tool `{other}`")),
    }
}

fn is_edge_device_labels(labels: Option<&serde_json::Map<String, Value>>) -> bool {
    let Some(map) = labels else {
        return false;
    };
    if let Some(os) = map.get("os").and_then(Value::as_str)
        && matches!(
            os.to_ascii_lowercase().as_str(),
            "android"
                | "espidf"
                | "freertos"
                | "zephyr"
                | "embassy"
                | "wasm"
                | "mcu"
                | "iot"
                | "rtos"
        )
    {
        return true;
    }
    if let Some(rt) = map.get("runtime").and_then(Value::as_str) {
        let low = rt.to_ascii_lowercase();
        if low.contains("esp32")
            || low.contains("android")
            || low.contains("iot")
            || low.contains("mcu")
            || low.contains("light")
        {
            return true;
        }
    }
    for key in ["node_kind", "kind"] {
        if let Some(k) = map.get(key).and_then(Value::as_str)
            && matches!(
                k.to_ascii_lowercase().as_str(),
                "iot" | "light" | "edge" | "device"
            )
        {
            return true;
        }
    }
    false
}

/// Extract online coding-agent delegation nodes directly from the local daemon's in-memory
/// `GET /api/hive/status` snapshot (O(N), zero network crawl, excludes IoT/MCU/mobile devices).
fn extract_delegatable_nodes_from_hive_status(status: &Value) -> Vec<Value> {
    if status.get("enabled").and_then(Value::as_bool) != Some(true) {
        return Vec::new();
    }
    let Some(topo) = status.get("topology") else {
        return Vec::new();
    };
    let mut nodes = Vec::new();
    let local_id = topo
        .get("node_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    if let Some(id) = local_id {
        nodes.push(json!({
            "id": id,
            "is_local": true,
            "os": topo.get("os").and_then(Value::as_str),
            "arch": topo.get("arch").and_then(Value::as_str),
            "latency_ms": 0,
        }));
    }
    if let Some(peers) = topo.get("peers").and_then(Value::as_array) {
        for p in peers {
            let id = p.get("id").and_then(Value::as_str).unwrap_or("").trim();
            if id.is_empty() || local_id.is_some_and(|l| l == id) {
                continue;
            }
            if !p.get("enabled").and_then(Value::as_bool).unwrap_or(false) {
                continue;
            }
            let ep = p.get("endpoint").and_then(Value::as_str).unwrap_or("");
            if !ep.starts_with("anixh://") && !ep.starts_with("anixr://") {
                continue;
            }
            let has_spawn_agent = p
                .get("capabilities")
                .and_then(Value::as_array)
                .is_some_and(|caps| caps.iter().any(|c| c.as_str() == Some("spawn.agent")));
            if !has_spawn_agent {
                continue;
            }
            let labels = p.get("labels").and_then(Value::as_object);
            if is_edge_device_labels(labels) {
                continue;
            }
            let lat_ms = p
                .get("ewma_latency_ms")
                .and_then(Value::as_f64)
                .filter(|v| *v > 0.0)
                .map(|v| v.round() as u64);
            nodes.push(json!({
                "id": id,
                "is_local": false,
                "os": labels.and_then(|m| m.get("os")).and_then(Value::as_str),
                "arch": labels.and_then(|m| m.get("arch")).and_then(Value::as_str),
                "latency_ms": lat_ms,
            }));
        }
    }
    nodes
}

fn daemon_ipc_json(
    web_sock: &Path,
    method: &str,
    path: &str,
    body: Option<&str>,
    timeout_secs: u64,
) -> Result<(u16, String), String> {
    #[cfg(unix)]
    let (mut stream, auth_header) = {
        let s = std::os::unix::net::UnixStream::connect(web_sock)
            .map_err(|e| format!("IPC_CONNECT: connect `{}` failed: {e}", web_sock.display()))?;
        let _ = s.set_read_timeout(Some(Duration::from_secs(timeout_secs)));
        (s, String::new())
    };
    #[cfg(not(unix))]
    let (mut stream, auth_header) = {
        let raw = std::fs::read_to_string(web_sock)
            .map_err(|e| format!("IPC_CONNECT: read `{}` failed: {e}", web_sock.display()))?;
        let mut parts = raw.split_whitespace();
        let (Some(addr), Some(tok)) = (parts.next(), parts.next()) else {
            return Err(format!(
                "IPC_CONNECT: malformed descriptor `{}`",
                web_sock.display()
            ));
        };
        let s = std::net::TcpStream::connect(addr)
            .map_err(|e| format!("IPC_CONNECT: connect `{addr}` failed: {e}"))?;
        let _ = s.set_read_timeout(Some(Duration::from_secs(timeout_secs)));
        (s, format!("Authorization: Bearer {tok}\r\n"))
    };

    let body_bytes = body.unwrap_or("").as_bytes();
    let req = format!(
        "{method} {path} HTTP/1.1\r\nHost: localhost\r\n{auth_header}Content-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body_bytes.len()
    );
    stream
        .write_all(req.as_bytes())
        .and_then(|()| stream.write_all(body_bytes))
        .and_then(|()| stream.flush())
        .map_err(|e| format!("daemon IPC write failed: {e}"))?;

    let mut raw = String::new();
    stream
        .read_to_string(&mut raw)
        .map_err(|e| format!("daemon IPC read failed: {e}"))?;
    let (head, resp_body) = raw
        .split_once("\r\n\r\n")
        .ok_or_else(|| "malformed daemon IPC HTTP response".to_owned())?;
    let status = head
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|s| s.parse::<u16>().ok())
        .unwrap_or(500);
    let is_chunked = head.lines().any(|l| {
        l.to_ascii_lowercase().starts_with("transfer-encoding:")
            && l.to_ascii_lowercase().contains("chunked")
    });
    let decoded = if is_chunked {
        decode_http_chunked(resp_body)
    } else {
        resp_body.to_owned()
    };
    Ok((status, decoded))
}

fn fetch_local_hive_node_id(web_sock: &Path) -> Option<String> {
    let (200, body) = daemon_ipc_json(web_sock, "GET", "/api/hive/status", None, 5).ok()? else {
        return None;
    };
    let status: Value = serde_json::from_str(&body).ok()?;
    status
        .get("node_id")
        .or_else(|| status.get("topology").and_then(|t| t.get("node_id")))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

/// Best-effort lookup of the local caller session ID and permission policy (`"auto" | "ask" | "plan"`)
/// so both local and cross-node `delegate(...)` preserve parent ownership and worktree policy inheritance.
fn infer_local_parent_context(
    web_sock: &Path,
    explicit_parent: Option<&str>,
    cwd_hint: Option<&str>,
) -> (Option<String>, Option<String>) {
    let parent_id = if let Some(pid) = explicit_parent.map(str::trim).filter(|s| !s.is_empty()) {
        Some(pid.to_owned())
    } else if let Ok((200, body)) = daemon_ipc_json(web_sock, "GET", "/api/sessions", None, 5)
        && let Ok(arr) = serde_json::from_str::<Vec<Value>>(&body)
    {
        let busy: Vec<&Value> = arr
            .iter()
            .filter(|s| {
                s.get("is_busy").and_then(Value::as_bool) == Some(true)
                    && s.get("parent_session_id")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .is_none_or(str::is_empty)
                    && s.get("delegated_by")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .is_none_or(str::is_empty)
            })
            .collect();
        if let Some(want_cwd) = cwd_hint {
            let want_path = Path::new(want_cwd);
            if let Some(matched) = busy.iter().find(|s| {
                s.get("cwd")
                    .and_then(Value::as_str)
                    .is_some_and(|c| Path::new(c) == want_path)
            }) {
                matched.get("id").and_then(Value::as_str).map(str::to_owned)
            } else if let Some(matched) = busy
                .iter()
                .filter_map(|s| {
                    let c = Path::new(s.get("cwd").and_then(Value::as_str)?);
                    want_path
                        .starts_with(c)
                        .then_some((c.components().count(), *s))
                })
                .max_by_key(|(depth, _)| *depth)
                .map(|(_, s)| s)
            {
                matched.get("id").and_then(Value::as_str).map(str::to_owned)
            } else if busy.len() == 1 {
                busy[0].get("id").and_then(Value::as_str).map(str::to_owned)
            } else {
                None
            }
        } else if busy.len() == 1 {
            busy[0].get("id").and_then(Value::as_str).map(str::to_owned)
        } else {
            None
        }
    } else {
        None
    };

    let Some(parent_id) = parent_id else {
        return (None, None);
    };

    let path = format!("/api/sessions/{parent_id}?limit_turns=1");
    let policy = daemon_ipc_json(web_sock, "GET", &path, None, 5)
        .ok()
        .and_then(|(code, body)| (code == 200).then_some(body))
        .and_then(|body| serde_json::from_str::<Value>(&body).ok())
        .and_then(|snap| {
            let pol = snap.get("policy").and_then(Value::as_str)?.trim();
            matches!(pol, "auto" | "ask" | "plan").then(|| pol.to_owned())
        });
    (Some(parent_id), policy)
}

fn decode_http_chunked(raw: &str) -> String {
    let mut out = String::new();
    let mut rest = raw;
    while let Some((size_hex, after)) = rest.split_once("\r\n") {
        let Ok(n) = usize::from_str_radix(size_hex.trim().split(';').next().unwrap_or(""), 16)
        else {
            break;
        };
        if n == 0 || after.len() < n {
            break;
        }
        out.push_str(&after[..n]);
        rest = after[n..].strip_prefix("\r\n").unwrap_or(&after[n..]);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mcp_keeps_minimal_tool_set_and_exposes_cli_instructions() {
        let tools = tool_definitions();
        let arr = tools.as_array().expect("tools array");
        assert_eq!(
            arr.len(),
            6,
            "keep MCP minimal (list_agents/delegate/send/wait/approve/cancel)"
        );
        let delegate_props = &arr[1]["inputSchema"]["properties"];
        assert!(
            delegate_props.get("policy").is_some(),
            "delegate tool must expose optional permission `policy`"
        );
        assert!(
            arr.iter().any(|t| t["name"] == "approve"),
            "MCP must expose `approve` tool for parent-owned subagent approvals"
        );

        let instr = build_mcp_instructions();
        assert!(instr.contains("anix-agent hive exec"));
        assert!(instr.contains("anix-agent hive notify"));
        assert!(!instr.contains("--body"));
        assert!(instr.contains("anix-agent session"));
        assert!(instr.contains("--node <peer>"));
        assert!(instr.contains("approve"));
        assert!(instr.contains("automatic wakeup"));
    }

    #[test]
    fn list_agents_filters_out_iot_and_android_edge_devices_from_hive_status() {
        let status = json!({
            "enabled": true,
            "node_id": "luthicszhao-mb3",
            "topology": {
                "node_id": "luthicszhao-mb3",
                "os": "macos",
                "arch": "aarch64",
                "peers": [
                    {
                        "id": "luthics-yii",
                        "endpoint": "anixh://100.64.0.4:19001",
                        "enabled": true,
                        "ewma_latency_ms": 18.4,
                        "capabilities": ["exec.luthics-yii", "spawn.agent", "spawn.luthics-yii"],
                        "labels": { "os": "windows", "arch": "x86_64" }
                    },
                    {
                        "id": "esp32-s3",
                        "endpoint": "anixr://esp32-s3",
                        "enabled": true,
                        "ewma_latency_ms": 45.0,
                        "capabilities": ["esp32s3", "rgb_led", "describe.esp32-s3", "tool.esp32-s3"],
                        "labels": { "os": "espidf", "node_kind": "iot", "runtime": "anix-esp32-hive" }
                    },
                    {
                        "id": "pixel-9",
                        "endpoint": "anixr://pixel-9",
                        "enabled": true,
                        "ewma_latency_ms": 30.0,
                        "capabilities": ["android", "spawn.pixel-9", "describe.pixel-9", "tool.pixel-9"],
                        "labels": { "os": "android", "node_kind": "device", "runtime": "anix-android", "workbench_available": "true" }
                    },
                    {
                        "id": "offline-box",
                        "endpoint": "anixh://100.64.0.99:19001",
                        "enabled": false,
                        "capabilities": ["spawn.agent"],
                        "labels": { "os": "linux" }
                    }
                ]
            }
        });
        let nodes = extract_delegatable_nodes_from_hive_status(&status);
        let ids: Vec<&str> = nodes.iter().filter_map(|n| n["id"].as_str()).collect();
        assert_eq!(ids, vec!["luthicszhao-mb3", "luthics-yii"]);
    }

    #[test]
    fn parses_local_and_remote_node_session_targets() {
        assert_eq!(parse_node_target("s-abc123"), (None, "s-abc123"));
        assert_eq!(
            parse_node_target("luthics-yii:s-abc123"),
            (Some("luthics-yii"), "s-abc123")
        );
        assert_eq!(
            daemon_node_prefix(Some("luthics-yii")),
            "/api/nodes/luthics-yii"
        );
        assert_eq!(daemon_node_prefix(Some("local")), "");
        assert_eq!(daemon_node_prefix(None), "");

        let mut val = json!({ "id": "s-abc123", "status": "done" });
        decorate_remote_snapshot(&mut val, Some("luthics-yii"));
        assert_eq!(val["id"], "luthics-yii:s-abc123");
        assert_eq!(val["node"], "luthics-yii");
    }
}
