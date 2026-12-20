//! One-shot subagent runner (`anix-acp run`) and local agent discovery (`discover_agents`).
//!
//! Multi-turn delegated sessions are owned exclusively by `anix-agent daemon`
//! (`/api/sessions/delegate`, `/send`, `/wait`, `/approve`, `/cancel`).

use std::fs;
use std::io::Write;
use std::path::Path;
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
use crate::profiles::load_profile;
pub use crate::supervisor_discovery::{AgentEntry, discover_agents};
use crate::supervisor_discovery::{resolve_anix_agent_binary, resolve_anix_binary};

const DEFAULT_CHILD_TIMEOUT_S: u64 = 300;

/// Workspace isolation mode for delegated subagents (orthogonal to permission `policy`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum WorkspaceMode {
    /// Run directly in the target `cwd` (works in non-git directories as well).
    #[default]
    Direct,
    /// Dedicated `git worktree` branch (never auto-merged; parent/user decides).
    Worktree,
}

impl WorkspaceMode {
    pub fn parse_str(raw: &str) -> Result<Self, String> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "" | "direct" => Ok(Self::Direct),
            "worktree" => Ok(Self::Worktree),
            other => Err(format!(
                "invalid workspace `{other}` (expected `direct` or `worktree`)"
            )),
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Direct => "direct",
            Self::Worktree => "worktree",
        }
    }
}

/// Orthogonal permission policy for standalone delegated subagents (defaults to `Plan`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum DelegatedPolicy {
    #[default]
    Plan,
    Ask,
    Auto,
}

impl DelegatedPolicy {
    fn parse_opt(raw: Option<&str>) -> Result<Self, String> {
        let Some(v) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
            return Ok(Self::Plan);
        };
        match v.to_ascii_lowercase().as_str() {
            "plan" => Ok(Self::Plan),
            "ask" => Ok(Self::Ask),
            "auto" => Ok(Self::Auto),
            other => Err(format!(
                "invalid permission policy `{other}` (expected `plan`, `ask`, or `auto`)"
            )),
        }
    }

    const fn as_str(self) -> &'static str {
        match self {
            Self::Plan => "plan",
            Self::Ask => "ask",
            Self::Auto => "auto",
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

fn resolve_child_timeout(timeout_s: Option<u64>, effort: Option<&str>) -> Duration {
    match timeout_s {
        Some(0) => Duration::ZERO,
        Some(secs) => Duration::from_secs(secs.max(15)),
        None if effort.is_some_and(|e| e.trim().eq_ignore_ascii_case("persistent")) => {
            Duration::ZERO
        }
        None => Duration::from_secs(DEFAULT_CHILD_TIMEOUT_S),
    }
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
    let workspace = WorkspaceMode::parse_str(req.workspace.as_deref().unwrap_or("direct"))?;
    let policy = DelegatedPolicy::parse_opt(req.policy.as_deref())?;
    let timeout = resolve_child_timeout(req.timeout_s, req.effort.as_deref());

    let run_dir = std::env::temp_dir().join("anix-acp-run").join(&child_id);
    fs::create_dir_all(&run_dir)
        .map_err(|e| format!("failed creating run dir `{}`: {e}", run_dir.display()))?;
    let log_path = run_dir.join("output.md");

    let (exec_cwd, worktree_path, branch) = match workspace {
        WorkspaceMode::Direct => (cwd.to_path_buf(), None, None),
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
        policy,
        cwd: &exec_cwd,
        run_dir: &run_dir,
        model: req.model.as_deref(),
        effort: req.effort.as_deref(),
        resume_session_id: None,
        wal_path: wal_path.as_deref(),
        is_follow_up: false,
        approve_ipc,
        timeout,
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
    policy: DelegatedPolicy,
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
        "[Anix Delegated Subagent]\n- worker_id: {}\n- workspace_mode: {}\n- permission_policy: {}\n- cwd: {}\n",
        params.child_id,
        params.workspace.as_str(),
        params.policy.as_str(),
        params.cwd.display()
    ));
    match params.workspace {
        WorkspaceMode::Direct => {
            prompt.push_str("- workspace_constraint: Running directly in target directory.\n");
        }
        WorkspaceMode::Worktree => {
            prompt.push_str("- workspace_constraint: Isolated git worktree. Leave changes clean and summarize modified files.\n");
        }
    }
    match params.policy {
        DelegatedPolicy::Plan => {
            prompt.push_str(
                "- permission_constraint: READ-ONLY (`plan`) policy. Do NOT modify files or run mutating commands.\n",
            );
        }
        DelegatedPolicy::Ask => {
            prompt.push_str(
                "- permission_constraint: `ask` policy. Only make changes explicitly requested by the task; mutating commands require approval.\n",
            );
        }
        DelegatedPolicy::Auto => {
            prompt.push_str(
                "- permission_constraint: `auto` policy. Only make changes explicitly requested by the task.\n",
            );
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
    if params.policy == DelegatedPolicy::Ask && params.approve_ipc.is_none() {
        return Err(
            "standalone `policy: ask` requires an active approval broker (`anix-agent daemon`); pass `policy: plan` or `policy: auto`".to_owned(),
        );
    }
    let perm = match params.policy {
        DelegatedPolicy::Auto => PermissionPolicy::AllowAll,
        DelegatedPolicy::Plan | DelegatedPolicy::Ask => PermissionPolicy::ReadOnly,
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

    if params.policy == DelegatedPolicy::Ask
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

    if params.policy == DelegatedPolicy::Plan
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
    if params.policy == DelegatedPolicy::Ask && params.approve_ipc.is_none() {
        return Err(
            "standalone `policy: ask` requires an active approval broker (`anix-agent daemon`); pass `policy: plan` or `policy: auto`".to_owned(),
        );
    }
    let workspace_note = match params.workspace {
        WorkspaceMode::Direct => "You are running directly in the target workspace directory.",
        WorkspaceMode::Worktree => "You are in an isolated git worktree.",
    };
    let policy_note = match params.policy {
        DelegatedPolicy::Plan => {
            "You are in READ-ONLY (`plan`) policy. Only inspect files and run read-only commands; never edit or create workspace files."
        }
        DelegatedPolicy::Ask => {
            "You are in `ask` policy. Only make requested edits cleanly; mutating commands require approval."
        }
        DelegatedPolicy::Auto => {
            "You are in `auto` policy. Complete the requested edits cleanly and verify them."
        }
    };
    let agent_src = format!(
        "#!/usr/bin/env anix\n---\nname: anix-subagent\nshell: msh\noutput: reply\nstderr: auto\nmax_turns: 30\n---\nYou are a focused Anix subagent (`{}`). {workspace_note} {policy_note}\nReturn a clear, concise result.\n",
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

    if params.policy == DelegatedPolicy::Ask
        && let (Some(ipc), Some(agent_bin)) = (params.approve_ipc, resolve_anix_agent_binary())
    {
        let shell_chain = format!(
            "{} approve-wrap --ipc {} --worker-id {} -- msh",
            workbench_proto::shell_quote(&agent_bin.display().to_string()),
            workbench_proto::shell_quote(&ipc.display().to_string()),
            workbench_proto::shell_quote(params.child_id)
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

    let deadline = (!params.timeout.is_zero()).then(|| Instant::now() + params.timeout);
    loop {
        if params.cancel_flag.load(Ordering::Acquire) {
            let _ = child.kill();
            let _ = child.wait();
            *params.child_pid.lock().unwrap_or_else(|e| e.into_inner()) = None;
            return Err("native anix subagent cancelled".to_owned());
        }
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if deadline.is_none_or(|dl| Instant::now() < dl) => {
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
        return Err(
            "`workspace: worktree` requires a git repository (use `direct` for non-git directories)"
                .to_owned(),
        );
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn workspace_and_policy_parse_orthogonally_without_legacy_aliases() {
        assert_eq!(WorkspaceMode::parse_str("").unwrap(), WorkspaceMode::Direct);
        assert_eq!(
            WorkspaceMode::parse_str("direct").unwrap(),
            WorkspaceMode::Direct
        );
        assert_eq!(
            WorkspaceMode::parse_str("worktree").unwrap(),
            WorkspaceMode::Worktree
        );
        assert!(WorkspaceMode::parse_str("readonly").is_err());
        assert!(WorkspaceMode::parse_str("wt").is_err());

        assert_eq!(
            DelegatedPolicy::parse_opt(None).unwrap(),
            DelegatedPolicy::Plan
        );
        assert_eq!(
            DelegatedPolicy::parse_opt(Some("plan")).unwrap(),
            DelegatedPolicy::Plan
        );
        assert_eq!(
            DelegatedPolicy::parse_opt(Some("ask")).unwrap(),
            DelegatedPolicy::Ask
        );
        assert_eq!(
            DelegatedPolicy::parse_opt(Some("auto")).unwrap(),
            DelegatedPolicy::Auto
        );
    }

    #[test]
    fn resolve_child_timeout_supports_unlimited_and_persistent_effort() {
        assert_eq!(resolve_child_timeout(Some(0), None), Duration::ZERO);
        assert_eq!(
            resolve_child_timeout(None, Some("persistent")),
            Duration::ZERO
        );
        assert_eq!(
            resolve_child_timeout(None, Some(" PERSISTENT ")),
            Duration::ZERO
        );
        assert_eq!(
            resolve_child_timeout(Some(3600), Some("persistent")),
            Duration::from_secs(3600)
        );
        assert_eq!(
            resolve_child_timeout(Some(5), None),
            Duration::from_secs(15)
        );
        assert_eq!(
            resolve_child_timeout(None, Some("high")),
            Duration::from_secs(DEFAULT_CHILD_TIMEOUT_S)
        );
        assert!(DelegatedPolicy::parse_opt(Some("readonly")).is_err());
    }
}
