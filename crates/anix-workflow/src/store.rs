//! Private `0700`/`0600` workflow run directory, append-only `steps.jsonl` journal (`flock` + `fsync`),
//! `script.snapshot`, per-attempt `(key, per_key_ordinal)` allocation, drift truncation, and GC.

use std::collections::BTreeMap;
use std::fs;
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};

use base64::Engine as _;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::proc_tree::{
    FileLock, ensure_dir_0700, is_pid_alive, kill_pid_tree, open_append_0600,
};
use crate::spec::{OnInterruptPolicy, WorkflowMetadata, WorkflowScope};
use crate::{ENV_WF_HOME, JOURNAL_VERSION, MAX_INLINE_STDOUT_BYTES};

/// Lifecycle state of a workflow run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunStatus {
    Running,
    Waiting,
    DriftDetected,
    Interrupted,
    Completed,
    Failed,
    Cancelled,
}

impl RunStatus {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Waiting => "waiting",
            Self::DriftDetected => "drift_detected",
            Self::Interrupted => "interrupted",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
        }
    }

    pub const fn is_terminal(self) -> bool {
        matches!(self, Self::Completed | Self::Failed | Self::Cancelled)
    }
}

/// Kind of human-in-the-loop prompt paused on `wf ask`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum AskKind {
    Approve,
    Choices { choices: Vec<String> },
    Schema { schema: serde_json::Value },
}

/// Minimum verification tier required to resolve a paused `wf ask` gate.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AskAssurance {
    /// Only a P-256 signed Android HITL receipt may resolve this gate.
    Signed,
    /// Authenticated local WebUI/TUI/CLI human session (or HITL) may resolve this gate (default).
    #[default]
    Session,
    /// Any configured channel (WebUI/TUI/CLI/HITL/Feishu) may resolve this gate.
    Any,
}

impl AskAssurance {
    pub fn parse_str(raw: &str) -> Result<Self, String> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "signed" | "hitl" => Ok(Self::Signed),
            "session" | "ui" => Ok(Self::Session),
            "any" | "channel" => Ok(Self::Any),
            other => Err(format!(
                "invalid ask assurance `{other}` (expected `signed`, `session`, or `any`)"
            )),
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Signed => "signed",
            Self::Session => "session",
            Self::Any => "any",
        }
    }
}

fn default_ask_epoch() -> u64 {
    1
}

/// Persisted state for a paused `wf ask` waiting on human decision.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WaitingAskState {
    pub step_id: String,
    pub prompt: String,
    pub ask: AskKind,
    pub allow_agent: bool,
    pub created_at: String,
    #[serde(default)]
    pub ask_unavailable: bool,
    #[serde(default)]
    pub assurance: AskAssurance,
    #[serde(default = "default_ask_epoch")]
    pub epoch: u64,
}

/// Persisted state for a paused `wf wait --session <id>` waiting for an agent turn to settle.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WaitingSessionState {
    pub step_id: String,
    pub session_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub node: Option<String>,
    pub deadline_unix: i64,
    pub created_at: String,
}

/// Diagnostic details recorded when replay encounters a changed `argv_hash` or stdin hash.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DriftInfo {
    pub step_id: String,
    pub old_argv: Vec<String>,
    pub new_argv: Vec<String>,
    pub old_hash: String,
    pub new_hash: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hint: Option<String>,
}

/// Durable metadata persisted at `runs/<run_id>/meta.json`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunMeta {
    pub journal_version: u32,
    pub run_id: String,
    pub name: String,
    pub status: RunStatus,
    pub script_path: PathBuf,
    pub cwd: PathBuf,
    pub scope: WorkflowScope,
    #[serde(default)]
    pub trigger_kind: String,
    #[serde(default)]
    pub on_interrupt: OnInterruptPolicy,
    #[serde(default)]
    pub inputs: BTreeMap<String, String>,
    pub metadata: WorkflowMetadata,
    pub created_at: String,
    pub updated_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runner_pid: Option<u32>,
    #[serde(default)]
    pub attempt_seq: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub waiting_ask: Option<WaitingAskState>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub drift: Option<DriftInfo>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stop_reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_policy: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub caller_node: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub waiting_until_unix: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub waiting_wait_step_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub waiting_session: Option<WaitingSessionState>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub linked_sessions: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_notified_status: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dedup_key: Option<String>,
    #[serde(default)]
    pub queued: bool,
}

/// Optional extra parameters when creating a workflow run (parent session, policy cap,
/// remote Hive caller, raw webhook/Hive/store JSON payload, dedup key, or queued concurrency slot).
#[derive(Debug, Clone, Default)]
pub struct CreateRunOptions {
    pub parent_session_id: Option<String>,
    pub max_policy: Option<String>,
    pub caller_node: Option<String>,
    pub raw_input_payload: Option<Vec<u8>>,
    pub dedup_key: Option<String>,
    pub queued: bool,
}

/// Single append-only record written to `steps.jsonl`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum JournalEntry {
    Header {
        v: u32,
        run_id: String,
        created_at: String,
    },
    StepStarted {
        step_id: String,
        step_key: String,
        ordinal: u64,
        argv: Vec<String>,
        argv_hash: String,
        keep_exit: bool,
        ts: String,
    },
    StepFinished {
        step_id: String,
        step_key: String,
        ordinal: u64,
        argv: Vec<String>,
        argv_hash: String,
        keep_exit: bool,
        exit_code: i32,
        duration_ms: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        stdout_b64: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        stdout_artifact: Option<String>,
        #[serde(default)]
        output_omitted: bool,
        ts: String,
    },
    StepFailed {
        step_id: String,
        step_key: String,
        ordinal: u64,
        argv: Vec<String>,
        argv_hash: String,
        exit_code: i32,
        duration_ms: u64,
        ts: String,
    },
    AskResolved {
        step_id: String,
        step_key: String,
        ordinal: u64,
        prompt_hash: String,
        answer: String,
        ts: String,
    },
    WaitCompleted {
        step_id: String,
        step_key: String,
        ordinal: u64,
        wake_at_unix: i64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        session_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        session_status: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        exit_code: Option<i32>,
        ts: String,
    },
}

impl JournalEntry {
    pub fn step_id(&self) -> Option<&str> {
        match self {
            Self::Header { .. } => None,
            Self::StepStarted { step_id, .. }
            | Self::StepFinished { step_id, .. }
            | Self::StepFailed { step_id, .. }
            | Self::AskResolved { step_id, .. }
            | Self::WaitCompleted { step_id, .. } => Some(step_id.as_str()),
        }
    }
}

/// Materialized view of `steps.jsonl` for replay and status display.
#[derive(Debug, Clone, Default)]
pub struct ReplayIndex {
    pub finished_steps: BTreeMap<String, CommittedStep>,
    pub resolved_asks: BTreeMap<String, CommittedAsk>,
    pub completed_waits: BTreeMap<String, CommittedWait>,
    /// Steps that recorded `StepStarted` without a subsequent `StepFinished` or `StepFailed`.
    pub incomplete_steps: BTreeMap<String, Vec<String>>,
    /// Ordered list of committed step IDs for drift truncation & status display.
    pub step_order: Vec<String>,
    /// Raw lines parsed from `steps.jsonl` (used for surgical drift truncation).
    pub entries: Vec<JournalEntry>,
}

#[derive(Debug, Clone)]
pub struct CommittedStep {
    pub step_id: String,
    pub argv: Vec<String>,
    pub argv_hash: String,
    pub keep_exit: bool,
    pub exit_code: i32,
    pub duration_ms: u64,
    pub stdout_b64: Option<String>,
    pub stdout_artifact: Option<String>,
    pub output_omitted: bool,
}

#[derive(Debug, Clone)]
pub struct CommittedAsk {
    pub step_id: String,
    pub prompt_hash: String,
    pub answer: String,
}

#[derive(Debug, Clone)]
pub struct CommittedWait {
    pub step_id: String,
    pub wake_at_unix: i64,
    pub session_id: Option<String>,
    pub session_status: Option<String>,
    pub exit_code: i32,
}

/// Control signal written by `wf ask` / `wf step` / `wf stop` so the runner cleanly terminates
/// the script process tree without relying on shell exit codes.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ControlSignal {
    /// `"suspend_ask"` | `"ask_unavailable"` | `"drift_detected"` | `"stop_ok"` | `"stop_fail"` | `"stop_discard"`
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub step_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// Per-attempt ordinal counter & consumed-step tracker stored under `attempts/<attempt_id>.json`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AttemptState {
    pub counts: BTreeMap<String, u64>,
    pub consumed: Vec<String>,
    #[serde(default)]
    pub drift_truncated: bool,
}

/// Directory-backed workflow run store (`0700`/`0600`, `flock` + `fsync`).
#[derive(Debug, Clone)]
pub struct RunStore {
    root: PathBuf,
}

impl RunStore {
    /// Open the default store (`$ANIX_WF_HOME/runs` or `${XDG_DATA_HOME:-~/.local/share}/anix/workflows/runs`).
    pub fn open_default() -> Self {
        let root = std::env::var(ENV_WF_HOME)
            .ok()
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
            .map(|p| PathBuf::from(p).join("runs"))
            .unwrap_or_else(|| {
                workbench_proto::xdg_data_root()
                    .unwrap_or_else(std::env::temp_dir)
                    .join("anix")
                    .join("workflows")
                    .join("runs")
            });
        Self { root }
    }

    pub fn from_root(root: PathBuf) -> Self {
        Self { root }
    }

    pub fn runs_root(&self) -> &Path {
        &self.root
    }

    pub fn run_dir(&self, run_id: &str) -> PathBuf {
        self.root.join(run_id)
    }

    pub fn meta_path(&self, run_id: &str) -> PathBuf {
        self.run_dir(run_id).join("meta.json")
    }

    pub fn snapshot_path(&self, run_id: &str) -> PathBuf {
        self.run_dir(run_id).join("script.snapshot")
    }

    pub fn journal_path(&self, run_id: &str) -> PathBuf {
        self.run_dir(run_id).join("steps.jsonl")
    }

    pub fn journal_lock_path(&self, run_id: &str) -> PathBuf {
        self.run_dir(run_id).join("steps.lock")
    }

    pub fn locks_dir(&self, run_id: &str) -> PathBuf {
        self.run_dir(run_id).join("locks")
    }

    pub fn artifacts_dir(&self, run_id: &str) -> PathBuf {
        self.run_dir(run_id).join("artifacts")
    }

    pub fn attempts_dir(&self, run_id: &str) -> PathBuf {
        self.run_dir(run_id).join("attempts")
    }

    pub fn control_signal_path(&self, run_id: &str) -> PathBuf {
        self.run_dir(run_id).join("control").join("signal.json")
    }

    pub fn inputs_file_path(&self, run_id: &str) -> PathBuf {
        self.artifacts_dir(run_id).join("inputs.json")
    }

    pub fn stderr_log_path(&self, run_id: &str) -> PathBuf {
        self.artifacts_dir(run_id).join("stderr.log")
    }

    pub fn by_key_dir(&self) -> PathBuf {
        self.root.join("by-key")
    }

    /// Look up a previously created run ID bound to a persistent dedup scope key
    /// (`runs/by-key/<sha256>.json`). Returns `None` if no binding exists or the run was GC'd.
    ///
    /// Discarded runs (`wf stop --discard`) leave a lightweight 24h tombstone in `by-key/` so
    /// the exact same cron minute or PeerStore record version never re-fires redundantly.
    pub fn lookup_run_by_key(&self, dedup_scope_key: &str) -> Option<String> {
        const DISCARD_TOMBSTONE_TTL_SECS: i64 = 86_400;
        let digest = crate::sha256_hex(dedup_scope_key.as_bytes());
        let path = self.by_key_dir().join(format!("{digest}.json"));
        let raw = fs::read_to_string(&path).ok()?;
        let val: serde_json::Value = serde_json::from_str(&raw).ok()?;
        let run_id = val.get("run_id")?.as_str()?.to_owned();
        if self.meta_path(&run_id).is_file() {
            return Some(run_id);
        }
        if val.get("discarded").and_then(|v| v.as_bool()) == Some(true) {
            let discarded_at = val
                .get("discarded_at_unix")
                .and_then(|v| v.as_i64())
                .unwrap_or(0);
            if workbench_proto::now_unix_secs().saturating_sub(discarded_at)
                < DISCARD_TOMBSTONE_TTL_SECS
            {
                return Some(run_id);
            }
        }
        let _ = fs::remove_file(&path);
        None
    }

    /// Persist a durable deduplication mapping from `dedup_scope_key` to `run_id`.
    pub fn bind_run_by_key(&self, dedup_scope_key: &str, run_id: &str) -> Result<(), String> {
        let dir = self.by_key_dir();
        ensure_dir_0700(&dir)
            .map_err(|e| format!("failed creating by-key dir `{}`: {e}", dir.display()))?;
        let digest = crate::sha256_hex(dedup_scope_key.as_bytes());
        let path = dir.join(format!("{digest}.json"));
        let payload = serde_json::json!({
            "run_id": run_id,
            "created_at": workbench_proto::now_rfc3339(),
            "discarded": false,
        });
        let bytes = serde_json::to_vec(&payload)
            .map_err(|e| format!("failed encoding by-key mapping: {e}"))?;
        workbench_proto::write_file_atomic_0600(&path, &bytes)
            .map_err(|e| format!("failed writing by-key mapping: {e}"))
    }

    /// Cancel a workflow run (resolving prefix/exact ID), terminate its live runner process tree
    /// if any, clear all active wait/queue states (`waiting_ask`, `waiting_until_unix`,
    /// `waiting_wait_step_id`, `waiting_session`, `queued`), mark it `Cancelled` with exit code
    /// `130`, and persist `meta.json`.
    pub fn cancel_run(&self, raw_run_id: &str, stop_reason: Option<&str>) -> Result<RunMeta, String> {
        let run_id = self.resolve_run_id(raw_run_id)?;
        let mut meta = self.load_meta(&run_id)?;
        if let Some(pid) = meta.runner_pid.take()
            && is_pid_alive(pid)
        {
            kill_pid_tree(pid);
        }
        meta.status = RunStatus::Cancelled;
        meta.waiting_ask = None;
        meta.waiting_until_unix = None;
        meta.waiting_wait_step_id = None;
        meta.waiting_session = None;
        meta.queued = false;
        if let Some(reason) = stop_reason {
            meta.stop_reason = Some(reason.to_owned());
        }
        meta.exit_code = Some(130);
        meta.updated_at = workbench_proto::now_rfc3339();
        self.save_meta(&meta)?;
        Ok(meta)
    }

    /// Permanently discard an ephemeral no-op run (`wf stop --discard`), removing its run
    /// directory while preserving a 24h `by-key` dedup tombstone when `dedup_key` is set.
    pub fn discard_run(&self, run_id: &str, dedup_key: Option<&str>) -> Result<(), String> {
        if let Some(dk) = dedup_key
            && !dk.trim().is_empty()
        {
            let dir = self.by_key_dir();
            ensure_dir_0700(&dir)
                .map_err(|e| format!("failed creating by-key dir `{}`: {e}", dir.display()))?;
            let digest = crate::sha256_hex(dk.as_bytes());
            let path = dir.join(format!("{digest}.json"));
            let payload = serde_json::json!({
                "run_id": run_id,
                "discarded": true,
                "discarded_at_unix": workbench_proto::now_unix_secs(),
            });
            if let Ok(bytes) = serde_json::to_vec(&payload) {
                let _ = workbench_proto::write_file_atomic_0600(&path, &bytes);
            }
        }
        let rdir = self.run_dir(run_id);
        match fs::remove_dir_all(&rdir) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(format!(
                "failed removing discarded run dir `{}`: {e}",
                rdir.display()
            )),
        }
    }

    /// Create a fresh run directory, snapshot the workflow script, persist `inputs.json`,
    /// initialize `steps.jsonl` with a versioned header, and save `meta.json`.
    #[allow(clippy::too_many_arguments)]
    pub fn create_run(
        &self,
        name: &str,
        script_path: &Path,
        cwd: &Path,
        scope: WorkflowScope,
        trigger_kind: &str,
        inputs: BTreeMap<String, String>,
        metadata: WorkflowMetadata,
    ) -> Result<RunMeta, String> {
        self.create_run_with_options(
            name,
            script_path,
            cwd,
            scope,
            trigger_kind,
            inputs,
            metadata,
            CreateRunOptions::default(),
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn create_run_with_options(
        &self,
        name: &str,
        script_path: &Path,
        cwd: &Path,
        scope: WorkflowScope,
        trigger_kind: &str,
        inputs: BTreeMap<String, String>,
        metadata: WorkflowMetadata,
        opts: CreateRunOptions,
    ) -> Result<RunMeta, String> {
        let short = &Uuid::new_v4().simple().to_string()[..10];
        let run_id = format!("wfr-{short}");
        let rdir = self.run_dir(&run_id);
        for sub in [
            rdir.clone(),
            self.locks_dir(&run_id),
            self.artifacts_dir(&run_id),
            self.attempts_dir(&run_id),
            rdir.join("control"),
        ] {
            ensure_dir_0700(&sub)
                .map_err(|e| format!("failed creating run dir `{}`: {e}", sub.display()))?;
        }

        // Snapshot entry script with private mode (preserving +x on Unix if set).
        let raw_script = fs::read(script_path)
            .map_err(|e| format!("failed reading workflow `{}`: {e}", script_path.display()))?;
        let snap_path = self.snapshot_path(&run_id);
        workbench_proto::write_file_atomic_0600(&snap_path, &raw_script)
            .map_err(|e| format!("failed writing script.snapshot: {e}"))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            if let Ok(md) = fs::metadata(script_path)
                && md.permissions().mode() & 0o111 != 0
            {
                let _ = fs::set_permissions(&snap_path, fs::Permissions::from_mode(0o700));
            }
        }

        // Persist inputs as JSON file (`$ANIX_WF_INPUT_FILE`).
        let input_bytes = if let Some(raw) = opts.raw_input_payload {
            raw
        } else {
            serde_json::to_vec_pretty(&inputs)
                .map_err(|e| format!("failed encoding inputs: {e}"))?
        };
        workbench_proto::write_file_atomic_0600(&self.inputs_file_path(&run_id), &input_bytes)
            .map_err(|e| format!("failed writing inputs.json: {e}"))?;

        let now = workbench_proto::now_rfc3339();
        let header = JournalEntry::Header {
            v: JOURNAL_VERSION,
            run_id: run_id.clone(),
            created_at: now.clone(),
        };
        self.append_journal_locked(&run_id, &header)?;

        let status = if opts.queued {
            RunStatus::Waiting
        } else {
            RunStatus::Running
        };
        let meta = RunMeta {
            journal_version: JOURNAL_VERSION,
            run_id: run_id.clone(),
            name: name.to_owned(),
            status,
            script_path: script_path.to_path_buf(),
            cwd: cwd.to_path_buf(),
            scope,
            trigger_kind: trigger_kind.to_owned(),
            on_interrupt: metadata.on_interrupt,
            inputs,
            metadata,
            created_at: now.clone(),
            updated_at: now,
            runner_pid: None,
            attempt_seq: 0,
            waiting_ask: None,
            drift: None,
            stop_reason: None,
            exit_code: None,
            parent_session_id: opts.parent_session_id,
            max_policy: opts.max_policy,
            caller_node: opts.caller_node,
            waiting_until_unix: None,
            waiting_wait_step_id: None,
            waiting_session: None,
            linked_sessions: Vec::new(),
            parent_notified_status: None,
            dedup_key: opts.dedup_key,
            queued: opts.queued,
        };
        self.save_meta(&meta)?;
        Ok(meta)
    }

    /// Associate a Workbench session ID with a workflow run for WebUI deep-linking & approval bubble-up.
    pub fn link_session(&self, run_id: &str, session_id: &str) -> Result<(), String> {
        let sid = session_id.trim();
        if sid.is_empty() {
            return Ok(());
        }
        let _jlock = self.lock_journal(run_id)?;
        let mut meta = self.load_meta(run_id)?;
        if !meta.linked_sessions.iter().any(|s| s == sid) {
            meta.linked_sessions.push(sid.to_owned());
            meta.updated_at = workbench_proto::now_rfc3339();
            self.save_meta(&meta)?;
        }
        Ok(())
    }

    /// Increment the waiting ask epoch (used on daemon restart / HITL re-issue so stale receipts fail).
    pub fn bump_ask_epoch(&self, run_id: &str) -> Result<Option<WaitingAskState>, String> {
        let _jlock = self.lock_journal(run_id)?;
        let mut meta = self.load_meta(run_id)?;
        let Some(ref mut ask) = meta.waiting_ask else {
            return Ok(None);
        };
        ask.epoch = ask.epoch.saturating_add(1);
        let updated = ask.clone();
        meta.updated_at = workbench_proto::now_rfc3339();
        self.save_meta(&meta)?;
        Ok(Some(updated))
    }

    /// Record the last lifecycle marker delivered to `parent_session_id` to prevent duplicate wakeups.
    pub fn record_parent_notified(&self, run_id: &str, marker: &str) -> Result<(), String> {
        let _jlock = self.lock_journal(run_id)?;
        let mut meta = self.load_meta(run_id)?;
        meta.parent_notified_status = Some(marker.to_owned());
        self.save_meta(&meta)
    }

    /// Refresh `script.snapshot` from `meta.script_path` (explicit `wf resume --reload`).
    pub fn reload_snapshot(&self, meta: &RunMeta) -> Result<(), String> {
        let raw_script = fs::read(&meta.script_path)
            .map_err(|e| format!("failed reading `{}`: {e}", meta.script_path.display()))?;
        let snap_path = self.snapshot_path(&meta.run_id);
        workbench_proto::write_file_atomic_0600(&snap_path, &raw_script)
            .map_err(|e| format!("failed updating script.snapshot: {e}"))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            if let Ok(md) = fs::metadata(&meta.script_path)
                && md.permissions().mode() & 0o111 != 0
            {
                let _ = fs::set_permissions(&snap_path, fs::Permissions::from_mode(0o700));
            }
        }
        Ok(())
    }

    pub fn load_meta(&self, run_id: &str) -> Result<RunMeta, String> {
        let path = self.meta_path(run_id);
        let raw = fs::read_to_string(&path)
            .map_err(|e| format!("workflow run `{run_id}` not found: {e}"))?;
        let mut meta: RunMeta = serde_json::from_str(&raw)
            .map_err(|e| format!("corrupt meta.json for `{run_id}`: {e}"))?;
        if meta.journal_version > JOURNAL_VERSION {
            return Err(format!(
                "workflow run `{run_id}` uses unsupported journal_version={} (this binary supports <= {JOURNAL_VERSION})",
                meta.journal_version
            ));
        }
        if meta.status == RunStatus::Running
            && let Some(pid) = meta.runner_pid
            && !is_pid_alive(pid)
        {
            meta.status = RunStatus::Interrupted;
            meta.runner_pid = None;
            meta.updated_at = workbench_proto::now_rfc3339();
            let _ = self.save_meta(&meta);
        }
        Ok(meta)
    }

    pub fn save_meta(&self, meta: &RunMeta) -> Result<(), String> {
        let json = serde_json::to_string_pretty(meta)
            .map_err(|e| format!("failed serializing RunMeta: {e}"))?;
        workbench_proto::write_file_atomic_0600(&self.meta_path(&meta.run_id), json.as_bytes())
            .map_err(|e| format!("failed writing meta.json: {e}"))
    }

    /// Resolve a full run ID or unique prefix (e.g. `wfr-3a9b`).
    pub fn resolve_run_id(&self, needle: &str) -> Result<String, String> {
        let trimmed = needle.trim();
        if trimmed.is_empty() {
            return Err("run ID must not be empty".to_owned());
        }
        if self.meta_path(trimmed).is_file() {
            return Ok(trimmed.to_owned());
        }
        let mut matches = Vec::new();
        if let Ok(rd) = fs::read_dir(&self.root) {
            for entry in rd.flatten() {
                if let Some(name) = entry.file_name().to_str()
                    && name.starts_with(trimmed)
                    && entry.path().join("meta.json").is_file()
                {
                    matches.push(name.to_owned());
                }
            }
        }
        matches.sort();
        match matches.len() {
            1 => Ok(matches.remove(0)),
            0 => Err(format!("workflow run `{trimmed}` not found")),
            _ => Err(format!(
                "ambiguous run prefix `{trimmed}` matches: {}",
                matches.join(", ")
            )),
        }
    }

    /// List all stored runs ordered newest-first.
    pub fn list_runs(&self) -> Vec<RunMeta> {
        let mut runs = Vec::new();
        let Ok(rd) = fs::read_dir(&self.root) else {
            return runs;
        };
        for entry in rd.flatten() {
            if let Some(name) = entry.file_name().to_str()
                && let Ok(meta) = self.load_meta(name)
            {
                runs.push(meta);
            }
        }
        runs.sort_by(|a, b| b.updated_at.cmp(&a.updated_at));
        runs
    }

    pub fn lock_journal(&self, run_id: &str) -> Result<FileLock, String> {
        FileLock::lock_exclusive(&self.journal_lock_path(run_id))
            .map_err(|e| format!("failed locking workflow journal for `{run_id}`: {e}"))
    }

    /// Read and materialize `steps.jsonl` (fail-closed on unknown `journal_version`).
    pub fn read_journal(&self, run_id: &str) -> Result<ReplayIndex, String> {
        let path = self.journal_path(run_id);
        let raw = match fs::read_to_string(&path) {
            Ok(s) => s,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(ReplayIndex::default()),
            Err(err) => return Err(format!("failed reading steps.jsonl: {err}")),
        };
        let mut idx = ReplayIndex::default();
        for (lineno, line) in raw.lines().enumerate() {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let entry: JournalEntry = serde_json::from_str(trimmed).map_err(|e| {
                format!(
                    "corrupt steps.jsonl line {} in run `{run_id}`: {e}",
                    lineno + 1
                )
            })?;
            match &entry {
                JournalEntry::Header { v, .. } => {
                    if *v > JOURNAL_VERSION {
                        return Err(format!(
                            "steps.jsonl uses unsupported journal version {v} (supported <= {JOURNAL_VERSION})"
                        ));
                    }
                }
                JournalEntry::StepStarted { step_id, argv, .. } => {
                    idx.incomplete_steps.insert(step_id.clone(), argv.clone());
                }
                JournalEntry::StepFinished {
                    step_id,
                    argv,
                    argv_hash,
                    keep_exit,
                    exit_code,
                    duration_ms,
                    stdout_b64,
                    stdout_artifact,
                    output_omitted,
                    ..
                } => {
                    idx.incomplete_steps.remove(step_id);
                    if !idx.finished_steps.contains_key(step_id) {
                        idx.step_order.push(step_id.clone());
                    }
                    idx.finished_steps.insert(
                        step_id.clone(),
                        CommittedStep {
                            step_id: step_id.clone(),
                            argv: argv.clone(),
                            argv_hash: argv_hash.clone(),
                            keep_exit: *keep_exit,
                            exit_code: *exit_code,
                            duration_ms: *duration_ms,
                            stdout_b64: stdout_b64.clone(),
                            stdout_artifact: stdout_artifact.clone(),
                            output_omitted: *output_omitted,
                        },
                    );
                }
                JournalEntry::StepFailed { step_id, .. } => {
                    idx.incomplete_steps.remove(step_id);
                }
                JournalEntry::AskResolved {
                    step_id,
                    prompt_hash,
                    answer,
                    ..
                } => {
                    if !idx.resolved_asks.contains_key(step_id) {
                        idx.step_order.push(step_id.clone());
                    }
                    idx.resolved_asks.insert(
                        step_id.clone(),
                        CommittedAsk {
                            step_id: step_id.clone(),
                            prompt_hash: prompt_hash.clone(),
                            answer: answer.clone(),
                        },
                    );
                }
                JournalEntry::WaitCompleted {
                    step_id,
                    wake_at_unix,
                    session_id,
                    session_status,
                    exit_code,
                    ..
                } => {
                    if !idx.completed_waits.contains_key(step_id) {
                        idx.step_order.push(step_id.clone());
                    }
                    idx.completed_waits.insert(
                        step_id.clone(),
                        CommittedWait {
                            step_id: step_id.clone(),
                            wake_at_unix: *wake_at_unix,
                            session_id: session_id.clone(),
                            session_status: session_status.clone(),
                            exit_code: exit_code.unwrap_or(0),
                        },
                    );
                }
            }
            idx.entries.push(entry);
        }
        Ok(idx)
    }

    /// Append a single JSONL line to `steps.jsonl` and `fsync` (caller MUST hold `lock_journal`).
    pub fn append_journal_locked(&self, run_id: &str, entry: &JournalEntry) -> Result<(), String> {
        let mut line =
            serde_json::to_string(entry).map_err(|e| format!("failed encoding journal: {e}"))?;
        line.push('\n');
        let mut file = open_append_0600(&self.journal_path(run_id))
            .map_err(|e| format!("failed opening steps.jsonl: {e}"))?;
        file.write_all(line.as_bytes())
            .and_then(|()| file.sync_all())
            .map_err(|e| format!("failed writing/syncing steps.jsonl: {e}"))
    }

    /// Truncate `steps.jsonl` starting at the first entry belonging to `target_step_id`,
    /// preserving the header and every earlier step (used ONLY on explicit `--from-drift`).
    pub fn truncate_journal_from_step_locked(
        &self,
        run_id: &str,
        target_step_id: &str,
    ) -> Result<Vec<String>, String> {
        let idx = self.read_journal(run_id)?;
        let mut kept = Vec::new();
        let mut invalidated = Vec::new();
        let mut cutting = false;
        for entry in idx.entries {
            if !cutting && entry.step_id() == Some(target_step_id) {
                cutting = true;
            }
            if cutting {
                if let Some(sid) = entry.step_id()
                    && !invalidated.iter().any(|s| s == sid)
                {
                    invalidated.push(sid.to_owned());
                }
            } else {
                kept.push(entry);
            }
        }
        let mut buf = String::new();
        for entry in &kept {
            let line = serde_json::to_string(entry)
                .map_err(|e| format!("failed encoding journal: {e}"))?;
            buf.push_str(&line);
            buf.push('\n');
        }
        workbench_proto::write_file_atomic_0600(&self.journal_path(run_id), buf.as_bytes())
            .map_err(|e| format!("failed rewriting truncated steps.jsonl: {e}"))?;
        Ok(invalidated)
    }

    /// Allocate the next `(step_key, per_key_ordinal)` for `attempt_id` under journal lock,
    /// failing fast if another live process currently holds ANY `locks/<step_key>#*.lock`.
    pub fn allocate_step_ordinal_locked(
        &self,
        run_id: &str,
        attempt_id: &str,
        step_key: &str,
    ) -> Result<(u64, String, AttemptState), String> {
        let locks_dir = self.locks_dir(run_id);
        let prefix = format!("{step_key}#");
        if let Ok(rd) = fs::read_dir(&locks_dir) {
            for entry in rd.flatten() {
                let p = entry.path();
                if let Some(name) = p.file_name().and_then(|s| s.to_str())
                    && name.starts_with(&prefix)
                    && name.ends_with(".lock")
                    && FileLock::is_locked_by_other(&p)
                {
                    return Err(format!(
                        "concurrent duplicate step key `{step_key}` detected (another `{name}` is currently running); use distinct step keys for parallel `& wait` branches"
                    ));
                }
            }
        }
        let mut state = self.load_attempt_state(run_id, attempt_id);
        let next = state
            .counts
            .entry(step_key.to_owned())
            .and_modify(|c| *c = c.saturating_add(1))
            .or_insert(1);
        let ordinal = *next;
        let step_id = format!("{step_key}#{ordinal}");
        self.save_attempt_state(run_id, attempt_id, &state)?;
        Ok((ordinal, step_id, state))
    }

    pub fn load_attempt_state(&self, run_id: &str, attempt_id: &str) -> AttemptState {
        let path = self.attempts_dir(run_id).join(format!("{attempt_id}.json"));
        fs::read_to_string(&path)
            .ok()
            .and_then(|raw| serde_json::from_str(&raw).ok())
            .unwrap_or_default()
    }

    pub fn save_attempt_state(
        &self,
        run_id: &str,
        attempt_id: &str,
        state: &AttemptState,
    ) -> Result<(), String> {
        let path = self.attempts_dir(run_id).join(format!("{attempt_id}.json"));
        let json = serde_json::to_string_pretty(state)
            .map_err(|e| format!("failed encoding attempt state: {e}"))?;
        workbench_proto::write_file_atomic_0600(&path, json.as_bytes())
            .map_err(|e| format!("failed saving attempt state: {e}"))
    }

    pub fn mark_step_consumed_locked(
        &self,
        run_id: &str,
        attempt_id: &str,
        step_id: &str,
    ) -> Result<(), String> {
        let mut state = self.load_attempt_state(run_id, attempt_id);
        if !state.consumed.iter().any(|s| s == step_id) {
            state.consumed.push(step_id.to_owned());
            self.save_attempt_state(run_id, attempt_id, &state)?;
        }
        Ok(())
    }

    pub fn try_acquire_step_lock(&self, run_id: &str, step_id: &str) -> Result<FileLock, String> {
        let lock_path = self.locks_dir(run_id).join(format!("{step_id}.lock"));
        match FileLock::try_lock_exclusive(&lock_path) {
            Ok(Some(guard)) => Ok(guard),
            Ok(None) => Err(format!(
                "step `{step_id}` is already locked by another active process"
            )),
            Err(err) => Err(format!("failed acquiring step lock `{step_id}`: {err}")),
        }
    }

    /// Encode stdout bytes either inline (base64, <= 1 MiB) or spilled to `artifacts/<step_id>.out`.
    pub fn store_step_stdout(
        &self,
        run_id: &str,
        step_id: &str,
        bytes: &[u8],
        omit_output: bool,
    ) -> Result<(Option<String>, Option<String>), String> {
        if omit_output {
            return Ok((None, None));
        }
        if bytes.len() <= MAX_INLINE_STDOUT_BYTES {
            let b64 = base64::engine::general_purpose::STANDARD.encode(bytes);
            Ok((Some(b64), None))
        } else {
            let safe_name = format!("{}.out", step_id.replace('#', "_"));
            let dest = self.artifacts_dir(run_id).join(&safe_name);
            workbench_proto::write_file_atomic_0600(&dest, bytes)
                .map_err(|e| format!("failed spilling step stdout artifact: {e}"))?;
            Ok((None, Some(safe_name)))
        }
    }

    /// Read cached stdout bytes for a committed step (inline base64 or spilled artifact file).
    pub fn load_step_stdout(&self, run_id: &str, step: &CommittedStep) -> Result<Vec<u8>, String> {
        if step.output_omitted {
            return Ok(Vec::new());
        }
        if let Some(ref b64) = step.stdout_b64 {
            return base64::engine::general_purpose::STANDARD
                .decode(b64)
                .map_err(|e| format!("corrupt cached stdout for `{}`: {e}", step.step_id));
        }
        if let Some(ref art) = step.stdout_artifact {
            let path = self.artifacts_dir(run_id).join(art);
            return fs::read(&path)
                .map_err(|e| format!("missing stdout artifact `{}`: {e}", path.display()));
        }
        Ok(Vec::new())
    }

    pub fn write_control_signal(&self, run_id: &str, sig: &ControlSignal) -> Result<(), String> {
        let json = serde_json::to_string_pretty(sig)
            .map_err(|e| format!("failed encoding control signal: {e}"))?;
        workbench_proto::write_file_atomic_0600(&self.control_signal_path(run_id), json.as_bytes())
            .map_err(|e| format!("failed writing control signal: {e}"))
    }

    pub fn read_control_signal(&self, run_id: &str) -> Option<ControlSignal> {
        let raw = fs::read_to_string(self.control_signal_path(run_id)).ok()?;
        serde_json::from_str(&raw).ok()
    }

    pub fn clear_control_signal(&self, run_id: &str) {
        let _ = fs::remove_file(self.control_signal_path(run_id));
    }

    /// Prune old terminal workflow runs (`completed` / `failed` / `cancelled`).
    /// Never removes `running`, `waiting`, `interrupted`, or `drift_detected` runs.
    pub fn gc_runs(&self, keep_days: u64, keep_max: usize, dry_run: bool) -> Vec<String> {
        let now_secs = workbench_proto::now_unix_secs();
        let cutoff = now_secs.saturating_sub(keep_days.saturating_mul(86_400) as i64);
        let mut terminal: Vec<RunMeta> = self
            .list_runs()
            .into_iter()
            .filter(|m| m.status.is_terminal())
            .collect();
        // Already sorted newest-first by `updated_at`.
        let mut to_remove = Vec::new();
        for (idx, meta) in terminal.drain(..).enumerate() {
            let ts = workbench_proto::parse_rfc3339_unix(&meta.updated_at).unwrap_or(now_secs);
            if idx >= keep_max || ts < cutoff {
                to_remove.push(meta.run_id);
            }
        }
        if !dry_run {
            for id in &to_remove {
                let _ = fs::remove_dir_all(self.run_dir(id));
            }
            // Prune stale persistent dedup keys pointing to removed runs (preserving fresh 24h
            // discarded-run tombstones so cron/store triggers never replay immediately).
            if let Ok(rd) = fs::read_dir(self.by_key_dir()) {
                for entry in rd.flatten() {
                    let path = entry.path();
                    if let Ok(raw) = fs::read_to_string(&path)
                        && let Ok(val) = serde_json::from_str::<serde_json::Value>(&raw)
                        && let Some(rid) = val.get("run_id").and_then(|v| v.as_str())
                        && !self.meta_path(rid).is_file()
                    {
                        let keep_discard_tombstone = val.get("discarded").and_then(|v| v.as_bool())
                            == Some(true)
                            && now_secs.saturating_sub(
                                val.get("discarded_at_unix")
                                    .and_then(|v| v.as_i64())
                                    .unwrap_or(0),
                            ) < 86_400;
                        if !keep_discard_tombstone {
                            let _ = fs::remove_file(&path);
                        }
                    }
                }
            }
        }
        to_remove
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn journal_version_check_fails_closed_and_truncate_keeps_prefix() {
        let tmp = std::env::temp_dir().join(format!("anix-wf-store-{}", Uuid::new_v4().simple()));
        let store = RunStore::from_root(tmp.join("runs"));
        let script = tmp.join("demo.sh");
        ensure_dir_0700(&tmp).unwrap();
        fs::write(&script, "#!/bin/sh\necho ok\n").unwrap();

        let meta = store
            .create_run(
                "demo",
                &script,
                &tmp,
                WorkflowScope::Adhoc,
                "manual",
                BTreeMap::new(),
                WorkflowMetadata::default(),
            )
            .unwrap();

        {
            let _lk = store.lock_journal(&meta.run_id).unwrap();
            store
                .append_journal_locked(
                    &meta.run_id,
                    &JournalEntry::StepFinished {
                        step_id: "s1#1".into(),
                        step_key: "s1".into(),
                        ordinal: 1,
                        argv: vec!["echo".into(), "1".into()],
                        argv_hash: "h1".into(),
                        keep_exit: false,
                        exit_code: 0,
                        duration_ms: 5,
                        stdout_b64: Some("MQo=".into()),
                        stdout_artifact: None,
                        output_omitted: false,
                        ts: workbench_proto::now_rfc3339(),
                    },
                )
                .unwrap();
            store
                .append_journal_locked(
                    &meta.run_id,
                    &JournalEntry::StepFinished {
                        step_id: "s2#1".into(),
                        step_key: "s2".into(),
                        ordinal: 1,
                        argv: vec!["echo".into(), "2".into()],
                        argv_hash: "h2".into(),
                        keep_exit: false,
                        exit_code: 0,
                        duration_ms: 5,
                        stdout_b64: Some("Mgo=".into()),
                        stdout_artifact: None,
                        output_omitted: false,
                        ts: workbench_proto::now_rfc3339(),
                    },
                )
                .unwrap();

            let cut = store
                .truncate_journal_from_step_locked(&meta.run_id, "s2#1")
                .unwrap();
            assert_eq!(cut, vec!["s2#1".to_owned()]);
        }

        let idx = store.read_journal(&meta.run_id).unwrap();
        assert!(idx.finished_steps.contains_key("s1#1"));
        assert!(!idx.finished_steps.contains_key("s2#1"));

        // Inject unknown future journal version -> must fail-closed!
        fs::write(
            store.journal_path(&meta.run_id),
            r#"{"kind":"header","v":99,"run_id":"x","created_at":"2026-01-01T00:00:00Z"}"#,
        )
        .unwrap();
        assert!(store.read_journal(&meta.run_id).is_err());

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn discard_run_removes_dir_and_preserves_dedup_tombstone() {
        let tmp = std::env::temp_dir().join(format!("anix-wf-discard-{}", Uuid::new_v4().simple()));
        let script = tmp.join("poll.sh");
        fs::create_dir_all(&tmp).unwrap();
        fs::write(&script, "#!/bin/sh\necho poll\n").unwrap();

        let store = RunStore::from_root(tmp.join("runs"));
        let dk = "cron:board-poll:29999999";
        let meta = store
            .create_run_with_options(
                "board-poll",
                &script,
                &tmp,
                WorkflowScope::User,
                "cron",
                BTreeMap::new(),
                WorkflowMetadata::default(),
                CreateRunOptions {
                    dedup_key: Some(dk.to_owned()),
                    ..Default::default()
                },
            )
            .unwrap();
        store.bind_run_by_key(dk, &meta.run_id).unwrap();
        assert_eq!(store.list_runs().len(), 1);
        assert_eq!(
            store.lookup_run_by_key(dk).as_deref(),
            Some(meta.run_id.as_str())
        );

        store
            .discard_run(&meta.run_id, meta.dedup_key.as_deref())
            .unwrap();

        // Run directory is completely gone (zero noise in list_runs).
        assert!(!store.run_dir(&meta.run_id).exists());
        assert!(store.list_runs().is_empty());

        // Dedup tombstone still prevents re-firing for the same dedup key (and survives GC within 24h).
        assert_eq!(
            store.lookup_run_by_key(dk).as_deref(),
            Some(meta.run_id.as_str())
        );
        let _ = store.gc_runs(0, 0, false);
        assert_eq!(
            store.lookup_run_by_key(dk).as_deref(),
            Some(meta.run_id.as_str())
        );

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn cancel_run_clears_all_wait_and_queue_states() {
        let tmp = std::env::temp_dir().join(format!("anix-wf-cancel-{}", Uuid::new_v4().simple()));
        let script = tmp.join("wait.sh");
        ensure_dir_0700(&tmp).unwrap();
        fs::write(&script, "#!/bin/sh\necho wait\n").unwrap();

        let store = RunStore::from_root(tmp.join("runs"));
        let mut meta = store
            .create_run_with_options(
                "wait-job",
                &script,
                &tmp,
                WorkflowScope::User,
                "manual",
                BTreeMap::new(),
                WorkflowMetadata::default(),
                CreateRunOptions {
                    queued: true,
                    ..Default::default()
                },
            )
            .unwrap();
        meta.status = RunStatus::Waiting;
        meta.waiting_until_unix = Some(workbench_proto::now_unix_secs() + 600);
        meta.waiting_wait_step_id = Some("wait_s#1".into());
        meta.waiting_session = Some(WaitingSessionState {
            step_id: "wait_s#1".into(),
            session_id: "s-123456".into(),
            node: None,
            deadline_unix: workbench_proto::now_unix_secs() + 600,
            created_at: workbench_proto::now_rfc3339(),
        });
        store.save_meta(&meta).unwrap();

        let cancelled = store
            .cancel_run(&meta.run_id, Some("replaced by cron trigger"))
            .unwrap();
        assert_eq!(cancelled.status, RunStatus::Cancelled);
        assert!(cancelled.waiting_ask.is_none());
        assert!(cancelled.waiting_until_unix.is_none());
        assert!(cancelled.waiting_wait_step_id.is_none());
        assert!(cancelled.waiting_session.is_none());
        assert!(!cancelled.queued);
        assert_eq!(
            cancelled.stop_reason.as_deref(),
            Some("replaced by cron trigger")
        );
        assert_eq!(cancelled.exit_code, Some(130));

        let reloaded = store.load_meta(&meta.run_id).unwrap();
        assert_eq!(reloaded.status, RunStatus::Cancelled);
        assert!(reloaded.waiting_session.is_none());
        assert!(!reloaded.queued);

        let _ = fs::remove_dir_all(&tmp);
    }
}
