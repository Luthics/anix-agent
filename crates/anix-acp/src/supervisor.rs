//! One-shot subagent runner (`anix-acp run`) and local agent discovery (`discover_agents`).
//!
//! Multi-turn delegated sessions are owned exclusively by `anix-agent daemon`
//! (`/api/sessions/delegate`, `/send`, `/wait`, `/approve`, `/cancel`).

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use acp_codec::{ClientCapabilities, ContentBlock, FsCapabilities};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

use crate::bridge::extract_session_options;
use crate::client::{AcpProcess, ApprovalBroker, PermissionPolicy};
use crate::profiles::{load_profile, resolve_command_on_path};

const DEFAULT_CHILD_TIMEOUT_S: u64 = 300;

/// Workspace isolation mode for delegated subagents.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum WorkspaceMode {
    /// Read-only inspection in parent workspace (writes denied by ACP policy + post-run audit).
    #[default]
    ReadOnly,
    /// Dedicated `git worktree` branch (never auto-merged; parent/user decides).
    Worktree,
}

impl WorkspaceMode {
    pub fn parse_str(raw: &str) -> Result<Self, String> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "" | "readonly" | "read-only" | "read_only" => Ok(Self::ReadOnly),
            "worktree" | "wt" => Ok(Self::Worktree),
            other => Err(format!(
                "invalid workspace `{other}` (expected `readonly` or `worktree`)"
            )),
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ReadOnly => "readonly",
            Self::Worktree => "worktree",
        }
    }
}

/// Request payload for `delegate` (used by both MCP thin proxy and `anix-acp run`).
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct DelegateRequest {
    pub profile: String,
    pub task: String,
    #[serde(default)]
    pub workspace: Option<String>,
    #[serde(default)]
    pub policy: Option<String>,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub effort: Option<String>,
    #[serde(default)]
    pub context_files: Vec<String>,
    #[serde(default)]
    pub wait_s: Option<u64>,
    #[serde(default)]
    pub timeout_s: Option<u64>,
}

/// Discovery entry returned by `list_agents`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentEntry {
    pub profile: String,
    pub kind: String,
    pub command: String,
    pub installed: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resolved_path: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    pub models: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub install_hint: Option<String>,
}

/// Public snapshot of a delegated child returned by `delegate` / `send` / `wait` / `cancel`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChildSnapshot {
    pub id: String,
    pub profile: String,
    pub workspace: String,
    pub status: String,
    pub turns: usize,
    pub resumable: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub diffstat: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub worktree_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    pub log_path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub usage: Option<Value>,
}

/// Discover all built-in ACP profiles + native Layer 1 `anix` on this machine.
pub fn discover_agents() -> Vec<AgentEntry> {
    let mut entries = Vec::new();

    for name in ["agy", "codex", "claude", "gemini", "dsh"] {
        if let Ok(p) = load_profile(name) {
            let resolved = resolve_command_on_path(&p.command);
            entries.push(AgentEntry {
                profile: p.name,
                kind: "acp".to_owned(),
                command: p.command,
                installed: resolved.is_some(),
                resolved_path: resolved.map(|r| r.display().to_string()),
                models: Vec::new(),
                install_hint: p.install_hint,
            });
        }
    }

    let anix_resolved = resolve_anix_binary();
    let anix_models = anix_resolved
        .as_deref()
        .map(query_anix_offline_models)
        .unwrap_or_default();
    entries.push(AgentEntry {
        profile: "anix".to_owned(),
        kind: "anix-native".to_owned(),
        command: "anix".to_owned(),
        installed: anix_resolved.is_some(),
        resolved_path: anix_resolved.map(|r| r.display().to_string()),
        models: anix_models,
        install_hint: Some("Install Layer 1 `anix` into ~/.local/bin/anix or $PATH".to_owned()),
    });

    entries
}

fn resolve_anix_binary() -> Option<PathBuf> {
    workbench_proto::resolve_anix_bin(None).ok()
}

fn resolve_anix_agent_binary() -> Option<PathBuf> {
    workbench_proto::resolve_anix_agent_bin()
}

fn query_anix_offline_models(anix_bin: &Path) -> Vec<String> {
    let Ok(out) = Command::new(anix_bin)
        .args(["models", "--json", "--offline"])
        .stdin(Stdio::null())
        .output()
    else {
        return Vec::new();
    };
    if !out.status.success() {
        return Vec::new();
    }
    let Ok(v) = serde_json::from_slice::<Value>(&out.stdout) else {
        return Vec::new();
    };
    let mut models = Vec::new();
    if let Some(providers) = v.get("providers").and_then(Value::as_array) {
        for p in providers {
            let pname = p.get("name").and_then(Value::as_str).unwrap_or("");
            if let Some(ms) = p.get("models").and_then(Value::as_array) {
                for m in ms {
                    if let Some(mid) = m.as_str() {
                        if pname.is_empty() {
                            models.push(mid.to_owned());
                        } else {
                            models.push(format!("{pname}/{mid}"));
                        }
                    }
                }
            }
        }
    }
    models
}

/// Standalone synchronous execution entry point backing `anix-acp run` (reuses the exact same
/// child execution & workspace isolation logic as the bridge Supervisor).
pub fn run_once(
    req: DelegateRequest,
    cwd: &Path,
    approve_ipc: Option<&Path>,
) -> Result<ChildSnapshot, String> {
    static NEXT_RUN: AtomicUsize = AtomicUsize::new(1);
    let seq = NEXT_RUN.fetch_add(1, Ordering::Relaxed);
    let child_id = format!("run-{}-{seq}", &Uuid::new_v4().simple().to_string()[..6]);
    let workspace = WorkspaceMode::parse_str(req.workspace.as_deref().unwrap_or("readonly"))?;
    let timeout_s = req
        .timeout_s
        .unwrap_or(DEFAULT_CHILD_TIMEOUT_S)
        .clamp(15, 900);

    let run_dir = std::env::temp_dir().join("anix-acp-run").join(&child_id);
    fs::create_dir_all(&run_dir)
        .map_err(|e| format!("failed creating run dir `{}`: {e}", run_dir.display()))?;
    let log_path = run_dir.join("output.md");

    let (exec_cwd, worktree_path, branch) = match workspace {
        WorkspaceMode::ReadOnly => (cwd.to_path_buf(), None, None),
        WorkspaceMode::Worktree => {
            let wt_dir = run_dir.join("worktree");
            let branch_name = format!("anix/{child_id}");
            create_git_worktree(cwd, &wt_dir, &branch_name)?;
            (
                wt_dir.clone(),
                Some(wt_dir.display().to_string()),
                Some(branch_name),
            )
        }
    };

    let cancel_flag = AtomicBool::new(false);
    let child_pid = Mutex::new(None);
    let depth = std::env::var("ANIX_ACP_DEPTH")
        .ok()
        .and_then(|s| s.parse::<usize>().ok())
        .unwrap_or(0)
        + 1;

    let wal_path = req
        .profile
        .eq_ignore_ascii_case("anix")
        .then(|| run_dir.join("child.wal.jsonl"));
    let res = execute_child_task(ChildExecParams {
        child_id: &child_id,
        profile: &req.profile,
        task: &req.task,
        context_files: &req.context_files,
        workspace,
        policy: req.policy.as_deref(),
        cwd: &exec_cwd,
        run_dir: &run_dir,
        model: req.model.as_deref(),
        effort: req.effort.as_deref(),
        resume_session_id: None,
        wal_path: wal_path.as_deref(),
        is_follow_up: false,
        approve_ipc,
        timeout: Duration::from_secs(timeout_s),
        depth,
        cancel_flag: &cancel_flag,
        child_pid: &child_pid,
    })?;

    let _ = fs::write(&log_path, &res.full_text);
    let diffstat = if workspace == WorkspaceMode::Worktree {
        git_diffstat(&exec_cwd)
    } else {
        None
    };

    Ok(ChildSnapshot {
        id: child_id,
        profile: req.profile,
        workspace: workspace.as_str().to_owned(),
        status: "done".to_owned(),
        turns: 1,
        resumable: res.resumable,
        session_id: res.session_id,
        model: Some(res.model),
        summary: Some(res.full_text),
        error: None,
        diffstat,
        worktree_path,
        branch,
        log_path: log_path.display().to_string(),
        usage: res.usage,
    })
}

struct ChildExecParams<'a> {
    child_id: &'a str,
    profile: &'a str,
    task: &'a str,
    context_files: &'a [String],
    workspace: WorkspaceMode,
    policy: Option<&'a str>,
    cwd: &'a Path,
    run_dir: &'a Path,
    model: Option<&'a str>,
    effort: Option<&'a str>,
    resume_session_id: Option<&'a str>,
    wal_path: Option<&'a Path>,
    is_follow_up: bool,
    approve_ipc: Option<&'a Path>,
    timeout: Duration,
    depth: usize,
    cancel_flag: &'a AtomicBool,
    child_pid: &'a Mutex<Option<u32>>,
}

struct ChildExecOutput {
    model: String,
    session_id: Option<String>,
    resumable: bool,
    full_text: String,
    usage: Option<Value>,
}

fn build_structured_prompt(params: &ChildExecParams<'_>) -> String {
    if params.is_follow_up {
        return params.task.trim().to_owned();
    }
    let mut prompt = String::new();
    prompt.push_str(&format!(
        "[Anix Delegated Subagent]\n- worker_id: {}\n- workspace_mode: {}\n- cwd: {}\n",
        params.child_id,
        params.workspace.as_str(),
        params.cwd.display()
    ));
    match params.workspace {
        WorkspaceMode::ReadOnly => {
            prompt.push_str(
                "- constraint: READ-ONLY mode. Do NOT modify files or run mutating commands.\n",
            );
        }
        WorkspaceMode::Worktree => {
            prompt.push_str("- constraint: Isolated git worktree. Leave changes clean and summarize modified files.\n");
        }
    }
    if !params.context_files.is_empty() {
        prompt.push_str("- context_files:\n");
        for f in params.context_files {
            prompt.push_str(&format!("  - {f}\n"));
        }
    }
    prompt.push_str("\nTask:\n");
    prompt.push_str(params.task.trim());
    prompt
}

fn execute_child_task(params: ChildExecParams<'_>) -> Result<ChildExecOutput, String> {
    if params.profile.eq_ignore_ascii_case("anix") {
        execute_native_anix_child(&params)
    } else {
        execute_acp_child(&params)
    }
}

fn execute_acp_child(params: &ChildExecParams<'_>) -> Result<ChildExecOutput, String> {
    let prof = load_profile(params.profile)?;
    let explicit_auto = params
        .policy
        .map(str::trim)
        .is_some_and(|p| p.eq_ignore_ascii_case("auto") || p.eq_ignore_ascii_case("allow"));
    let explicit_plan = params
        .policy
        .map(str::trim)
        .is_some_and(|p| p.eq_ignore_ascii_case("plan") || p.eq_ignore_ascii_case("readonly"));
    let perm = if explicit_auto {
        PermissionPolicy::AllowAll
    } else {
        PermissionPolicy::ReadOnly
    };

    let mut proc = AcpProcess::spawn(
        &prof.command,
        &prof.args,
        params.cwd,
        perm,
        false,
        false,
        false,
    )?;
    *params.child_pid.lock().unwrap_or_else(|e| e.into_inner()) = proc.pid();

    // When `policy=auto`, auto-allow directly without blocking on `approve.sock`.
    // When `policy=plan` or `readonly` (default), enforce ReadOnly directly without nagging the user.
    // Otherwise in `worktree` (or explicit `ask`), forward permissions to the human via `approve.sock`.
    let explicit_ask = params
        .policy
        .map(str::trim)
        .is_some_and(|p| p.eq_ignore_ascii_case("ask"));
    if !explicit_auto
        && !explicit_plan
        && (params.workspace == WorkspaceMode::Worktree || explicit_ask)
        && let Some(ipc) = params.approve_ipc
    {
        proc.set_approval_broker(Some(ApprovalBroker {
            ipc_path: ipc.to_path_buf(),
            worker_id: params.child_id.to_owned(),
        }));
    }

    let boot_timeout = Duration::from_secs(45);
    let caps = ClientCapabilities {
        fs: FsCapabilities {
            read_text_file: false,
            write_text_file: false,
        },
        terminal: false,
        elicitation: None,
    };
    let init = proc.initialize(caps, boot_timeout)?;
    let supports_load = init
        .agent_capabilities
        .get("loadSession")
        .or_else(|| init.agent_capabilities.get("load_session"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let supports_resume = init
        .agent_capabilities
        .get("sessionCapabilities")
        .or_else(|| init.agent_capabilities.get("session_capabilities"))
        .and_then(|sc| sc.get("resume"))
        .is_some_and(|v| !v.is_null() && v.as_bool() != Some(false));

    // Explicitly pass empty `mcpServers` (depth >= max_depth) to prevent recursive delegation.
    let session = if let Some(resume_sid) = params.resume_session_id {
        if supports_load {
            proc.load_session(resume_sid, &[], boot_timeout)?
        } else if supports_resume {
            proc.resume_session(resume_sid, &[], boot_timeout)?
        } else {
            proc.shutdown();
            return Err(format!(
                "ACP server `{}` advertises neither `loadSession` nor `sessionCapabilities.resume`; cannot resume `{resume_sid}`",
                prof.name
            ));
        }
    } else {
        proc.new_session(&[], boot_timeout)?
    };

    let mut opts = extract_session_options(&session.raw, &prof.name);
    if let Some(m) = params
        .model
        .map(str::trim)
        .filter(|s| !s.is_empty() && *s != "default")
    {
        let bare = m
            .split_once('/')
            .filter(|(p, _)| p.starts_with("acp:"))
            .map(|(_, rest)| rest)
            .unwrap_or(m);
        if bare != opts.active_model {
            let res = if let Some(ref cid) = opts.model_config_id {
                proc.set_config_option(&session.session_id, cid, bare, boot_timeout)
                    .or_else(|_| proc.set_model(&session.session_id, bare, boot_timeout))
            } else {
                proc.set_model(&session.session_id, bare, boot_timeout)
            };
            if let Ok(v) = res {
                opts.active_model = bare.to_owned();
                if v.get("configOptions").is_some() {
                    let updated = extract_session_options(&v, &prof.name);
                    if !updated.available_thought_levels.is_empty() {
                        opts.thought_config_id = updated.thought_config_id;
                    }
                }
            }
        }
    }

    if let Some(e) = params
        .effort
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("default"))
        && let Some(ref tid) = opts.thought_config_id
    {
        let _ = proc.set_config_option(&session.session_id, tid, e, boot_timeout);
    }

    if params.workspace == WorkspaceMode::ReadOnly
        && let Some((mode_cfg_id, mode_val)) = find_readonly_mode_option(&session.raw)
    {
        let _ = proc.set_config_option(
            &session.session_id,
            &mode_cfg_id,
            &mode_val,
            Duration::from_secs(10),
        );
    }

    let prompt = build_structured_prompt(params);
    let turn = proc.run_prompt_cancellable(
        &session.session_id,
        &[ContentBlock::Text { text: prompt }],
        params.timeout,
        Some(params.cancel_flag),
        |_| {},
    )?;
    proc.shutdown();

    Ok(ChildExecOutput {
        model: opts.active_model,
        session_id: Some(session.session_id),
        resumable: supports_load || supports_resume,
        full_text: turn.text,
        usage: turn.usage,
    })
}

fn find_readonly_mode_option(raw: &Value) -> Option<(String, String)> {
    let opts = raw.get("configOptions").and_then(Value::as_array)?;
    for opt in opts {
        let cat = opt.get("category").and_then(Value::as_str).unwrap_or("");
        let id = opt.get("id").and_then(Value::as_str).unwrap_or("");
        if !cat.eq_ignore_ascii_case("mode") && !id.eq_ignore_ascii_case("mode") {
            continue;
        }
        let choices = opt.get("options").and_then(Value::as_array)?;
        for preferred in ["read-only", "readonly", "plan"] {
            if choices.iter().any(|c| {
                c.get("value")
                    .and_then(Value::as_str)
                    .is_some_and(|v| v.eq_ignore_ascii_case(preferred))
            }) {
                return Some((id.to_owned(), preferred.to_owned()));
            }
        }
    }
    None
}

fn execute_native_anix_child(params: &ChildExecParams<'_>) -> Result<ChildExecOutput, String> {
    let anix_bin = resolve_anix_binary().ok_or_else(|| {
        "Layer 1 `anix` binary not found on $PATH or ~/.local/bin/anix".to_owned()
    })?;

    let agent_file = params.run_dir.join("subagent.agent");
    let constraint = match params.workspace {
        WorkspaceMode::ReadOnly => {
            "You are in READ-ONLY mode. Only inspect files and run read-only commands; never edit or create workspace files."
        }
        WorkspaceMode::Worktree => {
            "You are in an isolated git worktree. Complete the requested edits cleanly and verify them."
        }
    };
    let agent_src = format!(
        "#!/usr/bin/env anix\n---\nname: anix-subagent\nshell: msh\noutput: reply\nstderr: auto\nmax_turns: 30\n---\nYou are a focused Anix subagent (`{}`). {constraint}\nReturn a clear, concise result.\n",
        params.child_id
    );
    fs::write(&agent_file, agent_src)
        .map_err(|e| format!("failed writing subagent script: {e}"))?;

    let mut cmd = Command::new(&anix_bin);
    cmd.current_dir(params.cwd)
        .env("ANIX_ACP_DEPTH", params.depth.to_string())
        .args(["-o", "reply"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(wal) = params.wal_path {
        cmd.args(["-c", &wal.display().to_string()]);
    } else {
        cmd.args(["-c", ""]);
    }

    if let Some(raw_m) = params
        .model
        .map(str::trim)
        .filter(|s| !s.is_empty() && *s != "default")
    {
        if let Some((prov, m)) = raw_m.split_once('/') {
            cmd.args(["--provider", prov, "--model", m]);
        } else {
            cmd.args(["--model", raw_m]);
        }
    }
    if let Some(eff) = params
        .effort
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("default"))
    {
        cmd.args(["--param", &format!("reasoning_effort={eff}")]);
    }

    if params.workspace == WorkspaceMode::Worktree
        && let (Some(ipc), Some(agent_bin)) = (params.approve_ipc, resolve_anix_agent_binary())
    {
        let shell_chain = format!(
            "{} approve-wrap --ipc {} --worker-id {} -- msh",
            shell_quote(&agent_bin.display().to_string()),
            shell_quote(&ipc.display().to_string()),
            shell_quote(params.child_id)
        );
        cmd.args(["--shell", &shell_chain]);
    } else {
        cmd.args(["--shell", "msh"]);
    }

    cmd.arg(&agent_file);

    let mut child = cmd
        .spawn()
        .map_err(|e| format!("failed spawning native `anix`: {e}"))?;
    *params.child_pid.lock().unwrap_or_else(|e| e.into_inner()) = Some(child.id());

    if let Some(mut stdin) = child.stdin.take() {
        let prompt = build_structured_prompt(params);
        let _ = stdin.write_all(prompt.as_bytes());
    }

    let deadline = Instant::now() + params.timeout;
    loop {
        if params.cancel_flag.load(Ordering::Acquire) {
            let _ = child.kill();
            let _ = child.wait();
            *params.child_pid.lock().unwrap_or_else(|e| e.into_inner()) = None;
            return Err("native anix subagent cancelled".to_owned());
        }
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if Instant::now() < deadline => {
                thread::sleep(Duration::from_millis(50));
            }
            Ok(None) => {
                let _ = child.kill();
                let _ = child.wait();
                *params.child_pid.lock().unwrap_or_else(|e| e.into_inner()) = None;
                return Err("native anix subagent timed out".to_owned());
            }
            Err(e) => {
                *params.child_pid.lock().unwrap_or_else(|e| e.into_inner()) = None;
                return Err(format!("error waiting for native anix: {e}"));
            }
        }
    }

    let out = child
        .wait_with_output()
        .map_err(|e| format!("failed collecting native anix output: {e}"))?;
    *params.child_pid.lock().unwrap_or_else(|e| e.into_inner()) = None;

    if !out.status.success() {
        let err_text = String::from_utf8_lossy(&out.stderr).trim().to_owned();
        return Err(if err_text.is_empty() {
            format!("native anix exited with {}", out.status)
        } else {
            err_text
        });
    }

    Ok(ChildExecOutput {
        model: params.model.unwrap_or("anix-default").to_owned(),
        session_id: params.wal_path.map(|p| p.display().to_string()),
        resumable: params.wal_path.is_some(),
        full_text: String::from_utf8_lossy(&out.stdout).trim().to_owned(),
        usage: None,
    })
}

fn create_git_worktree(repo_cwd: &Path, wt_dir: &Path, branch: &str) -> Result<(), String> {
    let check = Command::new("git")
        .current_dir(repo_cwd)
        .args(["rev-parse", "--is-inside-work-tree"])
        .output()
        .map_err(|e| format!("failed invoking git for worktree: {e}"))?;
    if !check.status.success() {
        return Err("`workspace: worktree` requires a git repository (use `readonly` for non-git directories)".to_owned());
    }
    let out = Command::new("git")
        .current_dir(repo_cwd)
        .args([
            "worktree",
            "add",
            "-b",
            branch,
            &wt_dir.display().to_string(),
            "HEAD",
        ])
        .output()
        .map_err(|e| format!("git worktree add failed: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "git worktree add failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(())
}

fn git_diffstat(wt_dir: &Path) -> Option<String> {
    let out = Command::new("git")
        .current_dir(wt_dir)
        .args(["status", "--short"])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let s = String::from_utf8_lossy(&out.stdout).trim().to_owned();
    if s.is_empty() { None } else { Some(s) }
}

fn shell_quote(s: &str) -> String {
    if !s.is_empty()
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'/' | b'.' | b'_' | b'-' | b':'))
    {
        return s.to_owned();
    }
    format!("'{}'", s.replace('\'', "'\\''"))
}
