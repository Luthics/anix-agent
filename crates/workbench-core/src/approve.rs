//! Layer 3 shell approval wrapper (`anix-agent approve-wrap`) and parent Unix domain socket
//! approval broker.
//!
//! By routing approval prompts over a private `0600` Unix domain socket instead of opening
//! `/dev/tty` directly, `anix-agent` preserves full ownership of the interactive terminal while
//! staying 100% compliant with `anix-core`'s `--shell` wrapper chain contract (RFC §6.1).

use std::collections::HashSet;
use std::env;
use std::io::{self, BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::mpsc;
use std::thread;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::platform::{self, LocalIpcServer, LocalIpcStream};
use workbench_proto::{ApprovalPolicy, ElicitationDecision, ElicitationMode};

const DENY_TO_MODEL_EXIT: u8 = 126;
const ABORT_TEMPFAIL_EXIT: u8 = 75;

/// Default read-only / inspection commands allowed automatically in `Ask` and `Plan` modes.
pub const DEFAULT_SAFE_COMMANDS: &[&str] = &[
    "ls",
    "dir",
    "cat",
    "head",
    "tail",
    "rg",
    "grep",
    "find",
    "pwd",
    "wc",
    "which",
    "echo",
    "printf",
    "stat",
    "file",
    "tree",
    "Get-ChildItem",
    "Get-Content",
    "Select-String",
    "Get-Location",
    "Test-Path",
    "git status",
    "git diff",
    "git log",
    "git show",
    "git branch",
    "anix log",
    "anix fsck",
    "aclr",
    "aview",
    "aplan",
];

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ApprovalRequestWire {
    pub worker_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    pub cmd: String,
    pub cwd: String,
    /// `true` when the backend honors an edited command string (native shell wrapper).
    #[serde(default = "default_true")]
    pub editable: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "decision", rename_all = "snake_case")]
pub enum ApprovalResponseWire {
    Allow { cmd: String },
    Deny { reason: String },
    Abort { reason: String },
}

/// Interactive ACP `elicitation/create` request sent over the shared UDS broker socket.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ElicitationRequestWire {
    pub worker_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
    #[serde(default)]
    pub mode: ElicitationMode,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub requested_schema: Option<Value>,
}

/// Live ACP elicitation request delivered from the UDS server thread to the host engine.
#[derive(Debug)]
pub struct PendingElicitation {
    pub worker_id: String,
    pub session_id: Option<String>,
    pub tool_call_id: Option<String>,
    pub mode: ElicitationMode,
    pub message: String,
    pub url: Option<String>,
    pub requested_schema: Option<Value>,
    reply_tx: Option<mpsc::SyncSender<ElicitationDecision>>,
}

impl PendingElicitation {
    /// Construct a display-only elicitation mirrored from a remote host daemon.
    pub fn detached(
        worker_id: impl Into<String>,
        tool_call_id: Option<String>,
        mode: ElicitationMode,
        message: impl Into<String>,
        url: Option<String>,
        requested_schema: Option<Value>,
    ) -> Self {
        Self {
            worker_id: worker_id.into(),
            session_id: None,
            tool_call_id,
            mode,
            message: message.into(),
            url,
            requested_schema,
            reply_tx: None,
        }
    }

    #[cfg(test)]
    pub fn new_for_test(
        worker_id: impl Into<String>,
        message: impl Into<String>,
        requested_schema: Option<Value>,
    ) -> (Self, mpsc::Receiver<ElicitationDecision>) {
        let (tx, rx) = mpsc::sync_channel(1);
        (
            Self {
                worker_id: worker_id.into(),
                session_id: None,
                tool_call_id: None,
                mode: ElicitationMode::Form,
                message: message.into(),
                url: None,
                requested_schema,
                reply_tx: Some(tx),
            },
            rx,
        )
    }

    pub fn resolve(mut self, decision: ElicitationDecision) {
        if let Some(tx) = self.reply_tx.take() {
            let _ = tx.send(decision);
        }
    }

    pub fn cancel(self) {
        self.resolve(ElicitationDecision::Cancel);
    }
}

/// Live approval request delivered from the UDS server thread to the `App` event loop.
#[derive(Debug)]
pub struct PendingApproval {
    pub worker_id: String,
    pub session_id: Option<String>,
    pub cmd: String,
    pub cwd: String,
    pub editable: bool,
    reply_tx: Option<mpsc::SyncSender<ApprovalResponseWire>>,
}

impl PendingApproval {
    /// Construct a display-only approval mirrored from a remote host daemon (resolved over IPC,
    /// not via a local `approve-wrap` Unix socket).
    pub fn detached(
        worker_id: impl Into<String>,
        cmd: impl Into<String>,
        cwd: impl Into<String>,
    ) -> Self {
        Self::detached_with_editable(worker_id, cmd, cwd, true)
    }

    /// Construct a display-only mirrored approval with explicit editability.
    pub fn detached_with_editable(
        worker_id: impl Into<String>,
        cmd: impl Into<String>,
        cwd: impl Into<String>,
        editable: bool,
    ) -> Self {
        Self {
            worker_id: worker_id.into(),
            session_id: None,
            cmd: cmd.into(),
            cwd: cwd.into(),
            editable,
            reply_tx: None,
        }
    }

    #[cfg(test)]
    pub fn new_for_test(
        worker_id: impl Into<String>,
        cmd: impl Into<String>,
        cwd: impl Into<String>,
    ) -> (Self, mpsc::Receiver<ApprovalResponseWire>) {
        Self::new_for_test_with_editable(worker_id, cmd, cwd, true)
    }

    #[cfg(test)]
    pub fn new_for_test_with_editable(
        worker_id: impl Into<String>,
        cmd: impl Into<String>,
        cwd: impl Into<String>,
        editable: bool,
    ) -> (Self, mpsc::Receiver<ApprovalResponseWire>) {
        let (tx, rx) = mpsc::sync_channel(1);
        (
            Self {
                worker_id: worker_id.into(),
                session_id: None,
                cmd: cmd.into(),
                cwd: cwd.into(),
                editable,
                reply_tx: Some(tx),
            },
            rx,
        )
    }

    pub fn allow(mut self, cmd: String) {
        if let Some(tx) = self.reply_tx.take() {
            let _ = tx.send(ApprovalResponseWire::Allow { cmd });
        }
    }

    pub fn deny(mut self, reason: impl Into<String>) {
        if let Some(tx) = self.reply_tx.take() {
            let _ = tx.send(ApprovalResponseWire::Deny {
                reason: reason.into(),
            });
        }
    }

    pub fn abort(mut self, reason: impl Into<String>) {
        if let Some(tx) = self.reply_tx.take() {
            let _ = tx.send(ApprovalResponseWire::Abort {
                reason: reason.into(),
            });
        }
    }
}

/// Session-scoped Unix domain socket server accepting approval queries from `approve-wrap`.
#[derive(Debug)]
pub struct ApprovalServer {
    ipc: LocalIpcServer,
}

impl ApprovalServer {
    pub fn start(
        runtime_dir: &Path,
        on_request: impl Fn(PendingApproval) + Send + 'static,
    ) -> io::Result<Self> {
        Self::start_with_elicitation(runtime_dir, on_request, |pending| {
            pending.cancel();
        })
    }

    /// Start the UDS broker accepting both legacy shell `ApprovalRequestWire` and tagged
    /// ACP `ElicitationRequestWire` (`"kind": "elicitation"`) requests on the same `0600` socket.
    pub fn start_with_elicitation(
        runtime_dir: &Path,
        on_approval: impl Fn(PendingApproval) + Send + 'static,
        on_elicitation: impl Fn(PendingElicitation) + Send + 'static,
    ) -> io::Result<Self> {
        let ipc = LocalIpcServer::bind(runtime_dir, "ap", move |stream| {
            let mut reader = BufReader::new(match stream.try_clone() {
                Ok(s) => s,
                Err(_) => return,
            });
            let mut line = String::new();
            if reader.read_line(&mut line).ok().unwrap_or(0) == 0 {
                return;
            }
            let trimmed = line.trim();
            let Ok(raw_val) = serde_json::from_str::<Value>(trimmed) else {
                let _ = write_response(
                    stream,
                    &ApprovalResponseWire::Abort {
                        reason: "malformed broker request".into(),
                    },
                );
                return;
            };

            if raw_val.get("kind").and_then(Value::as_str) == Some("elicitation") {
                let Ok(req) = serde_json::from_value::<ElicitationRequestWire>(raw_val) else {
                    let _ = write_json_response(stream, &ElicitationDecision::Cancel);
                    return;
                };
                let (reply_tx, reply_rx) = mpsc::sync_channel::<ElicitationDecision>(1);
                on_elicitation(PendingElicitation {
                    worker_id: req.worker_id,
                    session_id: req.session_id,
                    tool_call_id: req.tool_call_id,
                    mode: req.mode,
                    message: req.message,
                    url: req.url,
                    requested_schema: req.requested_schema,
                    reply_tx: Some(reply_tx),
                });
                thread::spawn(move || {
                    let resp = reply_rx.recv().unwrap_or(ElicitationDecision::Cancel);
                    let _ = write_json_response(stream, &resp);
                });
                return;
            }

            let Ok(req) = serde_json::from_value::<ApprovalRequestWire>(raw_val) else {
                let _ = write_response(
                    stream,
                    &ApprovalResponseWire::Abort {
                        reason: "malformed approval request".into(),
                    },
                );
                return;
            };
            let (reply_tx, reply_rx) = mpsc::sync_channel::<ApprovalResponseWire>(1);
            on_approval(PendingApproval {
                worker_id: req.worker_id,
                session_id: req.session_id,
                cmd: req.cmd,
                cwd: req.cwd,
                editable: req.editable,
                reply_tx: Some(reply_tx),
            });

            // Respond on a lightweight detached thread so concurrent workers never head-of-line block.
            thread::spawn(move || {
                let resp = reply_rx.recv().unwrap_or(ApprovalResponseWire::Abort {
                    reason: "approval session closed".into(),
                });
                let _ = write_response(stream, &resp);
            });
        })?;

        Ok(Self { ipc })
    }

    pub fn socket_path(&self) -> &Path {
        self.ipc.endpoint_path()
    }
}

fn write_response(stream: LocalIpcStream, resp: &ApprovalResponseWire) -> io::Result<()> {
    write_json_response(stream, resp)
}

fn write_json_response<T: Serialize>(mut stream: LocalIpcStream, resp: &T) -> io::Result<()> {
    let mut line =
        serde_json::to_string(resp).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    line.push('\n');
    stream.write_all(line.as_bytes())?;
    stream.flush()
}

/// Returns `true` if `cmd` starts with a bracketed ACP/risk display prefix such as
/// `[unsandboxed]`, `[daemon]`, `[+permissions]`, or `[acp:edit]`.
pub fn has_approval_tag_prefix(cmd: &str) -> bool {
    let t = cmd.trim_start();
    t.starts_with('[') && t.find(']').is_some()
}

/// Returns `true` for explicitly read-only ACP permission prompts (`[acp:read]`, `[acp:search]`,
/// `[acp:think]`) so `Plan` and `Ask` modes do not falsely auto-deny read-only ACP tools.
pub fn is_acp_readonly_permission(cmd: &str) -> bool {
    let t = cmd.trim();
    const READONLY_PREFIXES: &[&str] = &["[acp:read]", "[acp:search]", "[acp:think]"];
    READONLY_PREFIXES.iter().any(|p| {
        t.get(..p.len())
            .is_some_and(|head| head.eq_ignore_ascii_case(p))
            && t.as_bytes()
                .get(p.len())
                .is_none_or(|b| b.is_ascii_whitespace())
    })
}

/// Validate that a candidate `always_allowed_commands` entry is a real executable token rather than
/// a bracketed display tag (such as `[unsandboxed]` or `[acp:read]`) or whitespace.
pub fn is_valid_always_allowed_entry(bin: &str) -> bool {
    let t = bin.trim();
    !t.is_empty()
        && !t.starts_with('[')
        && !t.ends_with(']')
        && !t.chars().any(char::is_whitespace)
        && !t.contains('=')
}

/// Extract the executable name eligible for `AllowAlwaysSession` / `AllowAlwaysPersistent`.
///
/// Rejects:
/// - Bracketed risk/tool tags (`[unsandboxed]`, `[daemon]`, `[+permissions]`, `[acp:*]`) so
///   escalated or non-shell prompts can never poison the allowlist.
/// - Compound/chained commands (`&&`, `||`, `;`, `|`, redirections, command substitutions) because
///   `try_auto_decide` only auto-allows single simple commands.
/// - Leading `KEY=VAL` environment assignments (prevents `LD_PRELOAD=... <allowed_bin>` bypass).
pub fn eligible_always_allow_bin(cmd: &str) -> Option<String> {
    let trimmed = cmd.trim();
    if trimmed.is_empty() || has_approval_tag_prefix(trimmed) || !is_single_simple_command(trimmed)
    {
        return None;
    }
    let words = split_shell_words(trimmed);
    let first = words.first()?;
    if !is_valid_always_allowed_entry(first) {
        return None;
    }
    Some(first.clone())
}

/// Evaluate automatic approval rules before deciding whether to show an inline prompt.
/// Returns `Some(ApprovalResponseWire)` if decided automatically, or `None` if user input is needed.
pub fn try_auto_decide(
    policy: ApprovalPolicy,
    always_allowed: &HashSet<String>,
    cmd: &str,
) -> Option<ApprovalResponseWire> {
    match policy {
        ApprovalPolicy::Auto => Some(ApprovalResponseWire::Allow {
            cmd: cmd.to_owned(),
        }),
        ApprovalPolicy::Plan => {
            if is_acp_readonly_permission(cmd) || matches_safe_commands(cmd) {
                Some(ApprovalResponseWire::Allow {
                    cmd: cmd.to_owned(),
                })
            } else {
                Some(ApprovalResponseWire::Deny {
                    reason: "Plan mode (read-only): mutating shell commands are blocked. Propose a plan or ask the user to switch mode (Shift+Tab).".into(),
                })
            }
        }
        ApprovalPolicy::Ask => {
            if is_acp_readonly_permission(cmd) || matches_safe_commands(cmd) {
                return Some(ApprovalResponseWire::Allow {
                    cmd: cmd.to_owned(),
                });
            }
            if let Some(bin) = eligible_always_allow_bin(cmd)
                && always_allowed.contains(&bin)
            {
                return Some(ApprovalResponseWire::Allow {
                    cmd: cmd.to_owned(),
                });
            }
            None
        }
    }
}

/// Entry point for `anix-agent approve-wrap --ipc <SOCK> --worker-id <ID> -- <SHELL> ... -c <CMD>`.
pub fn run_approve_wrap(ipc: &Path, worker_id: &str, wrapped: &[String]) -> ExitCode {
    if wrapped.is_empty() {
        eprintln!("anix-agent approve-wrap: missing wrapped shell command");
        return ExitCode::from(2);
    }
    let shell_spec = &wrapped[0];
    let shell_args = wrapped[1..].to_vec();
    let mut cmd_idx = None;
    for idx in 0..shell_args.len() {
        if shell_args[idx] == "-c" && idx + 1 < shell_args.len() {
            cmd_idx = Some(idx + 1);
        }
    }
    let Some(cmd_idx) = cmd_idx else {
        eprintln!("anix-agent approve-wrap: wrapped command must contain `-c <CMD>`");
        return ExitCode::from(2);
    };
    let cmd_str = shell_args[cmd_idx].clone();
    let cwd = env::current_dir()
        .map(|p| p.display().to_string())
        .unwrap_or_default();

    let mut stream = match LocalIpcStream::connect(ipc) {
        Ok(s) => s,
        Err(err) => {
            eprintln!(
                "anix-agent approve-wrap: failed connecting to `{}`: {err}",
                ipc.display()
            );
            return ExitCode::from(ABORT_TEMPFAIL_EXIT);
        }
    };

    let session_id = env::var("ANIX_SESSION_ID")
        .ok()
        .filter(|s| !s.trim().is_empty());
    let req = ApprovalRequestWire {
        worker_id: worker_id.to_owned(),
        session_id,
        cmd: cmd_str,
        cwd,
        editable: true,
    };
    let Ok(mut payload) = serde_json::to_string(&req) else {
        eprintln!("anix-agent approve-wrap: failed serializing approval request");
        return ExitCode::from(ABORT_TEMPFAIL_EXIT);
    };
    payload.push('\n');
    if let Err(err) = stream
        .write_all(payload.as_bytes())
        .and_then(|_| stream.flush())
    {
        eprintln!("anix-agent approve-wrap: failed writing approval request: {err}");
        return ExitCode::from(ABORT_TEMPFAIL_EXIT);
    }

    let mut reader = BufReader::new(stream);
    let mut resp_line = String::new();
    match reader.read_line(&mut resp_line) {
        Ok(0) | Err(_) => {
            eprintln!("anix-agent approve-wrap: approval broker closed connection (Fail-Closed)");
            return ExitCode::from(ABORT_TEMPFAIL_EXIT);
        }
        Ok(_) => {}
    }

    let resp: ApprovalResponseWire = match serde_json::from_str(resp_line.trim()) {
        Ok(r) => r,
        Err(err) => {
            eprintln!("anix-agent approve-wrap: invalid approval response: {err}");
            return ExitCode::from(ABORT_TEMPFAIL_EXIT);
        }
    };

    match resp {
        ApprovalResponseWire::Allow { cmd: final_cmd } => {
            let mut exec_args = shell_args;
            exec_args[cmd_idx] = final_cmd;
            let resolved_shell = resolve_shell_bin(shell_spec);
            platform::exec_or_run_command(&resolved_shell, &exec_args)
        }
        ApprovalResponseWire::Deny { reason } => {
            println!("Error: {reason}");
            ExitCode::from(DENY_TO_MODEL_EXIT)
        }
        ApprovalResponseWire::Abort { reason } => {
            eprintln!("anix-agent approve-wrap: {reason}");
            ExitCode::from(ABORT_TEMPFAIL_EXIT)
        }
    }
}

fn resolve_shell_bin(spec: &str) -> PathBuf {
    if spec.contains('/') || spec.contains('\\') {
        if let Some(rest) = spec.strip_prefix("~/")
            && let Some(home) = platform::discover_home_dir()
        {
            let p = home.join(rest);
            return platform::resolve_exe_candidate(&p).unwrap_or(p);
        }
        let p = PathBuf::from(spec);
        return platform::resolve_exe_candidate(&p).unwrap_or(p);
    }
    if let Some(path_var) = env::var_os("PATH") {
        for dir in env::split_paths(&path_var) {
            if let Some(found) = platform::resolve_exe_candidate(&dir.join(spec)) {
                return found;
            }
        }
    }
    if let Some(home) = platform::discover_home_dir()
        && let Some(found) =
            platform::resolve_exe_candidate(&home.join(".local/libexec/anix").join(spec))
    {
        return found;
    }
    if let Ok(exe) = env::current_exe()
        && let Some(dir) = exe.parent()
        && let Some(found) = platform::resolve_exe_candidate(&dir.join(spec))
    {
        return found;
    }
    PathBuf::from(spec)
}

/// Safe read-only pipeline matcher (rejects redirections, command substitutions, `;`, `&&`, `||`, `&`).
pub fn matches_safe_commands(cmd: &str) -> bool {
    let trimmed = cmd.trim();
    if trimmed.is_empty() {
        return false;
    }
    if is_safe_aplan_heredoc(trimmed) {
        return true;
    }
    let Some(segments) = split_safe_pipeline(trimmed) else {
        return false;
    };
    if segments.is_empty() {
        return false;
    }
    segments.iter().all(|seg| segment_is_safe(seg))
}

/// Strictly validate `aplan <<'EOF'\n...\nEOF` (and safe unquoted heredocs without shell
/// expansions) so the agent can update the ephemeral live progress checklist without triggering
/// approval prompts in `ask` mode or being blocked in `plan` mode.
fn is_safe_aplan_heredoc(cmd: &str) -> bool {
    let mut lines: Vec<&str> = cmd.lines().collect();
    while lines.last().is_some_and(|l| l.trim().is_empty()) {
        lines.pop();
    }
    if lines.len() < 2 {
        return false;
    }
    let first = lines[0].trim();
    let Some(after_cmd) = first.strip_prefix("aplan") else {
        return false;
    };
    if !after_cmd.starts_with(char::is_whitespace) {
        return false;
    }
    let rest = after_cmd.trim();
    let Some(after_redir) = rest.strip_prefix("<<") else {
        return false;
    };
    let (strip_tabs, raw_delim) = match after_redir.strip_prefix('-') {
        Some(r) => (true, r.trim()),
        None => (false, after_redir.trim()),
    };
    if raw_delim.is_empty() {
        return false;
    }
    let (quoted, delim) = if raw_delim.len() >= 2
        && ((raw_delim.starts_with('\'') && raw_delim.ends_with('\''))
            || (raw_delim.starts_with('"') && raw_delim.ends_with('"')))
    {
        (true, &raw_delim[1..raw_delim.len() - 1])
    } else {
        (false, raw_delim)
    };
    if delim.is_empty()
        || !delim
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
    {
        return false;
    }
    let matches_delim = |line: &str| {
        if strip_tabs {
            line.trim_start_matches('\t') == delim
        } else {
            line == delim
        }
    };
    let last_idx = lines.len() - 1;
    if !matches_delim(lines[last_idx]) {
        return false;
    }
    for &body_line in &lines[1..last_idx] {
        // Reject early delimiter termination (prevents smuggled commands after the heredoc).
        if matches_delim(body_line) {
            return false;
        }
        // Unquoted heredocs perform `$()` / backtick / `$VAR` expansion in POSIX sh.
        if !quoted && body_line.contains(['$', '`', '\\']) {
            return false;
        }
    }
    true
}

pub fn is_single_simple_command(cmd: &str) -> bool {
    split_safe_pipeline(cmd.trim()).is_some_and(|segs| segs.len() == 1)
}

pub fn extract_argv0(cmd: &str) -> Option<String> {
    let words = split_shell_words(cmd);
    for w in words {
        if w.contains('=') && !w.starts_with('=') && !w.starts_with('-') {
            continue;
        }
        return Some(w);
    }
    None
}

fn segment_is_safe(segment: &str) -> bool {
    let tokens = split_shell_words(segment);
    if tokens.is_empty() {
        return false;
    }
    let first = &tokens[0];
    let first_two = if tokens.len() >= 2 {
        Some(format!("{} {}", tokens[0], tokens[1]))
    } else {
        None
    };

    let matched = DEFAULT_SAFE_COMMANDS.iter().any(|&allowed| {
        if allowed.contains(' ') {
            first_two.as_deref() == Some(allowed)
        } else {
            first == allowed
        }
    });
    if !matched {
        return false;
    }

    // Argument-level read-only guards for commands that also have destructive/mutating flags.
    if first == "find" {
        for arg in &tokens[1..] {
            if matches!(
                arg.as_str(),
                "-delete"
                    | "-exec"
                    | "-execdir"
                    | "-ok"
                    | "-okdir"
                    | "-fls"
                    | "-fprint"
                    | "-fprint0"
                    | "-fprintf"
            ) {
                return false;
            }
        }
    } else if first_two.as_deref() == Some("git branch") {
        // Only allow strictly read-only inspection forms of `git branch` (no branch creation,
        // deletion, rename, copy, or upstream mutation).
        for arg in &tokens[2..] {
            let a = arg.as_str();
            let is_readonly_flag = matches!(
                a,
                "-a" | "--all"
                    | "-r"
                    | "--remotes"
                    | "-l"
                    | "--list"
                    | "-v"
                    | "-vv"
                    | "--verbose"
                    | "--show-current"
                    | "--merged"
                    | "--no-merged"
                    | "--contains"
                    | "--no-contains"
                    | "--points-at"
                    | "--abbrev"
                    | "--no-abbrev"
                    | "--color"
                    | "--no-color"
                    | "--column"
                    | "--no-column"
                    | "--ignore-case"
                    | "-i"
            ) || a.starts_with("--sort=")
                || a.starts_with("--format=")
                || a.starts_with("--color=")
                || a.starts_with("--abbrev=");
            if !is_readonly_flag {
                return false;
            }
        }
    }

    true
}

fn split_safe_pipeline(cmd: &str) -> Option<Vec<String>> {
    let mut segments = Vec::new();
    let mut cur = String::new();
    let mut chars = cmd.chars().peekable();
    let mut in_single = false;
    let mut in_double = false;

    while let Some(ch) = chars.next() {
        if in_single {
            if ch == '\'' {
                in_single = false;
            }
            cur.push(ch);
            continue;
        }
        if in_double {
            if ch == '\\' {
                cur.push(ch);
                if let Some(next) = chars.next() {
                    cur.push(next);
                }
                continue;
            }
            if ch == '`' || (ch == '$' && chars.peek() == Some(&'(')) {
                return None;
            }
            if ch == '"' {
                in_double = false;
            }
            cur.push(ch);
            continue;
        }
        match ch {
            '\'' => {
                in_single = true;
                cur.push(ch);
            }
            '"' => {
                in_double = true;
                cur.push(ch);
            }
            '\\' => {
                cur.push(ch);
                if let Some(next) = chars.next() {
                    cur.push(next);
                }
            }
            ';' | '&' | '>' | '<' | '`' | '\n' => return None,
            '$' if chars.peek() == Some(&'(') => return None,
            '|' => {
                if chars.peek() == Some(&'|') {
                    return None;
                }
                let seg = cur.trim().to_owned();
                if seg.is_empty() {
                    return None;
                }
                segments.push(seg);
                cur.clear();
            }
            _ => cur.push(ch),
        }
    }

    if in_single || in_double {
        return None;
    }
    let last = cur.trim().to_owned();
    if !last.is_empty() {
        segments.push(last);
    }
    Some(segments)
}

fn split_shell_words(input: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut cur = String::new();
    let mut in_single = false;
    let mut in_double = false;
    let mut chars = input.chars().peekable();

    while let Some(ch) = chars.next() {
        if in_single {
            if ch == '\'' {
                in_single = false;
            } else {
                cur.push(ch);
            }
        } else if in_double {
            if ch == '\\' {
                if let Some(next) = chars.next() {
                    cur.push(next);
                }
            } else if ch == '"' {
                in_double = false;
            } else {
                cur.push(ch);
            }
        } else {
            match ch {
                '\'' => in_single = true,
                '"' => in_double = true,
                '\\' => {
                    if let Some(next) = chars.next() {
                        cur.push(next);
                    }
                }
                c if c.is_whitespace() => {
                    if !cur.is_empty() {
                        words.push(std::mem::take(&mut cur));
                    }
                }
                _ => cur.push(ch),
            }
        }
    }

    if !cur.is_empty() {
        words.push(cur);
    }
    words
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn safe_command_matcher_allows_read_only_pipes_and_rejects_mutations() {
        assert!(matches_safe_commands("ls -la | grep Cargo | head -n 5"));
        assert!(matches_safe_commands("git status"));
        assert!(matches_safe_commands("git diff --stat"));
        assert!(matches_safe_commands("aplan -d 'Read code' -i 'Edit file'"));
        assert!(matches_safe_commands("aplan clear"));
        assert!(matches_safe_commands(
            "aplan <<'EOF'\n- [x] Inspect auth\n- [~] Fix refresh $(safe literal)\n- [ ] Verify\nEOF"
        ));
        assert!(matches_safe_commands(
            "aplan <<EOF\n- [x] Inspect auth\n- [ ] Verify\nEOF"
        ));
        assert!(!matches_safe_commands(
            "aplan <<EOF\n- [x] $(rm -rf /)\nEOF"
        ));
        assert!(!matches_safe_commands(
            "aplan <<'EOF'\n- [x] ok\nEOF\nrm -rf /tmp/x"
        ));
        assert!(!matches_safe_commands("aplan <<'EOF'; rm -rf /tmp/x\nEOF"));
        assert!(!matches_safe_commands("rm -rf /tmp/x"));
        assert!(!matches_safe_commands("ls > out.txt"));
        assert!(!matches_safe_commands("echo $(whoami)"));
        assert!(!matches_safe_commands("ls && rm foo"));
    }

    #[test]
    fn policy_auto_decisions_match_ask_auto_plan() {
        let mut always = HashSet::new();
        always.insert("cargo".to_owned());

        assert!(matches!(
            try_auto_decide(ApprovalPolicy::Auto, &always, "rm -rf x"),
            Some(ApprovalResponseWire::Allow { .. })
        ));
        assert!(matches!(
            try_auto_decide(ApprovalPolicy::Plan, &always, "rm -rf x"),
            Some(ApprovalResponseWire::Deny { .. })
        ));
        assert!(matches!(
            try_auto_decide(ApprovalPolicy::Plan, &always, "git status"),
            Some(ApprovalResponseWire::Allow { .. })
        ));
        assert!(matches!(
            try_auto_decide(ApprovalPolicy::Ask, &always, "cargo test"),
            Some(ApprovalResponseWire::Allow { .. })
        ));
        assert!(try_auto_decide(ApprovalPolicy::Ask, &always, "rm -rf x").is_none());
    }

    #[test]
    fn bracketed_tags_env_prefixes_and_mutating_flags_never_bypass_approvals() {
        let mut always = HashSet::new();
        always.insert("cargo".to_owned());
        // Even if an old config.json had poisoned bracketed tags, they must never auto-approve.
        always.insert("[unsandboxed]".to_owned());
        always.insert("[acp:edit]".to_owned());

        // Bracketed risk/tool tags are never eligible for always-allow extraction or matching.
        assert_eq!(eligible_always_allow_bin("[unsandboxed] cargo test"), None);
        assert_eq!(eligible_always_allow_bin("[acp:edit] write_file"), None);
        assert_eq!(
            eligible_always_allow_bin("docker build . && docker push foo"),
            None
        );
        assert_eq!(
            eligible_always_allow_bin("LD_PRELOAD=/tmp/evil.so cargo test"),
            None
        );
        assert_eq!(
            eligible_always_allow_bin("cargo test").as_deref(),
            Some("cargo")
        );

        assert!(try_auto_decide(ApprovalPolicy::Ask, &always, "[unsandboxed] rm -rf /").is_none());
        assert!(try_auto_decide(ApprovalPolicy::Ask, &always, "[acp:edit] foo.rs").is_none());
        assert!(
            try_auto_decide(
                ApprovalPolicy::Ask,
                &always,
                "LD_PRELOAD=/tmp/evil.so cargo test"
            )
            .is_none()
        );

        // Read-only ACP permissions are allowed in both Plan and Ask.
        assert!(matches!(
            try_auto_decide(ApprovalPolicy::Plan, &always, "[acp:read] src/lib.rs"),
            Some(ApprovalResponseWire::Allow { .. })
        ));
        assert!(matches!(
            try_auto_decide(ApprovalPolicy::Ask, &always, "[acp:search] grep foo"),
            Some(ApprovalResponseWire::Allow { .. })
        ));

        // Mutating flags on `find`, `git branch`, and `asub` are rejected in Plan and Ask.
        assert!(!matches_safe_commands("find . -delete"));
        assert!(!matches_safe_commands("find . -exec rm -rf {} +"));
        assert!(!matches_safe_commands("git branch -D main"));
        assert!(!matches_safe_commands("git branch new-feature"));
        assert!(!matches_safe_commands("asub \"do stuff\""));
        assert!(matches_safe_commands("find src -name '*.rs'"));
        assert!(matches_safe_commands("git branch --show-current"));
        assert!(matches_safe_commands("git branch -a -v"));
    }
}
