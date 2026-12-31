//! First-class Always-On `Bot` HTTP API, Cold-Wake Maildir Supervisor, Idle Worker Hibernation,
//! A2A `AgentCard` Export, Pluggable Filter Hook Slots, and Attention-Graded Outbox.

use std::io::Read as _;
use std::path::{Path as StdPath, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex as StdMutex, OnceLock};
use std::time::{Duration, Instant};

use anix_hive::notifications::{NotificationRecord, NotifyPayload, normalize_outbox_level};
use anix_workflow::config::{
    default_triggers_config_path, load_workflows_config, save_workflows_config,
};
use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use hive_auth::VerifiedCaller;
use serde::Deserialize;
use workbench_core::bots::{
    BotBindingSpec, BotEnvelope, BotEventKind, BotEventTrust, BotExportScope, BotGoal,
    BotGoalPatch, BotGoalStatus, BotMessage, BotMessageKind, BotRequest, BotRequestAction,
    BotRequestKind, BotRequestResolution, BotRequestStatus, BotSessionMode, BotSkillSpec, BotSpec,
    BotStore, BotTimerAction, DEFAULT_BOT_COALESCE_BATCH, GoalWakeContract, WatchCmdOutcome,
    format_bot_event_batch_prompt, normalize_principal_rules, validate_bot_id,
};
use workbench_host::engine::PromptSubmission;
use workbench_proto::{
    AgentMessageIntent, ApprovalPolicy, CreateSessionRequest, ParsedSendTarget, PromptDelivery,
    PromptOrigin, format_bot_send_id, now_rfc3339, now_unix_secs, parse_send_target,
};

fn current_unix_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

use super::authz::{
    authoritative_resolved_by, can_access_bot_session, can_approve_bot, can_view_bot,
    require_admin, resolve_principal, resolve_send_prompt_origin,
};
use super::session_stream::wait_for_tracked_turn_end;
use super::sessions::{
    MAX_CROSS_SESSION_HOPS, build_send_delivery_report, strip_stale_summary_if_not_fresh,
};
use super::triggers::format_unified_trigger_redacted;
use super::{AppState, PeerGuardOutcome, TokenQuery, check_auth, json_err};

/// Maximum file size (256 KiB) allowed for deterministic `SayFile` / `TriggerTarget::BotSay` reads.
pub(super) const MAX_SAY_FILE_BYTES: usize = 256 * 1024;
/// Upper bound on `run_bot_supervisor_loop` idle sleep when no imminent timer is pending.
pub(super) const SUPERVISOR_MAX_SLEEP_MS: u64 = 2_000;
/// Lower bound on positive supervisor sleep to avoid hot busy-spins.
pub(super) const SUPERVISOR_MIN_SLEEP_MS: u64 = 20;

/// Compute bounded precision sleep duration in milliseconds for `run_bot_supervisor_loop` so
/// scheduled timers fire within `<100ms` of `fire_at_unix` without polling overhead when idle.
pub(super) fn compute_supervisor_sleep_ms(
    now_ms: i64,
    earliest_fire_at_unix: Option<i64>,
) -> u64 {
    let Some(fire_at_secs) = earliest_fire_at_unix else {
        return SUPERVISOR_MAX_SLEEP_MS;
    };
    let fire_at_ms = fire_at_secs.saturating_mul(1_000);
    let delta_ms = fire_at_ms.saturating_sub(now_ms);
    if delta_ms <= 0 {
        return 0;
    }
    (delta_ms as u64).clamp(SUPERVISOR_MIN_SLEEP_MS, SUPERVISOR_MAX_SLEEP_MS)
}

/// Return true when `goal_id` is currently open (`active` | `waiting` | `blocked`) for `bot_id`.
pub(super) fn is_bot_goal_open(store: &BotStore, bot_id: &str, goal_id: &str) -> bool {
    let target = goal_id.trim();
    if target.is_empty() {
        return true;
    }
    store
        .list_goals(bot_id, true)
        .iter()
        .any(|g| g.id == target)
}

/// Read UTF-8 content for deterministic `SayFile` / `TriggerTarget::BotSay` delivery.
/// Relative paths resolve against `bot.binding.cwd` (defaulting to `.`); enforces a 256 KiB cap.
pub(super) fn resolve_deterministic_say_file(
    bot: &BotSpec,
    raw_path: &str,
) -> Result<String, String> {
    let trimmed = raw_path.trim();
    if trimmed.is_empty() {
        return Err("say file path must not be empty".to_owned());
    }
    let candidate = StdPath::new(trimmed);
    let full_path = if candidate.is_absolute() {
        candidate.to_path_buf()
    } else {
        bot.binding
            .cwd
            .clone()
            .unwrap_or_else(|| PathBuf::from("."))
            .join(candidate)
    };
    let meta = std::fs::metadata(&full_path)
        .map_err(|err| format!("failed reading `{}`: {err}", full_path.display()))?;
    if meta.len() > MAX_SAY_FILE_BYTES as u64 {
        return Err(format!(
            "file `{}` exceeds {MAX_SAY_FILE_BYTES} byte limit ({} bytes)",
            full_path.display(),
            meta.len()
        ));
    }
    let f = std::fs::File::open(&full_path)
        .map_err(|err| format!("failed opening `{}`: {err}", full_path.display()))?;
    let mut buf = Vec::new();
    f.take((MAX_SAY_FILE_BYTES as u64).saturating_add(1))
        .read_to_end(&mut buf)
        .map_err(|err| format!("failed reading `{}`: {err}", full_path.display()))?;
    if buf.len() > MAX_SAY_FILE_BYTES {
        return Err(format!(
            "file `{}` exceeds {MAX_SAY_FILE_BYTES} byte limit",
            full_path.display()
        ));
    }
    let raw = String::from_utf8(buf)
        .map_err(|_| format!("file `{}` is not valid UTF-8", full_path.display()))?;
    let cleaned = raw.trim_end_matches(['\r', '\n']);
    if cleaned.trim().is_empty() {
        return Err(format!("file `{}` is empty", full_path.display()));
    }
    Ok(cleaned.to_owned())
}

pub(super) struct BotSayDeliveryResult {
    pub message: BotMessage,
    pub notification: Option<NotificationRecord>,
}

/// Single-source-of-truth Bot-to-Human direct delivery pipeline shared by:
/// - `POST /api/bots/{id}/messages` (`anix-agent bot say`)
/// - Deterministic scheduled timers (`BotTimerAction::Say` / `SayFile`)
/// - Unified triggers (`TriggerTarget::BotSay`)
///
/// Atomically persists `messages.jsonl`, appends a `BotSay` item into `timeline.jsonl` (so pure
/// chat renders immediately in sync), broadcasts SSE, bumps activity/unread, and pushes Outbox
/// notifications unless `silent == true`. Zero LLM calls, never blocked by `busy`.
#[allow(clippy::too_many_arguments)]
pub(super) fn deliver_bot_say_internal(
    state: &AppState,
    store: &BotStore,
    bot: &BotSpec,
    text: &str,
    title: Option<&str>,
    level: Option<&str>,
    goal_id: Option<&str>,
    silent: bool,
) -> Result<BotSayDeliveryResult, String> {
    let cleaned = text.trim_end_matches(['\r', '\n']);
    if cleaned.trim().is_empty() {
        return Err("message text must not be empty".to_owned());
    }
    let norm_level = normalize_outbox_level(level.unwrap_or("ambient")).to_owned();
    let mut msg = BotMessage::new(bot.id.clone(), BotMessageKind::Proactive, cleaned);
    msg.title = title
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    msg.level = Some(norm_level.clone());
    msg.goal_id = goal_id
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    msg.session_id = bot.session_id.clone();

    let saved = store.append_message(&msg)?;

    // Refresh goal activity & reset exponential stale_checks whenever a Bot speaks on a goal.
    if let Some(ref gid) = saved.goal_id {
        let _ = store.touch_goal_progress(&bot.id, gid, now_unix_secs());
    }

    if let Some(sid) = bot
        .session_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let _ = state.engine.push_bot_say(sid, &saved);
    }

    broadcast_bot_sse(
        state,
        "bot_message",
        serde_json::json!({ "bot_id": bot.id, "message": saved }),
    );
    notify_bots_activity(state);

    let mut notification = None;
    if !silent {
        let notif_title = saved.title.clone().unwrap_or_else(|| {
            format!(
                "[{}] {}",
                bot.name,
                saved.text.lines().next().unwrap_or("Message")
            )
            .chars()
            .take(80)
            .collect()
        });
        let raw_payload = NotifyPayload {
            title: notif_title,
            body: saved.text.clone(),
            severity: if norm_level == "interrupt" {
                "warn".to_owned()
            } else {
                "info".to_owned()
            },
            level: norm_level,
            bot_id: Some(bot.id.clone()),
            request_id: None,
        };
        if let Ok(filtered) = apply_outbound_filters(bot, raw_payload) {
            notification = Some(push_bot_notification(state, filtered));
        }
    }

    Ok(BotSayDeliveryResult {
        message: saved,
        notification,
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum DeterministicTimerOutcome {
    Delivered {
        message_id: String,
        also_woke: bool,
    },
    SkippedGoalClosed {
        goal_id: String,
    },
    SkippedInvalidContent {
        reason: String,
    },
}

/// Execute a claimed deterministic `BotTimerAction::Say` / `SayFile` envelope immediately (0 LLM,
/// never blocked by Bot `busy`).
pub(super) fn execute_deterministic_bot_timer(
    state: &AppState,
    store: &BotStore,
    bot: &BotSpec,
    env: &BotEnvelope,
) -> Result<DeterministicTimerOutcome, String> {
    let (
        text_res,
        title,
        level,
        goal_id,
        silent,
        if_goal_open,
        also_wake_prompt,
    ) = match &env.action {
        BotTimerAction::Wake => {
            return Err("execute_deterministic_bot_timer called with Wake action".to_owned());
        }
        BotTimerAction::Say {
            text,
            title,
            level,
            goal_id,
            silent,
            if_goal_open,
            also_wake_prompt,
        } => {
            let cleaned = text.trim_end_matches(['\r', '\n']);
            let res = if cleaned.trim().is_empty() {
                Err("scheduled say text is empty".to_owned())
            } else {
                Ok(cleaned.to_owned())
            };
            (
                res,
                title.as_deref(),
                level.as_deref(),
                goal_id.as_deref(),
                *silent,
                if_goal_open.as_deref(),
                also_wake_prompt.as_deref(),
            )
        }
        BotTimerAction::SayFile {
            path,
            title,
            level,
            goal_id,
            silent,
            if_goal_open,
            also_wake_prompt,
        } => (
            resolve_deterministic_say_file(bot, path),
            title.as_deref(),
            level.as_deref(),
            goal_id.as_deref(),
            *silent,
            if_goal_open.as_deref(),
            also_wake_prompt.as_deref(),
        ),
    };

    if let Some(gid) = if_goal_open.map(str::trim).filter(|s| !s.is_empty())
        && !is_bot_goal_open(store, &bot.id, gid)
    {
        return Ok(DeterministicTimerOutcome::SkippedGoalClosed {
            goal_id: gid.to_owned(),
        });
    }

    let resolved_text = match text_res {
        Ok(t) => t,
        Err(reason) => {
            eprintln!(
                "warn: [bot:{}] deterministic timer `{}` skipped: {reason}",
                bot.id, env.id
            );
            return Ok(DeterministicTimerOutcome::SkippedInvalidContent { reason });
        }
    };

    let delivered = deliver_bot_say_internal(
        state,
        store,
        bot,
        &resolved_text,
        title,
        level,
        goal_id,
        silent,
    )?;

    let mut also_woke = false;
    if let Some(wake_prompt) = also_wake_prompt.map(str::trim).filter(|s| !s.is_empty()) {
        let mut follow = BotEnvelope::new(
            bot.id.clone(),
            BotEventKind::Timer,
            BotEventTrust::Owner,
            format!("timer:also_wake:{}", env.id),
            wake_prompt.to_owned(),
        );
        follow.dedup_key = Some(format!("also_wake:{}", env.id));
        if store.enqueue_event(&follow).unwrap_or(false) {
            also_woke = true;
            bot_supervisor_notify().notify_one();
        }
    }

    Ok(DeterministicTimerOutcome::Delivered {
        message_id: delivered.message.id,
        also_woke,
    })
}

/// Process-local wakeup bell so immediate `POST /api/bots/{id}/wake` or trigger enqueues wake
/// `run_bot_supervisor_loop` immediately without waiting for the 2-second poll interval.
pub(super) fn bot_supervisor_notify() -> &'static tokio::sync::Notify {
    static NOTIFY: OnceLock<tokio::sync::Notify> = OnceLock::new();
    NOTIFY.get_or_init(tokio::sync::Notify::new)
}

/// Process-local lock serializing CAS transitions on `BotRequest` files so concurrent clicks
/// can never execute a `Propose` action twice.
fn bot_request_cas_lock() -> &'static StdMutex<()> {
    static LOCK: OnceLock<StdMutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| StdMutex::new(()))
}

pub(super) fn push_bot_notification(state: &AppState, payload: NotifyPayload) -> NotificationRecord {
    let rec = NotificationRecord::from_caller(&VerifiedCaller::LocalAdmin, payload);
    if let Some(ref hs) = state.hive {
        let saved = hs.mesh_shared.notifications().push(rec);
        if let Ok(ev) = serde_json::to_string(&serde_json::json!({
            "event": "notification",
            "notification": saved,
        })) {
            hs.mesh_shared.broadcast_sse_json(ev);
        }
        saved
    } else {
        rec
    }
}

pub(super) fn broadcast_bot_sse(state: &AppState, event: &str, payload: serde_json::Value) {
    if let Some(ref hs) = state.hive
        && let Ok(ev) = serde_json::to_string(&serde_json::json!({
            "event": event,
            "data": payload,
        }))
    {
        hs.mesh_shared.broadcast_sse_json(ev);
    }
}

/// Bump `bots_gen` and broadcast `node_bots_changed` locally + across remote `ws?mode=events` peers.
pub(super) fn notify_bots_activity(state: &AppState) {
    let next_gen = state.engine.bump_bots_generation();
    state.cluster_events.notify_local_bots_changed(state, next_gen);
}

fn run_proposed_command_sync(cmd: &str, cwd: Option<&std::path::Path>) -> (i32, String) {
    use std::io::Read;
    use std::process::Stdio;
    use std::time::Instant;

    const MAX_CMD_TIMEOUT_SECS: u64 = 120;
    const MAX_OUT_BYTES: usize = 16 * 1024;

    #[cfg(unix)]
    let mut proc_cmd = {
        let mut c = Command::new("/bin/sh");
        c.arg("-c").arg(cmd);
        c
    };
    #[cfg(windows)]
    let mut proc_cmd = {
        let mut c = Command::new("cmd");
        c.arg("/C").arg(cmd);
        c
    };
    if let Some(dir) = cwd
        && dir.is_dir()
    {
        proc_cmd.current_dir(dir);
    }
    proc_cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = match proc_cmd.spawn() {
        Ok(c) => c,
        Err(err) => return (-1, format!("failed spawning command: {err}")),
    };

    let stdout_pipe = child.stdout.take();
    let stderr_pipe = child.stderr.take();
    let stdout_handle = std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(mut r) = stdout_pipe {
            let _ = r.by_ref().take((MAX_OUT_BYTES + 1024) as u64).read_to_end(&mut buf);
        }
        buf
    });
    let stderr_handle = std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(mut r) = stderr_pipe {
            let _ = r.by_ref().take((MAX_OUT_BYTES + 1024) as u64).read_to_end(&mut buf);
        }
        buf
    });

    let deadline = Instant::now() + Duration::from_secs(MAX_CMD_TIMEOUT_SECS);
    let mut timed_out = false;
    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break Some(st),
            Ok(None) => {
                if Instant::now() >= deadline {
                    timed_out = true;
                    let _ = child.kill();
                    let _ = child.wait();
                    break None;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(_) => break None,
        }
    };

    let out_bytes = stdout_handle.join().unwrap_or_default();
    let err_bytes = stderr_handle.join().unwrap_or_default();
    let mut combined = String::from_utf8_lossy(&out_bytes).into_owned();
    if !err_bytes.is_empty() {
        if !combined.is_empty() && !combined.ends_with('\n') {
            combined.push('\n');
        }
        combined.push_str(&String::from_utf8_lossy(&err_bytes));
    }
    if timed_out {
        if !combined.is_empty() && !combined.ends_with('\n') {
            combined.push('\n');
        }
        combined.push_str(&format!(
            "[command timed out after {MAX_CMD_TIMEOUT_SECS}s and was terminated]"
        ));
    }
    if combined.len() > MAX_OUT_BYTES {
        let mut end = MAX_OUT_BYTES;
        while end > 0 && !combined.is_char_boundary(end) {
            end -= 1;
        }
        combined.truncate(end);
        combined.push_str("\n...[output truncated]");
    }
    let code = if timed_out {
        124
    } else {
        status.and_then(|s| s.code()).unwrap_or(-1)
    };
    (code, combined)
}

/// Reserved pluggable inbound filter hook slot (MVP: pass-through when `inbound_filters` is empty;
/// future policy/taint/rate-limit plugins attach here without changing core Bot routing).
fn apply_inbound_filters(_bot: &BotSpec, env: BotEnvelope) -> Result<BotEnvelope, String> {
    Ok(env)
}

/// Reserved pluggable outbound filter hook slot (MVP: pass-through when `outbound_filters` is empty).
fn apply_outbound_filters(_bot: &BotSpec, payload: NotifyPayload) -> Result<NotifyPayload, String> {
    Ok(payload)
}

fn compute_bot_runtime_state(
    state: &AppState,
    bot: &BotSpec,
    bot_store: &BotStore,
    triggers_cfg: &anix_workflow::config::WorkflowsConfig,
    principal: &hive_auth::Principal,
) -> serde_json::Value {
    let (alive, busy) = bot
        .session_id
        .as_deref()
        .map(|sid| state.engine.session_live_state(sid))
        .unwrap_or((false, false));
    let runtime_state = if !bot.enabled {
        "disabled"
    } else if busy {
        "running"
    } else if alive {
        "awake"
    } else {
        "sleeping"
    };
    let pending_inbox = bot_store.pending_inbox_count(&bot.id);
    let pending_requests = bot_store.pending_request_count(&bot.id);
    let open_goals_count = bot_store.open_goal_count(&bot.id);
    let scheduled_timers = bot_store.list_timers(&bot.id).len();
    let trigger_count = triggers_cfg
        .workflows
        .values()
        .filter(|e| e.bot_id().is_some_and(|bid| bid == bot.id))
        .count();
    let memory_bytes = std::fs::metadata(bot_store.memory_path(&bot.id))
        .map(|m| m.len())
        .unwrap_or(0);
    let msg_summary = bot_store.message_summary(&bot.id);

    serde_json::json!({
        "bot": bot,
        "state": runtime_state,
        "worker_alive": alive,
        "busy": busy,
        "pending_inbox": pending_inbox,
        "pending_requests": pending_requests,
        "open_goals_count": open_goals_count,
        "scheduled_timers": scheduled_timers,
        "trigger_count": trigger_count,
        "memory_bytes": memory_bytes,
        "unread_count": msg_summary.unread_count,
        "last_message_id": msg_summary.last_message_id,
        "last_message_at": msg_summary.last_message_at,
        "last_message_preview": msg_summary.last_message_preview,
        "can_approve": can_approve_bot(principal, bot),
        "can_manage": principal.is_admin(),
    })
}

fn annotate_bot_request_json(req: &BotRequest, can_approve: bool) -> serde_json::Value {
    let mut val = serde_json::to_value(req).unwrap_or(serde_json::Value::Null);
    if let Some(obj) = val.as_object_mut() {
        obj.insert("can_approve".to_owned(), serde_json::json!(can_approve));
    }
    val
}

fn ensure_or_create_bot_session(
    state: &AppState,
    bot_store: &BotStore,
    bot: &mut BotSpec,
) -> Result<String, String> {
    let persistent = bot.binding.session_mode == BotSessionMode::Persistent;
    if persistent
        && let Some(ref existing_sid) = bot.session_id
        && !existing_sid.trim().is_empty()
        && state.engine.ensure_session_loaded(existing_sid).is_ok()
    {
        return Ok(existing_sid.clone());
    }

    let req = CreateSessionRequest {
        model: bot.binding.model.clone(),
        provider: bot.binding.provider.clone(),
        effort: bot.binding.effort.clone(),
        acp_profile: bot.binding.acp_profile.clone(),
        acp_resume_session: None,
        cwd: bot
            .binding
            .cwd
            .as_ref()
            .map(|p| p.display().to_string()),
        policy: Some(bot.binding.policy),
        acp_mode: bot.binding.acp_mode.clone(),
        title: Some(format!("[bot] {}", bot.name)),
        parent_session_id: None,
        parent_node: None,
        parent_bot_id: None,
        goal_id: None,
        delegated_by: None,
        workspace_mode: None,
        worktree_branch: None,
        worktree_repo_root: None,
        workflow_run_id: None,
        workflow_step_key: None,
        source: Some(format!("bot:{}", bot.id)),
        muted_in_sidebar: bot.binding.muted_in_sidebar,
        background: true,
    };
    let snap = state.engine.create_session(req)?;
    if persistent {
        bot.session_id = Some(snap.session_id.clone());
        let _ = bot_store.save(bot);
    }
    Ok(snap.session_id)
}

/// Daemon background supervisor for Always-On `Bot`s:
const WATCH_CMD_TIMEOUT_SECS: u64 = 10;
const WATCH_CMD_MAX_OUTPUT_BYTES: usize = 4096;

struct InFlightWatchGuard {
    set: Arc<StdMutex<std::collections::HashSet<(String, String)>>>,
    key: (String, String),
}

impl Drop for InFlightWatchGuard {
    fn drop(&mut self) {
        if let Ok(mut g) = self.set.lock() {
            g.remove(&self.key);
        }
    }
}

/// Execute a single zero-LLM `GoalWakeContract::WatchCmd` shell probe asynchronously with a strict
/// 10s wall-clock timeout and 4 KiB output cap, never blocking the supervisor loop.
pub(super) async fn execute_watch_cmd_probe(
    cmd_str: &str,
    cwd: Option<&str>,
) -> (Option<i32>, String, bool) {
    let cmd_owned = cmd_str.to_owned();
    let cwd_owned = cwd
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    tokio::task::spawn_blocking(move || {
        #[cfg(unix)]
        let mut cmd = {
            let mut c = Command::new("sh");
            c.args(["-lc", &cmd_owned]);
            c
        };
        #[cfg(windows)]
        let mut cmd = {
            let mut c = Command::new("cmd");
            c.args(["/C", &cmd_owned]);
            c
        };
        if let Some(ref dir) = cwd_owned {
            let p = StdPath::new(dir);
            if p.is_dir() {
                cmd.current_dir(p);
            }
        }
        cmd.stdin(std::process::Stdio::null());
        cmd.stdout(std::process::Stdio::piped());
        cmd.stderr(std::process::Stdio::piped());

        let mut child = match cmd.spawn() {
            Ok(c) => c,
            Err(err) => return (Some(-1), format!("watch_cmd spawn error: {err}"), false),
        };

        let read_bounded = |mut r: Box<dyn std::io::Read + Send>| -> Vec<u8> {
            let mut buf = Vec::new();
            let mut chunk = [0u8; 2048];
            let cap = WATCH_CMD_MAX_OUTPUT_BYTES * 2;
            while let Ok(n) = r.read(&mut chunk) {
                if n == 0 {
                    break;
                }
                buf.extend_from_slice(&chunk[..n]);
                if buf.len() > cap {
                    let drop_n = buf.len() - WATCH_CMD_MAX_OUTPUT_BYTES;
                    buf.drain(..drop_n);
                }
            }
            buf
        };

        let out_handle = child
            .stdout
            .take()
            .map(|s| std::thread::spawn(move || read_bounded(Box::new(s))));
        let err_handle = child
            .stderr
            .take()
            .map(|s| std::thread::spawn(move || read_bounded(Box::new(s))));

        let deadline = Instant::now() + Duration::from_secs(WATCH_CMD_TIMEOUT_SECS);
        let mut exit_code: Option<i32> = None;
        let mut timed_out = false;
        loop {
            match child.try_wait() {
                Ok(Some(status)) => {
                    exit_code = status.code();
                    break;
                }
                Ok(None) => {
                    if Instant::now() >= deadline {
                        timed_out = true;
                        let _ = child.kill();
                        let _ = child.wait();
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(50));
                }
                Err(_) => break,
            }
        }

        let out_bytes = out_handle
            .and_then(|h| h.join().ok())
            .unwrap_or_default();
        let err_bytes = err_handle
            .and_then(|h| h.join().ok())
            .unwrap_or_default();
        if timed_out {
            return (
                None,
                format!("watch_cmd probe timed out after {WATCH_CMD_TIMEOUT_SECS}s"),
                true,
            );
        }

        let mut combined = String::new();
        let stdout = String::from_utf8_lossy(&out_bytes);
        let stderr = String::from_utf8_lossy(&err_bytes);
        if !stdout.is_empty() {
            combined.push_str(&stdout);
        }
        if !stderr.is_empty() {
            if !combined.is_empty() && !combined.ends_with('\n') {
                combined.push('\n');
            }
            combined.push_str(&stderr);
        }
        let capped = if combined.len() > WATCH_CMD_MAX_OUTPUT_BYTES {
            let mut start = combined.len() - WATCH_CMD_MAX_OUTPUT_BYTES;
            while start < combined.len() && !combined.is_char_boundary(start) {
                start += 1;
            }
            combined[start..].to_owned()
        } else {
            combined
        };
        (exit_code, capped, false)
    })
    .await
    .unwrap_or_else(|e| (Some(-1), format!("watch_cmd join error: {e}"), false))
}

/// - Crash-recovers any `inbox/cur/` items back to `inbox/new/` on startup.
/// - Promotes due `inbox/scheduled/` self-timers to `inbox/new/`.
/// - Drives the Goal Control Engine v2 (`WatchCmd` 0-LLM shell polling, `NextCheckAt` exponential
///   backoff, and 48h headless auto-`Parked` cleanup).
/// - Cold-wakes dormant bots lazily on inbound events (reusing regular `Session` runtime).
/// - Hibernates idle bot workers once inactive `>= idle_sleep_secs` (0 processes when idle).
pub async fn run_bot_supervisor_loop(state: AppState, shutdown: Arc<AtomicBool>) {
    let in_flight_watches: Arc<StdMutex<std::collections::HashSet<(String, String)>>> =
        Arc::new(StdMutex::new(std::collections::HashSet::new()));
    let store = BotStore::open_default();
    let startup_now = now_unix_secs();
    for bot in store.list() {
        let _ = store.requeue_stale_cur(&bot.id);
        let recovered = {
            let _cas = bot_request_cas_lock().lock().ok();
            store.recover_stale_executing_requests(&bot.id, startup_now)
        };
        for req in recovered {
            let mut env = BotEnvelope::new(
                bot.id.clone(),
                BotEventKind::RequestReply,
                BotEventTrust::System,
                "system:crash_recovery",
                format!(
                    "Proposed action `{}` ({}) was interrupted by a daemon restart while executing. Verify actual state before retrying.",
                    req.id, req.title
                ),
            );
            env.in_reply_to = Some(req.id.clone());
            env.dedup_key = Some(format!("req-interrupted:{}", req.id));
            let _ = store.enqueue_event(&env);
        }
    }

    // Brief startup settle buffer before firing restart auto-resume wakes (guardrail #1),
    // aborting immediately if shutdown or drain is requested.
    let recovery_policy = state.engine.inflight_recovery_policy();
    if recovery_policy.startup_delay_secs > 0 {
        let deadline = tokio::time::Instant::now()
            + Duration::from_secs(recovery_policy.startup_delay_secs);
        while tokio::time::Instant::now() < deadline {
            if shutdown.load(Ordering::Acquire) || state.engine.is_draining() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    }
    if !shutdown.load(Ordering::Acquire) && !state.engine.is_draining() {
        let state_rec = state.clone();
        let store_rec = store.clone();
        let policy_rec = recovery_policy.clone();
        if let Ok(report) = tokio::task::spawn_blocking(move || {
            super::recovery::recover_inflight_turns_once(
                &state_rec,
                &store_rec,
                &policy_rec,
                now_unix_secs(),
            )
        })
        .await
            && report.total_actions() > 0
        {
            eprintln!(
                "◈ inflight restart recovery: bots={} sessions={} inbox_sessions={} already_delivered={} circuit_broken={} stale={} user_cancelled={} disabled={}",
                report.resumed_bots,
                report.resumed_sessions,
                report.resumed_inbox_sessions,
                report.skipped_already_delivered,
                report.circuit_broken,
                report.stale_expired,
                report.skipped_user_cancelled,
                report.skipped_disabled,
            );
            for err in &report.errors {
                eprintln!("  warn: inflight recovery error: {err}");
            }
        }
    }

    let notify = bot_supervisor_notify();
    let mut next_sleep_ms: u64 = 0;
    let mut last_dream_eval_unix: i64 = 0;
    while !shutdown.load(Ordering::Acquire) {
        if next_sleep_ms > 0 {
            tokio::select! {
                _ = tokio::time::sleep(Duration::from_millis(next_sleep_ms)) => {}
                _ = notify.notified() => {}
            }
        }
        if shutdown.load(Ordering::Acquire) {
            break;
        }

        let draining = state.engine.is_draining();
        let now = now_unix_secs();
        let run_dream_sweep = !draining
            && now.saturating_sub(last_dream_eval_unix)
                >= super::bot_dream_runner::DREAM_SUPERVISOR_SWEEP_INTERVAL_SECS;
        if run_dream_sweep {
            last_dream_eval_unix = now;
        }
        let bots = store.list();
        let mut earliest_fire_at: Option<i64> = None;

        for mut bot in bots {
            let (_, mut due_deterministic) = store.claim_due_scheduled_timers(&bot.id, now);
            let mut inbox_deterministic = store.claim_deterministic_inbox_events(&bot.id);
            due_deterministic.append(&mut inbox_deterministic);

            // Deterministic `Say` / `SayFile` deliveries fire immediately with 0 LLM calls and
            // are NEVER blocked by the Bot's ACP session being `busy`.
            if !due_deterministic.is_empty() {
                for (cur_path, det_env) in due_deterministic {
                    if !bot.enabled {
                        store.archive_event(&bot.id, &cur_path);
                        continue;
                    }
                    let st_c = state.clone();
                    let store_c = store.clone();
                    let bot_c = bot.clone();
                    let env_id = det_env.id.clone();
                    let det_res = tokio::task::spawn_blocking(move || {
                        execute_deterministic_bot_timer(&st_c, &store_c, &bot_c, &det_env)
                    })
                    .await;
                    match det_res {
                        Ok(Ok(_)) => {
                            store.archive_event(&bot.id, &cur_path);
                        }
                        Ok(Err(err)) => {
                            eprintln!(
                                "[bot:{}] deterministic timer `{env_id}` failed: {err}",
                                bot.id
                            );
                            store.archive_event(&bot.id, &cur_path);
                        }
                        Err(err) => {
                            eprintln!(
                                "[bot:{}] deterministic timer `{env_id}` panicked: {err}",
                                bot.id
                            );
                            store.archive_event(&bot.id, &cur_path);
                        }
                    }
                }
            }

            let expired_reqs = {
                let _cas = bot_request_cas_lock().lock().ok();
                store.expire_due_requests(&bot.id, now)
            };
            for expired in expired_reqs {
                let timeout_msg = if expired.kind == BotRequestKind::Propose {
                    format!(
                        "Proposal `{}` ({}) expired WITHOUT human approval. Do NOT execute the proposed action; leave it unexecuted or re-propose if still required.",
                        expired.id, expired.title
                    )
                } else {
                    format!(
                        "Question `{}` ({}) expired without a human reply. Proceed with your safe default or close out cleanly.",
                        expired.id, expired.title
                    )
                };
                let mut env = BotEnvelope::new(
                    bot.id.clone(),
                    BotEventKind::RequestReply,
                    BotEventTrust::System,
                    "system:request_timeout",
                    timeout_msg,
                );
                env.in_reply_to = Some(expired.id.clone());
                env.dedup_key = Some(format!("req-expired:{}", expired.id));
                env.payload = Some(serde_json::json!({
                    "request_id": expired.id,
                    "kind": expired.kind.as_str(),
                    "title": expired.title,
                    "decision": "expired",
                    "answer": null,
                }));
                let _ = store.enqueue_event(&env);
            }

            // Prospective Goal Control Engine v2 (0-LLM stale auto-park, NextCheckAt backoff,
            // and async non-blocking WatchCmd shell probes).
            if bot.enabled {
                let goal_tick = store.sweep_goal_control_tick(&bot.id, now);
                if !goal_tick.parked_stale_48h.is_empty()
                    || !goal_tick.parked_max_checks.is_empty()
                    || !goal_tick.timed_out_watches.is_empty()
                    || !goal_tick.fired_checks.is_empty()
                {
                    broadcast_bot_sse(
                        &state,
                        "bot_goals_changed",
                        serde_json::json!({ "bot_id": bot.id }),
                    );
                }
                for watch_goal in goal_tick.due_watch_cmds {
                    let (cmd_str, cwd_opt) = match &watch_goal.wake_contract {
                        GoalWakeContract::WatchCmd { cmd, cwd, .. } => (cmd.clone(), cwd.clone()),
                        _ => continue,
                    };
                    let key = (bot.id.clone(), watch_goal.id.clone());
                    let acquired = in_flight_watches
                        .lock()
                        .map(|mut g| g.insert(key.clone()))
                        .unwrap_or(false);
                    if !acquired {
                        continue;
                    }
                    let guard = InFlightWatchGuard {
                        set: Arc::clone(&in_flight_watches),
                        key,
                    };
                    let st_w = state.clone();
                    let store_w = store.clone();
                    let bot_id_w = bot.id.clone();
                    let goal_id_w = watch_goal.id.clone();
                    let fallback_cwd = bot
                        .binding
                        .cwd
                        .as_ref()
                        .map(|p| p.display().to_string());
                    tokio::spawn(async move {
                        let guard = guard;
                        let effective_cwd = cwd_opt.as_deref().or(fallback_cwd.as_deref());
                        let (exit_code, tail, probe_timed_out) =
                            execute_watch_cmd_probe(&cmd_str, effective_cwd).await;
                        let finish_now = now_unix_secs();
                        let res = tokio::task::spawn_blocking(move || {
                            store_w.record_watch_cmd_outcome(
                                &bot_id_w,
                                &goal_id_w,
                                finish_now,
                                exit_code,
                                &tail,
                                probe_timed_out,
                            )
                        })
                        .await;
                        if let Ok(Ok(WatchCmdOutcome::Triggered { .. })) = res {
                            broadcast_bot_sse(
                                &st_w,
                                "bot_goals_changed",
                                serde_json::json!({ "bot_id": guard.key.0, "goal_id": guard.key.1 }),
                            );
                        }
                        // Release the in-flight slot BEFORE waking the supervisor so it immediately
                        // recomputes the updated next interval (for SilentPoll) or claims the
                        // newly enqueued GoalWatch wakeup (for Triggered) without busy-spinning.
                        drop(guard);
                        bot_supervisor_notify().notify_one();
                    });
                }
            }

            // While draining (`daemon restart --drain`), pause claiming new wakeups from
            // `inbox/new/` so currently busy sessions can finish cleanly and queued events stay
            // safely persisted on disk until the new daemon starts.
            if !draining && bot.enabled && store.pending_inbox_count(&bot.id) > 0 {
                let busy = bot
                    .session_id
                    .as_deref()
                    .map(|sid| state.engine.session_live_state(sid).1)
                    .unwrap_or(false);
                if bot.binding.session_mode == BotSessionMode::PerContext || !busy {
                    let max_batch = if bot.binding.session_mode == BotSessionMode::PerContext {
                        1
                    } else {
                        DEFAULT_BOT_COALESCE_BATCH
                    };
                    let claimed = store.claim_next_event_batch(&bot.id, max_batch);
                    if !claimed.is_empty() {
                        let mut cur_paths: Vec<PathBuf> = Vec::with_capacity(claimed.len());
                        let mut accepted: Vec<BotEnvelope> = Vec::with_capacity(claimed.len());
                        for (cur_path, raw_env) in claimed {
                            match apply_inbound_filters(&bot, raw_env) {
                                Ok(env) => {
                                    cur_paths.push(cur_path);
                                    accepted.push(env);
                                }
                                Err(reason) => {
                                    eprintln!(
                                        "[bot:{}] inbound filter dropped event: {reason}",
                                        bot.id
                                    );
                                    store.archive_event(&bot.id, &cur_path);
                                }
                            }
                        }

                        if !accepted.is_empty() {
                            let eng = state.engine.clone();
                            let store_clone = store.clone();
                            let state_clone = state.clone();
                            let mut bot_clone = bot.clone();
                            let peer_origin_opt: Option<PromptOrigin> =
                                if accepted.len() == 1 && accepted[0].kind == BotEventKind::Peer {
                                    accepted[0]
                                        .payload
                                        .as_ref()
                                        .and_then(|p| p.get("peer_origin"))
                                        .and_then(|v| serde_json::from_value(v.clone()).ok())
                                } else {
                                    None
                                };
                            let peer_delivery: PromptDelivery = if accepted.len() == 1 {
                                accepted[0]
                                    .payload
                                    .as_ref()
                                    .and_then(|p| p.get("delivery"))
                                    .and_then(|v| v.as_str())
                                    .and_then(|s| match s {
                                        "steer" => Some(PromptDelivery::Steer),
                                        "queue" => Some(PromptDelivery::Queue),
                                        _ => None,
                                    })
                                    .unwrap_or(PromptDelivery::Queue)
                            } else {
                                PromptDelivery::Queue
                            };
                            let prompt_text = if peer_origin_opt.is_some() {
                                accepted[0].prompt.clone()
                            } else {
                                format_bot_event_batch_prompt(&accepted)
                            };
                            let step_id = if accepted.len() == 1 {
                                accepted[0].id.clone()
                            } else {
                                let last_id =
                                    accepted.last().map(|e| e.id.as_str()).unwrap_or("batch");
                                format!("batch_{}_{}", accepted.len(), last_id)
                            };
                            let resume_carry = if accepted.len() == 1 {
                                super::recovery::extract_resume_carry_from_envelope(&accepted[0])
                            } else {
                                None
                            };
                            let log_id = step_id.clone();
                            let wake_res = tokio::task::spawn_blocking(move || {
                                let sid = ensure_or_create_bot_session(
                                    &state_clone,
                                    &store_clone,
                                    &mut bot_clone,
                                )?;
                                bot_clone.last_wake_at = Some(now_rfc3339());
                                bot_clone.wake_count = bot_clone.wake_count.saturating_add(1);
                                let _ = store_clone.save(&bot_clone);
                                let origin = peer_origin_opt.unwrap_or_else(|| {
                                    PromptOrigin::Workflow {
                                        run_id: format!("bot:{}", bot_clone.id),
                                        step: step_id.clone(),
                                    }
                                });
                                eng.submit_prompt_with_resume_carry(
                                    PromptSubmission {
                                        session_id: sid,
                                        worker_id: None,
                                        text: prompt_text,
                                        media_ids: Vec::new(),
                                        local_media: Vec::new(),
                                        delivery: peer_delivery,
                                        message_id: Some(step_id),
                                        visual_ui: Some(false),
                                    },
                                    origin,
                                    resume_carry,
                                )?;
                                Ok::<BotSpec, String>(bot_clone)
                            })
                            .await;
                            match wake_res {
                                Ok(Ok(updated_bot)) => {
                                    bot = updated_bot;
                                }
                                Ok(Err(err)) => {
                                    eprintln!(
                                        "[bot:{}] failed waking bot for `{log_id}`: {err}",
                                        bot.id
                                    );
                                }
                                Err(err) => {
                                    eprintln!("[bot:{}] wake task panicked: {err}", bot.id);
                                }
                            }
                            for cur_path in &cur_paths {
                                store.archive_event(&bot.id, cur_path);
                            }
                        }
                    }
                }
            }

            // Hibernate idle bot workers so dormant bots keep zero live worker processes.
            if bot.binding.idle_sleep_secs > 0
                && let Some(ref sid) = bot.session_id
            {
                let _ = state
                    .engine
                    .sleep_idle_session_worker(sid, Duration::from_secs(bot.binding.idle_sleep_secs));
            }

            // Low-frequency idle maintenance sweep (every 60s): evaluates Deep Dream + Rollover,
            // idle native `/compact`, and Light Dreaming without degrading `<100ms` timer wakeups.
            if run_dream_sweep {
                super::bot_dream_runner::evaluate_and_dispatch_idle_bot_maintenance(
                    &state, &store, &bot, now,
                );
            }

            if let Some(ts) = store.earliest_scheduled_fire_at(&bot.id) {
                earliest_fire_at = Some(match earliest_fire_at {
                    Some(prev) => prev.min(ts),
                    None => ts,
                });
            }
            if bot.enabled {
                let excluded_owned: Vec<String> = in_flight_watches
                    .lock()
                    .map(|g| {
                        g.iter()
                            .filter(|(bid, _)| bid == &bot.id)
                            .map(|(_, gid)| gid.clone())
                            .collect()
                    })
                    .unwrap_or_default();
                let excluded_refs: std::collections::HashSet<&str> =
                    excluded_owned.iter().map(String::as_str).collect();
                if let Some(ts) = store.earliest_goal_fire_at_excluding(&bot.id, &excluded_refs) {
                    earliest_fire_at = Some(match earliest_fire_at {
                        Some(prev) => prev.min(ts),
                        None => ts,
                    });
                }
            }
        }

        next_sleep_ms = compute_supervisor_sleep_ms(current_unix_ms(), earliest_fire_at);
        if next_sleep_ms == 0 {
            // Avoid tight loop if a due timer could not be claimed; yield briefly.
            next_sleep_ms = SUPERVISOR_MIN_SLEEP_MS;
        }
    }
}

#[derive(Debug, Default, Deserialize)]
pub(super) struct BotListQuery {
    #[serde(default)]
    token: Option<String>,
    #[serde(default)]
    summary: Option<String>,
}

/// List visible Always-On bots with live runtime status (`GET /api/bots`).
///
/// When `?summary=1` / `?summary=true` is passed, `bot.instructions` is cleared to `""` to trim
/// list payloads by ~60%+ without altering `GET /api/bots/{id}` or default CLI responses.
pub(super) async fn api_list_bots(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<BotListQuery>,
) -> Response {
    let principal = match resolve_principal(&state, &headers, q.token.as_deref()) {
        Ok(p) => p,
        Err(resp) => return resp,
    };
    let summary_mode = super::parse_bool_param(q.summary.as_deref());
    let store = BotStore::open_default();
    let cfg = load_workflows_config(&default_triggers_config_path()).unwrap_or_default();
    let (bots, invalid) = store.list_with_errors();
    let items: Vec<serde_json::Value> = bots
        .iter()
        .filter(|b| can_view_bot(&principal, b))
        .map(|b| {
            if summary_mode {
                let mut slim = b.clone();
                slim.instructions.clear();
                compute_bot_runtime_state(&state, &slim, &store, &cfg, &principal)
            } else {
                compute_bot_runtime_state(&state, b, &store, &cfg, &principal)
            }
        })
        .collect();
    let mut body = serde_json::Map::new();
    body.insert("bots".to_owned(), serde_json::json!(items));
    if principal.is_admin() && !invalid.is_empty() {
        let warnings: Vec<serde_json::Value> = invalid
            .into_iter()
            .map(|(bot_id, error)| serde_json::json!({ "bot_id": bot_id, "error": error }))
            .collect();
        body.insert("warnings".to_owned(), serde_json::json!(warnings));
    }
    Json(serde_json::Value::Object(body)).into_response()
}

/// First-class cluster-wide logical Bot directory (`GET /api/cluster/bots`), backing `anix` MCP
/// `list_agents` and cross-node discovery with collision-free `send` IDs (`bot:<id>` or
/// `<node>/bot:<id>`).
pub(super) async fn api_list_cluster_bots(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<TokenQuery>,
) -> Response {
    let principal = match resolve_principal(&state, &headers, q.token.as_deref()) {
        Ok(p) => p,
        Err(resp) => return resp,
    };

    let local_node_id = state
        .hive
        .as_ref()
        .map(|h| h.mesh_shared.node_id.clone())
        .unwrap_or_else(|| "local".to_owned());

    struct RawEntry {
        bot_id: String,
        name: String,
        description: String,
        state: String,
        enabled: bool,
        host_node: String,
        is_local: bool,
        acp_profile: Option<String>,
    }

    let store = BotStore::open_default();
    let mut entries: Vec<RawEntry> = Vec::new();
    for bot in store.list() {
        if !can_view_bot(&principal, &bot) {
            continue;
        }
        let (alive, busy) = bot
            .session_id
            .as_deref()
            .map(|sid| state.engine.session_live_state(sid))
            .unwrap_or((false, false));
        let runtime_state = if !bot.enabled {
            "disabled"
        } else if busy {
            "running"
        } else if alive {
            "awake"
        } else {
            "sleeping"
        };
        entries.push(RawEntry {
            bot_id: bot.id.clone(),
            name: bot.name.clone(),
            description: bot.description.clone(),
            state: runtime_state.to_owned(),
            enabled: bot.enabled,
            host_node: local_node_id.clone(),
            is_local: true,
            acp_profile: bot.binding.acp_profile.clone(),
        });
    }

    if principal.is_admin()
        && let Some(ref hive) = state.hive
    {
        let peers = super::cluster_events::discover_online_remote_workbench_peers(hive);
        let mut js: tokio::task::JoinSet<(String, Vec<serde_json::Value>)> =
            tokio::task::JoinSet::new();
        for peer in peers {
            let hive_c = hive.clone();
            js.spawn(async move {
                let mut rows = Vec::new();
                if let Ok((status, _, body)) = super::call_remote_node_http(
                    &hive_c,
                    &peer,
                    "GET",
                    "api/bots?summary=1",
                    &HeaderMap::new(),
                    b"",
                    true,
                    Duration::from_millis(2500),
                    1024 * 1024,
                )
                .await
                    && status.is_success()
                    && let Ok(val) = serde_json::from_slice::<serde_json::Value>(&body)
                    && let Some(arr) = val.get("bots").and_then(|v| v.as_array())
                {
                    rows = arr.clone();
                }
                (peer, rows)
            });
        }
        let mut remote_batches = Vec::new();
        while let Some(res) = js.join_next().await {
            if let Ok(pair) = res {
                remote_batches.push(pair);
            }
        }
        remote_batches.sort_by(|a, b| a.0.cmp(&b.0));
        for (peer, rows) in remote_batches {
            for item in rows {
                let Some(bot_id) = item.pointer("/bot/id").and_then(|v| v.as_str()) else {
                    continue;
                };
                let name = item
                    .pointer("/bot/name")
                    .and_then(|v| v.as_str())
                    .unwrap_or(bot_id)
                    .to_owned();
                let description = item
                    .pointer("/bot/description")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_owned();
                let runtime_state = item
                    .get("state")
                    .and_then(|v| v.as_str())
                    .unwrap_or("unknown")
                    .to_owned();
                let enabled = item
                    .pointer("/bot/enabled")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(true);
                let acp_profile = item
                    .pointer("/bot/binding/acp_profile")
                    .and_then(|v| v.as_str())
                    .map(str::to_owned);
                entries.push(RawEntry {
                    bot_id: bot_id.to_owned(),
                    name,
                    description,
                    state: runtime_state,
                    enabled,
                    host_node: peer.clone(),
                    is_local: false,
                    acp_profile,
                });
            }
        }
    }

    let mut counts: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    for e in &entries {
        *counts.entry(e.bot_id.to_ascii_lowercase()).or_insert(0) += 1;
    }

    let bots_json: Vec<serde_json::Value> = entries
        .into_iter()
        .map(|e| {
            let ambiguous = counts
                .get(&e.bot_id.to_ascii_lowercase())
                .copied()
                .unwrap_or(0)
                > 1;
            let logical_id = if e.is_local || !ambiguous {
                format_bot_send_id(None, &e.bot_id)
            } else {
                format_bot_send_id(Some(&e.host_node), &e.bot_id)
            };
            let qualified_id = format_bot_send_id(Some(&e.host_node), &e.bot_id);
            serde_json::json!({
                "id": logical_id,
                "qualified_id": qualified_id,
                "bot_id": e.bot_id,
                "name": e.name,
                "description": e.description,
                "state": e.state,
                "enabled": e.enabled,
                "host_node": e.host_node,
                "is_local": e.is_local,
                "acp_profile": e.acp_profile,
            })
        })
        .collect();

    Json(serde_json::json!({ "bots": bots_json })).into_response()
}

#[derive(Debug, Deserialize)]
pub(super) struct BotSendRequest {
    /// For cluster router (`POST /api/cluster/bots/send`): `bot:<id>`, `<node>/bot:<id>`,
    /// `bot:<node>/<id>`, or bare `<id>`.
    #[serde(default)]
    pub(super) target: Option<String>,
    /// Optional explicit target Hive node override (e.g. CLI `--node <peer>`).
    #[serde(default)]
    pub(super) node: Option<String>,
    /// Message text body.
    #[serde(alias = "message", alias = "prompt")]
    pub(super) text: String,
    #[serde(default)]
    pub(super) from_session: Option<String>,
    #[serde(default)]
    pub(super) hop: u8,
    #[serde(default)]
    pub(super) intent: Option<AgentMessageIntent>,
    #[serde(default)]
    pub(super) message_id: Option<String>,
    #[serde(default)]
    pub(super) dedup_key: Option<String>,
    #[serde(default)]
    pub(super) in_reply_to: Option<String>,
    #[serde(default)]
    pub(super) delivery: Option<PromptDelivery>,
    #[serde(default)]
    pub(super) wait_s: Option<u64>,
    #[serde(default)]
    pub(super) source: Option<String>,
}

/// Pure routing decision for logical `bot:<id>` resolution (local-first -> single remote ->
/// explicit disambiguation on collision).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum ClusterBotRoute {
    Local,
    Remote(String),
    NotFound,
    Ambiguous(Vec<String>),
}

pub(super) fn resolve_cluster_bot_route(
    local_exists: bool,
    remote_hosts: &[String],
) -> ClusterBotRoute {
    if local_exists {
        return ClusterBotRoute::Local;
    }
    match remote_hosts {
        [] => ClusterBotRoute::NotFound,
        [only] => ClusterBotRoute::Remote(only.clone()),
        many => ClusterBotRoute::Ambiguous(many.to_vec()),
    }
}

fn qualify_local_sender_bot_or_session(
    store: &BotStore,
    from_session: Option<&str>,
    local_node_id: Option<&str>,
    for_remote: bool,
) -> Option<String> {
    let raw = from_session.map(str::trim).filter(|s| !s.is_empty())?;
    // If sender is already a logical `bot:` target, preserve it (qualifying with local_node when remote).
    if let Ok(ParsedSendTarget::Bot { node, bot_id }) = parse_send_target(raw) {
        if for_remote {
            let n = node.as_deref().or(local_node_id);
            return Some(format_bot_send_id(n, &bot_id));
        }
        return Some(format_bot_send_id(node.as_deref(), &bot_id));
    }
    // If sender is a bare local session owned by a local Bot, upgrade provenance to durable
    // logical `bot:<sender_bot_id>` so bidirectional replies survive sender session roll-over!
    if !raw.contains(':')
        && !raw.contains('/')
        && let Some(owner_bot) = store
            .list()
            .into_iter()
            .find(|b| b.session_id.as_deref() == Some(raw))
    {
        if for_remote {
            return Some(format_bot_send_id(local_node_id, &owner_bot.id));
        }
        return Some(format_bot_send_id(None, &owner_bot.id));
    }
    if for_remote
        && !raw.contains(':')
        && let Some(ln) = local_node_id
    {
        return Some(format!("{ln}:{raw}"));
    }
    Some(raw.to_owned())
}

/// Core local "Bot Front Door" delivery (`POST /api/bots/{id}/send` & local branch of
/// `POST /api/cluster/bots/send`):
/// - Enforces Fog-of-War (`can_view_bot` / `can_access_bot_session`) and `bot.enabled`.
/// - Runs `BotEnvelope` through `apply_inbound_filters`, persists crash-safely into Maildir
///   (`inbox/cur/` -> `inbox/done/`), and updates `wake_count` / `last_wake_at`.
/// - Lazily creates or rebinds the latest active session (surviving cold-start & `rollover`).
/// - Supports native mid-turn `steer` vs `queue`, `wait_s`, and bidirectional `reply_to` +
///   `message_id` peer protocol with `PeerMessageGuard` anti-loop protection.
pub(super) async fn deliver_bot_send_in_store(
    state: AppState,
    store: BotStore,
    headers: HeaderMap,
    principal: hive_auth::Principal,
    raw_bot_id: String,
    req: BotSendRequest,
) -> Response {
    let clean_id = match validate_bot_id(&raw_bot_id) {
        Ok(id) => id,
        Err(err) => return json_err(StatusCode::BAD_REQUEST, err),
    };
    let mut bot = match store.load(&clean_id) {
        Ok(b) if can_view_bot(&principal, &b) => b,
        Err(err) if principal.is_admin() && store.spec_path(&clean_id).is_file() => {
            return json_err(StatusCode::UNPROCESSABLE_ENTITY, err);
        }
        _ => {
            return json_err(
                StatusCode::NOT_FOUND,
                format!("bot `{clean_id}` not found"),
            );
        }
    };
    if !can_access_bot_session(&principal, &bot) {
        return json_err(
            StatusCode::FORBIDDEN,
            format!(
                "principal `{}` is not permitted to send messages to bot `{}`",
                principal.canonical_id(),
                bot.id
            ),
        );
    }
    if !bot.enabled {
        return json_err(
            StatusCode::CONFLICT,
            format!("bot `{}` is currently disabled", bot.id),
        );
    }

    // Preempt any running idle Dreamer immediately (0ms) before delivering live inbound traffic.
    if !headers.contains_key("x-anix-agent-caller") {
        super::bot_dream_runner::preempt_bot_dream(&state, &bot.id);
    }

    let text = req.text.trim();
    if text.is_empty() {
        return json_err(StatusCode::BAD_REQUEST, "message text must not be empty");
    }
    if req.hop >= MAX_CROSS_SESSION_HOPS {
        return json_err(
            StatusCode::BAD_REQUEST,
            format!(
                "cross-session hop limit reached (hop={} >= max {}); refusing to create an agent loop",
                req.hop, MAX_CROSS_SESSION_HOPS
            ),
        );
    }

    let local_node_id = state.hive.as_ref().map(|h| h.mesh_shared.node_id.clone());
    let host_label = local_node_id.as_deref().unwrap_or("local").to_owned();
    let is_remote_caller = headers
        .get("x-anix-verified-caller")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|s| !s.trim().is_empty());

    let effective_from = if is_remote_caller {
        req.from_session
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
    } else {
        qualify_local_sender_bot_or_session(
            &store,
            req.from_session.as_deref(),
            local_node_id.as_deref(),
            false,
        )
    };

    let clean_in_reply_to = req
        .in_reply_to
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let effective_intent = match req.intent {
        Some(i) => Some(i),
        None if clean_in_reply_to.is_some() => Some(AgentMessageIntent::Reply),
        None => None,
    };
    let is_peer_protocol = matches!(
        effective_intent,
        Some(AgentMessageIntent::Request | AgentMessageIntent::Notice | AgentMessageIntent::Reply)
    );
    let caller_message_id = req
        .message_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let issued_message_id = caller_message_id.clone().or_else(|| {
        is_peer_protocol.then(|| {
            let raw = uuid::Uuid::new_v4().simple().to_string();
            format!("pm_{}", &raw[..12])
        })
    });

    let prompt_origin = resolve_send_prompt_origin(
        &state,
        &headers,
        effective_from.as_deref(),
        req.hop,
        effective_intent,
        issued_message_id.clone(),
        clean_in_reply_to.clone(),
    );

    let mut reply_to_display: Option<String> = None;
    let guard_target_key = format!("bot:{}", bot.id);
    let explicit_dedup = req
        .dedup_key
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .or_else(|| {
            req.message_id
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(|m| format!("bot-send:{m}"))
        });

    // Idempotent replay short-circuit BEFORE `PeerMessageGuard` so an immediate outbox retry
    // carrying the same `message_id`/`dedup_key` within 15s returns 200 `idempotent_replay`
    // cleanly instead of being misclassified as a 429 duplicate-text loop.
    if let Some(ref key) = explicit_dedup
        && store.has_dedup_key(&bot.id, key)
    {
        return Json(serde_json::json!({
            "ok": true,
            "id": format_bot_send_id(None, &bot.id),
            "bot_id": bot.id,
            "host_node": host_label,
            "session_id": bot.session_id,
            "message_id": issued_message_id,
            "mode": "bot_send",
            "status": "idempotent_replay",
            "deduplicated": true,
            "idempotent_replay": true,
        }))
        .into_response();
    }

    if let PromptOrigin::Agent {
        ref node_id,
        ref session_id,
        intent,
        ..
    } = prompt_origin
    {
        let is_same_node = node_id.as_deref().is_none_or(|n| {
            n.is_empty()
                || n.eq_ignore_ascii_case("local")
                || local_node_id.as_deref() == Some(n)
        });
        let self_bot_ref = format!("bot:{}", bot.id);
        let is_self_target = is_same_node
            && session_id.as_deref().is_some_and(|sid| {
                sid.eq_ignore_ascii_case(&self_bot_ref)
                    || bot.session_id.as_deref() == Some(sid)
            });
        if is_self_target {
            return json_err(
                StatusCode::BAD_REQUEST,
                format!("cannot send an agent message to the same bot (`{}`)", bot.id),
            );
        }
        if intent == Some(AgentMessageIntent::Request) && session_id.is_none() {
            return json_err(
                StatusCode::BAD_REQUEST,
                "cannot send `intent=request` without an identifiable sender session (pass `intent=notice` for one-way notifications)",
            );
        }
        reply_to_display = session_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(
                |sid| match node_id.as_deref().map(str::trim).filter(|n| !n.is_empty()) {
                    Some(n) if sid.starts_with("bot:") => format!("{n}/{sid}"),
                    Some(n) => format!("{n}:{sid}"),
                    None => sid.to_owned(),
                },
            );
        let sender_key = match (node_id.as_deref(), session_id.as_deref()) {
            (Some(n), Some(s)) => format!("{n}:{s}"),
            (Some(n), None) => format!("{n}:*"),
            (None, Some(s)) => format!("local:{s}"),
            (None, None) => "local:*".to_owned(),
        };
        let guard_outcome = state
            .peer_guard
            .lock()
            .map(|mut g| {
                g.check_and_record(
                    &sender_key,
                    &guard_target_key,
                    intent,
                    clean_in_reply_to.as_deref(),
                    text,
                    Instant::now(),
                )
            })
            .unwrap_or(PeerGuardOutcome::Allow);
        match guard_outcome {
            PeerGuardOutcome::Allow => {}
            PeerGuardOutcome::DuplicateReply => {
                return Json(serde_json::json!({
                    "ok": true,
                    "id": format_bot_send_id(None, &bot.id),
                    "bot_id": bot.id,
                    "host_node": host_label,
                    "session_id": bot.session_id,
                    "mode": "bot_send",
                    "status": "duplicate_reply",
                    "duplicate_reply": true,
                    "in_reply_to": clean_in_reply_to,
                }))
                .into_response();
            }
            PeerGuardOutcome::RateLimited(err) => {
                return json_err(StatusCode::TOO_MANY_REQUESTS, err);
            }
        }
    }

    let next_hop = match &prompt_origin {
        PromptOrigin::Agent { hop, .. } => *hop,
        _ => 0,
    };
    let requested_delivery = req.delivery.unwrap_or_else(|| {
        if effective_intent == Some(AgentMessageIntent::Reply) {
            PromptDelivery::Queue
        } else {
            PromptDelivery::Steer
        }
    });
    let wait_s = req.wait_s.filter(|&s| s > 0).map(|s| s.clamp(1, 1800));

    let env_kind = if prompt_origin.is_human() {
        BotEventKind::Human
    } else {
        BotEventKind::Peer
    };
    let env_trust = if principal.is_admin() {
        BotEventTrust::Owner
    } else if principal.trust_domain().eq_ignore_ascii_case("public") {
        BotEventTrust::Untrusted
    } else {
        BotEventTrust::System
    };
    let env_source = req
        .source
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .or_else(|| reply_to_display.clone())
        .unwrap_or_else(|| principal.canonical_id());

    let mut env = BotEnvelope::new(bot.id.clone(), env_kind, env_trust, env_source, text);
    env.dedup_key = explicit_dedup;
    env.in_reply_to = clean_in_reply_to.clone();
    env.reply_session_id = reply_to_display.clone();
    env.payload = Some(serde_json::json!({
        "intent": effective_intent.map(|i| i.as_str()),
        "message_id": issued_message_id,
        "in_reply_to": clean_in_reply_to,
        "reply_to": reply_to_display,
        "hop": next_hop,
        "delivery": match requested_delivery {
            PromptDelivery::Steer => "steer",
            PromptDelivery::Queue => "queue",
        },
        "peer_origin": prompt_origin,
    }));

    let env = match apply_inbound_filters(&bot, env) {
        Ok(filtered) => filtered,
        Err(reason) => return json_err(StatusCode::FORBIDDEN, reason),
    };
    let event_id = env.id.clone();

    // During `--drain` shutdown, persist cleanly into Maildir `inbox/new/` so the next daemon
    // resumes and delivers the peer message without loss.
    if state.engine.is_draining() {
        match store.enqueue_event(&env) {
            Ok(true) => {}
            Ok(false) => {
                return Json(serde_json::json!({
                    "ok": true,
                    "id": format_bot_send_id(None, &bot.id),
                    "bot_id": bot.id,
                    "host_node": host_label,
                    "session_id": bot.session_id,
                    "message_id": issued_message_id,
                    "mode": "bot_send",
                    "status": "idempotent_replay",
                    "deduplicated": true,
                    "idempotent_replay": true,
                }))
                .into_response();
            }
            Err(err) => return json_err(StatusCode::INTERNAL_SERVER_ERROR, err),
        }
        return (
            StatusCode::ACCEPTED,
            Json(serde_json::json!({
                "ok": true,
                "id": format_bot_send_id(None, &bot.id),
                "bot_id": bot.id,
                "host_node": host_label,
                "session_id": bot.session_id,
                "event_id": event_id,
                "message_id": issued_message_id,
                "intent": effective_intent.map(|i| i.as_str()),
                "hop": next_hop,
                "mode": "bot_send",
                "status": "queued_for_restart",
                "queued": true,
            })),
        )
            .into_response();
    }

    // 1. Crash-safe Maildir persistence into `inbox/cur/` before touching runtime session
    //    (deduplicated via durable `inbox/dedup.json` when `dedup_key` / `message_id` is supplied).
    let cur_path = match store.enqueue_and_claim_event(&env) {
        Ok(Some(p)) => p,
        Ok(None) => {
            return Json(serde_json::json!({
                "ok": true,
                "id": format_bot_send_id(None, &bot.id),
                "bot_id": bot.id,
                "host_node": host_label,
                "session_id": bot.session_id,
                "message_id": issued_message_id,
                "mode": "bot_send",
                "status": "idempotent_replay",
                "deduplicated": true,
                "idempotent_replay": true,
            }))
            .into_response();
        }
        Err(err) => return json_err(StatusCode::INTERNAL_SERVER_ERROR, err),
    };

    // 2. Ensure or create the bot's latest active session (handles cold wake & post-rollover!).
    let state_for_session = state.clone();
    let store_for_session = store.clone();
    let mut bot_for_session = bot.clone();
    let ensured = tokio::task::spawn_blocking(move || {
        let sid =
            ensure_or_create_bot_session(&state_for_session, &store_for_session, &mut bot_for_session)?;
        let pre = state_for_session
            .engine
            .session_delivery_state(&sid, None)
            .unwrap_or_default();
        bot_for_session.last_wake_at = Some(now_rfc3339());
        bot_for_session.wake_count = bot_for_session.wake_count.saturating_add(1);
        let _ = store_for_session.save(&bot_for_session);
        Ok::<(String, BotSpec, workbench_host::SessionDeliveryProbe), String>((
            sid,
            bot_for_session,
            pre,
        ))
    })
    .await;

    let (target_sid, updated_bot, pre) = match ensured {
        Ok(Ok(triple)) => triple,
        Ok(Err(err)) => {
            store.archive_event(&bot.id, &cur_path);
            return json_err(StatusCode::INTERNAL_SERVER_ERROR, err);
        }
        Err(err) => {
            store.archive_event(&bot.id, &cur_path);
            return json_err(StatusCode::INTERNAL_SERVER_ERROR, err.to_string());
        }
    };
    bot = updated_bot;

    let mut rx = wait_s.is_some().then(|| state.engine.subscribe_events());
    let clean_text = env.prompt.clone();
    let bot_refs = resolve_bot_mention_refs(&state, &principal, &clean_text).await;
    let allow_private_bot_refs = principal.is_admin();

    let submit_msg_id = issued_message_id.clone().or_else(|| Some(event_id.clone()));
    let submission = PromptSubmission {
        session_id: target_sid.clone(),
        worker_id: None,
        text: clean_text,
        media_ids: Vec::new(),
        local_media: Vec::new(),
        delivery: requested_delivery,
        message_id: submit_msg_id,
        visual_ui: Some(false),
    };
    let engine_submit = state.engine.clone();
    let origin_submit = prompt_origin.clone();
    let submit_res = tokio::task::spawn_blocking(move || {
        engine_submit.submit_prompt_tracked_with_refs(
            submission,
            origin_submit,
            bot_refs,
            allow_private_bot_refs,
        )
    })
    .await;

    match submit_res {
        Ok(Ok(submit_out)) => {
            store.archive_event(&bot.id, &cur_path);
            notify_bots_activity(&state);

            let target_was_busy = pre.is_busy;
            let pre_supports_native_steer = pre.supports_native_steer;

            if let (Some(secs), Some(ref mut event_rx)) = (wait_s, rx.as_mut()) {
                match wait_for_tracked_turn_end(
                    &state.engine,
                    &target_sid,
                    &submit_out.worker_id,
                    event_rx,
                    Some(submit_out.message_id),
                    submit_out.queued,
                    true,
                    pre.turns,
                    pre.completion_seq,
                    Duration::from_secs(secs),
                )
                .await
                {
                    Ok(wait_res) => {
                        let mut snap = wait_res.snap;
                        let mut effective_pre = pre.clone();
                        effective_pre.completion_seq = effective_pre
                            .completion_seq
                            .max(wait_res.baseline_completion_seq);
                        strip_stale_summary_if_not_fresh(&mut snap, &effective_pre);
                        let remaining_queued = snap
                            .get("queued_count")
                            .and_then(serde_json::Value::as_u64)
                            .unwrap_or(0) as usize;
                        let supports_native_steer = snap
                            .get("supports_native_steer")
                            .and_then(serde_json::Value::as_bool)
                            .unwrap_or(pre_supports_native_steer);
                        let report = build_send_delivery_report(
                            requested_delivery,
                            target_was_busy,
                            supports_native_steer,
                            true,
                            remaining_queued,
                        );
                        let leaf_after = snap.get("leaf_id").and_then(serde_json::Value::as_u64);
                        let exit = snap
                            .get("last_exit_code")
                            .and_then(serde_json::Value::as_i64)
                            .unwrap_or_else(|| {
                                if snap.get("status").and_then(serde_json::Value::as_str)
                                    == Some("error")
                                {
                                    1
                                } else {
                                    0
                                }
                            });
                        let final_text = snap
                            .get("summary")
                            .cloned()
                            .unwrap_or(serde_json::Value::Null);
                        if let Some(obj) = snap.as_object_mut() {
                            obj.insert("ok".to_owned(), serde_json::json!(true));
                            obj.insert(
                                "id".to_owned(),
                                serde_json::json!(format_bot_send_id(None, &bot.id)),
                            );
                            obj.insert("bot_id".to_owned(), serde_json::json!(bot.id));
                            obj.insert("host_node".to_owned(), serde_json::json!(host_label));
                            obj.insert("session_id".to_owned(), serde_json::json!(target_sid));
                            obj.insert("event_id".to_owned(), serde_json::json!(event_id));
                            obj.insert("wake_count".to_owned(), serde_json::json!(bot.wake_count));
                            obj.insert("mode".to_owned(), serde_json::json!("bot_send"));
                            obj.insert("hop".to_owned(), serde_json::json!(next_hop));
                            obj.insert("exit".to_owned(), serde_json::json!(exit));
                            obj.insert("final_text".to_owned(), final_text);
                            obj.insert(
                                "leaf_id_before".to_owned(),
                                serde_json::json!(pre.leaf_id),
                            );
                            obj.insert("leaf_id_after".to_owned(), serde_json::json!(leaf_after));
                            if let Some(ref mid) = issued_message_id {
                                obj.insert("message_id".to_owned(), serde_json::json!(mid));
                            }
                            if let Some(it) = effective_intent {
                                obj.insert("intent".to_owned(), serde_json::json!(it.as_str()));
                            }
                            if let Some(ref rt) = reply_to_display {
                                obj.insert("reply_to".to_owned(), serde_json::json!(rt));
                            }
                            report.apply_to_json(obj);
                        }
                        return Json(snap).into_response();
                    }
                    Err(err) => return json_err(StatusCode::BAD_REQUEST, err),
                }
            }

            let (post_supports_native_steer, post_queued) = {
                let eng = state.engine.clone();
                let sid_q = target_sid.clone();
                tokio::task::spawn_blocking(move || eng.session_delivery_state(&sid_q, None))
                    .await
                    .ok()
                    .flatten()
                    .map(|p| (p.supports_native_steer, p.queued_count))
                    .unwrap_or((pre_supports_native_steer, usize::from(target_was_busy)))
            };
            let report = build_send_delivery_report(
                requested_delivery,
                target_was_busy,
                post_supports_native_steer,
                false,
                post_queued,
            );
            let mut resp = serde_json::Map::new();
            resp.insert("ok".to_owned(), serde_json::json!(true));
            resp.insert(
                "id".to_owned(),
                serde_json::json!(format_bot_send_id(None, &bot.id)),
            );
            resp.insert("bot_id".to_owned(), serde_json::json!(bot.id));
            resp.insert("host_node".to_owned(), serde_json::json!(host_label));
            resp.insert("session_id".to_owned(), serde_json::json!(target_sid));
            resp.insert("event_id".to_owned(), serde_json::json!(event_id));
            resp.insert("wake_count".to_owned(), serde_json::json!(bot.wake_count));
            resp.insert("status".to_owned(), serde_json::json!("accepted"));
            resp.insert("mode".to_owned(), serde_json::json!("bot_send"));
            resp.insert("hop".to_owned(), serde_json::json!(next_hop));
            resp.insert(
                "leaf_id_before".to_owned(),
                serde_json::json!(pre.leaf_id),
            );
            if let Some(ref mid) = issued_message_id {
                resp.insert("message_id".to_owned(), serde_json::json!(mid));
            }
            if let Some(it) = effective_intent {
                resp.insert("intent".to_owned(), serde_json::json!(it.as_str()));
            }
            if let Some(ref rt) = reply_to_display {
                resp.insert("reply_to".to_owned(), serde_json::json!(rt));
            }
            report.apply_to_json(&mut resp);
            Json(serde_json::Value::Object(resp)).into_response()
        }
        Ok(Err(msg)) => {
            store.archive_event(&bot.id, &cur_path);
            json_err(StatusCode::BAD_REQUEST, msg)
        }
        Err(err) => {
            store.archive_event(&bot.id, &cur_path);
            json_err(StatusCode::INTERNAL_SERVER_ERROR, err.to_string())
        }
    }
}

/// Local first-class Bot Front Door endpoint (`POST /api/bots/{id}/send`), callable directly
/// locally or cross-node over Hive PQ transport (`/api/nodes/{node}/api/bots/{id}/send`).
pub(super) async fn api_send_bot_local(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(raw_id): Path<String>,
    Query(q): Query<TokenQuery>,
    Json(req): Json<BotSendRequest>,
) -> Response {
    let principal = match resolve_principal(&state, &headers, q.token.as_deref()) {
        Ok(p) => p,
        Err(resp) => return resp,
    };
    deliver_bot_send_in_store(state, BotStore::open_default(), headers, principal, raw_id, req)
        .await
}

/// Cluster-wide logical Bot router (`POST /api/cluster/bots/send`), shared by `anix` MCP `send`
/// and CLI `anix-agent bot send`.
///
/// Accepts `bot:<id>`, `<node>/bot:<id>`, `bot:<node>/<id>`, or bare `<id>` (plus optional
/// `node` override). Local-first; transparently discovers and forwards across online Hive peers;
/// returns `409 Conflict` with explicit disambiguation candidates when multiple remote nodes host
/// the same Bot ID.
pub(super) async fn api_send_bot_cluster(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<TokenQuery>,
    Json(mut req): Json<BotSendRequest>,
) -> Response {
    let principal = match resolve_principal(&state, &headers, q.token.as_deref()) {
        Ok(p) => p,
        Err(resp) => return resp,
    };

    let raw_target = req
        .target
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let Some(raw_target) = raw_target else {
        return json_err(StatusCode::BAD_REQUEST, "`target` bot id is required");
    };

    let (parsed_node, bot_id) = match parse_send_target(&raw_target) {
        Ok(ParsedSendTarget::Bot { node, bot_id }) => (node, bot_id),
        Ok(ParsedSendTarget::Session {
            node,
            session_id: raw_slug,
        }) => {
            if let Some((n, b)) = raw_slug.split_once('/') {
                match validate_bot_id(b) {
                    Ok(valid) => {
                        let norm_node = if n.trim().is_empty() || n.trim().eq_ignore_ascii_case("local")
                        {
                            None
                        } else {
                            Some(n.trim().to_owned())
                        };
                        (node.or(norm_node), valid)
                    }
                    Err(err) => return json_err(StatusCode::BAD_REQUEST, err),
                }
            } else {
                match validate_bot_id(&raw_slug) {
                    Ok(valid) => (node, valid),
                    Err(err) => return json_err(StatusCode::BAD_REQUEST, err),
                }
            }
        }
        Err(err) => return json_err(StatusCode::BAD_REQUEST, err),
    };

    let explicit_node = req
        .node
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("local"))
        .map(str::to_owned)
        .or(parsed_node);

    let local_node_id = state.hive.as_ref().map(|h| h.mesh_shared.node_id.clone());
    let target_is_explicit_local = explicit_node.as_deref().is_some_and(|n| {
        n.eq_ignore_ascii_case("local")
            || local_node_id
                .as_deref()
                .is_some_and(|ln| ln.eq_ignore_ascii_case(n))
    });

    let store = BotStore::open_default();

    let remote_node = if target_is_explicit_local {
        None
    } else if let Some(node) = explicit_node {
        Some(node)
    } else {
        let local_exists = store.spec_path(&bot_id).is_file();
        if local_exists {
            None
        } else if principal.is_admin()
            && let Some(ref hive) = state.hive
        {
            let peers = super::cluster_events::discover_online_remote_workbench_peers(hive);
            let mut hosts = lookup_remote_bot_hosts(hive, &peers, &bot_id).await;
            if hosts.is_empty() && !peers.is_empty() {
                // Force a fresh scan on cache miss so newly created remote bots route immediately.
                hosts = lookup_remote_bot_hosts_fresh(hive, &peers, &bot_id).await;
            }
            match resolve_cluster_bot_route(false, &hosts) {
                ClusterBotRoute::Local => None,
                ClusterBotRoute::Remote(host) => Some(host),
                ClusterBotRoute::NotFound => {
                    return json_err(
                        StatusCode::NOT_FOUND,
                        format!("bot `{bot_id}` not found locally or on any online Hive node"),
                    );
                }
                ClusterBotRoute::Ambiguous(candidates) => {
                    let formatted: Vec<String> = candidates
                        .iter()
                        .map(|n| format_bot_send_id(Some(n), &bot_id))
                        .collect();
                    let example_slash = &formatted[0];
                    let example_bot = format!("bot:{}/{bot_id}", candidates[0]);
                    return (
                        StatusCode::CONFLICT,
                        Json(serde_json::json!({
                            "ok": false,
                            "ambiguous": true,
                            "bot_id": bot_id,
                            "candidates": formatted,
                            "error": format!(
                                "ambiguous bot `{bot_id}` exists on multiple Hive nodes ({}); specify a host explicitly as `{example_slash}` or `{example_bot}` (or pass `--node <node>`)",
                                candidates.join(", ")
                            ),
                        })),
                    )
                        .into_response();
                }
            }
        } else {
            return json_err(
                StatusCode::NOT_FOUND,
                format!("bot `{bot_id}` not found"),
            );
        }
    };

    let Some(remote_node_id) = remote_node else {
        return deliver_bot_send_in_store(state, store, headers, principal, bot_id, req).await;
    };

    if !principal.is_admin() {
        return json_err(
            StatusCode::FORBIDDEN,
            "administrator permission required to route bot messages across Hive nodes",
        );
    }
    let Some(ref hive) = state.hive else {
        return json_err(
            StatusCode::BAD_REQUEST,
            format!("Hive is disabled; cannot reach remote node `{remote_node_id}`"),
        );
    };

    // Qualify local sender provenance before crossing nodes so target Bot gets a routable `reply_to`.
    let qualified_from = qualify_local_sender_bot_or_session(
        &store,
        req.from_session.as_deref(),
        local_node_id.as_deref(),
        true,
    );
    req.from_session = qualified_from;

    let is_async_send = req.wait_s.unwrap_or(0) == 0;
    let stable_message_id = req
        .message_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| {
            let raw = uuid::Uuid::new_v4().simple().to_string();
            format!("pm_{}", &raw[..12])
        });
    let stable_dedup_key = req
        .dedup_key
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| format!("bot-send:{stable_message_id}"));

    let forward_payload = serde_json::json!({
        "text": req.text,
        "from_session": req.from_session,
        "hop": req.hop,
        "intent": req.intent.map(|i| i.as_str()),
        "message_id": stable_message_id,
        "dedup_key": stable_dedup_key,
        "in_reply_to": req.in_reply_to,
        "delivery": req.delivery.map(|d| match d {
            PromptDelivery::Steer => "steer",
            PromptDelivery::Queue => "queue",
        }),
        "wait_s": req.wait_s,
        "source": req.source,
    });
    let body_bytes = serde_json::to_vec(&forward_payload).unwrap_or_default();
    let mut fwd_hdrs = HeaderMap::new();
    fwd_hdrs.insert(
        axum::http::header::CONTENT_TYPE,
        axum::http::HeaderValue::from_static("application/json"),
    );
    let timeout = Duration::from_secs(req.wait_s.unwrap_or(0).clamp(0, 1800).saturating_add(35));
    let remote_path = format!("api/bots/{bot_id}/send");

    let build_outbox_extra = || {
        let mut extra = serde_json::Map::new();
        extra.insert(
            "id".to_owned(),
            serde_json::json!(format_bot_send_id(Some(&remote_node_id), &bot_id)),
        );
        extra.insert("bot_id".to_owned(), serde_json::json!(bot_id));
        extra.insert("node".to_owned(), serde_json::json!(remote_node_id));
        extra.insert("host_node".to_owned(), serde_json::json!(remote_node_id));
        extra.insert("mode".to_owned(), serde_json::json!("bot_send"));
        extra
    };

    match super::call_remote_node_http(
        hive,
        &remote_node_id,
        "POST",
        &remote_path,
        &fwd_hdrs,
        &body_bytes,
        true,
        timeout,
        4 * 1024 * 1024,
    )
    .await
    {
        Ok((status, _, resp_body)) => {
            if is_async_send
                && super::classify_remote_send_status(status, &resp_body)
                    == super::RemoteSendOutcome::TransientFailure
            {
                return super::enqueue_remote_send_outbox(
                    &state,
                    &remote_node_id,
                    &remote_path,
                    &stable_message_id,
                    body_bytes,
                    vec![("content-type".to_owned(), "application/json".to_owned())],
                    true,
                    format!("HTTP {}", status.as_u16()),
                    Some(build_outbox_extra()),
                );
            }
            if let Ok(mut val) = serde_json::from_slice::<serde_json::Value>(&resp_body) {
                if let Some(obj) = val.as_object_mut() {
                    obj.insert("node".to_owned(), serde_json::json!(remote_node_id));
                    obj.insert("host_node".to_owned(), serde_json::json!(remote_node_id));
                    obj.insert("bot_id".to_owned(), serde_json::json!(bot_id));
                    if status.is_success() {
                        obj.insert(
                            "id".to_owned(),
                            serde_json::json!(format_bot_send_id(Some(&remote_node_id), &bot_id)),
                        );
                    }
                }
                return (status, Json(val)).into_response();
            }
            (
                status,
                [(axum::http::header::CONTENT_TYPE, "application/json")],
                resp_body,
            )
                .into_response()
        }
        Err(err) if is_async_send && super::is_transient_remote_send_error(&err) => {
            super::enqueue_remote_send_outbox(
                &state,
                &remote_node_id,
                &remote_path,
                &stable_message_id,
                body_bytes,
                vec![("content-type".to_owned(), "application/json".to_owned())],
                true,
                err,
                Some(build_outbox_extra()),
            )
        }
        Err(err) => json_err(
            StatusCode::BAD_GATEWAY,
            format!("failed forwarding bot send to `{remote_node_id}/bot:{bot_id}`: {err}"),
        ),
    }
}

#[derive(Debug, Default, Deserialize)]
pub(super) struct BotBindingPatch {
    #[serde(default)]
    acp_profile: Option<String>,
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    provider: Option<String>,
    #[serde(default)]
    effort: Option<String>,
    #[serde(default)]
    cwd: Option<String>,
    #[serde(default)]
    policy: Option<String>,
    #[serde(default)]
    acp_mode: Option<String>,
    #[serde(default)]
    session_mode: Option<String>,
    #[serde(default)]
    idle_sleep_secs: Option<u64>,
    #[serde(default)]
    muted_in_sidebar: Option<bool>,
    #[serde(default)]
    auto_resume: Option<bool>,
}

fn apply_binding_patch(binding: &mut BotBindingSpec, patch: BotBindingPatch) -> Result<(), String> {
    if let Some(v) = patch.acp_profile {
        let t = v.trim();
        binding.acp_profile = if t.is_empty() { None } else { Some(t.to_owned()) };
    }
    if let Some(v) = patch.model {
        let t = v.trim();
        binding.model = if t.is_empty() { None } else { Some(t.to_owned()) };
    }
    if let Some(v) = patch.provider {
        let t = v.trim();
        binding.provider = if t.is_empty() { None } else { Some(t.to_owned()) };
    }
    if let Some(v) = patch.effort {
        let t = v.trim();
        binding.effort = if t.is_empty() { None } else { Some(t.to_owned()) };
    }
    if let Some(v) = patch.cwd {
        let t = v.trim();
        binding.cwd = if t.is_empty() {
            None
        } else {
            Some(PathBuf::from(t))
        };
    }
    if let Some(v) = patch.policy {
        let t = v.trim();
        if !t.is_empty() {
            binding.policy = ApprovalPolicy::parse_str(t)?;
        }
    }
    if let Some(v) = patch.acp_mode {
        let t = v.trim();
        binding.acp_mode = if t.is_empty() { None } else { Some(t.to_owned()) };
    }
    if let Some(v) = patch.session_mode {
        let t = v.trim();
        if !t.is_empty() {
            binding.session_mode = BotSessionMode::parse_str(t)?;
        }
    }
    if let Some(secs) = patch.idle_sleep_secs {
        binding.idle_sleep_secs = secs;
    }
    if let Some(muted) = patch.muted_in_sidebar {
        binding.muted_in_sidebar = muted;
    }
    if let Some(ar) = patch.auto_resume {
        binding.auto_resume = Some(ar);
    }
    Ok(())
}

#[derive(Debug, Deserialize)]
pub(super) struct CreateBotRequest {
    id: String,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    description: String,
    #[serde(default)]
    instructions: String,
    #[serde(default)]
    enabled: Option<bool>,
    #[serde(default)]
    export: Option<String>,
    #[serde(default)]
    skills: Vec<BotSkillSpec>,
    #[serde(default)]
    tags: Vec<String>,
    #[serde(default)]
    approvers: Vec<String>,
    #[serde(default)]
    allowed_members: Vec<String>,
    #[serde(default)]
    binding: Option<BotBindingPatch>,
    #[serde(default)]
    effort: Option<String>,
    #[serde(default)]
    acp_mode: Option<String>,
    #[serde(default)]
    inbound_filters: Vec<String>,
    #[serde(default)]
    outbound_filters: Vec<String>,
    #[serde(default)]
    memory: Option<String>,
}

/// Create a new first-class Always-On Bot (`POST /api/bots`).
pub(super) async fn api_create_bot(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<TokenQuery>,
    Json(req): Json<CreateBotRequest>,
) -> Response {
    let principal = match resolve_principal(&state, &headers, q.token.as_deref()) {
        Ok(p) => p,
        Err(resp) => return resp,
    };
    if let Err(resp) = require_admin(&principal, "create bots") {
        return resp;
    }
    let clean_id = match validate_bot_id(&req.id) {
        Ok(id) => id,
        Err(err) => return json_err(StatusCode::BAD_REQUEST, err),
    };
    let store = BotStore::open_default();
    if store.spec_path(&clean_id).is_file() {
        return json_err(
            StatusCode::CONFLICT,
            format!("bot `{clean_id}` already exists"),
        );
    }
    let mut spec = match BotSpec::new(&clean_id, req.name.unwrap_or_else(|| clean_id.clone())) {
        Ok(s) => s,
        Err(err) => return json_err(StatusCode::BAD_REQUEST, err),
    };
    spec.description = req.description.trim().to_owned();
    spec.instructions = req.instructions.trim().to_owned();
    if let Some(en) = req.enabled {
        spec.enabled = en;
    }
    if let Some(ref exp) = req.export
        && !exp.trim().is_empty()
    {
        match BotExportScope::parse_str(exp) {
            Ok(scope) => spec.export = scope,
            Err(err) => return json_err(StatusCode::BAD_REQUEST, err),
        }
    }
    spec.skills = req.skills;
    spec.tags = req
        .tags
        .into_iter()
        .map(|t| t.trim().to_owned())
        .filter(|t| !t.is_empty())
        .collect();
    spec.approvers = normalize_principal_rules(req.approvers);
    spec.allowed_members = normalize_principal_rules(req.allowed_members);
    spec.inbound_filters = req.inbound_filters;
    spec.outbound_filters = req.outbound_filters;
    if let Some(patch) = req.binding
        && let Err(err) = apply_binding_patch(&mut spec.binding, patch)
    {
        return json_err(StatusCode::BAD_REQUEST, err);
    }
    if spec.binding.effort.is_none()
        && let Some(ref eff) = req.effort
        && !eff.trim().is_empty()
    {
        spec.binding.effort = Some(eff.trim().to_owned());
    }
    if spec.binding.acp_mode.is_none()
        && let Some(ref mode) = req.acp_mode
        && !mode.trim().is_empty()
    {
        spec.binding.acp_mode = Some(mode.trim().to_owned());
    }

    if let Err(err) = store.save(&spec) {
        return json_err(StatusCode::INTERNAL_SERVER_ERROR, err);
    }
    if let Some(mem) = req.memory {
        let _ = store.write_memory(&clean_id, &mem);
    }
    notify_bots_activity(&state);
    let cfg = load_workflows_config(&default_triggers_config_path()).unwrap_or_default();
    (
        StatusCode::CREATED,
        Json(compute_bot_runtime_state(&state, &spec, &store, &cfg, &principal)),
    )
        .into_response()
}

#[derive(Debug, Default, Deserialize)]
pub(super) struct GetBotQuery {
    #[serde(default)]
    pub(super) token: Option<String>,
    /// When `false` (`?include_messages=0`), omit the 200-entry `messages` array to shrink
    /// WebUI detail refreshes by ~90% (chat history is served directly via `view=bot_pure`).
    #[serde(default, deserialize_with = "super::deserialize_opt_bool_lenient")]
    pub(super) include_messages: Option<bool>,
}

/// Inspect one bot with its `MEMORY.md`, pending timers, attached triggers, and A2A `AgentCard`.
pub(super) async fn api_get_bot(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(raw_id): Path<String>,
    Query(q): Query<GetBotQuery>,
) -> Response {
    let principal = match resolve_principal(&state, &headers, q.token.as_deref()) {
        Ok(p) => p,
        Err(resp) => return resp,
    };
    let store = BotStore::open_default();
    let clean_id = match validate_bot_id(&raw_id) {
        Ok(id) => id,
        Err(err) => return json_err(StatusCode::BAD_REQUEST, err),
    };
    let bot = match store.load(&clean_id) {
        Ok(b) if can_view_bot(&principal, &b) => b,
        Err(err) if principal.is_admin() && store.spec_path(&clean_id).is_file() => {
            return json_err(StatusCode::UNPROCESSABLE_ENTITY, err);
        }
        _ => return json_err(StatusCode::NOT_FOUND, format!("bot `{clean_id}` not found")),
    };
    let cfg = load_workflows_config(&default_triggers_config_path()).unwrap_or_default();
    let triggers: Vec<serde_json::Value> = cfg
        .workflows
        .iter()
        .filter(|(_, e)| e.bot_id().is_some_and(|bid| bid == bot.id))
        .map(|(name, e)| format_unified_trigger_redacted(name, e))
        .collect();
    let timers = store.list_timers(&bot.id);
    let approver = can_approve_bot(&principal, &bot);
    let requests: Vec<serde_json::Value> = store
        .list_requests(&bot.id, false)
        .iter()
        .map(|r| annotate_bot_request_json(r, approver))
        .collect();
    let memory = if can_access_bot_session(&principal, &bot) {
        store.read_memory(&bot.id)
    } else {
        String::new()
    };
    let goals = store.list_goals(&bot.id, false);
    let include_messages = q.include_messages.unwrap_or(true);
    let messages = if include_messages && can_access_bot_session(&principal, &bot) {
        store.list_messages(&bot.id, 200)
    } else {
        Vec::new()
    };
    let node_id = state.hive.as_ref().map(|h| h.mesh_shared.node_id.as_str());
    let agent_card = bot.to_a2a_agent_card(None, node_id);
    let dream_status = super::bot_dream_runner::build_bot_dream_status_json(&state, &store, &bot);
    let mut summary = compute_bot_runtime_state(&state, &bot, &store, &cfg, &principal);
    if let Some(obj) = summary.as_object_mut() {
        obj.insert("memory".to_owned(), serde_json::json!(memory));
        obj.insert("goals".to_owned(), serde_json::json!(goals));
        obj.insert("messages".to_owned(), serde_json::json!(messages));
        obj.insert("timers".to_owned(), serde_json::json!(timers));
        obj.insert("requests".to_owned(), serde_json::json!(requests));
        obj.insert("triggers".to_owned(), serde_json::json!(triggers));
        obj.insert("agent_card".to_owned(), agent_card);
        obj.insert("dream_status".to_owned(), dream_status);
    }
    Json(summary).into_response()
}

#[derive(Debug, Default, Deserialize)]
pub(super) struct UpdateBotRequest {
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    instructions: Option<String>,
    #[serde(default)]
    enabled: Option<bool>,
    #[serde(default)]
    export: Option<String>,
    #[serde(default)]
    skills: Option<Vec<BotSkillSpec>>,
    #[serde(default)]
    tags: Option<Vec<String>>,
    #[serde(default)]
    approvers: Option<Vec<String>>,
    #[serde(default)]
    allowed_members: Option<Vec<String>>,
    #[serde(default)]
    binding: Option<BotBindingPatch>,
    #[serde(default)]
    effort: Option<String>,
    #[serde(default)]
    acp_mode: Option<String>,
    #[serde(default)]
    inbound_filters: Option<Vec<String>>,
    #[serde(default)]
    outbound_filters: Option<Vec<String>>,
}

/// Update an existing Always-On Bot (`PUT /api/bots/{id}`).
pub(super) async fn api_update_bot(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(raw_id): Path<String>,
    Query(q): Query<TokenQuery>,
    Json(req): Json<UpdateBotRequest>,
) -> Response {
    let principal = match resolve_principal(&state, &headers, q.token.as_deref()) {
        Ok(p) => p,
        Err(resp) => return resp,
    };
    if let Err(resp) = require_admin(&principal, "update bots") {
        return resp;
    }
    let store = BotStore::open_default();
    let mut spec = match store.load(&raw_id) {
        Ok(b) => b,
        Err(err) => return json_err(StatusCode::NOT_FOUND, err),
    };
    if let Some(name) = req.name
        && !name.trim().is_empty()
    {
        spec.name = name.trim().to_owned();
    }
    if let Some(desc) = req.description {
        spec.description = desc.trim().to_owned();
    }
    if let Some(instr) = req.instructions {
        spec.instructions = instr.trim().to_owned();
    }
    if let Some(en) = req.enabled {
        spec.enabled = en;
    }
    if let Some(ref exp) = req.export
        && !exp.trim().is_empty()
    {
        match BotExportScope::parse_str(exp) {
            Ok(scope) => spec.export = scope,
            Err(err) => return json_err(StatusCode::BAD_REQUEST, err),
        }
    }
    if let Some(skills) = req.skills {
        spec.skills = skills;
    }
    if let Some(tags) = req.tags {
        spec.tags = tags
            .into_iter()
            .map(|t| t.trim().to_owned())
            .filter(|t| !t.is_empty())
            .collect();
    }
    if let Some(approvers) = req.approvers {
        spec.approvers = normalize_principal_rules(approvers);
    }
    if let Some(allowed_members) = req.allowed_members {
        spec.allowed_members = normalize_principal_rules(allowed_members);
    }
    if let Some(in_f) = req.inbound_filters {
        spec.inbound_filters = in_f;
    }
    if let Some(out_f) = req.outbound_filters {
        spec.outbound_filters = out_f;
    }
    if let Some(patch) = req.binding
        && let Err(err) = apply_binding_patch(&mut spec.binding, patch)
    {
        return json_err(StatusCode::BAD_REQUEST, err);
    }
    if spec.binding.effort.is_none()
        && let Some(ref eff) = req.effort
        && !eff.trim().is_empty()
    {
        spec.binding.effort = Some(eff.trim().to_owned());
    }
    if spec.binding.acp_mode.is_none()
        && let Some(ref mode) = req.acp_mode
        && !mode.trim().is_empty()
    {
        spec.binding.acp_mode = Some(mode.trim().to_owned());
    }
    if let Err(err) = store.save(&spec) {
        return json_err(StatusCode::INTERNAL_SERVER_ERROR, err);
    }
    notify_bots_activity(&state);
    let cfg = load_workflows_config(&default_triggers_config_path()).unwrap_or_default();
    Json(compute_bot_runtime_state(&state, &spec, &store, &cfg, &principal)).into_response()
}

#[derive(Debug, Deserialize)]
pub(super) struct DeleteBotQuery {
    #[serde(default)]
    token: Option<String>,
    #[serde(default, deserialize_with = "super::deserialize_opt_bool_lenient")]
    delete_triggers: Option<bool>,
}

/// Delete an Always-On Bot (`DELETE /api/bots/{id}`).
pub(super) async fn api_delete_bot(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(raw_id): Path<String>,
    Query(q): Query<DeleteBotQuery>,
) -> Response {
    let principal = match resolve_principal(&state, &headers, q.token.as_deref()) {
        Ok(p) => p,
        Err(resp) => return resp,
    };
    if let Err(resp) = require_admin(&principal, "delete bots") {
        return resp;
    }
    let clean_id = match validate_bot_id(&raw_id) {
        Ok(id) => id,
        Err(err) => return json_err(StatusCode::BAD_REQUEST, err),
    };
    let store = BotStore::open_default();
    match store.delete(&clean_id) {
        Ok(true) => {
            if q.delete_triggers.unwrap_or(true) {
                let cfg_path = default_triggers_config_path();
                if let Ok(mut cfg) = load_workflows_config(&cfg_path) {
                    let before = cfg.workflows.len();
                    cfg.workflows
                        .retain(|_, e| e.bot_id().is_none_or(|bid| bid != clean_id));
                    if cfg.workflows.len() != before {
                        let _ = save_workflows_config(&cfg_path, &cfg);
                    }
                }
            }
            notify_bots_activity(&state);
            Json(serde_json::json!({ "ok": true, "id": clean_id, "deleted": true })).into_response()
        }
        Ok(false) => json_err(StatusCode::NOT_FOUND, format!("bot `{clean_id}` not found")),
        Err(err) => json_err(StatusCode::INTERNAL_SERVER_ERROR, err),
    }
}

/// Export standard A2A `AgentCard` JSON for a bot (`GET /api/bots/{id}/card`).
pub(super) async fn api_get_bot_card(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(raw_id): Path<String>,
    Query(q): Query<TokenQuery>,
) -> Response {
    let principal = match resolve_principal(&state, &headers, q.token.as_deref()) {
        Ok(p) => p,
        Err(resp) => return resp,
    };
    let store = BotStore::open_default();
    let clean_id = match validate_bot_id(&raw_id) {
        Ok(id) => id,
        Err(err) => return json_err(StatusCode::BAD_REQUEST, err),
    };
    let bot = match store.load(&clean_id) {
        Ok(b) if can_view_bot(&principal, &b) => b,
        Err(err) if principal.is_admin() && store.spec_path(&clean_id).is_file() => {
            return json_err(StatusCode::UNPROCESSABLE_ENTITY, err);
        }
        _ => return json_err(StatusCode::NOT_FOUND, format!("bot `{clean_id}` not found")),
    };
    let node_id = state.hive.as_ref().map(|h| h.mesh_shared.node_id.as_str());
    Json(bot.to_a2a_agent_card(None, node_id)).into_response()
}

#[derive(Debug, Deserialize)]
pub(super) struct UpdateBotMemoryRequest {
    content: String,
}

/// Update a bot's persistent `MEMORY.md` (`PUT /api/bots/{id}/memory`).
pub(super) async fn api_put_bot_memory(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(raw_id): Path<String>,
    Query(q): Query<TokenQuery>,
    Json(req): Json<UpdateBotMemoryRequest>,
) -> Response {
    let principal = match resolve_principal(&state, &headers, q.token.as_deref()) {
        Ok(p) => p,
        Err(resp) => return resp,
    };
    if let Err(resp) = require_admin(&principal, "edit bot memory") {
        return resp;
    }
    let store = BotStore::open_default();
    let bot = match store.load(&raw_id) {
        Ok(b) => b,
        Err(err) => return json_err(StatusCode::NOT_FOUND, err),
    };
    if let Err(err) = store.write_memory(&bot.id, &req.content) {
        return json_err(StatusCode::INTERNAL_SERVER_ERROR, err);
    }
    Json(serde_json::json!({
        "ok": true,
        "id": bot.id,
        "bytes": req.content.len(),
    }))
    .into_response()
}

#[derive(Debug, Deserialize)]
pub(super) struct WakeBotRequest {
    prompt: String,
    #[serde(default)]
    delay_secs: Option<u64>,
    #[serde(default)]
    fire_at_unix: Option<i64>,
    #[serde(default)]
    source: Option<String>,
    #[serde(default)]
    payload: Option<serde_json::Value>,
    #[serde(default)]
    dedup_key: Option<String>,
    #[serde(default)]
    trust: Option<String>,
}

/// Ensure a bot's persistent chat session exists (`POST /api/bots/{id}/session`) so WebUI
/// can open a live Grok-style chat window immediately even before the bot's first wakeup.
pub(super) async fn api_ensure_bot_session(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(raw_id): Path<String>,
    Query(q): Query<TokenQuery>,
) -> Response {
    let principal = match resolve_principal(&state, &headers, q.token.as_deref()) {
        Ok(p) => p,
        Err(resp) => return resp,
    };
    let store = BotStore::open_default();
    let mut bot = match store.load(&raw_id) {
        Ok(b) if can_access_bot_session(&principal, &b) => b,
        _ => return json_err(StatusCode::NOT_FOUND, format!("bot `{raw_id}` not found")),
    };
    let state_clone = state.clone();
    let store_clone = store.clone();
    let res = tokio::task::spawn_blocking(move || {
        let sid = ensure_or_create_bot_session(&state_clone, &store_clone, &mut bot)?;
        Ok::<(String, BotSpec), String>((sid, bot))
    })
    .await;
    match res {
        Ok(Ok((sid, updated_bot))) => Json(serde_json::json!({
            "ok": true,
            "session_id": sid,
            "bot": updated_bot,
        }))
        .into_response(),
        Ok(Err(err)) => json_err(StatusCode::INTERNAL_SERVER_ERROR, err),
        Err(err) => json_err(StatusCode::INTERNAL_SERVER_ERROR, err.to_string()),
    }
}

/// Wake a bot immediately (`inbox/new/`) or schedule a future self-timer (`inbox/scheduled/`).
pub(super) async fn api_wake_bot(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(raw_id): Path<String>,
    Query(q): Query<TokenQuery>,
    Json(req): Json<WakeBotRequest>,
) -> Response {
    let principal = match resolve_principal(&state, &headers, q.token.as_deref()) {
        Ok(p) => p,
        Err(resp) => return resp,
    };
    let store = BotStore::open_default();
    let clean_id = match validate_bot_id(&raw_id) {
        Ok(id) => id,
        Err(err) => return json_err(StatusCode::BAD_REQUEST, err),
    };
    let bot = match store.load(&clean_id) {
        Ok(b) if can_view_bot(&principal, &b) => b,
        Err(err) if principal.is_admin() && store.spec_path(&clean_id).is_file() => {
            return json_err(StatusCode::UNPROCESSABLE_ENTITY, err);
        }
        _ => return json_err(StatusCode::NOT_FOUND, format!("bot `{clean_id}` not found")),
    };
    if req.prompt.trim().is_empty() {
        return json_err(StatusCode::BAD_REQUEST, "prompt must not be empty");
    }

    let now = now_unix_secs();
    let fire_at = match (req.fire_at_unix, req.delay_secs) {
        (Some(ts), _) if ts > now => Some(ts),
        (None, Some(delay)) if delay > 0 => Some(now.saturating_add(delay as i64)),
        _ => None,
    };
    let kind = if fire_at.is_some() {
        BotEventKind::Timer
    } else {
        BotEventKind::Human
    };
    let trust = match req
        .trust
        .as_deref()
        .map(|s| s.trim().to_ascii_lowercase())
        .as_deref()
    {
        Some("system") => BotEventTrust::System,
        Some("untrusted") => BotEventTrust::Untrusted,
        _ => BotEventTrust::Owner,
    };
    let source = req
        .source
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("api:wake")
        .to_owned();

    let mut env = BotEnvelope::new(bot.id.clone(), kind, trust, source, req.prompt.trim());
    env.fire_at_unix = fire_at;
    env.payload = req.payload;
    env.dedup_key = req.dedup_key;

    if fire_at.is_none() && (trust == BotEventTrust::Owner || kind == BotEventKind::Human) {
        super::bot_dream_runner::preempt_bot_dream(&state, &bot.id);
    }

    match store.enqueue_event(&env) {
        Ok(enqueued) => {
            if enqueued && fire_at.is_none() {
                bot_supervisor_notify().notify_one();
            }
            let status = if !enqueued {
                StatusCode::OK
            } else {
                StatusCode::ACCEPTED
            };
            (
                status,
                Json(serde_json::json!({
                    "ok": true,
                    "bot_id": bot.id,
                    "event_id": env.id,
                    "scheduled": fire_at.is_some(),
                    "fire_at_unix": fire_at,
                    "enqueued": enqueued,
                    "deduplicated": !enqueued,
                })),
            )
                .into_response()
        }
        Err(err) => json_err(StatusCode::INTERNAL_SERVER_ERROR, err),
    }
}

/// List pending self-scheduled timers for a bot (`GET /api/bots/{id}/timers`).
pub(super) async fn api_list_bot_timers(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(raw_id): Path<String>,
    Query(q): Query<TokenQuery>,
) -> Response {
    let principal = match resolve_principal(&state, &headers, q.token.as_deref()) {
        Ok(p) => p,
        Err(resp) => return resp,
    };
    let store = BotStore::open_default();
    let clean_id = match validate_bot_id(&raw_id) {
        Ok(id) => id,
        Err(err) => return json_err(StatusCode::BAD_REQUEST, err),
    };
    let bot = match store.load(&clean_id) {
        Ok(b) if can_view_bot(&principal, &b) => b,
        Err(err) if principal.is_admin() && store.spec_path(&clean_id).is_file() => {
            return json_err(StatusCode::UNPROCESSABLE_ENTITY, err);
        }
        _ => return json_err(StatusCode::NOT_FOUND, format!("bot `{clean_id}` not found")),
    };
    Json(serde_json::json!({
        "bot_id": bot.id,
        "timers": store.list_timers(&bot.id),
    }))
    .into_response()
}

#[derive(Debug, Deserialize)]
pub(super) struct CreateBotTimerRequest {
    #[serde(default)]
    fire_at_unix: Option<i64>,
    #[serde(default)]
    delay_secs: Option<u64>,
    #[serde(default)]
    prompt: Option<String>,
    #[serde(default)]
    source: Option<String>,
    #[serde(default)]
    action: Option<BotTimerAction>,
    #[serde(default)]
    goal_id: Option<String>,
}

/// Schedule a one-shot timer (`Wake`, `Say`, or `SayFile`) for a bot (`POST /api/bots/{id}/timers`)
/// and immediately ring `bot_supervisor_notify()` for `<100ms` wakeup precision.
pub(super) async fn api_create_bot_timer(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(raw_id): Path<String>,
    Query(q): Query<TokenQuery>,
    Json(req): Json<CreateBotTimerRequest>,
) -> Response {
    let principal = match resolve_principal(&state, &headers, q.token.as_deref()) {
        Ok(p) => p,
        Err(resp) => return resp,
    };
    if let Err(resp) = require_admin(&principal, "schedule bot timers") {
        return resp;
    }
    let store = BotStore::open_default();
    let clean_id = match validate_bot_id(&raw_id) {
        Ok(id) => id,
        Err(err) => return json_err(StatusCode::BAD_REQUEST, err),
    };
    let bot = match store.load(&clean_id) {
        Ok(b) => b,
        Err(err) if store.spec_path(&clean_id).is_file() => {
            return json_err(StatusCode::UNPROCESSABLE_ENTITY, err);
        }
        Err(_) => return json_err(StatusCode::NOT_FOUND, format!("bot `{clean_id}` not found")),
    };

    let now = now_unix_secs();
    let fire_at_unix = match (req.fire_at_unix, req.delay_secs) {
        (Some(ts), _) => ts,
        (None, Some(delay)) if delay > 0 => now.saturating_add(delay as i64),
        _ => {
            return json_err(
                StatusCode::BAD_REQUEST,
                "specify `fire_at_unix` or positive `delay_secs`",
            );
        }
    };

    let action = req.action.unwrap_or(BotTimerAction::Wake);
    let prompt = match &action {
        BotTimerAction::Wake => {
            let p = req.prompt.unwrap_or_default();
            if p.trim().is_empty() {
                return json_err(StatusCode::BAD_REQUEST, "timer `prompt` must not be empty");
            }
            p
        }
        BotTimerAction::Say { text, .. } => {
            if text.trim().is_empty() {
                return json_err(StatusCode::BAD_REQUEST, "say timer `text` must not be empty");
            }
            req.prompt
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| text.clone())
        }
        BotTimerAction::SayFile { path, .. } => {
            if path.trim().is_empty() {
                return json_err(
                    StatusCode::BAD_REQUEST,
                    "say_file timer `path` must not be empty",
                );
            }
            req.prompt
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| format!("[say-file] {}", path.trim()))
        }
    };

    let source = req
        .source
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("api:timer")
        .to_owned();

    match store.schedule_timer_with_action_and_goal(
        &bot.id,
        fire_at_unix,
        prompt,
        source,
        action,
        req.goal_id,
    ) {
        Ok(env) => {
            bot_supervisor_notify().notify_one();
            notify_bots_activity(&state);
            (
                StatusCode::CREATED,
                Json(serde_json::json!({
                    "ok": true,
                    "bot_id": bot.id,
                    "timer": env,
                })),
            )
                .into_response()
        }
        Err(err) => json_err(StatusCode::BAD_REQUEST, err),
    }
}

/// Cancel a pending self-scheduled timer (`DELETE /api/bots/{id}/timers/{timer_id}`).
pub(super) async fn api_cancel_bot_timer(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((raw_id, timer_id)): Path<(String, String)>,
    Query(q): Query<TokenQuery>,
) -> Response {
    let principal = match resolve_principal(&state, &headers, q.token.as_deref()) {
        Ok(p) => p,
        Err(resp) => return resp,
    };
    if let Err(resp) = require_admin(&principal, "cancel bot timers") {
        return resp;
    }
    let store = BotStore::open_default();
    let bot = match store.load(&raw_id) {
        Ok(b) => b,
        Err(err) => return json_err(StatusCode::NOT_FOUND, err),
    };
    match store.cancel_timer(&bot.id, &timer_id) {
        Ok(true) => Json(serde_json::json!({
            "ok": true,
            "bot_id": bot.id,
            "timer_id": timer_id,
            "cancelled": true,
        }))
        .into_response(),
        Ok(false) => json_err(
            StatusCode::NOT_FOUND,
            format!("timer `{timer_id}` not found for bot `{}`", bot.id),
        ),
        Err(err) => json_err(StatusCode::INTERNAL_SERVER_ERROR, err),
    }
}

#[derive(Debug, Deserialize)]
pub(super) struct BotOutboxRequest {
    #[serde(default)]
    title: String,
    body: String,
    #[serde(default)]
    level: Option<String>,
    #[serde(default)]
    severity: Option<String>,
}

/// Attention-graded Bot Outbox (`POST /api/bots/{id}/outbox`): emits a `digest` / `ambient` /
/// `interrupt` notification through `outbound_filters` into the host Notification Inbox & SSE bus.
pub(super) async fn api_bot_outbox(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(raw_id): Path<String>,
    Query(q): Query<TokenQuery>,
    Json(req): Json<BotOutboxRequest>,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers, q.token.as_deref()) {
        return resp;
    }
    let store = BotStore::open_default();
    let bot = match store.load(&raw_id) {
        Ok(b) => b,
        Err(err) => return json_err(StatusCode::NOT_FOUND, err),
    };
    let level = normalize_outbox_level(req.level.as_deref().unwrap_or("ambient")).to_owned();
    let severity = req
        .severity
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(match level.as_str() {
            "interrupt" => "warn",
            _ => "info",
        })
        .to_owned();
    let title = if req.title.trim().is_empty() {
        format!("[{}] {}", bot.name, req.body.lines().next().unwrap_or("Update"))
            .chars()
            .take(80)
            .collect()
    } else {
        req.title.trim().to_owned()
    };

    let raw_payload = NotifyPayload {
        title,
        body: req.body.trim().to_owned(),
        severity,
        level,
        bot_id: Some(bot.id.clone()),
        request_id: None,
    };
    let payload = match apply_outbound_filters(&bot, raw_payload) {
        Ok(p) => p,
        Err(reason) => return json_err(StatusCode::FORBIDDEN, reason),
    };

    let stored = push_bot_notification(&state, payload);

    (
        StatusCode::CREATED,
        Json(serde_json::json!({
            "ok": true,
            "bot_id": bot.id,
            "notification": stored,
        })),
    )
        .into_response()
}

#[derive(Debug, Deserialize)]
pub(super) struct ListBotRequestsQuery {
    #[serde(default)]
    token: Option<String>,
    #[serde(default, deserialize_with = "super::deserialize_opt_bool_lenient")]
    pending_only: Option<bool>,
}

/// List asynchronous requests across all visible bots on this node (`GET /api/bot-requests`).
pub(super) async fn api_list_all_bot_requests(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<ListBotRequestsQuery>,
) -> Response {
    let principal = match resolve_principal(&state, &headers, q.token.as_deref()) {
        Ok(p) => p,
        Err(resp) => return resp,
    };
    let pending_only = q.pending_only.unwrap_or(true);
    let store = BotStore::open_default();
    let mut pairs: Vec<(BotRequest, bool)> = Vec::new();
    for bot in store.list() {
        if !can_view_bot(&principal, &bot) {
            continue;
        }
        let approver = can_approve_bot(&principal, &bot);
        for req in store.list_requests(&bot.id, pending_only) {
            pairs.push((req, approver));
        }
    }
    pairs.sort_by(|(a, _), (b, _)| {
        b.created_at_unix
            .cmp(&a.created_at_unix)
            .then_with(|| b.id.cmp(&a.id))
    });
    let all: Vec<serde_json::Value> = pairs
        .iter()
        .map(|(req, ok)| annotate_bot_request_json(req, *ok))
        .collect();
    Json(serde_json::json!({ "requests": all })).into_response()
}

/// List asynchronous requests for a single bot (`GET /api/bots/{id}/requests`).
pub(super) async fn api_list_bot_requests(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(raw_id): Path<String>,
    Query(q): Query<ListBotRequestsQuery>,
) -> Response {
    let principal = match resolve_principal(&state, &headers, q.token.as_deref()) {
        Ok(p) => p,
        Err(resp) => return resp,
    };
    let store = BotStore::open_default();
    let clean_id = match validate_bot_id(&raw_id) {
        Ok(id) => id,
        Err(err) => return json_err(StatusCode::BAD_REQUEST, err),
    };
    let bot = match store.load(&clean_id) {
        Ok(b) if can_view_bot(&principal, &b) => b,
        Err(err) if principal.is_admin() && store.spec_path(&clean_id).is_file() => {
            return json_err(StatusCode::UNPROCESSABLE_ENTITY, err);
        }
        _ => return json_err(StatusCode::NOT_FOUND, format!("bot `{clean_id}` not found")),
    };
    let pending_only = q.pending_only.unwrap_or(false);
    let approver = can_approve_bot(&principal, &bot);
    let requests: Vec<serde_json::Value> = store
        .list_requests(&bot.id, pending_only)
        .iter()
        .map(|r| annotate_bot_request_json(r, approver))
        .collect();
    Json(serde_json::json!({
        "bot_id": bot.id,
        "can_approve": approver,
        "requests": requests,
    }))
    .into_response()
}

#[derive(Debug, Deserialize)]
pub(super) struct CreateBotRequestBody {
    #[serde(default)]
    kind: Option<String>,
    title: String,
    #[serde(default)]
    prompt: String,
    #[serde(default)]
    choices: Vec<String>,
    #[serde(default)]
    cmd: Option<String>,
    #[serde(default)]
    cwd: Option<String>,
    #[serde(default)]
    timeout_secs: Option<u64>,
    #[serde(default)]
    dedup_key: Option<String>,
    #[serde(default)]
    human_only: Option<bool>,
}

/// Create a non-blocking asynchronous `ask` or `propose` ticket (`POST /api/bots/{id}/requests`).
/// Returns immediately with `status: "sent_to_user"` without blocking the worker or idle sleep.
pub(super) async fn api_create_bot_request(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(raw_id): Path<String>,
    Query(q): Query<TokenQuery>,
    Json(body): Json<CreateBotRequestBody>,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers, q.token.as_deref()) {
        return resp;
    }
    let store = BotStore::open_default();
    let bot = match store.load(&raw_id) {
        Ok(b) => b,
        Err(err) => return json_err(StatusCode::NOT_FOUND, err),
    };
    let title = body.title.trim();
    if title.is_empty() {
        return json_err(StatusCode::BAD_REQUEST, "title must not be empty");
    }
    let kind = match body
        .kind
        .as_deref()
        .map(|s| s.trim().to_ascii_lowercase())
        .as_deref()
    {
        None | Some("") | Some("ask") => BotRequestKind::Ask,
        Some("propose") => BotRequestKind::Propose,
        Some(other) => {
            return json_err(
                StatusCode::BAD_REQUEST,
                format!("invalid request kind `{other}` (expected `ask` or `propose`)"),
            );
        }
    };

    let mut req = BotRequest::new(bot.id.clone(), kind, title, body.prompt.trim());
    req.human_only = body.human_only.unwrap_or(true);
    req.choices = body
        .choices
        .into_iter()
        .map(|c| c.trim().to_owned())
        .filter(|c| !c.is_empty())
        .collect();
    if let Some(cmd) = body.cmd.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        req.action = Some(BotRequestAction {
            cmd: cmd.to_owned(),
            cwd: body
                .cwd
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(PathBuf::from),
        });
    }
    if let Some(secs) = body.timeout_secs
        && secs > 0
    {
        req.expires_at_unix = Some(now_unix_secs().saturating_add(secs as i64));
    }
    req.dedup_key = body
        .dedup_key
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);

    let (saved, created) = {
        let _cas = bot_request_cas_lock().lock().ok();
        match store.create_request(req) {
            Ok(pair) => pair,
            Err(err) => return json_err(StatusCode::INTERNAL_SERVER_ERROR, err),
        }
    };

    if created {
        let mut notif_body = if saved.prompt.is_empty() {
            saved.title.clone()
        } else {
            saved.prompt.clone()
        };
        if let Some(ref act) = saved.action {
            notif_body.push_str(&format!("\n\nProposed command: `{}`", act.cmd));
        }
        if !saved.choices.is_empty() {
            notif_body.push_str(&format!("\nChoices: {}", saved.choices.join(" | ")));
        }
        let raw_payload = NotifyPayload {
            title: format!("[{}] {}", bot.name, saved.title),
            body: notif_body,
            severity: if saved.kind == BotRequestKind::Propose {
                "warn".to_owned()
            } else {
                "info".to_owned()
            },
            level: "interrupt".to_owned(),
            bot_id: Some(bot.id.clone()),
            request_id: Some(saved.id.clone()),
        };
        if let Ok(filtered) = apply_outbound_filters(&bot, raw_payload) {
            let _ = push_bot_notification(&state, filtered);
        }
        notify_bots_activity(&state);
    }

    let status = if created {
        StatusCode::CREATED
    } else {
        StatusCode::OK
    };
    (
        status,
        Json(serde_json::json!({
            "ok": true,
            "status": "sent_to_user",
            "mode": "async",
            "request_id": saved.id,
            "deduplicated": !created,
            "request": saved,
        })),
    )
        .into_response()
}

#[derive(Debug, Deserialize)]
pub(super) struct RespondBotRequestBody {
    /// `"answer"` (default for `ask`), `"approve"`, `"reject"`, or `"cancel"`.
    #[serde(default)]
    decision: Option<String>,
    #[serde(default)]
    answer: Option<String>,
    #[serde(default)]
    resolved_by: Option<String>,
}

/// Resolve a pending asynchronous [`BotRequest`] with CAS idempotency (`POST /api/bots/{id}/requests/{req_id}/respond`).
/// Enforces `human_only` (agent callers cannot self-approve), optionally executes a proposed
/// command once on approval, and delivers a `RequestReply` wakeup envelope into `inbox/new/`.
pub(super) async fn api_respond_bot_request(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((raw_id, raw_req_id)): Path<(String, String)>,
    Query(q): Query<TokenQuery>,
    Json(body): Json<RespondBotRequestBody>,
) -> Response {
    let principal = match resolve_principal(&state, &headers, q.token.as_deref()) {
        Ok(p) => p,
        Err(resp) => return resp,
    };
    let store = BotStore::open_default();
    let clean_id = match validate_bot_id(&raw_id) {
        Ok(id) => id,
        Err(err) => return json_err(StatusCode::BAD_REQUEST, err),
    };
    let bot = match store.load(&clean_id) {
        Ok(b) if can_view_bot(&principal, &b) => b,
        Err(err) if principal.is_admin() && store.spec_path(&clean_id).is_file() => {
            return json_err(StatusCode::UNPROCESSABLE_ENTITY, err);
        }
        _ => return json_err(StatusCode::NOT_FOUND, format!("bot `{clean_id}` not found")),
    };
    let existing = match store.load_request(&bot.id, &raw_req_id) {
        Ok(r) => r,
        Err(err) => return json_err(StatusCode::NOT_FOUND, err),
    };
    if existing.human_only && headers.contains_key("x-anix-agent-caller") {
        return json_err(
            StatusCode::FORBIDDEN,
            "this bot request is `human_only` and may not be resolved by an agent caller",
        );
    }
    if !can_approve_bot(&principal, &bot) {
        return json_err(
            StatusCode::FORBIDDEN,
            format!(
                "principal `{}` is not authorized to resolve requests for bot `{}`",
                principal.canonical_id(),
                bot.id
            ),
        );
    }
    super::bot_dream_runner::preempt_bot_dream(&state, &bot.id);

    let raw_decision = body
        .decision
        .as_deref()
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| match existing.kind {
            BotRequestKind::Ask => "answer".to_owned(),
            BotRequestKind::Propose => "approve".to_owned(),
        });
    let (norm_decision, final_status) = match raw_decision.as_str() {
        "answer" | "answered" => ("answered", BotRequestStatus::Resolved),
        "approve" | "approved" | "allow" => ("approved", BotRequestStatus::Resolved),
        "reject" | "rejected" | "deny" => ("rejected", BotRequestStatus::Rejected),
        "cancel" | "cancelled" => ("cancelled", BotRequestStatus::Cancelled),
        other => {
            return json_err(
                StatusCode::BAD_REQUEST,
                format!("invalid decision `{other}` (expected answer|approve|reject|cancel)"),
            );
        }
    };

    let should_exec = norm_decision == "approved"
        && existing.kind == BotRequestKind::Propose
        && existing
            .action
            .as_ref()
            .is_some_and(|a| !a.cmd.trim().is_empty());
    let claim_status = if should_exec {
        BotRequestStatus::Executing
    } else {
        final_status
    };

    let mut claimed = {
        let _cas = bot_request_cas_lock().lock().ok();
        match store.claim_pending_request(&bot.id, &raw_req_id, claim_status) {
            Ok(r) => r,
            Err(err) => return json_err(StatusCode::CONFLICT, err),
        }
    };

    let resolved_by = authoritative_resolved_by(&principal, body.resolved_by.as_deref());
    let answer = body
        .answer
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);

    if let Some(ref hs) = state.hive {
        let _ = hs.mesh_shared.notifications().ack_by_request_id(&claimed.id);
    }

    // Non-blocking async execution for approved `propose` commands:
    // After atomic CAS claim (`status = executing`) and notification ack, execute the shell
    // command in the background so the HTTP response returns 200 OK immediately (~1ms) instead
    // of blocking the user's approval tap for the entire duration of the command.
    if should_exec
        && let Some(ref act) = claimed.action
    {
        let cmd_str = act.cmd.clone();
        let cwd_opt = act.cwd.clone().or_else(|| bot.binding.cwd.clone());
        let bg_state = state.clone();
        let bg_store = store.clone();
        let bg_bot_id = bot.id.clone();
        let mut bg_req = claimed.clone();
        let bg_decision = norm_decision.to_owned();
        let bg_answer = answer.clone();
        let bg_resolved_by = resolved_by.clone();

        notify_bots_activity(&state);

        tokio::spawn(async move {
            let (code, out) = match tokio::task::spawn_blocking(move || {
                run_proposed_command_sync(&cmd_str, cwd_opt.as_deref())
            })
            .await
            {
                Ok((c, o)) => (c, o),
                Err(err) => (-1, format!("command runner panicked: {err}")),
            };

            bg_req.status = final_status;
            bg_req.resolution = Some(BotRequestResolution {
                decision: bg_decision.clone(),
                answer: bg_answer.clone(),
                resolved_by: bg_resolved_by.clone(),
                resolved_at_unix: now_unix_secs(),
                exit_code: Some(code),
                output: Some(out.clone()),
            });
            let _ = bg_store.save_request(&bg_req);

            let mut summary = format!(
                "Human resolved request `{}` ({}): decision = `{bg_decision}`.",
                bg_req.id, bg_req.title
            );
            if let Some(ref ans) = bg_answer {
                summary.push_str(&format!("\nAnswer: {ans}"));
            }
            summary.push_str(&format!("\nExecuted command exit_code={code}."));

            let mut env = BotEnvelope::new(
                bg_bot_id,
                BotEventKind::RequestReply,
                BotEventTrust::Owner,
                bg_resolved_by,
                summary,
            );
            env.in_reply_to = Some(bg_req.id.clone());
            env.dedup_key = Some(format!("req-reply:{}", bg_req.id));
            env.payload = Some(serde_json::json!({
                "request_id": bg_req.id,
                "kind": bg_req.kind.as_str(),
                "title": bg_req.title,
                "decision": bg_decision,
                "answer": bg_answer,
                "exit_code": Some(code),
                "output": Some(out),
            }));
            if bg_store.enqueue_event(&env).unwrap_or(false) {
                bot_supervisor_notify().notify_one();
            }
            notify_bots_activity(&bg_state);
        });

        return Json(serde_json::json!({
            "ok": true,
            "bot_id": bot.id,
            "request": claimed,
            "async_exec": true,
            "woken": false,
        }))
        .into_response();
    }

    claimed.status = final_status;
    claimed.resolution = Some(BotRequestResolution {
        decision: norm_decision.to_owned(),
        answer: answer.clone(),
        resolved_by: resolved_by.clone(),
        resolved_at_unix: now_unix_secs(),
        exit_code: None,
        output: None,
    });
    if let Err(err) = store.save_request(&claimed) {
        return json_err(StatusCode::INTERNAL_SERVER_ERROR, err);
    }

    // Deliver the human's decision back to the bot's Maildir inbox to cold-wake or steer it.
    let mut summary = format!(
        "Human resolved request `{}` ({}): decision = `{norm_decision}`.",
        claimed.id, claimed.title
    );
    if let Some(ref ans) = answer {
        summary.push_str(&format!("\nAnswer: {ans}"));
    }
    let mut env = BotEnvelope::new(
        bot.id.clone(),
        BotEventKind::RequestReply,
        BotEventTrust::Owner,
        resolved_by,
        summary,
    );
    env.in_reply_to = Some(claimed.id.clone());
    env.dedup_key = Some(format!("req-reply:{}", claimed.id));
    env.payload = Some(serde_json::json!({
        "request_id": claimed.id,
        "kind": claimed.kind.as_str(),
        "title": claimed.title,
        "decision": norm_decision,
        "answer": answer,
        "exit_code": Option::<i32>::None,
        "output": Option::<String>::None,
    }));
    let woken = store.enqueue_event(&env).unwrap_or(false);
    if woken {
        bot_supervisor_notify().notify_one();
    }
    notify_bots_activity(&state);

    Json(serde_json::json!({
        "ok": true,
        "bot_id": bot.id,
        "request": claimed,
        "wake_event_id": env.id,
        "woken": woken,
    }))
    .into_response()
}

// ─────────────────────── Lightweight Bot Goals (`bots/<id>/goals.json`) ───────────────────────

#[derive(Debug, Deserialize)]
pub(super) struct ListBotGoalsQuery {
    #[serde(default)]
    token: Option<String>,
    #[serde(default, deserialize_with = "super::deserialize_opt_bool_lenient")]
    open_only: Option<bool>,
}

/// List lightweight persistent goals for a bot (`GET /api/bots/{id}/goals`).
pub(super) async fn api_list_bot_goals(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(raw_id): Path<String>,
    Query(q): Query<ListBotGoalsQuery>,
) -> Response {
    let principal = match resolve_principal(&state, &headers, q.token.as_deref()) {
        Ok(p) => p,
        Err(resp) => return resp,
    };
    let store = BotStore::open_default();
    let clean_id = match validate_bot_id(&raw_id) {
        Ok(id) => id,
        Err(err) => return json_err(StatusCode::BAD_REQUEST, err),
    };
    let bot = match store.load(&clean_id) {
        Ok(b) if can_view_bot(&principal, &b) => b,
        Err(err) if principal.is_admin() && store.spec_path(&clean_id).is_file() => {
            return json_err(StatusCode::UNPROCESSABLE_ENTITY, err);
        }
        _ => return json_err(StatusCode::NOT_FOUND, format!("bot `{clean_id}` not found")),
    };
    let goals = store.list_goals(&bot.id, q.open_only.unwrap_or(false));
    Json(serde_json::json!({
        "bot_id": bot.id,
        "goals": goals,
    }))
    .into_response()
}

#[derive(Debug, Deserialize)]
pub(super) struct CreateBotGoalRequest {
    title: String,
    #[serde(default)]
    desired_state: String,
    #[serde(default)]
    status: Option<String>,
    #[serde(default)]
    note: String,
    #[serde(default)]
    wake_contract: GoalWakeContract,
    #[serde(default)]
    closed_by: Option<String>,
    #[serde(default)]
    evidence: Option<String>,
}

/// Create a lightweight persistent goal on a bot (`POST /api/bots/{id}/goals`).
pub(super) async fn api_create_bot_goal(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(raw_id): Path<String>,
    Query(q): Query<TokenQuery>,
    Json(req): Json<CreateBotGoalRequest>,
) -> Response {
    let principal = match resolve_principal(&state, &headers, q.token.as_deref()) {
        Ok(p) => p,
        Err(resp) => return resp,
    };
    if req.wake_contract.is_watch_cmd()
        && let Err(resp) = require_admin(&principal, "configure goal watch_cmd")
    {
        return resp;
    }
    let store = BotStore::open_default();
    let bot = match store.load(&raw_id) {
        Ok(b) if can_access_bot_session(&principal, &b) => b,
        _ => return json_err(StatusCode::NOT_FOUND, format!("bot `{raw_id}` not found")),
    };
    let mut goal = match BotGoal::new(req.title) {
        Ok(g) => g,
        Err(err) => return json_err(StatusCode::BAD_REQUEST, err),
    };
    goal.desired_state = req.desired_state.trim().chars().take(500).collect();
    goal.note = req.note.trim().chars().take(1000).collect();
    if let Some(ref st) = req.status
        && !st.trim().is_empty()
    {
        match BotGoalStatus::parse_str(st) {
            Ok(parsed) => goal.status = parsed,
            Err(err) => return json_err(StatusCode::BAD_REQUEST, err),
        }
    }
    goal.wake_contract = req.wake_contract;
    goal.closed_by = req
        .closed_by
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty());
    goal.evidence = req
        .evidence
        .map(|s| s.trim().chars().take(500).collect::<String>())
        .filter(|s| !s.is_empty());

    match store.create_goal(&bot.id, goal) {
        Ok(saved) => {
            if !saved.wake_contract.is_none() {
                bot_supervisor_notify().notify_one();
            }
            broadcast_bot_sse(
                &state,
                "bot_goals_changed",
                serde_json::json!({ "bot_id": bot.id, "goal_id": saved.id }),
            );
            (
                StatusCode::CREATED,
                Json(serde_json::json!({
                    "ok": true,
                    "bot_id": bot.id,
                    "goal": saved,
                })),
            )
                .into_response()
        }
        Err(err) => json_err(StatusCode::BAD_REQUEST, err),
    }
}

#[derive(Debug, Default, Deserialize)]
pub(super) struct UpdateBotGoalRequest {
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    desired_state: Option<String>,
    #[serde(default)]
    status: Option<String>,
    #[serde(default)]
    note: Option<String>,
    #[serde(default)]
    wake_contract: Option<GoalWakeContract>,
    #[serde(default)]
    clear_wake: bool,
    #[serde(default)]
    closed_by: Option<String>,
    #[serde(default)]
    evidence: Option<String>,
}

/// Update a bot goal (`PUT /api/bots/{id}/goals/{goal_id}`); closing auto-clears `wake_contract`.
pub(super) async fn api_update_bot_goal(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((raw_id, goal_id)): Path<(String, String)>,
    Query(q): Query<TokenQuery>,
    Json(req): Json<UpdateBotGoalRequest>,
) -> Response {
    let principal = match resolve_principal(&state, &headers, q.token.as_deref()) {
        Ok(p) => p,
        Err(resp) => return resp,
    };
    if req
        .wake_contract
        .as_ref()
        .is_some_and(GoalWakeContract::is_watch_cmd)
        && let Err(resp) = require_admin(&principal, "configure goal watch_cmd")
    {
        return resp;
    }
    let store = BotStore::open_default();
    let bot = match store.load(&raw_id) {
        Ok(b) if can_access_bot_session(&principal, &b) => b,
        _ => return json_err(StatusCode::NOT_FOUND, format!("bot `{raw_id}` not found")),
    };
    let status = match req.status {
        Some(ref raw) if !raw.trim().is_empty() => match BotGoalStatus::parse_str(raw) {
            Ok(s) => Some(s),
            Err(err) => return json_err(StatusCode::BAD_REQUEST, err),
        },
        _ => None,
    };
    let wake_contract = if req.clear_wake {
        Some(GoalWakeContract::None)
    } else {
        req.wake_contract
    };
    let patch = BotGoalPatch {
        title: req.title,
        desired_state: req.desired_state,
        status,
        note: req.note,
        wake_contract,
        closed_by: req.closed_by.map(Some),
        evidence: req.evidence.map(Some),
    };
    match store.update_goal(&bot.id, &goal_id, patch) {
        Ok(goal) => {
            if !goal.wake_contract.is_none() {
                bot_supervisor_notify().notify_one();
            }
            broadcast_bot_sse(
                &state,
                "bot_goals_changed",
                serde_json::json!({ "bot_id": bot.id, "goal_id": goal.id }),
            );
            Json(serde_json::json!({
                "ok": true,
                "bot_id": bot.id,
                "goal": goal,
            }))
            .into_response()
        }
        Err(err) => json_err(StatusCode::NOT_FOUND, err),
    }
}

/// Delete a bot goal (`DELETE /api/bots/{id}/goals/{goal_id}`).
pub(super) async fn api_delete_bot_goal(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((raw_id, goal_id)): Path<(String, String)>,
    Query(q): Query<TokenQuery>,
) -> Response {
    let principal = match resolve_principal(&state, &headers, q.token.as_deref()) {
        Ok(p) => p,
        Err(resp) => return resp,
    };
    let store = BotStore::open_default();
    let bot = match store.load(&raw_id) {
        Ok(b) if can_access_bot_session(&principal, &b) => b,
        _ => return json_err(StatusCode::NOT_FOUND, format!("bot `{raw_id}` not found")),
    };
    match store.delete_goal(&bot.id, &goal_id) {
        Ok(true) => {
            broadcast_bot_sse(
                &state,
                "bot_goals_changed",
                serde_json::json!({ "bot_id": bot.id, "goal_id": goal_id }),
            );
            Json(serde_json::json!({
                "ok": true,
                "bot_id": bot.id,
                "goal_id": goal_id,
                "deleted": true,
            }))
            .into_response()
        }
        Ok(false) => json_err(
            StatusCode::NOT_FOUND,
            format!("goal `{goal_id}` not found for bot `{}`", bot.id),
        ),
        Err(err) => json_err(StatusCode::INTERNAL_SERVER_ERROR, err),
    }
}

// ───────────── Explicit Bot-to-User Pure Messages (`bot say`) & Roll-over ─────────────

#[derive(Debug, Deserialize)]
pub(super) struct ListBotMessagesQuery {
    #[serde(default)]
    token: Option<String>,
    #[serde(default)]
    limit: Option<usize>,
}

#[derive(Debug, Default, Deserialize)]
pub(super) struct MarkBotReadRequest {
    #[serde(default)]
    message_id: Option<String>,
}

/// Mark a bot's proactive messages as read (`POST /api/bots/{id}/read`), advancing its persistent
/// `read_state.json` cursor and broadcasting a real-time `node_bots_changed` refresh across Hive.
pub(super) async fn api_mark_bot_read(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(raw_id): Path<String>,
    Query(q): Query<TokenQuery>,
    body: axum::body::Bytes,
) -> Response {
    let principal = match resolve_principal(&state, &headers, q.token.as_deref()) {
        Ok(p) => p,
        Err(resp) => return resp,
    };
    let store = BotStore::open_default();
    let clean_id = match validate_bot_id(&raw_id) {
        Ok(id) => id,
        Err(err) => return json_err(StatusCode::BAD_REQUEST, err),
    };
    let bot = match store.load(&clean_id) {
        Ok(b) if can_view_bot(&principal, &b) => b,
        Err(err) if principal.is_admin() && store.spec_path(&clean_id).is_file() => {
            return json_err(StatusCode::UNPROCESSABLE_ENTITY, err);
        }
        _ => return json_err(StatusCode::NOT_FOUND, format!("bot `{clean_id}` not found")),
    };
    let req: MarkBotReadRequest = if body.is_empty() {
        MarkBotReadRequest::default()
    } else {
        serde_json::from_slice(&body).unwrap_or_default()
    };
    match store.mark_read(&bot.id, req.message_id.as_deref()) {
        Ok(read_state) => {
            let summary = store.message_summary(&bot.id);
            broadcast_bot_sse(
                &state,
                "bot_read",
                serde_json::json!({
                    "bot_id": bot.id,
                    "unread_count": summary.unread_count,
                    "read_state": read_state,
                }),
            );
            notify_bots_activity(&state);
            Json(serde_json::json!({
                "ok": true,
                "bot_id": bot.id,
                "unread_count": summary.unread_count,
                "read_state": read_state,
            }))
            .into_response()
        }
        Err(err) => json_err(StatusCode::INTERNAL_SERVER_ERROR, err),
    }
}

/// List durable pure-conversation / proactive messages for a bot (`GET /api/bots/{id}/messages`).
pub(super) async fn api_list_bot_messages(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(raw_id): Path<String>,
    Query(q): Query<ListBotMessagesQuery>,
) -> Response {
    let principal = match resolve_principal(&state, &headers, q.token.as_deref()) {
        Ok(p) => p,
        Err(resp) => return resp,
    };
    let store = BotStore::open_default();
    let bot = match store.load(&raw_id) {
        Ok(b) if can_access_bot_session(&principal, &b) => b,
        _ => return json_err(StatusCode::NOT_FOUND, format!("bot `{raw_id}` not found")),
    };
    let limit = q.limit.unwrap_or(200).clamp(1, 500);
    Json(serde_json::json!({
        "bot_id": bot.id,
        "messages": store.list_messages(&bot.id, limit),
    }))
    .into_response()
}

#[derive(Debug, Deserialize)]
pub(super) struct CreateBotMessageRequest {
    text: String,
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    level: Option<String>,
    #[serde(default)]
    goal_id: Option<String>,
    /// Optional Goal ID to immediately mark `Done` (`closed_by = "bot"`, `evidence` = summary)
    /// once the message is delivered (`bot say --done-goal <gid>`).
    #[serde(default)]
    done_goal_id: Option<String>,
    /// When `true`, record the message in the Bot chat stream without emitting a host notification.
    #[serde(default)]
    silent: bool,
}

/// Explicit Bot-to-Human message (`POST /api/bots/{id}/messages`, backing `anix-agent bot say`).
/// Background bot runs stay silent by default; only calling this endpoint enters the human's
/// pure Bot chat stream (and optionally emits an Attention-graded notification).
pub(super) async fn api_create_bot_message(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(raw_id): Path<String>,
    Query(q): Query<TokenQuery>,
    Json(req): Json<CreateBotMessageRequest>,
) -> Response {
    let principal = match resolve_principal(&state, &headers, q.token.as_deref()) {
        Ok(p) => p,
        Err(resp) => return resp,
    };
    let store = BotStore::open_default();
    let bot = match store.load(&raw_id) {
        Ok(b) if can_access_bot_session(&principal, &b) => b,
        _ => return json_err(StatusCode::NOT_FOUND, format!("bot `{raw_id}` not found")),
    };
    let state_c = state.clone();
    let req_text = req.text;
    let req_title = req.title;
    let req_level = req.level;
    let req_done_goal = req
        .done_goal_id
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty());
    let req_goal_id = req
        .goal_id
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .or_else(|| req_done_goal.clone());
    let req_silent = req.silent;
    let bot_id_resp = bot.id.clone();
    let delivered = match tokio::task::spawn_blocking(move || {
        let res = deliver_bot_say_internal(
            &state_c,
            &store,
            &bot,
            &req_text,
            req_title.as_deref(),
            req_level.as_deref(),
            req_goal_id.as_deref(),
            req_silent,
        )?;
        let closed_goal = if let Some(ref dgid) = req_done_goal {
            let summary = res
                .message
                .title
                .as_deref()
                .filter(|t| !t.trim().is_empty())
                .map(|t| format!("{t}: {}", res.message.text.lines().next().unwrap_or("")))
                .unwrap_or_else(|| res.message.text.lines().next().unwrap_or("").to_owned());
            let updated = store.complete_goal_from_say(&bot.id, dgid, &summary, now_unix_secs())?;
            if updated.is_some() {
                broadcast_bot_sse(
                    &state_c,
                    "bot_goals_changed",
                    serde_json::json!({ "bot_id": bot.id, "goal_id": dgid }),
                );
            }
            updated
        } else {
            None
        };
        Ok::<(BotSayDeliveryResult, Option<BotGoal>), String>((res, closed_goal))
    })
    .await
    {
        Ok(Ok(pair)) => pair,
        Ok(Err(err)) if err.contains("must not be empty") => {
            return json_err(StatusCode::BAD_REQUEST, err);
        }
        Ok(Err(err)) => return json_err(StatusCode::INTERNAL_SERVER_ERROR, err),
        Err(err) => return json_err(StatusCode::INTERNAL_SERVER_ERROR, err.to_string()),
    };

    (
        StatusCode::CREATED,
        Json(serde_json::json!({
            "ok": true,
            "bot_id": bot_id_resp,
            "message": delivered.0.message,
            "notification": delivered.0.notification,
            "completed_goal": delivered.1,
        })),
    )
        .into_response()
}

#[derive(Debug, Default, Deserialize)]
pub(super) struct RolloverBotRequest {
    #[serde(default)]
    note: Option<String>,
}

/// Outcome returned by [`rollover_bot_session_inner`] (shared by manual Rollover API and
/// automatic Deep Dreaming Rollover).
#[derive(Debug, Clone, serde::Serialize, Deserialize)]
pub(super) struct RolloverOutcome {
    pub bot: BotSpec,
    pub previous_session_id: Option<String>,
    pub session_id: String,
    pub archived_messages: usize,
}

/// Single-source-of-truth Bot Session Roll-over logic:
/// sleeps the retiring worker, records a `dag.jsonl` leaf node, opens a clean next-shift session,
/// writes the `BotRollover` timeline marker, and persists the updated `BotSpec`.
pub(super) fn rollover_bot_session_inner(
    state: &AppState,
    store: &BotStore,
    bot_id: &str,
    handoff_note: Option<String>,
) -> Result<RolloverOutcome, String> {
    let mut bot = store.load(bot_id)?;
    let old_sid = bot.session_id.clone();

    if let Some(ref prev_sid) = old_sid {
        // Single-source-of-truth timeline: cross-rollover history is served directly via
        // `prev_session_id` + `timeline.jsonl`.
        let _ = state
            .engine
            .sleep_idle_session_worker(prev_sid, Duration::ZERO);
        BotStore::record_retired_session(&mut bot, prev_sid.clone());
        // Append a retired-session summary node to `dag.jsonl` (using Dreamer's summary when
        // triggered by Deep Dreaming) so future sessions can recall via `memory_grep`/`memory_expand`.
        state.engine.flush_timeline_journals();
        let _ = workbench_core::bot_memory::record_retired_session_dag_node(
            store,
            &state.engine.sessions_dir(),
            &bot.id,
            prev_sid,
            handoff_note.as_deref(),
        );
    }

    // Force creation of a fresh clean session for the next shift.
    bot.session_id = None;
    let new_sid = ensure_or_create_bot_session(state, store, &mut bot)?;

    let marker_text = handoff_note.unwrap_or_else(|| "Started fresh working session".to_owned());
    if let Some(ref prev_sid) = old_sid {
        let _ = state
            .engine
            .push_bot_rollover(&new_sid, prev_sid, Some(marker_text));
    }

    let _ = store.save(&bot);
    Ok(RolloverOutcome {
        bot,
        previous_session_id: old_sid,
        session_id: new_sid,
        archived_messages: 0,
    })
}

/// Seamless Session Roll-over (`POST /api/bots/{id}/rollover`): sleeps the retiring worker,
/// appends a `dag.jsonl` node, opens a fresh clean underlying session inheriting Memory + active
/// Goals, and keeps the Bot's visible chat continuous.
pub(super) async fn api_rollover_bot_session(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(raw_id): Path<String>,
    Query(q): Query<TokenQuery>,
    body: Option<Json<RolloverBotRequest>>,
) -> Response {
    let principal = match resolve_principal(&state, &headers, q.token.as_deref()) {
        Ok(p) => p,
        Err(resp) => return resp,
    };
    let store = BotStore::open_default();
    let bot = match store.load(&raw_id) {
        Ok(b) if can_access_bot_session(&principal, &b) => b,
        _ => return json_err(StatusCode::NOT_FOUND, format!("bot `{raw_id}` not found")),
    };
    super::bot_dream_runner::preempt_bot_dream(&state, &bot.id);
    let handoff_note = body
        .and_then(|Json(r)| r.note)
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty());

    let state_clone = state.clone();
    let store_clone = store.clone();
    let bot_id = bot.id.clone();
    let res = tokio::task::spawn_blocking(move || {
        rollover_bot_session_inner(&state_clone, &store_clone, &bot_id, handoff_note)
    })
    .await;

    match res {
        Ok(Ok(outcome)) => {
            broadcast_bot_sse(
                &state,
                "bot_rollover",
                serde_json::json!({
                    "bot_id": outcome.bot.id,
                    "previous_session_id": outcome.previous_session_id,
                    "session_id": outcome.session_id,
                }),
            );
            Json(serde_json::json!({
                "ok": true,
                "bot": outcome.bot,
                "previous_session_id": outcome.previous_session_id,
                "session_id": outcome.session_id,
                "archived_messages": outcome.archived_messages,
            }))
            .into_response()
        }
        Ok(Err(err)) => json_err(StatusCode::INTERNAL_SERVER_ERROR, err),
        Err(err) => json_err(StatusCode::INTERNAL_SERVER_ERROR, err.to_string()),
    }
}

#[derive(Debug, Default, Deserialize)]
pub(super) struct RecoverBotRequest {
    #[serde(default)]
    retry_last_prompt: Option<bool>,
}

/// Core testable implementation of `POST /api/bots/{id}/recover` operating against an explicit
/// `BotStore` so HTTP unit tests stay isolated from the user's real Bot directory.
pub(super) async fn recover_bot_in_store(
    state: AppState,
    store: BotStore,
    principal: hive_auth::Principal,
    raw_id: String,
    retry_last_prompt: bool,
) -> Response {
    let bot = match store.load(&raw_id) {
        Ok(b) if can_access_bot_session(&principal, &b) => b,
        _ => return json_err(StatusCode::NOT_FOUND, format!("bot `{raw_id}` not found")),
    };
    let Some(sid) = bot.session_id.clone() else {
        return Json(serde_json::json!({
            "ok": true,
            "bot_id": bot.id,
            "session_id": serde_json::Value::Null,
            "recycled_mux": false,
            "retried": false,
        }))
        .into_response();
    };

    let engine = state.engine.clone();
    let bot_id = bot.id.clone();
    let res = tokio::task::spawn_blocking(move || {
        engine.recover_bot_session(&sid, retry_last_prompt)
    })
    .await;

    match res {
        Ok(Ok(outcome)) => {
            broadcast_bot_sse(
                &state,
                "bot_recovered",
                serde_json::json!({
                    "bot_id": bot_id,
                    "session_id": outcome.session_id,
                    "recycled_mux": outcome.recycled_mux,
                    "retried": outcome.retried,
                }),
            );
            Json(serde_json::json!({
                "ok": true,
                "bot_id": bot_id,
                "session_id": outcome.session_id,
                "recycled_mux": outcome.recycled_mux,
                "retried": outcome.retried,
            }))
            .into_response()
        }
        Ok(Err(err)) => json_err(StatusCode::INTERNAL_SERVER_ERROR, err),
        Err(err) => json_err(StatusCode::INTERNAL_SERVER_ERROR, err.to_string()),
    }
}

/// One-click Bot recovery (`POST /api/bots/{id}/recover`):
/// 1. Stops the Bot's active worker and recycles any bound shared `AcpMuxPool` upstream process;
/// 2. When `retry_last_prompt` (default `true`) and the timeline ends with an unanswered human
///    `UserMessage`, starts a fresh clean worker and replays that user prompt internally without
///    duplicating the human bubble in the timeline.
pub(super) async fn api_recover_bot(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(raw_id): Path<String>,
    Query(q): Query<TokenQuery>,
    body: Option<Json<RecoverBotRequest>>,
) -> Response {
    let principal = match resolve_principal(&state, &headers, q.token.as_deref()) {
        Ok(p) => p,
        Err(resp) => return resp,
    };
    let retry_last_prompt = body
        .and_then(|Json(r)| r.retry_last_prompt)
        .unwrap_or(true);
    recover_bot_in_store(state, BotStore::open_default(), principal, raw_id, retry_last_prompt).await
}

#[derive(Debug, Default, Deserialize)]
pub(super) struct PromoteSessionToBotRequest {
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    instructions: Option<String>,
    #[serde(default)]
    mute_in_sidebar: Option<bool>,
}

fn slugify_bot_id_candidate(raw: &str, fallback_sid: &str) -> String {
    let mut slug = String::new();
    let mut prev_dash = false;
    for ch in raw.chars() {
        let lower = ch.to_ascii_lowercase();
        if lower.is_ascii_lowercase() || lower.is_ascii_digit() {
            slug.push(lower);
            prev_dash = false;
        } else if !prev_dash && !slug.is_empty() {
            slug.push('-');
            prev_dash = true;
        }
        if slug.len() >= 24 {
            break;
        }
    }
    let trimmed = slug.trim_matches('-').to_owned();
    if !trimmed.is_empty() && validate_bot_id(&trimmed).is_ok() {
        trimmed
    } else {
        let tail: String = fallback_sid
            .chars()
            .filter(|c| c.is_ascii_alphanumeric())
            .take(10)
            .collect::<String>()
            .to_ascii_lowercase();
        format!("bot-{}", if tail.is_empty() { "session" } else { &tail })
    }
}

/// One-click promote an existing normal `Session` into a first-class Always-On `Bot`
/// (`POST /api/sessions/{id}/promote-bot`), preserving its full history, workspace, and engine.
pub(super) async fn api_promote_session_to_bot(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(session_id): Path<String>,
    Query(q): Query<TokenQuery>,
    body: Option<Json<PromoteSessionToBotRequest>>,
) -> Response {
    let principal = match resolve_principal(&state, &headers, q.token.as_deref()) {
        Ok(p) => p,
        Err(resp) => return resp,
    };
    if let Err(resp) = require_admin(&principal, "promote sessions to bots") {
        return resp;
    }
    let req = body.map(|Json(b)| b).unwrap_or_default();
    let store = BotStore::open_default();

    // Load current session metadata directly (works for both zero-turn drafts and rich sessions).
    let summary = match state.engine.session_meta(&session_id) {
        Ok(m) => m,
        Err(err) => return json_err(StatusCode::NOT_FOUND, err),
    };
    if let Some(existing_bot_id) = summary
        .source
        .as_deref()
        .and_then(|s| s.strip_prefix("bot:"))
        .filter(|s| !s.is_empty())
        && store.spec_path(existing_bot_id).is_file()
    {
        return json_err(
            StatusCode::CONFLICT,
            format!("session is already bound to bot `{existing_bot_id}`"),
        );
    }

    let clean_title = summary
        .title
        .trim()
        .trim_start_matches("[bot] ")
        .to_owned();
    let display_name = req
        .name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| {
            if clean_title.is_empty() {
                "Personal Bot".to_owned()
            } else {
                clean_title.clone()
            }
        });

    let base_id = match req.id.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        Some(explicit) => match validate_bot_id(explicit) {
            Ok(valid) => valid,
            Err(err) => return json_err(StatusCode::BAD_REQUEST, err),
        },
        None => slugify_bot_id_candidate(&display_name, &summary.id),
    };
    let mut final_id = base_id.clone();
    if req.id.as_deref().is_some_and(|s| !s.trim().is_empty()) {
        if store.spec_path(&final_id).is_file() {
            return json_err(
                StatusCode::CONFLICT,
                format!("bot `{final_id}` already exists"),
            );
        }
    } else {
        let mut suffix = 2u32;
        while store.spec_path(&final_id).is_file() && suffix < 100 {
            let candidate = format!("{}-{suffix}", &base_id[..base_id.len().min(28)]);
            final_id = candidate;
            suffix += 1;
        }
    }

    let mute = req.mute_in_sidebar.unwrap_or(true);
    let meta = match state
        .engine
        .attach_session_to_bot(&summary.id, &final_id, mute)
    {
        Ok(m) => m,
        Err(err) => return json_err(StatusCode::INTERNAL_SERVER_ERROR, err),
    };

    let mut spec = match BotSpec::new(&final_id, display_name) {
        Ok(s) => s,
        Err(err) => return json_err(StatusCode::BAD_REQUEST, err),
    };
    spec.description = req
        .description
        .unwrap_or_default()
        .trim()
        .to_owned();
    spec.instructions = req
        .instructions
        .unwrap_or_default()
        .trim()
        .to_owned();
    spec.session_id = Some(meta.id.clone());
    spec.binding.acp_profile = meta.acp_profile.clone();
    spec.binding.model = meta.model.clone();
    spec.binding.provider = meta.provider.clone();
    spec.binding.effort = meta.reasoning_effort.clone();
    spec.binding.cwd = Some(meta.cwd.clone());
    spec.binding.policy = meta.approval_policy;
    spec.binding.acp_mode = meta.acp_mode.clone();
    spec.binding.session_mode = BotSessionMode::Persistent;
    spec.binding.muted_in_sidebar = mute;

    if let Err(err) = store.save(&spec) {
        return json_err(StatusCode::INTERNAL_SERVER_ERROR, err);
    }
    notify_bots_activity(&state);

    let cfg = load_workflows_config(&default_triggers_config_path()).unwrap_or_default();
    (
        StatusCode::CREATED,
        Json(compute_bot_runtime_state(&state, &spec, &store, &cfg, &principal)),
    )
        .into_response()
}

struct RemoteBotIndexCache {
    fetched_at: std::time::Instant,
    /// Lowercased `bot_id` -> sorted list of remote Hive peer node IDs hosting that bot.
    by_bot_id: std::collections::HashMap<String, Vec<String>>,
}

fn remote_bot_index_cache() -> &'static StdMutex<Option<RemoteBotIndexCache>> {
    static CACHE: OnceLock<StdMutex<Option<RemoteBotIndexCache>>> = OnceLock::new();
    CACHE.get_or_init(|| StdMutex::new(None))
}

async fn lookup_remote_bot_hosts(
    hive: &super::HiveWebState,
    peers: &[String],
    bot_id: &str,
) -> Vec<String> {
    const CACHE_TTL: Duration = Duration::from_secs(15);
    let key = bot_id.to_ascii_lowercase();
    if let Ok(guard) = remote_bot_index_cache().lock()
        && let Some(ref cached) = *guard
        && cached.fetched_at.elapsed() < CACHE_TTL
    {
        return cached.by_bot_id.get(&key).cloned().unwrap_or_default();
    }
    lookup_remote_bot_hosts_fresh(hive, peers, bot_id).await
}

async fn lookup_remote_bot_hosts_fresh(
    hive: &super::HiveWebState,
    peers: &[String],
    bot_id: &str,
) -> Vec<String> {
    let key = bot_id.to_ascii_lowercase();

    let mut js: tokio::task::JoinSet<(String, Vec<String>)> = tokio::task::JoinSet::new();
    for peer in peers.iter().cloned() {
        let hive_c = hive.clone();
        js.spawn(async move {
            let mut ids = Vec::new();
            if let Ok((status, _, body)) = super::call_remote_node_http(
                &hive_c,
                &peer,
                "GET",
                "api/bots",
                &HeaderMap::new(),
                b"",
                true,
                Duration::from_millis(2500),
                512 * 1024,
            )
            .await
                && status.is_success()
                && let Ok(val) = serde_json::from_slice::<serde_json::Value>(&body)
                && let Some(arr) = val.get("bots").and_then(|v| v.as_array())
            {
                for item in arr {
                    if let Some(id) = item.pointer("/bot/id").and_then(|v| v.as_str()) {
                        ids.push(id.to_ascii_lowercase());
                    }
                }
            }
            (peer, ids)
        });
    }

    let mut by_bot_id: std::collections::HashMap<String, Vec<String>> =
        std::collections::HashMap::new();
    while let Some(res) = js.join_next().await {
        if let Ok((peer, ids)) = res {
            for id in ids {
                let entry = by_bot_id.entry(id).or_default();
                if !entry.contains(&peer) {
                    entry.push(peer.clone());
                }
            }
        }
    }
    for nodes in by_bot_id.values_mut() {
        nodes.sort();
    }
    let found = by_bot_id.get(&key).cloned().unwrap_or_default();
    if let Ok(mut guard) = remote_bot_index_cache().lock() {
        *guard = Some(RemoteBotIndexCache {
            fetched_at: std::time::Instant::now(),
            by_bot_id,
        });
    }
    found
}

fn format_local_bot_mention_ref(
    bot: &BotSpec,
    store: &BotStore,
    host_label: &str,
) -> Option<String> {
    let open_goals: Vec<serde_json::Value> = store
        .list_goals(&bot.id, true)
        .into_iter()
        .take(8)
        .map(|g| {
            serde_json::json!({
                "id": g.id,
                "title": g.title,
                "status": g.status.as_str(),
            })
        })
        .collect();
    let mcp_send_id = format_bot_send_id(None, &bot.id);
    let payload = serde_json::json!({
        "kind": "bot",
        "bot_id": bot.id,
        "name": bot.name,
        "description": bot.description,
        "host_node": host_label,
        "enabled": bot.enabled,
        "acp_profile": bot.binding.acp_profile,
        "open_goals": open_goals,
        "how_to_contact": {
            "mcp_send_id": mcp_send_id,
            "cli": format!("anix-agent bot send {} \"<message>\"", bot.id),
            "note": "Call `anix` MCP `send(id=mcp_send_id, message=\"...\", intent=\"request\", wait_s=0)` (or `intent=\"notice\"` for one-way handoff), or run `cli`. Cold wake and session roll-over are handled automatically.",
        },
    });
    serde_json::to_string_pretty(&payload).ok()
}

async fn fetch_remote_bot_mention_ref(
    hive: &super::HiveWebState,
    node_id: &str,
    bot_id: &str,
    qualify_node: bool,
) -> Option<String> {
    let path = format!("api/bots/{bot_id}");
    let (status, _, body) = super::call_remote_node_http(
        hive,
        node_id,
        "GET",
        &path,
        &HeaderMap::new(),
        b"",
        true,
        Duration::from_secs(3),
        512 * 1024,
    )
    .await
    .ok()?;
    if !status.is_success() {
        return None;
    }
    let detail = serde_json::from_slice::<serde_json::Value>(&body).ok()?;
    let bot_obj = detail.get("bot")?;
    let canon_id = bot_obj
        .get("id")
        .and_then(|v| v.as_str())
        .unwrap_or(bot_id);
    let mcp_send_id = if qualify_node {
        format_bot_send_id(Some(node_id), canon_id)
    } else {
        format_bot_send_id(None, canon_id)
    };
    let cli = if qualify_node {
        format!("anix-agent bot send --node {node_id} {canon_id} \"<message>\"")
    } else {
        format!("anix-agent bot send {canon_id} \"<message>\"")
    };
    let open_goals: Vec<serde_json::Value> = detail
        .get("goals")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter(|g| {
                    matches!(
                        g.get("status").and_then(|s| s.as_str()),
                        Some("active" | "waiting" | "blocked")
                    )
                })
                .take(8)
                .map(|g| {
                    serde_json::json!({
                        "id": g.get("id"),
                        "title": g.get("title"),
                        "status": g.get("status"),
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    let payload = serde_json::json!({
        "kind": "bot",
        "bot_id": canon_id,
        "name": bot_obj.get("name").and_then(|v| v.as_str()).unwrap_or(canon_id),
        "description": bot_obj.get("description").and_then(|v| v.as_str()).unwrap_or(""),
        "host_node": node_id,
        "state": detail.get("state").and_then(|v| v.as_str()).unwrap_or("unknown"),
        "enabled": bot_obj.get("enabled").and_then(|v| v.as_bool()).unwrap_or(true),
        "acp_profile": bot_obj.pointer("/binding/acp_profile"),
        "open_goals": open_goals,
        "how_to_contact": {
            "mcp_send_id": mcp_send_id,
            "cli": cli,
            "note": "Remote Bot on Hive peer. Call `anix` MCP `send(id=mcp_send_id, message=\"...\", intent=\"request\", wait_s=0)` (or `intent=\"notice\"` for one-way handoff), or run `cli`. Routing, cold wake, and session roll-over are handled automatically.",
        },
    });
    serde_json::to_string_pretty(&payload).ok()
}

/// Resolve human-first `@<bot_id>`, disambiguated `@<node>/<bot_id>`, and explicit `@bot:<id>` /
/// `@bot:<node>/<id>` mentions into compact `<anix-ref>` payloads for prompt injection.
///
/// Fast-path returns empty immediately when `text` has no `@` mentions.
/// Security invariants:
/// - Local bots enforce `can_view_bot(principal, &bot)` (Fog-of-War).
/// - Remote Hive bots are only resolved over Hive when `principal.is_admin()`.
/// - Installed plugin prefixes (`@board`, `@tree`, ...) take precedence over bare `@<id>` unless
///   explicitly qualified with `@bot:`.
/// - Never includes raw `MEMORY.md` or private instructions — only identity, open goals summary,
///   and routing coordinates (`mcp_send_id` / `wake_cli`).
pub(super) async fn resolve_bot_mention_refs(
    state: &AppState,
    principal: &hive_auth::Principal,
    text: &str,
) -> Vec<(String, String)> {
    const MAX_BOT_MENTIONS_PER_TURN: usize = 6;
    if !text.contains('@') {
        return Vec::new();
    }
    let mentions = workbench_proto::extract_at_mentions(text);
    if mentions.is_empty() {
        return Vec::new();
    }

    let local_node_id = state.hive.as_ref().map(|h| h.mesh_shared.node_id.clone());
    let online_peers: Vec<String> = state
        .hive
        .as_ref()
        .filter(|_| principal.is_admin())
        .map(super::cluster_events::discover_online_remote_workbench_peers)
        .unwrap_or_default();

    let plugin_prefixes: std::collections::HashSet<String> =
        workbench_core::plugins::discover_plugins(&state.engine.plugins_dir())
            .into_iter()
            .filter_map(|p| p.manifest.mention.map(|m| m.prefix.to_ascii_lowercase()))
            .collect();

    let store = BotStore::open_default();
    let host_label = local_node_id.as_deref().unwrap_or("local");

    enum BotTarget {
        Local { raw_tok: String, bot_id: String },
        Remote { raw_tok: String, node_id: String, bot_id: String },
        BareRemote { raw_tok: String, bot_id: String },
    }

    let mut targets: Vec<BotTarget> = Vec::new();
    for raw_tok in mentions {
        if targets.len() >= MAX_BOT_MENTIONS_PER_TURN {
            break;
        }
        let lower = raw_tok.to_ascii_lowercase();
        let explicit_bot = lower.starts_with("bot:");
        if !explicit_bot {
            if lower.starts_with("skill:") {
                continue;
            }
            if let Some((prefix, _)) = lower.split_once(':') {
                if plugin_prefixes.contains(prefix) {
                    continue;
                }
                continue;
            }
            if plugin_prefixes.contains(&lower) {
                continue;
            }
        }

        let spec_raw = if explicit_bot {
            raw_tok[4..].trim().to_owned()
        } else {
            raw_tok.clone()
        };
        if spec_raw.is_empty() {
            continue;
        }

        if let Some((node, bid)) = spec_raw.split_once('/') {
            let n = node.trim();
            let b = bid.trim();
            if b.is_empty() || validate_bot_id(b).is_err() {
                continue;
            }
            let is_local = n.is_empty()
                || n.eq_ignore_ascii_case("local")
                || local_node_id
                    .as_deref()
                    .is_some_and(|ln| ln.eq_ignore_ascii_case(n));
            if is_local {
                targets.push(BotTarget::Local {
                    raw_tok,
                    bot_id: b.to_owned(),
                });
            } else if explicit_bot
                || online_peers.iter().any(|p| p.eq_ignore_ascii_case(n))
            {
                let canon_node = online_peers
                    .iter()
                    .find(|p| p.eq_ignore_ascii_case(n))
                    .cloned()
                    .unwrap_or_else(|| n.to_owned());
                targets.push(BotTarget::Remote {
                    raw_tok,
                    node_id: canon_node,
                    bot_id: b.to_owned(),
                });
            }
        } else if validate_bot_id(&spec_raw).is_ok() {
            if store.spec_path(&spec_raw).is_file() {
                targets.push(BotTarget::Local {
                    raw_tok,
                    bot_id: spec_raw,
                });
            } else if !online_peers.is_empty() {
                targets.push(BotTarget::BareRemote {
                    raw_tok,
                    bot_id: spec_raw,
                });
            }
        }
    }

    if targets.is_empty() {
        return Vec::new();
    }

    let mut ordered: Vec<Option<(String, String)>> = vec![None; targets.len()];
    let mut remote_tasks: tokio::task::JoinSet<(usize, String, Option<String>)> =
        tokio::task::JoinSet::new();

    for (idx, target) in targets.into_iter().enumerate() {
        match target {
            BotTarget::Local { raw_tok, bot_id } => {
                if let Ok(bot) = store.load(&bot_id) {
                    if can_view_bot(principal, &bot) {
                        if let Some(body) = format_local_bot_mention_ref(&bot, &store, host_label) {
                            ordered[idx] = Some((raw_tok, body));
                        }
                    } else {
                        ordered[idx] = Some((raw_tok, String::new()));
                    }
                }
            }
            BotTarget::Remote {
                raw_tok,
                node_id,
                bot_id,
            } => {
                if !principal.is_admin() {
                    ordered[idx] = Some((raw_tok, String::new()));
                    continue;
                }
                let Some(hive) = state.hive.clone() else {
                    ordered[idx] = Some((raw_tok, String::new()));
                    continue;
                };
                remote_tasks.spawn(async move {
                    let body = fetch_remote_bot_mention_ref(&hive, &node_id, &bot_id, true).await;
                    (idx, raw_tok, body)
                });
            }
            BotTarget::BareRemote { raw_tok, bot_id } => {
                let Some(hive) = state.hive.clone() else {
                    continue;
                };
                let peers = online_peers.clone();
                remote_tasks.spawn(async move {
                    let hosts = lookup_remote_bot_hosts(&hive, &peers, &bot_id).await;
                    if hosts.is_empty() {
                        return (idx, raw_tok, None);
                    }
                    let chosen = &hosts[0];
                    let ambiguous = hosts.len() > 1;
                    let body =
                        fetch_remote_bot_mention_ref(&hive, chosen, &bot_id, ambiguous).await;
                    (idx, raw_tok, body)
                });
            }
        }
    }

    while let Some(joined) = remote_tasks.join_next().await {
        if let Ok((idx, raw_tok, Some(body))) = joined {
            ordered[idx] = Some((raw_tok, body));
        }
    }

    ordered.into_iter().flatten().collect()
}
