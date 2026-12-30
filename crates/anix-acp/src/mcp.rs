//! Stateless stdio MCP Server (`anix-acp mcp`) injected into ACP sessions via `session/new` /
//! `session/load` (`mcpServers`).
//!
//! Routes orchestration tools (`list_agents`, `delegate`, `send`, `wait`, `approve`, `cancel`)
//! to `anix-agent daemon` over `ANIX_HOST_WEB_SOCK` (never writing diagnostics to `stdout`).

use std::io::{self, BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::supervisor::{DelegateRequest, discover_agents, run_once};

const MCP_PROTOCOL_FALLBACK: &str = "2024-11-05";
/// Static MCP server version so routine `anix-agent` patch releases do not gratuitously
/// invalidate LLM prompt prefix caches when MCP tool schemas are unchanged.
const MCP_SERVER_VERSION: &str = "1";

/// Run the stdio MCP server loop until EOF on stdin.
pub fn run_mcp_stdio() -> Result<(), String> {
    let host_web_sock = resolve_host_web_sock();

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
                            "version": MCP_SERVER_VERSION,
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
                let (text, is_error) = handle_tool_call(host_web_sock.as_deref(), name, args);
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

use crate::mcp_schema::{build_mcp_instructions, tool_definitions};

fn resolve_host_web_sock() -> Option<PathBuf> {
    if let Ok(raw) = std::env::var("ANIX_HOST_WEB_SOCK") {
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            return Some(PathBuf::from(trimmed));
        }
    }
    let default_sock =
        workbench_proto::host_web_socket_path(&workbench_proto::default_host_socket_path());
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
        let bare_sid = obj
            .get("id")
            .or_else(|| obj.get("session_id"))
            .and_then(Value::as_str)
            .map(str::to_owned);
        if let Some(sid) = bare_sid
            && !sid.contains(':')
        {
            obj.insert("id".to_owned(), json!(format!("{n}:{sid}")));
        }
        obj.insert("node".to_owned(), json!(n));
    }
}

fn handle_tool_call(host_web_sock: Option<&Path>, name: &str, args: Value) -> (String, bool) {
    // 1. Authoritative path: daemon-backed Workbench delegation (first-class sessions + cross-node Hive).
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

    // 2. Standalone one-shot fallback when `anix-agent daemon` is not running.
    match name {
        "list_agents" => {
            let out = json!({ "agents": discover_agents() });
            (
                serde_json::to_string_pretty(&out).unwrap_or_else(|_| "{}".into()),
                false,
            )
        }
        "delegate" => {
            if let Some(node) = args
                .get("node")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("local"))
            {
                return (
                    format!(
                        "delegating to remote node `{node}` requires a running `anix-agent daemon`"
                    ),
                    true,
                );
            }
            let explicit_cwd = match args
                .get("cwd")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                Some(raw) => {
                    let p = PathBuf::from(raw);
                    if !p.is_dir() {
                        return (
                            format!("target cwd `{raw}` does not exist or is not a directory"),
                            true,
                        );
                    }
                    Some(p)
                }
                None => None,
            };
            match serde_json::from_value::<DelegateRequest>(args) {
                Ok(dreq) => {
                    let cwd = explicit_cwd.unwrap_or_else(|| {
                        std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
                    });
                    match run_once(dreq, &cwd, None) {
                        Ok(snap) => (
                            serde_json::to_string_pretty(&snap).unwrap_or_else(|_| "{}".into()),
                            false,
                        ),
                        Err(err) => (err, true),
                    }
                }
                Err(err) => (format!("invalid delegate arguments: {err}"), true),
            }
        }
        _ => (
            format!("tool `{name}` requires a running `anix-agent daemon` (`ANIX_HOST_WEB_SOCK`)"),
            true,
        ),
    }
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
            let mut bots = Vec::new();
            if let Ok((200, body)) =
                daemon_ipc_json(web_sock, "GET", "/api/cluster/bots", None, 5)
                && let Ok(parsed) = serde_json::from_str::<Value>(&body)
                && let Some(arr) = parsed.get("bots").and_then(Value::as_array)
            {
                bots = arr.clone();
            }
            Ok(json!({
                "mode": "workbench_daemon",
                "agents": discover_agents(),
                "bots": bots,
                "nodes": nodes,
                "workspace_modes": ["direct", "worktree"],
                "policies": ["plan", "ask", "auto"],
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
            let cwd_hint = args
                .get("cwd")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let policy_hint = args
                .get("policy")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());
            validate_mcp_remote_delegate_cwd(node, policy_hint, cwd_hint)?;
            // When delegating to a remote Hive node, `args["cwd"]` is a path on the REMOTE machine
            // and must not be used to guess which LOCAL session is calling `delegate`.
            let local_cwd_hint = if node.is_some() { None } else { cwd_hint };
            let resolved_parent_sid =
                infer_local_parent_id(web_sock, explicit_parent.as_deref(), local_cwd_hint);
            if let Some(obj) = payload.as_object_mut() {
                obj.insert("delegated_by".to_owned(), json!("mcp:anix"));
                if !obj.contains_key("parent_session_id")
                    && let Some(ref pid) = resolved_parent_sid
                {
                    obj.insert("parent_session_id".to_owned(), json!(pid));
                }
                if node.is_some()
                    && !obj.contains_key("parent_node")
                    && let Some(local_node) = fetch_local_hive_node_id(web_sock)
                {
                    obj.insert("parent_node".to_owned(), json!(local_node));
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
                .unwrap_or(0)
                .clamp(0, 120);
            let in_reply_to = args
                .get("in_reply_to")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let intent_raw = args
                .get("intent")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let intent = match intent_raw {
                Some(raw) => match workbench_proto::AgentMessageIntent::parse_str(raw) {
                    Some(
                        i @ (workbench_proto::AgentMessageIntent::Request
                        | workbench_proto::AgentMessageIntent::Notice
                        | workbench_proto::AgentMessageIntent::Reply),
                    ) => i,
                    _ => {
                        return Err(format!(
                            "invalid `intent` `{raw}` (expected `request`, `notice`, or `reply`)"
                        ));
                    }
                },
                None if in_reply_to.is_some() => workbench_proto::AgentMessageIntent::Reply,
                None => workbench_proto::AgentMessageIntent::Request,
            };
            let default_steer = intent != workbench_proto::AgentMessageIntent::Reply;
            let steer = args
                .get("steer")
                .and_then(Value::as_bool)
                .unwrap_or(default_steer);
            let env_from_sid = std::env::var("ANIX_SESSION_ID")
                .ok()
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty());
            let explicit_from = args
                .get("from_session")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .or(env_from_sid);

            match workbench_proto::parse_send_target(raw_id)? {
                workbench_proto::ParsedSendTarget::Bot { node, bot_id } => {
                    let from_session =
                        infer_local_send_caller(web_sock, explicit_from.as_deref(), None);
                    let mut obj = build_send_payload(
                        message,
                        wait_s,
                        steer,
                        from_session.as_deref(),
                        Some(intent),
                        in_reply_to,
                    );
                    if let Some(map) = obj.as_object_mut() {
                        map.insert("target".to_owned(), json!(raw_id));
                        if let Some(ref n) = node {
                            map.insert("node".to_owned(), json!(n));
                        }
                        map.insert("source".to_owned(), json!("mcp:send"));
                    }
                    let payload = obj.to_string();
                    let (status, resp_body) = daemon_ipc_json(
                        web_sock,
                        "POST",
                        "/api/cluster/bots/send",
                        Some(&payload),
                        wait_s + 30,
                    )?;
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
                    if let Some(obj) = parsed.as_object_mut()
                        && !obj.contains_key("bot_id")
                    {
                        obj.insert("bot_id".to_owned(), json!(bot_id));
                    }
                    Ok(parsed)
                }
                workbench_proto::ParsedSendTarget::Session { node, session_id } => {
                    let node_ref = node.as_deref();
                    let exclude_local_sid = if node_ref.is_none() {
                        Some(session_id.as_str())
                    } else {
                        None
                    };
                    let mut from_session = infer_local_send_caller(
                        web_sock,
                        explicit_from.as_deref(),
                        exclude_local_sid,
                    );
                    if node_ref.is_some()
                        && let Some(local_sid) = from_session.as_ref()
                        && !local_sid.contains(':')
                        && let Some(local_node) = fetch_local_hive_node_id(web_sock)
                    {
                        from_session = Some(format!("{local_node}:{local_sid}"));
                    }
                    let prefix = daemon_node_prefix(node_ref);
                    let path = format!("{prefix}/api/sessions/{session_id}/send");
                    let payload = build_send_payload(
                        message,
                        wait_s,
                        steer,
                        from_session.as_deref(),
                        Some(intent),
                        in_reply_to,
                    )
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
                    decorate_remote_snapshot(&mut parsed, node_ref);
                    Ok(parsed)
                }
            }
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
            let env_wait_caller = std::env::var("ANIX_SESSION_ID")
                .ok()
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty());
            let wait_caller = infer_local_wait_caller(web_sock, env_wait_caller.as_deref());
            if ids.is_empty()
                && let Ok((200, body)) = daemon_ipc_json(web_sock, "GET", "/api/sessions", None, 10)
                && let Ok(arr) = serde_json::from_str::<Vec<Value>>(&body)
            {
                for item in arr {
                    let is_busy = item
                        .get("is_busy")
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                    let parent_sid = item
                        .get("parent_session_id")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty());
                    let is_del = item.get("delegated_by").is_some_and(|v| !v.is_null())
                        || parent_sid.is_some();
                    let owned_by_caller = match wait_caller.as_deref() {
                        Some(caller) => parent_sid == Some(caller),
                        None => true,
                    };
                    if is_busy
                        && is_del
                        && owned_by_caller
                        && let Some(sid) = item.get("id").and_then(Value::as_str)
                    {
                        ids.push(sid.to_owned());
                    }
                }
            }
            if ids.is_empty() {
                return Ok(json!({ "children": [], "note": "no active delegated sessions" }));
            }
            let local_node_for_wait = if ids.iter().any(|r| parse_node_target(r).0.is_some()) {
                fetch_local_hive_node_id(web_sock)
            } else {
                None
            };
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
                let mut wait_body = serde_json::Map::new();
                wait_body.insert("timeout_s".to_owned(), json!(rem));
                if let Some(ref caller) = wait_caller {
                    let full_caller = if node.is_some()
                        && !caller.contains(':')
                        && let Some(ref ln) = local_node_for_wait
                    {
                        format!("{ln}:{caller}")
                    } else {
                        caller.clone()
                    };
                    wait_body.insert("from_session".to_owned(), json!(full_caller));
                }
                let payload = Value::Object(wait_body).to_string();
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
        "request_user_input_async" => {
            let title = args
                .get("title")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| "`title` is required".to_owned())?;
            let prompt = args
                .get("prompt")
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or("");
            let choices: Vec<String> = args
                .get("choices")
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
            let timeout_s = args
                .get("timeout_s")
                .or_else(|| args.get("timeout_secs"))
                .and_then(Value::as_u64);
            let explicit_sid = args
                .get("session_id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .or_else(|| {
                    std::env::var("ANIX_SESSION_ID")
                        .ok()
                        .map(|s| s.trim().to_owned())
                        .filter(|s| !s.is_empty())
                });
            let sid = infer_local_wait_caller(web_sock, explicit_sid.as_deref()).ok_or_else(
                || {
                    "unable to determine caller session_id (pass `session_id` explicitly or run inside an Anix session)".to_owned()
                },
            )?;
            let path = format!("/api/sessions/{sid}/questions");
            let mut body = json!({
                "title": title,
                "prompt": prompt,
                "choices": choices,
            });
            if let Some(t) = timeout_s
                && t > 0
                && let Some(obj) = body.as_object_mut()
            {
                obj.insert("timeout_s".to_owned(), json!(t));
            }
            let payload = body.to_string();
            let (status, resp_body) = daemon_ipc_json(web_sock, "POST", &path, Some(&payload), 15)?;
            let parsed: Value = serde_json::from_str(&resp_body)
                .unwrap_or_else(|_| json!({ "ok": status < 300, "raw": resp_body }));
            if status >= 400 || parsed.get("ok").and_then(Value::as_bool) == Some(false) {
                let err = parsed
                    .get("error")
                    .and_then(Value::as_str)
                    .unwrap_or(resp_body.trim())
                    .to_owned();
                return Err(err);
            }
            Ok(parsed)
        }
        "memory_grep" => {
            let query = args
                .get("query")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| "`query` is required".to_owned())?;
            let caller_sid = resolve_memory_caller_session(web_sock, &args);
            let explicit_bot = resolve_memory_bot_hint(&args);
            if caller_sid.is_none() && explicit_bot.is_none() {
                return Err(
                    "unable to determine caller session_id or bot_id for memory_grep".to_owned(),
                );
            }
            let mut body = serde_json::Map::new();
            body.insert("query".to_owned(), json!(query));
            if let Some(scope) = args
                .get("scope")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                body.insert("scope".to_owned(), json!(scope));
            }
            if let Some(days) = args.get("days").and_then(Value::as_u64) {
                body.insert("days".to_owned(), json!(days));
            }
            if let Some(limit) = args.get("limit").and_then(Value::as_u64) {
                body.insert("limit".to_owned(), json!(limit));
            }
            if let Some(ref sid) = caller_sid {
                body.insert("session_id".to_owned(), json!(sid));
            }
            if let Some(ref bid) = explicit_bot {
                body.insert("bot_id".to_owned(), json!(bid));
            }
            let payload = Value::Object(body).to_string();
            let (status, resp_body) =
                daemon_ipc_json(web_sock, "POST", "/api/memory/grep", Some(&payload), 20)?;
            let parsed: Value = serde_json::from_str(&resp_body)
                .unwrap_or_else(|_| json!({ "ok": status < 300, "raw": resp_body }));
            if status >= 400 || parsed.get("ok").and_then(Value::as_bool) == Some(false) {
                let err = parsed
                    .get("error")
                    .and_then(Value::as_str)
                    .unwrap_or(resp_body.trim())
                    .to_owned();
                return Err(err);
            }
            Ok(parsed)
        }
        "memory_describe" => {
            let target = args
                .get("target")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| "`target` is required".to_owned())?;
            let caller_sid = resolve_memory_caller_session(web_sock, &args);
            let explicit_bot = resolve_memory_bot_hint(&args);
            if caller_sid.is_none() && explicit_bot.is_none() {
                return Err(
                    "unable to determine caller session_id or bot_id for memory_describe"
                        .to_owned(),
                );
            }
            let mut body = serde_json::Map::new();
            body.insert("target".to_owned(), json!(target));
            if let Some(ref sid) = caller_sid {
                body.insert("session_id".to_owned(), json!(sid));
            }
            if let Some(ref bid) = explicit_bot {
                body.insert("bot_id".to_owned(), json!(bid));
            }
            let payload = Value::Object(body).to_string();
            let (status, resp_body) =
                daemon_ipc_json(web_sock, "POST", "/api/memory/describe", Some(&payload), 15)?;
            let parsed: Value = serde_json::from_str(&resp_body)
                .unwrap_or_else(|_| json!({ "ok": status < 300, "raw": resp_body }));
            if status >= 400 || parsed.get("ok").and_then(Value::as_bool) == Some(false) {
                let err = parsed
                    .get("error")
                    .and_then(Value::as_str)
                    .unwrap_or(resp_body.trim())
                    .to_owned();
                return Err(err);
            }
            Ok(parsed)
        }
        "memory_expand" => {
            let target_sid = args
                .get("session_id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| "`session_id` is required".to_owned())?;
            let seq_start = args
                .get("seq_start")
                .and_then(Value::as_u64)
                .ok_or_else(|| "`seq_start` is required".to_owned())?;
            let seq_end = args
                .get("seq_end")
                .and_then(Value::as_u64)
                .ok_or_else(|| "`seq_end` is required".to_owned())?;
            let caller_sid = resolve_memory_caller_session(web_sock, &json!({}));
            let explicit_bot = resolve_memory_bot_hint(&args);
            let mut body = serde_json::Map::new();
            body.insert("session_id".to_owned(), json!(target_sid));
            body.insert("seq_start".to_owned(), json!(seq_start));
            body.insert("seq_end".to_owned(), json!(seq_end));
            if let Some(mc) = args.get("max_chars").and_then(Value::as_u64) {
                body.insert("max_chars".to_owned(), json!(mc));
            }
            if let Some(ref sid) = caller_sid {
                body.insert("caller_session_id".to_owned(), json!(sid));
            }
            if let Some(ref bid) = explicit_bot {
                body.insert("bot_id".to_owned(), json!(bid));
            }
            let payload = Value::Object(body).to_string();
            let (status, resp_body) =
                daemon_ipc_json(web_sock, "POST", "/api/memory/expand", Some(&payload), 15)?;
            let parsed: Value = serde_json::from_str(&resp_body)
                .unwrap_or_else(|_| json!({ "ok": status < 300, "raw": resp_body }));
            if status >= 400 || parsed.get("ok").and_then(Value::as_bool) == Some(false) {
                let err = parsed
                    .get("error")
                    .and_then(Value::as_str)
                    .unwrap_or(resp_body.trim())
                    .to_owned();
                return Err(err);
            }
            Ok(parsed)
        }
        other => Err(format!("unknown tool `{other}`")),
    }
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
            let caps: Vec<String> = p
                .get("capabilities")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(Value::as_str)
                        .map(ToOwned::to_owned)
                        .collect()
                })
                .unwrap_or_default();
            if !caps.iter().any(|c| c == "spawn.agent") {
                continue;
            }
            let labels = p.get("labels").and_then(Value::as_object);
            let label_map: std::collections::BTreeMap<String, String> = labels
                .map(|m| {
                    m.iter()
                        .filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), s.to_owned())))
                        .collect()
                })
                .unwrap_or_default();
            if workbench_proto::is_edge_device_peer(id, &caps, &label_map) {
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
    workbench_proto::local_http_ipc_json(
        web_sock,
        method,
        path,
        body,
        Duration::from_secs(timeout_secs),
    )
    .map_err(|err| match err {
        workbench_proto::LocalIpcError::Connect(msg) => format!("IPC_CONNECT: {msg}"),
        other => format!("daemon {other}"),
    })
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

/// Fail-closed lookup of the local caller session ID so local and cross-node `delegate(...)`
/// preserve reactive parent ownership without silently inheriting permission policy.
fn infer_local_parent_id(
    web_sock: &Path,
    explicit_parent: Option<&str>,
    cwd_hint: Option<&str>,
) -> Option<String> {
    if let Some(pid) = explicit_parent.map(str::trim).filter(|s| !s.is_empty()) {
        return Some(pid.to_owned());
    }
    let (200, body) = daemon_ipc_json(web_sock, "GET", "/api/sessions", None, 5).ok()? else {
        return None;
    };
    let sessions = serde_json::from_str::<Vec<workbench_proto::SessionListItem>>(&body).ok()?;
    workbench_proto::resolve_delegated_parent_session_id(None, cwd_hint.map(Path::new), &sessions)
}

/// Fail-closed caller lookup for MCP `anix.send` so cross-session messages consistently carry
/// `[from session: ...]` provenance even when launched through a shared static MCP process.
/// When multiple local sessions are simultaneously busy and `ANIX_SESSION_ID` is absent, falls
/// back to matching the current working directory (`std::env::current_dir()`).
fn infer_local_send_caller(
    web_sock: &Path,
    explicit_from: Option<&str>,
    exclude_local_sid: Option<&str>,
) -> Option<String> {
    if let Some(raw) = explicit_from.map(str::trim).filter(|s| !s.is_empty()) {
        return Some(raw.to_owned());
    }
    let (200, body) = daemon_ipc_json(web_sock, "GET", "/api/sessions", None, 5).ok()? else {
        return None;
    };
    let sessions = serde_json::from_str::<Vec<workbench_proto::SessionListItem>>(&body).ok()?;
    let cwd = std::env::current_dir().ok();
    workbench_proto::resolve_active_mcp_caller_session_id_with_cwd(
        "send",
        None,
        exclude_local_sid,
        cwd.as_deref(),
        &sessions,
    )
}

fn infer_local_wait_caller(web_sock: &Path, explicit_from: Option<&str>) -> Option<String> {
    if let Some(raw) = explicit_from.map(str::trim).filter(|s| !s.is_empty()) {
        return Some(raw.to_owned());
    }
    let (200, body) = daemon_ipc_json(web_sock, "GET", "/api/sessions", None, 5).ok()? else {
        return None;
    };
    let sessions = serde_json::from_str::<Vec<workbench_proto::SessionListItem>>(&body).ok()?;
    let cwd = std::env::current_dir().ok();
    workbench_proto::resolve_active_mcp_caller_session_id_with_cwd(
        "wait",
        None,
        None,
        cwd.as_deref(),
        &sessions,
    )
}

fn resolve_memory_caller_session(web_sock: &Path, args: &Value) -> Option<String> {
    let explicit = args
        .get("session_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .or_else(|| {
            std::env::var("ANIX_SESSION_ID")
                .ok()
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty())
        });
    infer_local_wait_caller(web_sock, explicit.as_deref())
}

fn resolve_memory_bot_hint(args: &Value) -> Option<String> {
    args.get("bot_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .or_else(|| {
            std::env::var("ANIX_BOT_ID")
                .ok()
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty())
        })
}

fn validate_mcp_remote_delegate_cwd(
    node: Option<&str>,
    policy: Option<&str>,
    cwd: Option<&str>,
) -> Result<(), String> {
    if node.is_none() || cwd.is_some() {
        return Ok(());
    }
    let Some(raw_policy) = policy.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(());
    };
    if workbench_proto::policy_for_acp_mode(raw_policy) == workbench_proto::ApprovalPolicy::Plan {
        return Ok(());
    }
    Err(
        "remote writable delegation (`policy: ask|auto` on another node) requires an explicit `cwd` on the target machine; pass `cwd` explicitly or omit `policy` (`plan`) for read-only inspection"
            .to_owned(),
    )
}

fn build_send_payload(
    message: &str,
    wait_s: u64,
    steer: bool,
    from_session: Option<&str>,
    intent: Option<workbench_proto::AgentMessageIntent>,
    in_reply_to: Option<&str>,
) -> Value {
    let mut obj = serde_json::Map::new();
    obj.insert("text".to_owned(), json!(message));
    obj.insert("wait_s".to_owned(), json!(wait_s));
    obj.insert(
        "delivery".to_owned(),
        json!(if steer { "steer" } else { "queue" }),
    );
    if let Some(from) = from_session.map(str::trim).filter(|s| !s.is_empty()) {
        obj.insert("from_session".to_owned(), json!(from));
    }
    if let Some(it) = intent {
        obj.insert("intent".to_owned(), json!(it.as_str()));
    }
    if let Some(irt) = in_reply_to.map(str::trim).filter(|s| !s.is_empty()) {
        obj.insert("in_reply_to".to_owned(), json!(irt));
    }
    Value::Object(obj)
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
            10,
            "keep MCP minimal (list_agents/delegate/send/wait/approve/cancel/request_user_input_async/memory_grep/memory_describe/memory_expand)"
        );
        let delegate_props = &arr[1]["inputSchema"]["properties"];
        assert!(
            delegate_props.get("policy").is_some(),
            "delegate tool must expose optional permission `policy`"
        );
        assert!(
            delegate_props.get("parent_session_id").is_none(),
            "parent_session_id must be injected by host/env rather than exposed to LLMs"
        );
        assert_eq!(
            delegate_props["workspace"]["enum"],
            json!(["direct", "worktree"])
        );
        assert!(
            arr.iter().any(|t| t["name"] == "approve"),
            "MCP must expose `approve` tool for parent-owned subagent approvals"
        );
        assert!(
            arr.iter().any(|t| t["name"] == "request_user_input_async"),
            "MCP must expose `request_user_input_async` tool for non-blocking ask_user cards"
        );
        assert!(
            arr.iter().any(|t| t["name"] == "memory_grep"),
            "MCP must expose `memory_grep` tool"
        );
        assert!(
            arr.iter().any(|t| t["name"] == "memory_describe"),
            "MCP must expose `memory_describe` tool"
        );
        assert!(
            arr.iter().any(|t| t["name"] == "memory_expand"),
            "MCP must expose `memory_expand` tool"
        );

        let instr = build_mcp_instructions();
        assert!(instr.contains("memory_grep"));
        assert!(instr.contains("memory_describe"));
        assert!(instr.contains("memory_expand"));
        assert!(instr.contains("anix-agent hive exec"));
        assert!(instr.contains("anix-agent hive notify"));
        assert!(!instr.contains("--body"));
        assert!(instr.contains("anix-agent session"));
        assert!(instr.contains("--steer"));
        assert!(instr.contains("--node <peer>"));
        assert!(instr.contains("explicit `cwd`"));
        assert!(instr.contains("approve"));
        assert!(instr.contains("automatic wakeup"));

        assert!(validate_mcp_remote_delegate_cwd(None, Some("auto"), None).is_ok());
        assert!(validate_mcp_remote_delegate_cwd(Some("luthics-yii"), None, None).is_ok());
        assert!(validate_mcp_remote_delegate_cwd(Some("luthics-yii"), Some("plan"), None).is_ok());
        assert!(
            validate_mcp_remote_delegate_cwd(Some("luthics-yii"), Some("read-only"), None).is_ok()
        );
        assert!(validate_mcp_remote_delegate_cwd(Some("luthics-yii"), Some("auto"), None).is_err());
        assert!(validate_mcp_remote_delegate_cwd(Some("luthics-yii"), Some("ask"), None).is_err());
        assert!(
            validate_mcp_remote_delegate_cwd(Some("luthics-yii"), Some("auto"), Some("D:\\work"))
                .is_ok()
        );

        let send_tool = arr.iter().find(|t| t["name"] == "send").expect("send tool");
        let send_desc = send_tool["description"].as_str().unwrap_or("");
        assert!(send_desc.contains("wait_s: 0"));
        assert!(send_desc.contains("intent"));
        assert!(send_desc.contains("bot:<id>"));
        assert!(send_desc.contains("<node>/bot:<id>"));
        assert!(send_desc.contains("bot:<node>/<id>"));
        let list_tool = arr
            .iter()
            .find(|t| t["name"] == "list_agents")
            .expect("list_agents tool");
        assert!(
            list_tool["description"]
                .as_str()
                .unwrap_or("")
                .contains("bot:<id>")
        );
        assert!(instr.contains("anix-agent bot send"));
        assert!(instr.contains("bot:<id>"));
        assert_eq!(
            send_tool["inputSchema"]["properties"]["intent"]["enum"],
            json!(["request", "notice", "reply"])
        );

        let p_default = build_send_payload(
            "stop now",
            0,
            true,
            Some("s-caller"),
            Some(workbench_proto::AgentMessageIntent::Request),
            None,
        );
        assert_eq!(p_default["delivery"], "steer");
        assert_eq!(p_default["wait_s"], 0);
        assert_eq!(p_default["intent"], "request");

        let p_reply = build_send_payload(
            "done",
            0,
            false,
            Some("s-rd"),
            Some(workbench_proto::AgentMessageIntent::Reply),
            Some("pm-123"),
        );
        assert_eq!(p_reply["delivery"], "queue");
        assert_eq!(p_reply["intent"], "reply");
        assert_eq!(p_reply["in_reply_to"], "pm-123");
        assert_eq!(p_default["from_session"], "s-caller");
        let p_queue = build_send_payload(
            "after turn",
            45,
            false,
            None,
            Some(workbench_proto::AgentMessageIntent::Notice),
            None,
        );
        assert_eq!(p_queue["delivery"], "queue");
        assert_eq!(p_queue["intent"], "notice");
        assert!(p_queue.get("from_session").is_none());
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

    #[test]
    fn mcp_caller_resolution_disambiguates_concurrent_busy_sessions_by_cwd() {
        let mk = |id: &str, cwd: &str, busy: bool| workbench_proto::SessionListItem {
            id: id.to_owned(),
            title: id.to_owned(),
            cwd: cwd.to_owned(),
            is_current_project: false,
            created_at: String::new(),
            updated_at: String::new(),
            model: None,
            provider: None,
            acp_profile: None,
            acp_session_id: None,
            import_source: None,
            parent_session_id: None,
            parent_node: None,
            delegated_by: None,
            workspace_mode: None,
            policy: Some(workbench_proto::ApprovalPolicy::Auto),
            acp_mode: None,
            worktree_branch: None,
            worktree_repo_root: None,
            workflow_run_id: None,
            workflow_step_key: None,
            source: Some(format!("bot:{id}")),
            muted_in_sidebar: false,
            turn_count: 1,
            is_open: true,
            is_busy: busy,
            has_pending_approval: false,
            has_pending_elicitation: false,
            has_unread: false,
            last_preview: None,
            draft_preview: None,
            active_activity: None,
        };
        let sessions = vec![
            mk("s-bot-alpha", "/srv/bots/alpha", true),
            mk("s-bot-beta", "/srv/bots/beta", true),
            mk("s-bot-gamma", "/srv/bots/gamma", false),
        ];

        // Without cwd hint, two concurrent busy sessions fail closed (`None`).
        assert_eq!(
            workbench_proto::resolve_active_mcp_caller_session_id("send", None, None, &sessions),
            None
        );
        // With cwd matching bot beta (even a subdirectory inside it), resolves cleanly to `s-bot-beta`.
        assert_eq!(
            workbench_proto::resolve_active_mcp_caller_session_id_with_cwd(
                "send",
                None,
                None,
                Some(Path::new("/srv/bots/beta/work")),
                &sessions
            ),
            Some("s-bot-beta".to_owned())
        );
        // Unrelated cwd still fails closed (`None`).
        assert_eq!(
            workbench_proto::resolve_active_mcp_caller_session_id_with_cwd(
                "send",
                None,
                None,
                Some(Path::new("/tmp/unrelated")),
                &sessions
            ),
            None
        );
    }
}
