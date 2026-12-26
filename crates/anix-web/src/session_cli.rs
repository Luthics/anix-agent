//! CLI subcommand `anix-agent session` (inspect, message, create, wait, cancel, fork, ask).

use std::path::{Path, PathBuf};
use std::process::ExitCode;

use clap::{Args, Subcommand};
use workbench_core::hostclient::HostClient;

use crate::{local_web_ipc_json, local_web_ipc_json_timeout};

/// CLI arguments for `anix-agent session` (inspect & message local or remote workbench sessions).
#[derive(Debug, Clone, Args)]
pub struct SessionCliArgs {
    /// Target a remote Hive node instead of the local daemon (e.g. `--node luthics-yii` or `ANIX_NODE`).
    #[arg(long = "node", value_name = "NODE", global = true, env = "ANIX_NODE")]
    pub node: Option<String>,

    /// Custom host daemon attach socket path (defaults to `~/.local/state/anix-agent/host.sock`).
    #[arg(long = "socket", value_name = "PATH", global = true)]
    pub socket: Option<PathBuf>,

    #[command(subcommand)]
    pub action: SessionAction,
}

#[derive(Debug, Clone, Subcommand)]
pub enum SessionAction {
    /// List active and recent sessions managed by the local or remote (`--node`) daemon.
    List {
        /// Maximum sessions to display (0 = all).
        #[arg(long = "limit", default_value_t = 30)]
        limit: usize,
        /// Output raw JSON array.
        #[arg(long = "json")]
        json: bool,
    },
    /// Read the recent timeline of a session (read-only; does not interrupt running workers).
    Read {
        /// Session ID or unique prefix (e.g. `s-7130`).
        id: String,
        /// Number of recent user turns to include (0 = full retained history).
        #[arg(long = "tail", default_value_t = 10)]
        tail: usize,
        /// Print only the untruncated plain text of the last assistant reply (exits 1 if none).
        #[arg(long = "last-assistant")]
        last_assistant: bool,
        /// Output only objective `tool_call` records (name, cmd, exit_code, timestamps), stripping all assistant narration and reasoning.
        #[arg(long = "tools-only")]
        tools_only: bool,
        /// Output raw JSON snapshot (or filtered JSON when combined with `--last-assistant` / `--tools-only`).
        #[arg(long = "json")]
        json: bool,
    },
    /// Send a prompt or passive notification to a local or remote (`--node`) session.
    Send {
        /// Target session ID or unique prefix (e.g. `s-7130`).
        id: String,
        /// Deliver passively into the WebUI notification inbox instead of interrupting the target session.
        #[arg(long = "notify")]
        notify: bool,
        /// Optional title when using `--notify`.
        #[arg(long = "title")]
        title: Option<String>,
        /// Optional sender label (defaults to `$ANIX_SESSION_ID`).
        #[arg(long = "from")]
        from: Option<String>,
        /// Cross-session hop depth (auto-enforced max 2 to prevent infinite agent loops).
        #[arg(long = "hop", default_value_t = 0)]
        hop: u8,
        /// Deliver immediately mid-turn via native lossless steering when the target session is busy (no cancellation).
        #[arg(long = "steer")]
        steer: bool,
        /// Wait synchronously for the turn to complete (optional seconds, default 300, max 1800).
        #[arg(long = "wait", num_args = 0..=1, default_missing_value = "300", value_name = "SECS")]
        wait: Option<u64>,
        /// Caller-supplied idempotency key preventing duplicate turns across retries and restarts.
        #[arg(long = "message-id", value_name = "ID")]
        message_id: Option<String>,
        /// Read additional or full prompt text from stdin.
        #[arg(long = "stdin")]
        stdin: bool,
        /// Optional workflow run ID tag (defaults to `$ANIX_WF_RUN_ID`).
        #[arg(long = "run-id", value_name = "RUN_ID")]
        run_id: Option<String>,
        /// Optional workflow step key tag (defaults to `$ANIX_WF_STEP_KEY`).
        #[arg(long = "step-key", value_name = "STEP_KEY")]
        step_key: Option<String>,
        /// Validate final reply as JSON against a JSON Schema file (implies `--wait`, with 1 automatic repair turn).
        #[arg(long = "output-schema", value_name = "FILE")]
        output_schema: Option<PathBuf>,
        /// Wait for turn completion and print only the final assistant reply text to stdout.
        #[arg(long = "print-final")]
        print_final: bool,
        /// Emit structured machine-readable JSON (`status`, `exit`, `final_text`, `leaf_id_before`, `leaf_id_after`, `usage`).
        #[arg(long = "json")]
        json: bool,
        /// Message body to deliver (optional when `--stdin` is set).
        #[arg(num_args = 0..)]
        message: Vec<String>,
    },
    /// Create and delegate a new first-class Workbench session (local or `--node <peer>`).
    Create {
        /// Target agent backend (`agy`, `codex`, `claude`, `dsh`, or `anix`).
        #[arg(long = "profile", default_value = "anix")]
        profile: String,
        /// Target working directory (defaults to current working directory locally; REQUIRED with `--node` when `--policy` allows writes).
        #[arg(long = "cwd")]
        cwd: Option<String>,
        /// Workspace isolation mode (`direct` or `worktree`).
        #[arg(long = "workspace", default_value = "direct")]
        workspace: String,
        /// Permission policy (`plan`, `ask`, `auto`, or backend-native ACP mode ID; defaults to `plan`).
        #[arg(long = "policy", default_value = "plan")]
        policy: String,
        /// Optional model override.
        #[arg(long = "model")]
        model: Option<String>,
        /// Optional reasoning effort override.
        #[arg(long = "effort")]
        effort: Option<String>,
        /// Optional parent session ID (defaults to `$ANIX_SESSION_ID` outside workflows; pass `none` or `--no-parent` for an isolated root session).
        #[arg(long = "parent")]
        parent: Option<String>,
        /// Create an isolated root session without inheriting `$ANIX_SESSION_ID` or inferring any local parent session.
        #[arg(long = "no-parent")]
        no_parent: bool,
        /// Optional short title shown in WebUI sidebar tree.
        #[arg(long = "title")]
        title: Option<String>,
        /// Seconds to wait synchronously for the first turn (`0` = async return; defaults to 45, or 300 with `--output-schema`/`--print-final`; max 1800).
        #[arg(long = "wait", value_name = "SECS")]
        wait: Option<u64>,
        /// Optional caller-supplied idempotency key for the initial prompt.
        #[arg(long = "message-id", value_name = "ID")]
        message_id: Option<String>,
        /// Read additional or full initial task prompt from stdin.
        #[arg(long = "stdin")]
        stdin: bool,
        /// Optional workflow run ID tag (defaults to `$ANIX_WF_RUN_ID`).
        #[arg(long = "run-id", value_name = "RUN_ID")]
        run_id: Option<String>,
        /// Optional workflow step key tag (defaults to `$ANIX_WF_STEP_KEY`).
        #[arg(long = "step-key", value_name = "STEP_KEY")]
        step_key: Option<String>,
        /// Validate final reply as JSON against a JSON Schema file (with up to 1 automatic repair turn).
        #[arg(long = "output-schema", value_name = "FILE")]
        output_schema: Option<PathBuf>,
        /// Wait for the first turn to finish and print only the final assistant reply text (or validated JSON) to stdout.
        #[arg(long = "print-final")]
        print_final: bool,
        /// Output raw JSON response.
        #[arg(long = "json")]
        json: bool,
        /// Initial task prompt (optional when `--stdin` is set).
        #[arg(num_args = 0..)]
        task: Vec<String>,
    },
    /// Wait for a running session to complete its current turn.
    Wait {
        /// Target session ID or unique prefix (e.g. `s-7130`).
        id: String,
        /// Max seconds to wait (default 45, max 1800).
        #[arg(long = "timeout", default_value_t = 45)]
        timeout: u64,
        /// Output raw JSON response.
        #[arg(long = "json")]
        json: bool,
    },
    /// Cancel/interrupt a running session turn.
    Cancel {
        /// Target session ID or unique prefix (e.g. `s-7130`).
        id: String,
        /// Output raw JSON response.
        #[arg(long = "json")]
        json: bool,
    },
    /// Fork a session cleanly from the current or specified WAL leaf (for isolated workflow retries/branches).
    Fork {
        /// Source session ID or unique prefix (e.g. `s-7130`).
        id: String,
        /// Optional WAL leaf node ID to branch from (defaults to current head leaf).
        #[arg(long = "leaf")]
        leaf: Option<u64>,
        /// Optional title for the forked session.
        #[arg(long = "title")]
        title: Option<String>,
        /// Output raw JSON snapshot.
        #[arg(long = "json")]
        json: bool,
    },
    /// Ask the human user a non-blocking persistent question (`request_user_input_async`) pinned above the session chat composer.
    Ask {
        /// Short heading displayed on the persistent ask_user card.
        #[arg(long = "title")]
        title: String,
        /// Optional quick-reply choices (repeatable: `--choice "A" --choice "B"`).
        #[arg(long = "choice")]
        choice: Vec<String>,
        /// Optional target session ID (defaults to `$ANIX_SESSION_ID`).
        #[arg(long = "session")]
        session: Option<String>,
        /// Optional expiry in seconds (`0` = never expires).
        #[arg(long = "timeout", default_value_t = 0)]
        timeout: u64,
        /// Output raw JSON response.
        #[arg(long = "json")]
        json: bool,
        /// Detailed question or context prompt text.
        prompt: Vec<String>,
    },
}

/// Entry point for `anix-agent session`.
pub fn run_session(args: SessionCliArgs) -> ExitCode {
    let sock_path = args.socket.unwrap_or_else(HostClient::default_socket_path);
    let web_sock = HostClient::web_socket_path(&sock_path);
    let node = args
        .node
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    match args.action {
        SessionAction::List { limit, json } => run_session_list(&web_sock, node, limit, json),
        SessionAction::Read {
            id,
            tail,
            last_assistant,
            tools_only,
            json,
        } => run_session_read(&web_sock, node, &id, tail, last_assistant, tools_only, json),
        SessionAction::Send {
            id,
            notify,
            title,
            from,
            hop,
            steer,
            wait,
            message_id,
            stdin,
            run_id,
            step_key,
            output_schema,
            print_final,
            json,
            message,
        } => {
            let text = match read_cli_prompt_text(&message, stdin) {
                Ok(t) => t,
                Err(err) => {
                    eprintln!("anix-agent session send: {err}");
                    return ExitCode::from(2);
                }
            };
            run_session_send(
                &web_sock,
                node,
                &id,
                notify,
                title.as_deref(),
                from.as_deref(),
                hop,
                steer,
                wait,
                message_id.as_deref(),
                run_id.as_deref(),
                step_key.as_deref(),
                output_schema.as_deref(),
                print_final,
                json,
                &text,
            )
        }
        SessionAction::Create {
            profile,
            cwd,
            workspace,
            policy,
            model,
            effort,
            parent,
            no_parent,
            title,
            wait,
            message_id,
            stdin,
            run_id,
            step_key,
            output_schema,
            print_final,
            json,
            task,
        } => {
            let text = match read_cli_prompt_text(&task, stdin) {
                Ok(t) => t,
                Err(err) => {
                    eprintln!("anix-agent session create: {err}");
                    return ExitCode::from(2);
                }
            };
            run_session_create(
                &web_sock,
                node,
                &profile,
                cwd.as_deref(),
                &workspace,
                &policy,
                model.as_deref(),
                effort.as_deref(),
                parent.as_deref(),
                no_parent,
                title.as_deref(),
                wait,
                message_id.as_deref(),
                run_id.as_deref(),
                step_key.as_deref(),
                output_schema.as_deref(),
                print_final,
                json,
                &text,
            )
        }
        SessionAction::Wait { id, timeout, json } => {
            run_session_wait(&web_sock, node, &id, timeout, json)
        }
        SessionAction::Cancel { id, json } => run_session_cancel(&web_sock, node, &id, json),
        SessionAction::Fork {
            id,
            leaf,
            title,
            json,
        } => run_session_fork(&web_sock, node, &id, leaf, title.as_deref(), json),
        SessionAction::Ask {
            title,
            choice,
            session,
            timeout,
            json,
            prompt,
        } => run_session_ask(
            &web_sock,
            node,
            SessionAskOpts {
                explicit_sid: session.as_deref(),
                title: &title,
                choices: &choice,
                timeout_s: timeout,
                json_out: json,
                prompt: &prompt.join(" "),
            },
        ),
    }
}

struct SessionAskOpts<'a> {
    explicit_sid: Option<&'a str>,
    title: &'a str,
    choices: &'a [String],
    timeout_s: u64,
    json_out: bool,
    prompt: &'a str,
}

fn run_session_ask(web_sock: &Path, node: Option<&str>, opts: SessionAskOpts<'_>) -> ExitCode {
    let raw_sid = opts
        .explicit_sid
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .or_else(|| {
            std::env::var("ANIX_SESSION_ID")
                .ok()
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty())
        });
    let Some(raw_sid) = raw_sid else {
        eprintln!("anix-agent session ask: target session required (pass --session <id> or run inside an Anix session)");
        return ExitCode::from(2);
    };
    let sid = match resolve_session_id_prefix(web_sock, node, &raw_sid) {
        Ok(s) => s,
        Err(err) => {
            eprintln!("anix-agent session ask: {err}");
            return ExitCode::from(1);
        }
    };
    let path = format!("{}/api/sessions/{sid}/questions", session_api_prefix(node));
    let mut payload = serde_json::json!({
        "title": opts.title,
        "prompt": opts.prompt,
        "choices": opts.choices,
    });
    if opts.timeout_s > 0
        && let Some(obj) = payload.as_object_mut()
    {
        obj.insert("timeout_s".to_owned(), serde_json::json!(opts.timeout_s));
    }
    match local_web_ipc_json(web_sock, "POST", &path, Some(&payload.to_string())) {
        Ok((status, body)) if status < 300 => {
            if opts.json_out {
                println!("{body}");
            } else {
                let qid = serde_json::from_str::<serde_json::Value>(&body)
                    .ok()
                    .and_then(|v| v.get("request_id").and_then(|x| x.as_str()).map(str::to_owned))
                    .unwrap_or_else(|| "ok".into());
                println!("{{\"accepted\":true,\"request_id\":\"{qid}\",\"session_id\":\"{sid}\"}}");
            }
            ExitCode::SUCCESS
        }
        Ok((status, body)) => {
            eprintln!("anix-agent session ask: HTTP {status}: {body}");
            ExitCode::from(1)
        }
        Err(err) => {
            eprintln!("anix-agent session ask: {err}");
            ExitCode::from(1)
        }
    }
}

fn session_api_prefix(node: Option<&str>) -> String {
    match node {
        Some(n) if !n.trim().is_empty() => format!("/api/nodes/{}", n.trim()),
        _ => String::new(),
    }
}

fn resolve_session_id_prefix(
    web_sock: &Path,
    node: Option<&str>,
    raw_id: &str,
) -> Result<String, String> {
    let needle = raw_id.trim();
    if needle.is_empty() {
        return Err("session ID must not be empty".to_owned());
    }
    let path = format!("{}/api/sessions", session_api_prefix(node));
    let (status, body) = local_web_ipc_json(web_sock, "GET", &path, None)?;
    if status != 200 {
        return Err(format!("GET {path} failed (HTTP {status}): {body}"));
    }
    let list: Vec<serde_json::Value> =
        serde_json::from_str(&body).map_err(|e| format!("invalid sessions JSON: {e}"))?;
    if let Some(exact) = list
        .iter()
        .find(|s| s.get("id").and_then(|v| v.as_str()) == Some(needle))
        .and_then(|s| s.get("id").and_then(|v| v.as_str()))
    {
        return Ok(exact.to_owned());
    }
    let matches: Vec<String> = list
        .iter()
        .filter_map(|s| s.get("id").and_then(|v| v.as_str()))
        .filter(|id| id.starts_with(needle))
        .map(str::to_owned)
        .collect();
    match matches.len() {
        1 => Ok(matches[0].clone()),
        0 => Err(format!("session `{needle}` not found")),
        _ => Err(format!(
            "ambiguous session prefix `{needle}` matches: {}",
            matches.join(", ")
        )),
    }
}

fn run_session_list(web_sock: &Path, node: Option<&str>, limit: usize, as_json: bool) -> ExitCode {
    let path = format!("{}/api/sessions", session_api_prefix(node));
    match local_web_ipc_json(web_sock, "GET", &path, None) {
        Ok((200, body)) => {
            let Ok(list) = serde_json::from_str::<Vec<serde_json::Value>>(&body) else {
                eprintln!("anix-agent session list: invalid JSON");
                return ExitCode::FAILURE;
            };
            let shown = if limit > 0 && list.len() > limit {
                &list[..limit]
            } else {
                &list[..]
            };
            if as_json {
                println!("{}", serde_json::to_string_pretty(shown).unwrap_or(body));
                return ExitCode::SUCCESS;
            }
            let current_sid = if node.is_none() {
                std::env::var("ANIX_SESSION_ID").ok()
            } else {
                None
            };
            let node_tag = node.map(|n| format!(" on {n}")).unwrap_or_default();
            println!(
                "◈ sessions{node_tag} ({} shown / {} total):",
                shown.len(),
                list.len()
            );
            for s in shown {
                let id = s.get("id").and_then(|v| v.as_str()).unwrap_or("?");
                let is_self = current_sid.as_deref() == Some(id);
                let marker = if is_self { "*" } else { " " };
                let busy = s.get("is_busy").and_then(|v| v.as_bool()).unwrap_or(false);
                let open = s.get("is_open").and_then(|v| v.as_bool()).unwrap_or(false);
                let state = if busy {
                    "busy"
                } else if open {
                    "open"
                } else {
                    "idle"
                };
                let backend = s
                    .get("acp_profile")
                    .and_then(|v| v.as_str())
                    .map(|p| format!("acp:{p}"))
                    .unwrap_or_else(|| "native".to_owned());
                let turns = s.get("turn_count").and_then(|v| v.as_u64()).unwrap_or(0);
                let title = s.get("title").and_then(|v| v.as_str()).unwrap_or("");
                let cwd = s.get("cwd").and_then(|v| v.as_str()).unwrap_or("");
                println!(
                    "{marker} {id:<14} {state:<5} {backend:<10} {turns:>4}t  {title}  ({cwd})"
                );
            }
            ExitCode::SUCCESS
        }
        Ok((status, body)) => {
            eprintln!("anix-agent session list failed (HTTP {status}): {body}");
            ExitCode::FAILURE
        }
        Err(err) => {
            eprintln!("anix-agent session list: {err}");
            ExitCode::FAILURE
        }
    }
}

pub(crate) fn truncate_display(s: &str, max_chars: usize) -> String {
    let count = s.chars().count();
    if count <= max_chars {
        return s.to_owned();
    }
    let prefix: String = s.chars().take(max_chars).collect();
    format!("{prefix}… (+{} chars)", count - max_chars)
}

fn extract_last_assistant_text(snap: &serde_json::Value) -> Option<&str> {
    let items = snap
        .get("timeline")
        .and_then(|t| t.get("items"))
        .and_then(|a| a.as_array())?;
    items.iter().rev().find_map(|item| {
        if item.get("kind").and_then(|v| v.as_str()) == Some("assistant_message") {
            item.get("text")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
        } else {
            None
        }
    })
}

fn extract_tools_only_records(snap: &serde_json::Value) -> Vec<serde_json::Value> {
    let Some(items) = snap
        .get("timeline")
        .and_then(|t| t.get("items"))
        .and_then(|a| a.as_array())
    else {
        return Vec::new();
    };
    items
        .iter()
        .filter(|item| item.get("kind").and_then(|v| v.as_str()) == Some("tool_call"))
        .map(|item| {
            let mut obj = serde_json::Map::new();
            for key in [
                "seq",
                "id",
                "ts",
                "tool_call_id",
                "worker_id",
                "name",
                "cmd",
                "exit_code",
                "duration_ms",
                "running",
                "waiting",
                "output",
            ] {
                if let Some(val) = item.get(key)
                    && !val.is_null()
                {
                    obj.insert(key.to_owned(), val.clone());
                }
            }
            serde_json::Value::Object(obj)
        })
        .collect()
}

fn run_session_read(
    web_sock: &Path,
    node: Option<&str>,
    raw_id: &str,
    tail: usize,
    last_assistant: bool,
    tools_only: bool,
    as_json: bool,
) -> ExitCode {
    if last_assistant && tools_only {
        eprintln!(
            "anix-agent session read: `--last-assistant` and `--tools-only` cannot be combined"
        );
        return ExitCode::from(2);
    }
    let sid = match resolve_session_id_prefix(web_sock, node, raw_id) {
        Ok(id) => id,
        Err(err) => {
            eprintln!("anix-agent session read: {err}");
            return ExitCode::FAILURE;
        }
    };
    let prefix = session_api_prefix(node);
    let path = if tail > 0 {
        format!("{prefix}/api/sessions/{sid}?limit_turns={tail}")
    } else {
        format!("{prefix}/api/sessions/{sid}")
    };
    match local_web_ipc_json(web_sock, "GET", &path, None) {
        Ok((200, body)) => {
            if as_json && !last_assistant && !tools_only {
                println!("{body}");
                return ExitCode::SUCCESS;
            }
            let Ok(snap) = serde_json::from_str::<serde_json::Value>(&body) else {
                eprintln!("anix-agent session read: invalid JSON");
                return ExitCode::FAILURE;
            };
            if tools_only {
                let tools = extract_tools_only_records(&snap);
                if as_json {
                    println!(
                        "{}",
                        serde_json::json!({
                            "session_id": sid,
                            "tools": tools,
                        })
                    );
                } else {
                    for t in &tools {
                        let ts = t.get("ts").and_then(|v| v.as_str()).unwrap_or("-");
                        let name = t.get("name").and_then(|v| v.as_str()).unwrap_or("tool");
                        let cmd = t.get("cmd").and_then(|v| v.as_str()).unwrap_or("");
                        let exit_str = if t.get("running").and_then(|v| v.as_bool()) == Some(true) {
                            "running".to_owned()
                        } else if let Some(c) = t.get("exit_code").and_then(|v| v.as_i64()) {
                            format!("exit={c}")
                        } else {
                            "exit=?".to_owned()
                        };
                        let dur = t
                            .get("duration_ms")
                            .and_then(|v| v.as_u64())
                            .map(|ms| format!(" ({ms}ms)"))
                            .unwrap_or_default();
                        println!("[{ts}] {name} {exit_str}{dur}  {}", cmd.trim());
                    }
                }
                return ExitCode::SUCCESS;
            }
            if last_assistant {
                let Some(text) = extract_last_assistant_text(&snap) else {
                    eprintln!(
                        "anix-agent session read: no assistant message found in session `{sid}`"
                    );
                    return ExitCode::FAILURE;
                };
                if as_json {
                    println!("{}", serde_json::json!({ "id": sid, "text": text }));
                } else {
                    println!("{text}");
                }
                return ExitCode::SUCCESS;
            }
            let title = snap.get("title").and_then(|v| v.as_str()).unwrap_or("");
            let cwd = snap.get("cwd").and_then(|v| v.as_str()).unwrap_or("");
            let items = snap
                .get("timeline")
                .and_then(|t| t.get("items"))
                .and_then(|a| a.as_array())
                .cloned()
                .unwrap_or_default();
            let total = snap
                .get("timeline")
                .and_then(|t| t.get("total_items"))
                .and_then(|v| v.as_u64())
                .unwrap_or(items.len() as u64);
            let node_tag = node.map(|n| format!("@{n}")).unwrap_or_default();
            println!(
                "◈ session {sid}{node_tag} — {title} ({cwd}) [{}/{} items]",
                items.len(),
                total
            );
            for item in &items {
                let kind = item.get("kind").and_then(|v| v.as_str()).unwrap_or("?");
                match kind {
                    "user_message" => {
                        let text = item.get("text").and_then(|v| v.as_str()).unwrap_or("");
                        println!("\n[user] {}", truncate_display(text.trim(), 600));
                    }
                    "assistant_message" => {
                        let text = item.get("text").and_then(|v| v.as_str()).unwrap_or("");
                        println!("\n[assistant] {}", truncate_display(text.trim(), 1200));
                    }
                    "tool_call" => {
                        let name = item.get("name").and_then(|v| v.as_str()).unwrap_or("tool");
                        let cmd = item.get("cmd").and_then(|v| v.as_str()).unwrap_or("");
                        let exit = item
                            .get("exit_code")
                            .and_then(|v| v.as_i64())
                            .map(|c| format!(" exit={c}"))
                            .unwrap_or_default();
                        println!(
                            "  [tool:{name}{exit}] {}",
                            truncate_display(cmd.trim(), 160)
                        );
                    }
                    "reasoning" => {
                        let text = item.get("text").and_then(|v| v.as_str()).unwrap_or("");
                        println!("  [reasoning] {}", truncate_display(text.trim(), 200));
                    }
                    "notice" => {
                        let text = item.get("text").and_then(|v| v.as_str()).unwrap_or("");
                        println!("  [notice] {}", truncate_display(text.trim(), 240));
                    }
                    _ => {}
                }
            }
            ExitCode::SUCCESS
        }
        Ok((status, body)) => {
            eprintln!("anix-agent session read failed (HTTP {status}): {body}");
            ExitCode::FAILURE
        }
        Err(err) => {
            eprintln!("anix-agent session read: {err}");
            ExitCode::FAILURE
        }
    }
}

fn read_cli_prompt_text(parts: &[String], read_stdin: bool) -> Result<String, String> {
    let mut arg_text = parts.join(" ");
    if read_stdin {
        use std::io::Read as _;
        let mut buf = String::new();
        std::io::stdin()
            .read_to_string(&mut buf)
            .map_err(|e| format!("failed reading --stdin: {e}"))?;
        let trimmed_stdin = buf.trim_end_matches('\n');
        if !trimmed_stdin.trim().is_empty() {
            if arg_text.trim().is_empty() {
                arg_text = trimmed_stdin.to_owned();
            } else {
                arg_text.push_str("\n\n");
                arg_text.push_str(trimmed_stdin);
            }
        }
    }
    if arg_text.trim().is_empty() {
        return Err("prompt text must not be empty (pass message arguments or `--stdin`)".into());
    }
    Ok(arg_text)
}

fn resolve_wf_tag(explicit: Option<&str>, env_key: &str) -> Option<String> {
    explicit
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .or_else(|| {
            std::env::var(env_key)
                .ok()
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty())
        })
}

fn exit_code_for_waited_turn(v: &serde_json::Value) -> ExitCode {
    if v.get("has_pending_approval")
        .and_then(serde_json::Value::as_bool)
        == Some(true)
        || v.get("has_pending_elicitation")
            .and_then(serde_json::Value::as_bool)
            == Some(true)
    {
        return ExitCode::from(75);
    }
    match v.get("status").and_then(serde_json::Value::as_str) {
        Some("running") => ExitCode::from(124),
        Some("error") => {
            let code = v
                .get("exit")
                .or_else(|| v.get("last_exit_code"))
                .and_then(serde_json::Value::as_i64)
                .unwrap_or(1);
            ExitCode::from(u8::try_from(code).unwrap_or(1).max(1))
        }
        _ => ExitCode::SUCCESS,
    }
}

fn load_output_schema_file(
    cmd_label: &str,
    path: Option<&Path>,
) -> Result<Option<serde_json::Value>, ExitCode> {
    let Some(path) = path else {
        return Ok(None);
    };
    let raw = match std::fs::read_to_string(path) {
        Ok(r) => r,
        Err(err) => {
            eprintln!(
                "{cmd_label}: failed reading `--output-schema` `{}`: {err}",
                path.display()
            );
            return Err(ExitCode::from(2));
        }
    };
    match serde_json::from_str::<serde_json::Value>(&raw) {
        Ok(val) => Ok(Some(val)),
        Err(err) => {
            eprintln!(
                "{cmd_label}: invalid JSON Schema in `{}`: {err}",
                path.display()
            );
            Err(ExitCode::from(2))
        }
    }
}

fn append_output_schema_contract(message: &str, schema: Option<&serde_json::Value>) -> String {
    let Some(schema) = schema else {
        return message.to_owned();
    };
    let compact = serde_json::to_string(schema).unwrap_or_default();
    format!(
        "{message}\n\n[Output Schema Contract]\nReturn ONLY a single valid JSON value matching this JSON Schema (no prose or markdown outside the JSON):\n{compact}"
    )
}

fn enforce_output_schema_with_repair<F>(
    cmd_label: &str,
    schema: &serde_json::Value,
    mut body: String,
    mut parsed_resp: serde_json::Value,
    as_json: bool,
    clean_mid: Option<&str>,
    send_repair: F,
) -> ExitCode
where
    F: FnOnce(&str, Option<&str>) -> Result<(u16, String), String>,
{
    let initial_exit = exit_code_for_waited_turn(&parsed_resp);
    if initial_exit != ExitCode::SUCCESS {
        if as_json {
            println!("{body}");
        } else {
            eprintln!("{cmd_label}: turn did not complete cleanly before schema validation");
        }
        return initial_exit;
    }

    let validate_reply = |resp: &serde_json::Value| -> Result<serde_json::Value, String> {
        let reply = resp
            .get("final_text")
            .or_else(|| resp.get("summary"))
            .and_then(serde_json::Value::as_str)
            .unwrap_or("");
        let json_val = extract_json_from_reply(reply)?;
        validate_json_against_schema(&json_val, schema, "$")?;
        Ok(json_val)
    };

    let validated = match validate_reply(&parsed_resp) {
        Ok(val) => Ok(val),
        Err(first_err) => {
            let repair_prompt = format!(
                "Your previous response did not satisfy the required JSON Schema: {first_err}\n\
                 Reply ONLY with a corrected valid JSON value matching the schema (no markdown fences or commentary)."
            );
            let repair_mid = clean_mid.map(|m| format!("{m}:schema-repair-1"));
            match send_repair(&repair_prompt, repair_mid.as_deref()) {
                Ok((200, repair_body)) => {
                    body = repair_body;
                    if let Ok(v) = serde_json::from_str::<serde_json::Value>(&body) {
                        parsed_resp = v;
                        let r_exit = exit_code_for_waited_turn(&parsed_resp);
                        if r_exit != ExitCode::SUCCESS {
                            if as_json {
                                println!("{body}");
                            }
                            return r_exit;
                        }
                        validate_reply(&parsed_resp)
                    } else {
                        Err("repair turn returned non-JSON response envelope".to_owned())
                    }
                }
                Ok((st, err_body)) => Err(format!("repair turn HTTP {st}: {err_body}")),
                Err(err) => Err(format!("repair turn failed: {err}")),
            }
        }
    };

    match validated {
        Ok(structured) => {
            if as_json {
                if let Some(obj) = parsed_resp.as_object_mut() {
                    obj.insert("structured_output".to_owned(), structured);
                }
                println!("{}", serde_json::to_string(&parsed_resp).unwrap_or(body));
            } else {
                println!("{}", serde_json::to_string(&structured).unwrap_or_default());
            }
            ExitCode::SUCCESS
        }
        Err(err) => {
            if as_json {
                if let Some(obj) = parsed_resp.as_object_mut() {
                    obj.insert("schema_error".to_owned(), serde_json::json!(err));
                }
                println!("{}", serde_json::to_string(&parsed_resp).unwrap_or(body));
            } else {
                eprintln!("{cmd_label}: --output-schema validation failed: {err}");
            }
            ExitCode::from(2)
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn run_session_send(
    web_sock: &Path,
    node: Option<&str>,
    raw_id: &str,
    notify: bool,
    title: Option<&str>,
    from_override: Option<&str>,
    hop: u8,
    steer: bool,
    wait: Option<u64>,
    message_id: Option<&str>,
    run_id: Option<&str>,
    step_key: Option<&str>,
    output_schema_path: Option<&Path>,
    print_final: bool,
    as_json: bool,
    message: &str,
) -> ExitCode {
    let parsed_schema = match load_output_schema_file("anix-agent session send", output_schema_path)
    {
        Ok(s) => s,
        Err(code) => return code,
    };

    let sid = match resolve_session_id_prefix(web_sock, node, raw_id) {
        Ok(id) => id,
        Err(err) => {
            eprintln!("anix-agent session send: {err}");
            return ExitCode::FAILURE;
        }
    };
    let env_self = std::env::var("ANIX_SESSION_ID")
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty());
    if node.is_none() && !notify && env_self.as_deref() == Some(sid.as_str()) {
        eprintln!(
            "anix-agent session send: refusing to send a prompt to own session `{sid}` (use `--notify` to post a notification)"
        );
        return ExitCode::FAILURE;
    }
    let from_session = from_override
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .or(env_self);
    // `--output-schema` and `--print-final` always require waiting for the final reply.
    let needs_wait = parsed_schema.is_some() || print_final;
    if needs_wait && wait == Some(0) {
        eprintln!(
            "anix-agent session send: `--wait 0` cannot be combined with `--output-schema` or `--print-final`"
        );
        return ExitCode::from(2);
    }
    let wait_s = wait
        .or_else(|| needs_wait.then_some(300))
        .filter(|&s| s > 0)
        .map(|s| s.clamp(1, 1800));
    let wf_run_id = resolve_wf_tag(run_id, "ANIX_WF_RUN_ID");
    let wf_step_key = resolve_wf_tag(step_key, "ANIX_WF_STEP_KEY");
    let clean_mid = message_id
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);

    let effective_message = append_output_schema_contract(message, parsed_schema.as_ref());

    let send_turn = |text: &str, mid: Option<&str>| -> Result<(u16, String), String> {
        let payload = serde_json::json!({
            "text": text,
            "from_session": from_session,
            "title": title,
            "notify": notify,
            "hop": hop,
            "delivery": if steer { "steer" } else { "queue" },
            "wait_s": wait_s,
            "message_id": mid,
            "workflow_run_id": wf_run_id,
            "workflow_step_key": wf_step_key,
        })
        .to_string();
        let path = format!("{}/api/sessions/{sid}/send", session_api_prefix(node));
        let ipc_timeout = wait_s.map_or(15, |s| s.saturating_add(30));
        local_web_ipc_json_timeout(web_sock, "POST", &path, Some(&payload), ipc_timeout)
    };

    let (status, body) = match send_turn(&effective_message, clean_mid.as_deref()) {
        Ok(r) => r,
        Err(err) => {
            eprintln!("anix-agent session send: {err}");
            return ExitCode::FAILURE;
        }
    };
    if status != 200 {
        if as_json {
            println!("{body}");
        } else {
            eprintln!("anix-agent session send failed (HTTP {status}): {body}");
        }
        return if status == 409 {
            ExitCode::from(2)
        } else {
            ExitCode::FAILURE
        };
    }

    if wait_s.is_none() {
        println!("{body}");
        return ExitCode::SUCCESS;
    }

    let parsed_resp = match serde_json::from_str::<serde_json::Value>(&body) {
        Ok(v) => v,
        Err(_) => {
            println!("{body}");
            return ExitCode::SUCCESS;
        }
    };

    // Enforce `--output-schema` when the turn finished cleanly, with up to 1 automatic repair turn.
    if let Some(ref schema) = parsed_schema {
        return enforce_output_schema_with_repair(
            "anix-agent session send",
            schema,
            body,
            parsed_resp,
            as_json,
            clean_mid.as_deref(),
            send_turn,
        );
    }

    if as_json {
        println!("{body}");
        return exit_code_for_waited_turn(&parsed_resp);
    }
    if let Some(reply) = parsed_resp
        .get("final_text")
        .or_else(|| parsed_resp.get("summary"))
        .and_then(serde_json::Value::as_str)
        && !reply.is_empty()
    {
        println!("{reply}");
    } else if parsed_resp
        .get("status")
        .and_then(serde_json::Value::as_str)
        == Some("running")
    {
        eprintln!("anix-agent session send: timed out waiting for session `{sid}`");
    } else if parsed_resp
        .get("has_pending_approval")
        .and_then(serde_json::Value::as_bool)
        == Some(true)
    {
        eprintln!("anix-agent session send: session `{sid}` is waiting for human approval");
    }
    exit_code_for_waited_turn(&parsed_resp)
}

/// Extract a JSON value from an assistant reply (accepting bare JSON or a fenced ```json block).
fn extract_json_from_reply(raw: &str) -> Result<serde_json::Value, String> {
    let trimmed = raw.trim();
    if let Ok(val) = serde_json::from_str::<serde_json::Value>(trimmed) {
        return Ok(val);
    }
    if let Some(start) = trimmed.find("```") {
        let after = &trimmed[start + 3..];
        let body_start = after.find('\n').map(|i| i + 1).unwrap_or(0);
        let rest = &after[body_start..];
        if let Some(end) = rest.find("```") {
            let candidate = rest[..end].trim();
            if let Ok(val) = serde_json::from_str::<serde_json::Value>(candidate) {
                return Ok(val);
            }
        }
    }
    // Fallback: locate outermost `{...}` or `[...]`.
    if let (Some(a), Some(b)) = (trimmed.find('{'), trimmed.rfind('}'))
        && a < b
        && let Ok(val) = serde_json::from_str::<serde_json::Value>(&trimmed[a..=b])
    {
        return Ok(val);
    }
    if let (Some(a), Some(b)) = (trimmed.find('['), trimmed.rfind(']'))
        && a < b
        && let Ok(val) = serde_json::from_str::<serde_json::Value>(&trimmed[a..=b])
    {
        return Ok(val);
    }
    Err("reply did not contain valid JSON".to_owned())
}

/// Pure-Rust JSON Schema validator covering `type`, `required`, `properties`, `items`, `enum`,
/// `const`, `minLength`/`maxLength`, and `minimum`/`maximum` (zero extra crates).
fn validate_json_against_schema(
    value: &serde_json::Value,
    schema: &serde_json::Value,
    path: &str,
) -> Result<(), String> {
    let Some(obj) = schema.as_object() else {
        return Ok(());
    };
    if let Some(expected_const) = obj.get("const")
        && value != expected_const
    {
        return Err(format!("{path}: expected constant {expected_const}"));
    }
    if let Some(allowed) = obj.get("enum").and_then(serde_json::Value::as_array)
        && !allowed.iter().any(|v| v == value)
    {
        return Err(format!("{path}: value {value} is not in allowed enum"));
    }
    if let Some(ty) = obj.get("type") {
        let types: Vec<&str> = match ty {
            serde_json::Value::String(s) => vec![s.as_str()],
            serde_json::Value::Array(arr) => arr.iter().filter_map(|v| v.as_str()).collect(),
            _ => Vec::new(),
        };
        if !types.is_empty() && !types.iter().any(|t| json_matches_type(value, t)) {
            return Err(format!(
                "{path}: expected type {:?}, got {}",
                types,
                json_type_name(value)
            ));
        }
    }
    if let Some(s) = value.as_str() {
        let len = s.chars().count();
        if let Some(min_l) = obj.get("minLength").and_then(serde_json::Value::as_u64)
            && (len as u64) < min_l
        {
            return Err(format!("{path}: string length {len} < minLength {min_l}"));
        }
        if let Some(max_l) = obj.get("maxLength").and_then(serde_json::Value::as_u64)
            && (len as u64) > max_l
        {
            return Err(format!("{path}: string length {len} > maxLength {max_l}"));
        }
    }
    if let Some(num) = value.as_f64() {
        if let Some(min_v) = obj.get("minimum").and_then(serde_json::Value::as_f64)
            && num < min_v
        {
            return Err(format!("{path}: number {num} < minimum {min_v}"));
        }
        if let Some(max_v) = obj.get("maximum").and_then(serde_json::Value::as_f64)
            && num > max_v
        {
            return Err(format!("{path}: number {num} > maximum {max_v}"));
        }
    }
    if let Some(map) = value.as_object() {
        if let Some(req) = obj.get("required").and_then(serde_json::Value::as_array) {
            for r in req.iter().filter_map(|v| v.as_str()) {
                if !map.contains_key(r) {
                    return Err(format!("{path}: missing required property `{r}`"));
                }
            }
        }
        if let Some(props) = obj.get("properties").and_then(serde_json::Value::as_object) {
            for (k, prop_schema) in props {
                if let Some(child_val) = map.get(k) {
                    validate_json_against_schema(child_val, prop_schema, &format!("{path}.{k}"))?;
                }
            }
        }
    }
    if let Some(arr) = value.as_array()
        && let Some(item_schema) = obj.get("items")
    {
        for (i, item) in arr.iter().enumerate() {
            validate_json_against_schema(item, item_schema, &format!("{path}[{i}]"))?;
        }
    }
    Ok(())
}

fn json_matches_type(value: &serde_json::Value, ty: &str) -> bool {
    match ty {
        "null" => value.is_null(),
        "boolean" => value.is_boolean(),
        "string" => value.is_string(),
        "array" => value.is_array(),
        "object" => value.is_object(),
        "number" => value.is_number(),
        "integer" => {
            value.as_i64().is_some()
                || value.as_u64().is_some()
                || value.as_f64().is_some_and(|f| f.fract() == 0.0)
        }
        _ => true,
    }
}

fn json_type_name(value: &serde_json::Value) -> &'static str {
    match value {
        serde_json::Value::Null => "null",
        serde_json::Value::Bool(_) => "boolean",
        serde_json::Value::Number(_) => "number",
        serde_json::Value::String(_) => "string",
        serde_json::Value::Array(_) => "array",
        serde_json::Value::Object(_) => "object",
    }
}

#[allow(clippy::too_many_arguments)]
fn run_session_create(
    web_sock: &Path,
    node: Option<&str>,
    profile: &str,
    cwd: Option<&str>,
    workspace: &str,
    policy: &str,
    model: Option<&str>,
    effort: Option<&str>,
    parent: Option<&str>,
    no_parent: bool,
    title: Option<&str>,
    wait: Option<u64>,
    message_id: Option<&str>,
    run_id: Option<&str>,
    step_key: Option<&str>,
    output_schema_path: Option<&Path>,
    print_final: bool,
    as_json: bool,
    task: &str,
) -> ExitCode {
    let parsed_schema =
        match load_output_schema_file("anix-agent session create", output_schema_path) {
            Ok(s) => s,
            Err(code) => return code,
        };
    let needs_wait = parsed_schema.is_some() || print_final;
    if needs_wait && wait == Some(0) {
        eprintln!(
            "anix-agent session create: `--wait 0` cannot be combined with `--output-schema` or `--print-final`"
        );
        return ExitCode::from(2);
    }
    let wait_s = match wait {
        Some(0) => 0,
        Some(s) => s.clamp(1, 1800),
        None if needs_wait => 300,
        None => 45,
    };

    let resolved_cwd = cwd
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .or_else(|| {
            node.is_none()
                .then(|| {
                    std::env::current_dir()
                        .ok()
                        .map(|p| p.display().to_string())
                })
                .flatten()
        });
    if node.is_some()
        && resolved_cwd.is_none()
        && workbench_proto::policy_for_acp_mode(policy) != workbench_proto::ApprovalPolicy::Plan
    {
        eprintln!(
            "anix-agent session create: remote writable session (`--node` with `--policy {policy}`) requires explicit `--cwd <path>` on the target machine"
        );
        return ExitCode::FAILURE;
    }
    let wf_run_id = resolve_wf_tag(run_id, "ANIX_WF_RUN_ID");
    let wf_step_key = resolve_wf_tag(step_key, "ANIX_WF_STEP_KEY");
    let explicit_parent = parent.map(str::trim);
    let explicit_none =
        explicit_parent.is_some_and(|p| p.is_empty() || p.eq_ignore_ascii_case("none"));
    let effective_no_parent =
        no_parent || explicit_none || (wf_run_id.is_some() && explicit_parent.is_none());
    let resolved_parent = if effective_no_parent {
        None
    } else {
        explicit_parent
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .or_else(|| {
                std::env::var("ANIX_SESSION_ID")
                    .ok()
                    .map(|s| s.trim().to_owned())
                    .filter(|s| !s.is_empty())
            })
    };
    let clean_mid = message_id
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let effective_task = append_output_schema_contract(task, parsed_schema.as_ref());
    let payload = serde_json::json!({
        "profile": profile,
        "task": effective_task,
        "cwd": resolved_cwd,
        "workspace": workspace,
        "policy": policy,
        "model": model,
        "effort": effort,
        "parent_session_id": resolved_parent,
        "no_parent": effective_no_parent,
        "delegated_by": "cli:session",
        "title": title,
        "wait_s": wait_s,
        "message_id": clean_mid,
        "workflow_run_id": wf_run_id,
        "workflow_step_key": wf_step_key,
    })
    .to_string();
    let path = format!("{}/api/sessions/delegate", session_api_prefix(node));
    match local_web_ipc_json_timeout(web_sock, "POST", &path, Some(&payload), wait_s + 30) {
        Ok((status, body)) if status < 300 => {
            let parsed = serde_json::from_str::<serde_json::Value>(&body).ok();
            if let (Some(schema), Some(parsed_resp)) = (parsed_schema.as_ref(), parsed.clone()) {
                let created_sid = parsed_resp
                    .get("id")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                return enforce_output_schema_with_repair(
                    "anix-agent session create",
                    schema,
                    body,
                    parsed_resp,
                    as_json,
                    clean_mid.as_deref(),
                    |repair_prompt, repair_mid| {
                        if created_sid.is_empty() {
                            return Err("created response missing session `id`".to_owned());
                        }
                        let repair_payload = serde_json::json!({
                            "text": repair_prompt,
                            "delivery": "queue",
                            "wait_s": wait_s.max(1),
                            "message_id": repair_mid,
                            "workflow_run_id": wf_run_id,
                            "workflow_step_key": wf_step_key,
                        })
                        .to_string();
                        let send_path = format!(
                            "{}/api/sessions/{created_sid}/send",
                            session_api_prefix(node)
                        );
                        local_web_ipc_json_timeout(
                            web_sock,
                            "POST",
                            &send_path,
                            Some(&repair_payload),
                            wait_s.saturating_add(30),
                        )
                    },
                );
            }

            if print_final && !as_json {
                let Some(v) = parsed else {
                    eprintln!("anix-agent session create: invalid JSON response");
                    return ExitCode::FAILURE;
                };
                let turn_exit = exit_code_for_waited_turn(&v);
                if turn_exit != ExitCode::SUCCESS {
                    let id = v.get("id").and_then(|x| x.as_str()).unwrap_or("?");
                    let st = v.get("status").and_then(|x| x.as_str()).unwrap_or("?");
                    eprintln!(
                        "anix-agent session create: session `{id}` did not finish cleanly (status={st})"
                    );
                    return turn_exit;
                }
                if let Some(reply) = v
                    .get("final_text")
                    .or_else(|| v.get("summary"))
                    .and_then(serde_json::Value::as_str)
                    && !reply.is_empty()
                {
                    println!("{reply}");
                    return ExitCode::SUCCESS;
                }
                eprintln!("anix-agent session create: session finished with empty assistant reply");
                return ExitCode::FAILURE;
            }

            if as_json {
                println!("{body}");
            } else if let Some(ref v) = parsed {
                let id = v.get("id").and_then(|x| x.as_str()).unwrap_or("?");
                let st = v.get("status").and_then(|x| x.as_str()).unwrap_or("?");
                println!("◈ session {id} ({profile}, status={st})");
                if let Some(summary) = v
                    .get("final_text")
                    .or_else(|| v.get("summary"))
                    .and_then(|x| x.as_str())
                {
                    println!("\n{summary}");
                }
            } else {
                println!("{body}");
            }
            if wait_s > 0
                && let Some(ref v) = parsed
            {
                return exit_code_for_waited_turn(v);
            }
            ExitCode::SUCCESS
        }
        Ok((status, body)) => {
            eprintln!("anix-agent session create: HTTP {status}: {}", body.trim());
            ExitCode::FAILURE
        }
        Err(err) => {
            eprintln!("anix-agent session create: {err}");
            ExitCode::FAILURE
        }
    }
}

fn run_session_wait(
    web_sock: &Path,
    node: Option<&str>,
    raw_id: &str,
    timeout: u64,
    as_json: bool,
) -> ExitCode {
    let sid = match resolve_session_id_prefix(web_sock, node, raw_id) {
        Ok(id) => id,
        Err(err) => {
            eprintln!("anix-agent session wait: {err}");
            return ExitCode::FAILURE;
        }
    };
    let timeout_s = timeout.clamp(1, 1800);
    let payload = serde_json::json!({ "timeout_s": timeout_s }).to_string();
    let path = format!("{}/api/sessions/{sid}/wait", session_api_prefix(node));
    match local_web_ipc_json_timeout(web_sock, "POST", &path, Some(&payload), timeout_s + 25) {
        Ok((status, body)) if status < 300 => {
            if as_json {
                println!("{body}");
            } else if let Ok(v) = serde_json::from_str::<serde_json::Value>(&body) {
                let st = v.get("status").and_then(|x| x.as_str()).unwrap_or("?");
                println!("◈ session {sid} (status={st})");
                if let Some(summary) = v.get("summary").and_then(|x| x.as_str()) {
                    println!("\n{summary}");
                }
            } else {
                println!("{body}");
            }
            if let Ok(v) = serde_json::from_str::<serde_json::Value>(&body) {
                return exit_code_for_waited_turn(&v);
            }
            ExitCode::SUCCESS
        }
        Ok((status, body)) => {
            eprintln!("anix-agent session wait: HTTP {status}: {}", body.trim());
            ExitCode::FAILURE
        }
        Err(err) => {
            eprintln!("anix-agent session wait: {err}");
            ExitCode::FAILURE
        }
    }
}

fn run_session_cancel(
    web_sock: &Path,
    node: Option<&str>,
    raw_id: &str,
    as_json: bool,
) -> ExitCode {
    let sid = match resolve_session_id_prefix(web_sock, node, raw_id) {
        Ok(id) => id,
        Err(err) => {
            eprintln!("anix-agent session cancel: {err}");
            return ExitCode::FAILURE;
        }
    };
    let path = format!("{}/api/sessions/{sid}/cancel", session_api_prefix(node));
    match local_web_ipc_json(web_sock, "POST", &path, None) {
        Ok((status, body)) if status < 300 => {
            if as_json {
                println!("{body}");
            } else {
                println!("◈ cancelled session {sid}");
            }
            ExitCode::SUCCESS
        }
        Ok((status, body)) => {
            eprintln!("anix-agent session cancel: HTTP {status}: {}", body.trim());
            ExitCode::FAILURE
        }
        Err(err) => {
            eprintln!("anix-agent session cancel: {err}");
            ExitCode::FAILURE
        }
    }
}

fn run_session_fork(
    web_sock: &Path,
    node: Option<&str>,
    raw_id: &str,
    leaf_id: Option<u64>,
    title: Option<&str>,
    as_json: bool,
) -> ExitCode {
    let sid = match resolve_session_id_prefix(web_sock, node, raw_id) {
        Ok(id) => id,
        Err(err) => {
            eprintln!("anix-agent session fork: {err}");
            return ExitCode::FAILURE;
        }
    };
    let payload = serde_json::json!({
        "leaf_id": leaf_id,
        "title": title,
    })
    .to_string();
    let path = format!("{}/api/sessions/{sid}/fork", session_api_prefix(node));
    match local_web_ipc_json(web_sock, "POST", &path, Some(&payload)) {
        Ok((status, body)) if status < 300 => {
            if as_json {
                println!("{body}");
            } else if let Ok(v) = serde_json::from_str::<serde_json::Value>(&body)
                && let Some(new_id) = v.get("id").and_then(serde_json::Value::as_str)
            {
                println!("{new_id}");
            } else {
                println!("{body}");
            }
            ExitCode::SUCCESS
        }
        Ok((status, body)) => {
            eprintln!("anix-agent session fork: HTTP {status}: {}", body.trim());
            ExitCode::FAILURE
        }
        Err(err) => {
            eprintln!("anix-agent session fork: {err}");
            ExitCode::FAILURE
        }
    }
}


#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn output_schema_extraction_and_validation_work_cleanly() {
        let schema = serde_json::json!({
            "type": "object",
            "required": ["verdict", "score"],
            "properties": {
                "verdict": { "type": "string", "enum": ["ship", "hold"] },
                "score": { "type": "integer", "minimum": 0, "maximum": 100 },
                "issues": { "type": "array", "items": { "type": "string" } }
            }
        });
        let fenced =
            "Here is the verdict:\n```json\n{\"verdict\":\"ship\",\"score\":95,\"issues\":[]}\n```";
        let extracted = extract_json_from_reply(fenced).expect("extracts fenced JSON");
        assert!(validate_json_against_schema(&extracted, &schema, "$").is_ok());

        let bad_enum = serde_json::json!({"verdict": "maybe", "score": 95});
        assert!(validate_json_against_schema(&bad_enum, &schema, "$").is_err());

        let missing_req = serde_json::json!({"verdict": "ship"});
        assert!(validate_json_against_schema(&missing_req, &schema, "$").is_err());
    }

    #[test]
    fn extract_last_assistant_text_returns_untruncated_final_reply() {
        let long_reply = "a".repeat(2500);
        let snap = serde_json::json!({
            "session_id": "s-1",
            "timeline": {
                "items": [
                    { "kind": "user_message", "text": "hello" },
                    { "kind": "assistant_message", "text": "first reply" },
                    { "kind": "tool_call", "name": "shell", "cmd": "ls" },
                    { "kind": "assistant_message", "text": long_reply },
                    { "kind": "notice", "text": "done" }
                ]
            }
        });
        assert_eq!(
            extract_last_assistant_text(&snap),
            Some(long_reply.as_str())
        );

        let empty_snap = serde_json::json!({
            "session_id": "s-2",
            "timeline": { "items": [{ "kind": "user_message", "text": "hi" }] }
        });
        assert_eq!(extract_last_assistant_text(&empty_snap), None);
    }

    #[test]
    fn extract_tools_only_records_strips_assistant_and_reasoning() {
        let snap = serde_json::json!({
            "session_id": "s-exec",
            "timeline": {
                "items": [
                    { "seq": 1, "id": "i1", "ts": "2026-12-19T00:00:01Z", "kind": "user_message", "text": "task" },
                    { "seq": 2, "id": "i2", "ts": "2026-12-19T00:00:02Z", "kind": "reasoning", "text": "secret thought" },
                    {
                        "seq": 3, "id": "i3", "ts": "2026-12-19T00:00:03Z",
                        "kind": "tool_call", "tool_call_id": "tc-1", "worker_id": "main",
                        "name": "run_command", "cmd": "sleep 20 && printf hi > hello.txt",
                        "exit_code": 0, "duration_ms": 20015, "running": false
                    },
                    { "seq": 4, "id": "i4", "ts": "2026-12-19T00:00:24Z", "kind": "assistant_message", "text": "I did everything perfectly!" }
                ]
            }
        });
        let tools = extract_tools_only_records(&snap);
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0]["name"], "run_command");
        assert_eq!(tools[0]["cmd"], "sleep 20 && printf hi > hello.txt");
        assert_eq!(tools[0]["exit_code"], 0);
        assert_eq!(tools[0]["duration_ms"], 20015);
        assert_eq!(tools[0]["ts"], "2026-12-19T00:00:03Z");
        let dumped = serde_json::to_string(&tools).unwrap();
        assert!(!dumped.contains("secret thought"));
        assert!(!dumped.contains("I did everything perfectly"));
    }

    #[test]
    fn session_cli_parses_audit_and_structured_output_flags() {
        use clap::Parser;

        #[derive(Parser)]
        struct TestCli {
            #[command(subcommand)]
            cmd: TestCmd,
        }
        #[derive(Subcommand)]
        enum TestCmd {
            Session(SessionCliArgs),
        }

        let read =
            TestCli::try_parse_from(["anix-agent", "session", "read", "s-123", "--last-assistant"])
                .expect("session read --last-assistant parses");
        match read.cmd {
            TestCmd::Session(s) => match s.action {
                SessionAction::Read {
                    id, last_assistant, ..
                } => {
                    assert_eq!(id, "s-123");
                    assert!(last_assistant);
                }
                _ => panic!("expected read"),
            },
        }

        let create = TestCli::try_parse_from([
            "anix-agent",
            "session",
            "create",
            "--no-parent",
            "--policy",
            "plan",
            "--output-schema",
            "/tmp/audit.json",
            "--print-final",
            "audit this",
        ])
        .expect("session create audit flags parse");
        match create.cmd {
            TestCmd::Session(s) => match s.action {
                SessionAction::Create {
                    no_parent,
                    policy,
                    output_schema,
                    print_final,
                    wait,
                    ..
                } => {
                    assert!(no_parent);
                    assert_eq!(policy, "plan");
                    assert_eq!(output_schema, Some(PathBuf::from("/tmp/audit.json")));
                    assert!(print_final);
                    assert!(wait.is_none());
                }
                _ => panic!("expected create"),
            },
        }
    }
}
